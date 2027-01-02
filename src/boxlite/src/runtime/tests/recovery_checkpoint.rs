use super::tests::{
    ChildGuard, create_test_runtime, running_state, spawn_dummy_process, test_box_config_in_layout,
    write_pid_file_with_fingerprint,
};
use super::*;
use crate::litebox::archive::{GUEST_ROOTFS_FILENAME, MEMORY_FILENAME, STATE_FILENAME};

fn write_staged_checkpoint_files(checkpoint_dir: &std::path::Path) {
    std::fs::create_dir_all(checkpoint_dir).unwrap();
    std::fs::write(checkpoint_dir.join(STATE_FILENAME), b"state-bytes").unwrap();
    std::fs::write(checkpoint_dir.join(MEMORY_FILENAME), b"memory-bytes").unwrap();
    std::fs::write(checkpoint_dir.join(GUEST_ROOTFS_FILENAME), b"guest-bytes").unwrap();
}

fn staged_checkpoint(runtime: &RuntimeImpl) -> (BoxConfig, BoxState, BoxFilesystemLayout) {
    let config = test_box_config_in_layout(false, runtime);
    let layout = runtime
        .layout
        .box_layout(config.id.as_str(), false)
        .unwrap();
    write_staged_checkpoint_files(&layout.checkpoint_dir());
    let mut state = BoxState::new();
    state.status = BoxStatus::Configured;
    state.pending_memory_restore = true;
    state.rootfs_initialized = Some(true);
    (config, state, layout)
}

fn write_mismatched_pid_file(pid_file: &std::path::Path, pid: u32) {
    if let Some(parent) = pid_file.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let real_start = crate::util::process_start_time(pid).unwrap();
    let wrong_start = real_start.saturating_add(12_345);
    std::fs::write(pid_file, format!("{pid}\n{wrong_start}\n")).unwrap();
}

#[test]
fn adopt_recovered_shim_clears_pending_memory_restore() {
    let mut state = BoxState::new();
    state.pending_memory_restore = true;
    state.adopt_recovered_shim(4242);
    assert_eq!(state.status, BoxStatus::Running);
    assert_eq!(state.pid, Some(4242));
    assert!(!state.pending_memory_restore);
}

#[test]
fn pending_memory_restore_and_rootfs_initialized_serde_roundtrip() {
    let default_state = BoxState::new();
    let json = serde_json::to_value(&default_state).unwrap();
    assert!(json.get("pending_memory_restore").is_none());
    assert_eq!(
        json.get("rootfs_initialized"),
        Some(&serde_json::json!(false))
    );

    let mut legacy = BoxState::new();
    legacy.rootfs_initialized = None;
    let legacy_json = serde_json::to_value(&legacy).unwrap();
    assert!(legacy_json.get("rootfs_initialized").is_none());

    let mut active = BoxState::new();
    active.pending_memory_restore = true;
    active.rootfs_initialized = Some(true);
    let roundtrip: BoxState =
        serde_json::from_str(&serde_json::to_string(&active).unwrap()).unwrap();
    assert!(roundtrip.pending_memory_restore);
    assert_eq!(roundtrip.rootfs_initialized, Some(true));
}

#[test]
fn recovery_preserves_unstarted_and_before_write_failed_checkpoints() {
    let (runtime, _temp) = create_test_runtime();

    // Case #1: Configured + pending=true + pid=None, no shim.pid.
    let (cfg_unstarted, state_unstarted, layout_unstarted) = staged_checkpoint(&runtime);
    runtime
        .box_manager
        .add_box(&cfg_unstarted, &state_unstarted)
        .unwrap();

    // Case #2: Failed + pending=true + pid=None, stale dead shim.pid.
    let (cfg_retry, mut state_retry, layout_retry) = staged_checkpoint(&runtime);
    state_retry.status = BoxStatus::Failed;
    std::fs::write(layout_retry.pid_file_path(), "999999\n1\n").unwrap();
    runtime
        .box_manager
        .add_box(&cfg_retry, &state_retry)
        .unwrap();

    let watchers = runtime.recover_boxes().unwrap();
    assert!(watchers.is_empty());

    let loaded_unstarted = runtime.box_manager.update_box(&cfg_unstarted.id).unwrap();
    assert_eq!(loaded_unstarted.status, BoxStatus::Configured);
    assert!(loaded_unstarted.pending_memory_restore);
    assert_eq!(loaded_unstarted.pid, None);
    assert!(
        layout_unstarted
            .checkpoint_dir()
            .join(STATE_FILENAME)
            .exists()
    );
    assert!(
        layout_unstarted
            .checkpoint_dir()
            .join(MEMORY_FILENAME)
            .exists()
    );

    let loaded_retry = runtime.box_manager.update_box(&cfg_retry.id).unwrap();
    assert_eq!(loaded_retry.status, BoxStatus::Failed);
    assert!(loaded_retry.pending_memory_restore);
    assert_eq!(loaded_retry.pid, None);
    assert!(layout_retry.checkpoint_dir().join(STATE_FILENAME).exists());
    assert!(!layout_retry.pid_file_path().exists());
}

#[test]
fn recovery_cleans_delivered_checkpoint_when_shim_died_before_write_all() {
    let (runtime, _temp) = create_test_runtime();
    let (config, mut state, layout) = staged_checkpoint(&runtime);
    // BeforeWrite committed pending=false and pid=Some(dead_pid).
    state.pending_memory_restore = false;
    state.pid = Some(999_999);
    std::fs::write(layout.pid_file_path(), "999999\n1\n").unwrap();
    runtime.box_manager.add_box(&config, &state).unwrap();

    let watchers = runtime.recover_boxes().unwrap();
    assert!(watchers.is_empty());

    let loaded = runtime.box_manager.update_box(&config.id).unwrap();
    assert_eq!(loaded.status, BoxStatus::Stopped);
    assert_eq!(loaded.pid, None);
    assert!(!loaded.pending_memory_restore);
    assert!(!layout.checkpoint_dir().exists());
    assert!(!layout.pid_file_path().exists());
}

#[test]
fn recovery_cleans_live_uncommitted_checkpoint_shim_and_marks_stopped() {
    let (runtime, _temp) = create_test_runtime();
    let (pid, child) = spawn_dummy_process();
    let _child = ChildGuard(child);

    let (config, mut state, layout) = staged_checkpoint(&runtime);
    state.pending_memory_restore = false;
    state.pid = Some(pid);
    state.started_at = Some(chrono::Utc::now());
    write_pid_file_with_fingerprint(&layout.pid_file_path(), pid);
    runtime.box_manager.add_box(&config, &state).unwrap();

    let watchers = runtime.recover_boxes().unwrap();
    assert!(
        watchers.is_empty(),
        "cleaned uncommitted checkpoint shim must not get Running watcher"
    );
    assert!(
        !crate::util::is_process_alive(pid),
        "live uncommitted checkpoint shim must be stopped during recovery"
    );

    let loaded = runtime.box_manager.update_box(&config.id).unwrap();
    assert_eq!(loaded.status, BoxStatus::Stopped);
    assert_eq!(loaded.pid, None);
    assert_eq!(loaded.started_at, None);
    assert!(!loaded.pending_memory_restore);
    assert!(!layout.checkpoint_dir().exists());
    assert!(!layout.pid_file_path().exists());
}

/// Regression for #3482: a dead shim whose PID was reused by an unrelated live
/// process must not deadlock recovery, keep stale checkpoint state, or kill the
/// unrelated process.
#[test]
fn recovery_cleans_reused_pid_without_deadlock_or_killing_unrelated_process() {
    let (runtime, _temp) = create_test_runtime();

    for (initial_status, expected_status) in [
        (BoxStatus::Configured, BoxStatus::Stopped),
        (BoxStatus::Paused, BoxStatus::Stopped),
        (BoxStatus::Failed, BoxStatus::Failed),
    ] {
        let (pid, child) = spawn_dummy_process();
        let _child = ChildGuard(child);

        let (config, mut state, layout) = staged_checkpoint(&runtime);
        state.status = initial_status;
        state.pending_memory_restore = false;
        state.pid = Some(pid);
        write_mismatched_pid_file(&layout.pid_file_path(), pid);
        runtime.box_manager.add_box(&config, &state).unwrap();

        let watchers = runtime.recover_boxes().unwrap();
        assert!(watchers.is_empty());
        assert!(
            crate::util::is_process_alive(pid),
            "unrelated reused PID must never be killed"
        );

        let loaded = runtime.box_manager.update_box(&config.id).unwrap();
        assert_eq!(loaded.status, expected_status);
        assert_eq!(loaded.pid, None);
        assert!(!loaded.pending_memory_restore);
        assert!(!layout.checkpoint_dir().exists());
        assert!(!layout.pid_file_path().exists());
    }
}

#[test]
fn recovery_adopts_live_running_checkpoint_and_cleans_stopped_residual() {
    let (runtime, _temp) = create_test_runtime();
    let (pid, child) = spawn_dummy_process();
    let _child = ChildGuard(child);

    // Case #7: Running + live shim + guest-rootfs.ext4 kept until stop().
    let cfg_running = test_box_config_in_layout(false, &runtime);
    let layout_running = runtime
        .layout
        .box_layout(cfg_running.id.as_str(), false)
        .unwrap();
    std::fs::create_dir_all(layout_running.checkpoint_dir()).unwrap();
    std::fs::write(
        layout_running.checkpoint_dir().join(GUEST_ROOTFS_FILENAME),
        b"guest",
    )
    .unwrap();
    write_pid_file_with_fingerprint(&layout_running.pid_file_path(), pid);
    runtime
        .box_manager
        .add_box(&cfg_running, &running_state(pid))
        .unwrap();

    // Case #8: Stopped box after reboot with leftover checkpoint/ and shim.pid.
    let (cfg_stopped, mut state_stopped, layout_stopped) = staged_checkpoint(&runtime);
    state_stopped.status = BoxStatus::Stopped;
    state_stopped.pending_memory_restore = false;
    std::fs::write(layout_stopped.pid_file_path(), "999999\n1\n").unwrap();
    runtime
        .box_manager
        .add_box(&cfg_stopped, &state_stopped)
        .unwrap();

    let watchers = runtime.recover_boxes().unwrap();
    assert_eq!(watchers.len(), 1);
    assert_eq!(watchers[0].0.id(), &cfg_running.id);
    assert!(
        layout_running
            .checkpoint_dir()
            .join(GUEST_ROOTFS_FILENAME)
            .exists()
    );

    assert!(!layout_stopped.checkpoint_dir().exists());
    assert!(!layout_stopped.pid_file_path().exists());
}

#[test]
fn recovery_refuses_to_mutate_unverified_live_pid_without_shim_pid() {
    let (runtime, _temp) = create_test_runtime();
    let (pid, child) = spawn_dummy_process();
    let _child = ChildGuard(child);

    let (config, mut state, layout) = staged_checkpoint(&runtime);
    state.status = BoxStatus::Paused;
    state.pending_memory_restore = false;
    state.pid = Some(pid);
    // No shim.pid file on disk.
    runtime.box_manager.add_box(&config, &state).unwrap();

    let watchers = runtime.recover_boxes().unwrap();
    assert!(watchers.is_empty());
    assert!(crate::util::is_process_alive(pid));

    let loaded = runtime.box_manager.update_box(&config.id).unwrap();
    assert_eq!(loaded.status, BoxStatus::Paused);
    assert_eq!(loaded.pid, Some(pid));
    assert!(layout.checkpoint_dir().join(STATE_FILENAME).exists());
}

/// Regression for #3480: a single box with an unreadable directory must be
/// logged and skipped without preventing other healthy boxes from recovering.
#[cfg(unix)]
#[test]
fn recovery_isolates_single_box_error_without_blocking_healthy_box() {
    use std::os::unix::fs::PermissionsExt;

    // Skip if running as root (chmod 000 does not deny root).
    if unsafe { libc::geteuid() } == 0 {
        return;
    }

    let (runtime, _temp) = create_test_runtime();
    let (pid, child) = spawn_dummy_process();
    let _child = ChildGuard(child);

    // Broken box: unreadable box_home triggers PermissionDenied on try_exists().
    let (bad_cfg, mut bad_state, bad_layout) = staged_checkpoint(&runtime);
    bad_state.pending_memory_restore = false;
    bad_state.pid = Some(999_999);
    runtime.box_manager.add_box(&bad_cfg, &bad_state).unwrap();
    std::fs::set_permissions(&bad_cfg.box_home, std::fs::Permissions::from_mode(0o000)).unwrap();

    // Healthy running box.
    let ok_cfg = test_box_config_in_layout(false, &runtime);
    let ok_layout = runtime
        .layout
        .box_layout(ok_cfg.id.as_str(), false)
        .unwrap();
    write_pid_file_with_fingerprint(&ok_layout.pid_file_path(), pid);
    runtime
        .box_manager
        .add_box(&ok_cfg, &running_state(pid))
        .unwrap();

    let result = runtime.recover_boxes();
    // Restore permissions before any assertions so TempDir cleanup always succeeds.
    let _ = std::fs::set_permissions(&bad_cfg.box_home, std::fs::Permissions::from_mode(0o755));

    let watchers = result.expect("single broken box must not abort runtime recovery");
    assert_eq!(watchers.len(), 1);
    assert_eq!(watchers[0].0.id(), &ok_cfg.id);
    assert!(bad_layout.checkpoint_dir().exists());
}

#[test]
fn recovery_skips_orphan_directory_with_live_shim_and_blocks_pending_snapshot() {
    let (runtime, _temp) = create_test_runtime();
    let (pid, child) = spawn_dummy_process();
    let _child = ChildGuard(child);

    // Orphan directory (no DB record) with a live shim.pid.
    let orphan_id = "01JZZZZZZZZZZZZZZZZZZZZZZZ";
    let orphan_dir = runtime.layout.boxes_dir().join(orphan_id);
    std::fs::create_dir_all(&orphan_dir).unwrap();
    write_pid_file_with_fingerprint(&orphan_dir.join("shim.pid"), pid);

    // Pending restore box with a .snapshot_pending marker.
    let (cfg, state, layout) = staged_checkpoint(&runtime);
    let marker = layout.root().join(".snapshot_pending");
    std::fs::write(
        &marker,
        r#"{"snapshot_dir":"/nonexistent","container_disk":"/nonexistent"}"#,
    )
    .unwrap();
    runtime.box_manager.add_box(&cfg, &state).unwrap();

    runtime.recover_boxes().unwrap();
    assert!(
        orphan_dir.exists(),
        "orphan with live shim must not be deleted"
    );
    assert!(
        marker.exists(),
        "pending restore must skip recover_pending_snapshot"
    );
}

#[tokio::test]
async fn ensure_disk_mutable_blocks_pending_paused_and_uncommitted_live_shim() {
    let (runtime, _temp) = create_test_runtime();
    let (pid, child) = spawn_dummy_process();
    let _child = ChildGuard(child);

    // Pending restore box -> rejected.
    let (pending_cfg, pending_state, _) = staged_checkpoint(&runtime);
    let (pending_bx, _) = runtime.get_or_create_box_impl(pending_cfg, pending_state);
    assert!(matches!(
        pending_bx.ensure_disk_mutable(),
        Err(BoxliteError::InvalidState(_))
    ));

    // Paused box -> rejected.
    let paused_cfg = test_box_config_in_layout(false, &runtime);
    let mut paused_state = BoxState::new();
    paused_state.status = BoxStatus::Paused;
    let (paused_bx, _) = runtime.get_or_create_box_impl(paused_cfg, paused_state);
    assert!(matches!(
        paused_bx.ensure_disk_mutable(),
        Err(BoxliteError::InvalidState(_))
    ));

    // Configured box with live shim.pid -> rejected.
    let live_cfg = test_box_config_in_layout(false, &runtime);
    write_pid_file_with_fingerprint(&live_cfg.box_home.join("shim.pid"), pid);
    let (live_bx, _) = runtime.get_or_create_box_impl(live_cfg, BoxState::new());
    assert!(matches!(
        live_bx.ensure_disk_mutable(),
        Err(BoxliteError::InvalidState(_))
    ));

    // Running box with live shim.pid -> allowed (online clone/snapshot path).
    let running_cfg = test_box_config_in_layout(false, &runtime);
    write_pid_file_with_fingerprint(&running_cfg.box_home.join("shim.pid"), pid);
    let (running_bx, _) = runtime.get_or_create_box_impl(running_cfg, running_state(pid));
    assert!(running_bx.ensure_disk_mutable().is_ok());

    // Configured + live state.pid + missing shim.pid -> rejected.
    let unverified_cfg = test_box_config_in_layout(false, &runtime);
    let mut unverified_state = BoxState::new();
    unverified_state.status = BoxStatus::Configured;
    unverified_state.pid = Some(pid);
    let (unverified_bx, _) = runtime.get_or_create_box_impl(unverified_cfg, unverified_state);
    assert!(matches!(
        unverified_bx.ensure_disk_mutable(),
        Err(BoxliteError::InvalidState(_))
    ));

    // Failed + live state.pid + corrupt shim.pid -> rejected.
    let corrupt_cfg = test_box_config_in_layout(false, &runtime);
    std::fs::create_dir_all(&corrupt_cfg.box_home).unwrap();
    std::fs::write(corrupt_cfg.box_home.join("shim.pid"), "corrupt\n").unwrap();
    let mut corrupt_state = BoxState::new();
    corrupt_state.status = BoxStatus::Failed;
    corrupt_state.pid = Some(pid);
    let (corrupt_bx, _) = runtime.get_or_create_box_impl(corrupt_cfg, corrupt_state);
    assert!(matches!(
        corrupt_bx.ensure_disk_mutable(),
        Err(BoxliteError::InvalidState(_))
    ));

    // Configured / Failed + live state.pid + explicit PID reuse mismatch -> allowed.
    for status in [BoxStatus::Configured, BoxStatus::Failed] {
        let reused_cfg = test_box_config_in_layout(false, &runtime);
        write_mismatched_pid_file(&reused_cfg.box_home.join("shim.pid"), pid);
        let mut reused_state = BoxState::new();
        reused_state.status = status;
        reused_state.pid = Some(pid);
        let (reused_bx, _) = runtime.get_or_create_box_impl(reused_cfg, reused_state);
        assert!(
            reused_bx.ensure_disk_mutable().is_ok(),
            "explicit PID reuse in status {status} must allow offline disk mutation"
        );
    }
}

#[tokio::test]
async fn paused_stop_kills_verified_live_shim_and_cleans_checkpoint() {
    let (runtime, _temp) = create_test_runtime();
    let (pid, mut child) = spawn_dummy_process();

    let (config, mut state, layout) = staged_checkpoint(&runtime);
    state.status = BoxStatus::Paused;
    state.pending_memory_restore = false;
    state.pid = Some(pid);
    let lock_id = runtime.lock_manager.allocate().unwrap();
    runtime
        .disk_lock_manager
        .allocate_and_retrieve(lock_id)
        .unwrap();
    state.set_lock_id(lock_id);
    write_pid_file_with_fingerprint(&layout.pid_file_path(), pid);
    runtime.box_manager.add_box(&config, &state).unwrap();

    let (bx, _) = runtime.get_or_create_box_impl(config.clone(), state);
    bx.stop().await.expect("stop paused live shim must succeed");

    assert!(
        !crate::util::is_process_alive(pid),
        "stop() on Paused box must actually stop the verified live shim"
    );
    assert!(!layout.pid_file_path().exists());
    assert!(!layout.checkpoint_dir().exists());

    let loaded = runtime.box_manager.update_box(&config.id).unwrap();
    assert_eq!(loaded.status, BoxStatus::Stopped);
    assert_eq!(loaded.pid, None);
    assert!(!loaded.pending_memory_restore);

    let _ = child.wait();
}

#[tokio::test]
async fn paused_stop_refuses_unverified_live_shim_without_mutating_state() {
    let (runtime, _temp) = create_test_runtime();
    let (pid, child) = spawn_dummy_process();
    let _child = ChildGuard(child);

    let (config, mut state, layout) = staged_checkpoint(&runtime);
    state.status = BoxStatus::Paused;
    state.pending_memory_restore = false;
    state.pid = Some(pid);
    let lock_id = runtime.lock_manager.allocate().unwrap();
    runtime
        .disk_lock_manager
        .allocate_and_retrieve(lock_id)
        .unwrap();
    state.set_lock_id(lock_id);
    // Missing shim.pid makes the live DB PID unverified.
    runtime.box_manager.add_box(&config, &state).unwrap();

    let (bx, _) = runtime.get_or_create_box_impl(config.clone(), state);
    let err = bx.stop().await.unwrap_err();
    assert!(matches!(err, BoxliteError::InvalidState(_)));
    assert!(
        crate::util::is_process_alive(pid),
        "refused stop() must not kill an unverified live PID"
    );
    assert!(layout.checkpoint_dir().join(STATE_FILENAME).exists());

    let loaded = runtime.box_manager.update_box(&config.id).unwrap();
    assert_eq!(loaded.status, BoxStatus::Paused);
    assert_eq!(loaded.pid, Some(pid));
}

#[tokio::test]
async fn paused_stop_cleans_reused_pid_without_killing_unrelated_process() {
    let (runtime, _temp) = create_test_runtime();
    let (pid, child) = spawn_dummy_process();
    let _child = ChildGuard(child);

    let (config, mut state, layout) = staged_checkpoint(&runtime);
    state.status = BoxStatus::Paused;
    state.pending_memory_restore = false;
    state.pid = Some(pid);
    let lock_id = runtime.lock_manager.allocate().unwrap();
    runtime
        .disk_lock_manager
        .allocate_and_retrieve(lock_id)
        .unwrap();
    state.set_lock_id(lock_id);
    write_mismatched_pid_file(&layout.pid_file_path(), pid);
    runtime.box_manager.add_box(&config, &state).unwrap();

    let (bx, _) = runtime.get_or_create_box_impl(config.clone(), state);
    bx.stop()
        .await
        .expect("stop on provably reused PID must succeed");

    assert!(
        crate::util::is_process_alive(pid),
        "unrelated reused PID must never be killed"
    );
    assert!(!layout.pid_file_path().exists());
    assert!(!layout.checkpoint_dir().exists());

    let loaded = runtime.box_manager.update_box(&config.id).unwrap();
    assert_eq!(loaded.status, BoxStatus::Stopped);
    assert_eq!(loaded.pid, None);
    assert!(!loaded.pending_memory_restore);
}

#[test]
fn force_remove_paused_exited_box_succeeds_without_cgroup() {
    let (runtime, _temp) = create_test_runtime();
    let (config, mut state, layout) = staged_checkpoint(&runtime);
    state.status = BoxStatus::Paused;
    state.pending_memory_restore = false;
    state.pid = None;
    let lock_id = runtime.lock_manager.allocate().unwrap();
    runtime
        .disk_lock_manager
        .allocate_and_retrieve(lock_id)
        .unwrap();
    state.set_lock_id(lock_id);
    runtime.box_manager.add_box(&config, &state).unwrap();

    runtime
        .remove_box(&config.id, true)
        .expect("force-remove of paused exited box must succeed when no cgroup exists");

    assert!(
        runtime.box_manager.box_by_id(&config.id).unwrap().is_none(),
        "DB row must be removed after force-remove succeeds"
    );
    assert!(
        !layout.root().exists(),
        "box directory must be removed after force-remove succeeds"
    );
}

#[test]
fn recovery_persists_legacy_lock_id_on_unverified_live_pid_and_handles_dead_shim_pid() {
    let (runtime, _temp) = create_test_runtime();
    let (pid, child) = spawn_dummy_process();
    let _child = ChildGuard(child);

    // Legacy row (lock_id = None), live DB PID A, shim.pid points to dead PID B.
    let (config, mut state, layout) = staged_checkpoint(&runtime);
    state.status = BoxStatus::Paused;
    state.pending_memory_restore = false;
    state.pid = Some(pid);
    assert!(state.lock_id.is_none());
    std::fs::write(layout.pid_file_path(), "999999\n1\n").unwrap();
    runtime.box_manager.add_box(&config, &state).unwrap();

    let watchers = runtime.recover_boxes().unwrap();
    assert!(watchers.is_empty());
    assert!(crate::util::is_process_alive(pid));

    let loaded = runtime.box_manager.update_box(&config.id).unwrap();
    assert_eq!(loaded.status, BoxStatus::Paused);
    assert_eq!(loaded.pid, Some(pid));
    assert!(
        loaded.lock_id.is_some(),
        "newly allocated legacy lock_id must be persisted before early return"
    );
    assert!(layout.checkpoint_dir().join(STATE_FILENAME).exists());
    assert!(layout.pid_file_path().exists());
}

#[tokio::test]
async fn failed_stop_refuses_unverified_live_shim_without_mutating_state() {
    let (runtime, _temp) = create_test_runtime();
    let (pid, child) = spawn_dummy_process();
    let _child = ChildGuard(child);

    let config = test_box_config_in_layout(false, &runtime);
    let mut state = BoxState::new();
    state.status = BoxStatus::Failed;
    state.pid = Some(pid);
    let lock_id = runtime.lock_manager.allocate().unwrap();
    runtime
        .disk_lock_manager
        .allocate_and_retrieve(lock_id)
        .unwrap();
    state.set_lock_id(lock_id);
    // Missing shim.pid makes the live DB PID unverified.
    runtime.box_manager.add_box(&config, &state).unwrap();

    let (bx, _) = runtime.get_or_create_box_impl(config.clone(), state);
    let err = bx.stop().await.unwrap_err();
    assert!(matches!(err, BoxliteError::InvalidState(_)));
    assert!(
        crate::util::is_process_alive(pid),
        "refused stop() on Failed box must not kill an unverified live PID"
    );

    let loaded = runtime.box_manager.update_box(&config.id).unwrap();
    assert_eq!(loaded.status, BoxStatus::Failed);
    assert_eq!(loaded.pid, Some(pid));
}

#[test]
fn recovery_settles_non_checkpoint_running_box_with_missing_or_corrupt_pid_file() {
    let (runtime, _temp) = create_test_runtime();
    let (pid, child) = spawn_dummy_process();
    let _child = ChildGuard(child);

    let missing_cfg = test_box_config_in_layout(true, &runtime);
    runtime
        .box_manager
        .add_box(&missing_cfg, &running_state(pid))
        .unwrap();

    let corrupt_cfg = test_box_config_in_layout(true, &runtime);
    let corrupt_layout = runtime
        .layout
        .box_layout(corrupt_cfg.id.as_str(), false)
        .unwrap();
    std::fs::create_dir_all(corrupt_layout.root()).unwrap();
    std::fs::write(corrupt_layout.pid_file_path(), "not-a-valid-pid").unwrap();
    runtime
        .box_manager
        .add_box(&corrupt_cfg, &running_state(pid))
        .unwrap();

    let watchers = runtime.recover_boxes().unwrap();
    assert!(watchers.is_empty());

    let missing_loaded = runtime.box_manager.update_box(&missing_cfg.id).unwrap();
    assert_eq!(missing_loaded.status, BoxStatus::Stopped);

    let corrupt_loaded = runtime.box_manager.update_box(&corrupt_cfg.id).unwrap();
    assert_eq!(corrupt_loaded.status, BoxStatus::Stopped);
    assert!(!corrupt_layout.pid_file_path().exists());
}

#[test]
fn shutdown_sync_refuses_to_signal_unverified_checkpoint_and_paused_boxes() {
    let (runtime, _temp) = create_test_runtime();
    let (ckpt_pid, ckpt_child) = spawn_dummy_process();
    let _ckpt_child = ChildGuard(ckpt_child);
    let (paused_pid, paused_child) = spawn_dummy_process();
    let _paused_child = ChildGuard(paused_child);

    // Non-detached Running box with checkpoint/ and missing shim.pid (UnverifiedLive).
    let (ckpt_cfg, mut ckpt_state, ckpt_layout) = staged_checkpoint(&runtime);
    ckpt_state.status = BoxStatus::Running;
    ckpt_state.pending_memory_restore = false;
    ckpt_state.pid = Some(ckpt_pid);
    runtime.box_manager.add_box(&ckpt_cfg, &ckpt_state).unwrap();

    // Non-detached Paused box with live state.pid and missing shim.pid.
    let paused_cfg = test_box_config_in_layout(false, &runtime);
    let mut paused_state = BoxState::new();
    paused_state.status = BoxStatus::Paused;
    paused_state.pid = Some(paused_pid);
    runtime
        .box_manager
        .add_box(&paused_cfg, &paused_state)
        .unwrap();

    runtime.shutdown_sync();

    assert!(
        crate::util::is_process_alive(ckpt_pid),
        "shutdown_sync must not signal an unverified checkpoint PID"
    );
    assert!(
        crate::util::is_process_alive(paused_pid),
        "shutdown_sync must not signal a Paused box PID"
    );
    assert!(ckpt_layout.checkpoint_dir().join(STATE_FILENAME).exists());
    assert_eq!(
        runtime.box_manager.update_box(&ckpt_cfg.id).unwrap().status,
        BoxStatus::Running
    );
    assert_eq!(
        runtime
            .box_manager
            .update_box(&paused_cfg.id)
            .unwrap()
            .status,
        BoxStatus::Paused
    );
}

#[test]
fn recovery_phase1_and_phase15_protect_unverified_live_pid_with_dead_shim_pid() {
    let (runtime, _temp) = create_test_runtime();
    let (pid_a, child_a) = spawn_dummy_process();
    let _child_a = ChildGuard(child_a);

    // Phase 1: auto_delete=Some(1), DB PID A is alive, shim.pid points to dead PID B.
    let mut auto_rm_cfg = test_box_config_in_layout(false, &runtime);
    auto_rm_cfg.options.auto_delete = Some(1);
    assert!(auto_rm_cfg.options.removes_on_stop());
    let auto_rm_layout = runtime
        .layout
        .box_layout(auto_rm_cfg.id.as_str(), false)
        .unwrap();
    std::fs::create_dir_all(auto_rm_layout.root()).unwrap();
    std::fs::write(auto_rm_layout.pid_file_path(), "999999\n1\n").unwrap();
    let mut auto_rm_state = BoxState::new();
    auto_rm_state.status = BoxStatus::Failed;
    auto_rm_state.pid = Some(pid_a);
    runtime
        .box_manager
        .add_box(&auto_rm_cfg, &auto_rm_state)
        .unwrap();

    // Phase 1.5: no checkpoint/ and non-Paused status, DB PID A is alive,
    // shim.pid points to dead PID B, .snapshot_pending marker present.
    let snap_cfg = test_box_config_in_layout(false, &runtime);
    let snap_layout = runtime
        .layout
        .box_layout(snap_cfg.id.as_str(), false)
        .unwrap();
    std::fs::create_dir_all(snap_layout.root()).unwrap();
    std::fs::write(snap_layout.pid_file_path(), "999999\n1\n").unwrap();
    let marker = snap_layout.root().join(".snapshot_pending");
    std::fs::write(
        &marker,
        r#"{"snapshot_dir":"/nonexistent","container_disk":"/nonexistent"}"#,
    )
    .unwrap();
    let mut snap_state = BoxState::new();
    snap_state.status = BoxStatus::Failed;
    snap_state.pending_memory_restore = false;
    snap_state.pid = Some(pid_a);
    runtime.box_manager.add_box(&snap_cfg, &snap_state).unwrap();

    runtime.recover_boxes().unwrap();

    assert!(
        auto_rm_layout.root().exists(),
        "Phase 1 must not remove auto_remove box dir with unverified live DB PID"
    );
    assert!(
        runtime
            .box_manager
            .box_by_id(&auto_rm_cfg.id)
            .unwrap()
            .is_some(),
        "Phase 1 must not remove auto_remove DB record with unverified live DB PID"
    );
    assert!(
        marker.exists(),
        "Phase 1.5 must not run recover_pending_snapshot with unverified live DB PID"
    );
    assert!(crate::util::is_process_alive(pid_a));
}

#[tokio::test]
async fn stopped_stop_refuses_unverified_live_checkpoint_shim_without_mutating_state() {
    let (runtime, _temp) = create_test_runtime();
    let (pid, child) = spawn_dummy_process();
    let _child = ChildGuard(child);

    let (mut config, mut state, layout) = staged_checkpoint(&runtime);
    config.options.auto_delete = Some(1);
    assert!(config.options.removes_on_stop());
    state.status = BoxStatus::Stopped;
    state.pending_memory_restore = false;
    state.pid = None;
    let lock_id = runtime.lock_manager.allocate().unwrap();
    runtime
        .disk_lock_manager
        .allocate_and_retrieve(lock_id)
        .unwrap();
    state.set_lock_id(lock_id);
    // Legacy PID file without start_time fingerprint makes the live PID UnverifiedLive.
    std::fs::write(layout.pid_file_path(), format!("{pid}\n")).unwrap();
    runtime.box_manager.add_box(&config, &state).unwrap();

    let (bx, _) = runtime.get_or_create_box_impl(config.clone(), state);
    let err = bx.stop().await.unwrap_err();
    assert!(matches!(err, BoxliteError::InvalidState(_)));
    assert!(
        crate::util::is_process_alive(pid),
        "refused stop() on Stopped box must not kill an unverified live PID"
    );
    assert!(layout.checkpoint_dir().join(STATE_FILENAME).exists());
    assert!(layout.pid_file_path().exists());
    assert!(layout.root().exists());

    let loaded = runtime
        .box_manager
        .box_by_id(&config.id)
        .unwrap()
        .expect("refused stop() must not auto-remove DB record")
        .1;
    assert_eq!(loaded.status, BoxStatus::Stopped);
    assert_eq!(loaded.pid, None);
}

#[tokio::test]
async fn stopped_stop_kills_verified_live_checkpoint_shim_and_cleans_checkpoint() {
    let (runtime, _temp) = create_test_runtime();
    let (pid, mut child) = spawn_dummy_process();

    let (config, mut state, layout) = staged_checkpoint(&runtime);
    state.status = BoxStatus::Stopped;
    state.pending_memory_restore = false;
    state.pid = None;
    let lock_id = runtime.lock_manager.allocate().unwrap();
    runtime
        .disk_lock_manager
        .allocate_and_retrieve(lock_id)
        .unwrap();
    state.set_lock_id(lock_id);
    write_pid_file_with_fingerprint(&layout.pid_file_path(), pid);
    runtime.box_manager.add_box(&config, &state).unwrap();

    let (bx, _) = runtime.get_or_create_box_impl(config.clone(), state);
    bx.stop()
        .await
        .expect("stop on Stopped box with verified live shim must succeed");

    assert!(
        !crate::util::is_process_alive(pid),
        "stop() on Stopped box must stop the verified live shim"
    );
    assert!(!layout.pid_file_path().exists());
    assert!(!layout.checkpoint_dir().exists());

    let loaded = runtime.box_manager.update_box(&config.id).unwrap();
    assert_eq!(loaded.status, BoxStatus::Stopped);
    assert_eq!(loaded.pid, None);
    assert!(!loaded.pending_memory_restore);

    let _ = child.wait();
}

#[test]
fn recovery_adopts_configured_box_without_checkpoint_from_legacy_live_shim_pid() {
    let (runtime, _temp) = create_test_runtime();
    let (pid, child) = spawn_dummy_process();
    let _child = ChildGuard(child);

    let config = test_box_config_in_layout(false, &runtime);
    let layout = runtime
        .layout
        .box_layout(config.id.as_str(), false)
        .unwrap();
    std::fs::create_dir_all(layout.root()).unwrap();
    // Legacy single-line shim.pid without start_time fingerprint.
    std::fs::write(layout.pid_file_path(), format!("{pid}\n")).unwrap();
    let state = BoxState::new();
    assert_eq!(state.status, BoxStatus::Configured);
    assert_eq!(state.pid, None);
    assert!(!state.pending_memory_restore);
    runtime.box_manager.add_box(&config, &state).unwrap();

    let watchers = runtime.recover_boxes().unwrap();
    assert_eq!(watchers.len(), 1);
    assert_eq!(watchers[0].0.id(), &config.id);

    let loaded = runtime.box_manager.update_box(&config.id).unwrap();
    assert_eq!(loaded.status, BoxStatus::Running);
    assert_eq!(loaded.pid, Some(pid));
    assert!(layout.pid_file_path().exists());
}

#[tokio::test]
async fn recovery_keeps_configured_checkpoint_with_legacy_live_shim_and_start_refuses() {
    let (runtime, _temp) = create_test_runtime();
    let (pid, child) = spawn_dummy_process();
    let _child = ChildGuard(child);

    let (config, mut state, layout) = staged_checkpoint(&runtime);
    state.pending_memory_restore = false;
    state.pid = None;
    assert_eq!(state.status, BoxStatus::Configured);
    // Legacy single-line shim.pid without start_time fingerprint is UnverifiedLive.
    std::fs::write(layout.pid_file_path(), format!("{pid}\n")).unwrap();
    runtime.box_manager.add_box(&config, &state).unwrap();

    let watchers = runtime.recover_boxes().unwrap();
    assert!(watchers.is_empty());
    assert!(crate::util::is_process_alive(pid));

    let loaded = runtime.box_manager.update_box(&config.id).unwrap();
    assert_eq!(loaded.status, BoxStatus::Configured);
    assert_eq!(loaded.pid, None);
    assert!(layout.checkpoint_dir().join(STATE_FILENAME).exists());
    assert!(layout.pid_file_path().exists());

    let err = crate::litebox::BoxBuilder::new(runtime.clone(), config, loaded, None)
        .unwrap()
        .build(false, tokio_util::sync::CancellationToken::new())
        .await
        .err()
        .expect("start must refuse unresolved checkpoint with unverified live shim");
    assert!(matches!(err, BoxliteError::InvalidState(_)), "{err:?}");
    assert!(
        err.to_string().contains("unresolved checkpoint restore"),
        "unexpected error: {err}"
    );
    assert!(crate::util::is_process_alive(pid));
    assert!(layout.checkpoint_dir().join(STATE_FILENAME).exists());
}

#[tokio::test]
async fn start_refuses_configured_box_without_checkpoint_when_legacy_live_shim_exists() {
    let (runtime, _temp) = create_test_runtime();
    let (pid, child) = spawn_dummy_process();
    let _child = ChildGuard(child);

    let config = test_box_config_in_layout(false, &runtime);
    let layout = runtime
        .layout
        .box_layout(config.id.as_str(), false)
        .unwrap();
    std::fs::create_dir_all(layout.root()).unwrap();
    // Legacy single-line shim.pid without start_time fingerprint is UnverifiedLive.
    std::fs::write(layout.pid_file_path(), format!("{pid}\n")).unwrap();
    let state = BoxState::new();
    assert_eq!(state.status, BoxStatus::Configured);
    assert_eq!(state.pid, None);
    assert!(!state.pending_memory_restore);
    assert!(!layout.checkpoint_dir().exists());
    runtime.box_manager.add_box(&config, &state).unwrap();

    // Bypass recover_boxes() and invoke BoxBuilder::build directly.
    let err = crate::litebox::BoxBuilder::new(runtime.clone(), config, state, None)
        .unwrap()
        .build(false, tokio_util::sync::CancellationToken::new())
        .await
        .err()
        .expect("start must refuse box with live or unverified shim even without checkpoint");
    assert!(matches!(err, BoxliteError::InvalidState(_)), "{err:?}");
    assert!(
        err.to_string().contains("live or unverified shim exists"),
        "unexpected error: {err}"
    );
    assert!(crate::util::is_process_alive(pid));
    assert!(layout.pid_file_path().exists());
    assert!(!layout.checkpoint_dir().exists());
}

#[test]
fn recovery_keeps_remove_on_stop_paused_box_with_unverified_live_pid() {
    let (runtime, _temp) = create_test_runtime();
    let (pid, child) = spawn_dummy_process();
    let _child = ChildGuard(child);

    let (mut cfg, mut state, layout) = staged_checkpoint(&runtime);
    cfg.options.auto_delete = Some(0);
    state.status = BoxStatus::Paused;
    state.pending_memory_restore = false;
    state.pid = Some(pid);
    // No shim.pid file on disk.
    runtime.box_manager.add_box(&cfg, &state).unwrap();

    runtime.recover_boxes().unwrap();
    assert!(crate::util::is_process_alive(pid));
    assert!(runtime.box_manager.box_by_id(&cfg.id).unwrap().is_some());
    assert!(layout.checkpoint_dir().join(STATE_FILENAME).exists());
}

#[test]
fn recovery_cleans_paused_box_without_checkpoint_dir_when_shim_live() {
    let (runtime, _temp) = create_test_runtime();
    let (pid, child) = spawn_dummy_process();
    let _child = ChildGuard(child);

    let config = test_box_config_in_layout(false, &runtime);
    let layout = runtime
        .layout
        .box_layout(config.id.as_str(), false)
        .unwrap();
    let mut state = BoxState::new();
    state.status = BoxStatus::Paused;
    state.pending_memory_restore = false;
    state.pid = Some(pid);
    state.started_at = Some(chrono::Utc::now());
    let lock_id = runtime.lock_manager.allocate().unwrap();
    runtime
        .disk_lock_manager
        .allocate_and_retrieve(lock_id)
        .unwrap();
    state.set_lock_id(lock_id);
    write_pid_file_with_fingerprint(&layout.pid_file_path(), pid);
    assert!(!layout.checkpoint_dir().exists());
    runtime.box_manager.add_box(&config, &state).unwrap();

    let recovered = runtime
        .recover_single_box(config.clone(), state)
        .expect("recover_single_box should succeed");
    assert!(
        recovered.is_none(),
        "Paused box without checkpoint/ must not be promoted to Running"
    );
    assert!(
        !crate::util::is_process_alive(pid),
        "live Paused shim must be stopped during recovery"
    );

    let loaded = runtime.box_manager.update_box(&config.id).unwrap();
    assert_eq!(loaded.status, BoxStatus::Stopped);
    assert_eq!(loaded.pid, None);
    assert_eq!(loaded.started_at, None);
    assert!(!loaded.pending_memory_restore);
    assert!(!layout.checkpoint_dir().exists());
    assert!(!layout.pid_file_path().exists());
}

fn jailed_restore_fixture(
    runtime: &RuntimeImpl,
    jailer_enabled: bool,
) -> (BoxConfig, BoxState, BoxFilesystemLayout) {
    let (mut config, mut state, layout) = staged_checkpoint(runtime);
    config.options.advanced.security.jailer_enabled = jailer_enabled;
    state.status = BoxStatus::Running;
    state.pid = Some(999_999);
    state.started_at = Some(chrono::Utc::now());
    state.pending_memory_restore = true;
    let lock_id = runtime.lock_manager.allocate().unwrap();
    runtime
        .disk_lock_manager
        .allocate_and_retrieve(lock_id)
        .unwrap();
    state.set_lock_id(lock_id);
    std::fs::write(layout.pid_file_path(), "999999\n1\n").unwrap();
    runtime.box_manager.add_box(&config, &state).unwrap();
    (config, state, layout)
}

#[test]
fn recovery_reaps_live_jailed_cgroup_and_marks_stopped() {
    let (runtime, _temp) = create_test_runtime();
    for initial_status in [BoxStatus::Running, BoxStatus::Configured] {
        let (config, mut state, layout) = jailed_restore_fixture(&runtime, true);
        state.status = initial_status;
        runtime.box_manager.save_box(&config.id, &state).unwrap();
        let check_called = std::cell::Cell::new(false);
        let reap_called = std::cell::Cell::new(false);

        let recovered = runtime
            .recover_single_box_with_cgroup_hooks(
                config.clone(),
                state,
                |_| {
                    check_called.set(true);
                    Err(BoxliteError::InvalidState(
                        "cgroup still has live processes: 1234".into(),
                    ))
                },
                |_| {
                    reap_called.set(true);
                    Ok(())
                },
            )
            .expect("reaped live cgroup should mark Stopped instead of failing recovery");
        assert!(recovered.is_none());
        assert!(check_called.get());
        assert!(reap_called.get());

        let loaded = runtime.box_manager.update_box(&config.id).unwrap();
        assert_eq!(loaded.status, BoxStatus::Stopped);
        assert_eq!(loaded.pid, None);
        assert_eq!(loaded.started_at, None);
        assert!(!loaded.pending_memory_restore);
        assert!(!layout.checkpoint_dir().exists());
        assert!(!layout.pid_file_path().exists());
    }
}

#[test]
fn recovery_fences_jailed_box_as_paused_when_cgroup_reap_fails() {
    let (runtime, _temp) = create_test_runtime();
    let (config, state, layout) = jailed_restore_fixture(&runtime, true);
    let check_called = std::cell::Cell::new(false);
    let reap_called = std::cell::Cell::new(false);

    let recovered = runtime
        .recover_single_box_with_cgroup_hooks(
            config.clone(),
            state,
            |_| {
                check_called.set(true);
                Err(BoxliteError::InvalidState(
                    "cgroup still has live processes: 1234".into(),
                ))
            },
            |_| {
                reap_called.set(true);
                Err(BoxliteError::InvalidState(
                    "cgroup failed to drain in time".into(),
                ))
            },
        )
        .expect("failed cgroup reap should fence as Paused instead of failing recovery");
    assert!(recovered.is_none());
    assert!(check_called.get());
    assert!(reap_called.get());

    let loaded = runtime.box_manager.update_box(&config.id).unwrap();
    assert_eq!(loaded.status, BoxStatus::Paused);
    assert_eq!(loaded.pid, None);
    assert_eq!(loaded.started_at, None);
    assert!(!loaded.pending_memory_restore);
    assert!(layout.checkpoint_dir().join(STATE_FILENAME).exists());
    assert!(layout.pid_file_path().exists());
}

#[test]
fn recovery_keeps_state_and_checkpoint_when_jailed_cgroup_check_fails() {
    let (runtime, _temp) = create_test_runtime();
    let (config, state, layout) = jailed_restore_fixture(&runtime, true);
    let original_status = state.status;
    let original_pid = state.pid;
    let original_started_at = state.started_at;
    let original_pending = state.pending_memory_restore;
    let check_called = std::cell::Cell::new(false);
    let reap_called = std::cell::Cell::new(false);

    let recovered = runtime
        .recover_single_box_with_cgroup_hooks(
            config.clone(),
            state,
            |_| {
                check_called.set(true);
                Err(BoxliteError::Engine("failed to read cgroup.procs".into()))
            },
            |_| {
                reap_called.set(true);
                Ok(())
            },
        )
        .expect("unverifiable cgroup should fail closed without failing recovery");
    assert!(recovered.is_none());
    assert!(check_called.get());
    assert!(!reap_called.get());

    let loaded = runtime.box_manager.update_box(&config.id).unwrap();
    assert_eq!(loaded.status, original_status);
    assert_eq!(loaded.pid, original_pid);
    assert_eq!(loaded.started_at, original_started_at);
    assert_eq!(loaded.pending_memory_restore, original_pending);
    assert!(layout.checkpoint_dir().join(STATE_FILENAME).exists());
    assert!(layout.pid_file_path().exists());
}

#[test]
fn recovery_proceeds_when_non_jailed_or_cgroup_empty() {
    let (runtime, _temp) = create_test_runtime();

    let (non_jailed_cfg, non_jailed_state, non_jailed_layout) =
        jailed_restore_fixture(&runtime, false);
    let non_jailed_called = std::cell::Cell::new(false);
    let non_jailed_reap_called = std::cell::Cell::new(false);
    let recovered = runtime
        .recover_single_box_with_cgroup_hooks(
            non_jailed_cfg.clone(),
            non_jailed_state,
            |_| {
                non_jailed_called.set(true);
                Err(BoxliteError::InvalidState("must not run".into()))
            },
            |_| {
                non_jailed_reap_called.set(true);
                Err(BoxliteError::InvalidState("must not run".into()))
            },
        )
        .expect("non-jailed recovery should proceed");
    assert!(recovered.is_none());
    assert!(!non_jailed_called.get());
    assert!(!non_jailed_reap_called.get());
    let non_jailed_loaded = runtime.box_manager.update_box(&non_jailed_cfg.id).unwrap();
    assert_eq!(non_jailed_loaded.status, BoxStatus::Stopped);
    assert!(!non_jailed_loaded.pending_memory_restore);
    assert!(!non_jailed_layout.checkpoint_dir().exists());
    assert!(!non_jailed_layout.pid_file_path().exists());

    let (jailed_cfg, jailed_state, jailed_layout) = jailed_restore_fixture(&runtime, true);
    let jailed_called = std::cell::Cell::new(false);
    let jailed_reap_called = std::cell::Cell::new(false);
    let recovered = runtime
        .recover_single_box_with_cgroup_hooks(
            jailed_cfg.clone(),
            jailed_state,
            |_| {
                jailed_called.set(true);
                Ok(())
            },
            |_| {
                jailed_reap_called.set(true);
                Err(BoxliteError::InvalidState("must not run".into()))
            },
        )
        .expect("jailed recovery with empty cgroup should proceed");
    assert!(recovered.is_none());
    assert!(jailed_called.get());
    assert!(!jailed_reap_called.get());
    let jailed_loaded = runtime.box_manager.update_box(&jailed_cfg.id).unwrap();
    assert_eq!(jailed_loaded.status, BoxStatus::Stopped);
    assert!(!jailed_loaded.pending_memory_restore);
    assert!(!jailed_layout.checkpoint_dir().exists());
    assert!(!jailed_layout.pid_file_path().exists());
}

#[tokio::test]
async fn shutdown_cleans_up_db_only_paused_box_even_with_other_active_box() {
    let (runtime, _temp) = create_test_runtime();

    // Active non-detached handle held in memory.
    let active_cfg = test_box_config_in_layout(false, &runtime);
    let mut active_state = BoxState::new();
    let active_lock = runtime.lock_manager.allocate().unwrap();
    runtime
        .disk_lock_manager
        .allocate_and_retrieve(active_lock)
        .unwrap();
    active_state.set_lock_id(active_lock);
    runtime
        .box_manager
        .add_box(&active_cfg, &active_state)
        .unwrap();
    let active_id = active_cfg.id.clone();
    let (active_handle, _) = runtime.get_or_create_box_impl(active_cfg, active_state);

    // DB-only non-detached Paused box with a verified live shim and checkpoint/.
    let (paused_pid, paused_child) = spawn_dummy_process();
    let _paused_child = ChildGuard(paused_child);
    let (paused_cfg, mut paused_state, paused_layout) = staged_checkpoint(&runtime);
    paused_state.status = BoxStatus::Paused;
    paused_state.pending_memory_restore = false;
    paused_state.pid = Some(paused_pid);
    paused_state.started_at = Some(chrono::Utc::now());
    let paused_lock = runtime.lock_manager.allocate().unwrap();
    runtime
        .disk_lock_manager
        .allocate_and_retrieve(paused_lock)
        .unwrap();
    paused_state.set_lock_id(paused_lock);
    write_pid_file_with_fingerprint(&paused_layout.pid_file_path(), paused_pid);
    runtime
        .box_manager
        .add_box(&paused_cfg, &paused_state)
        .unwrap();
    assert!(runtime.cached_box_impl(&paused_cfg.id).is_none());

    runtime.shutdown(Some(5)).await.unwrap();
    drop(active_handle);

    assert_eq!(
        runtime.box_manager.update_box(&active_id).unwrap().status,
        BoxStatus::Configured,
        "shutdown must leave non-Paused Configured box untouched"
    );

    assert!(
        !crate::util::is_process_alive(paused_pid),
        "shutdown must stop DB-only Paused box shim even when another active box exists"
    );
    let loaded = runtime.box_manager.update_box(&paused_cfg.id).unwrap();
    assert_eq!(loaded.status, BoxStatus::Stopped);
    assert_eq!(loaded.pid, None);
    assert!(!loaded.pending_memory_restore);
    assert!(!paused_layout.checkpoint_dir().exists());
    assert!(!paused_layout.pid_file_path().exists());
}

#[test]
fn shutdown_sync_cleans_up_verified_live_paused_box() {
    let (runtime, _temp) = create_test_runtime();
    let (paused_pid, paused_child) = spawn_dummy_process();
    let _paused_child = ChildGuard(paused_child);

    let (paused_cfg, mut paused_state, paused_layout) = staged_checkpoint(&runtime);
    paused_state.status = BoxStatus::Paused;
    paused_state.pending_memory_restore = false;
    paused_state.pid = Some(paused_pid);
    paused_state.started_at = Some(chrono::Utc::now());
    let lock_id = runtime.lock_manager.allocate().unwrap();
    runtime
        .disk_lock_manager
        .allocate_and_retrieve(lock_id)
        .unwrap();
    paused_state.set_lock_id(lock_id);
    write_pid_file_with_fingerprint(&paused_layout.pid_file_path(), paused_pid);
    runtime
        .box_manager
        .add_box(&paused_cfg, &paused_state)
        .unwrap();

    runtime.shutdown_sync();

    assert!(
        !crate::util::is_process_alive(paused_pid),
        "shutdown_sync must stop verified live Paused box shim"
    );
    let loaded = runtime.box_manager.update_box(&paused_cfg.id).unwrap();
    assert_eq!(loaded.status, BoxStatus::Stopped);
    assert_eq!(loaded.pid, None);
    assert_eq!(loaded.started_at, None);
    assert!(!loaded.pending_memory_restore);
    assert!(!paused_layout.checkpoint_dir().exists());
    assert!(!paused_layout.pid_file_path().exists());
}

#[tokio::test]
async fn shutdown_timeout_keeps_box_and_runtime_locks_until_paused_stop_worker_finishes() {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};

    let (runtime, home) = create_test_runtime();

    let mut child = Command::new("/bin/sh")
        .args(["-c", "trap '' TERM; echo ready; exec sleep 30"])
        .stdout(Stdio::piped())
        .spawn()
        .expect("Failed to spawn SIGTERM-ignoring process");
    let mut ready_line = String::new();
    BufReader::new(child.stdout.take().expect("stdout pipe"))
        .read_line(&mut ready_line)
        .expect("read ready signal");
    assert_eq!(ready_line.trim(), "ready");
    let paused_pid = child.id();
    let _paused_child = ChildGuard(child);

    let (paused_cfg, mut paused_state, paused_layout) = staged_checkpoint(&runtime);
    paused_state.status = BoxStatus::Paused;
    paused_state.pending_memory_restore = false;
    paused_state.pid = Some(paused_pid);
    paused_state.started_at = Some(chrono::Utc::now());
    let lock_id = runtime.lock_manager.allocate().unwrap();
    runtime
        .disk_lock_manager
        .allocate_and_retrieve(lock_id)
        .unwrap();
    paused_state.set_lock_id(lock_id);
    write_pid_file_with_fingerprint(&paused_layout.pid_file_path(), paused_pid);
    runtime
        .box_manager
        .add_box(&paused_cfg, &paused_state)
        .unwrap();
    assert!(runtime.cached_box_impl(&paused_cfg.id).is_none());

    let locker = runtime.lock_manager.retrieve(lock_id).unwrap();

    // Cancel shutdown while stop_by_signal's blocking worker is waiting in the 2s SIGTERM grace.
    let timed_out = tokio::time::timeout(
        std::time::Duration::from_millis(200),
        runtime.shutdown(None),
    )
    .await;
    assert!(
        timed_out.is_err(),
        "shutdown should time out while SIGTERM-ignoring shim is in grace window"
    );

    assert!(
        crate::lock::LockGuard::try_new(locker.as_ref()).is_none(),
        "box lifecycle lock must remain held while detached stop worker is running"
    );

    drop(runtime);

    assert!(
        crate::runtime::lock::RuntimeLock::acquire(home.path()).is_err(),
        "runtime lock must remain held after dropping runtime until detached stop worker finishes"
    );

    crate::BoxliteRuntime::drain_pending_rollbacks(Some(5))
        .await
        .expect("detached stop worker should finish and release locks");

    assert!(
        crate::runtime::lock::RuntimeLock::acquire(home.path()).is_ok(),
        "runtime lock must be released after detached stop worker finishes"
    );
    assert!(
        crate::lock::LockGuard::try_new(locker.as_ref()).is_some(),
        "box lifecycle lock must be released after detached stop worker finishes"
    );
    assert!(
        !crate::util::is_process_alive(paused_pid),
        "paused shim process must be terminated and reaped once stop worker finishes"
    );
}

#[test]
fn legacy_pending_app_restore_json_field_is_ignored_and_stripped() {
    for legacy_flag in [false, true] {
        let mut json = serde_json::to_value(BoxState::new()).unwrap();
        assert!(json.get("pending_app_restore").is_none());
        json["pending_app_restore"] = serde_json::json!(legacy_flag);

        let decoded: BoxState = serde_json::from_value(json)
            .expect("legacy BoxState JSON with pending_app_restore must deserialize");
        let reencoded = serde_json::to_value(&decoded).unwrap();
        assert!(reencoded.get("pending_app_restore").is_none());
    }
}

#[test]
fn legacy_pending_app_restore_row_is_normalized_to_paused_before_recovery() {
    for with_live_shim in [true, false] {
        let (runtime, _temp) = create_test_runtime();
        let config = test_box_config_in_layout(false, &runtime);
        let layout = runtime
            .layout
            .box_layout(config.id.as_str(), false)
            .unwrap();
        let mut state = BoxState::new();
        state.status = BoxStatus::Configured;
        state.pid = None;
        state.rootfs_initialized = Some(true);
        let lock_id = runtime.lock_manager.allocate().unwrap();
        runtime
            .disk_lock_manager
            .allocate_and_retrieve(lock_id)
            .unwrap();
        state.set_lock_id(lock_id);
        runtime.box_manager.add_box(&config, &state).unwrap();

        // Inject legacy `"pending_app_restore": true` directly into SQLite JSON.
        runtime
            .box_manager
            .store()
            .db()
            .conn()
            .execute(
                "UPDATE box_state SET json = json_set(json, '$.pending_app_restore', json('true')) WHERE id = ?1",
                rusqlite::params![config.id.as_str()],
            )
            .unwrap();

        std::fs::create_dir_all(layout.disk_path().parent().unwrap()).unwrap();
        std::fs::write(layout.disk_path(), b"legacy-app-restore-cow").unwrap();
        let shim_guard = if with_live_shim {
            let (shim_pid, shim_child) = spawn_dummy_process();
            write_pid_file_with_fingerprint(&layout.pid_file_path(), shim_pid);
            Some((shim_pid, ChildGuard(shim_child)))
        } else {
            None
        };

        runtime
            .box_manager
            .normalize_legacy_pending_app_restore()
            .expect("normalize legacy rows");
        let normalized = runtime.box_manager.update_box(&config.id).unwrap();
        assert_eq!(normalized.status, BoxStatus::Paused);
        let raw_json: String = runtime
            .box_manager
            .store()
            .db()
            .conn()
            .query_row(
                "SELECT json FROM box_state WHERE id = ?1",
                rusqlite::params![config.id.as_str()],
                |row| row.get(0),
            )
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw_json).unwrap();
        assert!(parsed.get("pending_app_restore").is_none());

        let recovered = runtime
            .recover_single_box_with_cgroup_hooks(
                config.clone(),
                normalized,
                |_| Ok(()),
                |_| Ok(()),
            )
            .expect("recovery settles normalized paused box");
        assert!(
            recovered.is_none(),
            "legacy pending_app_restore shim must never be adopted as Running"
        );
        if let Some((shim_pid, _child)) = shim_guard {
            assert!(!crate::util::is_process_alive(shim_pid));
        }

        let loaded = runtime.box_manager.update_box(&config.id).unwrap();
        assert_eq!(loaded.status, BoxStatus::Stopped);
        assert_eq!(loaded.pid, None);
        assert!(layout.disk_path().exists());
        assert!(!layout.pid_file_path().exists());
    }
}

#[test]
fn legacy_pending_app_restore_without_disk_settles_failed_for_fresh_rebuild() {
    let (runtime, _temp) = create_test_runtime();
    let config = test_box_config_in_layout(false, &runtime);
    let mut state = BoxState::new();
    state.status = BoxStatus::Configured;
    state.pid = None;
    state.started_at = None;
    state.rootfs_initialized = Some(true);
    let lock_id = runtime.lock_manager.allocate().unwrap();
    runtime
        .disk_lock_manager
        .allocate_and_retrieve(lock_id)
        .unwrap();
    state.set_lock_id(lock_id);
    runtime.box_manager.add_box(&config, &state).unwrap();

    runtime
        .box_manager
        .store()
        .db()
        .conn()
        .execute(
            "UPDATE box_state SET json = json_set(json, '$.pending_app_restore', json('true')) WHERE id = ?1",
            rusqlite::params![config.id.as_str()],
        )
        .unwrap();
    assert!(!config.box_home.exists());

    // Run full recover_boxes() (including Phase 1 orphan pruning) to verify a
    // never-started durable legacy box without box_home is preserved and
    // settled as Failed with rootfs_initialized = Some(false).
    let recovered = runtime
        .recover_boxes()
        .expect("recover_boxes preserves and settles legacy missing-disk box");
    assert!(recovered.is_empty());

    let loaded = runtime.box_manager.update_box(&config.id).unwrap();
    assert_eq!(loaded.status, BoxStatus::Failed);
    assert_eq!(loaded.pid, None);
    assert_eq!(loaded.rootfs_initialized, Some(false));

    let (_status, next_ctx) =
        crate::litebox::init::BoxBuilder::new(Arc::clone(&runtime), config, loaded, None)
            .expect("builder")
            .prepare_context_for_test()
            .expect("prepare_context");
    assert!(!next_ctx.reuse_rootfs);
}

#[test]
fn recovery_preserves_started_at_for_exited_paused_box() {
    let (runtime, _temp) = create_test_runtime();
    let config = test_box_config_in_layout(false, &runtime);
    let layout = runtime
        .layout
        .box_layout(config.id.as_str(), false)
        .unwrap();
    let started_at = chrono::Utc::now();
    let mut state = BoxState::new();
    state.status = BoxStatus::Paused;
    state.pid = None;
    state.started_at = Some(started_at);
    state.rootfs_initialized = Some(true);
    let lock_id = runtime.lock_manager.allocate().unwrap();
    runtime
        .disk_lock_manager
        .allocate_and_retrieve(lock_id)
        .unwrap();
    state.set_lock_id(lock_id);
    runtime.box_manager.add_box(&config, &state).unwrap();
    std::fs::create_dir_all(layout.disk_path().parent().unwrap()).unwrap();
    std::fs::write(layout.disk_path(), b"committed-disk").unwrap();

    let recovered = runtime
        .recover_single_box_with_cgroup_hooks(config.clone(), state, |_| Ok(()), |_| Ok(()))
        .expect("recovery succeeds");
    assert!(recovered.is_none());

    let loaded = runtime.box_manager.update_box(&config.id).unwrap();
    assert_eq!(loaded.status, BoxStatus::Stopped);
    assert_eq!(loaded.pid, None);
    assert_eq!(loaded.started_at, Some(started_at));
}

#[test]
fn shutdown_sync_settles_paused_box_without_disk_as_failed() {
    let (runtime, _temp) = create_test_runtime();
    let config = test_box_config_in_layout(false, &runtime);
    let mut state = BoxState::new();
    state.status = BoxStatus::Paused;
    state.pid = None;
    state.started_at = None;
    state.rootfs_initialized = Some(true);
    let lock_id = runtime.lock_manager.allocate().unwrap();
    runtime
        .disk_lock_manager
        .allocate_and_retrieve(lock_id)
        .unwrap();
    state.set_lock_id(lock_id);
    runtime.box_manager.add_box(&config, &state).unwrap();

    runtime.shutdown_sync_inner(false);

    let loaded = runtime.box_manager.update_box(&config.id).unwrap();
    assert_eq!(loaded.status, BoxStatus::Failed);
    assert_eq!(loaded.pid, None);
    assert_eq!(loaded.rootfs_initialized, Some(false));
}

#[test]
fn recovery_stops_fenced_app_restore_shim_and_preserves_disk() {
    let (runtime, _temp) = create_test_runtime();
    let (shim_pid, shim_child) = spawn_dummy_process();
    let _shim_child = ChildGuard(shim_child);

    let config = test_box_config_in_layout(false, &runtime);
    let layout = runtime
        .layout
        .box_layout(config.id.as_str(), false)
        .unwrap();
    let mut state = BoxState::new();
    state.status = BoxStatus::Configured;
    let lock_id = runtime.lock_manager.allocate().unwrap();
    runtime
        .disk_lock_manager
        .allocate_and_retrieve(lock_id)
        .unwrap();
    state.set_lock_id(lock_id);
    runtime.box_manager.add_box(&config, &state).unwrap();

    let restored_cid = crate::ContainerID::new();
    let resolved_image = crate::images::ResolvedImage {
        manifest_digest: "sha256:1111111111111111111111111111111111111111111111111111111111111111"
            .to_string(),
        total_layer_size: 2048,
    };
    runtime
        .box_manager
        .record_app_restore_launch(&config.id, shim_pid, &restored_cid, Some(&resolved_image))
        .unwrap();
    let launched = runtime.box_manager.update_box(&config.id).unwrap();
    assert_eq!(launched.status, BoxStatus::Paused);
    assert_eq!(launched.pid, Some(shim_pid));
    assert_eq!(launched.started_at, None);
    std::fs::create_dir_all(layout.disk_path().parent().unwrap()).unwrap();
    std::fs::write(layout.disk_path(), b"app-restore-template-cow").unwrap();
    write_pid_file_with_fingerprint(&layout.pid_file_path(), shim_pid);

    let recovered = runtime
        .recover_single_box_with_cgroup_hooks(config.clone(), launched, |_| Ok(()), |_| Ok(()))
        .expect("recovery should stop fenced app restore shim");
    assert!(
        recovered.is_none(),
        "fenced app restore shim must not be adopted as Running"
    );
    assert!(!crate::util::is_process_alive(shim_pid));

    let loaded = runtime.box_manager.update_box(&config.id).unwrap();
    assert_eq!(loaded.status, BoxStatus::Stopped);
    assert_eq!(loaded.pid, None);
    assert_eq!(loaded.started_at, None);
    assert_eq!(loaded.rootfs_initialized, Some(true));
    assert_eq!(loaded.resolved_image.as_ref(), Some(&resolved_image));
    assert!(!layout.pid_file_path().exists());
    assert!(layout.disk_path().exists());

    let (_status, next_ctx) =
        crate::litebox::init::BoxBuilder::new(Arc::clone(&runtime), config, loaded, None)
            .expect("builder")
            .prepare_context_for_test()
            .expect("prepare_context");
    assert!(next_ctx.reuse_rootfs);
    assert_eq!(next_ctx.built_from.as_ref(), Some(&resolved_image));
}

#[test]
fn recovery_refuses_unverified_fenced_app_restore_pid_without_mutating_state() {
    let (runtime, _temp) = create_test_runtime();
    let (shim_pid, shim_child) = spawn_dummy_process();
    let _shim_child = ChildGuard(shim_child);

    let config = test_box_config_in_layout(false, &runtime);
    let layout = runtime
        .layout
        .box_layout(config.id.as_str(), false)
        .unwrap();
    let mut state = BoxState::new();
    state.status = BoxStatus::Configured;
    let lock_id = runtime.lock_manager.allocate().unwrap();
    runtime
        .disk_lock_manager
        .allocate_and_retrieve(lock_id)
        .unwrap();
    state.set_lock_id(lock_id);
    runtime.box_manager.add_box(&config, &state).unwrap();

    let restored_cid = crate::ContainerID::new();
    let resolved_image = crate::images::ResolvedImage {
        manifest_digest: "sha256:5555555555555555555555555555555555555555555555555555555555555555"
            .to_string(),
        total_layer_size: 4096,
    };
    runtime
        .box_manager
        .record_app_restore_launch(&config.id, shim_pid, &restored_cid, Some(&resolved_image))
        .unwrap();
    let launched = runtime.box_manager.update_box(&config.id).unwrap();
    std::fs::create_dir_all(layout.disk_path().parent().unwrap()).unwrap();
    std::fs::write(layout.disk_path(), b"app-restore-template-cow").unwrap();
    // Corrupt shim.pid while recorded DB pid is still alive -> UnverifiedLive.
    std::fs::write(layout.pid_file_path(), b"corrupt-pid").unwrap();

    let recovered = runtime
        .recover_single_box_with_cgroup_hooks(config.clone(), launched, |_| Ok(()), |_| Ok(()))
        .expect("recovery skips unverified box without error");
    assert!(recovered.is_none());

    let loaded = runtime.box_manager.update_box(&config.id).unwrap();
    assert_eq!(loaded.status, BoxStatus::Paused);
    assert_eq!(loaded.pid, Some(shim_pid));
    assert_eq!(loaded.container_id.as_ref(), Some(&restored_cid));
    assert_eq!(loaded.rootfs_initialized, Some(true));
    assert_eq!(loaded.resolved_image.as_ref(), Some(&resolved_image));
    assert!(layout.disk_path().exists());
    assert!(layout.pid_file_path().exists());
}

#[test]
fn recovery_settles_exited_fenced_app_restore_to_stopped_and_reuses_disk() {
    let (runtime, _temp) = create_test_runtime();
    let (dead_pid, mut child) = spawn_dummy_process();
    let config = test_box_config_in_layout(false, &runtime);
    let layout = runtime
        .layout
        .box_layout(config.id.as_str(), false)
        .unwrap();
    let mut state = BoxState::new();
    state.status = BoxStatus::Configured;
    let lock_id = runtime.lock_manager.allocate().unwrap();
    runtime
        .disk_lock_manager
        .allocate_and_retrieve(lock_id)
        .unwrap();
    state.set_lock_id(lock_id);
    runtime.box_manager.add_box(&config, &state).unwrap();

    let restored_cid = crate::ContainerID::new();
    let resolved_image = crate::images::ResolvedImage {
        manifest_digest: "sha256:3333333333333333333333333333333333333333333333333333333333333333"
            .to_string(),
        total_layer_size: 4096,
    };
    runtime
        .box_manager
        .record_app_restore_launch(&config.id, dead_pid, &restored_cid, Some(&resolved_image))
        .unwrap();
    let launched = runtime.box_manager.update_box(&config.id).unwrap();
    std::fs::create_dir_all(layout.disk_path().parent().unwrap()).unwrap();
    std::fs::write(layout.disk_path(), b"app-restore-template-cow").unwrap();
    write_pid_file_with_fingerprint(&layout.pid_file_path(), dead_pid);
    let _ = child.kill();
    let _ = child.wait();

    let recovered = runtime
        .recover_single_box_with_cgroup_hooks(config.clone(), launched, |_| Ok(()), |_| Ok(()))
        .expect("recovery succeeds");
    assert!(recovered.is_none());

    let loaded = runtime.box_manager.update_box(&config.id).unwrap();
    assert_eq!(loaded.status, BoxStatus::Stopped);
    assert_eq!(loaded.pid, None);
    assert_eq!(loaded.rootfs_initialized, Some(true));
    assert_eq!(loaded.resolved_image.as_ref(), Some(&resolved_image));
    assert!(layout.disk_path().exists());
    assert!(!layout.pid_file_path().exists());

    let (_status, next_ctx) =
        crate::litebox::init::BoxBuilder::new(Arc::clone(&runtime), config, loaded, None)
            .expect("builder")
            .prepare_context_for_test()
            .expect("prepare_context");
    assert!(next_ctx.reuse_rootfs);
    assert_eq!(next_ctx.built_from.as_ref(), Some(&resolved_image));
}

#[test]
fn recovery_reaps_nonempty_jailed_cgroup_for_exited_fenced_app_restore() {
    let (runtime, _temp) = create_test_runtime();
    let (dead_pid, mut child) = spawn_dummy_process();
    let mut config = test_box_config_in_layout(false, &runtime);
    config.options.advanced.security.jailer_enabled = true;
    let layout = runtime
        .layout
        .box_layout(config.id.as_str(), false)
        .unwrap();
    let mut state = BoxState::new();
    state.status = BoxStatus::Configured;
    let lock_id = runtime.lock_manager.allocate().unwrap();
    runtime
        .disk_lock_manager
        .allocate_and_retrieve(lock_id)
        .unwrap();
    state.set_lock_id(lock_id);
    runtime.box_manager.add_box(&config, &state).unwrap();

    let restored_cid = crate::ContainerID::new();
    let resolved_image = crate::images::ResolvedImage {
        manifest_digest: "sha256:4444444444444444444444444444444444444444444444444444444444444444"
            .to_string(),
        total_layer_size: 4096,
    };
    runtime
        .box_manager
        .record_app_restore_launch(&config.id, dead_pid, &restored_cid, Some(&resolved_image))
        .unwrap();
    let launched = runtime.box_manager.update_box(&config.id).unwrap();
    std::fs::create_dir_all(layout.disk_path().parent().unwrap()).unwrap();
    std::fs::write(layout.disk_path(), b"app-restore-template-cow").unwrap();
    write_pid_file_with_fingerprint(&layout.pid_file_path(), dead_pid);
    let _ = child.kill();
    let _ = child.wait();

    let reap_called = std::cell::Cell::new(false);
    let recovered = runtime
        .recover_single_box_with_cgroup_hooks(
            config.clone(),
            launched,
            |_| Err(BoxliteError::InvalidState("cgroup non-empty".into())),
            |_| {
                reap_called.set(true);
                Ok(())
            },
        )
        .expect("recovery reaps non-empty cgroup");
    assert!(recovered.is_none());
    assert!(reap_called.get());

    let loaded = runtime.box_manager.update_box(&config.id).unwrap();
    assert_eq!(loaded.status, BoxStatus::Stopped);
    assert_eq!(loaded.pid, None);
    assert_eq!(loaded.rootfs_initialized, Some(true));
    assert_eq!(loaded.resolved_image.as_ref(), Some(&resolved_image));
    assert!(layout.disk_path().exists());
    assert!(!layout.pid_file_path().exists());
}

#[test]
fn recovery_fences_unstopped_app_restore_shim_as_paused() {
    let (runtime, _temp) = create_test_runtime();
    let (shim_pid, shim_child) = spawn_dummy_process();
    let _shim_child = ChildGuard(shim_child);

    let mut config = test_box_config_in_layout(false, &runtime);
    config.options.advanced.security.jailer_enabled = true;
    let layout = runtime
        .layout
        .box_layout(config.id.as_str(), false)
        .unwrap();
    let mut state = BoxState::new();
    state.status = BoxStatus::Configured;
    let lock_id = runtime.lock_manager.allocate().unwrap();
    runtime
        .disk_lock_manager
        .allocate_and_retrieve(lock_id)
        .unwrap();
    state.set_lock_id(lock_id);
    runtime.box_manager.add_box(&config, &state).unwrap();

    let restored_cid = crate::ContainerID::new();
    let resolved_image = crate::images::ResolvedImage {
        manifest_digest: "sha256:2222222222222222222222222222222222222222222222222222222222222222"
            .to_string(),
        total_layer_size: 4096,
    };
    runtime
        .box_manager
        .record_app_restore_launch(&config.id, shim_pid, &restored_cid, Some(&resolved_image))
        .unwrap();
    let launched = runtime.box_manager.update_box(&config.id).unwrap();
    write_pid_file_with_fingerprint(&layout.pid_file_path(), shim_pid);

    let recovered = runtime
        .recover_single_box_with_cgroup_hooks(
            config.clone(),
            launched,
            |_| Ok(()),
            |_| Err(BoxliteError::InvalidState("cgroup reap failed".into())),
        )
        .expect("failed cleanup should fence as Paused instead of aborting recovery");
    assert!(recovered.is_none());

    let loaded = runtime.box_manager.update_box(&config.id).unwrap();
    assert_eq!(loaded.status, BoxStatus::Paused);
    assert_eq!(loaded.pid, Some(shim_pid));
    assert_eq!(loaded.started_at, None);
    assert_eq!(loaded.container_id.as_ref(), Some(&restored_cid));
    assert_eq!(loaded.rootfs_initialized, Some(true));
    assert_eq!(loaded.resolved_image.as_ref(), Some(&resolved_image));
}
