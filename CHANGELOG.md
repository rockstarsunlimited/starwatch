# Changelog

All notable changes to `starwatch` will be documented in this file.

## [0.2.2] - 2026-12-25

### Changed
- Register macOS/BSD `EVFILT_PROC` / `NOTE_EXIT` filters with `EV_ONESHOT` so the kernel automatically removes each filter upon delivery.

### Fixed
- Add missing `// SAFETY:` comments on `std::mem::zeroed()` calls in `src/kqueue.rs` and `tests/child_exit.rs`.
- Add macOS kqueue edge-case tests for duplicate `watch`, already-exited `ESRCH`, and dropping a watcher while a child is still alive.

## [0.2.1]

- Initial public release with kqueue (macOS/BSD), `WaitForMultipleObjects` (Windows), and non-reaping `waitid` polling fallback (other Unix).
