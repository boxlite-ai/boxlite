//! Internal two-stage VM boot (`build_stage1`) and container binding (`finish_stage2`).

use super::tasks::{
    BootAssetsTask, ContainerRootfsTask, FilesystemTask, GuestConnectTask, GuestInitTask,
    GuestRootfsTask, InitCtx, PortPublishTask, VmmSpawnTask,
};
use super::types::{CleanupGuard, InitPipelineContext};
use super::{BuiltBox, box_metrics_from_pipeline, validate_persisted_options};
use crate::BoxStatus;
use crate::disk::Disk;
use crate::images::{ContainerImageConfig, ResolvedImage};
use crate::litebox::config::BoxConfig;
use crate::metrics::BoxMetricsStorage;
use crate::net::{
    NetworkBackend, OutboundReplaceOutcome, OutboundReplacement, OutboundRevision, OutboundSnapshot,
};
use crate::pipeline::{
    BoxedTask, ExecutionPlan, PipelineBuilder, PipelineExecutor, PipelineTask, Stage,
};
use crate::portal::GuestSession;
use crate::portal::interfaces::ContainerRootfsInitConfig;
use crate::runtime::carrier::VmCarrier;
use crate::runtime::layout::BoxFilesystemLayout;
use crate::runtime::options::OutboundNetworkConfig;
use crate::runtime::rt_impl::SharedRuntimeImpl;
use crate::runtime::types::BoxState;
use crate::volumes::GuestVolumeManager;
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

/// Stage 1 warm VM artifact owning an armed `WarmVm`-mode [`CleanupGuard`].
#[allow(dead_code)]
pub(crate) struct WarmVm {
    pub(crate) carrier: VmCarrier,
    pub(crate) guard: CleanupGuard,
    pub(crate) guest_session: GuestSession,
    pub(crate) network: Box<dyn NetworkBackend>,
    pub(crate) stage1_outbound_revision: OutboundRevision,
    pub(crate) base_image_config: ContainerImageConfig,
    pub(crate) resolved_image: Option<ResolvedImage>,
    pub(crate) container_disk: Disk,
    pub(crate) guest_disk: Option<Disk>,
    pub(crate) volume_mgr: GuestVolumeManager,
    pub(crate) rootfs_init: ContainerRootfsInitConfig,
    pub(crate) ca_cert_pem: Option<String>,
    #[cfg(target_os = "linux")]
    pub(crate) bind_mount: Option<crate::fs::BindMountHandle>,
    pub(crate) created_at: Instant,
    pub(crate) stage1_metrics: BoxMetricsStorage,
}

#[allow(dead_code)]
impl WarmVm {
    pub(crate) fn destroy(self) {
        drop(self);
    }

    pub(crate) fn is_alive(&self) -> bool {
        self.guard
            .handler()
            .is_some_and(|h| h.lock().unwrap_or_else(|e| e.into_inner()).is_running())
    }

    #[cfg(test)]
    pub(crate) fn new_guard_for_test(vm_id: crate::BoxID) -> CleanupGuard {
        CleanupGuard::for_warm_vm(vm_id)
    }
}

#[allow(dead_code)]
pub(crate) struct Stage2Input {
    pub(crate) config: BoxConfig,
    pub(crate) outbound_policy: Option<OutboundNetworkConfig>,
    pub(crate) box_state: Option<Arc<parking_lot::RwLock<BoxState>>>,
    pub(crate) auto_start: bool,
    pub(crate) shutdown_token: CancellationToken,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stage2FailureKind {
    OutboundCasConflict,
    OutboundApply,
    GuestInit,
    PortPublish,
    Cancelled,
    Internal,
}

#[allow(dead_code)]
#[derive(Debug)]
pub(crate) struct Stage2Failure {
    pub(crate) kind: Stage2FailureKind,
    pub(crate) error: BoxliteError,
}

impl std::fmt::Display for Stage2Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "stage 2 {:?} failed: {}", self.kind, self.error)
    }
}

impl std::error::Error for Stage2Failure {}

fn stage1_plan() -> ExecutionPlan<InitCtx> {
    let stages: Vec<Stage<BoxedTask<InitCtx>>> = vec![
        Stage::sequential(vec![Box::new(FilesystemTask)]),
        Stage::parallel(vec![
            Box::new(BootAssetsTask),
            Box::new(ContainerRootfsTask),
            Box::new(GuestRootfsTask),
        ]),
        Stage::sequential(vec![Box::new(VmmSpawnTask)]),
        Stage::sequential(vec![Box::new(GuestConnectTask)]),
    ];
    ExecutionPlan::new(stages)
}

#[allow(dead_code)]
pub(crate) async fn build_stage1(
    runtime: SharedRuntimeImpl,
    mut config: BoxConfig,
    layout: BoxFilesystemLayout,
    shutdown_token: CancellationToken,
) -> BoxliteResult<WarmVm> {
    if shutdown_token.is_cancelled() {
        return Err(BoxliteError::Stopped(format!(
            "Stage 1 cancelled for {}",
            config.id
        )));
    }
    validate_persisted_options(&runtime.experimental_features, &config.options)?;
    config.options.env.clear();
    config.options.secrets.clear();
    config.options.entrypoint = None;
    config.options.cmd = None;
    config.options.user = None;
    config.options.working_dir = None;

    let vm_id = config.id.clone();
    let stage1_rev = OutboundRevision::fresh();
    let mut guard = CleanupGuard::for_warm_vm(vm_id.clone());
    guard.set_layout(layout.clone());
    let mut ctx =
        InitPipelineContext::with_guard(config, runtime.clone(), guard, false, false, None);
    ctx.layout = Some(layout.clone());
    ctx.never_started = true;
    ctx.silent_outbound = true;
    ctx.omit_user_env_from_cmdline = true;
    ctx.skip_container_layout_prepare = true;
    ctx.stage1_outbound_revision = Some(stage1_rev.clone());
    ctx.outbound_revision = Some(stage1_rev.clone());
    ctx.cancel_token = Some(shutdown_token.clone());
    let blocking_ops = Arc::clone(&ctx.blocking_ops);

    let ctx = Arc::new(Mutex::new(ctx));
    let pipeline = PipelineBuilder::from_plan(stage1_plan());
    let pipeline_metrics = tokio::select! {
        biased;
        _ = shutdown_token.cancelled() => {
            // Wait for any in-flight blocking disk task to finish before dropping
            // `ctx` so `WarmVm` CleanupGuard removes the final directory state.
            let _drain = blocking_ops.write().await;
            drop(ctx);
            return Err(BoxliteError::Stopped(format!("Stage 1 cancelled for {vm_id}")));
        }
        res = PipelineExecutor::execute(pipeline, Arc::clone(&ctx)) => res?,
    };

    let mut ctx = ctx.lock().await;
    if ctx.guard.handler_pid().is_none() {
        return Err(BoxliteError::Internal("handler was not set".into()));
    }
    let guest_session = ctx
        .guest_session
        .take()
        .ok_or_else(|| BoxliteError::Internal("missing guest_session".into()))?;
    let network = ctx
        .network_backend
        .take()
        .ok_or_else(|| BoxliteError::Network("stage 1 requires network backend".into()))?;
    let base_image_config = ctx
        .container_image_config
        .take()
        .ok_or_else(|| BoxliteError::Internal("missing base_image_config".into()))?;
    let container_disk = ctx
        .container_disk
        .take()
        .ok_or_else(|| BoxliteError::Internal("missing container_disk".into()))?;
    let volume_mgr = ctx
        .volume_mgr
        .take()
        .ok_or_else(|| BoxliteError::Internal("missing volume_mgr".into()))?;
    let rootfs_init = ctx
        .rootfs_init
        .take()
        .ok_or_else(|| BoxliteError::Internal("missing rootfs_init".into()))?;

    let mut placeholder = CleanupGuard::for_warm_vm(vm_id.clone());
    placeholder.disarm();
    let guard = std::mem::replace(&mut ctx.guard, placeholder);

    Ok(WarmVm {
        carrier: VmCarrier::new(vm_id, layout),
        guard,
        guest_session,
        network,
        stage1_outbound_revision: stage1_rev,
        base_image_config,
        resolved_image: ctx.resolved_image.take(),
        container_disk,
        guest_disk: ctx.guest_disk.take(),
        volume_mgr,
        rootfs_init,
        ca_cert_pem: ctx.ca_cert_pem.take(),
        #[cfg(target_os = "linux")]
        bind_mount: ctx.bind_mount.take(),
        created_at: Instant::now(),
        stage1_metrics: box_metrics_from_pipeline(&pipeline_metrics),
    })
}

#[allow(dead_code)]
pub(crate) async fn finish_stage2(
    runtime: SharedRuntimeImpl,
    mut warm_vm: WarmVm,
    input: Stage2Input,
) -> Result<BuiltBox, Stage2Failure> {
    let stage2_start = Instant::now();
    let mut box_guard = CleanupGuard::new(runtime.clone(), input.config.id.clone());
    if let Some(box_state) = input.box_state {
        box_guard.set_box_state(box_state);
    }
    box_guard.set_resolved_image(warm_vm.resolved_image.clone());
    box_guard.set_carrier_layout(warm_vm.carrier.layout().clone());
    if let Some(handler) = warm_vm.guard.handler() {
        box_guard.set_shared_handler(handler);
    }
    warm_vm.guard.disarm();

    let fail = |guard: &mut CleanupGuard, kind: Stage2FailureKind, error: BoxliteError| {
        guard.set_last_error(&error);
        Stage2Failure { kind, error }
    };

    if let Err(err) = input.config.options.validate_secret_headers() {
        return Err(fail(&mut box_guard, Stage2FailureKind::Internal, err));
    }
    let auto_start = input.auto_start && input.config.options.ports.is_empty();
    if auto_start && input.shutdown_token.is_cancelled() {
        let err = BoxliteError::Stopped(format!(
            "Container start cancelled for box {}",
            input.config.id
        ));
        return Err(fail(&mut box_guard, Stage2FailureKind::Cancelled, err));
    }

    // Strict CAS outbound activation before GuestInit / PortPublish (never falls back to set_outbound).
    let target_policy = input
        .outbound_policy
        .clone()
        .unwrap_or_else(|| (&input.config.options.network).into());
    let applied_rev = OutboundRevision::fresh();
    let replacement = OutboundReplacement::new(
        warm_vm.stage1_outbound_revision.clone(),
        OutboundSnapshot {
            policy: target_policy,
            revision: applied_rev.clone(),
        },
    )
    .map_err(|err| fail(&mut box_guard, Stage2FailureKind::OutboundApply, err))?;

    match warm_vm
        .network
        .replace_outbound_snapshot(&replacement)
        .await
    {
        Ok(OutboundReplaceOutcome::Applied) => {}
        Ok(OutboundReplaceOutcome::PreconditionFailed) => {
            let err = BoxliteError::Network(format!(
                "stage 2 outbound CAS conflict for box {} (expected {})",
                input.config.id, warm_vm.stage1_outbound_revision
            ));
            return Err(fail(
                &mut box_guard,
                Stage2FailureKind::OutboundCasConflict,
                err,
            ));
        }
        Err(err) => return Err(fail(&mut box_guard, Stage2FailureKind::OutboundApply, err)),
    }

    let mut container_image_config = warm_vm.base_image_config;
    let mut env = input.config.options.env.clone();
    env.extend(input.config.options.secrets.iter().map(|s| s.env_pair()));
    if !env.is_empty() {
        container_image_config.merge_env(env);
    }
    ContainerRootfsTask::apply_user_overrides(
        &mut container_image_config,
        input.config.options.entrypoint.as_deref(),
        input.config.options.cmd.as_deref(),
        input.config.options.user.as_deref(),
        input.config.options.working_dir.as_deref(),
    );
    if let Err(err) = warm_vm
        .carrier
        .layout()
        .shared_layout()
        .container(input.config.container.id.as_str())
        .prepare()
    {
        return Err(fail(
            &mut box_guard,
            Stage2FailureKind::Internal,
            err.into(),
        ));
    }
    VmmSpawnTask::warn_unpublished_exposed_ports(&container_image_config, &input.config.options);

    let mut ctx =
        InitPipelineContext::with_guard(input.config, runtime, box_guard, false, false, None);
    ctx.layout = Some(warm_vm.carrier.layout().clone());
    ctx.outbound_policy = input.outbound_policy;
    ctx.outbound_revision = Some(applied_rev.clone());
    ctx.container_image_config = Some(container_image_config);
    ctx.resolved_image = warm_vm.resolved_image;
    ctx.container_disk = Some(warm_vm.container_disk);
    ctx.guest_disk = warm_vm.guest_disk;
    ctx.volume_mgr = Some(warm_vm.volume_mgr);
    ctx.rootfs_init = Some(warm_vm.rootfs_init);
    ctx.container_mounts = Some(Vec::new());
    ctx.guest_session = Some(warm_vm.guest_session);
    ctx.network_backend = Some(warm_vm.network);
    ctx.ca_cert_pem = warm_vm.ca_cert_pem;
    #[cfg(target_os = "linux")]
    {
        ctx.bind_mount = warm_vm.bind_mount;
    }

    let ctx = Arc::new(Mutex::new(ctx));
    let started = Arc::new(AtomicBool::new(false));
    let guest_init_start = Instant::now();
    let guest_fut = async {
        Box::new(GuestInitTask {
            auto_start,
            started: Arc::clone(&started),
            shutdown_token: input.shutdown_token.clone(),
        })
        .run(Arc::clone(&ctx))
        .await
        .map_err(|error| {
            let kind = if input.shutdown_token.is_cancelled()
                && matches!(error, BoxliteError::Stopped(_))
            {
                Stage2FailureKind::Cancelled
            } else {
                Stage2FailureKind::GuestInit
            };
            (kind, error)
        })
    };
    let port_fut = async {
        Box::new(PortPublishTask)
            .run(Arc::clone(&ctx))
            .await
            .map_err(|error| (Stage2FailureKind::PortPublish, error))
    };

    if let Err((kind, error)) = tokio::try_join!(guest_fut, port_fut) {
        ctx.lock().await.guard.set_last_error(&error);
        drop(ctx);
        return Err(Stage2Failure { kind, error });
    }

    let mut metrics = warm_vm.stage1_metrics;
    metrics.set_stage_container_init(guest_init_start.elapsed().as_millis());
    metrics.set_total_create_duration(stage2_start.elapsed().as_millis());
    metrics.log_init_stages();

    let mut ctx_guard = ctx.lock().await;
    match BuiltBox::from_context(
        &mut ctx_guard,
        BoxStatus::Configured,
        metrics,
        started.load(Ordering::Relaxed),
    ) {
        Ok(mut built) => {
            built.outbound_revision = Some(applied_rev);
            built.carrier = Some(warm_vm.carrier);
            Ok(built)
        }
        Err(error) => {
            ctx_guard.guard.set_last_error(&error);
            drop(ctx_guard);
            drop(ctx);
            Err(Stage2Failure {
                kind: Stage2FailureKind::Internal,
                error,
            })
        }
    }
}

#[cfg(test)]
#[path = "tests/two_stage.rs"]
mod tests;
