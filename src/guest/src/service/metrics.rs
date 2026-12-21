//! Guest memory and Disk rootfs metrics.

use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use boxlite_shared::GetMetricsResponse;

pub(super) fn collect_metrics(disk_rootfs: Option<&Path>) -> GetMetricsResponse {
    collect_metrics_from(disk_rootfs, Path::new("/proc/meminfo"))
}

fn collect_metrics_from(disk_rootfs: Option<&Path>, meminfo: &Path) -> GetMetricsResponse {
    let (memory_used_bytes, memory_total_bytes) = read_meminfo(meminfo);
    let (disk_used_bytes, disk_total_bytes) = disk_rootfs.and_then(read_disk_statvfs).unzip();
    GetMetricsResponse {
        memory_used_bytes,
        memory_total_bytes,
        disk_used_bytes,
        disk_total_bytes,
        collected_at_monotonic_ns: read_monotonic_ns(),
        ..Default::default()
    }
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
    fn collect_metrics_reports_memory_independently_of_disk() {
        let root = tempfile::tempdir().unwrap();
        let meminfo = root.path().join("meminfo");
        fs::write(&meminfo, "MemTotal: 2048 kB\nMemAvailable: 512 kB\n").unwrap();
        let sample = collect_metrics_from(Some(root.path()), &meminfo);
        assert_eq!(sample.memory_used_bytes, Some(1536 * 1024));
        assert_eq!(sample.memory_total_bytes, Some(2048 * 1024));
        assert!(sample.disk_total_bytes.is_some());
        assert!(sample.disk_used_bytes.is_some());
        assert!(sample.collected_at_monotonic_ns > 0);
        let no_disk = collect_metrics_from(None, &meminfo);
        assert_eq!(no_disk.disk_used_bytes, None);
        assert_eq!(no_disk.disk_total_bytes, None);
        assert_eq!(no_disk.memory_used_bytes, sample.memory_used_bytes);
    }
}
