use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::DirWaitOutcome;

#[derive(Clone, Debug)]
pub(crate) struct Waker;

impl Waker {
    pub(crate) fn wake(&self) -> io::Result<()> {
        Err(unsupported())
    }
}

pub(crate) struct Watcher;

impl Watcher {
    pub(crate) fn new() -> io::Result<Self> {
        Err(unsupported())
    }

    pub(crate) fn waker(&self) -> Waker {
        Waker
    }

    pub(crate) fn watch(&mut self, _path: &Path) -> io::Result<()> {
        Err(unsupported())
    }

    pub(crate) fn watch_file(&mut self, _path: &Path) -> io::Result<()> {
        Err(unsupported())
    }

    pub(crate) fn unwatch(&mut self, _path: &Path) -> io::Result<()> {
        Err(unsupported())
    }

    pub(crate) fn watched_paths(&self) -> Vec<PathBuf> {
        Vec::new()
    }

    pub(crate) fn wait(&mut self) -> io::Result<DirWaitOutcome> {
        Err(unsupported())
    }

    pub(crate) fn wait_timeout(&mut self, _timeout: Duration) -> io::Result<DirWaitOutcome> {
        Err(unsupported())
    }
}

fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "DirWatcher is not supported on this platform",
    )
}
