//! Task: VMM Spawn - Build config and start the boxlite-shim subprocess.
//!
//! Builds VMM InstanceSpec from prepared components, then spawns a new VM
//! subprocess and returns a handler for runtime operations.

use super::guest_entrypoint::GuestEntrypointBuilder;
use super::{InitCtx, log_task_error, task_start};
use crate::disk::DiskFormat;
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

#[derive(Default)]
pub struct VmmSpawnTask {
    pub silent_outbound: bool,
}

#[cfg(test)]
impl VmmSpawnTask {
    pub(crate) async fn build_rootfs_init_for_test(
        ctx: &InitPipelineContext,
    ) -> BoxliteResult<crate::portal::interfaces::ContainerRootfsInitConfig> {
        let inputs = VmmSpawnInputs::from_context(ctx, ctx.silent_outbound)?;
        let (_, _, rootfs_init, _, _, _) = build_config(&ctx.config.id, &inputs, None).await?;
        rootfs_init
            .ok_or_else(|| BoxliteError::Internal("container rootfs disk was not attached".into()))
    }
}

struct VmmSpawnInputs {
    outbound_policy: Option<crate::runtime::options::OutboundNetworkConfig>,
    outbound_revision: Option<crate::net::OutboundRevision>,
    silent_outbound: bool,
    options: BoxOptions,
    layout: BoxFilesystemLayout,
    prepared_kernel: Option<PreparedKernel>,
    container_disk_path: Option<PathBuf>,
    container_id: ContainerID,
    engine_kind: VmmKind,
    runtime: SharedRuntimeImpl,
    reuse_rootfs: bool,
    never_started: bool,
}

impl VmmSpawnInputs {
    fn from_context(ctx: &InitPipelineContext, task_silent_outbound: bool) -> BoxliteResult<Self> {
        let layout = ctx
            .layout
            .clone()
            .ok_or_else(|| BoxliteError::Internal("filesystem task must run first".into()))?;
        let prepared_kernel = ctx
            .boot_assets
            .as_ref()
            .ok_or_else(|| BoxliteError::Internal("boot assets task must run first".into()))?
            .kernel
            .clone();
        let container_disk_path = ctx
            .container_disk
            .as_ref()
            .or_else(|| ctx.prepared_rootfs.as_ref().and_then(|p| p.disk.as_ref()))
            .map(|d| d.path().to_path_buf());
        let silent_outbound = task_silent_outbound || ctx.silent_outbound;
        let outbound_revision = if silent_outbound
            && matches!(ctx.config.options.network, NetworkSpec::Enabled { .. })
        {
            Some(
                ctx.outbound_revision
                    .clone()
                    .unwrap_or_else(crate::net::OutboundRevision::initial),
            )
        } else {
            ctx.outbound_revision.clone()
        };

        Ok(Self {
            outbound_policy: ctx.outbound_policy.clone(),
            outbound_revision,
            silent_outbound,
            options: ctx.config.options.clone(),
            layout,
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
            (
                VmmSpawnInputs::from_context(&ctx, self.silent_outbound)?,
                ctx.declared.take(),
            )
        };

        // Build config and get outputs
        let (instance_spec, volume_mgr, rootfs_init, container_mounts, network_backend, confirmed) =
            build_config(&box_id, &inputs, declared)
                .await
                .inspect_err(|e| log_task_error(&box_id, task_name, e))?;

        // Spawn VM
        let handler = spawn_vm(&box_id, &instance_spec, &inputs)
            .await
            .inspect_err(|e| log_task_error(&box_id, task_name, e))?;

        let mut ctx = ctx.lock().await;
        ctx.guard.set_handler(handler);
        ctx.volume_mgr = Some(volume_mgr);
        ctx.rootfs_init = rootfs_init;
        ctx.container_mounts = Some(container_mounts);
        // What the guest records for the declared directories, published once the box is up.
        ctx.confirmed = confirmed;
        ctx.stage1_outbound_revision = if network_backend.is_some() && inputs.silent_outbound {
            inputs.outbound_revision.clone()
        } else {
            None
        };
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
    Option<crate::portal::interfaces::ContainerRootfsInitConfig>,
    Vec<ContainerMount>,
    Option<Box<dyn NetworkBackend>>,
    std::collections::BTreeMap<String, crate::litebox::mounts::MountProgress>,
)> {
    let VmmSpawnInputs {
        outbound_policy,
        outbound_revision: _,
        silent_outbound,
        options,
        layout,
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

    // Add container rootfs disk (COW overlay workflow) when prepared in Stage 1.
    // Future hotplug backends may defer disk attachment to Stage 2.
    let rootfs_init = if let Some(container_disk_path) = container_disk_path {
        let need_resize = options.disk_size_gb.is_some() && (!reuse_rootfs || *never_started);
        let rootfs_device = volume_mgr.add_block_device(
            container_disk_path,
            DiskFormat::Qcow2,
            false,
            None,
            false,       // need_format: COW child inherits formatted base
            need_resize, // need_resize: only on fresh start with custom disk size
        );

        Some(
            crate::portal::interfaces::ContainerRootfsInitConfig::DiskImage {
                device: rootfs_device,
                need_format: false, // COW child uses pre-formatted base
                need_resize,        // Only on fresh start with custom disk size
            },
        )
    } else {
        None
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

    // Guest entrypoint (container env is delivered via Stage 2 Container.Init RPC only)
    let guest_entrypoint = build_guest_entrypoint(&transport, &ready_transport, &guest_rootfs)?;

    // The box's one network backend: it produces the wire spec now, and is
    // threaded on to LiveState (via the init ctx) for runtime control.
    warn_cpus_beyond_guest_kernel(options);
    let network_backend = build_network_backend(
        options,
        layout,
        runtime,
        outbound_policy.as_ref(),
        *silent_outbound,
    )?;
    let network_backend_spec = network_backend.as_ref().map(|backend| backend.spec());

    let volume_access = user_volumes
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

    // Guest-rootfs environment only; container env and secret placeholders are
    // delivered exclusively via Stage 2 Container.Init RPC.
    for (key, value) in &guest_rootfs.env {
        builder.with_env(key, value);
    }

    Ok(builder.build())
}

fn build_network_backend_config(
    options: &crate::runtime::options::BoxOptions,
    layout: &BoxFilesystemLayout,
    outbound_policy: Option<&crate::runtime::options::OutboundNetworkConfig>,
    silent_outbound: bool,
) -> Option<NetworkBackendConfig> {
    // Disabled = no network at all.
    let allow_net = match &options.network {
        NetworkSpec::Enabled { allow_net } => allow_net.clone(),
        NetworkSpec::Disabled => return None,
    };

    let (outbound_disabled, effective_allow_net) = if silent_outbound {
        (true, Vec::new())
    } else {
        (
            outbound_policy.is_some_and(|policy| {
                policy.mode == crate::runtime::options::NetworkMode::Disabled
            }),
            outbound_policy.map_or(allow_net, |policy| policy.allow_net.clone()),
        )
    };

    Some(NetworkBackendConfig {
        outbound_disabled,
        socket_path: layout.net_backend_socket_path(),
        allow_net: effective_allow_net,
        secrets: options.secrets.clone(),
        ca_dir: layout.ca_dir(),
        rate_limit: options.advanced.network_rate_limit,
    })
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
    silent_outbound: bool,
) -> BoxliteResult<Option<Box<dyn NetworkBackend>>> {
    let Some(config) =
        build_network_backend_config(options, layout, outbound_policy, silent_outbound)
    else {
        return Ok(None);
    };

    // Hand the config to the backend abstraction — the one backend for this box.
    Ok(runtime.network_factory.create(&config))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::advanced_options::NetworkRateLimit;
    use crate::runtime::layout::FsLayoutConfig;
    use crate::runtime::options::Secret;

    #[tokio::test]
    async fn guest_entrypoint_excludes_container_options_env() {
        use crate::runtime::id::BoxIDMint;
        use crate::runtime::options::BoxliteOptions;
        use crate::runtime::rt_impl::RuntimeImpl;

        let tmp = tempfile::tempdir().unwrap();
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: tmp.path().join("runtime"),
            ..Default::default()
        })
        .unwrap();

        let disk_path = tmp.path().join("fake-guest-rootfs.ext4");
        let rootfs = GuestRootfs::new(
            disk_path.clone(),
            Strategy::Disk {
                disk_path,
                device_path: None,
            },
            None,
            None,
            vec![("GUEST_ONLY".to_string(), "1".to_string())],
        )
        .unwrap();
        runtime
            .guest_rootfs
            .set(rootfs)
            .expect("set guest_rootfs for test");

        let box_id = BoxIDMint::mint();
        let layout = BoxFilesystemLayout::new(
            tmp.path().join("box"),
            FsLayoutConfig::without_bind_mount(),
            false,
        );
        layout.prepare().unwrap();

        let options = BoxOptions {
            env: vec![(
                "CONTAINER_SECRET".to_string(),
                "top-secret-value".to_string(),
            )],
            secrets: vec![Secret {
                name: "openai".to_string(),
                hosts: vec!["api.openai.com".to_string()],
                placeholder: "<BOXLITE_SECRET:openai>".to_string(),
                value: "real-api-key".to_string(),
                headers: Some(std::collections::BTreeMap::from([(
                    "Authorization".to_string(),
                    "Bearer {value}".to_string(),
                )])),
            }],
            network: NetworkSpec::Disabled,
            ..Default::default()
        };
        let inputs = VmmSpawnInputs {
            outbound_policy: None,
            outbound_revision: None,
            silent_outbound: true,
            options,
            layout,
            prepared_kernel: None,
            container_disk_path: None,
            container_id: ContainerID::new(),
            engine_kind: VmmKind::Libkrun,
            runtime,
            reuse_rootfs: false,
            never_started: true,
        };

        let (instance_spec, ..) = build_config(&box_id, &inputs, None).await.unwrap();
        let entrypoint = instance_spec.guest_entrypoint;

        assert!(
            entrypoint
                .env
                .iter()
                .any(|(k, v)| k == "GUEST_ONLY" && v == "1"),
            "guest_rootfs.env must still be passed to guest entrypoint"
        );
        assert!(
            !entrypoint
                .env
                .iter()
                .any(|(k, v)| k == "CONTAINER_SECRET" || v == "top-secret-value"),
            "BoxOptions.env must not be injected into guest kernel cmdline: {:?}",
            entrypoint.env
        );
        assert!(
            !entrypoint
                .env
                .iter()
                .any(|(k, v)| k.contains("BOXLITE_SECRET") || v.contains("BOXLITE_SECRET")),
            "secret placeholders must not be injected into guest kernel cmdline: {:?}",
            entrypoint.env
        );
    }

    #[test]
    fn silent_outbound_config_disables_outbound_and_preserves_proxy_settings() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = BoxFilesystemLayout::new(
            tmp.path().join("box"),
            FsLayoutConfig::without_bind_mount(),
            false,
        );
        let mut options = BoxOptions {
            network: NetworkSpec::Enabled {
                allow_net: vec!["example.com".to_string()],
            },
            secrets: vec![Secret {
                name: "openai".to_string(),
                hosts: vec!["api.openai.com".to_string()],
                placeholder: "<BOXLITE_SECRET:openai>".to_string(),
                value: "secret-val".to_string(),
                headers: Some(std::collections::BTreeMap::from([(
                    "Authorization".to_string(),
                    "Bearer {value}".to_string(),
                )])),
            }],
            ..Default::default()
        };
        options.advanced.network_rate_limit = NetworkRateLimit {
            tx_kbps: Some(1_000),
            rx_kbps: Some(2_000),
        };

        let cfg = build_network_backend_config(&options, &layout, None, true)
            .expect("NetworkSpec::Enabled must produce NetworkBackendConfig");
        assert!(
            cfg.outbound_disabled,
            "silent_outbound must set outbound_disabled=true"
        );
        assert!(
            cfg.allow_net.is_empty(),
            "silent_outbound must clear allow_net"
        );
        assert_eq!(cfg.socket_path, layout.net_backend_socket_path());
        assert_eq!(cfg.ca_dir, layout.ca_dir());
        assert_eq!(cfg.secrets.len(), 1);
        assert_eq!(cfg.rate_limit, options.advanced.network_rate_limit);

        let disabled = BoxOptions {
            network: NetworkSpec::Disabled,
            ..Default::default()
        };
        assert!(build_network_backend_config(&disabled, &layout, None, true).is_none());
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
