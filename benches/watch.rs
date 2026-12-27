#![allow(missing_docs)]

use criterion::{criterion_group, criterion_main, BatchSize, Criterion};
use starwatch::ChildExitWatcher;
use std::hint::black_box;
use std::process::{Child, Command, Stdio};
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
fn spawn_sleep(secs: u64) -> Child {
    Command::new("sleep")
        .arg(secs.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn sleep")
}

#[cfg(windows)]
fn spawn_sleep(secs: u64) -> Child {
    Command::new("ping")
        .args(["-n", &(secs + 1).to_string(), "127.0.0.1"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn ping")
}

#[cfg(unix)]
fn thread_cpu_time() -> Duration {
    // SAFETY: `timespec` is a plain C struct; zeroing it is valid.
    let mut value: libc::timespec = unsafe { std::mem::zeroed() };
    // SAFETY: `value` is a valid out-pointer and CLOCK_THREAD_CPUTIME_ID is supported on Unix.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut value) };
    assert_eq!(
        rc,
        0,
        "clock_gettime failed: {}",
        std::io::Error::last_os_error()
    );
    Duration::new(value.tv_sec as u64, value.tv_nsec as u32)
}

/// Cost of creating a fresh watcher and registering a live child PID.
fn add_watch(c: &mut Criterion) {
    let mut child = spawn_sleep(60);
    let pid = child.id();

    let mut group = c.benchmark_group("add_watch");
    group.bench_function("watch_existing_watcher", |b| {
        b.iter_batched(
            || ChildExitWatcher::new().unwrap(),
            |watcher| {
                watcher.watch(pid).unwrap();
                watcher
            },
            BatchSize::SmallInput,
        );
    });
    group.bench_function("new_and_watch", |b| {
        b.iter(|| {
            let watcher = ChildExitWatcher::new().unwrap();
            watcher.watch(pid).unwrap();
            black_box(watcher)
        });
    });
    group.finish();

    let _ = child.kill();
    let _ = child.wait();
}

/// Latency from releasing a gated child to exit until `watcher.wait()` returns.
#[cfg(unix)]
fn exit_to_wakeup(c: &mut Criterion) {
    use std::io::{Read, Write};

    let mut group = c.benchmark_group("exit_to_wakeup");
    group.sample_size(20);
    group.bench_function("gated_child", |b| {
        b.iter_custom(|iters| {
            let mut total = Duration::ZERO;
            for _ in 0..iters {
                let mut child = Command::new("sh")
                    .args(["-c", "read _; printf x"])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                    .expect("spawn gated child");
                let pid = child.id();
                let watcher = ChildExitWatcher::new().unwrap();
                watcher.watch(pid).unwrap();

                child.stdin.take().unwrap().write_all(b"exit\n").unwrap();
                let mut marker = [0_u8; 1];
                child
                    .stdout
                    .as_mut()
                    .unwrap()
                    .read_exact(&mut marker)
                    .unwrap();

                let start = std::time::Instant::now();
                let exited = watcher.wait().unwrap();
                total += start.elapsed();
                assert_eq!(exited, pid);
                child.wait().unwrap();
            }
            total
        });
    });
    group.finish();
}

/// Thread CPU time consumed while waiting 100 ms on a live child.
#[cfg(unix)]
fn idle_cpu(c: &mut Criterion) {
    let mut child = spawn_sleep(60);
    let pid = child.id();
    let watcher = ChildExitWatcher::new().unwrap();
    watcher.watch(pid).unwrap();

    let mut group = c.benchmark_group("idle_cpu");
    group.sample_size(10);
    group.bench_function("wait_timeout_100ms", |b| {
        b.iter_custom(|iters| {
            let mut total_cpu = Duration::ZERO;
            for _ in 0..iters {
                let before = thread_cpu_time();
                let res = watcher.wait_timeout(Duration::from_millis(100)).unwrap();
                total_cpu += thread_cpu_time().saturating_sub(before);
                black_box(res);
            }
            total_cpu
        });
    });
    group.finish();

    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(unix)]
criterion_group!(benches, add_watch, exit_to_wakeup, idle_cpu);
#[cfg(not(unix))]
criterion_group!(benches, add_watch);
criterion_main!(benches);
