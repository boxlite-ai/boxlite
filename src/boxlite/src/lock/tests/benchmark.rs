//! On-demand benchmark for the lock allocation paths; see `benchmark_lock_allocation`.
use super::*;
use std::sync::Barrier;
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// Benchmark, not a correctness test; prints a table and asserts nothing:
///
/// `BOXLITE_DEPS_STUB=1 cargo test -p boxlite --no-default-features --features native --lib lock::file::benchmark_tests::benchmark_lock_allocation -- --ignored --nocapture`
///
/// One "box create" is the lock work of `persist_box_with_locks`: a
/// lifecycle `allocate` plus a disk `allocate_and_retrieve`, two lock-file
/// creations. `legacy` is `FileLockManager`'s ordering reproduced on the
/// same directory (allocation lock held across the creation); `new` is
/// `TmpFileLockManager`. `L` is the injected latency of one creation, as
/// measured in #3711: tens of microseconds on a quiet host, 100–500 ms
/// under an I/O storm, with 14 concurrent creates in the burst.
#[test]
#[ignore = "benchmark: prints a table instead of asserting"]
fn benchmark_lock_allocation() {
    const CREATORS: usize = 14;

    fn allocate_legacy(manager: &FileLockManager, latency: Duration) -> LockId {
        let _guard = manager.alloc_lock.lock().unwrap();
        thread::sleep(latency);
        let id = manager.next_available_id();
        OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(manager.lock_path(id))
            .unwrap();
        manager.allocated.write().unwrap().insert(id);
        id
    }

    fn allocate_and_retrieve_legacy(manager: &FileLockManager, id: LockId, latency: Duration) {
        let _guard = manager.alloc_lock.lock().unwrap();
        assert!(!manager.allocated.read().unwrap().contains(&id));
        thread::sleep(latency);
        OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(manager.lock_path(id))
            .unwrap();
        manager.allocated.write().unwrap().insert(id);
    }

    fn legacy_create<'a>(
        lifecycle: &'a FileLockManager,
        disk: &'a FileLockManager,
        latency: Duration,
    ) -> impl Fn() + Sync + use<'a> {
        move || {
            let id = allocate_legacy(lifecycle, latency);
            allocate_and_retrieve_legacy(disk, id, latency);
        }
    }

    fn new_create<'a>(
        lifecycle: &'a TmpFileLockManager,
        disk: &'a TmpFileLockManager,
    ) -> impl Fn() + Sync + use<'a> {
        move || {
            let id = lifecycle.allocate().unwrap();
            disk.allocate_and_retrieve(id).unwrap();
        }
    }

    /// Duration of one box create for each creator, all released together.
    fn measure(creators: usize, create: impl Fn() + Sync) -> Vec<Duration> {
        let ready = Barrier::new(creators + 1);
        let durations = Mutex::new(Vec::with_capacity(creators));
        thread::scope(|scope| {
            for _ in 0..creators {
                let (ready, durations, create) = (&ready, &durations, &create);
                scope.spawn(move || {
                    ready.wait();
                    let start = Instant::now();
                    create();
                    durations.lock().unwrap().push(start.elapsed());
                });
            }
            ready.wait();
        });
        let mut durations = durations.into_inner().unwrap();
        durations.sort();
        durations
    }

    /// Median over rounds of a per-round statistic.
    fn median_of(samples: &[Vec<Duration>], stat: impl Fn(&[Duration]) -> Duration) -> Duration {
        let mut values: Vec<Duration> = samples.iter().map(|d| stat(d)).collect();
        values.sort();
        values[values.len() / 2]
    }

    fn p50(d: &[Duration]) -> Duration {
        d[d.len() / 2 - 1..=d.len() / 2].iter().sum::<Duration>() / 2
    }

    fn fmt(d: Duration) -> String {
        if d >= Duration::from_millis(100) {
            format!("{:.2} s", d.as_secs_f64())
        } else if d >= Duration::from_millis(1) {
            format!("{:.2} ms", d.as_secs_f64() * 1e3)
        } else {
            format!("{:.0} µs", d.as_secs_f64() * 1e6)
        }
    }

    fn row(label: &str, latency: Duration, samples: &[Vec<Duration>]) {
        eprintln!(
            "{:<40} {:>9} {:>11} {:>11}",
            label,
            fmt(latency),
            fmt(median_of(samples, p50)),
            fmt(median_of(samples, |d| d[d.len() - 1])),
        );
    }

    fn with_latency(latency: Duration) -> impl Fn() -> std::io::Result<()> + Send + Sync {
        move || {
            thread::sleep(latency);
            Ok(())
        }
    }

    fn run_rounds(rounds: usize, latency: Duration, legacy: bool) -> Vec<Vec<Duration>> {
        (0..rounds)
            .map(|_| {
                let temp = TempDir::new().unwrap();
                if legacy {
                    let lifecycle = FileLockManager::new(temp.path().join("lifecycle")).unwrap();
                    let disk = FileLockManager::new(temp.path().join("disk")).unwrap();
                    measure(CREATORS, legacy_create(&lifecycle, &disk, latency))
                } else {
                    let lifecycle = TmpFileLockManager::new(temp.path().join("lifecycle"))
                        .unwrap()
                        .with_create_hook(with_latency(latency));
                    let disk = TmpFileLockManager::new(temp.path().join("disk"))
                        .unwrap()
                        .with_create_hook(with_latency(latency));
                    measure(CREATORS, new_create(&lifecycle, &disk))
                }
            })
            .collect()
    }

    eprintln!();
    eprintln!(
        "box-create lock work (two lock-file creations), {CREATORS} concurrent creators, median of rounds"
    );
    eprintln!(
        "{:<40} {:>9} {:>11} {:>11}",
        "scenario", "L/create", "p50/create", "max/create"
    );
    for latency in [
        Duration::ZERO,
        Duration::from_millis(100),
        Duration::from_millis(500),
    ] {
        let rounds = if latency.is_zero() { 30 } else { 3 };
        row(
            "legacy: lock held across create",
            latency,
            &run_rounds(rounds, latency, true),
        );
        row(
            "new: create outside the lock",
            latency,
            &run_rounds(rounds, latency, false),
        );
    }

    // A real tmpfs when the host has one (Linux): the L that tmpfs removes.
    // Every round gets its own subdirectory so no round scans the files of
    // the ones before it.
    let home = TempDir::new().unwrap();
    match TmpFileLockManager::tmpfs_locks_dir(home.path()) {
        Some(dir) => {
            let legacy: Vec<Vec<Duration>> = (0..30)
                .map(|round| {
                    let round_dir = dir.join(format!("legacy-{round}"));
                    let lifecycle = FileLockManager::new(&round_dir).unwrap();
                    let disk = FileLockManager::new(round_dir.join("disk")).unwrap();
                    measure(CREATORS, legacy_create(&lifecycle, &disk, Duration::ZERO))
                })
                .collect();
            let new: Vec<Vec<Duration>> = (0..30)
                .map(|round| {
                    let round_dir = dir.join(format!("new-{round}"));
                    let lifecycle = TmpFileLockManager::new(&round_dir).unwrap();
                    let disk = TmpFileLockManager::new(round_dir.join("disk")).unwrap();
                    measure(CREATORS, new_create(&lifecycle, &disk))
                })
                .collect();
            row(
                "legacy: lock held across create (tmpfs)",
                Duration::ZERO,
                &legacy,
            );
            row("new: create outside the lock (tmpfs)", Duration::ZERO, &new);
            let _ = fs::remove_dir_all(dir.parent().unwrap());
        }
        None => eprintln!("{:<40} {:>9}", "legacy/new on a real tmpfs", "n/a"),
    }
    eprintln!();
}
