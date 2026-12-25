//! Task: VMM Spawn - Build config and start the boxlite-shim subprocess.
//!
//! Builds VMM InstanceSpec from prepared components, then spawns a new VM
//! subprocess and returns its handle for runtime operations.

use super::guest_connect::bind_ready_listener;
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
use crate::vmm::controller::ShimController;
use crate::vmm::{Entrypoint, InstanceSpec, PreparedKernel, VmHandle, VmmKind};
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

    pub(crate) async fn build_spec_for_test(
        ctx: &InitPipelineContext,
    ) -> BoxliteResult<InstanceSpec> {
        let inputs = VmmSpawnInputs::from_context(ctx)?;
        let (spec, _, _, _, _, _) = build_config(&ctx.config.id, &inputs, None).await?;
        Ok(spec)
    }
}

struct VmmSpawnInputs {
    outbound_policy: Option<crate::runtime::options::OutboundNetworkConfig>,
    options: BoxOptions,
    layout: BoxFilesystemLayout,
    container_image_config: Option<ContainerImageConfig>,
    prepared_kernel: Option<PreparedKernel>,
    container_disk_path: PathBuf,
    container_id: ContainerID,
    engine_kind: VmmKind,
    runtime: SharedRuntimeImpl,
    reuse_rootfs: bool,
    checkpoint_restore: bool,
    checkpoint_restore_guest_rootfs: Option<bool>,
    never_started: bool,
}

impl VmmSpawnInputs {
    fn from_context(ctx: &InitPipelineContext) -> BoxliteResult<Self> {
        let layout = ctx
            .layout
            .clone()
            .ok_or_else(|| BoxliteError::Internal("filesystem task must run first".into()))?;
        let checkpoint_restore = ctx.checkpoint_restore;
        let (container_image_config, prepared_kernel, container_disk_path) = if checkpoint_restore {
            (None, None, layout.disk_path())
        } else {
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
            (
                Some(container_image_config),
                prepared_kernel,
                container_disk_path,
            )
        };

        Ok(Self {
            outbound_policy: ctx.outbound_policy.clone(),
            options: ctx.config.options.clone(),
            layout,
            container_image_config,
            prepared_kernel,
            container_disk_path,
            container_id: ctx.config.container.id.clone(),
            engine_kind: ctx.config.engine_kind,
            runtime: ctx.runtime.clone(),
            reuse_rootfs: ctx.reuse_rootfs,
            checkpoint_restore,
            checkpoint_restore_guest_rootfs: ctx.checkpoint_restore_guest_rootfs,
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

        if inputs.checkpoint_restore && !inputs.container_disk_path.exists() {
            let err = BoxliteError::Storage(format!(
                "Checkpoint container disk not found at {}",
                inputs.container_disk_path.display()
            ));
            log_task_error(&box_id, task_name, &err);
            return Err(err);
        }

        if inputs.checkpoint_restore && !inputs.options.secrets.is_empty() {
            let err = BoxliteError::Unsupported(
                "full memory checkpoint restore is not supported for boxes with secrets".into(),
            );
            log_task_error(&box_id, task_name, &err);
            return Err(err);
        }

        // Build config and get outputs
        let (instance_spec, volume_mgr, rootfs_init, container_mounts, network_backend, confirmed) =
            build_config(&box_id, &inputs, declared)
                .await
                .inspect_err(|e| log_task_error(&box_id, task_name, e))?;

        // The guest sends Ready once, so listen before it can start.
        // Restored guests do not emit a cold-boot ready signal.
        let ready_listener = if inputs.checkpoint_restore {
            None
        } else {
            Some(
                bind_ready_listener(&instance_spec.ready_transport)
                    .inspect_err(|e| log_task_error(&box_id, task_name, e))?,
            )
        };
        let ca_cert_pem = instance_spec
            .network_backend_spec
            .as_ref()
            .and_then(|s| s.ca_cert_pem.clone());

        use crate::litebox::checkpoint::LaunchDisks;
        let eligible = inputs
            .engine_kind
            .validate_memory_checkpoint("restore", instance_spec.nested_virtualization);
        if inputs.checkpoint_restore {
            eligible
                .as_ref()
                .map_err(|e| BoxliteError::Unsupported(e.to_string()))?;
        }
        // Static `volumes` and `mounts` attach through virtio-fs (`fs_shares`),
        // while `LaunchDisks::pin` validates the `[vda, vdb]` block disks.
        let mut disks = if eligible.is_ok() {
            let pin = LaunchDisks::pin(
                &instance_spec,
                &inputs.layout,
                &inputs.runtime.layout.bases_dir(),
            );
            if inputs.checkpoint_restore {
                Some(pin?)
            } else {
                pin.ok()
            }
        } else {
            None
        };

        // BoxBuilder checked the previous PID under the Box lifecycle lock.
        // Recovery can clear both shim.pid and started_at on a stopped box.
        if let Some(backend) = &network_backend
            && (!inputs.never_started
                || inputs.reuse_rootfs
                || inputs.checkpoint_restore
                || crate::util::PidFileReader::at(inputs.layout.pid_file_path())
                    .read()
                    .is_ok())
        {
            // A Linux launcher can exit before its sandbox drains.
            crate::jailer::verify_jailed_cgroup_empty_if_available(&box_id)?;
            backend.prepare_restart()?;
        }

        let (vm, mut ctx) = if inputs.checkpoint_restore {
            let controller = build_controller(&box_id, &inputs)?;
            let pinned = disks.take().ok_or_else(|| {
                BoxliteError::InvalidState("missing restore disk generation".into())
            })?;
            // Never introduce a cancellation point between receiving the handle
            // and giving cleanup authority to the guard.
            let mut ctx = ctx.lock().await;
            let vm = VmHandle::start_restore(&controller, instance_spec, |pid| {
                deliver_restore_permit(
                    &inputs.runtime,
                    &box_id,
                    &inputs.layout,
                    pinned,
                    pid,
                    &mut ctx.guard,
                )
            })
            .await
            .map_err(BoxliteError::from)
            .inspect_err(|e| log_task_error(&box_id, task_name, e))?;
            (vm, ctx)
        } else {
            let vm = spawn_vm(&box_id, instance_spec, &inputs)
                .await
                .inspect_err(|e| log_task_error(&box_id, task_name, e))?;
            // Never introduce a cancellation point between receiving the handle
            // and giving cleanup authority to the guard.
            let ctx = ctx.lock().await;
            (vm, ctx)
        };
        let pid = vm.pid();
        ctx.guard.set_vm(vm);
        ctx.ready_listener = ready_listener;
        if let Some(disks) = disks {
            ctx.guard.checkpoint_disks = disks.bind(&inputs.layout, pid).ok();
        }
        if inputs.checkpoint_restore {
            ctx.container_disk = Some(crate::disk::Disk::new(
                inputs.container_disk_path.clone(),
                crate::disk::DiskFormat::Qcow2,
                true,
            ));
        }
        ctx.volume_mgr = Some(volume_mgr);
        ctx.rootfs_init = Some(rootfs_init);
        ctx.container_mounts = Some(container_mounts);
        // What the guest records for the declared directories, published once the box is up.
        ctx.confirmed = confirmed;
        // Hand the box's one network backend to LiveState assembly (init/mod.rs).
        ctx.network_backend = network_backend;
        // Store CA cert PEM for Container.Init gRPC (passed as CACert proto field)
        ctx.ca_cert_pem = ca_cert_pem;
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
        options,
        layout,
        container_image_config,
        prepared_kernel,
        container_disk_path,
        container_id,
        engine_kind,
        runtime,
        reuse_rootfs,
        checkpoint_restore,
        checkpoint_restore_guest_rootfs,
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
    if *checkpoint_restore {
        boxlite_shared::layout::SharedGuestLayout::new(layout.mounts_dir())
            .container(container_id.as_str())
            .prepare()?;
    }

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
    //    never reached Running yet (e.g. first start failed after creating disk),
    //    unless restoring from a memory checkpoint.
    //    - Fresh start / never-started retry with custom size: resize2fs expands filesystem
    //    - Restart of a previously started box / checkpoint restore: filesystem already resized, skip resize
    let need_resize =
        options.disk_size_gb.is_some() && (!reuse_rootfs || *never_started) && !*checkpoint_restore;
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

    use crate::litebox::init::types::ResolvedShareKind;
    let aggregate = crate::vmm::VmHandle::engine_capabilities(*engine_kind).aggregate_mounts;
    if aggregate {
        let files = user_volumes.iter().filter_map(|vol| match &vol.kind {
            ResolvedShareKind::SingleFile { file_name } => {
                Some((vol.tag.as_str(), file_name.as_str()))
            }
            _ => None,
        });
        crate::volumes::clear_shared_staging(&layout.mounts_dir(), files)?;
    }
    let mut volume_access = Vec::new();
    let mut container_mgr = ContainerVolumeManager::new(&mut volume_mgr);
    for vol in &user_volumes {
        // The share directory and payload describe one resolved mount kind.
        // Single files get an isolated staged directory; managed subdirectories
        // stay inside the volume payload and are pinned by the guest.
        let (share_dir, payload, needs_grant) = match &vol.kind {
            ResolvedShareKind::Directory => (
                vol.host_path.clone(),
                crate::volumes::ContainerMountPayload::WholeDirectory,
                false,
            ),
            ResolvedShareKind::SingleFile { file_name } => {
                let staging_dir = layout.single_file_dir(&vol.tag, aggregate);
                stage_single_file(&staging_dir, &vol.host_path, file_name, vol.read_only)?;
                (
                    staging_dir,
                    crate::volumes::ContainerMountPayload::SingleFile {
                        file_name: file_name.clone(),
                    },
                    aggregate,
                )
            }
            ResolvedShareKind::ManagedDirectory => (
                vol.host_path.clone(),
                crate::volumes::ContainerMountPayload::WholeDirectory,
                true,
            ),
            ResolvedShareKind::ManagedSubDirectory { sub_path } => (
                vol.host_path.clone(),
                crate::volumes::ContainerMountPayload::ManagedSubDirectory {
                    sub_path: sub_path.clone(),
                    create_missing: vol.create_missing,
                },
                true,
            ),
        };
        if needs_grant {
            volume_access.push(crate::jailer::PathAccess {
                path: share_dir.clone(),
                writable: !vol.read_only,
            });
        }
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
    let mut container_mounts = container_mgr.build_container_mounts();
    let confirmed = declared
        .as_ref()
        .map(|declared| declared.record(&mut container_mounts, &options.advanced))
        .unwrap_or_default();

    let (guest_rootfs, checkpoint_restore) = if *checkpoint_restore {
        let checkpoint_dir = layout.checkpoint_dir();
        let files = crate::vmm::CheckpointFiles::in_dir(&checkpoint_dir);
        let guest_rootfs_path = checkpoint_dir.join(crate::litebox::archive::GUEST_ROOTFS_FILENAME);
        validate_checkpoint_regular_file("state", &files.state_path)?;
        validate_checkpoint_regular_file("memory", &files.memory_path)?;
        // Legacy DB rows created before `pending_memory_restore_guest_rootfs`
        // existed default to expecting `guest-rootfs.ext4`.
        let expect_guest_rootfs = checkpoint_restore_guest_rootfs.unwrap_or(true);
        if expect_guest_rootfs {
            validate_checkpoint_regular_file("guest rootfs", &guest_rootfs_path)?;
            let guest_rootfs = GuestRootfs::new(
                guest_rootfs_path.clone(),
                Strategy::Disk {
                    disk_path: guest_rootfs_path,
                    device_path: None,
                },
                None,
                None,
                Vec::new(),
            )?;
            (
                Some(configure_guest_rootfs(guest_rootfs, &mut volume_mgr)?),
                Some(files),
            )
        } else {
            match guest_rootfs_path.symlink_metadata() {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (None, Some(files)),
                Ok(_) => {
                    return Err(BoxliteError::InvalidState(
                        "unexpected checkpoint guest rootfs for diskless native restore".into(),
                    ));
                }
                Err(error) => {
                    return Err(BoxliteError::Storage(format!(
                        "failed to inspect checkpoint guest rootfs {}: {error}",
                        guest_rootfs_path.display()
                    )));
                }
            }
        }
    } else {
        // Native boots from its built-in (or custom kernel) initramfs without a guest rootfs disk.
        let guest_rootfs = match engine_kind {
            VmmKind::Native => None,
            _ => {
                let guest_rootfs = runtime
                    .guest_rootfs
                    .get()
                    .ok_or_else(|| BoxliteError::Internal("guest_rootfs not initialized".into()))?
                    .clone();
                Some(configure_guest_rootfs(guest_rootfs, &mut volume_mgr)?)
            }
        };
        (guest_rootfs, None)
    };

    // Build VMM config from volume manager
    let vmm_config = volume_mgr.build_vmm_config();

    // Guest entrypoint
    let guest_entrypoint =
        build_guest_entrypoint(&transport, &ready_transport, guest_rootfs.as_ref(), options)?;

    // The box's one network backend: it produces the wire spec now, and is
    // threaded on to LiveState (via the init ctx) for runtime control.
    if let Some(container_image_config) = container_image_config {
        warn_unpublished_exposed_ports(container_image_config, options);
    }
    if options.advanced.vmm.unwrap_or_default() != crate::vmm::VmmKind::Native {
        warn_cpus_beyond_guest_kernel(options);
    }
    let network_backend =
        build_network_backend(options, layout, runtime, outbound_policy.as_ref())?;
    let network_backend_spec = network_backend.as_ref().map(|backend| backend.spec());

    // Assemble VMM instance spec
    #[cfg_attr(
        not(all(target_os = "linux", target_arch = "x86_64")),
        allow(unused_mut)
    )]
    let mut instance_spec = InstanceSpec {
        engine: *engine_kind,
        // Box identification and security
        box_id: box_id.to_string(),
        security: options.advanced.security.clone(),
        nested_virtualization: options.advanced.nested_virtualization,
        // VM resources
        cpus: options.cpu_count()?.map(|cpu| cpu.vcpus()),
        max_cpus: options.max_cpus,
        memory_mib: options.memory_mib,
        hotplug_mib: options.native_hotplug_mib(*engine_kind),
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
        checkpoint_restore,
    };

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    maybe_disable_hotplug_for_cmdline_budget(box_id, &mut instance_spec, options, || {
        Ok(runtime
            .box_manager
            .memory_resize_for_startup(box_id)?
            .map(|state| state.completed_mib))
    })?;

    Ok((
        instance_spec,
        volume_mgr,
        rootfs_init,
        container_mounts,
        network_backend,
        confirmed,
    ))
}

/// Disables the default native memory hotplug window when prepending its
/// kernel parameters and MMIO slot would push an otherwise valid command line
/// to or past the 2048-byte Linux x86_64 limit, unless the box has a persisted
/// memory resize target above `boot_mib` that must be restored.
#[cfg_attr(
    not(any(test, all(target_os = "linux", target_arch = "x86_64"))),
    allow(dead_code)
)]
fn maybe_disable_hotplug_for_cmdline_budget(
    box_id: &BoxID,
    instance_spec: &mut InstanceSpec,
    options: &BoxOptions,
    persisted_completed_mib: impl FnOnce() -> BoxliteResult<Option<u32>>,
) -> BoxliteResult<()> {
    if instance_spec.engine != VmmKind::Native || instance_spec.hotplug_mib == 0 {
        return Ok(());
    }
    if !crate::vmm::native_cmdline::hotplug_exceeds_cmdline_budget(instance_spec) {
        return Ok(());
    }
    let boot_mib = options
        .memory_mib
        .unwrap_or(crate::runtime::constants::vm_defaults::DEFAULT_MEMORY_MIB);
    if persisted_completed_mib()?.is_some_and(|completed_mib| completed_mib != boot_mib) {
        return Ok(());
    }
    tracing::warn!(
        box_id = %box_id,
        hotplug_mib = instance_spec.hotplug_mib,
        "disabling default native memory hotplug window because the kernel command line would reach the 2048-byte limit"
    );
    instance_spec.hotplug_mib = 0;
    Ok(())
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
    guest_rootfs: Option<&GuestRootfs>,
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
    if let Some(guest_rootfs) = guest_rootfs {
        for (key, value) in &guest_rootfs.env {
            builder.with_env(key, value);
        }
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
pub(in crate::litebox) fn build_network_backend(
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

/// Validate that a staged checkpoint file exists and is a regular non-symlink file.
fn validate_checkpoint_regular_file(label: &str, path: &std::path::Path) -> BoxliteResult<()> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| {
        BoxliteError::Storage(format!(
            "Checkpoint {label} not found at {}: {e}",
            path.display()
        ))
    })?;
    if !meta.file_type().is_file() {
        return Err(BoxliteError::Storage(format!(
            "Checkpoint {label} at {} must be a regular non-symlink file",
            path.display()
        )));
    }
    Ok(())
}

/// Synchronously commit the single-use DB restore latch before the shim reads
/// its launch configuration from stdin.
pub(in crate::litebox) fn deliver_restore_permit(
    runtime: &SharedRuntimeImpl,
    box_id: &BoxID,
    layout: &BoxFilesystemLayout,
    pinned: crate::litebox::checkpoint::LaunchDisks,
    pid: u32,
    guard: &mut crate::litebox::init::types::CleanupGuard,
) -> BoxliteResult<()> {
    let running = pinned.bind(layout, pid)?;
    runtime.box_manager.consume_memory_restore(box_id, pid)?;
    guard.mark_checkpoint_restore_spawned();
    guard.checkpoint_disks = Some(running);
    Ok(())
}

/// Create a shim controller for this box.
fn build_controller(box_id: &BoxID, inputs: &VmmSpawnInputs) -> BoxliteResult<ShimController> {
    ShimController::new(
        find_binary("boxlite-shim")?,
        inputs.engine_kind,
        box_id.clone(),
        inputs.options.clone(),
        inputs.layout.clone(),
    )
}

/// Spawn the VM subprocess and return its handle. Both engines start through
/// `VmHandle::start`, which records the identity stop and recovery verify.
async fn spawn_vm(
    box_id: &BoxID,
    config: InstanceSpec,
    inputs: &VmmSpawnInputs,
) -> BoxliteResult<VmHandle> {
    #[cfg(test)]
    if let Ok(result) = tests::START_VM.try_with(|start| start(&config)) {
        result?;
        return Ok(VmHandle::from_pid(crate::vmm::VmIdentity {
            box_id: box_id.clone(),
            layout: inputs.layout.clone(),
            engine: inputs.engine_kind,
            process: crate::util::PidRecord::current(),
        }));
    }

    let controller = build_controller(box_id, inputs)?;

    Ok(VmHandle::start(&controller, config).await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::images::ContainerImageConfig;
    use crate::runtime::options::{PortProtocol, PortSpec};

    tokio::task_local! {
        pub(super) static START_VM: fn(&InstanceSpec) -> BoxliteResult<()>;
    }

    #[cfg(feature = "gvproxy")]
    #[tokio::test]
    async fn gvproxy_restart_preserves_occupied_paths_and_recovers_stale_sockets() {
        use std::os::unix::fs::MetadataExt;
        use std::os::unix::net::{UnixDatagram, UnixListener};

        for occupied in [
            "stale",
            "retry",
            "recovered",
            "fresh",
            "data",
            "control",
            "file",
            "symlink",
        ] {
            let dir = tempfile::tempdir_in("/tmp").unwrap();
            let (ctx, layout, _) =
                super::super::guest_connect::tests::test_guest_connect_ctx(dir.path(), false);
            {
                let mut ctx = ctx.lock().await;
                ctx.config.options.network = NetworkSpec::default();
                ctx.never_started = matches!(occupied, "retry" | "recovered" | "fresh");
                ctx.reuse_rootfs = occupied == "recovered";
            }
            if occupied == "retry" {
                std::fs::write(layout.pid_file_path(), "99999999\n123\n").unwrap();
            }
            let data = layout.net_backend_socket_path();
            let control = crate::net::gvproxy::control_socket_path(&data);
            let listener = (occupied == "control").then_some(UnixListener::bind(&control).unwrap());
            let mut peer = None;
            match occupied {
                "file" => std::fs::write(&data, "not a socket").unwrap(),
                "symlink" => std::os::unix::fs::symlink(&control, &data).unwrap(),
                _ => {
                    peer = (occupied == "data").then_some(UnixDatagram::bind(&data).unwrap());
                }
            }
            let inodes = || {
                [
                    data.symlink_metadata().unwrap().ino(),
                    control.symlink_metadata().unwrap().ino(),
                ]
            };
            let before = inodes();
            let result = START_VM
                .scope(
                    |spec| {
                        let network = spec.network_backend_spec.as_ref().unwrap();
                        crate::net::gvproxy::GvproxyInstance::from_config(network)?;
                        Ok(())
                    },
                    Box::new(VmmSpawnTask).run(ctx),
                )
                .await;
            if matches!(occupied, "stale" | "retry" | "recovered") {
                result.expect("stale sockets should not block a restart");
            } else {
                assert!(result.is_err(), "overwrote protected {occupied} path");
                assert_eq!(inodes(), before);
            }
            if let Some(listener) = listener {
                listener.set_nonblocking(true).unwrap();
                assert_eq!(
                    listener.accept().unwrap_err().kind(),
                    std::io::ErrorKind::WouldBlock
                );
            }
            drop(peer);
            layout.sockets().remove();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn guest_ready_sent_at_vm_start_is_accepted() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let (ctx, layout, _) =
            super::super::guest_connect::tests::test_guest_connect_ctx(dir.path(), false);
        let result = async {
            START_VM
                .scope(
                    |spec| {
                        let BoxTransport::Unix { socket_path } = &spec.ready_transport else {
                            panic!()
                        };
                        drop(std::os::unix::net::UnixStream::connect(socket_path).unwrap());
                        Ok(())
                    },
                    Box::new(VmmSpawnTask).run(ctx.clone()),
                )
                .await?;
            Box::new(super::super::guest_connect::GuestConnectTask)
                .run(ctx)
                .await
        }
        .await;
        layout.sockets().remove();
        result.expect("GuestConnect must accept the Ready sent during VM start");
    }

    #[tokio::test]
    async fn spawn_vm_failure_releases_ready_listener_and_allows_rebind() {
        use std::os::unix::net::UnixStream;
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let (ctx, layout, config) =
            super::super::guest_connect::tests::test_guest_connect_ctx(dir.path(), false);
        let ready_transport = config.ready_transport();
        let BoxTransport::Unix { socket_path } = &ready_transport else {
            panic!()
        };
        let result = START_VM
            .scope(
                |_| Err(BoxliteError::Engine("simulated fail".into())),
                Box::new(VmmSpawnTask).run(ctx.clone()),
            )
            .await;
        let rebind_ok = result.is_err() && ctx.lock().await.ready_listener.is_none() && {
            assert_eq!(
                UnixStream::connect(socket_path).unwrap_err().kind(),
                std::io::ErrorKind::ConnectionRefused
            );
            let _l = bind_ready_listener(&ready_transport).unwrap();
            UnixStream::connect(socket_path).is_ok()
        };
        layout.sockets().remove();
        assert!(result.is_err() && rebind_ok);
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
    async fn native_vmm_spawn_omits_guest_rootfs_and_attaches_only_vda() {
        use crate::litebox::{config::*, init::types::*};
        use crate::runtime::{
            id::BoxIDMint, layout::FsLayoutConfig, options::*, rt_impl::RuntimeImpl,
        };

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: dir.path().join("rt"),
            ..Default::default()
        })
        .unwrap();
        assert!(runtime.guest_rootfs.get().is_none());

        let id = BoxIDMint::mint();
        let box_home = dir.path().join(id.as_str());
        let layout = BoxFilesystemLayout::new(
            box_home.clone(),
            FsLayoutConfig::without_bind_mount(),
            false,
        );
        layout.prepare().unwrap();

        let config = BoxConfig {
            id,
            name: None,
            created_at: chrono::Utc::now(),
            container: ContainerRuntimeConfig {
                id: crate::ContainerID::new(),
            },
            options: BoxOptions {
                network: NetworkSpec::Disabled,
                ..Default::default()
            },
            engine_kind: VmmKind::Native,
            box_home,
        };
        let mut ctx = InitPipelineContext::new(config, runtime, false, false, None);
        ctx.guard.disarm();
        ctx.layout = Some(layout.clone());
        ctx.boot_assets = Some(PreparedBootAssets::default());
        ctx.container_image_config = Some(Default::default());
        ctx.container_disk = Some(crate::disk::Disk::new(
            layout.disk_path(),
            crate::disk::DiskFormat::Qcow2,
            true,
        ));
        let ctx = std::sync::Arc::new(tokio::sync::Mutex::new(ctx));

        let result = START_VM
            .scope(
                |spec| {
                    assert!(
                        spec.guest_rootfs.is_none(),
                        "native InstanceSpec must omit guest_rootfs"
                    );
                    let block_ids: Vec<&str> = spec
                        .block_devices
                        .devices()
                        .iter()
                        .map(|d| d.block_id.as_str())
                        .collect();
                    assert_eq!(block_ids, vec!["vda"]);
                    assert_eq!(
                        spec.guest_entrypoint.executable,
                        format!("{}/boxlite-guest", guest_paths::BIN_DIR)
                    );
                    Ok(())
                },
                Box::new(VmmSpawnTask).run(ctx),
            )
            .await;

        layout.sockets().remove();
        result.expect("native VmmSpawnTask must succeed without runtime.guest_rootfs");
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

    #[test]
    fn cmdline_budget_disables_default_hotplug_only_without_persisted_resize_target() {
        use crate::experimental::custom_kernel::KernelFormat;
        use crate::runtime::id::BoxIDMint;
        use crate::vmm::native_cmdline::{MAX_CMDLINE_BYTES, announced_cmdline_len};

        let box_id = BoxIDMint::mint();
        let options = BoxOptions {
            memory_mib: Some(512),
            ..Default::default()
        };

        let make_near_limit_spec = || {
            let mut spec = crate::vmm::tests::instance_spec();
            spec.engine = VmmKind::Native;
            spec.box_id = box_id.to_string();
            spec.memory_mib = Some(512);
            spec.hotplug_mib = 3584;
            spec.guest_rootfs = None;
            spec.kernel = Some(PreparedKernel {
                path: PathBuf::from("/tmp/vmlinux"),
                format: KernelFormat::Elf,
                initramfs: None,
                command_line: Some("console=hvc0 a".to_string()),
            });
            let base_len = announced_cmdline_len(&spec, false);
            let pad = "a".repeat(MAX_CMDLINE_BYTES - 1 - base_len + 1);
            spec.kernel.as_mut().unwrap().command_line = Some(format!("console=hvc0 {pad}"));
            assert_eq!(announced_cmdline_len(&spec, false), MAX_CMDLINE_BYTES - 1);
            assert!(announced_cmdline_len(&spec, true) >= MAX_CMDLINE_BYTES);
            spec
        };

        // 1. No persisted resize target -> hotplug_mib degrades to 0.
        let mut spec = make_near_limit_spec();
        maybe_disable_hotplug_for_cmdline_budget(&box_id, &mut spec, &options, || Ok(None))
            .unwrap();
        assert_eq!(spec.hotplug_mib, 0);

        // 2. Persisted resize target equal to boot_mib (512) -> hotplug_mib still degrades to 0.
        let mut spec = make_near_limit_spec();
        maybe_disable_hotplug_for_cmdline_budget(&box_id, &mut spec, &options, || Ok(Some(512)))
            .unwrap();
        assert_eq!(spec.hotplug_mib, 0);

        // 3. Persisted resize target above boot_mib (1024) -> keep hotplug_mib > 0 so boot rejects.
        let mut spec = make_near_limit_spec();
        maybe_disable_hotplug_for_cmdline_budget(&box_id, &mut spec, &options, || Ok(Some(1024)))
            .unwrap();
        assert_eq!(spec.hotplug_mib, 3584);
    }
}
