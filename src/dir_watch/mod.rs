//! OS-native, zero-polling directory change watcher.
//!
//! Uses `kqueue` (`EVFILT_VNODE`) on macOS and BSDs, `inotify` on Linux, and
//! `FindFirstChangeNotificationW` with `WaitForMultipleObjects` on Windows.
//! Other platforms return [`io::ErrorKind::Unsupported`].

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly",
    target_os = "linux"
))]
mod unix_pipe;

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
use kqueue as imp;

#[cfg(target_os = "linux")]
mod inotify;
#[cfg(target_os = "linux")]
use inotify as imp;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as imp;

#[cfg(not(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly",
    target_os = "linux",
    windows
)))]
mod unsupported;
#[cfg(not(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly",
    target_os = "linux",
    windows
)))]
use unsupported as imp;

/// Outcome of waiting on a [`DirWatcher`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirWaitOutcome {
    /// One or more watched directories or files reported a change.
    ///
    /// Each path is guaranteed to be the exact [`PathBuf`] passed to
    /// [`DirWatcher::watch`] or [`DirWatcher::watch_file`] (never silently
    /// canonicalised), and never a child entry name, keeping behaviour uniform
    /// across `kqueue`, `inotify`, and Windows change notifications. Repeated
    /// hits for the same path within a single wait call are deduplicated.
    Events(Vec<PathBuf>),
    /// Unblocked by [`DirWaker::wake`].
    Woken,
    /// The timeout elapsed without a directory event or wake signal.
    Timeout,
}

/// Thread-safe handle that unblocks a waiting [`DirWatcher`].
///
/// Clone and send across threads to interrupt [`DirWatcher::wait`] or
/// [`DirWatcher::wait_timeout`] immediately on configuration changes or
/// shutdown.
#[derive(Clone, Debug)]
pub struct DirWaker {
    inner: imp::Waker,
}

impl DirWaker {
    /// Signals the associated [`DirWatcher`] to unblock.
    ///
    /// Multiple wakes before the next wait call may coalesce into a single
    /// [`DirWaitOutcome::Woken`]. Calling `wake` after the [`DirWatcher`] has
    /// been dropped is a no-op and returns `Ok(())`.
    pub fn wake(&self) -> io::Result<()> {
        self.inner.wake()
    }
}

/// Watches one or more directories (or individual files on Unix) for changes
/// using OS-native kernel APIs.
///
/// Idle waits block in the kernel with zero polling CPU:
///
/// - **macOS / BSD:** `kqueue` with `EVFILT_VNODE` (`EV_CLEAR`) and a self-pipe
///   for wakeups. On macOS directories and files are opened with `O_EVTONLY` so
///   open watch descriptors do not prevent volume unmount. If a watched path is
///   deleted or renamed, the final event is delivered and the watch is dropped.
/// - **Linux:** `inotify` combined with `poll` and a self-pipe for wakeups.
///   Symlink aliases resolving to an already-watched inode share a single watch
///   descriptor keeping the originally registered path. If a watched path is
///   removed, the final event is delivered and the watch is dropped on
///   `IN_IGNORED`.
/// - **Windows:** `FindFirstChangeNotificationW` combined with
///   `WaitForMultipleObjects` and an auto-reset event (up to 63 watched
///   directories; 1 slot of 64 is reserved for the wake event). Concurrently
///   signalled directories are drained without blocking so higher-index entries
///   cannot starve. Note that the OS handle prevents deleting a directory until
///   it is unwatched, and single-file watching via [`Self::watch_file`] returns
///   [`io::ErrorKind::Unsupported`].
///
/// Watches are non-recursive and report the exact [`PathBuf`] values supplied
/// to [`Self::watch`] or [`Self::watch_file`] (never silently canonicalised)
/// rather than child filenames. If a filesystem event and a [`DirWaker::wake`]
/// signal occur concurrently, both are delivered across consecutive wait calls
/// without losing either.
///
/// Network filesystems such as SMB and NFS may not deliver all remote changes
/// through kernel notification APIs (notably macOS `EVFILT_VNODE`).
///
/// ```no_run
/// use std::path::Path;
/// use std::time::Duration;
/// use starwatch::{DirWaitOutcome, DirWatcher};
///
/// let mut watcher = DirWatcher::new()?;
/// let waker = watcher.waker();
/// watcher.watch(Path::new("/tmp"))?;
///
/// match watcher.wait_timeout(Duration::from_millis(250))? {
///     DirWaitOutcome::Events(dirs) => println!("changed: {dirs:?}"),
///     DirWaitOutcome::Woken => println!("woken"),
///     DirWaitOutcome::Timeout => println!("idle"),
/// }
/// drop(waker);
/// # Ok::<(), std::io::Error>(())
/// ```
pub struct DirWatcher {
    inner: imp::Watcher,
}

impl DirWatcher {
    /// Creates a new directory watcher with no directories registered.
    ///
    /// Returns [`io::ErrorKind::Unsupported`] on platforms without a native
    /// backend.
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            inner: imp::Watcher::new()?,
        })
    }

    /// Returns a cloneable, thread-safe handle that unblocks `wait` and
    /// `wait_timeout`.
    pub fn waker(&self) -> DirWaker {
        DirWaker {
            inner: self.inner.waker(),
        }
    }

    /// Starts watching `path` for directory changes.
    ///
    /// Events reported for this watch echo back the exact [`PathBuf`] supplied
    /// here (never silently canonicalised).
    ///
    /// Idempotent when `path` is already watched. Returns an error if `path`
    /// does not exist, is not a directory, or (on Windows) exceeds the 63
    /// directory wait-object limit.
    pub fn watch(&mut self, path: &Path) -> io::Result<()> {
        self.inner.watch(path)
    }

    /// Starts watching a single regular file at `path` for changes.
    ///
    /// Events reported for this watch echo back the exact [`PathBuf`] supplied
    /// here (never silently canonicalised). On macOS/BSD (`kqueue`), deleting
    /// or renaming the file emits a final event and drops the watch; on Linux
    /// (`inotify`), the watch is dropped on `IN_IGNORED`.
    ///
    /// Idempotent when `path` is already watched. Returns an error if `path`
    /// does not exist or is not a regular file (such as a directory). Returns
    /// [`io::ErrorKind::Unsupported`] on Windows because
    /// `FindFirstChangeNotificationW` does not watch individual files.
    pub fn watch_file(&mut self, path: &Path) -> io::Result<()> {
        self.inner.watch_file(path)
    }

    /// Stops watching `path` (whether directory or file) and releases its OS
    /// watch handle.
    ///
    /// Does nothing if `path` is not currently watched.
    pub fn unwatch(&mut self, path: &Path) -> io::Result<()> {
        self.inner.unwatch(path)
    }

    /// Returns the paths (directories and files) currently watched by this
    /// watcher, using the exact [`PathBuf`] values supplied to [`Self::watch`]
    /// and [`Self::watch_file`].
    pub fn watched_paths(&self) -> Vec<PathBuf> {
        self.inner.watched_paths()
    }

    /// Blocks until a watched directory changes or [`DirWaker::wake`] is
    /// called.
    ///
    /// Automatically retries on `EINTR` on Unix platforms.
    pub fn wait(&mut self) -> io::Result<DirWaitOutcome> {
        self.inner.wait()
    }

    /// Waits up to `timeout` for a watched directory change or
    /// [`DirWaker::wake`].
    ///
    /// Returns [`DirWaitOutcome::Timeout`] when the deadline expires.
    /// Automatically retries on `EINTR` on Unix platforms using the remaining
    /// timeout.
    pub fn wait_timeout(&mut self, timeout: Duration) -> io::Result<DirWaitOutcome> {
        self.inner.wait_timeout(timeout)
    }
}
