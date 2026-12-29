use super::*;

#[test]
fn metrics_host_cpu_resets_and_rejects_stale_samples() {
    let mut cpu = CpuSampler::default();
    let start = Instant::now();
    let sample = |ms, us| CpuSample {
        at: start + Duration::from_millis(ms),
        usage: Duration::from_micros(us),
        cores: 0.5,
    };
    assert_eq!(cpu.observe(0, sample(0, 0)), None);
    assert_eq!(cpu.observe(0, sample(250, 62_500)), Some(50.0));
    assert_eq!(cpu.observe(0, sample(100, 0)), None);
    assert_eq!(cpu.observe(0, sample(500, 62_500)), Some(0.0));
    assert_eq!(cpu.observe(0, sample(750, 1)), None);
    assert_eq!(cpu.observe(0, sample(1000, 200_001)), Some(100.0));
    cpu.reset();
    assert_eq!(cpu.observe(0, sample(1200, 300_000)), None);
    assert_eq!(cpu.observe(1, sample(1500, 400_000)), None);
    assert_eq!(cpu.observe(0, sample(1600, 410_000)), None);
    assert_eq!(cpu.observe(1, sample(1750, 462_500)), Some(50.0));
    assert_eq!(
        cpu.observe(
            1,
            CpuSample {
                cores: 1.0,
                ..sample(2000, 500_000)
            }
        ),
        None
    );
}

#[test]
fn metrics_reads_only_the_box_cgroup() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    assert!(read_cgroup(path, 42, 2.0).is_none());
    std::fs::write(path.join("cgroup.procs"), "142\n42\n").unwrap();
    std::fs::write(path.join("cpu.stat"), "user_usec 5\nusage_usec 44500\n").unwrap();
    std::fs::write(path.join("cpu.max"), "50000 100000\n").unwrap();
    assert!(read_cgroup(path, 1, 2.0).is_none());
    let sample = read_cgroup(path, 42, 2.0).unwrap();
    assert_eq!(sample.usage, Duration::from_micros(44_500));
    assert_eq!(sample.cores, 0.5);
    std::fs::write(path.join("cpu.max"), "max 100000").unwrap();
    assert_eq!(read_cgroup(path, 42, 2.0).unwrap().cores, 2.0);
    std::fs::remove_file(path.join("cpu.max")).unwrap();
    assert_eq!(read_cgroup(path, 42, 2.0).unwrap().cores, 2.0);
    std::fs::write(path.join("cpu.max"), "50000 0\n").unwrap();
    assert!(read_cgroup(path, 42, 2.0).is_none());
    std::fs::write(path.join("cpu.max"), "0 100000\n").unwrap();
    assert!(read_cgroup(path, 42, 2.0).is_none());
    std::fs::write(path.join("cpu.max"), "max 100000\n").unwrap();
    std::fs::write(path.join("cpu.stat"), "user_usec 5").unwrap();
    assert!(read_cgroup(path, 42, 2.0).is_none());
    std::fs::remove_file(path.join("cpu.stat")).unwrap();
    assert!(read_cgroup(path, 42, 2.0).is_none());
}

#[cfg(target_os = "macos")]
#[test]
fn metrics_reads_macos_process_cpu() {
    let pid = std::process::id();
    let before = process_cpu_time(pid).unwrap();
    for i in 0..100_000 {
        std::hint::black_box(i);
    }
    assert!(process_cpu_time(pid).unwrap() > before);
}
