#![cfg(target_os = "linux")]
//! Container service implementation.
//!
//! Handles OCI container lifecycle (Init RPC).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::service::server::GuestServer;
use crate::storage::aggregate_root;
use crate::storage::attach::{validate_destination, Target};
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use boxlite_shared::{
    container_init_response, container_start_response, rootfs_init, BindMount, BindMountKind,
    Container as ContainerService, ContainerDetachRequest, ContainerDetachResponse,
    ContainerInitError, ContainerInitErrorKind, ContainerInitRequest, ContainerInitResponse,
    ContainerInitSuccess, ContainerMountRequest, ContainerMountResponse, ContainerPostRestoreMount,
    ContainerPostRestoreRequest, ContainerPostRestoreResponse, ContainerStartRequest,
    ContainerStartResponse, ContainerStartSuccess, Filesystem, RootfsInit,
};
use nix::mount::{mount, MsFlags};
use tonic::{Request, Response, Status};
use tracing::{debug, error, info, warn};

use crate::container::{
    cleanup_bundle_directory, validate_container_id, validate_mount_override, CapabilitySet,
    Container, ContainerCgroup, ContainerDevices, MountOverride, UserMount,
};
use crate::layout::GuestLayout;
use crate::storage::block_device::BlockDeviceMount;

/// Exclusive reservation for an in-flight `Container.Init` attempt.
///
/// Acquired before `prepare_rootfs` so sequential or concurrent duplicate
/// `Init` calls cannot mount over or tear down an existing container's bundle.
/// Dropping without calling [`Self::commit`] cleans up any bundle prepared by
/// this attempt (detaching its rootfs mount first) and releases the ID.
struct ContainerInitReservation {
    initializing: Arc<std::sync::Mutex<HashSet<String>>>,
    container_id: String,
    bundle_to_cleanup: Option<PathBuf>,
    committed: bool,
}

impl ContainerInitReservation {
    /// Record the bundle directory owned by this attempt so failure or
    /// cancellation cleans it up before releasing the container ID.
    fn arm_bundle_cleanup(&mut self, bundle_path: PathBuf) {
        self.bundle_to_cleanup = Some(bundle_path);
    }

    /// Hand bundle cleanup ownership to a constructed [`Container`] whose
    /// `Drop` handles both runner removal and bundle cleanup.
    fn disarm_bundle_cleanup(&mut self) {
        self.bundle_to_cleanup = None;
    }

    /// Publish the initialized container and release the in-flight marker
    /// atomically under the container registry lock.
    async fn commit(
        mut self,
        containers: &tokio::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<Container>>>>,
        container: Container,
    ) {
        let mut containers = containers.lock().await;
        containers.insert(
            self.container_id.clone(),
            Arc::new(tokio::sync::Mutex::new(container)),
        );
        let mut initializing = self
            .initializing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        initializing.remove(&self.container_id);
        self.bundle_to_cleanup = None;
        self.committed = true;
    }
}

impl Drop for ContainerInitReservation {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        // Clean up this attempt's own bundle while the ID is still reserved so
        // no retry can race with unmount/removal.
        if let Some(bundle_path) = self.bundle_to_cleanup.take() {
            cleanup_bundle_directory(&bundle_path);
        }
        let mut initializing = self
            .initializing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        initializing.remove(&self.container_id);
    }
}

fn internal_init_error(reason: impl Into<String>) -> ContainerInitError {
    ContainerInitError {
        reason: reason.into(),
        kind: ContainerInitErrorKind::Internal as i32,
    }
}

/// Report a failure under `context`, keeping `Unsupported` distinguishable so
/// the host can tell a missing capability from a broken guest.
fn init_error(context: &str, error: &BoxliteError) -> ContainerInitError {
    let kind = match error {
        BoxliteError::Unsupported(_) => ContainerInitErrorKind::Unsupported,
        BoxliteError::InvalidArgument(_) => ContainerInitErrorKind::InvalidArgument,
        BoxliteError::NotFound(_) => ContainerInitErrorKind::NotFound,
        _ => ContainerInitErrorKind::Internal,
    };
    ContainerInitError {
        reason: format!("{context}: {error}"),
        kind: kind as i32,
    }
}

/// A mount the container runtime makes for a declared directory. Once the
/// container exists, the guest records its identity under `key`.
struct RecordedMount {
    key: String,
    source: PathBuf,
    destination: PathBuf,
    read_only: bool,
}

/// A directory saved while the box was stopped keeps the rules of its first
/// delivery: the target is created when missing, and must then be empty and
/// be reached through no symbolic link.
fn require_empty_target(rootfs: &Path, destination: &Path) -> BoxliteResult<()> {
    let mut path = rootfs.to_path_buf();
    for component in destination.components().skip(1) {
        path.push(component);
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_dir() => (),
            Ok(_) => {
                return Err(BoxliteError::InvalidState(format!(
                    "{destination:?} is not reached through directories only"
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&path)?;
            }
            Err(error) => return Err(error.into()),
        }
    }
    let mut entries = std::fs::read_dir(&path)?;
    match entries.next() {
        None => Ok(()),
        Some(_) => Err(BoxliteError::InvalidState(format!(
            "{destination:?} already has entries"
        ))),
    }
}

/// Whether the mount at `target`, applied at `position`, and the mount at
/// `other`, applied at `index`, would hide one another. Mounts apply in list
/// order, so where they overlap the later one covers the earlier.
fn hides(index: usize, position: usize, target: &Path, other: &Path) -> bool {
    (index < position && other.starts_with(target))
        || (index > position && target.starts_with(other))
}

/// Where `destination` sits once the mounts before it are in place: below an
/// earlier one, it is that mount's source with the rest of the path.
fn effective_target(destination: &Path, earlier: &[(String, PathBuf)]) -> Option<PathBuf> {
    let (target, source) = earlier
        .iter()
        .filter(|(target, _)| destination.starts_with(target.as_str()))
        .max_by_key(|(target, _)| target.len())?;
    Some(source.join(destination.strip_prefix(target).unwrap_or(Path::new(""))))
}

/// Refuse a saved directory that would hide a mount, or whose target has
/// entries where it lands. Mounts apply in list order, as on Linux: a saved
/// directory may sit below an earlier mount and have later ones below it, but
/// it must not cover an earlier mount, and a later one must not cover it.
/// Below an earlier mount its target is that mount's source.
fn check_saved_target(
    destination: &str,
    position: usize,
    mounts: &[BindMount],
    earlier: &[(String, PathBuf)],
    rootfs: &Path,
) -> BoxliteResult<()> {
    let target = Path::new(destination);
    for (index, other) in mounts.iter().enumerate() {
        let other_path = Path::new(&other.destination);
        if other.destination == destination || !hides(index, position, target, other_path) {
            continue;
        }
        return Err(BoxliteError::InvalidState(if index < position {
            format!(
                "{destination} would cover the earlier mount at {}",
                other_path.display()
            )
        } else {
            format!(
                "the later mount at {} would cover {destination}",
                other_path.display()
            )
        }));
    }
    match effective_target(target, earlier) {
        Some(below) => require_empty_target(Path::new("/"), &below).map_err(|error| {
            BoxliteError::InvalidState(format!("{destination} is below an earlier mount: {error}"))
        }),
        None => require_empty_target(rootfs, target),
    }
}

/// Record each mount the runtime made for a declared directory, under the
/// identity every process of the container will find, and note where its other
/// mounts sit. Init is created and has not run, so nothing has touched these
/// mounts since the runtime made them.
async fn record_mounts(
    container: &Container,
    mounts: Vec<RecordedMount>,
    unrecorded: Vec<PathBuf>,
) -> BoxliteResult<()> {
    if mounts.is_empty() && unrecorded.is_empty() {
        return Ok(());
    }
    // Adopting a mount needs the capability; noting where the others sit does
    // not.
    if !mounts.is_empty() {
        container.ensure_runtime_mounts_supported()?;
    }
    let init = container.init_pid().ok_or_else(|| {
        BoxliteError::InvalidState("the container is created but its init process is gone".into())
    })?;
    let target = Target::open(init)?;
    let mut attacher = container.attacher().write_owned().await;
    tokio::task::spawn_blocking(move || {
        for mount in mounts {
            attacher.adopt_runtime(
                &mount.key,
                &mount.source,
                &target,
                &mount.destination,
                mount.read_only,
            )?;
        }
        attacher.note_unrecorded(&target, &unrecorded)?;
        Ok::<(), BoxliteError>(())
    })
    .await
    .map_err(|error| BoxliteError::Internal(format!("mount record task failed: {error}")))??;
    Ok(())
}

#[derive(Debug, PartialEq)]
enum BindMountSource<'a> {
    WholeDirectory,
    SingleFile { file_name: &'a str },
    ManagedSubDirectory { sub_path: &'a str },
}

fn bind_mount_source(mount: &BindMount) -> BoxliteResult<BindMountSource<'_>> {
    let kind = BindMountKind::try_from(mount.kind).map_err(|_| {
        BoxliteError::Unsupported(format!("unknown bind mount kind {}", mount.kind))
    })?;
    match kind {
        BindMountKind::Unspecified if mount.subpath.is_empty() => {
            Ok(BindMountSource::WholeDirectory)
        }
        BindMountKind::Unspecified => Ok(BindMountSource::SingleFile {
            file_name: &mount.subpath,
        }),
        BindMountKind::WholeDirectory if mount.subpath.is_empty() => {
            Ok(BindMountSource::WholeDirectory)
        }
        BindMountKind::SingleFile if !mount.subpath.is_empty() => Ok(BindMountSource::SingleFile {
            file_name: &mount.subpath,
        }),
        BindMountKind::ManagedSubDirectory if !mount.subpath.is_empty() => {
            Ok(BindMountSource::ManagedSubDirectory {
                sub_path: &mount.subpath,
            })
        }
        _ => Err(BoxliteError::InvalidArgument(format!(
            "subpath {:?} is invalid for {kind:?}",
            mount.subpath
        ))),
    }
}

/// Byte width of the tag field in the virtio-fs device configuration.
const VIRTIO_FS_TAG_LEN: usize = 36;

/// What a `Container.Mount` request delivers, after validation.
#[derive(Debug)]
enum MountSource {
    /// Legacy share folder in the container's volumes directory.
    Volume,
    /// M6 aggregate export beneath the registered root of `device_tag`.
    Aggregate {
        device_tag: String,
        export_key: String,
    },
}

fn one_component(value: &str) -> bool {
    !value.is_empty() && value != "." && value != ".." && !value.contains(['/', '\0'])
}

/// Check a `Container.Mount` request: legacy delivery stays read-only with a
/// source that is one share folder name so it stays inside
/// `containers/<id>/volumes/`; aggregate delivery requires an export key and
/// device tag instead. Returns the checked destination.
#[allow(clippy::result_large_err)]
fn checked_mount(request: &ContainerMountRequest) -> Result<(MountSource, PathBuf), Status> {
    let source = if request.export_key.is_empty() {
        if !request.device_tag.is_empty() {
            return Err(Status::invalid_argument("device_tag requires export_key"));
        }
        if !request.read_only {
            return Err(Status::invalid_argument(
                "legacy share mounts are read-only; aggregate delivery carries the mode",
            ));
        }
        if !one_component(&request.source) {
            return Err(Status::invalid_argument(format!(
                "source must be one share folder name, not a path: {:?}",
                request.source
            )));
        }
        MountSource::Volume
    } else {
        if !request.source.is_empty() {
            return Err(Status::invalid_argument(
                "aggregate delivery takes export_key, not a share folder name",
            ));
        }
        if !one_component(&request.export_key) {
            return Err(Status::invalid_argument(format!(
                "export_key must be one component, not a path: {:?}",
                request.export_key
            )));
        }
        if request.device_tag.is_empty()
            || request.device_tag.len() > VIRTIO_FS_TAG_LEN
            || request.device_tag.contains('\0')
        {
            return Err(Status::invalid_argument(format!(
                "aggregate delivery requires a device tag of 1..={VIRTIO_FS_TAG_LEN} bytes"
            )));
        }
        MountSource::Aggregate {
            device_tag: request.device_tag.clone(),
            export_key: request.export_key.clone(),
        }
    };
    let destination = PathBuf::from(&request.destination);
    validate_destination(&destination).map_err(BoxliteError::into_validation_status)?;
    Ok((source, destination))
}

#[derive(Debug, PartialEq, Eq)]
struct CheckedPostRestoreMount {
    device_tag: String,
    export_key: String,
    source_subpath: String,
    destination: PathBuf,
    read_only: bool,
    is_file: bool,
}

#[allow(clippy::result_large_err)]
fn checked_post_restore_mount(
    mount: &ContainerPostRestoreMount,
) -> Result<CheckedPostRestoreMount, Status> {
    if mount.device_tag.is_empty()
        || mount.device_tag.len() > VIRTIO_FS_TAG_LEN
        || mount.device_tag.contains('\0')
    {
        return Err(Status::invalid_argument(format!(
            "post-restore mount requires a device tag of 1..={VIRTIO_FS_TAG_LEN} bytes"
        )));
    }
    if !one_component(&mount.export_key) {
        return Err(Status::invalid_argument(format!(
            "export_key must be one component, not a path: {:?}",
            mount.export_key
        )));
    }
    if mount.is_file {
        if !one_component(&mount.source_subpath) {
            return Err(Status::invalid_argument(format!(
                "file post-restore mount requires source_subpath to be one component: {:?}",
                mount.source_subpath
            )));
        }
    } else if !mount.source_subpath.is_empty() {
        return Err(Status::invalid_argument(format!(
            "directory post-restore mount must have an empty source_subpath: {:?}",
            mount.source_subpath
        )));
    }
    let destination = PathBuf::from(&mount.destination);
    validate_destination(&destination).map_err(BoxliteError::into_validation_status)?;
    Ok(CheckedPostRestoreMount {
        device_tag: mount.device_tag.clone(),
        export_key: mount.export_key.clone(),
        source_subpath: mount.source_subpath.clone(),
        destination,
        read_only: mount.read_only,
        is_file: mount.is_file,
    })
}

/// Validate `Container.PostRestore` env overrides against the same key/value
/// constraints enforced by `runner::process` when spawning `exec`.
#[allow(clippy::result_large_err)]
fn checked_post_restore_env(env: &HashMap<String, String>) -> Result<(), Status> {
    for (key, value) in env {
        if key.is_empty() || key.contains(['=', '\0']) {
            return Err(Status::invalid_argument(format!(
                "invalid environment variable name in PostRestore request: {key:?}"
            )));
        }
        if value.contains('\0') {
            return Err(Status::invalid_argument(format!(
                "environment variable {key:?} value contains NUL byte"
            )));
        }
    }
    Ok(())
}

/// Report a failed attach: caller mistakes stay `INVALID_ARGUMENT`; a
/// non-empty destination, a link on the way to it, an earlier attach still
/// being stopped, or init exiting since the running check, is
/// `FAILED_PRECONDITION`; anything else, a timeout included, is `INTERNAL`.
fn mount_status(error: BoxliteError) -> Status {
    match error {
        BoxliteError::InvalidArgument(message) => Status::invalid_argument(message),
        BoxliteError::Unsupported(message) => Status::unimplemented(message),
        BoxliteError::InvalidState(message) | BoxliteError::NotFound(message) => {
            Status::failed_precondition(message)
        }
        error => Status::internal(error.to_string()),
    }
}

/// Prepare container rootfs based on the initialization strategy.
///
/// Handles three strategies:
/// - Merged: Bind the existing shared rootfs into the bundle
/// - Overlay: Bind-mount layers to diff dir, then bind the shared rootfs
/// - Disk: Use the block device mount at the shared rootfs directly
fn prepare_rootfs<'a>(
    rootfs_init: &RootfsInit,
    container_id: &str,
    shared_rootfs: &'a Path,
    bundle_rootfs: &'a Path,
    layout: &GuestLayout,
) -> Result<&'a Path, String> {
    match &rootfs_init.strategy {
        Some(rootfs_init::Strategy::Merged(_)) => {
            debug!("Rootfs strategy: merged (using shared rootfs)");
            // Shared rootfs already exists.
        }
        Some(rootfs_init::Strategy::Overlay(overlay)) => {
            debug!(
                "Rootfs strategy: overlay ({} layers, copy={})",
                overlay.layer_names.len(),
                overlay.copy_layers
            );

            // Bind-mount layers from convention-based path to container's diff dir
            let container_layout = layout.shared().container(container_id);
            let layers_source = container_layout.layers_dir();
            let diff_dir = container_layout.diff_dir();

            std::fs::create_dir_all(&diff_dir)
                .map_err(|e| format!("Failed to create diff dir: {}", e))?;

            mount(
                Some(layers_source.as_path()),
                &diff_dir,
                None::<&str>,
                MsFlags::MS_BIND,
                None::<&str>,
            )
            .map_err(|e| format!("Failed to bind-mount layers to diff: {}", e))?;

            // TODO: Create overlayfs and mount to shared_rootfs
        }
        Some(rootfs_init::Strategy::Disk(disk)) => {
            debug!("Rootfs strategy: disk (device={})", disk.device);

            // Exec resolves user overrides through the bundle's rootfs path.
            // Keep that path without bind-mounting the disk a second time.
            let bundle_dir = bundle_rootfs.parent().expect("rootfs lives in the bundle");
            std::fs::create_dir_all(bundle_dir)
                .map_err(|e| format!("Failed to create bundle directory: {e}"))?;

            // BlockDeviceMount creates the mountpoint if needed.
            // Container rootfs COW disks trade crash durability for lower write I/O.
            BlockDeviceMount::mount_with_options(
                Path::new(&disk.device),
                shared_rootfs,
                Filesystem::Ext4,
                disk.need_format,
                disk.need_resize,
                true,
            )
            .map_err(|e| format!("Failed to mount rootfs disk: {}", e))?;

            std::os::unix::fs::symlink(shared_rootfs, bundle_rootfs)
                .map_err(|e| format!("Failed to link bundle rootfs: {e}"))?;

            // Files RPCs and OCI use the same mount at the shared path.
            return Ok(shared_rootfs);
        }
        None => return Err("Missing rootfs strategy in Container.Init request".to_string()),
    }

    std::fs::create_dir_all(bundle_rootfs)
        .map_err(|e| format!("Failed to create bundle rootfs directory: {e}"))?;
    mount(
        Some(shared_rootfs),
        bundle_rootfs,
        None::<&str>,
        MsFlags::MS_BIND,
        None::<&str>,
    )
    .map_err(|e| format!("Failed to bind mount rootfs: {e}"))?;
    Ok(bundle_rootfs)
}

#[tonic::async_trait]
impl ContainerService for GuestServer {
    async fn init(
        &self,
        request: Request<ContainerInitRequest>,
    ) -> Result<Response<ContainerInitResponse>, Status> {
        let init_req = request.into_inner();
        info!("Received container init request");

        // Get container ID from request (generated by host)
        let container_id = init_req.container_id.clone();
        if container_id.is_empty() {
            error!("Missing container_id in Init request");
            return Ok(Response::new(ContainerInitResponse {
                result: Some(container_init_response::Result::Error(internal_init_error(
                    "Missing container_id in Init request",
                ))),
            }));
        }
        validate_container_id(&container_id)
            .map_err(|e| BoxliteError::InvalidArgument(e.to_string()).into_validation_status())?;

        // Session id to register the init process under, assigned by the host
        // (= container_id). The guest does not derive it: whoever names the
        // session owns the convention, and that is the side that later attaches
        // to it.
        let init_execution_id = init_req.execution_id.clone();
        if init_execution_id.is_empty() {
            error!("Missing execution_id in Init request");
            return Ok(Response::new(ContainerInitResponse {
                result: Some(container_init_response::Result::Error(internal_init_error(
                    "Missing execution_id in Init request",
                ))),
            }));
        }
        // Check if guest is initialized
        {
            let init_state = self.init_state.lock().await;
            if !init_state.initialized {
                error!("Guest not initialized (Guest.Init must be called first)");
                return Ok(Response::new(ContainerInitResponse {
                    result: Some(container_init_response::Result::Error(internal_init_error(
                        "Guest not initialized (Guest.Init must be called first)",
                    ))),
                }));
            }
        }

        // Resolve device nodes now: this reads the guest's own /dev, and must
        // fail before rootfs or bundle setup performs side effects.
        let devices = match ContainerDevices::from_proto(init_req.devices) {
            Ok(devices) => devices,
            Err(error) => {
                error!("Invalid container device mapping: {error}");
                return Ok(Response::new(ContainerInitResponse {
                    result: Some(container_init_response::Result::Error(init_error(
                        "Invalid container device mapping",
                        &error,
                    ))),
                }));
            }
        };

        // Extract container config
        let config = init_req
            .container_config
            .ok_or_else(|| Status::invalid_argument("Missing container_config in Init request"))?;

        // Validate configuration
        if config.entrypoint.is_empty() {
            error!("Invalid container config: entrypoint cannot be empty");
            return Ok(Response::new(ContainerInitResponse {
                result: Some(container_init_response::Result::Error(internal_init_error(
                    "Invalid container config: entrypoint cannot be empty",
                ))),
            }));
        }

        // Validate before resolving capabilities: an unsupported destination
        // or empty options means either a host/guest version mismatch or a
        // mount this guest doesn't know how to override (see
        // container::mount_override), and capability resolution needs a
        // live /proc read this box shouldn't pay for on a request we're
        // about to reject anyway. The host has already expanded high-level
        // security options into atomic OCI choices; capabilities are the one
        // piece the guest still resolves itself, against its own kernel.
        let advanced = config.advanced.unwrap_or_default();
        let mount_options = advanced.mount.unwrap_or_default();
        let mount_override = MountOverride {
            source: mount_options.source,
            options: mount_options.options,
        };
        validate_mount_override(&mount_options.destination, &mount_override)
            .map_err(BoxliteError::into_validation_status)?;
        let capability_policy = advanced.capabilities.unwrap_or_default();
        let capabilities = CapabilitySet::resolve(&capability_policy.add, &capability_policy.drop)
            .map_err(BoxliteError::into_validation_status)?;
        let linux = advanced.linux.unwrap_or_default();
        let readonly_paths = linux.readonly_paths;
        let cgroup = ContainerCgroup::from_proto(linux.cgroup_namespace, init_req.resources);

        info!("🚀 Starting OCI container with received configuration");

        // Compute rootfs paths from container_id
        // Shared rootfs: /run/boxlite/shared/containers/{cid}/rootfs
        // Bundle rootfs: /run/boxlite/containers/{cid}/rootfs (OCI bundle)
        let bundle_dir = self.layout.container_bundle_dir(&container_id);
        let shared_rootfs = self.layout.shared().container(&container_id).rootfs_dir();
        let bundle_rootfs = bundle_dir.join("rootfs");

        let rootfs_init = init_req
            .rootfs
            .ok_or_else(|| Status::invalid_argument("Missing rootfs in Container.Init request"))?;

        // Reserve the container ID before prepare_rootfs creates or mounts the
        // bundle, so duplicate or concurrent Init calls never touch an existing
        // container's bundle or detach its rootfs on failure.
        let mut init_guard = match self.reserve_container_init(&container_id).await {
            Ok(guard) => guard,
            Err(reason) => {
                error!("{reason}");
                return Ok(Response::new(ContainerInitResponse {
                    result: Some(container_init_response::Result::Error(internal_init_error(
                        reason,
                    ))),
                }));
            }
        };
        init_guard.arm_bundle_cleanup(bundle_dir);

        let rootfs = match prepare_rootfs(
            &rootfs_init,
            &container_id,
            &shared_rootfs,
            &bundle_rootfs,
            &self.layout,
        ) {
            Ok(rootfs) => rootfs,
            Err(reason) => {
                error!("{reason}");
                return Ok(Response::new(ContainerInitResponse {
                    result: Some(container_init_response::Result::Error(internal_init_error(
                        reason,
                    ))),
                }));
            }
        };

        // Install CA certs into container trust store (from gRPC CACert field).
        if !init_req.ca_certs.is_empty() {
            let bundle = rootfs.join("etc/ssl/certs/ca-certificates.crt");
            let installer = crate::ca_trust::CaInstaller::with_bundle(bundle);
            let mut installed = 0;
            for ca in &init_req.ca_certs {
                match installer.install(ca.pem.as_bytes()) {
                    Ok(()) => installed += 1,
                    Err(e) => warn!("Failed to install CA cert: {e}"),
                }
            }
            if installed > 0 {
                info!(count = installed, "CA certs installed in container");
            } else {
                error!(
                    total = init_req.ca_certs.len(),
                    "All CA cert installations failed — HTTPS will not trust MITM proxy"
                );
            }
        }

        // Convert proto BindMount to UserMount for OCI spec. Each source is the
        // container's volume folder in the share: <shared>/containers/{id}/volumes/{name}
        let container_layout = self.layout.shared().container(&container_id);

        // Keep every resolved volume subpath mount alive until startup is done.
        let mut resolved_mounts = Vec::new();
        let mut recorded = Vec::new();
        let mut unrecorded = Vec::new();
        let mut user_mounts = Vec::with_capacity(init_req.mounts.len());
        let mut earlier: Vec<(String, PathBuf)> = Vec::new();
        for (position, m) in init_req.mounts.iter().enumerate() {
            let volume_dir = container_layout.volume_dir(&m.volume_name);
            let selected = match bind_mount_source(m) {
                Ok(selected) => selected,
                Err(error) => {
                    return Ok(Response::new(ContainerInitResponse {
                        result: Some(container_init_response::Result::Error(init_error(
                            "resolve bind mount",
                            &error,
                        ))),
                    }));
                }
            };
            let source = match selected {
                BindMountSource::WholeDirectory => volume_dir,
                BindMountSource::SingleFile { file_name } => volume_dir.join(file_name),
                BindMountSource::ManagedSubDirectory { sub_path } => {
                    // Pin the selected directory at its own mountpoint. A failed
                    // pin fails container init instead of exposing the whole volume.
                    match crate::storage::resolved_mount::ResolvedMount::pin(
                        &volume_dir,
                        sub_path,
                        m.read_only,
                        m.create_missing && !m.read_only,
                    ) {
                        Ok(mount) => {
                            let path = mount.path().to_path_buf();
                            resolved_mounts.push(mount);
                            path
                        }
                        Err(error) => {
                            return Ok(Response::new(ContainerInitResponse {
                                result: Some(container_init_response::Result::Error(init_error(
                                    "resolve managed volume sub_path",
                                    &error,
                                ))),
                            }));
                        }
                    }
                }
            };
            if !m.record_key.is_empty() {
                recorded.push(RecordedMount {
                    key: m.record_key.clone(),
                    source: source.clone(),
                    destination: PathBuf::from(&m.destination),
                    read_only: m.read_only,
                });
            } else {
                unrecorded.push(PathBuf::from(&m.destination));
            }
            if m.added {
                let checked = check_saved_target(
                    &m.destination,
                    position,
                    &init_req.mounts,
                    &earlier,
                    rootfs,
                );
                if let Err(error) = checked {
                    return Ok(Response::new(ContainerInitResponse {
                        result: Some(container_init_response::Result::Error(init_error(
                            "check the target of a saved directory",
                            &error,
                        ))),
                    }));
                }
            }
            earlier.push((m.destination.clone(), source.clone()));
            user_mounts.push(UserMount {
                source: source.to_string_lossy().to_string(),
                destination: m.destination.clone(),
                read_only: m.read_only,
                owner_uid: m.owner_uid,
                owner_gid: m.owner_gid,
                added: m.added,
            });
        }

        debug!(
            entrypoint = ?config.entrypoint,
            workdir = %config.workdir,
            env_count = config.env.len(),
            rootfs = %rootfs.display(),
            container_id = %container_id,
            user_mounts_count = user_mounts.len(),
            device_count = devices.len(),
            "Container configuration"
        );

        // A new container run starts here, so drop the exit file the
        // previous run left behind. The file is per-run state: a box that is
        // stopped and started again must not inherit the exit its last init
        // died with, or the guard in Exec would refuse every exec against the
        // freshly running container ("container is not running: init exited").
        let exit_file = self.layout.shared().container(&container_id).exit_file();
        if let Err(e) = std::fs::remove_file(&exit_file) {
            if e.kind() != std::io::ErrorKind::NotFound {
                error!("Failed to clear stale exit file: {}", e);
                return Ok(Response::new(ContainerInitResponse {
                    result: Some(container_init_response::Result::Error(internal_init_error(
                        format!("Failed to clear stale exit file: {}", e),
                    ))),
                }));
            }
        }

        // Start container using the prepared rootfs. Init is the box's main
        // command (docker semantics) and may exit on its own; its stdio is
        // pipe-based so the session registered below can stream it, and the
        // guest holds the stdin write-end until a client attaches.
        debug!(
            container_id = %container_id,
            entrypoint = ?config.entrypoint,
            "Starting OCI container with pipe-based stdio"
        );
        let init_argv = config.entrypoint.clone();
        let init_tty = config.tty;
        let init_started_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let container_result = Container::start(
            &container_id,
            rootfs,
            config.entrypoint,
            config.env,
            &config.workdir,
            &config.user,
            user_mounts,
            config.tty,
            capabilities,
            readonly_paths,
            mount_override,
            devices,
            cgroup,
        );
        // Dropping now unmounts only the temporary host-side mountpoints;
        // they must outlive container creation so the guest cannot unmount
        // them while startup is still configuring mounts.
        drop(resolved_mounts);
        match container_result {
            Ok(mut container) => {
                // Container now owns runner entry and bundle cleanup on drop.
                init_guard.disarm_bundle_cleanup();
                if matches!(&rootfs_init.strategy, Some(rootfs_init::Strategy::Disk(_))) {
                    container.set_disk_rootfs(shared_rootfs.clone());
                }

                // Init is created, not yet running — Init never runs it; the
                // host calls Container.Start for that. That its pid and stdio
                // exist already is what lets the session below be registered
                // against it, and a client attach to it, before it runs.
                // The handle uses the PID returned by the runner.
                debug!(container_id = %container_id, "Container created");

                // The runtime made the mounts of declared directories. Their
                // identity is recorded now: the container is created and
                // nothing in it has run.
                if let Err(error) = record_mounts(&container, recorded, unrecorded).await {
                    return Ok(Response::new(ContainerInitResponse {
                        result: Some(container_init_response::Result::Error(init_error(
                            "record the mount of a declared directory",
                            &error,
                        ))),
                    }));
                }

                // Expose init as an attachable exec session under the
                // host-assigned execution_id: the host's `run` attaches to it
                // exactly like any exec (Attach/SendInput/Wait RPCs).
                //
                // Failing to register is fatal, not a warning. Without the
                // session there is nothing to attach to and no exit action, so
                // the box would sit Running behind a main command nobody can
                // see or reap — precisely the bug this whole path exists to
                // kill. A container we cannot address is not a started
                // container.
                let init_exit = match container.take_init_exec_handle() {
                    Ok(Some(handle)) => {
                        let process =
                            crate::service::exec::process_instance::ProcessInstance::capture(
                                handle.pid(),
                            );
                        if process.is_none() {
                            warn!(
                                container_id = %container_id,
                                pid = handle.pid().as_raw(),
                                "failed to capture init process identity; signals will be skipped"
                            );
                        }
                        // Register init's exit slot and the follow-up the reaper
                        // fires on delivery (docker semantics: the box
                        // stops when init exits). Init is created but not yet
                        // started here — it blocks on the runner's start gate —
                        // so it cannot have exited, and `now` is a sound cutoff:
                        // any slot already under this pid is a recycled-pid
                        // leftover.
                        let registry = self.registry.clone();
                        let shutting_down = self.shutting_down.clone();
                        let exit_file = self.layout.shared().container(&container_id).exit_file();
                        let cid = container_id.clone();
                        let action: crate::reaper::ExitAction = Box::new(move |status| {
                            // The reaper only fires this; the long work runs on
                            // its own task.
                            tokio::spawn(async move {
                                let exit_code = status.shell_code();
                                info!(container_id = %cid, ?status, exit_code, "container init exited");

                                // Crosses the virtiofs shared dir to the host,
                                // which reads it to surface the box's exit
                                // status. The Shutdown RPC writes the same
                                // record from the same slot, so a host-driven
                                // stop does not depend on this task's timing.
                                let record = boxlite_shared::layout::ExitRecord { exit_code };
                                if let Err(e) = record.write(&exit_file) {
                                    warn!(container_id = %cid, error = %e, "failed to write exit file");
                                }

                                if shutting_down.load(std::sync::atomic::Ordering::SeqCst) {
                                    return; // host-driven stop owns VM teardown
                                }

                                // Drain the execs still running beside init,
                                // flush disks, then power off. The shim sees the
                                // VM exit and the host marks the box stopped.
                                registry
                                    .shutdown_all(
                                        crate::service::exec::registry::SHUTDOWN_TIMEOUT_MS,
                                    )
                                    .await;
                                unsafe { nix::libc::sync() };

                                // A best-effort flush window for whatever output
                                // is still in flight to the host — and nothing
                                // more than that.
                                //
                                // It is not load-bearing, and that claim now
                                // survives inspection, which it did not before:
                                //
                                // - The client is *already attached* when the
                                //   main command runs. The host creates the
                                //   container, attaches, and only then calls
                                //   Container.Start (docker's create → attach →
                                //   start). So no client can miss the session by
                                //   being late — the race this window used to be
                                //   papering over is gone by construction, not
                                //   by timing.
                                // - The exit code is durable. Power-off can
                                //   still cut the in-flight Wait, and the host
                                //   then has no code — but it reads the real one
                                //   back from the exit file written above
                                //   (`BoxImpl::exit_code_from_file_when_portal_has_none`).
                                //
                                // What is left is trailing stdout, whose
                                // delivery has no event to await: the protocol
                                // carries no ack, so the guest can never know
                                // the host received the last bytes. A bounded
                                // window is the only thing available, and it is
                                // spent on output, not on truth.
                                const RESPONSE_FLUSH_MS: u64 = 500;
                                tokio::time::sleep(std::time::Duration::from_millis(
                                    RESPONSE_FLUSH_MS,
                                ))
                                .await;
                                info!(container_id = %cid, "powering off VM (init exited)");
                                // RESTART, not POWER_OFF. The x86_64 microVM
                                // kernel has no pm_power_off backend (no
                                // ACPI), so POWER_OFF degrades to "System
                                // halted" with the VM left running forever —
                                // the box never stops. RESTART is the one
                                // command every backend turns into a VMM
                                // process exit: the kernel's reboot=k path
                                // ends in an i8042 CPU reset on x86, and a
                                // PSCI SYSTEM_RESET on aarch64, both trapped
                                // as a shutdown. It is also exactly what the
                                // VMM's own bundled init issues when its
                                // workload exits.
                                unsafe {
                                    nix::libc::reboot(nix::libc::LINUX_REBOOT_CMD_RESTART);
                                }
                            });
                        });
                        let reaper = crate::reaper::REAPER
                            .get()
                            .expect("reaper installed at startup");
                        let exit = reaper
                            .on_exit(handle.pid(), std::time::Instant::now(), action)
                            .await;
                        let state = crate::service::exec::state::ExecutionState::new_init_session(
                            handle,
                            exit.clone(),
                            process,
                        )
                        .with_metadata(boxlite_shared::ExecutionInfo {
                            execution_id: init_execution_id.clone(),
                            argv: init_argv,
                            started_at: init_started_at,
                            tty: init_tty,
                            is_main_session: true,
                        });
                        if !self
                            .registry
                            .register(init_execution_id.clone(), state.clone())
                            .await
                        {
                            state.abort_unpublished().await;
                            // Init's session is not shutdown-managed, so the
                            // teardown above leaves the slot — and the power-off
                            // action parked on it — in place.
                            reaper.release_slot(&exit);
                            return Ok(Response::new(ContainerInitResponse {
                                result: Some(container_init_response::Result::Error(
                                    internal_init_error(
                                        "Execution registry is shutting down or already owns the init session",
                                    ),
                                )),
                            }));
                        }
                        exit
                    }
                    Ok(None) => {
                        error!(container_id = %container_id, "init has no pid or its stdio was already taken");
                        return Ok(Response::new(ContainerInitResponse {
                            result: Some(container_init_response::Result::Error(
                                internal_init_error(
                                    "Container started but its init process could not be \
                                     exposed as a session (no pid or stdio)",
                                ),
                            )),
                        }));
                    }
                    Err(e) => {
                        error!(container_id = %container_id, error = %e, "failed to build init session");
                        return Ok(Response::new(ContainerInitResponse {
                            result: Some(container_init_response::Result::Error(
                                internal_init_error(format!(
                                    "Failed to build the init session: {}",
                                    e
                                )),
                            )),
                        }));
                    }
                };

                // Store container in registry and release the in-flight marker
                // atomically so no duplicate Init can observe a gap.
                init_guard.commit(&self.containers, container).await;

                // The Shutdown RPC reads this slot to write the exit record
                // itself before answering the host — the reaper's action may
                // still be running on its own task when that RPC returns.
                self.init_exits
                    .lock()
                    .await
                    .insert(container_id.clone(), init_exit);

                // Restore is owned by a task so cancellation cannot release its
                // serialization lock while storage work is still running.
                if let Some(guest) = self.ssh_manager.guest() {
                    let root = shared_rootfs.clone();
                    let result =
                        tokio::spawn(async move { guest.ssh_manager.restore(root).await }).await;
                    match result {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => tracing::warn!(
                            %container_id,
                            %error,
                            "SSH state could not be restored"
                        ),
                        Err(error) => tracing::warn!(
                            %container_id,
                            reason = if error.is_panic() { "panic" } else { "cancelled" },
                            "SSH state restore task failed"
                        ),
                    }
                }

                // Everything that must exist *before* the main command runs now
                // does — the session is registered and the exit action is armed —
                // and init has *not* run. The host calls Container.Start to run it,
                // after attaching if it wants to.
                Ok(Response::new(ContainerInitResponse {
                    result: Some(container_init_response::Result::Success(
                        ContainerInitSuccess { container_id },
                    )),
                }))
            }
            // The caller's input, such as a command the image cannot run, not a
            // guest failure: answer it like the validation above, which the
            // host maps to a bare InvalidArgument.
            Err(e @ BoxliteError::InvalidArgument(_)) => {
                error!("Failed to create container: {}", e);
                Err(e.into_validation_status())
            }
            Err(e) => {
                error!("Failed to create container: {}", e);
                Ok(Response::new(ContainerInitResponse {
                    result: Some(container_init_response::Result::Error(init_error(
                        "Failed to create container",
                        &e,
                    ))),
                }))
            }
        }
    }

    async fn start(
        &self,
        request: Request<ContainerStartRequest>,
    ) -> Result<Response<ContainerStartResponse>, Status> {
        let container_id = request.into_inner().container_id;
        if container_id.is_empty() {
            return Err(Status::invalid_argument(
                "Missing container_id in Start request",
            ));
        }

        match self.run_container_init(&container_id).await {
            Ok(()) => Ok(Response::new(ContainerStartResponse {
                result: Some(container_start_response::Result::Success(
                    ContainerStartSuccess { container_id },
                )),
            })),
            Err(reason) => Ok(Response::new(ContainerStartResponse {
                result: Some(container_start_response::Result::Error(
                    internal_init_error(reason),
                )),
            })),
        }
    }

    async fn mount(
        &self,
        request: Request<ContainerMountRequest>,
    ) -> Result<Response<ContainerMountResponse>, Status> {
        let request = request.into_inner();
        let (source_kind, destination) = checked_mount(&request)?;

        let container_id = request.container_id;
        let Some(container_arc) = self.containers.lock().await.get(&container_id).cloned() else {
            return Err(Status::not_found(format!(
                "No such container: {container_id}"
            )));
        };
        let (target, attacher) = {
            let container = container_arc.lock().await;
            if matches!(&source_kind, MountSource::Aggregate { .. }) {
                container
                    .ensure_runtime_mounts_supported()
                    .map_err(mount_status)?;
            }
            let init = container
                .init_pid()
                .filter(|_| container.is_running())
                .ok_or_else(|| {
                    Status::failed_precondition(format!("container {container_id} is not running"))
                })?;
            // Opened right after the check, before any wait: the attach then
            // uses init's namespace even if init exits and its PID is reused.
            let target = Target::open(init).map_err(mount_status)?;
            (target, container.attacher())
        };
        let source = match &source_kind {
            MountSource::Volume => self
                .layout
                .shared()
                .container(&container_id)
                .volume_dir(&request.source),
            MountSource::Aggregate {
                device_tag,
                export_key,
            } => {
                let root = aggregate_root(device_tag).ok_or_else(|| {
                    Status::failed_precondition(format!(
                        "no aggregate root registered for device tag {device_tag}"
                    ))
                })?;
                root.join(export_key)
            }
        };
        let read_only = request.read_only;
        let mount_point = destination.clone();
        let export_key = request.export_key;
        // Attach and record in a task of their own, so a caller that gives up
        // cannot leave a mount the container does not know about. The write
        // lock is held until the mount is recorded: a copy waits for both.
        let attach = tokio::spawn(async move {
            let mut attacher = attacher.write_owned().await;
            let attacher = tokio::task::spawn_blocking(move || {
                let (added, confirmation) = if export_key.is_empty() {
                    attacher.attach(&source, &target, &mount_point, read_only)?;
                    (true, Ok(()))
                } else {
                    let attempt = attacher.attach_runtime(
                        &export_key,
                        &source,
                        &target,
                        &mount_point,
                        read_only,
                    )?;
                    (attempt.added, attempt.confirmation)
                };
                Ok::<_, BoxliteError>((attacher, added, confirmation))
            })
            .await
            .map_err(|error| Status::internal(format!("attach task failed: {error}")))?
            .map_err(mount_status)?;
            let (attacher, added, confirmation) = attacher;
            if added {
                container_arc
                    .lock()
                    .await
                    .record_mount_destination(destination);
            }
            drop(attacher);
            confirmation.map_err(mount_status)
        });
        attach
            .await
            .map_err(|error| Status::internal(format!("attach task failed: {error}")))??;
        info!(container_id = %container_id, destination = %request.destination, "Mounted a directory into the container");
        Ok(Response::new(ContainerMountResponse {}))
    }

    async fn detach(
        &self,
        request: Request<ContainerDetachRequest>,
    ) -> Result<Response<ContainerDetachResponse>, Status> {
        let request = request.into_inner();
        let destination = PathBuf::from(&request.destination);
        validate_destination(&destination).map_err(BoxliteError::into_validation_status)?;
        if request.export_key.is_empty() || !one_component(&request.export_key) {
            return Err(Status::invalid_argument(
                "detach requires a runtime export_key",
            ));
        }

        let container_id = request.container_id;
        let Some(container_arc) = self.containers.lock().await.get(&container_id).cloned() else {
            return Err(Status::not_found(format!(
                "No such container: {container_id}"
            )));
        };
        let (target, attacher) = {
            let container = container_arc.lock().await;
            container
                .ensure_runtime_mounts_supported()
                .map_err(mount_status)?;
            let init = container
                .init_pid()
                .filter(|_| container.is_running())
                .ok_or_else(|| {
                    Status::failed_precondition(format!("container {container_id} is not running"))
                })?;
            let target = Target::open(init).map_err(mount_status)?;
            (target, container.attacher())
        };
        // Detach in a task of its own, mirroring the mount: a caller that
        // gives up cannot leave the container believing in a stale mount.
        let recorded = destination.clone();
        let detach = tokio::spawn(async move {
            let mut attacher = attacher.write_owned().await;
            if attacher.runtime_attached(&request.export_key)
                && container_arc
                    .lock()
                    .await
                    .has_mount_descendants(&destination)
            {
                return Err(Status::failed_precondition(
                    "detach descendant mounts first",
                ));
            }
            let attacher = tokio::task::spawn_blocking(move || {
                let removed =
                    attacher.detach_runtime(&request.export_key, &target, &destination)?;
                Ok::<_, BoxliteError>((attacher, removed))
            })
            .await
            .map_err(|error| Status::internal(format!("detach task failed: {error}")))?
            .map_err(mount_status)?;
            let (attacher, removed) = attacher;
            if removed {
                container_arc
                    .lock()
                    .await
                    .remove_mount_destination(&recorded);
            }
            drop(attacher);
            Ok::<_, Status>(())
        });
        detach
            .await
            .map_err(|error| Status::internal(format!("detach task failed: {error}")))??;
        info!(container_id = %container_id, destination = %request.destination, "Detached a container mount");
        Ok(Response::new(ContainerDetachResponse {}))
    }

    async fn post_restore(
        &self,
        request: Request<ContainerPostRestoreRequest>,
    ) -> Result<Response<ContainerPostRestoreResponse>, Status> {
        let request = request.into_inner();
        let container_id = request.container_id;
        if container_id.is_empty() {
            return Err(Status::invalid_argument(
                "Missing container_id in PostRestore request",
            ));
        }

        let checked_mounts: Vec<CheckedPostRestoreMount> = request
            .mounts
            .iter()
            .map(checked_post_restore_mount)
            .collect::<Result<_, _>>()?;
        checked_post_restore_env(&request.env)?;
        let env_overrides = request.env;

        let Some(container_arc) = self.containers.lock().await.get(&container_id).cloned() else {
            return Err(Status::not_found(format!(
                "No such container: {container_id}"
            )));
        };

        let mut planned_mounts = Vec::with_capacity(checked_mounts.len());
        for mount in checked_mounts {
            let root = aggregate_root(&mount.device_tag).ok_or_else(|| {
                Status::failed_precondition(format!(
                    "no aggregate root registered for device tag {}",
                    mount.device_tag
                ))
            })?;
            let mut source = root.join(&mount.export_key);
            if !mount.source_subpath.is_empty() {
                source.push(&mount.source_subpath);
            }
            planned_mounts.push((source, mount.destination, mount.read_only, mount.is_file));
        }

        let (target, attacher) = {
            let container = container_arc.lock().await;
            let init = container
                .init_pid()
                .filter(|_| container.is_running())
                .ok_or_else(|| {
                    Status::failed_precondition(format!("container {container_id} is not running"))
                })?;
            let target = Target::open(init).map_err(mount_status)?;
            (target, container.attacher())
        };

        let mount_count = planned_mounts.len();
        let env_count = env_overrides.len();
        let apply = tokio::spawn(async move {
            let mut attacher = attacher.write_owned().await;
            let (attacher, mounted_destinations, mount_result) =
                tokio::task::spawn_blocking(move || {
                    let mut mounted = Vec::with_capacity(planned_mounts.len());
                    let mut result = Ok(());
                    for (source, destination, read_only, is_file) in planned_mounts {
                        match attacher.attach_post_restore(
                            &source,
                            &target,
                            &destination,
                            read_only,
                            is_file,
                        ) {
                            Ok(()) => mounted.push(destination),
                            Err(error) => {
                                result = Err(error);
                                break;
                            }
                        }
                    }
                    (attacher, mounted, result)
                })
                .await
                .map_err(|error| Status::internal(format!("post-restore task failed: {error}")))?;
            if !mounted_destinations.is_empty()
                || (mount_result.is_ok() && !env_overrides.is_empty())
            {
                let mut container = container_arc.lock().await;
                for destination in mounted_destinations {
                    container.record_mount_destination(destination);
                }
                if mount_result.is_ok() && !env_overrides.is_empty() {
                    container.merge_env(env_overrides);
                }
            }
            drop(attacher);
            mount_result.map_err(mount_status)
        });
        apply
            .await
            .map_err(|error| Status::internal(format!("post-restore task failed: {error}")))??;

        info!(
            container_id = %container_id,
            mount_count,
            env_count,
            "Applied post-restore mounts and env overrides"
        );
        Ok(Response::new(ContainerPostRestoreResponse {}))
    }
}

impl GuestServer {
    /// Reserve a container ID before `prepare_rootfs` performs any filesystem
    /// or mount side effects. Rejects both already-registered and in-flight IDs.
    async fn reserve_container_init(
        &self,
        container_id: &str,
    ) -> Result<ContainerInitReservation, String> {
        validate_container_id(container_id).map_err(|e| e.to_string())?;
        let containers = self.containers.lock().await;
        if containers.contains_key(container_id) {
            return Err(format!("Container {container_id} already exists"));
        }
        let mut initializing = self
            .initializing_containers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !initializing.insert(container_id.to_string()) {
            return Err(format!(
                "Container {container_id} is already being initialized"
            ));
        }
        Ok(ContainerInitReservation {
            initializing: Arc::clone(&self.initializing_containers),
            container_id: container_id.to_string(),
            bundle_to_cleanup: None,
            committed: false,
        })
    }

    /// Run a created container's init process for Container.Start or Bootstrap.
    ///
    /// It deliberately does **not** check that init survived the start. Under
    /// docker semantics init *is* the user's command, and a command that finishes
    /// immediately is the most ordinary thing in the world — `run alpine true`.
    /// The old check called that a failure, and only passed because reading
    /// procfs usually beat init's `execvp`; it was a bet, of exactly the kind the
    /// attach-before-start ordering exists to remove. A genuinely broken command
    /// still surfaces, and more precisely than before: the exit action records
    /// its code (127 for not-found, 126 for not-executable), the box stops with
    /// it, and the client that is already attached sees whatever it printed.
    pub(super) async fn run_container_init(&self, container_id: &str) -> Result<(), String> {
        let containers = self.containers.lock().await;
        let Some(container_arc) = containers.get(container_id).cloned() else {
            return Err(format!("No such container: {}", container_id));
        };
        drop(containers);

        let container = container_arc.lock().await;
        if let Err(e) = container.run_init() {
            error!(container_id = %container_id, error = %e, "Failed to start container");
            return Err(format!("Failed to start container: {}", e));
        }

        info!(container_id = %container_id, "✅ Container started successfully and ready for exec");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tonic::Code;

    fn share_folder(source: &str, destination: &str) -> ContainerMountRequest {
        ContainerMountRequest {
            container_id: "box".to_string(),
            source: source.to_string(),
            destination: destination.to_string(),
            read_only: true,
            export_key: String::new(),
            device_tag: String::new(),
        }
    }

    fn aggregate_export(
        export_key: &str,
        destination: &str,
        read_only: bool,
    ) -> ContainerMountRequest {
        ContainerMountRequest {
            container_id: "box".to_string(),
            source: String::new(),
            destination: destination.to_string(),
            read_only,
            export_key: export_key.to_string(),
            device_tag: boxlite_shared::constants::mount_tags::AGGREGATE.to_string(),
        }
    }

    #[test]
    fn mount_accepts_a_read_only_share_folder() {
        let (source, destination) =
            checked_mount(&share_folder("agents", "/opt/boxlite/agents")).unwrap();
        assert!(matches!(source, MountSource::Volume));
        assert_eq!(destination, PathBuf::from("/opt/boxlite/agents"));
    }

    #[test]
    fn mount_keeps_the_source_inside_one_share_folder() {
        for source in ["..", "a/b", "", ".", "/agents"] {
            let status =
                checked_mount(&share_folder(source, "/opt/boxlite/agents")).expect_err(source);
            assert_eq!(status.code(), Code::InvalidArgument, "{source:?}");
        }
    }

    #[test]
    fn mount_refuses_writable_or_misplaced_legacy_mounts() {
        let writable = ContainerMountRequest {
            read_only: false,
            ..share_folder("agents", "/opt/boxlite/agents")
        };
        let relative = share_folder("agents", "opt/boxlite/agents");
        for request in [writable, relative] {
            let status = checked_mount(&request).unwrap_err();
            assert_eq!(status.code(), Code::InvalidArgument, "{}", status.message());
        }
    }

    #[test]
    fn legacy_bind_mounts_keep_their_original_subpath_semantics() {
        let legacy_whole = BindMount::default();
        let whole = bind_mount_source(&legacy_whole)
            .expect("an old host's empty subpath selects the whole directory");
        assert_eq!(whole, BindMountSource::WholeDirectory);

        let file = BindMount {
            subpath: "app.conf".to_string(),
            ..Default::default()
        };
        let selected = bind_mount_source(&file)
            .expect("an old host's non-empty subpath selects a single file");
        assert_eq!(
            selected,
            BindMountSource::SingleFile {
                file_name: "app.conf"
            }
        );
    }

    #[test]
    fn explicit_bind_mount_kinds_select_the_requested_payload() {
        let cases = [
            (
                BindMountKind::WholeDirectory,
                "",
                BindMountSource::WholeDirectory,
            ),
            (
                BindMountKind::SingleFile,
                "app.conf",
                BindMountSource::SingleFile {
                    file_name: "app.conf",
                },
            ),
            (
                BindMountKind::ManagedSubDirectory,
                "team/backend",
                BindMountSource::ManagedSubDirectory {
                    sub_path: "team/backend",
                },
            ),
        ];
        for (kind, subpath, expected) in cases {
            let mount = BindMount {
                kind: kind as i32,
                subpath: subpath.to_string(),
                ..Default::default()
            };
            assert_eq!(bind_mount_source(&mount).unwrap(), expected);
        }
    }

    #[test]
    fn mount_accepts_aggregate_exports_in_either_mode() {
        for read_only in [true, false] {
            let (source, destination) =
                checked_mount(&aggregate_export("late", "/opt/boxlite/late", read_only)).unwrap();
            let MountSource::Aggregate {
                device_tag,
                export_key,
            } = source
            else {
                panic!("expected an aggregate source");
            };
            assert_eq!(device_tag, boxlite_shared::constants::mount_tags::AGGREGATE);
            assert_eq!(export_key, "late");
            assert_eq!(destination, PathBuf::from("/opt/boxlite/late"));
        }
    }

    #[test]
    fn bind_mount_rejects_unknown_kinds_and_invalid_subpaths() {
        let unknown = BindMount {
            kind: 99,
            ..Default::default()
        };
        assert!(matches!(
            bind_mount_source(&unknown),
            Err(BoxliteError::Unsupported(_))
        ));

        for (kind, subpath) in [
            (BindMountKind::WholeDirectory, "unexpected"),
            (BindMountKind::SingleFile, ""),
            (BindMountKind::ManagedSubDirectory, ""),
        ] {
            let mount = BindMount {
                kind: kind as i32,
                subpath: subpath.to_string(),
                ..Default::default()
            };
            assert!(matches!(
                bind_mount_source(&mount),
                Err(BoxliteError::InvalidArgument(_))
            ));
        }
    }

    #[test]
    fn aggregate_delivery_rejects_paths_and_missing_device_tag() {
        for request in [
            aggregate_export("a/b", "/opt/boxlite/late", true),
            aggregate_export("..", "/opt/boxlite/late", true),
            aggregate_export("late/", "/opt/boxlite/late", true),
            aggregate_export("late\0other", "/opt/boxlite/late", true),
            aggregate_export("", "/opt/boxlite/late", true),
            ContainerMountRequest {
                export_key: "late".into(),
                device_tag: String::new(),
                ..aggregate_export("late", "/opt/boxlite/late", true)
            },
            ContainerMountRequest {
                source: "agents".into(),
                ..aggregate_export("late", "/opt/boxlite/late", true)
            },
        ] {
            let status = checked_mount(&request).unwrap_err();
            assert_eq!(status.code(), Code::InvalidArgument, "{}", status.message());
        }
    }

    fn post_restore_mount(
        export_key: &str,
        source_subpath: &str,
        destination: &str,
        is_file: bool,
    ) -> ContainerPostRestoreMount {
        ContainerPostRestoreMount {
            device_tag: boxlite_shared::constants::mount_tags::AGGREGATE.to_string(),
            export_key: export_key.to_string(),
            source_subpath: source_subpath.to_string(),
            destination: destination.to_string(),
            read_only: false,
            is_file,
        }
    }

    #[test]
    fn post_restore_accepts_valid_dir_and_file_mounts() {
        let dir = checked_post_restore_mount(&post_restore_mount("uservol0", "", "/data", false))
            .unwrap();
        assert!(!dir.is_file);
        assert_eq!(dir.export_key, "uservol0");
        assert!(dir.source_subpath.is_empty());
        assert_eq!(dir.destination, PathBuf::from("/data"));

        let file = checked_post_restore_mount(&post_restore_mount(
            "uservol1",
            "config.yaml",
            "/etc/app/config.yaml",
            true,
        ))
        .unwrap();
        assert!(file.is_file);
        assert_eq!(file.export_key, "uservol1");
        assert_eq!(file.source_subpath, "config.yaml");
        assert_eq!(file.destination, PathBuf::from("/etc/app/config.yaml"));
    }

    #[test]
    fn post_restore_rejects_invalid_keys_subpaths_destinations_and_kind_mismatch() {
        let bad_cases = [
            // Invalid device_tag
            ContainerPostRestoreMount {
                device_tag: String::new(),
                ..post_restore_mount("uservol0", "", "/data", false)
            },
            ContainerPostRestoreMount {
                device_tag: "a".repeat(VIRTIO_FS_TAG_LEN + 1),
                ..post_restore_mount("uservol0", "", "/data", false)
            },
            // Invalid export_key
            post_restore_mount("", "", "/data", false),
            post_restore_mount(".", "", "/data", false),
            post_restore_mount("..", "", "/data", false),
            post_restore_mount("a/b", "", "/data", false),
            post_restore_mount("a\0b", "", "/data", false),
            // Directory mount with non-empty source_subpath
            post_restore_mount("uservol0", "config.yaml", "/data", false),
            // File mount with empty or path source_subpath
            post_restore_mount("uservol0", "", "/etc/config.yaml", true),
            post_restore_mount("uservol0", ".", "/etc/config.yaml", true),
            post_restore_mount("uservol0", "..", "/etc/config.yaml", true),
            post_restore_mount("uservol0", "sub/config.yaml", "/etc/config.yaml", true),
            post_restore_mount("uservol0", "a\0b", "/etc/config.yaml", true),
            // Invalid destination
            post_restore_mount("uservol0", "", "relative", false),
            post_restore_mount("uservol0", "", "/", false),
            post_restore_mount("uservol0", "", "/etc/../shadow", false),
        ];
        for mount in bad_cases {
            let status = checked_post_restore_mount(&mount).unwrap_err();
            assert_eq!(
                status.code(),
                Code::InvalidArgument,
                "{mount:?}: {}",
                status.message()
            );
        }
    }

    #[tokio::test]
    async fn post_restore_rejects_invalid_env_entries_before_container_lookup() {
        let root = tempfile::tempdir().unwrap();
        let server = GuestServer::new(GuestLayout::with_base(root.path()));

        let valid = HashMap::from([
            ("FOO".to_string(), "bar=baz".to_string()),
            ("EMPTY_VAL".to_string(), String::new()),
        ]);
        checked_post_restore_env(&valid).unwrap();

        for (key, value) in [
            ("", "value"),
            ("BAD=KEY", "value"),
            ("BAD\0KEY", "value"),
            ("GOOD_KEY", "bad\0value"),
        ] {
            let req = ContainerPostRestoreRequest {
                container_id: "missing-box".to_string(),
                mounts: Vec::new(),
                env: HashMap::from([(key.to_string(), value.to_string())]),
            };
            let status = ContainerService::post_restore(&server, Request::new(req))
                .await
                .unwrap_err();
            assert_eq!(
                status.code(),
                Code::InvalidArgument,
                "({key:?}, {value:?}): {}",
                status.message()
            );
        }
    }

    #[test]
    fn attach_failures_keep_their_grpc_codes() {
        let cases = [
            (
                BoxliteError::InvalidArgument("bad".into()),
                Code::InvalidArgument,
            ),
            (
                BoxliteError::InvalidState("has entries".into()),
                Code::FailedPrecondition,
            ),
            (
                BoxliteError::NotFound("init gone".into()),
                Code::FailedPrecondition,
            ),
            (
                BoxliteError::Unsupported("CAP_SYS_ADMIN".into()),
                Code::Unimplemented,
            ),
            (BoxliteError::Storage("move_mount".into()), Code::Internal),
        ];
        for (error, code) in cases {
            assert_eq!(mount_status(error).code(), code);
        }
    }

    #[test]
    fn mounts_in_list_order_hide_one_another_only_when_out_of_order() {
        let (parent, child) = (Path::new("/work"), Path::new("/work/nested"));
        // A saved directory below an earlier mount, or above a later one, hides nothing.
        assert!(!hides(0, 1, child, parent));
        assert!(!hides(1, 0, parent, child));
        // An earlier mount below it, or a later one above it, would be covered.
        assert!(hides(0, 1, parent, child));
        assert!(hides(1, 0, child, parent));
        assert!(!hides(0, 1, Path::new("/work"), Path::new("/workday")));
    }

    #[test]
    fn a_saved_directory_below_an_earlier_mount_is_checked_in_that_mount() {
        let earlier = [
            ("/work".to_string(), PathBuf::from("/share/work")),
            ("/work/nested".to_string(), PathBuf::from("/share/nested")),
        ];
        assert_eq!(
            effective_target(Path::new("/work/nested/deeper"), &earlier),
            Some(PathBuf::from("/share/nested/deeper"))
        );
        assert_eq!(
            effective_target(Path::new("/work/other"), &earlier),
            Some(PathBuf::from("/share/work/other"))
        );
        assert_eq!(effective_target(Path::new("/data"), &earlier), None);
    }

    #[tokio::test]
    async fn mounts_without_a_record_are_still_noted() {
        use crate::container::Container;

        // A created container whose init is this test's own process.
        let home = tempfile::tempdir().unwrap();
        let id = home
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let mut container = Container::for_unit_test(
            &id,
            home.path().parent().unwrap().to_path_buf(),
            home.path().join("bundle"),
        );
        container.set_init_pid_for_unit_test(Some(nix::unistd::Pid::from_raw(
            i32::try_from(std::process::id()).unwrap(),
        )));
        container.mark_running_for_unit_test();

        // Only mounts the runtime made without a record: there is nothing to
        // adopt, yet a later runtime mount must not cover them.
        record_mounts(&container, Vec::new(), vec![PathBuf::from("/tmp")])
            .await
            .unwrap();
        assert_eq!(
            container.attacher().read().await.unrecorded(),
            &[PathBuf::from("/tmp")]
        );
    }

    fn init_request_for_test(
        container_id: &str,
        strategy: Option<rootfs_init::Strategy>,
    ) -> ContainerInitRequest {
        ContainerInitRequest {
            container_id: container_id.to_string(),
            execution_id: container_id.to_string(),
            container_config: Some(boxlite_shared::ContainerConfig {
                entrypoint: vec!["/bin/sh".to_string()],
                env: Vec::new(),
                workdir: "/".to_string(),
                user: String::new(),
                tty: false,
                advanced: Some(boxlite_shared::ContainerAdvancedOptions {
                    capabilities: None,
                    linux: None,
                    mount: Some(boxlite_shared::MountOptions {
                        source: "/sys".to_string(),
                        destination: "/sys".to_string(),
                        options: vec![
                            "rbind".to_string(),
                            "nosuid".to_string(),
                            "noexec".to_string(),
                            "nodev".to_string(),
                        ],
                    }),
                }),
            }),
            rootfs: Some(RootfsInit { strategy }),
            mounts: Vec::new(),
            ca_certs: Vec::new(),
            devices: Vec::new(),
            resources: None,
        }
    }

    #[tokio::test]
    async fn duplicate_init_rejects_before_prepare_rootfs_and_preserves_existing_bundle() {
        let root = tempfile::tempdir().unwrap();
        let layout = GuestLayout::with_base(root.path());
        let server = GuestServer::new(layout.clone());
        server.init_state.lock().await.initialized = true;

        let cid = "dup-box";
        let bundle_dir = layout.container_bundle_dir(cid);
        let passwd = bundle_dir.join("rootfs/etc/passwd");
        std::fs::create_dir_all(passwd.parent().unwrap()).unwrap();
        std::fs::write(&passwd, b"app:x:1000:1000::/home/app:/bin/sh\n").unwrap();

        let existing = Container::for_unit_test(cid, layout.base().to_path_buf(), bundle_dir);
        server
            .containers
            .lock()
            .await
            .insert(cid.to_string(), Arc::new(tokio::sync::Mutex::new(existing)));

        // Overlay strategy creates diff_dir at the very start of prepare_rootfs;
        // duplicate Init must reject before reaching prepare_rootfs at all.
        let req = init_request_for_test(
            cid,
            Some(rootfs_init::Strategy::Overlay(
                boxlite_shared::OverlayRootfs {
                    layer_names: vec!["layer0".to_string()],
                    copy_layers: false,
                },
            )),
        );
        let response = ContainerService::init(&server, Request::new(req))
            .await
            .expect("duplicate Init returns a ContainerInitResponse error")
            .into_inner();
        let Some(container_init_response::Result::Error(err)) = response.result else {
            panic!("expected duplicate Init to return an error");
        };
        assert!(
            err.reason.contains("already exists"),
            "expected duplicate rejection, got: {}",
            err.reason
        );
        assert!(
            !layout.shared().container(cid).diff_dir().exists(),
            "prepare_rootfs must not run for a duplicate container ID"
        );
        assert_eq!(
            std::fs::read(&passwd).unwrap(),
            b"app:x:1000:1000::/home/app:/bin/sh\n",
            "existing container's bundle rootfs/etc/passwd must stay intact"
        );
    }

    #[tokio::test]
    async fn concurrent_duplicate_init_rejects_in_flight_id_without_touching_bundle() {
        let root = tempfile::tempdir().unwrap();
        let layout = GuestLayout::with_base(root.path());
        let server = GuestServer::new(layout.clone());
        server.init_state.lock().await.initialized = true;

        let cid = "in-flight-box";
        let bundle_dir = layout.container_bundle_dir(cid);
        let passwd = bundle_dir.join("rootfs/etc/passwd");
        std::fs::create_dir_all(passwd.parent().unwrap()).unwrap();
        std::fs::write(&passwd, b"app:x:1000:1000::/home/app:/bin/sh\n").unwrap();

        let _in_flight = server.reserve_container_init(cid).await.unwrap();

        let req = init_request_for_test(
            cid,
            Some(rootfs_init::Strategy::Merged(
                boxlite_shared::MergedRootfs {},
            )),
        );
        let response = ContainerService::init(&server, Request::new(req))
            .await
            .expect("concurrent duplicate Init returns a ContainerInitResponse error")
            .into_inner();
        let Some(container_init_response::Result::Error(err)) = response.result else {
            panic!("expected concurrent duplicate Init to return an error");
        };
        assert!(
            err.reason.contains("already being initialized"),
            "expected in-flight duplicate rejection, got: {}",
            err.reason
        );
        assert_eq!(
            std::fs::read(&passwd).unwrap(),
            b"app:x:1000:1000::/home/app:/bin/sh\n",
            "in-flight container bundle must stay intact"
        );
    }

    #[tokio::test]
    async fn failed_init_reservation_cleans_own_bundle_and_allows_retry() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let layout = GuestLayout::with_base(root.path());
        let server = GuestServer::new(layout.clone());

        let cid = "retry-box";
        let shared_rootfs = layout.shared().container(cid).rootfs_dir();
        std::fs::create_dir_all(&shared_rootfs).unwrap();
        let shared_marker = shared_rootfs.join("keep.txt");
        std::fs::write(&shared_marker, b"keep").unwrap();

        let bundle_dir = layout.container_bundle_dir(cid);
        std::fs::create_dir_all(&bundle_dir).unwrap();
        symlink(&shared_rootfs, bundle_dir.join("rootfs")).unwrap();

        {
            let mut guard = server.reserve_container_init(cid).await.unwrap();
            guard.arm_bundle_cleanup(bundle_dir.clone());
            // Dropped without commit: simulates a failed Init attempt.
        }

        assert!(
            !bundle_dir.exists(),
            "failed attempt must clean up its own bundle directory"
        );
        assert_eq!(
            std::fs::read(&shared_marker).unwrap(),
            b"keep",
            "bundle cleanup must preserve shared rootfs target"
        );

        // Reservation must be released so a retry can reserve the same ID.
        let retry_guard = server
            .reserve_container_init(cid)
            .await
            .expect("failed attempt must release reservation for retry");
        let container = Container::for_unit_test(cid, layout.base().to_path_buf(), bundle_dir);
        retry_guard.commit(&server.containers, container).await;

        assert!(
            !server.initializing_containers.lock().unwrap().contains(cid),
            "committed reservation must clear in-flight tracking"
        );
        let duplicate = server
            .reserve_container_init(cid)
            .await
            .err()
            .expect("committed container must block subsequent reservations");
        assert!(duplicate.contains("already exists"), "{duplicate}");
    }

    #[tokio::test]
    async fn failed_prepare_rootfs_cleans_partial_bundle_and_releases_reservation() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let layout = GuestLayout::with_base(root.path());
        let server = GuestServer::new(layout.clone());
        server.init_state.lock().await.initialized = true;

        let cid = "partial-fail-box";
        let shared_rootfs = layout.shared().container(cid).rootfs_dir();
        std::fs::create_dir_all(&shared_rootfs).unwrap();
        let shared_marker = shared_rootfs.join("keep.txt");
        std::fs::write(&shared_marker, b"keep").unwrap();

        let bundle_dir = layout.container_bundle_dir(cid);
        std::fs::create_dir_all(&bundle_dir).unwrap();
        symlink(&shared_rootfs, bundle_dir.join("rootfs")).unwrap();

        let req = init_request_for_test(cid, None);
        let response = ContainerService::init(&server, Request::new(req))
            .await
            .unwrap()
            .into_inner();
        assert!(matches!(
            response.result,
            Some(container_init_response::Result::Error(_))
        ));
        assert!(
            !bundle_dir.exists(),
            "failed Init must clean up its own bundle directory"
        );
        assert_eq!(
            std::fs::read(&shared_marker).unwrap(),
            b"keep",
            "bundle cleanup must not delete the shared rootfs target"
        );
        assert!(
            !server.initializing_containers.lock().unwrap().contains(cid),
            "failed Init must release its reservation"
        );
    }

    #[tokio::test]
    async fn invalid_container_id_rejects_before_arming_cleanup_and_preserves_other_bundles() {
        let root = tempfile::tempdir().unwrap();
        let layout = GuestLayout::with_base(root.path());
        let server = GuestServer::new(layout.clone());
        server.init_state.lock().await.initialized = true;

        let other_bundle = layout.container_bundle_dir("other-box");
        let other_passwd = other_bundle.join("rootfs/etc/passwd");
        std::fs::create_dir_all(other_passwd.parent().unwrap()).unwrap();
        std::fs::write(&other_passwd, b"app:x:1000:1000::/home/app:/bin/sh\n").unwrap();

        for invalid_id in [".", "..", "a/b", "../other-box"] {
            let req = init_request_for_test(invalid_id, None);
            let result = ContainerService::init(&server, Request::new(req)).await;
            assert_eq!(
                std::fs::read(&other_passwd).unwrap(),
                b"app:x:1000:1000::/home/app:/bin/sh\n",
                "invalid container_id {invalid_id:?} must not delete other containers' bundles"
            );
            let status =
                result.expect_err(&format!("invalid container_id {invalid_id:?} must fail"));
            assert_eq!(status.code(), Code::InvalidArgument, "{invalid_id:?}");
            assert!(
                server.initializing_containers.lock().unwrap().is_empty(),
                "invalid container_id {invalid_id:?} must not reserve an ID"
            );
        }
    }

    #[tokio::test]
    async fn valid_single_component_container_ids_reserve_and_invalid_ids_are_rejected() {
        let root = tempfile::tempdir().unwrap();
        let server = GuestServer::new(GuestLayout::with_base(root.path()));

        for valid_id in ["box-1", "c_1.2+3", "01JXYZ_test.box"] {
            let guard = server
                .reserve_container_init(valid_id)
                .await
                .unwrap_or_else(|e| panic!("valid container_id {valid_id:?} should reserve: {e}"));
            drop(guard);
        }

        for invalid_id in ["", ".", "..", "a/b", "../escape"] {
            let err = server
                .reserve_container_init(invalid_id)
                .await
                .err()
                .unwrap_or_else(|| panic!("invalid container_id {invalid_id:?} must be rejected"));
            assert!(
                err.contains("invalid container ID"),
                "{invalid_id:?}: {err}"
            );
        }
    }
}
