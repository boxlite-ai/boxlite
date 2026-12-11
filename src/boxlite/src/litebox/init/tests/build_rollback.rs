use super::*;

#[tokio::test]
async fn build_failure_syncs_cached_box_state_to_failed() {
    use crate::litebox::config::ContainerRuntimeConfig;
    use crate::runtime::{
        id::BoxIDMint,
        options::{BoxOptions, BoxliteOptions, RootfsSpec},
        rt_impl::RuntimeImpl,
        types::ContainerID,
    };

    let home = tempfile::tempdir().unwrap();
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().into(),
        image_registries: vec![],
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
            rootfs: RootfsSpec::RootfsPath("/nonexistent/boxlite/test/rootfs".into()),
            auto_delete: Some(0),
            ..Default::default()
        },
        engine_kind: crate::vmm::VmmKind::Libkrun,
        box_home: runtime.layout.boxes_dir().join(id.as_str()),
    };
    let state = BoxState::new();
    runtime.box_manager.add_box(&config, &state).unwrap();
    let cached_state = Arc::new(parking_lot::RwLock::new(state.clone()));

    let builder = BoxBuilder::new(
        runtime.clone(),
        config,
        state,
        Some(Arc::clone(&cached_state)),
    )
    .unwrap();
    let err = builder
        .build(false, CancellationToken::new())
        .await
        .err()
        .expect("missing rootfs path must fail build");
    assert!(!err.to_string().is_empty());

    let cached = cached_state.read();
    assert_eq!(cached.status, BoxStatus::Failed);
    assert!(cached.error_reason.is_some());

    let persisted = runtime.box_manager.update_box(&id).unwrap();
    assert_eq!(persisted.status, BoxStatus::Failed);
}

#[tokio::test]
async fn slow_registry_manifest_pull_aborts_on_shutdown_cancellation() {
    use crate::litebox::config::ContainerRuntimeConfig;
    use crate::runtime::{
        id::BoxIDMint,
        options::{BoxOptions, BoxliteOptions, ImageRegistry, RootfsSpec},
        rt_impl::RuntimeImpl,
        types::ContainerID,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use tokio::sync::Notify;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let host = format!("127.0.0.1:{}", addr.port());

    let manifest_requests = Arc::new(AtomicUsize::new(0));
    let headers_sent = Arc::new(Notify::new());
    let manifest_requests_srv = Arc::clone(&manifest_requests);
    let headers_sent_srv = Arc::clone(&headers_sent);

    let server = tokio::spawn(async move {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            let manifest_requests = Arc::clone(&manifest_requests_srv);
            let headers_sent = Arc::clone(&headers_sent_srv);
            let handle = tokio::spawn(async move {
                let mut reader = BufReader::new(stream);
                loop {
                    let mut req_line = String::new();
                    match reader.read_line(&mut req_line).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    loop {
                        let mut header_line = String::new();
                        match reader.read_line(&mut header_line).await {
                            Ok(0) | Err(_) => return,
                            Ok(_) if header_line == "\r\n" || header_line == "\n" => break,
                            Ok(_) => {}
                        }
                    }
                    let target = req_line.split_whitespace().nth(1).unwrap_or_default();
                    if target.contains("/manifests/") {
                        manifest_requests.fetch_add(1, Ordering::SeqCst);
                        let stream = reader.get_mut();
                        let _ = stream
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Type: application/vnd.oci.image.manifest.v1+json\r\nContent-Length: 4096\r\n\r\n",
                            )
                            .await;
                        let _ = stream.flush().await;
                        headers_sent.notify_one();
                        std::future::pending::<()>().await;
                    } else {
                        let stream = reader.get_mut();
                        let _ = stream
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                        let _ = stream.flush().await;
                        break;
                    }
                }
            });
            held.push(handle);
        }
    });

    let home = tempfile::tempdir().unwrap();
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().into(),
        image_registries: vec![ImageRegistry::http(&host)],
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
            rootfs: RootfsSpec::Image(format!("{host}/acme/slow:latest")),
            auto_delete: Some(0),
            detach: true,
            ..Default::default()
        },
        engine_kind: crate::vmm::VmmKind::Libkrun,
        box_home: runtime.layout.boxes_dir().join(id.as_str()),
    };
    let state = BoxState::new();
    runtime.box_manager.add_box(&config, &state).unwrap();
    let cached_state = Arc::new(parking_lot::RwLock::new(state.clone()));

    let builder = BoxBuilder::new(
        runtime.clone(),
        config.clone(),
        state,
        Some(Arc::clone(&cached_state)),
    )
    .unwrap();

    let token = CancellationToken::new();
    let cancel_token = token.clone();
    let headers_sent_waiter = Arc::clone(&headers_sent);
    tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(5), headers_sent_waiter.notified())
            .await
            .expect("registry must receive manifest request and send headers");
        cancel_token.cancel();
    });

    let result = tokio::time::timeout(Duration::from_secs(5), builder.build(false, token))
        .await
        .expect("build must abort promptly when shutdown token is cancelled");
    server.abort();

    assert!(
        manifest_requests.load(Ordering::SeqCst) >= 1,
        "manifest request must have reached the registry before cancellation"
    );
    let err = match result {
        Ok(_) => panic!("cancelled slow registry pull must fail build"),
        Err(err) => err,
    };
    assert!(
        matches!(err, BoxliteError::Stopped(_)),
        "expected Stopped error, got: {err:?}"
    );
    assert!(
        err.to_string().contains("container_rootfs_prep cancelled"),
        "expected ContainerRootfsTask cancellation, got: {err}"
    );
    assert!(
        !config.box_home.join("shim.pid").exists(),
        "VmmSpawnTask must not spawn shim after cancellation"
    );

    let cached = cached_state.read();
    assert_eq!(cached.status, BoxStatus::Failed);
    assert!(cached.error_reason.is_some());

    let persisted = runtime.box_manager.update_box(&id).unwrap();
    assert_eq!(persisted.status, BoxStatus::Failed);
}

#[tokio::test]
async fn vmm_spawn_task_aborts_when_shutdown_token_is_already_cancelled() {
    use crate::litebox::config::ContainerRuntimeConfig;
    use crate::pipeline::PipelineTask;
    use crate::runtime::{
        id::BoxIDMint,
        options::{BoxOptions, BoxliteOptions},
        rt_impl::RuntimeImpl,
        types::ContainerID,
    };

    let home = tempfile::tempdir().unwrap();
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().into(),
        image_registries: vec![],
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
            auto_delete: Some(0),
            ..Default::default()
        },
        engine_kind: crate::vmm::VmmKind::Libkrun,
        box_home: runtime.layout.boxes_dir().join(id.as_str()),
    };

    let ctx = Arc::new(Mutex::new(InitPipelineContext::new(
        config, runtime, false, false, None,
    )));
    let token = CancellationToken::new();
    token.cancel();
    ctx.lock().await.shutdown_token = token;

    let err = Box::new(VmmSpawnTask)
        .run(Arc::clone(&ctx))
        .await
        .expect_err(
            "pre-cancelled VmmSpawnTask must abort before building config or spawning shim",
        );

    assert!(
        matches!(err, BoxliteError::Stopped(_)),
        "expected Stopped error, got: {err:?}"
    );
    ctx.lock().await.guard.disarm();
}

#[tokio::test]
async fn guest_rootfs_task_aborts_when_shutdown_token_is_cancelled() {
    use crate::litebox::config::ContainerRuntimeConfig;
    use crate::pipeline::PipelineTask;
    use crate::rootfs::guest::GuestRootfs;
    use crate::runtime::{
        id::BoxIDMint,
        options::{BoxOptions, BoxliteOptions},
        rt_impl::RuntimeImpl,
        types::ContainerID,
    };
    use std::time::Duration;
    use tokio::sync::Notify;

    let home = tempfile::tempdir().unwrap();
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().into(),
        image_registries: vec![],
        ..Default::default()
    })
    .unwrap();
    let id = BoxIDMint::mint();
    let layout = runtime.layout.box_layout(id.as_str(), false).unwrap();
    layout.prepare().unwrap();
    let config = BoxConfig {
        id: id.clone(),
        name: None,
        created_at: chrono::Utc::now(),
        container: ContainerRuntimeConfig {
            id: ContainerID::new(),
        },
        options: BoxOptions {
            auto_delete: Some(0),
            ..Default::default()
        },
        engine_kind: crate::vmm::VmmKind::Libkrun,
        box_home: layout.root().to_path_buf(),
    };

    // Hold the shared guest_rootfs OnceCell lock indefinitely to simulate another
    // box initializing or pulling guest rootfs.
    let init_entered = Arc::new(Notify::new());
    let init_entered_bg = Arc::clone(&init_entered);
    let runtime_bg = Arc::clone(&runtime);
    let blocker = tokio::spawn(async move {
        let _ = runtime_bg
            .guest_rootfs
            .get_or_try_init(|| async move {
                init_entered_bg.notify_one();
                std::future::pending::<BoxliteResult<GuestRootfs>>().await
            })
            .await;
    });
    init_entered.notified().await;

    let token = CancellationToken::new();
    let mut init_ctx = InitPipelineContext::new(config, runtime, false, false, None);
    init_ctx.layout = Some(layout);
    init_ctx.shutdown_token = token.clone();
    let ctx = Arc::new(Mutex::new(init_ctx));

    let cancel_token = token.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        cancel_token.cancel();
    });

    let err = tokio::time::timeout(
        Duration::from_secs(2),
        Box::new(GuestRootfsTask).run(Arc::clone(&ctx)),
    )
    .await
    .expect("GuestRootfsTask must abort promptly when shutdown token is cancelled")
    .expect_err("cancelled GuestRootfsTask must return Stopped");
    blocker.abort();

    assert!(
        matches!(err, BoxliteError::Stopped(_)),
        "expected Stopped error, got: {err:?}"
    );
    ctx.lock().await.guard.disarm();
}

#[tokio::test]
async fn guest_connect_task_aborts_when_shutdown_token_is_cancelled() {
    use crate::litebox::config::ContainerRuntimeConfig;
    use crate::pipeline::PipelineTask;
    use crate::runtime::{
        id::BoxIDMint,
        options::{BoxOptions, BoxliteOptions},
        rt_impl::RuntimeImpl,
        types::ContainerID,
    };
    use boxlite_shared::BoxTransport;
    use std::time::Duration;

    let home = tempfile::tempdir().unwrap();
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().into(),
        image_registries: vec![],
        ..Default::default()
    })
    .unwrap();
    let id = BoxIDMint::mint();
    let layout = runtime.layout.box_layout(id.as_str(), false).unwrap();
    layout.prepare().unwrap();
    let config = BoxConfig {
        id: id.clone(),
        name: None,
        created_at: chrono::Utc::now(),
        container: ContainerRuntimeConfig {
            id: ContainerID::new(),
        },
        options: BoxOptions {
            auto_delete: Some(0),
            ..Default::default()
        },
        engine_kind: crate::vmm::VmmKind::Libkrun,
        box_home: layout.root().to_path_buf(),
    };
    let ready_socket_path = match config.ready_transport() {
        BoxTransport::Unix { socket_path } => socket_path,
        other => panic!("expected unix ready transport, got {other:?}"),
    };

    let token = CancellationToken::new();
    let mut init_ctx = InitPipelineContext::new(config, runtime, false, false, None);
    init_ctx.layout = Some(layout);
    init_ctx.shutdown_token = token.clone();
    let ctx = Arc::new(Mutex::new(init_ctx));

    let cancel_token = token.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        cancel_token.cancel();
        // A late ready signal after cancellation must not be accepted.
        tokio::time::sleep(Duration::from_millis(20)).await;
        let _ = tokio::net::UnixStream::connect(&ready_socket_path).await;
    });

    let err = tokio::time::timeout(
        Duration::from_secs(2),
        Box::new(GuestConnectTask).run(Arc::clone(&ctx)),
    )
    .await
    .expect("GuestConnectTask must abort promptly instead of waiting 30s")
    .expect_err("cancelled GuestConnectTask must return Stopped");

    assert!(
        matches!(err, BoxliteError::Stopped(_)),
        "expected Stopped error, got: {err:?}"
    );
    assert!(
        ctx.lock().await.guest_session.is_none(),
        "cancelled GuestConnectTask must not create guest_session"
    );
    ctx.lock().await.guard.disarm();
}
