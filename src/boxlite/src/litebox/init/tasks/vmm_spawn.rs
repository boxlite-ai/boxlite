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
use crate::vmm::controller::{ManagedStart, ShimController};
use crate::vmm::shim_launch::Launch;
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

struct ManagedBoot {
    launch: Launch,
    pin: Option<std::sync::Arc<parking_lot::Mutex<crate::db::proxy::Pin>>>,
    admission: InitCtx,
}

struct VmmSpawnInputs {
    managed: Option<ManagedBoot>,
    outbound_policy: Option<crate::runtime::options::OutboundNetworkConfig>,
    options: BoxOptions,
    layout: BoxFilesystemLayout,
    container_image_config: Option<ContainerImageConfig>,
    prepared_kernel: Option<PreparedKernel>,
    boot_assets_deferred: bool,
    container_disk_path: PathBuf,
    container_base_disk: Option<crate::litebox::init::types::ContainerBaseDisk>,
    container_id: ContainerID,
    engine_kind: VmmKind,
    runtime: SharedRuntimeImpl,
    reuse_rootfs: bool,
    checkpoint_restore: bool,
    checkpoint_restore_guest_rootfs: Option<bool>,
    never_started: bool,
    persisted_disk_resized: bool,
    auto_start: bool,
    skip_app_snapshot: bool,
}

impl ManagedBoot {
    // Each shim gets the current network, including a cold retry after a failed restore.
    fn start(&self, id: &BoxID, runtime: &SharedRuntimeImpl) -> ManagedStart<'_> {
        let admission = self.admission.clone();
        let pin = self.pin.clone();
        let store = runtime.box_manager.store().clone();
        let id = id.clone();
        ManagedStart {
            launch: &self.launch,
            record: Box::new(move |pid| {
                // Cancellation must not release lifecycle admission during the SQLite write.
                let _admission = admission;
                if let Some(pin) = pin {
                    store.record_proxy_child(id.as_str(), &mut pin.lock(), pid)?;
                }
                Ok(())
            }),
        }
    }
}

impl VmmSpawnInputs {
    fn from_context(ctx: &InitPipelineContext) -> BoxliteResult<Self> {
        let layout = ctx
            .layout
            .clone()
            .ok_or_else(|| BoxliteError::Internal("filesystem task must run first".into()))?;
        let checkpoint_restore = ctx.checkpoint_restore;
        let (container_image_config, prepared_kernel, boot_assets_deferred, container_disk_path) =
            if checkpoint_restore {
                (None, None, false, layout.disk_path())
            } else {
                let container_image_config = ctx
                    .container_image_config
                    .clone()
                    .ok_or_else(|| BoxliteError::Internal("rootfs task must run first".into()))?;
                let boot_assets = ctx.boot_assets.as_ref().ok_or_else(|| {
                    BoxliteError::Internal("boot assets task must run first".into())
                })?;
                let prepared_kernel = boot_assets.kernel.clone();
                let boot_assets_deferred = boot_assets.deferred_stage;
                let container_disk_path = match (&ctx.container_disk, &ctx.container_base_disk) {
                    (Some(disk), _) => disk.path().to_path_buf(),
                    (None, Some(_)) => layout.disk_path(),
                    (None, None) => {
                        return Err(BoxliteError::Internal("rootfs task must run first".into()));
                    }
                };
                (
                    Some(container_image_config),
                    prepared_kernel,
                    boot_assets_deferred,
                    container_disk_path,
                )
            };

        Ok(Self {
            managed: None,
            outbound_policy: ctx.outbound_policy.clone(),
            options: ctx.config.options.clone(),
            layout,
            container_image_config,
            prepared_kernel,
            boot_assets_deferred,
            container_disk_path,
            container_base_disk: ctx.container_base_disk.clone(),
            container_id: ctx.config.container.id.clone(),
            engine_kind: ctx.config.engine_kind,
            runtime: ctx.runtime.clone(),
            reuse_rootfs: ctx.reuse_rootfs,
            checkpoint_restore,
            checkpoint_restore_guest_rootfs: ctx.checkpoint_restore_guest_rootfs,
            never_started: ctx.never_started,
            persisted_disk_resized: ctx.persisted_disk_resized,
            auto_start: ctx.auto_start,
            skip_app_snapshot: ctx.skip_app_snapshot,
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
            let mut state = ctx.lock().await;
            let mut inputs = VmmSpawnInputs::from_context(&state)?;
            if let Some(boot) = state.proxy_boot.take() {
                let pin = state.proxy_pin.take();
                if inputs.checkpoint_restore
                    || matches!(boot.launch, Launch::Bound { .. }) != pin.is_some()
                {
                    return Err(BoxliteError::InvalidState(
                        "Invalid managed launch grant".into(),
                    ));
                }
                inputs.managed = Some(ManagedBoot {
                    launch: boot.launch,
                    pin: pin.map(|p| std::sync::Arc::new(parking_lot::Mutex::new(p))),
                    admission: ctx.clone(),
                });
            }
            (inputs, state.declared.take())
        };
        let declared_mounts_eligible = declared
            .as_ref()
            .is_none_or(|mounts| mounts.has_only_plain_creation_volumes());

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
        let (
            mut instance_spec,
            volume_mgr,
            rootfs_init,
            container_mounts,
            network_backend,
            confirmed,
        ) = build_config(&box_id, &inputs, declared)
            .await
            .inspect_err(|e| log_task_error(&box_id, task_name, e))?;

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
        // while `LaunchDisks::pin` validates the block disks (`[vda]` or `[vda, vdb]`).
        let mut disks = if eligible.is_ok() && inputs.container_base_disk.is_none() {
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

        let mut deferred_disk: Option<crate::disk::Disk> = None;
        let mut bound_checkpoint_disks: Option<crate::litebox::checkpoint::RunningDisks> = None;
        let mut persist_deferred_after_vm = false;
        let mut skip_ready_wait = false;
        let mut skip_guest_init = false;
        let mut app_snapshot_container_id: Option<ContainerID> = None;

        let (ready_listener, vm, mut ctx) = if inputs.checkpoint_restore {
            let controller = build_controller(&box_id, &inputs)?;
            let pinned = disks.take().ok_or_else(|| {
                BoxliteError::InvalidState("missing restore disk generation".into())
            })?;
            // Never introduce a cancellation point between receiving the handle
            // and giving cleanup authority to the guard.
            let mut ctx = ctx.lock().await;
            let vm = VmHandle::start_restore(&controller, instance_spec, None, |pid| {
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
            .map_err(|e| BoxliteError::from(e.into_vmm_error()))
            .inspect_err(|e| log_task_error(&box_id, task_name, e))?;
            (None, vm, ctx)
        } else if let Some(base_disk) = inputs.container_base_disk.as_ref() {
            let candidate_profiles = if !inputs.skip_app_snapshot {
                super::snapshot_template::find_eligible_app_snapshot_profiles(
                    inputs.runtime.app_snapshots(),
                    inputs.runtime.app_snapshot_search_registries(),
                    &box_id,
                    &instance_spec,
                    &inputs.options,
                    inputs.outbound_policy.as_ref(),
                    &rootfs_init,
                    inputs.reuse_rootfs,
                    inputs.auto_start,
                    declared_mounts_eligible,
                )
            } else {
                Vec::new()
            };
            let outcome = if !candidate_profiles.is_empty() {
                spawn_with_app_snapshot(
                    &ctx,
                    &box_id,
                    task_name,
                    base_disk,
                    &mut instance_spec,
                    &inputs,
                    &container_mounts,
                    &candidate_profiles,
                )
                .await?
            } else {
                spawn_cold_from_base_disk(
                    &ctx,
                    &box_id,
                    task_name,
                    base_disk,
                    &mut instance_spec,
                    &inputs,
                )
                .await?
            };
            deferred_disk = outcome.disk;
            bound_checkpoint_disks = outcome.bound_checkpoint_disks;
            if let Some(pinned) = outcome.pinned_disks {
                disks = Some(pinned);
            }
            persist_deferred_after_vm = outcome.persist_after_vm;
            skip_ready_wait = outcome.skip_ready_wait;
            skip_guest_init = outcome.skip_guest_init;
            app_snapshot_container_id = outcome.app_snapshot_container_id;
            // Never introduce a cancellation point between receiving the handle
            // and giving cleanup authority to the guard.
            let ctx = ctx.lock().await;
            (outcome.ready_listener, outcome.vm, ctx)
        } else {
            ensure_boot_assets_staged(&ctx, &box_id, task_name, &inputs, &mut instance_spec)
                .await?;
            // The guest sends Ready once, so listen before it can start.
            let ready_listener = Some(
                bind_ready_listener(&instance_spec.ready_transport)
                    .inspect_err(|e| log_task_error(&box_id, task_name, e))?,
            );
            let vm = spawn_vm(&box_id, instance_spec, &inputs)
                .await
                .inspect_err(|e| log_task_error(&box_id, task_name, e))?;
            let ctx = ctx.lock().await;
            (ready_listener, vm, ctx)
        };
        let pid = vm.pid();
        ctx.guard.set_vm(vm);
        ctx.ready_listener = ready_listener;
        if let Some(bound) = bound_checkpoint_disks {
            ctx.guard.checkpoint_disks = Some(bound);
        } else if let Some(disks) = disks {
            ctx.guard.checkpoint_disks = disks.bind(&inputs.layout, pid).ok();
        }
        if inputs.checkpoint_restore {
            ctx.container_disk = Some(crate::disk::Disk::new(
                inputs.container_disk_path.clone(),
                crate::disk::DiskFormat::Qcow2,
                true,
            ));
        } else if let Some(disk) = deferred_disk {
            // Container rootfs COW disks must persist across stop()/start(),
            // matching ContainerRootfsTask and checkpoint restore. Mark persistent
            // and record guard state before any `persist_rootfs_initialized` call.
            let disk_path = disk.leak();
            ctx.container_disk = Some(crate::disk::Disk::new(
                disk_path,
                crate::disk::DiskFormat::Qcow2,
                true,
            ));
            ctx.guard.mark_rootfs_initialized();
            if let Some(base_disk) = inputs.container_base_disk.as_ref() {
                ctx.guard
                    .set_resolved_image(base_disk.resolved_image.clone());
            }
        }
        ctx.skip_ready_wait = skip_ready_wait;
        ctx.skip_guest_init = skip_guest_init;
        ctx.app_snapshot_container_id = app_snapshot_container_id;
        ctx.volume_mgr = Some(volume_mgr);
        ctx.rootfs_init = Some(rootfs_init);
        ctx.container_mounts = Some(container_mounts);
        // App-snapshot post-restore mounts are attached unrecorded in the guest,
        // so clear host `confirmed` entries (mirroring `GuestInitTask`) so online
        // removal never references a mount identity the guest does not hold.
        ctx.confirmed = if ctx.app_snapshot_container_id.is_some() {
            std::collections::BTreeMap::new()
        } else {
            confirmed
        };
        // Hand the box's one network backend to LiveState assembly (init/mod.rs).
        ctx.network_backend = network_backend;
        // Store CA cert PEM for Container.Init gRPC (passed as CACert proto field)
        ctx.ca_cert_pem = ca_cert_pem;
        drop(ctx);

        if persist_deferred_after_vm && let Some(base_disk) = inputs.container_base_disk.as_ref() {
            persist_deferred_rootfs_if_needed(
                &inputs.runtime,
                &box_id,
                task_name,
                base_disk.resolved_image.clone(),
                persist_deferred_after_vm,
            )
            .await?;
        }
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
        managed: _,
        outbound_policy,
        options,
        layout,
        container_image_config,
        prepared_kernel,
        boot_assets_deferred: _,
        container_disk_path,
        container_base_disk: _,
        container_id,
        engine_kind,
        runtime,
        reuse_rootfs,
        checkpoint_restore,
        checkpoint_restore_guest_rootfs,
        never_started,
        persisted_disk_resized,
        auto_start: _,
        skip_app_snapshot: _,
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
    //    - Fresh start / never-started retry with custom size / persisted disk resize:
    //      idempotent resize2fs expands filesystem when needed.
    //    - Checkpoint restore: filesystem already active, skip resize.
    let need_resize = !*checkpoint_restore
        && (*persisted_disk_resized
            || (options.disk_size_gb.is_some() && (!reuse_rootfs || *never_started)));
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
    if aggregate {
        // Validate aggregate export keys and canonical host-root disjointness
        // before launching either a restored VM (which skips `GuestInitTask`)
        // or a cold-booted VM.
        validate_aggregate_exports_async(
            boxlite_shared::constants::mount_tags::AGGREGATE,
            &vmm_config.fs_shares,
        )
        .await?;
    }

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
    ensure_rate_limit_backend(options, network_backend.as_deref())?;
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
        max_cpus: if cfg!(all(target_os = "linux", target_arch = "x86_64"))
            && *engine_kind == VmmKind::Native
        {
            Some(options.native_cpu_ceiling(*engine_kind)?)
        } else {
            options.max_cpus
        },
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
        signal_ready_on_restore: false,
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

/// Resolve the effective native memory hotplug window in MiB for a diskless
/// app-snapshot-eligible native VM layout (`vda` qcow2 rw, vsock bridge),
/// applying the same 2048-byte Linux x86_64 kernel command-line budget check as
/// [`maybe_disable_hotplug_for_cmdline_budget`].
#[cfg_attr(
    not(any(
        test,
        all(feature = "native", target_os = "linux", target_arch = "x86_64")
    )),
    allow(dead_code)
)]
pub(crate) fn resolve_native_hotplug_mib(
    options: &BoxOptions,
    kernel_cmdline: Option<&str>,
    guest_env: &[(String, String)],
    has_network: bool,
) -> u32 {
    let hotplug_mib = options.native_hotplug_mib(VmmKind::Native);
    if hotplug_mib == 0 {
        return 0;
    }

    let mut block_devices = crate::vmm::BlockDevices::new();
    block_devices.add(crate::vmm::BlockDevice {
        block_id: "vda".to_string(),
        disk_path: PathBuf::new(),
        read_only: false,
        format: crate::vmm::DiskFormat::Qcow2,
    });

    let spec = InstanceSpec {
        engine: VmmKind::Native,
        box_id: String::new(),
        security: options.advanced.security.clone(),
        nested_virtualization: options.advanced.nested_virtualization,
        cpus: options.cpu_count().ok().flatten().map(|cpu| cpu.vcpus()),
        max_cpus: options.max_cpus,
        memory_mib: options.memory_mib,
        hotplug_mib,
        kernel: kernel_cmdline.map(|cmdline| PreparedKernel {
            path: PathBuf::new(),
            format: crate::experimental::custom_kernel::KernelFormat::Elf,
            initramfs: None,
            command_line: Some(cmdline.to_owned()),
        }),
        fs_shares: Default::default(),
        volume_access: Vec::new(),
        block_devices,
        guest_entrypoint: Entrypoint {
            executable: format!("{}/boxlite-guest", guest_paths::BIN_DIR),
            args: vec![
                "--listen".to_string(),
                "unix:///placeholder".to_string(),
                "--notify".to_string(),
                "unix:///placeholder".to_string(),
            ],
            env: guest_env.to_vec(),
        },
        transport: BoxTransport::unix(PathBuf::new()),
        ready_transport: BoxTransport::unix(PathBuf::new()),
        guest_rootfs: None,
        network_backend_spec: has_network.then(|| crate::net::NetworkBackendSpec {
            outbound_disabled: false,
            socket_path: PathBuf::new(),
            allow_net: crate::net::StartupRules::default(),
            secrets: Vec::new(),
            ca_cert_pem: None,
            ca_key_pem: None,
            rate_limit: Default::default(),
        }),
        network_backend_endpoint: None,
        disable_network: !has_network,
        home_dir: PathBuf::new(),
        console_output: None,
        exit_file: PathBuf::new(),
        detach: options.detach,
        checkpoint_restore: None,
        signal_ready_on_restore: false,
    };

    if crate::vmm::native_cmdline::hotplug_exceeds_cmdline_budget(&spec) {
        0
    } else {
        hotplug_mib
    }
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

fn populate_guest_env(
    builder: &mut GuestEntrypointBuilder,
    guest_rootfs: Option<&GuestRootfs>,
    options: &crate::runtime::options::BoxOptions,
) {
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
}

/// Build the guest boot environment list using the same ordering, quoting,
/// and FILO rules as [`build_guest_entrypoint`].
#[cfg_attr(
    not(any(
        test,
        all(feature = "native", target_os = "linux", target_arch = "x86_64")
    )),
    allow(dead_code)
)]
pub(crate) fn build_guest_env(
    guest_rootfs: Option<&GuestRootfs>,
    options: &crate::runtime::options::BoxOptions,
) -> Vec<(String, String)> {
    let executable = format!("{}/boxlite-guest", guest_paths::BIN_DIR);
    let mut builder = GuestEntrypointBuilder::new(executable);
    populate_guest_env(&mut builder, guest_rootfs, options);
    builder.build().env
}

/// Build the base guest environment without per-box `options.env`, matching the
/// template builder box so boxes with different `options.env` share one key.
fn build_base_guest_env(guest_rootfs: Option<&GuestRootfs>) -> Vec<(String, String)> {
    let base_options = crate::runtime::options::BoxOptions::default();
    build_guest_env(guest_rootfs, &base_options)
}

fn build_post_restore_mounts(
    container_mounts: &[ContainerMount],
) -> BoxliteResult<Vec<boxlite_shared::ContainerPostRestoreMount>> {
    let device_tag = boxlite_shared::constants::mount_tags::AGGREGATE.to_string();
    let mut out = Vec::with_capacity(container_mounts.len());
    for mount in container_mounts {
        let (is_file, source_subpath) = match &mount.payload {
            crate::volumes::ContainerMountPayload::WholeDirectory => (false, String::new()),
            crate::volumes::ContainerMountPayload::SingleFile { file_name } => {
                (true, file_name.clone())
            }
            crate::volumes::ContainerMountPayload::ManagedSubDirectory { .. } => {
                return Err(BoxliteError::Unsupported(format!(
                    "app snapshot post-restore does not support managed subdirectory mount at {}",
                    mount.destination
                )));
            }
        };
        out.push(boxlite_shared::ContainerPostRestoreMount {
            device_tag: device_tag.clone(),
            export_key: mount.volume_name.clone(),
            source_subpath,
            destination: mount.destination.clone(),
            read_only: mount.read_only,
            is_file,
        });
    }
    Ok(out)
}

fn build_post_restore_env(env: &[(String, String)]) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::with_capacity(env.len());
    for (key, value) in env {
        map.insert(key.clone(), value.clone());
    }
    map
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

    populate_guest_env(&mut builder, guest_rootfs, options);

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
        allow_net: crate::net::StartupRules::saved(
            outbound_policy.map_or(allow_net, |policy| policy.allow_net.clone()),
            outbound_policy.map_or_else(|| options.deny_net.clone(), |p| p.deny_net.clone()),
        ),
        secrets: options.secrets.clone(),
        ca_dir: layout.ca_dir(),
        rate_limit: options.advanced.network_rate_limit,
    };

    // Hand the config to the backend abstraction — the one backend for this box.
    Ok(runtime.network_factory.create(&config))
}

/// Reject a bandwidth cap before spawn if the backend cannot enforce it.
///
/// Strictly distinguishes create-time `NetworkSpec::Disabled` (no NIC;
/// rejected earlier during options sanitization when a rate limit is set) from
/// runtime outbound pause (`outbound_policy.mode == Disabled`, where
/// `options.network` remains `Enabled` and the `gvproxy` backend stays attached
/// with `outbound_disabled = true`).
fn ensure_rate_limit_backend(
    options: &BoxOptions,
    network_backend: Option<&dyn NetworkBackend>,
) -> BoxliteResult<()> {
    if matches!(options.network, NetworkSpec::Disabled)
        || options.advanced.network_rate_limit.is_unlimited()
    {
        return Ok(());
    }
    const GVPROXY_BACKEND_NAME: &str = "gvisor-tap-vsock";
    match network_backend {
        Some(backend) if backend.name() == GVPROXY_BACKEND_NAME => Ok(()),
        Some(backend) => Err(BoxliteError::Unsupported(format!(
            "advanced.network_rate_limit requires the {GVPROXY_BACKEND_NAME} network backend, \
             but '{}' is attached",
            backend.name()
        ))),
        None => Err(BoxliteError::Unsupported(format!(
            "advanced.network_rate_limit requires the {GVPROXY_BACKEND_NAME} network backend, \
             but no network backend is attached"
        ))),
    }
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

const APP_RESTORE_READY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const APP_RESTORE_POST_RESTORE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
const APP_RESTORE_REAP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

async fn reap_jailed_app_restore(box_id: BoxID, timeout: std::time::Duration) -> BoxliteResult<()> {
    #[cfg(target_os = "linux")]
    {
        crate::jailer::reap_box_and_verify_empty(&box_id, timeout).await
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (box_id, timeout);
        Ok(())
    }
}

async fn confirm_app_restore_stopped_for_fallback<F, Fut>(
    box_id: &BoxID,
    jailer_enabled: bool,
    verify_cgroup_empty: F,
) -> BoxliteResult<()>
where
    F: FnOnce(BoxID, std::time::Duration) -> Fut,
    Fut: std::future::Future<Output = BoxliteResult<()>>,
{
    if !jailer_enabled {
        return Ok(());
    }
    verify_cgroup_empty(box_id.clone(), APP_RESTORE_REAP_TIMEOUT).await
}

async fn persist_deferred_rootfs_if_needed(
    runtime: &SharedRuntimeImpl,
    box_id: &BoxID,
    task_name: &str,
    resolved_image: Option<crate::images::ResolvedImage>,
    persist_after_vm: bool,
) -> BoxliteResult<()> {
    if persist_after_vm {
        super::container_rootfs::persist_rootfs_initialized(runtime, box_id, resolved_image)
            .await
            .inspect_err(|e| log_task_error(box_id, task_name, e))?;
    }
    Ok(())
}

fn build_app_restore_outcome(
    vm: VmHandle,
    persistent_disk: crate::disk::Disk,
    restored_cid: ContainerID,
    bound_checkpoint_disks: Option<crate::litebox::checkpoint::RunningDisks>,
) -> AppSpawnOutcome {
    AppSpawnOutcome {
        vm,
        ready_listener: None,
        disk: Some(persistent_disk),
        pinned_disks: None,
        bound_checkpoint_disks,
        // `record_app_restore_launch` already atomically persisted
        // `container_id`, `rootfs_initialized`, and `resolved_image` before
        // launching the restore shim; re-persisting after Ready could race
        // with and overwrite a pre-save rollback.
        persist_after_vm: false,
        skip_ready_wait: true,
        skip_guest_init: true,
        app_snapshot_container_id: Some(restored_cid),
    }
}

struct AppSpawnOutcome {
    vm: VmHandle,
    ready_listener: Option<tokio::net::UnixListener>,
    /// Present on template Hit restore until `VmmSpawnTask::run` marks it persistent
    /// and updates `CleanupGuard` before persisting `rootfs_initialized`.
    /// Cold-boot paths mark it persistent before `persist_rootfs_initialized` and leave this `None`.
    disk: Option<crate::disk::Disk>,
    pinned_disks: Option<crate::litebox::checkpoint::LaunchDisks>,
    /// Pre-bound running checkpoint disks from app-template restore so
    /// `VmmSpawnTask::run` never silently swallows a bind error via `.ok()`.
    bound_checkpoint_disks: Option<crate::litebox::checkpoint::RunningDisks>,
    persist_after_vm: bool,
    skip_ready_wait: bool,
    skip_guest_init: bool,
    app_snapshot_container_id: Option<ContainerID>,
}

enum RestoreFailure {
    /// Failed before VM start or after `vm.stop()` confirmed the restore VM exited
    /// without risk of irreversible external writes.
    CanFallback(BoxliteError),
    /// `Container.PostRestore` failed or timed out after the VM was confirmed
    /// stopped, with at least one writable host mount attached. Cold-boot
    /// fallback is forbidden to avoid re-executing irreversible host writes.
    PostRestoreFailed(BoxliteError),
    /// `vm.stop()` failed; `vm` remains owned by `CleanupGuard` so callers must
    /// neither remove PID/disk artifacts nor start a second VM.
    StopFailed(BoxliteError),
}

fn classify_post_restore_failure(
    failure: RestoreFailure,
    post_restore_mounts: &[boxlite_shared::ContainerPostRestoreMount],
) -> RestoreFailure {
    let has_writable_mounts = post_restore_mounts.iter().any(|m| !m.read_only);
    match failure {
        RestoreFailure::CanFallback(err) if has_writable_mounts => {
            RestoreFailure::PostRestoreFailed(err)
        }
        other => other,
    }
}

fn clone_instance_spec(spec: &InstanceSpec) -> InstanceSpec {
    InstanceSpec {
        engine: spec.engine,
        box_id: spec.box_id.clone(),
        security: spec.security.clone(),
        nested_virtualization: spec.nested_virtualization,
        cpus: spec.cpus,
        max_cpus: spec.max_cpus,
        memory_mib: spec.memory_mib,
        hotplug_mib: spec.hotplug_mib,
        kernel: spec.kernel.clone(),
        fs_shares: spec.fs_shares.clone(),
        volume_access: spec.volume_access.clone(),
        block_devices: spec.block_devices.clone(),
        guest_entrypoint: spec.guest_entrypoint.clone(),
        transport: spec.transport.clone(),
        ready_transport: spec.ready_transport.clone(),
        guest_rootfs: spec.guest_rootfs.clone(),
        network_backend_spec: spec.network_backend_spec.clone(),
        network_backend_endpoint: None,
        disable_network: spec.disable_network,
        home_dir: spec.home_dir.clone(),
        console_output: spec.console_output.clone(),
        exit_file: spec.exit_file.clone(),
        detach: spec.detach,
        checkpoint_restore: spec.checkpoint_restore.clone(),
        signal_ready_on_restore: spec.signal_ready_on_restore,
    }
}

fn remove_file_ignore_not_found(path: &std::path::Path) -> bool {
    match std::fs::remove_file(path) {
        Ok(()) => true,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
        Err(err) => {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "Failed to remove file during app snapshot cleanup"
            );
            false
        }
    }
}

/// Remove confirmed-stopped app-snapshot restore fencing artifacts (`exit`
/// file and `shim.pid`) in order, stopping on the first error so `shim.pid`
/// is never deleted ahead of a lingering exit artifact. The initialized
/// `disk.qcow2` stays intact (and is atomically replaced if cold-boot fallback runs).
fn clear_app_restore_fence_artifacts(layout: &BoxFilesystemLayout) -> bool {
    remove_file_ignore_not_found(&layout.exit_file_path())
        && remove_file_ignore_not_found(&layout.pid_file_path())
}

/// Release the DB `Paused` app-snapshot restore fence (`status = Failed`,
/// `pid = NULL`) while preserving `container_id`, `rootfs_initialized`,
/// `resolved_image`, and `disk.qcow2`.
fn clear_app_restore_fence_db(
    box_manager: &crate::litebox::BoxManager,
    box_id: &BoxID,
) -> BoxliteResult<()> {
    box_manager.clear_app_restore_fence(box_id).map_err(|e| {
        BoxliteError::Database(format!(
            "failed to clear app snapshot restore fence for {box_id}: {e}"
        ))
    })
}

/// Remove `exit` and `shim.pid` after the DB fence has already been released.
fn remove_app_restore_fence_artifacts_checked(
    box_id: &BoxID,
    layout: &BoxFilesystemLayout,
) -> BoxliteResult<()> {
    if !clear_app_restore_fence_artifacts(layout) {
        return Err(BoxliteError::Storage(format!(
            "failed to remove app snapshot restore artifacts for {box_id}; aborting fallback"
        )));
    }
    Ok(())
}

struct StagedCowDisk {
    temp_path: PathBuf,
    committed: bool,
}

impl StagedCowDisk {
    fn commit(&mut self) {
        self.committed = true;
    }
}

impl Drop for StagedCowDisk {
    fn drop(&mut self) {
        if !self.committed {
            let _ = std::fs::remove_file(&self.temp_path);
        }
    }
}

/// Atomically stage and publish a COW child disk over `child_path`, ensuring any
/// stale disk at `child_path` is replaced only after QCOW2 validation and fsync.
///
/// Both staging and publication (`rename` + parent directory fsync) run inside
/// `spawn_blocking` so Tokio worker threads never perform blocking filesystem
/// calls. When `ctx` is provided, a [`crate::litebox::init::types::DiskPublishWaiter`]
/// is attached to `ctx.guard` before spawning the publish task so cancelling the
/// caller waits for publish exit before rollback releases `op_lock`.
async fn create_cow_child_disk_atomic(
    ctx: Option<&InitCtx>,
    backing_path: PathBuf,
    backing_format: crate::disk::BackingFormat,
    child_path: PathBuf,
    virtual_size: u64,
) -> BoxliteResult<crate::disk::Disk> {
    create_cow_child_disk_atomic_with_hook(
        ctx,
        backing_path,
        backing_format,
        child_path,
        virtual_size,
        || {},
    )
    .await
}

async fn create_cow_child_disk_atomic_with_hook<F>(
    ctx: Option<&InitCtx>,
    backing_path: PathBuf,
    backing_format: crate::disk::BackingFormat,
    child_path: PathBuf,
    virtual_size: u64,
    before_publish: F,
) -> BoxliteResult<crate::disk::Disk>
where
    F: FnOnce() + Send + 'static,
{
    let child_for_stage = child_path.clone();
    let (parent, mut staged) = tokio::task::spawn_blocking(move || -> BoxliteResult<_> {
        let parent = child_for_stage
            .parent()
            .ok_or_else(|| {
                BoxliteError::Storage(format!(
                    "COW disk path has no parent directory: {}",
                    child_for_stage.display()
                ))
            })?
            .to_path_buf();
        std::fs::create_dir_all(&parent).map_err(|e| {
            BoxliteError::Storage(format!(
                "Failed to create COW disk parent directory {}: {e}",
                parent.display()
            ))
        })?;
        let file_name = child_for_stage
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| {
                BoxliteError::Storage(format!(
                    "Invalid COW disk file name: {}",
                    child_for_stage.display()
                ))
            })?;
        let temp_path = parent.join(format!(
            ".{file_name}.tmp.{}",
            uuid::Uuid::new_v4().simple()
        ));
        let canonical_backing = backing_path.canonicalize().map_err(|e| {
            BoxliteError::Storage(format!(
                "Failed to canonicalize backing path {}: {e}",
                backing_path.display()
            ))
        })?;
        let temp_disk = crate::disk::Qcow2Helper::create_cow_child_disk_unsynced(
            &canonical_backing,
            backing_format,
            &temp_path,
            virtual_size,
        )
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&temp_path);
        })?;
        if !crate::disk::qcow2::has_qcow2_magic(&temp_path)? {
            drop(temp_disk);
            return Err(BoxliteError::Storage(format!(
                "Staged COW disk {} does not have QCOW2 magic",
                temp_path.display()
            )));
        }
        std::fs::File::open(&temp_path)
            .and_then(|file| file.sync_all())
            .map_err(|e| {
                BoxliteError::Storage(format!(
                    "Failed to sync staged COW disk {}: {e}",
                    temp_path.display()
                ))
            })?;
        let _ = temp_disk.leak();
        Ok((
            parent,
            StagedCowDisk {
                temp_path,
                committed: false,
            },
        ))
    })
    .await
    .map_err(|e| BoxliteError::Internal(format!("COW disk creation task failed: {e}")))??;

    let publish_done = if let Some(ctx) = ctx {
        let (waiter, done) = crate::litebox::init::types::DiskPublishWaiter::new();
        ctx.lock().await.guard.set_pending_disk_publish(waiter);
        Some(done)
    } else {
        None
    };

    let child_for_publish = child_path.clone();
    let publish_result = tokio::task::spawn_blocking(move || -> BoxliteResult<()> {
        let _publish_done = publish_done;
        before_publish();
        std::fs::rename(&staged.temp_path, &child_for_publish).map_err(|e| {
            BoxliteError::Storage(format!(
                "Failed to publish COW disk {} from {}: {e}",
                child_for_publish.display(),
                staged.temp_path.display()
            ))
        })?;
        staged.commit();
        std::fs::File::open(&parent)
            .and_then(|dir| dir.sync_all())
            .map_err(|e| {
                BoxliteError::Storage(format!(
                    "Failed to sync COW disk directory {}: {e}",
                    parent.display()
                ))
            })?;
        Ok(())
    })
    .await
    .map_err(|e| BoxliteError::Internal(format!("COW disk publish task failed: {e}")));

    if let Some(ctx) = ctx {
        ctx.lock().await.guard.clear_pending_disk_publish();
    }
    publish_result??;

    Ok(crate::disk::Disk::new(
        child_path,
        crate::disk::DiskFormat::Qcow2,
        false,
    ))
}

async fn ensure_boot_assets_staged(
    ctx: &InitCtx,
    box_id: &BoxID,
    task_name: &str,
    inputs: &VmmSpawnInputs,
    instance_spec: &mut InstanceSpec,
) -> BoxliteResult<()> {
    if !inputs.boot_assets_deferred {
        return Ok(());
    }
    let Some(configured) = inputs.options.advanced.kernel.clone() else {
        return Ok(());
    };
    let staged =
        super::boot_assets::stage_boot_assets_blocking(ctx, inputs.layout.clone(), configured)
            .await
            .inspect_err(|e| log_task_error(box_id, task_name, e))?;
    instance_spec.kernel = Some(staged.clone());
    ctx.lock().await.boot_assets = Some(crate::litebox::init::types::PreparedBootAssets {
        kernel: Some(staged),
        deferred_stage: false,
    });
    Ok(())
}

async fn spawn_cold_from_base_disk(
    ctx: &InitCtx,
    box_id: &BoxID,
    task_name: &str,
    base_disk: &crate::litebox::init::types::ContainerBaseDisk,
    instance_spec: &mut InstanceSpec,
    inputs: &VmmSpawnInputs,
) -> BoxliteResult<AppSpawnOutcome> {
    ensure_boot_assets_staged(ctx, box_id, task_name, inputs, instance_spec).await?;

    let disk = create_cow_child_disk_atomic(
        Some(ctx),
        base_disk.base_disk_path.clone(),
        crate::disk::BackingFormat::Raw,
        inputs.container_disk_path.clone(),
        base_disk.disk_virtual_size,
    )
    .await
    .inspect_err(|e| log_task_error(box_id, task_name, e))?;

    // Flip to persistent and record initialization evidence BEFORE persisting
    // `rootfs_initialized`, so subsequent failures never auto-delete `disk.qcow2`.
    let disk_path = disk.leak();
    {
        let mut ctx_guard = ctx.lock().await;
        ctx_guard.container_disk = Some(crate::disk::Disk::new(
            disk_path,
            crate::disk::DiskFormat::Qcow2,
            true,
        ));
        ctx_guard.guard.mark_rootfs_initialized();
        ctx_guard
            .guard
            .set_resolved_image(base_disk.resolved_image.clone());
    }

    super::container_rootfs::persist_rootfs_initialized(
        &inputs.runtime,
        box_id,
        base_disk.resolved_image.clone(),
    )
    .await
    .inspect_err(|e| log_task_error(box_id, task_name, e))?;

    let eligible = inputs
        .engine_kind
        .validate_memory_checkpoint("restore", instance_spec.nested_virtualization);
    let pinned_disks = pin_cold_launch_disks(
        &eligible,
        instance_spec,
        &inputs.layout,
        &inputs.runtime.layout.bases_dir(),
    );

    let ready_listener = Some(
        bind_ready_listener(&instance_spec.ready_transport)
            .inspect_err(|e| log_task_error(box_id, task_name, e))?,
    );
    let vm = spawn_vm(box_id, clone_instance_spec(instance_spec), inputs)
        .await
        .inspect_err(|e| log_task_error(box_id, task_name, e))?;

    Ok(AppSpawnOutcome {
        vm,
        ready_listener,
        disk: None,
        pinned_disks,
        bound_checkpoint_disks: None,
        persist_after_vm: false,
        skip_ready_wait: false,
        skip_guest_init: false,
        app_snapshot_container_id: None,
    })
}

fn pin_cold_launch_disks(
    eligible: &BoxliteResult<&'static str>,
    instance_spec: &InstanceSpec,
    layout: &BoxFilesystemLayout,
    bases_dir: &std::path::Path,
) -> Option<crate::litebox::checkpoint::LaunchDisks> {
    if eligible.is_ok() {
        crate::litebox::checkpoint::LaunchDisks::pin(instance_spec, layout, bases_dir).ok()
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
async fn finish_app_restore_start_with_reap<F, Fut>(
    box_manager: &crate::litebox::BoxManager,
    box_id: &BoxID,
    disk_path: &std::path::Path,
    layout: &BoxFilesystemLayout,
    guard: &mut crate::litebox::init::types::CleanupGuard,
    result: Result<VmHandle, crate::vmm::controller::StartError>,
    child_spawned: bool,
    fence_recorded: bool,
    spawned_pid: Option<u32>,
    jailer_enabled: bool,
    verify_cgroup_empty: F,
) -> Result<VmHandle, RestoreFailure>
where
    F: FnOnce(BoxID, std::time::Duration) -> Fut,
    Fut: std::future::Future<Output = BoxliteResult<()>>,
{
    match result {
        Ok(vm) => {
            let pid = vm.pid();
            guard.set_vm(vm.clone());
            guard.mark_preserve_unstopped_vm_on_stop_failure();
            if jailer_enabled {
                guard.mark_require_cgroup_empty_on_stop();
            }
            guard.record_unstopped_restore_pid(pid);
            Ok(vm)
        }
        Err(crate::vmm::controller::StartError::Stopped(err)) => {
            if child_spawned {
                if !fence_recorded && jailer_enabled {
                    // Arm rollback isolation before awaiting jailed cgroup drain
                    // so cancelling during the wait cannot downgrade to Failed.
                    guard.mark_preserve_unstopped_vm_on_stop_failure();
                    guard.mark_require_cgroup_empty_on_stop();
                    if let Some(pid) = spawned_pid {
                        guard.record_unstopped_restore_pid(pid);
                    }
                }
                if let Err(reap_err) = confirm_app_restore_stopped_for_fallback(
                    box_id,
                    jailer_enabled,
                    verify_cgroup_empty,
                )
                .await
                {
                    tracing::error!(
                        box_id = %box_id,
                        restore_error = %err,
                        reap_error = %reap_err,
                        "Failed to verify jailed app snapshot restore cgroup is empty; aborting without cold-boot fallback"
                    );
                    return Err(RestoreFailure::StopFailed(BoxliteError::Engine(format!(
                        "app snapshot restore failed ({err}) and jailed cgroup reap verification failed ({reap_err})"
                    ))));
                }
                if !fence_recorded && jailer_enabled {
                    guard.clear_preserve_unstopped_vm_on_stop_failure();
                }
            }
            if fence_recorded {
                if let Err(retire_err) = clear_app_restore_fence_db(box_manager, box_id) {
                    tracing::error!(
                        box_id = %box_id,
                        restore_error = %err,
                        retire_error = %retire_err,
                        "Failed to clear stopped app snapshot restore fence; aborting without cold-boot fallback"
                    );
                    return Err(RestoreFailure::StopFailed(BoxliteError::Engine(format!(
                        "app snapshot restore failed ({err}) and cleanup failed ({retire_err})"
                    ))));
                }
                // Release guard isolation as soon as DB records Failed(pid=NULL)
                // so a subsequent exit/shim.pid removal error blocks fallback
                // without re-fencing the dead PID back to Paused on rollback.
                guard.clear_preserve_unstopped_vm_on_stop_failure();
                if let Err(retire_err) = remove_app_restore_fence_artifacts_checked(box_id, layout)
                {
                    tracing::error!(
                        box_id = %box_id,
                        restore_error = %err,
                        retire_error = %retire_err,
                        "Failed to remove stopped app snapshot restore artifacts; aborting without cold-boot fallback"
                    );
                    return Err(RestoreFailure::StopFailed(BoxliteError::Engine(format!(
                        "app snapshot restore failed ({err}) and cleanup failed ({retire_err})"
                    ))));
                }
            } else {
                let _ = remove_file_ignore_not_found(disk_path);
                let _ = remove_file_ignore_not_found(&layout.exit_file_path());
                let _ = remove_file_ignore_not_found(&layout.pid_file_path());
            }
            Err(RestoreFailure::CanFallback(BoxliteError::from(err)))
        }
        Err(crate::vmm::controller::StartError::StopFailed { pid, error }) => {
            // Keep `disk.qcow2` and PID file intact while the unstopped shim
            // may still hold the disk open, and block cold-boot fallback.
            guard.mark_preserve_unstopped_vm_on_stop_failure();
            guard.record_unstopped_restore_pid(pid);
            tracing::error!(
                box_id = %box_id,
                pid,
                error = %error,
                "Failed to stop app snapshot restore shim after identity verification failure; aborting without cold-boot fallback"
            );
            Err(RestoreFailure::StopFailed(BoxliteError::Engine(format!(
                "app snapshot restore shim {pid} failed identity verification and stopping it failed ({error})"
            ))))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn finish_app_restore_ready_failure_with_reap<F, Fut>(
    box_manager: &crate::litebox::BoxManager,
    box_id: &BoxID,
    layout: &BoxFilesystemLayout,
    ctx: &InitCtx,
    ready_err: BoxliteError,
    stop_result: BoxliteResult<()>,
    pid: u32,
    jailer_enabled: bool,
    verify_cgroup_empty: F,
) -> RestoreFailure
where
    F: FnOnce(BoxID, std::time::Duration) -> Fut,
    Fut: std::future::Future<Output = BoxliteResult<()>>,
{
    match stop_result {
        Ok(()) => {
            // Reclaim the stopped launcher handle and keep unstopped-VM
            // isolation armed BEFORE awaiting cgroup drain verification.
            // Otherwise cancelling while waiting drops CleanupGuard with the
            // exited handle, where finish_stop() returns Ok(()) with
            // `live == None` and misclassifies the restore as `stopped = true`.
            {
                let mut ctx_guard = ctx.lock().await;
                let _ = ctx_guard.guard.take_vm();
                ctx_guard.guard.mark_preserve_unstopped_vm_on_stop_failure();
                if jailer_enabled {
                    ctx_guard.guard.mark_require_cgroup_empty_on_stop();
                }
                ctx_guard.guard.record_unstopped_restore_pid(pid);
            }
            if let Err(reap_err) = confirm_app_restore_stopped_for_fallback(
                box_id,
                jailer_enabled,
                verify_cgroup_empty,
            )
            .await
            {
                tracing::error!(
                    box_id = %box_id,
                    pid,
                    restore_error = %ready_err,
                    reap_error = %reap_err,
                    "Failed to verify jailed app snapshot restore cgroup is empty after stop; aborting without cold-boot fallback"
                );
                return RestoreFailure::StopFailed(BoxliteError::Engine(format!(
                    "app snapshot restore failed ({ready_err}) and jailed cgroup reap verification failed ({reap_err})"
                )));
            }
            // Hold `ctx` across DB fence release and guard disarm so cancelling
            // cannot await between the two and re-fence the dead PID as Paused.
            let db_clear_result = {
                let mut ctx_guard = ctx.lock().await;
                let res = clear_app_restore_fence_db(box_manager, box_id);
                if res.is_ok() {
                    ctx_guard
                        .guard
                        .clear_preserve_unstopped_vm_on_stop_failure();
                }
                res
            };
            if let Err(retire_err) = db_clear_result {
                tracing::error!(
                    box_id = %box_id,
                    pid,
                    restore_error = %ready_err,
                    retire_error = %retire_err,
                    "Failed to clear stopped app snapshot restore fence after readiness failure; aborting without cold-boot fallback"
                );
                return RestoreFailure::StopFailed(BoxliteError::Engine(format!(
                    "app snapshot restore failed ({ready_err}) and cleanup failed ({retire_err})"
                )));
            }
            if let Err(retire_err) = remove_app_restore_fence_artifacts_checked(box_id, layout) {
                tracing::error!(
                    box_id = %box_id,
                    pid,
                    restore_error = %ready_err,
                    retire_error = %retire_err,
                    "Failed to remove stopped app snapshot restore artifacts after readiness failure; aborting without cold-boot fallback"
                );
                return RestoreFailure::StopFailed(BoxliteError::Engine(format!(
                    "app snapshot restore failed ({ready_err}) and cleanup failed ({retire_err})"
                )));
            }
            RestoreFailure::CanFallback(ready_err)
        }
        Err(stop_err) => {
            tracing::error!(
                box_id = %box_id,
                pid,
                restore_error = %ready_err,
                stop_error = %stop_err,
                "Failed to stop app snapshot restore shim after readiness failure; aborting without cold-boot fallback"
            );
            RestoreFailure::StopFailed(BoxliteError::Engine(format!(
                "app snapshot restore failed ({ready_err}) and stopping restore VM {pid} failed ({stop_err})"
            )))
        }
    }
}

async fn compute_app_template_key(
    base_disk: &crate::litebox::init::types::ContainerBaseDisk,
    instance_spec: &InstanceSpec,
    inputs: &VmmSpawnInputs,
    warmup_cmd: Option<Vec<String>>,
    #[cfg(test)] shim_path_override: Option<PathBuf>,
) -> BoxliteResult<String> {
    use crate::runtime::constants::vm_defaults::{DEFAULT_CPUS, DEFAULT_MEMORY_MIB};

    let kernel = instance_spec.kernel.clone();
    let guest_rootfs_path = match instance_spec.guest_rootfs.as_ref() {
        Some(guest_rootfs) => match &guest_rootfs.strategy {
            Strategy::Disk { disk_path, .. } => Some(disk_path.clone()),
            _ => {
                return Err(BoxliteError::Internal(
                    "app snapshot requires disk-backed guest rootfs when present".into(),
                ));
            }
        },
        None => None,
    };
    // Use the unmerged OCI image config captured before `ContainerRootfsTask`
    // merged per-box `options.env`, keeping `inputs.container_image_config`
    // intact for cold-boot fallback.
    let image_config = base_disk.template_image_config.clone();

    let has_custom_kernel = kernel.is_some();
    // Exclude per-box `options.env` (injected via `Container.PostRestore`) so
    // the template key matches the builder box byte-for-byte, while keeping
    // `instance_spec.guest_entrypoint.env` intact for cold-boot fallback.
    let guest_env = build_base_guest_env(instance_spec.guest_rootfs.as_ref());
    let hotplug_mib = resolve_native_hotplug_mib(
        &inputs.options,
        kernel.as_ref().and_then(|k| k.command_line.as_deref()),
        &guest_env,
        !instance_spec.disable_network,
    );
    let cpus = instance_spec.cpus.unwrap_or(DEFAULT_CPUS);
    let parts = super::snapshot_template::AppTemplateKeyParts {
        cpus,
        max_cpus: instance_spec.max_cpus.unwrap_or(cpus),
        memory_mib: instance_spec.memory_mib.unwrap_or(DEFAULT_MEMORY_MIB),
        hotplug_mib,
        network_enabled: !instance_spec.disable_network,
        nested_virtualization: instance_spec.nested_virtualization,
        isolate_mounts: inputs.options.advanced.isolate_mounts,
        kernel,
        boot_dir: (has_custom_kernel && !inputs.boot_assets_deferred)
            .then(|| inputs.layout.boot_dir()),
        guest_rootfs_path,
        guest_env,
        image_manifest_digest: base_disk.image_manifest_digest.clone(),
        base_disk_path: base_disk.base_disk_path.clone(),
        disk_virtual_size: base_disk.disk_virtual_size,
        image_config,
        options: inputs.options.clone(),
        auto_start: inputs.auto_start,
        warmup_cmd,
    };
    #[cfg(test)]
    {
        super::snapshot_template::compute_app_template_key_from_parts_with_shim(
            parts,
            shim_path_override,
        )
        .await
    }
    #[cfg(not(test))]
    {
        super::snapshot_template::compute_app_template_key_from_parts(parts).await
    }
}

struct AppSpawnContext<'a> {
    ctx: &'a InitCtx,
    box_id: &'a BoxID,
    base_disk: &'a crate::litebox::init::types::ContainerBaseDisk,
    inputs: &'a VmmSpawnInputs,
}

async fn stop_and_fail_app_restore(
    spawn: &AppSpawnContext<'_>,
    vm: &VmHandle,
    jailer_enabled: bool,
    err: BoxliteError,
) -> RestoreFailure {
    if jailer_enabled {
        // Reclaim the launcher handle before awaiting vm.stop() so
        // cancelling while the blocking stop completes cannot leave
        // CleanupGuard holding an exited launcher handle prior to jailed
        // cgroup drain verification.
        let mut ctx_guard = spawn.ctx.lock().await;
        let _ = ctx_guard.guard.take_vm();
        ctx_guard.guard.mark_preserve_unstopped_vm_on_stop_failure();
        ctx_guard.guard.mark_require_cgroup_empty_on_stop();
        ctx_guard.guard.record_unstopped_restore_pid(vm.pid());
    }
    let stop_result = vm.stop().await.map_err(BoxliteError::from);
    if jailer_enabled && stop_result.is_err() {
        spawn.ctx.lock().await.guard.set_vm(vm.clone());
    }
    finish_app_restore_ready_failure_with_reap(
        &spawn.inputs.runtime.box_manager,
        spawn.box_id,
        &spawn.inputs.layout,
        spawn.ctx,
        err,
        stop_result,
        vm.pid(),
        jailer_enabled,
        reap_jailed_app_restore,
    )
    .await
}

async fn validate_aggregate_exports_async(
    device_tag: &'static str,
    fs_shares: &crate::vmm::FsShares,
) -> BoxliteResult<()> {
    let shares: Vec<(String, std::path::PathBuf)> = fs_shares
        .shares()
        .iter()
        .map(|share| (share.tag.clone(), share.host_path.clone()))
        .collect();
    tokio::task::spawn_blocking(move || {
        crate::volumes::validate_aggregate_exports(
            device_tag,
            shares
                .iter()
                .map(|(tag, host_path)| (tag.as_str(), host_path.as_path())),
        )
    })
    .await
    .map_err(|err| {
        BoxliteError::Internal(format!("aggregate export validation task failed: {err}"))
    })?
}

async fn bind_app_restore_checkpoint_disks(
    spawn: &AppSpawnContext<'_>,
    vm: &VmHandle,
    jailer_enabled: bool,
    key: &str,
    pinned_disks: crate::litebox::checkpoint::LaunchDisks,
) -> Result<crate::litebox::checkpoint::RunningDisks, RestoreFailure> {
    match pinned_disks.bind(&spawn.inputs.layout, vm.pid()) {
        Ok(running) => Ok(running),
        Err(err) => {
            tracing::warn!(
                box_id = %spawn.box_id,
                key = %key,
                error = %err,
                "App snapshot checkpoint disk bind failed; stopping restored VM for cold-boot fallback"
            );
            Err(stop_and_fail_app_restore(spawn, vm, jailer_enabled, err).await)
        }
    }
}

async fn try_restore_from_app_template(
    spawn: &AppSpawnContext<'_>,
    template_root: &std::path::Path,
    template_dir: &std::path::Path,
    meta: &super::snapshot_template::AppTemplateMeta,
    checkpoint_files: &crate::vmm::CheckpointFiles,
    instance_spec: &mut InstanceSpec,
    container_mounts: &[ContainerMount],
) -> Result<AppSpawnOutcome, RestoreFailure> {
    let restore_start = std::time::Instant::now();
    let restored_cid = ContainerID::parse(&meta.container_id).ok_or_else(|| {
        RestoreFailure::CanFallback(BoxliteError::Storage(format!(
            "invalid container_id {:?} in app template {}",
            meta.container_id,
            template_dir.display()
        )))
    })?;
    let post_restore_mounts =
        build_post_restore_mounts(container_mounts).map_err(RestoreFailure::CanFallback)?;
    let post_restore_env = build_post_restore_env(&spawn.inputs.options.env);
    // Reject overlapping or invalid aggregate export roots before creating the
    // COW disk or starting a restored VM (mirrors `GuestInitTask` on cold boot).
    validate_aggregate_exports_async(
        boxlite_shared::constants::mount_tags::AGGREGATE,
        &instance_spec.fs_shares,
    )
    .await
    .map_err(RestoreFailure::CanFallback)?;

    // Match the baseline `rebind_fs_roots` directory layout for the restored container.
    boxlite_shared::layout::SharedGuestLayout::new(spawn.inputs.layout.mounts_dir())
        .container(restored_cid.as_str())
        .prepare()
        .map_err(|e| RestoreFailure::CanFallback(e.into()))?;

    let template_root_qcow2 = meta.root_qcow2_path(template_root);
    let cow_disk_start = std::time::Instant::now();
    let disk = create_cow_child_disk_atomic(
        Some(spawn.ctx),
        template_root_qcow2,
        crate::disk::BackingFormat::Qcow2,
        spawn.inputs.container_disk_path.clone(),
        spawn.base_disk.disk_virtual_size,
    )
    .await
    .map_err(RestoreFailure::CanFallback)?;
    let cow_disk_ms = cow_disk_start.elapsed().as_millis();

    let ready_listener =
        bind_ready_listener(&instance_spec.ready_transport).map_err(RestoreFailure::CanFallback)?;
    instance_spec.checkpoint_restore = Some(checkpoint_files.clone());
    instance_spec.signal_ready_on_restore = true;

    let template_gen_dir = meta.generation_path(template_root);
    let pinned_disks = crate::litebox::checkpoint::LaunchDisks::pin_for_app_template_restore(
        instance_spec,
        &spawn.inputs.layout,
        &spawn.inputs.runtime.layout.bases_dir(),
        template_root,
        &template_gen_dir,
    )
    .map_err(RestoreFailure::CanFallback)?;

    // Flip `disk` to persistent BEFORE entering `start_restore` so cancelling
    // `start_restore`, `wait_for_guest_ready`, or `vm.stop` never deletes the
    // disk underneath a potentially running restore VM. Only pre-`before_write`
    // failures remove the unreferenced `disk_path`; post-`before_write` paths
    // preserve `disk.qcow2` and cold-boot fallback replaces it atomically.
    let disk_path = disk.leak();
    let persistent_disk =
        crate::disk::Disk::new(disk_path.clone(), crate::disk::DiskFormat::Qcow2, true);
    let jailer_enabled = spawn.inputs.options.advanced.security.jailer_enabled;

    let controller = build_controller(spawn.box_id, spawn.inputs).map_err(|err| {
        let _ = remove_file_ignore_not_found(&disk_path);
        RestoreFailure::CanFallback(err)
    })?;
    // Hold `ctx` across `start_restore` and `guard.set_vm` so there is zero
    // cancellation window between spawning the detached restore shim and
    // granting rollback authority to `CleanupGuard`. Enable unstopped-VM PID
    // preservation without calling `mark_checkpoint_restore_spawned`: formal
    // checkpoint cleanup would delete the shared template directory.
    let spawn_start = std::time::Instant::now();
    let mut child_spawned = false;
    let mut spawned_pid = None;
    let mut fence_recorded = false;
    let vm = {
        let mut ctx_guard = spawn.ctx.lock().await;
        let result = VmHandle::start_restore(
            &controller,
            clone_instance_spec(instance_spec),
            spawn
                .inputs
                .managed
                .as_ref()
                .map(|boot| boot.start(spawn.box_id, &spawn.inputs.runtime)),
            |pid| {
                child_spawned = true;
                spawned_pid = Some(pid);
                spawn.inputs.runtime.box_manager.record_app_restore_launch(
                    spawn.box_id,
                    pid,
                    &restored_cid,
                    spawn.base_disk.resolved_image.as_ref(),
                )?;
                fence_recorded = true;
                ctx_guard.guard.mark_preserve_unstopped_vm_on_stop_failure();
                if jailer_enabled {
                    ctx_guard.guard.mark_require_cgroup_empty_on_stop();
                }
                ctx_guard.guard.record_unstopped_restore_pid(pid);
                Ok(())
            },
        )
        .await;
        finish_app_restore_start_with_reap(
            &spawn.inputs.runtime.box_manager,
            spawn.box_id,
            &disk_path,
            &spawn.inputs.layout,
            &mut ctx_guard.guard,
            result,
            child_spawned,
            fence_recorded,
            spawned_pid,
            jailer_enabled,
            reap_jailed_app_restore,
        )
        .await?
    };
    let start_restore_ms = spawn_start.elapsed().as_millis();

    let ready_wait_start = std::time::Instant::now();
    if let Err(err) = super::guest_connect::wait_for_guest_ready(
        ready_listener,
        Some(vm.pid()),
        &spawn.inputs.layout.exit_file_path(),
        &spawn.inputs.layout.console_output_path(),
        &spawn.inputs.layout.stderr_file_path(),
        spawn.box_id.as_str(),
        APP_RESTORE_READY_TIMEOUT,
    )
    .await
    {
        let failure = stop_and_fail_app_restore(spawn, &vm, jailer_enabled, err).await;
        drop(persistent_disk);
        return Err(failure);
    }
    let ready_wait_ms = ready_wait_start.elapsed().as_millis();

    // Bind checkpoint disks after `wait_for_guest_ready` succeeds (once shim has
    // opened all disks and completed memory restore) and before `Container.PostRestore`,
    // so the bound fds match the VM's open disks and a bind failure stops the restore VM
    // for cold-boot fallback without writable host-mount side effects.
    let bound_checkpoint_disks = match bind_app_restore_checkpoint_disks(
        spawn,
        &vm,
        jailer_enabled,
        &meta.key,
        pinned_disks,
    )
    .await
    {
        Ok(running) => running,
        Err(failure) => {
            drop(persistent_disk);
            return Err(failure);
        }
    };

    let post_restore_start = std::time::Instant::now();
    if !post_restore_mounts.is_empty() || !post_restore_env.is_empty() {
        let has_writable_mounts = post_restore_mounts.iter().any(|m| !m.read_only);
        let session = crate::portal::GuestSession::new(instance_spec.transport.clone());
        let post_restore_result = tokio::time::timeout(APP_RESTORE_POST_RESTORE_TIMEOUT, async {
            let mut container = session.container().await?;
            container
                .post_restore(
                    restored_cid.as_str(),
                    post_restore_mounts.clone(),
                    post_restore_env,
                )
                .await
        })
        .await
        .unwrap_or_else(|_| {
            Err(BoxliteError::Engine(format!(
                "app snapshot Container.PostRestore timed out after {}s",
                APP_RESTORE_POST_RESTORE_TIMEOUT.as_secs()
            )))
        });
        if let Err(err) = post_restore_result {
            if has_writable_mounts {
                tracing::warn!(
                    box_id = %spawn.box_id,
                    key = %meta.key,
                    error = %err,
                    "App snapshot Container.PostRestore failed with writable host mounts; stopping restored VM without cold-boot fallback"
                );
            } else {
                tracing::warn!(
                    box_id = %spawn.box_id,
                    key = %meta.key,
                    error = %err,
                    "App snapshot Container.PostRestore failed; stopping restored VM for cold-boot fallback"
                );
            }
            let failure = stop_and_fail_app_restore(spawn, &vm, jailer_enabled, err).await;
            drop(persistent_disk);
            return Err(classify_post_restore_failure(failure, &post_restore_mounts));
        }
    }
    let post_restore_ms = post_restore_start.elapsed().as_millis();

    tracing::debug!(
        box_id = %spawn.box_id,
        key = %meta.key,
        cow_disk_ms,
        start_restore_ms,
        ready_wait_ms,
        post_restore_ms,
        total_ms = restore_start.elapsed().as_millis(),
        "App snapshot template restore completed"
    );

    Ok(build_app_restore_outcome(
        vm,
        persistent_disk,
        restored_cid,
        Some(bound_checkpoint_disks),
    ))
}

async fn fallback_from_failed_restore(
    spawn: &AppSpawnContext<'_>,
    task_name: &str,
    key: &str,
    err: &BoxliteError,
    instance_spec: &mut InstanceSpec,
) -> BoxliteResult<AppSpawnOutcome> {
    tracing::warn!(
        box_id = %spawn.box_id,
        key = %key,
        error = %err,
        "App-level snapshot restore failed; falling back to cold boot"
    );
    instance_spec.checkpoint_restore = None;
    instance_spec.signal_ready_on_restore = false;
    spawn_cold_from_base_disk(
        spawn.ctx,
        spawn.box_id,
        task_name,
        spawn.base_disk,
        instance_spec,
        spawn.inputs,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn spawn_with_app_snapshot(
    ctx: &InitCtx,
    box_id: &BoxID,
    task_name: &str,
    base_disk: &crate::litebox::init::types::ContainerBaseDisk,
    instance_spec: &mut InstanceSpec,
    inputs: &VmmSpawnInputs,
    container_mounts: &[ContainerMount],
    candidate_profiles: &[&crate::runtime::app_snapshot::AppSnapshotProfile],
) -> BoxliteResult<AppSpawnOutcome> {
    let template_root = inputs
        .runtime
        .app_snapshots()
        .template_root(&inputs.runtime.layout);

    let spawn = AppSpawnContext {
        ctx,
        box_id,
        base_disk,
        inputs,
    };
    let mut seen_warmup_cmds: Vec<&Option<Vec<String>>> = Vec::new();
    for profile in candidate_profiles {
        if seen_warmup_cmds.contains(&&profile.warmup_cmd) {
            continue;
        }
        seen_warmup_cmds.push(&profile.warmup_cmd);

        let key = match compute_app_template_key(
            base_disk,
            instance_spec,
            inputs,
            profile.warmup_cmd.clone(),
            #[cfg(test)]
            None,
        )
        .await
        {
            Ok(key) => key,
            Err(err) => {
                tracing::warn!(
                    box_id = %box_id,
                    profile_image = %profile.image,
                    error = %err,
                    "Failed to compute app snapshot template key; trying next candidate"
                );
                continue;
            }
        };

        let template_dir = template_root.join(&key);
        if let Some(validated) = super::snapshot_template::validate_app_template_dir(
            &template_root,
            &template_dir,
            &key,
            &base_disk.base_disk_path,
        ) {
            return match try_restore_from_app_template(
                &spawn,
                &template_root,
                &template_dir,
                &validated.meta,
                &validated.checkpoint_files,
                instance_spec,
                container_mounts,
            )
            .await
            {
                Ok(outcome) => Ok(outcome),
                Err(RestoreFailure::CanFallback(err)) => {
                    fallback_from_failed_restore(&spawn, task_name, &key, &err, instance_spec).await
                }
                Err(RestoreFailure::PostRestoreFailed(err)) => {
                    tracing::warn!(
                        box_id = %spawn.box_id,
                        key = %key,
                        error = %err,
                        "App-level snapshot PostRestore failed with writable host mounts; aborting without cold-boot fallback"
                    );
                    Err(err)
                }
                Err(RestoreFailure::StopFailed(err)) => Err(err),
            };
        }
    }

    spawn_cold_from_base_disk(ctx, box_id, task_name, base_disk, instance_spec, inputs).await
}

/// Cold boot and template fallback share the same launch and network admission.
async fn spawn_vm(
    box_id: &BoxID,
    config: InstanceSpec,
    inputs: &VmmSpawnInputs,
) -> BoxliteResult<VmHandle> {
    // Clear any stale template container_id override before launching a cold
    // VM so a crash prior to committing Running cannot adopt the old override.
    // Formal checkpoint restore bypasses `spawn_vm` and preserves its CID.
    match inputs.runtime.box_manager.set_container_id(box_id, None) {
        Ok(()) => {}
        // Synthetic unit-test contexts do not always seed a DB row.
        #[cfg(test)]
        Err(BoxliteError::NotFound(_)) => {}
        Err(err) => return Err(err),
    }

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

    if let Some(boot) = inputs.managed.as_ref() {
        // Hand the child to rollback before the caller can suspend again.
        let mut state = boot.admission.lock().await;
        let start = boot.start(box_id, &inputs.runtime);
        let vm = VmHandle::start_managed(&controller, config, start).await?;
        state.guard.set_vm(vm.clone());
        return Ok(vm);
    }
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

    #[test]
    fn read_boot_assets_digests_matches_generation_and_rejects_mismatch() {
        use crate::experimental::custom_kernel::KernelFormat;
        use crate::litebox::archive::sha256_file;

        let dir = tempfile::tempdir().unwrap();
        let boot_dir = dir.path().join("boot");
        let gen_dir = boot_dir.join("generations").join("gen123");
        std::fs::create_dir_all(&gen_dir).unwrap();
        let kernel_path = gen_dir.join("kernel");
        let initramfs_path = gen_dir.join("initramfs");
        std::fs::write(&kernel_path, b"k").unwrap();
        std::fs::write(&initramfs_path, b"i").unwrap();

        let k_sha = sha256_file(&kernel_path).unwrap();
        let i_sha = sha256_file(&initramfs_path).unwrap();
        let write_manifest = |kernel_sha256: &str, initramfs_sha256: Option<&str>| {
            let mut obj = serde_json::json!({
                "version": 1,
                "generation": "gen123",
                "format": "elf",
                "kernel_sha256": kernel_sha256,
            });
            if let Some(i_val) = initramfs_sha256 {
                obj["initramfs_sha256"] = serde_json::json!(i_val);
            }
            std::fs::write(boot_dir.join("current.json"), obj.to_string()).unwrap();
        };

        write_manifest(&k_sha, Some(&i_sha));

        let kernel = PreparedKernel {
            path: kernel_path.clone(),
            format: KernelFormat::Elf,
            initramfs: Some(initramfs_path.clone()),
            command_line: None,
        };
        assert_eq!(
            super::super::snapshot_template::read_boot_assets_digests(&boot_dir, &kernel),
            Some((k_sha.clone(), Some(i_sha.clone())))
        );

        // Wrong generation directory must miss instead of reusing stale digest.
        let other_kernel = PreparedKernel {
            path: boot_dir.join("generations").join("other").join("kernel"),
            format: KernelFormat::Elf,
            initramfs: None,
            command_line: None,
        };
        assert_eq!(
            super::super::snapshot_template::read_boot_assets_digests(&boot_dir, &other_kernel),
            None
        );

        // Initramfs presence mismatch must miss.
        let no_initramfs = PreparedKernel {
            path: kernel_path.clone(),
            format: KernelFormat::Elf,
            initramfs: None,
            command_line: None,
        };
        assert_eq!(
            super::super::snapshot_template::read_boot_assets_digests(&boot_dir, &no_initramfs),
            None
        );

        // Bare 64-char hex without `sha256:` prefix must miss.
        let bare_k = k_sha.strip_prefix("sha256:").unwrap();
        let bare_i = i_sha.strip_prefix("sha256:").unwrap();
        write_manifest(bare_k, Some(&i_sha));
        assert_eq!(
            super::super::snapshot_template::read_boot_assets_digests(&boot_dir, &kernel),
            None
        );
        write_manifest(&k_sha, Some(bare_i));
        assert_eq!(
            super::super::snapshot_template::read_boot_assets_digests(&boot_dir, &kernel),
            None
        );

        // Uppercase hex must miss so digests stay byte-identical to `sha256_file`.
        let upper_k = format!("sha256:{}", bare_k.to_ascii_uppercase());
        write_manifest(&upper_k, Some(&i_sha));
        assert_eq!(
            super::super::snapshot_template::read_boot_assets_digests(&boot_dir, &kernel),
            None
        );
    }

    #[tokio::test]
    async fn create_cow_child_disk_atomic_replaces_stale_disk_with_expected_backing() {
        let dir = tempfile::tempdir().unwrap();
        let base_old = dir.path().join("base-old.ext4");
        let base_new = dir.path().join("base-new.ext4");
        std::fs::write(&base_old, vec![0u8; 4096]).unwrap();
        std::fs::write(&base_new, vec![1u8; 4096]).unwrap();

        let child_path = dir.path().join("disk.qcow2");
        let stale = crate::disk::Qcow2Helper::create_cow_child_disk(
            &base_old,
            crate::disk::BackingFormat::Raw,
            &child_path,
            4096,
        )
        .unwrap();
        let _ = stale.leak();

        let replaced = create_cow_child_disk_atomic(
            None,
            base_new.clone(),
            crate::disk::BackingFormat::Raw,
            child_path.clone(),
            4096,
        )
        .await
        .unwrap();
        let chain = crate::disk::read_backing_chain(&child_path).unwrap();
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0], std::fs::canonicalize(&base_new).unwrap());
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
        drop(replaced);
        assert!(!child_path.exists());
    }

    #[tokio::test]
    async fn create_cow_child_disk_atomic_canonicalizes_symlink_and_preserves_child_on_error() {
        let dir = tempfile::tempdir().unwrap();
        let base_real = dir.path().join("base-real.ext4");
        std::fs::write(&base_real, vec![2u8; 4096]).unwrap();
        let child_path = dir.path().join("disk.qcow2");

        #[cfg(unix)]
        let backing_arg = {
            let link = dir.path().join("base-link.ext4");
            std::os::unix::fs::symlink(&base_real, &link).unwrap();
            link
        };
        #[cfg(not(unix))]
        let backing_arg = base_real.clone();

        let created = create_cow_child_disk_atomic(
            None,
            backing_arg,
            crate::disk::BackingFormat::Raw,
            child_path.clone(),
            4096,
        )
        .await
        .unwrap();
        let chain = crate::disk::read_backing_chain(&child_path).unwrap();
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0], std::fs::canonicalize(&base_real).unwrap());

        // Missing backing path must fail without replacing the existing child disk
        // or leaving temporary files behind.
        let err = create_cow_child_disk_atomic(
            None,
            dir.path().join("does-not-exist.ext4"),
            crate::disk::BackingFormat::Raw,
            child_path.clone(),
            4096,
        )
        .await
        .err()
        .expect("missing backing path must fail");
        assert!(err.to_string().contains("canonicalize"), "{err}");
        let chain_after = crate::disk::read_backing_chain(&child_path).unwrap();
        assert_eq!(chain_after, chain);
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
        drop(created);
    }

    #[tokio::test]
    async fn create_cow_child_disk_atomic_cancel_holds_op_lock_until_publish_exits() {
        use crate::litebox::config::{BoxConfig, ContainerRuntimeConfig};
        use crate::runtime::id::BoxIDMint;
        use crate::runtime::options::BoxliteOptions;
        use crate::runtime::rt_impl::RuntimeImpl;
        use chrono::Utc;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: dir.path().join("home"),
            ..Default::default()
        })
        .unwrap();
        let box_id = BoxIDMint::mint();
        let layout = runtime
            .layout
            .box_layout(box_id.as_str(), false)
            .expect("box layout");
        layout.prepare().unwrap();
        let lock_id = runtime.lock_manager.allocate().unwrap();
        runtime
            .disk_lock_manager
            .allocate_and_retrieve(lock_id)
            .unwrap();
        let locker = runtime.lock_manager.retrieve(lock_id).unwrap();
        let op_guard = crate::lock::OwnedLockGuard::new_async(Arc::clone(&locker)).await;

        let config = BoxConfig {
            id: box_id.clone(),
            name: None,
            created_at: Utc::now(),
            container: ContainerRuntimeConfig {
                id: ContainerID::new(),
            },
            options: BoxOptions::default(),
            engine_kind: VmmKind::Native,
            box_home: layout.root().to_path_buf(),
        };
        let mut init_ctx = InitPipelineContext::new(config, runtime.clone(), false, false, None);
        init_ctx.guard.set_layout(layout);
        init_ctx.guard.set_operation_lock(op_guard);
        let ctx = Arc::new(tokio::sync::Mutex::new(init_ctx));

        let backing = dir.path().join("base.ext4");
        std::fs::write(&backing, vec![3u8; 4096]).unwrap();
        let child_path = dir.path().join("disk.qcow2");

        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let publish_done = Arc::new(AtomicBool::new(false));
        let publish_done_for_hook = Arc::clone(&publish_done);

        let mut fut = Box::pin(create_cow_child_disk_atomic_with_hook(
            Some(&ctx),
            backing,
            crate::disk::BackingFormat::Raw,
            child_path.clone(),
            4096,
            move || {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
                publish_done_for_hook.store(true, Ordering::Release);
            },
        ));

        // Poll until the blocking publish closure enters the gate.
        tokio::select! {
            _ = tokio::task::spawn_blocking(move || entered_rx.recv().unwrap()) => {}
            res = &mut fut => panic!("publish unexpectedly completed before gate (ok={})", res.is_ok()),
        }

        // Cancel the caller future and drop ctx (triggering CleanupGuard::drop).
        drop(fut);
        drop(ctx);

        // op_lock must remain held while the publish closure is still blocked.
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(!publish_done.load(Ordering::Acquire));
        assert!(
            crate::lock::LockGuard::try_new(locker.as_ref()).is_none(),
            "op_lock must remain held until blocking COW disk publish exits"
        );

        release_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if crate::lock::LockGuard::try_new(locker.as_ref()).is_some() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("op_lock must be released after blocking COW disk publish exits");
        assert!(publish_done.load(Ordering::Acquire));
        assert!(child_path.exists());
    }

    #[tokio::test]
    async fn ensure_boot_assets_staged_materializes_deferred_kernel_only_when_deferred() {
        use crate::experimental::custom_kernel::{KernelFormat, KernelOptions};
        use crate::litebox::config::{BoxConfig, ContainerRuntimeConfig};
        use crate::litebox::init::types::PreparedBootAssets;
        use crate::runtime::layout::{BoxFilesystemLayout, FsLayoutConfig};
        use crate::runtime::options::BoxliteOptions;
        use crate::runtime::rt_impl::RuntimeImpl;
        use chrono::Utc;

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: dir.path().join("home"),
            ..Default::default()
        })
        .unwrap();
        let layout = BoxFilesystemLayout::new(
            dir.path().join("box"),
            FsLayoutConfig::without_bind_mount(),
            false,
        );
        let source_kernel = dir.path().join("vmlinux");
        std::fs::write(&source_kernel, b"\x7fELF-deferred-materialize").unwrap();
        let format = {
            #[cfg(target_arch = "x86_64")]
            {
                KernelFormat::Elf
            }
            #[cfg(target_arch = "aarch64")]
            {
                KernelFormat::PeGz
            }
            #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
            {
                KernelFormat::Raw
            }
        };

        let mut options = BoxOptions::default();
        options.advanced.kernel = Some(KernelOptions::new(&source_kernel).with_format(format));
        let box_id = crate::runtime::id::BoxIDMint::mint();
        let mut init_ctx = InitPipelineContext::new(
            BoxConfig {
                id: box_id.clone(),
                name: None,
                created_at: Utc::now(),
                container: ContainerRuntimeConfig {
                    id: ContainerID::new(),
                },
                options,
                engine_kind: VmmKind::Native,
                box_home: layout.root().to_path_buf(),
            },
            runtime,
            false,
            false,
            None,
        );
        init_ctx.layout = Some(layout.clone());
        init_ctx.container_image_config = Some(ContainerImageConfig::default());
        init_ctx.container_disk = Some(crate::disk::Disk::new(
            layout.disk_path(),
            crate::disk::DiskFormat::Qcow2,
            true,
        ));
        init_ctx.boot_assets = Some(PreparedBootAssets {
            kernel: Some(PreparedKernel {
                path: source_kernel.clone(),
                format,
                initramfs: None,
                command_line: None,
            }),
            deferred_stage: true,
        });
        init_ctx.guard.disarm();

        let inputs = VmmSpawnInputs::from_context(&init_ctx).unwrap();
        assert!(inputs.boot_assets_deferred);
        let ctx = std::sync::Arc::new(tokio::sync::Mutex::new(init_ctx));
        let mut spec = crate::vmm::tests::instance_spec();
        spec.kernel = inputs.prepared_kernel.clone();

        ensure_boot_assets_staged(&ctx, &box_id, "vmm_spawn", &inputs, &mut spec)
            .await
            .unwrap();
        let staged = spec.kernel.expect("staged kernel");
        assert!(
            staged
                .path
                .starts_with(layout.boot_dir().join("generations"))
        );
        assert!(layout.boot_dir().join("current.json").is_file());
        let assets = ctx.lock().await.boot_assets.clone().unwrap();
        assert!(!assets.deferred_stage);
        assert_eq!(assets.kernel.unwrap().path, staged.path);

        // Non-deferred inputs are a no-op even when the source kernel is removed.
        std::fs::remove_file(&source_kernel).unwrap();
        let non_deferred_inputs = VmmSpawnInputs::from_context(&*ctx.lock().await).unwrap();
        assert!(!non_deferred_inputs.boot_assets_deferred);
        let mut spec2 = crate::vmm::tests::instance_spec();
        spec2.kernel = Some(staged.clone());
        ensure_boot_assets_staged(&ctx, &box_id, "vmm_spawn", &non_deferred_inputs, &mut spec2)
            .await
            .unwrap();
        assert_eq!(spec2.kernel.unwrap().path, staged.path);
    }

    #[test]
    fn pin_cold_launch_disks_pins_with_static_volumes_and_mounts() {
        use crate::runtime::layout::FsLayoutConfig;

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let bases_dir = dir.path().join("bases");
        std::fs::create_dir_all(&bases_dir).unwrap();
        let base_path = bases_dir.join("base.ext4");
        std::fs::write(&base_path, vec![0u8; 4096]).unwrap();

        let box_id = crate::runtime::id::BoxIDMint::mint();
        let layout = BoxFilesystemLayout::new(
            dir.path().join(box_id.as_str()),
            FsLayoutConfig::without_bind_mount(),
            false,
        );
        layout.prepare().unwrap();
        let disk = crate::disk::Qcow2Helper::create_cow_child_disk(
            &base_path,
            crate::disk::BackingFormat::Raw,
            &layout.disk_path(),
            4096,
        )
        .unwrap();
        let _ = disk.leak();

        let mut spec = crate::vmm::tests::instance_spec();
        spec.engine = VmmKind::Native;
        spec.box_id = box_id.to_string();
        spec.exit_file = layout.exit_file_path();
        spec.guest_rootfs = None;
        spec.transport = BoxTransport::unix(layout.sockets().box_sock());
        spec.ready_transport = BoxTransport::unix(layout.sockets().ready_sock());
        spec.block_devices = crate::vmm::BlockDevices::new();
        spec.block_devices.add(crate::vmm::BlockDevice {
            block_id: "vda".into(),
            disk_path: layout.disk_path(),
            read_only: false,
            format: crate::vmm::DiskFormat::Qcow2,
        });
        // Static volumes and mounts attach via virtio-fs (`fs_shares`), which
        // must not prevent pinning the block disk for full checkpoint export.
        spec.fs_shares.add("vol0", dir.path().join("vol"), false);

        let pinned = pin_cold_launch_disks(&Ok("linux-x86_64-kvm"), &spec, &layout, &bases_dir);
        assert!(pinned.is_some(), "expected LaunchDisks::pin to succeed");

        let ineligible = Err(BoxliteError::Unsupported("not eligible".into()));
        assert!(pin_cold_launch_disks(&ineligible, &spec, &layout, &bases_dir).is_none());

        layout.sockets().remove();
    }

    #[tokio::test]
    async fn finish_app_restore_start_preserves_disk_and_guard_on_stop_failed() {
        use crate::litebox::config::{BoxConfig, ContainerRuntimeConfig};
        use crate::litebox::init::types::CleanupGuard;
        use crate::litebox::state::BoxState;
        use crate::runtime::id::BoxIDMint;
        use crate::runtime::layout::FsLayoutConfig;
        use crate::runtime::options::BoxliteOptions;
        use crate::runtime::rt_impl::RuntimeImpl;
        use crate::runtime::types::BoxStatus;
        use crate::vmm::VmmError;
        use crate::vmm::controller::StartError;
        use chrono::Utc;

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: dir.path().join("home"),
            ..Default::default()
        })
        .unwrap();

        // Case 1: StopFailed -> returns RestoreFailure::StopFailed, leaks disk,
        // marks CleanupGuard to preserve the unstopped shim PID and Paused state.
        let box_id = BoxIDMint::mint();
        let layout = BoxFilesystemLayout::new(
            dir.path().join(box_id.as_str()),
            FsLayoutConfig::without_bind_mount(),
            false,
        );
        layout.prepare().unwrap();
        let box_config = BoxConfig {
            id: box_id.clone(),
            name: None,
            created_at: Utc::now(),
            container: ContainerRuntimeConfig {
                id: ContainerID::new(),
            },
            options: BoxOptions::default(),
            engine_kind: VmmKind::Native,
            box_home: layout.root().to_path_buf(),
        };
        runtime
            .box_manager
            .add_box(&box_config, &BoxState::new())
            .unwrap();

        let (mut child, _vm) =
            crate::vmm::controller::stand_in_shim(&layout, &box_id, VmmKind::Native);
        let child_pid = child.id();

        let disk_path = layout.disk_path();
        std::fs::write(&disk_path, b"keep-disk").unwrap();
        // Flip to persistent before `start_restore` (matching `try_restore_from_app_template`).
        let persistent_disk =
            crate::disk::Disk::new(disk_path.clone(), crate::disk::DiskFormat::Qcow2, true);
        let mut guard = CleanupGuard::new(runtime.clone(), box_id.clone());
        guard.set_layout(layout.clone());

        let stop_failed = finish_app_restore_start_with_reap(
            &runtime.box_manager,
            &box_id,
            &disk_path,
            &layout,
            &mut guard,
            Err(StartError::StopFailed {
                pid: child_pid,
                error: VmmError::Runtime(BoxliteError::Engine("stop failed".into())),
            }),
            true,
            true,
            Some(child_pid),
            false,
            |_id, _timeout| async { Ok(()) },
        )
        .await;
        assert!(matches!(stop_failed, Err(RestoreFailure::StopFailed(_))));
        assert!(
            disk_path.exists(),
            "disk.qcow2 must be preserved when stopping restore shim failed"
        );
        // Even if shim.pid is removed/corrupted after StopFailed, unstopped_pid keeps Paused + Some(pid).
        std::fs::remove_file(layout.pid_file_path()).unwrap();
        let _ = guard.cleanup().await;
        let persisted = runtime.box_manager.update_box(&box_id).unwrap();
        assert_eq!(persisted.status, BoxStatus::Paused);
        assert_eq!(persisted.pid, Some(child_pid));
        assert!(disk_path.exists());
        drop(persistent_disk);
        let _ = child.kill();
        let _ = child.wait();

        // Case 2: Stopped (pre-spawn or confirmed stopped) -> returns CanFallback
        // and deletes the temporary disk without marking Paused.
        let box_id2 = BoxIDMint::mint();
        let layout2 = BoxFilesystemLayout::new(
            dir.path().join(box_id2.as_str()),
            FsLayoutConfig::without_bind_mount(),
            false,
        );
        layout2.prepare().unwrap();
        let box_config2 = BoxConfig {
            id: box_id2.clone(),
            name: None,
            created_at: Utc::now(),
            container: ContainerRuntimeConfig {
                id: ContainerID::new(),
            },
            options: BoxOptions::default(),
            engine_kind: VmmKind::Native,
            box_home: layout2.root().to_path_buf(),
        };
        runtime
            .box_manager
            .add_box(&box_config2, &BoxState::new())
            .unwrap();

        let disk_path2 = layout2.disk_path();
        std::fs::write(&disk_path2, b"drop-disk").unwrap();
        let mut guard2 = CleanupGuard::new(runtime.clone(), box_id2.clone());
        guard2.set_layout(layout2.clone());

        let stopped = finish_app_restore_start_with_reap(
            &runtime.box_manager,
            &box_id2,
            &disk_path2,
            &layout2,
            &mut guard2,
            Err(StartError::Stopped(VmmError::Runtime(
                BoxliteError::InvalidState("verify failed".into()),
            ))),
            false,
            false,
            None,
            false,
            |_id, _timeout| async { Ok(()) },
        )
        .await;
        assert!(matches!(stopped, Err(RestoreFailure::CanFallback(_))));
        assert!(
            !disk_path2.exists(),
            "temporary disk should be removed when restore failed cleanly"
        );
        let _ = guard2.cleanup().await;
        let persisted2 = runtime.box_manager.update_box(&box_id2).unwrap();
        assert_eq!(persisted2.status, BoxStatus::Failed);
    }

    #[tokio::test]
    async fn jailed_app_restore_fallback_requires_cgroup_empty_verification() {
        use crate::litebox::config::{BoxConfig, ContainerRuntimeConfig};
        use crate::litebox::init::types::CleanupGuard;
        use crate::litebox::state::BoxState;
        use crate::runtime::id::BoxIDMint;
        use crate::runtime::layout::FsLayoutConfig;
        use crate::runtime::options::BoxliteOptions;
        use crate::runtime::rt_impl::RuntimeImpl;
        use crate::runtime::types::BoxStatus;
        use crate::vmm::VmmError;
        use crate::vmm::controller::StartError;
        use chrono::Utc;

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: dir.path().join("home"),
            ..Default::default()
        })
        .unwrap();

        let restored_cid = ContainerID::new();
        let resolved_image_b = crate::images::ResolvedImage {
            manifest_digest:
                "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                    .to_string(),
            total_layer_size: 4096,
        };

        let seed = |pid: u32, cid: &ContainerID| {
            let box_id = BoxIDMint::mint();
            let layout = BoxFilesystemLayout::new(
                dir.path().join(box_id.as_str()),
                FsLayoutConfig::without_bind_mount(),
                false,
            );
            layout.prepare().unwrap();
            let box_config = BoxConfig {
                id: box_id.clone(),
                name: None,
                created_at: Utc::now(),
                container: ContainerRuntimeConfig {
                    id: ContainerID::new(),
                },
                options: BoxOptions::default(),
                engine_kind: VmmKind::Native,
                box_home: layout.root().to_path_buf(),
            };
            runtime
                .box_manager
                .add_box(&box_config, &BoxState::new())
                .unwrap();
            runtime
                .box_manager
                .record_app_restore_launch(&box_id, pid, cid, Some(&resolved_image_b))
                .unwrap();
            let disk_path = layout.disk_path();
            std::fs::write(&disk_path, b"disk-payload").unwrap();
            (box_id, layout, disk_path)
        };

        // 1. StartError::Stopped after before_write with jailed reap failure -> StopFailed, keep disk/guard/Paused fence.
        let (box_id1, layout1, disk1) = seed(11111, &restored_cid);
        let mut guard1 = CleanupGuard::new(runtime.clone(), box_id1.clone());
        guard1.set_layout(layout1.clone());
        guard1.mark_preserve_unstopped_vm_on_stop_failure();
        guard1.record_unstopped_restore_pid(11111);
        let res1 = finish_app_restore_start_with_reap(
            &runtime.box_manager,
            &box_id1,
            &disk1,
            &layout1,
            &mut guard1,
            Err(StartError::Stopped(VmmError::Runtime(
                BoxliteError::Engine("verify failed".into()),
            ))),
            true,
            true,
            Some(11111),
            true,
            |_id, _timeout| async { Err(BoxliteError::InvalidState("cgroup not empty".into())) },
        )
        .await;
        assert!(matches!(res1, Err(RestoreFailure::StopFailed(_))));
        assert!(disk1.exists());
        let _ = guard1.cleanup().await;
        let state1 = runtime.box_manager.update_box(&box_id1).unwrap();
        assert_eq!(state1.status, BoxStatus::Paused);
        assert_eq!(state1.pid, Some(11111));
        assert_eq!(state1.container_id.as_ref(), Some(&restored_cid));
        assert_eq!(state1.rootfs_initialized, Some(true));
        assert_eq!(state1.resolved_image.as_ref(), Some(&resolved_image_b));

        // 2. StartError::Stopped after before_write with jailed reap success -> CanFallback, clear Paused fence, keep disk & provenance.
        let (box_id2, layout2, disk2) = seed(22222, &restored_cid);
        let mut guard2 = CleanupGuard::new(runtime.clone(), box_id2.clone());
        guard2.set_layout(layout2.clone());
        guard2.mark_preserve_unstopped_vm_on_stop_failure();
        guard2.record_unstopped_restore_pid(22222);
        let res2 = finish_app_restore_start_with_reap(
            &runtime.box_manager,
            &box_id2,
            &disk2,
            &layout2,
            &mut guard2,
            Err(StartError::Stopped(VmmError::Runtime(
                BoxliteError::Engine("verify failed".into()),
            ))),
            true,
            true,
            Some(22222),
            true,
            |_id, _timeout| async { Ok(()) },
        )
        .await;
        assert!(matches!(res2, Err(RestoreFailure::CanFallback(_))));
        assert!(disk2.exists());
        let state2 = runtime.box_manager.update_box(&box_id2).unwrap();
        assert_eq!(state2.status, BoxStatus::Failed);
        assert_eq!(state2.pid, None);
        assert_eq!(state2.container_id.as_ref(), Some(&restored_cid));
        assert_eq!(state2.rootfs_initialized, Some(true));
        assert_eq!(state2.resolved_image.as_ref(), Some(&resolved_image_b));
        guard2.disarm();

        // 3. Readiness failure after vm.stop()==Ok with jailed reap failure while guard holds
        //    the stopped launcher VmHandle -> take_vm() prevents CleanupGuard from downgrading to Failed.
        let (box_id3, layout3, disk3) = seed(33333, &restored_cid);
        let (mut child3, vm3) =
            crate::vmm::controller::stand_in_shim(&layout3, &box_id3, VmmKind::Native);
        let child3_pid = child3.id();
        // Simulate the outer launcher exiting (vm.stop() returned Ok(())) while a
        // jailed descendant remains alive in the cgroup (verify_cgroup_empty returns Err).
        let _ = child3.kill();
        let _ = child3.wait();
        let mut init_ctx3 = InitPipelineContext::new(
            BoxConfig {
                id: box_id3.clone(),
                name: None,
                created_at: Utc::now(),
                container: ContainerRuntimeConfig {
                    id: ContainerID::new(),
                },
                options: BoxOptions::default(),
                engine_kind: VmmKind::Native,
                box_home: layout3.root().to_path_buf(),
            },
            runtime.clone(),
            false,
            false,
            None,
        );
        init_ctx3.guard.set_layout(layout3.clone());
        init_ctx3.guard.set_vm(vm3);
        init_ctx3.guard.mark_preserve_unstopped_vm_on_stop_failure();
        init_ctx3.guard.record_unstopped_restore_pid(child3_pid);
        let ctx3 = std::sync::Arc::new(tokio::sync::Mutex::new(init_ctx3));
        let fail3 = finish_app_restore_ready_failure_with_reap(
            &runtime.box_manager,
            &box_id3,
            &layout3,
            &ctx3,
            BoxliteError::Engine("ready timeout".into()),
            Ok(()),
            child3_pid,
            true,
            |_id, _timeout| async { Err(BoxliteError::InvalidState("cgroup busy".into())) },
        )
        .await;
        assert!(matches!(fail3, RestoreFailure::StopFailed(_)));
        assert!(disk3.exists());
        let _ = ctx3.lock().await.guard.cleanup().await;
        let state3 = runtime.box_manager.update_box(&box_id3).unwrap();
        assert_eq!(state3.status, BoxStatus::Paused);
        assert_eq!(state3.pid, Some(child3_pid));
        assert_eq!(state3.container_id.as_ref(), Some(&restored_cid));
        assert_eq!(state3.rootfs_initialized, Some(true));
        assert_eq!(state3.resolved_image.as_ref(), Some(&resolved_image_b));

        // 4. Readiness failure after vm.stop()==Ok with jailed reap success -> CanFallback, clear Paused fence, keep disk & provenance.
        let (box_id4, layout4, disk4) = seed(44444, &restored_cid);
        let mut init_ctx4 = InitPipelineContext::new(
            BoxConfig {
                id: box_id4.clone(),
                name: None,
                created_at: Utc::now(),
                container: ContainerRuntimeConfig {
                    id: ContainerID::new(),
                },
                options: BoxOptions::default(),
                engine_kind: VmmKind::Native,
                box_home: layout4.root().to_path_buf(),
            },
            runtime.clone(),
            false,
            false,
            None,
        );
        init_ctx4.guard.set_layout(layout4.clone());
        init_ctx4.guard.mark_preserve_unstopped_vm_on_stop_failure();
        init_ctx4.guard.record_unstopped_restore_pid(44444);
        let ctx4 = std::sync::Arc::new(tokio::sync::Mutex::new(init_ctx4));
        let fail4 = finish_app_restore_ready_failure_with_reap(
            &runtime.box_manager,
            &box_id4,
            &layout4,
            &ctx4,
            BoxliteError::Engine("ready timeout".into()),
            Ok(()),
            44444,
            true,
            |_id, _timeout| async { Ok(()) },
        )
        .await;
        assert!(matches!(fail4, RestoreFailure::CanFallback(_)));
        assert!(disk4.exists());
        let state4 = runtime.box_manager.update_box(&box_id4).unwrap();
        assert_eq!(state4.status, BoxStatus::Failed);
        assert_eq!(state4.pid, None);
        assert_eq!(state4.container_id.as_ref(), Some(&restored_cid));
        assert_eq!(state4.rootfs_initialized, Some(true));
        assert_eq!(state4.resolved_image.as_ref(), Some(&resolved_image_b));
        ctx4.lock().await.guard.disarm();
    }

    #[tokio::test]
    async fn cold_restart_clears_stale_template_container_id_before_spawn_while_checkpoint_restore_preserves_it()
     {
        use crate::litebox::config::{BoxConfig, ContainerRuntimeConfig};
        use crate::litebox::state::BoxState;
        use crate::runtime::id::BoxIDMint;
        use crate::runtime::layout::FsLayoutConfig;
        use crate::runtime::options::BoxliteOptions;
        use crate::runtime::rt_impl::RuntimeImpl;
        use crate::runtime::types::BoxStatus;
        use chrono::Utc;

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: dir.path().join("home"),
            ..Default::default()
        })
        .unwrap();

        // 1. Stopped box carrying a stale template container_id override.
        let cold_id = BoxIDMint::mint();
        let cold_layout = BoxFilesystemLayout::new(
            dir.path().join(cold_id.as_str()),
            FsLayoutConfig::without_bind_mount(),
            false,
        );
        cold_layout.prepare().unwrap();
        let original_cid = ContainerID::new();
        let stale_template_cid = ContainerID::new();
        let cold_config = BoxConfig {
            id: cold_id.clone(),
            name: None,
            created_at: Utc::now(),
            container: ContainerRuntimeConfig {
                id: original_cid.clone(),
            },
            options: BoxOptions {
                network: crate::runtime::options::NetworkSpec::Disabled,
                ..Default::default()
            },
            engine_kind: VmmKind::Native,
            box_home: cold_layout.root().to_path_buf(),
        };
        let mut cold_state = BoxState::new();
        cold_state.set_status(BoxStatus::Stopped);
        cold_state.container_id = Some(stale_template_cid);
        runtime
            .box_manager
            .add_box(&cold_config, &cold_state)
            .unwrap();

        let disk_path = cold_layout.disk_path();
        std::fs::write(&disk_path, b"cold-disk").unwrap();
        let inputs = VmmSpawnInputs {
            managed: None,
            outbound_policy: None,
            options: cold_config.options.clone(),
            layout: cold_layout.clone(),
            container_image_config: Some(ContainerImageConfig::default()),
            prepared_kernel: None,
            boot_assets_deferred: false,
            container_disk_path: disk_path,
            container_base_disk: None,
            container_id: original_cid.clone(),
            engine_kind: VmmKind::Native,
            runtime: runtime.clone(),
            reuse_rootfs: true,
            checkpoint_restore: false,
            checkpoint_restore_guest_rootfs: None,
            never_started: false,
            persisted_disk_resized: false,
            auto_start: true,
            skip_app_snapshot: false,
        };
        let (spec, _, _, _, _, _) = build_config(&cold_id, &inputs, None).await.unwrap();
        // Simulate crash right after detached cold-start shim launch (before Running commit).
        START_VM
            .scope(|_| Ok(()), spawn_vm(&cold_id, spec, &inputs))
            .await
            .unwrap();
        let mut recovered = runtime.box_manager.update_box(&cold_id).unwrap();
        assert_eq!(
            recovered.container_id, None,
            "cold spawn must clear stale template container_id before launching VM"
        );
        recovered.adopt_recovered_shim(77777);
        assert_eq!(recovered.status, BoxStatus::Running);
        assert_eq!(recovered.container_id, None);

        // 2. Formal checkpoint restore bypasses spawn_vm and preserves its container_id.
        let ckpt_id = BoxIDMint::mint();
        let ckpt_layout = BoxFilesystemLayout::new(
            dir.path().join(ckpt_id.as_str()),
            FsLayoutConfig::without_bind_mount(),
            false,
        );
        ckpt_layout.prepare().unwrap();
        let ckpt_cid = ContainerID::new();
        let ckpt_config = BoxConfig {
            id: ckpt_id.clone(),
            name: None,
            created_at: Utc::now(),
            container: ContainerRuntimeConfig {
                id: ckpt_cid.clone(),
            },
            options: BoxOptions::default(),
            engine_kind: VmmKind::Native,
            box_home: ckpt_layout.root().to_path_buf(),
        };
        let mut ckpt_state = BoxState::new();
        ckpt_state.set_status(BoxStatus::Paused);
        ckpt_state.container_id = Some(ckpt_cid.clone());
        ckpt_state.pending_memory_restore = true;
        runtime
            .box_manager
            .add_box(&ckpt_config, &ckpt_state)
            .unwrap();

        let mut ckpt_ctx =
            InitPipelineContext::new(ckpt_config, runtime.clone(), false, false, None);
        ckpt_ctx.layout = Some(ckpt_layout);
        ckpt_ctx.checkpoint_restore = true;
        ckpt_ctx.guard.disarm();
        let err = Box::new(VmmSpawnTask)
            .run(std::sync::Arc::new(tokio::sync::Mutex::new(ckpt_ctx)))
            .await
            .expect_err("missing checkpoint disk fails before launch");
        assert!(matches!(err, BoxliteError::Storage(_)));
        let ckpt_after = runtime.box_manager.update_box(&ckpt_id).unwrap();
        assert_eq!(
            ckpt_after.container_id.as_ref(),
            Some(&ckpt_cid),
            "formal checkpoint restore must preserve container_id"
        );
    }

    #[tokio::test]
    async fn app_restore_launch_state_persists_before_ready_and_resets_on_confirmed_stop() {
        use crate::litebox::config::{BoxConfig, ContainerRuntimeConfig};
        use crate::litebox::init::types::CleanupGuard;
        use crate::litebox::state::BoxState;
        use crate::runtime::id::BoxIDMint;
        use crate::runtime::layout::FsLayoutConfig;
        use crate::runtime::options::BoxliteOptions;
        use crate::runtime::rt_impl::RuntimeImpl;
        use crate::runtime::types::BoxStatus;
        use chrono::Utc;

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: dir.path().join("home"),
            ..Default::default()
        })
        .unwrap();

        let restored_cid = ContainerID::new();
        let resolved_image_b = crate::images::ResolvedImage {
            manifest_digest:
                "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                    .to_string(),
            total_layer_size: 8192,
        };

        let make_box = |pid: u32| {
            let box_id = BoxIDMint::mint();
            let layout = BoxFilesystemLayout::new(
                dir.path().join(box_id.as_str()),
                FsLayoutConfig::without_bind_mount(),
                false,
            );
            layout.prepare().unwrap();
            let config = BoxConfig {
                id: box_id.clone(),
                name: None,
                created_at: Utc::now(),
                container: ContainerRuntimeConfig {
                    id: ContainerID::new(),
                },
                options: BoxOptions::default(),
                engine_kind: VmmKind::Native,
                box_home: layout.root().to_path_buf(),
            };
            runtime
                .box_manager
                .add_box(&config, &BoxState::new())
                .unwrap();
            runtime
                .box_manager
                .record_app_restore_launch(&box_id, pid, &restored_cid, Some(&resolved_image_b))
                .unwrap();
            (box_id, layout)
        };

        // (a) Before Ready crash fence persists Paused + pid + container_id + rootfs_initialized + resolved_image.
        let (box_a, _layout_a) = make_box(88888);
        let fenced = runtime.box_manager.update_box(&box_a).unwrap();
        assert_eq!(fenced.status, BoxStatus::Paused);
        assert_eq!(fenced.pid, Some(88888));
        assert_eq!(fenced.container_id.as_ref(), Some(&restored_cid));
        assert_eq!(fenced.rootfs_initialized, Some(true));
        assert_eq!(fenced.resolved_image.as_ref(), Some(&resolved_image_b));

        // (b) clear_app_restore_fence atomically releases Paused to Failed(pid=None)
        //     while preserving container_id, rootfs_initialized, and resolved_image.
        runtime.box_manager.clear_app_restore_fence(&box_a).unwrap();
        let cleared = runtime.box_manager.update_box(&box_a).unwrap();
        assert_eq!(cleared.status, BoxStatus::Failed);
        assert_eq!(cleared.pid, None);
        assert_eq!(cleared.container_id.as_ref(), Some(&restored_cid));
        assert_eq!(cleared.rootfs_initialized, Some(true));
        assert_eq!(cleared.resolved_image.as_ref(), Some(&resolved_image_b));

        // (c) CleanupGuard with stopped == true and preserve_unstopped_vm_on_stop_failure
        //     marks Failed(pid=None) while preserving container_id, disk.qcow2, and provenance.
        let (box_b, layout_b) = make_box(99999);
        let disk_b = layout_b.disk_path();
        std::fs::write(&disk_b, b"keep-cow").unwrap();
        let (mut child_b, vm_b) =
            crate::vmm::controller::stand_in_shim(&layout_b, &box_b, VmmKind::Native);
        let _ = child_b.kill();
        let _ = child_b.wait();
        let mut guard_b = CleanupGuard::new(runtime.clone(), box_b.clone());
        guard_b.set_layout(layout_b.clone());
        guard_b.set_vm(vm_b);
        guard_b.mark_preserve_unstopped_vm_on_stop_failure();
        guard_b.mark_rootfs_initialized();
        guard_b.set_resolved_image(Some(resolved_image_b.clone()));
        let _ = guard_b.cleanup().await;
        let failed = runtime.box_manager.update_box(&box_b).unwrap();
        assert_eq!(failed.status, BoxStatus::Failed);
        assert_eq!(failed.pid, None);
        assert_eq!(failed.container_id.as_ref(), Some(&restored_cid));
        assert_eq!(failed.rootfs_initialized, Some(true));
        assert_eq!(failed.resolved_image.as_ref(), Some(&resolved_image_b));
        assert!(disk_b.exists());
        assert!(!layout_b.pid_file_path().exists());
    }

    #[tokio::test]
    async fn finish_app_restore_ready_failure_cancel_during_cgroup_wait_preserves_isolation() {
        use crate::litebox::config::{BoxConfig, ContainerRuntimeConfig};
        use crate::litebox::state::BoxState;
        use crate::runtime::id::BoxIDMint;
        use crate::runtime::layout::FsLayoutConfig;
        use crate::runtime::options::BoxliteOptions;
        use crate::runtime::rt_impl::RuntimeImpl;
        use crate::runtime::types::BoxStatus;
        use chrono::Utc;
        use std::sync::Arc;
        use tokio::sync::Notify;

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: dir.path().join("home"),
            ..Default::default()
        })
        .unwrap();

        let box_id = BoxIDMint::mint();
        let layout = BoxFilesystemLayout::new(
            dir.path().join(box_id.as_str()),
            FsLayoutConfig::without_bind_mount(),
            false,
        );
        layout.prepare().unwrap();
        let box_config = BoxConfig {
            id: box_id.clone(),
            name: None,
            created_at: Utc::now(),
            container: ContainerRuntimeConfig {
                id: ContainerID::new(),
            },
            options: BoxOptions::default(),
            engine_kind: VmmKind::Native,
            box_home: layout.root().to_path_buf(),
        };
        runtime
            .box_manager
            .add_box(&box_config, &BoxState::new())
            .unwrap();

        let restored_cid = ContainerID::new();
        let resolved_image = crate::images::ResolvedImage {
            manifest_digest:
                "sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"
                    .to_string(),
            total_layer_size: 4096,
        };
        let (mut child, vm) =
            crate::vmm::controller::stand_in_shim(&layout, &box_id, VmmKind::Native);
        let child_pid = child.id();
        let _ = child.kill();
        let _ = child.wait();
        runtime
            .box_manager
            .record_app_restore_launch(&box_id, child_pid, &restored_cid, Some(&resolved_image))
            .unwrap();
        let disk_path = layout.disk_path();
        std::fs::write(&disk_path, b"keep-disk-during-drain").unwrap();

        let mut init_ctx =
            InitPipelineContext::new(box_config, runtime.clone(), false, false, None);
        init_ctx.guard.set_layout(layout.clone());
        init_ctx.guard.set_vm(vm);
        init_ctx.guard.mark_preserve_unstopped_vm_on_stop_failure();
        init_ctx.guard.record_unstopped_restore_pid(child_pid);
        let ctx = Arc::new(tokio::sync::Mutex::new(init_ctx));

        let waiting = Arc::new(Notify::new());
        let waiting_for_verify = Arc::clone(&waiting);
        let ready_failure = finish_app_restore_ready_failure_with_reap(
            &runtime.box_manager,
            &box_id,
            &layout,
            &ctx,
            BoxliteError::Engine("ready timeout".into()),
            Ok(()),
            child_pid,
            true,
            move |_id, _timeout| {
                let waiting_for_verify = Arc::clone(&waiting_for_verify);
                async move {
                    waiting_for_verify.notify_one();
                    std::future::pending::<BoxliteResult<()>>().await
                }
            },
        );

        // Cancel the future while suspended inside confirm_app_restore_stopped_for_fallback().
        tokio::select! {
            _ = ready_failure => panic!("pending cgroup drain verification must not finish"),
            _ = waiting.notified() => {}
        }

        let _ = ctx.lock().await.guard.cleanup().await;
        let persisted = runtime.box_manager.update_box(&box_id).unwrap();
        assert_eq!(
            persisted.status,
            BoxStatus::Paused,
            "cancelling while waiting for jailed cgroup drain must keep Paused isolation"
        );
        assert_eq!(persisted.pid, Some(child_pid));
        assert_eq!(persisted.container_id.as_ref(), Some(&restored_cid));
        assert_eq!(persisted.rootfs_initialized, Some(true));
        assert_eq!(persisted.resolved_image.as_ref(), Some(&resolved_image));
        assert!(disk_path.exists());
    }

    #[tokio::test]
    async fn app_restore_outcome_does_not_overwrite_presave_rollback_with_async_persist() {
        use crate::litebox::config::{BoxConfig, ContainerRuntimeConfig};
        use crate::litebox::state::BoxState;
        use crate::runtime::id::BoxIDMint;
        use crate::runtime::layout::FsLayoutConfig;
        use crate::runtime::options::BoxliteOptions;
        use crate::runtime::rt_impl::RuntimeImpl;
        use crate::runtime::types::BoxStatus;
        use chrono::Utc;

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: dir.path().join("home"),
            ..Default::default()
        })
        .unwrap();

        let box_id = BoxIDMint::mint();
        let layout = BoxFilesystemLayout::new(
            dir.path().join(box_id.as_str()),
            FsLayoutConfig::without_bind_mount(),
            false,
        );
        layout.prepare().unwrap();
        let box_config = BoxConfig {
            id: box_id.clone(),
            name: None,
            created_at: Utc::now(),
            container: ContainerRuntimeConfig {
                id: ContainerID::new(),
            },
            options: BoxOptions::default(),
            engine_kind: VmmKind::Native,
            box_home: layout.root().to_path_buf(),
        };
        let mut rolled_back = BoxState::new();
        rolled_back.mark_failed("pre-save rollback");
        rolled_back.container_id = None;
        rolled_back.rootfs_initialized = Some(false);
        rolled_back.resolved_image = None;
        runtime
            .box_manager
            .add_box(&box_config, &rolled_back)
            .unwrap();

        let (mut child, vm) =
            crate::vmm::controller::stand_in_shim(&layout, &box_id, VmmKind::Native);
        let _ = child.kill();
        let _ = child.wait();
        let disk = crate::disk::Disk::new(layout.disk_path(), crate::disk::DiskFormat::Qcow2, true);
        let img = crate::images::ResolvedImage {
            manifest_digest:
                "sha256:ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"
                    .to_string(),
            total_layer_size: 4096,
        };
        let outcome = build_app_restore_outcome(vm, disk, ContainerID::new(), None);
        persist_deferred_rootfs_if_needed(
            &runtime,
            &box_id,
            "vmm_spawn",
            Some(img),
            outcome.persist_after_vm,
        )
        .await
        .unwrap();

        let after = runtime.box_manager.update_box(&box_id).unwrap();
        assert_eq!(after.status, BoxStatus::Failed);
        assert_eq!(
            after.rootfs_initialized,
            Some(false),
            "app restore must not re-persist rootfs_initialized after pre-save rollback"
        );
        assert_eq!(after.resolved_image, None);
    }

    #[test]
    fn build_app_restore_outcome_preserves_bound_checkpoint_disks() {
        use crate::disk::BackingFormat;
        use crate::runtime::layout::FsLayoutConfig;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let home = dir.path();
        let bases_dir = home.join("bases");
        std::fs::create_dir_all(&bases_dir).unwrap();
        let base_path = bases_dir.join("base.ext4");
        std::fs::write(&base_path, vec![0u8; 65536]).unwrap();

        let template_root = home.join("app-snapshots");
        let roots_dir = template_root.join(super::super::snapshot_template::TEMPLATE_ROOTS_DIR);
        let gen_dir = roots_dir.join("app-v1-testkey-abcdef");
        std::fs::create_dir_all(&gen_dir).unwrap();
        std::fs::set_permissions(&template_root, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&roots_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&gen_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        let root_qcow2 = gen_dir.join(super::super::snapshot_template::TEMPLATE_ROOT_QCOW2_FILE);
        let _ = crate::disk::Qcow2Helper::create_cow_child_disk(
            &base_path,
            BackingFormat::Raw,
            &root_qcow2,
            65536,
        )
        .unwrap()
        .leak();
        std::fs::set_permissions(&root_qcow2, std::fs::Permissions::from_mode(0o400)).unwrap();
        let ckpt_files = crate::vmm::CheckpointFiles::in_dir(&gen_dir);
        std::fs::write(&ckpt_files.state_path, b"state").unwrap();
        std::fs::write(&ckpt_files.memory_path, b"memory").unwrap();
        std::fs::set_permissions(
            &ckpt_files.state_path,
            std::fs::Permissions::from_mode(0o400),
        )
        .unwrap();
        std::fs::set_permissions(
            &ckpt_files.memory_path,
            std::fs::Permissions::from_mode(0o400),
        )
        .unwrap();

        let box_id = crate::runtime::id::BoxIDMint::mint();
        let boxes_dir = home.join("boxes");
        std::fs::create_dir_all(&boxes_dir).unwrap();
        let layout = BoxFilesystemLayout::new(
            boxes_dir.join(box_id.as_str()),
            FsLayoutConfig::without_bind_mount(),
            false,
        );
        layout.prepare().unwrap();
        let _ = crate::disk::Qcow2Helper::create_cow_child_disk(
            &root_qcow2,
            BackingFormat::Qcow2,
            &layout.disk_path(),
            65536,
        )
        .unwrap()
        .leak();

        let mut spec = crate::vmm::tests::instance_spec();
        spec.engine = VmmKind::Native;
        spec.box_id = box_id.to_string();
        spec.exit_file = layout.exit_file_path();
        spec.guest_rootfs = None;
        spec.transport = BoxTransport::unix(layout.sockets().box_sock());
        spec.ready_transport = BoxTransport::unix(layout.sockets().ready_sock());
        spec.block_devices = crate::vmm::BlockDevices::new();
        spec.block_devices.add(crate::vmm::BlockDevice {
            block_id: "vda".into(),
            disk_path: layout.disk_path(),
            read_only: false,
            format: crate::vmm::DiskFormat::Qcow2,
        });
        spec.checkpoint_restore = Some(ckpt_files);

        let pinned = crate::litebox::checkpoint::LaunchDisks::pin_for_app_template_restore(
            &spec,
            &layout,
            &bases_dir,
            &template_root,
            &gen_dir,
        )
        .expect("pin app template disks");

        let (mut child, vm) =
            crate::vmm::controller::stand_in_shim(&layout, &box_id, VmmKind::Native);
        let pid = child.id();
        let bound = pinned
            .bind(&layout, pid)
            .expect("pinned disks must bind to running shim");
        let disk = crate::disk::Disk::new(layout.disk_path(), crate::disk::DiskFormat::Qcow2, true);
        let outcome = build_app_restore_outcome(vm, disk, ContainerID::new(), Some(bound));
        assert!(
            outcome.pinned_disks.is_none(),
            "app restore outcome must not defer bind to VmmSpawnTask::run"
        );
        let retained = outcome
            .bound_checkpoint_disks
            .expect("build_app_restore_outcome must retain bound_checkpoint_disks");
        let confirmed = retained.confirm(&layout, pid);
        let _ = child.kill();
        let _ = child.wait();
        assert!(
            confirmed.is_ok(),
            "retained bound checkpoint disks must confirm live shim: {:?}",
            confirmed.err()
        );
        layout.sockets().remove();
    }

    #[tokio::test]
    async fn bind_app_restore_checkpoint_disks_fails_and_falls_back_on_bind_error() {
        use crate::disk::BackingFormat;
        use crate::litebox::init::types::{ContainerBaseDisk, InitPipelineContext};
        use crate::runtime::layout::FsLayoutConfig;
        use crate::runtime::options::BoxliteOptions;
        use crate::runtime::rt_impl::RuntimeImpl;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let home = dir.path();
        let runtime_home = home.join("runtime");
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: runtime_home.clone(),
            ..Default::default()
        })
        .unwrap();
        let bases_dir = runtime.layout.bases_dir();
        std::fs::create_dir_all(&bases_dir).unwrap();
        let base_path = bases_dir.join("base.ext4");
        std::fs::write(&base_path, vec![0u8; 65536]).unwrap();

        let template_root = runtime_home.join("app-snapshots");
        let roots_dir = template_root.join(super::super::snapshot_template::TEMPLATE_ROOTS_DIR);
        let gen_dir = roots_dir.join("app-v1-testkey-bindfail");
        std::fs::create_dir_all(&gen_dir).unwrap();
        std::fs::set_permissions(&template_root, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&roots_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&gen_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        let root_qcow2 = gen_dir.join(super::super::snapshot_template::TEMPLATE_ROOT_QCOW2_FILE);
        let _ = crate::disk::Qcow2Helper::create_cow_child_disk(
            &base_path,
            BackingFormat::Raw,
            &root_qcow2,
            65536,
        )
        .unwrap()
        .leak();
        std::fs::set_permissions(&root_qcow2, std::fs::Permissions::from_mode(0o400)).unwrap();
        let ckpt_files = crate::vmm::CheckpointFiles::in_dir(&gen_dir);
        std::fs::write(&ckpt_files.state_path, b"state").unwrap();
        std::fs::write(&ckpt_files.memory_path, b"memory").unwrap();
        std::fs::set_permissions(
            &ckpt_files.state_path,
            std::fs::Permissions::from_mode(0o400),
        )
        .unwrap();
        std::fs::set_permissions(
            &ckpt_files.memory_path,
            std::fs::Permissions::from_mode(0o400),
        )
        .unwrap();

        let box_id = crate::runtime::id::BoxIDMint::mint();
        let layout = BoxFilesystemLayout::new(
            runtime.layout.boxes_dir().join(box_id.as_str()),
            FsLayoutConfig::without_bind_mount(),
            false,
        );
        layout.prepare().unwrap();
        let _ = crate::disk::Qcow2Helper::create_cow_child_disk(
            &root_qcow2,
            BackingFormat::Qcow2,
            &layout.disk_path(),
            65536,
        )
        .unwrap()
        .leak();
        let container_id = ContainerID::new();
        let config = crate::litebox::config::BoxConfig {
            id: box_id.clone(),
            name: None,
            created_at: chrono::Utc::now(),
            container: crate::litebox::config::ContainerRuntimeConfig {
                id: container_id.clone(),
            },
            options: BoxOptions::default(),
            engine_kind: VmmKind::Native,
            box_home: layout.root().to_path_buf(),
        };
        runtime
            .box_manager
            .add_box(&config, &crate::litebox::state::BoxState::new())
            .unwrap();

        let mut spec = crate::vmm::tests::instance_spec();
        spec.engine = VmmKind::Native;
        spec.box_id = box_id.to_string();
        spec.exit_file = layout.exit_file_path();
        spec.guest_rootfs = None;
        spec.transport = BoxTransport::unix(layout.sockets().box_sock());
        spec.ready_transport = BoxTransport::unix(layout.sockets().ready_sock());
        spec.block_devices = crate::vmm::BlockDevices::new();
        spec.block_devices.add(crate::vmm::BlockDevice {
            block_id: "vda".into(),
            disk_path: layout.disk_path(),
            read_only: false,
            format: crate::vmm::DiskFormat::Qcow2,
        });
        spec.checkpoint_restore = Some(ckpt_files);

        let pinned = crate::litebox::checkpoint::LaunchDisks::pin_for_app_template_restore(
            &spec,
            &layout,
            &bases_dir,
            &template_root,
            &gen_dir,
        )
        .expect("pin app template disks");

        let (mut child, vm) =
            crate::vmm::controller::stand_in_shim(&layout, &box_id, VmmKind::Native);
        // Tamper with gen_dir permissions after pin so bind() must fail.
        std::fs::set_permissions(&gen_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut init_ctx = InitPipelineContext::new(config, runtime.clone(), false, false, None);
        init_ctx.guard.disarm();
        let ctx = std::sync::Arc::new(tokio::sync::Mutex::new(init_ctx));
        let disk_path = layout.disk_path();
        let inputs = VmmSpawnInputs {
            managed: None,
            outbound_policy: None,
            options: BoxOptions::default(),
            layout: layout.clone(),
            container_image_config: Some(ContainerImageConfig::default()),
            prepared_kernel: None,
            boot_assets_deferred: false,
            container_disk_path: disk_path.clone(),
            container_base_disk: None,
            container_id,
            engine_kind: VmmKind::Native,
            runtime,
            reuse_rootfs: false,
            checkpoint_restore: false,
            checkpoint_restore_guest_rootfs: None,
            never_started: false,
            persisted_disk_resized: false,
            auto_start: true,
            skip_app_snapshot: false,
        };
        let base_disk = ContainerBaseDisk {
            base_disk_path: base_path,
            disk_virtual_size: 65536,
            image_manifest_digest: "sha256:abc".into(),
            resolved_image: None,
            template_image_config: ContainerImageConfig::default(),
        };
        let spawn = AppSpawnContext {
            ctx: &ctx,
            box_id: &box_id,
            base_disk: &base_disk,
            inputs: &inputs,
        };

        let result =
            bind_app_restore_checkpoint_disks(&spawn, &vm, false, "app-v1-testkey", pinned).await;
        let _ = child.wait();
        match result {
            Err(RestoreFailure::CanFallback(err)) => {
                assert!(
                    err.to_string()
                        .contains("unverified VM checkpoint generation"),
                    "unexpected bind error: {err}"
                );
            }
            Ok(_) => panic!("bind failure must not succeed"),
            Err(RestoreFailure::PostRestoreFailed(e)) => {
                panic!("unexpected PostRestoreFailed: {e}")
            }
            Err(RestoreFailure::StopFailed(e)) => panic!("unexpected StopFailed: {e}"),
        }
        assert!(
            disk_path.exists(),
            "failed bind must stop VM and preserve disk.qcow2 for atomic fallback replacement"
        );
        assert!(
            !layout.pid_file_path().exists(),
            "failed bind must remove shim.pid after clearing restore fence"
        );
        layout.sockets().remove();
    }

    #[test]
    fn build_post_restore_mounts_maps_dir_and_file_and_rejects_managed_subdir() {
        use crate::volumes::ContainerMountPayload;

        let mounts = vec![
            ContainerMount {
                volume_name: "uservol0".into(),
                destination: "/opt/agents".into(),
                read_only: true,
                owner_uid: 0,
                owner_gid: 0,
                payload: ContainerMountPayload::WholeDirectory,
                record: None,
            },
            ContainerMount {
                volume_name: "uservol1".into(),
                destination: "/workspace".into(),
                read_only: false,
                owner_uid: 1000,
                owner_gid: 1000,
                payload: ContainerMountPayload::WholeDirectory,
                record: None,
            },
            ContainerMount {
                volume_name: "uservol2".into(),
                destination: "/etc/readonly.conf".into(),
                read_only: true,
                owner_uid: 0,
                owner_gid: 0,
                payload: ContainerMountPayload::SingleFile {
                    file_name: "readonly.conf".into(),
                },
                record: None,
            },
            ContainerMount {
                volume_name: "uservol3".into(),
                destination: "/etc/writable.conf".into(),
                read_only: false,
                owner_uid: 0,
                owner_gid: 0,
                payload: ContainerMountPayload::SingleFile {
                    file_name: "writable.conf".into(),
                },
                record: None,
            },
        ];

        let built = build_post_restore_mounts(&mounts).unwrap();
        assert_eq!(built.len(), 4);
        let tag = boxlite_shared::constants::mount_tags::AGGREGATE;
        assert_eq!(
            built[0],
            boxlite_shared::ContainerPostRestoreMount {
                device_tag: tag.into(),
                export_key: "uservol0".into(),
                source_subpath: String::new(),
                destination: "/opt/agents".into(),
                read_only: true,
                is_file: false,
            }
        );
        assert_eq!(
            built[1],
            boxlite_shared::ContainerPostRestoreMount {
                device_tag: tag.into(),
                export_key: "uservol1".into(),
                source_subpath: String::new(),
                destination: "/workspace".into(),
                read_only: false,
                is_file: false,
            }
        );
        assert_eq!(
            built[2],
            boxlite_shared::ContainerPostRestoreMount {
                device_tag: tag.into(),
                export_key: "uservol2".into(),
                source_subpath: "readonly.conf".into(),
                destination: "/etc/readonly.conf".into(),
                read_only: true,
                is_file: true,
            }
        );
        assert_eq!(
            built[3],
            boxlite_shared::ContainerPostRestoreMount {
                device_tag: tag.into(),
                export_key: "uservol3".into(),
                source_subpath: "writable.conf".into(),
                destination: "/etc/writable.conf".into(),
                read_only: false,
                is_file: true,
            }
        );

        let managed = vec![ContainerMount {
            volume_name: "uservol0".into(),
            destination: "/data".into(),
            read_only: false,
            owner_uid: 0,
            owner_gid: 0,
            payload: ContainerMountPayload::ManagedSubDirectory {
                sub_path: "sub".into(),
                create_missing: false,
            },
            record: None,
        }];
        assert!(matches!(
            build_post_restore_mounts(&managed),
            Err(BoxliteError::Unsupported(_))
        ));
    }

    #[test]
    fn build_post_restore_env_uses_last_value_for_duplicate_keys() {
        let env = vec![
            ("PATH".into(), "/usr/bin".into()),
            ("BOXLITE_BOX_ID".into(), "box-1".into()),
            ("PATH".into(), "/opt/bin:/usr/bin".into()),
        ];
        let built = build_post_restore_env(&env);
        assert_eq!(built.len(), 2);
        assert_eq!(
            built.get("PATH").map(String::as_str),
            Some("/opt/bin:/usr/bin")
        );
        assert_eq!(
            built.get("BOXLITE_BOX_ID").map(String::as_str),
            Some("box-1")
        );
    }

    #[tokio::test]
    async fn app_template_key_ignores_box_env_and_volumes_and_matches_builder() {
        use crate::litebox::init::types::ContainerBaseDisk;
        use crate::runtime::layout::FsLayoutConfig;
        use crate::runtime::options::{BoxliteOptions, VolumeSpec};
        use crate::runtime::rt_impl::RuntimeImpl;

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let shim_override =
            super::super::snapshot_template::fake_shim_override_for_test(dir.path());
        let base_disk_path = dir.path().join("base.ext4");
        std::fs::write(&base_disk_path, b"base-disk-bytes").unwrap();
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: dir.path().join("home"),
            ..Default::default()
        })
        .unwrap();

        let make_inputs = |name: &str,
                           options: BoxOptions,
                           oci_image_config: ContainerImageConfig|
         -> (VmmSpawnInputs, InstanceSpec) {
            let layout = BoxFilesystemLayout::new(
                dir.path().join(name),
                FsLayoutConfig::without_bind_mount(),
                false,
            );
            // Simulate `ContainerRootfsTask`: merge per-box `options.env` into
            // `container_image_config` before `VmmSpawnTask` runs.
            let mut merged_image_config = oci_image_config;
            if !options.env.is_empty() {
                merged_image_config.merge_env(options.env.clone());
            }
            let mut spec = crate::vmm::tests::instance_spec();
            spec.engine = VmmKind::Native;
            spec.cpus = Some(1);
            spec.memory_mib = Some(512);
            spec.hotplug_mib = 0;
            spec.disable_network = true;
            spec.guest_rootfs = None;
            spec.guest_entrypoint.env = build_guest_env(None, &options);
            let inputs = VmmSpawnInputs {
                managed: None,
                outbound_policy: None,
                options,
                layout,
                container_image_config: Some(merged_image_config),
                prepared_kernel: None,
                boot_assets_deferred: false,
                container_disk_path: dir.path().join(format!("{name}.qcow2")),
                container_base_disk: None,
                container_id: ContainerID::new(),
                engine_kind: VmmKind::Native,
                runtime: runtime.clone(),
                reuse_rootfs: false,
                checkpoint_restore: false,
                checkpoint_restore_guest_rootfs: None,
                never_started: false,
                persisted_disk_resized: false,
                auto_start: true,
                skip_app_snapshot: false,
            };
            (inputs, spec)
        };

        let oci_image_config = ContainerImageConfig {
            env: vec![
                "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into(),
                "LANG=C.UTF-8".into(),
            ],
            ..Default::default()
        };
        let base_disk = ContainerBaseDisk {
            base_disk_path,
            disk_virtual_size: 4096,
            image_manifest_digest: "sha256:abc".into(),
            resolved_image: None,
            template_image_config: oci_image_config.clone(),
        };

        let builder_opts = BoxOptions {
            cpus: Some(1.0),
            memory_mib: Some(512),
            network: NetworkSpec::Disabled,
            ..Default::default()
        };
        let (builder_inputs, builder_spec) =
            make_inputs("builder", builder_opts, oci_image_config.clone());
        let builder_key = compute_app_template_key(
            &base_disk,
            &builder_spec,
            &builder_inputs,
            None,
            shim_override.clone(),
        )
        .await
        .unwrap();

        let mut box_a_opts = builder_inputs.options.clone();
        box_a_opts.env = vec![
            ("PATH".into(), "/custom/a/bin:/usr/bin".into()),
            ("BOXLITE_BOX_ID".into(), "box-a".into()),
        ];
        box_a_opts.volumes = vec![VolumeSpec {
            host_path: "/tmp/a".into(),
            guest_path: "/mnt/a".into(),
            read_only: true,
            ..Default::default()
        }];
        let (box_a_inputs, box_a_spec) = make_inputs("box-a", box_a_opts, oci_image_config.clone());
        let key_a = compute_app_template_key(
            &base_disk,
            &box_a_spec,
            &box_a_inputs,
            None,
            shim_override.clone(),
        )
        .await
        .unwrap();

        let mut box_b_opts = builder_inputs.options.clone();
        box_b_opts.env = vec![
            ("PATH".into(), "/custom/b/bin:/usr/bin".into()),
            ("BOXLITE_BOX_ID".into(), "box-b".into()),
            ("EXTRA".into(), "value-b".into()),
        ];
        box_b_opts.volumes = vec![
            VolumeSpec {
                host_path: "/tmp/b1".into(),
                guest_path: "/mnt/b1".into(),
                read_only: false,
                ..Default::default()
            },
            VolumeSpec {
                host_path: "/tmp/b2".into(),
                guest_path: "/etc/b2.conf".into(),
                read_only: true,
                ..Default::default()
            },
        ];
        let (box_b_inputs, box_b_spec) = make_inputs("box-b", box_b_opts, oci_image_config);
        let key_b =
            compute_app_template_key(&base_disk, &box_b_spec, &box_b_inputs, None, shim_override)
                .await
                .unwrap();

        // Cold-boot fallback configs must still carry each box's merged `options.env`.
        assert!(
            box_a_inputs
                .container_image_config
                .as_ref()
                .unwrap()
                .env
                .iter()
                .any(|entry| entry == "BOXLITE_BOX_ID=box-a")
        );
        assert!(
            box_a_inputs
                .container_image_config
                .as_ref()
                .unwrap()
                .env
                .iter()
                .any(|entry| entry == "PATH=/custom/a/bin:/usr/bin")
        );
        assert!(
            box_a_spec
                .guest_entrypoint
                .env
                .iter()
                .any(|(k, v)| k == "BOXLITE_BOX_ID" && v == "box-a")
        );
        assert!(
            box_b_spec
                .guest_entrypoint
                .env
                .iter()
                .any(|(k, v)| k == "BOXLITE_BOX_ID" && v == "box-b")
        );
        assert_eq!(key_a, builder_key);
        assert_eq!(key_b, builder_key);
    }

    #[tokio::test]
    async fn try_restore_from_app_template_rejects_overlapping_aggregate_exports_before_vm_start() {
        use crate::litebox::init::tasks::snapshot_template::AppTemplateMeta;
        use crate::litebox::init::types::{ContainerBaseDisk, InitPipelineContext};
        use crate::runtime::layout::FsLayoutConfig;
        use crate::runtime::options::BoxliteOptions;
        use crate::runtime::rt_impl::RuntimeImpl;

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let parent_dir = dir.path().join("shared-parent");
        let child_dir = parent_dir.join("ro-child");
        let disjoint_dir = dir.path().join("disjoint");
        std::fs::create_dir_all(&child_dir).unwrap();
        std::fs::create_dir_all(&disjoint_dir).unwrap();

        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: dir.path().join("home"),
            ..Default::default()
        })
        .unwrap();
        let box_id = crate::runtime::id::BoxIDMint::mint();
        let layout = BoxFilesystemLayout::new(
            dir.path().join("box"),
            FsLayoutConfig::without_bind_mount(),
            false,
        );
        layout.prepare().unwrap();
        let config = crate::litebox::config::BoxConfig {
            id: box_id.clone(),
            name: None,
            created_at: chrono::Utc::now(),
            container: crate::litebox::config::ContainerRuntimeConfig {
                id: ContainerID::new(),
            },
            options: BoxOptions::default(),
            engine_kind: VmmKind::Native,
            box_home: layout.root().to_path_buf(),
        };
        let mut init_ctx = InitPipelineContext::new(config, runtime.clone(), false, false, None);
        init_ctx.guard.disarm();
        let ctx = std::sync::Arc::new(tokio::sync::Mutex::new(init_ctx));
        let disk_path = dir.path().join("disk.qcow2");
        let inputs = VmmSpawnInputs {
            managed: None,
            outbound_policy: None,
            options: BoxOptions::default(),
            layout: layout.clone(),
            container_image_config: Some(ContainerImageConfig::default()),
            prepared_kernel: None,
            boot_assets_deferred: false,
            container_disk_path: disk_path.clone(),
            container_base_disk: None,
            container_id: ContainerID::new(),
            engine_kind: VmmKind::Native,
            runtime,
            reuse_rootfs: false,
            checkpoint_restore: false,
            checkpoint_restore_guest_rootfs: None,
            never_started: false,
            persisted_disk_resized: false,
            auto_start: true,
            skip_app_snapshot: false,
        };
        let base_disk = ContainerBaseDisk {
            base_disk_path: dir.path().join("base.ext4"),
            disk_virtual_size: 4096,
            image_manifest_digest: "sha256:abc".into(),
            resolved_image: None,
            template_image_config: ContainerImageConfig::default(),
        };
        let spawn = AppSpawnContext {
            ctx: &ctx,
            box_id: &box_id,
            base_disk: &base_disk,
            inputs: &inputs,
        };
        let meta = AppTemplateMeta {
            schema_version: 1,
            template_kind: "app_post_bootstrap".into(),
            key: "app-v1-00000000000000000000000000000000".into(),
            container_id: ContainerID::new().as_str().to_owned(),
            generation_dir: "app-v1-00000000000000000000000000000000-1".into(),
            state_bytes: 1,
            memory_bytes: 1,
            root_qcow2_bytes: 1,
            guest_rootfs_path: None,
            guest_rootfs_bytes: None,
        };
        let checkpoint_files = meta.checkpoint_files(dir.path());

        let run_case = |shares: Vec<(&str, &std::path::Path, bool)>| {
            let mut spec = crate::vmm::tests::instance_spec();
            let mut fs_shares = crate::vmm::FsShares::new();
            for (tag, path, read_only) in shares {
                fs_shares.add(tag, path.to_path_buf(), read_only);
            }
            spec.fs_shares = fs_shares;
            spec
        };

        // 1. Parent-child overlap (RW parent + RO child) must fail before COW disk / VM start.
        let mut parent_child_spec = run_case(vec![
            ("uservol0", &parent_dir, false),
            ("uservol1", &child_dir, true),
        ]);
        let err = try_restore_from_app_template(
            &spawn,
            dir.path(),
            dir.path(),
            &meta,
            &checkpoint_files,
            &mut parent_child_spec,
            &[],
        )
        .await;
        match err {
            Err(RestoreFailure::CanFallback(e)) => {
                assert!(
                    e.to_string().contains("Overlapping aggregate exports"),
                    "expected overlapping export error, got {e}"
                );
            }
            Ok(_) => panic!("parent-child overlap must be rejected"),
            Err(RestoreFailure::PostRestoreFailed(e)) => {
                panic!("unexpected PostRestoreFailed: {e}")
            }
            Err(RestoreFailure::StopFailed(e)) => panic!("unexpected StopFailed: {e}"),
        }
        assert!(!disk_path.exists(), "must not create COW disk on overlap");

        // 2. Identical host directory overlap (RW + RO) must also fail before COW disk / VM start.
        let mut same_dir_spec = run_case(vec![
            ("uservol0", &parent_dir, false),
            ("uservol1", &parent_dir, true),
        ]);
        let err = try_restore_from_app_template(
            &spawn,
            dir.path(),
            dir.path(),
            &meta,
            &checkpoint_files,
            &mut same_dir_spec,
            &[],
        )
        .await;
        match err {
            Err(RestoreFailure::CanFallback(e)) => {
                assert!(
                    e.to_string().contains("Overlapping aggregate exports"),
                    "expected overlapping export error, got {e}"
                );
            }
            Ok(_) => panic!("identical dir overlap must be rejected"),
            Err(RestoreFailure::PostRestoreFailed(e)) => {
                panic!("unexpected PostRestoreFailed: {e}")
            }
            Err(RestoreFailure::StopFailed(e)) => panic!("unexpected StopFailed: {e}"),
        }
        assert!(!disk_path.exists(), "must not create COW disk on overlap");

        // 3. Disjoint directories pass `validate_aggregate_exports`.
        assert!(
            crate::volumes::validate_aggregate_exports(
                boxlite_shared::constants::mount_tags::AGGREGATE,
                [
                    ("uservol0", parent_dir.as_path()),
                    ("uservol1", disjoint_dir.as_path()),
                ],
            )
            .is_ok()
        );
    }

    #[test]
    fn post_restore_failure_forbids_fallback_when_any_mount_is_writable() {
        let mk_mount = |read_only| boxlite_shared::ContainerPostRestoreMount {
            device_tag: "aggregate".into(),
            export_key: "vol0".into(),
            source_subpath: "vol0".into(),
            destination: "/data".into(),
            read_only,
            is_file: false,
        };

        // Pure env (no mounts): safe to fall back.
        let pure_env = classify_post_restore_failure(
            RestoreFailure::CanFallback(BoxliteError::Engine("env failed".into())),
            &[],
        );
        assert!(matches!(pure_env, RestoreFailure::CanFallback(_)));

        // Read-only mounts only: safe to fall back.
        let ro_only = classify_post_restore_failure(
            RestoreFailure::CanFallback(BoxliteError::Engine("ro failed".into())),
            &[mk_mount(true)],
        );
        assert!(matches!(ro_only, RestoreFailure::CanFallback(_)));

        // Any writable mount: must fail closed without cold-boot fallback.
        let with_rw = classify_post_restore_failure(
            RestoreFailure::CanFallback(BoxliteError::Engine("rw failed".into())),
            &[mk_mount(true), mk_mount(false)],
        );
        assert!(matches!(with_rw, RestoreFailure::PostRestoreFailed(_)));

        // StopFailed always stays StopFailed regardless of mount writability.
        let stop_failed = classify_post_restore_failure(
            RestoreFailure::StopFailed(BoxliteError::Engine("stop failed".into())),
            &[mk_mount(false)],
        );
        assert!(matches!(stop_failed, RestoreFailure::StopFailed(_)));
    }

    #[tokio::test]
    async fn app_restore_clear_fence_releases_paused_before_removing_exit_and_pid() {
        use crate::litebox::config::{BoxConfig, ContainerRuntimeConfig};
        use crate::litebox::init::types::CleanupGuard;
        use crate::litebox::state::BoxState;
        use crate::runtime::id::BoxIDMint;
        use crate::runtime::layout::FsLayoutConfig;
        use crate::runtime::options::BoxliteOptions;
        use crate::runtime::rt_impl::RuntimeImpl;
        use crate::runtime::types::BoxStatus;
        use crate::vmm::VmmError;
        use crate::vmm::controller::StartError;
        use chrono::Utc;

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: dir.path().join("home"),
            ..Default::default()
        })
        .unwrap();

        let restored_cid = ContainerID::new();
        let resolved_image = crate::images::ResolvedImage {
            manifest_digest:
                "sha256:dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd"
                    .to_string(),
            total_layer_size: 4096,
        };

        let seed = |pid: u32| {
            let box_id = BoxIDMint::mint();
            let layout = BoxFilesystemLayout::new(
                dir.path().join(box_id.as_str()),
                FsLayoutConfig::without_bind_mount(),
                false,
            );
            layout.prepare().unwrap();
            let config = BoxConfig {
                id: box_id.clone(),
                name: None,
                created_at: Utc::now(),
                container: ContainerRuntimeConfig {
                    id: ContainerID::new(),
                },
                options: BoxOptions::default(),
                engine_kind: VmmKind::Native,
                box_home: layout.root().to_path_buf(),
            };
            runtime
                .box_manager
                .add_box(&config, &BoxState::new())
                .unwrap();
            runtime
                .box_manager
                .record_app_restore_launch(&box_id, pid, &restored_cid, Some(&resolved_image))
                .unwrap();
            (box_id, layout, config)
        };

        // Case 1: DB clear_app_restore_fence failure must leave exit file,
        // shim.pid, and disk.qcow2 untouched on disk (never strand Paused+pid
        // without its start_time fingerprint).
        let (box_1, layout_1, config_1) = seed(12345);
        let disk_1 = layout_1.disk_path();
        let exit_1 = layout_1.exit_file_path();
        let pid_1 = layout_1.pid_file_path();
        std::fs::write(&disk_1, b"cow").unwrap();
        std::fs::write(&exit_1, b"exit").unwrap();
        std::fs::write(&pid_1, b"12345").unwrap();
        let missing_id = BoxIDMint::mint();

        let mut init_ctx_1 =
            InitPipelineContext::new(config_1, runtime.clone(), false, false, None);
        init_ctx_1.guard.set_layout(layout_1.clone());
        init_ctx_1
            .guard
            .mark_preserve_unstopped_vm_on_stop_failure();
        init_ctx_1.guard.record_unstopped_restore_pid(12345);
        let ctx_1 = std::sync::Arc::new(tokio::sync::Mutex::new(init_ctx_1));

        let res_1 = finish_app_restore_ready_failure_with_reap(
            &runtime.box_manager,
            &missing_id,
            &layout_1,
            &ctx_1,
            BoxliteError::Engine("post restore failed".into()),
            Ok(()),
            12345,
            false,
            |_id, _timeout| async { Ok(()) },
        )
        .await;
        assert!(
            matches!(res_1, RestoreFailure::StopFailed(_)),
            "DB fence clear failure must abort fallback"
        );
        assert!(disk_1.exists());
        assert!(exit_1.exists());
        assert!(pid_1.exists());
        let state_1 = runtime.box_manager.update_box(&box_1).unwrap();
        assert_eq!(state_1.status, BoxStatus::Paused);
        assert_eq!(state_1.pid, Some(12345));
        ctx_1.lock().await.guard.disarm();

        // Case 2: StartError::Stopped after fence_recorded when shim.pid cannot
        // be removed releases DB Paused to Failed first, keeps disk.qcow2 and
        // shim.pid, and aborts cold-boot fallback.
        let (box_2, layout_2, _config_2) = seed(23456);
        let disk_2 = layout_2.disk_path();
        let exit_2 = layout_2.exit_file_path();
        let pid_2 = layout_2.pid_file_path();
        std::fs::write(&disk_2, b"cow").unwrap();
        std::fs::write(&exit_2, b"exit").unwrap();
        std::fs::create_dir_all(&pid_2).unwrap();
        std::fs::write(pid_2.join("undeletable"), b"keep").unwrap();

        let mut guard_2 = CleanupGuard::new(runtime.clone(), box_2.clone());
        guard_2.set_layout(layout_2.clone());
        guard_2.mark_preserve_unstopped_vm_on_stop_failure();
        guard_2.record_unstopped_restore_pid(23456);

        let res_2 = finish_app_restore_start_with_reap(
            &runtime.box_manager,
            &box_2,
            &disk_2,
            &layout_2,
            &mut guard_2,
            Err(StartError::Stopped(VmmError::Runtime(
                BoxliteError::Engine("verify failed".into()),
            ))),
            true,
            true,
            Some(23456),
            false,
            |_id, _timeout| async { Ok(()) },
        )
        .await;
        assert!(matches!(res_2, Err(RestoreFailure::StopFailed(_))));
        assert!(disk_2.exists());
        assert!(!exit_2.exists());
        assert!(pid_2.exists());
        let state_2 = runtime.box_manager.update_box(&box_2).unwrap();
        assert_eq!(state_2.status, BoxStatus::Failed);
        assert_eq!(state_2.pid, None);
        assert_eq!(state_2.container_id.as_ref(), Some(&restored_cid));
        assert_eq!(state_2.rootfs_initialized, Some(true));
        assert_eq!(state_2.resolved_image.as_ref(), Some(&resolved_image));
        // Running real CleanupGuard rollback after DB release must keep Failed(pid=None)
        // instead of re-fencing the dead PID back to Paused.
        let _ = guard_2.cleanup().await;
        let state_2_after = runtime.box_manager.update_box(&box_2).unwrap();
        assert_eq!(state_2_after.status, BoxStatus::Failed);
        assert_eq!(state_2_after.pid, None);

        // Case 3: Ready failure happy path releases Paused to Failed(pid=None)
        // first, preserves container_id/disk.qcow2/provenance, and removes exit + shim.pid.
        let (box_3, layout_3, config_3) = seed(34567);
        let disk_3 = layout_3.disk_path();
        let exit_3 = layout_3.exit_file_path();
        let pid_3 = layout_3.pid_file_path();
        std::fs::write(&disk_3, b"cow").unwrap();
        std::fs::write(&exit_3, b"exit").unwrap();
        std::fs::write(&pid_3, b"34567").unwrap();

        let mut init_ctx_3 =
            InitPipelineContext::new(config_3, runtime.clone(), false, false, None);
        init_ctx_3.guard.set_layout(layout_3.clone());
        init_ctx_3
            .guard
            .mark_preserve_unstopped_vm_on_stop_failure();
        init_ctx_3.guard.record_unstopped_restore_pid(34567);
        let ctx_3 = std::sync::Arc::new(tokio::sync::Mutex::new(init_ctx_3));

        let res_3 = finish_app_restore_ready_failure_with_reap(
            &runtime.box_manager,
            &box_3,
            &layout_3,
            &ctx_3,
            BoxliteError::Engine("post restore failed".into()),
            Ok(()),
            34567,
            false,
            |_id, _timeout| async { Ok(()) },
        )
        .await;
        assert!(matches!(res_3, RestoreFailure::CanFallback(_)));
        assert!(disk_3.exists());
        assert!(!exit_3.exists());
        assert!(!pid_3.exists());
        let state_3 = runtime.box_manager.update_box(&box_3).unwrap();
        assert_eq!(state_3.status, BoxStatus::Failed);
        assert_eq!(state_3.pid, None);
        assert_eq!(state_3.container_id.as_ref(), Some(&restored_cid));
        assert_eq!(state_3.rootfs_initialized, Some(true));
        assert_eq!(state_3.resolved_image.as_ref(), Some(&resolved_image));
        ctx_3.lock().await.guard.disarm();

        // Case 4: record_app_restore_launch failed (child_spawned=true, fence_recorded=false)
        // keeps Configured intact, removes unreferenced disk.qcow2, and allows fallback.
        let box_4 = BoxIDMint::mint();
        let layout_4 = BoxFilesystemLayout::new(
            dir.path().join(box_4.as_str()),
            FsLayoutConfig::without_bind_mount(),
            false,
        );
        layout_4.prepare().unwrap();
        let config_4 = BoxConfig {
            id: box_4.clone(),
            name: None,
            created_at: Utc::now(),
            container: ContainerRuntimeConfig {
                id: ContainerID::new(),
            },
            options: BoxOptions::default(),
            engine_kind: VmmKind::Native,
            box_home: layout_4.root().to_path_buf(),
        };
        runtime
            .box_manager
            .add_box(&config_4, &BoxState::new())
            .unwrap();
        let disk_4 = layout_4.disk_path();
        let exit_4 = layout_4.exit_file_path();
        let pid_4 = layout_4.pid_file_path();
        std::fs::write(&disk_4, b"unreferenced-cow").unwrap();
        std::fs::write(&exit_4, b"exit").unwrap();
        std::fs::write(&pid_4, b"45678").unwrap();
        let mut guard_4 = CleanupGuard::new(runtime.clone(), box_4.clone());
        guard_4.set_layout(layout_4.clone());

        let res_4 = finish_app_restore_start_with_reap(
            &runtime.box_manager,
            &box_4,
            &disk_4,
            &layout_4,
            &mut guard_4,
            Err(StartError::Stopped(VmmError::Runtime(
                BoxliteError::Database("record fence failed".into()),
            ))),
            true,
            false,
            Some(45678),
            false,
            |_id, _timeout| async { Ok(()) },
        )
        .await;
        assert!(matches!(res_4, Err(RestoreFailure::CanFallback(_))));
        assert!(!disk_4.exists());
        assert!(!exit_4.exists());
        assert!(!pid_4.exists());
        let state_4 = runtime.box_manager.update_box(&box_4).unwrap();
        assert_eq!(state_4.status, BoxStatus::Configured);
        assert_eq!(state_4.pid, None);
        assert_eq!(state_4.rootfs_initialized, Some(false));
        assert_eq!(state_4.resolved_image, None);
        guard_4.disarm();

        // Case 5: child_spawned=true, fence_recorded=false on jailed restore with
        // failed cgroup verification arms CleanupGuard with spawned_pid and aborts fallback.
        let box_5 = BoxIDMint::mint();
        let layout_5 = BoxFilesystemLayout::new(
            dir.path().join(box_5.as_str()),
            FsLayoutConfig::without_bind_mount(),
            false,
        );
        layout_5.prepare().unwrap();
        let config_5 = BoxConfig {
            id: box_5.clone(),
            name: None,
            created_at: Utc::now(),
            container: ContainerRuntimeConfig {
                id: ContainerID::new(),
            },
            options: BoxOptions::default(),
            engine_kind: VmmKind::Native,
            box_home: layout_5.root().to_path_buf(),
        };
        runtime
            .box_manager
            .add_box(&config_5, &BoxState::new())
            .unwrap();
        let disk_5 = layout_5.disk_path();
        std::fs::write(&disk_5, b"keep-cow").unwrap();
        let mut guard_5 = CleanupGuard::new(runtime.clone(), box_5.clone());
        guard_5.set_layout(layout_5.clone());

        let res_5 = finish_app_restore_start_with_reap(
            &runtime.box_manager,
            &box_5,
            &disk_5,
            &layout_5,
            &mut guard_5,
            Err(StartError::Stopped(VmmError::Runtime(
                BoxliteError::Database("record fence failed".into()),
            ))),
            true,
            false,
            Some(56789),
            true,
            |_id, _timeout| async { Err(BoxliteError::InvalidState("cgroup busy".into())) },
        )
        .await;
        assert!(matches!(res_5, Err(RestoreFailure::StopFailed(_))));
        assert!(disk_5.exists());
        let _ = guard_5.cleanup().await;
        let state_5 = runtime.box_manager.update_box(&box_5).unwrap();
        assert_eq!(state_5.status, BoxStatus::Paused);
        assert_eq!(state_5.pid, Some(56789));

        // Case 6: Cancelling while awaiting jailed cgroup drain on the
        // !fence_recorded path must still keep Paused + spawned_pid isolation.
        let box_6 = BoxIDMint::mint();
        let layout_6 = BoxFilesystemLayout::new(
            dir.path().join(box_6.as_str()),
            FsLayoutConfig::without_bind_mount(),
            false,
        );
        layout_6.prepare().unwrap();
        let config_6 = BoxConfig {
            id: box_6.clone(),
            name: None,
            created_at: Utc::now(),
            container: ContainerRuntimeConfig {
                id: ContainerID::new(),
            },
            options: BoxOptions::default(),
            engine_kind: VmmKind::Native,
            box_home: layout_6.root().to_path_buf(),
        };
        runtime
            .box_manager
            .add_box(&config_6, &BoxState::new())
            .unwrap();
        let disk_6 = layout_6.disk_path();
        std::fs::write(&disk_6, b"keep-cow-cancel").unwrap();
        let mut guard_6 = CleanupGuard::new(runtime.clone(), box_6.clone());
        guard_6.set_layout(layout_6.clone());
        guard_6.set_cgroup_empty_verifier_for_test(|_id, _timeout| {
            Err(BoxliteError::InvalidState("cgroup not empty".into()))
        });
        let waiting = std::sync::Arc::new(tokio::sync::Notify::new());
        let waiting_for_verify = std::sync::Arc::clone(&waiting);
        {
            let start_fut = finish_app_restore_start_with_reap(
                &runtime.box_manager,
                &box_6,
                &disk_6,
                &layout_6,
                &mut guard_6,
                Err(StartError::Stopped(VmmError::Runtime(
                    BoxliteError::Database("record fence failed".into()),
                ))),
                true,
                false,
                Some(67890),
                true,
                move |_id, _timeout| {
                    let waiting_for_verify = std::sync::Arc::clone(&waiting_for_verify);
                    async move {
                        waiting_for_verify.notify_one();
                        std::future::pending::<BoxliteResult<()>>().await
                    }
                },
            );
            tokio::select! {
                _ = start_fut => panic!("pending cgroup drain verification must not finish"),
                _ = waiting.notified() => {}
            }
        }
        let _ = guard_6.cleanup().await;
        let state_6 = runtime.box_manager.update_box(&box_6).unwrap();
        assert_eq!(state_6.status, BoxStatus::Paused);
        assert_eq!(state_6.pid, Some(67890));
        assert!(disk_6.exists());

        // Case 7: Ready failure path releases DB fence and disarms guard under
        // the same lock acquisition, so an artifact removal error followed by
        // real CleanupGuard rollback stays Failed(pid=None) instead of Paused.
        let (box_7, layout_7, config_7) = seed(78901);
        let disk_7 = layout_7.disk_path();
        let exit_7 = layout_7.exit_file_path();
        let pid_7 = layout_7.pid_file_path();
        std::fs::write(&disk_7, b"cow").unwrap();
        std::fs::write(&exit_7, b"exit").unwrap();
        std::fs::create_dir_all(&pid_7).unwrap();
        std::fs::write(pid_7.join("undeletable"), b"keep").unwrap();

        let mut init_ctx_7 =
            InitPipelineContext::new(config_7, runtime.clone(), false, false, None);
        init_ctx_7.guard.set_layout(layout_7.clone());
        init_ctx_7
            .guard
            .mark_preserve_unstopped_vm_on_stop_failure();
        init_ctx_7.guard.record_unstopped_restore_pid(78901);
        let ctx_7 = std::sync::Arc::new(tokio::sync::Mutex::new(init_ctx_7));

        let res_7 = finish_app_restore_ready_failure_with_reap(
            &runtime.box_manager,
            &box_7,
            &layout_7,
            &ctx_7,
            BoxliteError::Engine("post restore failed".into()),
            Ok(()),
            78901,
            false,
            |_id, _timeout| async { Ok(()) },
        )
        .await;
        assert!(matches!(res_7, RestoreFailure::StopFailed(_)));
        let _ = ctx_7.lock().await.guard.cleanup().await;
        let state_7 = runtime.box_manager.update_box(&box_7).unwrap();
        assert_eq!(state_7.status, BoxStatus::Failed);
        assert_eq!(state_7.pid, None);
        assert!(disk_7.exists());
    }
}
