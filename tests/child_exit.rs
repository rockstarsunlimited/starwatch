//! Child-exit notification regressions for the kqueue, polling and Windows paths.

use std::process::{Child, Command};
use std::time::Duration;
#[cfg(any(target_os = "macos", windows))]
use std::time::Instant;

use starwatch::{wait_child_with_timeout, ChildExitWatcher};

#[cfg(unix)]
fn spawn_sleep(secs: u64) -> Child {
    Command::new("sleep")
        .arg(secs.to_string())
        .spawn()
        .expect("spawn sleep")
}

#[cfg(target_os = "macos")]
mod kqueue_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::process::Stdio;

    #[test]
    fn exit_is_reported_without_busy_polling() {
        let mut child = spawn_sleep(1);
        let pid = child.id();
        let watcher = ChildExitWatcher::new().unwrap();
        watcher.watch(pid).unwrap();

        let started = Instant::now();
        let exited = watcher.wait().unwrap();
        assert_eq!(exited, pid);
        assert!(started.elapsed() < Duration::from_secs(5));
        child.wait().unwrap();
    }

    #[test]
    fn wait_timeout_returns_none_before_exit() {
        let mut child = spawn_sleep(2);
        let pid = child.id();
        let watcher = ChildExitWatcher::new().unwrap();
        watcher.watch(pid).unwrap();

        let started = Instant::now();
        let timed_out = watcher.wait_timeout(Duration::from_millis(100)).unwrap();
        assert!(timed_out.is_none());
        assert!(started.elapsed() < Duration::from_secs(1));

        // Drain the real exit so the test leaves no lingering watch.
        let exited = watcher.wait().unwrap();
        assert_eq!(exited, pid);
        child.wait().unwrap();
    }

    #[test]
    fn registered_child_exit_is_detected_below_old_poll_floor() {
        let mut child = Command::new("sh")
            .args(["-c", "read _; printf x"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn gated child");
        let pid = child.id();
        let watcher = ChildExitWatcher::new().unwrap();
        watcher.watch(pid).unwrap();
        child.stdin.take().unwrap().write_all(b"exit\n").unwrap();
        let mut marker = [0_u8; 1];
        child
            .stdout
            .as_mut()
            .unwrap()
            .read_exact(&mut marker)
            .unwrap();
        let started = Instant::now();
        assert_eq!(watcher.wait().unwrap(), pid);
        assert!(
            started.elapsed() < Duration::from_millis(50),
            "exit notification retained the old 50 ms latency floor"
        );
        child.wait().unwrap();
    }

    #[test]
    fn idle_wait_consumes_negligible_thread_cpu() {
        fn thread_cpu_time() -> Duration {
            // SAFETY: `libc::timespec` is a plain C struct; zeroing it is valid.
            let mut value: libc::timespec = unsafe { std::mem::zeroed() };
            // SAFETY: `value` is a valid out-pointer and this clock is available on macOS.
            let result = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut value) };
            assert_eq!(
                result,
                0,
                "clock_gettime failed: {}",
                std::io::Error::last_os_error()
            );
            Duration::new(value.tv_sec as u64, value.tv_nsec as u32)
        }

        let mut child = spawn_sleep(1);
        let pid = child.id();
        let watcher = ChildExitWatcher::new().unwrap();
        watcher.watch(pid).unwrap();

        let cpu_started = thread_cpu_time();
        let wall_started = Instant::now();
        assert!(watcher
            .wait_timeout(Duration::from_millis(300))
            .unwrap()
            .is_none());
        let cpu_used = thread_cpu_time().saturating_sub(cpu_started);
        assert!(wall_started.elapsed() >= Duration::from_millis(250));
        assert!(
            cpu_used < Duration::from_millis(20),
            "idle kqueue wait used {cpu_used:?} of thread CPU"
        );

        assert_eq!(watcher.wait().unwrap(), pid);
        child.wait().unwrap();
    }

    #[test]
    fn duplicate_watch_succeeds_and_reports_exit_once() {
        let mut child = spawn_sleep(1);
        let pid = child.id();
        let watcher = ChildExitWatcher::new().unwrap();
        watcher.watch(pid).unwrap();
        watcher.watch(pid).unwrap();
        assert_eq!(watcher.wait().unwrap(), pid);
        child.wait().unwrap();
    }

    #[test]
    fn watching_already_exited_and_reaped_child_returns_error() {
        let mut child = Command::new("/usr/bin/true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        let watcher = ChildExitWatcher::new().unwrap();
        let err = watcher.watch(pid).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ESRCH));
    }

    #[test]
    fn dropping_watcher_while_child_is_alive_does_not_block() {
        let mut child = spawn_sleep(5);
        let watcher = ChildExitWatcher::new().unwrap();
        watcher.watch_child(&child).unwrap();
        drop(watcher);
        child.kill().unwrap();
        child.wait().unwrap();
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
mod polling_tests {
    use super::*;

    #[test]
    fn polling_fallback_reports_exit() {
        let mut child = spawn_sleep(0);
        let pid = child.id();
        let watcher = ChildExitWatcher::new().unwrap();
        watcher.watch(pid).unwrap();
        // Non-reaping: `Child::wait` still collects the exit status.
        assert_eq!(watcher.wait().unwrap(), pid);
        assert!(child.wait().unwrap().success());
    }

    #[test]
    fn polling_fallback_times_out() {
        let mut child = spawn_sleep(2);
        let pid = child.id();
        let watcher = ChildExitWatcher::new().unwrap();
        watcher.watch(pid).unwrap();
        assert!(watcher
            .wait_timeout(Duration::from_millis(100))
            .unwrap()
            .is_none());
        assert_eq!(watcher.wait().unwrap(), pid);
        assert!(child.wait().unwrap().success());
    }
}

#[cfg(windows)]
mod windows_tests {
    use super::*;
    use std::process::Stdio;

    fn spawn_pause() -> Child {
        Command::new("ping")
            .args(["-n", "3", "127.0.0.1"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn ping")
    }

    #[test]
    fn exit_is_reported_without_reaping() {
        let mut child = Command::new("cmd")
            .args(["/C", "exit 0"])
            .spawn()
            .expect("spawn cmd");
        let pid = child.id();
        let watcher = ChildExitWatcher::new().unwrap();
        watcher.watch(pid).unwrap();

        let started = Instant::now();
        assert_eq!(watcher.wait().unwrap(), pid);
        assert!(started.elapsed() < Duration::from_secs(5));
        // The handle wait does not reap: the status is still available.
        assert!(child.wait().unwrap().success());
    }

    #[test]
    fn wait_timeout_returns_none_before_exit() {
        let mut child = spawn_pause();
        let pid = child.id();
        let watcher = ChildExitWatcher::new().unwrap();
        watcher.watch(pid).unwrap();

        let started = Instant::now();
        assert!(watcher
            .wait_timeout(Duration::from_millis(100))
            .unwrap()
            .is_none());
        assert!(started.elapsed() < Duration::from_secs(2));

        assert_eq!(watcher.wait().unwrap(), pid);
        let _ = child.wait();
    }
}

#[cfg(unix)]
mod wait_helper_tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn immediate_exit_returns_status() {
        let mut child = Command::new("true").spawn().expect("spawn true");
        // Allow the process to exit before entering the helper so the
        // initial `try_wait` fast path handles it without a watcher.
        std::thread::sleep(Duration::from_millis(50));

        let status = wait_child_with_timeout(&mut child, Duration::from_secs(5))
            .unwrap()
            .expect("expected exit status");
        assert!(status.success());
    }

    #[test]
    fn exit_during_wait_returns_status() {
        let mut child = Command::new("sh")
            .args(["-c", "sleep 0.1; exit 7"])
            .spawn()
            .expect("spawn sh");

        let started = Instant::now();
        let status = wait_child_with_timeout(&mut child, Duration::from_secs(5))
            .unwrap()
            .expect("expected exit status");
        assert_eq!(status.code(), Some(7));
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn timeout_returns_none_and_leaves_child_to_caller() {
        let mut child = spawn_sleep(5);

        let started = Instant::now();
        let result = wait_child_with_timeout(&mut child, Duration::from_millis(100)).unwrap();
        assert!(result.is_none());
        assert!(started.elapsed() >= Duration::from_millis(80));
        assert!(started.elapsed() < Duration::from_secs(2));

        child.kill().unwrap();
        let status = child.wait().unwrap();
        assert!(!status.success());
    }

    #[test]
    fn zero_timeout_returns_none_for_running_child() {
        let mut child = spawn_sleep(5);
        assert!(wait_child_with_timeout(&mut child, Duration::ZERO)
            .unwrap()
            .is_none());
        child.kill().unwrap();
        child.wait().unwrap();
    }
}

#[cfg(windows)]
mod wait_helper_tests {
    use super::*;

    #[test]
    fn immediate_exit_returns_status() {
        let mut child = Command::new("cmd")
            .args(["/C", "exit 0"])
            .spawn()
            .expect("spawn cmd");
        std::thread::sleep(Duration::from_millis(50));

        let status = wait_child_with_timeout(&mut child, Duration::from_secs(5))
            .unwrap()
            .expect("expected exit status");
        assert!(status.success());
    }

    #[test]
    fn exit_during_wait_returns_status() {
        let mut child = Command::new("cmd")
            .args(["/C", "ping -n 2 127.0.0.1 >nul & exit 7"])
            .spawn()
            .expect("spawn cmd");

        let status = wait_child_with_timeout(&mut child, Duration::from_secs(5))
            .unwrap()
            .expect("expected exit status");
        assert_eq!(status.code(), Some(7));
    }

    #[test]
    fn timeout_returns_none_and_leaves_child_to_caller() {
        let mut child = Command::new("ping")
            .args(["-n", "6", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn ping");

        let started = Instant::now();
        let result = wait_child_with_timeout(&mut child, Duration::from_millis(100)).unwrap();
        assert!(result.is_none());
        assert!(started.elapsed() < Duration::from_secs(2));

        child.kill().unwrap();
        let _ = child.wait();
    }
}
