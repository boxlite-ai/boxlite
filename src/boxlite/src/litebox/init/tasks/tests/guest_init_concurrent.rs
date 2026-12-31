use super::tests::VersionedGuest;
use super::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

fn test_init_ctx(home: &std::path::Path) -> InitCtx {
    let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(
        crate::runtime::options::BoxliteOptions {
            home_dir: home.join("runtime"),
            ..Default::default()
        },
    )
    .unwrap();
    let id = crate::runtime::id::BoxIDMint::mint();
    let config = crate::litebox::config::BoxConfig {
        id: id.clone(),
        name: None,
        created_at: chrono::Utc::now(),
        container: crate::litebox::config::ContainerRuntimeConfig {
            id: crate::runtime::types::ContainerID::new(),
        },
        options: BoxOptions::default(),
        network_policy: None,
        engine_kind: crate::vmm::VmmKind::Libkrun,
        box_home: runtime.layout.boxes_dir().join(id.as_str()),
    };
    let mut ctx =
        crate::litebox::init::types::InitPipelineContext::new(config, runtime, false, false, None);
    ctx.guard.disarm();
    Arc::new(tokio::sync::Mutex::new(ctx))
}

async fn spawn_versioned_guest() -> (u16, VersionedGuest, tokio::task::JoinHandle<()>) {
    let guest = VersionedGuest {
        confirmation: None,
        version: "0.15.0",
        safe_managed_volume_sub_path: true,
        records_boot_mounts: true,
        bootstrap_status: tonic::Code::Ok,
        bootstrap_calls: Arc::default(),
        bootstrap_gate: None,
        ping_calls: Arc::default(),
        stall_link_ping: false,
        guest_init_calls: Arc::default(),
        container_init_calls: Arc::default(),
        container_mounts: Arc::default(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let peer = guest.clone();
    let server = tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(boxlite_shared::GuestServer::new(peer.clone()))
            .add_service(boxlite_shared::ContainerServer::new(peer))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await
            .unwrap();
    });
    (port, guest, server)
}

#[tokio::test]
async fn prepare_bootstrap_requires_prerequisite_tasks() {
    let home = tempfile::tempdir().unwrap();
    let ctx = test_init_ctx(home.path());

    let err = prepare_bootstrap(&ctx)
        .await
        .err()
        .expect("missing container_image_config must fail");
    assert!(matches!(err, BoxliteError::Internal(ref msg) if msg.contains("rootfs task")));

    ctx.lock().await.container_image_config = Some(crate::images::ContainerImageConfig::default());
    let err = prepare_bootstrap(&ctx)
        .await
        .err()
        .expect("missing volume_mgr must fail");
    assert!(matches!(err, BoxliteError::Internal(ref msg) if msg.contains("vmm_spawn task")));

    ctx.lock().await.volume_mgr = Some(crate::volumes::GuestVolumeManager::new());
    let err = prepare_bootstrap(&ctx)
        .await
        .err()
        .expect("missing rootfs_init must fail");
    assert!(matches!(err, BoxliteError::Internal(ref msg) if msg.contains("vmm_spawn task")));

    ctx.lock().await.rootfs_init =
        Some(crate::portal::interfaces::ContainerRootfsInitConfig::Merged);
    let err = prepare_bootstrap(&ctx)
        .await
        .err()
        .expect("missing container_mounts must fail");
    assert!(matches!(err, BoxliteError::Internal(ref msg) if msg.contains("vmm_spawn task")));
}

#[tokio::test]
async fn task_run_preserves_ctx_state_and_records_started() {
    let home = tempfile::tempdir().unwrap();
    let ctx = test_init_ctx(home.path());
    let (port, guest, server) = spawn_versioned_guest().await;

    {
        let mut guard = ctx.lock().await;
        guard.guest_session = Some(GuestSession::new(boxlite_shared::BoxTransport::tcp(port)));
        guard.container_image_config = Some(crate::images::ContainerImageConfig::default());
        guard.volume_mgr = Some(crate::volumes::GuestVolumeManager::new());
        guard.rootfs_init = Some(crate::portal::interfaces::ContainerRootfsInitConfig::Merged);
        guard.container_mounts = Some(Vec::new());
    }

    let started = Arc::new(AtomicBool::new(false));
    Box::new(GuestInitTask {
        auto_start: true,
        started: Arc::clone(&started),
        shutdown_token: CancellationToken::new(),
    })
    .run(Arc::clone(&ctx))
    .await
    .unwrap();
    server.abort();

    assert!(started.load(Ordering::Relaxed));
    assert_eq!(*guest.bootstrap_calls.lock().unwrap(), 1);
    let guard = ctx.lock().await;
    assert!(guard.guest_session.is_some());
    assert!(guard.volume_mgr.is_some());
    assert!(guard.rootfs_init.is_some());
    assert!(guard.container_mounts.is_some());
}

#[tokio::test]
async fn task_run_does_not_issue_rpc_when_prepare_bootstrap_fails() {
    let home = tempfile::tempdir().unwrap();
    let ctx = test_init_ctx(home.path());
    let (port, guest, server) = spawn_versioned_guest().await;

    {
        let mut guard = ctx.lock().await;
        guard.guest_session = Some(GuestSession::new(boxlite_shared::BoxTransport::tcp(port)));
        guard.container_image_config = Some(crate::images::ContainerImageConfig::default());
        guard.volume_mgr = Some(crate::volumes::GuestVolumeManager::new());
        // rootfs_init intentionally omitted so prepare_bootstrap fails.
    }

    let started = Arc::new(AtomicBool::new(false));
    let err = Box::new(GuestInitTask {
        auto_start: true,
        started: Arc::clone(&started),
        shutdown_token: CancellationToken::new(),
    })
    .run(Arc::clone(&ctx))
    .await
    .unwrap_err();
    server.abort();

    assert!(matches!(err, BoxliteError::Internal(ref msg) if msg.contains("vmm_spawn task")));
    assert!(!started.load(Ordering::Relaxed));
    assert_eq!(*guest.bootstrap_calls.lock().unwrap(), 0);
    assert_eq!(guest.ping_calls.load(Ordering::SeqCst), 0);
    assert_eq!(*guest.guest_init_calls.lock().unwrap(), 0);
    assert_eq!(*guest.container_init_calls.lock().unwrap(), 0);
}

#[tokio::test]
async fn task_run_skips_connect_and_rpc_when_shutdown_already_cancelled() {
    let home = tempfile::tempdir().unwrap();
    let ctx = test_init_ctx(home.path());
    let (port, guest, server) = spawn_versioned_guest().await;

    {
        let mut guard = ctx.lock().await;
        guard.guest_session = Some(GuestSession::new(boxlite_shared::BoxTransport::tcp(port)));
        guard.container_image_config = Some(crate::images::ContainerImageConfig::default());
        guard.volume_mgr = Some(crate::volumes::GuestVolumeManager::new());
        guard.rootfs_init = Some(crate::portal::interfaces::ContainerRootfsInitConfig::Merged);
        guard.container_mounts = Some(Vec::new());
    }

    let token = CancellationToken::new();
    token.cancel();
    let started = Arc::new(AtomicBool::new(false));
    let err = Box::new(GuestInitTask {
        auto_start: true,
        started: Arc::clone(&started),
        shutdown_token: token,
    })
    .run(Arc::clone(&ctx))
    .await
    .unwrap_err();
    server.abort();

    assert!(matches!(err, BoxliteError::Stopped(_)));
    assert!(!started.load(Ordering::Relaxed));
    assert_eq!(*guest.bootstrap_calls.lock().unwrap(), 0);
    assert_eq!(guest.ping_calls.load(Ordering::SeqCst), 0);
    assert_eq!(*guest.guest_init_calls.lock().unwrap(), 0);
    assert_eq!(*guest.container_init_calls.lock().unwrap(), 0);
}

#[tokio::test]
async fn task_run_requires_guest_session() {
    let home = tempfile::tempdir().unwrap();
    let ctx = test_init_ctx(home.path());
    let started = Arc::new(AtomicBool::new(false));

    let err = Box::new(GuestInitTask {
        auto_start: true,
        started: Arc::clone(&started),
        shutdown_token: CancellationToken::new(),
    })
    .run(ctx)
    .await
    .unwrap_err();

    assert!(matches!(err, BoxliteError::Internal(ref msg) if msg.contains("connect task")));
    assert!(!started.load(Ordering::Relaxed));
}

#[tokio::test]
async fn prepare_bootstrap_handles_native_disabled_network_and_nested_virt() {
    let home = tempfile::tempdir().unwrap();
    let ctx = test_init_ctx(home.path());
    let _shim = {
        let mut guard = ctx.lock().await;
        guard.config.engine_kind = crate::vmm::VmmKind::Native;
        guard.config.options.network = crate::runtime::options::NetworkSpec::Disabled;
        guard.config.options.advanced.nested_virtualization = true;
        let layout = guard
            .runtime
            .layout
            .box_layout(guard.config.id.as_str(), false)
            .unwrap();
        layout.prepare().unwrap();
        let (child, vm) = crate::vmm::controller::stand_in_shim(
            &layout,
            &guard.config.id,
            crate::vmm::VmmKind::Native,
        );
        guard.guard.set_vm(vm);
        guard.layout = Some(layout);
        guard.container_image_config = Some(crate::images::ContainerImageConfig::default());
        guard.volume_mgr = Some(crate::volumes::GuestVolumeManager::new());
        guard.rootfs_init = Some(crate::portal::interfaces::ContainerRootfsInitConfig::Merged);
        guard.container_mounts = Some(Vec::new());
        crate::litebox::box_impl::ChildGuard(child)
    };

    let bootstrap = prepare_bootstrap(&ctx).await.unwrap();
    assert!(bootstrap.guest.network.is_none());
    assert_eq!(bootstrap.container.devices.len(), 1);
    assert_eq!(bootstrap.container.devices[0].destination, "/dev/kvm");
}
