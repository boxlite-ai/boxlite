use super::*;

#[tokio::test]
async fn watcher_retains_identity_after_handle_drop_and_reaps_cancelled_stop() {
    let (runtime, _dir) = create_test_runtime();
    let config = test_box_config_in_layout(false, &runtime);
    let layout = runtime
        .layout
        .box_layout(config.id.as_str(), false)
        .unwrap();
    let (pid, child) = spawn_dummy_process();
    let mut child = ChildGuard(child);
    let path = layout.pid_file_path();
    write_pid_file_with_fingerprint(&path, pid);
    let record = crate::util::PidFileReader::at(&path).read().unwrap();
    let mut state = running_state(pid);
    let lock = runtime.lock_manager.allocate().unwrap();
    state.set_lock_id(lock);
    runtime
        .disk_lock_manager
        .allocate_and_retrieve(lock)
        .unwrap();
    runtime.box_manager.add_box(&config, &state).unwrap();
    let (bx, _) = runtime.get_or_create_box_impl(config.clone(), state.clone());
    runtime
        .watchers
        .arm(&bx, &state, None, Some(record))
        .unwrap();
    drop(bx);
    let run = BoxRun::from_state(&state).unwrap();
    std::fs::write(&path, pid.to_string()).unwrap();
    assert!(matches!(
        runtime.cleanup_handle(&config, &layout, run),
        Err(BoxliteError::InvalidState(_))
    ));
    std::fs::remove_file(&path).unwrap();
    assert!(runtime.cleanup_handle(&config, &layout, run).is_err());
    write_pid_file_with_fingerprint(&path, pid);
    runtime.shutdown_token.cancel();
    runtime.sync_cleanup_pending.store(true, Ordering::Release);
    child.0.kill().unwrap();
    crate::util::ProcessMonitor::from_record(record)
        .observe_exit()
        .await;
    runtime.shutdown_sync();
    assert_eq!(
        child.0.try_wait().unwrap_err().raw_os_error(),
        Some(libc::ECHILD)
    );
}

#[test]
fn force_remove_after_launcher_exit_before_watcher() {
    let (runtime, _dir) = create_test_runtime();
    let config = test_box_config_in_layout(true, &runtime);
    let layout = runtime
        .layout
        .box_layout(config.id.as_str(), false)
        .unwrap();
    let (pid, child) = spawn_dummy_process();
    let mut child = ChildGuard(child);
    write_pid_file_with_fingerprint(&layout.pid_file_path(), pid);
    let mut state = BoxState::new();
    state.set_status(BoxStatus::Running);
    state.set_pid(Some(pid));
    let lock = runtime.lock_manager.allocate().unwrap();
    state.set_lock_id(lock);
    runtime
        .disk_lock_manager
        .allocate_and_retrieve(lock)
        .unwrap();
    runtime.box_manager.add_box(&config, &state).unwrap();
    runtime
        .remove_box_with_before_stop_hook(&config.id, true, || {
            child.0.kill().unwrap();
            child.0.wait().unwrap();
        })
        .expect("force remove must clean up an exited launcher");
    assert!(runtime.box_manager.box_by_id(&config.id).unwrap().is_none());
}

#[test]
fn cleanup_reconnect_checks_the_admitted_pid_and_fingerprint() {
    for engine in [crate::vmm::VmmKind::Native, crate::vmm::VmmKind::Libkrun] {
        check_cleanup_reconnect(engine);
    }
}

fn check_cleanup_reconnect(engine: crate::vmm::VmmKind) {
    let (runtime, _dir) = create_test_runtime();
    let mut config = test_box_config_in_layout(false, &runtime);
    config.engine_kind = engine;
    let layout = runtime
        .layout
        .box_layout(config.id.as_str(), false)
        .unwrap();
    let path = layout.pid_file_path();
    let (pid, child) = spawn_dummy_process();
    let _guard = ChildGuard(child);
    write_pid_file_with_fingerprint(&path, pid);
    let vm = reconnect_for_cleanup(&config, &layout, pid)
        .unwrap()
        .unwrap();
    assert_eq!(vm.pid(), pid);
    assert!(reconnect_for_cleanup(&config, &layout, pid + 1).is_err());
    let wrong = crate::util::process_start_time(pid)
        .unwrap()
        .wrapping_add(1);
    std::fs::write(&path, format!("{pid}\n{wrong}\n")).unwrap();
    assert!(reconnect_for_cleanup(&config, &layout, pid).is_err());
    assert!(vm.stop_with_timeout(std::time::Duration::ZERO).is_err());
    assert!(crate::util::is_process_alive(pid));
    std::fs::write(path, pid.to_string()).unwrap();
    assert!(
        reconnect_for_cleanup(&config, &layout, pid)
            .unwrap()
            .is_none()
    );
}
