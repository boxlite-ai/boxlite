use super::tests::{RecordingStopHandler, commit_test_box};
use super::*;
use crate::disk::{Disk, DiskFormat};
use crate::litebox::config::ContainerRuntimeConfig;
use crate::metrics::BoxMetricsStorage;
use crate::runtime::id::BoxIDMint;
use crate::runtime::options::{BoxOptions, BoxliteOptions, RootfsSpec};
use crate::runtime::rt_impl::RuntimeImpl;
use crate::runtime::types::ContainerID;
use crate::vmm::VmmKind;
use boxlite_shared::{Container as ContainerService, *};
use chrono::Utc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tempfile::TempDir;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tonic::transport::Server;
use tonic::{Request, Response, Status};

#[tokio::test]
async fn commit_built_box_publishes_running_for_detached_box_when_shutdown_cancelled() {
    let (box_impl, built, stop_calls, _temp_dir) = commit_test_box(
        BoxStatus::Configured,
        true,
        false,
        GuestSession::new(boxlite_shared::BoxTransport::tcp(1)),
    );
    std::fs::write(
        box_impl.layout.pid_file_path(),
        std::process::id().to_string(),
    )
    .expect("write pid file");
    box_impl.shutdown_token.cancel();
    let bootstrap_guard = box_impl.bootstrap_shutdown_guard(true, Duration::from_secs(30));

    let (_live_state, started) = box_impl
        .commit_built_box(built, false, true, &bootstrap_guard.token())
        .expect("detached commit must publish Running even when runtime shutdown is cancelled");
    assert!(started);
    assert!(box_impl.is_started());
    assert_eq!(
        stop_calls.load(Ordering::SeqCst),
        0,
        "detached commit during runtime shutdown must disarm guard without stopping VM"
    );
    assert_eq!(box_impl.state.read().status, BoxStatus::Running);
    let (_, persisted) = box_impl
        .runtime
        .box_manager
        .box_by_id(box_impl.id())
        .expect("query box")
        .expect("box record exists");
    assert_eq!(persisted.status, BoxStatus::Running);
}

#[tokio::test]
async fn bootstrap_shutdown_guard_bounds_detached_grace_and_aborts_on_drop() {
    let (detached_box, detached_built, _stop_calls, _detached_dir) = commit_test_box(
        BoxStatus::Configured,
        true,
        false,
        GuestSession::new(boxlite_shared::BoxTransport::tcp(1)),
    );
    drop(detached_built);
    let guard = detached_box.bootstrap_shutdown_guard(true, Duration::from_millis(20));
    assert!(!guard.token().is_cancelled());
    detached_box.shutdown_token.cancel();
    assert!(
        !guard.token().is_cancelled(),
        "detached box bootstrap token must stay uncancelled immediately after runtime shutdown"
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        guard.token().is_cancelled(),
        "detached box bootstrap token must cancel after bounded grace period"
    );

    let (dropped_box, dropped_built, _stop_calls, _dropped_dir) = commit_test_box(
        BoxStatus::Configured,
        true,
        false,
        GuestSession::new(boxlite_shared::BoxTransport::tcp(1)),
    );
    drop(dropped_built);
    let dropped_guard = dropped_box.bootstrap_shutdown_guard(true, Duration::from_millis(20));
    let leaked_token = dropped_guard.token();
    drop(dropped_guard);
    dropped_box.shutdown_token.cancel();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !leaked_token.is_cancelled(),
        "dropping BootstrapShutdownGuard must abort its timer task"
    );

    let (non_detached_box, non_detached_built, _stop_calls, _non_detached_dir) = commit_test_box(
        BoxStatus::Configured,
        false,
        false,
        GuestSession::new(boxlite_shared::BoxTransport::tcp(1)),
    );
    drop(non_detached_built);
    let non_auto_guard =
        non_detached_box.bootstrap_shutdown_guard(false, Duration::from_millis(20));
    let auto_guard = non_detached_box.bootstrap_shutdown_guard(true, Duration::from_millis(20));
    non_detached_box.shutdown_token.cancel();
    assert!(
        auto_guard.token().is_cancelled(),
        "non-detached auto-started bootstrap token must observe runtime shutdown immediately"
    );
    assert!(
        !non_auto_guard.token().is_cancelled(),
        "non-detached non-auto-started bootstrap token must not cancel on runtime shutdown"
    );
}

#[derive(Clone, Default)]
struct BootstrapRegressionGuest {
    bootstrap_unimplemented: bool,
    hang_bootstrap: bool,
    bootstrap_entered: Arc<Notify>,
    container_start_calls: Arc<AtomicUsize>,
}

#[tonic::async_trait]
impl boxlite_shared::Guest for BootstrapRegressionGuest {
    async fn bootstrap(
        &self,
        _: Request<boxlite_shared::GuestBootstrapRequest>,
    ) -> Result<Response<boxlite_shared::GuestBootstrapResponse>, Status> {
        self.bootstrap_entered.notify_one();
        if self.hang_bootstrap {
            std::future::pending::<()>().await;
        }
        if self.bootstrap_unimplemented {
            return Err(Status::unimplemented("legacy guest"));
        }
        Ok(Response::new(boxlite_shared::GuestBootstrapResponse {
            guest_version: "0.15.0".to_string(),
            safe_volume_sub_path: true,
            container_init: Some(ContainerInitResponse {
                result: Some(container_init_response::Result::Success(
                    ContainerInitSuccess {
                        container_id: "c1".to_string(),
                    },
                )),
            }),
            started: true,
            error: String::new(),
        }))
    }

    async fn init(
        &self,
        _: Request<boxlite_shared::GuestInitRequest>,
    ) -> Result<Response<boxlite_shared::GuestInitResponse>, Status> {
        Ok(Response::new(boxlite_shared::GuestInitResponse {
            result: Some(boxlite_shared::guest_init_response::Result::Success(
                boxlite_shared::GuestInitSuccess {},
            )),
        }))
    }

    async fn ping(
        &self,
        _: Request<boxlite_shared::PingRequest>,
    ) -> Result<Response<boxlite_shared::PingResponse>, Status> {
        Ok(Response::new(boxlite_shared::PingResponse {
            version: "0.14.0".to_string(),
            safe_managed_volume_sub_path: true,
            records_boot_mounts: true,
        }))
    }

    async fn sync_clock(
        &self,
        _: Request<boxlite_shared::SyncClockRequest>,
    ) -> Result<Response<boxlite_shared::SyncClockResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn shutdown(
        &self,
        _: Request<boxlite_shared::ShutdownRequest>,
    ) -> Result<Response<boxlite_shared::ShutdownResponse>, Status> {
        Ok(Response::new(boxlite_shared::ShutdownResponse {}))
    }

    async fn quiesce(
        &self,
        _: Request<boxlite_shared::QuiesceRequest>,
    ) -> Result<Response<boxlite_shared::QuiesceResponse>, Status> {
        Ok(Response::new(boxlite_shared::QuiesceResponse {
            frozen_count: 0,
        }))
    }

    async fn thaw(
        &self,
        _: Request<boxlite_shared::ThawRequest>,
    ) -> Result<Response<boxlite_shared::ThawResponse>, Status> {
        Ok(Response::new(boxlite_shared::ThawResponse {
            thawed_count: 0,
        }))
    }

    async fn resize_filesystem(
        &self,
        _: Request<boxlite_shared::ResizeFilesystemRequest>,
    ) -> Result<Response<boxlite_shared::ResizeFilesystemResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }
}

#[tonic::async_trait]
impl ContainerService for BootstrapRegressionGuest {
    async fn init(
        &self,
        request: Request<ContainerInitRequest>,
    ) -> Result<Response<ContainerInitResponse>, Status> {
        let container_id = request.into_inner().container_id;
        Ok(Response::new(ContainerInitResponse {
            result: Some(container_init_response::Result::Success(
                ContainerInitSuccess { container_id },
            )),
        }))
    }

    async fn start(
        &self,
        request: Request<ContainerStartRequest>,
    ) -> Result<Response<ContainerStartResponse>, Status> {
        self.container_start_calls.fetch_add(1, Ordering::SeqCst);
        let container_id = request.into_inner().container_id;
        Ok(Response::new(ContainerStartResponse {
            result: Some(container_start_response::Result::Success(
                ContainerStartSuccess { container_id },
            )),
        }))
    }

    async fn mount(
        &self,
        _: Request<boxlite_shared::ContainerMountRequest>,
    ) -> Result<Response<boxlite_shared::ContainerMountResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn detach(
        &self,
        _: Request<boxlite_shared::ContainerDetachRequest>,
    ) -> Result<Response<boxlite_shared::ContainerDetachResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }
}

async fn spawn_bootstrap_regression_guest(
    guest: BootstrapRegressionGuest,
) -> (GuestSession, JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind regression guest");
    let port = listener.local_addr().expect("local addr").port();
    let peer = guest.clone();
    let server = tokio::spawn(async move {
        Server::builder()
            .add_service(boxlite_shared::GuestServer::new(peer.clone()))
            .add_service(ContainerServer::new(peer))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await
            .expect("serve regression guest");
    });
    (GuestSession::new(BoxTransport::tcp(port)), server)
}

#[tokio::test]
async fn legacy_detached_boot_overlapping_shutdown_runs_default_command_once_and_recovers() {
    use crate::litebox::init::GuestInitTask;
    use crate::pipeline::PipelineTask;

    let guest = BootstrapRegressionGuest {
        bootstrap_unimplemented: true,
        ..Default::default()
    };
    let (guest_session, server) = spawn_bootstrap_regression_guest(guest.clone()).await;

    let temp_dir = TempDir::new_in("/tmp").expect("create temp dir");
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: temp_dir.path().to_path_buf(),
        image_registries: vec![],
        ..Default::default()
    })
    .expect("create runtime");
    let id = BoxIDMint::mint();
    let config = BoxConfig {
        id: id.clone(),
        name: None,
        created_at: Utc::now(),
        container: ContainerRuntimeConfig {
            id: ContainerID::new(),
        },
        options: BoxOptions {
            rootfs: RootfsSpec::Image("alpine:latest".into()),
            detach: true,
            auto_delete: Some(0),
            ..Default::default()
        },
        engine_kind: VmmKind::Libkrun,
        box_home: runtime.layout.boxes_dir().join(id.as_str()),
    };
    std::fs::create_dir_all(&config.box_home).expect("create box home");

    let mut state = BoxState::new();
    state.status = BoxStatus::Configured;
    let lock_id = runtime.lock_manager.allocate().expect("allocate lock");
    runtime
        .disk_lock_manager
        .allocate_and_retrieve(lock_id)
        .unwrap();
    state.set_lock_id(lock_id);
    runtime
        .box_manager
        .add_box(&config, &state)
        .expect("persist box");

    let box_impl = Arc::new(BoxImpl::new(
        config.clone(),
        state,
        runtime.clone(),
        runtime.shutdown_token.child_token(),
    ));
    std::fs::write(
        box_impl.layout.pid_file_path(),
        std::process::id().to_string(),
    )
    .expect("write pid file");

    let mut ctx = crate::litebox::init::InitPipelineContext::new(
        config.clone(),
        runtime.clone(),
        false,
        false,
        None,
    );
    ctx.guard.set_box_state(Arc::clone(&box_impl.state));
    let stop_calls = Arc::new(AtomicUsize::new(0));
    ctx.guard.set_handler(Box::new(RecordingStopHandler {
        pid: std::process::id(),
        stop_calls,
    }));
    ctx.guest_session = Some(guest_session.clone());
    ctx.container_image_config = Some(crate::images::ContainerImageConfig::default());
    ctx.volume_mgr = Some(crate::volumes::GuestVolumeManager::new());
    ctx.rootfs_init = Some(crate::portal::interfaces::ContainerRootfsInitConfig::Merged);
    ctx.container_mounts = Some(Vec::new());
    ctx.container_disk = Some(Disk::new(
        temp_dir.path().join("container.qcow2"),
        DiskFormat::Qcow2,
        true,
    ));
    let ctx = Arc::new(tokio::sync::Mutex::new(ctx));

    let bootstrap_guard = box_impl.bootstrap_shutdown_guard(true, Duration::from_secs(30));
    // Simulate runtime.shutdown() overlapping the detached boot.
    box_impl.shutdown_token.cancel();

    let started = Arc::new(AtomicBool::new(false));
    Box::new(GuestInitTask {
        auto_start: true,
        started: Arc::clone(&started),
        shutdown_token: bootstrap_guard.token(),
    })
    .run(Arc::clone(&ctx))
    .await
    .expect("legacy detached boot must complete despite overlapping runtime shutdown");

    assert!(
        started.load(Ordering::Relaxed),
        "legacy fallback must auto-start container and report started=true"
    );
    assert_eq!(
        guest.container_start_calls.load(Ordering::SeqCst),
        1,
        "legacy fallback must execute Container.Start for default command"
    );

    let built = {
        let mut guard = ctx.lock().await;
        crate::litebox::init::BuiltBox::from_context(
            &mut guard,
            BoxStatus::Configured,
            BoxMetricsStorage::new(),
            started.load(Ordering::Relaxed),
        )
        .expect("build BuiltBox")
    };
    let (_live_state, committed_started) = box_impl
        .commit_built_box(built, false, true, &bootstrap_guard.token())
        .expect("detached legacy boot must commit Running");
    assert!(committed_started);
    assert_eq!(box_impl.state.read().status, BoxStatus::Running);

    // Simulate recovery on a fresh runtime handle adopting the Running box:
    // drop the old runtime (releasing the home directory lock) first, then
    // verify start() sees container_start already set and returns Ok(())
    // without re-running Container.Start.
    drop(ctx);
    drop(_live_state);
    drop(box_impl);
    drop(runtime);
    let adopted_runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: temp_dir.path().to_path_buf(),
        image_registries: vec![],
        ..Default::default()
    })
    .expect("create recovery runtime");
    let (adopted_config, adopted_state) = adopted_runtime
        .box_manager
        .box_by_id(&config.id)
        .expect("load persisted box")
        .expect("persisted running box must exist");
    let adopted_box = Arc::new(BoxImpl::new(
        adopted_config.clone(),
        adopted_state,
        adopted_runtime.clone(),
        adopted_runtime.shutdown_token.child_token(),
    ));
    let mut adopt_ctx = crate::litebox::init::InitPipelineContext::new(
        adopted_config,
        adopted_runtime,
        false,
        true,
        None,
    );
    adopt_ctx.guard.disarm();
    adopt_ctx
        .guard
        .set_box_state(Arc::clone(&adopted_box.state));
    adopt_ctx.guard.set_handler(Box::new(RecordingStopHandler {
        pid: std::process::id(),
        stop_calls: Arc::new(AtomicUsize::new(0)),
    }));
    adopt_ctx.guest_session = Some(guest_session);
    adopt_ctx.container_disk = Some(Disk::new(
        temp_dir.path().join("container.qcow2"),
        DiskFormat::Qcow2,
        true,
    ));
    let adopt_built = crate::litebox::init::BuiltBox::from_context(
        &mut adopt_ctx,
        BoxStatus::Running,
        BoxMetricsStorage::new(),
        false,
    )
    .expect("build adopted BuiltBox");
    let (adopted_live, _) = adopted_box
        .commit_built_box(adopt_built, true, false, &CancellationToken::new())
        .expect("commit adopted Running box");
    adopted_box.live.set(adopted_live).ok();

    adopted_box
        .start()
        .await
        .expect("adopted start() must succeed");
    assert_eq!(
        guest.container_start_calls.load(Ordering::SeqCst),
        1,
        "default command must have executed once during initial boot and not twice on adoption"
    );

    server.abort();
}

#[tokio::test]
async fn detached_bootstrap_grace_expiry_aborts_hung_guest_and_rolls_back_commit() {
    use crate::litebox::init::GuestInitTask;
    use crate::pipeline::PipelineTask;

    // 1. Hung Guest.Bootstrap returns Err(Stopped) once bounded grace expires.
    let guest = BootstrapRegressionGuest {
        hang_bootstrap: true,
        ..Default::default()
    };
    let (guest_session, server) = spawn_bootstrap_regression_guest(guest.clone()).await;

    let temp_dir = TempDir::new_in("/tmp").expect("create temp dir");
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: temp_dir.path().to_path_buf(),
        image_registries: vec![],
        ..Default::default()
    })
    .expect("create runtime");
    let id = BoxIDMint::mint();
    let config = BoxConfig {
        id: id.clone(),
        name: None,
        created_at: Utc::now(),
        container: ContainerRuntimeConfig {
            id: ContainerID::new(),
        },
        options: BoxOptions {
            rootfs: RootfsSpec::Image("alpine:latest".into()),
            detach: true,
            auto_delete: Some(0),
            ..Default::default()
        },
        engine_kind: VmmKind::Libkrun,
        box_home: runtime.layout.boxes_dir().join(id.as_str()),
    };
    std::fs::create_dir_all(&config.box_home).expect("create box home");

    let mut state = BoxState::new();
    state.status = BoxStatus::Configured;
    let lock_id = runtime.lock_manager.allocate().expect("allocate lock");
    runtime
        .disk_lock_manager
        .allocate_and_retrieve(lock_id)
        .unwrap();
    state.set_lock_id(lock_id);
    runtime
        .box_manager
        .add_box(&config, &state)
        .expect("persist box");

    let box_impl = Arc::new(BoxImpl::new(
        config.clone(),
        state,
        runtime.clone(),
        runtime.shutdown_token.child_token(),
    ));
    let mut ctx =
        crate::litebox::init::InitPipelineContext::new(config, runtime, false, false, None);
    ctx.guard.disarm();
    ctx.guest_session = Some(guest_session);
    ctx.container_image_config = Some(crate::images::ContainerImageConfig::default());
    ctx.volume_mgr = Some(crate::volumes::GuestVolumeManager::new());
    ctx.rootfs_init = Some(crate::portal::interfaces::ContainerRootfsInitConfig::Merged);
    ctx.container_mounts = Some(Vec::new());
    let ctx = Arc::new(tokio::sync::Mutex::new(ctx));

    let guard = box_impl.bootstrap_shutdown_guard(true, Duration::from_millis(20));
    let shutdown_trigger = box_impl.shutdown_token.clone();
    let entered = Arc::clone(&guest.bootstrap_entered);
    tokio::spawn(async move {
        entered.notified().await;
        shutdown_trigger.cancel();
    });

    let started = Arc::new(AtomicBool::new(false));
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        Box::new(GuestInitTask {
            auto_start: true,
            started,
            shutdown_token: guard.token(),
        })
        .run(ctx),
    )
    .await
    .expect("hung Guest.Bootstrap must abort within bounded grace");
    assert!(
        matches!(result, Err(BoxliteError::Stopped(_))),
        "expired grace must abort hung bootstrap with Stopped: {result:?}"
    );
    server.abort();

    // 2. Expired grace also aborts commit_built_box, keeps CleanupGuard armed,
    //    stops the VM, and syncs DB + memory to Failed.
    let (box_impl, built, stop_calls, _commit_dir) = commit_test_box(
        BoxStatus::Configured,
        true,
        false,
        GuestSession::new(boxlite_shared::BoxTransport::tcp(1)),
    );
    std::fs::write(
        box_impl.layout.pid_file_path(),
        std::process::id().to_string(),
    )
    .expect("write pid file");
    let guard = box_impl.bootstrap_shutdown_guard(true, Duration::from_millis(20));
    box_impl.shutdown_token.cancel();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(guard.token().is_cancelled());

    let err = box_impl
        .commit_built_box(built, false, true, &guard.token())
        .err()
        .expect("expired detached grace must abort commit");
    assert!(matches!(err, BoxliteError::Stopped(_)), "{err:?}");
    assert_eq!(
        stop_calls.load(Ordering::SeqCst),
        1,
        "expired detached commit must keep CleanupGuard armed and stop handler"
    );
    assert_eq!(box_impl.state.read().status, BoxStatus::Failed);
    let (_, persisted) = box_impl
        .runtime
        .box_manager
        .box_by_id(box_impl.id())
        .expect("query box")
        .expect("box record preserved");
    assert_eq!(persisted.status, BoxStatus::Failed);
}
