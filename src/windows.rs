use std::io;
use std::os::windows::io::AsRawHandle;
use std::process::Child;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, DuplicateHandle, DUPLICATE_SAME_ACCESS, HANDLE, WAIT_FAILED, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, OpenProcess, SetEvent, WaitForMultipleObjects, INFINITE,
    PROCESS_SYNCHRONIZE,
};

use crate::Pid;

/// Maximum process handles (reserving 1 slot of 64 for the internal wake event).
const MAX_WAIT_PROCESSES: usize = 63;

/// Owns a Windows kernel handle and closes it on drop.
struct OwnedHandle(HANDLE);

// SAFETY: Windows process and event handles are kernel object references not
// tied to the creating thread; `WaitForMultipleObjects`, `SetEvent`, and
// `CloseHandle` are safe to call from any thread.
unsafe impl Send for OwnedHandle {}
unsafe impl Sync for OwnedHandle {}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: `OwnedHandle` owns this handle exclusively and closes it once.
        unsafe { CloseHandle(self.0) };
    }
}

/// Watches child processes for exit via their waitable process handles.
///
/// `WaitForMultipleObjects` blocks in the kernel, so an idle wait costs no CPU.
/// The watcher does not reap the child: [`std::process::Child::wait`] still
/// returns the exit status.
pub struct ChildExitWatcher {
    wake_event: OwnedHandle,
    watched: Mutex<Vec<(Pid, Arc<OwnedHandle>)>>,
}

impl ChildExitWatcher {
    /// Creates a watcher with no processes registered.
    pub fn new() -> io::Result<Self> {
        // Auto-reset event initially non-signaled, used to wake a blocked
        // `wait` when another thread registers a new process.
        // SAFETY: null security attributes and name are valid defaults.
        let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            wake_event: OwnedHandle(event),
            watched: Mutex::new(Vec::new()),
        })
    }

    /// Starts watching `pid` for exit.
    ///
    /// Prefer [`Self::watch_child`] when you have a [`Child`] handle to avoid
    /// any PID-reuse race before `OpenProcess` runs.
    pub fn watch(&self, pid: Pid) -> io::Result<()> {
        // SAFETY: `pid` is a process id and the access mask is valid.
        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        self.register_handle(pid, OwnedHandle(handle))
    }

    /// Starts watching `child` by duplicating its existing process handle,
    /// avoiding any PID-reuse race.
    pub fn watch_child(&self, child: &Child) -> io::Result<()> {
        let mut duplicated: HANDLE = std::ptr::null_mut();
        // SAFETY: `GetCurrentProcess()` and `child.as_raw_handle()` are valid
        // handles for the duration of this call.
        let ok = unsafe {
            let current = GetCurrentProcess();
            DuplicateHandle(
                current,
                child.as_raw_handle() as HANDLE,
                current,
                &mut duplicated,
                0,
                0,
                DUPLICATE_SAME_ACCESS,
            )
        };
        if ok == 0 || duplicated.is_null() {
            return Err(io::Error::last_os_error());
        }
        self.register_handle(child.id(), OwnedHandle(duplicated))
    }

    fn register_handle(&self, pid: Pid, handle: OwnedHandle) -> io::Result<()> {
        let mut watched = self.watched();
        if watched.iter().any(|(existing, _)| *existing == pid) {
            return Ok(());
        }
        if watched.len() >= MAX_WAIT_PROCESSES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("starwatch can watch at most {MAX_WAIT_PROCESSES} processes at once"),
            ));
        }
        watched.push((pid, Arc::new(handle)));
        drop(watched);
        // Wake any thread currently blocked in `WaitForMultipleObjects` so it
        // picks up the newly registered handle.
        // SAFETY: `self.wake_event` is an owned, valid event handle.
        unsafe { SetEvent(self.wake_event.0) };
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
        let deadline = timeout.map(|t| Instant::now() + t);
        loop {
            // Snapshot handles and drop the lock before blocking so concurrent
            // `watch()` calls never deadlock.
            let snapshot: Vec<(Pid, Arc<OwnedHandle>)> = {
                let watched = self.watched();
                if watched.is_empty() {
                    if let Some(deadline) = deadline {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        drop(watched);
                        if !remaining.is_zero() {
                            std::thread::sleep(remaining);
                        }
                    }
                    return Ok(None);
                }
                watched.clone()
            };

            let mut handles: Vec<HANDLE> = Vec::with_capacity(snapshot.len() + 1);
            handles.push(self.wake_event.0);
            for (_, handle) in &snapshot {
                handles.push(handle.0);
            }

            let timeout_ms = match deadline {
                Some(deadline) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    match u32::try_from(remaining.as_millis()) {
                        Ok(millis) if millis < INFINITE => millis,
                        _ => INFINITE,
                    }
                }
                None => INFINITE,
            };

            // SAFETY: `self.wake_event` and every `Arc<OwnedHandle>` in `snapshot`
            // remain alive for the entire duration of `WaitForMultipleObjects`.
            let status = unsafe {
                WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), 0, timeout_ms)
            };
            if status == WAIT_TIMEOUT {
                return Ok(None);
            }
            if status == WAIT_FAILED {
                return Err(io::Error::last_os_error());
            }
            let index = status.wrapping_sub(WAIT_OBJECT_0) as usize;
            if index == 0 {
                // Woken by `register_handle`; loop to include the new process.
                continue;
            }
            if let Some((pid, _)) = snapshot.get(index - 1) {
                let pid = *pid;
                self.watched().retain(|(p, _)| *p != pid);
                return Ok(Some(pid));
            }
            return Err(io::Error::other(format!(
                "WaitForMultipleObjects returned unexpected status {status}"
            )));
        }
    }

    /// Recovers the watched list if a previous holder panicked.
    fn watched(&self) -> MutexGuard<'_, Vec<(Pid, Arc<OwnedHandle>)>> {
        match self.watched.lock() {
            Ok(watched) => watched,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}
