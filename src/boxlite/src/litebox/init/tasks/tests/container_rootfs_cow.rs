use super::{
    ContainerRootfsPrepResult, create_cow_disk, image_for_restart, prepare_disk_rootfs,
    run_container_rootfs,
};
use crate::db::Database;
use crate::disk::DiskFormat;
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

    let (image_config, disk, resolved) = run_container_rootfs(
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
    )
    .await
    .unwrap();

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
