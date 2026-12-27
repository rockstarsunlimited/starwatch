//! Integration tests for `DirWatcher` and `DirWaker`.

#[cfg(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly",
    target_os = "linux",
    windows
))]
mod native_tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    use starwatch::{DirWaitOutcome, DirWatcher};

    const EVENT_TIMEOUT: Duration = Duration::from_secs(5);
    const IDLE_TIMEOUT: Duration = Duration::from_millis(100);

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "starwatch-dir-test-{label}-{}-{id}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn drain_events(watcher: &mut DirWatcher) {
        while let Ok(DirWaitOutcome::Events(_)) = watcher.wait_timeout(Duration::from_millis(15)) {}
    }

    #[test]
    fn creating_file_reports_watched_directory() {
        let dir = TempDir::new("create");
        let mut watcher = DirWatcher::new().unwrap();
        watcher.watch(dir.path()).unwrap();

        fs::write(dir.path().join("hello.txt"), b"hi").unwrap();

        match watcher.wait_timeout(EVENT_TIMEOUT).unwrap() {
            DirWaitOutcome::Events(paths) => assert_eq!(paths, vec![dir.path().to_path_buf()]),
            other => panic!("expected Events, got {other:?}"),
        }
    }

    #[test]
    fn renaming_file_into_and_out_of_watched_dir_fires_event() {
        let watched = TempDir::new("rename-watched");
        let outside = TempDir::new("rename-outside");
        let src = outside.path().join("moved.txt");
        let dst = watched.path().join("moved.txt");
        fs::write(&src, b"data").unwrap();

        let mut watcher = DirWatcher::new().unwrap();
        watcher.watch(watched.path()).unwrap();

        fs::rename(&src, &dst).unwrap();
        match watcher.wait_timeout(EVENT_TIMEOUT).unwrap() {
            DirWaitOutcome::Events(paths) => assert_eq!(paths, vec![watched.path().to_path_buf()]),
            other => panic!("expected Events on move-in, got {other:?}"),
        }

        drain_events(&mut watcher);

        fs::rename(&dst, &src).unwrap();
        match watcher.wait_timeout(EVENT_TIMEOUT).unwrap() {
            DirWaitOutcome::Events(paths) => assert_eq!(paths, vec![watched.path().to_path_buf()]),
            other => panic!("expected Events on move-out, got {other:?}"),
        }
    }

    #[test]
    fn deleting_file_fires_event() {
        let dir = TempDir::new("delete");
        let file = dir.path().join("bye.txt");
        fs::write(&file, b"bye").unwrap();

        let mut watcher = DirWatcher::new().unwrap();
        watcher.watch(dir.path()).unwrap();
        drain_events(&mut watcher);

        fs::remove_file(&file).unwrap();
        match watcher.wait_timeout(EVENT_TIMEOUT).unwrap() {
            DirWaitOutcome::Events(paths) => assert_eq!(paths, vec![dir.path().to_path_buf()]),
            other => panic!("expected Events on delete, got {other:?}"),
        }
    }

    #[test]
    fn wait_timeout_returns_timeout_when_idle() {
        let dir = TempDir::new("idle");
        let mut watcher = DirWatcher::new().unwrap();
        watcher.watch(dir.path()).unwrap();

        let started = Instant::now();
        let outcome = watcher.wait_timeout(IDLE_TIMEOUT).unwrap();
        assert_eq!(outcome, DirWaitOutcome::Timeout);
        assert!(started.elapsed() >= Duration::from_millis(80));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn waker_unblocks_wait_from_another_thread() {
        let dir = TempDir::new("wake");
        let mut watcher = DirWatcher::new().unwrap();
        watcher.watch(dir.path()).unwrap();
        let waker = watcher.waker();

        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            waker.wake().unwrap();
        });

        let started = Instant::now();
        let outcome = watcher.wait().unwrap();
        handle.join().unwrap();

        assert_eq!(outcome, DirWaitOutcome::Woken);
        assert!(started.elapsed() < EVENT_TIMEOUT);
    }

    #[test]
    fn unwatch_stops_further_events() {
        let dir = TempDir::new("unwatch");
        let mut watcher = DirWatcher::new().unwrap();
        watcher.watch(dir.path()).unwrap();
        assert_eq!(watcher.watched_paths(), vec![dir.path().to_path_buf()]);

        watcher.unwatch(dir.path()).unwrap();
        assert!(watcher.watched_paths().is_empty());

        // Unwatching an unknown path is a no-op.
        watcher.unwatch(dir.path()).unwrap();

        fs::write(dir.path().join("ignored.txt"), b"nope").unwrap();
        assert_eq!(
            watcher.wait_timeout(IDLE_TIMEOUT).unwrap(),
            DirWaitOutcome::Timeout
        );
    }

    #[test]
    fn duplicate_watch_is_idempotent() {
        let dir = TempDir::new("dup");
        let mut watcher = DirWatcher::new().unwrap();
        watcher.watch(dir.path()).unwrap();
        watcher.watch(dir.path()).unwrap();
        assert_eq!(watcher.watched_paths(), vec![dir.path().to_path_buf()]);

        fs::write(dir.path().join("once.txt"), b"1").unwrap();
        match watcher.wait_timeout(EVENT_TIMEOUT).unwrap() {
            DirWaitOutcome::Events(paths) => assert_eq!(paths, vec![dir.path().to_path_buf()]),
            other => panic!("expected Events, got {other:?}"),
        }
    }

    #[test]
    fn watching_missing_path_or_regular_file_returns_error() {
        let dir = TempDir::new("invalid");
        let missing = dir.path().join("does-not-exist");
        let file = dir.path().join("plain.txt");
        fs::write(&file, b"content").unwrap();

        let mut watcher = DirWatcher::new().unwrap();
        assert!(watcher.watch(&missing).is_err());
        assert!(watcher.watch(&file).is_err());
        assert!(watcher.watched_paths().is_empty());
    }

    #[test]
    fn watching_two_directories_reports_only_changed_one() {
        let dir_a = TempDir::new("two-a");
        let dir_b = TempDir::new("two-b");

        let mut watcher = DirWatcher::new().unwrap();
        watcher.watch(dir_a.path()).unwrap();
        watcher.watch(dir_b.path()).unwrap();

        fs::write(dir_b.path().join("only-b.txt"), b"b").unwrap();

        match watcher.wait_timeout(EVENT_TIMEOUT).unwrap() {
            DirWaitOutcome::Events(paths) => assert_eq!(paths, vec![dir_b.path().to_path_buf()]),
            other => panic!("expected Events for dir_b, got {other:?}"),
        }
    }

    #[test]
    fn waker_after_watcher_drop_is_safe_noop() {
        let watcher = DirWatcher::new().unwrap();
        let waker = watcher.waker();
        drop(watcher);
        waker.wake().unwrap();
    }

    #[test]
    fn concurrent_event_and_wake_deliver_both_without_loss() {
        let dir = TempDir::new("both");
        let mut watcher = DirWatcher::new().unwrap();
        let waker = watcher.waker();
        watcher.watch(dir.path()).unwrap();

        fs::write(dir.path().join("event.txt"), b"data").unwrap();
        waker.wake().unwrap();

        let first = watcher.wait_timeout(EVENT_TIMEOUT).unwrap();
        let second = watcher.wait_timeout(EVENT_TIMEOUT).unwrap();

        let mut saw_event = false;
        let mut saw_wake = false;
        for outcome in [first, second] {
            match outcome {
                DirWaitOutcome::Events(paths) => {
                    assert_eq!(paths, vec![dir.path().to_path_buf()]);
                    saw_event = true;
                }
                DirWaitOutcome::Woken => saw_wake = true,
                DirWaitOutcome::Timeout => panic!("unexpected timeout"),
            }
        }
        assert!(saw_event, "expected Events in one of the two wait calls");
        assert!(saw_wake, "expected Woken in one of the two wait calls");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn idle_dir_wait_consumes_negligible_thread_cpu() {
        fn thread_cpu_time() -> Duration {
            // SAFETY: `libc::timespec` is a plain C struct; zeroing it is valid.
            let mut value: libc::timespec = unsafe { std::mem::zeroed() };
            // SAFETY: `value` is a valid out-pointer and this clock is available on macOS.
            let result = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut value) };
            assert_eq!(result, 0);
            Duration::new(value.tv_sec as u64, value.tv_nsec as u32)
        }

        let dir = TempDir::new("cpu");
        let mut watcher = DirWatcher::new().unwrap();
        watcher.watch(dir.path()).unwrap();

        let cpu_started = thread_cpu_time();
        let wall_started = Instant::now();
        assert_eq!(
            watcher.wait_timeout(Duration::from_millis(300)).unwrap(),
            DirWaitOutcome::Timeout
        );
        let cpu_used = thread_cpu_time().saturating_sub(cpu_started);
        assert!(wall_started.elapsed() >= Duration::from_millis(250));
        assert!(
            cpu_used < Duration::from_millis(20),
            "idle kqueue dir wait used {cpu_used:?} of thread CPU"
        );
    }

    // On Windows, `FindFirstChangeNotificationW` holds an open directory handle
    // that prevents removing the watched directory while watched.
    #[cfg(unix)]
    #[test]
    fn deleting_watched_directory_reports_event_and_drops_watch() {
        let parent = TempDir::new("del_parent");
        let watched = parent.path().join("child");
        fs::create_dir(&watched).unwrap();

        let mut watcher = DirWatcher::new().unwrap();
        watcher.watch(&watched).unwrap();
        assert_eq!(watcher.watched_paths(), vec![watched.clone()]);

        fs::remove_dir(&watched).unwrap();

        match watcher.wait_timeout(Duration::from_secs(5)).unwrap() {
            DirWaitOutcome::Events(paths) => assert_eq!(paths, vec![watched]),
            other => panic!("expected final Events for deleted dir, got {other:?}"),
        }
        assert!(
            watcher.watched_paths().is_empty(),
            "expected deleted directory to be removed from watched_paths()"
        );
    }

    #[cfg(unix)]
    #[test]
    fn watching_file_reports_modify_event() {
        let dir = TempDir::new("file-modify");
        let file = dir.path().join("notes.txt");
        fs::write(&file, b"v1").unwrap();

        let mut watcher = DirWatcher::new().unwrap();
        watcher.watch_file(&file).unwrap();
        watcher.watch_file(&file).unwrap();
        assert_eq!(watcher.watched_paths(), vec![file.clone()]);

        drain_events(&mut watcher);
        fs::write(&file, b"v2-updated").unwrap();

        match watcher.wait_timeout(EVENT_TIMEOUT).unwrap() {
            DirWaitOutcome::Events(paths) => assert_eq!(paths, vec![file]),
            other => panic!("expected Events for modified file, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn deleting_watched_file_reports_event_and_drops_watch() {
        let dir = TempDir::new("file-delete");
        let file = dir.path().join("ephemeral.txt");
        fs::write(&file, b"temp").unwrap();

        let mut watcher = DirWatcher::new().unwrap();
        watcher.watch_file(&file).unwrap();
        assert_eq!(watcher.watched_paths(), vec![file.clone()]);

        drain_events(&mut watcher);
        fs::remove_file(&file).unwrap();

        match watcher.wait_timeout(EVENT_TIMEOUT).unwrap() {
            DirWaitOutcome::Events(paths) => assert_eq!(paths, vec![file]),
            other => panic!("expected final Events for deleted file, got {other:?}"),
        }
        assert!(
            watcher.watched_paths().is_empty(),
            "expected deleted file to be removed from watched_paths()"
        );
    }

    #[cfg(unix)]
    #[test]
    fn watch_file_on_directory_or_missing_path_returns_error() {
        let dir = TempDir::new("file-invalid");
        let missing = dir.path().join("missing.txt");
        let link_to_dir = dir.path().join("dir-link");
        std::os::unix::fs::symlink(dir.path(), &link_to_dir).unwrap();

        let mut watcher = DirWatcher::new().unwrap();
        assert!(watcher.watch_file(&missing).is_err());
        assert_eq!(
            watcher.watch_file(dir.path()).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert_eq!(
            watcher.watch_file(&link_to_dir).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert!(watcher.watched_paths().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn unwatch_file_stops_further_events() {
        let dir = TempDir::new("file-unwatch");
        let file = dir.path().join("quiet.txt");
        fs::write(&file, b"initial").unwrap();

        let mut watcher = DirWatcher::new().unwrap();
        watcher.watch_file(&file).unwrap();
        watcher.unwatch(&file).unwrap();
        assert!(watcher.watched_paths().is_empty());

        fs::write(&file, b"ignored").unwrap();
        assert_eq!(
            watcher.wait_timeout(IDLE_TIMEOUT).unwrap(),
            DirWaitOutcome::Timeout
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlink_dir_watch_returns_exact_caller_path() {
        let root = TempDir::new("symlink-dir");
        let real = root.path().join("real");
        let alias = root.path().join("alias");
        fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &alias).unwrap();

        let mut watcher = DirWatcher::new().unwrap();
        watcher.watch(&alias).unwrap();
        assert_eq!(watcher.watched_paths(), vec![alias.clone()]);

        fs::write(real.join("trigger.txt"), b"ok").unwrap();

        match watcher.wait_timeout(EVENT_TIMEOUT).unwrap() {
            DirWaitOutcome::Events(paths) => assert_eq!(paths, vec![alias]),
            other => panic!("expected exact symlink PathBuf, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlink_file_watch_returns_exact_caller_path() {
        let root = TempDir::new("symlink-file");
        let real = root.path().join("real.txt");
        let alias = root.path().join("alias.txt");
        fs::write(&real, b"start").unwrap();
        std::os::unix::fs::symlink(&real, &alias).unwrap();

        let mut watcher = DirWatcher::new().unwrap();
        watcher.watch_file(&alias).unwrap();
        assert_eq!(watcher.watched_paths(), vec![alias.clone()]);

        drain_events(&mut watcher);
        fs::write(&real, b"changed").unwrap();

        match watcher.wait_timeout(EVENT_TIMEOUT).unwrap() {
            DirWaitOutcome::Events(paths) => assert_eq!(paths, vec![alias]),
            other => panic!("expected exact symlink file PathBuf, got {other:?}"),
        }
    }

    #[cfg(windows)]
    #[test]
    fn watch_file_returns_unsupported_on_windows() {
        let dir = TempDir::new("file-unsupported");
        let file = dir.path().join("plain.txt");
        fs::write(&file, b"content").unwrap();

        let mut watcher = DirWatcher::new().unwrap();
        let err = watcher.watch_file(&file).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
        assert!(watcher.watched_paths().is_empty());
    }
}
