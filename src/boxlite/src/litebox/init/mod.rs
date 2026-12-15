//! Box initialization orchestration.
//!
//! ## Architecture
//!
//! Initialization is table-driven with different execution plans based on BoxStatus:
//!
//! ```text
//! Starting (new box):
//!   1. Filesystem           (create layout)
//!   2. BootAssets       ─┬─  (stage custom kernel/initramfs)
//!      ContainerRootfs  ├─  (pull image, create COW disk)
//!      GuestRootfs      ─┘  (prepare guest, create COW disk)
//!   3. VmmSpawn             (build config + spawn VM)
//!   4. GuestConnect         (wait for guest ready)
//!   5. GuestInit       ─┬─   (initialize container)
//!      PortPublish     ─┘    (publish host ports)
//!
//! Stopped (restart):
//!   1. Filesystem           (load existing layout)
//!   2. BootAssets       ─┬─  (reuse box-scoped boot assets)
//!      ContainerRootfs  ├─  (reuse existing COW disk - preserves user data)
//!      GuestRootfs      ─┘  (reuse existing COW disk)
//!   3. VmmSpawn             (build config + spawn NEW VM)
//!   4. GuestConnect         (wait for guest ready)
//!   5. GuestInit       ─┬─   (re-initialize container in new VM)
//!      PortPublish     ─┘    (republish host ports)
//!
//! Running (reattach):
//!   1. VmmAttach            (attach to running VM)
//!   2. GuestConnect         (reconnect to guest)
//!   3. PortPublish          (reconcile publication after a core crash)
//! ```
//!
//! `CleanupGuard` cleans up failed starts; reconnect failures leave the live VM intact.

pub(crate) mod rootfs_binder;
mod tasks;
mod types;

pub(crate) use crate::litebox::box_impl::LiveState;
pub use rootfs_binder::ContainerStartOptions;

/// What a completed build hands back.
///
/// Retains `guard` (with the VMM handler still inside) until the caller finishes
/// post-build persistence and calls [`Self::disarm_into_live_state`]. On a
/// fresh start or restart, any failure or early drop before that point drops
/// the armed guard and stops the VM (including detached shims whose workload
/// Bootstrap already started). Runtime shutdown aborts non-detached
/// `auto_start` builds; detached builds complete persistence so
/// `runtime.get()` can reattach later. On adoption of a `Running` box, `guard` is already
/// disarmed so dropping `BuiltBox` leaves the live VM untouched.
pub(crate) struct BuiltBox {
    guard: types::CleanupGuard,
    guest_session: crate::portal::GuestSession,
    network: Option<Box<dyn crate::net::NetworkBackend>>,
    published_ports: Option<crate::litebox::ports::LivePublishedPorts>,
    metrics: BoxMetricsStorage,
    container_disk: crate::disk::Disk,
    guest_disk: Option<crate::disk::Disk>,
    #[cfg(target_os = "linux")]
    bind_mount: Option<crate::fs::BindMountHandle>,
    /// Whether Bootstrap also ran the container's init.
    pub(crate) container_started: bool,
    /// Present when this build made a new disk from a registry image; see
    /// [`crate::litebox::state::BoxState::resolved_image`].
    pub(crate) resolved_image: Option<crate::images::ResolvedImage>,
    /// The directory mounts a new VM confirmed at start.
    pub(crate) mounts: std::collections::BTreeMap<String, crate::litebox::mounts::MountProgress>,
}

impl BuiltBox {
    pub(crate) fn from_context(
        ctx: &mut types::InitPipelineContext,
        status: BoxStatus,
        metrics: BoxMetricsStorage,
        container_started: bool,
    ) -> BoxliteResult<Self> {
        if ctx.guard.handler_pid().is_none() {
            return Err(BoxliteError::Internal("handler was not set".into()));
        }

        // Get guest_session from GuestConnectTask
        let guest_session = ctx
            .guest_session
            .take()
            .ok_or_else(|| BoxliteError::Internal("guest_connect task must run first".into()))?;

        // Get disks from context (for Running, create disk reference directly)
        let (container_disk, guest_disk) = if status == BoxStatus::Running {
            // Reattach: create disk reference to existing qcow2
            use crate::disk::DiskFormat;
            use crate::disk::constants::filenames;
            let disk = crate::disk::Disk::new(
                ctx.config.box_home.join(filenames::CONTAINER_DISK),
                DiskFormat::Qcow2,
                true,
            );
            (disk, None)
        } else {
            // Starting/Stopped: get disks from rootfs tasks
            let container_disk = ctx
                .container_disk
                .take()
                .ok_or_else(|| BoxliteError::Internal("rootfs task must run first".into()))?;
            (container_disk, ctx.guest_disk.take())
        };

        #[cfg(target_os = "linux")]
        let bind_mount = ctx.bind_mount.take();

        // Own the box's one network backend beside guest_session — created by
        // vmm_spawn (which also used it to produce the wire spec) or, on the
        // reattach path, by vmm_attach; both thread it here for runtime control.
        let network = ctx.network_backend.take();
        let published_ports = ctx.published_ports.take();

        // Transfer the guard (with handler still inside) out of context only
        // after all fallible extractions succeed, replacing ctx.guard with a
        // disarmed placeholder.
        let mut placeholder = types::CleanupGuard::new(ctx.runtime.clone(), ctx.config.id.clone());
        placeholder.disarm();
        let guard = std::mem::replace(&mut ctx.guard, placeholder);

        Ok(Self {
            guard,
            guest_session,
            network,
            published_ports,
            metrics,
            container_disk,
            guest_disk,
            #[cfg(target_os = "linux")]
            bind_mount,
            container_started,
            resolved_image: ctx.resolved_image.take(),
            mounts: std::mem::take(&mut ctx.confirmed),
        })
    }

    pub(crate) fn set_last_error(&mut self, err: &BoxliteError) {
        self.guard.set_last_error(err);
    }

    pub(crate) fn disarm_into_live_state(mut self) -> LiveState {
        let handler = self
            .guard
            .handler()
            .expect("BuiltBox holds handler until disarm");
        self.guard.disarm();
        LiveState::new(
            handler,
            self.guest_session,
            self.network,
            self.published_ports,
            self.metrics,
            self.container_disk,
            self.guest_disk,
            #[cfg(target_os = "linux")]
            self.bind_mount,
        )
    }
}

/// Stage 1 VM state held across the `VmReady` pause until Stage 2
/// (`start_container`) or `stop()`.
#[allow(dead_code, reason = "wired to LiteBox/BoxImpl in PR4")]
pub(crate) struct PreparedVm {
    pub(crate) handler: crate::vmm::controller::SharedVmmHandler,
    pub(crate) guest_session: crate::portal::GuestSession,
    pub(crate) network_backend: Option<Box<dyn crate::net::NetworkBackend>>,
    pub(crate) stage1_outbound_revision: Option<crate::net::OutboundRevision>,
    pub(crate) layout: crate::runtime::layout::BoxFilesystemLayout,
    pub(crate) volume_mgr: crate::volumes::GuestVolumeManager,
    pub(crate) rootfs_init: Option<crate::portal::interfaces::ContainerRootfsInitConfig>,
    pub(crate) container_mounts: Vec<crate::volumes::ContainerMount>,
    pub(crate) confirmed: std::collections::BTreeMap<String, crate::litebox::mounts::MountProgress>,
    pub(crate) ca_cert_pem: Option<String>,
    pub(crate) prepared_rootfs: rootfs_binder::PreparedRootfs,
    pub(crate) guest_disk: Option<crate::disk::Disk>,
    #[cfg(target_os = "linux")]
    pub(crate) bind_mount: Option<crate::fs::BindMountHandle>,
    pub(crate) metrics: BoxMetricsStorage,
    pub(crate) reuse_rootfs: bool,
    pub(crate) never_started: bool,
}

/// What Stage 1 (`BoxBuilder::boot_vm`) hands back.
///
/// Retains the armed `CleanupGuard` until the caller finishes persisting
/// `BoxStatus::VmReady` and calls [`Self::disarm_into_prepared_vm`].
#[allow(dead_code, reason = "wired to LiteBox/BoxImpl in PR4")]
pub(crate) struct BuiltVm {
    guard: types::CleanupGuard,
    prepared: PreparedVm,
}

#[allow(dead_code, reason = "wired to LiteBox/BoxImpl in PR4")]
impl BuiltVm {
    fn from_context(
        ctx: &mut types::InitPipelineContext,
        metrics: BoxMetricsStorage,
    ) -> BoxliteResult<Self> {
        let handler = ctx
            .guard
            .handler()
            .ok_or_else(|| BoxliteError::Internal("handler was not set".into()))?;
        let guest_session = ctx
            .guest_session
            .take()
            .ok_or_else(|| BoxliteError::Internal("guest_connect task must run first".into()))?;
        let layout = ctx
            .layout
            .take()
            .ok_or_else(|| BoxliteError::Internal("filesystem task must run first".into()))?;
        let volume_mgr = ctx
            .volume_mgr
            .take()
            .ok_or_else(|| BoxliteError::Internal("vmm_spawn task must run first".into()))?;
        let container_mounts = ctx
            .container_mounts
            .take()
            .ok_or_else(|| BoxliteError::Internal("vmm_spawn task must run first".into()))?;
        let mut prepared_rootfs = ctx
            .prepared_rootfs
            .take()
            .ok_or_else(|| BoxliteError::Internal("rootfs task must run first".into()))?;
        if prepared_rootfs.disk.is_none() {
            prepared_rootfs.disk = ctx.container_disk.take();
        }
        let guest_disk = ctx.guest_disk.take();
        #[cfg(target_os = "linux")]
        let bind_mount = ctx.bind_mount.take();
        let network_backend = ctx.network_backend.take();
        let stage1_outbound_revision = ctx.stage1_outbound_revision.take();
        let rootfs_init = ctx.rootfs_init.take();
        let confirmed = std::mem::take(&mut ctx.confirmed);
        let ca_cert_pem = ctx.ca_cert_pem.take();
        let reuse_rootfs = ctx.reuse_rootfs;
        let never_started = ctx.never_started;

        // Transfer the armed guard out of context only after all fallible
        // extractions succeed, replacing ctx.guard with a disarmed placeholder.
        let mut placeholder = types::CleanupGuard::new(ctx.runtime.clone(), ctx.config.id.clone());
        placeholder.disarm();
        let guard = std::mem::replace(&mut ctx.guard, placeholder);

        Ok(Self {
            guard,
            prepared: PreparedVm {
                handler,
                guest_session,
                network_backend,
                stage1_outbound_revision,
                layout,
                volume_mgr,
                rootfs_init,
                container_mounts,
                confirmed,
                ca_cert_pem,
                prepared_rootfs,
                guest_disk,
                #[cfg(target_os = "linux")]
                bind_mount,
                metrics,
                reuse_rootfs,
                never_started,
            },
        })
    }

    pub(crate) fn resolved_image(&self) -> Option<&crate::images::ResolvedImage> {
        self.prepared.prepared_rootfs.resolved_image.as_ref()
    }

    pub(crate) fn set_last_error(&mut self, err: &BoxliteError) {
        self.guard.set_last_error(err);
    }

    pub(crate) fn disarm_into_prepared_vm(mut self) -> PreparedVm {
        self.guard.disarm();
        self.prepared
    }
}

/// Failure classification for Stage 2 (`BoxBuilder::start_container`).
#[allow(dead_code, reason = "wired to LiteBox/BoxImpl in PR4")]
pub(crate) enum Stage2Failure {
    /// Phase A failure: occurred before any guest RPC or outbound/port mutation.
    /// The live VM is untouched and remains in `VmReady` with its `PreparedVm`
    /// still stored in the caller's slot so the caller can retry `start_container()`
    /// or call `stop()`.
    PreGuest { error: BoxliteError },
    /// Phase B failure: occurred after outbound activation or guest interaction.
    /// The Stage 2 `CleanupGuard` has stopped the VM and persisted `Failed`.
    Destroyed { error: BoxliteError },
}

use crate::litebox::BoxStatus;
use crate::litebox::config::BoxConfig;
use crate::metrics::BoxMetricsStorage;
use crate::pipeline::{
    BoxedTask, ExecutionPlan, PipelineBuilder, PipelineExecutor, PipelineMetrics, Stage,
};
use crate::runtime::rt_impl::SharedRuntimeImpl;
use crate::runtime::types::BoxState;
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

pub(crate) use tasks::PortPublishTask;
use tasks::{
    BootAssetsTask, FilesystemTask, GuestConnectTask, GuestRootfsTask, InitCtx, VmmAttachTask,
};
pub(super) use tasks::{ContainerRootfsTask, GuestInitTask, VmmSpawnTask};
pub(crate) use types::InitPipelineContext;
#[cfg(test)]
pub(super) use types::PreparedBootAssets;

// ============================================================================
// EXECUTION PLAN
// ============================================================================

/// Get execution plan based on BoxStatus.
///
/// Returns Err for states that aren't valid init entry points
/// (e.g. Unknown from a corrupted DB row, or future variants). Callers
/// should treat this as a user-facing precondition error.
fn get_execution_plan(
    status: BoxStatus,
    guest_init: GuestInitTask,
) -> BoxliteResult<ExecutionPlan<InitCtx>> {
    let stages: Vec<Stage<BoxedTask<InitCtx>>> = match status {
        BoxStatus::Configured => vec![
            // First start: Full pipeline
            // Phase 1: Setup filesystem layout first
            Stage::sequential(vec![Box::new(FilesystemTask)]),
            // Phase 2: Prepare independent boot and rootfs inputs after the
            // filesystem task has established their box-scoped destinations.
            Stage::parallel(vec![
                Box::new(BootAssetsTask),
                Box::new(ContainerRootfsTask),
                Box::new(GuestRootfsTask),
            ]),
            // Phase 3: Build config and spawn VM
            Stage::sequential(vec![Box::new(VmmSpawnTask {
                silent_outbound: false,
            })]),
            Stage::sequential(vec![Box::new(GuestConnectTask)]),
            Stage::parallel(vec![Box::new(guest_init), Box::new(PortPublishTask)]),
        ],
        // Stopped and Failed both run the restart pipeline. A Failed box
        // has its rootfs preserved (per BoxStatus::Failed doc) and is
        // retryable per BoxStatus::can_start.
        BoxStatus::Stopped | BoxStatus::Failed => vec![
            // Restart: Same flow but rootfs tasks reuse existing COW disks
            // (preserves user modifications from previous run)
            Stage::sequential(vec![Box::new(FilesystemTask)]),
            Stage::parallel(vec![
                Box::new(BootAssetsTask),
                Box::new(ContainerRootfsTask),
                Box::new(GuestRootfsTask),
            ]),
            Stage::sequential(vec![Box::new(VmmSpawnTask {
                silent_outbound: false,
            })]),
            Stage::sequential(vec![Box::new(GuestConnectTask)]),
            // GuestInit must run - new VM process has fresh guest daemon
            Stage::parallel(vec![Box::new(guest_init), Box::new(PortPublishTask)]),
        ],
        BoxStatus::Running => vec![
            // Reattach: vmm_attach gates on ProcessIdentity AND surfaces
            // any crash via exit_file, then connect to guest and reconcile
            // any publication interrupted by a prior core-process crash.
            Stage::sequential(vec![Box::new(VmmAttachTask)]),
            Stage::sequential(vec![Box::new(GuestConnectTask)]),
            Stage::sequential(vec![Box::new(PortPublishTask)]),
        ],
        other => {
            return Err(BoxliteError::InvalidState(format!(
                "Cannot initialize box in {other} state"
            )));
        }
    };

    Ok(ExecutionPlan::new(stages))
}

/// Stage 1 execution plan: boot the VM up to guest-ready (`VmReady`) with
/// outbound traffic silenced and without initializing the container.
#[allow(dead_code, reason = "wired to LiteBox/BoxImpl in PR4")]
fn get_vm_boot_plan(status: BoxStatus) -> BoxliteResult<ExecutionPlan<InitCtx>> {
    let stages: Vec<Stage<BoxedTask<InitCtx>>> = match status {
        BoxStatus::Configured | BoxStatus::Stopped | BoxStatus::Failed => vec![
            Stage::sequential(vec![Box::new(FilesystemTask)]),
            Stage::parallel(vec![
                Box::new(BootAssetsTask),
                Box::new(ContainerRootfsTask),
                Box::new(GuestRootfsTask),
            ]),
            Stage::sequential(vec![Box::new(VmmSpawnTask {
                silent_outbound: true,
            })]),
            Stage::sequential(vec![Box::new(GuestConnectTask)]),
        ],
        other => {
            return Err(BoxliteError::InvalidState(format!(
                "Cannot boot VM in {other} state"
            )));
        }
    };

    Ok(ExecutionPlan::new(stages))
}

/// Stage 2 execution plan: initialize the container in an already-booted VM
/// and publish host ports in parallel.
#[allow(dead_code, reason = "wired to LiteBox/BoxImpl in PR4")]
fn get_container_start_plan(guest_init: GuestInitTask) -> ExecutionPlan<InitCtx> {
    ExecutionPlan::new(vec![Stage::parallel(vec![
        Box::new(guest_init),
        Box::new(PortPublishTask),
    ])])
}

fn box_metrics_from_pipeline(pipeline_metrics: &PipelineMetrics) -> BoxMetricsStorage {
    let mut metrics = BoxMetricsStorage::new();

    if let Some(duration_ms) = pipeline_metrics.task_duration_ms("filesystem_setup") {
        metrics.set_stage_filesystem_setup(duration_ms);
    }
    if let Some(duration_ms) = pipeline_metrics.task_duration_ms("container_rootfs_prep") {
        metrics.set_stage_image_prepare(duration_ms);
    }
    if let Some(duration_ms) = pipeline_metrics.task_duration_ms("guest_rootfs_init") {
        metrics.set_stage_guest_rootfs(duration_ms);
    }
    if let Some(duration_ms) = pipeline_metrics.task_duration_ms("vmm_spawn") {
        metrics.set_stage_box_spawn(duration_ms);
    }
    if let Some(duration_ms) = pipeline_metrics.task_duration_ms("vmm_attach") {
        metrics.set_stage_box_spawn(duration_ms);
    } else if let Some(duration_ms) = pipeline_metrics.task_duration_ms("guest_connect") {
        metrics.set_guest_boot_duration(duration_ms);
    }
    if let Some(duration_ms) = pipeline_metrics.task_duration_ms("guest_init") {
        metrics.set_stage_container_init(duration_ms);
    }

    metrics
}

/// Builds and initializes box components.
///
/// # Example
///
/// ```ignore
/// let inner = BoxBuilder::new(runtime, config, state, None)?
///     .build(false, CancellationToken::new())
///     .await?;
/// ```
pub(crate) struct BoxBuilder {
    runtime: SharedRuntimeImpl,
    config: BoxConfig,
    state: BoxState,
    box_state: Option<Arc<parking_lot::RwLock<BoxState>>>,
}

fn validate_persisted_options(
    features: &crate::experimental::ExperimentalFeatures,
    options: &crate::BoxOptions,
) -> BoxliteResult<()> {
    features.require_for_options(options)?;
    options.sanitize_persisted()
}

impl BoxBuilder {
    /// Create a new builder from config and state.
    ///
    /// The state determines initialization mode:
    /// - `Starting`: normal init (pull image or use rootfs path)
    /// - `Stopped`: restart (reuse existing rootfs at box_home/rootfs)
    ///
    /// # Arguments
    ///
    /// * `runtime` - Runtime providing resources (layout, guest_rootfs, etc.)
    /// * `config` - Box configuration with any saved disk target applied
    /// * `state` - Current box state (determines init mode)
    /// * `box_state` - Optional cached box state synced when `CleanupGuard` drops on failure
    pub(crate) fn new(
        runtime: SharedRuntimeImpl,
        config: BoxConfig,
        state: BoxState,
        box_state: Option<Arc<parking_lot::RwLock<BoxState>>>,
    ) -> BoxliteResult<Self> {
        // External source paths were validated at create time. Persisted boxes
        // validate only their stored shape here; the boot-assets task reopens a
        // source only when no complete box-scoped generation exists.
        let options = &config.options;
        validate_persisted_options(&runtime.experimental_features, options)?;

        Ok(Self {
            runtime,
            config,
            state,
            box_state,
        })
    }

    /// Prepare the initialization pipeline context from persisted config and state.
    pub(super) fn prepare_context(self) -> BoxliteResult<(BoxStatus, InitPipelineContext)> {
        let BoxBuilder {
            runtime,
            mut config,
            state,
            box_state,
        } = self;

        let status = state.status;
        let reuse_rootfs = status == BoxStatus::Stopped
            || (status == BoxStatus::Failed
                && runtime
                    .layout
                    .box_layout(config.id.as_str(), config.options.advanced.isolate_mounts)?
                    .disk_path()
                    .exists());
        let skip_guest_wait = status == BoxStatus::Running;
        // A new VM boots under the effective directory declarations. They are
        // read here, under the lifecycle admission of this start, and every
        // task of the pipeline then sees the same options.
        let declared =
            if status != BoxStatus::Running && config.engine_kind == crate::vmm::VmmKind::Native {
                let declared = runtime.box_manager.store().mounts(config.id.as_str())?;
                declared.apply_to_boot(&mut config.options)?;
                Some(declared)
            } else {
                None
            };

        let mut ctx = InitPipelineContext::new(
            config,
            runtime.clone(),
            reuse_rootfs,
            skip_guest_wait,
            state.resolved_image.clone(),
        );
        ctx.never_started = state.started_at.is_none();
        ctx.declared = declared;
        if let Some(box_state) = box_state {
            ctx.guard.set_box_state(box_state);
        }
        if status == BoxStatus::Running {
            // Adoption borrows an existing VM; a reconnect failure must not stop it
            // or replace its Running state with an initialization failure.
            ctx.guard.disarm();
        }
        ctx.outbound_policy = state.outbound_policy.clone();
        if status != BoxStatus::Running {
            ctx.outbound_revision = Some(
                runtime
                    .box_manager
                    .outbound_control(&ctx.config.id)?
                    .map_or_else(crate::net::OutboundRevision::initial, |control| {
                        control.revision
                    }),
            );
        }
        Ok((status, ctx))
    }

    /// Build and initialize LiveState.
    ///
    /// Failed starts clean up automatically. Reattaching to a Running box leaves
    /// its VM and persisted state intact if reconnecting fails. The caller must
    /// disarm the returned guard after a successful start and DB persist.
    pub(crate) async fn build(
        self,
        auto_start: bool,
        shutdown_token: CancellationToken,
    ) -> BoxliteResult<BuiltBox> {
        use std::time::Instant;

        // Reject invalid entry states (including VmReady) before prepare_context()
        // creates an armed CleanupGuard so a rejected call can never mark a live
        // VmReady box as Failed or clear its PID.
        if !matches!(
            self.state.status,
            BoxStatus::Configured | BoxStatus::Stopped | BoxStatus::Failed | BoxStatus::Running
        ) {
            return Err(BoxliteError::InvalidState(format!(
                "Cannot initialize box in {} state",
                self.state.status
            )));
        }

        // Reattach must remain available to stop a legacy shim. Only a new VM
        // consumes stored headers to build its proxy configuration.
        if self.state.status != BoxStatus::Running {
            self.config.options.validate_secret_headers()?;
        }

        let total_start = Instant::now();

        // Guest init and host port publication run in parallel. With ports,
        // leave init staged until the pipeline has finished publishing them.
        let auto_start = auto_start && self.config.options.ports.is_empty();
        if self.state.status != BoxStatus::Running && auto_start && shutdown_token.is_cancelled() {
            return Err(BoxliteError::Stopped(format!(
                "Container start cancelled for box {}",
                self.config.id
            )));
        }

        let (status, ctx) = self.prepare_context()?;
        let ctx = Arc::new(Mutex::new(ctx));
        let ctx_for_cleanup = Arc::clone(&ctx);

        // New and restarted VMs stay guarded through the caller's DB persist.
        // Capture initialization errors so cleanup preserves their cause.
        let inner = async move {
            let started = Arc::new(AtomicBool::new(false));
            let plan = get_execution_plan(
                status,
                GuestInitTask {
                    auto_start,
                    started: Arc::clone(&started),
                    shutdown_token,
                },
            )?;
            let pipeline = PipelineBuilder::from_plan(plan);
            let pipeline_metrics = PipelineExecutor::execute(pipeline, Arc::clone(&ctx)).await?;

            let mut ctx = ctx.lock().await;
            let total_create_duration_ms = total_start.elapsed().as_millis();

            let mut metrics = box_metrics_from_pipeline(&pipeline_metrics);
            metrics.set_total_create_duration(total_create_duration_ms);

            metrics.log_init_stages();

            // Start guards remain armed (with handler ownership) through the
            // caller's DB persist; the Running adoption guard was disarmed
            // before pipeline work.
            BuiltBox::from_context(&mut ctx, status, metrics, started.load(Ordering::Relaxed))
        };

        match inner.await {
            Ok(parts) => Ok(parts),
            Err(e) => {
                // Armed start guards persist the initialization failure cause.
                ctx_for_cleanup.lock().await.guard.set_last_error(&e);
                Err(e)
            }
        }
    }

    /// Stage 1: boot the VM to guest-ready (`VmReady`) with outbound traffic
    /// silenced and without running `GuestInitTask` or `PortPublishTask`.
    ///
    /// The returned [`BuiltVm`] keeps its `CleanupGuard` armed until the caller
    /// persists `VmReady` and calls [`BuiltVm::disarm_into_prepared_vm`].
    #[allow(dead_code, reason = "wired to LiteBox/BoxImpl in PR4")]
    pub(crate) async fn boot_vm(self, shutdown_token: CancellationToken) -> BoxliteResult<BuiltVm> {
        use std::time::Instant;

        if !matches!(
            self.state.status,
            BoxStatus::Configured | BoxStatus::Stopped | BoxStatus::Failed
        ) {
            return Err(BoxliteError::InvalidState(format!(
                "Cannot boot VM in {} state",
                self.state.status
            )));
        }

        self.config.options.validate_secret_headers()?;
        if shutdown_token.is_cancelled() {
            return Err(BoxliteError::Stopped(format!(
                "VM boot cancelled for box {}",
                self.config.id
            )));
        }

        let total_start = Instant::now();
        let (status, mut ctx) = self.prepare_context()?;
        ctx.silent_outbound = true;

        let ctx = Arc::new(Mutex::new(ctx));
        let ctx_for_cleanup = Arc::clone(&ctx);

        let inner = async move {
            let plan = get_vm_boot_plan(status)?;
            let pipeline = PipelineBuilder::from_plan(plan);
            let pipeline_metrics = PipelineExecutor::execute(pipeline, Arc::clone(&ctx)).await?;

            let mut ctx = ctx.lock().await;
            let mut metrics = box_metrics_from_pipeline(&pipeline_metrics);
            metrics.set_total_create_duration(total_start.elapsed().as_millis());
            BuiltVm::from_context(&mut ctx, metrics)
        };

        match inner.await {
            Ok(built_vm) => Ok(built_vm),
            Err(e) => {
                ctx_for_cleanup.lock().await.guard.set_last_error(&e);
                Err(e)
            }
        }
    }

    /// Stage 2: bind rootfs, activate outbound network via CAS, and run
    /// `GuestInitTask` + `PortPublishTask` against an already-booted [`PreparedVm`].
    ///
    /// Phase A (`bind_rootfs` and synchronous outbound request construction)
    /// borrows `prepared_slot` in place so cancelling or failing before outbound
    /// CAS never drops `PreparedVm`. Right before `replace_outbound_snapshot().await`,
    /// ownership is moved out of `prepared_slot` and `CleanupGuard` is armed so
    /// a cancellation or transport/ambiguous CAS error destroys the VM instead of
    /// leaving an unknown outbound state in `prepared_slot`. Only an explicit
    /// `PreconditionFailed` disarms `CleanupGuard` and restores `PreparedVm` into
    /// `prepared_slot`, returning [`Stage2Failure::PreGuest`] with `VmReady`
    /// intact. Failures after that point stop the VM, persist `Failed`, and
    /// return [`Stage2Failure::Destroyed`].
    #[allow(dead_code, reason = "wired to LiteBox/BoxImpl in PR4")]
    pub(crate) async fn start_container(
        self,
        prepared_slot: &mut Option<PreparedVm>,
        options: Option<ContainerStartOptions>,
        auto_start: bool,
        shutdown_token: CancellationToken,
    ) -> Result<BuiltBox, Stage2Failure> {
        use crate::net::{
            OutboundReplaceOutcome, OutboundReplacement, OutboundRevision, OutboundSnapshot,
        };
        use crate::runtime::options::{NetworkMode, OutboundNetworkConfig};
        use rootfs_binder::BindRootfsRequest;
        use std::time::Instant;

        let auto_start = auto_start && self.config.options.ports.is_empty();
        if auto_start && shutdown_token.is_cancelled() {
            return Err(Stage2Failure::PreGuest {
                error: BoxliteError::Stopped(format!(
                    "Container start cancelled for box {}",
                    self.config.id
                )),
            });
        }

        // --- Phase A: host-only validation & outbound CAS request construction ---
        let (bound, pending_outbound) = {
            let prepared = prepared_slot
                .as_ref()
                .ok_or_else(|| Stage2Failure::PreGuest {
                    error: BoxliteError::InvalidState(format!(
                        "Box {} is missing PreparedVm during Stage 2",
                        self.config.id
                    )),
                })?;

            let bind_req = BindRootfsRequest {
                runtime: &self.runtime,
                box_options: &self.config.options,
                start_options: options.as_ref(),
                prepared: &prepared.prepared_rootfs,
                rootfs_init: prepared.rootfs_init.as_ref(),
            };
            let bound = self
                .runtime
                .rootfs_binder
                .bind_rootfs(&bind_req)
                .await
                .map_err(|error| Stage2Failure::PreGuest { error })?;

            let pending_outbound = if prepared.network_backend.is_some() {
                let target_policy =
                    self.state.outbound_policy.clone().unwrap_or_else(|| {
                        OutboundNetworkConfig::from(&self.config.options.network)
                    });

                if target_policy.mode == NetworkMode::Enabled {
                    let expected_rev = prepared
                        .stage1_outbound_revision
                        .clone()
                        .unwrap_or_else(OutboundRevision::initial);
                    let candidate = OutboundSnapshot {
                        policy: target_policy,
                        revision: OutboundRevision::fresh(),
                    };
                    let replacement = OutboundReplacement::new(expected_rev, candidate.clone())
                        .map_err(|error| Stage2Failure::PreGuest { error })?;
                    Some((replacement, candidate))
                } else {
                    None
                }
            } else {
                None
            };

            (bound, pending_outbound)
        };

        // --- Outbound CAS & Phase B: take PreparedVm and arm CleanupGuard before .await ---
        // Move PreparedVm out of prepared_slot and arm CleanupGuard before
        // replace_outbound_snapshot().await so cancellation or transport errors
        // never leave a VM with unknown outbound state in prepared_slot.
        let mut prepared = prepared_slot
            .take()
            .ok_or_else(|| Stage2Failure::PreGuest {
                error: BoxliteError::InvalidState(format!(
                    "Box {} is missing PreparedVm when entering Stage 2 Phase B",
                    self.config.id
                )),
            })?;
        let mut guard = types::CleanupGuard::new(self.runtime.clone(), self.config.id.clone());
        guard.set_layout(prepared.layout.clone());
        guard.set_shared_handler(Arc::clone(&prepared.handler));
        if let Some(ref box_state) = self.box_state {
            guard.set_box_state(Arc::clone(box_state));
        }
        guard.set_resolved_image(bound.resolved_image.clone());

        let mut activated_outbound: Option<OutboundSnapshot> = None;
        if let Some((replacement, candidate)) = pending_outbound
            && let Some(network_backend) = prepared.network_backend.as_ref()
        {
            match network_backend
                .replace_outbound_snapshot(&replacement)
                .await
            {
                Ok(OutboundReplaceOutcome::Applied) => {
                    activated_outbound = Some(candidate);
                }
                Ok(OutboundReplaceOutcome::PreconditionFailed) => {
                    // Outbound was not mutated; disarm guard and return PreparedVm intact.
                    guard.disarm();
                    *prepared_slot = Some(prepared);
                    return Err(Stage2Failure::PreGuest {
                        error: BoxliteError::InvalidState(format!(
                            "Outbound precondition failed while activating box {}",
                            self.config.id
                        )),
                    });
                }
                Err(error) => {
                    // Transport/ambiguous CAS error: outbound state is uncertain,
                    // so destroy the VM via the armed CleanupGuard rather than reusing it.
                    guard.set_last_error(&error);
                    drop(guard);
                    return Err(Stage2Failure::Destroyed { error });
                }
            }
        }

        let stage2_start = Instant::now();
        let runtime = self.runtime;
        let box_id = self.config.id.clone();
        let box_state_for_outbound = self.box_state.clone();

        let mut ctx = InitPipelineContext::new(
            self.config,
            runtime.clone(),
            prepared.reuse_rootfs,
            false,
            self.state.resolved_image,
        );
        ctx.never_started = prepared.never_started;
        ctx.guard.disarm();
        ctx.guard = guard;
        ctx.layout = Some(prepared.layout);
        ctx.guest_session = Some(prepared.guest_session);
        ctx.network_backend = prepared.network_backend;
        ctx.volume_mgr = Some(prepared.volume_mgr);
        ctx.rootfs_init = Some(bound.rootfs_init);
        ctx.container_mounts = Some(prepared.container_mounts);
        ctx.confirmed = prepared.confirmed;
        ctx.ca_cert_pem = prepared.ca_cert_pem;
        ctx.container_image_config = Some(bound.container_image_config);
        ctx.container_disk = bound
            .newly_attached_disk
            .or_else(|| prepared.prepared_rootfs.disk.take());
        ctx.guest_disk = prepared.guest_disk;
        #[cfg(target_os = "linux")]
        {
            ctx.bind_mount = prepared.bind_mount;
        }
        ctx.resolved_image = bound.resolved_image;

        let mut stage1_metrics = prepared.metrics;
        let ctx = Arc::new(Mutex::new(ctx));
        let ctx_for_cleanup = Arc::clone(&ctx);

        let inner = async move {
            if let Some(snapshot) = activated_outbound {
                let control = crate::litebox::box_impl::outbound::OutboundControl::settled(
                    snapshot.revision.clone(),
                );
                runtime
                    .box_manager
                    .save_outbound_control(&box_id, Some(&control), Some(&snapshot.policy))
                    .await?;
                if let Some(ref box_state) = box_state_for_outbound {
                    box_state.write().outbound_policy = Some(snapshot.policy);
                }
            }

            let started = Arc::new(AtomicBool::new(false));
            let plan = get_container_start_plan(GuestInitTask {
                auto_start,
                started: Arc::clone(&started),
                shutdown_token,
            });
            let pipeline = PipelineBuilder::from_plan(plan);
            let pipeline_metrics = PipelineExecutor::execute(pipeline, Arc::clone(&ctx)).await?;

            if let Some(duration_ms) = pipeline_metrics.task_duration_ms("guest_init") {
                stage1_metrics.set_stage_container_init(duration_ms);
            }
            let total_ms = stage1_metrics
                .total_create_duration_ms
                .unwrap_or(0)
                .saturating_add(stage2_start.elapsed().as_millis());
            stage1_metrics.set_total_create_duration(total_ms);
            stage1_metrics.log_init_stages();

            let mut ctx = ctx.lock().await;
            BuiltBox::from_context(
                &mut ctx,
                BoxStatus::VmReady,
                stage1_metrics,
                started.load(Ordering::Relaxed),
            )
        };

        match inner.await {
            Ok(built) => Ok(built),
            Err(error) => {
                ctx_for_cleanup.lock().await.guard.set_last_error(&error);
                Err(Stage2Failure::Destroyed { error })
            }
        }
    }
}

#[cfg(test)]
mod plan_tests {
    use super::*;
    use crate::experimental::ExperimentalFeatures;
    use crate::experimental::custom_kernel::{KernelFormat, KernelOptions};
    use crate::pipeline::{ExecutionMode, StageMetrics, TaskMetrics};

    fn pipeline_metrics(tasks: &[(&str, u128)]) -> PipelineMetrics {
        PipelineMetrics {
            total_duration_ms: tasks.iter().map(|&(_, duration_ms)| duration_ms).sum(),
            stages: tasks
                .iter()
                .enumerate()
                .map(|(index, &(name, duration_ms))| StageMetrics {
                    index,
                    execution: ExecutionMode::Sequential,
                    duration_ms,
                    tasks: vec![TaskMetrics {
                        name: name.to_string(),
                        duration_ms,
                    }],
                })
                .collect(),
        }
    }

    #[test]
    fn guest_connect_duration_is_reported_as_guest_boot_duration() {
        let pipeline = pipeline_metrics(&[("vmm_spawn", 10), ("guest_connect", 42)]);
        let metrics = box_metrics_from_pipeline(&pipeline);

        assert_eq!(metrics.guest_boot_duration_ms, Some(42));
    }

    #[test]
    fn running_box_reattach_does_not_report_guest_boot_duration() {
        let pipeline = pipeline_metrics(&[("vmm_attach", 5), ("guest_connect", 42)]);
        let metrics = box_metrics_from_pipeline(&pipeline);

        assert_eq!(metrics.stage_box_spawn_ms, Some(5));
        assert_eq!(metrics.guest_boot_duration_ms, None);
    }

    #[tokio::test]
    async fn required_headers_activation_preserves_stored_state() {
        use crate::litebox::config::ContainerRuntimeConfig;
        use crate::runtime::{
            id::BoxIDMint,
            options::{BoxOptions, BoxliteOptions},
            rt_impl::RuntimeImpl,
            types::ContainerID,
        };
        for status in [BoxStatus::Stopped, BoxStatus::Running] {
            for suffix in [
                ",\"headers\":{\"Host\":\"{value}\"}",
                ",\"headers\":{\"Bad Header\":\"{value}\"}",
                ",\"headers\":{\"X-Bad\":\"{value}{value}\"}",
                ",\"headers\":{\"X-Bad\":\"{value}\\r\\n\"}",
                "",
                ",\"headers\":null",
                ",\"headers\":{}",
                ",\"headers\":{\"X-Key\":\"{value}\"}",
            ] {
                let home = tempfile::tempdir().unwrap();
                let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
                    home_dir: home.path().into(),
                    ..Default::default()
                })
                .unwrap();
                let id = BoxIDMint::mint();
                let secret = serde_json::from_str(&format!(r#"{{"name":"x","hosts":["api.test.com"],"placeholder":"dummy","value":"private-token"{suffix}}}"#)).unwrap();
                let config = BoxConfig {
                    id: id.clone(),
                    name: None,
                    created_at: chrono::Utc::now(),
                    container: ContainerRuntimeConfig {
                        id: ContainerID::new(),
                    },
                    options: BoxOptions {
                        secrets: vec![secret],
                        auto_delete: Some(0),
                        ..Default::default()
                    },
                    engine_kind: crate::vmm::VmmKind::Libkrun,
                    box_home: runtime.layout.boxes_dir().join(id.as_str()),
                };
                std::fs::create_dir_all(&config.box_home).unwrap();
                std::fs::write(config.box_home.join("keep"), "original").unwrap();
                let mut state = BoxState::new();
                state.status = status;
                runtime.box_manager.add_box(&config, &state).unwrap();
                let before = serde_json::to_value(&state).unwrap();
                let builder =
                    BoxBuilder::new(runtime.clone(), config.clone(), state, None).unwrap();
                if status == BoxStatus::Running {
                    continue;
                }
                if suffix.contains("X-Key") {
                    continue;
                }
                let result = builder.build(false, CancellationToken::new()).await;
                assert!(
                    result.is_err(),
                    "activation accepted missing headers for {status:?}"
                );
                let error = result.err().unwrap().to_string();
                assert!(
                    error.contains("secret \"x\"") && !error.contains("private-token"),
                    "{error}"
                );
                assert!(runtime.get_info(id.as_str()).await.unwrap().is_some());
                let (_, after) = runtime.box_manager.box_by_id(&id).unwrap().unwrap();
                assert_eq!(serde_json::to_value(after).unwrap(), before);
                assert_eq!(
                    std::fs::read_to_string(config.box_home.join("keep")).unwrap(),
                    "original"
                );
                assert!(!config.box_home.join("sockets").exists());
            }
        }
    }

    fn plan_shape(status: BoxStatus) -> Vec<(ExecutionMode, Vec<String>)> {
        get_execution_plan(
            status,
            GuestInitTask {
                auto_start: false,
                started: Arc::default(),
                shutdown_token: CancellationToken::new(),
            },
        )
        .unwrap()
        .stages()
        .into_iter()
        .map(|stage| {
            (
                stage.execution,
                stage
                    .tasks
                    .into_iter()
                    .map(|task| task.name().to_string())
                    .collect(),
            )
        })
        .collect()
    }

    fn boot_pipeline_shape() -> Vec<(ExecutionMode, Vec<String>)> {
        vec![
            (
                ExecutionMode::Sequential,
                vec!["filesystem_setup".to_string()],
            ),
            (
                ExecutionMode::Parallel,
                vec![
                    "boot_assets_prepare".to_string(),
                    "container_rootfs_prep".to_string(),
                    "guest_rootfs_init".to_string(),
                ],
            ),
            (ExecutionMode::Sequential, vec!["vmm_spawn".to_string()]),
            (ExecutionMode::Sequential, vec!["guest_connect".to_string()]),
            // Publication needs a live gvproxy, which the shim binds before
            // it boots the VM; it has no reason to gate container init.
            (
                ExecutionMode::Parallel,
                vec!["guest_init".to_string(), "port_publish".to_string()],
            ),
        ]
    }

    #[test]
    fn configured_box_prepares_boot_assets_before_vmm_spawn() {
        assert_eq!(plan_shape(BoxStatus::Configured), boot_pipeline_shape());
    }

    #[test]
    fn restartable_boxes_prepare_boot_assets_before_vmm_spawn() {
        let expected = boot_pipeline_shape();
        assert_eq!(plan_shape(BoxStatus::Stopped), expected);
        assert_eq!(plan_shape(BoxStatus::Failed), boot_pipeline_shape());
    }

    #[test]
    fn running_box_reattach_does_not_prepare_boot_assets() {
        assert_eq!(
            plan_shape(BoxStatus::Running),
            vec![
                (ExecutionMode::Sequential, vec!["vmm_attach".to_string()]),
                (ExecutionMode::Sequential, vec!["guest_connect".to_string()]),
                // Reattach has no guest_init to overlap with.
                (ExecutionMode::Sequential, vec!["port_publish".to_string()]),
            ]
        );
    }

    #[test]
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    fn persisted_custom_kernel_uses_injected_feature_state() {
        #[cfg(target_arch = "x86_64")]
        let format = KernelFormat::Elf;
        #[cfg(target_arch = "aarch64")]
        let format = KernelFormat::PeGz;

        let mut options = crate::BoxOptions::default();
        options.advanced.kernel =
            Some(KernelOptions::new("/source/no-longer-needed").with_format(format));

        let error = validate_persisted_options(&ExperimentalFeatures::default(), &options)
            .expect_err("persisted custom kernel must be disabled by default");
        assert!(
            error
                .to_string()
                .contains("ExperimentalFeature::CustomKernel")
        );

        let enabled = ExperimentalFeatures::parse("custom-kernel").unwrap();
        validate_persisted_options(&enabled, &options).unwrap();
    }

    #[test]
    fn persisted_nested_virtualization_uses_injected_feature_state() {
        let mut advanced = crate::runtime::advanced_options::AdvancedBoxOptions::default();
        advanced.nested_virtualization = true;
        let options = crate::BoxOptions {
            advanced,
            ..Default::default()
        };

        let error = validate_persisted_options(&ExperimentalFeatures::default(), &options)
            .expect_err("persisted nested virtualization must be disabled by default");
        assert!(
            error
                .to_string()
                .contains("ExperimentalFeature::NestedVirtualization")
        );

        let enabled = ExperimentalFeatures::parse("nested-virtualization").unwrap();
        validate_persisted_options(&enabled, &options).unwrap();
    }

    #[test]
    fn persisted_engine_choice_uses_injected_feature_state() {
        let mut advanced = crate::runtime::advanced_options::AdvancedBoxOptions::default();
        advanced.engine = Some(crate::vmm::VmmKind::Native);
        let options = crate::BoxOptions {
            advanced,
            ..Default::default()
        };

        let error = validate_persisted_options(&ExperimentalFeatures::default(), &options)
            .expect_err("a persisted engine choice must be disabled by default");
        assert!(error.to_string().contains("ExperimentalFeature::NativeVmm"));

        let enabled = ExperimentalFeatures::parse("native-vmm").unwrap();
        validate_persisted_options(&enabled, &options).unwrap();
    }

    #[test]
    fn vm_boot_plan_runs_stage1_only_for_valid_entry_states() {
        let expected = vec![
            (
                ExecutionMode::Sequential,
                vec!["filesystem_setup".to_string()],
            ),
            (
                ExecutionMode::Parallel,
                vec![
                    "boot_assets_prepare".to_string(),
                    "container_rootfs_prep".to_string(),
                    "guest_rootfs_init".to_string(),
                ],
            ),
            (ExecutionMode::Sequential, vec!["vmm_spawn".to_string()]),
            (ExecutionMode::Sequential, vec!["guest_connect".to_string()]),
        ];

        for status in [BoxStatus::Configured, BoxStatus::Stopped, BoxStatus::Failed] {
            let actual: Vec<_> = get_vm_boot_plan(status)
                .unwrap()
                .stages()
                .into_iter()
                .map(|stage| {
                    (
                        stage.execution,
                        stage
                            .tasks
                            .into_iter()
                            .map(|task| task.name().to_string())
                            .collect::<Vec<_>>(),
                    )
                })
                .collect();
            assert_eq!(actual, expected, "status={status:?}");
        }

        for rejected in [BoxStatus::Running, BoxStatus::VmReady, BoxStatus::Paused] {
            let err = get_vm_boot_plan(rejected)
                .err()
                .expect("invalid status must be rejected");
            assert!(
                matches!(err, BoxliteError::InvalidState(_)),
                "status={rejected:?} err={err:?}"
            );
        }
    }

    #[test]
    fn container_start_plan_runs_guest_init_and_port_publish_in_parallel() {
        let plan = get_container_start_plan(GuestInitTask {
            auto_start: true,
            started: Arc::default(),
            shutdown_token: CancellationToken::new(),
        });
        let actual: Vec<_> = plan
            .stages()
            .into_iter()
            .map(|stage| {
                (
                    stage.execution,
                    stage
                        .tasks
                        .into_iter()
                        .map(|task| task.name().to_string())
                        .collect::<Vec<_>>(),
                )
            })
            .collect();
        assert_eq!(
            actual,
            vec![(
                ExecutionMode::Parallel,
                vec!["guest_init".to_string(), "port_publish".to_string()],
            )]
        );
    }

    #[tokio::test]
    async fn start_container_phase_a_mismatch_returns_pre_guest_without_stopping_vm() {
        use crate::images::ContainerImageConfig;
        use crate::images::test_support::{registry_answering, seed_cached_build};
        use crate::litebox::config::ContainerRuntimeConfig;
        use crate::litebox::init::rootfs_binder::{BoundRootfsIdentity, PreparedRootfs};
        use crate::portal::GuestSession;
        use crate::portal::interfaces::ContainerRootfsInitConfig;
        use crate::runtime::id::BoxIDMint;
        use crate::runtime::layout::{BoxFilesystemLayout, FsLayoutConfig};
        use crate::runtime::options::{BoxOptions, BoxliteOptions, ImageRegistry, RootfsSpec};
        use crate::runtime::rt_impl::RuntimeImpl;
        use crate::runtime::types::ContainerID;
        use crate::vmm::controller::VmmHandler;
        use crate::volumes::GuestVolumeManager;

        struct StubHandler {
            stopped: Arc<AtomicBool>,
        }
        impl VmmHandler for StubHandler {
            fn stop(&mut self) -> BoxliteResult<()> {
                self.stopped.store(true, Ordering::SeqCst);
                Ok(())
            }
            fn metrics(&self) -> BoxliteResult<crate::vmm::controller::VmmMetrics> {
                Ok(crate::vmm::controller::VmmMetrics::default())
            }
            fn is_running(&self) -> bool {
                !self.stopped.load(Ordering::SeqCst)
            }
            fn pid(&self) -> u32 {
                424242
            }
        }

        const DIGEST_A: &str =
            "sha256:1111111111111111111111111111111111111111111111111111111111111111";
        const DIGEST_B: &str =
            "sha256:2222222222222222222222222222222222222222222222222222222222222222";

        let host = registry_answering(404).await;
        let tmp = tempfile::tempdir().unwrap();
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: tmp.path().join("runtime"),
            image_registries: vec![ImageRegistry::http(&host)],
            ..Default::default()
        })
        .unwrap();

        let ref_b = format!("{host}/acme/app@{DIGEST_B}");
        seed_cached_build(&runtime.image_manager, &ref_b, DIGEST_B).await;

        let id = BoxIDMint::mint();
        let config = BoxConfig {
            id: id.clone(),
            name: None,
            created_at: chrono::Utc::now(),
            container: ContainerRuntimeConfig {
                id: ContainerID::new(),
            },
            options: BoxOptions {
                rootfs: RootfsSpec::Image(format!("{host}/acme/app@{DIGEST_A}")),
                detach: true,
                auto_delete: Some(0),
                ..Default::default()
            },
            engine_kind: crate::vmm::VmmKind::Libkrun,
            box_home: runtime.layout.boxes_dir().join(id.as_str()),
        };
        let mut state = BoxState::new();
        state.status = BoxStatus::VmReady;
        runtime.box_manager.add_box(&config, &state).unwrap();

        let stopped = Arc::new(AtomicBool::new(false));
        let handler: crate::vmm::controller::SharedVmmHandler =
            Arc::new(std::sync::Mutex::new(Box::new(StubHandler {
                stopped: Arc::clone(&stopped),
            })));
        let layout = BoxFilesystemLayout::new(
            config.box_home.clone(),
            FsLayoutConfig::without_bind_mount(),
            false,
        );
        let prepared = PreparedVm {
            handler,
            guest_session: GuestSession::new(boxlite_shared::BoxTransport::unix(
                layout.socket_path(),
            )),
            network_backend: None,
            stage1_outbound_revision: None,
            layout,
            volume_mgr: GuestVolumeManager::new(),
            rootfs_init: Some(ContainerRootfsInitConfig::DiskImage {
                device: "/dev/vda".to_string(),
                need_format: false,
                need_resize: false,
            }),
            container_mounts: vec![],
            confirmed: std::collections::BTreeMap::new(),
            ca_cert_pem: None,
            prepared_rootfs: PreparedRootfs {
                disk: None,
                base_image_config: Some(ContainerImageConfig::default()),
                resolved_image: None,
                bound_identity: Some(BoundRootfsIdentity::Image {
                    reference: format!("{host}/acme/app@{DIGEST_A}"),
                    manifest_digest: DIGEST_A.to_string(),
                    layer_digest: "sha256:layer".to_string(),
                }),
            },
            guest_disk: None,
            #[cfg(target_os = "linux")]
            bind_mount: None,
            metrics: BoxMetricsStorage::new(),
            reuse_rootfs: false,
            never_started: true,
        };

        let mut prepared_slot = Some(prepared);
        let builder = BoxBuilder::new(runtime.clone(), config, state, None).unwrap();
        let result = builder
            .start_container(
                &mut prepared_slot,
                Some(ContainerStartOptions {
                    rootfs: Some(RootfsSpec::Image(ref_b)),
                    ..Default::default()
                }),
                true,
                CancellationToken::new(),
            )
            .await;

        match result {
            Err(Stage2Failure::PreGuest { error }) => {
                assert!(matches!(error, BoxliteError::Unsupported(_)));
                assert!(
                    !stopped.load(Ordering::SeqCst),
                    "Phase A failure must not stop the VM"
                );
                let prepared = prepared_slot
                    .as_ref()
                    .expect("Phase A failure must leave PreparedVm in slot");
                assert_eq!(prepared.handler.lock().unwrap().pid(), 424242);
            }
            Ok(_) => panic!("expected Phase A failure on mismatched image"),
            Err(Stage2Failure::Destroyed { error }) => {
                panic!("expected PreGuest failure, got Destroyed: {error}")
            }
        }

        let (_, persisted) = runtime.box_manager.box_by_id(&id).unwrap().unwrap();
        assert_eq!(
            persisted.status,
            BoxStatus::VmReady,
            "Phase A failure must leave persisted status in VmReady"
        );
    }

    #[tokio::test]
    async fn start_container_outbound_precondition_failed_restores_slot_and_keeps_vm_ready() {
        run_outbound_cas_stage2_test(OutboundCasCase::PreconditionFailed).await;
    }

    #[tokio::test]
    async fn start_container_outbound_error_destroys_vm_and_clears_slot() {
        run_outbound_cas_stage2_test(OutboundCasCase::TransportError).await;
    }

    #[tokio::test]
    async fn start_container_outbound_cancelled_destroys_vm_and_clears_slot() {
        run_outbound_cas_stage2_test(OutboundCasCase::Cancelled).await;
    }

    enum OutboundCasCase {
        PreconditionFailed,
        TransportError,
        Cancelled,
    }

    async fn run_outbound_cas_stage2_test(case: OutboundCasCase) {
        use crate::images::ContainerImageConfig;
        use crate::litebox::config::ContainerRuntimeConfig;
        use crate::litebox::init::rootfs_binder::{BoundRootfsIdentity, PreparedRootfs};
        use crate::net::{
            NetworkBackend, NetworkBackendSpec, OutboundReplaceOutcome, OutboundReplacement,
            OutboundRevision,
        };
        use crate::portal::GuestSession;
        use crate::portal::interfaces::ContainerRootfsInitConfig;
        use crate::runtime::id::BoxIDMint;
        use crate::runtime::layout::{BoxFilesystemLayout, FsLayoutConfig};
        use crate::runtime::options::{BoxOptions, BoxliteOptions, NetworkSpec, RootfsSpec};
        use crate::runtime::rt_impl::RuntimeImpl;
        use crate::runtime::types::ContainerID;
        use crate::vmm::controller::VmmHandler;
        use crate::volumes::GuestVolumeManager;

        struct StubHandler {
            stopped: Arc<AtomicBool>,
        }
        impl VmmHandler for StubHandler {
            fn stop(&mut self) -> BoxliteResult<()> {
                self.stopped.store(true, Ordering::SeqCst);
                Ok(())
            }
            fn metrics(&self) -> BoxliteResult<crate::vmm::controller::VmmMetrics> {
                Ok(crate::vmm::controller::VmmMetrics::default())
            }
            fn is_running(&self) -> bool {
                !self.stopped.load(Ordering::SeqCst)
            }
            fn pid(&self) -> u32 {
                424242
            }
        }

        #[derive(Debug)]
        enum StubCasOutcome {
            PreconditionFailed,
            Error,
            Hang(Arc<tokio::sync::Notify>),
        }

        #[derive(Debug)]
        struct StubNetworkBackend {
            outcome: StubCasOutcome,
        }

        #[async_trait::async_trait]
        impl NetworkBackend for StubNetworkBackend {
            fn name(&self) -> &'static str {
                "stub-cas"
            }

            fn spec(&self) -> NetworkBackendSpec {
                NetworkBackendSpec {
                    outbound_disabled: true,
                    socket_path: std::path::PathBuf::from("/tmp/stub-net.sock"),
                    allow_net: Vec::new(),
                    secrets: Vec::new(),
                    ca_cert_pem: None,
                    ca_key_pem: None,
                    rate_limit: Default::default(),
                }
            }

            async fn replace_outbound_snapshot(
                &self,
                _replacement: &OutboundReplacement,
            ) -> BoxliteResult<OutboundReplaceOutcome> {
                match &self.outcome {
                    StubCasOutcome::PreconditionFailed => {
                        Ok(OutboundReplaceOutcome::PreconditionFailed)
                    }
                    StubCasOutcome::Error => Err(BoxliteError::Internal(
                        "outbound CAS transport failure".into(),
                    )),
                    StubCasOutcome::Hang(entered) => {
                        entered.notify_one();
                        std::future::pending::<()>().await;
                        unreachable!()
                    }
                }
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: tmp.path().join("runtime"),
            ..Default::default()
        })
        .unwrap();

        let id = BoxIDMint::mint();
        let config = BoxConfig {
            id: id.clone(),
            name: None,
            created_at: chrono::Utc::now(),
            container: ContainerRuntimeConfig {
                id: ContainerID::new(),
            },
            options: BoxOptions {
                rootfs: RootfsSpec::Image("alpine:latest".to_string()),
                network: NetworkSpec::Enabled { allow_net: vec![] },
                detach: true,
                auto_delete: Some(0),
                ..Default::default()
            },
            engine_kind: crate::vmm::VmmKind::Libkrun,
            box_home: runtime.layout.boxes_dir().join(id.as_str()),
        };
        let mut state = BoxState::new();
        state.set_status(BoxStatus::VmReady);
        state.set_pid(Some(424242));
        runtime.box_manager.add_box(&config, &state).unwrap();
        let cached_state = Arc::new(parking_lot::RwLock::new(state.clone()));

        let stopped = Arc::new(AtomicBool::new(false));
        let handler: crate::vmm::controller::SharedVmmHandler =
            Arc::new(std::sync::Mutex::new(Box::new(StubHandler {
                stopped: Arc::clone(&stopped),
            })));
        let layout = BoxFilesystemLayout::new(
            config.box_home.clone(),
            FsLayoutConfig::without_bind_mount(),
            false,
        );
        let entered = Arc::new(tokio::sync::Notify::new());
        let outcome = match case {
            OutboundCasCase::PreconditionFailed => StubCasOutcome::PreconditionFailed,
            OutboundCasCase::TransportError => StubCasOutcome::Error,
            OutboundCasCase::Cancelled => StubCasOutcome::Hang(Arc::clone(&entered)),
        };
        let prepared = PreparedVm {
            handler,
            guest_session: GuestSession::new(boxlite_shared::BoxTransport::unix(
                layout.socket_path(),
            )),
            network_backend: Some(Box::new(StubNetworkBackend { outcome })),
            stage1_outbound_revision: Some(OutboundRevision::initial()),
            layout,
            volume_mgr: GuestVolumeManager::new(),
            rootfs_init: Some(ContainerRootfsInitConfig::DiskImage {
                device: "/dev/vda".to_string(),
                need_format: false,
                need_resize: false,
            }),
            container_mounts: vec![],
            confirmed: std::collections::BTreeMap::new(),
            ca_cert_pem: None,
            prepared_rootfs: PreparedRootfs {
                disk: None,
                base_image_config: Some(ContainerImageConfig::default()),
                resolved_image: None,
                bound_identity: Some(BoundRootfsIdentity::Image {
                    reference: "alpine:latest".to_string(),
                    manifest_digest:
                        "sha256:1111111111111111111111111111111111111111111111111111111111111111"
                            .to_string(),
                    layer_digest: "sha256:layer".to_string(),
                }),
            },
            guest_disk: None,
            #[cfg(target_os = "linux")]
            bind_mount: None,
            metrics: BoxMetricsStorage::new(),
            reuse_rootfs: false,
            never_started: true,
        };

        let mut prepared_slot = Some(prepared);
        let builder = BoxBuilder::new(
            runtime.clone(),
            config,
            state,
            Some(Arc::clone(&cached_state)),
        )
        .unwrap();

        match case {
            OutboundCasCase::PreconditionFailed => {
                let result = builder
                    .start_container(&mut prepared_slot, None, true, CancellationToken::new())
                    .await;
                assert!(
                    matches!(result, Err(Stage2Failure::PreGuest { .. })),
                    "PreconditionFailed must return PreGuest"
                );
                assert!(
                    !stopped.load(Ordering::SeqCst),
                    "PreconditionFailed must not stop the VM"
                );
                let restored = prepared_slot
                    .as_ref()
                    .expect("PreconditionFailed must restore PreparedVm to slot");
                assert!(restored.network_backend.is_some());
                let (_, persisted) = runtime.box_manager.box_by_id(&id).unwrap().unwrap();
                assert_eq!(persisted.status, BoxStatus::VmReady);
                assert_eq!(cached_state.read().status, BoxStatus::VmReady);
            }
            OutboundCasCase::TransportError => {
                let result = builder
                    .start_container(&mut prepared_slot, None, true, CancellationToken::new())
                    .await;
                assert!(
                    matches!(result, Err(Stage2Failure::Destroyed { .. })),
                    "CAS transport error must return Destroyed"
                );
                assert!(
                    stopped.load(Ordering::SeqCst),
                    "CAS transport error must stop the VM via CleanupGuard"
                );
                assert!(
                    prepared_slot.is_none(),
                    "CAS transport error must not restore PreparedVm to slot"
                );
                let (_, persisted) = runtime.box_manager.box_by_id(&id).unwrap().unwrap();
                assert_eq!(persisted.status, BoxStatus::Failed);
                assert_eq!(cached_state.read().status, BoxStatus::Failed);
            }
            OutboundCasCase::Cancelled => {
                {
                    let fut = builder.start_container(
                        &mut prepared_slot,
                        None,
                        true,
                        CancellationToken::new(),
                    );
                    tokio::pin!(fut);
                    tokio::select! {
                        _ = &mut fut => panic!("hanging CAS future must not resolve"),
                        _ = entered.notified() => {}
                    }
                }
                assert!(
                    stopped.load(Ordering::SeqCst),
                    "cancelling during outbound CAS must stop the VM via CleanupGuard"
                );
                assert!(
                    prepared_slot.is_none(),
                    "cancelling during outbound CAS must not leave PreparedVm in slot"
                );
                let (_, persisted) = runtime.box_manager.box_by_id(&id).unwrap().unwrap();
                assert_eq!(persisted.status, BoxStatus::Failed);
                assert_eq!(cached_state.read().status, BoxStatus::Failed);
            }
        }
    }

    #[tokio::test]
    async fn build_rejects_vm_ready_without_marking_failed() {
        use crate::litebox::config::ContainerRuntimeConfig;
        use crate::runtime::{
            id::BoxIDMint,
            options::{BoxOptions, BoxliteOptions, RootfsSpec},
            rt_impl::RuntimeImpl,
            types::ContainerID,
        };

        let tmp = tempfile::tempdir().unwrap();
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: tmp.path().join("runtime"),
            ..Default::default()
        })
        .unwrap();

        let id = BoxIDMint::mint();
        let config = BoxConfig {
            id: id.clone(),
            name: None,
            created_at: chrono::Utc::now(),
            container: ContainerRuntimeConfig {
                id: ContainerID::new(),
            },
            options: BoxOptions {
                rootfs: RootfsSpec::Image("alpine:latest".to_string()),
                detach: true,
                auto_delete: Some(0),
                ..Default::default()
            },
            engine_kind: crate::vmm::VmmKind::Libkrun,
            box_home: runtime.layout.boxes_dir().join(id.as_str()),
        };
        let mut state = BoxState::new();
        state.set_status(BoxStatus::VmReady);
        state.set_pid(Some(424242));
        runtime.box_manager.add_box(&config, &state).unwrap();

        let cached_state = Arc::new(parking_lot::RwLock::new(state.clone()));
        let builder =
            BoxBuilder::new(runtime.clone(), config, state, Some(cached_state.clone())).unwrap();
        let err = builder
            .build(false, CancellationToken::new())
            .await
            .err()
            .expect("BoxBuilder::build must reject VmReady");
        assert!(
            matches!(err, BoxliteError::InvalidState(_)),
            "expected InvalidState, got: {err:?}"
        );

        let (_, persisted) = runtime.box_manager.box_by_id(&id).unwrap().unwrap();
        assert_eq!(persisted.status, BoxStatus::VmReady);
        assert_eq!(persisted.pid, Some(424242));
        assert_eq!(cached_state.read().status, BoxStatus::VmReady);
        assert_eq!(cached_state.read().pid, Some(424242));
    }
}

#[cfg(test)]
mod required_start_safety_tests {
    use super::*;
    use crate::litebox::config::ContainerRuntimeConfig;
    use crate::runtime::{
        id::BoxIDMint,
        options::{BoxOptions, BoxliteOptions, RootfsSpec},
        rt_impl::RuntimeImpl,
        types::ContainerID,
    };

    #[tokio::test]
    async fn required_headers_public_start_preserves_state() {
        assert_rejection_preserves_state(BoxStatus::Stopped, false).await;
    }

    #[tokio::test]
    async fn required_headers_restart_keeps_stopped_box_data() {
        assert_rejection_preserves_state(BoxStatus::Running, true).await;
    }

    async fn assert_rejection_preserves_state(status: BoxStatus, stop_first: bool) {
        for extra in ["", ",\"headers\":null", ",\"headers\":{}"] {
            let home = tempfile::tempdir().unwrap();
            let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
                home_dir: home.path().join("runtime"),
                ..Default::default()
            })
            .unwrap();
            let id = BoxIDMint::mint();
            let secret = serde_json::from_str(&format!(r#"{{"name":"x","hosts":["api.test.com"],"placeholder":"dummy","value":"token"{extra}}}"#)).unwrap();
            let config = BoxConfig {
                id: id.clone(),
                name: None,
                created_at: chrono::Utc::now(),
                container: ContainerRuntimeConfig {
                    id: ContainerID::new(),
                },
                options: BoxOptions {
                    rootfs: RootfsSpec::RootfsPath(home.path().to_string_lossy().into_owned()),
                    secrets: vec![secret],
                    auto_delete: Some(0),
                    detach: true,
                    ..Default::default()
                },
                engine_kind: crate::vmm::VmmKind::Libkrun,
                box_home: runtime.layout.boxes_dir().join(id.as_str()),
            };
            std::fs::create_dir_all(&config.box_home).unwrap();
            std::fs::write(config.box_home.join("keep"), "original").unwrap();
            let mut state = BoxState::new();
            state.status = status;
            state.set_lock_id(runtime.lock_manager.allocate().unwrap());
            runtime.box_manager.add_box(&config, &state).unwrap();
            let mut handle = runtime.get(id.as_str()).await.unwrap().unwrap();
            assert_eq!(handle.info().await.unwrap().id, id);
            if stop_first {
                handle.stop().await.unwrap();
                handle = runtime.get(id.as_str()).await.unwrap().unwrap();
                assert_eq!(handle.info().await.unwrap().status, BoxStatus::Stopped);
            }
            let (_, before) = runtime.box_manager.box_by_id(&id).unwrap().unwrap();
            let before = serde_json::to_value(before).unwrap();
            let result = handle.start().await;
            let (_, after) = runtime.box_manager.box_by_id(&id).unwrap().unwrap();
            assert_eq!(
                serde_json::to_value(after).unwrap(),
                before,
                "activation modified stored state"
            );
            assert_eq!(
                std::fs::read_to_string(config.box_home.join("keep")).unwrap(),
                "original"
            );
            let message = result
                .expect_err("activation accepted missing headers")
                .to_string();
            assert!(
                message.contains("secret \"x\" has no headers; recreate the box with headers"),
                "{status:?}: {message}"
            );
        }
    }
}

#[cfg(test)]
#[path = "tests/build_rollback.rs"]
mod build_rollback_tests;
