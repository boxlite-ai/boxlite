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
    use std::time::Duration;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let host = format!("127.0.0.1:{}", addr.port());

    let server = tokio::spawn(async move {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let mut held = Vec::new();
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut req_line = String::new();
            let _ = BufReader::new(&mut stream).read_line(&mut req_line).await;
            let target = req_line.split_whitespace().nth(1).unwrap_or_default();
            if target.starts_with("/v2/acme/slow/manifests/") {
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: application/vnd.oci.image.manifest.v1+json\r\nContent-Length: 1024\r\n\r\n",
                    )
                    .await;
                held.push(stream);
            } else {
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                    )
                    .await;
            }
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
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel_token.cancel();
    });

    let result = tokio::time::timeout(Duration::from_secs(2), builder.build(false, token))
        .await
        .expect("build must abort promptly when shutdown token is cancelled");
    server.abort();

    let err = match result {
        Ok(_) => panic!("cancelled slow registry pull must fail build"),
        Err(err) => err,
    };
    assert!(
        matches!(err, BoxliteError::Stopped(_)),
        "expected Stopped error, got: {err:?}"
    );
    assert!(
        err.to_string()
            .contains("Container rootfs preparation cancelled"),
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

    let err = Box::new(VmmSpawnTask {
        shutdown_token: token,
    })
    .run(Arc::clone(&ctx))
    .await
    .expect_err("pre-cancelled VmmSpawnTask must abort before building config or spawning shim");

    assert!(
        matches!(err, BoxliteError::Stopped(_)),
        "expected Stopped error, got: {err:?}"
    );
    ctx.lock().await.guard.disarm();
}
