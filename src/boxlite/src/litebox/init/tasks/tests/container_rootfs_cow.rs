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
    let (image_config, disk, resolved) = run_container_rootfs(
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
