use super::*;

#[test]
fn fractional_quota_idle_missing_and_rollback() {
    let mut cpu = CpuSampler::new(Some((200_000, 100_000)));
    let mut read = |usage, ns| cpu.observe(1, usage, ns, (Some(50_000), Some(100_000)), 2);

    assert_eq!(read(Some(100_000), 1_000_000_000), None);
    assert_eq!(read(Some(162_500), 1_250_000_000), Some(50.0));
    assert_eq!(read(Some(162_500), 1_500_000_000), Some(0.0));
    assert_eq!(read(Some(150_000), 1_400_000_000), None);
    assert_eq!(read(None, 1_600_000_000), None);
    assert_eq!(read(Some(225_000), 1_750_000_000), Some(50.0));
    assert_eq!(read(Some(1), 2_000_000_000), None);
    assert_eq!(read(Some(900_000), 2_250_000_000), Some(100.0));
}

#[test]
fn resume_and_distinct_containers_start_new_windows() {
    let mut cpu = CpuSampler::new(Some((50_000, 100_000)));
    let mut other = CpuSampler::default();
    let unlimited = (None, Some(100_000));
    assert_eq!(cpu.observe(1, Some(0), 1, unlimited, 2), None);
    assert_eq!(
        cpu.observe(2, Some(100_000), 5_000_000_001, unlimited, 2),
        None
    );
    assert_eq!(
        other.observe(2, Some(100_000), 5_000_000_001, unlimited, 2),
        None
    );
    assert_eq!(
        cpu.observe(2, Some(350_000), 6_000_000_001, unlimited, 2),
        Some(50.0)
    );
    assert_eq!(
        other.observe(2, Some(350_000), 6_000_000_001, unlimited, 2),
        Some(12.5)
    );
}
