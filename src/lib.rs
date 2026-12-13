//! Wait for a child process to exit without polling for it.
//!
//! On macOS a kqueue `EVFILT_PROC` / `NOTE_EXIT` watcher receives exit
//! notifications from the kernel. On Windows the watcher waits on the child's
//! process handle with `WaitForMultipleObjects`. Both cost no CPU while the
//! child is alive. Other Unix platforms fall back to `waitpid(WNOHANG)` at a
//! fixed interval behind the same API.
//!
//! ```no_run
//! use std::process::Command;
//! use std::time::Duration;
//! use starwatch::ChildExitWatcher;
//!
//! let mut child = Command::new("some-helper").spawn()?;
//! let watcher = ChildExitWatcher::new()?;
//! watcher.watch(child.id())?;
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
//! The macOS and Windows watchers do not reap the child: `Child::wait` still
//! collects the exit status. The polling fallback detects exit with `waitpid`,
//! so it reaps the child itself and `Child::wait` reports `ECHILD` on those
//! platforms.

/// A process identifier, as returned by [`std::process::Child::id`].
pub type Pid = u32;

#[cfg(target_os = "macos")]
mod kqueue;
#[cfg(target_os = "macos")]
pub use kqueue::ChildExitWatcher;

#[cfg(all(unix, any(test, not(target_os = "macos"))))]
mod polling;
#[cfg(all(unix, not(target_os = "macos")))]
pub use polling::ChildExitWatcher;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::ChildExitWatcher;

#[cfg(not(any(unix, windows)))]
compile_error!("starwatch supports Unix and Windows targets");
