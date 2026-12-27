# starwatch

[![crates.io](https://img.shields.io/crates/v/starwatch.svg)](https://crates.io/crates/starwatch)
[![docs.rs](https://docs.rs/starwatch/badge.svg)](https://docs.rs/starwatch)
[![license](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)

OS-native, zero-polling watchers for child-process exits, directories, and files, with zero extra dependencies.

`starwatch` provides small, thread-free primitives behind unified cross-platform APIs:

- **`ChildExitWatcher` + `wait_child_with_timeout`:** watches child processes for exit using `kqueue` (`EVFILT_PROC` / `NOTE_EXIT`) on macOS/BSD and `WaitForMultipleObjects` on Windows, with a non-reaping `waitid(P_PID, ..., WEXITED | WNOHANG | WNOWAIT)` polling fallback on other Unix platforms.
- **`DirWatcher` + `DirWaker`:** watches directories (and individual files via `watch_file` on Unix) using `kqueue` (`EVFILT_VNODE`) on macOS/BSD, `inotify` + `poll` on Linux, and `FindFirstChangeNotificationW` + `WaitForMultipleObjects` for directories on Windows. Idle waits block in the kernel with zero polling CPU and always echo back the exact `PathBuf` registered by the caller.

## The problem

A desktop app spawns helper processes (encoders, model runners, CLIs) and monitors drop folders without burning idle CPU. `Child::wait` blocks, so you cannot check cancellation or a deadline while it runs, and naive `sleep` loops wake threads constantly. `starwatch` lets the kernel wake your thread only when a child exits, a watched directory changes, or a thread-safe waker interrupts the wait.

## Example

```rust
use std::process::Command;
use std::time::Duration;
use starwatch::wait_child_with_timeout;

fn main() -> std::io::Result<()> {
    let mut child = Command::new("some-helper").spawn()?;
    match wait_child_with_timeout(&mut child, Duration::from_secs(5))? {
        Some(status) => println!("exited with {status}"),
        None => {
            child.kill()?;
            child.wait()?;
        }
    }
    Ok(())
}
```

For custom loops or cancellation checks between slices, use `ChildExitWatcher` directly:

```rust
use std::process::Command;
use std::time::Duration;
use starwatch::ChildExitWatcher;

fn main() -> std::io::Result<()> {
    let mut child = Command::new("some-helper").spawn()?;
    let watcher = ChildExitWatcher::new()?;
    watcher.watch(child.id())?;

    // One wakeup per slice instead of twenty per second.
    while watcher.wait_timeout(Duration::from_millis(250))?.is_none() {
        // Check cancellation or a deadline here.
    }

    let status = child.wait()?;
    println!("exited with {status}");
    Ok(())
}
```

## Platform notes

- **macOS:** `kqueue` `EVFILT_PROC` / `NOTE_EXIT`. The watcher does not reap the child, so `Child::wait` still returns the exit status.
- **Windows:** a `SYNCHRONIZE` process handle plus `WaitForMultipleObjects` (up to 63 watched children; 1 slot of 64 is reserved for the internal wake event). The watcher does not reap the child, so `Child::wait` still returns the exit status.
- **Other Unix platforms:** non-reaping `waitid(P_PID, ..., WEXITED | WNOHANG | WNOWAIT)` every 50 ms. Because `WNOWAIT` leaves the child waitable, `Child::wait` still collects the exit status.
- Call `watch` right after spawning. On macOS registration can fail with `ESRCH` if the child has already exited, so keep a `Child::try_wait` fallback for that race.

## Directory watching (`DirWatcher`)

`DirWatcher` waits for directory changes using OS-native kernel APIs with zero idle polling CPU, plus a cloneable `DirWaker` handle so another thread can unblock `wait` or `wait_timeout` immediately on configuration change or shutdown.

```rust
use std::path::Path;
use std::time::Duration;
use starwatch::{DirWaitOutcome, DirWatcher};

fn main() -> std::io::Result<()> {
    let mut watcher = DirWatcher::new()?;
    let waker = watcher.waker();
    watcher.watch(Path::new("/tmp"))?;

    match watcher.wait_timeout(Duration::from_secs(5))? {
        DirWaitOutcome::Events(dirs) => println!("changed: {dirs:?}"),
        DirWaitOutcome::Woken => println!("woken"),
        DirWaitOutcome::Timeout => println!("idle"),
    }

    drop(waker);
    Ok(())
}
```

Watches are non-recursive and echo back the **exact `PathBuf` supplied to `watch()` or `watch_file()`** (never silently canonicalised, and never child filenames) consistently across all platforms. Repeated hits for the same path within a single wait call are deduplicated. If a filesystem event and a `DirWaker::wake` signal arrive concurrently, both are delivered across consecutive wait calls without losing either.

To watch a single regular file on Unix (`kqueue` or `inotify`), use `watch_file`:

```rust
use std::path::Path;
use std::time::Duration;
use starwatch::{DirWaitOutcome, DirWatcher};

fn main() -> std::io::Result<()> {
    let mut watcher = DirWatcher::new()?;
    watcher.watch_file(Path::new("/tmp/config.toml"))?;

    if let DirWaitOutcome::Events(paths) = watcher.wait_timeout(Duration::from_secs(5))? {
        println!("changed: {paths:?}");
    }
    Ok(())
}
```

On Windows, `FindFirstChangeNotificationW` does not watch individual files directly, so `watch_file` returns `io::ErrorKind::Unsupported`. `watch()` remains directory-only on all platforms.

| Platform | Backend | Notes |
| -- | -- | -- |
| macOS / iOS | `kqueue` (`EVFILT_VNODE`, `EV_CLEAR`) + self-pipe | Opens paths with `O_EVTONLY` so open descriptors do not block volume unmount; supports `watch` and `watch_file` |
| FreeBSD / OpenBSD / NetBSD / DragonFly | `kqueue` (`EVFILT_VNODE`, `EV_CLEAR`) + self-pipe | Opens paths with `O_RDONLY \| O_CLOEXEC` (plus `O_DIRECTORY` for `watch`); supports `watch` and `watch_file` |
| Linux | `inotify` + `poll` + self-pipe | Uses `IN_ONLYDIR` for `watch` and omits it for `watch_file`; automatically drops watches on `IN_IGNORED` |
| Windows | `FindFirstChangeNotificationW` + `WaitForMultipleObjects` | Up to 63 watched directories (1 slot of 64 is reserved for the wake event); `watch_file` returns `Unsupported` |
| Other targets | Unsupported | Returns `io::ErrorKind::Unsupported` instead of hidden polling |

**Network mounts caveat:** SMB, NFS, and other network filesystems may not deliver all remote writes through kernel notification APIs (notably macOS `EVFILT_VNODE`). Callers that need to detect remote changes on network shares should pair `DirWatcher` with an explicit periodic scan or fallback timeout.

## How it compares

| Crate | What it does | Where `starwatch` differs |
| -- | -- | -- |
| [`wait-timeout`](https://crates.io/crates/wait-timeout) | Cross-platform child waiting with a timeout | Uses a helper thread and channels rather than macOS `kqueue` `EVFILT_PROC` |
| [`processkit`](https://crates.io/crates/processkit) | Async Tokio child-process and orphan management | Heavyweight async runtime dependency; overkill if you only need exit notifications |
| [`kqueue`](https://crates.io/crates/kqueue) | Low-level raw bindings to BSD `kqueue(2)` | You write the `EVFILT_PROC` / `NOTE_EXIT` plumbing and the polling fallback yourself |
| [`reap-process`](https://crates.io/crates/reap-process) | macOS CLI using `EVFILT_PROC` and `NOTE_EXIT` | A standalone binary, not an embeddable library |

`starwatch` is a small synchronous library with no runtime dependency, aimed at desktop Rust apps that spawn helper processes on macOS, Windows or other Unix systems.

## Origin

Extracted from [Sequence Tool](https://sequencetool.com) by [Rock Stars Unlimited](https://rockstarsunlimited.com), where it replaced fixed-interval sleep polling in a diarization runner. Forking, issues and PRs are very welcome: we run this in production, so improvements help everyone.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in this crate by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
