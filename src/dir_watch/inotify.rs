use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::unix_pipe::WakePipe;
use super::DirWaitOutcome;

const FILE_WATCH_MASK: u32 = libc::IN_CLOSE_WRITE
    | libc::IN_MODIFY
    | libc::IN_ATTRIB
    | libc::IN_DELETE_SELF
    | libc::IN_MOVE_SELF;

const DIR_WATCH_MASK: u32 = FILE_WATCH_MASK
    | libc::IN_CREATE
    | libc::IN_MOVED_TO
    | libc::IN_MOVED_FROM
    | libc::IN_DELETE
    | libc::IN_ONLYDIR;

#[repr(C, align(8))]
struct AlignedBuf([u8; 4096]);

pub(crate) type Waker = WakePipe;

struct WatchedDir {
    path: PathBuf,
    wd: libc::c_int,
}

pub(crate) struct Watcher {
    inotify_fd: libc::c_int,
    wake: WakePipe,
    watched: Vec<WatchedDir>,
}

impl Watcher {
    pub(crate) fn new() -> io::Result<Self> {
        let wake = WakePipe::new()?;

        // SAFETY: `inotify_init1` takes flag bits and returns a raw fd.
        let inotify_fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if inotify_fd < 0 {
            return Err(io::Error::last_os_error());
        }

        Ok(Self {
            inotify_fd,
            wake,
            watched: Vec::new(),
        })
    }

    pub(crate) fn waker(&self) -> Waker {
        self.wake.clone()
    }

    pub(crate) fn watch(&mut self, path: &Path) -> io::Result<()> {
        self.watch_with_mask(path, DIR_WATCH_MASK)
    }

    pub(crate) fn watch_file(&mut self, path: &Path) -> io::Result<()> {
        if !std::fs::metadata(path)?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path is not a regular file",
            ));
        }
        self.watch_with_mask(path, FILE_WATCH_MASK)
    }

    fn watch_with_mask(&mut self, path: &Path, mask: u32) -> io::Result<()> {
        if self.watched.iter().any(|entry| entry.path == path) {
            return Ok(());
        }

        let c_path = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL byte"))?;

        // SAFETY: `self.inotify_fd` is open and `c_path` is NUL-terminated.
        let wd = unsafe { libc::inotify_add_watch(self.inotify_fd, c_path.as_ptr(), mask) };
        if wd < 0 {
            return Err(io::Error::last_os_error());
        }

        // If another alias path resolved to an already-watched inode, avoid
        // duplicating the watch descriptor entry.
        if !self.watched.iter().any(|entry| entry.wd == wd) {
            self.watched.push(WatchedDir {
                path: path.to_path_buf(),
                wd,
            });
        }
        Ok(())
    }

    pub(crate) fn unwatch(&mut self, path: &Path) -> io::Result<()> {
        let pos = self
            .watched
            .iter()
            .position(|entry| entry.path == path)
            .or_else(|| {
                let target = std::fs::canonicalize(path).ok()?;
                self.watched.iter().position(|entry| {
                    std::fs::canonicalize(&entry.path).ok().as_ref() == Some(&target)
                })
            });
        if let Some(pos) = pos {
            let entry = self.watched.remove(pos);
            // SAFETY: `self.inotify_fd` is open; `EINVAL` means the kernel
            // already removed the watch (for example after `IN_DELETE_SELF`).
            let rc = unsafe { libc::inotify_rm_watch(self.inotify_fd, entry.wd) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EINVAL) {
                    return Err(err);
                }
            }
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

        loop {
            let timeout_ms: libc::c_int = match remaining {
                None => -1,
                Some(rem) => {
                    let millis = rem.as_millis();
                    if rem.is_zero() {
                        0
                    } else if millis == 0 {
                        // Avoid busy-spinning on a sub-millisecond remainder.
                        1
                    } else {
                        millis.min(libc::c_int::MAX as u128) as libc::c_int
                    }
                }
            };

            let mut fds = [
                libc::pollfd {
                    fd: self.wake.read_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.inotify_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];

            // SAFETY: `fds` is a valid slice of two `pollfd` entries.
            let ready =
                unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
            if ready < 0 {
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

            if ready == 0 {
                return Ok(DirWaitOutcome::Timeout);
            }

            let wake_ready = fds[0].revents & libc::POLLIN != 0;
            let inotify_ready = fds[1].revents & libc::POLLIN != 0;

            let mut changed = Vec::new();
            if inotify_ready {
                self.drain_inotify(&mut changed)?;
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

    fn drain_inotify(&mut self, changed: &mut Vec<PathBuf>) -> io::Result<()> {
        let mut buf = AlignedBuf([0u8; 4096]);
        let header_size = std::mem::size_of::<libc::inotify_event>();
        let mut ignored = Vec::new();

        loop {
            // SAFETY: `self.inotify_fd` is non-blocking and open; `buf` is valid.
            let read =
                unsafe { libc::read(self.inotify_fd, buf.0.as_mut_ptr().cast(), buf.0.len()) };
            if read < 0 {
                let err = io::Error::last_os_error();
                match err.kind() {
                    io::ErrorKind::Interrupted => continue,
                    io::ErrorKind::WouldBlock => break,
                    _ => return Err(err),
                }
            }
            if read == 0 {
                break;
            }

            let len = read as usize;
            let mut offset = 0usize;
            while offset + header_size <= len {
                // SAFETY: `offset + header_size <= len` and `read_unaligned`
                // handles any alignment within the inotify buffer.
                let event: libc::inotify_event =
                    unsafe { std::ptr::read_unaligned(buf.0.as_ptr().add(offset).cast()) };
                let Some(next_offset) = offset
                    .checked_add(header_size)
                    .and_then(|v| v.checked_add(event.len as usize))
                else {
                    break;
                };
                if next_offset > len {
                    break;
                }
                offset = next_offset;

                if event.mask & libc::IN_Q_OVERFLOW != 0 {
                    for entry in &self.watched {
                        if !changed.contains(&entry.path) {
                            changed.push(entry.path.clone());
                        }
                    }
                    continue;
                }

                if let Some(entry) = self.watched.iter().find(|e| e.wd == event.wd) {
                    if !changed.contains(&entry.path) {
                        changed.push(entry.path.clone());
                    }
                }
                if event.mask & libc::IN_IGNORED != 0 {
                    ignored.push(event.wd);
                }
            }
        }

        if !ignored.is_empty() {
            self.watched.retain(|entry| !ignored.contains(&entry.wd));
        }

        Ok(())
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.wake.mark_closed();
        // SAFETY: `self.inotify_fd` is owned; closing it removes all watches.
        unsafe { libc::close(self.inotify_fd) };
    }
}
