//! Guest resource metrics collection.
//!
//! Reads container cgroup v2 CPU accounting, guest `/proc/meminfo`, and
//! `statvfs` on the container's `shared_rootfs` mount (Disk rootfs strategy
//! only). Never sleeps and never falls back to host-wide `/proc/stat` or
//! guest `/`.

use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use crate::container::cpu_metrics::CpuSampler;
use boxlite_shared::GetMetricsResponse;
use std::sync::{Arc, Mutex};

const CGROUP_ROOT: &str = "/sys/fs/cgroup";
const MEMINFO_PATH: &str = "/proc/meminfo";

/// Inputs selected from the container registry before running blocking I/O.
#[derive(Debug, Clone)]
pub(super) struct MetricsTarget {
    pub cpu: Option<Arc<Mutex<CpuSampler>>>,
    pub cpu_window: u64,
    pub container_id: Option<String>,
    pub container_running: bool,
    pub disk_rootfs: Option<PathBuf>,
}

/// Collect a snapshot using the standard guest sysfs/procfs paths.
pub(super) fn collect_metrics(target: &MetricsTarget) -> GetMetricsResponse {
    collect_metrics_from(target, Path::new(CGROUP_ROOT), Path::new(MEMINFO_PATH))
}

fn collect_metrics_from(
    target: &MetricsTarget,
    cgroup_root: &Path,
    meminfo_path: &Path,
) -> GetMetricsResponse {
    // Serialize the cgroup read and baseline update without holding the container lock.
    let mut sampler = target
        .cpu
        .as_ref()
        .map(|cpu| cpu.lock().unwrap_or_else(|e| e.into_inner()));
    let (cpu_usage_usec, cpu_quota_us, cpu_period_us) =
        match (&target.container_id, target.container_running) {
            (Some(id), true) => {
                let dir = cgroup_root.join(format!("boxlite:{id}"));
                let usage = read_cgroup_cpu_usage_usec(&dir);
                let (quota, period) = read_cgroup_cpu_max(&dir);
                (usage, quota, period)
            }
            _ => (None, None, None),
        };

    let collected_at_monotonic_ns = read_monotonic_ns();
    let cpu_count = online_cpu_count();
    let cpu_percent = sampler.as_mut().and_then(|cpu| {
        cpu.observe(
            target.cpu_window,
            cpu_usage_usec,
            collected_at_monotonic_ns,
            (cpu_quota_us, cpu_period_us),
            cpu_count,
        )
    });
    drop(sampler);

    let (memory_used_bytes, memory_total_bytes) = read_meminfo(meminfo_path);
    let (disk_used_bytes, disk_total_bytes) = match &target.disk_rootfs {
        Some(path) => match read_disk_statvfs(path) {
            Some((used, total)) => (Some(used), Some(total)),
            None => (None, None),
        },
        None => (None, None),
    };

    GetMetricsResponse {
        cpu_usage_usec,
        cpu_quota_us,
        cpu_period_us,
        cpu_count,
        cpu_percent,
        memory_used_bytes,
        memory_total_bytes,
        disk_used_bytes,
        disk_total_bytes,
        collected_at_monotonic_ns,
    }
}

/// Read `usage_usec` from `<cgroup_dir>/cpu.stat`.
///
/// Returns `None` when the cgroup or field is absent — never falls back to `/proc/stat`.
pub(super) fn read_cgroup_cpu_usage_usec(cgroup_dir: &Path) -> Option<u64> {
    let text = fs::read_to_string(cgroup_dir.join("cpu.stat")).ok()?;
    parse_cpu_stat_usage_usec(&text)
}

fn parse_cpu_stat_usage_usec(text: &str) -> Option<u64> {
    for line in text.lines() {
        let mut parts = line.split_ascii_whitespace();
        if parts.next() == Some("usage_usec") {
            return parts.next()?.parse::<u64>().ok();
        }
    }
    None
}

/// Read `(quota_us, period_us)` from `<cgroup_dir>/cpu.max`.
///
/// `"max <period>"` yields `(None, Some(period))`.
pub(super) fn read_cgroup_cpu_max(cgroup_dir: &Path) -> (Option<i64>, Option<u64>) {
    let Ok(text) = fs::read_to_string(cgroup_dir.join("cpu.max")) else {
        return (None, None);
    };
    parse_cpu_max(&text)
}

fn parse_cpu_max(text: &str) -> (Option<i64>, Option<u64>) {
    let mut parts = text.split_ascii_whitespace();
    let Some(quota_raw) = parts.next() else {
        return (None, None);
    };
    let period = parts
        .next()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&p| p > 0);
    let quota = if quota_raw == "max" {
        None
    } else {
        quota_raw.parse::<i64>().ok().filter(|&q| q > 0)
    };
    (quota, period)
}

/// Read `(memory_used_bytes, memory_total_bytes)` from `/proc/meminfo`.
///
/// `memory_used_bytes = MemTotal - MemAvailable`, matching `free -m` and E2B/Daytona semantics.
pub(super) fn read_meminfo(path: &Path) -> (Option<u64>, Option<u64>) {
    let Ok(text) = fs::read_to_string(path) else {
        return (None, None);
    };
    parse_meminfo(&text)
}

fn parse_meminfo(text: &str) -> (Option<u64>, Option<u64>) {
    let mut mem_total_kb: Option<u64> = None;
    let mut mem_available_kb: Option<u64> = None;

    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            mem_total_kb = parse_meminfo_kb(rest);
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            mem_available_kb = parse_meminfo_kb(rest);
        }
        if mem_total_kb.is_some() && mem_available_kb.is_some() {
            break;
        }
    }

    let Some(total_bytes) = mem_total_kb.and_then(|kb| kb.checked_mul(1024)) else {
        return (None, None);
    };
    let used_bytes = mem_available_kb
        .and_then(|kb| kb.checked_mul(1024))
        .map(|avail| total_bytes.saturating_sub(avail));
    (used_bytes, Some(total_bytes))
}

fn parse_meminfo_kb(rest: &str) -> Option<u64> {
    rest.split_ascii_whitespace().next()?.parse::<u64>().ok()
}

/// Read `(used_bytes, total_bytes)` using GNU `df` semantics on `path`.
pub(super) fn read_disk_statvfs(path: &Path) -> Option<(u64, u64)> {
    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut vfs: nix::libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c_path` is a valid NUL-terminated path and `vfs` is a valid writable struct.
    if unsafe { nix::libc::statvfs(c_path.as_ptr(), &mut vfs) } != 0 {
        return None;
    }
    let unit = if vfs.f_frsize > 0 {
        vfs.f_frsize as u64
    } else {
        vfs.f_bsize as u64
    };
    if unit == 0 {
        return None;
    }
    let blocks = vfs.f_blocks as u64;
    let bfree = vfs.f_bfree as u64;

    let total = blocks.checked_mul(unit)?;
    let used = blocks.saturating_sub(bfree).checked_mul(unit)?;
    Some((used, total))
}

fn online_cpu_count() -> u32 {
    std::thread::available_parallelism()
        .map(|n| n.get().min(u32::MAX as usize) as u32)
        .unwrap_or(1)
}

fn read_monotonic_ns() -> u64 {
    let mut ts = nix::libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid writable timespec for `clock_gettime`.
    if unsafe { nix::libc::clock_gettime(nix::libc::CLOCK_MONOTONIC, &mut ts) } != 0 {
        return 0;
    }
    if ts.tv_sec < 0 || ts.tv_nsec < 0 {
        return 0;
    }
    (ts.tv_sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(ts.tv_nsec as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cgroup_cpu_stat_and_max() {
        assert_eq!(
            parse_cpu_stat_usage_usec("usage_usec 123456\nuser_usec 100000\nsystem_usec 23456\n"),
            Some(123_456)
        );
        assert_eq!(parse_cpu_stat_usage_usec("user_usec 100\n"), None);
        assert_eq!(parse_cpu_stat_usage_usec("usage_usec invalid\n"), None);

        assert_eq!(
            parse_cpu_max("50000 100000\n"),
            (Some(50_000), Some(100_000))
        );
        assert_eq!(parse_cpu_max("max 100000\n"), (None, Some(100_000)));
        assert_eq!(parse_cpu_max("0 100000\n"), (None, Some(100_000)));
        assert_eq!(parse_cpu_max(""), (None, None));
    }

    #[test]
    fn parses_meminfo_total_minus_available() {
        let sample = "\
MemTotal:       1006632 kB
MemFree:         700000 kB
MemAvailable:    900000 kB
Buffers:          10000 kB
";
        let (used, total) = parse_meminfo(sample);
        assert_eq!(total, Some(1_006_632 * 1024));
        assert_eq!(used, Some((1_006_632 - 900_000) * 1024));

        // Missing MemAvailable leaves used absent while keeping total.
        assert_eq!(
            parse_meminfo("MemTotal: 1024 kB\n"),
            (None, Some(1024 * 1024))
        );
        assert_eq!(parse_meminfo("MemAvailable: 512 kB\n"), (None, None));
    }

    #[test]
    fn collect_metrics_respects_missing_cgroup_stopped_container_and_disk_strategy() {
        let root = tempfile::tempdir().unwrap();
        let cgroup_root = root.path().join("cgroup");
        let cgroup_dir = cgroup_root.join("boxlite:c1");
        fs::create_dir_all(&cgroup_dir).unwrap();
        fs::write(cgroup_dir.join("cpu.stat"), "usage_usec 42000\n").unwrap();
        fs::write(cgroup_dir.join("cpu.max"), "50000 100000\n").unwrap();

        let meminfo = root.path().join("meminfo");
        fs::write(&meminfo, "MemTotal: 2048 kB\nMemAvailable: 512 kB\n").unwrap();

        let disk_dir = root.path().join("shared_rootfs");
        fs::create_dir_all(&disk_dir).unwrap();

        // Running container with Disk strategy reports CPU, memory, and disk.
        let mut target = MetricsTarget {
            container_id: Some("c1".into()),
            container_running: true,
            disk_rootfs: Some(disk_dir.clone()),
            cpu: Some(Default::default()),
            cpu_window: 1,
        };
        let running = collect_metrics_from(&target, &cgroup_root, &meminfo);
        assert_eq!(running.cpu_percent, None);
        assert_eq!(running.cpu_usage_usec, Some(42_000));
        assert_eq!(running.cpu_quota_us, Some(50_000));
        assert_eq!(running.cpu_period_us, Some(100_000));
        assert_eq!(running.memory_used_bytes, Some(1536 * 1024));
        assert_eq!(running.memory_total_bytes, Some(2048 * 1024));
        assert!(running.disk_total_bytes.is_some());
        assert!(running.disk_used_bytes.is_some());
        assert!(running.collected_at_monotonic_ns > 0);
        assert!(running.cpu_count >= 1);
        let idle = collect_metrics_from(&target, &cgroup_root, &meminfo);
        assert_eq!(idle.cpu_percent, Some(0.0));
        target.cpu_window += 1;
        let resumed = collect_metrics_from(&target, &cgroup_root, &meminfo);
        assert_eq!(resumed.cpu_percent, None);

        // Stopped container omits CPU; non-Disk strategy omits all disk fields.
        let stopped_non_disk = collect_metrics_from(
            &MetricsTarget {
                container_id: Some("c1".into()),
                container_running: false,
                disk_rootfs: None,
                ..target.clone()
            },
            &cgroup_root,
            &meminfo,
        );
        assert_eq!(stopped_non_disk.cpu_usage_usec, None);
        assert_eq!(stopped_non_disk.cpu_quota_us, None);
        assert_eq!(stopped_non_disk.cpu_period_us, None);
        assert_eq!(stopped_non_disk.disk_used_bytes, None);
        assert_eq!(stopped_non_disk.disk_total_bytes, None);
        assert_eq!(stopped_non_disk.memory_used_bytes, Some(1536 * 1024));

        // Missing cgroup omits CPU rather than falling back to /proc/stat.
        let missing_cgroup = collect_metrics_from(
            &MetricsTarget {
                container_id: Some("missing".into()),
                container_running: true,
                disk_rootfs: None,
                ..target
            },
            &cgroup_root,
            &meminfo,
        );
        assert_eq!(missing_cgroup.cpu_usage_usec, None);
        assert_eq!(missing_cgroup.cpu_percent, None);
    }
}
