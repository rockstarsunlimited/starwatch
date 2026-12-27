use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::unix_pipe::WakePipe;
use super::DirWaitOutcome;

const VNODE_EVENTS: u32 = libc::NOTE_WRITE
    | libc::NOTE_RENAME
    | libc::NOTE_EXTEND
    | libc::NOTE_ATTRIB
    | libc::NOTE_DELETE
    | libc::NOTE_LINK;

const EVENT_BATCH_SIZE: usize = 64;

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "tvos",
    target_os = "watchos"
))]
const DIR_OPEN_FLAGS: libc::c_int = libc::O_EVTONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "tvos",
    target_os = "watchos"
))]
const FILE_OPEN_FLAGS: libc::c_int = libc::O_EVTONLY | libc::O_CLOEXEC;

#[cfg(not(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "tvos",
    target_os = "watchos"
)))]
const DIR_OPEN_FLAGS: libc::c_int = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
#[cfg(not(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "tvos",
    target_os = "watchos"
)))]
const FILE_OPEN_FLAGS: libc::c_int = libc::O_RDONLY | libc::O_CLOEXEC;

pub(crate) type Waker = WakePipe;

struct WatchedDir {
    path: PathBuf,
    fd: libc::c_int,
}

impl Drop for WatchedDir {
    fn drop(&mut self) {
        // SAFETY: `WatchedDir` exclusively owns `self.fd`. Closing it also
        // removes its registered `EVFILT_VNODE` filter from the kqueue.
        unsafe { libc::close(self.fd) };
    }
}

pub(crate) struct Watcher {
    kq: libc::c_int,
    wake: WakePipe,
    watched: Vec<WatchedDir>,
}

impl Watcher {
    pub(crate) fn new() -> io::Result<Self> {
        let wake = WakePipe::new()?;

        // SAFETY: `kqueue` takes no arguments and returns a raw fd.
        let kq = unsafe { libc::kqueue() };
        if kq < 0 {
            return Err(io::Error::last_os_error());
        }

        let setup = (|| -> io::Result<()> {
            // SAFETY: `kq` is a valid open fd; `FD_CLOEXEC` is standard POSIX.
            if unsafe { libc::fcntl(kq, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
                return Err(io::Error::last_os_error());
            }
            // Level-triggered `EVFILT_READ` keeps unread wake bytes signalled
            // when a directory event and a wake arrive in the same batch.
            let change = libc::kevent {
                ident: wake.read_fd() as libc::uintptr_t,
                filter: libc::EVFILT_READ,
                flags: libc::EV_ADD,
                fflags: 0,
                data: 0,
                udata: std::ptr::null_mut(),
            };
            // SAFETY: `change` is fully initialized and count is 1.
            if unsafe { libc::kevent(kq, &change, 1, std::ptr::null_mut(), 0, std::ptr::null()) }
                < 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        })();

        if let Err(err) = setup {
            // SAFETY: `kq` is owned and must not leak on setup error.
            unsafe { libc::close(kq) };
            return Err(err);
        }

        Ok(Self {
            kq,
            wake,
            watched: Vec::new(),
        })
    }

    pub(crate) fn waker(&self) -> Waker {
        self.wake.clone()
    }

    pub(crate) fn watch(&mut self, path: &Path) -> io::Result<()> {
        self.watch_with_flags(path, DIR_OPEN_FLAGS)
    }

    pub(crate) fn watch_file(&mut self, path: &Path) -> io::Result<()> {
        if !std::fs::metadata(path)?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path is not a regular file",
            ));
        }
        self.watch_with_flags(path, FILE_OPEN_FLAGS)
    }

    fn watch_with_flags(&mut self, path: &Path, open_flags: libc::c_int) -> io::Result<()> {
        if self.watched.iter().any(|entry| entry.path == path) {
            return Ok(());
        }

        let c_path = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL byte"))?;

        // SAFETY: `c_path` is a valid NUL-terminated string.
        let fd = unsafe { libc::open(c_path.as_ptr(), open_flags) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let entry = WatchedDir {
            path: path.to_path_buf(),
            fd,
        };

        let change = libc::kevent {
            ident: entry.fd as libc::uintptr_t,
            filter: libc::EVFILT_VNODE,
            flags: libc::EV_ADD | libc::EV_CLEAR,
            fflags: VNODE_EVENTS,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        // SAFETY: `change` is fully initialized and count is 1.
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
            return Err(io::Error::last_os_error());
        }

        self.watched.push(entry);
        Ok(())
    }

    pub(crate) fn unwatch(&mut self, path: &Path) -> io::Result<()> {
        if let Some(pos) = self.watched.iter().position(|entry| entry.path == path) {
            // Removing drops `WatchedDir`, closing the fd and unregistering the filter.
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
        let mut remaining = timeout;
        let wake_ident = self.wake.read_fd() as libc::uintptr_t;

        loop {
            let ts = remaining.map(|rem| {
                let secs = rem.as_secs().min(libc::time_t::MAX as u64) as libc::time_t;
                libc::timespec {
                    tv_sec: secs,
                    tv_nsec: rem.subsec_nanos() as libc::c_long,
                }
            });
            let ts_ptr = match ts.as_ref() {
                Some(spec) => spec as *const libc::timespec,
                None => std::ptr::null(),
            };

            // SAFETY: `libc::kevent` is a plain C struct; zeroing it is valid.
            let mut events: [libc::kevent; EVENT_BATCH_SIZE] = unsafe { std::mem::zeroed() };
            // SAFETY: `events` and `ts_ptr` are valid for the duration of the call.
            let count = unsafe {
                libc::kevent(
                    self.kq,
                    std::ptr::null(),
                    0,
                    events.as_mut_ptr(),
                    events.len() as libc::c_int,
                    ts_ptr,
                )
            };

            if count < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    if let Some(dl) = deadline {
                        let now = Instant::now();
                        if dl <= now {
                            return Ok(DirWaitOutcome::Timeout);
                        }
                        remaining = Some(dl.saturating_duration_since(now));
                    }
                    continue;
                }
                return Err(err);
            }

            if count == 0 {
                return Ok(DirWaitOutcome::Timeout);
            }

            let mut wake_ready = false;
            let mut changed = Vec::new();
            let mut invalidated = Vec::new();
            for event in &events[..count as usize] {
                if event.filter == libc::EVFILT_READ && event.ident == wake_ident {
                    wake_ready = true;
                } else if event.filter == libc::EVFILT_VNODE {
                    let fd = event.ident as libc::c_int;
                    if let Some(entry) = self.watched.iter().find(|e| e.fd == fd) {
                        if !changed.contains(&entry.path) {
                            changed.push(entry.path.clone());
                        }
                    }
                    if event.fflags & (libc::NOTE_DELETE | libc::NOTE_RENAME) != 0
                        && !invalidated.contains(&fd)
                    {
                        invalidated.push(fd);
                    }
                }
            }

            if !invalidated.is_empty() {
                // Dropping invalidated entries closes their fds so stale unlinked
                // or moved inodes do not remain reported in `watched_paths()`.
                self.watched
                    .retain(|entry| !invalidated.contains(&entry.fd));
            }

            if !changed.is_empty() {
                // Leave any unread wake bytes in the pipe so the next wait
                // immediately returns `Woken` without losing either signal.
                return Ok(DirWaitOutcome::Events(changed));
            }
            if wake_ready {
                self.wake.drain();
                return Ok(DirWaitOutcome::Woken);
            }
            if let Some(dl) = deadline {
                let now = Instant::now();
                if dl <= now {
                    return Ok(DirWaitOutcome::Timeout);
                }
                remaining = Some(dl.saturating_duration_since(now));
            }
        }
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.wake.mark_closed();
        self.watched.clear();
        // SAFETY: `self.kq` is an owned, open kqueue fd.
        unsafe { libc::close(self.kq) };
    }
}
