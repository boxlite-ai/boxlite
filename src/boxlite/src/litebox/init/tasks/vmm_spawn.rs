//! Task: VMM Spawn - Build config and start the boxlite-shim subprocess.
//!
//! Builds VMM InstanceSpec from prepared components, then spawns a new VM
//! subprocess and returns a handler for runtime operations.

use super::guest_connect::{GUEST_READY_TIMEOUT, wait_for_guest_ready};
use super::guest_entrypoint::GuestEntrypointBuilder;
use super::{InitCtx, log_task_error, task_start};
use crate::disk::DiskFormat;
use crate::images::ContainerImageConfig;
use crate::litebox::init::types::{InitPipelineContext, resolve_user_volumes};
use crate::net::{NetworkBackend, NetworkBackendConfig};
use crate::pipeline::PipelineTask;
use crate::rootfs::guest::{GuestRootfs, Strategy};
use crate::runtime::constants::{guest_paths, mount_tags};
use crate::runtime::id::BoxID;
use crate::runtime::layout::BoxFilesystemLayout;
use crate::runtime::options::{BoxOptions, NetworkSpec};
use crate::runtime::rt_impl::SharedRuntimeImpl;
use crate::runtime::types::ContainerID;
use crate::util::find_binary;
use crate::vmm::controller::{ShimController, VmmController, VmmHandler};
use crate::vmm::{Entrypoint, InstanceSpec, PreparedKernel, VmmKind};
use crate::volumes::{
    ContainerMount, ContainerVolumeManager, GuestVolumeManager, stage_single_file,
};
use async_trait::async_trait;
use boxlite_shared::BoxTransport;
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use std::path::PathBuf;

pub struct VmmSpawnTask;

#[cfg(test)]
impl VmmSpawnTask {
    pub(crate) async fn build_rootfs_init_for_test(
        ctx: &InitPipelineContext,
    ) -> BoxliteResult<crate::portal::interfaces::ContainerRootfsInitConfig> {
        let inputs = VmmSpawnInputs::from_context(ctx)?;
        let (_, _, rootfs_init, _, _, _) = build_config(&ctx.config.id, &inputs, None).await?;
        Ok(rootfs_init)
    }
}

struct VmmSpawnInputs {
    outbound_policy: Option<crate::runtime::options::OutboundNetworkConfig>,
    outbound_revision: Option<crate::net::OutboundRevision>,
    options: BoxOptions,
    layout: BoxFilesystemLayout,
    container_image_config: ContainerImageConfig,
    prepared_kernel: Option<PreparedKernel>,
    container_disk_path: PathBuf,
    container_id: ContainerID,
    engine_kind: VmmKind,
    runtime: SharedRuntimeImpl,
    reuse_rootfs: bool,
    never_started: bool,
}

impl VmmSpawnInputs {
    fn from_context(ctx: &InitPipelineContext) -> BoxliteResult<Self> {
        let layout = ctx
            .layout
            .clone()
            .ok_or_else(|| BoxliteError::Internal("filesystem task must run first".into()))?;
        let container_image_config = ctx
            .container_image_config
            .clone()
            .ok_or_else(|| BoxliteError::Internal("rootfs task must run first".into()))?;
        let prepared_kernel = ctx
            .boot_assets
            .as_ref()
            .ok_or_else(|| BoxliteError::Internal("boot assets task must run first".into()))?
            .kernel
            .clone();
        let container_disk_path = ctx
            .container_disk
            .as_ref()
            .ok_or_else(|| BoxliteError::Internal("rootfs task must run first".into()))?
            .path()
            .to_path_buf();

        Ok(Self {
            outbound_policy: ctx.outbound_policy.clone(),
            outbound_revision: ctx.outbound_revision.clone(),
            options: ctx.config.options.clone(),
            layout,
            container_image_config,
            prepared_kernel,
            container_disk_path,
            container_id: ctx.config.container.id.clone(),
            engine_kind: ctx.config.engine_kind,
            runtime: ctx.runtime.clone(),
            reuse_rootfs: ctx.reuse_rootfs,
            never_started: ctx.never_started,
        })
    }
}

#[async_trait]
impl PipelineTask<InitCtx> for VmmSpawnTask {
    async fn run(self: Box<Self>, ctx: InitCtx) -> BoxliteResult<()> {
        let task_name = self.name();
        let box_id = task_start(&ctx, task_name).await;

        // Gather all inputs from previous tasks, and the declared directories of this start
        let (inputs, declared) = {
            let mut ctx = ctx.lock().await;
            (VmmSpawnInputs::from_context(&ctx)?, ctx.declared.take())
        };

        // Build config and get outputs
        let (
            mut instance_spec,
            mut volume_mgr,
            rootfs_init,
            mut container_mounts,
            network_backend,
            confirmed,
        ) = build_config(&box_id, &inputs, declared)
            .await
            .inspect_err(|e| log_task_error(&box_id, task_name, e))?;

        // Spawn VM
        let has_optional_export = instance_spec
            .fs_shares
            .shares()
            .iter()
            .any(|share| share.tag == mount_tags::OPENCODE);
        if has_optional_export {
            if let Err(first) = spawn_and_wait(&ctx, &box_id, &instance_spec, &inputs).await {
                let handler = ctx.lock().await.guard.handler();
                prepare_opencode_boot_retry(
                    handler,
                    &mut instance_spec.fs_shares,
                    &mut instance_spec.volume_access,
                    &first,
                )
                .await?;
                volume_mgr.remove_fs_share(mount_tags::OPENCODE);
                container_mounts.retain(|mount| mount.volume_name != mount_tags::OPENCODE);
                tracing::warn!(%box_id, error = %first, "retrying VM boot without OpenCode export");
                spawn_and_wait(&ctx, &box_id, &instance_spec, &inputs).await.map_err(|second| {
                    BoxliteError::Engine(format!("VM boot with OpenCode failed: {first}; retry without OpenCode failed: {second}"))
                })?;
            }
        } else {
            let handler = spawn_vm(&box_id, &instance_spec, &inputs)
                .await
                .inspect_err(|e| log_task_error(&box_id, task_name, e))?;
            ctx.lock().await.guard.set_handler(handler);
        }

        let mut ctx = ctx.lock().await;
        ctx.volume_mgr = Some(volume_mgr);
        ctx.rootfs_init = Some(rootfs_init);
        ctx.container_mounts = Some(container_mounts);
        // What the guest records for the declared directories, published once the box is up.
        ctx.confirmed = confirmed;
        // Hand the box's one network backend to LiveState assembly (init/mod.rs).
        ctx.network_backend = network_backend;
        // Store CA cert PEM for Container.Init gRPC (passed as CACert proto field)
        ctx.ca_cert_pem = instance_spec
            .network_backend_spec
            .as_ref()
            .and_then(|s| s.ca_cert_pem.clone());
        Ok(())
    }

    fn name(&self) -> &str {
        "vmm_spawn"
    }
}

/// Build VMM config from prepared rootfs outputs.
async fn build_config(
    box_id: &BoxID,
    inputs: &VmmSpawnInputs,
    declared: Option<crate::db::Mounts>,
) -> BoxliteResult<(
    InstanceSpec,
    GuestVolumeManager,
    crate::portal::interfaces::ContainerRootfsInitConfig,
    Vec<ContainerMount>,
    Option<Box<dyn NetworkBackend>>,
    std::collections::BTreeMap<String, crate::litebox::mounts::MountProgress>,
)> {
    let VmmSpawnInputs {
        outbound_policy,
        outbound_revision: _,
        options,
        layout,
        container_image_config,
        prepared_kernel,
        container_disk_path,
        container_id,
        engine_kind,
        runtime,
        reuse_rootfs,
        never_started,
    } = inputs;

    // BoxTransport setup
    let transport = BoxTransport::unix(layout.socket_path());
    let ready_transport = BoxTransport::unix(layout.ready_socket_path());

    let (declared, user_volumes) =
        prepare_volumes(declared, options, &runtime.local_volume_store).await?;

    // Prepare container directories (image/, rw/, rootfs/)
    let container_layout = layout.shared_layout().container(container_id.as_str());
    container_layout.prepare()?;

    // Create GuestVolumeManager and configure volumes
    let mut volume_mgr = GuestVolumeManager::new();

    // SHARED virtiofs - needed by all strategies
    volume_mgr.add_fs_share(mount_tags::SHARED, layout.shared_dir(), None, false, None);

    // Add container rootfs disk (COW overlay workflow):
    // 1. Base disk: Pre-built ext4 image with container layers merged
    // 2. COW disk: QCOW2 overlay with copy-on-write semantics
    //    - Inherits formatted ext4 from base (need_format=false)
    //    - May have larger virtual size if disk_size_gb specified
    // 3. Guest mount: Resize on fresh start or when retrying a box that has
    //    never reached Running yet (e.g. first start failed after creating disk)
    //    - Fresh start / never-started retry with custom size: resize2fs expands filesystem
    //    - Restart of a previously started box: filesystem already resized, skip resize
    let need_resize = options.disk_size_gb.is_some() && (!reuse_rootfs || *never_started);
    let rootfs_device = volume_mgr.add_block_device(
        container_disk_path,
        DiskFormat::Qcow2,
        false,
        None,
        false,       // need_format: COW child inherits formatted base
        need_resize, // need_resize: only on fresh start with custom disk size
    );

    // Update rootfs_init with actual device path and resize flag
    let rootfs_init = crate::portal::interfaces::ContainerRootfsInitConfig::DiskImage {
        device: rootfs_device,
        need_format: false, // COW child uses pre-formatted base
        need_resize,        // Only on fresh start with custom disk size
    };

    // Add user volumes via ContainerVolumeManager
    let mut container_mgr = ContainerVolumeManager::new(&mut volume_mgr);
    for vol in &user_volumes {
        // The share directory and payload describe one resolved mount kind.
        // Single files get an isolated staged directory; managed subdirectories
        // stay inside the volume payload and are pinned by the guest.
        let (share_dir, payload) = match &vol.kind {
            crate::litebox::init::types::ResolvedShareKind::Directory => (
                vol.host_path.clone(),
                crate::volumes::ContainerMountPayload::WholeDirectory,
            ),
            crate::litebox::init::types::ResolvedShareKind::SingleFile { file_name } => {
                let staging_dir = layout.shared_dir().join("user-volumes").join(&vol.tag);
                stage_single_file(&staging_dir, &vol.host_path, file_name, vol.read_only)?;
                (
                    staging_dir,
                    crate::volumes::ContainerMountPayload::SingleFile {
                        file_name: file_name.clone(),
                    },
                )
            }
            crate::litebox::init::types::ResolvedShareKind::ManagedDirectory => (
                vol.host_path.clone(),
                crate::volumes::ContainerMountPayload::WholeDirectory,
            ),
            crate::litebox::init::types::ResolvedShareKind::ManagedSubDirectory { sub_path } => (
                vol.host_path.clone(),
                crate::volumes::ContainerMountPayload::ManagedSubDirectory {
                    sub_path: sub_path.clone(),
                    create_missing: vol.create_missing,
                },
            ),
        };
        container_mgr.add_volume(
            container_id.as_str(),
            &vol.tag,
            &vol.tag,
            share_dir,
            &vol.guest_path,
            vol.read_only,
            vol.owner_uid,
            vol.owner_gid,
            payload,
        );
    }
    let target =
        std::path::Path::new(boxlite_shared::constants::managed_opencode::CONTAINER_DIRECTORY);
    let conflicts = user_volumes.iter().any(|vol| {
        let other = std::path::Path::new(&vol.guest_path);
        target.starts_with(other) || other.starts_with(target)
    });
    let open_code = if conflicts {
        None
    } else {
        managed_opencode_directory(*engine_kind, options).await?
    };
    if let Some(path) = &open_code {
        add_managed_opencode_volume(&mut container_mgr, container_id.as_str(), path.clone());
    }
    let mut container_mounts = container_mgr.build_container_mounts();
    let confirmed = declared
        .as_ref()
        .map(|declared| declared.record(&mut container_mounts, &options.advanced))
        .unwrap_or_default();

    // Get guest rootfs from runtime cache and configure with disk
    let guest_rootfs = runtime
        .guest_rootfs
        .get()
        .ok_or_else(|| BoxliteError::Internal("guest_rootfs not initialized".into()))?
        .clone();

    let guest_rootfs = configure_guest_rootfs(guest_rootfs, &mut volume_mgr)?;

    // Build VMM config from volume manager
    let vmm_config = volume_mgr.build_vmm_config();
    // Guest entrypoint
    let guest_entrypoint =
        build_guest_entrypoint(&transport, &ready_transport, &guest_rootfs, options)?;

    // The box's one network backend: it produces the wire spec now, and is
    // threaded on to LiveState (via the init ctx) for runtime control.
    warn_unpublished_exposed_ports(container_image_config, options);
    warn_cpus_beyond_guest_kernel(options);
    let network_backend =
        build_network_backend(options, layout, runtime, outbound_policy.as_ref())?;
    let network_backend_spec = network_backend.as_ref().map(|backend| backend.spec());

    let mut volume_access: Vec<_> = user_volumes
        .iter()
        .filter(|volume| {
            matches!(
                volume.kind,
                crate::litebox::init::types::ResolvedShareKind::ManagedDirectory
                    | crate::litebox::init::types::ResolvedShareKind::ManagedSubDirectory { .. }
            )
        })
        .map(|volume| crate::jailer::PathAccess {
            path: volume.host_path.clone(),
            writable: !volume.read_only,
        })
        .collect();
    if let Some(path) = open_code {
        volume_access.push(crate::jailer::PathAccess {
            path,
            writable: false,
        });
    }

    // Assemble VMM instance spec
    let instance_spec = InstanceSpec {
        engine: *engine_kind,
        // Box identification and security
        box_id: box_id.to_string(),
        security: options.advanced.security.clone(),
        nested_virtualization: options.advanced.nested_virtualization,
        // VM resources
        cpus: options.cpu_count()?.map(|cpu| cpu.vcpus()),
        memory_mib: options.memory_mib,
        kernel: prepared_kernel.clone(),
        // Filesystem and devices
        fs_shares: vmm_config.fs_shares,
        volume_access,
        block_devices: vmm_config.block_devices,
        guest_entrypoint,
        transport: transport.clone(),
        ready_transport: ready_transport.clone(),
        guest_rootfs,
        network_backend_spec,
        network_backend_endpoint: None,
        disable_network: matches!(options.network, NetworkSpec::Disabled),
        home_dir: runtime.layout.home_dir().to_path_buf(),
        // Diagnostic files in box_dir (preserved on crash)
        console_output: Some(layout.console_output_path()),
        exit_file: layout.exit_file_path(),
        detach: options.detach,
        checkpoint_restore: None,
    };

    Ok((
        instance_spec,
        volume_mgr,
        rootfs_init,
        container_mounts,
        network_backend,
        confirmed,
    ))
}

fn add_managed_opencode_volume(
    manager: &mut ContainerVolumeManager<'_>,
    container_id: &str,
    path: PathBuf,
) {
    manager.add_volume(
        container_id,
        mount_tags::OPENCODE,
        mount_tags::OPENCODE,
        path,
        boxlite_shared::constants::managed_opencode::CONTAINER_DIRECTORY,
        true,
        0,
        0,
        crate::volumes::ContainerMountPayload::WholeDirectory,
    );
}

async fn prepare_opencode_boot_retry(
    handler: Option<crate::vmm::controller::SharedVmmHandler>,
    shares: &mut crate::vmm::FsShares,
    grants: &mut Vec<crate::jailer::PathAccess>,
    first: &BoxliteError,
) -> BoxliteResult<()> {
    if let Some(handler) = handler {
        let stop = tokio::task::spawn_blocking(move || {
            handler
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .stop()
        })
        .await
        .map_err(|error| BoxliteError::Engine(error.to_string()))?;
        stop.map_err(|error| {
            BoxliteError::Engine(format!(
                "VM boot with OpenCode failed: {first}; cleanup failed: {error}"
            ))
        })?;
    }
    shares.remove(mount_tags::OPENCODE);
    // build_config appends this grant after all user volumes.
    grants.pop();
    Ok(())
}

async fn managed_opencode_directory(
    engine: crate::vmm::VmmKind,
    options: &BoxOptions,
) -> BoxliteResult<Option<std::path::PathBuf>> {
    if !cfg!(all(target_os = "linux", target_arch = "x86_64"))
        || engine != crate::vmm::VmmKind::Libkrun
        || !options.advanced.permits_aggregate_mounts()
        || options
            .advanced
            .resolve_container_security()?
            .linux
            .readonly_paths
            .is_empty()
    {
        return Ok(None);
    }
    // OS Config can install the artifact after the Runner has started.
    static VERIFIED: tokio::sync::OnceCell<PathBuf> = tokio::sync::OnceCell::const_new();
    Ok(cached_opencode_directory(&VERIFIED, || {
        verify_managed_opencode(PathBuf::from(
            boxlite_shared::constants::managed_opencode::HOST_DIRECTORY,
        ))
    })
    .await)
}

async fn cached_opencode_directory(
    cache: &tokio::sync::OnceCell<PathBuf>,
    verify: impl FnOnce() -> Option<PathBuf> + Send + 'static,
) -> Option<PathBuf> {
    cache
        .get_or_try_init(|| async {
            tokio::task::spawn_blocking(verify)
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, "could not verify managed OpenCode");
                    None
                })
                .ok_or(())
        })
        .await
        .ok()
        .cloned()
}

fn verify_managed_opencode(directory: PathBuf) -> Option<PathBuf> {
    if !directory
        .parent()?
        .ancestors()
        .all(|path| trusted_opencode_path(path, true, 0))
    {
        return None;
    }
    verify_opencode_files(&directory, 0).then_some(directory)
}

fn trusted_opencode_path(path: &std::path::Path, is_dir: bool, owner: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    path.symlink_metadata().is_ok_and(|metadata| {
        metadata.uid() == owner
            && metadata.mode() & 0o022 == 0
            && if is_dir {
                metadata.is_dir()
            } else {
                metadata.is_file()
            }
    })
}

fn verify_opencode_files(directory: &std::path::Path, owner: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    let executable = directory.join("opencode");
    let checksum = directory.with_extension("sha256");
    if !trusted_opencode_path(directory, true, owner)
        || !trusted_opencode_path(&executable, false, owner)
        || !executable
            .metadata()
            .ok()
            .is_some_and(|meta| meta.mode() & 0o111 != 0)
        || !trusted_opencode_path(&checksum, false, owner)
        || !checksum
            .metadata()
            .ok()
            .is_some_and(|meta| meta.len() < 128)
    {
        return false;
    }
    let Ok(receipt) = std::fs::read_to_string(checksum) else {
        return false;
    };
    let Some(expected) = receipt.strip_suffix("  linux-amd64/opencode\n") else {
        return false;
    };
    crate::litebox::archive::sha256_file(&executable)
        .is_ok_and(|digest| digest.strip_prefix("sha256:") == Some(expected))
}

fn needs_volume_preparation(declared: Option<&crate::db::Mounts>, options: &BoxOptions) -> bool {
    let has_declared_checks = declared.is_some_and(|mounts| !mounts.declarations.is_empty());
    let has_user_volumes = !options.volumes.is_empty() || !options.mounts.is_empty();
    has_declared_checks || has_user_volumes
}

async fn prepare_volumes(
    declared: Option<crate::db::Mounts>,
    options: &BoxOptions,
    local_volume_store: &crate::volumes::LocalVolumeStore,
) -> BoxliteResult<(
    Option<crate::db::Mounts>,
    Vec<crate::litebox::init::types::ResolvedVolume>,
)> {
    if !needs_volume_preparation(declared.as_ref(), options) {
        return Ok((declared, Vec::new()));
    }

    let local_volume_store = local_volume_store.clone();
    let volume_options = options.clone();
    // Declared sources are checked before the resolver runs: it would mount a
    // file where a declared directory used to be, or fail without naming the
    // target. Both read the host filesystem, and the resolution takes
    // filesystem locks, so keep them off Tokio's async worker threads.
    tokio::task::spawn_blocking(move || {
        if let Some(declared) = &declared {
            declared.check_sources()?;
        }
        let volumes = if volume_options.volumes.is_empty() && volume_options.mounts.is_empty() {
            Vec::new()
        } else {
            resolve_user_volumes(
                &volume_options.volumes,
                &volume_options.mounts,
                &local_volume_store,
            )?
        };
        Ok::<_, BoxliteError>((declared, volumes))
    })
    .await
    .map_err(|error| BoxliteError::Internal(format!("volume resolution task failed: {error}")))?
}

/// Configure guest rootfs with device path from volume manager.
fn configure_guest_rootfs(
    mut guest_rootfs: GuestRootfs,
    volume_mgr: &mut GuestVolumeManager,
) -> BoxliteResult<GuestRootfs> {
    if let Strategy::Disk { ref disk_path, .. } = guest_rootfs.strategy {
        // The guest rootfs is read-only: attach the base ext4 directly, with no
        // per-box qcow2 COW overlay — the guest never writes its root disk.
        // The block device is opened read-only (bases/ is mounted RO by the
        // jailer), and the "ro" mount option in set_root_disk_remount makes the
        // guest root read-only too.
        let device_path = volume_mgr.add_block_device(
            disk_path,
            DiskFormat::Ext4,
            true, // read_only
            None,
            false, // need_format
            false, // need_resize
        );

        // Update strategy with device path
        guest_rootfs.strategy = Strategy::Disk {
            disk_path: disk_path.clone(),
            device_path: Some(device_path),
        };
    }

    Ok(guest_rootfs)
}

fn build_guest_entrypoint(
    transport: &BoxTransport,
    ready_transport: &BoxTransport,
    guest_rootfs: &GuestRootfs,
    options: &crate::runtime::options::BoxOptions,
) -> BoxliteResult<Entrypoint> {
    let listen_uri = transport.to_uri();
    let ready_notify_uri = ready_transport.to_uri();

    let executable = format!("{}/boxlite-guest", guest_paths::BIN_DIR);
    let mut builder = GuestEntrypointBuilder::new(executable);
    builder.with_arg("--listen");
    builder.with_arg(&listen_uri);
    builder.with_arg("--notify");
    builder.with_arg(&ready_notify_uri);

    // Debug vars first (prioritized - guaranteed space)
    if let Ok(v) = std::env::var("RUST_LOG") {
        builder.with_env("RUST_LOG", &v);
    }
    if let Ok(v) = std::env::var("RUST_BACKTRACE") {
        builder.with_env("RUST_BACKTRACE", &v);
    }

    // FILO order: image → user (later overrides earlier)
    for (key, value) in &guest_rootfs.env {
        builder.with_env(key, value);
    }
    for (key, value) in &options.env {
        builder.with_env(key, value);
    }

    // Secret placeholder env vars are injected in container_rootfs.rs (single source of truth).
    // The guest init process inherits them from the container environment.

    Ok(builder.build())
}

/// Create the box's **one** network backend by routing box-level policy through
/// the abstraction: assemble a
/// [`NetworkBackendConfig`] and hand it to the factory. `None` when networking is
/// disabled. The returned backend is used for both
/// its wire spec (`spec()`) and, threaded on to `LiveState`, runtime control — no
/// caller here names a concrete backend.
fn build_network_backend(
    options: &crate::runtime::options::BoxOptions,
    layout: &BoxFilesystemLayout,
    runtime: &SharedRuntimeImpl,
    outbound_policy: Option<&crate::runtime::options::OutboundNetworkConfig>,
) -> BoxliteResult<Option<Box<dyn NetworkBackend>>> {
    // Disabled = no network at all.
    let allow_net = match &options.network {
        NetworkSpec::Enabled { allow_net } => allow_net.clone(),
        NetworkSpec::Disabled => return Ok(None),
    };

    let config = NetworkBackendConfig {
        outbound_disabled: outbound_policy
            .is_some_and(|policy| policy.mode == crate::runtime::options::NetworkMode::Disabled),
        socket_path: layout.net_backend_socket_path(),
        allow_net: outbound_policy.map_or(allow_net, |policy| policy.allow_net.clone()),
        secrets: options.secrets.clone(),
        ca_dir: layout.ca_dir(),
        rate_limit: options.advanced.network_rate_limit,
    };

    // Hand the config to the backend abstraction — the one backend for this box.
    Ok(runtime.network_factory.create(&config))
}

fn unpublished_exposed_tcp_ports(
    image_config: &ContainerImageConfig,
    options: &BoxOptions,
) -> Vec<u16> {
    if matches!(options.network, NetworkSpec::Disabled) {
        return Vec::new();
    }

    let published_guest_ports = options
        .ports
        .iter()
        .map(|mapping| mapping.guest_port)
        .collect::<std::collections::HashSet<_>>();
    let mut unpublished_ports = image_config
        .tcp_ports()
        .into_iter()
        .filter(|port| !published_guest_ports.contains(port))
        .collect::<Vec<_>>();
    unpublished_ports.sort_unstable();
    unpublished_ports.dedup();
    unpublished_ports
}

fn warn_unpublished_exposed_ports(image_config: &ContainerImageConfig, options: &BoxOptions) {
    let guest_ports = unpublished_exposed_tcp_ports(image_config, options);
    if !guest_ports.is_empty() {
        tracing::warn!(
            ?guest_ports,
            "Image EXPOSE declarations are metadata only; publish these guest ports explicitly \
             with BoxOptions.ports (CLI: -p GUEST_PORT) or use a network tunnel"
        );
    }
}

/// Create rejects these counts, but a box persisted before that check (or an
/// imported one) still boots — say that the guest runs on fewer vCPUs.
fn warn_cpus_beyond_guest_kernel(options: &BoxOptions) {
    if let Some(cpus) = options.cpus_beyond_guest_kernel() {
        tracing::warn!(
            requested = cpus,
            usable = crate::runtime::constants::vm_defaults::MAX_CPUS,
            "guest kernel brings up fewer vCPUs than this box requests; the rest stay idle"
        );
    }
}

/// Spawn VM subprocess and return handler.
async fn spawn_vm(
    box_id: &BoxID,
    config: &InstanceSpec,
    inputs: &VmmSpawnInputs,
) -> BoxliteResult<Box<dyn VmmHandler>> {
    let mut controller = ShimController::new(
        find_binary("boxlite-shim")?,
        inputs.engine_kind,
        box_id.clone(),
        inputs.options.clone(),
        inputs.layout.clone(),
    )?;

    controller = controller.with_outbound_revision(inputs.outbound_revision.clone());
    controller.start(config).await
}

async fn spawn_and_wait(
    ctx: &InitCtx,
    box_id: &BoxID,
    config: &InstanceSpec,
    inputs: &VmmSpawnInputs,
) -> BoxliteResult<()> {
    let handler = spawn_vm(box_id, config, inputs).await?;
    let pid = handler.pid();
    ctx.lock().await.guard.set_handler(handler);
    wait_for_guest_ready(
        &config.ready_transport,
        Some(pid),
        &inputs.layout.exit_file_path(),
        &inputs.layout.console_output_path(),
        &inputs.layout.stderr_file_path(),
        box_id.as_str(),
        GUEST_READY_TIMEOUT,
    )
    .await?;
    ctx.lock().await.skip_guest_wait = true;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::images::ContainerImageConfig;
    use crate::runtime::options::{PortProtocol, PortSpec};

    #[test]
    fn managed_opencode_rejects_an_artifact_under_a_writable_parent() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("linux-amd64");
        std::fs::create_dir(&directory).unwrap();
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
        let executable = directory.join("opencode");
        std::fs::write(&executable, b"abc").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o555)).unwrap();
        std::fs::write(directory.with_extension("sha256"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  linux-amd64/opencode\n").unwrap();
        use std::os::unix::fs::MetadataExt;
        assert!(verify_opencode_files(
            &directory,
            directory.metadata().unwrap().uid()
        ));
        assert_eq!(verify_managed_opencode(directory), None);
    }

    #[tokio::test]
    async fn managed_opencode_skips_privileged_boxes_and_unsupported_engines() {
        let mut options = BoxOptions::default();
        for engine in [VmmKind::Firecracker, VmmKind::Native] {
            assert_eq!(
                managed_opencode_directory(engine, &options).await.unwrap(),
                None
            );
        }
        options.advanced.set_privileged(true);
        assert_eq!(
            managed_opencode_directory(VmmKind::Libkrun, &options)
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn managed_cache_retries_after_provisioning_and_shares_the_verified_result() {
        let cache = tokio::sync::OnceCell::new();
        let temp = tempfile::tempdir().unwrap();
        let artifact = temp.path().join("opencode");
        let probe = || {
            let artifact = artifact.clone();
            move || artifact.is_file().then_some(artifact)
        };
        let failed = cached_opencode_directory(&cache, || panic!("verification task failed")).await;
        assert_eq!(failed, None);
        assert_eq!(cached_opencode_directory(&cache, probe()).await, None);
        std::fs::write(&artifact, b"verified fixture").unwrap();
        let (first, next) = tokio::join!(
            cached_opencode_directory(&cache, probe()),
            cached_opencode_directory(&cache, probe())
        );
        assert_eq!(first.as_ref(), Some(&artifact));
        assert_eq!(next, first);
        std::fs::remove_file(&artifact).unwrap();
        assert_eq!(cached_opencode_directory(&cache, probe()).await, first);
    }

    #[tokio::test]
    async fn managed_boot_retry_stops_the_vm_before_removing_only_the_optional_export() {
        use crate::vmm::controller::VmmMetrics;
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        };
        struct Handler {
            stopped: Arc<AtomicBool>,
            fail: bool,
        }
        impl VmmHandler for Handler {
            fn stop(&mut self) -> BoxliteResult<()> {
                self.stopped.store(true, Ordering::SeqCst);
                if self.fail {
                    Err(BoxliteError::Engine("stop refused".into()))
                } else {
                    Ok(())
                }
            }
            fn metrics(&self) -> BoxliteResult<VmmMetrics> {
                Ok(Default::default())
            }
            fn is_running(&self) -> bool {
                !self.stopped.load(Ordering::SeqCst)
            }
            fn pid(&self) -> u32 {
                0
            }
        }
        for fail in [false, true] {
            let stopped = Arc::new(AtomicBool::new(false));
            let handler = Handler {
                stopped: stopped.clone(),
                fail,
            };
            let mut volumes = GuestVolumeManager::new();
            volumes.add_fs_share(
                "user",
                PathBuf::from("/workspace"),
                None,
                false,
                Some("box".into()),
            );
            let mut manager = ContainerVolumeManager::new(&mut volumes);
            let directory = tempfile::tempdir().unwrap();
            add_managed_opencode_volume(&mut manager, "box", directory.path().into());
            let binds = manager.build_container_mounts();
            assert_eq!(binds.len(), 1);
            assert_eq!(binds[0].volume_name, mount_tags::OPENCODE);
            assert_eq!(
                binds[0].destination,
                boxlite_shared::constants::managed_opencode::CONTAINER_DIRECTORY
            );
            assert!(binds[0].read_only);
            let mut shares = volumes.build_vmm_config().fs_shares;
            let mut grants = vec![
                crate::jailer::PathAccess {
                    path: "/workspace".into(),
                    writable: true,
                },
                crate::jailer::PathAccess {
                    path: directory.path().into(),
                    writable: false,
                },
            ];
            let export = &shares.shares()[1];
            assert_eq!(export.tag, mount_tags::OPENCODE);
            assert_eq!(export.host_path, directory.path());
            assert!(export.read_only);
            assert_eq!(grants[1].path, export.host_path);
            assert!(!grants[1].writable);
            let result = prepare_opencode_boot_retry(
                Some(Arc::new(Mutex::new(Box::new(handler)))),
                &mut shares,
                &mut grants,
                &BoxliteError::Engine("boot failure".into()),
            )
            .await;
            assert!(stopped.load(Ordering::SeqCst));
            if fail {
                let error = result.unwrap_err().to_string();
                assert!(error.contains("boot failure") && error.contains("stop refused"));
                assert_eq!(shares.shares().len(), 2);
                assert_eq!(grants.len(), 2);
            } else {
                result.unwrap();
                assert_eq!(shares.shares().len(), 1);
                assert_eq!(shares.shares()[0].tag, "user");
                assert_eq!(grants.len(), 1);
                assert_eq!(grants[0].path, std::path::Path::new("/workspace"));
                assert!(grants[0].writable);
            }
        }
    }
    #[test]
    fn managed_receipt_must_match_the_artifact_and_platform() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("linux-amd64");
        std::fs::create_dir(&directory).unwrap();
        let owner = directory.metadata().unwrap().uid();
        let executable = directory.join("opencode");
        let receipt = directory.with_extension("sha256");
        let verified = || verify_opencode_files(&directory, owner);
        std::fs::write(&executable, b"abc").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o555)).unwrap();
        let digest = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert!(!verified());
        std::fs::write(&receipt, [0xff]).unwrap();
        assert!(!verified());
        for (platform, accepted) in [("linux-arm64", false), ("linux-amd64", true)] {
            std::fs::write(&receipt, format!("{digest}  {platform}/opencode\n")).unwrap();
            assert_eq!(verified(), accepted);
        }
        assert!(!verify_opencode_files(&directory, owner.wrapping_add(1)));
        for mode in [0o444, 0o777] {
            std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(mode)).unwrap();
            assert!(!verified());
        }
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(&executable, b"changed").unwrap();
        assert!(!verified());
        std::fs::remove_file(&executable).unwrap();
        assert!(!verified());
        let other = temp.path().join("other");
        std::fs::write(&other, b"abc").unwrap();
        std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o555)).unwrap();
        symlink(other, executable).unwrap();
        assert!(!verified());
    }

    #[test]
    fn reports_only_exposed_tcp_ports_without_explicit_publication() {
        let image_config = ContainerImageConfig {
            exposed_ports: vec![
                "3000/tcp".to_string(),
                "8080".to_string(),
                "53/udp".to_string(),
            ],
            ..Default::default()
        };
        let options = BoxOptions {
            ports: vec![PortSpec {
                host_port: None,
                guest_port: 8080,
                protocol: PortProtocol::Tcp,
                host_ip: None,
            }],
            ..Default::default()
        };

        assert_eq!(
            unpublished_exposed_tcp_ports(&image_config, &options),
            vec![3000]
        );

        let disabled_options = BoxOptions {
            network: crate::runtime::options::NetworkSpec::Disabled,
            ..Default::default()
        };
        assert!(
            unpublished_exposed_tcp_ports(&image_config, &disabled_options).is_empty(),
            "disabled networking never created implicit EXPOSE listeners"
        );
    }

    #[test]
    fn configure_guest_rootfs_attaches_disk_read_only() {
        // The guest root must reject writes so a tenant workload that enters the
        // container by fork (without execve) cannot reopen the agent binary
        // through `/proc/<pid>/exe` for write (CVE-2019-5736). The rootfs is
        // now read-only by construction — attached as a read-only block device —
        // rather than remounted read-only after boot, so the regression guard
        // lives here, on the `read_only` attach flag.
        let disk_path = PathBuf::from("/tmp/fake-guest-rootfs.ext4");
        let rootfs = GuestRootfs::new(
            disk_path.clone(),
            Strategy::Disk {
                disk_path: disk_path.clone(),
                device_path: None,
            },
            None,
            None,
            vec![],
        )
        .unwrap();

        let mut volume_mgr = GuestVolumeManager::new();
        let configured = configure_guest_rootfs(rootfs, &mut volume_mgr).unwrap();

        // The attach happened and the strategy records the guest device path
        // (a fresh manager hands out /dev/vda first).
        match configured.strategy {
            Strategy::Disk { device_path, .. } => {
                assert_eq!(device_path.as_deref(), Some("/dev/vda"));
            }
            _ => panic!("expected disk-based strategy"),
        }

        let config = volume_mgr.build_vmm_config();
        let devices = config.block_devices.devices();
        assert_eq!(devices.len(), 1);
        assert!(
            devices[0].read_only,
            "guest rootfs must attach read-only (is_disk_read_only)"
        );
    }

    #[tokio::test]
    async fn volume_preparation_fast_path_respects_declared_and_options() {
        use crate::db::{BoxStore, Database};
        use crate::litebox::BoxManager;
        use crate::litebox::config::{BoxConfig, ContainerRuntimeConfig};
        use crate::litebox::state::BoxState;
        use crate::runtime::id::BoxIDMint;
        use crate::runtime::options::{MountSpec, RootfsSpec};
        use crate::runtime::types::ContainerID;
        use crate::volumes::LocalVolumeStore;
        use chrono::Utc;

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let db_path = dir.path().join("boxlite.db");
        let store = BoxStore::new(Database::open(&db_path).unwrap());
        let volume_store = LocalVolumeStore::new(
            dir.path().join("volumes"),
            BoxManager::new(BoxStore::new(Database::open(&db_path).unwrap())),
        )
        .unwrap();

        let empty_options = BoxOptions::default();

        // 1. None + empty options -> fast path returns (None, vec![]).
        let (declared_out, volumes_out) = prepare_volumes(None, &empty_options, &volume_store)
            .await
            .unwrap();
        assert!(declared_out.is_none());
        assert!(volumes_out.is_empty());

        // 2. Some(empty_declared) + empty options -> fast path preserves declared.
        let empty_id = BoxIDMint::mint();
        let empty_config = BoxConfig {
            id: empty_id.clone(),
            name: None,
            created_at: Utc::now(),
            container: ContainerRuntimeConfig {
                id: ContainerID::new(),
            },
            options: BoxOptions {
                rootfs: RootfsSpec::Image("alpine:latest".into()),
                ..Default::default()
            },
            engine_kind: VmmKind::Native,
            box_home: dir.path().join(empty_id.as_str()),
        };
        store.save(&empty_config, &BoxState::new()).unwrap();
        let empty_declared = store.mounts(empty_id.as_str()).unwrap();
        let (declared_out, volumes_out) =
            prepare_volumes(Some(empty_declared), &empty_options, &volume_store)
                .await
                .unwrap();
        assert!(
            declared_out
                .as_ref()
                .is_some_and(|mounts| mounts.declarations.is_empty()),
            "fast path must return empty Mounts unchanged"
        );
        assert!(volumes_out.is_empty());

        // 3. Some(empty_declared) + non-empty options -> resolves user volumes.
        let mount_src = dir.path().join("mount-src");
        std::fs::create_dir(&mount_src).unwrap();
        let with_mount = BoxOptions {
            mounts: vec![MountSpec::bind_mount(
                mount_src.to_string_lossy().as_ref(),
                "/work",
            )],
            ..Default::default()
        };
        let empty_declared = store.mounts(empty_id.as_str()).unwrap();
        let (declared_out, volumes_out) =
            prepare_volumes(Some(empty_declared), &with_mount, &volume_store)
                .await
                .unwrap();
        assert!(declared_out.is_some());
        assert_eq!(volumes_out.len(), 1);
        assert_eq!(volumes_out[0].guest_path, "/work");

        // 4. Some(non_empty_declared) + empty options -> still runs check_sources().
        let source_dir = dir.path().join("declared-src");
        std::fs::create_dir(&source_dir).unwrap();
        let declared_id = BoxIDMint::mint();
        let declared_config = BoxConfig {
            id: declared_id.clone(),
            name: None,
            created_at: Utc::now(),
            container: ContainerRuntimeConfig {
                id: ContainerID::new(),
            },
            options: BoxOptions {
                rootfs: RootfsSpec::Image("alpine:latest".into()),
                mounts: vec![MountSpec::bind_mount(
                    source_dir.to_string_lossy().as_ref(),
                    "/work",
                )],
                ..Default::default()
            },
            engine_kind: VmmKind::Native,
            box_home: dir.path().join(declared_id.as_str()),
        };
        store.save(&declared_config, &BoxState::new()).unwrap();

        // Removing the declared source directory after loading `Mounts` must fail via check_sources().
        let non_empty_declared = store.mounts(declared_id.as_str()).unwrap();
        std::fs::remove_dir(&source_dir).unwrap();
        let err = prepare_volumes(Some(non_empty_declared), &empty_options, &volume_store)
            .await
            .unwrap_err();
        assert!(
            matches!(err, BoxliteError::InvalidState(_)),
            "expected InvalidState when declared source is missing, got {err:?}"
        );

        // Replacing the declared source directory with a file after loading `Mounts` must also fail.
        std::fs::create_dir(&source_dir).unwrap();
        let non_empty_declared = store.mounts(declared_id.as_str()).unwrap();
        std::fs::remove_dir(&source_dir).unwrap();
        std::fs::write(&source_dir, b"not-a-dir").unwrap();
        let err = prepare_volumes(Some(non_empty_declared), &empty_options, &volume_store)
            .await
            .unwrap_err();
        assert!(
            matches!(err, BoxliteError::InvalidState(_)),
            "expected InvalidState when declared source is a file, got {err:?}"
        );
    }
}
