//! Wait for child-process exit or directory changes without polling.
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
//! Across all platforms, `ChildExitWatcher` does **not** reap the child:
//! [`std::process::Child::wait`] still collects the exit status.
//!
//! # Directory watching
//!
//! [`DirWatcher`] waits for directory changes using `kqueue` (`EVFILT_VNODE`)
//! on macOS and BSDs, `inotify` on Linux, and `FindFirstChangeNotificationW`
//! with `WaitForMultipleObjects` on Windows. All three block in the kernel with
//! zero idle polling CPU and can be unblocked immediately from another thread
//! via [`DirWaker`].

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
