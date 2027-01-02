//! Guest init filesystems and writable runtime directories.
//!
//! Mounts tmpfs on directories that require local filesystem semantics
//! (e.g., open-unlink-fstat pattern) which virtio-fs doesn't support.

use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use nix::mount::{mount, umount2, MntFlags, MsFlags};
use nix::sys::statfs::{statfs, PROC_SUPER_MAGIC, TMPFS_MAGIC};
use nix::unistd::{chdir, chroot};
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MountInfo<'a> {
    parent_id: u64,
    mount_point: &'a str,
    fs_type: &'a str,
}

/// Mount the filesystems normally supplied by init.krun. Only guest PID 1 calls
/// this, before the zygote forks, so its descendants inherit the writable paths.
pub(crate) fn mount_init_filesystems() -> BoxliteResult<()> {
    let restricted =
        MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC | MsFlags::MS_NODEV | MsFlags::MS_RELATIME;
    let mut directories = fs::DirBuilder::new();
    directories.recursive(true).mode(0o755);

    // /proc must exist before mountinfo can validate the other mount points.
    // statx also detects a bind mount here, even on the root filesystem.
    let mounted_proc = ensure_proc_mounted(&directories, restricted)?;

    // Check the live mount ID against one snapshot. Record our new mounts
    // as we go because /dev and /sys can change the IDs seen by their children.
    let mut mountinfo = read_mountinfo()?;
    let mut mounts = parse_mountinfo(&mountinfo)?;

    // Linux forbids pivot_root on the uncovered initial rootfs (no parent mount).
    // When booting directly from initramfs, promote / via bind+move so container
    // pivot_root succeeds while keeping non-initramfs boot paths untouched.
    let root_mount_id = mount_id(Path::new("/"))?;
    let promoted = needs_rootfs_promotion(&mounts, root_mount_id);
    let remount_root_ro = promoted || needs_readonly_root_remount(&mounts, root_mount_id);
    if promoted {
        drop(mounts);
        promote_initial_rootfs(&directories, mounted_proc, restricted)?;
        mountinfo = read_mountinfo()?;
        mounts = parse_mountinfo(&mountinfo)?;
    }

    for (path, filesystem, flags) in [
        ("/dev", "devtmpfs", MsFlags::MS_RELATIME),
        ("/sys", "sysfs", restricted),
        ("/sys/fs/cgroup", "cgroup2", restricted),
        (
            "/dev/pts",
            "devpts",
            MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC | MsFlags::MS_RELATIME,
        ),
        (
            "/dev/shm",
            "tmpfs",
            MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC | MsFlags::MS_RELATIME,
        ),
    ] {
        directories.create(path)?;
        if !mounted_as(&mounts, path, filesystem)? {
            mount(
                Some(filesystem),
                path,
                Some(filesystem),
                flags,
                None::<&str>,
            )
            .map_err(|e| BoxliteError::Internal(format!("mount {filesystem} on {path}: {e}")))?;
            mounts.insert(
                mount_id(Path::new(path))?,
                MountInfo {
                    parent_id: 0,
                    mount_point: path,
                    fs_type: filesystem,
                },
            );
        }
    }

    // Kernels without tracefs can still boot and serve guest RPCs.
    #[cfg(feature = "ebpf-memory-pressure")]
    if let Err(error) = mount_tracefs(&directories, &mounts, restricted) {
        tracing::warn!(%error, "tracefs unavailable for memory pressure events");
    }

    match std::os::unix::fs::symlink("/proc/self/fd", "/dev/fd") {
        Ok(()) => (),
        Err(e)
            if e.kind() == std::io::ErrorKind::AlreadyExists
                && fs::read_link("/dev/fd")? == Path::new("/proc/self/fd") => {}
        Err(e) => {
            return Err(BoxliteError::Internal(format!(
                "create /dev/fd symlink: {e}"
            )));
        }
    }
    mount(
        None::<&str>,
        "/",
        None::<&str>,
        MsFlags::MS_REC | MsFlags::MS_SHARED,
        None::<&str>,
    )
    .map_err(|e| BoxliteError::Internal(format!("make guest root shared: {e}")))?;

    // Keep libkrun's existing tmpfs behavior. Init additionally rejects an
    // unexpected mount rather than hiding it under another filesystem.
    for cfg in TMPFS_MOUNTS {
        directories.create(cfg.path)?;
        if !mounted_as(&mounts, cfg.path, "tmpfs")? {
            mount_tmpfs(cfg, false)?;
        }
    }

    // Keep the initramfs guest root read-only while leaving child mounts
    // (/dev, /proc, /sys, /tmp, /var/tmp, /run) writable.
    if remount_root_ro {
        mount(
            None::<&str>,
            "/",
            None::<&str>,
            MsFlags::MS_REMOUNT | MsFlags::MS_BIND | MsFlags::MS_RDONLY,
            None::<&str>,
        )
        .map_err(|e| BoxliteError::Internal(format!("remount guest root read-only: {e}")))?;
    }
    Ok(())
}

#[cfg(feature = "ebpf-memory-pressure")]
fn mount_tracefs(
    directories: &fs::DirBuilder,
    mounts: &HashMap<u64, MountInfo<'_>>,
    flags: MsFlags,
) -> BoxliteResult<()> {
    let path = "/sys/kernel/tracing";
    directories.create(path)?;
    if !mounted_as(mounts, path, "tracefs")? {
        mount(Some("tracefs"), path, Some("tracefs"), flags, None::<&str>)
            .map_err(|error| BoxliteError::Internal(format!("mount tracefs: {error}")))?;
    }
    Ok(())
}

fn ensure_proc_mounted(directories: &fs::DirBuilder, restricted: MsFlags) -> BoxliteResult<bool> {
    directories.create("/proc")?;
    let proc_type = statfs("/proc")
        .map_err(|e| BoxliteError::Internal(format!("statfs /proc: {e}")))?
        .filesystem_type();
    if proc_type != PROC_SUPER_MAGIC {
        if mount_id(Path::new("/proc"))? != mount_id(Path::new("/"))? {
            return Err(BoxliteError::Internal(format!(
                "/proc has an unexpected filesystem: {proc_type:?}"
            )));
        }
        mount(
            Some("proc"),
            "/proc",
            Some("proc"),
            restricted,
            None::<&str>,
        )
        .map_err(|e| BoxliteError::Internal(format!("mount proc on /proc: {e}")))?;
        return Ok(true);
    }
    Ok(false)
}

fn read_mountinfo() -> BoxliteResult<String> {
    fs::read_to_string("/proc/self/mountinfo")
        .map_err(|e| BoxliteError::Internal(format!("read mountinfo: {e}")))
}

fn parse_mountinfo(mountinfo: &str) -> BoxliteResult<HashMap<u64, MountInfo<'_>>> {
    let mut mounts = HashMap::new();
    for (index, line) in mountinfo.lines().enumerate() {
        let (id, parent_id, mount_point, fs_type) =
            parse_mountinfo_line(line).ok_or_else(|| {
                BoxliteError::Internal(format!("invalid mountinfo line {}", index + 1))
            })?;
        mounts.insert(
            id,
            MountInfo {
                parent_id,
                mount_point,
                fs_type,
            },
        );
    }
    Ok(mounts)
}

fn parse_mountinfo_line(line: &str) -> Option<(u64, u64, &str, &str)> {
    let mut fields = line.split_ascii_whitespace();
    let id = fields.next()?.parse().ok()?;
    let parent_id = fields.next()?.parse().ok()?;
    let mount_point = fields.nth(2)?;
    fields.next()?; // mount options
    fields.find(|field| *field == "-")?;
    let fs_type = fields.next()?;
    Some((id, parent_id, mount_point, fs_type))
}

fn needs_rootfs_promotion(mounts: &HashMap<u64, MountInfo<'_>>, root_mount_id: u64) -> bool {
    mounts
        .get(&root_mount_id)
        .is_some_and(|root| root.mount_point == "/" && root_mount_id == root.parent_id)
}

fn needs_readonly_root_remount(mounts: &HashMap<u64, MountInfo<'_>>, root_mount_id: u64) -> bool {
    mounts.get(&root_mount_id).is_some_and(|root| {
        root.mount_point == "/"
            && (root_mount_id == root.parent_id
                || matches!(root.fs_type, "rootfs" | "ramfs" | "tmpfs"))
    })
}

fn promote_initial_rootfs(
    directories: &fs::DirBuilder,
    mounted_proc: bool,
    restricted: MsFlags,
) -> BoxliteResult<()> {
    const PROMOTE_DIR: &str = "/.boxlite-root";

    for dir in ["/dev", "/proc", "/sys", "/tmp", "/var/tmp", "/run"] {
        directories.create(dir)?;
    }

    // Create the temporary mount point exclusively so a pre-existing directory
    // fails immediately without ever being removed on cleanup.
    fs::create_dir(PROMOTE_DIR)
        .map_err(|e| BoxliteError::Internal(format!("create {PROMOTE_DIR}: {e}")))?;

    if mounted_proc {
        if let Err(e) = umount2("/proc", MntFlags::empty()) {
            let _ = fs::remove_dir(PROMOTE_DIR);
            return Err(BoxliteError::Internal(format!(
                "umount /proc before rootfs switch: {e}"
            )));
        }
    }

    if let Err(e) = mount(
        Some("/"),
        PROMOTE_DIR,
        None::<&str>,
        MsFlags::MS_BIND | MsFlags::MS_REC,
        None::<&str>,
    ) {
        let _ = fs::remove_dir(PROMOTE_DIR);
        return Err(BoxliteError::Internal(format!(
            "bind mount / to {PROMOTE_DIR}: {e}"
        )));
    }

    // Mark the underlying initial rootfs mount read-only (MNT_READONLY) before
    // moving the new bind mount over it, so descriptors retained on the old
    // mount (such as /proc/1/exe) do not reference a writable mount.
    if let Err(e) = mount(
        None::<&str>,
        "/",
        None::<&str>,
        MsFlags::MS_REMOUNT | MsFlags::MS_BIND | MsFlags::MS_RDONLY,
        None::<&str>,
    ) {
        let _ = umount2(PROMOTE_DIR, MntFlags::MNT_DETACH);
        let _ = fs::remove_dir(PROMOTE_DIR);
        return Err(BoxliteError::Internal(format!(
            "remount initial rootfs read-only: {e}"
        )));
    }

    let rollback_before_move = || {
        let _ = chdir("/");
        let _ = mount(
            None::<&str>,
            "/",
            None::<&str>,
            MsFlags::MS_REMOUNT | MsFlags::MS_BIND,
            None::<&str>,
        );
        let _ = umount2(PROMOTE_DIR, MntFlags::MNT_DETACH);
        let _ = fs::remove_dir(PROMOTE_DIR);
    };

    if let Err(e) = chdir(PROMOTE_DIR) {
        rollback_before_move();
        return Err(BoxliteError::Internal(format!("chdir {PROMOTE_DIR}: {e}")));
    }

    if let Err(e) = mount(Some("."), "/", None::<&str>, MsFlags::MS_MOVE, None::<&str>) {
        rollback_before_move();
        return Err(BoxliteError::Internal(format!(
            "move {PROMOTE_DIR} to /: {e}"
        )));
    }

    if let Err(e) = chroot(".") {
        // After MS_MOVE, the bind mount sits at / and cwd "." is on it;
        // PROMOTE_DIR is no longer a mount point. Detach via ".", return to
        // the old root, restore it writable, and remove the temporary dir.
        let _ = umount2(".", MntFlags::MNT_DETACH);
        let _ = chdir("/");
        let _ = mount(
            None::<&str>,
            "/",
            None::<&str>,
            MsFlags::MS_REMOUNT | MsFlags::MS_BIND,
            None::<&str>,
        );
        let _ = fs::remove_dir(PROMOTE_DIR);
        return Err(BoxliteError::Internal(format!("chroot to new /: {e}")));
    }
    chdir("/").map_err(|e| BoxliteError::Internal(format!("chdir to new /: {e}")))?;
    fs::remove_dir(PROMOTE_DIR)
        .map_err(|e| BoxliteError::Internal(format!("remove {PROMOTE_DIR}: {e}")))?;

    ensure_proc_mounted(directories, restricted)?;
    Ok(())
}

fn mounted_as(
    mounts: &HashMap<u64, MountInfo<'_>>,
    path: &str,
    expected: &str,
) -> BoxliteResult<bool> {
    let id = mount_id(Path::new(path))?;
    let info = mounts.get(&id).ok_or_else(|| {
        BoxliteError::Internal(format!("mount {id} for {path} missing from mountinfo"))
    })?;
    // All paths checked here are fixed ASCII paths that mountinfo never escapes.
    if info.mount_point != path {
        return Ok(false);
    }
    if info.fs_type != expected {
        return Err(BoxliteError::Internal(format!(
            "{path} is mounted as {}, expected {expected}",
            info.fs_type
        )));
    }
    Ok(true)
}

fn mount_id(path: &Path) -> BoxliteResult<u64> {
    use rustix::fs::{statx, AtFlags, StatxFlags, CWD};
    let stat = statx(CWD, path, AtFlags::empty(), StatxFlags::MNT_ID).map_err(|e| {
        BoxliteError::Internal(format!("statx mount ID for {}: {e}", path.display()))
    })?;
    if !StatxFlags::from_bits_retain(stat.stx_mask).contains(StatxFlags::MNT_ID) {
        return Err(BoxliteError::Internal(format!(
            "kernel did not return a mount ID for {}",
            path.display()
        )));
    }
    Ok(stat.stx_mnt_id)
}

/// tmpfs mount configuration
struct TmpfsMount {
    path: &'static str,
    options: &'static str,
}

/// Directories that need tmpfs
const TMPFS_MOUNTS: &[TmpfsMount] = &[
    TmpfsMount {
        path: "/tmp",
        options: "mode=1777",
    },
    TmpfsMount {
        path: "/var/tmp",
        options: "mode=1777",
    },
    TmpfsMount {
        path: "/run",
        options: "mode=0755",
    },
];

/// Mount essential tmpfs directories
///
/// Called early in guest startup, before gRPC server starts.
/// These mounts are needed because virtio-fs doesn't support the
/// open-unlink-fstat pattern used by apt and other tools.
pub fn mount_essential_tmpfs() -> BoxliteResult<()> {
    tracing::debug!("Mounting essential tmpfs directories");

    for cfg in TMPFS_MOUNTS {
        if !is_tmpfs(Path::new(cfg.path))? {
            mount_tmpfs(cfg, true)?;
        }
    }

    Ok(())
}

fn mount_tmpfs(cfg: &TmpfsMount, ensure_dir: bool) -> BoxliteResult<()> {
    let path = Path::new(cfg.path);

    if ensure_dir {
        fs::create_dir_all(path)
            .map_err(|e| BoxliteError::Internal(format!("Failed to create {}: {}", cfg.path, e)))?;
    }

    // Pass mode directly in tmpfs mount options to avoid a separate chmod syscall.
    tracing::debug!("Attempting to mount tmpfs on {}", cfg.path);
    if let Err(e) = mount(
        Some("tmpfs"),
        path,
        Some("tmpfs"),
        MsFlags::empty(),
        Some(cfg.options),
    ) {
        // Log debug info on failure
        tracing::error!(
            "Failed to mount tmpfs on {}: {} (errno: {:?})",
            cfg.path,
            e,
            e
        );
        if let Ok(mounts) = fs::read_to_string("/proc/mounts") {
            tracing::debug!("Current mounts:\n{}", mounts);
        }
        return Err(BoxliteError::Internal(format!(
            "Failed to mount tmpfs on {}: {}",
            cfg.path, e
        )));
    }

    tracing::debug!("Mounted tmpfs on {}", cfg.path);
    Ok(())
}

fn is_tmpfs(path: &Path) -> BoxliteResult<bool> {
    match statfs(path) {
        // An inherited tmpfs is not a mount at this path; the new mount
        // still needs its own permissions. All callers use non-root paths.
        Ok(stat) if stat.filesystem_type() == TMPFS_MAGIC => {
            Ok(mount_id(path)? != mount_id(path.parent().expect("tmpfs mount has a parent"))?)
        }
        Ok(_) | Err(nix::errno::Errno::ENOENT) => Ok(false),
        Err(e) => Err(BoxliteError::Internal(format!(
            "statfs {}: {e}",
            path.display()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_mountinfo_line_parses_standard_and_optional_fields() {
        assert_eq!(
            parse_mountinfo_line("1 1 0:2 / / rw - rootfs rootfs rw"),
            Some((1, 1, "/", "rootfs"))
        );
        assert_eq!(
            parse_mountinfo_line("25 1 254:0 / / rw,relatime shared:1 - ext4 /dev/vda rw"),
            Some((25, 1, "/", "ext4"))
        );
        assert_eq!(
            parse_mountinfo_line(
                "36 25 0:21 / /proc rw,nosuid,nodev,noexec,relatime shared:2 master:1 - proc proc rw"
            ),
            Some((36, 25, "/proc", "proc"))
        );
    }

    #[test]
    fn parse_mountinfo_line_rejects_malformed_lines() {
        for malformed in [
            "",
            "abc 1 0:2 / / rw - rootfs rootfs rw",
            "1 xyz 0:2 / / rw - rootfs rootfs rw",
            "1 1 0:2 / / rw rootfs rootfs rw",
            "1 1 0:2 / / rw -",
            "1 1 0:2 /",
        ] {
            assert_eq!(parse_mountinfo_line(malformed), None, "line: {malformed}");
        }
    }

    #[test]
    fn traditional_initramfs_needs_promotion_and_readonly_remount() {
        let mountinfo = "1 1 0:2 / / rw - rootfs rootfs rw\n\
                         2 1 0:5 / /proc rw,nosuid,nodev,noexec,relatime - proc proc rw\n";
        let mounts = parse_mountinfo(mountinfo).unwrap();
        assert!(needs_rootfs_promotion(&mounts, 1));
        assert!(needs_readonly_root_remount(&mounts, 1));

        let self_parent_tmpfs = "1 1 0:2 / / rw - tmpfs rootfs rw\n";
        let mounts = parse_mountinfo(self_parent_tmpfs).unwrap();
        assert!(needs_rootfs_promotion(&mounts, 1));
        assert!(needs_readonly_root_remount(&mounts, 1));
    }

    #[test]
    fn nullfs_parented_initramfs_skips_promotion_but_remounts_readonly() {
        let nullfs_rootfs = "1 1 0:1 / / ro - nullfs nullfs ro\n\
                             2 1 0:2 / / rw - rootfs rootfs rw\n";
        let mounts = parse_mountinfo(nullfs_rootfs).unwrap();
        assert!(!needs_rootfs_promotion(&mounts, 2));
        assert!(needs_readonly_root_remount(&mounts, 2));

        let nullfs_tmpfs = "1 1 0:1 / / ro - nullfs nullfs ro\n\
                            15 1 0:2 / / rw - tmpfs tmpfs rw\n";
        let mounts = parse_mountinfo(nullfs_tmpfs).unwrap();
        assert!(!needs_rootfs_promotion(&mounts, 15));
        assert!(needs_readonly_root_remount(&mounts, 15));

        let nullfs_ramfs = "1 1 0:1 / / ro - nullfs nullfs ro\n\
                            16 1 0:2 / / rw - ramfs ramfs rw\n";
        let mounts = parse_mountinfo(nullfs_ramfs).unwrap();
        assert!(!needs_rootfs_promotion(&mounts, 16));
        assert!(needs_readonly_root_remount(&mounts, 16));
    }

    #[test]
    fn ext4_covering_rootfs_needs_neither_promotion_nor_readonly_remount() {
        let ext4_mountinfo = "1 1 0:2 / / rw - rootfs rootfs rw\n\
                              25 1 254:0 / / rw,relatime shared:1 - ext4 /dev/vda rw\n\
                              26 25 0:5 / /proc rw,nosuid,nodev,noexec,relatime - proc proc rw\n";
        let mounts = parse_mountinfo(ext4_mountinfo).unwrap();
        assert!(!needs_rootfs_promotion(&mounts, 25));
        assert!(!needs_readonly_root_remount(&mounts, 25));
    }

    #[test]
    fn missing_root_mount_id_returns_false_for_both_checks() {
        let mounts = parse_mountinfo("1 1 0:2 / / rw - rootfs rootfs rw\n").unwrap();
        assert!(!needs_rootfs_promotion(&mounts, 99));
        assert!(!needs_readonly_root_remount(&mounts, 99));
    }
}
