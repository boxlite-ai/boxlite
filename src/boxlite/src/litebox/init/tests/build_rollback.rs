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
        network_policy: None,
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
    let op_lock = crate::lock::OwnedLockGuard::new_async(locker.clone()).await;
    let (_, ctx) = builder
        .with_operation_lock(op_lock)
        .prepare_context()
        .unwrap();
    let ready = ColdStart::prepare(ctx).await.unwrap();
    let writer = rusqlite::Connection::open(runtime.layout.db_dir().join("boxlite.db")).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let (release, wait) = std::sync::mpsc::channel();
    let watchdog = std::thread::spawn(move || {
        let progressed = wait.recv_timeout(Duration::from_secs(3)).is_ok();
        writer.execute_batch("ROLLBACK").unwrap();
        progressed
    });
    drop(ready);
    tokio::time::sleep(Duration::from_millis(30)).await;
    let blocked = crate::lock::LockGuard::try_new(locker.as_ref()).is_none();
    let _ = release.send(());
    assert!(
        watchdog.join().unwrap(),
        "abandoned result stalled the executor"
    );
    assert!(blocked, "lifecycle admission released before cleanup");
    let _retry = tokio::time::timeout(
        Duration::from_secs(3),
        crate::lock::OwnedLockGuard::new_async(locker),
    )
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

#[test]
fn build_outbound_control_error_awaits_failed_persistence_before_returning_even_when_blocking_pool_is_busy()
 {
    use crate::litebox::config::ContainerRuntimeConfig;
    use crate::runtime::{
        id::BoxIDMint,
        options::{BoxOptions, BoxliteOptions, RootfsSpec},
        rt_impl::RuntimeImpl,
        types::ContainerID,
    };

    let rt = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async {
        let home = tempfile::tempdir().unwrap();
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: home.path().into(),
            image_registries: vec![],
            ..Default::default()
        })
        .unwrap();
        let id = BoxIDMint::mint();
        let config = BoxConfig {
            network_policy: None,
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
        let lock_id = runtime.lock_manager.allocate().unwrap();
        state.set_lock_id(lock_id);
        runtime.box_manager.add_box(&config, &state).unwrap();
        let cached_state = Arc::new(parking_lot::RwLock::new(state.clone()));

        let locker = runtime.lock_manager.retrieve(lock_id).unwrap();
        let op_lock = crate::lock::OwnedLockGuard::new_async(Arc::clone(&locker)).await;

        // Corrupt stored outbound_control so `outbound_control(&id)` fails
        // while `save_box` (persisting Failed) still succeeds.
        {
            let db_path = home.path().join("db").join("boxlite.db");
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute(
                "UPDATE box_state SET json = json_set(json, '$.outbound_control', 'corrupted') WHERE id = ?1",
                [id.as_str()],
            )
            .unwrap();
        }

        // Saturate the 1-thread blocking pool so any fire-and-forget fallback
        // from `CleanupGuard::drop` would be delayed behind this task.
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let blocker = tokio::task::spawn_blocking(move || {
            let _ = started_tx.send(());
            let _ = release_rx.blocking_recv();
        });
        started_rx.await.unwrap();

        let builder = BoxBuilder::new(
            runtime.clone(),
            config,
            state,
            Some(Arc::clone(&cached_state)),
        )
        .unwrap()
        .with_operation_lock(op_lock);

        let mut build_fut = Box::pin(builder.build(false, CancellationToken::new()));
        std::future::poll_fn(|cx| {
            assert!(
                build_fut.as_mut().poll(cx).is_pending(),
                "build().await must wait for cleanup while blocking pool is saturated"
            );
            std::task::Poll::Ready(())
        })
        .await;

        let _ = release_tx.send(());
        let err = build_fut
            .await
            .err()
            .expect("corrupted outbound_control must fail build");
        assert!(
            err.to_string().contains("invalid outbound control"),
            "unexpected error: {err}"
        );

        // Must already be persisted & unlocked immediately when build().await returns.
        let persisted = runtime.box_manager.update_box(&id).unwrap();
        assert_eq!(
            persisted.status,
            BoxStatus::Failed,
            "build().await must await Failed persistence before returning Err"
        );
        assert!(persisted.error_reason.is_some());
        assert_eq!(cached_state.read().status, BoxStatus::Failed);
        assert!(
            crate::lock::LockGuard::try_new(locker.as_ref()).is_some(),
            "op_lock must already be released when build().await returns Err"
        );

        blocker.await.unwrap();
    });
}

#[test]
fn cancelled_detached_build_during_spawn_blocking_delays_shutdown_and_releases_runtime_lock() {
    use crate::experimental::{
        ExperimentalFeatures,
        custom_kernel::{KernelFormat, KernelOptions},
    };
    use crate::runtime::{
        BoxliteRuntime,
        options::{BoxOptions, BoxliteOptions, RootfsSpec},
    };
    use std::future::Future;
    use std::time::Duration;

    let rt = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async {
        let home = tempfile::tempdir().unwrap();
        let kernel_dir = tempfile::tempdir().unwrap();
        let kernel = kernel_dir.path().join("vmlinux");
        let initramfs = kernel_dir.path().join("initramfs.img");
        std::fs::write(&kernel, b"kernel bytes").unwrap();
        std::fs::write(&initramfs, b"initramfs bytes").unwrap();

        #[cfg(target_arch = "x86_64")]
        let format = KernelFormat::Elf;
        #[cfg(target_arch = "aarch64")]
        let format = KernelFormat::PeGz;
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        let format = KernelFormat::Raw;

        let features = ExperimentalFeatures::parse("custom-kernel").unwrap();
        let boxlite_rt = BoxliteRuntime::new_for_test_with_features(
            BoxliteOptions {
                home_dir: home.path().into(),
                image_registries: vec![],
                ..Default::default()
            },
            features,
        )
        .unwrap();

        let mut box_opts = BoxOptions {
            rootfs: RootfsSpec::RootfsPath(kernel_dir.path().to_string_lossy().into_owned()),
            detach: true,
            auto_delete: Some(0),
            ..Default::default()
        };
        box_opts.advanced.kernel = Some(
            KernelOptions::new(&kernel)
                .with_format(format)
                .with_initramfs(&initramfs),
        );
        let litebox = boxlite_rt.create(box_opts, None).await.unwrap();

        // Occupy the single blocking thread so BootAssetsTask's spawn_blocking
        // (which holds Arc<Mutex<InitPipelineContext>>) is queued in-flight
        // when we cancel the detached start.
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let blocker = tokio::task::spawn_blocking(move || {
            let _ = started_tx.send(());
            let _ = release_rx.recv();
        });
        started_rx.await.unwrap();

        let mut start_fut = Box::pin(litebox.start());
        std::future::poll_fn(|cx| {
            assert!(
                start_fut.as_mut().poll(cx).is_pending(),
                "litebox.start() must park while blocking pool is saturated"
            );
            std::task::Poll::Ready(())
        })
        .await;

        // Cancel the detached start while spawn_blocking still holds ctx_guard.
        drop(start_fut);

        let mut shutdown_fut = Box::pin(boxlite_rt.shutdown(Some(5)));
        let early_shutdown =
            tokio::time::timeout(Duration::from_millis(50), &mut shutdown_fut).await;
        assert!(
            early_shutdown.is_err(),
            "shutdown() must wait while cancelled build's spawn_blocking still holds InitPipelineContext, got: {:?}",
            early_shutdown
        );

        // Release the blocking pool so BootAssetsTask's spawn_blocking finishes,
        // drops ctx_guard, and CleanupGuard completes rollback.
        release_tx.send(()).unwrap();
        blocker.await.unwrap();

        shutdown_fut
            .await
            .expect("shutdown() must succeed after in-flight spawn_blocking completes");
        drop(litebox);
        drop(boxlite_rt);

        // Immediately reopening the same home_dir must succeed without RuntimeLock conflict.
        let reopened = BoxliteRuntime::new_for_test(BoxliteOptions {
            home_dir: home.path().into(),
            image_registries: vec![],
            ..Default::default()
        });
        assert!(
            reopened.is_ok(),
            "reopening home_dir after shutdown() must succeed, got: {:?}",
            reopened.err()
        );
    });
}

#[tokio::test]
async fn non_cancelled_build_does_not_block_shutdown() {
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
        network_policy: None,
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

    let builder = BoxBuilder::new(runtime.clone(), config, state, None).unwrap();
    let _ = builder
        .build(false, CancellationToken::new())
        .await
        .err()
        .expect("missing rootfs path must fail build");

    tokio::time::timeout(std::time::Duration::from_secs(1), runtime.shutdown(Some(5)))
        .await
        .expect("shutdown() must not hang after non-cancelled build completes")
        .expect("shutdown() must succeed");
    drop(runtime);

    let reopened = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().into(),
        image_registries: vec![],
        ..Default::default()
    });
    assert!(
        reopened.is_ok(),
        "reopening home_dir after shutdown() must succeed, got: {:?}",
        reopened.err()
    );
}
