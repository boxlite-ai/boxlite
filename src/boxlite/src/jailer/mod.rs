//! Jailer module for BoxLite security isolation.
//!
//! This module provides defense-in-depth security for the boxlite-shim process,
//! implementing multiple isolation layers inspired by Firecracker's jailer.
//!
//! For the complete security design, see the [jailer guide](./README.md).
//!
//! # Architecture
//!
//! ```text
//! Jail (trait — public contract, what callers see)
//! │   prepare()      → pre-spawn setup
//! │   try_command()  → confined command, ready to spawn
//! │
//! └── Jailer<S: Sandbox> (struct — implements Jail)
//!     │   translates SecurityOptions → SandboxContext
//!     │   delegates to S, adds pre_exec hook
//!     │
//!     └── Sandbox (trait — internal, platform-specific wrapping)
//!         ├── BwrapSandbox       (Linux — bubblewrap namespaces, default)
//!         ├── LandlockSandbox    (Linux — native Landlock ABI v6 + cap-drop)
//!         ├── SeatbeltSandbox    (macOS — sandbox-exec)
//!         └── NoopSandbox        (unsupported / jailer disabled)
//! ```
//!
//! # Security Layers
//!
//! ## Linux
//! Selected via `BOXLITE_LINUX_SANDBOX=bwrap|native|landlock|auto` (default `bwrap`):
//! 1. **bwrap backend** - user/mount/pid/ipc/uts namespaces (no `--unshare-net`),
//!    minimal rootfs binds, seccomp, cgroups v2, rlimits
//! 2. **native Landlock backend** - Landlock ABI v6 (`HardRequirement`), seccomp
//!    (`TSYNC` for `net-on`), explicit capability drop (zeroed caps + `NNP=1`,
//!    host UID/GID ownership model without `setuid(65534)`), `PR_SET_DUMPABLE(0)`,
//!    optional IPC/UTS unshare, `setsid`, `PR_SET_PDEATHSIG(SIGKILL)`, cgroups v2, rlimits
//!
//! ## macOS
//! 1. **Sandbox (Seatbelt)** - sandbox-exec with SBPL profile
//! 2. **Resource limits** - rlimits
//!
//! # Usage
//!
//! ```ignore
//! let jail = JailerBuilder::new()
//!     .with_box_id(&box_id)
//!     .with_layout(layout)
//!     .with_security(security)
//!     .build()?;
//!
//! jail.prepare()?;
//! let mut cmd = jail.try_command(&binary, &args)?;
//! cmd.spawn()?;
//! ```

// ============================================================================
// Module declarations
// ============================================================================

// Core modules
mod builder;
mod command;
pub(crate) mod common;
mod error;
mod pre_exec;
pub(crate) mod sandbox;
pub(crate) mod shim_cache;

// Linux-only modules
#[cfg(target_os = "linux")]
pub(crate) mod apparmor;
#[cfg(target_os = "linux")]
pub(crate) mod bwrap;
#[cfg(target_os = "linux")]
pub(crate) mod cgroup;
#[cfg(target_os = "linux")]
pub(crate) mod credentials;
#[cfg(target_os = "linux")]
pub mod landlock;
#[cfg(target_os = "linux")]
pub mod seccomp;

// ============================================================================
// Public re-exports
// ============================================================================

// Core types
pub use crate::runtime::advanced_options::{ResourceLimits, SecurityOptions};
pub use builder::JailerBuilder;
pub use error::{ConfigError, IsolationError, JailerError, SystemError};
pub use sandbox::{
    CompositeSandbox, NoopSandbox, PathAccess, PlatformSandbox, Sandbox, SandboxContext,
    UnixSocketAccess,
};

// ============================================================================
// Teardown facade
// ============================================================================

/// Reap any OS processes still belonging to a box's sandbox (best-effort).
///
/// The semantic teardown entry for the isolation layer: callers name the
/// *box*, not the mechanism, so nothing above the jailer has to know how a box
/// is confined. On Linux the box's whole process tree lives in its cgroup, so
/// this reaps it by id; on platforms with no host-side sandbox tree it is a
/// no-op. Idempotent — safe on an already-stopped or never-started box.
#[cfg(target_os = "linux")]
pub(crate) fn reap_box(box_id: &crate::runtime::id::BoxID) -> bool {
    cgroup::kill_cgroup(box_id)
}

/// See the Linux variant. No host-side sandbox process tree to reap here.
#[cfg(not(target_os = "linux"))]
pub(crate) fn reap_box(_box_id: &crate::runtime::id::BoxID) -> bool {
    false
}

/// Reap any OS processes still belonging to a box's sandbox, propagating
/// unexpected `cgroup.kill` write failures.
///
/// Returns `Ok(true)` when the kill file was written, `Ok(false)` when no
/// cgroup exists, `cgroup.kill` is unsupported on this host, or the platform
/// has no host-side sandbox process tree to reap, and `Err(e)` when writing
/// `cgroup.kill` fails for any other reason (for example `EACCES`, `EPERM`,
/// `EIO`, `EROFS`, or `EISDIR`).
#[cfg(target_os = "linux")]
pub(crate) fn try_reap_box(box_id: &crate::runtime::id::BoxID) -> std::io::Result<bool> {
    cgroup::try_kill_cgroup(box_id)
}

/// See the Linux variant. No host-side sandbox process tree to reap here.
#[cfg(not(target_os = "linux"))]
pub(crate) fn try_reap_box(_box_id: &crate::runtime::id::BoxID) -> std::io::Result<bool> {
    Ok(false)
}

pub(super) const JAILED_RESTORE_UNSUPPORTED: &str =
    "jailed checkpoint restore requires Linux cgroup v2";

/// Verify that a jailed checkpoint restore can safely launch for `box_id`.
///
/// Requires Linux cgroup v2 and an absent or empty per-box `cgroup.procs` so
/// no prior sandbox process tree can share the box cgroup.
#[cfg(target_os = "linux")]
pub(crate) fn verify_jailed_restore_ready(box_id: &crate::runtime::id::BoxID) -> BoxliteResult<()> {
    cgroup::verify_box_cgroup_empty(box_id)
}

/// See the Linux variant. Jailed checkpoint restore is unsupported here.
#[cfg(not(target_os = "linux"))]
pub(crate) fn verify_jailed_restore_ready(
    _box_id: &crate::runtime::id::BoxID,
) -> BoxliteResult<()> {
    Err(boxlite_shared::errors::BoxliteError::Unsupported(
        JAILED_RESTORE_UNSUPPORTED.into(),
    ))
}

/// Reap a box's cgroup process tree and wait up to `timeout` for `cgroup.procs`
/// to drain empty.
#[cfg(target_os = "linux")]
pub(crate) async fn reap_box_and_verify_empty(
    box_id: &crate::runtime::id::BoxID,
    timeout: std::time::Duration,
) -> BoxliteResult<()> {
    reap_box(box_id);
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        match cgroup::verify_box_cgroup_empty(box_id) {
            Ok(()) => return Ok(()),
            Err(err @ boxlite_shared::errors::BoxliteError::InvalidState(_)) => {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    return Err(err);
                }
                tokio::time::sleep(remaining.min(std::time::Duration::from_millis(10))).await;
            }
            Err(err) => return Err(err),
        }
    }
}

/// See the Linux variant. Jailed checkpoint restore is unsupported here.
#[cfg(not(target_os = "linux"))]
#[allow(dead_code)]
pub(crate) async fn reap_box_and_verify_empty(
    _box_id: &crate::runtime::id::BoxID,
    _timeout: std::time::Duration,
) -> BoxliteResult<()> {
    Err(boxlite_shared::errors::BoxliteError::Unsupported(
        JAILED_RESTORE_UNSUPPORTED.into(),
    ))
}

#[cfg(any(target_os = "linux", test))]
async fn reap_box_and_verify_empty_dispatch<F, Fut, R>(
    cgroup_v2_available: bool,
    box_id: &crate::runtime::id::BoxID,
    verify_empty: F,
    reap_only: R,
) -> BoxliteResult<()>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = BoxliteResult<()>>,
    R: FnOnce(),
{
    if cgroup_v2_available {
        verify_empty().await
    } else {
        tracing::warn!(
            box_id = %box_id,
            "cgroup v2 is unavailable; falling back to best-effort reap during stop"
        );
        reap_only();
        Ok(())
    }
}

/// Reap a box's sandbox process tree and verify `cgroup.procs` drains empty
/// when Linux cgroup v2 is available; otherwise fall back to best-effort reap
/// so stopping a paused jailed box does not deadlock on `Unsupported`.
#[cfg(target_os = "linux")]
pub(crate) async fn reap_box_and_verify_empty_if_available(
    box_id: &crate::runtime::id::BoxID,
    timeout: std::time::Duration,
) -> BoxliteResult<()> {
    reap_box_and_verify_empty_dispatch(
        cgroup::is_cgroup_v2_available(),
        box_id,
        || reap_box_and_verify_empty(box_id, timeout),
        || {
            reap_box(box_id);
        },
    )
    .await
}

/// See the Linux variant. No Linux cgroup v2 exists here, so fall back to best-effort reap.
#[cfg(not(target_os = "linux"))]
pub(crate) async fn reap_box_and_verify_empty_if_available(
    box_id: &crate::runtime::id::BoxID,
    _timeout: std::time::Duration,
) -> BoxliteResult<()> {
    reap_box(box_id);
    Ok(())
}

#[cfg(any(target_os = "linux", test))]
fn reap_box_and_verify_empty_sync_dispatch<F, R>(
    cgroup_v2_available: bool,
    box_id: &crate::runtime::id::BoxID,
    verify_empty: F,
    reap_only: R,
) -> BoxliteResult<()>
where
    F: FnOnce() -> BoxliteResult<()>,
    R: FnOnce(),
{
    if cgroup_v2_available {
        verify_empty()
    } else {
        tracing::warn!(
            box_id = %box_id,
            "cgroup v2 is unavailable; falling back to best-effort reap during sync cleanup"
        );
        reap_only();
        Ok(())
    }
}

/// Synchronously reap a box's sandbox process tree and verify `cgroup.procs`
/// drains empty within `timeout` when Linux cgroup v2 is available; otherwise
/// fall back to best-effort reap.
#[cfg(target_os = "linux")]
pub(crate) fn reap_box_and_verify_empty_sync_if_available(
    box_id: &crate::runtime::id::BoxID,
    timeout: std::time::Duration,
) -> BoxliteResult<()> {
    reap_box_and_verify_empty_sync_dispatch(
        cgroup::is_cgroup_v2_available(),
        box_id,
        || {
            reap_box(box_id);
            let deadline = std::time::Instant::now() + timeout;
            loop {
                match cgroup::verify_box_cgroup_empty(box_id) {
                    Ok(()) => return Ok(()),
                    Err(err @ boxlite_shared::errors::BoxliteError::InvalidState(_)) => {
                        let remaining =
                            deadline.saturating_duration_since(std::time::Instant::now());
                        if remaining.is_zero() {
                            return Err(err);
                        }
                        std::thread::sleep(remaining.min(std::time::Duration::from_millis(10)));
                    }
                    Err(err) => return Err(err),
                }
            }
        },
        || {
            reap_box(box_id);
        },
    )
}

/// See the Linux variant. No Linux cgroup v2 exists here, so fall back to best-effort reap.
#[cfg(not(target_os = "linux"))]
pub(crate) fn reap_box_and_verify_empty_sync_if_available(
    box_id: &crate::runtime::id::BoxID,
    _timeout: std::time::Duration,
) -> BoxliteResult<()> {
    reap_box(box_id);
    Ok(())
}

/// Verify a jailed box's cgroup has no live processes when Linux cgroup v2 is
/// available. Returns `Ok(())` on non-Linux hosts or when cgroup v2 is absent.
#[cfg(target_os = "linux")]
pub(crate) fn verify_jailed_cgroup_empty_if_available(
    box_id: &crate::runtime::id::BoxID,
) -> BoxliteResult<()> {
    if !cgroup::is_cgroup_v2_available() {
        return Ok(());
    }
    cgroup::verify_box_cgroup_empty(box_id)
}

/// See the Linux variant. No Linux cgroup v2 exists here.
#[cfg(not(target_os = "linux"))]
pub(crate) fn verify_jailed_cgroup_empty_if_available(
    _box_id: &crate::runtime::id::BoxID,
) -> BoxliteResult<()> {
    Ok(())
}

// Volume specification (convenience re-export)
pub use crate::runtime::options::VolumeSpec;
use crate::runtime::options::{MountSpec, MountType};

// Linux-specific exports
#[cfg(target_os = "linux")]
pub use bwrap::{build_shim_command, is_available as is_bwrap_available};
#[cfg(target_os = "linux")]
pub use landlock::{build_landlock_ruleset, is_landlock_available};
#[cfg(target_os = "linux")]
pub use sandbox::{BwrapSandbox, LandlockSandbox};
#[cfg(target_os = "linux")]
pub use seccomp::SeccompRole;

// macOS-specific exports
#[cfg(target_os = "macos")]
pub use sandbox::SeatbeltSandbox;
#[cfg(target_os = "macos")]
pub use sandbox::seatbelt::{
    SANDBOX_EXEC_PATH, get_base_policy, get_network_policy, is_sandbox_available,
};

// ============================================================================
// Jail trait — public contract
// ============================================================================

use boxlite_shared::errors::BoxliteResult;
use std::path::Path;
use std::process::Command;

/// Process confinement for subprocess isolation.
///
/// Provides the public contract for building isolated commands.
/// Callers don't know or care about the mechanism (bwrap, sandbox-exec, etc.).
///
/// ```ignore
/// let jail: &impl Jail = &jailer;
/// jail.prepare()?;
/// let mut cmd = jail.try_command(&binary, &args)?;
/// cmd.spawn()?;
/// ```
pub trait Jail: Send + Sync {
    /// Pre-spawn setup. Call before `command()`.
    ///
    /// On Linux: userns preflight + cgroup creation.
    /// On macOS: no-op.
    fn prepare(&self) -> BoxliteResult<()>;

    /// Build a confined command, ready to spawn.
    ///
    /// Returns a `Command` with sandbox wrapping and `pre_exec` hook
    /// (PID file, FD cleanup, rlimits, cgroup join). If [`Jail::try_command`]
    /// returns an error, this logs the full `BoxliteError` and returns a
    /// fail-closed `Command` whose `spawn()` fails with `EIO` without
    /// executing the target binary. Callers that need the detailed
    /// `BoxliteError` or inspect the `Command` without calling `spawn()`
    /// should use [`Jail::try_command`] instead.
    fn command(&self, binary: &Path, args: &[String]) -> Command;

    /// Build a confined command, propagating backing-chain or path-access I/O errors.
    fn try_command(&self, binary: &Path, args: &[String]) -> BoxliteResult<Command> {
        Ok(self.command(binary, args))
    }
}

// ============================================================================
// Jailer<S: Sandbox> — implements Jail
// ============================================================================

use crate::disk::read_backing_chain;
use crate::runtime::layout::{BoxFilesystemLayout, FilesystemLayout, dirs};
use crate::volumes::{VolumeShare, classify_volume_share};
use std::ffi::OsStr;
use std::path::PathBuf;

// ============================================================================
// Path access rules — granular filesystem permissions
// ============================================================================

/// Build granular [`PathAccess`] rules from the box layout.
///
/// Instead of granting access to the entire box directory, each file and
/// directory is listed individually with the minimum required access level.
///
/// ## Sandbox filesystem layout
///
/// ```text
/// {box_dir}/                          # NOT granted wholesale
/// ├── boot/                       [RO]  # staged custom kernel + initramfs
/// ├── shared/                     [RW]  # guest-visible virtio-fs share root
/// ├── sockets/                    [RW]  # libkrun vsock/unix sockets
/// ├── tmp/                        [RW]  # shim/libkrun transient temp files
/// ├── logs/                       [RW]  # shim logging + VM console output
/// │   ├── boxlite-shim.log                # tracing_appender daily log
/// │   └── console.log                     # libkrun serial console (krun_set_console_output)
/// ├── exit                        [RW]  # crash_capture ExitInfo JSON
/// ├── disks/                      [RW]  # disk images
/// │   ├── disk.qcow2                      # VM/container root disk image
/// │   └── guest-rootfs.qcow2              # guest rootfs COW overlay
/// ├── mounts/                     [--]  # EXCLUDED: host writes, shim reads via shared/
/// ├── shim.pid                    [--]  # EXCLUDED: written by pre_exec (before sandbox)
/// └── shim.stderr                 [--]  # EXCLUDED: host creates before spawn
///
/// External read-only paths:
/// ~/.boxlite/rootfs/              [RO]  # shared guest rootfs backing directory
/// ~/.boxlite/layers/              [RO]  # disk fork points (snapshot/clone bases)
///
/// User volumes and bind mounts:
/// {host_path}                     [per VolumeSpec.read_only]
/// {source}                        [per MountSpec.read_only]
/// ```
#[cfg(test)]
fn build_path_access(
    layout: &BoxFilesystemLayout,
    volumes: &[VolumeSpec],
    mounts: &[MountSpec],
) -> BoxliteResult<Vec<PathAccess>> {
    build_path_access_with_additional(layout, volumes, mounts, &[])
}

fn build_path_access_with_additional(
    layout: &BoxFilesystemLayout,
    volumes: &[VolumeSpec],
    mounts: &[MountSpec],
    additional: &[PathAccess],
) -> BoxliteResult<Vec<PathAccess>> {
    let mut paths = Vec::new();
    // Runtime-owned directories granted read-only below. A user volume or
    // bind mount naming one of these must not strip its read-only sandbox
    // grant (see the retain before the return).
    let mut runtime_ro = Vec::new();

    // Writable directories (shim creates files inside these at runtime)
    // Note: mounts_dir not included — host writes before spawn, shim accesses via shared_dir
    for dir in [layout.tmp_dir(), layout.logs_dir()] {
        if dir.exists() {
            paths.push(PathAccess {
                path: dir,
                writable: true,
            });
        }
    }

    // Socket paths: the real sockets dir (inodes are created there through
    // the symlink), the /tmp/bl-{uid}/{box_id} binding symlink (the literal
    // path used at bind/connect time), and read-only traversal of the
    // per-user parent. Gated on the REAL dir only (box prepared) — never on
    // global /tmp state, so the emitted profile is deterministic.
    if layout.sockets_dir().exists() {
        for (path, writable) in layout.sockets().policy_paths() {
            paths.push(PathAccess { path, writable });
        }
    }

    // Writable files (pre-created before sandbox for bind-mounting)
    // Note: console_output_path() not listed — lives inside logs/ [RW subpath]
    for file in [
        layout.exit_file_path(),
        layout.disk_path(),
        layout.guest_rootfs_disk_path(),
    ] {
        if file.exists() {
            paths.push(PathAccess {
                path: file,
                writable: true,
            });
        }
    }

    // Qcow2 overlays may reference backing files outside box_dir (for example
    // ~/.boxlite/images/disk-images/*.ext4). Under deny-default seatbelt, those
    // backing files must be explicitly granted as read-only or libkrun fails
    // virtio-blk setup with EINVAL.
    //
    // Cloned boxes have multi-level backing chains (clone → source → base image),
    // so we traverse the full chain to grant access to every backing file.
    for qcow2 in [layout.disk_path(), layout.guest_rootfs_disk_path()] {
        if !qcow2.try_exists().map_err(|e| {
            boxlite_shared::errors::BoxliteError::Storage(format!(
                "Failed to inspect qcow2 disk {}: {}",
                qcow2.display(),
                e
            ))
        })? {
            continue;
        }
        for backing_path in read_backing_chain(&qcow2)? {
            if let Some(parent) = backing_path.parent().filter(|p| p.exists()) {
                paths.push(PathAccess {
                    path: parent.to_path_buf(),
                    writable: false,
                });
            }
            paths.push(PathAccess {
                path: backing_path,
                writable: false,
            });
        }
    }

    let boot_dir = layout.boot_dir();
    if boot_dir.exists() {
        runtime_ro.push(boot_dir.clone());
        paths.push(PathAccess {
            path: boot_dir,
            writable: false,
        });
    }

    // shared/ is exposed as a read-write virtio-fs share root on macOS.
    // libkrun's passthrough fs opens this path during worker init; under
    // deny-default seatbelt it must be writable to avoid EPERM startup panics.
    let shared_dir = layout.shared_dir();
    if shared_dir.exists() {
        paths.push(PathAccess {
            path: shared_dir,
            writable: true,
        });
    }

    // Bases directory: shared backing files (snapshots, clone bases, rootfs cache).
    // The qcow2 overlay references backing files in bases/ directly.
    // Disk images are data (read by the hypervisor, not executed on the host).
    if let Some(bases_dir) = layout
        .root()
        .parent()
        .and_then(|boxes| boxes.parent())
        .map(|home| home.join("bases"))
        .filter(|p| p.exists())
    {
        // The directly-mounted rootfs ext4 is addressed by its *canonical* bases
        // path (BaseDiskManager::new canonicalizes at construction). Grant the
        // canonical path too, or a symlinked BOXLITE_HOME / bases/ leaves bwrap
        // mounting the logical path while libkrun opens the canonical one —
        // "Disk image not found" inside the sandbox.
        let bases_dir = bases_dir.canonicalize().unwrap_or(bases_dir);
        runtime_ro.push(bases_dir.clone());
        paths.push(PathAccess {
            path: bases_dir,
            writable: false,
        });
    }

    // The in-shim network backend may validate upstream TLS certificates
    // (for example secret-injection MITM forwarding). Keep host trust
    // stores readable inside the sandbox without granting broader /etc access.
    for path in system_ca_paths() {
        if path.exists() {
            runtime_ro.push(path.clone());
            paths.push(PathAccess {
                path,
                writable: false,
            });
        }
    }

    // User volumes. Directories are shared directly, so grant the VMM access.
    // Single files use the system share or a separate staging grant. Never
    // grant their source directory. Managed grants also come from volume_access.
    for vol in volumes {
        if vol.managed_volume.is_some() && !vol.has_cloud_compat_marker() {
            continue;
        }
        let p = PathBuf::from(&vol.host_path);
        // A cloud root was already validated at resolve time by the bounded
        // probe (real directory, no symlink). Re-statting it here would hang
        // on a backend that wedged after the probe, so grant it directly.
        if vol.has_cloud_compat_marker() {
            paths.push(PathAccess {
                path: p,
                writable: !vol.read_only,
            });
            continue;
        }
        if let Some(VolumeShare::Dir(dir)) = classify_volume_share(&p) {
            paths.push(PathAccess {
                path: dir,
                writable: !vol.read_only,
            });
        }
    }

    // Typed binds follow the same directory-only rule as user volumes.
    for mount in mounts {
        if mount.mount_type != MountType::Bind {
            continue;
        }
        let Some(source) = mount.source.as_deref() else {
            continue;
        };
        if let Some(VolumeShare::Dir(dir)) = classify_volume_share(Path::new(source)) {
            paths.push(PathAccess {
                path: dir,
                writable: !mount.read_only,
            });
        }
    }

    // Include caller-supplied grants (including canonicalized directory shares
    // from `vmm_spawn.rs`) before applying the `runtime_ro` filter so no
    // additional entry can re-introduce write access to a runtime-owned path.
    paths.extend_from_slice(additional);

    // A user volume, bind mount, or additional grant overlapping a runtime-owned
    // path (boot state, bases, host trust stores) — whether exact, ancestor, or
    // descendant — must not strip that path's read-only sandbox grant or expose
    // its subtree to writes across bwrap, seatbelt, or native Landlock.
    let runtime_ro: Vec<PathBuf> = runtime_ro
        .iter()
        .map(|p| p.canonicalize().unwrap_or_else(|_| p.clone()))
        .collect();
    paths.retain(|pa| {
        if !pa.writable {
            return true;
        }
        let canonical = pa.path.canonicalize().unwrap_or_else(|_| pa.path.clone());
        !runtime_ro
            .iter()
            .any(|runtime| runtime.starts_with(&canonical) || canonical.starts_with(runtime))
    });

    Ok(paths)
}

fn system_ca_paths() -> [PathBuf; 6] {
    // Directory mounts already expose their bundles. Binding those files again
    // fails with bwrap 0.12+ when the directory supplied a symlink destination.
    [
        PathBuf::from("/etc/ssl/certs"),
        // NixOS links the bundle outside /etc/ssl/certs via /etc/static.
        PathBuf::from("/etc/static/ssl/certs/ca-certificates.crt"),
        PathBuf::from("/etc/pki/tls/certs"),
        PathBuf::from("/etc/ca-certificates"),
        PathBuf::from("/etc/ssl/cert.pem"),
        PathBuf::from("/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem"),
    ]
}

/// Pre-staged shim outcome passed into [`Jailer`] when staging ran off-thread.
#[derive(Debug, Clone, Default)]
pub(crate) enum StagedShim {
    /// Staging has not been attempted yet; [`Jailer::command`] stages lazily.
    #[default]
    Unstaged,
    /// Shim was already staged at this path.
    Staged(PathBuf),
    /// Staging failed and was already logged; fall back to the original shim.
    Fallback,
}

/// Jailer provides process isolation for boxlite-shim.
///
/// Encapsulates security configuration and delegates to a [`Sandbox`]
/// for platform-specific wrapping. All common isolation (FD cleanup,
/// rlimits, cgroup join) is applied via `pre_exec` hook.
///
/// Construct via [`JailerBuilder`]:
///
/// ```ignore
/// use boxlite::jailer::{Jail, JailerBuilder};
///
/// let jail = JailerBuilder::new()
///     .with_box_id(&box_id)
///     .with_layout(layout)
///     .with_security(security)
///     .build()?;
///
/// jail.prepare()?;
/// let mut cmd = jail.try_command(&binary, &args)?;
/// cmd.spawn()?;
/// ```
#[derive(Debug)]
pub struct Jailer<S: Sandbox> {
    /// Platform-specific sandbox implementation.
    sandbox: S,
    /// Security configuration options.
    pub(crate) security: SecurityOptions,
    /// Volume mounts (for sandbox path restrictions).
    pub(crate) volumes: Vec<VolumeSpec>,
    /// Typed mounts (for sandbox path restrictions).
    pub(crate) mounts: Vec<MountSpec>,
    /// Unique box identifier.
    pub(crate) box_id: String,
    /// Box filesystem layout (provides typed path accessors).
    pub(crate) layout: BoxFilesystemLayout,
    pub(crate) shim_cache_dir: Option<PathBuf>,
    pub(crate) staged_shim: StagedShim,
    network_launch: Option<String>,
    /// FDs to preserve through pre_exec: each (source_fd, target_fd) is dup2'd
    /// before FD cleanup. Used for watchdog pipe inheritance across fork.
    pub(crate) preserved_fds: Vec<(std::os::fd::RawFd, i32)>,
    /// Detach-mode process isolation: see [`pre_exec::add_pre_exec_hook`]
    /// — `true` adds `setsid()` to the pre_exec chain, `false` sets the
    /// child's process group to itself at `Command` build time.
    pub(crate) detach: bool,
    /// Caller-defined filesystem permissions required by the confined shim.
    pub(crate) additional_path_access: Vec<PathAccess>,
    /// Whether the shim runs a network backend and needs its AF_UNIX endpoints.
    pub(crate) network_backend_enabled: bool,
}

impl<S: Sandbox> Jail for Jailer<S> {
    fn prepare(&self) -> BoxliteResult<()> {
        if !self.security.jailer_enabled {
            return Ok(());
        }
        self.sandbox.validate_composition()?;

        self.prepare_sockets()?;

        // Setup only needs launch metadata (e.g. cgroup limits). Compute the
        // filesystem policy in command(), after the writable files exist.
        self.sandbox.setup(&self.setup_context())
    }

    /// Build a confined command, returning a fail-closed `Command` on error.
    ///
    /// On error, logs the full `BoxliteError` and returns an empty `Command`
    /// whose `spawn()` fails with `EIO` without executing `binary`. Callers
    /// that need the detailed `BoxliteError` or inspect the `Command` without
    /// spawning should call [`Jail::try_command`] instead.
    fn command(&self, binary: &Path, args: &[String]) -> Command {
        use std::os::unix::process::CommandExt;

        match self.try_command(binary, args) {
            Ok(cmd) => cmd,
            Err(err) => {
                tracing::error!(
                    binary = %binary.display(),
                    error = %err,
                    "Failed to build confined command; returning fail-closed command"
                );
                let mut cmd = Command::new("");
                // SAFETY: Closure performs no allocations, locks, or non-async-signal-safe calls;
                // it only returns a static raw OS error so spawn() fails closed without execing.
                unsafe {
                    cmd.pre_exec(|| Err(std::io::Error::from_raw_os_error(libc::EIO)));
                }
                cmd
            }
        }
    }

    fn try_command(&self, binary: &Path, args: &[String]) -> BoxliteResult<Command> {
        self.try_command_with_cgroup(binary, args, false)
    }
}

impl<S: Sandbox> Jailer<S> {
    pub(crate) fn try_command_with_cgroup(
        &self,
        binary: &Path,
        args: &[String],
        require_cgroup: bool,
    ) -> BoxliteResult<Command> {
        if self.security.jailer_enabled {
            self.sandbox.validate_composition()?;
        }
        #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
        let (mut ctx, mut cmd) = self.prepare_base_command(binary, args)?;

        #[cfg(target_os = "linux")]
        if self.security.jailer_enabled && self.sandbox.is_native_landlock() {
            if !self.sandbox.is_available() {
                return Err(boxlite_shared::errors::BoxliteError::Unsupported(
                    landlock::native_landlock_unavailable_reason(),
                ));
            }
            tracing::info!(
                sandbox = self.sandbox.name(),
                "Applying native Landlock sandbox isolation"
            );
            let ruleset_fd = self.prepare_native_landlock(&mut ctx, &mut cmd, binary)?;
            cgroup::apply_cgroup_pre_exec(
                cgroup::build_cgroup_procs_path(&self.box_id),
                &self.box_id,
                &mut cmd,
                require_cgroup,
            )?;
            let resource_limits = self.security.resource_limits.clone();
            let pid_writer = self.pid_file_writer();
            pre_exec::add_native_pre_exec_hook(
                &mut cmd,
                resource_limits,
                pid_writer,
                self.preserved_fds.clone(),
                self.detach,
                ruleset_fd,
            )
            .map_err(|e| {
                boxlite_shared::errors::BoxliteError::Engine(format!(
                    "failed to configure native pre_exec hook: {e}"
                ))
            })?;
            return Ok(cmd);
        }

        if self.security.jailer_enabled && self.sandbox.is_available() {
            tracing::info!(sandbox = self.sandbox.name(), "Applying sandbox isolation");
            self.sandbox.try_apply(&ctx, &mut cmd, require_cgroup)?;
        } else if self.security.jailer_enabled {
            if require_cgroup {
                return Err(boxlite_shared::errors::BoxliteError::Unsupported(
                    "jailed checkpoint restore requires an available Linux sandbox".into(),
                ));
            }
            tracing::warn!("Sandbox not available, falling back to direct command");
        } else {
            tracing::info!("Jailer disabled, running shim without sandbox isolation");
        }

        // Pre-exec hook: PID file, FD preservation, FD cleanup, rlimits. The
        // PID file goes first on purpose — see `pre_exec`'s module docs.
        // Sandbox-specific pre_exec hooks (cgroup, Landlock) are already added
        // by sandbox.try_apply() above — Command supports multiple pre_exec closures.
        let resource_limits = self.security.resource_limits.clone();
        let pid_writer = self.pid_file_writer();
        pre_exec::add_pre_exec_hook(
            &mut cmd,
            resource_limits,
            pid_writer,
            self.preserved_fds.clone(),
            self.detach,
        );
        Ok(cmd)
    }
    fn prepare_base_command(
        &self,
        binary: &Path,
        args: &[String],
    ) -> BoxliteResult<(SandboxContext<'_>, Command)> {
        // Pre-create writable files + dirs for sandbox bind-mounting
        if self.security.jailer_enabled {
            let _ = std::fs::create_dir_all(self.layout.logs_dir());
            for path in [
                self.layout.exit_file_path(),
                self.layout.console_output_path(),
            ] {
                if !path.exists() {
                    let _ = std::fs::File::create(&path);
                }
            }
        }

        let mut ctx = if self.security.jailer_enabled {
            self.context()?
        } else {
            self.setup_context()
        };

        let mut effective_binary = binary.to_path_buf();
        if self.security.jailer_enabled {
            let bin_dir = self.layout.bin_dir();
            if let Err(err) = std::fs::remove_dir_all(&bin_dir)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(path = %bin_dir.display(), error = %err, "Failed to remove legacy shim directory");
            }
            let mut staged_ok = false;
            if let Some(cache_dir) = self.resolve_shim_cache_dir() {
                match &self.staged_shim {
                    StagedShim::Staged(staged) => {
                        effective_binary = staged.clone();
                        staged_ok = true;
                    }
                    StagedShim::Fallback => {}
                    StagedShim::Unstaged => match shim_cache::stage_shim(binary, &cache_dir) {
                        Ok(staged) => {
                            effective_binary = staged;
                            staged_ok = true;
                        }
                        Err(err) => {
                            tracing::warn!(error = %err, "Failed to stage shim, using original")
                        }
                    },
                }
                ctx.shim_cache_dir = Some(cache_dir);
            } else {
                tracing::debug!(box_id = %self.box_id, "No shim cache directory resolved, using original shim");
            }

            // Keep the original library directory visible to the dynamic linker.
            let original_dir = binary.parent().filter(|p| !p.as_os_str().is_empty());
            let effective_dir = effective_binary
                .parent()
                .filter(|p| p.exists())
                .map(|p| p.canonicalize().unwrap_or_else(|_| p.to_path_buf()));
            for dir in original_dir
                .filter(|p| p.exists())
                .into_iter()
                .chain(effective_dir.as_deref())
            {
                // A user volume naming the shim directory must not strip its
                // read-only sandbox binding: drop the writable twin, the
                // runtime binding wins (fail closed).
                let dir_canonical = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
                ctx.paths.retain(|pa| {
                    if !pa.writable {
                        return true;
                    }
                    let canonical = pa.path.canonicalize().unwrap_or_else(|_| pa.path.clone());
                    canonical != dir_canonical
                });
                if !ctx.paths.iter().any(|pa| pa.path == dir && !pa.writable) {
                    ctx.paths.push(PathAccess {
                        path: dir.to_path_buf(),
                        writable: false,
                    });
                }
            }

            // On fallback (staging failed or no cache dir), a symlinked runtime/
            // layout points outside effective_dir/original_dir; grant read-only
            // single-file access to each resolved target without exposing sibling files.
            if !staged_ok {
                for file in shim_cache::resolve_runtime_files(&effective_binary).files {
                    let inside_granted_dir = original_dir
                        .is_some_and(|dir| file.canonical_source.starts_with(dir))
                        || effective_dir
                            .as_deref()
                            .is_some_and(|dir| file.canonical_source.starts_with(dir));
                    if !inside_granted_dir
                        && !ctx.paths.iter().any(|pa| pa.path == file.canonical_source)
                    {
                        ctx.paths.push(PathAccess {
                            path: file.canonical_source,
                            writable: false,
                        });
                    }
                }
            }
        }

        // Start with a bare command. Sandbox.apply() modifies it in-place.
        let mut cmd = Command::new(&effective_binary);
        let key = crate::net::gvproxy::link::SHIM_LINK;
        cmd.env_remove(key);
        if let Some(launch) = &self.network_launch {
            cmd.env(key, launch);
        }
        cmd.args(args);
        Ok((ctx, cmd))
    }
}

/// Inputs for the Linux no-fork `clone3` spawn path.
///
/// `cmd` carries the program, argv, working directory, and environment
/// overrides. When `clear_env` is `true` (native Landlock mode), `spawn_no_fork`
/// starts from an empty environment and passes only entries explicitly set on
/// `cmd`; otherwise it overlays incremental `Command::env` / `env_remove`
/// changes onto the parent process environment.
#[cfg(any(test, target_os = "linux"))]
fn resolve_spawn_cgroup_dir(
    box_id: &str,
    jailer_enabled: bool,
    sandbox_available: bool,
    cgroup_dir: Option<PathBuf>,
    require_cgroup: bool,
) -> BoxliteResult<Option<PathBuf>> {
    if !jailer_enabled {
        return Ok(None);
    }
    if !sandbox_available {
        if require_cgroup {
            return Err(boxlite_shared::errors::BoxliteError::Unsupported(
                "jailed checkpoint restore requires an available Linux sandbox".into(),
            ));
        }
        tracing::warn!("Sandbox not available, falling back to direct command");
        return Ok(None);
    }
    if require_cgroup && cgroup_dir.is_none() {
        return Err(boxlite_shared::errors::BoxliteError::Engine(format!(
            "jailed checkpoint restore requires cgroup v2 directory for box {box_id}"
        )));
    }
    Ok(cgroup_dir)
}

#[cfg(target_os = "linux")]
const HOST_THP_ENABLED_PATH: &str = "/sys/kernel/mm/transparent_hugepage/enabled";

/// Parse `/sys/kernel/mm/transparent_hugepage/enabled` and return `true` only
/// when the single active bracketed mode is `[always]` or `[madvise]`.
#[cfg(any(test, target_os = "linux"))]
pub(crate) fn is_host_thp_enabled_content(content: &str) -> bool {
    let mut active = None;
    for token in content.split_whitespace() {
        if let Some(mode) = token.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            if active.is_some() {
                return false;
            }
            active = Some(mode);
        }
    }
    matches!(active, Some("always" | "madvise"))
}

/// Gate `KRUN_USE_THP=1` / `BOXLITE_VMM_USE_THP=1` and read-only THP sysfs access
/// on host THP availability, reading sysfs only when at least one flag is `"1"`.
///
/// Returns `(forward_krun_thp, forward_vmm_thp, allow_thp_sysfs)`.
#[cfg(any(test, target_os = "linux"))]
pub(crate) fn resolve_native_thp_flags(
    krun_use_thp: Option<&OsStr>,
    vmm_use_thp: Option<&OsStr>,
    read_host_thp: impl FnOnce() -> Option<String>,
) -> (bool, bool, bool) {
    let want_krun = krun_use_thp == Some(OsStr::new("1"));
    let want_vmm = vmm_use_thp == Some(OsStr::new("1"));
    if !want_krun && !want_vmm {
        return (false, false, false);
    }
    let host_enabled = read_host_thp().is_some_and(|c| is_host_thp_enabled_content(&c));
    if !host_enabled {
        return (false, false, false);
    }
    (want_krun, want_vmm, true)
}

#[cfg(target_os = "linux")]
pub(crate) fn resolve_host_thp_flags() -> (bool, bool, bool) {
    resolve_native_thp_flags(
        std::env::var_os("KRUN_USE_THP").as_deref(),
        std::env::var_os("BOXLITE_VMM_USE_THP").as_deref(),
        || std::fs::read_to_string(HOST_THP_ENABLED_PATH).ok(),
    )
}

/// Build the minimal `LD_LIBRARY_PATH` for the native Linux jailer from the
/// effective (staged or fallback) and original shim directories.
#[cfg(any(test, target_os = "linux"))]
pub(crate) fn resolve_native_ld_library_path(
    original_binary: &Path,
    effective_binary: &Path,
) -> String {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut push_parent = |bin: &Path| {
        if let Some(parent) = bin.parent().filter(|p| !p.as_os_str().is_empty()) {
            let dir = parent
                .canonicalize()
                .unwrap_or_else(|_| parent.to_path_buf());
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
    };
    push_parent(effective_binary);
    push_parent(original_binary);
    dirs.into_iter()
        .map(|d| d.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(":")
}

#[cfg(target_os = "linux")]
pub(crate) struct LinuxSpawnPlan {
    pub cmd: Command,
    pub resource_limits: ResourceLimits,
    pub pid_file_path: PathBuf,
    pub preserved_fds: Vec<(std::os::fd::RawFd, std::os::fd::RawFd)>,
    pub detach: bool,
    pub cgroup_dir: Option<PathBuf>,
    pub require_cgroup: bool,
    pub native_landlock: bool,
    pub landlock_ruleset_fd: Option<std::os::fd::OwnedFd>,
    pub clear_env: bool,
    pub chdir_root: bool,
    pub set_pdeathsig: bool,
    pub new_session: bool,
    pub unshare_ipc_uts: bool,
    pub drop_caps: bool,
}

#[cfg(target_os = "linux")]
impl<S: Sandbox> Jailer<S> {
    pub(crate) fn is_native_landlock(&self) -> bool {
        self.sandbox.is_native_landlock()
    }

    fn configure_native_env(
        &self,
        cmd: &mut Command,
        ld_library_path: &str,
        forward_krun_thp: bool,
        forward_vmm_thp: bool,
    ) {
        let tmp_dir = self.layout.tmp_dir();
        let host_rust_log = std::env::var("RUST_LOG").ok();
        let host_rust_backtrace = std::env::var("RUST_BACKTRACE").ok();
        let host_shim_timing = std::env::var_os("BOXLITE_SHIM_TIMING");
        let shim_link_key = crate::net::gvproxy::link::SHIM_LINK;

        cmd.env_clear();
        cmd.env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
        cmd.env("HOME", "/root");
        if !ld_library_path.is_empty() {
            cmd.env("LD_LIBRARY_PATH", ld_library_path);
        }
        cmd.env("BOXLITE_BOX_ID", &self.box_id);
        cmd.env("TMPDIR", &tmp_dir);
        cmd.env("TMP", &tmp_dir);
        cmd.env("TEMP", &tmp_dir);
        if let Some(launch) = &self.network_launch {
            cmd.env(shim_link_key, launch);
        }
        if let Some(rust_log) = host_rust_log {
            cmd.env("RUST_LOG", rust_log);
        }
        if let Some(rust_backtrace) = host_rust_backtrace {
            cmd.env("RUST_BACKTRACE", rust_backtrace);
        }
        if forward_krun_thp {
            cmd.env("KRUN_USE_THP", "1");
        }
        if forward_vmm_thp {
            cmd.env("BOXLITE_VMM_USE_THP", "1");
        }
        if host_shim_timing.as_deref() == Some(OsStr::new("1")) {
            cmd.env("BOXLITE_SHIM_TIMING", "1");
        }
        for key in &self.security.env_allowlist {
            if matches!(
                key.as_str(),
                "PATH"
                    | "HOME"
                    | "LD_LIBRARY_PATH"
                    | "BOXLITE_BOX_ID"
                    | "TMPDIR"
                    | "TMP"
                    | "TEMP"
                    | "KRUN_USE_THP"
                    | "BOXLITE_VMM_USE_THP"
                    | "BOXLITE_SHIM_TIMING"
                    | "RUST_LOG"
                    | "RUST_BACKTRACE"
            ) || key == shim_link_key
            {
                continue;
            }
            if let Some(val) = std::env::var_os(key) {
                cmd.env(key, val);
            }
        }
    }

    fn prepare_native_landlock(
        &self,
        ctx: &mut SandboxContext<'_>,
        cmd: &mut Command,
        binary: &Path,
    ) -> BoxliteResult<std::os::fd::OwnedFd> {
        let effective_binary = PathBuf::from(cmd.get_program());
        for candidate in [binary, effective_binary.as_path()] {
            if let Ok(canonical) = candidate.canonicalize()
                && !ctx.paths.iter().any(|pa| pa.path == canonical)
            {
                ctx.paths.push(PathAccess {
                    path: canonical,
                    writable: false,
                });
            }
        }

        let ld_library_path = resolve_native_ld_library_path(binary, &effective_binary);
        let (forward_krun_thp, forward_vmm_thp, allow_thp_sysfs) = resolve_host_thp_flags();
        self.configure_native_env(cmd, &ld_library_path, forward_krun_thp, forward_vmm_thp);

        // Exclude the /tmp/bl-{uid}/{box_id} socket binding symlink from Phase 1d
        // so it can never be treated as a writable path; Phase 1a pins the real
        // sockets_dir strictly via O_NOFOLLOW | O_DIRECTORY and Phase 1e reuses
        // that pinned inode. User writable directory shares already arrive
        // canonicalized from `ResolvedShare` via `additional_path_access`, so
        // no secondary canonicalization happens here.
        let socket_binding_dir = self.layout.sockets().binding_dir();
        ctx.paths
            .retain(|pa| !(pa.writable && pa.path == socket_binding_dir));

        let required_rw_paths = vec![
            self.layout.logs_dir(),
            self.layout.sockets_dir(),
            self.layout.tmp_dir(),
        ];
        landlock::build_landlock_ruleset_fd_with_context(
            &ctx.paths,
            &required_rw_paths,
            Some(&ctx.unix_sockets),
            ctx.network_enabled,
            allow_thp_sysfs,
        )
        .map_err(boxlite_shared::errors::BoxliteError::from)
    }
}

#[cfg(target_os = "linux")]
impl Jailer<PlatformSandbox> {
    pub(crate) async fn prepare_async(&self, require_cgroup: bool) -> BoxliteResult<()> {
        if !self.security.jailer_enabled {
            return Ok(());
        }
        self.sandbox.validate_composition()?;
        if require_cgroup && !self.sandbox.is_available() {
            return Err(boxlite_shared::errors::BoxliteError::Unsupported(
                "jailed checkpoint restore requires an available Linux sandbox".into(),
            ));
        }
        self.prepare_sockets()?;
        self.sandbox
            .setup_async(&self.setup_context(), require_cgroup)
            .await
    }

    pub(crate) fn build_linux_spawn_plan(
        &self,
        binary: &Path,
        args: &[String],
        require_cgroup: bool,
    ) -> BoxliteResult<Option<LinuxSpawnPlan>> {
        if self.security.jailer_enabled {
            self.sandbox.validate_composition()?;
        }
        if self.sandbox.is_native_landlock() {
            let (mut ctx, mut cmd) = self.prepare_base_command(binary, args)?;
            if !self.security.jailer_enabled {
                tracing::info!("Jailer disabled, running shim without sandbox isolation");
                return Ok(Some(LinuxSpawnPlan {
                    cmd,
                    resource_limits: self.security.resource_limits.clone(),
                    pid_file_path: self.layout.pid_file_path(),
                    preserved_fds: self.preserved_fds.clone(),
                    detach: self.detach,
                    cgroup_dir: None,
                    require_cgroup: false,
                    native_landlock: false,
                    landlock_ruleset_fd: None,
                    clear_env: false,
                    chdir_root: false,
                    set_pdeathsig: false,
                    new_session: false,
                    unshare_ipc_uts: false,
                    drop_caps: false,
                }));
            }
            if !self.sandbox.is_available() {
                return Err(boxlite_shared::errors::BoxliteError::Unsupported(
                    landlock::native_landlock_unavailable_reason(),
                ));
            }
            tracing::info!(
                sandbox = self.sandbox.name(),
                "Applying native Landlock sandbox isolation"
            );
            let ruleset_fd = self.prepare_native_landlock(&mut ctx, &mut cmd, binary)?;
            let candidate_cgroup =
                cgroup::is_cgroup_v2_available().then(|| cgroup::cgroup_path(&self.box_id));
            let cgroup_dir = resolve_spawn_cgroup_dir(
                &self.box_id,
                true,
                true,
                candidate_cgroup,
                require_cgroup,
            )?;
            return Ok(Some(LinuxSpawnPlan {
                cmd,
                resource_limits: self.security.resource_limits.clone(),
                pid_file_path: self.layout.pid_file_path(),
                preserved_fds: self.preserved_fds.clone(),
                detach: self.detach,
                cgroup_dir,
                require_cgroup,
                native_landlock: true,
                landlock_ruleset_fd: Some(ruleset_fd),
                clear_env: true,
                chdir_root: true,
                set_pdeathsig: !self.detach,
                new_session: true,
                unshare_ipc_uts: true,
                drop_caps: true,
            }));
        }

        if !self.sandbox.is_bwrap_only() {
            return Ok(None);
        }

        let (ctx, mut cmd) = self.prepare_base_command(binary, args)?;
        let sandbox_available = self.security.jailer_enabled && self.sandbox.is_available();
        let candidate_cgroup = if self.security.jailer_enabled && sandbox_available {
            tracing::info!(sandbox = self.sandbox.name(), "Applying sandbox isolation");
            self.sandbox.wrap_bwrap_command(&ctx, &mut cmd);
            cgroup::is_cgroup_v2_available().then(|| cgroup::cgroup_path(&self.box_id))
        } else {
            if !self.security.jailer_enabled {
                tracing::info!("Jailer disabled, running shim without sandbox isolation");
            }
            None
        };
        let cgroup_dir = resolve_spawn_cgroup_dir(
            &self.box_id,
            self.security.jailer_enabled,
            sandbox_available,
            candidate_cgroup,
            require_cgroup,
        )?;

        Ok(Some(LinuxSpawnPlan {
            cmd,
            resource_limits: self.security.resource_limits.clone(),
            pid_file_path: self.layout.pid_file_path(),
            preserved_fds: self.preserved_fds.clone(),
            detach: self.detach,
            cgroup_dir,
            require_cgroup,
            native_landlock: false,
            landlock_ruleset_fd: None,
            clear_env: false,
            chdir_root: false,
            set_pdeathsig: false,
            new_session: false,
            unshare_ipc_uts: false,
            drop_caps: false,
        }))
    }
}

#[cfg(not(target_os = "linux"))]
impl Jailer<PlatformSandbox> {
    pub(crate) async fn prepare_async(&self, require_cgroup: bool) -> BoxliteResult<()> {
        if require_cgroup && self.security.jailer_enabled {
            return Err(boxlite_shared::errors::BoxliteError::Unsupported(
                JAILED_RESTORE_UNSUPPORTED.into(),
            ));
        }
        self.prepare()
    }
}

impl<S: Sandbox> Jailer<S> {
    fn prepare_sockets(&self) -> BoxliteResult<()> {
        // Prepare socket paths before command() builds the sandbox policy, so
        // failures stop the spawn instead of dropping AF_UNIX grants.
        std::fs::create_dir_all(self.layout.sockets_dir()).map_err(|e| {
            boxlite_shared::errors::BoxliteError::Storage(format!(
                "failed to create sockets dir: {e}"
            ))
        })?;
        self.layout.sockets().ensure()
    }

    pub(crate) fn resolve_shim_cache_dir(&self) -> Option<PathBuf> {
        self.shim_cache_dir.clone().or_else(|| {
            let boxes = self.layout.root().parent()?;
            if boxes.file_name() == Some(OsStr::new(dirs::BOXES_DIR)) {
                boxes.parent().map(FilesystemLayout::shims_dir_for)
            } else {
                None
            }
        })
    }

    /// Get the security options.
    pub fn security(&self) -> &SecurityOptions {
        &self.security
    }

    /// Get mutable reference to security options.
    pub fn security_mut(&mut self) -> &mut SecurityOptions {
        &mut self.security
    }

    /// Get the volumes.
    pub fn volumes(&self) -> &[VolumeSpec] {
        &self.volumes
    }

    /// Get the typed mounts.
    pub fn mounts(&self) -> &[MountSpec] {
        &self.mounts
    }

    /// Get the box ID.
    pub fn box_id(&self) -> &str {
        &self.box_id
    }

    /// Get the box directory.
    pub fn box_dir(&self) -> &Path {
        self.layout.root()
    }

    /// Get the box filesystem layout.
    pub fn layout(&self) -> &BoxFilesystemLayout {
        &self.layout
    }

    /// Get the resource limits.
    pub fn resource_limits(&self) -> &ResourceLimits {
        &self.security.resource_limits
    }

    /// Translate SecurityOptions → SandboxContext.
    ///
    /// Delegates to [`build_path_access_with_additional`] for granular filesystem rules.
    fn context(&self) -> BoxliteResult<SandboxContext<'_>> {
        let paths = build_path_access_with_additional(
            &self.layout,
            &self.volumes,
            &self.mounts,
            &self.additional_path_access,
        )?;
        let unix_sockets = if self.layout.sockets_dir().exists() {
            let sockets = self.layout.sockets();
            let net_backend = sockets.net_backend_sock();
            let net_backend_peer = sockets.net_backend_peer_sock();
            // Seatbelt may audit an AF_UNIX operation against either the short
            // binding-symlink path or the resolved inode path. Grant both
            // aliases for each exact endpoint; never grant the directory.
            let aliases = |binding: PathBuf| {
                let real = binding
                    .file_name()
                    .map(|name| sockets.real_dir().join(name));
                std::iter::once(binding).chain(real)
            };
            let mut bind = vec![sockets.box_sock(), sockets.vmm_sock()];
            let mut connect = vec![sockets.ready_sock()];
            if self.network_backend_enabled {
                bind.extend([
                    net_backend.clone(),
                    net_backend_peer.clone(),
                    crate::net::gvproxy::control_socket_path(&net_backend),
                ]);
                connect.extend([net_backend, net_backend_peer]);
            }
            UnixSocketAccess {
                bind: bind.into_iter().flat_map(&aliases).collect(),
                connect: connect.into_iter().flat_map(aliases).collect(),
            }
        } else {
            UnixSocketAccess::default()
        };
        tracing::debug!(
            box_id = %self.box_id,
            path_count = paths.len(),
            paths = ?paths,
            "Built sandbox path access list"
        );
        if std::env::var_os("BOXLITE_DEBUG_PRINT_SEATBELT").is_some() {
            eprintln!("BOXLITE_DEBUG paths for {}: {:#?}", self.box_id, paths);
        }

        Ok(SandboxContext {
            paths,
            unix_sockets,
            ..self.setup_context()
        })
    }

    fn setup_context(&self) -> SandboxContext<'_> {
        SandboxContext {
            id: &self.box_id,
            paths: Vec::new(),
            unix_sockets: UnixSocketAccess::default(),
            resource_limits: &self.security.resource_limits,
            network_enabled: self.security.network_enabled,
            sandbox_profile: self.security.sandbox_profile.as_deref(),
            shim_cache_dir: None,
            detached: self.detach,
        }
    }

    /// Pre-allocate the PID file writer for the pre_exec hook. Returns
    /// `None` if the path can't be made into a CString (interior NUL).
    fn pid_file_writer(&self) -> Option<crate::util::PidFileWriter> {
        crate::util::PidFileWriter::at(&self.layout.pid_file_path()).ok()
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::layout::FsLayoutConfig;
    use tempfile::tempdir;

    fn test_layout(box_dir: PathBuf) -> BoxFilesystemLayout {
        BoxFilesystemLayout::new(box_dir, FsLayoutConfig::without_bind_mount(), false)
    }

    #[test]
    fn test_build_path_access_empty_box_dir() {
        let dir = tempdir().unwrap();
        let layout = test_layout(dir.path().to_path_buf());

        let paths = build_path_access(&layout, &[], &[]).unwrap();

        let existing_ca_paths: Vec<_> = system_ca_paths()
            .into_iter()
            .filter(|p| p.exists())
            .collect();

        assert_eq!(
            paths.len(),
            existing_ca_paths.len(),
            "empty box dir should only include existing system CA paths"
        );
        for ca_path in existing_ca_paths {
            let entry = paths
                .iter()
                .find(|p| p.path == ca_path)
                .unwrap_or_else(|| panic!("missing CA path {}", ca_path.display()));
            assert!(
                !entry.writable,
                "CA path must be read-only: {}",
                ca_path.display()
            );
        }
    }

    #[test]
    fn test_build_path_access_socket_policy_entries() {
        // Security regression guard: when the box is prepared, the policy
        // must contain all three socket entries — the real sockets dir
        // (writable), the /tmp binding symlink (writable: the literal path
        // used at bind/connect time), and the per-user parent (read-only
        // traversal). Missing any of them breaks sandboxed boots.
        let dir = tempdir().unwrap();
        let layout = test_layout(dir.path().to_path_buf());
        std::fs::create_dir_all(layout.sockets_dir()).unwrap();
        let sockets = layout.sockets();
        sockets.ensure().unwrap();

        let paths = build_path_access(&layout, &[], &[]).unwrap();

        let find = |p: &std::path::Path| paths.iter().find(|pa| pa.path == p);
        let real = find(&layout.sockets_dir()).expect("real sockets dir entry");
        assert!(real.writable, "real sockets dir must be writable");
        let binding = find(&sockets.binding_dir()).expect("binding symlink entry");
        assert!(binding.writable, "binding symlink must be writable");
        let parent = find(sockets.binding_dir().parent().unwrap()).expect("per-user parent entry");
        assert!(!parent.writable, "per-user parent must be read-only");

        sockets.remove();
    }

    #[test]
    fn test_build_path_access_writable_dirs() {
        let dir = tempdir().unwrap();
        let box_dir = dir.path().to_path_buf();
        let layout = test_layout(box_dir.clone());

        // Create writable dirs the shim would write to
        // Note: mounts_dir is NOT included — host writes before spawn, shim reads via shared_dir
        std::fs::create_dir_all(layout.sockets_dir()).unwrap();
        std::fs::create_dir_all(layout.tmp_dir()).unwrap();
        std::fs::create_dir_all(layout.logs_dir()).unwrap();

        let paths = build_path_access(&layout, &[], &[]).unwrap();

        let writable_dirs: Vec<_> = paths
            .iter()
            .filter(|p| p.writable && p.path.is_dir())
            .collect();
        assert_eq!(
            writable_dirs.len(),
            3,
            "Should have 3 writable dirs (sockets, tmp, logs)"
        );

        // All should be writable
        for pa in &writable_dirs {
            assert!(pa.writable);
        }

        let tmp = paths.iter().find(|p| p.path == layout.tmp_dir());
        assert!(tmp.is_some(), "tmp/ should be included");
        assert!(tmp.unwrap().writable, "tmp/ should be writable");
    }

    #[test]
    fn test_build_path_access_writable_files() {
        let dir = tempdir().unwrap();
        let box_dir = dir.path().to_path_buf();
        let layout = test_layout(box_dir.clone());

        // Pre-create writable files (as the Jailer::command() does)
        // Note: console_output_path() is inside logs/ [RW subpath], not a standalone file grant
        std::fs::File::create(layout.exit_file_path()).unwrap();

        let paths = build_path_access(&layout, &[], &[]).unwrap();

        let writable_files: Vec<_> = paths
            .iter()
            .filter(|p| p.writable && p.path.is_file())
            .collect();
        assert_eq!(
            writable_files.len(),
            1,
            "exit only (console.log covered by logs/ subpath)"
        );
    }

    #[test]
    fn test_build_path_access_ro_dirs() {
        let dir = tempdir().unwrap();
        let box_dir = dir.path().to_path_buf();
        let layout = test_layout(box_dir.clone());

        // A legacy bin directory may exist alongside boot and shared.
        std::fs::create_dir_all(layout.bin_dir()).unwrap();
        std::fs::create_dir_all(layout.boot_dir()).unwrap();
        std::fs::create_dir_all(layout.shared_dir()).unwrap();

        let paths = build_path_access(&layout, &[], &[]).unwrap();

        assert!(paths.iter().all(|p| p.path != layout.bin_dir()));

        let boot = paths.iter().find(|p| p.path == layout.boot_dir());
        assert!(boot.is_some(), "boot/ should be included");
        assert!(!boot.unwrap().writable, "boot/ should be read-only");

        let shared = paths.iter().find(|p| p.path == layout.shared_dir());
        assert!(shared.is_some(), "shared/ should be included");
        assert!(shared.unwrap().writable, "shared/ should be writable");
    }

    #[test]
    fn test_build_path_access_shared_bases_dir() {
        // Simulate the home_dir/boxes/{id} structure
        let dir = tempdir().unwrap();
        let home_dir = dir.path().to_path_buf();
        let boxes_dir = home_dir.join("boxes");
        let box_dir = boxes_dir.join("test-box");
        std::fs::create_dir_all(&box_dir).unwrap();

        // Create home_dir/bases/ (shared backing files)
        let bases_dir = home_dir.join("bases");
        std::fs::create_dir_all(&bases_dir).unwrap();

        let layout = test_layout(box_dir);

        let paths = build_path_access(&layout, &[], &[]).unwrap();

        // bases/ is granted by its canonical path; compare canonical forms so the
        // assertion holds even when $TMPDIR itself contains a symlink.
        let expected = bases_dir
            .canonicalize()
            .unwrap_or_else(|_| bases_dir.clone());
        let bases_paths: Vec<_> = paths
            .iter()
            .filter(|p| p.path.canonicalize().unwrap_or_else(|_| p.path.clone()) == expected)
            .collect();
        assert_eq!(bases_paths.len(), 1, "Should include home_dir/bases/");
        assert!(!bases_paths[0].writable);
    }

    #[test]
    fn test_build_path_access_canonicalizes_bases_dir_through_symlink() {
        // A symlinked BOXLITE_HOME (or bases/) makes the logical home/bases path
        // diverge from the canonical path the block device opens. The grant must
        // be canonical, or bwrap mounts the logical path while libkrun opens the
        // canonical one and fails with "Disk image not found".
        let real_home = tempdir().unwrap();
        let real_home = real_home.path().to_path_buf();
        let link_root = tempdir().unwrap();
        let link_home = link_root.path().join("boxlite-home-link");
        std::os::unix::fs::symlink(&real_home, &link_home).unwrap();

        // box_dir lives under the symlinked home.
        let box_dir = link_home.join("boxes").join("test-box");
        std::fs::create_dir_all(&box_dir).unwrap();

        // bases/ under the real (canonical) home.
        let real_bases = real_home.join("bases");
        std::fs::create_dir_all(&real_bases).unwrap();

        let layout = test_layout(box_dir);
        let paths = build_path_access(&layout, &[], &[]).unwrap();

        let expected = real_bases.canonicalize().unwrap();
        assert!(
            paths.iter().any(|p| p.path == expected && !p.writable),
            "bases/ must be granted by its canonical path ({}), not the logical symlink path",
            expected.display()
        );
    }

    #[test]
    fn test_build_path_access_includes_system_ca_paths_readonly() {
        let dir = tempdir().unwrap();
        let layout = test_layout(dir.path().to_path_buf());
        let existing_ca_paths: Vec<_> = system_ca_paths()
            .into_iter()
            .filter(|p| p.exists())
            .collect();

        if existing_ca_paths.is_empty() {
            return;
        }

        let paths = build_path_access(&layout, &[], &[]).unwrap();

        for ca_path in existing_ca_paths {
            let entry = paths
                .iter()
                .find(|p| p.path == ca_path)
                .unwrap_or_else(|| panic!("missing CA path {}", ca_path.display()));
            assert!(
                !entry.writable,
                "CA path must be read-only: {}",
                ca_path.display()
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires bwrap 0.12+ in PATH and permission to create user namespaces"]
    async fn test_system_ca_paths_readable_in_bwrap() {
        use sandbox::{BwrapSandbox, Sandbox};

        // Arch uses a relative link; RHEL uses an absolute link to the extracted
        // bundle. Also cover regular files and a symlinked source directory.
        let mut failures = Vec::new();
        for layout in ["regular", "arch", "rhel", "nixos", "directory-link"] {
            let dir = tempdir().unwrap();
            let certs = dir.path().join(if layout == "rhel" {
                "etc/pki/tls/certs"
            } else {
                "etc/ssl/certs"
            });
            std::fs::create_dir_all(certs.parent().unwrap()).unwrap();
            if layout == "directory-link" {
                let store = dir.path().join("var/lib/ca-certificates/pem");
                std::fs::create_dir_all(&store).unwrap();
                std::os::unix::fs::symlink(&store, &certs).unwrap();
            } else {
                std::fs::create_dir(&certs).unwrap();
            }
            let bundle = certs.join(if layout == "rhel" {
                "ca-bundle.crt"
            } else {
                "ca-certificates.crt"
            });
            let target = match layout {
                "nixos" => dir.path().join("etc/static/ssl/certs/ca-certificates.crt"),
                "arch" => dir
                    .path()
                    .join("etc/ca-certificates/extracted/tls-ca-bundle.pem"),
                "rhel" => dir
                    .path()
                    .join("etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem"),
                _ => bundle.clone(),
            };
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            let pem = rcgen::generate_simple_self_signed(vec!["ca-mount-test.invalid".into()])
                .unwrap()
                .cert
                .pem();
            std::fs::write(&target, &pem).unwrap();
            if layout == "arch" {
                std::os::unix::fs::symlink(
                    "../../ca-certificates/extracted/tls-ca-bundle.pem",
                    &bundle,
                )
                .unwrap();
            } else if matches!(layout, "rhel" | "nixos") {
                std::os::unix::fs::symlink(&target, &bundle).unwrap();
            }

            let limits = crate::runtime::advanced_options::ResourceLimits::default();
            let ctx = SandboxContext {
                id: "ca-mount-test",
                paths: system_ca_paths()
                    .into_iter()
                    .map(|path| dir.path().join(path.strip_prefix("/").unwrap()))
                    .filter(|path| path.exists())
                    .map(|path| PathAccess {
                        path,
                        writable: false,
                    })
                    .collect(),
                unix_sockets: Default::default(),
                resource_limits: &limits,
                network_enabled: false,
                sandbox_profile: None,
                shim_cache_dir: None,
                detached: true,
            };
            let mut cmd = std::process::Command::new("/usr/bin/cat");
            cmd.arg(&bundle);
            BwrapSandbox::new().apply(&ctx, &mut cmd);
            let mut cmd = tokio::process::Command::from(cmd);
            cmd.kill_on_drop(true);
            let output = tokio::time::timeout(std::time::Duration::from_secs(10), cmd.output())
                .await
                .expect("bwrap certificate read timed out")
                .expect("could not start bwrap");
            if output.status.success() {
                assert_eq!(
                    output.stdout,
                    pem.as_bytes(),
                    "{layout}: incorrect CA bundle"
                );
            } else {
                failures.push(format!(
                    "{layout}: {}",
                    String::from_utf8_lossy(&output.stderr)
                ));
            }
        }
        assert!(
            failures.is_empty(),
            "bwrap failed:\n{}",
            failures.join("\n")
        );
    }

    #[test]
    fn test_build_path_access_includes_qcow2_backing_file() {
        use crate::disk::{BackingFormat, Qcow2Helper};

        let dir = tempdir().unwrap();
        let home_dir = dir.path().to_path_buf();
        let boxes_dir = home_dir.join("boxes");
        let box_dir = boxes_dir.join("test-box");
        std::fs::create_dir_all(&box_dir).unwrap();

        // Simulate image cache backing file outside box_dir.
        let disk_images_dir = home_dir.join("images").join("disk-images");
        std::fs::create_dir_all(&disk_images_dir).unwrap();
        let base_disk = disk_images_dir.join("sha256-test.ext4");
        std::fs::write(&base_disk, vec![0u8; 1024 * 1024]).unwrap();

        let layout = test_layout(box_dir);
        let child_disk = Qcow2Helper::create_cow_child_disk(
            &base_disk,
            BackingFormat::Raw,
            &layout.disk_path(),
            16 * 1024 * 1024,
        )
        .unwrap();

        let paths = build_path_access(&layout, &[], &[]).unwrap();

        let expected_backing = base_disk.canonicalize().unwrap_or(base_disk);
        let backing_paths: Vec<_> = paths
            .iter()
            .filter(|p| {
                p.path.canonicalize().unwrap_or_else(|_| p.path.clone()) == expected_backing
            })
            .collect();
        assert_eq!(
            backing_paths.len(),
            1,
            "Expected qcow2 backing file to be included in sandbox paths"
        );
        assert!(!backing_paths[0].writable, "Backing file must be read-only");

        // Keep child disk alive until after assertions.
        let _ = child_disk.path();
    }

    #[test]
    fn test_build_path_access_errors_on_truncated_qcow2() {
        let dir = tempdir().unwrap();
        let box_dir = dir.path().join("boxes").join("test-box");
        std::fs::create_dir_all(&box_dir).unwrap();

        let layout = test_layout(box_dir);
        std::fs::create_dir_all(layout.disks_dir()).unwrap();
        std::fs::write(layout.disk_path(), b"QFI\xfb").unwrap();

        let result = build_path_access(&layout, &[], &[]);
        assert!(
            result.is_err(),
            "build_path_access must propagate error on truncated qcow2 header"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_build_path_access_errors_on_unreadable_qcow2() {
        use crate::disk::{BackingFormat, Qcow2Helper};
        use std::os::unix::fs::PermissionsExt;

        if unsafe { libc::geteuid() } == 0 {
            return;
        }

        let dir = tempdir().unwrap();
        let home_dir = dir.path().to_path_buf();
        let box_dir = home_dir.join("boxes").join("test-box");
        std::fs::create_dir_all(&box_dir).unwrap();

        let disk_images_dir = home_dir.join("images").join("disk-images");
        std::fs::create_dir_all(&disk_images_dir).unwrap();
        let base_disk = disk_images_dir.join("sha256-test.ext4");
        std::fs::write(&base_disk, vec![0u8; 1024 * 1024]).unwrap();

        let layout = test_layout(box_dir);
        let child_disk = Qcow2Helper::create_cow_child_disk(
            &base_disk,
            BackingFormat::Raw,
            &layout.disk_path(),
            16 * 1024 * 1024,
        )
        .unwrap();

        std::fs::set_permissions(layout.disk_path(), std::fs::Permissions::from_mode(0o000))
            .unwrap();
        let result = build_path_access(&layout, &[], &[]);
        std::fs::set_permissions(layout.disk_path(), std::fs::Permissions::from_mode(0o644))
            .unwrap();

        assert!(
            result.is_err(),
            "build_path_access must propagate error instead of launching sandbox without backing file"
        );

        let _ = child_disk.path();
    }

    #[test]
    fn test_build_path_access_volumes() {
        let dir = tempdir().unwrap();
        let box_dir = dir.path().to_path_buf();
        let layout = test_layout(box_dir);

        // Create volume host paths
        let vol_ro = dir.path().join("input");
        let vol_rw = dir.path().join("output");
        std::fs::create_dir_all(&vol_ro).unwrap();
        std::fs::create_dir_all(&vol_rw).unwrap();

        let volumes = vec![
            VolumeSpec {
                managed_volume: None,
                host_path: vol_ro.to_string_lossy().to_string(),
                guest_path: "/mnt/input".to_string(),
                read_only: true,
                ..Default::default()
            },
            VolumeSpec {
                managed_volume: None,
                host_path: vol_rw.to_string_lossy().to_string(),
                guest_path: "/mnt/output".to_string(),
                read_only: false,
                ..Default::default()
            },
        ];

        let paths = build_path_access(&layout, &volumes, &[]).unwrap();

        let vol_paths: Vec<_> = paths
            .iter()
            .filter(|p| p.path == vol_ro || p.path == vol_rw)
            .collect();
        assert_eq!(vol_paths.len(), 2, "Both volumes should be listed");

        let ro_vol = vol_paths.iter().find(|p| p.path == vol_ro).unwrap();
        assert!(!ro_vol.writable, "RO volume should be read-only");

        let rw_vol = vol_paths.iter().find(|p| p.path == vol_rw).unwrap();
        assert!(rw_vol.writable, "RW volume should be writable");
    }

    #[test]
    fn test_build_path_access_cloud_compat_marker_matches_read_only() {
        let dir = tempdir().unwrap();
        let layout = test_layout(dir.path().to_path_buf());
        let cloud_root = dir.path().join("cloud-root");
        std::fs::create_dir_all(&cloud_root).unwrap();

        let volumes = vec![
            VolumeSpec::cloud_bind_mount(
                cloud_root.to_string_lossy().to_string(),
                "/rw",
                "team",
                false,
            ),
            VolumeSpec::cloud_bind_mount(
                cloud_root.to_string_lossy().to_string(),
                "/ro",
                "team",
                true,
            ),
        ];
        let paths = build_path_access(&layout, &volumes, &[]).unwrap();

        let rw = paths
            .iter()
            .find(|access| access.path == cloud_root && access.writable)
            .expect("grant the RW cloud root");
        assert!(rw.writable);
        let ro = paths
            .iter()
            .find(|access| access.path == cloud_root && !access.writable)
            .expect("grant the RO cloud root read-only");
        assert!(!ro.writable);
    }

    #[test]
    fn test_build_path_access_does_not_make_runtime_paths_writable() {
        let dir = tempdir().unwrap();
        let home = dir.path().join("home");
        let box_dir = home.join("boxes/box-1");
        std::fs::create_dir_all(&box_dir).unwrap();
        let bases_dir = home.join("bases");
        std::fs::create_dir_all(&bases_dir).unwrap();
        let layout = test_layout(box_dir);

        // A user volume names the runtime-owned bases directory and asks for
        // a writable mount.
        let volumes = vec![VolumeSpec::bind_mount(
            bases_dir.to_string_lossy().to_string(),
            "/data",
        )];
        let paths = build_path_access(&layout, &volumes, &[]).unwrap();

        // The runtime read-only grant survives; no writable twin leaks for it.
        // The pushed grant is the canonicalized bases path, so compare through
        // canonicalize() the same way build_path_access does.
        let bases_canonical = bases_dir.canonicalize().unwrap();
        assert!(
            paths
                .iter()
                .any(|p| p.path == bases_canonical && !p.writable),
            "the bases grant must stay read-only"
        );
        assert!(
            !paths
                .iter()
                .any(|p| p.path == bases_canonical && p.writable),
            "a volume naming the runtime bases directory must not gain \
             writable sandbox access"
        );
    }

    #[test]
    fn test_context_additional_path_access_does_not_make_runtime_paths_writable() {
        let dir = tempdir().unwrap();
        let home = dir.path().join("home");
        let box_dir = home.join("boxes/box-additional-ro");
        std::fs::create_dir_all(&box_dir).unwrap();
        let bases_dir = home.join("bases");
        let bases_sub = bases_dir.join("sub");
        std::fs::create_dir_all(&bases_sub).unwrap();
        let user_dir = dir.path().join("user-data");
        std::fs::create_dir_all(&user_dir).unwrap();

        let bases_link = dir.path().join("bases-link");
        let home_link = dir.path().join("home-link");
        let bases_sub_link = dir.path().join("bases-sub-link");
        std::os::unix::fs::symlink(&bases_dir, &bases_link).unwrap();
        std::os::unix::fs::symlink(&home, &home_link).unwrap();
        std::os::unix::fs::symlink(&bases_sub, &bases_sub_link).unwrap();

        let layout = test_layout(box_dir);
        std::fs::create_dir_all(layout.tmp_dir()).unwrap();
        std::fs::create_dir_all(layout.logs_dir()).unwrap();
        let home_canonical = home.canonicalize().unwrap();
        let bases_canonical = bases_dir.canonicalize().unwrap();
        let bases_sub_canonical = bases_sub.canonicalize().unwrap();
        let user_canonical = user_dir.canonicalize().unwrap();

        let forbidden = [
            bases_canonical.clone(),
            bases_link.clone(),
            home_canonical.clone(),
            home_link.clone(),
            bases_sub_canonical.clone(),
            bases_sub_link.clone(),
        ];
        let mut additional: Vec<PathAccess> = forbidden
            .iter()
            .map(|p| PathAccess {
                path: p.clone(),
                writable: true,
            })
            .collect();
        additional.push(PathAccess {
            path: user_canonical.clone(),
            writable: true,
        });

        let jailer = JailerBuilder::new()
            .with_box_id("box-additional-ro")
            .with_layout(layout.clone())
            .with_additional_path_access(additional)
            .build_with(NoopSandbox::new())
            .unwrap();

        let ctx = jailer.context().unwrap();
        assert!(
            ctx.paths
                .iter()
                .any(|p| p.path == bases_canonical && !p.writable),
            "the bases grant must stay read-only"
        );
        assert!(
            !ctx.paths
                .iter()
                .any(|p| p.writable && forbidden.iter().any(|bad| bad == &p.path)),
            "additional_path_access must strip exact, ancestor, and descendant writable overlaps with runtime_ro: {:?}",
            ctx.paths
        );
        assert!(
            ctx.paths
                .iter()
                .any(|p| p.path == layout.tmp_dir() && p.writable),
            "tmp dir must remain writable"
        );
        assert!(
            ctx.paths
                .iter()
                .any(|p| p.path == layout.logs_dir() && p.writable),
            "logs dir must remain writable"
        );
        assert!(
            ctx.paths
                .iter()
                .any(|p| p.path == user_canonical && p.writable),
            "disjoint user directory must remain writable"
        );
    }

    #[test]
    fn test_build_path_access_nonexistent_volume_skipped() {
        let dir = tempdir().unwrap();
        let layout = test_layout(dir.path().to_path_buf());

        let volumes = vec![VolumeSpec {
            managed_volume: None,
            host_path: "/does/not/exist".to_string(),
            guest_path: "/mnt/data".to_string(),
            read_only: true,
            ..Default::default()
        }];

        let paths = build_path_access(&layout, &volumes, &[]).unwrap();

        assert!(
            paths.iter().all(|p| p.path != Path::new("/does/not/exist")),
            "Nonexistent volume should be skipped"
        );
    }

    #[test]
    fn test_build_path_access_single_file_grants_no_host_dir() {
        let dir = tempdir().unwrap();
        let layout = test_layout(dir.path().to_path_buf());

        let parent = dir.path().join("cfg");
        std::fs::create_dir_all(&parent).unwrap();
        let file = parent.join("app.conf");
        std::fs::write(&file, "k=v\n").unwrap();

        let volumes = vec![VolumeSpec {
            managed_volume: None,
            host_path: file.to_string_lossy().to_string(),
            guest_path: "/etc/app.conf".to_string(),
            read_only: true,
            ..Default::default()
        }];

        let paths = build_path_access(&layout, &volumes, &[]).unwrap();

        // Granting the source parent would expose host siblings.
        assert!(
            paths.iter().all(|p| p.path != file && p.path != parent),
            "single-file volume must not grant its host file or parent dir"
        );
    }

    /// Bind mounts get the grants bind volumes get: a directory is readable,
    /// and writable unless the mount is read-only. A single file, a missing
    /// source and a volume mount grant nothing — the last even when its source
    /// happens to name a real directory, since that source is a volume
    /// reference, not a path.
    #[test]
    fn test_build_path_access_bind_mounts() {
        use crate::runtime::options::MountSpec;

        let dir = tempdir().unwrap();
        let layout = test_layout(dir.path().to_path_buf());

        let mount_ro = dir.path().join("input");
        let mount_rw = dir.path().join("output");
        std::fs::create_dir_all(&mount_ro).unwrap();
        std::fs::create_dir_all(&mount_rw).unwrap();
        let parent = dir.path().join("cfg");
        std::fs::create_dir_all(&parent).unwrap();
        let file = parent.join("app.conf");
        std::fs::write(&file, "k=v\n").unwrap();

        let mounts = vec![
            MountSpec {
                read_only: true,
                ..MountSpec::bind_mount(mount_ro.to_string_lossy(), "/mnt/input")
            },
            MountSpec::bind_mount(mount_rw.to_string_lossy(), "/mnt/output"),
            MountSpec::bind_mount(file.to_string_lossy(), "/etc/app.conf"),
            MountSpec::bind_mount("/does/not/exist", "/mnt/missing"),
            MountSpec::volume_mount(parent.to_string_lossy(), "/workspace"),
        ];

        let paths = build_path_access(&layout, &[], &mounts).unwrap();

        let grant = |path: &Path| {
            paths
                .iter()
                .find(|access| access.path == path)
                .map(|access| access.writable)
        };
        assert_eq!(grant(&mount_ro), Some(false), "read-only bind: RO grant");
        assert_eq!(grant(&mount_rw), Some(true), "writable bind: RW grant");
        assert_eq!(grant(&file), None, "a single file is staged, not granted");
        assert_eq!(
            grant(&parent),
            None,
            "neither a staged file's parent nor a volume mount's source is granted"
        );
        assert_eq!(grant(Path::new("/does/not/exist")), None);
    }

    /// Volumes and bind mounts are shared(TODO) into the same VM, so one call
    /// has to grant the directories of both lists.
    #[test]
    fn test_build_path_access_grants_volumes_and_mounts_together() {
        use crate::runtime::options::MountSpec;

        let dir = tempdir().unwrap();
        let layout = test_layout(dir.path().to_path_buf());
        let volume_dir = dir.path().join("volume");
        let mount_dir = dir.path().join("mount");
        std::fs::create_dir_all(&volume_dir).unwrap();
        std::fs::create_dir_all(&mount_dir).unwrap();

        let paths = build_path_access(
            &layout,
            &[VolumeSpec::bind_mount(volume_dir.to_string_lossy(), "/vol")],
            &[MountSpec::bind_mount(mount_dir.to_string_lossy(), "/mnt")],
        )
        .unwrap();

        for shared in [&volume_dir, &mount_dir] {
            assert!(
                paths
                    .iter()
                    .any(|access| &access.path == shared && access.writable),
                "{} must be granted read-write",
                shared.display()
            );
        }
    }

    /// The sandbox context is built from the mounts the builder was given, so a
    /// box's bind mount is reachable under the jailer, not only in a unit call.
    #[test]
    fn test_context_grants_the_builders_bind_mounts() {
        use crate::runtime::options::MountSpec;

        let dir = tempdir().unwrap();
        let layout = test_layout(dir.path().to_path_buf());
        let mount_dir = dir.path().join("my-mount");
        std::fs::create_dir_all(&mount_dir).unwrap();

        let jail = JailerBuilder::new()
            .with_box_id("mount-grant")
            .with_layout(layout)
            .with_mounts(vec![MountSpec {
                read_only: true,
                ..MountSpec::bind_mount(mount_dir.to_string_lossy(), "/mnt/data")
            }])
            .build()
            .unwrap();

        let ctx = jail.context().unwrap();
        let grant = ctx
            .paths
            .iter()
            .find(|access| access.path == mount_dir)
            .expect("the bind mount's directory must be in the sandbox context");
        assert!(
            !grant.writable,
            "a read-only bind mount is granted read-only"
        );
    }

    #[test]
    fn test_build_path_access_no_whole_box_dir() {
        let dir = tempdir().unwrap();
        let box_dir = dir.path().to_path_buf();
        let layout = test_layout(box_dir.clone());

        // Create all subdirectories
        std::fs::create_dir_all(layout.sockets_dir()).unwrap();
        std::fs::create_dir_all(layout.mounts_dir()).unwrap();
        std::fs::create_dir_all(layout.logs_dir()).unwrap();
        std::fs::create_dir_all(layout.boot_dir()).unwrap();

        let paths = build_path_access(&layout, &[], &[]).unwrap();

        // The box_dir itself should NOT appear as a path — only its children
        assert!(
            paths.iter().all(|p| p.path != box_dir),
            "box_dir should not be listed wholesale — only granular paths"
        );
    }

    /// mounts_dir must NOT appear in path access even when it exists on disk.
    /// The shim never writes to mounts/ — host writes before spawn, shim reads via shared_dir.
    #[test]
    fn test_build_path_access_mounts_dir_excluded() {
        let dir = tempdir().unwrap();
        let layout = test_layout(dir.path().to_path_buf());
        let mounts_base = layout.shared_layout().base().to_path_buf();

        // Create mounts_dir AND other dirs that SHOULD appear
        std::fs::create_dir_all(&mounts_base).unwrap();
        std::fs::create_dir_all(layout.sockets_dir()).unwrap();
        std::fs::create_dir_all(layout.logs_dir()).unwrap();

        let paths = build_path_access(&layout, &[], &[]).unwrap();

        // mounts_dir must be absent
        assert!(
            paths.iter().all(|p| p.path != mounts_base),
            "mounts_dir must NOT appear in path access"
        );

        // sockets_dir should be present (sanity check)
        assert!(
            paths.iter().any(|p| p.path == layout.sockets_dir()),
            "sockets_dir should be present"
        );
    }

    /// shared_dir must be writable because it is exposed as an RW virtio-fs share root.
    #[test]
    fn test_build_path_access_shared_dir_is_writable() {
        let dir = tempdir().unwrap();
        let layout = test_layout(dir.path().to_path_buf());

        std::fs::create_dir_all(layout.shared_dir()).unwrap();

        let paths = build_path_access(&layout, &[], &[]).unwrap();

        let shared = paths.iter().find(|p| p.path == layout.shared_dir());
        assert!(shared.is_some(), "shared_dir should be in path access");
        assert!(shared.unwrap().writable, "shared_dir must be writable");
    }

    /// After pre-creating files (as Jailer::command() does), all appear in path access as writable.
    /// console.log lives inside logs/ [RW subpath] — no separate PathAccess entry needed.
    #[test]
    fn test_build_path_access_captures_all_precreated_files() {
        let dir = tempdir().unwrap();
        let layout = test_layout(dir.path().to_path_buf());

        // Simulate pre-create (same as Jailer::command())
        std::fs::create_dir_all(layout.logs_dir()).unwrap();
        std::fs::File::create(layout.exit_file_path()).unwrap();
        std::fs::File::create(layout.console_output_path()).unwrap();

        let paths = build_path_access(&layout, &[], &[]).unwrap();

        // logs_dir covers both shim logs and console.log
        let logs = paths.iter().find(|p| p.path == layout.logs_dir());
        assert!(logs.is_some(), "logs_dir should be in path access");
        assert!(logs.unwrap().writable, "logs_dir should be writable");

        let exit = paths.iter().find(|p| p.path == layout.exit_file_path());
        assert!(exit.is_some(), "exit_file should be in path access");
        assert!(exit.unwrap().writable, "exit_file should be writable");

        // console.log should NOT have its own PathAccess — covered by logs/ subpath
        let console = paths
            .iter()
            .find(|p| p.path == layout.console_output_path());
        assert!(
            console.is_none(),
            "console.log should not be a standalone path access (covered by logs/)"
        );
    }

    /// End-to-end: builder -> prepare -> command with real tempdir.
    /// Verifies all the pieces (builder, layout, path access, pre-create) work together.
    #[test]
    fn test_jailer_full_flow_with_real_tempdir() {
        use crate::jailer::builder::JailerBuilder;
        use crate::runtime::advanced_options::SecurityOptions;

        let dir = tempdir().unwrap();
        let box_dir = dir.path().to_path_buf();
        let layout = test_layout(box_dir.clone());

        // Create a volume dir
        let vol_dir = dir.path().join("my-volume");
        std::fs::create_dir_all(&vol_dir).unwrap();

        let security = SecurityOptions {
            jailer_enabled: true,
            ..SecurityOptions::default()
        };

        let jail = JailerBuilder::new()
            .with_box_id("e2e-test")
            .with_layout(layout.clone())
            .with_security(security)
            .with_network_backend_enabled(true)
            .with_volumes(vec![VolumeSpec {
                managed_volume: None,
                host_path: vol_dir.to_string_lossy().to_string(),
                guest_path: "/mnt/data".to_string(),
                read_only: false,
                ..Default::default()
            }])
            .build()
            .unwrap();

        // prepare() should succeed
        jail.prepare().unwrap();

        // AF_UNIX permissions are exact endpoints, not socket directories.
        // Each endpoint has a short binding path and a resolved inode path.
        let ctx = jail.context().unwrap();
        let socket_names = |paths: &[PathBuf]| {
            let mut names = paths
                .iter()
                .map(|path| {
                    path.file_name()
                        .expect("socket endpoint must have a filename")
                        .to_string_lossy()
                        .into_owned()
                })
                .collect::<Vec<_>>();
            names.sort();
            names
        };
        assert_eq!(
            socket_names(&ctx.unix_sockets.bind),
            [
                "box.sock",
                "box.sock",
                "gvproxy-ctl.sock",
                "gvproxy-ctl.sock",
                "net.sock",
                "net.sock",
                "net.sock-krun.sock",
                "net.sock-krun.sock",
                "vmm.sock",
                "vmm.sock",
            ]
        );
        assert_eq!(
            socket_names(&ctx.unix_sockets.connect),
            [
                "net.sock",
                "net.sock",
                "net.sock-krun.sock",
                "net.sock-krun.sock",
                "ready.sock",
                "ready.sock",
            ]
        );

        // command() should not panic and should pre-create files
        let _cmd = jail.command(
            std::path::Path::new("/usr/bin/boxlite-shim"),
            &["--engine".to_string(), "Libkrun".to_string()],
        );

        // Verify pre-create side effects
        assert!(
            layout.logs_dir().exists(),
            "logs_dir should be created by command()"
        );
        assert!(
            layout.sockets_dir().exists(),
            "sockets_dir should be created by prepare() before policy generation"
        );
        let binding_meta = std::fs::symlink_metadata(layout.sockets().binding_dir())
            .expect("socket binding path should exist after prepare()");
        assert!(
            binding_meta.file_type().is_symlink(),
            "socket binding path should be a symlink after prepare()"
        );
        assert_eq!(
            std::fs::read_link(layout.sockets().binding_dir())
                .expect("socket binding symlink should be readable"),
            layout.sockets_dir(),
            "socket binding symlink should target sockets_dir()"
        );
        assert!(
            layout.exit_file_path().exists(),
            "exit file should be created by command()"
        );
        assert!(
            layout.console_output_path().exists(),
            "console.log should be created by command()"
        );
    }

    #[test]
    fn no_network_backend_grants_only_control_plane_sockets() {
        use crate::jailer::builder::JailerBuilder;

        let dir = tempdir().unwrap();
        let layout = test_layout(dir.path().to_path_buf());
        let jail = JailerBuilder::new()
            .with_box_id("offline-box")
            .with_layout(layout)
            .build()
            .unwrap();

        jail.prepare().unwrap();
        let ctx = jail.context().unwrap();
        let socket_names = |paths: &[PathBuf]| {
            paths
                .iter()
                .map(|path| {
                    path.file_name()
                        .expect("socket endpoint must have a filename")
                        .to_string_lossy()
                        .into_owned()
                })
                .collect::<Vec<_>>()
        };

        assert_eq!(
            socket_names(&ctx.unix_sockets.bind),
            ["box.sock", "box.sock", "vmm.sock", "vmm.sock"]
        );
        assert_eq!(
            socket_names(&ctx.unix_sockets.connect),
            ["ready.sock", "ready.sock"]
        );
    }

    #[test]
    fn prepare_passes_only_setup_metadata_and_command_builds_policy_after_precreation() {
        struct InspectSandbox {
            exit_path: PathBuf,
            setup_calls: std::sync::atomic::AtomicUsize,
            apply_calls: std::sync::atomic::AtomicUsize,
        }
        use std::sync::atomic::Ordering;

        impl Sandbox for InspectSandbox {
            fn is_available(&self) -> bool {
                true
            }

            fn name(&self) -> &'static str {
                "inspect"
            }

            fn setup(&self, ctx: &SandboxContext) -> BoxliteResult<()> {
                assert_eq!(ctx.id, "metadata-only");
                assert_eq!(ctx.resource_limits.max_open_files, Some(1024));
                assert!(ctx.paths.is_empty());
                assert!(ctx.unix_sockets.bind.is_empty());
                assert!(!self.exit_path.exists());
                self.setup_calls.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }

            fn apply(&self, ctx: &SandboxContext, _: &mut Command) {
                assert!(self.exit_path.is_file());
                assert!(
                    ctx.writable_paths()
                        .any(|entry| entry.path == self.exit_path)
                );
                assert!(
                    ctx.unix_sockets
                        .bind
                        .iter()
                        .any(|path| path.ends_with("box.sock"))
                );
                self.apply_calls.fetch_add(1, Ordering::Relaxed);
            }
        }

        let dir = tempdir().unwrap();
        let layout = test_layout(dir.path().to_path_buf());
        let sandbox = InspectSandbox {
            exit_path: layout.exit_file_path(),
            setup_calls: 0.into(),
            apply_calls: 0.into(),
        };
        let mut security = SecurityOptions::enabled();
        security.resource_limits.max_open_files = Some(1024);
        let jail = JailerBuilder::new()
            .with_box_id("metadata-only")
            .with_layout(layout)
            .with_security(security)
            .build_with(sandbox)
            .unwrap();
        jail.prepare().unwrap();
        let _command = jail.command(Path::new("boxlite-shim"), &[]);
        assert_eq!(jail.sandbox.setup_calls.load(Ordering::Relaxed), 1);
        assert_eq!(jail.sandbox.apply_calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn test_prepare_reports_socket_setup_failures() {
        use crate::jailer::builder::JailerBuilder;
        use crate::runtime::advanced_options::SecurityOptions;

        let dir = tempdir().unwrap();
        let layout = test_layout(dir.path().to_path_buf());
        std::fs::write(layout.sockets_dir(), b"not a directory").unwrap();

        let jail = JailerBuilder::new()
            .with_box_id("bad-sockets")
            .with_layout(layout)
            .with_security(SecurityOptions {
                jailer_enabled: true,
                ..SecurityOptions::default()
            })
            .build()
            .unwrap();

        let error = jail.prepare().unwrap_err().to_string();
        assert!(
            error.contains("failed to create sockets dir") || error.contains("Not a directory"),
            "socket setup failure should be reported before command construction: {error}"
        );
    }

    #[test]
    fn test_try_command_returns_err_for_missing_backing_file() {
        use crate::disk::Qcow2Helper;
        use crate::jailer::builder::JailerBuilder;
        use crate::runtime::advanced_options::SecurityOptions;

        let dir = tempdir().unwrap();
        let layout = test_layout(dir.path().to_path_buf());
        std::fs::create_dir_all(layout.disks_dir()).unwrap();

        let missing_backing = dir.path().join("missing-backing.qcow2");
        Qcow2Helper::create_disk(&missing_backing, true).unwrap();
        let disk = Qcow2Helper::create_cow_child_disk(
            &missing_backing,
            crate::disk::BackingFormat::Qcow2,
            &layout.disk_path(),
            1024 * 1024,
        )
        .unwrap();
        disk.leak();
        std::fs::remove_file(&missing_backing).unwrap();

        let jail = JailerBuilder::new()
            .with_box_id("missing-backing-box")
            .with_layout(layout)
            .with_security(SecurityOptions::enabled())
            .build()
            .unwrap();

        let err = jail
            .try_command(Path::new("/usr/bin/boxlite-shim"), &[])
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("Missing backing file") || msg.contains("missing-backing.qcow2"),
            "try_command() should fail closed on missing backing file: {msg}"
        );
    }

    #[test]
    fn test_command_returns_fail_closed_command_for_missing_backing_file() {
        use crate::disk::Qcow2Helper;
        use crate::jailer::builder::JailerBuilder;
        use crate::runtime::advanced_options::SecurityOptions;

        let dir = tempdir().unwrap();
        let layout = test_layout(dir.path().to_path_buf());
        std::fs::create_dir_all(layout.disks_dir()).unwrap();

        let missing_backing = dir.path().join("missing-backing.qcow2");
        Qcow2Helper::create_disk(&missing_backing, true).unwrap();
        let disk = Qcow2Helper::create_cow_child_disk(
            &missing_backing,
            crate::disk::BackingFormat::Qcow2,
            &layout.disk_path(),
            1024 * 1024,
        )
        .unwrap();
        disk.leak();
        std::fs::remove_file(&missing_backing).unwrap();

        let jail = JailerBuilder::new()
            .with_box_id("missing-backing-command-box")
            .with_layout(layout)
            .with_security(SecurityOptions::enabled())
            .build()
            .unwrap();

        let marker = dir.path().join("should-not-run");
        let args = vec!["-c".to_string(), format!("touch {}", marker.display())];
        let mut cmd = jail.command(Path::new("/bin/sh"), &args);

        let err = cmd
            .spawn()
            .expect_err("fail-closed command must fail on spawn()");
        assert_eq!(
            err.raw_os_error(),
            Some(libc::EIO),
            "fail-closed command must fail with EIO, got: {err:?}"
        );
        assert!(
            !marker.exists(),
            "fail-closed command must not execute the target binary"
        );
    }

    #[test]
    fn x86_64_seccomp_vmm_profiles_allow_checkpoint_and_socket_syscalls() {
        let profiles = [
            (
                "x86_64-unknown-linux-gnu.json",
                include_str!("../../resources/seccomp/x86_64-unknown-linux-gnu.json"),
            ),
            (
                "x86_64-unknown-linux-musl.json",
                include_str!("../../resources/seccomp/x86_64-unknown-linux-musl.json"),
            ),
        ];
        let required = [
            "fchmodat",
            "renameat2",
            "rmdir",
            "ftruncate",
            "lseek",
            "pread64",
            "pwrite64",
            "fsync",
            "bind",
            "listen",
            "accept4",
            "mmap",
            "madvise",
            "unlinkat",
        ];

        for (name, raw) in profiles {
            let doc: serde_json::Value =
                serde_json::from_str(raw).unwrap_or_else(|e| panic!("{name}: invalid json: {e}"));
            let filter = doc["vmm"]["filter"]
                .as_array()
                .unwrap_or_else(|| panic!("{name}: missing vmm.filter array"));

            for syscall in required {
                assert!(
                    filter.iter().any(|entry| entry["syscall"] == syscall),
                    "{name}: vmm.filter missing required syscall {syscall}"
                );
            }

            assert!(
                !filter.iter().any(|entry| entry["syscall"] == "faccessat"),
                "{name}: vmm.filter must not allow unconstrained faccessat"
            );

            let faccessat2_rules: Vec<_> = filter
                .iter()
                .filter(|entry| entry["syscall"] == "faccessat2")
                .collect();
            assert!(
                !faccessat2_rules.is_empty(),
                "{name}: vmm.filter missing AT_EACCESS-bounded faccessat2 rule"
            );
            for rule in faccessat2_rules {
                let args = rule["args"]
                    .as_array()
                    .unwrap_or_else(|| panic!("{name}: faccessat2 rule must retain args bounds"));
                for condition in [
                    serde_json::json!({"index": 3, "type": "dword", "op": "eq", "val": 512}),
                    serde_json::json!({"index": 2, "type": "dword", "op": "le", "val": 7}),
                ] {
                    assert!(
                        args.contains(&condition),
                        "{name}: faccessat2 rule missing bound {condition}: {rule}"
                    );
                }
            }
        }
    }

    #[test]
    fn test_try_reap_box_absent_returns_ok_false() {
        let box_id =
            crate::runtime::id::BoxID::parse("nonexistentbox000000000000").expect("valid box id");
        assert!(
            !try_reap_box(&box_id).expect("absent box must return Ok(false)"),
            "try_reap_box must return Ok(false) when no box cgroup exists"
        );
    }

    #[test]
    fn test_resolve_spawn_cgroup_dir_enforces_require_cgroup() {
        let path = PathBuf::from("/sys/fs/cgroup/boxlite/test-box");

        assert_eq!(
            resolve_spawn_cgroup_dir("test-box", false, false, None, true).unwrap(),
            None
        );
        assert_eq!(
            resolve_spawn_cgroup_dir("test-box", true, false, None, false).unwrap(),
            None
        );
        assert!(matches!(
            resolve_spawn_cgroup_dir("test-box", true, false, None, true),
            Err(boxlite_shared::errors::BoxliteError::Unsupported(_))
        ));
        assert_eq!(
            resolve_spawn_cgroup_dir("test-box", true, true, None, false).unwrap(),
            None
        );
        assert!(matches!(
            resolve_spawn_cgroup_dir("test-box", true, true, None, true),
            Err(boxlite_shared::errors::BoxliteError::Engine(_))
        ));
        assert_eq!(
            resolve_spawn_cgroup_dir("test-box", true, true, Some(path.clone()), true).unwrap(),
            Some(path)
        );
    }

    #[tokio::test]
    async fn test_reap_box_and_verify_empty_dispatch_behavior() {
        let box_id =
            crate::runtime::id::BoxID::parse("nonexistentbox000000000000").expect("valid box id");

        let mut reaped = false;
        let err = reap_box_and_verify_empty_dispatch(
            true,
            &box_id,
            || async {
                Err(boxlite_shared::errors::BoxliteError::InvalidState(
                    "cgroup still busy".into(),
                ))
            },
            || reaped = true,
        )
        .await
        .expect_err("available cgroup v2 must keep InvalidState fail-closed");
        assert!(matches!(
            err,
            boxlite_shared::errors::BoxliteError::InvalidState(_)
        ));
        assert!(!reaped);

        let mut reaped = false;
        let err = reap_box_and_verify_empty_dispatch(
            true,
            &box_id,
            || async {
                Err(boxlite_shared::errors::BoxliteError::Engine(
                    "cgroup unreadable".into(),
                ))
            },
            || reaped = true,
        )
        .await
        .expect_err("available cgroup v2 must keep Engine fail-closed");
        assert!(matches!(
            err,
            boxlite_shared::errors::BoxliteError::Engine(_)
        ));
        assert!(!reaped);

        let mut verify_called = false;
        let mut reaped = false;
        reap_box_and_verify_empty_dispatch(
            false,
            &box_id,
            || {
                verify_called = true;
                async {
                    Err(boxlite_shared::errors::BoxliteError::Unsupported(
                        JAILED_RESTORE_UNSUPPORTED.into(),
                    ))
                }
            },
            || reaped = true,
        )
        .await
        .expect("unavailable cgroup v2 must fall back to best-effort reap");
        assert!(!verify_called);
        assert!(reaped);
    }

    #[test]
    fn test_reap_box_and_verify_empty_sync_dispatch_behavior() {
        let box_id =
            crate::runtime::id::BoxID::parse("nonexistentbox000000000000").expect("valid box id");

        let mut reaped = false;
        let err = reap_box_and_verify_empty_sync_dispatch(
            true,
            &box_id,
            || {
                Err(boxlite_shared::errors::BoxliteError::InvalidState(
                    "cgroup still busy".into(),
                ))
            },
            || reaped = true,
        )
        .expect_err("available cgroup v2 must keep InvalidState fail-closed");
        assert!(matches!(
            err,
            boxlite_shared::errors::BoxliteError::InvalidState(_)
        ));
        assert!(!reaped);

        let mut reaped = false;
        let err = reap_box_and_verify_empty_sync_dispatch(
            true,
            &box_id,
            || {
                Err(boxlite_shared::errors::BoxliteError::Engine(
                    "cgroup unreadable".into(),
                ))
            },
            || reaped = true,
        )
        .expect_err("available cgroup v2 must keep Engine fail-closed");
        assert!(matches!(
            err,
            boxlite_shared::errors::BoxliteError::Engine(_)
        ));
        assert!(!reaped);

        let mut verify_called = false;
        let mut reaped = false;
        reap_box_and_verify_empty_sync_dispatch(
            false,
            &box_id,
            || {
                verify_called = true;
                Err(boxlite_shared::errors::BoxliteError::Unsupported(
                    JAILED_RESTORE_UNSUPPORTED.into(),
                ))
            },
            || reaped = true,
        )
        .expect("unavailable cgroup v2 must fall back to best-effort reap");
        assert!(!verify_called);
        assert!(reaped);
    }

    #[test]
    fn app_snapshot_restore_isolates_jailer_ro_paths_from_other_templates() {
        use crate::litebox::archive::{MEMORY_FILENAME, STATE_FILENAME};
        use crate::litebox::init::tasks::snapshot_template::{
            TEMPLATE_ROOTS_DIR, publish_app_template, validate_app_template_dir,
        };
        use crate::vmm::checkpoint::checkpoint_capture_dir;

        fn write_qcow2(path: &Path, backing_path: &str) {
            let mut buf = vec![0u8; 1024];
            buf[0..4].copy_from_slice(&0x514649fbu32.to_be_bytes());
            buf[4..8].copy_from_slice(&3u32.to_be_bytes());
            let backing_bytes = backing_path.as_bytes();
            let backing_offset: u64 = 512;
            let backing_size = backing_bytes.len() as u32;
            buf[8..16].copy_from_slice(&backing_offset.to_be_bytes());
            buf[16..20].copy_from_slice(&backing_size.to_be_bytes());
            buf[backing_offset as usize..backing_offset as usize + backing_bytes.len()]
                .copy_from_slice(backing_bytes);
            std::fs::write(path, &buf).unwrap();
        }

        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let template_root = temp.path().join("app-snapshots");
        let base_dir = temp.path().join("base-images");
        std::fs::create_dir_all(&base_dir).unwrap();
        let base_disk = base_dir.join("base.ext4");
        std::fs::write(&base_disk, b"shared-base-disk").unwrap();

        let publish_one = |key: &str, suffix: &str| {
            let box_tmp = temp.path().join(format!("box-tmp-{suffix}"));
            let capture_dir = checkpoint_capture_dir(&box_tmp);
            std::fs::create_dir_all(&capture_dir).unwrap();
            std::fs::write(
                capture_dir.join(STATE_FILENAME),
                format!("state-{suffix}").as_bytes(),
            )
            .unwrap();
            std::fs::write(
                capture_dir.join(MEMORY_FILENAME),
                format!("memory-{suffix}").as_bytes(),
            )
            .unwrap();
            let root_staging = temp.path().join(format!("root-staging-{suffix}.qcow2"));
            write_qcow2(&root_staging, &base_disk.to_string_lossy());
            let cid = format!("{suffix}{}", "0".repeat(64 - suffix.len()));
            publish_app_template(
                &template_root,
                key,
                &box_tmp,
                &root_staging,
                &cid,
                None,
                &base_disk,
            )
            .unwrap()
        };

        let key_a = "app-v1-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let key_b = "app-v1-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        publish_one(key_a, "aa");
        let meta_b = publish_one(key_b, "bb");

        let validated_a = validate_app_template_dir(
            &template_root,
            &template_root.join(key_a),
            key_a,
            &base_disk,
        )
        .expect("template A must validate");
        let gen_a_dir = validated_a.meta.generation_path(&template_root);
        let gen_a_root = validated_a.meta.root_qcow2_path(&template_root);
        let gen_b_dir = meta_b.generation_path(&template_root);
        let roots_dir = template_root.join(TEMPLATE_ROOTS_DIR);

        assert_eq!(
            validated_a.checkpoint_files.state_path.parent(),
            Some(gen_a_dir.as_path())
        );
        assert_eq!(
            validated_a.checkpoint_files.memory_path.parent(),
            Some(gen_a_dir.as_path())
        );

        let box_id = crate::runtime::id::BoxIDMint::mint();
        let box_layout = BoxFilesystemLayout::new(
            temp.path().join(box_id.as_str()),
            crate::runtime::layout::FsLayoutConfig::without_bind_mount(),
            false,
        );
        struct SocketSymlinkCleanup<'a>(&'a BoxFilesystemLayout);
        impl Drop for SocketSymlinkCleanup<'_> {
            fn drop(&mut self) {
                self.0.sockets().remove();
            }
        }
        let _socket_cleanup = SocketSymlinkCleanup(&box_layout);
        box_layout.prepare().unwrap();
        write_qcow2(&box_layout.disk_path(), &gen_a_root.to_string_lossy());

        let access = build_path_access(&box_layout, &[], &[]).unwrap();
        let ro_paths: Vec<&Path> = access
            .iter()
            .filter(|entry| !entry.writable)
            .map(|entry| entry.path.as_path())
            .collect();

        assert!(
            ro_paths.contains(&gen_a_dir.as_path()),
            "template A gen dir must be granted RO: {ro_paths:?}"
        );
        assert!(
            ro_paths.contains(&gen_a_root.as_path()),
            "template A root.qcow2 must be granted RO: {ro_paths:?}"
        );
        assert!(
            !ro_paths.contains(&roots_dir.as_path()),
            "shared roots/ directory must NOT be granted RO: {ro_paths:?}"
        );
        assert!(
            !ro_paths.contains(&template_root.as_path()),
            "shared template_root must NOT be granted RO: {ro_paths:?}"
        );
        assert!(
            ro_paths.iter().all(|path| !path.starts_with(&gen_b_dir)),
            "template B artifacts must NOT be exposed to template A: {ro_paths:?}"
        );
    }

    #[test]
    fn test_resolve_native_thp_flags_double_gating() {
        let mut read_called = false;
        assert_eq!(
            resolve_native_thp_flags(None, None, || {
                read_called = true;
                Some("always [madvise] never".into())
            }),
            (false, false, false)
        );
        assert!(
            !read_called,
            "sysfs must not be read when THP not requested"
        );

        assert_eq!(
            resolve_native_thp_flags(Some(OsStr::new("1")), None, || {
                Some("[always] madvise never".into())
            }),
            (true, false, true)
        );
        assert_eq!(
            resolve_native_thp_flags(None, Some(OsStr::new("1")), || {
                Some("always [madvise] never".into())
            }),
            (false, true, true)
        );
        assert_eq!(
            resolve_native_thp_flags(Some(OsStr::new("1")), Some(OsStr::new("1")), || {
                Some("always [madvise] never".into())
            }),
            (true, true, true)
        );
        assert_eq!(
            resolve_native_thp_flags(Some(OsStr::new("1")), Some(OsStr::new("1")), || {
                Some("always madvise [never]".into())
            }),
            (false, false, false)
        );
        assert_eq!(
            resolve_native_thp_flags(Some(OsStr::new("1")), None, || None),
            (false, false, false)
        );
        assert!(!is_host_thp_enabled_content("[always] [madvise] never"));
    }

    #[test]
    fn test_resolve_native_ld_library_path_dedups_and_orders_effective_first() {
        let root = tempdir().unwrap();
        let staged_dir = root.path().join("shims/deadbeef");
        let orig_dir = root.path().join("target/debug");
        std::fs::create_dir_all(&staged_dir).unwrap();
        std::fs::create_dir_all(&orig_dir).unwrap();
        let staged_bin = staged_dir.join("boxlite-shim");
        let orig_bin = orig_dir.join("boxlite-shim");

        assert_eq!(
            resolve_native_ld_library_path(&staged_bin, &staged_bin),
            staged_dir.canonicalize().unwrap().to_string_lossy()
        );
        let expected = format!(
            "{}:{}",
            staged_dir.canonicalize().unwrap().to_string_lossy(),
            orig_dir.canonicalize().unwrap().to_string_lossy()
        );
        assert_eq!(
            resolve_native_ld_library_path(&orig_bin, &staged_bin),
            expected
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_native_linux_spawn_plan_minimizes_env_and_sets_security_flags() {
        if !landlock::is_native_landlock_supported() {
            eprintln!(
                "skipping test_native_linux_spawn_plan_minimizes_env_and_sets_security_flags: {}",
                landlock::native_landlock_unavailable_reason()
            );
            return;
        }
        use std::collections::HashMap;
        use std::os::unix::fs::PermissionsExt;

        let root = tempdir().unwrap();
        let layout = test_layout(root.path().join("box-spawn-plan"));
        layout.prepare().unwrap();
        let sockets = layout.sockets();
        let shim_dir = root.path().join("shims/0123456789abcdef");
        std::fs::create_dir_all(&shim_dir).unwrap();
        let shim_bin = shim_dir.join("boxlite-shim");
        std::fs::write(&shim_bin, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&shim_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut sec = SecurityOptions::enabled();
        sec.env_allowlist.push("HOME".into());
        let jailer = JailerBuilder::new()
            .with_box_id("native-env-test")
            .with_layout(layout.clone())
            .with_security(sec)
            .with_detach(false)
            .build_with(CompositeSandbox::with_linux_mode(
                sandbox::LinuxSandboxMode::NativeLandlock,
            ))
            .unwrap();

        let plan = jailer
            .build_linux_spawn_plan(&shim_bin, &[], false)
            .unwrap()
            .expect("native Landlock must produce a LinuxSpawnPlan");

        assert!(plan.native_landlock);
        assert!(plan.landlock_ruleset_fd.is_some());
        assert!(plan.clear_env);
        assert!(plan.chdir_root);
        assert!(plan.set_pdeathsig);
        assert!(plan.new_session);
        assert!(plan.unshare_ipc_uts);
        assert!(plan.drop_caps);

        let envs: HashMap<String, String> = plan
            .cmd
            .get_envs()
            .filter_map(|(k, v)| {
                Some((
                    k.to_string_lossy().into_owned(),
                    v?.to_string_lossy().into_owned(),
                ))
            })
            .collect();
        assert_eq!(envs.get("HOME").map(String::as_str), Some("/root"));
        assert_eq!(
            envs.get("PATH").map(String::as_str),
            Some("/usr/bin:/bin:/usr/sbin:/sbin")
        );
        assert_eq!(
            envs.get("TMPDIR").map(String::as_str),
            Some(layout.tmp_dir().to_string_lossy().as_ref())
        );
        assert_eq!(
            envs.get("LD_LIBRARY_PATH").map(String::as_str),
            Some(shim_dir.canonicalize().unwrap().to_string_lossy().as_ref())
        );
        assert_eq!(
            envs.get("BOXLITE_BOX_ID").map(String::as_str),
            Some("native-env-test")
        );
        assert!(!envs.contains_key("USER"));
        assert!(!envs.contains_key("SHELL"));
        sockets.remove();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_invalid_landlock_compositions_fail_closed_in_both_orders() {
        let root = tempdir().unwrap();
        let layout = test_layout(root.path().join("box-invalid-comp"));
        layout.prepare().unwrap();
        let sockets = layout.sockets();
        let cases = [
            CompositeSandbox::new(vec![
                Box::new(sandbox::LandlockSandbox::new()),
                Box::new(NoopSandbox::new()),
            ]),
            CompositeSandbox::new(vec![
                Box::new(NoopSandbox::new()),
                Box::new(sandbox::LandlockSandbox::new()),
            ]),
            CompositeSandbox::new(vec![Box::new(CompositeSandbox::new(vec![
                Box::new(NoopSandbox::new()),
                Box::new(sandbox::LandlockSandbox::new()),
            ]))]),
            CompositeSandbox::new(vec![
                Box::new(NoopSandbox::new()),
                Box::new(CompositeSandbox::new(vec![Box::new(
                    sandbox::LandlockSandbox::new(),
                )])),
            ]),
        ];
        for (idx, comp) in cases.into_iter().enumerate() {
            let jailer = JailerBuilder::new()
                .with_box_id(format!("bad-comp-{idx}"))
                .with_layout(layout.clone())
                .build_with(comp)
                .unwrap();
            let err = jailer
                .try_command(Path::new("/bin/true"), &[])
                .expect_err("mixed LandlockSandbox composition must fail closed before fallback");
            assert!(
                matches!(err, boxlite_shared::errors::BoxliteError::Config(_)),
                "case {idx}: unexpected error {err:?}"
            );
            let prep_err = jailer
                .prepare()
                .expect_err("prepare() must reject mixed LandlockSandbox composition");
            assert!(
                matches!(prep_err, boxlite_shared::errors::BoxliteError::Config(_)),
                "case {idx}: unexpected prepare error {prep_err:?}"
            );
        }
        sockets.remove();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_native_writable_symlink_volume_grants_resolved_target_and_rejects_ro_target() {
        if !landlock::is_native_landlock_supported() {
            eprintln!(
                "skipping test_native_writable_symlink_volume_grants_resolved_target_and_rejects_ro_target: {}",
                landlock::native_landlock_unavailable_reason()
            );
            return;
        }
        use std::ffi::CString;
        use std::os::fd::IntoRawFd;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;

        let root = tempdir().unwrap();
        let layout = test_layout(root.path().join("box-symlink-vol"));
        layout.prepare().unwrap();
        let sockets = layout.sockets();
        let shim_dir = root.path().join("shims/0123456789abcdef");
        std::fs::create_dir_all(&shim_dir).unwrap();
        let shim_bin = shim_dir.join("boxlite-shim");
        std::fs::write(&shim_bin, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&shim_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let target_dir = root.path().join("target-data");
        let link_dir = root.path().join("link-data");
        let ro_dir = root.path().join("protected-ro");
        let ro_link = root.path().join("link-to-ro");
        std::fs::create_dir(&target_dir).unwrap();
        std::fs::create_dir(&ro_dir).unwrap();
        std::os::unix::fs::symlink(&target_dir, &link_dir).unwrap();
        std::os::unix::fs::symlink(&ro_dir, &ro_link).unwrap();
        let target_canonical = target_dir.canonicalize().unwrap();
        let ro_canonical = ro_dir.canonicalize().unwrap();

        // (a) Mirror `vmm_spawn.rs`: `with_volumes` keeps the raw symlink (skipped
        // strictly by O_NOFOLLOW in Phase 1d) while `with_additional_path_access`
        // supplies the single-resolved canonical directory from `ResolvedShare`.
        let ok_jailer = JailerBuilder::new()
            .with_box_id("native-symlink-vol-ok")
            .with_layout(layout.clone())
            .with_volumes(vec![VolumeSpec {
                managed_volume: None,
                host_path: link_dir.to_string_lossy().into_owned(),
                guest_path: "/mnt/data".to_string(),
                read_only: false,
                ..Default::default()
            }])
            .with_additional_path_access(vec![PathAccess {
                path: target_canonical,
                writable: true,
            }])
            .build_with(CompositeSandbox::with_linux_mode(
                sandbox::LinuxSandboxMode::NativeLandlock,
            ))
            .unwrap();
        let (mut ctx, mut cmd) = ok_jailer.prepare_base_command(&shim_bin, &[]).unwrap();
        let ruleset_fd = ok_jailer
            .prepare_native_landlock(&mut ctx, &mut cmd, &shim_bin)
            .expect("writable symlink volume must resolve and build ruleset");
        let raw_fd = ruleset_fd.into_raw_fd();

        let via_link = CString::new(link_dir.join("via-link.txt").as_os_str().as_bytes()).unwrap();
        let via_target =
            CString::new(target_dir.join("via-target.txt").as_os_str().as_bytes()).unwrap();
        let mut fds = [0i32; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let (read_fd, write_fd) = (fds[0], fds[1]);
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0);
        if pid == 0 {
            unsafe { libc::close(read_fd) };
            let report = |step: u8, errno: i32| {
                let mut msg = [0u8; 5];
                msg[0] = step;
                msg[1..5].copy_from_slice(&errno.to_ne_bytes());
                let _ = unsafe { libc::write(write_fd, msg.as_ptr().cast(), msg.len()) };
                unsafe { libc::close(write_fd) };
                unsafe { libc::_exit(1) };
            };
            if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
                let e = unsafe { *libc::__errno_location() };
                unsafe { libc::close(raw_fd) };
                report(1, e);
            }
            if let Err(e) = unsafe { landlock::restrict_self_raw(raw_fd) } {
                report(2, e);
            }
            for (step, cpath) in [(3u8, &via_link), (4u8, &via_target)] {
                let fd = unsafe {
                    libc::open(
                        cpath.as_ptr(),
                        libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | libc::O_CLOEXEC,
                        0o600 as libc::mode_t,
                    )
                };
                if fd < 0 {
                    report(step, unsafe { *libc::__errno_location() });
                }
                unsafe { libc::close(fd) };
            }
            unsafe { libc::close(write_fd) };
            unsafe { libc::_exit(0) };
        }
        unsafe { libc::close(raw_fd) };
        unsafe { libc::close(write_fd) };
        let mut msg = [0u8; 5];
        let n = unsafe { libc::read(read_fd, msg.as_mut_ptr().cast(), msg.len()) };
        unsafe { libc::close(read_fd) };
        let mut status = 0i32;
        assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
        assert_eq!(
            n,
            0,
            "child failed at step {:?}: {:?}",
            msg[0],
            i32::from_ne_bytes(msg[1..5].try_into().unwrap())
        );
        assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0);

        // (b) Writable symlink volume whose resolved `ResolvedShare` target matches
        // a protected RO volume must fail closed in Phase 2 conflict validation.
        let bad_jailer = JailerBuilder::new()
            .with_box_id("native-symlink-vol-ro")
            .with_layout(layout)
            .with_volumes(vec![
                VolumeSpec {
                    managed_volume: None,
                    host_path: ro_dir.to_string_lossy().into_owned(),
                    guest_path: "/mnt/ro".to_string(),
                    read_only: true,
                    ..Default::default()
                },
                VolumeSpec {
                    managed_volume: None,
                    host_path: ro_link.to_string_lossy().into_owned(),
                    guest_path: "/mnt/rw-link".to_string(),
                    read_only: false,
                    ..Default::default()
                },
            ])
            .with_additional_path_access(vec![PathAccess {
                path: ro_canonical,
                writable: true,
            }])
            .build_with(CompositeSandbox::with_linux_mode(
                sandbox::LinuxSandboxMode::NativeLandlock,
            ))
            .unwrap();
        let (mut bad_ctx, mut bad_cmd) = bad_jailer.prepare_base_command(&shim_bin, &[]).unwrap();
        let err = bad_jailer
            .prepare_native_landlock(&mut bad_ctx, &mut bad_cmd, &shim_bin)
            .expect_err("writable symlink targeting protected RO volume must fail closed");
        let err_msg = err.to_string();
        assert!(
            err_msg.contains("shares inode")
                || err_msg.contains("overlaps protected read-only path"),
            "unexpected error: {err_msg}"
        );
        sockets.remove();
    }
}
