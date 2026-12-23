use super::*;

fn runtime_for_watcher() -> (TempDir, SharedRuntimeImpl) {
    let home = TempDir::new_in("/tmp").unwrap();
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().to_path_buf(),
        image_registries: vec![],
        ..Default::default()
    })
    .unwrap();
    (home, runtime)
}

async fn assert_shim_exit(runtime: &SharedRuntimeImpl, id: &BoxID, pid: u32) {
    assert!(crate::util::kill_process(pid));
    let info = wait_for_box(runtime, id.as_str(), |info| {
        info.as_ref()
            .is_some_and(|i| i.status == BoxStatus::Stopped)
    })
    .await
    .unwrap();
    assert_eq!((info.status, info.exit_code), (BoxStatus::Stopped, Some(7)));
    let saved = runtime.box_manager.update_box(id).unwrap();
    assert_eq!(
        (saved.status, saved.exit_code),
        (BoxStatus::Stopped, Some(7))
    );
}

#[test]
fn box_watcher_survives_the_first_callers_scheduler() {
    let (_home, runtime) = runtime_for_watcher();
    let (_child, id, pid) = running_box_with_standin(&runtime, false, 7, Vec::new());
    let scheduler = || {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap()
    };
    let first = scheduler();
    let second = scheduler();

    drop(first.block_on(runtime.get(id.as_str())).unwrap().unwrap());
    let handle = second.block_on(runtime.get(id.as_str())).unwrap().unwrap();
    drop(first);
    second.block_on(assert_shim_exit(&runtime, &id, pid));
    drop(handle);
}

#[tokio::test]
async fn box_watcher_after_interrupted_stop() {
    let (_home, runtime) = runtime_for_watcher();
    let (_child, id, pid) = running_box_with_standin(&runtime, false, 7, Vec::new());
    drop(runtime.get(id.as_str()).await.unwrap().unwrap());
    let handle = runtime.get(id.as_str()).await.unwrap().unwrap();
    {
        let mut stopping = Box::pin(handle.stop());
        assert!(
            futures::poll!(&mut stopping).is_pending(),
            "stop needs to be in flight"
        );
    }
    drop(handle);
    assert_shim_exit(&runtime, &id, pid).await;
}

#[tokio::test]
async fn box_watcher_after_stop_persistence_failure() {
    let (_home, runtime) = runtime_for_watcher();
    let (_child, id, pid) = running_box_with_standin(&runtime, false, 7, Vec::new());
    drop(runtime.get(id.as_str()).await.unwrap().unwrap());
    let handle = runtime.get(id.as_str()).await.unwrap().unwrap();
    let db = rusqlite::Connection::open(runtime.layout.db_dir().join("boxlite.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER reject_stop BEFORE UPDATE ON box_state
         WHEN LOWER(new.status) = 'stopped'
         BEGIN SELECT RAISE(ABORT, 'injected stop persistence failure'); END;",
    )
    .unwrap();
    let error = handle.stop().await.unwrap_err().to_string();
    assert!(
        error.contains("injected stop persistence failure"),
        "{error}"
    );
    drop(handle);
    db.execute_batch("DROP TRIGGER reject_stop").unwrap();
    assert_shim_exit(&runtime, &id, pid).await;
}

#[tokio::test]
async fn failed_reattach_preserves_running_shim_and_watcher() {
    let (_home, runtime) = runtime_for_watcher();
    let (_child, id, pid) = running_box_with_standin(&runtime, false, 7, Vec::new());
    let handle = runtime.get(id.as_str()).await.unwrap().unwrap();
    let layout = runtime.layout.box_layout(id.as_str(), false).unwrap();
    let path = layout.pid_file_path();
    let record = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    assert!(
        handle.stop().await.is_err(),
        "a missing record cannot prove exit"
    );
    assert_eq!(
        runtime.box_manager.update_box(&id).unwrap().status,
        BoxStatus::Running
    );
    assert!(runtime.watchers.is_watching(&id));
    std::fs::write(path, record).unwrap();
    assert_shim_exit(&runtime, &id, pid).await;
}

async fn reject_shim_exit(
    runtime: &SharedRuntimeImpl,
    id: &BoxID,
    pid: u32,
) -> rusqlite::Connection {
    let db = rusqlite::Connection::open(runtime.layout.db_dir().join("boxlite.db")).unwrap();
    // RAISE(FAIL) leaves the trigger's insert visible while rejecting the state update.
    db.execute_batch(
        "CREATE TABLE rejected_exits (pid INTEGER);
         CREATE TRIGGER reject_exit BEFORE UPDATE ON box_state WHEN LOWER(new.status) = 'stopped'
         BEGIN INSERT INTO rejected_exits VALUES (old.pid); SELECT RAISE(FAIL, 'temporary write failure'); END;"
    ).unwrap();
    assert!(crate::util::kill_process(pid));
    tokio::time::timeout(Duration::from_secs(5), async {
        while !db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM rejected_exits WHERE pid = ?1)",
                [pid],
                |row| row.get::<_, bool>(0),
            )
            .unwrap()
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("watcher never attempted the exit update");
    assert_eq!(
        runtime.box_manager.update_box(id).unwrap().status,
        BoxStatus::Running
    );
    db
}

#[tokio::test]
async fn watcher_shutdown_reaps_after_failed_exit_commit() {
    let (_home, runtime) = runtime_for_watcher();
    let (mut child, id, pid) = running_box_with_standin(&runtime, false, 7, vec![]);
    let handle = runtime.get(id.as_str()).await.unwrap().unwrap();
    let _db = reject_shim_exit(&runtime, &id, pid).await;
    drop(handle);
    // Wait for the failed observer attempt to release its transient facade.
    tokio::time::timeout(Duration::from_secs(5), async {
        while Arc::strong_count(&runtime) != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    runtime.shutdown(Some(1)).await.unwrap();
    assert_eq!(
        child.0.try_wait().unwrap_err().raw_os_error(),
        Some(libc::ECHILD)
    );
}

#[tokio::test]
async fn watcher_sync_shutdown_reaps_after_failed_exit_commit() {
    let (_home, runtime) = runtime_for_watcher();
    let (mut child, id, pid) = running_box_with_standin(&runtime, false, 7, vec![]);
    let handle = runtime.get(id.as_str()).await.unwrap().unwrap();
    let _db = reject_shim_exit(&runtime, &id, pid).await;
    drop(handle);
    runtime.shutdown_sync();
    assert_eq!(
        child.0.try_wait().unwrap_err().raw_os_error(),
        Some(libc::ECHILD)
    );
}

#[tokio::test]
async fn watcher_reaping_after_natural_exit_write_fails() {
    let (_home, runtime) = runtime_for_watcher();
    let (mut child, id, pid) = running_box_with_standin(&runtime, false, 7, vec![]);
    drop(runtime.get(id.as_str()).await.unwrap().unwrap());
    let db = reject_shim_exit(&runtime, &id, pid).await;
    db.execute_batch("DROP TRIGGER reject_exit").unwrap();

    let info = wait_for_box(&runtime, id.as_str(), |info| {
        info.as_ref()
            .is_some_and(|i| i.status == BoxStatus::Stopped)
    })
    .await
    .unwrap();
    assert_eq!((info.status, info.exit_code), (BoxStatus::Stopped, Some(7)));
    let lock = runtime.box_locker(&id).unwrap().unwrap();
    let _admission = LockGuard::new_async(lock.as_ref()).await;
    assert_eq!(
        child.0.try_wait().unwrap_err().raw_os_error(),
        Some(libc::ECHILD)
    );
}

#[tokio::test]
async fn watcher_reaping_after_reattached_stop_escalates() {
    use std::os::unix::process::CommandExt;

    let (_home, runtime) = runtime_for_watcher();
    let mut cmd = std::process::Command::new("sleep");
    cmd.arg("60");
    // SAFETY: this child only sets its signal disposition before exec.
    unsafe {
        cmd.pre_exec(|| {
            if libc::signal(libc::SIGTERM, libc::SIG_IGN) == libc::SIG_ERR {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let (mut child, id, _pid) =
        register_running_standin(&runtime, false, 7, vec![], ChildGuard(cmd.spawn().unwrap()));
    drop(runtime.get(id.as_str()).await.unwrap().unwrap());
    let handle = runtime.get(id.as_str()).await.unwrap().unwrap();
    handle.stop().await.unwrap();
    assert_eq!(
        runtime.box_manager.update_box(&id).unwrap().status,
        BoxStatus::Stopped
    );
    assert_eq!(
        child
            .0
            .try_wait()
            .expect_err("stop returned before reaping its child")
            .raw_os_error(),
        Some(libc::ECHILD)
    );
}

#[tokio::test]
async fn watcher_shutdown_keeps_released_shim_out_of_later_stop() {
    let (_home, runtime) = runtime_for_watcher();
    let (mut child, id, pid) = running_box_with_standin(&runtime, false, 7, vec![]);
    let (config, state) = runtime
        .box_manager
        .box_by_id(&id)
        .expect("load box")
        .expect("box exists");
    let bx = Arc::new(BoxImpl::new(
        config,
        state,
        runtime.clone(),
        runtime.shutdown_token.child_token(),
    ));
    assert!(bx.set_live_for_test(LiveState::new(
        crate::vmm::controller::attach_stand_in_shim(&child.0, &bx.layout, &id, VmmKind::Libkrun,),
        GuestSession::new(boxlite_shared::BoxTransport::tcp(0)),
        None,
        None,
        BoxMetricsStorage::new(),
        Disk::new(
            bx.layout.disks_dir().join("container.qcow2"),
            DiskFormat::Qcow2,
            true,
        ),
        None,
        #[cfg(target_os = "linux")]
        None,
    )));
    bx.watch_running_box().unwrap();
    let db = reject_shim_exit(&runtime, &id, pid).await;
    runtime.shutdown(Some(1)).await.unwrap();
    db.execute_batch("DROP TRIGGER reject_exit").unwrap();

    bx.stop().await.unwrap();
    assert_eq!(
        runtime.box_manager.update_box(&id).unwrap().status,
        BoxStatus::Stopped
    );
    assert_eq!(
        child.0.try_wait().unwrap_err().raw_os_error(),
        Some(libc::ECHILD)
    );
}

#[tokio::test]
async fn watcher_sync_shutdown_reaps_exit_waiting_for_admission() {
    let (_home, runtime) = runtime_for_watcher();
    let (mut child, id, pid) = running_box_with_standin(&runtime, false, 7, vec![]);
    let handle = runtime.get(id.as_str()).await.unwrap().unwrap();
    let locker = runtime.box_locker(&id).unwrap().unwrap();
    let admission = LockGuard::new_async(locker.as_ref()).await;
    let run = BoxRun::from_state(&runtime.box_manager.update_box(&id).unwrap()).unwrap();
    assert!(crate::util::kill_process(pid));
    tokio::time::timeout(Duration::from_secs(5), async {
        while !runtime.watchers.exit_observed(&id, run) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("watcher should observe the exit and wait for lifecycle admission");
    drop(handle);
    runtime.shutdown_sync();
    assert!(
        crate::util::ProcessMonitor::new(pid)
            .waitable_child()
            .is_some(),
        "shutdown must reserve the PID while the lifecycle lock is held"
    );
    drop(admission);
    tokio::time::timeout(Duration::from_secs(5), async {
        while runtime.watchers.is_watching(&id) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("observer finishes reaping the shim");
    drop(runtime);
    for _ in 0..100 {
        if unsafe { libc::kill(pid as i32, 0) } < 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let result = child.0.try_wait();
    assert!(
        matches!(&result, Err(e) if e.raw_os_error() == Some(libc::ECHILD)),
        "host still has to reap the child after lifecycle admission and runtime teardown: {result:?}"
    );
}

#[tokio::test]
async fn watcher_shutdown_reaps_child_after_failed_state_read() {
    shutdown_after_failed_state_read(true).await;
}

#[tokio::test]
async fn watcher_shutdown_reaps_child_after_uncached_lookup_fails() {
    shutdown_after_failed_state_read(false).await;
}

async fn shutdown_after_failed_state_read(keep_handle: bool) {
    let (_home, runtime) = runtime_for_watcher();
    let (mut child, id, pid) = running_box_with_standin(&runtime, false, 7, vec![]);
    let handle = runtime.get(id.as_str()).await.unwrap().unwrap();
    let handle = keep_handle.then_some(handle);
    let owners_before_exit = Arc::strong_count(&runtime);
    let db = rusqlite::Connection::open(runtime.layout.db_dir().join("boxlite.db")).unwrap();
    db.execute_batch("ALTER TABLE box_state RENAME TO unavailable_state")
        .unwrap();
    let store = runtime.box_manager.store();
    store.reset_read_counts();
    assert!(crate::util::kill_process(pid));
    tokio::time::timeout(Duration::from_secs(5), async {
        while store.read_counts().1 == 0 || Arc::strong_count(&runtime) != owners_before_exit {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("watcher attempted the failed read and released the runtime");
    assert_eq!(
        store.read_counts().0 > 0,
        !keep_handle,
        "only an uncached lookup loads the config"
    );
    drop(handle);
    runtime.shutdown(Some(1)).await.unwrap();
    assert_eq!(
        child
            .0
            .try_wait()
            .expect_err("shutdown left the shim waitable")
            .raw_os_error(),
        Some(libc::ECHILD)
    );
}

#[tokio::test]
async fn watcher_uses_retained_lock_to_commit_and_reap() {
    exit_without_reopening_lock(false).await;
}

#[tokio::test]
async fn watcher_uses_retained_lock_to_complete_auto_removal() {
    exit_without_reopening_lock(true).await;
}

async fn exit_without_reopening_lock(remove_on_stop: bool) {
    let (_home, runtime) = runtime_for_watcher();
    let (mut child, id, pid) = running_box_with_standin(&runtime, remove_on_stop, 7, vec![]);
    let handle = runtime.get(id.as_str()).await.unwrap().unwrap();
    // Exercise both the cached facade and the lookup after the last handle closes.
    let _handle = (!remove_on_stop).then_some(handle);
    let lock_id = runtime
        .box_manager
        .update_box(&id)
        .unwrap()
        .lock_id
        .unwrap();
    let path = runtime.layout.locks_dir().join(lock_id.to_string());
    // The open descriptor still locks its inode. A directory rejects O_RDWR even as root.
    std::fs::rename(&path, path.with_extension("held")).unwrap();
    std::os::unix::fs::symlink(runtime.layout.locks_dir(), &path).unwrap();
    assert!(matches!(
        runtime.lock_manager.retrieve(lock_id),
        Err(BoxliteError::Storage(_))
    ));

    assert!(runtime.watchers.live_tasks() > 0);
    assert!(crate::util::kill_process(pid));
    tokio::time::timeout(Duration::from_secs(5), async {
        while runtime.watchers.live_tasks() != 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("watcher must finish while the lock path is unavailable");
    let row = runtime.box_manager.box_by_id(&id).unwrap();
    let result = child.0.try_wait();
    assert!(
        matches!(&result, Err(e) if e.raw_os_error() == Some(libc::ECHILD)),
        "watcher left the child waitable: {result:?}"
    );
    if remove_on_stop {
        assert!(row.is_none(), "auto-removal left the box row");
    } else {
        let (_, state) = row.unwrap();
        assert_eq!(
            (state.status, state.exit_code),
            (BoxStatus::Stopped, Some(7))
        );
    }
}

#[tokio::test]
async fn watcher_rechecks_record_after_waiting_for_admission() {
    let (_home, runtime) = runtime_for_watcher();
    let (_child, id, pid) = running_box_with_standin(&runtime, false, 7, vec![]);
    let handle = runtime.get(id.as_str()).await.unwrap().unwrap();
    let locker = runtime.box_locker(&id).unwrap().unwrap();
    let admission = LockGuard::new_async(locker.as_ref()).await;
    let run = BoxRun::from_state(&runtime.box_manager.update_box(&id).unwrap()).unwrap();
    assert!(crate::util::kill_process(pid));
    tokio::time::timeout(Duration::from_secs(5), async {
        while !runtime.watchers.exit_observed(&id, run) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let path = runtime
        .layout
        .box_layout(id.as_str(), false)
        .unwrap()
        .pid_file_path();
    let original = std::fs::read(&path).unwrap();
    let replacement = format!("{pid}\n1\n");
    std::fs::write(&path, &replacement).unwrap();
    drop(admission);
    tokio::time::timeout(Duration::from_secs(5), async {
        while runtime.watchers.is_watching(&id) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        runtime.box_manager.update_box(&id).unwrap().status,
        BoxStatus::Running
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), replacement);
    assert!(
        handle.stop().await.is_err(),
        "retry must still reject the wrong fingerprint"
    );
    std::fs::write(path, original).unwrap();
    handle.stop().await.unwrap();
    assert_eq!(
        runtime.box_manager.update_box(&id).unwrap().status,
        BoxStatus::Stopped
    );
}
