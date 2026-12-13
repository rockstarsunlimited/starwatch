use std::io;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    CloseHandle, HANDLE, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, WaitForMultipleObjects, INFINITE, PROCESS_SYNCHRONIZE,
};

use crate::Pid;

/// The maximum number of handles `WaitForMultipleObjects` accepts.
const MAX_WAIT_OBJECTS: u32 = 64;

/// Owns a process handle opened for exit notification.
struct ProcessHandle(HANDLE);

// SAFETY: a Windows process handle is a kernel object reference. It is not tied
// to the thread that opened it, and `WaitForMultipleObjects` and `CloseHandle`
// are safe to call from any thread.
unsafe impl Send for ProcessHandle {}

impl Drop for ProcessHandle {
    fn drop(&mut self) {
        // SAFETY: this watcher owns the handle returned by `OpenProcess` and
        // closes it exactly once.
        unsafe { CloseHandle(self.0) };
    }
}

/// Watches child processes for exit via their waitable process handles.
///
/// `WaitForMultipleObjects` blocks in the kernel, so an idle wait costs no CPU.
/// The watcher does not reap the child: [`std::process::Child::wait`] still
/// returns the exit status.
pub struct ChildExitWatcher {
    watched: Mutex<Vec<(Pid, ProcessHandle)>>,
}

impl ChildExitWatcher {
    /// Creates a watcher with no processes registered.
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            watched: Mutex::new(Vec::new()),
        })
    }

    /// Starts watching `pid` for exit.
    ///
    /// Call immediately after spawning the child. The watcher keeps a
    /// `SYNCHRONIZE` handle to the process until the exit is reported or the
    /// watcher is dropped.
    pub fn watch(&self, pid: Pid) -> io::Result<()> {
        let mut watched = self.watched();
        if watched.len() >= MAX_WAIT_OBJECTS as usize {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("starwatch can watch at most {MAX_WAIT_OBJECTS} processes at once"),
            ));
        }
        // SAFETY: `pid` is a process id and the access mask is a valid
        // combination; the returned handle is checked before use.
        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        watched.push((pid, ProcessHandle(handle)));
        Ok(())
    }

    /// Blocks until a watched child exits, returning its pid.
    ///
    /// Does not reap the child: call [`std::process::Child::wait`] afterwards
    /// to collect the exit status.
    pub fn wait(&self) -> io::Result<Pid> {
        match self.wait_inner(None)? {
            Some(pid) => Ok(pid),
            None => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "no child is being watched",
            )),
        }
    }

    /// Waits up to `timeout` for a watched child to exit; `Ok(None)` on timeout.
    pub fn wait_timeout(&self, timeout: Duration) -> io::Result<Option<Pid>> {
        self.wait_inner(Some(timeout))
    }

    fn wait_inner(&self, timeout: Option<Duration>) -> io::Result<Option<Pid>> {
        let mut watched = self.watched();
        if watched.is_empty() {
            drop(watched);
            if let Some(timeout) = timeout {
                std::thread::sleep(timeout);
            }
            return Ok(None);
        }
        let handles: Vec<HANDLE> = watched.iter().map(|(_, handle)| handle.0).collect();
        let timeout_ms = match timeout {
            Some(timeout) => match u32::try_from(timeout.as_millis()) {
                Ok(millis) if millis < INFINITE => millis,
                _ => INFINITE,
            },
            None => INFINITE,
        };
        // SAFETY: `handles` holds open handles for the duration of the call and
        // the watched list is not mutated while its lock is held.
        let status = unsafe {
            WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), 0, timeout_ms)
        };
        if status == WAIT_TIMEOUT {
            return Ok(None);
        }
        if status == WAIT_FAILED {
            return Err(io::Error::last_os_error());
        }
        let index = status.wrapping_sub(WAIT_OBJECT_0);
        if (index as usize) < watched.len() {
            let (pid, _) = watched.remove(index as usize);
            return Ok(Some(pid));
        }
        Err(io::Error::other(format!(
            "WaitForMultipleObjects returned unexpected status {status}"
        )))
    }

    /// Recovers the watched list if a previous holder panicked.
    fn watched(&self) -> MutexGuard<'_, Vec<(Pid, ProcessHandle)>> {
        match self.watched.lock() {
            Ok(watched) => watched,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}
