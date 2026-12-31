use super::{
    ContainerRootfsPrepResult, create_cow_disk, image_for_restart, prepare_disk_rootfs,
    run_container_rootfs,
};
use crate::db::Database;
use crate::disk::{DiskFormat, read_backing_file_path};
use crate::images::test_support::{registry_answering, registry_serving, seed_cached_build};
use crate::images::{ImageDiskManager, ImageManager};
use crate::runtime::layout::{BoxFilesystemLayout, FsLayoutConfig};
use crate::runtime::options::{BoxliteOptions, ImageRegistry, RootfsSpec};
use crate::runtime::rt_impl::RuntimeImpl;
use boxlite_shared::errors::BoxliteError;
use sha2::{Digest, Sha256};

const FIRST: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";

#[tokio::test]
async fn prepare_disk_rootfs_and_spawn_blocking_create_cow_disk() {
    let host = registry_answering(404).await;
    let img_dir = tempfile::tempdir().unwrap();
    let db = Database::open(&img_dir.path().join("test.db")).unwrap();
    let images = ImageManager::new(
        img_dir.path().join("images"),
        db,
        vec![ImageRegistry::http(&host)],
        None,
    )
    .unwrap();
    let tag = format!("{host}/acme/app:v1");
    seed_cached_build(&images, &tag, FIRST).await;
    let image = image_for_restart(&images, &tag, None).await.unwrap();

    let dir = tempfile::tempdir().unwrap();
    let cache_dir = dir.path().join("disk-images");
    std::fs::create_dir_all(&cache_dir).unwrap();
    let mgr = ImageDiskManager::new(cache_dir.clone(), dir.path().to_path_buf(), 0);
    let digest = image.compute_image_digest();
    let cached = cache_dir.join(format!("{}-r0.ext4", digest.replace(':', "-")));
    let base_bytes = vec![0u8; 64 * 1024];
    std::fs::write(&cached, &base_bytes).unwrap();

    let prep = prepare_disk_rootfs(&mgr, &image).await.unwrap();
    let (base_path, size) = match &prep {
        ContainerRootfsPrepResult::DiskImage {
            base_disk_path,
            disk_size,
        } => (base_disk_path.clone(), *disk_size),
        _ => panic!("expected DiskImage"),
    };
    assert_eq!(base_path, cached.canonicalize().unwrap());
    assert_eq!(size, base_bytes.len() as u64);

    let box_dir = dir.path().join("box");
    let layout = BoxFilesystemLayout::new(box_dir, FsLayoutConfig::without_bind_mount(), false);
    std::fs::create_dir_all(layout.root()).unwrap();
    let layout_clone = layout.clone();
    let disk = tokio::task::spawn_blocking(move || create_cow_disk(&prep, &layout_clone, None))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(disk.path(), layout.disk_path());
    assert_eq!(disk.format(), DiskFormat::Qcow2);
    assert!(disk.path().exists());
    let _ = disk.leak();

    // Error propagation through spawn_blocking when backing path is relative.
    let bad_prep = ContainerRootfsPrepResult::DiskImage {
        base_disk_path: std::path::PathBuf::from("relative/base.ext4"),
        disk_size: 64 * 1024,
    };
    let bad_layout = BoxFilesystemLayout::new(
        dir.path().join("bad-box"),
        FsLayoutConfig::without_bind_mount(),
        false,
    );
    std::fs::create_dir_all(bad_layout.root()).unwrap();
    let err = tokio::task::spawn_blocking(move || create_cow_disk(&bad_prep, &bad_layout, None))
        .await
        .unwrap()
        .err()
        .unwrap();
    assert!(matches!(err, BoxliteError::Storage(_)));
}

#[tokio::test]
async fn run_container_rootfs_offloads_cow_disk_creation() {
    const MANIFEST_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";
    let config =
        br#"{"architecture":"amd64","os":"linux","config":{"Cmd":["ok"]},"rootfs":{"type":"layers","diff_ids":[]}}"#;
    let config_digest = format!("sha256:{}", hex::encode(Sha256::digest(config)));
    let manifest = serde_json::json!({
        "schemaVersion": 2,
        "mediaType": MANIFEST_TYPE,
        "config": {
            "mediaType": "application/vnd.oci.image.config.v1+json",
            "size": config.len(),
            "digest": config_digest,
        },
        "layers": [],
    })
    .to_string()
    .into_bytes();
    let digest = format!("sha256:{}", hex::encode(Sha256::digest(&manifest)));

    let host = registry_serving(vec![
        (
            format!("/v2/team/app/manifests/{digest}"),
            200,
            MANIFEST_TYPE,
            manifest,
        ),
        (
            format!("/v2/team/app/blobs/{config_digest}"),
            200,
            "application/json",
            config.to_vec(),
        ),
    ])
    .await;

    let home = tempfile::tempdir().unwrap();
    let home_dir = home.path().join("runtime");
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home_dir.clone(),
        image_registries: vec![ImageRegistry::http(&host)],
        ..Default::default()
    })
    .unwrap();

    // Pre-populate the cached ext4 image disk for empty-layers digest.
    let empty_layers_digest =
        "sha256-e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    let disk_images_dir = home_dir.join("images/disk-images");
    std::fs::create_dir_all(&disk_images_dir).unwrap();
    std::fs::write(
        disk_images_dir.join(format!("{empty_layers_digest}-r536870912.ext4")),
        vec![0u8; 64 * 1024],
    )
    .unwrap();

    let layout = BoxFilesystemLayout::new(
        home.path().join("box"),
        FsLayoutConfig::without_bind_mount(),
        false,
    );
    let mut test_ctx = crate::litebox::init::types::InitPipelineContext::new(
        crate::litebox::config::BoxConfig {
            id: crate::runtime::id::BoxIDMint::mint(),
            name: None,
            created_at: chrono::Utc::now(),
            container: crate::litebox::config::ContainerRuntimeConfig {
                id: crate::runtime::types::ContainerID::new(),
            },
            options: crate::runtime::options::BoxOptions::default(),
            network_policy: None,
            engine_kind: crate::vmm::VmmKind::Libkrun,
            box_home: layout.root().to_path_buf(),
        },
        runtime.clone(),
        false,
        false,
        None,
    );
    test_ctx.guard.disarm();
    let test_ctx = std::sync::Arc::new(tokio::sync::Mutex::new(test_ctx));

    let (image_config, disk, base_disk, resolved) = run_container_rootfs(
        &test_ctx,
        &RootfsSpec::Image(format!("{host}/team/app@{digest}")),
        &[],
        &runtime,
        &layout,
        false,
        None,
        None,
        None,
        None,
        None,
        None,
        false,
    )
    .await
    .unwrap();

    let disk = disk.expect("disk should be created when defer_cow_disk is false");
    assert!(base_disk.is_none());
    assert_eq!(image_config.final_cmd(), ["ok"]);
    assert_eq!(disk.path(), layout.disk_path());
    assert_eq!(disk.format(), DiskFormat::Qcow2);
    assert!(disk.path().exists());
    assert!(resolved.is_some());
    let _ = disk.leak();
}

#[test]
fn cancelled_container_rootfs_retains_op_lock_and_persists_resolved_image_after_cow_write() {
    use crate::litebox::init::tasks::ContainerRootfsTask;
    use crate::pipeline::PipelineTask;
    use std::future::Future;
    use std::sync::Arc;
    use std::task::{Context, Poll, Waker};
    use std::time::Duration;

    let rt = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async {
        const MANIFEST_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";
        let config_bytes =
            br#"{"architecture":"amd64","os":"linux","config":{"Cmd":["ok"]},"rootfs":{"type":"layers","diff_ids":[]}}"#;
        let config_digest = format!("sha256:{}", hex::encode(Sha256::digest(config_bytes)));
        let manifest = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": MANIFEST_TYPE,
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "size": config_bytes.len(),
                "digest": config_digest,
            },
            "layers": [],
        })
        .to_string()
        .into_bytes();
        let digest = format!("sha256:{}", hex::encode(Sha256::digest(&manifest)));

        let host = registry_serving(vec![
            (
                format!("/v2/team/app/manifests/{digest}"),
                200,
                MANIFEST_TYPE,
                manifest,
            ),
            (
                format!("/v2/team/app/blobs/{config_digest}"),
                200,
                "application/json",
                config_bytes.to_vec(),
            ),
        ])
        .await;

        let home = tempfile::tempdir().unwrap();
        let home_dir = home.path().join("runtime");
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: home_dir.clone(),
            image_registries: vec![ImageRegistry::http(&host)],
            ..Default::default()
        })
        .unwrap();

        let empty_layers_digest =
            "sha256-e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let disk_images_dir = home_dir.join("images/disk-images");
        std::fs::create_dir_all(&disk_images_dir).unwrap();
        std::fs::write(
            disk_images_dir.join(format!("{empty_layers_digest}-r536870912.ext4")),
            vec![0u8; 64 * 1024],
        )
        .unwrap();

        let image_ref = format!("{host}/team/app@{digest}");
        // Warm the in-memory verified image cache before saturating the
        // blocking pool so the task reaches `create_cow_disk`'s `spawn_blocking`
        // without blocking on earlier `tokio::fs` calls.
        runtime.image_manager.pull(&image_ref).await.unwrap();

        let id = crate::runtime::id::BoxIDMint::mint();
        let layout = BoxFilesystemLayout::new(
            home.path().join("box"),
            FsLayoutConfig::without_bind_mount(),
            false,
        );
        std::fs::create_dir_all(layout.root()).unwrap();

        let config = crate::litebox::config::BoxConfig {
            network_policy: None,
            id: id.clone(),
            name: None,
            created_at: chrono::Utc::now(),
            container: crate::litebox::config::ContainerRuntimeConfig {
                id: crate::runtime::types::ContainerID::new(),
            },
            options: crate::runtime::options::BoxOptions {
                rootfs: RootfsSpec::Image(image_ref),
                ..Default::default()
            },
            engine_kind: crate::vmm::VmmKind::Libkrun,
            box_home: layout.root().to_path_buf(),
        };
        let mut state = crate::runtime::types::BoxState::new();
        let lock_id = runtime.lock_manager.allocate().unwrap();
        state.set_lock_id(lock_id);
        runtime.box_manager.add_box(&config, &state).unwrap();

        let locker = runtime.lock_manager.retrieve(lock_id).unwrap();
        let op_lock = crate::lock::OwnedLockGuard::new_async(Arc::clone(&locker)).await;

        let mut ctx = crate::litebox::init::types::InitPipelineContext::new(
            config,
            runtime.clone(),
            false,
            false,
            None,
        );
        ctx.layout = Some(layout.clone());
        ctx.guard.set_operation_lock(op_lock);
        let ctx = Arc::new(tokio::sync::Mutex::new(ctx));
        let ctx_weak = Arc::downgrade(&ctx);

        // Pre-occupy the single blocking thread so `create_cow_disk` queues
        // behind `blocker`, letting us cancel deterministically mid-flight.
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let blocker = tokio::task::spawn_blocking(move || {
            let _ = started_tx.send(());
            let _ = release_rx.recv();
        });
        started_rx.await.unwrap();

        let mut task_fut = Box::pin(Box::new(ContainerRootfsTask).run(Arc::clone(&ctx)));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(
            matches!(task_fut.as_mut().poll(&mut cx), Poll::Pending),
            "ContainerRootfsTask should park waiting for spawn_blocking create_cow_disk"
        );

        // Cancel the task and drop the caller's ctx handle while `create_cow_disk`
        // is still pending on the blocking pool.
        drop(task_fut);
        drop(ctx);

        assert_eq!(
            ctx_weak.strong_count(),
            1,
            "in-flight COW disk spawn_blocking must retain InitCtx (and CleanupGuard/op_lock) until write completes"
        );
        assert!(
            crate::lock::LockGuard::try_new(locker.as_ref()).is_none(),
            "op_lock must remain held while COW disk write is in-flight"
        );
        assert!(
            !layout.disk_path().exists(),
            "COW disk should not exist before blocker releases"
        );

        // Unblock the blocking worker: COW disk creation finishes, registers
        // `resolved_image` on `guard`, and only then drops `InitCtx` to run
        // rollback and release `op_lock`.
        release_tx.send(()).unwrap();
        blocker.await.unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let unlocked = crate::lock::LockGuard::try_new(locker.as_ref()).is_some();
            let failed = runtime
                .box_manager
                .update_box(&id)
                .is_ok_and(|s| s.status == crate::litebox::BoxStatus::Failed);
            if unlocked && failed {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for rollback after COW disk write finished"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        assert!(
            layout.disk_path().exists(),
            "in-flight COW disk creation should have completed"
        );
        assert_eq!(ctx_weak.strong_count(), 0);
        let persisted = runtime.box_manager.update_box(&id).unwrap();
        assert_eq!(persisted.status, crate::litebox::BoxStatus::Failed);
        assert_eq!(
            persisted
                .resolved_image
                .as_ref()
                .map(|r| r.manifest_digest.as_str()),
            Some(digest.as_str()),
            "resolved_image must be recorded on guard and persisted with Failed when COW disk succeeds after cancellation"
        );
    });
}

#[test]
fn create_cow_disk_replaces_stale_disk_with_new_base() {
    let dir = tempfile::tempdir().unwrap();
    let base_v1_raw = dir.path().join("base_v1.qcow2");
    let base_v2_raw = dir.path().join("base_v2.qcow2");
    std::fs::write(&base_v1_raw, vec![0u8; 64 * 1024]).unwrap();
    std::fs::write(&base_v2_raw, vec![0u8; 64 * 1024]).unwrap();
    let base_v1 = base_v1_raw.canonicalize().unwrap();
    let base_v2 = base_v2_raw.canonicalize().unwrap();

    let layout = BoxFilesystemLayout::new(
        dir.path().join("box"),
        FsLayoutConfig::without_bind_mount(),
        false,
    );
    std::fs::create_dir_all(layout.root()).unwrap();

    // Simulate a leftover COW disk from a failed first cold start pointing to base_v1.
    let prep_v1 = ContainerRootfsPrepResult::DiskImage {
        base_disk_path: base_v1.clone(),
        disk_size: 64 * 1024,
    };
    let stale_disk = create_cow_disk(&prep_v1, &layout, None).unwrap();
    let _ = stale_disk.leak();
    assert_eq!(
        read_backing_file_path(&layout.disk_path())
            .unwrap()
            .as_deref(),
        Some(base_v1.to_str().unwrap())
    );

    // Retry with !reuse_rootfs enters create_cow_disk with base_v2 and must atomically replace it.
    let prep_v2 = ContainerRootfsPrepResult::DiskImage {
        base_disk_path: base_v2.clone(),
        disk_size: 64 * 1024,
    };
    let rebuilt_disk = create_cow_disk(&prep_v2, &layout, None).unwrap();
    assert_eq!(rebuilt_disk.path(), layout.disk_path());
    assert_eq!(rebuilt_disk.format(), DiskFormat::Qcow2);
    let _ = rebuilt_disk.leak();

    assert_eq!(
        read_backing_file_path(&layout.disk_path())
            .unwrap()
            .as_deref(),
        Some(base_v2.to_str().unwrap())
    );

    let entries: Vec<_> = std::fs::read_dir(layout.disk_path().parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        entries,
        vec![
            layout
                .disk_path()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        ]
    );
}

#[tokio::test]
async fn local_rootfs_failed_start_after_disk_publish_persists_initialized_and_reuses_disk() {
    use crate::litebox::BoxStatus;
    use crate::litebox::config::{BoxConfig, ContainerRuntimeConfig};
    use crate::litebox::init::{BoxBuilder, ContainerRootfsTask};
    use crate::pipeline::PipelineTask;
    use crate::runtime::id::BoxIDMint;
    use crate::runtime::options::BoxOptions;
    use crate::runtime::types::{BoxState, ContainerID};
    use boxlite_shared::errors::BoxliteError;
    use std::os::unix::fs::MetadataExt;
    use std::sync::Arc;

    const MANIFEST_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";
    let home = tempfile::tempdir().unwrap();
    let home_dir = home.path().join("runtime");
    let bundle_dir = home.path().join("local-bundle");
    let blobs_dir = bundle_dir.join("blobs/sha256");
    std::fs::create_dir_all(&blobs_dir).unwrap();

    let config_bytes = br#"{"architecture":"amd64","os":"linux","config":{"Cmd":["local-ok"]},"rootfs":{"type":"layers","diff_ids":[]}}"#;
    let config_hex = hex::encode(Sha256::digest(config_bytes));
    let config_digest = format!("sha256:{config_hex}");
    std::fs::write(blobs_dir.join(&config_hex), config_bytes).unwrap();

    let manifest_bytes = serde_json::json!({
        "schemaVersion": 2,
        "mediaType": MANIFEST_TYPE,
        "config": {
            "mediaType": "application/vnd.oci.image.config.v1+json",
            "size": config_bytes.len(),
            "digest": config_digest,
        },
        "layers": [],
    })
    .to_string()
    .into_bytes();
    let manifest_hex = hex::encode(Sha256::digest(&manifest_bytes));
    let manifest_digest = format!("sha256:{manifest_hex}");
    std::fs::write(blobs_dir.join(&manifest_hex), &manifest_bytes).unwrap();

    std::fs::write(
        bundle_dir.join("oci-layout"),
        br#"{"imageLayoutVersion":"1.0.0"}"#,
    )
    .unwrap();
    std::fs::write(
        bundle_dir.join("index.json"),
        serde_json::json!({
            "schemaVersion": 2,
            "manifests": [{
                "mediaType": MANIFEST_TYPE,
                "digest": manifest_digest,
                "size": manifest_bytes.len(),
            }],
        })
        .to_string(),
    )
    .unwrap();

    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home_dir.clone(),
        image_registries: vec![],
        ..Default::default()
    })
    .unwrap();

    let empty_layers_digest =
        "sha256-e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    let disk_images_dir = home_dir.join("images/disk-images");
    std::fs::create_dir_all(&disk_images_dir).unwrap();
    std::fs::write(
        disk_images_dir.join(format!("{empty_layers_digest}-r536870912.ext4")),
        vec![0u8; 64 * 1024],
    )
    .unwrap();

    let id = BoxIDMint::mint();
    let layout = runtime.layout.box_layout(id.as_str(), false).unwrap();
    std::fs::create_dir_all(layout.root()).unwrap();
    let config = BoxConfig {
        network_policy: None,
        id: id.clone(),
        name: None,
        created_at: chrono::Utc::now(),
        container: ContainerRuntimeConfig {
            id: ContainerID::new(),
        },
        options: BoxOptions {
            rootfs: RootfsSpec::RootfsPath(bundle_dir.to_string_lossy().into_owned()),
            auto_delete: Some(0),
            ..Default::default()
        },
        engine_kind: crate::vmm::VmmKind::Libkrun,
        box_home: layout.root().to_path_buf(),
    };
    let mut initial_state = BoxState::new();
    initial_state.set_lock_id(runtime.lock_manager.allocate().unwrap());
    assert_eq!(initial_state.rootfs_initialized, Some(false));
    runtime
        .box_manager
        .add_box(&config, &initial_state)
        .unwrap();
    let cached_state = Arc::new(parking_lot::RwLock::new(initial_state.clone()));

    let original_ino = {
        let (_, mut ctx) = BoxBuilder::new(
            runtime.clone(),
            config.clone(),
            initial_state,
            Some(Arc::clone(&cached_state)),
        )
        .unwrap()
        .prepare_context()
        .unwrap();
        assert!(!ctx.reuse_rootfs);
        ctx.layout = Some(layout.clone());
        let ctx = Arc::new(tokio::sync::Mutex::new(ctx));

        Box::new(ContainerRootfsTask)
            .run(Arc::clone(&ctx))
            .await
            .unwrap();
        let disk_path = layout.disk_path();
        assert!(disk_path.exists());
        let after_publish = runtime.box_manager.update_box(&id).unwrap();
        assert_eq!(
            after_publish.rootfs_initialized,
            Some(true),
            "rootfs_initialized must be persisted immediately after publishing the disk"
        );

        let ino = std::fs::metadata(&disk_path).unwrap().ino();
        // Simulate failure after disk publish, before commit of Running.
        {
            let mut guard_ctx = ctx.lock().await;
            guard_ctx
                .guard
                .set_last_error(&BoxliteError::Internal("simulated failure".into()));
            let _ = guard_ctx.guard.cleanup().await;
        }
        ino
    };

    let failed_state = runtime.box_manager.update_box(&id).unwrap();
    assert_eq!(failed_state.status, BoxStatus::Failed);
    assert!(failed_state.started_at.is_none());
    assert!(failed_state.resolved_image.is_none());
    assert_eq!(failed_state.rootfs_initialized, Some(true));
    assert_eq!(cached_state.read().rootfs_initialized, Some(true));

    let (_, mut retry_ctx) = BoxBuilder::new(
        runtime.clone(),
        config,
        failed_state,
        Some(Arc::clone(&cached_state)),
    )
    .unwrap()
    .prepare_context()
    .unwrap();
    assert!(
        retry_ctx.reuse_rootfs,
        "retry after local rootfs disk publish must reuse the initialized disk"
    );
    retry_ctx.layout = Some(layout.clone());
    retry_ctx.guard.disarm();
    let retry_ctx = Arc::new(tokio::sync::Mutex::new(retry_ctx));
    Box::new(ContainerRootfsTask)
        .run(Arc::clone(&retry_ctx))
        .await
        .unwrap();
    assert_eq!(
        std::fs::metadata(layout.disk_path()).unwrap().ino(),
        original_ino,
        "retry must reuse the existing disk instead of replacing it"
    );
}

#[test]
fn dropping_staged_cow_disk_leaves_existing_disk_untouched_and_cleans_temp() {
    let dir = tempfile::tempdir().unwrap();
    let base_raw = dir.path().join("base.ext4");
    std::fs::write(&base_raw, vec![0u8; 64 * 1024]).unwrap();
    let base = base_raw.canonicalize().unwrap();

    let layout = BoxFilesystemLayout::new(
        dir.path().join("box"),
        FsLayoutConfig::without_bind_mount(),
        false,
    );
    let disks_dir = layout.disk_path().parent().unwrap().to_path_buf();
    std::fs::create_dir_all(&disks_dir).unwrap();
    std::fs::write(layout.disk_path(), b"winner-disk").unwrap();

    let prep = ContainerRootfsPrepResult::DiskImage {
        base_disk_path: base,
        disk_size: 64 * 1024,
    };
    let staged = super::stage_cow_disk(&prep, &layout, None).unwrap();
    assert!(staged.temp_disk.path().exists());
    drop(staged);

    assert_eq!(std::fs::read(layout.disk_path()).unwrap(), b"winner-disk");
    let entries: Vec<_> = std::fs::read_dir(&disks_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        entries,
        vec![
            layout
                .disk_path()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        ]
    );
}

#[test]
fn staged_cow_disk_publish_replaces_target_and_cleans_temp() {
    let dir = tempfile::tempdir().unwrap();
    let base_raw = dir.path().join("base.ext4");
    std::fs::write(&base_raw, vec![0u8; 64 * 1024]).unwrap();
    let base = base_raw.canonicalize().unwrap();

    let layout = BoxFilesystemLayout::new(
        dir.path().join("box"),
        FsLayoutConfig::without_bind_mount(),
        false,
    );
    let disks_dir = layout.disk_path().parent().unwrap().to_path_buf();
    std::fs::create_dir_all(&disks_dir).unwrap();
    std::fs::write(layout.disk_path(), b"stale-disk").unwrap();

    let prep = ContainerRootfsPrepResult::DiskImage {
        base_disk_path: base.clone(),
        disk_size: 64 * 1024,
    };
    let staged = super::stage_cow_disk(&prep, &layout, None).unwrap();
    let temp_path = staged.temp_disk.path().to_path_buf();
    assert!(temp_path.exists());

    let published = staged.publish().unwrap();
    assert_eq!(published.path(), layout.disk_path());
    assert_eq!(published.format(), DiskFormat::Qcow2);
    assert!(layout.disk_path().exists());
    assert!(!temp_path.exists());
    assert_eq!(
        read_backing_file_path(&layout.disk_path())
            .unwrap()
            .as_deref(),
        Some(base.to_str().unwrap())
    );
    let _ = published.leak();

    let entries: Vec<_> = std::fs::read_dir(&disks_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        entries,
        vec![
            layout
                .disk_path()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        ]
    );
}
