use super::tests::{
    ChildGuard, create_test_runtime, running_state, spawn_dummy_process, test_box_config_in_layout,
    write_pid_file_with_fingerprint,
};
use super::*;

#[test]
fn adopt_recovered_shim_clears_pending_memory_restore() {
    let mut state = BoxState::new();
    state.pending_memory_restore = true;
    state.adopt_recovered_shim(5150);

    assert_eq!(state.status, BoxStatus::Running);
    assert_eq!(state.pid, Some(5150));
    assert!(!state.pending_memory_restore);
}

#[test]
fn pending_memory_restore_omitted_when_false_and_roundtrips_when_true() {
    let state = BoxState::new();
    let json = serde_json::to_string(&state).unwrap();
    assert!(!json.contains("pending_memory_restore"));

    let mut restored = BoxState::new();
    restored.pending_memory_restore = true;
    let json = serde_json::to_string(&restored).unwrap();
    assert!(json.contains("\"pending_memory_restore\":true"));
    let decoded: BoxState = serde_json::from_str(&json).unwrap();
    assert!(decoded.pending_memory_restore);
}

#[test]
fn test_recovery_adopts_live_checkpoint_box_without_removing_vmstate() {
    use crate::litebox::archive::{GUEST_ROOTFS_FILENAME, VMSTATE_FILENAME};

    let (runtime, _dir) = create_test_runtime();
    let (pid, child) = spawn_dummy_process();
    let _child = ChildGuard(child);
    let config = test_box_config_in_layout(false, &runtime);
    let mut state = running_state(pid);
    state.pending_memory_restore = true;
    state.set_lock_id(runtime.lock_manager.allocate().unwrap());

    let layout = runtime
        .layout
        .box_layout(config.id.as_str(), false)
        .expect("box_layout is infallible");
    write_pid_file_with_fingerprint(&layout.pid_file_path(), pid);

    let checkpoint_dir = layout.checkpoint_dir();
    std::fs::create_dir_all(&checkpoint_dir).unwrap();
    let vmstate_path = checkpoint_dir.join(VMSTATE_FILENAME);
    let guest_rootfs_path = checkpoint_dir.join(GUEST_ROOTFS_FILENAME);
    std::fs::write(&vmstate_path, b"vmstate").unwrap();
    std::fs::write(&guest_rootfs_path, b"guest-rootfs").unwrap();

    runtime.box_manager.add_box(&config, &state).unwrap();

    runtime.recover_boxes().expect("recover_boxes");

    let (_, recovered) = runtime.box_manager.box_by_id(&config.id).unwrap().unwrap();
    assert_eq!(recovered.status, BoxStatus::Running);
    assert_eq!(recovered.pid, Some(pid));
    assert!(
        !recovered.pending_memory_restore,
        "recover_boxes must persist pending_memory_restore=false even when status/pid stay unchanged"
    );
    assert!(
        vmstate_path.is_file(),
        "the live shim may not have opened vmstate yet"
    );
    assert!(
        guest_rootfs_path.is_file(),
        "guest-rootfs.ext4 must remain available for chained export while Running"
    );
}

// A launch can leave the durable claim and PID file ahead of the DB row.
fn staged_checkpoint(runtime: &RuntimeImpl) -> (BoxConfig, BoxState, BoxFilesystemLayout) {
    use crate::litebox::archive::{GUEST_ROOTFS_FILENAME, VMSTATE_FILENAME};
    let config = test_box_config_in_layout(true, runtime);
    let layout = runtime
        .layout
        .box_layout(config.id.as_str(), false)
        .unwrap();
    let mut state = BoxState::new();
    state.pending_memory_restore = true;
    state.rootfs_initialized = Some(true);
    let lock = runtime.lock_manager.allocate().unwrap();
    runtime
        .disk_lock_manager
        .allocate_and_retrieve(lock)
        .unwrap();
    state.set_lock_id(lock);
    let dir = layout.checkpoint_dir();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(GUEST_ROOTFS_FILENAME), b"guest").unwrap();
    std::fs::write(dir.join(VMSTATE_FILENAME), b"state").unwrap();
    std::fs::write(dir.join(crate::litebox::checkpoint::READY), b"receipt").unwrap();
    (config, state, layout)
}

#[test]
fn checkpoint_live_claim_blocks_remove_despite_configured_row() {
    assert_live_claim_blocks_remove(false);
}

#[test]
fn checkpoint_live_claim_blocks_force_remove_despite_configured_row() {
    assert_live_claim_blocks_remove(true);
}

fn assert_live_claim_blocks_remove(force: bool) {
    let (runtime, _home) = create_test_runtime();
    let (config, state, layout) = staged_checkpoint(&runtime);
    runtime.box_manager.add_box(&config, &state).unwrap();
    crate::litebox::checkpoint::claim_restore(&layout).unwrap();
    let (pid, child) = spawn_dummy_process();
    let _child = ChildGuard(child);
    write_pid_file_with_fingerprint(&layout.pid_file_path(), pid);
    let result = runtime.remove_box(&config.id, force);
    assert!(layout.checkpoint_dir().is_dir(), "removed live claim");
    assert!(result.is_err());
}

#[test]
fn checkpoint_recovery_keeps_unclaimed_restore_after_pre_exec_exit() {
    let (runtime, _home) = create_test_runtime();
    let (config, state, layout) = staged_checkpoint(&runtime);
    runtime.box_manager.add_box(&config, &state).unwrap();
    let (pid, child) = spawn_dummy_process();
    let launcher = ChildGuard(child);
    write_pid_file_with_fingerprint(&layout.pid_file_path(), pid);
    drop(launcher);
    runtime.recover_boxes().unwrap();
    let recovered = runtime.box_manager.update_box(&config.id).unwrap();
    assert!(recovered.pending_memory_restore);
    let dir = layout.checkpoint_dir();
    assert!(dir.join(crate::litebox::checkpoint::READY).is_file());
}

#[test]
fn checkpoint_recovery_does_not_infer_guest_exit_from_launcher_exit() {
    use crate::litebox::archive::GUEST_ROOTFS_FILENAME;
    let mut lost = Vec::new();
    for (orphan, ephemeral) in [(false, false), (false, true), (true, false)] {
        let (runtime, _home) = create_test_runtime();
        let (mut config, state, layout) = staged_checkpoint(&runtime);
        config.options.auto_delete = Some(u32::from(ephemeral));
        if !orphan {
            runtime.box_manager.add_box(&config, &state).unwrap();
        }
        crate::litebox::checkpoint::claim_restore(&layout).unwrap();
        let disk = layout.checkpoint_dir().join(GUEST_ROOTFS_FILENAME);
        // The stand-in guest still has the root disk open after its launcher exits.
        let _guest = ChildGuard(
            std::process::Command::new("sleep")
                .arg("30")
                .stdin(std::fs::File::open(&disk).unwrap())
                .spawn()
                .unwrap(),
        );
        let (pid, child) = spawn_dummy_process();
        let launcher = ChildGuard(child);
        write_pid_file_with_fingerprint(&layout.pid_file_path(), pid);
        drop(launcher);
        let _ = runtime.recover_boxes();
        if !disk.is_file() {
            lost.push((orphan, ephemeral));
        }
    }
    assert!(
        lost.is_empty(),
        "lost live disk (orphan, ephemeral): {lost:?}"
    );
}

#[test]
fn checkpoint_force_remove_requires_confirmed_stop() {
    let (runtime, _home) = create_test_runtime();
    let config = test_box_config_in_layout(true, &runtime);
    let mut state = running_state(u32::MAX);
    let lock = runtime.lock_manager.allocate().unwrap();
    runtime
        .disk_lock_manager
        .allocate_and_retrieve(lock)
        .unwrap();
    state.set_lock_id(lock);
    let dir = BoxFilesystemLayout::checkpoint_dir_for(&config.box_home);
    std::fs::create_dir_all(&dir).unwrap();
    runtime.box_manager.add_box(&config, &state).unwrap();
    let result = runtime.remove_box(&config.id, true);
    assert!(dir.is_dir(), "stop failed but force removed the checkpoint");
    assert!(result.is_err());
    assert_eq!(
        runtime.box_manager.update_box(&config.id).unwrap().pid,
        state.pid
    );
}

#[test]
fn checkpoint_recovery_never_deletes_an_unverified_live_disk() {
    let (runtime, _home) = create_test_runtime();
    let (pid, child) = spawn_dummy_process();
    let _child = ChildGuard(child);
    let config = test_box_config_in_layout(true, &runtime);
    let state = running_state(pid);
    let dir = BoxFilesystemLayout::checkpoint_dir_for(&config.box_home);
    std::fs::create_dir_all(&dir).unwrap();
    let disk = dir.join(crate::litebox::archive::GUEST_ROOTFS_FILENAME);
    std::fs::write(&disk, b"still mounted").unwrap();
    runtime.box_manager.add_box(&config, &state).unwrap();
    let result = runtime.recover_boxes();
    assert!(
        disk.is_file(),
        "a missing pid file does not prove this run exited"
    );
    assert!(result.is_err());
}

#[test]
fn test_recovery_preserves_unstarted_checkpoints_and_cleans_aborted_ones() {
    use crate::litebox::archive::{GUEST_ROOTFS_FILENAME, VMSTATE_FILENAME};

    let (runtime, _dir) = create_test_runtime();

    // 1. Configured and Failed boxes that never spawned a VM.
    let untouched = [BoxStatus::Configured, BoxStatus::Failed].map(|status| {
        let config = test_box_config_in_layout(false, &runtime);
        let mut state = BoxState::new();
        state.set_status(status);
        state.pending_memory_restore = true;
        let checkpoint = BoxFilesystemLayout::checkpoint_dir_for(&config.box_home);
        std::fs::create_dir_all(&checkpoint).unwrap();
        std::fs::write(checkpoint.join(VMSTATE_FILENAME), b"vmstate").unwrap();
        std::fs::write(checkpoint.join(GUEST_ROOTFS_FILENAME), b"rootfs").unwrap();
        runtime.box_manager.add_box(&config, &state).unwrap();
        (config.id, status, checkpoint)
    });

    // 2. Configured checkpoint box whose spawn crashed (dead PID file present).
    let spawned_cfg = test_box_config_in_layout(false, &runtime);
    let mut spawned_state = BoxState::new();
    let stale_pid = 999999;
    spawned_state.set_pid(Some(stale_pid));
    spawned_state.pending_memory_restore = true;
    let spawned_layout = runtime
        .layout
        .box_layout(spawned_cfg.id.as_str(), false)
        .unwrap();
    let spawned_pid_file = spawned_layout.pid_file_path();
    std::fs::create_dir_all(spawned_pid_file.parent().unwrap()).unwrap();
    std::fs::write(&spawned_pid_file, format!("{stale_pid}\n1\n")).unwrap();
    let spawned_ckpt = spawned_layout.checkpoint_dir();
    std::fs::create_dir_all(&spawned_ckpt).unwrap();
    std::fs::write(spawned_ckpt.join(VMSTATE_FILENAME), b"vmstate").unwrap();
    std::fs::write(spawned_ckpt.join(GUEST_ROOTFS_FILENAME), b"rootfs").unwrap();
    runtime
        .box_manager
        .add_box(&spawned_cfg, &spawned_state)
        .unwrap();

    // 3. Running checkpoint box whose shim exited/crashed while runtime was down.
    let exited_cfg = test_box_config_in_layout(false, &runtime);
    let mut exited_state = running_state(999998);
    exited_state.pending_memory_restore = true;
    let exited_layout = runtime
        .layout
        .box_layout(exited_cfg.id.as_str(), false)
        .unwrap();
    let exited_ckpt = exited_layout.checkpoint_dir();
    std::fs::create_dir_all(&exited_ckpt).unwrap();
    std::fs::write(exited_ckpt.join(VMSTATE_FILENAME), b"vmstate").unwrap();
    std::fs::write(exited_ckpt.join(GUEST_ROOTFS_FILENAME), b"rootfs").unwrap();
    runtime
        .box_manager
        .add_box(&exited_cfg, &exited_state)
        .unwrap();

    runtime.recover_boxes().expect("recover_boxes");

    for (id, status, checkpoint) in untouched {
        let (_, after) = runtime.box_manager.box_by_id(&id).unwrap().unwrap();
        assert_eq!(after.status, status);
        assert!(after.pending_memory_restore, "{status} never spawned");
        assert!(checkpoint.join(VMSTATE_FILENAME).is_file());
        assert!(checkpoint.join(GUEST_ROOTFS_FILENAME).is_file());
    }

    let (_, spawned_after) = runtime
        .box_manager
        .box_by_id(&spawned_cfg.id)
        .unwrap()
        .unwrap();
    assert_eq!(spawned_after.status, BoxStatus::Stopped);
    assert_eq!(spawned_after.pid, None);
    assert!(!spawned_pid_file.exists());
    assert!(!spawned_after.pending_memory_restore);
    assert!(!spawned_ckpt.exists());

    let (_, exited_after) = runtime
        .box_manager
        .box_by_id(&exited_cfg.id)
        .unwrap()
        .unwrap();
    assert_eq!(exited_after.status, BoxStatus::Stopped);
    assert!(!exited_after.pending_memory_restore);
    assert!(!exited_ckpt.exists());
}

#[test]
fn checkpoint_recovery_quarantines_corrupt_claimed_orphan_and_recovers_healthy_box() {
    let (runtime, _dir) = create_test_runtime();

    // Box A: orphaned directory with corrupt checkpoint/restore.claimed
    let orphan_dir = runtime.layout.boxes_dir().join("corrupt-orphan-box");
    let orphan_ckpt = BoxFilesystemLayout::checkpoint_dir_for(&orphan_dir);
    std::fs::create_dir_all(&orphan_ckpt).unwrap();
    let orphan_claimed = orphan_ckpt.join(crate::litebox::checkpoint::CLAIMED);
    std::fs::write(&orphan_claimed, b"corrupt-legacy-claimed").unwrap();

    // Box B: healthy running box
    let (pid, child) = spawn_dummy_process();
    let _child = ChildGuard(child);
    let healthy_cfg = test_box_config_in_layout(false, &runtime);
    let mut healthy_state = running_state(pid);
    healthy_state.set_lock_id(runtime.lock_manager.allocate().unwrap());
    let healthy_layout = runtime
        .layout
        .box_layout(healthy_cfg.id.as_str(), false)
        .unwrap();
    write_pid_file_with_fingerprint(&healthy_layout.pid_file_path(), pid);
    runtime
        .box_manager
        .add_box(&healthy_cfg, &healthy_state)
        .unwrap();

    let watchers = runtime
        .recover_boxes()
        .expect("recover_boxes must succeed despite corrupt orphan claimed file");
    assert_eq!(watchers.len(), 1);
    assert_eq!(watchers[0].0.id(), &healthy_cfg.id);

    let (_, recovered_b) = runtime
        .box_manager
        .box_by_id(&healthy_cfg.id)
        .unwrap()
        .unwrap();
    assert_eq!(recovered_b.status, BoxStatus::Running);
    assert_eq!(recovered_b.pid, Some(pid));

    // Orphan directory and corrupt claimed file must be preserved on disk.
    assert!(orphan_dir.is_dir());
    assert!(orphan_claimed.is_file());
    assert!(RestoreOwner::require_inactive(&orphan_dir).is_err());
}

#[test]
fn checkpoint_recovery_quarantines_corrupt_claimed_persisted_box_and_preserves_state() {
    let (runtime, _dir) = create_test_runtime();

    // Box A: persisted box with corrupt checkpoint/restore.claimed
    let corrupt_cfg = test_box_config_in_layout(false, &runtime);
    let mut corrupt_state = running_state(999_997);
    let lock_a = runtime.lock_manager.allocate().unwrap();
    runtime
        .disk_lock_manager
        .allocate_and_retrieve(lock_a)
        .unwrap();
    corrupt_state.set_lock_id(lock_a);
    let corrupt_ckpt = BoxFilesystemLayout::checkpoint_dir_for(&corrupt_cfg.box_home);
    std::fs::create_dir_all(&corrupt_ckpt).unwrap();
    let corrupt_claimed = corrupt_ckpt.join(crate::litebox::checkpoint::CLAIMED);
    std::fs::write(&corrupt_claimed, b"{not-valid-json").unwrap();
    runtime
        .box_manager
        .add_box(&corrupt_cfg, &corrupt_state)
        .unwrap();

    // Box B: healthy running box
    let (pid, child) = spawn_dummy_process();
    let _child = ChildGuard(child);
    let healthy_cfg = test_box_config_in_layout(false, &runtime);
    let mut healthy_state = running_state(pid);
    let lock_b = runtime.lock_manager.allocate().unwrap();
    runtime
        .disk_lock_manager
        .allocate_and_retrieve(lock_b)
        .unwrap();
    healthy_state.set_lock_id(lock_b);
    let healthy_layout = runtime
        .layout
        .box_layout(healthy_cfg.id.as_str(), false)
        .unwrap();
    write_pid_file_with_fingerprint(&healthy_layout.pid_file_path(), pid);
    runtime
        .box_manager
        .add_box(&healthy_cfg, &healthy_state)
        .unwrap();

    let watchers = runtime
        .recover_boxes()
        .expect("recover_boxes must succeed despite corrupt persisted claimed file");
    assert_eq!(watchers.len(), 1);
    assert_eq!(watchers[0].0.id(), &healthy_cfg.id);

    let (_, recovered_b) = runtime
        .box_manager
        .box_by_id(&healthy_cfg.id)
        .unwrap()
        .unwrap();
    assert_eq!(recovered_b.status, BoxStatus::Running);
    assert_eq!(recovered_b.pid, Some(pid));

    // Corrupt box DB state must not be advanced, and disk artifacts must remain.
    let (_, recovered_a) = runtime
        .box_manager
        .box_by_id(&corrupt_cfg.id)
        .unwrap()
        .unwrap();
    assert_eq!(recovered_a.status, BoxStatus::Running);
    assert_eq!(recovered_a.pid, Some(999_997));
    assert!(corrupt_cfg.box_home.is_dir());
    assert!(corrupt_claimed.is_file());

    // Operations against the corrupt box must still fail closed.
    assert!(matches!(
        RestoreOwner::require_inactive(&corrupt_cfg.box_home),
        Err(BoxliteError::InvalidState(_))
    ));
    assert!(matches!(
        runtime.remove_box(&corrupt_cfg.id, true),
        Err(BoxliteError::InvalidState(_))
    ));
    assert!(corrupt_claimed.is_file());
}

#[tokio::test]
async fn checkpoint_recovery_excludes_quarantined_box_from_reboot_reset_and_rejects_get() {
    let temp_dir = tempfile::TempDir::new_in("/tmp").expect("create temp dir");
    let options = BoxliteOptions {
        home_dir: temp_dir.path().to_path_buf(),
        image_registries: vec![],
        ..Default::default()
    };

    let (corrupt_cfg, corrupt_claimed, healthy_cfg) = {
        let runtime = RuntimeImpl::new_for_test(options.clone()).expect("create initial runtime");

        // Box A: Running box with corrupt checkpoint/restore.claimed and recorded PID.
        let corrupt_cfg = test_box_config_in_layout(true, &runtime);
        let mut corrupt_state = running_state(999_997);
        let lock_a = runtime.lock_manager.allocate().unwrap();
        runtime
            .disk_lock_manager
            .allocate_and_retrieve(lock_a)
            .unwrap();
        corrupt_state.set_lock_id(lock_a);
        let corrupt_ckpt = BoxFilesystemLayout::checkpoint_dir_for(&corrupt_cfg.box_home);
        std::fs::create_dir_all(&corrupt_ckpt).unwrap();
        let corrupt_claimed = corrupt_ckpt.join(crate::litebox::checkpoint::CLAIMED);
        std::fs::write(&corrupt_claimed, b"{not-valid-json").unwrap();
        runtime
            .box_manager
            .add_box(&corrupt_cfg, &corrupt_state)
            .unwrap();

        // Box B: Healthy Running box that should be reset to Stopped on reboot.
        let healthy_cfg = test_box_config_in_layout(true, &runtime);
        let mut healthy_state = running_state(999_996);
        let lock_b = runtime.lock_manager.allocate().unwrap();
        runtime
            .disk_lock_manager
            .allocate_and_retrieve(lock_b)
            .unwrap();
        healthy_state.set_lock_id(lock_b);
        runtime
            .box_manager
            .add_box(&healthy_cfg, &healthy_state)
            .unwrap();

        // Pre-seed an old boot_id so reopening the runtime triggers reboot detection.
        runtime
            .box_manager
            .db()
            .conn()
            .execute(
                "INSERT OR REPLACE INTO alive (id, boot_id, started_at) VALUES (1, 'old-boot-id', 0)",
                [],
            )
            .unwrap();

        (corrupt_cfg, corrupt_claimed, healthy_cfg)
    };

    // Reopen runtime: reboot detection runs before recovery phases.
    let runtime =
        RuntimeImpl::new_for_test(options).expect("runtime startup must succeed after reboot");

    // Box A must remain Running with its original PID and disk artifacts intact.
    let (_, after_a) = runtime
        .box_manager
        .box_by_id(&corrupt_cfg.id)
        .unwrap()
        .unwrap();
    assert_eq!(after_a.status, BoxStatus::Running);
    assert_eq!(after_a.pid, Some(999_997));
    assert!(corrupt_cfg.box_home.is_dir());
    assert!(corrupt_claimed.is_file());

    // Box B must be reset to Stopped by reboot detection.
    let (_, after_b) = runtime
        .box_manager
        .box_by_id(&healthy_cfg.id)
        .unwrap()
        .unwrap();
    assert_eq!(after_b.status, BoxStatus::Stopped);
    assert_eq!(after_b.pid, None);

    // Calling get() on the quarantined box must fail closed with InvalidState,
    // without arming a watcher or rewriting Box A to Stopped.
    let err = match runtime.get(corrupt_cfg.id.as_str()).await {
        Ok(_) => panic!("get() on quarantined box must fail"),
        Err(err) => err,
    };
    assert!(
        matches!(err, BoxliteError::InvalidState(ref msg) if msg == "unverified VM checkpoint generation"),
        "expected InvalidState for corrupt claim, got: {err:?}"
    );

    tokio::task::yield_now().await;
    let (_, after_get_a) = runtime
        .box_manager
        .box_by_id(&corrupt_cfg.id)
        .unwrap()
        .unwrap();
    assert_eq!(after_get_a.status, BoxStatus::Running);
    assert_eq!(after_get_a.pid, Some(999_997));
    assert!(corrupt_claimed.is_file());
}

#[test]
fn checkpoint_recovery_fences_delivered_restore_when_pending_memory_restore_is_stale() {
    let (runtime, _dir) = create_test_runtime();
    let (pid, child) = spawn_dummy_process();
    let _child = ChildGuard(child);

    let config = test_box_config_in_layout(false, &runtime);
    let mut state = BoxState::new();
    state.pending_memory_restore = true;
    let lock = runtime.lock_manager.allocate().unwrap();
    runtime
        .disk_lock_manager
        .allocate_and_retrieve(lock)
        .unwrap();
    state.set_lock_id(lock);

    let layout = runtime
        .layout
        .box_layout(config.id.as_str(), false)
        .unwrap();
    write_pid_file_with_fingerprint(&layout.pid_file_path(), pid);

    let checkpoint_dir = layout.checkpoint_dir();
    std::fs::create_dir_all(&checkpoint_dir).unwrap();
    let start_time = crate::util::process_start_time(pid).expect("OS reports start_time");
    let process = crate::util::PidRecord {
        pid,
        start_time: Some(start_time),
    };
    let claim_json = format!(
        "{{\"DirectV1\":{{\"run\":[0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0],\"process\":{}}}}}",
        serde_json::to_string(&process).unwrap()
    );
    std::fs::write(
        checkpoint_dir.join(crate::litebox::checkpoint::CLAIMED),
        claim_json,
    )
    .unwrap();

    runtime.box_manager.add_box(&config, &state).unwrap();

    let watchers = runtime
        .recover_boxes()
        .expect("recover_boxes must fence delivered restore with stale pending_memory_restore");
    assert!(
        watchers.is_empty(),
        "fenced Paused box must not arm a Running watcher"
    );

    let (_, recovered) = runtime.box_manager.box_by_id(&config.id).unwrap().unwrap();
    assert_eq!(recovered.status, BoxStatus::Paused);
    assert_eq!(recovered.pid, Some(pid));
    assert!(
        !recovered.pending_memory_restore,
        "fenced Paused box must clear stale pending_memory_restore"
    );
}

#[test]
fn paused_restore_with_exited_shim_allows_force_remove_in_memory() {
    let (runtime, _home) = create_test_runtime();
    let (config, mut state, layout) = staged_checkpoint(&runtime);
    let (pid, mut child) = spawn_dummy_process();
    write_pid_file_with_fingerprint(&layout.pid_file_path(), pid);
    let start_time = crate::util::process_start_time(pid).expect("OS reports start_time");
    let process = crate::util::PidRecord {
        pid,
        start_time: Some(start_time),
    };
    let claim_json = format!(
        "{{\"DirectV1\":{{\"run\":[0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0],\"process\":{}}}}}",
        serde_json::to_string(&process).unwrap()
    );
    std::fs::write(
        layout
            .checkpoint_dir()
            .join(crate::litebox::checkpoint::CLAIMED),
        claim_json,
    )
    .unwrap();
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(
        crate::litebox::checkpoint::RestoreOwner::read(layout.root()).unwrap(),
        crate::litebox::checkpoint::RestoreOwner::Exited
    );

    state.lock_id = None;
    state.set_status(BoxStatus::Paused);
    state.set_pid(Some(pid));
    state.pending_memory_restore = false;
    let (box_impl, _) = runtime.get_or_create_box_impl(config.clone(), state);

    let non_force_err = runtime
        .remove_box_locked(&config.id, false)
        .expect_err("non-force remove must reject in-memory Paused box");
    assert!(
        matches!(non_force_err, BoxliteError::InvalidState(_)),
        "{non_force_err:?}"
    );

    runtime
        .remove_box_locked(&config.id, true)
        .expect("force remove in-memory Paused restore box with exited shim");

    drop(box_impl);
    assert!(!layout.root().exists());
}

#[test]
fn paused_checkpoint_force_remove_without_confirmed_owner_preserves_cache_and_exec_token() {
    let (runtime, _home) = create_test_runtime();
    let (mut config, mut state, layout) = staged_checkpoint(&runtime);
    config.name = Some("paused-unconfirmed-owner".to_string());
    let (pid, child) = spawn_dummy_process();
    let _child = ChildGuard(child);

    state.set_status(BoxStatus::Paused);
    state.set_pid(Some(pid));
    state.pending_memory_restore = false;
    runtime.box_manager.add_box(&config, &state).unwrap();

    let (_box_impl, inserted) = runtime.get_or_create_box_impl(config.clone(), state);
    assert!(inserted);
    let token = runtime
        .sync_state
        .read()
        .unwrap()
        .box_exec_tokens
        .get(&config.id)
        .expect("exec token must be registered for cached box")
        .clone();

    let err = runtime
        .remove_box(&config.id, true)
        .expect_err("force-remove of Paused checkpoint without claim and live PID must fail");
    assert!(
        matches!(
            err,
            BoxliteError::InvalidState(ref msg)
                if msg == "cannot force-remove paused checkpoint restore box without confirmed owner identity"
        ),
        "unexpected error: {err:?}"
    );

    let sync = runtime.sync_state.read().unwrap();
    assert!(
        sync.active_boxes_by_id.contains_key(&config.id),
        "rejected force-remove must not evict active_boxes_by_id"
    );
    assert!(
        sync.active_boxes_by_name
            .contains_key("paused-unconfirmed-owner"),
        "rejected force-remove must not evict active_boxes_by_name"
    );
    assert!(
        sync.box_exec_tokens.contains_key(&config.id),
        "rejected force-remove must not evict box_exec_tokens"
    );
    assert!(
        !token.is_cancelled(),
        "rejected force-remove must not cancel exec CancellationToken"
    );
    assert!(layout.checkpoint_dir().is_dir());
}
