use super::*;
use crate::disk::{Qcow2Helper, read_backing_chain};
use crate::lock::LockGuard;
use crate::runtime::options::{BoxOptions, BoxliteOptions};
use crate::runtime::rt_impl::RuntimeImpl;
use std::time::Duration;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disk_lock_serializes_snapshot_markers_across_handles() {
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().to_owned(),
        ..Default::default()
    })
    .unwrap();
    let a = runtime
        .create(
            BoxOptions {
                auto_delete: Some(0),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    a.stop().await.unwrap();
    let b = runtime.get(a.id().as_str()).await.unwrap().unwrap();
    assert!(!Arc::ptr_eq(&a.box_backend, &b.box_backend));
    let bx = b
        .box_backend
        .clone()
        .as_any_arc()
        .downcast::<BoxImpl>()
        .ok()
        .unwrap();
    let disk = bx.config.box_home.join("disks/disk.qcow2");
    Qcow2Helper::create_disk(&disk, true).unwrap().leak();
    let snapshots_dir = bx.config.box_home.join("snapshots");
    let first_dir = snapshots_dir.join("first");
    let marker = bx.config.box_home.join(".snapshot_pending");

    // WAL lets the pending marker be written, then holds the first durable
    // backing intent insert before any disk is changed.
    let mut db = rusqlite::Connection::open(runtime.layout.db_dir().join("boxlite.db")).unwrap();
    let writer = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    let first =
        tokio::spawn(async move { a.snapshots().create(Default::default(), "first").await });
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(contents) = std::fs::read(&marker)
                && let Ok(pending) = serde_json::from_slice::<serde_json::Value>(&contents)
                && pending["snapshot_dir"] == first_dir.to_string_lossy().as_ref()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("first snapshot did not reach its pending marker");

    let locker = bx.disk_locker().unwrap();
    assert!(LockGuard::try_new(locker.as_ref()).is_none());
    let snapshots = b.snapshots();
    let mut second = Box::pin(snapshots.create(Default::default(), "second"));
    assert!(futures::poll!(&mut second).is_pending());
    let pending: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&marker).unwrap()).unwrap();
    assert_eq!(pending["snapshot_dir"], first_dir.to_str().unwrap());
    assert!(!snapshots_dir.join("second").exists());

    writer.commit().unwrap();
    let (first, second) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::try_join!(async { first.await.unwrap() }, second)
    })
    .await
    .expect("snapshot requests stalled after releasing the database writer")
    .unwrap();
    assert_eq!(
        read_backing_chain(&disk).unwrap(),
        vec![
            second.disk_info.as_path().canonicalize().unwrap(),
            first.disk_info.as_path().canonicalize().unwrap(),
        ]
    );
    assert!(!marker.exists());
}

#[tokio::test]
async fn pending_snapshot_marker_is_not_overwritten_by_a_new_snapshot() {
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().to_owned(),
        ..Default::default()
    })
    .unwrap();
    let bx = runtime
        .create(
            BoxOptions {
                auto_delete: Some(0),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    bx.stop().await.unwrap();

    let box_home = runtime
        .layout
        .box_layout(bx.id().as_str(), false)
        .unwrap()
        .root()
        .to_path_buf();
    std::fs::create_dir_all(&box_home).unwrap();
    let marker = box_home.join(".snapshot_pending");
    let original_marker = br#"{"snapshot_dir":"pending/snapshot"}"#;
    std::fs::write(&marker, original_marker).unwrap();

    let result = bx.snapshots().create(Default::default(), "next").await;

    assert!(matches!(
        result,
        Err(boxlite_shared::errors::BoxliteError::InvalidState(_))
    ));
    assert_eq!(std::fs::read(&marker).unwrap(), original_marker);
    assert!(!box_home.join("snapshots/next").exists());
}
