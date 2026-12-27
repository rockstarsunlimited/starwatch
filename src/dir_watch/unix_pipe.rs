use std::fmt;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

struct PipeInner {
    read_fd: libc::c_int,
    write_fd: libc::c_int,
    closed: AtomicBool,
}

impl Drop for PipeInner {
    fn drop(&mut self) {
        // SAFETY: `PipeInner` exclusively owns both fds and closes each once
        // after both `DirWatcher` and every `DirWaker` have been dropped.
        unsafe {
            libc::close(self.read_fd);
            libc::close(self.write_fd);
        }
    }
}

/// Non-blocking, close-on-exec self-pipe shared between a `DirWatcher` and its
/// `DirWaker` handles.
///
/// Both ends remain open until the last `WakePipe` clone drops, so calling
/// `wake` concurrently with or after `DirWatcher::drop` never hits `EBADF` or
/// `SIGPIPE`.
#[derive(Clone)]
pub(crate) struct WakePipe {
    inner: Arc<PipeInner>,
}

impl fmt::Debug for WakePipe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WakePipe").finish_non_exhaustive()
    }
}

impl WakePipe {
    pub(crate) fn new() -> io::Result<Self> {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: `fds` points to a valid two-element array.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let read_fd = fds[0];
        let write_fd = fds[1];

        if let Err(err) = configure_fd(read_fd).and_then(|()| configure_fd(write_fd)) {
            // SAFETY: both fds were just created and must not leak on error.
            unsafe {
                libc::close(read_fd);
                libc::close(write_fd);
            }
            return Err(err);
        }

        Ok(Self {
            inner: Arc::new(PipeInner {
                read_fd,
                write_fd,
                closed: AtomicBool::new(false),
            }),
        })
    }

    pub(crate) fn read_fd(&self) -> libc::c_int {
        self.inner.read_fd
    }

    pub(crate) fn wake(&self) -> io::Result<()> {
        if self.inner.closed.load(Ordering::Acquire) {
            return Ok(());
        }
        let byte: u8 = 1;
        loop {
            // SAFETY: `self.inner.write_fd` remains open while `self.inner` is
            // alive, and `byte` is a valid 1-byte buffer.
            let written =
                unsafe { libc::write(self.inner.write_fd, (&byte as *const u8).cast(), 1) };
            if written == 1 {
                return Ok(());
            }
            if written < 0 {
                let err = io::Error::last_os_error();
                match err.kind() {
                    io::ErrorKind::Interrupted => continue,
                    // Pipe buffer is full, so a wake byte is already pending.
                    io::ErrorKind::WouldBlock => return Ok(()),
                    _ => return Err(err),
                }
            }
            return Ok(());
        }
    }

    pub(crate) fn drain(&self) {
        let mut buf = [0u8; 64];
        loop {
            // SAFETY: `self.inner.read_fd` is valid and `buf` is writable.
            let read =
                unsafe { libc::read(self.inner.read_fd, buf.as_mut_ptr().cast(), buf.len()) };
            if read <= 0 {
                if read < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                }
                return;
            }
        }
    }

    pub(crate) fn mark_closed(&self) {
        self.inner.closed.store(true, Ordering::Release);
    }
}

fn configure_fd(fd: libc::c_int) -> io::Result<()> {
    // SAFETY: `fd` is a valid open pipe descriptor.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a valid open pipe descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL, 0) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: preserving existing status flags while setting `O_NONBLOCK`.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
