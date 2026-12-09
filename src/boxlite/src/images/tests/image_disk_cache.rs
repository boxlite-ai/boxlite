use super::*;

fn install_test_disk(
    manager: &ImageDiskManager,
    digest: &str,
) -> BoxliteResult<Arc<ImageDiskInfo>> {
    let temp = tempfile::tempdir_in(&manager.temp_dir).unwrap();
    let path = temp.path().join("test.ext4");
    fs::write(&path, b"complete").unwrap();
    manager.install(digest, Disk::new(path, DiskFormat::Ext4, false))
}

#[test]
fn disk_metadata_is_refreshed_after_replacement_and_removal() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = ImageDiskManager::new(dir.path().to_path_buf(), dir.path().to_path_buf(), 0);
    let digest = "sha256:replace";
    let first = install_test_disk(&mgr, digest).unwrap();
    let replacement = dir.path().join("replacement.ext4");
    fs::write(&replacement, b"new disk data").unwrap();
    fs::rename(replacement, &first.path).unwrap();

    let updated = mgr.find(digest).unwrap().unwrap();
    assert_eq!(updated.metadata.len(), 13);
    assert!(!Arc::ptr_eq(&first, &updated));

    fs::remove_file(&updated.path).unwrap();
    assert!(mgr.find(digest).unwrap().is_none());
    assert!(!mgr.disk_info.read().contains_key(digest));

    let rebuilt = install_test_disk(&mgr, digest).unwrap();
    assert_eq!(rebuilt.metadata.len(), 8);
}

#[test]
fn find_rejects_directory_at_cache_path() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = ImageDiskManager::new(dir.path().to_path_buf(), dir.path().to_path_buf(), 0);
    let digest = "sha256:dir-collision";
    fs::create_dir_all(mgr.disk_path(digest)).unwrap();

    let err = mgr.find(digest).err().unwrap();
    assert!(matches!(err, BoxliteError::Storage(_)));
}

#[test]
fn mtime_change_triggers_cache_refresh() {
    use std::time::{Duration, SystemTime};

    let dir = tempfile::tempdir().unwrap();
    let mgr = ImageDiskManager::new(dir.path().to_path_buf(), dir.path().to_path_buf(), 0);
    let digest = "sha256:mtime";
    let first = install_test_disk(&mgr, digest).unwrap();

    // Update mtime without changing inode or length.
    let file = fs::OpenOptions::new()
        .write(true)
        .open(&first.path)
        .unwrap();
    file.set_modified(SystemTime::now() + Duration::from_secs(5))
        .unwrap();
    drop(file);

    let refreshed = mgr.find(digest).unwrap().unwrap();
    assert!(!Arc::ptr_eq(&first, &refreshed));
    assert_eq!(refreshed.metadata.len(), first.metadata.len());
}

#[tokio::test]
async fn get_or_create_info_returns_canonical_path_and_exact_len() {
    use super::super::blob_source::{BlobSource, StoreBlobSource};
    use super::super::manager::ImageManifest;
    use super::super::storage::ImageStorage;

    let dir = tempfile::tempdir().unwrap();
    let cache_dir = dir.path().join("cache");
    fs::create_dir_all(&cache_dir).unwrap();
    let mgr = ImageDiskManager::new(cache_dir.clone(), dir.path().to_path_buf(), 0);

    let storage = Arc::new(ImageStorage::new(dir.path().join("store")).unwrap());
    let manifest = ImageManifest {
        manifest_digest: "sha256:0000000000000000000000000000000000000000000000000000000000000000"
            .to_string(),
        layers: vec![],
        config_digest: "sha256:1111111111111111111111111111111111111111111111111111111111111111"
            .to_string(),
        verified_config: None,
        diff_ids: vec![],
    };
    let image = ImageObject::new(
        "test:image".to_string(),
        manifest,
        BlobSource::Store(StoreBlobSource::new(storage)),
    );
    let digest = image.compute_image_digest();
    let cached = mgr.disk_path(&digest);
    let payload = b"canonical-ext4-payload";
    fs::write(&cached, payload).unwrap();

    let (canonical, len) = mgr.get_or_create_info(&image).await.unwrap();
    assert_eq!(canonical, cached.canonicalize().unwrap());
    assert_eq!(len, payload.len() as u64);

    let disk = mgr.get_or_create(&image).await.unwrap();
    assert_eq!(disk.path(), cached.as_path());
    assert_eq!(disk.format(), DiskFormat::Ext4);
}

#[test]
fn concurrent_reads_do_not_deadlock() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = ImageDiskManager::new(dir.path().to_path_buf(), dir.path().to_path_buf(), 0);
    let digest = "sha256:concurrent-reads";
    let initial = install_test_disk(&mgr, digest).unwrap();

    const THREADS: usize = 8;
    let barrier = std::sync::Barrier::new(THREADS);
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..THREADS)
            .map(|_| {
                let mgr = mgr.clone();
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    mgr.find(digest).unwrap().unwrap()
                })
            })
            .collect();
        for handle in handles {
            let info = handle.join().unwrap();
            assert!(Arc::ptr_eq(&initial, &info));
        }
    });
}
