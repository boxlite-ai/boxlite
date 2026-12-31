//! Task: Guest initialization.
//!
//! Configures the guest and creates its container. For boots that do not
//! need attach-before-start, Bootstrap also releases the container's init.

use super::{InitCtx, log_task_error, task_start};
use crate::net::constants::{GATEWAY_IP, GUEST_CIDR, GUEST_INTERFACE};
use crate::pipeline::PipelineTask;
use crate::portal::GuestSession;
use crate::portal::interfaces::guest::GuestInterface;
use crate::portal::interfaces::{ContainerInitConfig, GuestInitConfig, NetworkInitConfig};
use crate::runtime::constants::vm_defaults::{DEFAULT_CPUS, DEFAULT_MEMORY_MIB};
use crate::runtime::cpu_count::{CPU_PERIOD_US, CpuCount};
use crate::runtime::options::BoxOptions;
use async_trait::async_trait;
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use boxlite_shared::{
    ContainerDevice, ContainerInitRequest, ContainerResources, GuestBootstrapRequest,
    GuestInitRequest,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio_util::sync::CancellationToken;

/// Oldest guest release that honors `advanced.capabilities` on
/// `Container.Init`. An earlier guest drops the field and starts the container
/// with the default capability set while the caller believes a policy applied.
/// Guest rootfs images are cached per version and reused, so a host can meet
/// one long after its own release.
const MIN_CAPABILITY_GUEST_VERSION: crate::portal::interfaces::guest::GuestVersion = (0, 9, 8);

/// Oldest guest release that applies the privileged DinD spec shape. The
/// privileged field ships in the same release as the capability policy above,
/// so it carries the same floor: a guest new enough to honor one understands
/// the other. Requiring a later release would reject the very guest that
/// introduces the feature.
const MIN_PRIVILEGED_CONTAINER_GUEST_VERSION: crate::portal::interfaces::guest::GuestVersion =
    (0, 9, 8);

/// Oldest guest release that honors `devices` on `Container.Init`. Same trap as
/// capabilities above: an earlier guest drops the field and starts the workload
/// with no `/dev/kvm` while the caller believes nesting was granted.
const MIN_DEVICE_GUEST_VERSION: crate::portal::interfaces::guest::GuestVersion = (0, 9, 8);

/// Oldest guest release that understands `BindMount.create_missing`. Without
/// this gate, a guest that only knows the earlier safe-subpath feature would
/// ignore the field and turn a read-write cloud mount into fail-on-missing.
const MIN_VOLUME_MOUNT_OPTIONS_GUEST_VERSION: crate::portal::interfaces::guest::GuestVersion =
    (0, 15, 0);

/// Bootstrap may start init, so fields introduced after its first release
/// must be version-checked before sending the request.
const FIRST_BOOTSTRAP_GUEST_VERSION: crate::portal::interfaces::guest::GuestVersion = (0, 15, 0);

pub struct GuestInitTask {
    pub auto_start: bool,
    pub started: Arc<AtomicBool>,
    pub shutdown_token: CancellationToken,
}

struct GuestBootstrapConfig {
    link: Option<crate::net::gvproxy::link::PendingLink>,
    guest: GuestInitConfig,
    container: ContainerInitConfig,
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    memory: Option<MemoryBootstrap>,
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
struct MemoryBootstrap {
    runtime: crate::runtime::rt_impl::SharedRuntimeImpl,
    config: crate::litebox::config::BoxConfig,
    layout: crate::runtime::layout::BoxFilesystemLayout,
    vm: crate::vmm::VmHandle,
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
impl MemoryBootstrap {
    fn for_options(
        ctx: &crate::litebox::init::types::InitPipelineContext,
    ) -> BoxliteResult<Option<Self>> {
        if ctx.config.engine_kind != crate::vmm::VmmKind::Native {
            return Ok(None);
        }
        let mut config = ctx.config.clone();
        if let Some(ref override_cid) = ctx.app_snapshot_container_id {
            config.container.id = override_cid.clone();
        }
        Ok(Some(Self {
            runtime: ctx.runtime.clone(),
            config,
            layout: ctx
                .layout
                .clone()
                .ok_or_else(|| BoxliteError::Internal("missing Box layout".into()))?,
            vm: ctx
                .guard
                .vm()
                .cloned()
                .ok_or_else(|| BoxliteError::Internal("vmm_spawn task must run first".into()))?,
        }))
    }
}

#[async_trait]
impl PipelineTask<InitCtx> for GuestInitTask {
    async fn run(self: Box<Self>, ctx: InitCtx) -> BoxliteResult<()> {
        let task_name = self.name();
        let box_id = task_start(&ctx, task_name).await;

        let (skip_guest_init, maybe_guest_session, container_id, detach, logs) = {
            let mut ctx = ctx.lock().await;
            let effective_cid = ctx
                .app_snapshot_container_id
                .as_ref()
                .unwrap_or(&ctx.config.container.id)
                .as_str()
                .to_owned();
            (
                ctx.skip_guest_init,
                ctx.guest_session.clone(),
                effective_cid,
                ctx.config.options.detach,
                ctx.logs.take(),
            )
        };

        if skip_guest_init {
            // Warm app-snapshot boots start from a clean template with an empty
            // hotplug window and boot-sized cgroup limit; baseline capture is
            // deferred to the first online memory resize call.
            if let Some(tx) = logs.filter(|tx| !tx.is_closed()) {
                let guest_session = maybe_guest_session
                    .ok_or_else(|| BoxliteError::Internal("connect task must run first".into()))?;
                crate::litebox::logs::subscribe(&guest_session, tx, true).await;
            }
            tracing::debug!(
                box_id = %box_id,
                container_id = %container_id,
                "Skipping guest_init and memory baseline restore for warm boot"
            );
            self.started.store(true, Ordering::Relaxed);
            return Ok(());
        }

        let guest_session = maybe_guest_session
            .ok_or_else(|| BoxliteError::Internal("connect task must run first".into()))?;

        if self.auto_start && self.shutdown_token.is_cancelled() {
            guest_session.reset().await;
            let err = BoxliteError::Stopped(format!(
                "Container bootstrap cancelled for container {container_id}"
            ));
            log_task_error(&box_id, task_name, &err);
            return Err(err);
        }

        // The ready socket has already fired, but the guest may still be
        // preparing to serve. Start the lazy channel handshake while assembling
        // the request; do not issue a guest RPC until both are complete.
        let (guest_interface, bootstrap) = match tokio::try_join!(biased; guest_session.guest(), prepare_bootstrap(&ctx))
        {
            Ok(pair) => pair,
            Err(e) => {
                guest_session.reset().await;
                log_task_error(&box_id, task_name, &e);
                return Err(e);
            }
        };

        if let Some(tx) = logs.filter(|tx| !tx.is_closed()) {
            crate::litebox::logs::subscribe(&guest_session, tx, false).await;
        }
        let outcome = run_guest_init_with_interface(
            guest_session.clone(),
            guest_interface,
            bootstrap,
            self.auto_start,
            detach,
            &self.shutdown_token,
        )
        .await
        .inspect_err(|e| log_task_error(&box_id, task_name, e))?;
        self.started.store(outcome.started, Ordering::Relaxed);

        if !outcome.records_boot_mounts {
            // The guest got plain binds, so no directory of this run has an
            // identity an online removal could select.
            ctx.lock().await.confirmed.clear();
        }

        Ok(())
    }

    fn name(&self) -> &str {
        "guest_init"
    }
}

async fn prepare_bootstrap(ctx: &InitCtx) -> BoxliteResult<GuestBootstrapConfig> {
    let ctx = ctx.lock().await;
    let image = ctx
        .container_image_config
        .clone()
        .ok_or_else(|| BoxliteError::Internal("rootfs task must run first".into()))?;
    let volume_mgr = ctx
        .volume_mgr
        .as_ref()
        .ok_or_else(|| BoxliteError::Internal("vmm_spawn task must run first".into()))?;
    let rootfs = ctx
        .rootfs_init
        .clone()
        .ok_or_else(|| BoxliteError::Internal("vmm_spawn task must run first".into()))?;
    let mounts = ctx
        .container_mounts
        .clone()
        .ok_or_else(|| BoxliteError::Internal("vmm_spawn task must run first".into()))?;

    let network = match &ctx.config.options.network {
        crate::runtime::options::NetworkSpec::Enabled { .. } => Some(NetworkInitConfig {
            interface: GUEST_INTERFACE.to_string(),
            ip: Some(GUEST_CIDR.to_string()),
            gateway: Some(GATEWAY_IP.to_string()),
        }),
        crate::runtime::options::NetworkSpec::Disabled => None,
    };
    let advanced = ctx.config.options.advanced.resolve_container_security()?;
    let endpoint = ctx
        .layout
        .as_ref()
        .filter(|_| ctx.network_backend.is_some())
        .map(|layout| layout.net_backend_socket_path());
    let box_id = ctx.config.id.clone();
    let mut bootstrap = GuestBootstrapConfig {
        link: None,
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        memory: MemoryBootstrap::for_options(&ctx)?,
        guest: GuestInitConfig {
            volumes: if crate::vmm::VmHandle::engine_capabilities(ctx.config.engine_kind)
                .aggregate_mounts
            {
                volume_mgr
                    .build_aggregate_mounts(boxlite_shared::constants::mount_tags::AGGREGATE)?
                    .guest_mounts
            } else {
                volume_mgr.build_guest_mounts()
            },
            network,
        },
        container: ContainerInitConfig {
            container_id: ctx.config.container.id.as_str().to_owned(),
            image,
            rootfs,
            mounts,
            ca_certs: ctx.ca_cert_pem.iter().cloned().collect(),
            tty: ctx.config.options.tty,
            devices: if ctx.config.options.advanced.nested_virtualization {
                vec![kvm_device()]
            } else {
                Vec::new()
            },
            resources: container_resources(&ctx.config.options)?,
            advanced: advanced.into(),
        },
    };
    drop(ctx);
    if let Some(socket) = endpoint {
        bootstrap.link = crate::net::gvproxy::link::inspect(&socket, box_id.as_str()).await?;
    }
    Ok(bootstrap)
}

fn requires_safe_volume_sub_path(mounts: &[crate::volumes::ContainerMount]) -> bool {
    mounts.iter().any(|mount| {
        matches!(
            mount.payload,
            crate::volumes::ContainerMountPayload::ManagedSubDirectory { .. }
        )
    })
}

/// Deliver each declared mount as the plain bind it was created as: the guest
/// cannot record it, so an online removal cannot select it.
fn unrecord(mounts: &mut [crate::volumes::ContainerMount]) {
    for mount in mounts {
        mount.record = None;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GuestInitOutcome {
    /// Whether Bootstrap also started the container.
    started: bool,
    /// Whether the guest records the mounts of declared directories.
    records_boot_mounts: bool,
}

/// Initialize the guest and create the container.
async fn run_guest_init_with_interface(
    guest_session: GuestSession,
    guest_interface: GuestInterface,
    bootstrap: GuestBootstrapConfig,
    auto_start: bool,
    detach: bool,
    shutdown_token: &CancellationToken,
) -> BoxliteResult<GuestInitOutcome> {
    let container_id = bootstrap.container.container_id.clone();
    if auto_start {
        if shutdown_token.is_cancelled() {
            return Err(BoxliteError::Stopped(format!(
                "Container bootstrap cancelled for container {container_id}"
            )));
        }
        tokio::select! {
            biased;
            _ = shutdown_token.cancelled() => Err(BoxliteError::Stopped(format!(
                "Container bootstrap cancelled for container {container_id}"
            ))),
            result = run_guest_init_rpc(guest_session, guest_interface, bootstrap, auto_start, detach) => result,
        }
    } else {
        run_guest_init_rpc(
            guest_session,
            guest_interface,
            bootstrap,
            auto_start,
            detach,
        )
        .await
    }
}

async fn run_guest_init_rpc(
    guest_session: GuestSession,
    mut guest_interface: GuestInterface,
    mut bootstrap: GuestBootstrapConfig,
    auto_start: bool,
    detach: bool,
) -> BoxliteResult<GuestInitOutcome> {
    let advanced = &bootstrap.container.advanced;
    let minimum = [
        (!advanced.capabilities.is_empty()).then_some(MIN_CAPABILITY_GUEST_VERSION),
        // Older guests silently retain hardened defaults in privileged mode.
        advanced
            .linux
            .readonly_paths
            .is_empty()
            .then_some(MIN_PRIVILEGED_CONTAINER_GUEST_VERSION),
        (!bootstrap.container.devices.is_empty()).then_some(MIN_DEVICE_GUEST_VERSION),
        bootstrap
            .container
            .mounts
            .iter()
            .any(|mount| {
                matches!(
                    mount.payload,
                    crate::volumes::ContainerMountPayload::ManagedSubDirectory {
                        create_missing: true,
                        ..
                    }
                )
            })
            .then_some(MIN_VOLUME_MOUNT_OPTIONS_GUEST_VERSION),
    ]
    .into_iter()
    .flatten()
    .max();
    if let Some(minimum) = minimum.filter(|&version| version > FIRST_BOOTSTRAP_GUEST_VERSION) {
        guest_interface.require_min_version(minimum).await?;
    }
    let needs_safe_subpaths = requires_safe_volume_sub_path(&bootstrap.container.mounts);

    // The guest records the mounts the box declares while it creates the
    // container, which is what lets an online removal select them.
    // Probe before Bootstrap so an unsupported runtime-added directory fails
    // before initialization and creation-time mounts are downgraded to
    // plain binds before encoding ContainerInitRequest.
    let recorded = |mount: &crate::volumes::ContainerMount| mount.record.is_some();
    let records_boot_mounts = if !bootstrap.container.mounts.iter().any(recorded) {
        true
    } else {
        match guest_interface.require_boot_mount_records().await {
            Ok(()) => true,
            // Only a guest without the capability gets plain binds. Any other
            // failure is reported, so a retry keeps the records.
            Err(error) if !matches!(error, BoxliteError::Unsupported(_)) => return Err(error),
            Err(error) => {
                // A directory added at runtime needs its record.
                let added = |mount: &crate::volumes::ContainerMount| {
                    mount.record.as_ref().is_some_and(|record| record.added)
                };
                if bootstrap.container.mounts.iter().any(added) {
                    return Err(error);
                }
                // One created with the box keeps its plain delivery instead: it
                // then leaves only with the box.
                unrecord(&mut bootstrap.container.mounts);
                false
            }
        }
    };

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if let Some(memory) = bootstrap.memory
        && let Some(active_mib) = crate::litebox::memory_resize::restore(
            &memory.runtime.box_manager,
            &memory.config,
            &memory.layout,
            &memory.vm,
            &guest_session,
        )
        .await?
    {
        bootstrap.container.resources.memory_limit_bytes = i64::from(active_mib) << 20;
    }

    let mut guest_init = GuestInitRequest::from(bootstrap.guest);
    guest_init.ipv6 = bootstrap.link.as_ref().map(|link| link.request());
    let container_init = ContainerInitRequest::from(bootstrap.container);
    let container_id = container_init.container_id.clone();
    let bootstrap_req = GuestBootstrapRequest {
        guest_init: Some(guest_init.clone()),
        container_init: Some(container_init.clone()),
        auto_start,
    };
    let started = if bootstrap.link.is_some() {
        None
    } else {
        guest_interface.bootstrap(bootstrap_req).await?
    };

    // Bootstrap supplies version and capabilities inline. On legacy guests,
    // only the checks that apply to this request need Ping before either Init.
    if let Some(minimum) = minimum.filter(|&version| version <= FIRST_BOOTSTRAP_GUEST_VERSION) {
        guest_interface.require_min_version(minimum).await?;
    }
    if needs_safe_subpaths {
        guest_interface.require_safe_volume_sub_path().await?;
    }
    if let Some(started) = started {
        return Ok(GuestInitOutcome {
            started,
            records_boot_mounts,
        });
    }

    guest_interface.init(guest_init).await?;
    if let Some(link) = bootstrap.link {
        link.confirm().await?;
    }
    let mut container_interface = guest_session.container().await?;
    container_interface.init(container_init).await?;
    // Only detached boots start inline during legacy fallback; non-detached
    // boots return started=false so the post-init cancellable worker runs
    // Container.Start without holding the lifecycle lock.
    let started = if auto_start && detach {
        container_interface.start(&container_id).await?;
        true
    } else {
        false
    };
    Ok(GuestInitOutcome {
        started,
        records_boot_mounts,
    })
}

/// The box limits the container reads in its cgroup, from the values the VM
/// really gets: unset options fall back to the VM defaults, and the CPU quota
/// is the host jailer's, legacy `max_cpu_time` cap included. No guest pids
/// limit is exposed yet, so `pids.max` stays `max`.
pub(crate) fn container_resources(options: &BoxOptions) -> BoxliteResult<ContainerResources> {
    let cpus = match options.cpu_count()? {
        Some(cpus) => cpus,
        None => CpuCount::new(f64::from(DEFAULT_CPUS))?,
    };
    let max_cpu_time = options.advanced.security.resource_limits.max_cpu_time;
    let memory_mib = options.memory_mib.unwrap_or(DEFAULT_MEMORY_MIB);
    Ok(ContainerResources {
        cpu_quota_us: i64::try_from(cpus.cfs_quota_us(max_cpu_time)).unwrap_or(i64::MAX),
        cpu_period_us: CPU_PERIOD_US,
        memory_limit_bytes: i64::from(memory_mib) << 20,
        pids_limit: 0,
    })
}

/// The guest VM's own `/dev/kvm`, republished into the OCI workload so a nested
/// hypervisor can open it. The host's `/dev/kvm` is never passed through.
fn kvm_device() -> ContainerDevice {
    ContainerDevice {
        source: "/dev/kvm".to_string(),
        destination: "/dev/kvm".to_string(),
        file_mode: Some(0o666),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    mod restored_link;
    mod watcher_health;

    fn limits_for(cpus: Option<f64>, memory_mib: Option<u32>, cap: Option<u64>) -> (i64, u64, i64) {
        let mut options = BoxOptions {
            cpus,
            memory_mib,
            ..Default::default()
        };
        options.advanced.security.resource_limits.max_cpu_time = cap;
        let resources = container_resources(&options).expect("valid options");
        assert_eq!(resources.pids_limit, 0, "no guest pids limit is exposed");
        (
            resources.cpu_quota_us,
            resources.cpu_period_us,
            resources.memory_limit_bytes,
        )
    }

    /// The container reads the same budget the VM and the host jailer enforce,
    /// including the defaults applied when the caller leaves them unset.
    #[test]
    fn container_resources_mirror_the_box_size() {
        assert_eq!(
            limits_for(Some(2.0), Some(3072), None),
            (200_000, 100_000, 3_221_225_472)
        );
        assert_eq!(
            limits_for(None, None, None),
            (100_000, 100_000, 1_073_741_824)
        );
        assert_eq!(limits_for(Some(0.5), Some(512), None).0, 50_000);
        // The legacy cap lowers the guest quota exactly as it lowers the host's.
        assert_eq!(limits_for(Some(2.0), None, Some(1)).0, 100_000);
    }
    /// A privileged request always carries the capability policy it expands to,
    /// so any guest that satisfies the privileged floor must already satisfy
    /// the capability floor. Pinning the constants to literals only restates
    /// them; this is the relation that catches a privileged floor set to a
    /// release later than the one introducing the feature, which would reject
    /// that very guest.
    #[test]
    fn privileged_gate_is_never_newer_than_the_capability_gate() {
        assert!(
            MIN_PRIVILEGED_CONTAINER_GUEST_VERSION <= MIN_CAPABILITY_GUEST_VERSION,
            "privileged floor {MIN_PRIVILEGED_CONTAINER_GUEST_VERSION:?} is newer than the capability floor {MIN_CAPABILITY_GUEST_VERSION:?}"
        );
    }

    #[test]
    fn managed_sub_directories_require_a_safe_guest_before_init() {
        let mount = |payload| crate::volumes::ContainerMount {
            volume_name: "uservol0".to_string(),
            destination: "/data".to_string(),
            read_only: true,
            owner_uid: 0,
            owner_gid: 0,
            payload,
            record: None,
        };
        let managed = mount(crate::volumes::ContainerMountPayload::ManagedSubDirectory {
            sub_path: "team/backend".to_string(),
            create_missing: false,
        });
        assert!(requires_safe_volume_sub_path(&[managed]));
        assert!(!requires_safe_volume_sub_path(&[
            mount(crate::volumes::ContainerMountPayload::WholeDirectory),
            mount(crate::volumes::ContainerMountPayload::SingleFile {
                file_name: "app.conf".to_string(),
            }),
        ]));
    }

    #[derive(Clone)]
    pub(super) struct VersionedGuest {
        pub(super) version: &'static str,
        pub(super) safe_managed_volume_sub_path: bool,
        pub(super) records_boot_mounts: bool,
        pub(super) bootstrap_status: tonic::Code,
        pub(super) bootstrap_calls: Arc<std::sync::Mutex<usize>>,
        pub(super) bootstrap_gate: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
        pub(super) ping_calls: Arc<std::sync::atomic::AtomicUsize>,
        pub(super) stall_link_ping: bool,
        pub(super) confirmation: Option<boxlite_shared::GuestIpv6>,
        pub(super) guest_init_calls: Arc<std::sync::Mutex<usize>>,
        pub(super) container_init_calls: Arc<std::sync::Mutex<usize>>,
        pub(super) container_mounts: Arc<std::sync::Mutex<Vec<boxlite_shared::BindMount>>>,
    }

    #[tonic::async_trait]
    impl boxlite_shared::Guest for VersionedGuest {
        async fn bootstrap(
            &self,
            request: tonic::Request<GuestBootstrapRequest>,
        ) -> Result<tonic::Response<boxlite_shared::GuestBootstrapResponse>, tonic::Status>
        {
            *self.bootstrap_calls.lock().unwrap() += 1;
            if let Some((entered, release)) = &self.bootstrap_gate {
                entered.notify_waiters();
                release.notified().await;
            }
            if self.bootstrap_status != tonic::Code::Ok {
                return Err(tonic::Status::new(
                    self.bootstrap_status,
                    "bootstrap failed",
                ));
            }
            let request = request.into_inner();
            assert!(request.guest_init.is_some());
            let container_init = request.container_init.unwrap();
            *self.container_mounts.lock().unwrap() = container_init.mounts;
            let container_id = container_init.container_id;
            Ok(tonic::Response::new(
                boxlite_shared::GuestBootstrapResponse {
                    guest_version: self.version.to_string(),
                    safe_volume_sub_path: self.safe_managed_volume_sub_path,
                    container_init: Some(boxlite_shared::ContainerInitResponse {
                        result: Some(boxlite_shared::container_init_response::Result::Success(
                            boxlite_shared::ContainerInitSuccess { container_id },
                        )),
                    }),
                    started: request.auto_start,
                    error: String::new(),
                },
            ))
        }

        async fn init(
            &self,
            _: tonic::Request<boxlite_shared::GuestInitRequest>,
        ) -> Result<tonic::Response<boxlite_shared::GuestInitResponse>, tonic::Status> {
            *self.guest_init_calls.lock().unwrap() += 1;
            Ok(tonic::Response::new(boxlite_shared::GuestInitResponse {
                result: Some(boxlite_shared::guest_init_response::Result::Success(
                    boxlite_shared::GuestInitSuccess {
                        ipv6: self.confirmation.clone(),
                    },
                )),
            }))
        }

        async fn ping(
            &self,
            _: tonic::Request<boxlite_shared::PingRequest>,
        ) -> Result<tonic::Response<boxlite_shared::PingResponse>, tonic::Status> {
            let prior = self
                .ping_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.stall_link_ping && prior > 0 {
                return std::future::pending().await;
            }
            Ok(tonic::Response::new(boxlite_shared::PingResponse {
                version: self.version.to_string(),
                safe_managed_volume_sub_path: self.safe_managed_volume_sub_path,
                records_boot_mounts: self.records_boot_mounts,
                ipv6: self.confirmation.clone(),
            }))
        }

        async fn sync_clock(
            &self,
            _: tonic::Request<boxlite_shared::SyncClockRequest>,
        ) -> Result<tonic::Response<boxlite_shared::SyncClockResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("not used by these tests"))
        }

        async fn shutdown(
            &self,
            _: tonic::Request<boxlite_shared::ShutdownRequest>,
        ) -> Result<tonic::Response<boxlite_shared::ShutdownResponse>, tonic::Status> {
            Ok(tonic::Response::new(boxlite_shared::ShutdownResponse {}))
        }

        async fn quiesce(
            &self,
            _: tonic::Request<boxlite_shared::QuiesceRequest>,
        ) -> Result<tonic::Response<boxlite_shared::QuiesceResponse>, tonic::Status> {
            Ok(tonic::Response::new(boxlite_shared::QuiesceResponse {
                frozen_count: 0,
            }))
        }

        async fn thaw(
            &self,
            _: tonic::Request<boxlite_shared::ThawRequest>,
        ) -> Result<tonic::Response<boxlite_shared::ThawResponse>, tonic::Status> {
            Ok(tonic::Response::new(boxlite_shared::ThawResponse {
                thawed_count: 0,
            }))
        }

        async fn cpu_resources(
            &self,
            _: tonic::Request<boxlite_shared::CpuResourcesRequest>,
        ) -> Result<tonic::Response<boxlite_shared::CpuResourcesResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("CPU resources"))
        }

        async fn set_online_cpus(
            &self,
            _: tonic::Request<boxlite_shared::SetOnlineCpusRequest>,
        ) -> Result<tonic::Response<boxlite_shared::SetOnlineCpusResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("not used by these tests"))
        }

        async fn memory_observation(
            &self,
            _: tonic::Request<boxlite_shared::MemoryObservationRequest>,
        ) -> Result<tonic::Response<boxlite_shared::MemoryObservationResponse>, tonic::Status>
        {
            Err(tonic::Status::unimplemented("memory observation"))
        }

        async fn set_container_memory_limit(
            &self,
            _: tonic::Request<boxlite_shared::SetContainerMemoryLimitRequest>,
        ) -> Result<tonic::Response<boxlite_shared::SetContainerMemoryLimitResponse>, tonic::Status>
        {
            Err(tonic::Status::unimplemented("not used by these tests"))
        }

        async fn resize_filesystem(
            &self,
            _: tonic::Request<boxlite_shared::ResizeFilesystemRequest>,
        ) -> Result<tonic::Response<boxlite_shared::ResizeFilesystemResponse>, tonic::Status>
        {
            Err(tonic::Status::unimplemented("not used by these tests"))
        }

        async fn get_metrics(
            &self,
            _: tonic::Request<boxlite_shared::GetMetricsRequest>,
        ) -> Result<tonic::Response<boxlite_shared::GetMetricsResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("not used by these tests"))
        }
    }

    #[tonic::async_trait]
    impl boxlite_shared::Container for VersionedGuest {
        async fn init(
            &self,
            request: tonic::Request<boxlite_shared::ContainerInitRequest>,
        ) -> Result<tonic::Response<boxlite_shared::ContainerInitResponse>, tonic::Status> {
            *self.container_init_calls.lock().unwrap() += 1;
            let request = request.into_inner();
            *self.container_mounts.lock().unwrap() = request.mounts;
            let container_id = request.container_id;
            Ok(tonic::Response::new(
                boxlite_shared::ContainerInitResponse {
                    result: Some(boxlite_shared::container_init_response::Result::Success(
                        boxlite_shared::ContainerInitSuccess { container_id },
                    )),
                },
            ))
        }

        async fn start(
            &self,
            request: tonic::Request<boxlite_shared::ContainerStartRequest>,
        ) -> Result<tonic::Response<boxlite_shared::ContainerStartResponse>, tonic::Status>
        {
            let container_id = request.into_inner().container_id;
            Ok(tonic::Response::new(
                boxlite_shared::ContainerStartResponse {
                    result: Some(boxlite_shared::container_start_response::Result::Success(
                        boxlite_shared::ContainerStartSuccess { container_id },
                    )),
                },
            ))
        }

        async fn mount(
            &self,
            _: tonic::Request<boxlite_shared::ContainerMountRequest>,
        ) -> Result<tonic::Response<boxlite_shared::ContainerMountResponse>, tonic::Status>
        {
            Err(tonic::Status::unimplemented("not used by these tests"))
        }

        async fn detach(
            &self,
            _: tonic::Request<boxlite_shared::ContainerDetachRequest>,
        ) -> Result<tonic::Response<boxlite_shared::ContainerDetachResponse>, tonic::Status>
        {
            Err(tonic::Status::unimplemented("not used by these tests"))
        }

        async fn post_restore(
            &self,
            _: tonic::Request<boxlite_shared::ContainerPostRestoreRequest>,
        ) -> Result<tonic::Response<boxlite_shared::ContainerPostRestoreResponse>, tonic::Status>
        {
            Err(tonic::Status::unimplemented("not used by these tests"))
        }
    }

    pub(super) fn bootstrap_for_version_gate() -> GuestBootstrapConfig {
        GuestBootstrapConfig {
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            memory: None,
            link: None,
            guest: GuestInitConfig {
                volumes: vec![],
                network: None,
            },
            container: crate::portal::interfaces::ContainerInitConfig {
                container_id: "container-1".to_string(),
                image: crate::images::ContainerImageConfig::default(),
                rootfs: crate::portal::interfaces::ContainerRootfsInitConfig::Merged,
                mounts: vec![crate::volumes::ContainerMount {
                    volume_name: "uservol0".to_string(),
                    destination: "/data".to_string(),
                    read_only: true,
                    owner_uid: 0,
                    owner_gid: 0,
                    payload: crate::volumes::ContainerMountPayload::ManagedSubDirectory {
                        sub_path: "team/backend".to_string(),
                        create_missing: false,
                    },
                    record: None,
                }],
                ca_certs: vec![],
                tty: false,
                devices: vec![],
                resources: ContainerResources::default(),
                advanced: Default::default(),
            },
        }
    }

    fn guest_that(version: &'static str, safe_managed_volume_sub_path: bool) -> VersionedGuest {
        guest_with_bootstrap(version, safe_managed_volume_sub_path, tonic::Code::Ok)
    }

    pub(super) fn guest_with_bootstrap(
        version: &'static str,
        safe_managed_volume_sub_path: bool,
        bootstrap_status: tonic::Code,
    ) -> VersionedGuest {
        VersionedGuest {
            version,
            safe_managed_volume_sub_path,
            records_boot_mounts: true,
            bootstrap_status,
            bootstrap_calls: Arc::default(),
            bootstrap_gate: None,
            ping_calls: Arc::default(),
            stall_link_ping: false,
            confirmation: None,
            guest_init_calls: Arc::default(),
            container_init_calls: Arc::default(),
            container_mounts: Arc::default(),
        }
    }

    async fn run_with_served_guest(
        guest: VersionedGuest,
        bootstrap: GuestBootstrapConfig,
        auto_start: bool,
    ) -> (BoxliteResult<GuestInitOutcome>, VersionedGuest) {
        run_with_served_guest_token(guest, bootstrap, auto_start, CancellationToken::new()).await
    }

    async fn serve_guest(
        guest: &VersionedGuest,
    ) -> (crate::portal::GuestSession, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let peer = guest.clone();
        let server = tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(boxlite_shared::GuestServer::new(peer.clone()))
                .add_service(boxlite_shared::ContainerServer::new(peer))
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
                .await
                .unwrap();
        });

        let guest_session =
            crate::portal::GuestSession::new(boxlite_shared::BoxTransport::tcp(addr.port()));

        (guest_session, server)
    }

    #[tokio::test]
    async fn dual_stack_restored_ping_requires_current_challenge_without_init() {
        let link = crate::net::gvproxy::link::PendingLink::for_test("unused".into());
        for kind in ["missing", "stale", "confirmed"] {
            let mut guest = guest_that("0.15.0", true);
            if kind != "missing" {
                let mut proof = link.request();
                if kind == "stale" {
                    proof.challenge = "b".repeat(32);
                }
                guest.confirmation = Some(proof);
            }
            let (session, server) = serve_guest(&guest).await;
            let mut interface = session.guest().await.unwrap();
            interface.ping().await.unwrap();
            assert_eq!(
                interface
                    .verify_restored_link(link.request())
                    .await
                    .unwrap(),
                kind == "confirmed"
            );
            assert_eq!(*guest.guest_init_calls.lock().unwrap(), 0);
            assert_eq!(*guest.container_init_calls.lock().unwrap(), 0);
            server.abort();
        }
    }

    async fn run_with_served_guest_token(
        guest: VersionedGuest,
        bootstrap: GuestBootstrapConfig,
        auto_start: bool,
        shutdown_token: CancellationToken,
    ) -> (BoxliteResult<GuestInitOutcome>, VersionedGuest) {
        let (guest_session, server) = serve_guest(&guest).await;
        let result = match guest_session.guest().await {
            Ok(guest_interface) => {
                run_guest_init_with_interface(
                    guest_session,
                    guest_interface,
                    bootstrap,
                    auto_start,
                    true,
                    &shutdown_token,
                )
                .await
            }
            Err(err) => Err(err),
        };
        server.abort();
        (result, guest)
    }

    async fn run_with_guest(
        bootstrap_status: tonic::Code,
        safe_managed_volume_sub_path: bool,
        auto_start: bool,
    ) -> (BoxliteResult<GuestInitOutcome>, [usize; 3]) {
        let version = if bootstrap_status == tonic::Code::Unimplemented {
            "0.14.0"
        } else {
            "0.15.0"
        };
        let (result, guest) = run_with_served_guest(
            guest_with_bootstrap(version, safe_managed_volume_sub_path, bootstrap_status),
            bootstrap_for_version_gate(),
            auto_start,
        )
        .await;
        let calls = [
            guest.ping_calls.load(std::sync::atomic::Ordering::SeqCst),
            *guest.guest_init_calls.lock().unwrap(),
            *guest.container_init_calls.lock().unwrap(),
        ];
        (result, calls)
    }

    #[tokio::test]
    async fn dual_stack_requires_both_confirmations_before_container_init() {
        use crate::net::gvproxy::link::PendingLink;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for auto_start in [false, true] {
            for response in ["missing", "stale", "rejected", "confirmed"] {
                let root = tempfile::tempdir().unwrap();
                let socket = root.path().join("link.sock");
                let listener = tokio::net::UnixListener::bind(&socket).unwrap();
                let link = PendingLink::for_test(socket);
                let mut guest = guest_that("0.15.0", true);
                if response != "missing" {
                    let mut proof = link.request();
                    if response == "stale" {
                        proof.challenge = "b".repeat(32)
                    }
                    guest.confirmation = Some(proof);
                }
                let mut bootstrap = bootstrap_for_version_gate();
                bootstrap.link = Some(link);
                let server = tokio::spawn(async move {
                    let (mut conn, _) = listener.accept().await.unwrap();
                    let mut data = [0; 2048];
                    let n = conn.read(&mut data).await.unwrap();
                    let req = std::str::from_utf8(&data[..n]).unwrap();
                    assert!(req.starts_with("POST /network/guest-link "));
                    let status = if response == "confirmed" {
                        "204 No Content"
                    } else {
                        "409 Conflict"
                    };
                    conn.write_all(
                        format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n").as_bytes(),
                    )
                    .await
                    .unwrap();
                });
                let (result, served) = run_with_served_guest(guest, bootstrap, auto_start).await;
                assert_eq!(*served.bootstrap_calls.lock().unwrap(), 0);
                assert_eq!(*served.guest_init_calls.lock().unwrap(), 1);
                assert_eq!(
                    *served.container_init_calls.lock().unwrap(),
                    usize::from(response == "confirmed")
                );
                if matches!(response, "missing" | "stale") {
                    assert!(
                        matches!(result,Err(BoxliteError::Network(ref reason)) if reason.contains("Guest did not confirm"))
                    );
                    server.abort();
                } else {
                    server.await.unwrap();
                    if response == "confirmed" {
                        assert_eq!(result.unwrap().started, auto_start)
                    } else {
                        assert!(matches!(result, Err(BoxliteError::Network(_))))
                    }
                }
            }
        }
    }

    fn bootstrap_for_create_missing_mount() -> GuestBootstrapConfig {
        let mut bootstrap = bootstrap_for_version_gate();
        if let Some(crate::volumes::ContainerMountPayload::ManagedSubDirectory {
            create_missing,
            ..
        }) = bootstrap
            .container
            .mounts
            .first_mut()
            .map(|mount| &mut mount.payload)
        {
            *create_missing = true;
        }
        bootstrap
    }

    #[tokio::test]
    async fn run_guest_init_requires_safe_subpath_capability_before_any_init() {
        let (result, calls) = run_with_guest(tonic::Code::Unimplemented, false, false).await;
        assert!(matches!(result, Err(BoxliteError::Unsupported(_))));
        assert_eq!(calls, [1, 0, 0]);

        let (result, calls) = run_with_guest(tonic::Code::Unimplemented, true, true).await;
        assert!(
            result.unwrap().started,
            "legacy fallback auto-starts init when requested"
        );
        assert_eq!(calls, [1, 1, 1]);
    }

    #[tokio::test]
    async fn bootstrap_uses_inline_capabilities_and_reports_whether_init_started() {
        for auto_start in [false, true] {
            let (result, calls) = run_with_guest(tonic::Code::Ok, true, auto_start).await;
            assert_eq!(result.unwrap().started, auto_start);
            assert_eq!(calls, [0, 0, 0], "Bootstrap must not need separate RPCs");
        }
    }

    #[tokio::test]
    async fn bootstrap_does_not_replay_initialization_on_other_errors() {
        let (result, calls) = run_with_guest(tonic::Code::InvalidArgument, true, true).await;
        assert!(matches!(result, Err(BoxliteError::InvalidArgument(_))));
        assert_eq!(calls, [0, 0, 0]);
    }

    #[tokio::test]
    async fn auto_start_bootstrap_skips_rpc_when_shutdown_already_cancelled() {
        let token = CancellationToken::new();
        token.cancel();
        let guest = guest_that("0.15.0", true);
        let (result, served) =
            run_with_served_guest_token(guest, bootstrap_for_version_gate(), true, token).await;
        assert!(matches!(result, Err(BoxliteError::Stopped(_))));
        assert_eq!(
            (
                *served.bootstrap_calls.lock().unwrap(),
                served.ping_calls.load(std::sync::atomic::Ordering::SeqCst),
                *served.guest_init_calls.lock().unwrap(),
                *served.container_init_calls.lock().unwrap(),
            ),
            (0, 0, 0, 0),
            "cancelled shutdown token must abort before dispatching Bootstrap(auto_start=true)"
        );
    }

    #[tokio::test]
    async fn auto_start_bootstrap_cancels_in_flight_rpc_on_shutdown() {
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let mut guest = guest_that("0.15.0", true);
        guest.bootstrap_gate = Some((Arc::clone(&entered), Arc::clone(&release)));

        let token = CancellationToken::new();
        let cancel = token.clone();
        let waiter = tokio::spawn(async move {
            entered.notified().await;
            cancel.cancel();
        });

        let (result, served) =
            run_with_served_guest_token(guest, bootstrap_for_version_gate(), true, token).await;
        release.notify_waiters();
        waiter.await.unwrap();

        assert!(
            matches!(result, Err(BoxliteError::Stopped(_))),
            "in-flight auto_start Bootstrap must return Stopped on cancellation: {result:?}"
        );
        assert_eq!(*served.bootstrap_calls.lock().unwrap(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn create_missing_mounts_require_the_mount_options_guest_version_before_any_init() {
        let old = guest_with_bootstrap("0.14.0", true, tonic::Code::Unimplemented);
        let (result, served) =
            run_with_served_guest(old, bootstrap_for_create_missing_mount(), false).await;
        assert!(matches!(result, Err(BoxliteError::Unsupported(_))));
        assert_eq!(
            (
                served.ping_calls.load(std::sync::atomic::Ordering::SeqCst),
                *served.guest_init_calls.lock().unwrap(),
                *served.container_init_calls.lock().unwrap()
            ),
            (1, 0, 0)
        );

        let current_legacy = guest_with_bootstrap("0.15.0", true, tonic::Code::Unimplemented);
        let (result, served) =
            run_with_served_guest(current_legacy, bootstrap_for_create_missing_mount(), false)
                .await;
        result.unwrap();
        assert_eq!(
            (
                served.ping_calls.load(std::sync::atomic::Ordering::SeqCst),
                *served.guest_init_calls.lock().unwrap(),
                *served.container_init_calls.lock().unwrap()
            ),
            (1, 1, 1)
        );

        let current_bootstrap = guest_with_bootstrap("0.15.0", true, tonic::Code::Ok);
        let (result, served) = run_with_served_guest(
            current_bootstrap,
            bootstrap_for_create_missing_mount(),
            false,
        )
        .await;
        result.unwrap();
        assert_eq!(
            (
                *served.bootstrap_calls.lock().unwrap(),
                served.ping_calls.load(std::sync::atomic::Ordering::SeqCst),
                *served.guest_init_calls.lock().unwrap(),
                *served.container_init_calls.lock().unwrap()
            ),
            (1, 0, 0, 0)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn only_a_directory_added_at_runtime_needs_a_guest_that_records_mounts() {
        let recorded = |added| crate::volumes::ContainerMount {
            volume_name: "uservol0".to_string(),
            destination: "/data".to_string(),
            read_only: true,
            owner_uid: 0,
            owner_gid: 0,
            payload: crate::volumes::ContainerMountPayload::ManagedSubDirectory {
                sub_path: "team/backend".to_string(),
                create_missing: false,
            },
            record: Some(crate::volumes::MountRecord {
                key: "delivery-1".to_string(),
                added,
            }),
        };
        let mut creation = bootstrap_for_version_gate();
        creation.container.mounts = vec![recorded(false)];
        let mut added = bootstrap_for_version_gate();
        added.container.mounts = vec![recorded(true)];

        // A mount created with the box is delivered without its record, and
        // a pinned subdirectory stays a pinned subdirectory.
        let silent = || {
            let mut guest = guest_that("0.15.0", true);
            guest.records_boot_mounts = false;
            guest
        };
        let (result, served) = run_with_served_guest(silent(), creation, false).await;
        assert!(!result.unwrap().records_boot_mounts);
        assert_eq!(
            (
                *served.bootstrap_calls.lock().unwrap(),
                *served.guest_init_calls.lock().unwrap(),
                *served.container_init_calls.lock().unwrap(),
            ),
            (1, 0, 0)
        );
        assert!(
            served
                .container_mounts
                .lock()
                .unwrap()
                .iter()
                .all(|mount| mount.record_key.is_empty()),
            "a directory created with the box reached the guest as a recorded mount"
        );
        assert_eq!(
            served.container_mounts.lock().unwrap()[0].kind,
            boxlite_shared::BindMountKind::ManagedSubDirectory as i32
        );

        // One added at runtime has no identity without its record.
        let (result, served) = run_with_served_guest(silent(), added, false).await;
        assert!(matches!(result, Err(BoxliteError::Unsupported(_))));
        assert_eq!(
            (
                *served.bootstrap_calls.lock().unwrap(),
                *served.guest_init_calls.lock().unwrap(),
                *served.container_init_calls.lock().unwrap(),
            ),
            (0, 0, 0)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn guest_init_aborts_preconnect_on_cancel_or_prepare_failure() {
        use super::super::guest_connect::tests::test_connect_ctx;
        for cancel in [true, false] {
            let (_dir, ctx, _guard, [_, sock]) = test_connect_ctx(false);
            let session = GuestSession::new(boxlite_shared::BoxTransport::unix(sock.clone()));
            session.preconnect();
            tokio::task::yield_now().await;
            ctx.lock().await.guest_session = Some(session);
            let shutdown_token = CancellationToken::new();
            if cancel {
                shutdown_token.cancel();
            }
            let started = Arc::new(AtomicBool::new(false));
            let task = Box::new(GuestInitTask {
                auto_start: true,
                started,
                shutdown_token,
            });
            assert!(task.run(ctx.clone()).await.is_err());
            let listener = tokio::net::UnixListener::bind(&sock).unwrap();
            let acc =
                tokio::time::timeout(std::time::Duration::from_secs(1), listener.accept()).await;
            assert!(acc.is_err(), "preconnect must stop (cancel={cancel})");
            drop(ctx);
        }
    }

    #[tokio::test]
    async fn warm_skip_guest_init_sets_started_without_rpc_or_db_access() {
        use super::super::guest_connect::tests::test_connect_ctx;

        let (_dir, ctx, _guard, _paths) = test_connect_ctx(false);
        let runtime = {
            let mut guard = ctx.lock().await;
            guard.config.engine_kind = crate::vmm::VmmKind::Native;
            guard.skip_guest_init = true;
            // Leave guest_session and guard.vm unset and box_state empty so any
            // guest RPC, VMM IPC, or DB write would fail or leave a row.
            Arc::clone(&guard.runtime)
        };
        let started = Arc::new(AtomicBool::new(false));
        let task = Box::new(GuestInitTask {
            auto_start: true,
            started: Arc::clone(&started),
            shutdown_token: CancellationToken::new(),
        });

        task.run(ctx).await.expect("warm skip_guest_init succeeds");
        assert!(started.load(Ordering::Relaxed));
        let rows: i64 = runtime
            .box_manager
            .db()
            .conn()
            .query_row("SELECT COUNT(*) FROM box_state", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 0);

        // When runtime logs are armed on warm boot, connect task must have provided a guest_session.
        let (tx, _rx) = crate::litebox::logs::channel();
        let (_dir2, ctx2, _guard2, _paths2) = test_connect_ctx(false);
        {
            let mut guard = ctx2.lock().await;
            guard.config.engine_kind = crate::vmm::VmmKind::Native;
            guard.skip_guest_init = true;
            guard.logs = Some(tx);
        }
        let task2 = Box::new(GuestInitTask {
            auto_start: true,
            started: Arc::new(AtomicBool::new(false)),
            shutdown_token: CancellationToken::new(),
        });
        let err = task2
            .run(ctx2)
            .await
            .expect_err("open logs require guest_session");
        assert!(err.to_string().contains("connect task must run first"));
    }

    #[test]
    fn container_resources_always_use_boot_memory_mib() {
        let mut opts = BoxOptions {
            memory_mib: Some(512),
            ..Default::default()
        };
        opts.advanced.vmm = Some(crate::vmm::VmmKind::Native);
        assert_eq!(
            container_resources(&opts).unwrap().memory_limit_bytes,
            512 * 1024 * 1024
        );

        opts.memory_mib = None;
        assert_eq!(
            container_resources(&opts).unwrap().memory_limit_bytes,
            i64::from(DEFAULT_MEMORY_MIB) << 20
        );
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn memory_restore_runs_before_bootstrap_and_failure_blocks_bootstrap() {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(
            crate::runtime::options::BoxliteOptions {
                home_dir: home.path().to_path_buf(),
                image_registries: vec![],
                ..Default::default()
            },
        )
        .unwrap();
        let id = crate::runtime::id::BoxIDMint::mint();
        let layout = runtime.layout.box_layout(id.as_str(), false).unwrap();
        layout.prepare().unwrap();
        let (child, vm) =
            crate::vmm::controller::stand_in_shim(&layout, &id, crate::vmm::VmmKind::Native);
        let _shim = crate::litebox::box_impl::ChildGuard(child);
        std::fs::remove_file(layout.pid_file_path()).unwrap();
        let config = crate::litebox::config::BoxConfig {
            id,
            name: None,
            created_at: chrono::Utc::now(),
            container: crate::litebox::config::ContainerRuntimeConfig {
                id: crate::runtime::types::ContainerID::new(),
            },
            options: BoxOptions {
                memory_mib: Some(512),
                ..Default::default()
            },
            engine_kind: crate::vmm::VmmKind::Native,
            box_home: layout.root().to_path_buf(),
        };

        let mut bootstrap = bootstrap_for_version_gate();
        bootstrap.memory = Some(MemoryBootstrap {
            runtime: Arc::clone(&runtime),
            config,
            layout,
            vm,
        });

        let (result, served) = run_with_served_guest(
            guest_with_bootstrap("0.15.0", true, tonic::Code::Ok),
            bootstrap,
            false,
        )
        .await;
        assert!(matches!(result, Err(BoxliteError::InvalidState(_))));
        assert_eq!(*served.bootstrap_calls.lock().unwrap(), 0);
    }
}

#[cfg(test)]
#[path = "tests/guest_init_bootstrap.rs"]
mod bootstrap_tests;

#[cfg(test)]
#[path = "tests/guest_init_concurrent.rs"]
mod concurrent_tests;
