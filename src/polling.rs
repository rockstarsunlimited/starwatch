use std::io;
use std::process::Child;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::Pid;

/// Polling fallback for Unix platforms without kqueue: non-reaping
/// `waitid(P_PID, ..., WEXITED | WNOHANG | WNOWAIT)` at a fixed interval.
///
/// Because `WNOWAIT` leaves the child in a waitable state,
/// [`std::process::Child::wait`] still collects the exit status, matching the
/// macOS/BSD and Windows watchers.
pub struct ChildExitWatcher {
    poll_interval: Duration,
    watched: Mutex<Vec<Pid>>,
}

impl ChildExitWatcher {
    /// Creates a watcher with the default 50 ms poll interval.
    pub fn new() -> io::Result<Self> {
        Self::with_poll_interval(Duration::from_millis(50))
    }

    /// Creates a watcher with a custom `poll_interval`.
    ///
    /// Note: this constructor is only available on Unix platforms using the
    /// polling fallback (it is not present on macOS/BSD kqueue or Windows).
    pub fn with_poll_interval(poll_interval: Duration) -> io::Result<Self> {
        Ok(Self {
            poll_interval,
            watched: Mutex::new(Vec::new()),
        })
    }

    /// Starts watching `pid` for exit (ignoring duplicates).
    ///
    /// Call immediately after spawning the child.
    pub fn watch(&self, pid: Pid) -> io::Result<()> {
        let mut watched = self.watched();
        if !watched.contains(&pid) {
            watched.push(pid);
        }
        Ok(())
    }

    /// Starts watching `child` for exit.
    pub fn watch_child(&self, child: &Child) -> io::Result<()> {
        self.watch(child.id())
    }

    /// Recovers the watched-pid list if a previous holder panicked.
    fn watched(&self) -> MutexGuard<'_, Vec<Pid>> {
        match self.watched.lock() {
            Ok(watched) => watched,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn try_check_exited(&self, pid: Pid) -> io::Result<bool> {
        loop {
            // SAFETY: `siginfo_t` is a plain C struct; zeroing it initializes `si_pid` to 0.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            // SAFETY: `info` is a valid out-pointer; `WNOWAIT` checks without reaping.
            let rc = unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                )
            };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            // SAFETY: `si_pid` is valid on Unix `siginfo_t`; non-zero means the child exited.
            let exited = unsafe { info.si_pid() } != 0;
            if exited {
                self.watched().retain(|watched| *watched != pid);
            }
            return Ok(exited);
        }
    }

    fn try_check_any(&self) -> io::Result<Option<Pid>> {
        let pids = self.watched().clone();
        for pid in pids {
            if self.try_check_exited(pid)? {
                return Ok(Some(pid));
            }
        }
        Ok(None)
    }

    /// Blocks until a watched child exits, polling at the configured interval.
    ///
    /// Returns `InvalidInput` if no children are currently watched.
    pub fn wait(&self) -> io::Result<Pid> {
        if self.watched().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "no child is being watched",
            ));
        }
        loop {
            if let Some(pid) = self.try_check_any()? {
                return Ok(pid);
            }
            std::thread::sleep(self.poll_interval);
        }
    }

    /// Waits up to `timeout` for a watched child to exit; `Ok(None)` on timeout.
    pub fn wait_timeout(&self, timeout: Duration) -> io::Result<Option<Pid>> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(pid) = self.try_check_any()? {
                return Ok(Some(pid));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(None);
            }
            std::thread::sleep(self.poll_interval.min(remaining));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_watcher_does_not_reap_a_child() {
        let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let watcher = ChildExitWatcher::new().unwrap();
        watcher.watch_child(&child).unwrap();
        assert_eq!(watcher.wait().unwrap(), child.id());
        // Non-reaping: `Child::wait` still collects the exit status.
        assert!(child.wait().unwrap().success());
    }

    #[test]
    fn empty_watcher_returns_invalid_input() {
        let watcher = ChildExitWatcher::new().unwrap();
        let err = watcher.wait().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn sub_interval_timeout_does_not_sleep_the_poll_interval() {
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("5")
            .spawn()
            .unwrap();
        let watcher = ChildExitWatcher::with_poll_interval(Duration::from_secs(1)).unwrap();
        watcher.watch_child(&child).unwrap();
        let started = Instant::now();
        let result = watcher.wait_timeout(Duration::from_millis(1));
        let elapsed = started.elapsed();
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(result.unwrap(), None);
        assert!(
            elapsed < Duration::from_millis(500),
            "overshot timeout: {elapsed:?}"
        );
    }
}
