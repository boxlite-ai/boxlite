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
        let _source = boot_span!("volume.inspect_source").entered();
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
            let resolved_path = boot_span!("volume.canonicalize")
                .in_scope(|| host_path.canonicalize())
                .map_err(|e| {
                    BoxliteError::Config(format!(
                        "Failed to resolve volume path '{}': {}",
                        vol.host_path, e
                    ))
                })?;

            // A directory is shared as-is; a single file keeps its own path here and
            // is staged into a dedicated share dir later (see vmm_spawn), so virtio-fs
            // never exposes the file's host siblings.
            let (source_path, kind) = match classify_volume_share(&resolved_path) {
                Some(VolumeShare::Dir(dir)) => (dir, ResolvedShareKind::Directory),
                Some(VolumeShare::File(file_name)) => (
                    resolved_path.clone(),
                    ResolvedShareKind::SingleFile { file_name },
                ),
                None => {
                    return Err(BoxliteError::Config(format!(
                        "Volume host path is not a file or directory: {}",
                        vol.host_path
                    )));
                }
            };
            let owner_metadata = boot_span!("volume.owner")
                .in_scope(|| std::fs::metadata(&source_path))
                .map_err(|e| {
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
        let _source = boot_span!("volume.inspect_mount").entered();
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
pub struct CleanupGuard {
    runtime: SharedRuntimeImpl,
    box_id: BoxID,
    layout: Option<BoxFilesystemLayout>,
    pub(super) runner_epoch: Option<u64>,
    /// The VM this start created. Only a new VM is rolled back: an adopted
    /// `Running` box disarms the guard before it touches the existing VM.
    vm: Option<VmHandle>,
    box_state: Option<std::sync::Arc<parking_lot::RwLock<crate::runtime::types::BoxState>>>,
    resolved_image: Option<crate::images::ResolvedImage>,
    armed: bool,
    /// Captured cause for the eventual `Failed` state. Populated by the init
    /// pipeline caller via `set_last_error()` before the error propagates.
    /// `None` if Drop fires without an explicit cause — falls back to a
    /// generic placeholder in that case.
    last_error: Option<String>,
}

/// The caller holds lifecycle admission until the VM starts or cleanup
/// records a failure. Only the journaled start path supplies this writer.
pub(crate) struct SpawnJournal {
    runtime: SharedRuntimeImpl,
    state: std::sync::Arc<parking_lot::RwLock<crate::litebox::BoxState>>,
    epoch: u64,
}

impl SpawnJournal {
    pub(crate) fn prewrite(&self, id: &str) -> BoxliteResult<()> {
        self.runtime
            .box_manager
            .store()
            .prewrite_spawn(id, self.epoch)?;
        self.state.write().runner_launch = Some(crate::litebox::RunnerLaunch::Spawning(self.epoch));
        Ok(())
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
            box_state: None,
            resolved_image: None,
            armed: true,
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

    /// Register the owning box's cached state so Drop can sync `Failed` after DB save.
    pub fn set_box_state(
        &mut self,
        state: std::sync::Arc<parking_lot::RwLock<crate::runtime::types::BoxState>>,
    ) {
        self.box_state = Some(state);
    }

    /// Record the resolved image provenance created for a fresh rootfs disk so
    /// Drop preserves it when a later initialization stage fails.
    pub fn set_resolved_image(&mut self, resolved_image: Option<crate::images::ResolvedImage>) {
        self.resolved_image = resolved_image;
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
            runtime: self.runtime.clone(),
            state,
            epoch,
        }))
    }

    /// Get the PID of the VM subprocess, if one is registered.
    pub fn vm_pid(&self) -> Option<u32> {
        self.vm.as_ref().map(VmHandle::pid)
    }

    /// Disarm the guard (call on success).
    ///
    /// After disarming, Drop will not perform cleanup.
    pub fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CleanupGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }

        let reason = self
            .last_error
            .as_deref()
            .unwrap_or("box initialization failed (no cause captured)");

        tracing::warn!(box_id = %self.box_id, reason = %reason, "Box initialization failed, cleaning up");

        // Stop the VM this start created
        if let Some(vm) = &self.vm
            && let Err(e) = boot_span!("vmm.rollback").in_scope(|| vm.rollback_start())
        {
            tracing::warn!("Failed to stop VM during cleanup: {}", e);
        }

        // DON'T cleanup filesystem - preserve diagnostic files for debugging
        if let Some(ref layout) = self.layout {
            tracing::error!(
                "Box failed. Diagnostic files preserved at:\n  {}\n\nTo destroy: issue DESTROY_SANDBOX or `boxlite rm {}`",
                layout.root().display(),
                self.box_id
            );
        }

        // Preserve the box record in the DB with status=Failed + error_reason.
        // Canonical pattern across Daytona / Kata / containerd / Docker:
        //   "persistent records survive init failure; only ephemeral runtime
        //    artifacts are torn down. Deletion is user-initiated."
        // Replaces the previous unconditional remove_box() which silently
        // orphaned on-disk state and lost the user's sandbox.
        let synced_failed_state = match boot_span!("box.reload_failed")
            .in_scope(|| self.runtime.box_manager.update_box(&self.box_id))
        {
            Ok(mut state) => {
                if let Some(epoch) = self.runner_epoch {
                    use crate::litebox::RunnerLaunch;
                    // Arming the watcher can fail after Running was saved.
                    // Only an older marker proves this spawn was never reached.
                    state.runner_launch =
                        Some(if state.runner_launch.is_none_or(|m| m.epoch() < epoch) {
                            RunnerLaunch::NotSpawned(epoch)
                        } else {
                            RunnerLaunch::Failed(epoch)
                        });
                }
                state.mark_failed(reason);
                state.record_resolved_image(self.resolved_image.take());
                match boot_span!("box.persist_failed")
                    .in_scope(|| self.runtime.box_manager.save_box(&self.box_id, &state))
                {
                    Ok(()) => Some(state),
                    Err(e) => {
                        tracing::warn!(
                            box_id = %self.box_id,
                            "Failed to persist Failed state during cleanup: {}", e
                        );
                        None
                    }
                }
            }
            Err(e) => {
                tracing::warn!(
                    box_id = %self.box_id,
                    "Could not load state to mark Failed (record may have been deleted concurrently): {}", e
                );
                None
            }
        };

        // Update cached in-memory state only after DB persistence succeeds and
        // its lock is released, keeping DB and memory aligned without nested locks.
        if let (Some(failed_state), Some(box_state)) = (synced_failed_state, &self.box_state) {
            *box_state.write() = failed_state;
        }

        // Increment failure counter (existing Prometheus metric).
        self.runtime
            .runtime_metrics
            .boxes_failed
            .fetch_add(1, Ordering::Relaxed);
    }
}

/// Initialization pipeline context.
///
/// Contains all inputs and outputs for pipeline tasks.
/// Tasks read from config/runtime and write to Option fields.
pub struct InitPipelineContext {
    pub outbound_policy: Option<crate::runtime::options::OutboundNetworkConfig>,
    pub config: BoxConfig,
    pub runtime: SharedRuntimeImpl,
    pub guard: CleanupGuard,
    pub reuse_rootfs: bool,
    /// Whether this box has never reached `Running` (`state.started_at.is_none()`).
    pub never_started: bool,
    /// Skip waiting for guest ready signal (for reattach to running box).
    pub skip_guest_wait: bool,
    pub verified_shim: Option<crate::util::PidRecord>,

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

    #[cfg(target_os = "linux")]
    pub bind_mount: Option<BindMountHandle>,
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
            guard,
            reuse_rootfs,
            never_started: false,
            skip_guest_wait,
            verified_shim: None,
            layout: None,
            boot_assets: None,
            container_image_config: None,
            resolved_image: None,
            built_from,
            container_disk: None,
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
            #[cfg(target_os = "linux")]
            bind_mount: None,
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
                guard
                    .spawn_journal()
                    .unwrap()
                    .unwrap()
                    .prewrite(box_id.as_str())
                    .unwrap();
                assert_eq!(cached.read().runner_launch, Some(Spawning(epoch)));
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
}
