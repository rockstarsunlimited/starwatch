use std::io;
use std::process::Child;
use std::time::{Duration, Instant};

use crate::Pid;

/// Watches child processes for exit via kqueue `EVFILT_PROC` / `NOTE_EXIT`.
///
/// Zero idle CPU: the kernel delivers the exit event; no polling loop runs
/// while the child is alive.
pub struct ChildExitWatcher {
    kq: libc::c_int,
}

impl ChildExitWatcher {
    /// Creates a new kqueue with `FD_CLOEXEC` set so child processes do not inherit it.
    pub fn new() -> io::Result<Self> {
        // SAFETY: `kqueue` takes no arguments and returns a raw fd.
        let kq = unsafe { libc::kqueue() };
        if kq < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `kq` is a valid open fd; `F_SETFD` with `FD_CLOEXEC` is standard POSIX.
        let cloexec = unsafe { libc::fcntl(kq, libc::F_SETFD, libc::FD_CLOEXEC) };
        if cloexec < 0 {
            let err = io::Error::last_os_error();
            // SAFETY: `kq` is owned and must not leak on setup error.
            unsafe { libc::close(kq) };
            return Err(err);
        }
        Ok(Self { kq })
    }

    /// Starts watching `pid` for exit.
    ///
    /// Call immediately after spawning the child. Registration can fail with
    /// `ESRCH` if the process has already exited; callers must retain a safe
    /// `Child::try_wait` fallback for that race and other kqueue failures.
    pub fn watch(&self, pid: Pid) -> io::Result<()> {
        let change = libc::kevent {
            ident: pid as libc::uintptr_t,
            filter: libc::EVFILT_PROC,
            flags: libc::EV_ADD | libc::EV_ONESHOT,
            fflags: libc::NOTE_EXIT,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        // SAFETY: `change` is fully initialized; the count is passed explicitly.
        let applied = unsafe {
            libc::kevent(
                self.kq,
                &change,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        };
        if applied < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    /// Starts watching `child` for exit.
    pub fn watch_child(&self, child: &Child) -> io::Result<()> {
        self.watch(child.id())
    }

    /// Blocks until a watched process exits, returning its pid.
    ///
    /// Automatically retries if interrupted by a signal (`EINTR`).
    /// Does not reap the child: call [`std::process::Child::wait`] afterwards
    /// to collect the exit status.
    pub fn wait(&self) -> io::Result<Pid> {
        loop {
            // SAFETY: `libc::kevent` is a plain C struct; zeroing it is valid.
            let mut event: libc::kevent = unsafe { std::mem::zeroed() };
            // SAFETY: `event` is a valid out-pointer for one kevent.
            let fired = unsafe {
                libc::kevent(
                    self.kq,
                    std::ptr::null(),
                    0,
                    &mut event,
                    1,
                    std::ptr::null(),
                )
            };
            if fired < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            return Ok(event.ident as Pid);
        }
    }

    /// Waits up to `timeout` for an exit; `Ok(None)` on timeout.
    ///
    /// Automatically retries on `EINTR` with the remaining timeout.
    /// Use small slices in a loop to keep cancellation responsive without
    /// busy-polling: one wakeup per slice instead of twenty per second.
    pub fn wait_timeout(&self, timeout: Duration) -> io::Result<Option<Pid>> {
        let deadline = Instant::now() + timeout;
        let mut remaining = timeout;
        loop {
            let secs = remaining.as_secs().min(libc::time_t::MAX as u64) as libc::time_t;
            let ts = libc::timespec {
                tv_sec: secs,
                tv_nsec: remaining.subsec_nanos() as libc::c_long,
            };
            // SAFETY: `libc::kevent` is a plain C struct; zeroing it is valid.
            let mut event: libc::kevent = unsafe { std::mem::zeroed() };
            // SAFETY: `event` and `ts` are valid for the call duration.
            let fired = unsafe { libc::kevent(self.kq, std::ptr::null(), 0, &mut event, 1, &ts) };
            if fired < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    let now = Instant::now();
                    if deadline <= now {
                        return Ok(None);
                    }
                    remaining = deadline.saturating_duration_since(now);
                    continue;
                }
                return Err(err);
            }
            if fired == 0 {
                return Ok(None);
            }
            return Ok(Some(event.ident as Pid));
        }
    }
}

impl Drop for ChildExitWatcher {
    fn drop(&mut self) {
        // SAFETY: `self.kq` is an owned, open kqueue fd.
        unsafe { libc::close(self.kq) };
    }
}
