use super::*;

fn startup_fixture() -> (tempfile::TempDir, BoxBuilder) {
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
    let mut state = BoxState::new();
    state.set_lock_id(runtime.lock_manager.allocate().unwrap());
    runtime.box_manager.add_box(&config, &state).unwrap();
    let cached_state = Arc::new(parking_lot::RwLock::new(state.clone()));

    let builder = BoxBuilder::new(
        runtime.clone(),
        config,
        state,
        Some(Arc::clone(&cached_state)),
    )
    .unwrap();
    (home, builder)
}

#[tokio::test]
async fn outbound_abandoned_preflight_cleans_up_before_readmission() {
    use std::time::Duration;
    let (_home, builder) = startup_fixture();
    let runtime = builder.runtime.clone();
    let id = builder.config.id.clone();
    let locker = runtime
        .lock_manager
        .retrieve(builder.state.lock_id.unwrap())
        .unwrap();
    let admission = Arc::new(OwnedLockGuard::new_async(locker.clone()).await);
    let (_, ctx) = builder.prepare_context().unwrap();
    let ready = ColdStart::prepare(ctx, Some(admission.clone()))
        .await
        .unwrap();
    let writer = rusqlite::Connection::open(runtime.layout.db_dir().join("boxlite.db")).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let (release, wait) = std::sync::mpsc::channel();
    let watchdog = std::thread::spawn(move || {
        let progressed = wait.recv_timeout(Duration::from_secs(3)).is_ok();
        writer.execute_batch("ROLLBACK").unwrap();
        progressed
    });
    drop(admission);
    drop(ready);
    tokio::time::sleep(Duration::from_millis(30)).await;
    let blocked = crate::lock::LockGuard::try_new(locker.as_ref()).is_none();
    let _ = release.send(());
    assert!(
        watchdog.join().unwrap(),
        "abandoned result stalled the executor"
    );
    assert!(blocked, "lifecycle admission released before cleanup");
    let _retry = tokio::time::timeout(Duration::from_secs(3), OwnedLockGuard::new_async(locker))
        .await
        .unwrap();
    let state = runtime.box_manager.update_box(&id).unwrap();
    assert_eq!(state.status, BoxStatus::Failed);
    assert!(state.error_reason.unwrap().contains("startup canceled"));
}

#[tokio::test]
async fn build_failure_syncs_cached_box_state_to_failed() {
    let (_home, builder) = startup_fixture();
    let runtime = builder.runtime.clone();
    let id = builder.config.id.clone();
    let cached_state = builder.box_state.clone().unwrap();
    let err = builder
        .build(false, CancellationToken::new(), None)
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
