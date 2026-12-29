// Copyright 2025 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! Landlock LSM filesystem, network, and scope restrictions for native Linux isolation.
//!
//! Enforces strict ABI v6 (`CompatLevel::HardRequirement`) with no silent `BestEffort`
//! downgrade. Uses a split parent/child pattern:
//!
//! 1. **Parent process** (before fork/clone3): Builds a ruleset [`OwnedFd`] (created
//!    with `O_CLOEXEC` by the kernel) via [`build_landlock_ruleset_fd`].
//! 2. **Child process** (`clone3` child or `pre_exec` hook): Calls
//!    [`restrict_self_raw`], which executes `SYS_landlock_restrict_self` and `SYS_close`
//!    via inline assembly only (zero libc/TLS/GOT access).
//!
//! Note on Landlock ABI v6 scope limits: `Scope::AbstractUnixSocket` restricts only
//! abstract Unix sockets, and ABI v6 does not provide a `RESOLVE_UNIX` right for
//! pathname Unix socket `connect(2)`.

use crate::jailer::error::{IsolationError, JailerError};
use crate::jailer::sandbox::{PathAccess, SandboxContext, UnixSocketAccess};
use boxlite_shared::errors::BoxliteError;
use landlock::{
    ABI, Access, AccessFs, AccessNet, BitFlags, CompatLevel, Compatible, PathBeneath, Ruleset,
    RulesetAttr, RulesetCreated, RulesetCreatedAttr, RulesetError, Scope,
};
use std::collections::HashSet;
use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Minimum Landlock ABI required by the native Linux jailer (Linux 6.12+).
///
/// ABI v6 provides `AccessFs` (incl. `REFER`, `TRUNCATE`, `IOCTL_DEV`),
/// `AccessNet` (TCP bind/connect), and `Scope` (`ABSTRACT_UNIX_SOCKET`, `SIGNAL`).
pub const MIN_NATIVE_LANDLOCK_ABI: u32 = 6;

/// Target Landlock ABI used for every ruleset.
pub const TARGET_ABI: ABI = ABI::V6;

const LANDLOCK_CREATE_RULESET_VERSION: libc::c_uint = 1;

/// Host transparent hugepage status file granted read-only only when THP is enabled.
const THP_ENABLED_PATH: &str = "/sys/kernel/mm/transparent_hugepage/enabled";

/// System directories granted read-only access (no wholesale `/etc`, `/dev`, `/proc`, `/tmp`).
const SYSTEM_READ_DIRS: &[&str] = &[
    "/usr",
    "/lib",
    "/lib64",
    "/bin",
    "/sbin",
    "/etc/ld.so.conf.d",
];

/// Individual system config files granted read-only access.
const SYSTEM_READ_FILES: &[&str] = &["/etc/ld.so.cache", "/etc/ld.so.conf", "/etc/localtime"];

/// Minimal read-only procfs/sysfs entries required by shim, hypervisor, and gvproxy.
///
/// Intentionally excludes wholesale `/proc` and `/proc/self` (parent TGID != child TGID).
const SYSTEM_PROC_SYS_READ_PATHS: &[&str] = &[
    "/proc/cpuinfo",
    "/proc/stat",
    "/proc/meminfo",
    "/proc/version",
    "/proc/filesystems",
    "/proc/sys/net/core/somaxconn",
    "/proc/sys/vm/overcommit_memory",
    "/proc/sys/kernel/osrelease",
    "/sys/devices/system/cpu",
    "/sys/devices/system/node",
];

/// Basic character devices granted `ReadFile | WriteFile` (no `IoctlDev`).
const SYSTEM_BASIC_DEVICES: &[&str] = &["/dev/null", "/dev/zero", "/dev/urandom", "/dev/random"];

/// Hypervisor device granted `ReadFile | WriteFile | IoctlDev`.
const SYSTEM_IOCTL_DEVICES: &[&str] = &["/dev/kvm"];

/// Network device granted `ReadFile | WriteFile | IoctlDev` when `network_enabled`.
const NETWORK_IOCTL_DEVICES: &[&str] = &["/dev/net/tun"];

/// DNS and NSS config files granted read-only when `network_enabled`.
const NETWORK_ETC_READ_FILES: &[&str] = &["/etc/hosts", "/etc/nsswitch.conf", "/etc/resolv.conf"];

/// Explicit trusted directories allowed to receive `AccessFs::ReadFile` when
/// `/etc/resolv.conf` resolves into them (prevents atomic stub replacement from
/// breaking DNS without granting arbitrary parent directories).
const TRUSTED_RESOLV_PARENT_DIRS: &[&str] = &[
    "/run/systemd/resolve",
    "/var/run/systemd/resolve",
    "/run/NetworkManager",
    "/var/run/NetworkManager",
    "/run/resolvconf",
    "/var/run/resolvconf",
    "/run/connman",
    "/var/run/connman",
];

#[cfg(target_arch = "x86_64")]
const SYS_LANDLOCK_RESTRICT_SELF: usize = 446;
#[cfg(target_arch = "x86_64")]
const SYS_CLOSE: usize = 3;

#[cfg(target_arch = "aarch64")]
const SYS_LANDLOCK_RESTRICT_SELF: usize = 446;
#[cfg(target_arch = "aarch64")]
const SYS_CLOSE: usize = 57;

/// Filesystem target classification used to enforce least-privilege access flags
/// and avoid passing directory-only bits to non-directory inodes (`EINVAL`).
///
/// Device variants (`BasicDevice`, `IoctlDevice`) are only constructed from the
/// hardcoded device allowlists above — never from generic `PathAccess` entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathKind {
    Directory,
    RegularFile,
    BasicDevice,
    IoctlDevice,
}

/// Classify a non-device inode mode from `fstat(2)`.
///
/// Character devices (`S_IFCHR`), block devices (`S_IFBLK`), and other special
/// non-directory/non-regular modes return `None` so generic `PathAccess` rules
/// can never grant device access or `IoctlDev`.
fn classify_non_device_mode(mode: libc::mode_t) -> Option<PathKind> {
    match mode & libc::S_IFMT {
        libc::S_IFDIR => Some(PathKind::Directory),
        libc::S_IFREG => Some(PathKind::RegularFile),
        _ => None,
    }
}

fn access_fs_for_kind(kind: PathKind, writable: bool) -> BitFlags<AccessFs> {
    match kind {
        PathKind::Directory => {
            if writable {
                // Allow ordinary files, dirs, FIFOs, and Unix sockets under mounted
                // directories, but strip device ioctl and device-node creation rights.
                AccessFs::from_all(TARGET_ABI)
                    & !(AccessFs::IoctlDev | AccessFs::MakeChar | AccessFs::MakeBlock)
            } else {
                AccessFs::from_read(TARGET_ABI)
            }
        }
        PathKind::RegularFile => {
            if writable {
                AccessFs::ReadFile | AccessFs::WriteFile | AccessFs::Truncate
            } else {
                AccessFs::ReadFile | AccessFs::Execute
            }
        }
        PathKind::BasicDevice => {
            if writable {
                AccessFs::ReadFile | AccessFs::WriteFile
            } else {
                AccessFs::ReadFile.into()
            }
        }
        PathKind::IoctlDevice => {
            if writable {
                AccessFs::ReadFile | AccessFs::WriteFile | AccessFs::IoctlDev
            } else {
                AccessFs::ReadFile.into()
            }
        }
    }
}

/// Deduplication key tied to the exact opened inode `(st_dev, st_ino)` plus access mask.
type RuleKey = (libc::dev_t, libc::ino_t, u64);

fn open_path_fd(path: &Path, extra_flags: i32) -> Result<OwnedFd, std::io::Error> {
    let cpath = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))?;
    let raw = unsafe { libc::open(cpath.as_ptr(), libc::O_PATH | libc::O_CLOEXEC | extra_flags) };
    if raw < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `raw` is a newly opened descriptor owned exclusively by this `OwnedFd`.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

fn fstat_fd(fd: &OwnedFd) -> Result<libc::stat, std::io::Error> {
    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    let ret = unsafe { libc::fstat(fd.as_raw_fd(), st.as_mut_ptr()) };
    if ret != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fstat` succeeded and fully initialized `st`.
    Ok(unsafe { st.assume_init() })
}

fn is_trusted_resolv_parent(parent: &Path) -> bool {
    TRUSTED_RESOLV_PARENT_DIRS.iter().any(|allowed| {
        let allowed_path = Path::new(allowed);
        if parent == allowed_path {
            return true;
        }
        allowed_path
            .canonicalize()
            .ok()
            .is_some_and(|canon| canon == parent)
    })
}

fn lstat_is_symlink(path: &Path) -> Result<bool, std::io::Error> {
    let cpath = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))?;
    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    let ret = unsafe { libc::lstat(cpath.as_ptr(), st.as_mut_ptr()) };
    if ret != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `lstat` succeeded and initialized `st`.
    let st = unsafe { st.assume_init() };
    Ok((st.st_mode & libc::S_IFMT) == libc::S_IFLNK)
}

fn symlink_targets_required(
    link_path: &Path,
    required_inodes: &HashSet<(libc::dev_t, libc::ino_t)>,
) -> bool {
    let Ok(target) = std::fs::read_link(link_path) else {
        return false;
    };
    let abs_target = if target.is_absolute() {
        target
    } else if let Some(parent) = link_path.parent() {
        parent.join(target)
    } else {
        return false;
    };
    let Ok(fd) = open_path_fd(&abs_target, libc::O_NOFOLLOW | libc::O_DIRECTORY) else {
        return false;
    };
    let Ok(st) = fstat_fd(&fd) else {
        return false;
    };
    required_inodes.contains(&(st.st_dev, st.st_ino))
}

/// Pinned inode descriptor and metadata captured once in Phase 1, validated in Phase 2,
/// and passed directly to Landlock `add_rule` in Phase 3 (zero second `open()`).
struct PinnedRule {
    fd: OwnedFd,
    st: libc::stat,
    access: BitFlags<AccessFs>,
    resolved_path: PathBuf,
    label: PathBuf,
}

fn fd_authoritative_path(fd: &OwnedFd, label: &Path) -> Result<PathBuf, JailerError> {
    let link = format!("/proc/self/fd/{}", fd.as_raw_fd());
    let resolved = std::fs::read_link(&link).map_err(|e| {
        map_landlock_msg(&format!(
            "resolve authoritative path for {} via {link}: {e}",
            label.display()
        ))
    })?;
    if !resolved.is_absolute() {
        return Err(map_landlock_msg(&format!(
            "authoritative path for {} is not absolute: {}",
            label.display(),
            resolved.display()
        )));
    }
    if resolved.as_os_str().as_bytes().ends_with(b" (deleted)") {
        return Err(map_landlock_msg(&format!(
            "authoritative path for {} refers to a deleted inode: {}",
            label.display(),
            resolved.display()
        )));
    }
    Ok(resolved)
}

fn collect_ancestor_inodes_from_dir_fd(
    start_fd: &OwnedFd,
    out: &mut HashSet<(libc::dev_t, libc::ino_t)>,
) -> Result<(), JailerError> {
    let start_st = fstat_fd(start_fd)
        .map_err(|e| map_landlock_msg(&format!("fstat directory fd for ancestor walk: {e}")))?;
    let mut cur_id = (start_st.st_dev, start_st.st_ino);
    out.insert(cur_id);

    let raw_dup = unsafe { libc::fcntl(start_fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if raw_dup < 0 {
        return Err(map_landlock_msg(&format!(
            "dup directory fd for ancestor walk: {}",
            std::io::Error::last_os_error()
        )));
    }
    // SAFETY: `raw_dup` is a freshly duplicated descriptor owned by `cur_fd`.
    let mut cur_fd = unsafe { OwnedFd::from_raw_fd(raw_dup) };

    loop {
        let parent_raw = unsafe {
            libc::openat(
                cur_fd.as_raw_fd(),
                c"..".as_ptr(),
                libc::O_PATH | libc::O_CLOEXEC | libc::O_DIRECTORY,
            )
        };
        if parent_raw < 0 {
            return Err(map_landlock_msg(&format!(
                "openat(..) during ancestor inode walk failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        // SAFETY: `parent_raw` is a newly opened directory descriptor owned by `parent_fd`.
        let parent_fd = unsafe { OwnedFd::from_raw_fd(parent_raw) };
        let parent_st = fstat_fd(&parent_fd).map_err(|e| {
            map_landlock_msg(&format!("fstat parent dir during ancestor walk: {e}"))
        })?;
        let parent_id = (parent_st.st_dev, parent_st.st_ino);
        if parent_id == cur_id {
            break;
        }
        out.insert(parent_id);
        cur_id = parent_id;
        cur_fd = parent_fd;
    }

    Ok(())
}

fn collect_ancestor_inodes_for_path(
    path: &Path,
    out: &mut HashSet<(libc::dev_t, libc::ino_t)>,
) -> Result<(), JailerError> {
    let mut cur = path;
    loop {
        match open_path_fd(cur, libc::O_DIRECTORY) {
            Ok(fd) => return collect_ancestor_inodes_from_dir_fd(&fd, out),
            Err(err) if matches!(err.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) => {
                match cur.parent() {
                    Some(parent) if !parent.as_os_str().is_empty() && parent != cur => cur = parent,
                    _ => {
                        return Err(map_landlock_msg(&format!(
                            "no existing ancestor directory found for protected path {}",
                            path.display()
                        )));
                    }
                }
            }
            Err(err) => {
                return Err(map_landlock_msg(&format!(
                    "open ancestor directory {} for protected path {}: {err}",
                    cur.display(),
                    path.display()
                )));
            }
        }
    }
}

/// Entry parsed from `/proc/self/mountinfo` used to detect cross-bind-mount aliases.
struct MountEntry {
    dev: String,
    fs_root: PathBuf,
    mount_point: PathBuf,
}

fn unescape_mountinfo_field(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            let esc = &bytes[i + 1..i + 4];
            if let Ok(s) = std::str::from_utf8(esc)
                && let Ok(val) = u8::from_str_radix(s, 8)
            {
                out.push(val);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_mountinfo(content: &str) -> Vec<MountEntry> {
    content
        .lines()
        .filter_map(|line| {
            let mut fields = line.split(' ');
            let _mount_id = fields.next()?;
            let _parent_id = fields.next()?;
            let dev = fields.next()?;
            let raw_root = fields.next()?;
            let raw_mount_point = fields.next()?;
            Some(MountEntry {
                dev: dev.to_owned(),
                fs_root: PathBuf::from(unescape_mountinfo_field(raw_root)),
                mount_point: PathBuf::from(unescape_mountinfo_field(raw_mount_point)),
            })
        })
        .collect()
}

fn join_fs_root(fs_root: &Path, rel: &Path) -> PathBuf {
    if rel.as_os_str().is_empty() {
        fs_root.to_path_buf()
    } else {
        fs_root.join(rel)
    }
}

fn resolve_fs_internal_path(mounts: &[MountEntry], path: &Path) -> Option<(String, PathBuf)> {
    let best = mounts
        .iter()
        .filter(|m| path.starts_with(&m.mount_point))
        .max_by_key(|m| m.mount_point.components().count())?;
    let rel = path.strip_prefix(&best.mount_point).ok()?;
    Some((best.dev.clone(), join_fs_root(&best.fs_root, rel)))
}

fn validate_mountinfo_conflicts(
    mounts: &[MountEntry],
    rw_paths: &[&Path],
    ro_paths: &[&Path],
) -> Result<(), JailerError> {
    let ro_coords: Vec<(&Path, String, PathBuf)> = ro_paths
        .iter()
        .filter_map(|&ro| {
            resolve_fs_internal_path(mounts, ro).map(|(dev, fs_path)| (ro, dev, fs_path))
        })
        .collect();

    for &rw in rw_paths {
        let Some((rw_dev, rw_fs_path)) = resolve_fs_internal_path(mounts, rw) else {
            continue;
        };
        for &(ro, ref ro_dev, ref ro_fs_path) in &ro_coords {
            if rw_dev == *ro_dev
                && (ro_fs_path.starts_with(&rw_fs_path) || rw_fs_path.starts_with(ro_fs_path))
            {
                return Err(map_landlock_msg(&format!(
                    "writable path {} (fs {}:{}) overlaps protected read-only path {} (fs {}:{}) via mount alias",
                    rw.display(),
                    rw_dev,
                    rw_fs_path.display(),
                    ro.display(),
                    ro_dev,
                    ro_fs_path.display()
                )));
            }
        }
    }
    Ok(())
}

fn read_self_mountinfo() -> Result<Vec<MountEntry>, JailerError> {
    let content = std::fs::read_to_string("/proc/self/mountinfo")
        .map_err(|e| map_landlock_msg(&format!("read /proc/self/mountinfo: {e}")))?;
    let mounts = parse_mountinfo(&content);
    if mounts.is_empty() {
        return Err(map_landlock_msg(
            "/proc/self/mountinfo parsed zero mount entries",
        ));
    }
    Ok(mounts)
}

fn lexical_normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Phase 2: Fail closed if any pinned writable rule collides with any protected
/// read-only rule by direct inode alias, ancestor directory inode alias (covering
/// hardlinks and cross-bind-mount parent aliases), filesystem-internal path alias
/// via `/proc/self/mountinfo`, or authoritative path equality/ancestry
/// (Landlock rules within one layer are additive).
///
/// Scope boundary: checks cover bidirectional conflicts across all explicitly
/// pinned rules, their ancestor directories, and same-mount/cross-bind-mount
/// aliases. This does not recursively scan writable directory trees for
/// pre-existing nested hardlink child files pointing at protected read-only files.
fn validate_pinned_rw_ro_conflicts(
    pinned_rw: &[PinnedRule],
    pinned_ro: &[PinnedRule],
    extra_ro_paths: &[PathBuf],
) -> Result<(), JailerError> {
    let mut ro_inodes: HashSet<(libc::dev_t, libc::ino_t)> =
        HashSet::with_capacity(pinned_ro.len());
    let mut ro_and_ancestor_inodes: HashSet<(libc::dev_t, libc::ino_t)> =
        HashSet::with_capacity(pinned_ro.len() * 4);
    let mut ro_resolved_paths: Vec<&Path> =
        Vec::with_capacity(pinned_ro.len() + extra_ro_paths.len());

    for ro in pinned_ro {
        let ro_id = (ro.st.st_dev, ro.st.st_ino);
        ro_inodes.insert(ro_id);
        ro_and_ancestor_inodes.insert(ro_id);
        if (ro.st.st_mode & libc::S_IFMT) == libc::S_IFDIR {
            collect_ancestor_inodes_from_dir_fd(&ro.fd, &mut ro_and_ancestor_inodes)?;
        } else if let Some(parent) = ro.resolved_path.parent() {
            collect_ancestor_inodes_for_path(parent, &mut ro_and_ancestor_inodes)?;
        }
        ro_resolved_paths.push(ro.resolved_path.as_path());
    }
    for p in extra_ro_paths {
        collect_ancestor_inodes_for_path(p, &mut ro_and_ancestor_inodes)?;
        ro_resolved_paths.push(p.as_path());
    }

    for rw in pinned_rw {
        if ro_and_ancestor_inodes.contains(&(rw.st.st_dev, rw.st.st_ino)) {
            return Err(map_landlock_msg(&format!(
                "writable path {} shares inode ({}:{}) with a protected read-only path or one of its ancestors (Landlock rules are additive and cannot revoke write access on aliased inodes or bind mounts)",
                rw.resolved_path.display(),
                rw.st.st_dev,
                rw.st.st_ino
            )));
        }
        // Reverse inode check: reject any writable path located inside a protected RO directory.
        let mut rw_ancestors = HashSet::new();
        if (rw.st.st_mode & libc::S_IFMT) == libc::S_IFDIR {
            collect_ancestor_inodes_from_dir_fd(&rw.fd, &mut rw_ancestors)?;
        } else if let Some(parent) = rw.resolved_path.parent() {
            collect_ancestor_inodes_for_path(parent, &mut rw_ancestors)?;
        }
        if let Some((dev, ino)) = rw_ancestors.iter().find(|id| ro_inodes.contains(*id)) {
            return Err(map_landlock_msg(&format!(
                "writable path {} resides beneath protected read-only inode ({dev}:{ino}) (reverse mount/inode alias)",
                rw.resolved_path.display()
            )));
        }
        for ro_path in &ro_resolved_paths {
            if ro_path.starts_with(&rw.resolved_path) || rw.resolved_path.starts_with(ro_path) {
                return Err(map_landlock_msg(&format!(
                    "writable path {} overlaps protected read-only path {} (Landlock rules are additive and cannot revoke ancestor write access)",
                    rw.resolved_path.display(),
                    ro_path.display()
                )));
            }
        }
    }

    let mounts = read_self_mountinfo()?;
    let rw_paths: Vec<&Path> = pinned_rw
        .iter()
        .map(|rw| rw.resolved_path.as_path())
        .collect();
    validate_mountinfo_conflicts(&mounts, &rw_paths, &ro_resolved_paths)?;

    Ok(())
}

/// Probe and cache the running kernel's supported Landlock ABI version.
///
/// Returns `Some(abi)` when the kernel reports ABI >= 1, or `None` when Landlock
/// is disabled or unsupported.
pub fn detect_landlock_abi() -> Option<u32> {
    static ABI_VERSION: OnceLock<Option<u32>> = OnceLock::new();
    *ABI_VERSION.get_or_init(|| {
        // SAFETY: Passing NULL attr, size 0, and LANDLOCK_CREATE_RULESET_VERSION
        // queries the kernel's Landlock ABI version without creating a descriptor.
        let ret = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                std::ptr::null::<libc::c_void>(),
                0usize,
                LANDLOCK_CREATE_RULESET_VERSION,
            )
        };
        if ret >= 1 { Some(ret as u32) } else { None }
    })
}

/// Return whether the running kernel meets [`MIN_NATIVE_LANDLOCK_ABI`].
pub fn is_native_landlock_supported() -> bool {
    detect_landlock_abi().is_some_and(|v| v >= MIN_NATIVE_LANDLOCK_ABI)
}

/// Describe why the running kernel cannot satisfy the native Landlock ABI baseline.
pub fn native_landlock_unavailable_reason() -> String {
    match detect_landlock_abi() {
        Some(abi) if abi >= MIN_NATIVE_LANDLOCK_ABI => {
            format!("Landlock ABI v{abi} meets minimum requirement v{MIN_NATIVE_LANDLOCK_ABI}")
        }
        Some(abi) => {
            let missing = match abi {
                0 | 1 => {
                    "REFER (v2), TRUNCATE (v3), AccessNet TCP (v4), IOCTL_DEV (v5), Scope (v6)"
                }
                2 => "TRUNCATE (v3), AccessNet TCP (v4), IOCTL_DEV (v5), Scope (v6)",
                3 => "AccessNet TCP (v4), IOCTL_DEV (v5), Scope (v6)",
                4 => "IOCTL_DEV (v5), Scope (v6)",
                5 => "Scope ABSTRACT_UNIX_SOCKET/SIGNAL (v6)",
                _ => "unknown ABI features",
            };
            format!(
                "kernel supports Landlock ABI v{abi}, but native jailer requires at least ABI v{MIN_NATIVE_LANDLOCK_ABI} (Linux 6.12+); missing: {missing}"
            )
        }
        None => format!(
            "Landlock LSM is unavailable on this kernel (native jailer requires Landlock ABI v{MIN_NATIVE_LANDLOCK_ABI}, Linux 6.12+)"
        ),
    }
}

/// Check whether strict native Landlock (ABI v6+) is available on the running kernel.
pub fn is_landlock_available() -> bool {
    is_native_landlock_supported()
}

fn pin_with_access_if_exists(
    path: &Path,
    access: BitFlags<AccessFs>,
) -> Result<Option<PinnedRule>, JailerError> {
    let Ok(fd) = open_path_fd(path, 0) else {
        return Ok(None);
    };
    let Ok(st) = fstat_fd(&fd) else {
        return Ok(None);
    };
    let resolved_path = fd_authoritative_path(&fd, path)?;
    Ok(Some(PinnedRule {
        fd,
        st,
        access,
        resolved_path,
        label: path.to_path_buf(),
    }))
}

fn pin_allowlisted_device(path: &Path, kind: PathKind) -> Result<Option<PinnedRule>, JailerError> {
    let Ok(fd) = open_path_fd(path, 0) else {
        return Ok(None);
    };
    let Ok(st) = fstat_fd(&fd) else {
        return Ok(None);
    };
    // Only apply hardcoded device permissions to an actual character device inode.
    if (st.st_mode & libc::S_IFMT) != libc::S_IFCHR {
        return Ok(None);
    }
    let resolved_path = fd_authoritative_path(&fd, path)?;
    Ok(Some(PinnedRule {
        fd,
        st,
        access: access_fs_for_kind(kind, true),
        resolved_path,
        label: path.to_path_buf(),
    }))
}

fn pin_non_device_path(path: &Path, writable: bool) -> Result<Option<PinnedRule>, JailerError> {
    // Open once and inspect the exact same FD via fstat to eliminate path TOCTOU.
    // Writable paths always use O_NOFOLLOW so runtime entries (exit, disk, shared)
    // can never be redirected via leaf symlinks; user mount sources are canonicalized
    // upstream in `prepare_native_landlock`.
    let flags = if writable { libc::O_NOFOLLOW } else { 0 };
    let Ok(fd) = open_path_fd(path, flags) else {
        return Ok(None);
    };
    let Ok(st) = fstat_fd(&fd) else {
        return Ok(None);
    };
    let Some(kind) = classify_non_device_mode(st.st_mode) else {
        return Ok(None);
    };
    let resolved_path = fd_authoritative_path(&fd, path)?;
    Ok(Some(PinnedRule {
        fd,
        st,
        access: access_fs_for_kind(kind, writable),
        resolved_path,
        label: path.to_path_buf(),
    }))
}

fn pin_required_rw_dir(path: &Path) -> Result<PinnedRule, JailerError> {
    // Open atomically with O_NOFOLLOW | O_DIRECTORY to reject symlinks and non-directories.
    let fd = open_path_fd(path, libc::O_NOFOLLOW | libc::O_DIRECTORY).map_err(|e| {
        map_landlock_msg(&format!(
            "open required writable directory {} (no-follow): {e}",
            path.display()
        ))
    })?;
    let st = fstat_fd(&fd).map_err(|e| {
        map_landlock_msg(&format!(
            "fstat required writable directory {}: {e}",
            path.display()
        ))
    })?;
    if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        return Err(map_landlock_msg(&format!(
            "required writable path {} is not a directory",
            path.display()
        )));
    }
    let euid = unsafe { libc::geteuid() };
    if st.st_uid != euid && st.st_uid != 0 {
        return Err(map_landlock_msg(&format!(
            "required writable directory {} owned by uid {}, expected {euid} or 0",
            path.display(),
            st.st_uid
        )));
    }
    let resolved_path = fd_authoritative_path(&fd, path)?;
    Ok(PinnedRule {
        fd,
        st,
        access: access_fs_for_kind(PathKind::Directory, true),
        resolved_path,
        label: path.to_path_buf(),
    })
}

fn add_fd_rule(
    mut ruleset_created: RulesetCreated,
    rule: &PinnedRule,
    seen: &mut HashSet<RuleKey>,
) -> Result<RulesetCreated, JailerError> {
    if !seen.insert((rule.st.st_dev, rule.st.st_ino, rule.access.bits())) {
        return Ok(ruleset_created);
    }
    ruleset_created = ruleset_created
        .add_rule(PathBeneath::new(&rule.fd, rule.access))
        .map_err(|e| map_landlock_error(&format!("add rule for {}", rule.label.display()), e))?;
    Ok(ruleset_created)
}

/// Build a strict ABI v6 Landlock ruleset descriptor from a [`SandboxContext`].
///
/// Always uses `CompatLevel::HardRequirement`; kernels below
/// [`MIN_NATIVE_LANDLOCK_ABI`] fail closed with [`JailerError::Isolation`].
/// The returned [`OwnedFd`] carries `O_CLOEXEC` (set by the kernel on
/// `landlock_create_ruleset`).
pub fn build_landlock_ruleset_fd(
    ctx: &SandboxContext,
    allow_thp_sysfs: bool,
) -> Result<OwnedFd, JailerError> {
    build_landlock_ruleset_fd_with_context(
        &ctx.paths,
        &[],
        Some(&ctx.unix_sockets),
        ctx.network_enabled,
        allow_thp_sysfs,
    )
}

/// Build a strict ABI v6 Landlock ruleset descriptor with explicit required writable directories.
///
/// Every path in `required_rw_paths` is opened with `O_PATH | O_CLOEXEC | O_NOFOLLOW | O_DIRECTORY`,
/// verified via `fstat(2)` on the same descriptor (`S_ISDIR` and owned by `geteuid()` or root),
/// and added using that exact descriptor. Fails closed on any error or RW/RO overlap.
pub fn build_landlock_ruleset_fd_with_required(
    paths: &[PathAccess],
    required_rw_paths: &[PathBuf],
    network_enabled: bool,
    allow_thp_sysfs: bool,
) -> Result<OwnedFd, JailerError> {
    build_landlock_ruleset_fd_with_context(
        paths,
        required_rw_paths,
        None,
        network_enabled,
        allow_thp_sysfs,
    )
}

/// Build a strict ABI v6 Landlock ruleset descriptor with full context including
/// optional explicit Unix-domain socket rules.
///
/// Executes a strict three-phase pipeline with zero duplicate opens:
/// 1. Pin all descriptors once (`O_NOFOLLOW | O_DIRECTORY` + `fstat` for required RW dirs).
/// 2. Validate inode-alias and fd-authoritative path conflicts between RW and protected RO.
/// 3. Populate the Landlock ruleset exclusively from the validated pinned descriptors.
pub fn build_landlock_ruleset_fd_with_context(
    paths: &[PathAccess],
    required_rw_paths: &[PathBuf],
    unix_sockets: Option<&UnixSocketAccess>,
    network_enabled: bool,
    allow_thp_sysfs: bool,
) -> Result<OwnedFd, JailerError> {
    if !is_native_landlock_supported() {
        return Err(map_landlock_msg(&native_landlock_unavailable_reason()));
    }

    // ------------------------------------------------------------------------
    // Phase 1: Pin every target descriptor once.
    // ------------------------------------------------------------------------
    let mut pinned_rw: Vec<PinnedRule> = Vec::new();
    let mut pinned_ro: Vec<PinnedRule> = Vec::new();
    let mut pinned_devices: Vec<PinnedRule> = Vec::new();
    let mut pinned_sockets: Vec<PinnedRule> = Vec::new();
    let mut extra_ro_paths: Vec<PathBuf> = Vec::new();
    let mut required_paths_seen: HashSet<PathBuf> = HashSet::new();
    let mut required_raw_paths: HashSet<PathBuf> = HashSet::new();
    let mut required_inodes: HashSet<(libc::dev_t, libc::ino_t)> = HashSet::new();

    // 1a. Core writable directories must exist, not be symlinks, and be owned by euid/root.
    for req_path in required_rw_paths {
        let rule = pin_required_rw_dir(req_path)?;
        required_raw_paths.insert(req_path.clone());
        required_paths_seen.insert(req_path.clone());
        required_paths_seen.insert(lexical_normalize(req_path));
        required_paths_seen.insert(rule.resolved_path.clone());
        required_inodes.insert((rule.st.st_dev, rule.st.st_ino));
        pinned_rw.push(rule);
    }

    // 1b. System read-only directories, files, and minimal procfs/sysfs entries.
    let dir_ro = access_fs_for_kind(PathKind::Directory, false);
    for path in SYSTEM_READ_DIRS {
        let p = Path::new(path);
        match pin_with_access_if_exists(p, dir_ro)? {
            Some(rule) => pinned_ro.push(rule),
            None => extra_ro_paths.push(lexical_normalize(p)),
        }
    }
    for path in SYSTEM_READ_FILES {
        let p = Path::new(path);
        match pin_with_access_if_exists(p, AccessFs::ReadFile.into())? {
            Some(rule) => pinned_ro.push(rule),
            None => extra_ro_paths.push(lexical_normalize(p)),
        }
    }
    for path in SYSTEM_PROC_SYS_READ_PATHS {
        let p = Path::new(path);
        match pin_non_device_path(p, false)? {
            Some(rule) => pinned_ro.push(rule),
            None => extra_ro_paths.push(lexical_normalize(p)),
        }
    }
    if allow_thp_sysfs {
        let p = Path::new(THP_ENABLED_PATH);
        match pin_with_access_if_exists(p, AccessFs::ReadFile.into())? {
            Some(rule) => pinned_ro.push(rule),
            None => extra_ro_paths.push(lexical_normalize(p)),
        }
    }

    // 1c. Explicit hardcoded device allowlists (sole source of BasicDevice / IoctlDevice rights).
    for path in SYSTEM_BASIC_DEVICES {
        if let Some(rule) = pin_allowlisted_device(Path::new(path), PathKind::BasicDevice)? {
            pinned_devices.push(rule);
        }
    }
    for path in SYSTEM_IOCTL_DEVICES {
        if let Some(rule) = pin_allowlisted_device(Path::new(path), PathKind::IoctlDevice)? {
            pinned_devices.push(rule);
        }
    }
    if network_enabled {
        for path in NETWORK_IOCTL_DEVICES {
            if let Some(rule) = pin_allowlisted_device(Path::new(path), PathKind::IoctlDevice)? {
                pinned_devices.push(rule);
            }
        }
        for path in NETWORK_ETC_READ_FILES {
            let p = Path::new(path);
            match pin_with_access_if_exists(p, AccessFs::ReadFile.into())? {
                Some(rule) => pinned_ro.push(rule),
                None => extra_ro_paths.push(lexical_normalize(p)),
            }
        }
        // Only grant AccessFs::ReadFile on the canonical parent of /etc/resolv.conf
        // when it matches an explicit trusted resolver directory.
        if let Ok(resolv_target) = Path::new("/etc/resolv.conf").canonicalize() {
            if let Some(rule) =
                pin_with_access_if_exists(&resolv_target, AccessFs::ReadFile.into())?
            {
                pinned_ro.push(rule);
            }
            if let Some(parent) = resolv_target.parent()
                && is_trusted_resolv_parent(parent)
                && let Some(rule) = pin_with_access_if_exists(parent, AccessFs::ReadFile.into())?
            {
                pinned_ro.push(rule);
            }
        }
    }

    // 1d. Box-specific paths. Skip writable entries only on exact raw path
    // equality with a strictly-pinned Phase 1a required directory (never
    // `lexical_normalize`, so `..` variants still go through O_NOFOLLOW +
    // `fd_authoritative_path` + Phase 2). Pin every remaining writable path
    // with O_NOFOLLOW (user writable directory shares arrive canonicalized
    // from `ResolvedShare` via `additional_path_access`). Always send pinned
    // writable rules (including bind-mount aliases of required dirs) into
    // Phase 2 for full path/inode/mountinfo conflict validation; Phase 3
    // `add_fd_rule` deduplicates identical inodes. Devices are never granted here.
    for pa in paths {
        if pa.writable && required_raw_paths.contains(&pa.path) {
            continue;
        }
        match pin_non_device_path(&pa.path, pa.writable)? {
            Some(rule) => {
                if pa.writable {
                    pinned_rw.push(rule);
                } else {
                    pinned_ro.push(rule);
                }
            }
            None if !pa.writable => {
                extra_ro_paths.push(lexical_normalize(&pa.path));
            }
            None => {}
        }
    }

    // 1e. Optional explicit Unix-domain socket rules, pinned without following unknown symlinks.
    if let Some(sockets) = unix_sockets {
        for sock_path in &sockets.bind {
            let Some(parent) = sock_path.parent() else {
                continue;
            };
            if parent.as_os_str().is_empty()
                || required_paths_seen.contains(parent)
                || required_paths_seen.contains(&lexical_normalize(parent))
            {
                continue;
            }
            match open_path_fd(parent, libc::O_NOFOLLOW | libc::O_DIRECTORY) {
                Ok(fd) => {
                    let st = fstat_fd(&fd).map_err(|e| {
                        map_landlock_msg(&format!(
                            "fstat unix socket bind parent {}: {e}",
                            parent.display()
                        ))
                    })?;
                    let resolved_path = fd_authoritative_path(&fd, parent)?;
                    pinned_sockets.push(PinnedRule {
                        fd,
                        st,
                        access: AccessFs::MakeSock.into(),
                        resolved_path,
                        label: parent.to_path_buf(),
                    });
                }
                Err(err)
                    if matches!(err.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR))
                        && matches!(lstat_is_symlink(parent), Ok(true)) =>
                {
                    if symlink_targets_required(parent, &required_inodes) {
                        // Reuse the strictly pinned required directory FD from Phase 1a.
                        continue;
                    }
                    return Err(map_landlock_msg(&format!(
                        "unix socket bind parent {} is a symlink not targeting a pinned required writable directory",
                        parent.display()
                    )));
                }
                Err(err) if err.raw_os_error() == Some(libc::ENOENT) => {
                    continue;
                }
                Err(err) => {
                    return Err(map_landlock_msg(&format!(
                        "open unix socket bind parent {} (no-follow): {err}",
                        parent.display()
                    )));
                }
            }
        }
        for sock_path in &sockets.connect {
            let Ok(fd) = open_path_fd(sock_path, 0) else {
                continue;
            };
            let Ok(st) = fstat_fd(&fd) else {
                continue;
            };
            if (st.st_mode & libc::S_IFMT) == libc::S_IFSOCK {
                let resolved_path = fd_authoritative_path(&fd, sock_path)?;
                pinned_sockets.push(PinnedRule {
                    fd,
                    st,
                    access: AccessFs::ReadFile | AccessFs::WriteFile,
                    resolved_path,
                    label: sock_path.to_path_buf(),
                });
            }
        }
    }

    // ------------------------------------------------------------------------
    // Phase 2: Validate conflicts using the exact pinned FDs and inodes.
    // ------------------------------------------------------------------------
    validate_pinned_rw_ro_conflicts(&pinned_rw, &pinned_ro, &extra_ro_paths)?;
    validate_pinned_rw_ro_conflicts(&pinned_sockets, &pinned_ro, &extra_ro_paths)?;

    // ------------------------------------------------------------------------
    // Phase 3: Create the ruleset and add rules exclusively from pinned FDs.
    // ------------------------------------------------------------------------
    let mut ruleset = Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(AccessFs::from_all(TARGET_ABI))
        .map_err(|e| map_landlock_error("handle filesystem access", e))?
        .scope(Scope::from_all(TARGET_ABI))
        .map_err(|e| map_landlock_error("handle scope access", e))?;

    // Deny all TCP bind/connect when networking is disabled.
    // When networking is enabled, omit AccessNet so gvproxy can reach arbitrary
    // outbound destinations and bind dynamic forwarding ports.
    if !network_enabled {
        ruleset = ruleset
            .handle_access(AccessNet::from_all(TARGET_ABI))
            .map_err(|e| map_landlock_error("handle network access", e))?;
    }

    let mut ruleset_created = ruleset
        .create()
        .map_err(|e| map_landlock_error("create ruleset", e))?
        .set_compatibility(CompatLevel::HardRequirement);

    let mut seen = HashSet::new();
    for rule in pinned_ro
        .iter()
        .chain(pinned_devices.iter())
        .chain(pinned_rw.iter())
        .chain(pinned_sockets.iter())
    {
        ruleset_created = add_fd_rule(ruleset_created, rule, &mut seen)?;
    }

    let owned_fd: Option<OwnedFd> = ruleset_created.into();
    owned_fd.ok_or_else(|| map_landlock_msg(&native_landlock_unavailable_reason()))
}

/// Compatibility wrapper returning a raw ruleset fd for existing callers.
///
/// Enforces the same strict ABI v6 `HardRequirement` gate as
/// [`build_landlock_ruleset_fd`]; never falls back to `BestEffort`.
pub fn build_landlock_ruleset(
    paths: &[PathAccess],
    network_enabled: bool,
) -> Result<Option<RawFd>, BoxliteError> {
    let fd = build_landlock_ruleset_fd_with_required(paths, &[], network_enabled, false)
        .map_err(BoxliteError::from)?;
    Ok(Some(fd.into_raw_fd()))
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
unsafe fn raw_syscall2(nr: usize, a0: usize, a1: usize) -> isize {
    let ret: isize;
    unsafe {
        core::arch::asm!(
            "syscall",
            inlateout("rax") nr => ret,
            in("rdi") a0,
            in("rsi") a1,
            out("rcx") _,
            out("r11") _,
            options(nostack),
        );
    }
    ret
}

#[cfg(target_arch = "aarch64")]
#[inline(always)]
unsafe fn raw_syscall2(nr: usize, a0: usize, a1: usize) -> isize {
    let ret: isize;
    unsafe {
        core::arch::asm!(
            "svc #0",
            in("x8") nr,
            inlateout("x0") a0 => ret,
            in("x1") a1,
            options(nostack),
        );
    }
    ret
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[inline(always)]
unsafe fn raw_syscall1(nr: usize, a0: usize) -> isize {
    unsafe { raw_syscall2(nr, a0, 0) }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[inline(always)]
fn raw_neg_errno(ret: isize) -> i32 {
    if (-4095..0).contains(&ret) {
        (-ret) as i32
    } else {
        libc::EIO
    }
}

/// Apply a Landlock ruleset in a `clone3(CLONE_VM | CLONE_VFORK)` child or `pre_exec` hook.
///
/// Uses inline-assembly syscalls only (`SYS_landlock_restrict_self`, `SYS_close`) —
/// zero libc, TLS, or GOT access. Always closes `ruleset_fd` immediately afterward,
/// regardless of whether restriction succeeded or failed.
///
/// Callers must ensure `PR_SET_NO_NEW_PRIVS` is already set (for example via
/// [`crate::jailer::common::caps::drop_all_capabilities_raw`]).
///
/// # Safety
///
/// `ruleset_fd` must be a valid Landlock ruleset fd owned by the caller (consumed
/// by this call and closed before returning).
///
/// # Returns
///
/// `Ok(())` on success, or `Err(errno)` (positive Linux errno) on failure.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub unsafe fn restrict_self_raw(ruleset_fd: libc::c_int) -> Result<(), i32> {
    let ret = unsafe { raw_syscall2(SYS_LANDLOCK_RESTRICT_SELF, ruleset_fd as isize as usize, 0) };
    if ruleset_fd >= 0 {
        let _ = unsafe { raw_syscall1(SYS_CLOSE, ruleset_fd as usize) };
    }
    if ret < 0 {
        Err(raw_neg_errno(ret))
    } else {
        Ok(())
    }
}

/// Fail-closed fallback on unsupported Linux architectures.
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub unsafe fn restrict_self_raw(ruleset_fd: libc::c_int) -> Result<(), i32> {
    if ruleset_fd >= 0 {
        unsafe { libc::close(ruleset_fd) };
    }
    Err(libc::ENOSYS)
}

fn map_landlock_error(context: &str, err: RulesetError) -> JailerError {
    map_landlock_msg(&format!("{context}: {err}"))
}

fn map_landlock_msg(message: &str) -> JailerError {
    JailerError::Isolation(IsolationError::Landlock(message.to_owned()))
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CStr;

    fn cstring(path: &Path) -> CString {
        CString::new(path.as_os_str().as_bytes()).expect("path has no interior NUL")
    }

    fn send_result(fd: i32, step: u8, errno: i32) {
        let mut msg = [0u8; 5];
        msg[0] = step;
        msg[1..5].copy_from_slice(&errno.to_ne_bytes());
        let _ = unsafe { libc::write(fd, msg.as_ptr().cast(), msg.len()) };
    }

    fn run_sandbox_child<F>(
        test_name: &str,
        paths: &[PathAccess],
        network_enabled: bool,
        allow_thp_sysfs: bool,
        child_fn: F,
    ) where
        F: FnOnce() -> Result<(), (u8, i32)>,
    {
        if !is_native_landlock_supported() {
            println!(
                "skipping {test_name}: {}",
                native_landlock_unavailable_reason()
            );
            return;
        }

        let ruleset =
            build_landlock_ruleset_fd_with_required(paths, &[], network_enabled, allow_thp_sysfs)
                .unwrap_or_else(|e| panic!("{test_name}: build ruleset failed: {e}"));
        let raw_fd = ruleset.into_raw_fd();

        let mut fds = [0i32; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0, "pipe failed");
        let (read_fd, write_fd) = (fds[0], fds[1]);

        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed for {test_name}");

        if pid == 0 {
            unsafe { libc::close(read_fd) };
            let ret = unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
            if ret != 0 {
                let errno = unsafe { *libc::__errno_location() };
                unsafe { libc::close(raw_fd) };
                send_result(write_fd, 1, errno);
                unsafe { libc::close(write_fd) };
                unsafe { libc::_exit(1) };
            }
            if let Err(errno) = unsafe { restrict_self_raw(raw_fd) } {
                send_result(write_fd, 2, errno);
                unsafe { libc::close(write_fd) };
                unsafe { libc::_exit(1) };
            }
            // Ruleset fd must be closed by restrict_self_raw.
            if unsafe { libc::fcntl(raw_fd, libc::F_GETFD) } != -1 {
                send_result(write_fd, 3, 0);
                unsafe { libc::close(write_fd) };
                unsafe { libc::_exit(1) };
            }

            if let Err((step, errno)) = child_fn() {
                send_result(write_fd, step, errno);
                unsafe { libc::close(write_fd) };
                unsafe { libc::_exit(1) };
            }
            unsafe { libc::close(write_fd) };
            unsafe { libc::_exit(0) };
        }

        // Parent does not own raw_fd after child completes; close its copy.
        unsafe { libc::close(raw_fd) };
        unsafe { libc::close(write_fd) };

        let mut msg = [0u8; 5];
        let n = unsafe { libc::read(read_fd, msg.as_mut_ptr().cast(), msg.len()) };
        unsafe { libc::close(read_fd) };

        let mut status = 0i32;
        assert_eq!(
            unsafe { libc::waitpid(pid, &mut status, 0) },
            pid,
            "waitpid failed for {test_name}"
        );
        if n == 5 {
            let step = msg[0];
            let errno = i32::from_ne_bytes(msg[1..5].try_into().unwrap());
            panic!(
                "{test_name} failed in child at step {step}: errno={errno} ({})",
                std::io::Error::from_raw_os_error(errno)
            );
        }
        assert!(
            libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
            "{test_name} child failed (status={status})"
        );
    }

    fn open_cstr(cpath: &CStr, flags: i32) -> i32 {
        let open_flags = flags | libc::O_CLOEXEC;
        if (open_flags & libc::O_CREAT) != 0 {
            unsafe { libc::open(cpath.as_ptr(), open_flags, 0o600 as libc::mode_t) }
        } else {
            unsafe { libc::open(cpath.as_ptr(), open_flags) }
        }
    }

    fn expect_open_errno(
        cpath: &CStr,
        flags: i32,
        expected: i32,
        step: u8,
    ) -> Result<(), (u8, i32)> {
        let fd = open_cstr(cpath, flags);
        if fd >= 0 {
            unsafe { libc::close(fd) };
            return Err((step, 0));
        }
        let errno = unsafe { *libc::__errno_location() };
        if errno == expected {
            Ok(())
        } else {
            Err((step, errno))
        }
    }

    fn expect_open_ok(cpath: &CStr, flags: i32, step: u8) -> Result<(), (u8, i32)> {
        let fd = open_cstr(cpath, flags);
        if fd < 0 {
            return Err((step, unsafe { *libc::__errno_location() }));
        }
        unsafe { libc::close(fd) };
        Ok(())
    }

    #[test]
    fn test_abi_constants_and_detection() {
        assert_eq!(MIN_NATIVE_LANDLOCK_ABI, 6);
        assert_eq!(TARGET_ABI, ABI::V6);
        let abi = detect_landlock_abi();
        assert_eq!(is_native_landlock_supported(), abi.is_some_and(|v| v >= 6));
        assert!(!native_landlock_unavailable_reason().is_empty());
    }

    #[test]
    fn test_access_fs_classification_and_narrowed_defaults() {
        assert!(!SYSTEM_READ_DIRS.contains(&"/etc"));
        assert!(!SYSTEM_READ_DIRS.contains(&"/dev"));
        assert!(!SYSTEM_READ_DIRS.contains(&"/proc"));
        assert!(!SYSTEM_READ_DIRS.contains(&"/tmp"));
        assert!(!SYSTEM_PROC_SYS_READ_PATHS.contains(&"/proc"));
        assert!(!SYSTEM_PROC_SYS_READ_PATHS.contains(&"/proc/self"));
        assert!(!SYSTEM_PROC_SYS_READ_PATHS.contains(&"/proc/mounts"));

        assert_eq!(
            classify_non_device_mode(libc::S_IFDIR),
            Some(PathKind::Directory)
        );
        assert_eq!(
            classify_non_device_mode(libc::S_IFREG),
            Some(PathKind::RegularFile)
        );
        assert_eq!(classify_non_device_mode(libc::S_IFCHR), None);
        assert_eq!(classify_non_device_mode(libc::S_IFBLK), None);
        assert_eq!(classify_non_device_mode(libc::S_IFIFO), None);
        assert_eq!(classify_non_device_mode(libc::S_IFSOCK), None);

        let dir_ro = access_fs_for_kind(PathKind::Directory, false);
        assert_eq!(dir_ro, AccessFs::from_read(TARGET_ABI));
        assert!(!dir_ro.contains(AccessFs::WriteFile));

        let dir_rw = access_fs_for_kind(PathKind::Directory, true);
        assert!(!dir_rw.contains(AccessFs::IoctlDev));
        assert!(!dir_rw.contains(AccessFs::MakeChar));
        assert!(!dir_rw.contains(AccessFs::MakeBlock));
        assert!(dir_rw.contains(AccessFs::ReadFile));
        assert!(dir_rw.contains(AccessFs::WriteFile));
        assert!(dir_rw.contains(AccessFs::MakeReg));
        assert!(dir_rw.contains(AccessFs::MakeSock));
        assert!(dir_rw.contains(AccessFs::MakeFifo));

        let file_ro = access_fs_for_kind(PathKind::RegularFile, false);
        assert_eq!(file_ro, AccessFs::ReadFile | AccessFs::Execute);
        assert!(!file_ro.contains(AccessFs::ReadDir));
        assert!(!file_ro.contains(AccessFs::IoctlDev));

        let file_rw = access_fs_for_kind(PathKind::RegularFile, true);
        assert_eq!(
            file_rw,
            AccessFs::ReadFile | AccessFs::WriteFile | AccessFs::Truncate
        );
        assert!(!file_rw.contains(AccessFs::Execute));
        assert!(!file_rw.contains(AccessFs::IoctlDev));

        let basic_dev_rw = access_fs_for_kind(PathKind::BasicDevice, true);
        assert_eq!(basic_dev_rw, AccessFs::ReadFile | AccessFs::WriteFile);
        assert!(!basic_dev_rw.contains(AccessFs::IoctlDev));

        let ioctl_dev_rw = access_fs_for_kind(PathKind::IoctlDevice, true);
        assert_eq!(
            ioctl_dev_rw,
            AccessFs::ReadFile | AccessFs::WriteFile | AccessFs::IoctlDev
        );
    }

    #[test]
    fn test_resolv_parent_allowlist_narrowed() {
        assert!(is_trusted_resolv_parent(Path::new("/run/systemd/resolve")));
        assert!(is_trusted_resolv_parent(Path::new("/run/NetworkManager")));
        assert!(!is_trusted_resolv_parent(Path::new("/tmp")));
        assert!(!is_trusted_resolv_parent(Path::new("/home")));
        assert!(!is_trusted_resolv_parent(Path::new("/etc")));
        assert!(!is_trusted_resolv_parent(Path::new("/")));
    }

    #[test]
    fn test_required_rw_path_missing_fails_closed() {
        let missing = PathBuf::from("/nonexistent-boxlite-required-rw-dir");
        let err = build_landlock_ruleset_fd_with_required(&[], &[missing], false, false)
            .expect_err("missing required_rw_path or unsupported ABI must fail closed");
        let msg = err.to_string();
        if is_native_landlock_supported() {
            assert!(
                msg.contains("required writable directory"),
                "unexpected error: {msg}"
            );
        } else {
            assert!(msg.contains("ABI v6"), "unexpected error: {msg}");
        }
    }

    #[test]
    fn test_required_rw_symlink_dir_rejected() {
        if !is_native_landlock_supported() {
            println!("skipping: {}", native_landlock_unavailable_reason());
            return;
        }
        let tmp = tempfile::tempdir().expect("create tempdir");
        let real_dir = tmp.path().join("real");
        let sym_dir = tmp.path().join("sym");
        std::fs::create_dir(&real_dir).expect("create real dir");
        std::os::unix::fs::symlink(&real_dir, &sym_dir).expect("create symlink");

        let err = build_landlock_ruleset_fd_with_required(&[], &[sym_dir], false, false)
            .expect_err("symlink required writable directory must fail closed");
        assert!(
            err.to_string().contains("required writable directory"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_rw_ancestor_over_protected_ro_fails_closed() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let ro_child = tmp.path().join("boot");
        std::fs::create_dir(&ro_child).expect("create ro child dir");

        let rw_parent = pin_non_device_path(tmp.path(), true)
            .expect("pin parent rw ok")
            .expect("pin parent rw some");
        let ro_sub = pin_non_device_path(&ro_child, false)
            .expect("pin child ro ok")
            .expect("pin child ro some");
        let err = validate_pinned_rw_ro_conflicts(&[rw_parent], &[ro_sub], &[])
            .expect_err("RW ancestor overlapping protected RO child must fail closed");
        let msg = err.to_string();
        assert!(
            msg.contains("shares inode") || msg.contains("overlaps protected read-only path"),
            "unexpected error: {msg}"
        );

        // Equal RW/RO path must also fail closed (inode alias + path match).
        let rw_eq = pin_non_device_path(&ro_child, true)
            .expect("pin eq rw ok")
            .expect("pin eq rw some");
        let ro_eq = pin_non_device_path(&ro_child, false)
            .expect("pin eq ro ok")
            .expect("pin eq ro some");
        assert!(validate_pinned_rw_ro_conflicts(&[rw_eq], &[ro_eq], &[]).is_err());

        // RW /etc overlaps system RO /etc/ld.so.cache.
        if let (Some(etc_rw), Some(cache_ro)) = (
            pin_non_device_path(Path::new("/etc"), true).expect("pin /etc ok"),
            pin_with_access_if_exists(Path::new("/etc/ld.so.cache"), AccessFs::ReadFile.into())
                .expect("pin ld.so.cache ok"),
        ) {
            assert!(validate_pinned_rw_ro_conflicts(&[etc_rw], &[cache_ro], &[]).is_err());
        }

        // End-to-end check through ruleset builder when ABI >= 6.
        let paths = vec![
            PathAccess {
                path: tmp.path().to_path_buf(),
                writable: true,
            },
            PathAccess {
                path: ro_child,
                writable: false,
            },
        ];
        if is_native_landlock_supported() {
            let err = build_landlock_ruleset_fd_with_required(&paths, &[], false, false)
                .expect_err("builder must fail closed on RW/RO overlap");
            let msg = err.to_string();
            assert!(
                msg.contains("shares inode") || msg.contains("overlaps protected read-only path"),
                "unexpected error: {msg}"
            );
        }
    }

    #[test]
    fn test_rw_hardlink_alias_to_protected_ro_fails_closed() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let ro_file = tmp.path().join("protected.txt");
        let rw_alias = tmp.path().join("alias.txt");
        std::fs::write(&ro_file, b"immutable").expect("write ro file");
        std::fs::hard_link(&ro_file, &rw_alias).expect("create hardlink alias");

        let pinned_ro = pin_non_device_path(&ro_file, false)
            .expect("pin ro file ok")
            .expect("pin ro file some");
        let pinned_rw = pin_non_device_path(&rw_alias, true)
            .expect("pin rw alias ok")
            .expect("pin rw alias some");
        let err = validate_pinned_rw_ro_conflicts(&[pinned_rw], &[pinned_ro], &[])
            .expect_err("hardlink RW alias to protected RO inode must fail closed");
        assert!(
            err.to_string().contains("shares inode"),
            "unexpected error: {err}"
        );

        if is_native_landlock_supported() {
            let paths = vec![
                PathAccess {
                    path: ro_file,
                    writable: false,
                },
                PathAccess {
                    path: rw_alias,
                    writable: true,
                },
            ];
            let err = build_landlock_ruleset_fd_with_required(&paths, &[], false, false)
                .expect_err("builder must fail closed on hardlink inode alias");
            assert!(
                err.to_string().contains("shares inode"),
                "unexpected error: {err}"
            );
        }
    }

    #[test]
    fn test_rw_bind_mount_alias_ancestor_inode_fails_closed() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let parent = tmp.path().join("parent");
        let ro_child = parent.join("boot");
        std::fs::create_dir_all(&ro_child).expect("create parent/boot");

        let ro_boot = pin_non_device_path(&ro_child, false)
            .expect("pin ro child ok")
            .expect("pin ro child some");
        let mut rw_alias = pin_non_device_path(&parent, true)
            .expect("pin parent rw ok")
            .expect("pin parent rw some");
        // Simulate a cross-bind-mount alias whose path string does not overlap at all.
        rw_alias.resolved_path = PathBuf::from("/mnt/unrelated-alias");

        let err = validate_pinned_rw_ro_conflicts(&[rw_alias], &[ro_boot], &[])
            .expect_err("bind-mount ancestor inode alias must fail closed");
        let msg = err.to_string();
        assert!(
            msg.contains("shares inode") && msg.contains("ancestors"),
            "unexpected error: {msg}"
        );
    }

    #[test]
    fn test_mountinfo_bind_mount_bidirectional_ancestor_conflict_fails_closed() {
        let mountinfo = "\
10 1 259:1 / / rw,relatime - ext4 /dev/nvme0n1p1 rw\n\
20 10 259:1 /var/lib/boxlite /mnt/bind-alias rw,relatime - ext4 /dev/nvme0n1p1 rw\n\
30 10 0:25 /my\\040root /mnt/with\\040space rw,relatime - tmpfs tmpfs rw\n";
        let mounts = parse_mountinfo(mountinfo);
        assert_eq!(mounts.len(), 3);
        assert_eq!(mounts[2].fs_root, PathBuf::from("/my root"));
        assert_eq!(mounts[2].mount_point, PathBuf::from("/mnt/with space"));

        // (a) RW is source parent; RO is beneath the bind mount alias.
        let err_a = validate_mountinfo_conflicts(
            &mounts,
            &[Path::new("/var/lib/boxlite")],
            &[Path::new("/mnt/bind-alias/boot/vmlinux")],
        )
        .expect_err("source RW ancestor over bind-mounted RO child must fail closed");
        assert!(
            err_a.to_string().contains("mount alias"),
            "unexpected error: {err_a}"
        );

        // (b) RW is the bind mount alias; RO is beneath the source parent.
        let err_b = validate_mountinfo_conflicts(
            &mounts,
            &[Path::new("/mnt/bind-alias")],
            &[Path::new("/var/lib/boxlite/boot/vmlinux")],
        )
        .expect_err("bind-mounted RW alias over source RO child must fail closed");
        assert!(
            err_b.to_string().contains("mount alias"),
            "unexpected error: {err_b}"
        );

        // (c) Reverse direction: RO is source parent; RW is beneath the bind mount alias.
        let err_c = validate_mountinfo_conflicts(
            &mounts,
            &[Path::new("/mnt/bind-alias/sub")],
            &[Path::new("/var/lib/boxlite")],
        )
        .expect_err("bind-mounted RW child under source RO ancestor must fail closed");
        assert!(
            err_c.to_string().contains("mount alias"),
            "unexpected error: {err_c}"
        );

        // (d) Reverse direction: RO is the bind mount alias; RW is beneath the source parent.
        let err_d = validate_mountinfo_conflicts(
            &mounts,
            &[Path::new("/var/lib/boxlite/sub")],
            &[Path::new("/mnt/bind-alias")],
        )
        .expect_err("source RW child under bind-mounted RO ancestor must fail closed");
        assert!(
            err_d.to_string().contains("mount alias"),
            "unexpected error: {err_d}"
        );

        // (e) Disjoint sibling directories under alias and source are permitted.
        assert!(
            validate_mountinfo_conflicts(
                &mounts,
                &[Path::new("/mnt/bind-alias/logs")],
                &[Path::new("/var/lib/boxlite/boot/vmlinux")],
            )
            .is_ok()
        );
    }

    #[test]
    fn test_sockets_bind_symlink_to_required_dir_reuses_pinned_fd_and_rejects_external_symlink() {
        if !is_native_landlock_supported() {
            println!("skipping: {}", native_landlock_unavailable_reason());
            return;
        }
        let tmp = tempfile::tempdir().expect("create tempdir");
        let sockets_dir = tmp.path().join("sockets");
        let external_dir = tmp.path().join("external");
        std::fs::create_dir(&sockets_dir).expect("create sockets dir");
        std::fs::create_dir(&external_dir).expect("create external dir");

        let valid_link = tmp.path().join("sock-link-ok");
        let external_link = tmp.path().join("sock-link-ext");
        std::os::unix::fs::symlink(&sockets_dir, &valid_link).expect("create valid symlink");
        std::os::unix::fs::symlink(&external_dir, &external_link).expect("create external symlink");

        // Symlink targeting the strictly pinned sockets_dir is safely reused.
        let ok_sockets = UnixSocketAccess {
            bind: vec![valid_link.join("box.sock")],
            connect: vec![],
        };
        let fd = build_landlock_ruleset_fd_with_context(
            &[],
            std::slice::from_ref(&sockets_dir),
            Some(&ok_sockets),
            false,
            false,
        )
        .expect("symlink to pinned required sockets_dir should reuse pinned fd");
        drop(fd);

        // Symlink targeting an unpinned external directory must fail closed.
        let bad_sockets = UnixSocketAccess {
            bind: vec![external_link.join("evil.sock")],
            connect: vec![],
        };
        let err = build_landlock_ruleset_fd_with_context(
            &[],
            &[sockets_dir],
            Some(&bad_sockets),
            false,
            false,
        )
        .expect_err("external unix_sockets.bind symlink must fail closed");
        assert!(
            err.to_string().contains("symlink"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_required_rw_dir_also_in_paths_is_not_reopened_loosely() {
        if !is_native_landlock_supported() {
            println!("skipping: {}", native_landlock_unavailable_reason());
            return;
        }
        let tmp = tempfile::tempdir().expect("create tempdir");
        let req_dir = tmp.path().join("logs");
        std::fs::create_dir(&req_dir).expect("create logs dir");

        // Same directory present in both required_rw_paths and writable paths succeeds.
        let paths = vec![PathAccess {
            path: req_dir.clone(),
            writable: true,
        }];
        let fd = build_landlock_ruleset_fd_with_context(
            &paths,
            std::slice::from_ref(&req_dir),
            None,
            false,
            false,
        )
        .expect("duplicated required RW dir must succeed via single strict pin");
        drop(fd);

        // Same directory marked read-only in paths must still be pinned and fail closed.
        let conflict_paths = vec![PathAccess {
            path: req_dir.clone(),
            writable: false,
        }];
        let err =
            build_landlock_ruleset_fd_with_context(&conflict_paths, &[req_dir], None, false, false)
                .expect_err("required RW dir conflicting with RO path entry must fail closed");
        assert!(
            err.to_string().contains("shares inode"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_phase1d_writable_symlink_not_followed_with_o_nofollow() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let target_dir = tmp.path().join("target-data");
        let link_dir = tmp.path().join("link-data");
        std::fs::create_dir(&target_dir).expect("create target dir");
        std::os::unix::fs::symlink(&target_dir, &link_dir).expect("create writable symlink");

        // Direct writable pin must not follow leaf symlinks (`O_NOFOLLOW` opens S_IFLNK).
        assert!(
            pin_non_device_path(&link_dir, true)
                .expect("pin symlink ok")
                .is_none(),
            "pin_non_device_path must reject writable leaf symlinks"
        );

        let via_link_c = cstring(&link_dir.join("via-link.txt"));
        let via_target_c = cstring(&target_dir.join("via-target.txt"));
        let paths = vec![PathAccess {
            path: link_dir,
            writable: true,
        }];
        run_sandbox_child(
            "test_phase1d_writable_symlink_not_followed_with_o_nofollow",
            &paths,
            false,
            false,
            || {
                expect_open_errno(
                    &via_link_c,
                    libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC,
                    libc::EACCES,
                    70,
                )?;
                expect_open_errno(
                    &via_target_c,
                    libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC,
                    libc::EACCES,
                    71,
                )?;
                Ok(())
            },
        );
    }

    #[test]
    fn test_build_ruleset_fd_has_cloexec() {
        if !is_native_landlock_supported() {
            println!("skipping: {}", native_landlock_unavailable_reason());
            return;
        }
        let fd = build_landlock_ruleset_fd_with_required(&[], &[], false, false)
            .expect("build ruleset fd");
        let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFD) };
        assert!(flags >= 0, "fcntl(F_GETFD) failed");
        assert_ne!(
            flags & libc::FD_CLOEXEC,
            0,
            "ruleset fd must have O_CLOEXEC"
        );
    }

    #[test]
    fn test_build_ruleset_compat_nonexistent_path_skipped() {
        if !is_native_landlock_supported() {
            println!("skipping: {}", native_landlock_unavailable_reason());
            return;
        }
        let paths = vec![PathAccess {
            path: PathBuf::from("/this/path/does/not/exist"),
            writable: false,
        }];
        let fd = build_landlock_ruleset(&paths, false)
            .expect("nonexistent optional path should be skipped")
            .expect("supported ABI must return Some(fd)");
        unsafe { libc::close(fd) };
    }

    #[test]
    fn test_fork_isolation_denies_sensitive_proc_and_sibling_tmp() {
        let allowed = tempfile::tempdir().expect("create allowed tempdir");
        let other = tempfile::tempdir().expect("create sibling tempdir");
        let allowed_file = allowed.path().join("ok.txt");
        let new_file = allowed.path().join("new.txt");
        let other_file = other.path().join("secret.txt");
        let pwn_file = other.path().join("pwn.txt");
        std::fs::write(&allowed_file, b"allowed").expect("write allowed file");
        std::fs::write(&other_file, b"secret").expect("write sibling file");

        // Pre-build all CStrings before fork() to avoid heap allocation in the child.
        let allowed_c = cstring(&allowed_file);
        let new_c = cstring(&new_file);
        let shadow_c = c"/etc/shadow";
        let proc1_c = c"/proc/1/cmdline";
        let other_c = cstring(&other_file);
        let pwn_c = cstring(&pwn_file);

        let paths = vec![PathAccess {
            path: allowed.path().to_path_buf(),
            writable: true,
        }];
        let has_shadow = Path::new("/etc/shadow").exists();
        let has_proc1_cmdline = Path::new("/proc/1/cmdline").exists();

        run_sandbox_child(
            "test_fork_isolation_denies_sensitive_proc_and_sibling_tmp",
            &paths,
            false,
            false,
            || {
                expect_open_ok(&allowed_c, libc::O_RDONLY, 10)?;
                expect_open_ok(&new_c, libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC, 11)?;
                if has_shadow {
                    expect_open_errno(shadow_c, libc::O_RDONLY, libc::EACCES, 12)?;
                }
                if has_proc1_cmdline {
                    expect_open_errno(proc1_c, libc::O_RDONLY, libc::EACCES, 13)?;
                }
                expect_open_errno(&other_c, libc::O_RDONLY, libc::EACCES, 14)?;
                expect_open_errno(&pwn_c, libc::O_WRONLY | libc::O_CREAT, libc::EACCES, 15)?;
                Ok(())
            },
        );
    }

    #[test]
    fn test_fork_dev_null_ioctl_denied() {
        run_sandbox_child("test_fork_dev_null_ioctl_denied", &[], false, false, || {
            let fd = open_cstr(c"/dev/null", libc::O_RDWR);
            if fd < 0 {
                return Err((20, unsafe { *libc::__errno_location() }));
            }
            // TCGETS is a non-generic device ioctl: without IOCTL_DEV, Landlock
            // intercepts it with EACCES before the driver can return ENOTTY.
            let mut termios: libc::termios = unsafe { std::mem::zeroed() };
            let ret = unsafe { libc::ioctl(fd, libc::TCGETS, &mut termios) };
            let errno = unsafe { *libc::__errno_location() };
            unsafe { libc::close(fd) };
            if ret == 0 {
                return Err((21, 0));
            }
            if errno != libc::EACCES {
                return Err((22, errno));
            }
            Ok(())
        });
    }

    #[test]
    fn test_generic_path_access_char_device_no_ioctl_dev() {
        let paths = vec![PathAccess {
            path: PathBuf::from("/dev/null"),
            writable: true,
        }];
        run_sandbox_child(
            "test_generic_path_access_char_device_no_ioctl_dev",
            &paths,
            false,
            false,
            || {
                let fd = open_cstr(c"/dev/null", libc::O_RDWR);
                if fd < 0 {
                    return Err((25, unsafe { *libc::__errno_location() }));
                }
                let mut termios: libc::termios = unsafe { std::mem::zeroed() };
                let ret = unsafe { libc::ioctl(fd, libc::TCGETS, &mut termios) };
                let errno = unsafe { *libc::__errno_location() };
                unsafe { libc::close(fd) };
                if ret == 0 || errno != libc::EACCES {
                    return Err((26, if ret == 0 { 0 } else { errno }));
                }
                Ok(())
            },
        );
    }

    #[test]
    fn test_fork_network_disabled_denies_tcp_bind_and_connect() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind listener");
        let port = listener.local_addr().expect("listener addr").port();

        run_sandbox_child(
            "test_fork_network_disabled_denies_tcp_bind_and_connect",
            &[],
            false,
            false,
            || {
                let addr = libc::sockaddr_in {
                    sin_family: libc::AF_INET as libc::sa_family_t,
                    sin_port: port.to_be(),
                    sin_addr: libc::in_addr {
                        s_addr: u32::from_ne_bytes([127, 0, 0, 1]),
                    },
                    sin_zero: [0; 8],
                };

                // Connect must fail with EACCES.
                let sock = unsafe {
                    libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0)
                };
                if sock < 0 {
                    return Err((30, unsafe { *libc::__errno_location() }));
                }
                let ret = unsafe {
                    libc::connect(
                        sock,
                        (&addr as *const libc::sockaddr_in).cast(),
                        std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
                    )
                };
                let errno = unsafe { *libc::__errno_location() };
                unsafe { libc::close(sock) };
                if ret == 0 || errno != libc::EACCES {
                    return Err((31, if ret == 0 { 0 } else { errno }));
                }

                // Bind must fail with EACCES.
                let bind_addr = libc::sockaddr_in {
                    sin_port: 0,
                    ..addr
                };
                let sock = unsafe {
                    libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0)
                };
                if sock < 0 {
                    return Err((32, unsafe { *libc::__errno_location() }));
                }
                let ret = unsafe {
                    libc::bind(
                        sock,
                        (&bind_addr as *const libc::sockaddr_in).cast(),
                        std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
                    )
                };
                let errno = unsafe { *libc::__errno_location() };
                unsafe { libc::close(sock) };
                if ret == 0 || errno != libc::EACCES {
                    return Err((33, if ret == 0 { 0 } else { errno }));
                }
                Ok(())
            },
        );
        drop(listener);
    }

    #[test]
    fn test_fork_scope_signal_denies_parent_kill() {
        let parent_pid = unsafe { libc::getpid() };
        run_sandbox_child(
            "test_fork_scope_signal_denies_parent_kill",
            &[],
            false,
            false,
            || {
                let ret = unsafe { libc::kill(parent_pid, 0) };
                let errno = unsafe { *libc::__errno_location() };
                if ret == 0 || errno != libc::EPERM {
                    return Err((40, if ret == 0 { 0 } else { errno }));
                }
                Ok(())
            },
        );
    }

    #[test]
    fn test_fork_scope_abstract_unix_socket_denies_parent() {
        let listener_fd =
            unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
        assert!(listener_fd >= 0, "create unix listener socket failed");

        let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        let name = format!("boxlite-landlock-scope-{}", std::process::id());
        let name_bytes = name.as_bytes();
        // Abstract socket: leading NUL byte followed by name bytes.
        addr.sun_path[0] = 0;
        for (dst, src) in addr.sun_path[1..].iter_mut().zip(name_bytes.iter()) {
            *dst = *src as libc::c_char;
        }
        let addr_len =
            (std::mem::size_of::<libc::sa_family_t>() + 1 + name_bytes.len()) as libc::socklen_t;

        assert_eq!(
            unsafe {
                libc::bind(
                    listener_fd,
                    (&addr as *const libc::sockaddr_un).cast(),
                    addr_len,
                )
            },
            0,
            "bind abstract unix socket failed: {}",
            std::io::Error::last_os_error()
        );
        assert_eq!(unsafe { libc::listen(listener_fd, 4) }, 0, "listen failed");

        run_sandbox_child(
            "test_fork_scope_abstract_unix_socket_denies_parent",
            &[],
            false,
            false,
            || {
                let sock = unsafe {
                    libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0)
                };
                if sock < 0 {
                    return Err((50, unsafe { *libc::__errno_location() }));
                }
                let ret = unsafe {
                    libc::connect(sock, (&addr as *const libc::sockaddr_un).cast(), addr_len)
                };
                let errno = unsafe { *libc::__errno_location() };
                unsafe { libc::close(sock) };
                if ret == 0 || errno != libc::EPERM {
                    return Err((51, if ret == 0 { 0 } else { errno }));
                }
                Ok(())
            },
        );

        unsafe { libc::close(listener_fd) };
    }

    #[test]
    fn test_fork_thp_sysfs_gated() {
        let thp_path = Path::new(THP_ENABLED_PATH);
        if !thp_path.exists() {
            println!("skipping THP test: {THP_ENABLED_PATH} missing");
            return;
        }
        let thp_c = cstring(thp_path);

        run_sandbox_child("test_fork_thp_sysfs_denied", &[], false, false, || {
            expect_open_errno(&thp_c, libc::O_RDONLY, libc::EACCES, 60)
        });
        run_sandbox_child("test_fork_thp_sysfs_allowed", &[], false, true, || {
            expect_open_ok(&thp_c, libc::O_RDONLY, 61)
        });
    }
}
