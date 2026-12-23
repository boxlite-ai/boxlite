use super::*;
use tempfile::TempDir;

fn options(home: &std::path::Path) -> BoxliteOptions {
    BoxliteOptions {
        home_dir: home.to_path_buf(),
        ..Default::default()
    }
}

async fn create(runtime: &Arc<RuntimeImpl>) -> LiteBox {
    runtime
        .create(
            BoxOptions {
                auto_delete: Some(0),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap()
}

fn lock_id_of(runtime: &RuntimeImpl, id: &BoxID) -> crate::lock::LockId {
    runtime.box_manager.update_box(id).unwrap().lock_id.unwrap()
}

fn assert_pair_on_disk(runtime: &RuntimeImpl, lock_id: crate::lock::LockId) {
    for dir in [runtime.layout.locks_dir(), runtime.layout.disk_locks_dir()] {
        assert!(dir.join(lock_id.to_string()).is_file(), "{}", dir.display());
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn lock_files_live_in_memory_and_are_rebuilt_once_the_directory_is_cleared() {
    let home = TempDir::new_in("/tmp").unwrap();
    // Only a host with a tmpfs candidate puts lock files in memory; without
    // one the layout keeps <home>/locks, which the fallback test covers.
    let Some(expected) = crate::lock::TmpFileLockManager::tmpfs_locks_dir(home.path()) else {
        eprintln!("no tmpfs candidate on this host; in-memory placement not exercised");
        return;
    };
    let runtime = RuntimeImpl::new_for_test(options(home.path())).unwrap();
    let bx = create(&runtime).await;
    let box_id = bx.id().clone();
    let lock_id = lock_id_of(&runtime, &box_id);
    let locks_dir = runtime.layout.locks_dir();
    assert_eq!(locks_dir, expected, "lock files belong in memory");
    assert!(
        !locks_dir.starts_with(home.path()),
        "the home keeps no lock directory: {}",
        locks_dir.display()
    );
    for manager in [&runtime.lock_manager, &runtime.disk_lock_manager] {
        assert!(manager.is_tmp_file_manager());
    }
    assert_pair_on_disk(&runtime, lock_id);
    runtime.shutdown(None).await.unwrap();
    drop(bx);
    drop(runtime);

    // A tmpfs is empty after a reboot. Recovery rebuilds both lock sets from
    // the database under the persisted IDs.
    std::fs::remove_dir_all(&locks_dir).unwrap();
    let recovered = RuntimeImpl::new_for_test(options(home.path())).unwrap();
    assert_eq!(lock_id_of(&recovered, &box_id), lock_id);
    assert_pair_on_disk(&recovered, lock_id);
    recovered.shutdown(None).await.unwrap();
}

#[cfg(not(target_os = "linux"))]
#[tokio::test]
async fn lock_files_stay_under_the_home_without_a_tmpfs() {
    let home = TempDir::new_in("/tmp").unwrap();
    assert_eq!(
        crate::lock::TmpFileLockManager::tmpfs_locks_dir(home.path()),
        None
    );
    let runtime = RuntimeImpl::new_for_test(options(home.path())).unwrap();
    let bx = create(&runtime).await;
    let lock_id = lock_id_of(&runtime, bx.id());
    assert_eq!(runtime.layout.locks_dir(), home.path().join("locks"));
    assert_eq!(
        runtime.layout.disk_locks_dir(),
        home.path().join("locks/disk")
    );
    for manager in [&runtime.lock_manager, &runtime.disk_lock_manager] {
        assert!(
            !manager.is_tmp_file_manager(),
            "without a tmpfs the managers stay FileLockManagers"
        );
    }
    assert_pair_on_disk(&runtime, lock_id);
    runtime.shutdown(None).await.unwrap();
}
