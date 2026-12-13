use std::io;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::Pid;

/// Polling fallback for platforms without kqueue: `waitpid(WNOHANG)` at a
/// fixed interval. Same API as the macOS implementation; only works for
/// children of the current process.
///
/// The child is reaped when its exit is detected, so a later `Child::wait`
/// reports `ECHILD`. Use [`Self::wait`] or [`Self::wait_timeout`] as the
/// child's single reaper on these platforms.
pub struct ChildExitWatcher {
    poll_interval: Duration,
    watched: Mutex<Vec<Pid>>,
}

impl ChildExitWatcher {
    /// Creates a watcher with the default 50 ms poll interval.
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            poll_interval: Duration::from_millis(50),
            watched: Mutex::new(Vec::new()),
        })
    }

    /// Starts watching `pid` for exit.
    ///
    /// Call immediately after spawning the child.
    pub fn watch(&self, pid: Pid) -> io::Result<()> {
        self.watched().push(pid);
        Ok(())
    }

    /// Recovers the watched-pid list if a previous holder panicked.
    fn watched(&self) -> MutexGuard<'_, Vec<Pid>> {
        match self.watched.lock() {
            Ok(watched) => watched,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn try_reap(&self, pid: Pid) -> io::Result<bool> {
        let mut status: libc::c_int = 0;
        let native_pid = pid as libc::pid_t;
        // SAFETY: `status` is a valid out-pointer; `pid` must be a child of
        // this process for `waitpid` to observe it.
        let reaped = unsafe { libc::waitpid(native_pid, &mut status, libc::WNOHANG) };
        match reaped {
            reaped if reaped == native_pid => {
                self.watched().retain(|watched| *watched != pid);
                Ok(true)
            }
            0 => Ok(false),
            reaped if reaped < 0 => Err(io::Error::last_os_error()),
            _ => Ok(false),
        }
    }

    fn try_reap_any(&self) -> io::Result<Option<Pid>> {
        // Release the lock before `try_reap` takes it again to drop the reaped pid.
        let pids = self.watched().clone();
        for pid in pids {
            if self.try_reap(pid)? {
                return Ok(Some(pid));
            }
        }
        Ok(None)
    }

    /// Blocks until a watched child exits, polling at the configured interval.
    pub fn wait(&self) -> io::Result<Pid> {
        loop {
            if let Some(pid) = self.try_reap_any()? {
                return Ok(pid);
            }
            std::thread::sleep(self.poll_interval);
        }
    }

    /// Waits up to `timeout` for a watched child to exit; `Ok(None)` on timeout.
    pub fn wait_timeout(&self, timeout: Duration) -> io::Result<Option<Pid>> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(pid) = self.try_reap_any()? {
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
    fn default_watcher_reaps_a_child() {
        let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let watcher = ChildExitWatcher::new().unwrap();
        watcher.watch(child.id()).unwrap();
        assert_eq!(watcher.wait().unwrap(), child.id());
        // The polling fallback reaps the child itself; `Child::wait` reports ECHILD.
        assert!(child.wait().is_err());
    }

    #[test]
    fn sub_interval_timeout_does_not_sleep_the_poll_interval() {
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("5")
            .spawn()
            .unwrap();
        let watcher = ChildExitWatcher {
            poll_interval: Duration::from_secs(1),
            watched: Mutex::new(vec![child.id()]),
        };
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
