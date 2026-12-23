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

    // WAL permits snapshot reads and the disk fork, but holds the first INSERT.
    let mut db = rusqlite::Connection::open(runtime.layout.db_dir().join("boxlite.db")).unwrap();
    let writer = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    let first =
        tokio::spawn(async move { a.snapshots().create(Default::default(), "first").await });
    // The two-phase pending relation write happens before the disk fork and
    // blocks behind the external writer; once the marker exists the first
    // snapshot holds the box disk admission and is waiting on the DB.
    let pending: serde_json::Value = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(bytes) = std::fs::read(&marker)
                && let Ok(value) = serde_json::from_slice(&bytes)
            {
                break value;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("first snapshot did not record its pending intent");

    let locker = bx.disk_locker().unwrap();
    assert!(LockGuard::try_new(locker.as_ref()).is_none());
    let snapshots = b.snapshots();
    let mut second = Box::pin(snapshots.create(Default::default(), "second"));
    assert!(futures::poll!(&mut second).is_pending());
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
