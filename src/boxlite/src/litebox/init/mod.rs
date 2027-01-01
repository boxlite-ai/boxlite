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
//! Checkpoint restore (first start from a full checkpoint):
//!   1. Filesystem           (create layout)
//!   2. VmmSpawn             (build restore config + spawn VM from state/memory)
//!   3. GuestConnect         (poll guest ping; skip ready.sock)
//!   4. PortPublish          (publish host ports on new shim)
//!
//! Running (reattach):
//!   1. VmmAttach            (attach to running VM)
//!   2. GuestConnect         (reconnect to guest)
//!   3. PortPublish          (reconcile publication after a core crash)
//! ```
//!
//! `CleanupGuard` cleans up failed starts; reconnect failures leave the live VM intact.

pub(crate) mod tasks;
mod types;
pub(super) use tasks::build_network_backend;

pub(crate) use crate::litebox::box_impl::LiveState;

/// What a completed build hands back.
///
/// Retains `guard` (with the VM handle still inside) until the caller finishes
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
    /// Whether Bootstrap also ran the container's init.
    pub(crate) container_started: bool,
    /// Present when this build made a new disk from a registry image; see
    /// [`crate::litebox::state::BoxState::resolved_image`].
    pub(crate) resolved_image: Option<crate::images::ResolvedImage>,
    /// The directory mounts a new VM confirmed at start.
    pub(crate) mounts: std::collections::BTreeMap<String, crate::litebox::mounts::MountProgress>,
    /// Restored container ID overriding `config.container.id` for app-level
    /// snapshot boxes and their reattached handles.
    pub(crate) container_id_override: Option<crate::runtime::types::ContainerID>,
}

impl BuiltBox {
    pub(crate) fn from_context(
        ctx: &mut types::InitPipelineContext,
        status: BoxStatus,
        metrics: BoxMetricsStorage,
        container_started: bool,
    ) -> BoxliteResult<Self> {
        if ctx.guard.vm().is_none() {
            return Err(BoxliteError::Internal("VM handle was not set".into()));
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

        // Own the box's one network backend beside guest_session — created by
        // vmm_spawn (which also used it to produce the wire spec) or, on the
        // reattach path, by vmm_attach; both thread it here for runtime control.
        let network = ctx.network_backend.take();
        let published_ports = ctx.published_ports.take();

        // Transfer the guard (with the VM handle and any bind mount still inside)
        // out of context only after all fallible extractions succeed, replacing
        // ctx.guard with a disarmed placeholder.
        let guard = ctx.guard.take();

        Ok(Self {
            guard,
            guest_session,
            network,
            published_ports,
            metrics,
            container_disk,
            guest_disk,
            container_started,
            resolved_image: ctx.resolved_image.take(),
            mounts: std::mem::take(&mut ctx.confirmed),
            container_id_override: ctx.app_snapshot_container_id.take(),
        })
    }

    pub(crate) async fn cleanup(mut self, err: &BoxliteError) {
        self.guard.set_last_error(err);
        let mut guard = self.guard.take();
        guard.cleanup_with_resources(self).await;
    }

    pub(crate) fn vm(&self) -> &crate::vmm::VmHandle {
        self.guard
            .vm()
            .expect("BuiltBox holds the VM handle until disarm")
    }

    pub(crate) fn is_restoring_checkpoint(&self) -> bool {
        self.guard.is_checkpoint_restore_spawned()
    }

    pub(crate) fn confirm_restore(
        &self,
        layout: &crate::runtime::layout::BoxFilesystemLayout,
        pid: u32,
    ) -> BoxliteResult<()> {
        let disks =
            self.guard.checkpoint_disks.as_ref().ok_or_else(|| {
                BoxliteError::InvalidState("missing restore disk generation".into())
            })?;
        disks.confirm(layout, pid)
    }

    pub(crate) fn disarm_into_live_state(
        mut self,
    ) -> (LiveState, Option<crate::lock::OwnedLockGuard>) {
        let vm = self.vm().clone();
        #[cfg(target_os = "linux")]
        let bind_mount = self.guard.take_bind_mount();
        self.guard.disarm();
        let op_lock = self.guard.take_operation_lock();
        let live_state = LiveState::new(
            vm,
            self.guest_session,
            self.network,
            self.published_ports,
            self.metrics,
            self.container_disk,
            self.guest_disk,
            #[cfg(target_os = "linux")]
            bind_mount,
        )
        .with_container_id_override(self.container_id_override);
        if let Some(disks) = self.guard.checkpoint_disks.take() {
            let _ = live_state.checkpoint_disks.set(Arc::new(disks));
        }
        (live_state, op_lock)
    }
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
#[cfg(test)]
pub(in crate::litebox) use tasks::deliver_restore_permit;
use tasks::{
    BootAssetsTask, FilesystemTask, GuestConnectTask, GuestRootfsTask, InitCtx, VmmAttachTask,
};
pub(super) use tasks::{ContainerRootfsTask, GuestInitTask, VmmSpawnTask};
pub(crate) use types::InitPipelineContext;

/// The Cloud owner supplies the previous operation for a stopped restart.
/// No address or credential is written into the Box options or state.
pub(crate) struct ProxyBoot {
    pub(crate) launch: crate::vmm::shim_launch::Launch,
    pub(crate) organization: String,
    pub(crate) runner: String,
    pub(crate) previous: Option<String>,
}

fn reserve_boot(ctx: &InitPipelineContext) -> BoxliteResult<Option<crate::db::proxy::Pin>> {
    use crate::vmm::shim_launch::Launch;
    let store = ctx.runtime.box_manager.store();
    let id = ctx.config.id.as_str();
    let existing = store.proxy_pin(id)?;
    let reject =
        || BoxliteError::InvalidState("A fresh proxy grant is required before boot".into());
    let Some(boot) = ctx.proxy_boot.as_deref() else {
        return if existing.is_none() {
            Ok(None)
        } else {
            Err(reject())
        };
    };
    let Launch::Bound {
        route,
        recovery_gate,
        udp,
    } = &boot.launch
    else {
        return if existing.is_none() && boot.previous.is_none() {
            Ok(None)
        } else {
            Err(reject())
        };
    };
    if ctx.checkpoint_restore
        || boot.previous.as_ref() != existing.as_ref().map(|p| &p.operation().attempt)
    {
        return Err(reject());
    }
    let op = crate::db::proxy::Operation {
        organization: boot.organization.clone(),
        runner: boot.runner.clone(),
        gate: recovery_gate.clone(),
        attempt: recovery_gate.generation.clone(),
        binding: Some(route.binding.clone()),
        udp: Some(*udp),
    };
    store
        .begin_proxy(
            id,
            existing.as_ref(),
            op,
            boot.previous.clone(),
            ctx.outbound_policy
                .clone()
                .unwrap_or_else(|| ctx.config.options.outbound_config()),
        )
        .map(Some)
}

/// A canceled waiter can discard a successful result on an async thread.
/// `ctx.guard` owns the box's lifecycle lock, so dropping `ctx` runs the
/// non-blocking rollback task while retaining lifecycle admission until
/// cleanup finishes.
struct ColdStart {
    ready: Option<InitPipelineContext>,
    executor: tokio::runtime::Handle,
}

impl ColdStart {
    async fn prepare(mut ctx: InitPipelineContext) -> BoxliteResult<Self> {
        let executor = tokio::runtime::Handle::current();
        let result = tokio::task::spawn_blocking(move || {
            let store = ctx.runtime.box_manager.store();
            match store
                .prepare_outbound(ctx.config.id.as_str(), true)
                .and_then(|_| reserve_boot(&ctx))
            {
                Ok(pin) => {
                    // A full memory restore reuses guest networking. Only a
                    // direct request with no durable proxy pin can reach it.
                    if ctx.checkpoint_restore {
                        ctx.proxy_boot = None;
                    }
                    ctx.proxy_pin = pin;
                    Ok(Self {
                        ready: Some(ctx),
                        executor,
                    })
                }
                Err(error) => {
                    ctx.guard.set_last_error(&error);
                    Err(Box::new((ctx, error)))
                }
            }
        })
        .await
        .map_err(|e| BoxliteError::Database(format!("outbound preflight failed: {e}")))?;

        match result {
            Ok(ready) => Ok(ready),
            Err(failed) => {
                let (mut ctx, error) = *failed;
                let mut guard = ctx.guard.take();
                guard.cleanup_with_resources(ctx).await;
                Err(error)
            }
        }
    }

    fn into_context(mut self) -> InitPipelineContext {
        self.ready.take().expect("preflight completed")
    }
}

impl Drop for ColdStart {
    fn drop(&mut self) {
        if let Some(mut ctx) = self.ready.take() {
            let _enter = self.executor.enter();
            ctx.guard
                .set_last_error(&BoxliteError::Stopped("Box startup canceled".into()));
            drop(ctx);
        }
    }
}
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
    checkpoint_restore: bool,
    guest_init: GuestInitTask,
) -> BoxliteResult<ExecutionPlan<InitCtx>> {
    if checkpoint_restore
        && matches!(
            status,
            BoxStatus::Configured | BoxStatus::Stopped | BoxStatus::Failed
        )
    {
        return Ok(ExecutionPlan::new(vec![
            Stage::sequential(vec![Box::new(FilesystemTask)]),
            Stage::sequential(vec![Box::new(VmmSpawnTask)]),
            Stage::sequential(vec![Box::new(GuestConnectTask)]),
            Stage::sequential(vec![Box::new(PortPublishTask)]),
        ]));
    }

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
            Stage::sequential(vec![Box::new(VmmSpawnTask)]),
            Stage::sequential(vec![Box::new(GuestConnectTask)]),
            Stage::parallel(vec![Box::new(guest_init), Box::new(PortPublishTask)]),
        ],
        // Stopped and Failed run the same tasks. The reuse flag determines
        // whether those tasks use an initialized disk or build a fresh rootfs.
        BoxStatus::Stopped | BoxStatus::Failed => vec![
            Stage::sequential(vec![Box::new(FilesystemTask)]),
            Stage::parallel(vec![
                Box::new(BootAssetsTask),
                Box::new(ContainerRootfsTask),
                Box::new(GuestRootfsTask),
            ]),
            Stage::sequential(vec![Box::new(VmmSpawnTask)]),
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
    pub(super) logs: Option<super::logs::LogSender>,
    pub(crate) proxy_boot: Option<Box<ProxyBoot>>,
    runtime: SharedRuntimeImpl,
    config: BoxConfig,
    state: BoxState,
    box_state: Option<Arc<parking_lot::RwLock<BoxState>>>,
    operation_lock: Option<crate::lock::OwnedLockGuard>,
    skip_app_snapshot: bool,
}

fn validate_persisted_options(
    features: &crate::experimental::ExperimentalFeatures,
    options: &crate::BoxOptions,
) -> BoxliteResult<()> {
    features.require_for_options(options)?;
    options.sanitize_persisted()
}

struct BuildCancelGuard {
    runtime: SharedRuntimeImpl,
    cancel_handoff: Arc<parking_lot::Mutex<Option<crate::runtime::rt_impl::PendingRollbackGuard>>>,
    armed: bool,
}

impl BuildCancelGuard {
    fn new(
        runtime: SharedRuntimeImpl,
        cancel_handoff: Arc<
            parking_lot::Mutex<Option<crate::runtime::rt_impl::PendingRollbackGuard>>,
        >,
        armed: bool,
    ) -> Self {
        Self {
            runtime,
            cancel_handoff,
            armed,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for BuildCancelGuard {
    fn drop(&mut self) {
        if self.armed {
            *self.cancel_handoff.lock() = Some(self.runtime.begin_rollback());
        }
    }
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
            logs: None,
            runtime,
            config,
            state,
            box_state,
            operation_lock: None,
            proxy_boot: None,
            skip_app_snapshot: false,
        })
    }

    /// Skip app-level snapshot template lookup and fast restore for this build.
    pub(crate) fn with_skip_app_snapshot(mut self, skip: bool) -> Self {
        self.skip_app_snapshot = skip;
        self
    }

    /// Transfer ownership of the box's exclusive lifecycle lock into this
    /// builder so `CleanupGuard` holds it through rollback on failure or
    /// cancellation and returns it on commit.
    pub(crate) fn with_operation_lock(mut self, lock: crate::lock::OwnedLockGuard) -> Self {
        self.operation_lock = Some(lock);
        self
    }

    fn resolve_init_flags(state: &BoxState, disk_exists: bool) -> (bool, bool, bool) {
        let status = state.status;
        let checkpoint_restore = status != BoxStatus::Running && state.pending_memory_restore;
        let uncommitted_app_restore =
            status != BoxStatus::Running && state.pending_app_restore && state.started_at.is_none();
        let reuse_rootfs = (status == BoxStatus::Stopped && !uncommitted_app_restore)
            || (status == BoxStatus::Configured
                && !checkpoint_restore
                && !uncommitted_app_restore
                && disk_exists
                && state.rootfs_initialized == Some(true))
            || (status == BoxStatus::Failed
                && !checkpoint_restore
                && !uncommitted_app_restore
                && disk_exists
                && (state.rootfs_initialized.unwrap_or(true)
                    || state.started_at.is_some()
                    || state.resolved_image.is_some()));
        let skip_guest_wait = status == BoxStatus::Running;
        (reuse_rootfs, skip_guest_wait, checkpoint_restore)
    }

    #[cfg(test)]
    pub(crate) fn prepare_context_for_test(
        self,
    ) -> BoxliteResult<(BoxStatus, InitPipelineContext)> {
        self.prepare_context()
    }

    /// Prepare the initialization pipeline context from persisted config and state.
    pub(super) fn prepare_context(self) -> BoxliteResult<(BoxStatus, InitPipelineContext)> {
        let BoxBuilder {
            logs,
            runtime,
            mut config,
            state,
            box_state,
            operation_lock,
            proxy_boot,
            skip_app_snapshot,
        } = self;

        // Pure DB + PID-file precheck: never arm a fresh cleanup guard over an
        // unresolved checkpoint restore or an unverified live shim.
        let status = state.status;
        if status == BoxStatus::Paused
            || (state.pending_memory_restore && (status.is_active() || state.pid.is_some()))
        {
            return Err(BoxliteError::InvalidState(
                "unresolved checkpoint restore".into(),
            ));
        }
        if status != BoxStatus::Running && state.pending_app_restore {
            return Err(BoxliteError::InvalidState(
                "unresolved app snapshot restore; stop box first".into(),
            ));
        }
        let pid_reader = crate::util::PidFileReader::at(config.box_home.join("shim.pid"));
        if status != BoxStatus::Running {
            if !matches!(
                pid_reader.inspect_for_pid(state.pid),
                crate::util::PausedShimState::Exited
            ) {
                let has_unresolved_restore = state.pending_memory_restore
                    || state.pid.is_some()
                    || runtime
                        .layout
                        .box_layout(config.id.as_str(), config.options.advanced.isolate_mounts)?
                        .checkpoint_dir()
                        .exists();
                let message = if has_unresolved_restore {
                    "unresolved checkpoint restore: live or unverified shim exists"
                } else {
                    "cannot start box: live or unverified shim exists"
                };
                return Err(BoxliteError::InvalidState(message.into()));
            }
        } else if let Some(shim) = pid_reader.live_shim()
            && state.pid != Some(shim.identity().pid)
            && runtime
                .layout
                .box_layout(config.id.as_str(), config.options.advanced.isolate_mounts)?
                .checkpoint_dir()
                .exists()
        {
            return Err(BoxliteError::InvalidState(
                "unresolved checkpoint restore: shim PID mismatch".into(),
            ));
        }
        let disk_exists = if !state.pending_memory_restore
            && (status == BoxStatus::Failed
                || (status == BoxStatus::Configured && state.rootfs_initialized == Some(true)))
        {
            runtime
                .layout
                .box_layout(config.id.as_str(), config.options.advanced.isolate_mounts)?
                .disk_path()
                .exists()
        } else {
            false
        };
        let (reuse_rootfs, skip_guest_wait, checkpoint_restore) =
            Self::resolve_init_flags(&state, disk_exists);
        if (reuse_rootfs || checkpoint_restore) && !state.rootfs_initialized.unwrap_or(true) {
            // Persist this disk's provenance before a start can consume its
            // checkpoint or fail and replace Stopped with Failed.
            runtime
                .box_manager
                .mark_rootfs_initialized(&config.id, None)?;
        }
        // A new VM boots under the effective directory declarations. They are
        // read here, under the lifecycle admission of this start, and every
        // task of the pipeline then sees the same options.
        let declared = if status != BoxStatus::Running
            && crate::vmm::VmHandle::engine_capabilities(config.engine_kind).persisted_mounts
        {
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
        ctx.logs = logs;
        if status == BoxStatus::Running {
            ctx.app_snapshot_container_id = state.container_id.clone();
            if let Some(run) = crate::litebox::box_impl::BoxRun::from_state(&state) {
                ctx.verified_shim = runtime.watchers.verified_shim(&ctx.config.id, run);
            }
        }
        ctx.never_started = state.started_at.is_none();
        ctx.persisted_disk_resized = state.disk_size_gb.is_some();
        ctx.skip_app_snapshot = skip_app_snapshot;
        ctx.declared = declared;
        ctx.outbound_policy = state.outbound_policy.clone();
        ctx.proxy_boot = proxy_boot;
        ctx.checkpoint_restore = checkpoint_restore;
        ctx.checkpoint_restore_guest_rootfs = if checkpoint_restore {
            state.pending_memory_restore_guest_rootfs
        } else {
            None
        };
        if let Some(box_state) = box_state {
            ctx.guard.set_box_state(box_state);
        }
        if let Some(op_lock) = operation_lock {
            ctx.guard.set_operation_lock(op_lock);
        }
        if status == BoxStatus::Running {
            // Adoption borrows an existing VM; a reconnect failure must not stop it
            // or replace its Running state with an initialization failure.
            // `disarm()` retains `op_lock` on the guard so adoption keeps
            // exclusive lifecycle admission through commit.
            ctx.guard.disarm();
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

        let (status, mut ctx) = self.prepare_context()?;
        ctx.auto_start = auto_start;
        let checkpoint_restore = ctx.checkpoint_restore;
        let runtime = ctx.runtime.clone();
        let cancel_handoff = Arc::clone(&ctx.cancel_handoff);
        let mut cancel_guard =
            BuildCancelGuard::new(runtime, cancel_handoff, status != BoxStatus::Running);
        let ctx = if status == BoxStatus::Running {
            ctx
        } else {
            match ColdStart::prepare(ctx).await {
                Ok(ready) => ready.into_context(),
                Err(err) => {
                    cancel_guard.disarm();
                    return Err(err);
                }
            }
        };
        let ctx = Arc::new(Mutex::new(ctx));
        let ctx_for_cleanup = Arc::clone(&ctx);
        let ctx_weak = Arc::downgrade(&ctx);
        // Rebound after `ctx_for_cleanup` and before `inner` so cancelling
        // `build()` drops `inner` first, then arms `cancel_handoff` while
        // `ctx_for_cleanup` is still alive, then drops `ctx_for_cleanup`.
        let mut cancel_guard = cancel_guard;

        // New and restarted VMs stay guarded through the caller's DB persist.
        // Capture initialization errors so cleanup preserves their cause.
        let inner = async move {
            let started = Arc::new(AtomicBool::new(false));
            let plan = get_execution_plan(
                status,
                checkpoint_restore,
                GuestInitTask {
                    auto_start,
                    started: Arc::clone(&started),
                    shutdown_token,
                },
            )?;
            let pipeline = PipelineBuilder::from_plan(plan);
            let pipeline_metrics = PipelineExecutor::execute(pipeline, Arc::clone(&ctx)).await?;

            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            if checkpoint_restore {
                let (runtime, config, layout, vm, guest) = {
                    let ctx = ctx.lock().await;
                    let layout = ctx
                        .layout
                        .clone()
                        .ok_or_else(|| BoxliteError::Internal("missing Box layout".into()))?;
                    let vm = ctx.guard.vm().cloned().ok_or_else(|| {
                        BoxliteError::Internal("vmm_spawn task must run first".into())
                    })?;
                    let guest = ctx.guest_session.clone().ok_or_else(|| {
                        BoxliteError::Internal("guest_connect task must run first".into())
                    })?;
                    (ctx.runtime.clone(), ctx.config.clone(), layout, vm, guest)
                };
                crate::litebox::memory_resize::adopt_restored(
                    &runtime.box_manager,
                    &config,
                    &layout,
                    &vm,
                    &guest,
                )
                .await?;
            }

            let mut ctx = ctx.lock().await;
            let total_create_duration_ms = total_start.elapsed().as_millis();

            let mut metrics = box_metrics_from_pipeline(&pipeline_metrics);
            metrics.set_total_create_duration(total_create_duration_ms);

            metrics.log_init_stages();

            // Start guards remain armed (with the VM handle) through the
            // caller's DB persist; the Running adoption guard was disarmed
            // before pipeline work.
            BuiltBox::from_context(&mut ctx, status, metrics, started.load(Ordering::Relaxed))
        };

        match inner.await {
            Ok(parts) => {
                cancel_guard.disarm();
                Ok(parts)
            }
            Err(e) => {
                // Take the armed guard under the ctx lock, then release the
                // lock before awaiting async cleanup (which stops the VM
                // handler, drops `ctx_for_cleanup` and any guard-held bind
                // mounts in the blocking tail, and releases `op_lock` last).
                let mut guard = {
                    let mut ctx = ctx_for_cleanup.lock().await;
                    ctx.guard.set_last_error(&e);
                    ctx.guard.take()
                };
                guard.cleanup_with_resources(ctx_for_cleanup).await;
                if std::sync::Weak::strong_count(&ctx_weak) == 0 {
                    cancel_guard.disarm();
                }
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod plan_tests {
    use super::checkpoint_tests::plan_shape_with_restore;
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
        plan_shape_with_restore(status, false)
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
    fn persisted_vmm_choice_does_not_require_experimental_feature() {
        for vmm in [crate::vmm::VmmKind::Libkrun, crate::vmm::VmmKind::Native] {
            let mut advanced = crate::runtime::advanced_options::AdvancedBoxOptions::default();
            advanced.vmm = Some(vmm);
            let options = crate::BoxOptions {
                advanced,
                ..Default::default()
            };

            validate_persisted_options(&ExperimentalFeatures::default(), &options).unwrap();
        }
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
#[path = "tests/checkpoint.rs"]
mod checkpoint_tests;

#[cfg(test)]
#[path = "tests/build_rollback.rs"]
mod build_rollback_tests;

#[cfg(test)]
#[path = "tests/rate_limit_guard.rs"]
mod rate_limit_guard_tests;
