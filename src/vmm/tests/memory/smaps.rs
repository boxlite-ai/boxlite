// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! Linux `/proc/self/smaps` parser shared by VMM memory tests.

use std::fs::{self, File};

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct SmapsEntry {
    pub(super) perms: String,
    pub(super) path: String,
    pub(super) rss_kb: usize,
    pub(super) pss_kb: usize,
    pub(super) shared_clean_kb: usize,
    pub(super) shared_dirty_kb: usize,
    pub(super) private_dirty_kb: usize,
    pub(super) anonymous_kb: usize,
}

fn parse_kb(value: &str) -> usize {
    value
        .split_whitespace()
        .next()
        .expect("smaps numeric field")
        .parse::<usize>()
        .expect("smaps kB value")
}

fn parse_header(line: &str) -> Option<(usize, usize, String, String)> {
    let (range, rest) = line.split_once(' ')?;
    let (start_hex, end_hex) = range.split_once('-')?;
    let start = usize::from_str_radix(start_hex, 16).ok()?;
    let end = usize::from_str_radix(end_hex, 16).ok()?;
    if start >= end {
        return None;
    }
    let mut cursor = rest.trim_start_matches([' ', '\t']);
    let perms_end = cursor.find([' ', '\t'])?;
    let perms = cursor[..perms_end].to_owned();
    cursor = cursor[perms_end..].trim_start_matches([' ', '\t']);
    // Skip offset, dev, inode while preserving exact whitespace in the path.
    for _ in 0..3 {
        let field_end = cursor.find([' ', '\t']).unwrap_or(cursor.len());
        cursor = cursor[field_end..].trim_start_matches([' ', '\t']);
    }
    Some((start, end, perms, cursor.to_owned()))
}

/// Returns whether `file` resides on a `tmpfs` mount where `fsync` does not
/// clear folio dirty bits in `/proc/self/smaps`.
pub(super) fn is_tmpfs(file: &File) -> bool {
    use std::{mem::MaybeUninit, os::fd::AsRawFd as _};

    let mut stat = MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: `file` owns a valid open fd and `stat` is a writable output buffer.
    let ret = unsafe { libc::fstatfs(file.as_raw_fd(), stat.as_mut_ptr()) };
    assert_eq!(
        ret,
        0,
        "fstatfs failed: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: `fstatfs` succeeded and initialized `stat`.
    let stat = unsafe { stat.assume_init() };
    // Widen both values because `f_type` and `TMPFS_MAGIC` differ in signedness
    // and width across Linux architectures and libc versions.
    (stat.f_type as u64) == (libc::TMPFS_MAGIC as u64)
}

/// Parses and aggregates `/proc/self/smaps` metrics across all VMAs covering
/// `[host_start, host_start + size)`.
///
/// Handles both a single enclosing VMA and contiguous split VMAs.
pub(super) fn read_smaps_entry(host_start: usize, size: usize) -> SmapsEntry {
    assert!(size > 0, "smaps range size must be nonzero");
    let target_end = host_start
        .checked_add(size)
        .expect("smaps range end overflows");
    let smaps = fs::read_to_string("/proc/self/smaps").expect("read /proc/self/smaps");
    parse_smaps_entry(&smaps, host_start, target_end)
}

fn parse_smaps_entry(smaps: &str, host_start: usize, target_end: usize) -> SmapsEntry {
    let mut total = SmapsEntry::default();
    let mut cursor = host_start;
    let mut matched = false;
    let mut in_match = false;

    for line in smaps.lines() {
        if let Some((start, end, perms, path)) = parse_header(line) {
            if cursor >= target_end {
                break;
            }
            if start < target_end && end > host_start {
                assert!(
                    start <= cursor,
                    "gap in /proc/self/smaps covering {host_start:#x}-{target_end:#x} at {cursor:#x}"
                );
                if !matched {
                    total.perms = perms;
                    total.path = path;
                    matched = true;
                } else {
                    assert_eq!(
                        total.perms, perms,
                        "split VMA perms mismatch for {host_start:#x}-{target_end:#x}"
                    );
                    assert_eq!(
                        total.path, path,
                        "split VMA path mismatch for {host_start:#x}-{target_end:#x}"
                    );
                }
                cursor = cursor.max(end.min(target_end));
                in_match = true;
            } else {
                in_match = false;
            }
            continue;
        }
        if !in_match {
            continue;
        }
        if let Some(val) = line.strip_prefix("Rss:") {
            total.rss_kb += parse_kb(val);
        } else if let Some(val) = line.strip_prefix("Pss:") {
            total.pss_kb += parse_kb(val);
        } else if let Some(val) = line.strip_prefix("Shared_Clean:") {
            total.shared_clean_kb += parse_kb(val);
        } else if let Some(val) = line.strip_prefix("Shared_Dirty:") {
            total.shared_dirty_kb += parse_kb(val);
        } else if let Some(val) = line.strip_prefix("Private_Dirty:") {
            total.private_dirty_kb += parse_kb(val);
        } else if let Some(val) = line.strip_prefix("Anonymous:") {
            total.anonymous_kb += parse_kb(val);
        }
    }

    assert!(
        matched && cursor == target_end,
        "VMA covering {host_start:#x}-{target_end:#x} not found in /proc/self/smaps"
    );
    total
}
