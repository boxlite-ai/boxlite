use super::*;
use std::time::Duration;

#[tokio::test]
async fn recovered_shims_publish_exit_codes_with_and_without_a_box_handle() {
    let (first, home) = create_test_runtime();
    let start_shim = || {
        let config = test_box_config_in_layout(true, &first);
        let layout = first.layout.box_layout(config.id.as_str(), false).unwrap();
        let shim = tokio::process::Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let pid = shim.id().unwrap();
        write_pid_file_with_fingerprint(&layout.pid_file_path(), pid);
        let exit_file = layout.container_exit_file(config.container.id.as_str());
        first
            .box_manager
            .add_box(&config, &running_state(pid))
            .unwrap();
        (config.id, exit_file, shim)
    };
    let (unopened_id, unopened_exit, unopened_shim) = start_shim();
    let (opened_id, opened_exit, opened_shim) = start_shim();
    drop(first);

    let options = BoxliteOptions {
        home_dir: home.path().into(),
        ..Default::default()
    };
    let runtime = std::thread::spawn(move || crate::BoxliteRuntime::new_for_test(options))
        .join()
        .unwrap()
        .unwrap();
    let running = runtime.list_info().await.unwrap();
    assert_eq!(running.len(), 2);
    assert!(running.iter().all(|b| b.status == BoxStatus::Running));
    let _handle = runtime.get(opened_id.as_str()).await.unwrap().unwrap();

    for (path, shim, exit_code) in [
        (unopened_exit, unopened_shim, 9),
        (opened_exit, opened_shim, 17),
    ] {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        boxlite_shared::layout::ExitRecord { exit_code }
            .write(&path)
            .unwrap();
        // Closing the pipe lets this stand-in exit naturally on EOF.
        drop(shim);
    }

    let stopped = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let boxes = runtime.list_info().await.unwrap();
            if boxes.len() == 2 && boxes.iter().all(|b| b.status == BoxStatus::Stopped) {
                break boxes;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("both recovered shims must report Stopped, including the box nobody opened");
    for (id, code) in [(unopened_id, 9), (opened_id, 17)] {
        assert_eq!(
            stopped.iter().find(|b| b.id == id).unwrap().exit_code,
            Some(code)
        );
    }
}

fn recover_detached() -> (
    SharedRuntimeImpl,
    BoxliteOptions,
    TempDir,
    BoxID,
    tokio::process::Child,
) {
    let (first, home) = create_test_runtime();
    let child = tokio::process::Command::new("cat")
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id().unwrap();
    let config = test_box_config_in_layout(true, &first);
    let layout = first.layout.box_layout(config.id.as_str(), false).unwrap();
    write_pid_file_with_fingerprint(&layout.pid_file_path(), pid);
    let exit = layout.container_exit_file(config.container.id.as_str());
    std::fs::create_dir_all(exit.parent().unwrap()).unwrap();
    boxlite_shared::layout::ExitRecord { exit_code: 7 }
        .write(&exit)
        .unwrap();
    first
        .box_manager
        .add_box(&config, &running_state(pid))
        .unwrap();
    drop(first);
    let options = BoxliteOptions {
        home_dir: home.path().into(),
        ..Default::default()
    };
    let runtime = RuntimeImpl::new_for_test(options.clone()).unwrap();
    (runtime, options, home, config.id, child)
}

async fn wait_until(mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(8), async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("watcher reached the expected state");
}

#[tokio::test]
async fn recovered_exit_retries_failed_write_and_revalidates_the_run() {
    for replace in [false, true] {
        let (runtime, _, _home, id, child) = recover_detached();
        let db = rusqlite::Connection::open(runtime.layout.db_dir().join("boxlite.db")).unwrap();
        // FAIL retains the marker inserted by this trigger, so the test knows
        // SQLite rejected a real write before it allows the next attempt.
        db.execute_batch("CREATE TABLE rejected_exit (n INTEGER);
            CREATE TRIGGER reject_stop BEFORE UPDATE ON box_state WHEN NEW.status = 'stopped'
            BEGIN INSERT INTO rejected_exit VALUES (1); SELECT RAISE(FAIL, 'temporary failure'); END;").unwrap();
        let watchers = runtime.watchers.clone();
        assert!(watchers.is_watching(&id));
        drop(child);
        wait_until(|| {
            db.query_row("SELECT EXISTS(SELECT 1 FROM rejected_exit)", [], |r| {
                r.get(0)
            })
            .unwrap()
        })
        .await;
        if replace {
            let mut state = runtime.box_manager.update_box(&id).unwrap();
            state.set_pid(Some(std::process::id()));
            runtime.box_manager.save_box(&id, &state).unwrap();
        }
        db.execute_batch("DROP TRIGGER reject_stop").unwrap();
        wait_until(|| !watchers.is_watching(&id)).await;
        let info = runtime
            .list_info()
            .await
            .unwrap()
            .into_iter()
            .find(|b| b.id == id)
            .unwrap();
        if replace {
            assert_eq!(
                (info.status, info.pid, info.exit_code),
                (BoxStatus::Running, Some(std::process::id()), None)
            );
        } else {
            assert_eq!((info.status, info.exit_code), (BoxStatus::Stopped, Some(7)));
        }
    }
}

#[tokio::test]
async fn recovered_exit_last_sdk_owner_releases_home_while_lifecycle_is_locked() {
    let (runtime, options, _home, id, child) = recover_detached();
    let lock = runtime.box_locker(&id).unwrap().unwrap();
    let _guard = LockGuard::new(lock.as_ref());
    let watchers = runtime.watchers.clone();
    assert!(watchers.is_watching(&id));
    let owner = crate::runtime::BoxliteRuntime::from_local(LocalRuntime(runtime));
    let last_owner = owner.clone();
    drop(owner);
    drop(child);
    wait_until(|| lock.gate().unwrap().try_write().is_err()).await;
    assert!(RuntimeImpl::new_for_test(options.clone()).is_err());
    drop(last_owner);
    RuntimeImpl::new_for_test(options)
        .expect("last SDK owner releases home with lifecycle lock held");
    wait_until(|| !watchers.is_watching(&id)).await;
}

#[tokio::test]
async fn recovered_exit_survives_failed_stop_write() {
    let (runtime, _, _home, id, child) = recover_detached();
    for _ in 0..10 {
        drop(runtime.get(id.as_str()).await.unwrap().unwrap());
    }
    assert_eq!(
        runtime.watchers.live_tasks(),
        1,
        "handouts reuse the recovery watcher"
    );
    let handle = runtime.get(id.as_str()).await.unwrap().unwrap();
    let watchers = runtime.watchers.clone();
    assert!(watchers.is_watching(&id));
    let db = rusqlite::Connection::open(runtime.layout.db_dir().join("boxlite.db")).unwrap();
    db.execute_batch(
        "CREATE TABLE rejected (n INTEGER);
        CREATE TRIGGER reject_stop BEFORE UPDATE ON box_state WHEN NEW.status = 'stopped'
        BEGIN INSERT INTO rejected VALUES (1); SELECT RAISE(FAIL, 'stop write rejected'); END;",
    )
    .unwrap();
    drop(child);
    wait_until(|| {
        db.query_row("SELECT EXISTS(SELECT 1 FROM rejected)", [], |r| r.get(0))
            .unwrap()
    })
    .await;
    let error = handle
        .stop()
        .await
        .expect_err("explicit stop write should fail");
    assert!(error.to_string().contains("stop write rejected"), "{error}");
    db.execute_batch("DROP TRIGGER reject_stop").unwrap();
    wait_until(|| !watchers.is_watching(&id)).await;
    let row = runtime.list_info().await.unwrap().pop().unwrap();
    assert_eq!((row.status, row.exit_code), (BoxStatus::Stopped, Some(7)));
    drop(handle);
}

#[tokio::test]
async fn recovered_exit_survives_cancelled_stop() {
    let (runtime, _, _home, id, child) = recover_detached();
    let handle = runtime.get(id.as_str()).await.unwrap().unwrap();
    let lock = runtime.box_locker(&id).unwrap().unwrap();
    let watchers = runtime.watchers.clone();
    assert!(watchers.is_watching(&id));
    {
        let mut stopping = std::pin::pin!(handle.stop());
        assert!(futures::poll!(stopping.as_mut()).is_pending());
        assert!(
            lock.gate().unwrap().try_write().is_err(),
            "stop holds lifecycle admission"
        );
    }
    assert!(crate::util::is_process_alive(child.id().unwrap()));
    drop(handle);
    drop(child);
    wait_until(|| !watchers.is_watching(&id)).await;
    let row = runtime.list_info().await.unwrap().pop().unwrap();
    assert_eq!((row.status, row.exit_code), (BoxStatus::Stopped, Some(7)));
}

#[tokio::test]
async fn recovered_exit_does_not_wait_for_a_reused_pid() {
    let (runtime, _home) = create_test_runtime();
    let config = test_box_config_in_layout(true, &runtime);
    let layout = runtime
        .layout
        .box_layout(config.id.as_str(), false)
        .unwrap();
    let shim = tokio::process::Command::new("cat")
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let pid = shim.id().unwrap();
    write_pid_file_with_fingerprint(&layout.pid_file_path(), pid);
    runtime
        .box_manager
        .add_box(&config, &running_state(pid))
        .unwrap();
    let (bx, record) = runtime.recover_boxes().unwrap().pop().unwrap();
    let exit = layout.container_exit_file(config.container.id.as_str());
    std::fs::create_dir_all(exit.parent().unwrap()).unwrap();
    boxlite_shared::layout::ExitRecord { exit_code: 7 }
        .write(&exit)
        .unwrap();
    let original_start = crate::util::process_start_time(pid).unwrap();
    // Linux's start time has clock-tick resolution. Require two distinct OS fingerprints.
    let mut replacement = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let child = tokio::process::Command::new("cat")
                .stdin(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            if crate::util::process_start_time(child.id().unwrap()).unwrap() != original_start {
                break child;
            }
            drop(child);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    drop(shim);
    // Model PID reuse consistently: all stored identities refer to the same
    // numeric PID with the old start time. Only the OS sees the newer process.
    let reused = crate::util::PidRecord {
        pid: replacement.id().unwrap(),
        ..record
    };
    crate::util::PidFileWriter::at(&layout.pid_file_path())
        .unwrap()
        .write_shim(&crate::util::ShimPidRecord::with_runtime_port_control(
            reused,
        ))
        .unwrap();
    {
        let mut state = bx.state.write();
        state.pid = Some(reused.pid);
        runtime.box_manager.save_box(&config.id, &state).unwrap();
    }
    runtime
        .watchers
        .arm(&bx, &bx.state.read(), None, Some(reused))
        .unwrap();
    wait_until(|| !runtime.watchers.is_watching(&config.id)).await;
    let row = runtime.list_info().await.unwrap().pop().unwrap();
    assert_eq!((row.status, row.exit_code), (BoxStatus::Stopped, Some(7)));
    assert!(replacement.try_wait().unwrap().is_none());
    drop(replacement.stdin.take());
    assert!(replacement.wait().await.unwrap().success());
}

// Wait for the watcher to reach the exit write. The temporary facade is either
// writing the candidate state or has been dropped after SQLITE_BUSY.
async fn contend_exit_write(
    runtime: &SharedRuntimeImpl,
    id: &BoxID,
    child: tokio::process::Child,
) -> rusqlite::Connection {
    let writer = rusqlite::Connection::open(runtime.layout.db_dir().join("boxlite.db")).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let scanned = runtime.sync_state.read().unwrap().active_boxes_by_id[id].clone();
    drop(child);
    wait_until(|| {
        let sync = runtime.sync_state.read().unwrap();
        sync.active_boxes_by_id.get(id).is_some_and(|weak| {
            !weak.ptr_eq(&scanned)
                && weak
                    .upgrade()
                    .is_none_or(|bx| bx.state.try_read().is_none())
        })
    })
    .await;
    writer
}

#[tokio::test]
async fn recovered_exit_sqlite_contention_allows_queries_and_retries() {
    let (runtime, _, _home, id, child) = recover_detached();
    let writer = contend_exit_write(&runtime, &id, child).await;
    let query = tokio::time::timeout(Duration::from_secs(2), runtime.list_info()).await;
    writer.execute_batch("ROLLBACK").unwrap();
    let row = query
        .expect("metadata queries must finish while another writer holds the transaction")
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(
        (row.id, row.status, row.exit_code),
        (id.clone(), BoxStatus::Running, None)
    );
    wait_until(|| runtime.box_manager.update_box(&id).unwrap().status == BoxStatus::Stopped).await;
    assert_eq!(runtime.list_info().await.unwrap()[0].exit_code, Some(7));
}

#[tokio::test]
async fn recovered_exit_sqlite_contention_releases_home_on_shutdown() {
    let (runtime, _, home, id, child) = recover_detached();
    let writer = contend_exit_write(&runtime, &id, child).await;
    let sdk = crate::runtime::BoxliteRuntime::from_local(LocalRuntime(runtime));
    sdk.shutdown(Some(1)).await.unwrap();
    drop(sdk);
    // Opening a whole runtime may need to write during startup. Probe its
    // actual home lock independently of the transaction held by this test.
    let released = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(lock) = crate::runtime::lock::RuntimeLock::acquire(home.path()) {
                break lock;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    writer.execute_batch("ROLLBACK").unwrap();
    released.expect("shutdown and last SDK drop must release the home while SQLite stays locked");
}
