use super::*;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

fn options(home: impl AsRef<Path>, locks: &Path) -> BoxliteOptions {
    BoxliteOptions {
        home_dir: home.as_ref().to_path_buf(),
        locks_dir: Some(locks.to_path_buf()),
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

#[tokio::test]
async fn lock_files_follow_locks_dir_and_are_rebuilt_once_the_directory_is_cleared() {
    let root = TempDir::new_in("/tmp").unwrap();
    let home = root.path().join("home");
    let locks = root.path().join("run/locks");
    let runtime = RuntimeImpl::new_for_test(options(&home, &locks)).unwrap();
    let bx = create(&runtime).await;
    let box_id = bx.id().clone();
    let lock_id = lock_id_of(&runtime, &box_id);
    assert_eq!(runtime.layout.locks_dir(), locks);
    assert_eq!(runtime.layout.disk_locks_dir(), locks.join("disk"));
    for dir in [runtime.layout.locks_dir(), runtime.layout.disk_locks_dir()] {
        assert!(dir.join(lock_id.to_string()).is_file());
    }
    assert!(
        !home.join("locks").exists(),
        "the home keeps no lock directory"
    );
    runtime.shutdown(None).await.unwrap();
    drop(bx);
    drop(runtime);

    // A tmpfs is empty after a reboot: recovery rebuilds both lock sets from
    // the database under the persisted IDs.
    std::fs::remove_dir_all(&locks).unwrap();
    let recovered = RuntimeImpl::new_for_test(options(&home, &locks)).unwrap();
    assert_eq!(lock_id_of(&recovered, &box_id), lock_id);
    for dir in [
        recovered.layout.locks_dir(),
        recovered.layout.disk_locks_dir(),
    ] {
        assert!(dir.join(lock_id.to_string()).is_file());
    }
    assert!(!home.join("locks").exists());
    recovered.shutdown(None).await.unwrap();
}

#[tokio::test]
async fn relative_locks_dir_is_rejected_before_the_home_is_created() {
    let root = TempDir::new_in("/tmp").unwrap();
    let home = root.path().join("home");
    let error = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.clone(),
        locks_dir: Some(PathBuf::from("run/locks")),
        ..Default::default()
    })
    .map(|_| ())
    .expect_err("a relative locks_dir is rejected");
    assert!(
        error.to_string().contains("locks_dir must be absolute"),
        "{error}"
    );
    assert!(!home.exists());
}
