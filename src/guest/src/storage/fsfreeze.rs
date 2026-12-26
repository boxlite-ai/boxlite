//! Filesystem freeze/thaw via FIFREEZE/FITHAW ioctls.
//!
//! Implements the guest side of the quiesce/thaw protocol, equivalent to
//! QEMU guest-agent's `guest-fsfreeze-freeze` / `guest-fsfreeze-thaw`.
//!
//! FIFREEZE atomically flushes dirty pages and blocks new writes.
//! FITHAW unblocks writes on a previously frozen filesystem.

use std::collections::HashSet;
use std::fs::File;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use nix::libc;
use tracing::{debug, info, warn};

// Linux ioctl constants for filesystem freeze/thaw.
// Defined in include/uapi/linux/fs.h:
//   #define FIFREEZE  _IOWR('X', 119, int)  = 0xC0045877
//   #define FITHAW    _IOWR('X', 120, int)  = 0xC0045878
//
// These are _IOWR (read+write direction). Using raw constants because
// nix::ioctl_write_int! generates _IOW (write-only), which produces a
// different ioctl number (0x40045877 vs 0xC0045877).
const FIFREEZE: libc::c_ulong = 0xC004_5877;
const FITHAW: libc::c_ulong = 0xC004_5878;

/// Virtual/pseudo filesystem types that should not be frozen.
const SKIP_FS_TYPES: &[&str] = &[
    "proc",
    "sysfs",
    "devtmpfs",
    "devpts",
    "tmpfs",
    "cgroup",
    "cgroup2",
    "securityfs",
    "debugfs",
    "tracefs",
    "configfs",
    "fusectl",
    "mqueue",
    "hugetlbfs",
    "pstore",
    "binfmt_misc",
    "autofs",
    "rpc_pipefs",
    "nfsd",
    "overlay",
];

/// Freeze all writable filesystems and merge newly frozen mount points into
/// `stored`, returning the total number of tracked frozen mount points.
///
/// Parses `/proc/mounts` to find writable, non-virtual filesystems,
/// deduplicates bind mounts by device ID (`st_dev`), and calls FIFREEZE once
/// per superblock. Existing entries in `stored` are always preserved so a
/// repeated quiesce (for example after a host timeout before thaw) never loses
/// track of already-frozen filesystems.
pub fn freeze_filesystems_into(stored: &mut Vec<PathBuf>) -> u32 {
    let mounts = match std::fs::read_to_string("/proc/mounts") {
        Ok(content) => content,
        Err(e) => {
            warn!("Failed to read /proc/mounts: {}", e);
            return stored.len() as u32;
        }
    };

    let candidates = parse_freezable_mounts(&mounts);
    let newly_frozen = freeze_mounts_into_with(
        stored,
        candidates,
        |path| std::fs::metadata(path).ok().map(|meta| meta.dev()),
        |path| do_fsfreeze(&path.to_string_lossy()),
    );

    info!(
        newly_frozen,
        total_frozen = stored.len(),
        "Filesystems frozen"
    );
    stored.len() as u32
}

/// Merge `newly_frozen` mount points into `stored`, deduplicating by path while
/// preserving every previously tracked entry.
pub(crate) fn merge_frozen_mounts(stored: &mut Vec<PathBuf>, newly_frozen: Vec<PathBuf>) -> usize {
    let mut added = 0usize;
    for mount_point in newly_frozen {
        if !stored.contains(&mount_point) {
            stored.push(mount_point);
            added += 1;
        }
    }
    added
}

fn parse_freezable_mounts(mounts: &str) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    for line in mounts.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 4 {
            continue;
        }

        let mount_point = fields[1];
        let fs_type = fields[2];
        let options = fields[3];

        // Skip virtual/pseudo filesystems
        if SKIP_FS_TYPES.contains(&fs_type) {
            continue;
        }

        // Skip read-only mounts
        if options.split(',').any(|opt| opt == "ro") {
            continue;
        }

        candidates.push(PathBuf::from(mount_point));
    }
    candidates
}

fn freeze_mounts_into_with<D, F>(
    stored: &mut Vec<PathBuf>,
    candidates: Vec<PathBuf>,
    mut device_id: D,
    freeze_one: F,
) -> usize
where
    D: FnMut(&Path) -> Option<u64>,
    F: FnMut(&Path) -> io::Result<()>,
{
    let mut seen_devs: HashSet<u64> = stored.iter().filter_map(|p| device_id(p)).collect();
    let newly_frozen =
        freeze_mounts_with_seen(candidates, &mut seen_devs, &mut device_id, freeze_one);
    merge_frozen_mounts(stored, newly_frozen)
}

#[cfg(test)]
fn freeze_mounts_with<D, F>(
    candidates: Vec<PathBuf>,
    mut device_id: D,
    freeze_one: F,
) -> Vec<PathBuf>
where
    D: FnMut(&Path) -> Option<u64>,
    F: FnMut(&Path) -> io::Result<()>,
{
    let mut seen_devs = HashSet::new();
    freeze_mounts_with_seen(candidates, &mut seen_devs, &mut device_id, freeze_one)
}

fn freeze_mounts_with_seen<D, F>(
    candidates: Vec<PathBuf>,
    seen_devs: &mut HashSet<u64>,
    device_id: &mut D,
    mut freeze_one: F,
) -> Vec<PathBuf>
where
    D: FnMut(&Path) -> Option<u64>,
    F: FnMut(&Path) -> io::Result<()>,
{
    let mut frozen = Vec::new();

    for mount_point in candidates {
        let dev = device_id(&mount_point);
        if dev.is_some_and(|d| seen_devs.contains(&d)) {
            debug!(
                mount_point = %mount_point.display(),
                dev = dev.unwrap_or_default(),
                "Skipping duplicate bind mount sharing an already-processed superblock"
            );
            continue;
        }

        match freeze_one(&mount_point) {
            Ok(()) => {
                if let Some(d) = dev {
                    seen_devs.insert(d);
                }
                debug!(mount_point = %mount_point.display(), "Filesystem frozen");
                frozen.push(mount_point);
            }
            Err(e) => {
                // EOPNOTSUPP means the filesystem doesn't support freeze — skip silently.
                // EBUSY means the superblock is already frozen (either via an earlier bind
                // mount already recorded in `frozen` or externally) — do not record it again,
                // otherwise a subsequent thaw receives EINVAL for the second call and fails
                // the caller's thawed >= frozen check.
                if e.raw_os_error() == Some(libc::EBUSY) {
                    if let Some(d) = dev {
                        seen_devs.insert(d);
                    }
                    debug!(
                        mount_point = %mount_point.display(),
                        "Filesystem already frozen; not recording duplicate"
                    );
                } else if e.raw_os_error() == Some(libc::EOPNOTSUPP) {
                    if let Some(d) = dev {
                        seen_devs.insert(d);
                    }
                    debug!(
                        mount_point = %mount_point.display(),
                        "Filesystem does not support freeze"
                    );
                } else {
                    warn!(
                        mount_point = %mount_point.display(),
                        error = %e,
                        "Failed to freeze filesystem"
                    );
                }
            }
        }
    }

    frozen
}

/// Thaw a list of previously frozen mount points.
///
/// Returns the number of filesystems successfully thawed.
pub fn thaw_filesystems(frozen: &[PathBuf]) -> u32 {
    let mut thawed = 0u32;

    for mount_point in frozen {
        let path_str = mount_point.to_string_lossy();
        match do_fsthaw(&path_str) {
            Ok(()) => {
                debug!(mount_point = %path_str, "Filesystem thawed");
                thawed += 1;
            }
            Err(e) => {
                warn!(mount_point = %path_str, error = %e, "Failed to thaw filesystem");
            }
        }
    }

    info!(count = thawed, "Filesystems thawed");
    thawed
}

/// FIFREEZE ioctl — flush dirty pages and block new writes.
fn do_fsfreeze(mount_point: &str) -> io::Result<()> {
    let file = File::open(mount_point)?;
    // SAFETY: FIFREEZE ioctl on a valid file descriptor for a mount point.
    // The data argument (0) is ignored by the kernel for FIFREEZE.
    let ret = unsafe { libc::ioctl(file.as_raw_fd(), FIFREEZE as _, 0) };
    if ret != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// FITHAW ioctl — unblock writes on a frozen filesystem.
fn do_fsthaw(mount_point: &str) -> io::Result<()> {
    let file = File::open(mount_point)?;
    // SAFETY: FITHAW ioctl on a valid file descriptor for a mount point.
    let ret = unsafe { libc::ioctl(file.as_raw_fd(), FITHAW as _, 0) };
    if ret != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_freezable_mounts_skips_virtual_and_readonly() {
        let sample = "\
proc /proc proc rw,nosuid,nodev,noexec,relatime 0 0
tmpfs /run tmpfs rw,nosuid,nodev,mode=755 0 0
/dev/vdb /ro-guest ext4 ro,relatime 0 0
/dev/vda /run/boxlite/rootfs ext4 rw,relatime 0 0
/dev/vda /run/boxlite/virtiofs/0/BoxLiteShared/containers/cid/rootfs ext4 rw,relatime 0 0
overlay /merged overlay rw,relatime 0 0
";
        let got = parse_freezable_mounts(sample);
        assert_eq!(
            got,
            vec![
                PathBuf::from("/run/boxlite/rootfs"),
                PathBuf::from("/run/boxlite/virtiofs/0/BoxLiteShared/containers/cid/rootfs"),
            ]
        );
    }

    #[test]
    fn freeze_dedups_bind_mounts_sharing_device_id() {
        let m1 = PathBuf::from("/mnt/a");
        let m2 = PathBuf::from("/mnt/a-bind");
        let m3 = PathBuf::from("/mnt/b");
        let mut calls = Vec::new();

        let frozen = freeze_mounts_with(
            vec![m1.clone(), m2.clone(), m3.clone()],
            |path| match path.to_str() {
                Some("/mnt/a" | "/mnt/a-bind") => Some(100),
                Some("/mnt/b") => Some(200),
                _ => None,
            },
            |path| {
                calls.push(path.to_path_buf());
                Ok(())
            },
        );

        assert_eq!(calls, vec![m1.clone(), m3.clone()]);
        assert_eq!(frozen, vec![m1, m3]);
    }

    #[test]
    fn freeze_does_not_record_ebusy_or_errors() {
        let ok_mount = PathBuf::from("/mnt/ok");
        let busy_mount = PathBuf::from("/mnt/busy");
        let unsupp_mount = PathBuf::from("/mnt/unsupp");
        let io_err_mount = PathBuf::from("/mnt/ioerr");

        let frozen = freeze_mounts_with(
            vec![ok_mount.clone(), busy_mount, unsupp_mount, io_err_mount],
            |_| None,
            |path| match path.to_str() {
                Some("/mnt/ok") => Ok(()),
                Some("/mnt/busy") => Err(io::Error::from_raw_os_error(libc::EBUSY)),
                Some("/mnt/unsupp") => Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP)),
                _ => Err(io::Error::from_raw_os_error(libc::EIO)),
            },
        );

        assert_eq!(frozen, vec![ok_mount]);
    }

    #[test]
    fn freeze_retries_same_device_after_non_terminal_error() {
        let first = PathBuf::from("/mnt/a-fail");
        let second = PathBuf::from("/mnt/a-ok");
        let third = PathBuf::from("/mnt/a-dup");
        let mut calls = Vec::new();

        let frozen = freeze_mounts_with(
            vec![first.clone(), second.clone(), third],
            |_| Some(100),
            |path| {
                calls.push(path.to_path_buf());
                if path == first {
                    Err(io::Error::from_raw_os_error(libc::EACCES))
                } else {
                    Ok(())
                }
            },
        );

        assert_eq!(calls, vec![first, second.clone()]);
        assert_eq!(frozen.len(), 1);
        assert_eq!(frozen, vec![second]);
    }

    #[test]
    fn repeated_quiesce_with_ebusy_preserves_stored_mounts_for_thaw() {
        let root = PathBuf::from("/mnt/root");
        let root_bind = PathBuf::from("/mnt/root-bind");
        let data = PathBuf::from("/mnt/data");
        let mut stored = Vec::new();

        // First quiesce freezes /mnt/root (dev unknown so second call hits EBUSY
        // directly) and deduplicates nothing yet.
        let added_first = freeze_mounts_into_with(
            &mut stored,
            vec![root.clone()],
            |_| None,
            |path| {
                assert_eq!(path, root);
                Ok(())
            },
        );
        assert_eq!(added_first, 1);
        assert_eq!(stored, vec![root.clone()]);

        // Second quiesce receives EBUSY for /mnt/root and must retain it with a
        // non-zero total count so a subsequent thaw still unfreezes it.
        let added_second = freeze_mounts_into_with(
            &mut stored,
            vec![root.clone()],
            |_| None,
            |path| {
                assert_eq!(path, root);
                Err(io::Error::from_raw_os_error(libc::EBUSY))
            },
        );
        assert_eq!(added_second, 0);
        assert_eq!(stored, vec![root.clone()]);
        assert_eq!(stored.len(), 1);

        // A third quiesce with known device IDs skips already-tracked bind mounts
        // and merges newly frozen filesystems without dropping existing entries.
        let mut calls = Vec::new();
        let added_third = freeze_mounts_into_with(
            &mut stored,
            vec![root_bind, data.clone()],
            |path| match path.to_str() {
                Some("/mnt/root" | "/mnt/root-bind") => Some(100),
                Some("/mnt/data") => Some(200),
                _ => None,
            },
            |path| {
                calls.push(path.to_path_buf());
                Ok(())
            },
        );
        assert_eq!(calls, vec![data.clone()]);
        assert_eq!(added_third, 1);
        assert_eq!(stored, vec![root.clone(), data.clone()]);

        // Merging a duplicate path keeps count unchanged.
        assert_eq!(merge_frozen_mounts(&mut stored, vec![root]), 0);
        assert_eq!(stored.len(), 2);

        // Simulated thaw sees both mount points once each and clears the list.
        let thawed: Vec<PathBuf> = std::mem::take(&mut stored);
        assert_eq!(thawed, vec![PathBuf::from("/mnt/root"), data]);
        assert!(stored.is_empty());
    }
}
