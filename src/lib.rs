//! Wait for child-process exit, directory changes, or file changes without polling.
//!
//! # Child-process exit
//!
//! On macOS and BSDs, a kqueue `EVFILT_PROC` / `NOTE_EXIT` watcher receives
//! exit notifications from the kernel. On Windows, the watcher waits on the
//! child's process handle with `WaitForMultipleObjects`. Both cost no CPU while
//! the child is alive. Other Unix platforms fall back to non-reaping
//! `waitid(P_PID, ..., WEXITED | WNOHANG | WNOWAIT)` polling behind the same
//! API.
//!
//! ```no_run
//! use std::process::Command;
//! use std::time::Duration;
//! use starwatch::ChildExitWatcher;
//!
//! let mut child = Command::new("some-helper").spawn()?;
//! let watcher = ChildExitWatcher::new()?;
//! watcher.watch_child(&child)?;
//!
//! // One wakeup per slice instead of twenty per second.
//! while watcher.wait_timeout(Duration::from_millis(250))?.is_none() {
//!     // Check cancellation or a deadline here.
//! }
//!
//! let status = child.wait()?;
//! # Ok::<(), std::io::Error>(())
//! ```
//!
//! ```no_run
//! use std::process::Command;
//! use std::time::Duration;
//! use starwatch::wait_child_with_timeout;
//!
//! let mut child = Command::new("some-helper").spawn()?;
//! match wait_child_with_timeout(&mut child, Duration::from_secs(5))? {
//!     Some(status) => println!("exited with {status}"),
//!     None => {
//!         child.kill()?;
//!         child.wait()?;
//!     }
//! }
//! # Ok::<(), std::io::Error>(())
//! ```
//!
//! For custom event loops or cancellation checks between slices, use
//! [`ChildExitWatcher`] directly. Across all platforms, `ChildExitWatcher` does
//! **not** reap the child: [`std::process::Child::wait`] still collects the
//! exit status.
//!
//! # Directory and file watching
//!
//! [`DirWatcher`] waits for directory or single-file changes using `kqueue`
//! (`EVFILT_VNODE`) on macOS and BSDs, `inotify` on Linux, and
//! `FindFirstChangeNotificationW` with `WaitForMultipleObjects` on Windows
//! (directories only; [`DirWatcher::watch_file`] returns
//! [`std::io::ErrorKind::Unsupported`] on Windows). All three block in the
//! kernel with zero idle polling CPU and can be unblocked immediately from
//! another thread via [`DirWaker`].

use std::io;
use std::process::{Child, ExitStatus};
use std::time::{Duration, Instant};

/// A process identifier, as returned by [`std::process::Child::id`].
pub type Pid = u32;

mod dir_watch;
pub use dir_watch::{DirWaitOutcome, DirWaker, DirWatcher};

#[cfg(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
mod kqueue;
#[cfg(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
pub use kqueue::ChildExitWatcher;

#[cfg(all(
    unix,
    any(
        test,
        not(any(
            target_os = "macos",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly"
        ))
    )
))]
mod polling;
#[cfg(all(
    unix,
    not(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))
))]
pub use polling::ChildExitWatcher;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::ChildExitWatcher;

#[cfg(not(any(unix, windows)))]
compile_error!("starwatch supports Unix and Windows targets");

/// Waits up to `timeout` for `child` to exit and reaps it if it does.
///
/// Returns `Ok(Some(status))` if the child exited before `timeout` elapsed, or
/// `Ok(None)` if it is still running when the deadline expires (leaving the
/// caller to kill and reap it).
///
/// Checks [`Child::try_wait`] before creating a watcher so already-exited
/// children return immediately without allocating OS resources. If
/// [`ChildExitWatcher`] cannot be created or registered (for example due to
/// `ESRCH` when the child exits between `try_wait` and registration), this
/// falls back to sleeping in slices of at most 25 ms while re-checking
/// `try_wait`.
pub fn wait_child_with_timeout(
    child: &mut Child,
    timeout: Duration,
) -> io::Result<Option<ExitStatus>> {
    if let Some(status) = child.try_wait()? {
        return Ok(Some(status));
    }
    if timeout.is_zero() {
        return Ok(None);
    }

    let deadline = Instant::now().checked_add(timeout);
    let mut watcher = ChildExitWatcher::new().ok().and_then(|watcher| {
        watcher.watch_child(child).ok()?;
        Some(watcher)
    });

    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }

        let remaining = match deadline {
            Some(dl) => {
                let rem = dl.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    return Ok(None);
                }
                rem
            }
            None => Duration::from_secs(60),
        };

        if let Some(w) = watcher.as_ref() {
            match w.wait_timeout(remaining) {
                Ok(Some(_)) => {
                    // One-shot watches are consumed when the exit fires. Reap
                    // now; if the status is not yet observable, clear `watcher`
                    // so subsequent iterations fall back to short sleeps.
                    if let Some(status) = child.try_wait()? {
                        return Ok(Some(status));
                    }
                    watcher = None;
                    std::thread::sleep(remaining.min(Duration::from_millis(25)));
                }
                Ok(None) => {
                    // Timeout slice elapsed: the next iteration checks
                    // `try_wait()` once more and returns `Ok(None)` if the
                    // deadline has passed.
                }
                Err(_) => {
                    watcher = None;
                    std::thread::sleep(remaining.min(Duration::from_millis(25)));
                }
            }
        } else {
            std::thread::sleep(remaining.min(Duration::from_millis(25)));
        }
    }
}
