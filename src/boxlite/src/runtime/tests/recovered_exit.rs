use super::*;
use std::time::Duration;

fn recover_detached() -> (
    SharedRuntimeImpl,
    BoxliteOptions,
    TempDir,
    BoxID,
    ChildGuard,
) {
    let (first, home) = create_test_runtime();
    let (pid, child) = spawn_dummy_process();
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
    (runtime, options, home, config.id, ChildGuard(child))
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
async fn recovered_exit_shutdown_releases_home_while_lifecycle_is_locked() {
    let (runtime, options, _home, id, mut child) = recover_detached();
    let lock = runtime.box_locker(&id).unwrap().unwrap();
    let _guard = LockGuard::new(lock.as_ref());
    child.0.kill().unwrap();
    wait_until(|| runtime.cached_box_impl(&id).is_some()).await;
    tokio::time::timeout(Duration::from_secs(3), runtime.shutdown(None))
        .await
        .expect("shutdown waited for lifecycle admission")
        .unwrap();
    drop(runtime);
    RuntimeImpl::new_for_test(options).expect("reopen home with lifecycle lock still held");
}

#[tokio::test]
async fn recovered_exit_retries_failed_write_and_revalidates_the_run() {
    for replace in [false, true] {
        let (runtime, _, _home, id, mut child) = recover_detached();
        let db = rusqlite::Connection::open(runtime.layout.db_dir().join("boxlite.db")).unwrap();
        // FAIL retains the marker inserted by this trigger, so the test knows
        // SQLite rejected a real write before it allows the next attempt.
        db.execute_batch("CREATE TABLE rejected_exit (n INTEGER);
            CREATE TRIGGER reject_stop BEFORE UPDATE ON box_state WHEN NEW.status = 'stopped'
            BEGIN INSERT INTO rejected_exit VALUES (1); SELECT RAISE(FAIL, 'temporary failure'); END;").unwrap();
        let task = runtime.sync_state.read().unwrap().recovered_watchers[&id]
            .1
            .clone();
        child.0.kill().unwrap();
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
        wait_until(|| task.is_finished()).await;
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
