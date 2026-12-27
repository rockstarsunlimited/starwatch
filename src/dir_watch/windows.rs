use std::fmt;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, HANDLE, INVALID_HANDLE_VALUE, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    FindCloseChangeNotification, FindFirstChangeNotificationW, FindNextChangeNotification,
    FILE_NOTIFY_CHANGE_ATTRIBUTES, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
    FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, SetEvent, WaitForMultipleObjects, WaitForSingleObject, INFINITE,
};

use super::DirWaitOutcome;

/// Maximum directory handles (reserving 1 slot of 64 for the internal wake event).
const MAX_WAIT_DIRS: usize = 63;

const NOTIFY_FILTER: u32 = FILE_NOTIFY_CHANGE_FILE_NAME
    | FILE_NOTIFY_CHANGE_DIR_NAME
    | FILE_NOTIFY_CHANGE_ATTRIBUTES
    | FILE_NOTIFY_CHANGE_SIZE
    | FILE_NOTIFY_CHANGE_LAST_WRITE;

struct OwnedEvent(HANDLE);

// SAFETY: Windows event handles are kernel object references not tied to the
// creating thread.
unsafe impl Send for OwnedEvent {}
unsafe impl Sync for OwnedEvent {}

impl Drop for OwnedEvent {
    fn drop(&mut self) {
        // SAFETY: `OwnedEvent` owns this handle exclusively and closes it once.
        unsafe { CloseHandle(self.0) };
    }
}

struct OwnedChangeHandle(HANDLE);

// SAFETY: Windows change-notification handles are kernel object references not
// tied to the creating thread.
unsafe impl Send for OwnedChangeHandle {}
unsafe impl Sync for OwnedChangeHandle {}

impl Drop for OwnedChangeHandle {
    fn drop(&mut self) {
        // SAFETY: change-notification handles must be closed with
        // `FindCloseChangeNotification`.
        unsafe { FindCloseChangeNotification(self.0) };
    }
}

#[derive(Clone)]
pub(crate) struct Waker {
    event: Arc<OwnedEvent>,
}

impl fmt::Debug for Waker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Waker").finish_non_exhaustive()
    }
}

impl Waker {
    pub(crate) fn wake(&self) -> io::Result<()> {
        // SAFETY: `self.event` remains open while `Arc<OwnedEvent>` is alive.
        if unsafe { SetEvent(self.event.0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

struct WatchedDir {
    path: PathBuf,
    handle: OwnedChangeHandle,
}

pub(crate) struct Watcher {
    wake_event: Arc<OwnedEvent>,
    watched: Vec<WatchedDir>,
}

impl Watcher {
    pub(crate) fn new() -> io::Result<Self> {
        // Auto-reset event initially non-signalled.
        // SAFETY: null security attributes and name are valid defaults.
        let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            wake_event: Arc::new(OwnedEvent(event)),
            watched: Vec::new(),
        })
    }

    pub(crate) fn waker(&self) -> Waker {
        Waker {
            event: Arc::clone(&self.wake_event),
        }
    }

    pub(crate) fn watch(&mut self, path: &Path) -> io::Result<()> {
        if self.watched.iter().any(|entry| entry.path == path) {
            return Ok(());
        }
        if self.watched.len() >= MAX_WAIT_DIRS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("starwatch can watch at most {MAX_WAIT_DIRS} directories at once"),
            ));
        }

        let meta = std::fs::metadata(path)?;
        if !meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path is not a directory",
            ));
        }

        let mut wide = Vec::new();
        for unit in path.as_os_str().encode_wide() {
            if unit == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "path contains NUL unit",
                ));
            }
            wide.push(unit);
        }
        wide.push(0);

        // SAFETY: `wide` is NUL-terminated UTF-16 and `bWatchSubtree` is 0 (non-recursive).
        let handle = unsafe { FindFirstChangeNotificationW(wide.as_ptr(), 0, NOTIFY_FILTER) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }

        self.watched.push(WatchedDir {
            path: path.to_path_buf(),
            handle: OwnedChangeHandle(handle),
        });
        Ok(())
    }

    pub(crate) fn watch_file(&mut self, _path: &Path) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "single-file watching is not supported on Windows",
        ))
    }

    pub(crate) fn unwatch(&mut self, path: &Path) -> io::Result<()> {
        if let Some(pos) = self.watched.iter().position(|entry| entry.path == path) {
            // Removing drops `OwnedChangeHandle`, calling `FindCloseChangeNotification`.
            self.watched.remove(pos);
        }
        Ok(())
    }

    pub(crate) fn watched_paths(&self) -> Vec<PathBuf> {
        self.watched
            .iter()
            .map(|entry| entry.path.clone())
            .collect()
    }

    pub(crate) fn wait(&mut self) -> io::Result<DirWaitOutcome> {
        self.wait_inner(None)
    }

    pub(crate) fn wait_timeout(&mut self, timeout: Duration) -> io::Result<DirWaitOutcome> {
        self.wait_inner(Some(timeout))
    }

    fn wait_inner(&mut self, timeout: Option<Duration>) -> io::Result<DirWaitOutcome> {
        let deadline = timeout.map(|d| Instant::now() + d);

        let mut handles: Vec<HANDLE> = Vec::with_capacity(self.watched.len() + 1);
        handles.push(self.wake_event.0);
        for entry in &self.watched {
            handles.push(entry.handle.0);
        }

        loop {
            let (timeout_ms, partial_slice) = match deadline {
                None => (INFINITE, false),
                Some(dl) => {
                    let remaining = dl.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        (0, false)
                    } else {
                        let millis = remaining.as_millis();
                        let max_finite = (INFINITE - 1) as u128;
                        if millis > max_finite {
                            (INFINITE - 1, true)
                        } else if millis == 0 {
                            (1, false)
                        } else {
                            (millis as u32, false)
                        }
                    }
                }
            };

            // SAFETY: `self.wake_event` and every `OwnedChangeHandle` in
            // `self.watched` remain alive for the entire call.
            let status = unsafe {
                WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), 0, timeout_ms)
            };

            if status == WAIT_TIMEOUT {
                if partial_slice {
                    continue;
                }
                return Ok(DirWaitOutcome::Timeout);
            }
            if status == WAIT_FAILED {
                return Err(io::Error::last_os_error());
            }

            let index = status.wrapping_sub(WAIT_OBJECT_0) as usize;
            if index == 0 {
                // Auto-reset event is already cleared; any concurrently
                // signalled directory handle stays signalled for the next call.
                return Ok(DirWaitOutcome::Woken);
            }

            if let Some(first_dir) = index.checked_sub(1) {
                if first_dir < self.watched.len() {
                    let mut changed = Vec::new();
                    // Start at the handle WaitForMultipleObjects returned, then
                    // drain any other concurrently signalled directories with a
                    // zero-timeout check so higher-index entries cannot starve.
                    let first_entry = &self.watched[first_dir];
                    // SAFETY: `first_entry.handle.0` is an active change-notification handle.
                    if unsafe { FindNextChangeNotification(first_entry.handle.0) } == 0 {
                        return Err(io::Error::last_os_error());
                    }
                    changed.push(first_entry.path.clone());

                    for (pos, entry) in self.watched.iter().enumerate() {
                        if pos == first_dir {
                            continue;
                        }
                        // SAFETY: `entry.handle.0` is an active change-notification handle.
                        let ready = unsafe { WaitForSingleObject(entry.handle.0, 0) };
                        if ready == WAIT_OBJECT_0 {
                            // SAFETY: `entry.handle.0` is an active change-notification handle.
                            if unsafe { FindNextChangeNotification(entry.handle.0) } == 0 {
                                return Err(io::Error::last_os_error());
                            }
                            changed.push(entry.path.clone());
                        } else if ready == WAIT_FAILED {
                            return Err(io::Error::last_os_error());
                        }
                    }
                    return Ok(DirWaitOutcome::Events(changed));
                }
            }

            return Err(io::Error::other(format!(
                "WaitForMultipleObjects returned unexpected status {status}"
            )));
        }
    }
}
