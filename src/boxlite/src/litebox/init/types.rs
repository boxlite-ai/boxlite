//! Type definitions for initialization pipeline.

use crate::BoxID;
use crate::disk::Disk;
#[cfg(target_os = "linux")]
use crate::fs::BindMountHandle;
use crate::images::ContainerImageConfig;
use crate::litebox::config::BoxConfig;
use crate::litebox::ports::LivePublishedPorts;
use crate::portal::GuestSession;
use crate::portal::interfaces::ContainerRootfsInitConfig;
use crate::runtime::layout::BoxFilesystemLayout;
use crate::runtime::options::{MountSpec, VolumeSpec};
use crate::runtime::rt_impl::SharedRuntimeImpl;
use crate::vmm::{PreparedKernel, VmHandle};
use crate::volumes::{ContainerMount, GuestVolumeManager, VolumeShare, classify_volume_share};
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::thread;
use std::time::Duration;

/// Switch between merged and overlayfs rootfs strategies.
/// - true: overlayfs (allows COW writes, keeps layers separate)
/// - false: merged rootfs (all layers merged on host)
pub const USE_OVERLAYFS: bool = true;

/// Switch to disk-based rootfs strategy.
/// - true: create ext4 disk from layers, use qcow2 COW overlay per box
/// - false: use virtiofs + overlayfs (default)
///
/// Disk-based rootfs is faster to start but requires more disk space.
/// When enabled, USE_OVERLAYFS is ignored.
pub const USE_DISK_ROOTFS: bool = true;

/// Cloud roots live behind FUSE/NFS. A backend that attaches and then wedges
/// can leave an uninterruptible stat alive, so the caller must stop waiting.
const CLOUD_PATH_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
pub enum ResolvedShareKind {
    Directory,
    SingleFile { file_name: String },
    ManagedDirectory,
    ManagedSubDirectory { sub_path: String },
}

/// User-specified volume with resolved paths and generated tag.
#[derive(Debug, Clone)]
pub struct ResolvedVolume {
    pub tag: String,
    pub host_path: PathBuf,
    pub guest_path: String,
    pub read_only: bool,
    /// Owner UID of host directory (for auto-idmap in guest).
    pub owner_uid: u32,
    /// Owner GID of host directory (for auto-idmap in guest).
    pub owner_gid: u32,
    pub kind: ResolvedShareKind,
    /// Whether the guest may create missing subpath directories.
    ///
    /// Only cloud read-write mounts enable this. It must remain false for
    /// local named volumes so their existing fail-closed contract is kept.
    pub create_missing: bool,
}

fn managed_share_kind(mount: &crate::volumes::ResolvedLocalMount) -> ResolvedShareKind {
    match &mount.payload {
        crate::volumes::ResolvedLocalMountPayload::WholeVolume => {
            ResolvedShareKind::ManagedDirectory
        }
        crate::volumes::ResolvedLocalMountPayload::SubDirectory { path } => {
            ResolvedShareKind::ManagedSubDirectory {
                sub_path: path.clone(),
            }
        }
    }
}

fn managed_owner_path(kind: &ResolvedShareKind, resolved_path: &std::path::Path) -> PathBuf {
    match kind {
        ResolvedShareKind::ManagedSubDirectory { sub_path } => resolved_path.join(sub_path),
        _ => resolved_path.to_path_buf(),
    }
}

pub fn resolve_user_volumes(
    volumes: &[VolumeSpec],
    mounts: &[MountSpec],
    store: &crate::volumes::LocalVolumeStore,
) -> BoxliteResult<Vec<ResolvedVolume>> {
    let options = crate::runtime::options::BoxOptions {
        volumes: volumes.to_vec(),
        mounts: mounts.to_vec(),
        ..Default::default()
    };
    let managed =
        boot_span!("volume.resolve_managed").in_scope(|| store.resolve_for_boot(&options))?;
    let mut managed_by_id: std::collections::HashMap<_, _> = managed
        .into_iter()
        .map(|mount| (mount.volume_id.clone(), mount))
        .collect();
    let mut resolved = Vec::with_capacity(volumes.len() + mounts.len());

    for (i, vol) in volumes.iter().enumerate() {
        if let Some(selector) = &vol.managed_volume
            && !vol.has_cloud_compat_marker()
        {
            let mount = managed_by_id.remove(selector).ok_or_else(|| {
                BoxliteError::Internal(format!("volume {selector} was not resolved for boot"))
            })?;
            let kind = managed_share_kind(&mount);
            let resolved_path = mount.payload_root;
            let owner_path = managed_owner_path(&kind, &resolved_path);
            let metadata = std::fs::metadata(&owner_path).map_err(|error| {
                BoxliteError::Config(format!("Failed to stat managed volume {selector}: {error}"))
            })?;
            use std::os::unix::fs::MetadataExt;
            resolved.push(ResolvedVolume {
                tag: format!("uservol{i}"),
                host_path: resolved_path,
                guest_path: mount.target,
                read_only: mount.read_only,
                owner_uid: metadata.uid(),
                owner_gid: metadata.gid(),
                kind,
                create_missing: false,
            });
            continue;
        }

        let host_path = PathBuf::from(&vol.host_path);

        // Cloud roots are checked by the bounded no-follow probe below. A local
        // path has no cloud backend, so the cheap existence guard stays here.
        if !vol.cloud_volume && !host_path.exists() {
            return Err(BoxliteError::Config(format!(
                "Volume host path does not exist: {}",
                vol.host_path
            )));
        }

        // Cloud volume roots are boundary directories, not caller-owned paths.
        // lstat intentionally rejects a missing root or a symlink root before
        // the guest resolver runs. Read-only preparation must not create it.
        let (source_path, kind, create_missing, owner_metadata) = if vol.cloud_volume {
            let probe_path = host_path.clone();
            let metadata =
                cloud_path_metadata_bounded(&host_path, CLOUD_PATH_PROBE_TIMEOUT, move || {
                    probe_path.symlink_metadata()
                })?;
            if !metadata.is_dir() {
                return Err(BoxliteError::InvalidArgument(format!(
                    "Cloud volume host path is not a real directory: {}",
                    vol.host_path
                )));
            }
            // Cloud uses the volume-root owner for idmap because a read-write
            // subpath may not exist until the guest creates it. Local named
            // volumes stat the selected directory instead; that difference is
            // intentional and keeps creation independent of host-side races.
            // Reuse the bounded probe's metadata: a second stat would race the
            // probe and could hang on a backend that wedged after it returned.
            let sub_path = vol.sub_path.as_deref().unwrap_or("");
            let kind = if sub_path.is_empty() {
                ResolvedShareKind::ManagedDirectory
            } else {
                ResolvedShareKind::ManagedSubDirectory {
                    sub_path: sub_path.to_owned(),
                }
            };
            (host_path.clone(), kind, !vol.read_only, metadata)
        } else {
            let resolved_path = host_path.canonicalize().map_err(|e| {
                BoxliteError::Config(format!(
                    "Failed to resolve volume path '{}': {}",
                    vol.host_path, e
                ))
            })?;

            let export_root = match vol.sub_path.as_deref() {
                Some(sub_path) => {
                    let candidate = resolved_path.join(sub_path).canonicalize().map_err(|e| {
                        BoxliteError::Config(format!(
                            "Failed to resolve volume sub_path '{}' under '{}': {}",
                            sub_path, vol.host_path, e
                        ))
                    })?;
                    if !candidate.starts_with(&resolved_path) {
                        return Err(BoxliteError::InvalidArgument(format!(
                            "Volume sub_path '{}' escapes host path '{}'",
                            sub_path, vol.host_path
                        )));
                    }
                    candidate
                }
                None => resolved_path.clone(),
            };

            // A directory is shared as-is; a single file keeps its own path here and
            // is staged into a dedicated share dir later (see vmm_spawn), so virtio-fs
            // never exposes the file's host siblings.
            let (source_path, kind) = match classify_volume_share(&export_root) {
                Some(VolumeShare::Dir(dir)) => (dir, ResolvedShareKind::Directory),
                Some(VolumeShare::File(file_name)) if vol.sub_path.is_none() => (
                    export_root.clone(),
                    ResolvedShareKind::SingleFile { file_name },
                ),
                _ => {
                    return Err(BoxliteError::Config(format!(
                        "Volume host path is not a file or directory: {}",
                        export_root.display()
                    )));
                }
            };
            let owner_metadata = std::fs::metadata(&source_path).map_err(|e| {
                BoxliteError::Config(format!(
                    "Failed to stat volume path '{}': {}",
                    source_path.display(),
                    e
                ))
            })?;
            (source_path, kind, false, owner_metadata)
        };

        let tag = format!("uservol{}", i);

        // Owner comes from the mount target itself (file or dir) for guest idmap.
        let (owner_uid, owner_gid) = {
            use std::os::unix::fs::MetadataExt;
            (owner_metadata.uid(), owner_metadata.gid())
        };

        tracing::debug!(
            tag = %tag,
            host_path = %source_path.display(),
            guest_path = %vol.guest_path,
            read_only = vol.read_only,
            owner_uid,
            owner_gid,
            "Resolved user volume"
        );

        resolved.push(ResolvedVolume {
            tag,
            host_path: source_path,
            guest_path: vol.guest_path.clone(),
            read_only: vol.read_only,
            owner_uid,
            owner_gid,
            kind,
            create_missing,
        });
    }

    for (i, mount) in mounts.iter().enumerate() {
        let source = mount.source.as_deref().ok_or_else(|| {
            BoxliteError::InvalidArgument(format!("mount to {:?} has no source", mount.target))
        })?;
        match mount.mount_type {
            crate::runtime::options::MountType::Volume => {
                let managed = managed_by_id.remove(source).ok_or_else(|| {
                    BoxliteError::Internal(format!("volume {source} was not resolved for boot"))
                })?;
                let kind = managed_share_kind(&managed);
                let resolved_path = managed.payload_root;
                let owner_path = managed_owner_path(&kind, &resolved_path);
                let metadata = std::fs::metadata(&owner_path).map_err(|error| {
                    BoxliteError::Config(format!(
                        "Failed to stat volume path '{}': {error}",
                        resolved_path.display()
                    ))
                })?;
                use std::os::unix::fs::MetadataExt;
                resolved.push(ResolvedVolume {
                    tag: format!("uservol{i}"),
                    host_path: resolved_path,
                    guest_path: managed.target,
                    read_only: managed.read_only,
                    owner_uid: metadata.uid(),
                    owner_gid: metadata.gid(),
                    kind,
                    create_missing: false,
                });
            }
            crate::runtime::options::MountType::Bind => {
                let bind = VolumeSpec {
                    managed_volume: None,
                    host_path: source.to_owned(),
                    guest_path: mount.target.clone(),
                    read_only: mount.read_only,
                    sub_path: mount.sub_path.clone(),
                    cloud_volume: false,
                };
                resolved.extend(resolve_user_volumes(&[bind], &[], store)?);
            }
        }
    }
    for (index, volume) in resolved.iter_mut().enumerate() {
        volume.tag = format!("uservol{index}");
    }

    Ok(resolved)
}

/// Run a cloud-backed path probe with a caller-visible deadline.
///
/// The kernel syscall cannot be interrupted, so on timeout the worker thread
/// stays parked until FUSE/NFS answers. That leaked thread is preferable to
/// parking box initialization behind a wedged backend.
fn cloud_path_metadata_bounded<T>(
    path: &Path,
    timeout: Duration,
    operation: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> BoxliteResult<T>
where
    T: Send + 'static,
{
    let (sender, receiver) = channel();
    thread::spawn(move || {
        let _ = sender.send(operation());
    });

    match receiver.recv_timeout(timeout) {
        Ok(result) => result.map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                BoxliteError::NotFound(format!(
                    "Cloud volume host path does not exist: {}",
                    path.display()
                ))
            } else {
                BoxliteError::Storage(format!(
                    "VOLUME_ROOT_INVALID: cannot inspect cloud path {}: {error}",
                    path.display()
                ))
            }
        }),
        Err(RecvTimeoutError::Timeout) => Err(BoxliteError::Config(format!(
            "VOLUME_PROBE_TIMEOUT: cannot inspect cloud path {} within {}ms",
            path.display(),
            timeout.as_millis()
        ))),
        Err(RecvTimeoutError::Disconnected) => Err(BoxliteError::Internal(
            "cloud path probe worker closed without returning a result".into(),
        )),
    }
}

/// Result of rootfs preparation - either merged, separate layers, or disk image.
#[derive(Debug)]
pub enum ContainerRootfsPrepResult {
    /// Single merged directory (all layers merged on host)
    #[allow(dead_code)]
    Merged(PathBuf),
    /// Layers for guest-side overlayfs
    #[allow(dead_code)] // Overlayfs mode currently disabled (USE_DISK_ROOTFS=true)
    Layers {
        /// Parent directory containing all extracted layers (mount as single virtiofs share)
        layers_dir: PathBuf,
        /// Subdirectory names for each layer (e.g., "sha256-xxxx")
        layer_names: Vec<String>,
    },
    /// Disk image containing the complete rootfs
    /// The disk is attached as a block device and mounted directly
    DiskImage {
        /// Path to the base ext4 disk image (cached, shared across boxes)
        base_disk_path: PathBuf,
        /// Size of the disk in bytes (for creating COW overlay)
        disk_size: u64,
    },
}

/// Boot assets prepared by the init pipeline for `VmmSpawnTask`.
#[derive(Clone, Debug, Default)]
pub struct PreparedBootAssets {
    pub kernel: Option<PreparedKernel>,
    /// `true` when `BootAssetsTask` validated an app-snapshot-eligible ELF
    /// kernel and deferred per-box staging until cold boot or fallback.
    pub deferred_stage: bool,
}

/// RAII guard for cleanup on initialization failure.
///
/// On drop (when armed):
///   1. stops the VM this start created, if one was started,
///   2. preserves on-disk diagnostic files (intentional — line 201 comment),
///   3. marks the box as `Failed` with `error_reason` so the record survives
///      for retry/inspection (canonical pattern: Daytona ERROR, Kata startVM
///      defer, containerd status.ExitCode, Docker SetError+CheckpointTo), and
///      syncs the owning `BoxImpl` cached state after releasing the DB lock,
///   4. increments the failure counter.
///
/// The caller is expected to call `set_last_error()` before the error
/// propagates so Drop can record what went wrong.
#[cfg(test)]
type CgroupEmptyVerifier =
    std::sync::Arc<dyn Fn(&BoxID, std::time::Duration) -> BoxliteResult<()> + Send + Sync>;

#[derive(Clone)]
pub(crate) struct DiskPublishWaiter {
    done: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
}

impl DiskPublishWaiter {
    pub(crate) fn new() -> (Self, DiskPublishDone) {
        let done = std::sync::Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        (
            Self {
                done: std::sync::Arc::clone(&done),
            },
            DiskPublishDone { done },
        )
    }

    pub(crate) fn wait(&self) {
        let (lock, cvar) = &*self.done;
        let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !*finished {
            finished = cvar.wait(finished).unwrap_or_else(|e| e.into_inner());
        }
    }
}

pub(crate) struct DiskPublishDone {
    done: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
}

impl Drop for DiskPublishDone {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.done;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
        cvar.notify_all();
    }
}

pub struct CleanupGuard {
    runtime: SharedRuntimeImpl,
    box_id: BoxID,
    layout: Option<BoxFilesystemLayout>,
    pub(super) runner_epoch: Option<u64>,
    /// The VM this start created. Only a new VM is rolled back: an adopted
    /// `Running` box disarms the guard before it touches the existing VM.
    vm: Option<VmHandle>,
    #[cfg(test)]
    test_handler:
        Option<std::sync::Arc<std::sync::Mutex<Box<dyn crate::vmm::controller::VmmHandler>>>>,
    box_state: Option<std::sync::Arc<parking_lot::RwLock<crate::runtime::types::BoxState>>>,
    resolved_image: Option<crate::images::ResolvedImage>,
    #[cfg(target_os = "linux")]
    bind_mount: Option<BindMountHandle>,
    #[cfg(test)]
    post_stop_drop: Option<Box<dyn Send>>,
    /// In-flight blocking COW disk publish task that must exit before rollback
    /// releases `op_lock`.
    pending_disk_publish: Option<DiskPublishWaiter>,
    /// Exclusive per-box lifecycle lock transferred from the start caller and
    /// retained across rollback until stop, cgroup reap, and `Failed`
    /// persistence complete. Released last.
    op_lock: Option<crate::lock::OwnedLockGuard>,
    /// Set once a fresh container rootfs disk has been atomically published so
    /// Drop preserves initialization evidence even if a later stage fails.
    rootfs_initialized: bool,
    armed: bool,
    /// Set inside `BeforeWrite` once the durable DB restore latch is consumed.
    checkpoint_restore_spawned: bool,
    /// Set for non-checkpoint restore paths (such as app snapshot fast restore)
    /// so rollback preserves an unstopped VM's PID and `Paused` state without
    /// granting permission to delete shared restore files.
    preserve_unstopped_vm_on_stop_failure: bool,
    /// Set for jailed app snapshot restores so generic rollback (`Drop` /
    /// `cleanup()`) must verify the box cgroup is empty before declaring
    /// `stopped = true` and releasing isolation.
    require_cgroup_empty_on_stop: bool,
    /// PID captured synchronously in `before_write` or from `StartError::StopFailed`
    /// so rollback keeps `Paused + Some(pid)` even if `shim.pid` is missing or corrupt.
    unstopped_pid: Option<u32>,
    #[cfg(test)]
    cgroup_empty_verifier: Option<CgroupEmptyVerifier>,
    pub(crate) checkpoint_disks: Option<crate::litebox::checkpoint::RunningDisks>,
    /// Captured cause for the eventual `Failed` state. Populated by the init
    /// pipeline caller via `set_last_error()` before the error propagates.
    /// `None` if Drop fires without an explicit cause — falls back to a
    /// generic placeholder in that case.
    last_error: Option<String>,
}

/// The caller holds lifecycle admission until the VM starts or cleanup
/// records a failure. Only the journaled start path supplies this writer.
#[derive(Clone)]
pub(crate) struct SpawnJournal {
    attempt: std::sync::Arc<parking_lot::Mutex<SpawnAttempt>>,
    runtime: SharedRuntimeImpl,
    state: std::sync::Arc<parking_lot::RwLock<crate::litebox::BoxState>>,
    epoch: u64,
}

#[derive(Default)]
enum SpawnAttempt {
    #[default]
    Fresh,
    Written(String),
    ColdFallback(String),
    Consumed,
}

impl SpawnJournal {
    /// The restore path calls this only when the shim was never spawned or
    /// was confirmed stopped and its restore metadata was cleared.
    pub(super) fn allow_cold_fallback(&self) {
        let mut attempt = self.attempt.lock();
        if let SpawnAttempt::Written(id) = &*attempt {
            *attempt = SpawnAttempt::ColdFallback(id.clone());
        }
    }

    pub(crate) fn prewrite(&self, id: &str) -> BoxliteResult<()> {
        use crate::litebox::RunnerLaunch::Spawning;
        let mut attempt = self.attempt.lock();
        let store = self.runtime.box_manager.store();
        match std::mem::replace(&mut *attempt, SpawnAttempt::Consumed) {
            SpawnAttempt::Fresh => {
                store.prewrite_spawn(id, self.epoch)?;
                *attempt = SpawnAttempt::Written(id.to_owned());
                self.state.write().runner_launch = Some(Spawning(self.epoch));
                Ok(())
            }
            // Reuse the original durable marker only within this one locked
            // build. A recovered Runner must still acquire a new epoch.
            SpawnAttempt::ColdFallback(previous)
                if previous == id
                    && store.load_state(id)?.is_some_and(|state| {
                        state.runner_launch == Some(Spawning(self.epoch))
                            && state.pid.is_none()
                            && !state.pending_app_restore
                    }) =>
            {
                Ok(())
            }
            _ => Err(BoxliteError::InvalidState(
                "unverified Runner fallback".into(),
            )),
        }
    }
}

enum HandlerFinalStop {
    /// Two-phase stop was unsupported (`request_graceful_stop() == Ok(None)`):
    /// run full blocking `stop()`.
    FullStop,
    /// Two-phase graceful stop was initiated or already exited: run `finish_stop()`.
    FinishStop,
}

enum RollbackTarget {
    Vm(VmHandle),
    #[cfg(test)]
    Handler(std::sync::Arc<std::sync::Mutex<Box<dyn crate::vmm::controller::VmmHandler>>>),
}

impl Clone for RollbackTarget {
    fn clone(&self) -> Self {
        match self {
            Self::Vm(vm) => Self::Vm(vm.clone()),
            #[cfg(test)]
            Self::Handler(handler) => Self::Handler(std::sync::Arc::clone(handler)),
        }
    }
}

impl RollbackTarget {
    fn request_graceful_stop(&self) -> BoxliteResult<Option<bool>> {
        match self {
            Self::Vm(vm) => vm.request_rollback_start(),
            #[cfg(test)]
            Self::Handler(handler) => handler
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .request_graceful_stop(),
        }
    }

    fn poll_stopped(&self) -> BoxliteResult<bool> {
        match self {
            Self::Vm(vm) => vm.poll_rollback_stopped(),
            #[cfg(test)]
            Self::Handler(handler) => handler
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .poll_stopped(),
        }
    }

    fn pid(&self) -> Option<u32> {
        match self {
            Self::Vm(vm) => Some(vm.pid()),
            #[cfg(test)]
            Self::Handler(_) => None,
        }
    }

    fn finish_stop(&self, final_stop: HandlerFinalStop) -> BoxliteResult<()> {
        match self {
            Self::Vm(vm) => match final_stop {
                HandlerFinalStop::FullStop => vm.rollback_start(),
                HandlerFinalStop::FinishStop => vm.finish_rollback_start(),
            },
            #[cfg(test)]
            Self::Handler(handler) => {
                let mut guard = handler.lock().unwrap_or_else(|e| e.into_inner());
                match final_stop {
                    HandlerFinalStop::FullStop => guard.stop(),
                    HandlerFinalStop::FinishStop => guard.finish_stop(),
                }
            }
        }
    }
}

struct CleanupPayload {
    runner_epoch: Option<u64>,
    box_id: BoxID,
    layout: Option<BoxFilesystemLayout>,
    target: Option<RollbackTarget>,
    box_state: Option<std::sync::Arc<parking_lot::RwLock<crate::runtime::types::BoxState>>>,
    resolved_image: Option<crate::images::ResolvedImage>,
    rootfs_initialized: bool,
    checkpoint_restore_spawned: bool,
    preserve_unstopped_vm_on_stop_failure: bool,
    require_cgroup_empty_on_stop: bool,
    unstopped_pid: Option<u32>,
    #[cfg(test)]
    cgroup_empty_verifier: Option<CgroupEmptyVerifier>,
    #[cfg(target_os = "linux")]
    bind_mount: Option<BindMountHandle>,
    post_stop_drop: Option<Box<dyn Send>>,
    pending_disk_publish: Option<DiskPublishWaiter>,
    op_lock: Option<crate::lock::OwnedLockGuard>,
    // Drop runtime before pending_rollback so shutdown() waiters only wake
    // after every CleanupPayload reference to RuntimeImpl (and its RuntimeLock)
    // is released; RuntimeImpl::drop skips waiting on pending_rollbacks.
    runtime: Option<SharedRuntimeImpl>,
    pending_rollback: Option<crate::runtime::rt_impl::PendingRollbackGuard>,
    last_error: Option<String>,
    /// Set once cleanup has finished (or been handed off to a blocking task/thread)
    /// so `CleanupPayload::drop` does not re-trigger fallback cleanup.
    completed: bool,
}

impl CleanupPayload {
    fn reason(&self) -> &str {
        self.last_error
            .as_deref()
            .unwrap_or("box initialization failed (no cause captured)")
    }

    fn log_layout(&self) {
        // DON'T cleanup filesystem - preserve diagnostic files for debugging
        if let Some(ref layout) = self.layout {
            tracing::error!(
                "Box failed. Diagnostic files preserved at:\n  {}\n\nTo destroy: issue DESTROY_SANDBOX or `boxlite rm {}`",
                layout.root().display(),
                self.box_id
            );
        }
    }

    fn persist_failed_state(&mut self, stopped: bool, paused_pid: Option<u32>) -> bool {
        let Some(runtime) = self.runtime.as_ref() else {
            return false;
        };
        let reason = self
            .last_error
            .as_deref()
            .unwrap_or("box initialization failed (no cause captured)");

        // Preserve the box record in the DB with status=Failed + error_reason.
        // Canonical pattern across Daytona / Kata / containerd / Docker:
        //   "persistent records survive init failure; only ephemeral runtime
        //    artifacts are torn down. Deletion is user-initiated."
        let synced_failed_state = match boot_span!("box.reload_failed")
            .in_scope(|| runtime.box_manager.update_box(&self.box_id))
        {
            Ok(mut state) => {
                if self.checkpoint_restore_spawned {
                    state.pending_memory_restore = false;
                    state.pending_memory_restore_guest_rootfs = None;
                }
                if (self.checkpoint_restore_spawned || self.preserve_unstopped_vm_on_stop_failure)
                    && !stopped
                {
                    state.set_status(crate::runtime::types::BoxStatus::Paused);
                    state.set_pid(paused_pid);
                    state.error_reason = Some(reason.to_owned());
                    state.record_resolved_image(self.resolved_image.take());
                    if self.rootfs_initialized {
                        state.rootfs_initialized = Some(true);
                    }
                } else {
                    // Only clear pre-launch restore provenance before a run has
                    // committed `Running + started_at`. Post-save rollbacks keep
                    // `started_at` and the persistent `disk.qcow2`, so wiping
                    // `resolved_image` / `rootfs_initialized` would make the
                    // next start reuse the disk without its image digest.
                    if stopped
                        && self.preserve_unstopped_vm_on_stop_failure
                        && state.started_at.is_none()
                    {
                        state.container_id = None;
                        state.rootfs_initialized = Some(false);
                        state.resolved_image = None;
                        self.resolved_image = None;
                        self.rootfs_initialized = false;
                    } else {
                        state.record_resolved_image(self.resolved_image.take());
                        if self.rootfs_initialized {
                            state.rootfs_initialized = Some(true);
                        }
                    }
                    if stopped {
                        state.pending_app_restore = false;
                    }
                    if let Some(epoch) = self.runner_epoch {
                        use crate::litebox::RunnerLaunch;
                        // Running may already have been saved when arming the watcher failed.
                        state.runner_launch =
                            Some(if state.runner_launch.is_none_or(|m| m.epoch() < epoch) {
                                RunnerLaunch::NotSpawned(epoch)
                            } else {
                                RunnerLaunch::Failed(epoch)
                            });
                    }
                    state.mark_failed(reason);
                }
                match boot_span!("box.persist_failed")
                    .in_scope(|| runtime.box_manager.save_box(&self.box_id, &state))
                {
                    Ok(()) => Some(state),
                    Err(e) => {
                        tracing::warn!(
                            box_id = %self.box_id,
                            "Failed to persist Failed state during cleanup: {}",
                            e,
                        );
                        None
                    }
                }
            }
            Err(e) => {
                tracing::warn!(
                    box_id = %self.box_id,
                    "Could not load state to mark Failed (record may have been deleted concurrently): {}",
                    e,
                );
                None
            }
        };

        let persisted = synced_failed_state.is_some();

        // Update cached in-memory state only after DB persistence succeeds and
        // its lock is released, keeping DB and memory aligned without nested locks.
        if let (Some(failed_state), Some(box_state)) = (synced_failed_state, &self.box_state) {
            *box_state.write() = failed_state;
        }

        // Increment failure counter (existing Prometheus metric).
        runtime
            .runtime_metrics
            .boxes_failed
            .fetch_add(1, Ordering::Relaxed);

        persisted
    }

    /// Move all remaining owned cleanup resources into a fresh payload marked
    /// uncompleted so a single `spawn_blocking` task owns them end-to-end,
    /// while disarming `self`'s `Drop` safety net.
    fn take_remaining(&mut self) -> Self {
        self.completed = true;
        Self {
            box_id: self.box_id.clone(),
            layout: self.layout.take(),
            target: self.target.take(),
            box_state: self.box_state.take(),
            resolved_image: self.resolved_image.take(),
            runner_epoch: self.runner_epoch,
            rootfs_initialized: self.rootfs_initialized,
            checkpoint_restore_spawned: self.checkpoint_restore_spawned,
            preserve_unstopped_vm_on_stop_failure: self.preserve_unstopped_vm_on_stop_failure,
            require_cgroup_empty_on_stop: self.require_cgroup_empty_on_stop,
            unstopped_pid: self.unstopped_pid,
            #[cfg(test)]
            cgroup_empty_verifier: self.cgroup_empty_verifier.clone(),
            #[cfg(target_os = "linux")]
            bind_mount: self.bind_mount.take(),
            post_stop_drop: self.post_stop_drop.take(),
            pending_disk_publish: self.pending_disk_publish.take(),
            op_lock: self.op_lock.take(),
            runtime: self.runtime.take(),
            pending_rollback: self.pending_rollback.take(),
            last_error: self.last_error.take(),
            completed: false,
        }
    }

    fn verify_cgroup_empty_if_required(&self) -> bool {
        if !self.require_cgroup_empty_on_stop {
            return true;
        }
        const CLEANUP_CGROUP_REAP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
        let verify_result = {
            #[cfg(test)]
            if let Some(verifier) = &self.cgroup_empty_verifier {
                verifier(&self.box_id, CLEANUP_CGROUP_REAP_TIMEOUT)
            } else {
                verify_jailed_cgroup_empty_sync(&self.box_id, CLEANUP_CGROUP_REAP_TIMEOUT)
            }
            #[cfg(not(test))]
            {
                verify_jailed_cgroup_empty_sync(&self.box_id, CLEANUP_CGROUP_REAP_TIMEOUT)
            }
        };
        match verify_result {
            Ok(()) => true,
            Err(err) => {
                tracing::error!(
                    box_id = %self.box_id,
                    error = %err,
                    "Failed to verify jailed restore cgroup is empty during rollback; keeping Paused isolation"
                );
                false
            }
        }
    }

    /// Execute the blocking cleanup tail strictly in order:
    /// 1. finalize VM stop + `reap_box`,
    /// 2. log preserved diagnostics and persist `Failed` (or `Paused` for an
    ///    unstopped checkpoint restore) state under `op_lock`,
    /// 3. remove stopped restore artifacts after DB persistence succeeds,
    /// 4. drop any attached `post_stop_drop` resources (e.g., bind mounts and
    ///    disks) while `op_lock` is still held,
    /// 5. release (or return when requested by `cleanup()`) `op_lock` last.
    fn finish_blocking(
        mut self,
        final_stop: HandlerFinalStop,
        return_op_lock: bool,
    ) -> Option<crate::lock::OwnedLockGuard> {
        self.completed = true;

        // Wait for any in-flight blocking COW disk publish task before stopping
        // the VM, persisting failure state, removing artifacts, or releasing
        // `op_lock`, so a cancelled start can never overwrite a later start's disk.
        if let Some(waiter) = self.pending_disk_publish.take() {
            waiter.wait();
        }

        let isolate_unstopped_vm =
            self.checkpoint_restore_spawned || self.preserve_unstopped_vm_on_stop_failure;
        let target_pid = self.target.as_ref().and_then(RollbackTarget::pid);
        let (stopped, paused_pid) = if let Some(target) = self.target.take() {
            let vm_stopped = boot_span!("vmm.rollback")
                .in_scope(|| target.finish_stop(final_stop))
                .inspect_err(|e| {
                    tracing::warn!("Failed to stop VM during cleanup: {}", e);
                })
                .is_ok();
            if isolate_unstopped_vm {
                let live = self.layout.as_ref().and_then(|layout| {
                    crate::util::PidFileReader::at(layout.pid_file_path()).live_shim()
                });
                if vm_stopped && live.is_none() {
                    if self.verify_cgroup_empty_if_required() {
                        (true, None)
                    } else {
                        (false, target_pid.or(self.unstopped_pid))
                    }
                } else if let Some(live) = live {
                    (false, Some(live.identity().pid))
                } else {
                    (false, target_pid.or(self.unstopped_pid))
                }
            } else {
                (vm_stopped, target_pid)
            }
        } else if isolate_unstopped_vm {
            match self
                .layout
                .as_ref()
                .map(|layout| crate::util::PidFileReader::at(layout.pid_file_path()))
            {
                Some(reader) => match reader.live_shim() {
                    Some(live) => (false, Some(live.identity().pid)),
                    None if self.unstopped_pid.is_some() => (false, self.unstopped_pid),
                    None if reader
                        .read_shim()
                        .is_ok_and(|record| record.identity().start_time.is_some()) =>
                    {
                        if self.verify_cgroup_empty_if_required() {
                            (true, None)
                        } else {
                            (false, None)
                        }
                    }
                    None => (false, None),
                },
                None => (false, self.unstopped_pid),
            }
        } else {
            (false, None)
        };

        self.log_layout();
        let persisted = self.persist_failed_state(stopped, paused_pid);

        // Remove checkpoint artifacts and shim.pid only after DB persistence
        // confirms Failed(pending=false, pid=None) and the shim is stopped.
        if self.checkpoint_restore_spawned
            && stopped
            && persisted
            && let Some(layout) = &self.layout
        {
            if let Err(error) = std::fs::remove_dir_all(layout.checkpoint_dir())
                && error.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(box_id = %self.box_id, %error, "failed to clean stopped restore");
            }
            if let Err(error) = std::fs::remove_file(layout.pid_file_path())
                && error.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(box_id = %self.box_id, %error, "failed to remove stopped restore shim.pid");
            }
        }

        #[cfg(target_os = "linux")]
        drop(self.bind_mount.take());
        drop(self.post_stop_drop.take());

        let result = if return_op_lock {
            self.op_lock.take()
        } else {
            drop(self.op_lock.take());
            None
        };
        drop(self.runtime.take());
        drop(self.pending_rollback.take());
        result
    }

    fn run_blocking(self) {
        let reason = self.reason();
        tracing::warn!(box_id = %self.box_id, reason = %reason, "Box initialization failed, cleaning up");
        let _ = self.finish_blocking(HandlerFinalStop::FullStop, false);
    }

    async fn run_async(mut self, return_op_lock: bool) -> Option<crate::lock::OwnedLockGuard> {
        let reason = self.reason().to_string();
        tracing::warn!(box_id = %self.box_id, reason = %reason, "Box initialization failed, cleaning up");

        // Phase 1 (async): non-blocking two-phase graceful stop (SIGTERM + async poll).
        // Keep `self.target` and `self.op_lock` intact across every `.await` so
        // external cancellation triggers `CleanupPayload::drop` with all remaining
        // resources still owned.
        let final_stop = if let Some(target) = self.target.clone() {
            let status = target.request_graceful_stop();
            match status {
                Ok(None) => HandlerFinalStop::FullStop,
                Ok(Some(true)) => HandlerFinalStop::FinishStop,
                Ok(Some(false)) => {
                    let deadline = tokio::time::Instant::now()
                        + crate::vmm::controller::ShimHandler::GRACEFUL_SHUTDOWN_TIMEOUT;
                    loop {
                        let remaining =
                            deadline.saturating_duration_since(tokio::time::Instant::now());
                        if remaining.is_zero() {
                            break;
                        }
                        tokio::time::sleep(
                            remaining.min(crate::vmm::controller::ShimHandler::STOP_POLL_INTERVAL),
                        )
                        .await;
                        match target.poll_stopped() {
                            Ok(true) => break,
                            Ok(false) => continue,
                            Err(e) => {
                                tracing::warn!("Failed to poll VM exit during cleanup: {}", e);
                                break;
                            }
                        }
                    }
                    HandlerFinalStop::FinishStop
                }
                Err(e) => {
                    tracing::warn!("Failed to request graceful stop during cleanup: {}", e);
                    HandlerFinalStop::FinishStop
                }
            }
        } else {
            HandlerFinalStop::FinishStop
        };

        // Phase 2 (single `spawn_blocking`): move all remaining owned state
        // (`target`, `op_lock`, `runtime`, `box_state`, etc.) into one blocking
        // task. Cancelling `cleanup().await` after submission leaves the blocking
        // closure exclusively owning `op_lock` until `finish_blocking()`
        // completes; if the blocking task itself is dropped unexecuted on
        // `Runtime::drop`, `remaining`'s `CleanupPayload::drop` hands it off to
        // `"boxlite-cleanup"`.
        let remaining = self.take_remaining();
        match tokio::task::spawn_blocking(move || {
            remaining.finish_blocking(final_stop, return_op_lock)
        })
        .await
        {
            Ok(op_lock) => op_lock,
            Err(e) => {
                tracing::warn!("Failed to join cleanup blocking task: {}", e);
                None
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn verify_jailed_cgroup_empty_sync(
    box_id: &BoxID,
    timeout: std::time::Duration,
) -> BoxliteResult<()> {
    crate::jailer::reap_box(box_id);
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match crate::jailer::verify_jailed_restore_ready(box_id) {
            Ok(()) => return Ok(()),
            Err(err @ BoxliteError::InvalidState(_)) => {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    return Err(err);
                }
                std::thread::sleep(remaining.min(std::time::Duration::from_millis(10)));
            }
            Err(err) => return Err(err),
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn verify_jailed_cgroup_empty_sync(
    _box_id: &BoxID,
    _timeout: std::time::Duration,
) -> BoxliteResult<()> {
    Ok(())
}

impl Drop for CleanupPayload {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        self.completed = true;

        // Hand off remaining uncompleted cleanup to a dedicated OS thread so we
        // neither block Tokio worker threads nor lose cleanup when a Tokio
        // runtime drops (OwnedTasks.closed drops spawned futures unpolled) or
        // when `cleanup().await` is cancelled mid-wait.
        let remaining = CleanupPayload {
            box_id: self.box_id.clone(),
            layout: self.layout.take(),
            target: self.target.take(),
            box_state: self.box_state.take(),
            resolved_image: self.resolved_image.take(),
            runner_epoch: self.runner_epoch,
            rootfs_initialized: self.rootfs_initialized,
            checkpoint_restore_spawned: self.checkpoint_restore_spawned,
            preserve_unstopped_vm_on_stop_failure: self.preserve_unstopped_vm_on_stop_failure,
            require_cgroup_empty_on_stop: self.require_cgroup_empty_on_stop,
            unstopped_pid: self.unstopped_pid,
            #[cfg(test)]
            cgroup_empty_verifier: self.cgroup_empty_verifier.take(),
            #[cfg(target_os = "linux")]
            bind_mount: self.bind_mount.take(),
            post_stop_drop: self.post_stop_drop.take(),
            pending_disk_publish: self.pending_disk_publish.take(),
            op_lock: self.op_lock.take(),
            runtime: self.runtime.take(),
            pending_rollback: self.pending_rollback.take(),
            last_error: self.last_error.take(),
            completed: true,
        };

        let slot = std::sync::Arc::new(std::sync::Mutex::new(Some(remaining)));
        let for_thread = std::sync::Arc::clone(&slot);
        let spawn_result = std::thread::Builder::new()
            .name("boxlite-cleanup".into())
            .spawn(move || {
                if let Some(payload) = for_thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    payload.run_blocking();
                }
            });

        if let Err(err) = spawn_result {
            tracing::warn!(
                box_id = %self.box_id,
                error = %err,
                "Failed to spawn boxlite-cleanup thread; falling back to inline blocking cleanup"
            );
            if let Some(payload) = slot.lock().unwrap_or_else(|e| e.into_inner()).take() {
                payload.run_blocking();
            }
        }
    }
}

impl CleanupGuard {
    pub fn new(runtime: SharedRuntimeImpl, box_id: BoxID) -> Self {
        Self {
            runtime,
            box_id,
            layout: None,
            runner_epoch: None,
            vm: None,
            #[cfg(test)]
            test_handler: None,
            box_state: None,
            resolved_image: None,
            op_lock: None,
            #[cfg(target_os = "linux")]
            bind_mount: None,
            #[cfg(test)]
            post_stop_drop: None,
            pending_disk_publish: None,
            rootfs_initialized: false,
            armed: true,
            checkpoint_restore_spawned: false,
            preserve_unstopped_vm_on_stop_failure: false,
            require_cgroup_empty_on_stop: false,
            unstopped_pid: None,
            #[cfg(test)]
            cgroup_empty_verifier: None,
            checkpoint_disks: None,
            last_error: None,
        }
    }

    /// Capture the error that caused init to fail.
    ///
    /// Call this immediately before propagating the error out of the init
    /// pipeline. Stores `err.to_string()` so we don't need `Clone` on
    /// `BoxliteError`.
    pub fn set_last_error(&mut self, err: &BoxliteError) {
        self.last_error = Some(err.to_string());
    }

    /// Register layout for cleanup on failure.
    pub fn set_layout(&mut self, layout: BoxFilesystemLayout) {
        self.layout = Some(layout);
    }

    /// Register the VM for cleanup on failure.
    pub fn set_vm(&mut self, vm: VmHandle) {
        self.vm = Some(vm);
    }

    /// Record that the single-use DB restore latch has been committed.
    pub fn mark_checkpoint_restore_spawned(&mut self) {
        self.checkpoint_restore_spawned = true;
    }

    pub(crate) fn is_checkpoint_restore_spawned(&self) -> bool {
        self.checkpoint_restore_spawned
    }

    /// Preserve an unstopped VM's PID and `Paused` state when rollback stop
    /// fails, without enabling formal checkpoint directory cleanup.
    pub fn mark_preserve_unstopped_vm_on_stop_failure(&mut self) {
        self.preserve_unstopped_vm_on_stop_failure = true;
    }

    /// Require generic rollback (`Drop` / `cleanup()`) to verify the jailed
    /// restore cgroup is empty before reporting `stopped = true`.
    pub fn mark_require_cgroup_empty_on_stop(&mut self) {
        self.require_cgroup_empty_on_stop = true;
    }

    /// Inject a deterministic cgroup-empty verifier for rollback unit tests.
    #[cfg(test)]
    pub fn set_cgroup_empty_verifier_for_test<F>(&mut self, verifier: F)
    where
        F: Fn(&BoxID, std::time::Duration) -> BoxliteResult<()> + Send + Sync + 'static,
    {
        self.cgroup_empty_verifier = Some(std::sync::Arc::new(verifier));
    }

    /// Record the spawned restore shim PID synchronously so rollback preserves
    /// `Paused + Some(pid)` even if `shim.pid` is missing or corrupt.
    pub fn record_unstopped_restore_pid(&mut self, pid: u32) {
        self.unstopped_pid = Some(pid);
    }

    /// Clear unstopped-VM isolation once a restore VM has been confirmed stopped.
    pub fn clear_preserve_unstopped_vm_on_stop_failure(&mut self) {
        self.preserve_unstopped_vm_on_stop_failure = false;
        self.require_cgroup_empty_on_stop = false;
        self.unstopped_pid = None;
    }

    /// Register the owning box's cached state so cleanup can sync `Failed` after DB save.
    pub fn set_box_state(
        &mut self,
        state: std::sync::Arc<parking_lot::RwLock<crate::runtime::types::BoxState>>,
    ) {
        self.box_state = Some(state);
    }

    /// Transfer ownership of the box's exclusive lifecycle lock into this guard
    /// so rollback retains it until stop, cgroup reap, and `Failed` persistence
    /// complete.
    pub fn set_operation_lock(&mut self, lock: crate::lock::OwnedLockGuard) {
        self.op_lock = Some(lock);
    }

    /// Take the transferred lifecycle lock back on a successful start or adoption.
    pub fn take_operation_lock(&mut self) -> Option<crate::lock::OwnedLockGuard> {
        self.op_lock.take()
    }

    /// Record the resolved image provenance created for a fresh rootfs disk so
    /// cleanup preserves it when a later initialization stage fails.
    pub fn set_resolved_image(&mut self, resolved_image: Option<crate::images::ResolvedImage>) {
        self.resolved_image = resolved_image;
    }

    /// Record that a fresh container rootfs disk was created and atomically
    /// published so Drop preserves that evidence when a later stage fails.
    pub fn mark_rootfs_initialized(&mut self) {
        self.rootfs_initialized = true;
    }

    /// The VM this start created, while the guard still holds rollback authority.
    pub fn vm(&self) -> Option<&VmHandle> {
        self.vm.as_ref()
    }

    pub(super) fn spawn_journal(&self) -> BoxliteResult<Option<SpawnJournal>> {
        let Some(epoch) = self.runner_epoch else {
            return Ok(None);
        };
        let state = self
            .box_state
            .clone()
            .ok_or_else(|| BoxliteError::InvalidState("missing Runner lifecycle state".into()))?;
        Ok(Some(SpawnJournal {
            attempt: Default::default(),
            runtime: self.runtime.clone(),
            state,
            epoch,
        }))
    }

    /// Reclaim the registered VM after a failed attempt was confirmed stopped.
    pub fn take_vm(&mut self) -> Option<VmHandle> {
        self.vm.take()
    }

    /// Attach a Linux bind-mount handle so rollback unmounts it in the
    /// blocking cleanup tail after VM stop and before `op_lock` release.
    #[cfg(target_os = "linux")]
    pub fn set_bind_mount(&mut self, bind_mount: BindMountHandle) {
        self.bind_mount = Some(bind_mount);
    }

    /// Take the Linux bind-mount handle when committing `BuiltBox` into `LiveState`.
    #[cfg(target_os = "linux")]
    pub fn take_bind_mount(&mut self) -> Option<BindMountHandle> {
        self.bind_mount.take()
    }

    /// Attach a resource that must be dropped strictly after VM stop / `Failed`
    /// persistence and before `op_lock` release, even on direct `Drop` cancellation.
    #[cfg(test)]
    pub fn set_post_stop_resource<R: Send + 'static>(&mut self, resource: R) {
        self.post_stop_drop = Some(Box::new(resource));
    }

    /// Record an in-flight blocking disk publish task so rollback waits for it
    /// to exit before releasing `op_lock`.
    pub(crate) fn set_pending_disk_publish(&mut self, waiter: DiskPublishWaiter) {
        self.pending_disk_publish = Some(waiter);
    }

    /// Clear the in-flight disk publish waiter after the blocking task finishes.
    pub(crate) fn clear_pending_disk_publish(&mut self) {
        self.pending_disk_publish = None;
    }

    /// Register a test-only `VmmHandler` mock for barrier/cancellation unit tests.
    #[cfg(test)]
    pub fn set_handler(&mut self, handler: Box<dyn crate::vmm::controller::VmmHandler>) {
        self.test_handler = Some(std::sync::Arc::new(std::sync::Mutex::new(handler)));
    }

    /// Get the PID of the VM subprocess, if one is registered.
    pub fn vm_pid(&self) -> Option<u32> {
        self.vm.as_ref().map(VmHandle::pid)
    }

    /// Take ownership of this guard, leaving a disarmed guard in its place.
    pub fn take(&mut self) -> Self {
        let mut replacement = Self::new(self.runtime.clone(), self.box_id.clone());
        replacement.disarm();
        std::mem::replace(self, replacement)
    }

    /// Disarm the guard (call on success or adoption).
    ///
    /// After disarming, neither [`Self::cleanup`] nor `Drop` will perform cleanup.
    /// Any transferred `op_lock` remains attached to the guard until
    /// [`Self::take_operation_lock`] or `Drop`, so adoption of a `Running` box
    /// retains exclusive lifecycle admission through commit.
    pub fn disarm(&mut self) {
        self.armed = false;
    }

    fn take_payload(&mut self) -> Option<CleanupPayload> {
        if !self.armed {
            return None;
        }
        self.armed = false;
        let target = {
            #[cfg(test)]
            {
                self.vm
                    .take()
                    .map(RollbackTarget::Vm)
                    .or_else(|| self.test_handler.take().map(RollbackTarget::Handler))
            }
            #[cfg(not(test))]
            {
                self.vm.take().map(RollbackTarget::Vm)
            }
        };
        Some(CleanupPayload {
            box_id: self.box_id.clone(),
            layout: self.layout.take(),
            target,
            box_state: self.box_state.take(),
            resolved_image: self.resolved_image.take(),
            runner_epoch: self.runner_epoch,
            rootfs_initialized: self.rootfs_initialized,
            checkpoint_restore_spawned: self.checkpoint_restore_spawned,
            preserve_unstopped_vm_on_stop_failure: self.preserve_unstopped_vm_on_stop_failure,
            require_cgroup_empty_on_stop: self.require_cgroup_empty_on_stop,
            unstopped_pid: self.unstopped_pid,
            #[cfg(test)]
            cgroup_empty_verifier: self.cgroup_empty_verifier.take(),
            #[cfg(target_os = "linux")]
            bind_mount: self.bind_mount.take(),
            #[cfg(test)]
            post_stop_drop: self.post_stop_drop.take(),
            #[cfg(not(test))]
            post_stop_drop: None,
            pending_disk_publish: self.pending_disk_publish.take(),
            op_lock: self.op_lock.take(),
            runtime: Some(self.runtime.clone()),
            pending_rollback: Some(self.runtime.begin_rollback()),
            last_error: self.last_error.take(),
            completed: false,
        })
    }

    /// Run asynchronous cleanup if the guard is still armed.
    ///
    /// Disarms the guard before running so subsequent calls or `Drop` are no-ops.
    /// Preferred over `Drop` on explicit error paths so cleanup completes before
    /// returning to the caller without blocking Tokio worker threads. Returns any
    /// transferred `op_lock` so the caller can drop remaining context resources
    /// (such as bind mounts and disks) before releasing the per-box lock. If the
    /// returned future is cancelled mid-wait, [`CleanupPayload::drop`] finishes
    /// cleanup on a dedicated OS thread.
    #[cfg(test)]
    pub async fn cleanup(&mut self) -> Option<crate::lock::OwnedLockGuard> {
        if let Some(payload) = self.take_payload() {
            payload.run_async(true).await
        } else {
            None
        }
    }

    /// Run asynchronous cleanup with owned `resources` that must be dropped
    /// strictly after VM stop / `Failed` persistence and strictly before
    /// releasing `op_lock`.
    ///
    /// Unlike [`Self::cleanup`], `op_lock` is dropped inside the blocking
    /// cleanup tail rather than returned across `.await`, so cancelling this
    /// future after `spawn_blocking` finishes cannot drop `op_lock` ahead of
    /// `resources`. When the guard is already disarmed (such as Running
    /// adoption holding `op_lock`), `resources` are still dropped before
    /// releasing any attached `op_lock`.
    pub(crate) async fn cleanup_with_resources<R: Send + 'static>(&mut self, resources: R) {
        if let Some(mut payload) = self.take_payload() {
            let existing = payload.post_stop_drop.take();
            payload.post_stop_drop = Some(Box::new((existing, resources)));
            let _ = payload.run_async(false).await;
        } else {
            let op_lock = self.take_operation_lock();
            #[cfg(target_os = "linux")]
            drop(self.bind_mount.take());
            #[cfg(test)]
            drop(self.post_stop_drop.take());
            drop(resources);
            drop(op_lock);
        }
    }
}

impl Drop for CleanupGuard {
    fn drop(&mut self) {
        let Some(payload) = self.take_payload() else {
            return;
        };

        // Never run std::thread::sleep or synchronous SQLite I/O on a Tokio
        // worker thread: offload to the current runtime when present, and run
        // synchronously outside Tokio (where `payload` already owns `op_lock`
        // and never re-acquires any lock). If the Tokio runtime is shutting down
        // and drops the spawned future without polling it, `CleanupPayload::drop`
        // offloads to a dedicated OS thread so cleanup still completes.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            match handle.runtime_flavor() {
                // On a current_thread runtime, `block_on` returning leaves the
                // runtime alive without polling spawned async tasks, which would
                // strand background rollback indefinitely. Offload to the blocking
                // pool so cleanup still completes without further `block_on`.
                tokio::runtime::RuntimeFlavor::CurrentThread => {
                    handle.spawn_blocking(move || payload.run_blocking());
                }
                _ => {
                    handle.spawn(async move {
                        let _ = payload.run_async(false).await;
                    });
                }
            }
        } else {
            payload.run_blocking();
        }
    }
}

/// Base ext4 disk metadata when per-box COW disk creation is deferred until
/// `VmmSpawnTask` checks for a matching app-level snapshot template.
#[derive(Debug, Clone)]
pub struct ContainerBaseDisk {
    pub base_disk_path: PathBuf,
    pub disk_virtual_size: u64,
    pub image_manifest_digest: String,
    pub resolved_image: Option<crate::images::ResolvedImage>,
    /// Unmerged OCI image config (before per-box `options.env` and container
    /// overrides) used to compute the app snapshot template key matching
    /// `app_snapshot_prepare`.
    pub template_image_config: ContainerImageConfig,
}

/// Initialization pipeline context.
///
/// Contains all inputs and outputs for pipeline tasks.
/// Tasks read from config/runtime and write to Option fields.
pub struct InitPipelineContext {
    pub outbound_policy: Option<crate::runtime::options::OutboundNetworkConfig>,
    pub config: BoxConfig,
    pub runtime: SharedRuntimeImpl,
    pub reuse_rootfs: bool,
    /// Whether `GuestInitTask` should auto-start the container during Bootstrap.
    pub auto_start: bool,
    /// Whether this box has never reached `Running` (`state.started_at.is_none()`).
    pub never_started: bool,
    /// Whether `box_state.disk_size_gb` is set (triggers idempotent `resize2fs` on boot).
    pub persisted_disk_resized: bool,
    /// Skip waiting for guest ready signal (for reattach to running box).
    pub skip_guest_wait: bool,
    /// Skip waiting on `ready.sock` in `GuestConnectTask` because `VmmSpawnTask`
    /// already confirmed readiness on an app-level snapshot restore.
    pub skip_ready_wait: bool,
    /// Skip `Guest.Bootstrap` in `GuestInitTask` because the VM restored from
    /// an already-bootstrapped app-level snapshot template.
    pub skip_guest_init: bool,
    /// Restored container ID overriding `config.container.id` for app-level
    /// snapshot boxes and their reattached handles.
    pub app_snapshot_container_id: Option<crate::runtime::types::ContainerID>,
    /// Skip app-level snapshot lookup/fast-restore (used by explicit prepare builder boxes).
    pub skip_app_snapshot: bool,
    pub verified_shim: Option<crate::util::PidRecord>,
    /// Restore from box-staged memory checkpoint artifacts instead of cold booting.
    pub checkpoint_restore: bool,
    /// Expected presence of `checkpoint/guest-rootfs.ext4` for a pending
    /// restore (`None` for legacy rows defaults to expecting the file).
    pub checkpoint_restore_guest_rootfs: Option<bool>,

    pub layout: Option<BoxFilesystemLayout>,
    pub boot_assets: Option<PreparedBootAssets>,
    pub container_image_config: Option<ContainerImageConfig>,
    /// Set by the container-rootfs task when this build made a new disk from a
    /// registry image. Absent on a restart, which reuses the disk, and when the
    /// box booted from a rootfs path.
    pub resolved_image: Option<crate::images::ResolvedImage>,
    /// The build the box's existing disk was made from, as recorded when it was
    /// built. Read by a restart, which keeps that disk and so has to take the
    /// image config from the same build. `None` for a box that has never built
    /// a disk from a registry image, and for one older than the record.
    pub built_from: Option<crate::images::ResolvedImage>,
    pub container_disk: Option<Disk>,
    /// Populated by `ContainerRootfsTask` when per-box COW disk creation is
    /// deferred to `VmmSpawnTask` for app-level snapshot lookup.
    pub container_base_disk: Option<ContainerBaseDisk>,
    pub guest_disk: Option<Disk>,
    pub volume_mgr: Option<GuestVolumeManager>,
    pub rootfs_init: Option<ContainerRootfsInitConfig>,
    pub container_mounts: Option<Vec<ContainerMount>>,
    /// The effective directory declarations of a new VM, read under the
    /// lifecycle admission of its start.
    pub declared: Option<crate::db::Mounts>,
    /// The mounts a new VM confirmed at start, published with its live state.
    pub confirmed: std::collections::BTreeMap<String, crate::litebox::mounts::MountProgress>,
    /// Bound before VM start and consumed by the guest-connect task.
    pub ready_listener: Option<tokio::net::UnixListener>,
    pub guest_session: Option<GuestSession>,
    /// The box's one network backend (set by vmm_spawn on first start/restart, or
    /// by vmm_attach on reattach; moved into LiveState for runtime control).
    pub network_backend: Option<Box<dyn crate::net::NetworkBackend>>,
    /// Concrete bindings confirmed by the port-publication stage. This remains
    /// `None` when a running legacy shim cannot expose its listener state or
    /// when best-effort reattachment reconciliation fails.
    pub published_ports: Option<LivePublishedPorts>,
    /// MITM CA cert PEM (set by vmm_spawn, read by guest_init for Container.Init gRPC).
    pub ca_cert_pem: Option<String>,

    // Rust drops struct fields in declaration order. Keeping `guard` after
    // `runtime` and `cancel_handoff` after `guard` ensures `InitPipelineContext`
    // drops `runtime` first, then `guard` arms `CleanupPayload`'s
    // `PendingRollbackGuard`, and finally `cancel_handoff` releases any
    // cancellation handoff `PendingRollbackGuard` without a zero-count gap.
    pub guard: CleanupGuard,
    pub(crate) cancel_handoff:
        std::sync::Arc<parking_lot::Mutex<Option<crate::runtime::rt_impl::PendingRollbackGuard>>>,
}

impl InitPipelineContext {
    pub fn new(
        config: BoxConfig,
        runtime: SharedRuntimeImpl,
        reuse_rootfs: bool,
        skip_guest_wait: bool,
        built_from: Option<crate::images::ResolvedImage>,
    ) -> Self {
        let guard = CleanupGuard::new(runtime.clone(), config.id.clone());
        Self {
            outbound_policy: None,
            config,
            runtime,
            reuse_rootfs,
            auto_start: false,
            never_started: false,
            persisted_disk_resized: false,
            skip_guest_wait,
            skip_ready_wait: false,
            skip_guest_init: false,
            app_snapshot_container_id: None,
            skip_app_snapshot: false,
            verified_shim: None,
            checkpoint_restore: false,
            checkpoint_restore_guest_rootfs: None,
            layout: None,
            boot_assets: None,
            container_image_config: None,
            resolved_image: None,
            built_from,
            container_disk: None,
            container_base_disk: None,
            guest_disk: None,
            volume_mgr: None,
            rootfs_init: None,
            container_mounts: None,
            declared: None,
            confirmed: std::collections::BTreeMap::new(),
            ready_listener: None,
            guest_session: None,
            network_backend: None,
            published_ports: None,
            ca_cert_pem: None,
            guard,
            cancel_handoff: std::sync::Arc::new(parking_lot::Mutex::new(None)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::options::VolumeSpec;

    mod rollback;

    #[test]
    fn resolve_volume_gets_owner_uid() {
        let tmp = tempfile::tempdir().unwrap();
        let volumes = vec![VolumeSpec {
            managed_volume: None,
            host_path: tmp.path().to_str().unwrap().to_string(),
            guest_path: "/data".to_string(),
            read_only: false,
            ..Default::default()
        }];
        let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(
            crate::runtime::options::BoxliteOptions {
                home_dir: tmp.path().to_path_buf(),
                ..Default::default()
            },
        )
        .unwrap();

        let resolved = resolve_user_volumes(&volumes, &[], &runtime.local_volume_store).unwrap();
        assert_eq!(resolved.len(), 1);

        // owner_uid should be the current user's UID
        use std::os::unix::fs::MetadataExt;
        let expected_uid = std::fs::metadata(tmp.path()).unwrap().uid();
        let expected_gid = std::fs::metadata(tmp.path()).unwrap().gid();

        assert_eq!(resolved[0].owner_uid, expected_uid);
        assert_eq!(resolved[0].owner_gid, expected_gid);
        assert_eq!(resolved[0].tag, "uservol0");
        assert!(matches!(resolved[0].kind, ResolvedShareKind::Directory));
    }

    #[test]
    fn resolve_volume_nonexistent_path_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(
            crate::runtime::options::BoxliteOptions {
                home_dir: tmp.path().to_path_buf(),
                ..Default::default()
            },
        )
        .unwrap();
        let volumes = vec![VolumeSpec::bind_mount("/nonexistent/path/12345", "/data")];

        let result = resolve_user_volumes(&volumes, &[], &runtime.local_volume_store);
        assert!(result.is_err());
    }

    #[test]
    fn resolve_typed_bind_directory_uses_host_resolution() {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(
            crate::runtime::options::BoxliteOptions {
                home_dir: tmp.path().to_path_buf(),
                ..Default::default()
            },
        )
        .unwrap();
        let mount = crate::runtime::options::MountSpec {
            read_only: true,
            ..crate::runtime::options::MountSpec::bind_mount(
                tmp.path().to_string_lossy().to_string(),
                "/data",
            )
        };

        let resolved = resolve_user_volumes(&[], &[mount], &runtime.local_volume_store).unwrap();
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].host_path, tmp.path().canonicalize().unwrap());
        assert_eq!(resolved[0].guest_path, "/data");
        assert!(resolved[0].read_only);
        assert_eq!(resolved[0].tag, "uservol0");
        assert!(matches!(resolved[0].kind, ResolvedShareKind::Directory));
    }

    #[test]
    fn resolve_typed_bind_single_file_preserves_file_name() {
        let tmp = tempfile::tempdir().unwrap();
        let file_path = tmp.path().join("app.conf");
        std::fs::write(&file_path, b"key=value\n").unwrap();
        let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(
            crate::runtime::options::BoxliteOptions {
                home_dir: tmp.path().to_path_buf(),
                ..Default::default()
            },
        )
        .unwrap();
        let mount = crate::runtime::options::MountSpec::bind_mount(
            file_path.to_string_lossy().to_string(),
            "/etc/app.conf",
        );

        let resolved = resolve_user_volumes(&[], &[mount], &runtime.local_volume_store).unwrap();
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].host_path, file_path.canonicalize().unwrap());
        assert_eq!(resolved[0].guest_path, "/etc/app.conf");
        assert_eq!(resolved[0].tag, "uservol0");
        assert!(matches!(
            resolved[0].kind,
            ResolvedShareKind::SingleFile { ref file_name } if file_name == "app.conf"
        ));
    }

    #[test]
    fn resolve_managed_volume_uses_the_local_store() {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(
            crate::runtime::options::BoxliteOptions {
                home_dir: tmp.path().to_path_buf(),
                ..Default::default()
            },
        )
        .unwrap();
        let volume = runtime.local_volume_store.create(Some("my-data")).unwrap();
        let options = crate::runtime::options::BoxOptions {
            volumes: vec![VolumeSpec::managed_volume(&volume.id, "/data")],
            ..Default::default()
        };

        let resolved = resolve_user_volumes(
            &options.volumes,
            &options.mounts,
            &runtime.local_volume_store,
        )
        .expect("resolve a managed volume through the local store");
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].guest_path, "/data");
        let expected = runtime
            .layout
            .volumes_dir()
            .canonicalize()
            .unwrap()
            .join(&volume.id)
            .join("_data");
        assert_eq!(resolved[0].host_path, expected);
        assert!(matches!(
            resolved[0].kind,
            ResolvedShareKind::ManagedDirectory
        ));
    }

    #[test]
    fn resolve_typed_mount_subdirectory_records_the_payload_kind() {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(
            crate::runtime::options::BoxliteOptions {
                home_dir: tmp.path().to_path_buf(),
                ..Default::default()
            },
        )
        .unwrap();
        let volume = runtime
            .local_volume_store
            .create(Some("workspace"))
            .unwrap();
        std::fs::create_dir_all(
            runtime
                .layout
                .volumes_dir()
                .join(&volume.id)
                .join("_data")
                .join("team/backend"),
        )
        .unwrap();
        let mount = crate::runtime::options::MountSpec {
            sub_path: Some("team/backend".to_string()),
            ..crate::runtime::options::MountSpec::volume_mount(&volume.id, "/workspace")
        };

        let resolved = resolve_user_volumes(&[], &[mount], &runtime.local_volume_store).unwrap();
        assert!(matches!(
            resolved[0].kind,
            ResolvedShareKind::ManagedSubDirectory { ref sub_path }
                if sub_path == "team/backend"
        ));
    }

    #[test]
    fn resolve_typed_mount_subdirectory_uses_the_selected_directory_owner() {
        use std::os::unix::fs::MetadataExt;

        let tmp = tempfile::tempdir().unwrap();
        let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(
            crate::runtime::options::BoxliteOptions {
                home_dir: tmp.path().to_path_buf(),
                ..Default::default()
            },
        )
        .unwrap();
        let volume = runtime
            .local_volume_store
            .create(Some("workspace"))
            .unwrap();
        let payload = runtime.layout.volumes_dir().join(&volume.id).join("_data");
        let subdirectory = payload.join("team/backend");
        std::fs::create_dir_all(&subdirectory).unwrap();
        let mount = crate::runtime::options::MountSpec {
            sub_path: Some("team/backend".to_string()),
            ..crate::runtime::options::MountSpec::volume_mount(&volume.id, "/workspace")
        };

        let resolved = resolve_user_volumes(
            &[],
            std::slice::from_ref(&mount),
            &runtime.local_volume_store,
        )
        .unwrap();
        assert_eq!(
            managed_owner_path(&resolved[0].kind, &resolved[0].host_path),
            subdirectory.canonicalize().unwrap()
        );
        assert_eq!(
            resolved[0].owner_gid,
            std::fs::metadata(&subdirectory).unwrap().gid()
        );

        let whole = crate::runtime::options::MountSpec {
            sub_path: None,
            ..mount
        };
        let resolved = resolve_user_volumes(&[], &[whole], &runtime.local_volume_store).unwrap();
        assert_eq!(
            managed_owner_path(&resolved[0].kind, &resolved[0].host_path),
            payload.canonicalize().unwrap()
        );
        assert_eq!(
            resolved[0].owner_gid,
            std::fs::metadata(payload).unwrap().gid()
        );
    }

    #[test]
    fn resolve_single_file_volume_records_source_and_name() {
        let tmp = tempfile::tempdir().unwrap();
        let file_path = tmp.path().join("app.conf");
        std::fs::write(&file_path, "key=value\n").unwrap();

        let volumes = vec![VolumeSpec {
            managed_volume: None,
            host_path: file_path.to_str().unwrap().to_string(),
            guest_path: "/etc/app.conf".to_string(),
            read_only: true,
            ..Default::default()
        }];
        let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(
            crate::runtime::options::BoxliteOptions {
                home_dir: tmp.path().to_path_buf(),
                ..Default::default()
            },
        )
        .unwrap();

        let resolved = resolve_user_volumes(&volumes, &[], &runtime.local_volume_store).unwrap();
        assert_eq!(resolved.len(), 1);
        // Keeps the file's own path (staged into a share dir later) plus its name.
        assert_eq!(resolved[0].host_path, file_path.canonicalize().unwrap());
        assert!(matches!(
            resolved[0].kind,
            ResolvedShareKind::SingleFile { ref file_name } if file_name == "app.conf"
        ));
        assert_eq!(resolved[0].guest_path, "/etc/app.conf");
    }

    /// Reverting Drop to call `remove_box` (the pre-fix behavior) flips this red:
    /// `update_box` would return `NotFound` because the row was deleted.
    #[test]
    fn cleanup_guard_drop_persists_failed_state_and_keeps_record() {
        use crate::litebox::config::{BoxConfig, ContainerRuntimeConfig};
        use crate::runtime::id::BoxID;
        use crate::runtime::options::{BoxOptions, BoxliteOptions, RootfsSpec};
        use crate::runtime::rt_impl::RuntimeImpl;
        use crate::runtime::types::{BoxState, BoxStatus, ContainerID};
        use crate::vmm::VmmKind;
        use boxlite_test_utils::home::PerTestBoxHome;
        use chrono::Utc;
        use std::path::PathBuf;

        let home = PerTestBoxHome::isolated_in("/tmp");
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: home.path.clone(),
            image_registries: vec![],
            ..Default::default()
        })
        .expect("create runtime");

        let box_id = BoxID::parse("01HJK4TNRPQSXYZ8WM6NCVT9CG1").unwrap();
        let config = BoxConfig {
            id: box_id.clone(),
            name: None,
            created_at: Utc::now(),
            container: ContainerRuntimeConfig {
                id: ContainerID::new(),
            },
            options: BoxOptions {
                rootfs: RootfsSpec::Image("test:latest".to_string()),
                ..Default::default()
            },
            engine_kind: VmmKind::Libkrun,
            box_home: PathBuf::from("/tmp/box"),
        };
        runtime
            .box_manager
            .add_box(&config, &BoxState::new())
            .expect("seed Configured box");

        // Capture the Display string from production's BoxliteError so the
        // assertion below is on data routed through production code, not on
        // a literal the test body invented.
        let err =
            BoxliteError::Engine("Box CL84LvGx7RBE failed to start: timeout after 30s".to_string());
        let err_display = err.to_string();

        {
            let mut guard = CleanupGuard::new(runtime.clone(), box_id.clone());
            guard.set_last_error(&err);
            // Drop fires here: armed=true by default.
        }

        // Assertion 1: record was NOT deleted (the original bug).
        assert!(
            runtime.box_manager.has_box(&box_id).unwrap(),
            "CleanupGuard::drop must preserve the box record"
        );

        // Assertion 2: state is Failed (production transitioned it).
        let persisted = runtime.box_manager.update_box(&box_id).unwrap();
        assert_eq!(persisted.status, BoxStatus::Failed);

        // Assertion 3: error_reason carries the BoxliteError's Display string,
        // having round-tripped through set_last_error -> Drop -> mark_failed ->
        // save_box -> load_state.
        let reason = persisted
            .error_reason
            .as_deref()
            .expect("error_reason populated by Drop");
        assert!(
            reason.contains(&err_display),
            "error_reason should round-trip BoxliteError::Display; got {reason:?}"
        );
        assert_eq!(persisted.runner_launch, None);
        use crate::litebox::RunnerLaunch::*;
        let cached = std::sync::Arc::new(parking_lot::RwLock::new(persisted));
        for (epoch, expected) in [(2, NotSpawned(2)), (3, Failed(3)), (4, Failed(4))] {
            let mut guard = CleanupGuard::new(runtime.clone(), box_id.clone());
            guard.runner_epoch = Some(epoch);
            guard.set_box_state(cached.clone());
            if epoch >= 3 {
                let journal = guard.spawn_journal().unwrap().unwrap();
                journal.prewrite(box_id.as_str()).unwrap();
                assert_eq!(cached.read().runner_launch, Some(Spawning(epoch)));
                // Only one confirmed fallback within the same build may
                // reuse the marker. Reconstructing a journal is not enough.
                assert!(
                    guard
                        .spawn_journal()
                        .unwrap()
                        .unwrap()
                        .prewrite(box_id.as_str())
                        .is_err()
                );
                if epoch == 3 {
                    journal.allow_cold_fallback();
                    journal.clone().prewrite(box_id.as_str()).unwrap();
                    journal.allow_cold_fallback();
                }
                assert!(journal.prewrite(box_id.as_str()).is_err());
                if epoch == 4 {
                    let mut running = cached.read().clone();
                    running.set_status(BoxStatus::Running);
                    running.set_pid(Some(123));
                    running.mark_started();
                    runtime.box_manager.save_box(&box_id, &running).unwrap();
                }
            }
            drop(guard);
            assert_eq!(cached.read().runner_launch, Some(expected));
            let persisted = runtime.box_manager.update_box(&box_id).unwrap();
            assert_eq!(persisted.runner_launch, Some(expected));
            assert_eq!(persisted.status, BoxStatus::Failed);
        }
    }

    #[tokio::test]
    async fn runner_cold_fallback_requires_a_retired_restore_attempt() {
        use crate::runtime::types::ContainerID;

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(crate::BoxliteOptions {
            home_dir: dir.path().into(),
            ..Default::default()
        })
        .unwrap();
        let bx = runtime
            .create(crate::BoxOptions::default(), None)
            .await
            .unwrap();
        let id = bx.id();
        let journal = SpawnJournal {
            attempt: Default::default(),
            state: Default::default(),
            epoch: 2,
            runtime: runtime.clone(),
        };
        journal.prewrite(id.as_str()).unwrap();
        runtime
            .box_manager
            .record_app_restore_launch(id, &ContainerID::new(), None)
            .unwrap();
        journal.allow_cold_fallback();
        assert!(journal.prewrite(id.as_str()).is_err());
        runtime.box_manager.clear_app_restore_launch(id).unwrap();
        // A rejected fallback can't be retried after ambient state changes.
        assert!(journal.prewrite(id.as_str()).is_err());
    }

    #[test]
    fn runner_launch_rejects_spawn_before_running_the_child() {
        use crate::runtime::advanced_options::SecurityOptions;
        use crate::runtime::layout::{BoxFilesystemLayout, FsLayoutConfig};
        use crate::runtime::rt_impl::RuntimeImpl;
        use crate::vmm::controller::ShimSpawner;
        let dir = tempfile::tempdir().unwrap();
        let runtime = RuntimeImpl::new_for_test(crate::BoxliteOptions {
            home_dir: dir.path().join("runtime"),
            ..Default::default()
        })
        .unwrap();
        let layout = BoxFilesystemLayout::new(
            dir.path().to_owned(),
            FsLayoutConfig::without_bind_mount(),
            false,
        );
        let mut opts = crate::BoxOptions::default();
        opts.advanced.security = SecurityOptions::disabled();
        let journal = SpawnJournal {
            attempt: Default::default(),
            runtime,
            state: Default::default(),
            epoch: 1,
        };
        // A missing row must reject the launch before the OS sees this
        // nonexistent executable. Otherwise the error would be a spawn error.
        let missing = dir.path().join("no-such-shim");
        let mut spawner = ShimSpawner::new(&missing, &layout, "missing12345", &opts);
        spawner.journal = Some(&journal);
        assert!(
            matches!(spawner.spawn("", true), Err(BoxliteError::InvalidState(message))
            if message == "unverified Runner epoch")
        );
        assert_eq!(journal.state.read().runner_launch, None);
    }

    #[test]
    fn resolve_cloud_compat_marker_through_the_cloud_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let cloud_root = tmp.path().join("cloud-root");
        std::fs::create_dir_all(cloud_root.join("team/backend")).unwrap();
        let volumes = vec![VolumeSpec::cloud_bind_mount(
            cloud_root.to_string_lossy().to_string(),
            "/data",
            "team/backend",
            false,
        )];
        let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(
            crate::runtime::options::BoxliteOptions {
                home_dir: tmp.path().to_path_buf(),
                ..Default::default()
            },
        )
        .unwrap();

        let resolved = resolve_user_volumes(&volumes, &[], &runtime.local_volume_store)
            .expect("a cloud compat marker is a cloud mount, not a local selector");
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].host_path, cloud_root);
        assert_eq!(resolved[0].guest_path, "/data");
        assert!(!resolved[0].read_only);
        assert!(resolved[0].create_missing);
        assert!(matches!(
            resolved[0].kind,
            ResolvedShareKind::ManagedSubDirectory { ref sub_path }
                if sub_path == "team/backend"
        ));
    }

    #[test]
    fn resolve_read_only_cloud_compat_marker_without_creation() {
        let tmp = tempfile::tempdir().unwrap();
        let cloud_root = tmp.path().join("cloud-root");
        std::fs::create_dir_all(cloud_root.join("team/backend")).unwrap();
        let volumes = vec![VolumeSpec::cloud_bind_mount(
            cloud_root.to_string_lossy().to_string(),
            "/data",
            "team/backend",
            true,
        )];
        let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(
            crate::runtime::options::BoxliteOptions {
                home_dir: tmp.path().to_path_buf(),
                ..Default::default()
            },
        )
        .unwrap();

        let resolved = resolve_user_volumes(&volumes, &[], &runtime.local_volume_store)
            .expect("resolve a read-only cloud compat marker");
        assert_eq!(resolved.len(), 1);
        assert!(resolved[0].read_only);
        assert!(!resolved[0].create_missing);
    }

    #[test]
    fn cloud_path_metadata_preserves_non_not_found_io_errors() {
        let error = cloud_path_metadata_bounded(
            Path::new("/mnt/cloud-forbidden"),
            Duration::from_millis(100),
            || Err::<std::fs::Metadata, _>(io::Error::from(io::ErrorKind::PermissionDenied)),
        )
        .expect_err("a permission failure is not a missing path");

        let message = error.to_string();
        assert!(message.contains("VOLUME_ROOT_INVALID"), "{message}");
        assert!(!message.contains("does not exist"), "{message}");
    }

    #[test]
    fn cloud_path_metadata_bounded_times_out_a_wedged_backend() {
        let error = cloud_path_metadata_bounded(
            Path::new("/mnt/wedged-cloud"),
            Duration::from_millis(10),
            || {
                thread::sleep(Duration::from_millis(50));
                Ok(())
            },
        )
        .expect_err("a timed-out cloud probe must fail");

        assert!(error.to_string().contains("VOLUME_PROBE_TIMEOUT"));
    }

    struct FailingStopHandler {
        pid: u32,
    }

    impl crate::vmm::controller::VmmHandler for FailingStopHandler {
        fn metrics(&self) -> BoxliteResult<crate::vmm::controller::VmmMetrics> {
            Ok(crate::vmm::controller::VmmMetrics::default())
        }

        fn stop(&mut self) -> BoxliteResult<()> {
            Err(BoxliteError::Engine("simulated stop failure".into()))
        }

        fn is_running(&self) -> bool {
            true
        }

        fn pid(&self) -> u32 {
            self.pid
        }
    }

    #[tokio::test]
    async fn app_snapshot_stop_failure_isolates_live_pid_without_deleting_templates() {
        use crate::litebox::config::{BoxConfig, ContainerRuntimeConfig};
        use crate::runtime::id::BoxID;
        use crate::runtime::options::{BoxOptions, BoxliteOptions, RootfsSpec};
        use crate::runtime::rt_impl::RuntimeImpl;
        use crate::runtime::types::{BoxState, BoxStatus, ContainerID};
        use crate::vmm::VmmKind;
        use boxlite_test_utils::home::PerTestBoxHome;
        use chrono::Utc;

        let home = PerTestBoxHome::isolated_in("/tmp");
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: home.path.clone(),
            image_registries: vec![],
            ..Default::default()
        })
        .expect("create runtime");

        let box_id = BoxID::parse("01HJK4TNRPQSXYZ8WM6NCVT9CG2").unwrap();
        let config = BoxConfig {
            id: box_id.clone(),
            name: None,
            created_at: Utc::now(),
            container: ContainerRuntimeConfig {
                id: ContainerID::new(),
            },
            options: BoxOptions {
                rootfs: RootfsSpec::Image("test:latest".to_string()),
                ..Default::default()
            },
            engine_kind: VmmKind::Libkrun,
            box_home: home.path.join("boxes").join(box_id.as_str()),
        };
        let mut initial_state = BoxState::new();
        initial_state.pending_memory_restore = true;
        runtime
            .box_manager
            .add_box(&config, &initial_state)
            .expect("seed box");

        let box_layout = runtime
            .layout
            .box_layout(box_id.as_str(), false)
            .expect("box layout");
        std::fs::create_dir_all(box_layout.checkpoint_dir()).unwrap();
        let checkpoint_marker = box_layout.checkpoint_dir().join("state");
        std::fs::write(&checkpoint_marker, b"keep-me").unwrap();

        let template_dir = runtime.layout.app_snapshots_dir().join("app-v1-shared");
        std::fs::create_dir_all(&template_dir).unwrap();
        let template_marker = template_dir.join("state");
        std::fs::write(&template_marker, b"shared-template").unwrap();

        let (mut child, _vm) =
            crate::vmm::controller::stand_in_shim(&box_layout, &box_id, VmmKind::Libkrun);
        let child_pid = child.id();

        let err = BoxliteError::Engine("app snapshot restore stop failed".into());
        let mut guard = CleanupGuard::new(runtime.clone(), box_id.clone());
        guard.set_layout(box_layout.clone());
        guard.set_handler(Box::new(FailingStopHandler { pid: child_pid }));
        guard.mark_preserve_unstopped_vm_on_stop_failure();
        guard.set_last_error(&err);
        assert!(!guard.is_checkpoint_restore_spawned());

        let _ = guard.cleanup().await;

        let persisted = runtime.box_manager.update_box(&box_id).unwrap();
        assert_eq!(persisted.status, BoxStatus::Paused);
        assert_eq!(persisted.pid, Some(child_pid));
        assert!(persisted.pending_memory_restore);
        assert!(
            persisted
                .error_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("app snapshot restore stop failed"))
        );
        assert!(checkpoint_marker.is_file());
        assert!(template_marker.is_file());
        assert!(box_layout.pid_file_path().is_file());

        let _ = child.kill();
        let _ = child.wait();
    }

    struct SucceedingStopHandler;

    impl crate::vmm::controller::VmmHandler for SucceedingStopHandler {
        fn metrics(&self) -> BoxliteResult<crate::vmm::controller::VmmMetrics> {
            Ok(crate::vmm::controller::VmmMetrics::default())
        }

        fn stop(&mut self) -> BoxliteResult<()> {
            Ok(())
        }

        fn is_running(&self) -> bool {
            false
        }

        fn pid(&self) -> u32 {
            0
        }
    }

    #[tokio::test]
    async fn unstopped_restore_pid_survives_missing_or_corrupt_pid_file_and_preserves_container_id()
    {
        use crate::litebox::config::{BoxConfig, ContainerRuntimeConfig};
        use crate::runtime::id::BoxIDMint;
        use crate::runtime::options::{BoxOptions, BoxliteOptions, RootfsSpec};
        use crate::runtime::rt_impl::RuntimeImpl;
        use crate::runtime::types::{BoxState, BoxStatus, ContainerID};
        use crate::vmm::VmmKind;
        use boxlite_test_utils::home::PerTestBoxHome;
        use chrono::Utc;

        let home = PerTestBoxHome::isolated_in("/tmp");
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: home.path.clone(),
            image_registries: vec![],
            ..Default::default()
        })
        .expect("create runtime");

        let seed_box = |cid: &ContainerID| {
            let box_id = BoxIDMint::mint();
            let layout = runtime
                .layout
                .box_layout(box_id.as_str(), false)
                .expect("box layout");
            layout.prepare().unwrap();
            let config = BoxConfig {
                id: box_id.clone(),
                name: None,
                created_at: Utc::now(),
                container: ContainerRuntimeConfig {
                    id: ContainerID::new(),
                },
                options: BoxOptions {
                    rootfs: RootfsSpec::Image("test:latest".to_string()),
                    ..Default::default()
                },
                engine_kind: VmmKind::Native,
                box_home: layout.root().to_path_buf(),
            };
            runtime
                .box_manager
                .add_box(&config, &BoxState::new())
                .expect("seed box");
            runtime
                .box_manager
                .set_container_id(&box_id, Some(cid))
                .expect("persist restored cid");
            (box_id, layout)
        };

        let restored_cid = ContainerID::new();

        // (a) Missing shim.pid + before_write cancellation (target = None)
        let (box_id_missing, layout_missing) = seed_box(&restored_cid);
        let disk_missing = layout_missing.disk_path();
        std::fs::write(&disk_missing, b"keep-disk").unwrap();
        let mut guard = CleanupGuard::new(runtime.clone(), box_id_missing.clone());
        guard.set_layout(layout_missing.clone());
        guard.mark_preserve_unstopped_vm_on_stop_failure();
        guard.record_unstopped_restore_pid(424242);
        guard.set_last_error(&BoxliteError::Engine("cancelled before handle".into()));
        let _ = guard.cleanup().await;

        let persisted = runtime.box_manager.update_box(&box_id_missing).unwrap();
        assert_eq!(persisted.status, BoxStatus::Paused);
        assert_eq!(persisted.pid, Some(424242));
        assert_eq!(persisted.container_id.as_ref(), Some(&restored_cid));
        assert!(disk_missing.is_file());

        // Simulated recovery keeps the persisted restored container_id.
        let mut recovered = persisted.clone();
        recovered.adopt_recovered_shim(424242);
        assert_eq!(recovered.status, BoxStatus::Running);
        assert_eq!(recovered.pid, Some(424242));
        assert_eq!(recovered.container_id.as_ref(), Some(&restored_cid));

        // (b) Corrupt shim.pid + recorded unstopped_pid (target = None)
        let (box_id_corrupt, layout_corrupt) = seed_box(&restored_cid);
        std::fs::write(layout_corrupt.pid_file_path(), b"not-a-valid-pid-record").unwrap();
        let mut guard_corrupt = CleanupGuard::new(runtime.clone(), box_id_corrupt.clone());
        guard_corrupt.set_layout(layout_corrupt);
        guard_corrupt.mark_preserve_unstopped_vm_on_stop_failure();
        guard_corrupt.record_unstopped_restore_pid(535353);
        guard_corrupt.set_last_error(&BoxliteError::Engine("stop failed corrupt pid".into()));
        let _ = guard_corrupt.cleanup().await;

        let persisted_corrupt = runtime.box_manager.update_box(&box_id_corrupt).unwrap();
        assert_eq!(persisted_corrupt.status, BoxStatus::Paused);
        assert_eq!(persisted_corrupt.pid, Some(535353));
        assert_eq!(persisted_corrupt.container_id.as_ref(), Some(&restored_cid));

        // (c) Confirmed stopped restore cleanup clears uncommitted container_id and marks Failed.
        let (box_id_stopped, layout_stopped) = seed_box(&restored_cid);
        let mut guard_stopped = CleanupGuard::new(runtime.clone(), box_id_stopped.clone());
        guard_stopped.set_layout(layout_stopped);
        guard_stopped.set_handler(Box::new(SucceedingStopHandler));
        guard_stopped.mark_preserve_unstopped_vm_on_stop_failure();
        guard_stopped.record_unstopped_restore_pid(646464);
        guard_stopped.set_last_error(&BoxliteError::Engine("guest init failed".into()));
        let _ = guard_stopped.cleanup().await;

        let persisted_stopped = runtime.box_manager.update_box(&box_id_stopped).unwrap();
        assert_eq!(persisted_stopped.status, BoxStatus::Failed);
        assert_eq!(persisted_stopped.container_id, None);
    }

    #[tokio::test]
    async fn jailed_app_restore_ready_cancel_keeps_paused_when_cgroup_not_empty() {
        use crate::litebox::config::{BoxConfig, ContainerRuntimeConfig};
        use crate::runtime::id::BoxIDMint;
        use crate::runtime::options::{BoxOptions, BoxliteOptions, RootfsSpec};
        use crate::runtime::rt_impl::RuntimeImpl;
        use crate::runtime::types::{BoxState, BoxStatus, ContainerID};
        use crate::vmm::VmmKind;
        use boxlite_test_utils::home::PerTestBoxHome;
        use chrono::Utc;

        let home = PerTestBoxHome::isolated_in("/tmp");
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: home.path.clone(),
            image_registries: vec![],
            ..Default::default()
        })
        .expect("create runtime");

        let seed = |cid: &ContainerID, img: &crate::images::ResolvedImage| {
            let box_id = BoxIDMint::mint();
            let layout = runtime
                .layout
                .box_layout(box_id.as_str(), false)
                .expect("box layout");
            layout.prepare().unwrap();
            let config = BoxConfig {
                id: box_id.clone(),
                name: None,
                created_at: Utc::now(),
                container: ContainerRuntimeConfig {
                    id: ContainerID::new(),
                },
                options: BoxOptions {
                    rootfs: RootfsSpec::Image("test:latest".to_string()),
                    ..Default::default()
                },
                engine_kind: VmmKind::Native,
                box_home: layout.root().to_path_buf(),
            };
            runtime
                .box_manager
                .add_box(&config, &BoxState::new())
                .expect("seed box");
            runtime
                .box_manager
                .record_app_restore_launch(&box_id, cid, Some(img))
                .expect("record restore launch");
            let (mut child, vm) =
                crate::vmm::controller::stand_in_shim(&layout, &box_id, VmmKind::Native);
            let child_pid = child.id();
            // Simulate outer launcher already exited while jailed descendants remain.
            let _ = child.kill();
            let _ = child.wait();
            (box_id, layout, vm, child_pid)
        };

        let restored_cid = ContainerID::new();
        let img = crate::images::ResolvedImage {
            manifest_digest:
                "sha256:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"
                    .to_string(),
            total_layer_size: 4096,
        };

        // Case 1: Generic rollback (cancelling wait_for_guest_ready) with non-empty cgroup
        // must fail closed to Paused + Some(pid) and preserve launch metadata.
        let (box_id_busy, layout_busy, vm_busy, pid_busy) = seed(&restored_cid, &img);
        let mut guard_busy = CleanupGuard::new(runtime.clone(), box_id_busy.clone());
        guard_busy.set_layout(layout_busy);
        guard_busy.set_vm(vm_busy);
        guard_busy.mark_preserve_unstopped_vm_on_stop_failure();
        guard_busy.mark_require_cgroup_empty_on_stop();
        guard_busy.record_unstopped_restore_pid(pid_busy);
        guard_busy.set_cgroup_empty_verifier_for_test(|_id, _timeout| {
            Err(BoxliteError::InvalidState("cgroup not empty".into()))
        });
        guard_busy.set_last_error(&BoxliteError::Engine("cancelled during ready wait".into()));
        let _ = guard_busy.cleanup().await;

        let state_busy = runtime.box_manager.update_box(&box_id_busy).unwrap();
        assert_eq!(
            state_busy.status,
            BoxStatus::Paused,
            "generic rollback of jailed app restore must keep Paused when cgroup is not empty"
        );
        assert_eq!(state_busy.pid, Some(pid_busy));
        assert!(state_busy.pending_app_restore);
        assert_eq!(state_busy.container_id.as_ref(), Some(&restored_cid));
        assert_eq!(state_busy.rootfs_initialized, Some(true));
        assert_eq!(state_busy.resolved_image.as_ref(), Some(&img));

        // Case 2: Generic rollback when cgroup verification succeeds allows Failed transition.
        let (box_id_empty, layout_empty, vm_empty, pid_empty) = seed(&restored_cid, &img);
        let mut guard_empty = CleanupGuard::new(runtime.clone(), box_id_empty.clone());
        guard_empty.set_layout(layout_empty);
        guard_empty.set_vm(vm_empty);
        guard_empty.mark_preserve_unstopped_vm_on_stop_failure();
        guard_empty.mark_require_cgroup_empty_on_stop();
        guard_empty.record_unstopped_restore_pid(pid_empty);
        guard_empty.set_cgroup_empty_verifier_for_test(|_id, _timeout| Ok(()));
        guard_empty.set_last_error(&BoxliteError::Engine("cancelled during ready wait".into()));
        let _ = guard_empty.cleanup().await;

        let state_empty = runtime.box_manager.update_box(&box_id_empty).unwrap();
        assert_eq!(state_empty.status, BoxStatus::Failed);
        assert!(!state_empty.pending_app_restore);
        assert_eq!(state_empty.container_id, None);
        assert_eq!(state_empty.rootfs_initialized, Some(false));
        assert_eq!(state_empty.resolved_image, None);
    }
}
