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

#[tokio::test]
async fn runner_reserved_ids_keep_distinct_lock_pairs_across_retries_and_restart() {
    let home = TempDir::new().unwrap();
    let runtime = RuntimeImpl::new_for_test(options(home.path())).unwrap();
    let request = || BoxOptions {
        auto_delete: Some(0),
        ..Default::default()
    };
    let a = BoxIDMint::mint();
    let b = BoxIDMint::mint();
    let (first, second) = tokio::join!(
        runtime.create_reserved(request(), "first".into(), a.clone()),
        runtime.create_reserved(request(), "second".into(), b.clone()),
    );
    let (first, created_a) = first.unwrap();
    let (second, created_b) = second.unwrap();
    assert!(created_a && created_b);
    assert_eq!(first.id(), &a);
    assert_eq!(second.id(), &b);
    let left = lock_id_of(&runtime, &a);
    let right = lock_id_of(&runtime, &b);
    assert_ne!(left, right);
    drop((first, second));
    runtime.shutdown(None).await.unwrap();
    drop(runtime);

    let reopened = RuntimeImpl::new_for_test(options(home.path())).unwrap();
    for (name, id, lock_id) in [("first", a, left), ("second", b, right)] {
        let (existing, created) = reopened
            .create_reserved(request(), name.into(), BoxIDMint::mint())
            .await
            .unwrap();
        assert!(!created);
        assert_eq!(existing.id(), &id);
        assert_eq!(lock_id_of(&reopened, &id), lock_id);
        assert_pair_on_disk(&reopened, lock_id);
    }
    reopened.shutdown(None).await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn lock_files_live_in_memory_and_are_rebuilt_once_the_directory_is_cleared() {
    let home = TempDir::new_in("/tmp").unwrap();
    // Only a host with a tmpfs /dev/shm puts lock files in memory; without
    // one the layout keeps <home>/locks, which the fallback test covers.
    let Some(expected) = crate::lock::TmpFileLockManager::tmpfs_locks_dir(home.path()) else {
        eprintln!("no tmpfs /dev/shm on this host; in-memory placement not exercised");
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
