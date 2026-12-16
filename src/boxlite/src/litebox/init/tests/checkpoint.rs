use super::*;

#[path = "checkpoint_intermediate.rs"]
mod intermediate;
use crate::pipeline::ExecutionMode;

pub(super) fn plan_shape_with_restore(
    status: BoxStatus,
    checkpoint_restore: bool,
) -> Vec<(ExecutionMode, Vec<String>)> {
    get_execution_plan(
        status,
        checkpoint_restore,
        GuestInitTask {
            auto_start: false,
            started: Arc::default(),
            shutdown_token: CancellationToken::new(),
        },
    )
    .unwrap()
    .stages()
    .into_iter()
    .map(|stage| {
        (
            stage.execution,
            stage
                .tasks
                .into_iter()
                .map(|task| task.name().to_string())
                .collect(),
        )
    })
    .collect()
}

#[test]
fn checkpoint_restore_skips_cold_boot_and_guest_init() {
    let expected = vec![
        (
            ExecutionMode::Sequential,
            vec!["filesystem_setup".to_string()],
        ),
        (ExecutionMode::Sequential, vec!["vmm_spawn".to_string()]),
        (ExecutionMode::Sequential, vec!["guest_connect".to_string()]),
        (ExecutionMode::Sequential, vec!["port_publish".to_string()]),
    ];
    for status in [BoxStatus::Configured, BoxStatus::Stopped, BoxStatus::Failed] {
        assert_eq!(plan_shape_with_restore(status, true), expected);
    }
}

#[test]
fn first_failed_start_does_not_reuse_an_uninitialized_disk() {
    let home = tempfile::tempdir().unwrap();
    let disks = home.path().join("disks");
    std::fs::create_dir(&disks).unwrap();
    let disk_path = disks.join(crate::disk::constants::filenames::CONTAINER_DISK);
    std::fs::write(&disk_path, b"created before GuestInit").unwrap();
    let mut state = BoxState::new();
    state.mark_failed("before GuestInit");
    assert_eq!(
        BoxBuilder::resolve_init_flags(&state, disk_path.exists()),
        (false, false, false)
    );
}

#[test]
fn restore_failure_after_vmm_spawn_consumes_checkpoint_and_reuses_disk_on_retry() {
    failed_restore(false);
}

#[test]
fn checkpoint_failed_stop_keeps_both_live_files_and_blocks_retry() {
    failed_restore(true);
}

fn failed_restore(stop_fails: bool) {
    use crate::BoxIDMint;
    use crate::litebox::archive::{GUEST_ROOTFS_FILENAME, VMSTATE_FILENAME};
    use crate::litebox::config::ContainerRuntimeConfig;
    use crate::runtime::options::{BoxOptions, BoxliteOptions};
    use crate::runtime::types::ContainerID;
    use crate::vmm::controller::{VmmHandler, VmmMetrics};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    struct DummyHandler(Arc<AtomicBool>, bool);
    impl VmmHandler for DummyHandler {
        fn stop(&mut self) -> BoxliteResult<()> {
            self.0.store(true, Ordering::SeqCst);
            if self.1 {
                return Err(BoxliteError::Engine("stop unconfirmed".into()));
            }
            Ok(())
        }
        fn metrics(&self) -> BoxliteResult<VmmMetrics> {
            unreachable!("not used in CleanupGuard drop test")
        }
        fn is_running(&self) -> bool {
            self.1 || !self.0.load(Ordering::SeqCst)
        }
        fn pid(&self) -> u32 {
            std::process::id()
        }
    }

    let home = tempfile::tempdir().unwrap();
    let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().join("runtime"),
        ..Default::default()
    })
    .unwrap();
    let id = BoxIDMint::mint();
    let layout = runtime.layout.box_layout(id.as_str(), false).unwrap();
    let box_home = layout.root().to_path_buf();
    let checkpoint_dir = layout.checkpoint_dir();
    let disks_dir = box_home.join("disks");
    std::fs::create_dir_all(&checkpoint_dir).unwrap();
    std::fs::create_dir_all(&disks_dir).unwrap();
    std::fs::write(checkpoint_dir.join(VMSTATE_FILENAME), b"vmstate").unwrap();
    std::fs::write(checkpoint_dir.join(GUEST_ROOTFS_FILENAME), b"rootfs").unwrap();
    std::fs::write(
        disks_dir.join(crate::disk::constants::filenames::CONTAINER_DISK),
        b"rw-disk",
    )
    .unwrap();

    let config = BoxConfig {
        id: id.clone(),
        name: None,
        created_at: chrono::Utc::now(),
        container: ContainerRuntimeConfig {
            id: ContainerID::new(),
        },
        options: BoxOptions::default(),
        engine_kind: crate::vmm::VmmKind::Libkrun,
        box_home: box_home.clone(),
    };
    let mut state = BoxState::new();
    state.pending_memory_restore = true;
    state.rootfs_initialized = Some(true);
    state.set_lock_id(runtime.lock_manager.allocate().unwrap());
    runtime.box_manager.add_box(&config, &state).unwrap();

    if stop_fails {
        use crate::litebox::checkpoint::{READY, claim_restore};
        std::fs::write(checkpoint_dir.join(READY), b"receipt").unwrap();
        claim_restore(&layout).unwrap();
    }
    let stopped = Arc::new(AtomicBool::new(false));
    {
        let mut guard = super::types::CleanupGuard::new(Arc::clone(&runtime), id.clone());
        guard.set_layout(layout);
        guard.set_handler(Box::new(DummyHandler(Arc::clone(&stopped), stop_fails)));
        guard.mark_checkpoint_restore_spawned();
        guard.set_last_error(&BoxliteError::Internal("port 8080 conflict".into()));
    }

    assert!(stopped.load(Ordering::SeqCst));
    if stop_fails {
        assert!(
            checkpoint_dir.join(VMSTATE_FILENAME).is_file(),
            "shim may not have opened state yet"
        );
        assert!(checkpoint_dir.join(GUEST_ROOTFS_FILENAME).is_file());
        let after = runtime.box_manager.update_box(&id).unwrap();
        assert!(!after.pending_memory_restore);
        assert!(after.status.is_active(), "do not admit a second VM");

        // Main-session attach may initialize a configured box, but must not
        // turn an unconfirmed stop into an ordinary failed boot.
        let bx = crate::litebox::box_impl::BoxImpl::new(
            config,
            after.clone(),
            runtime.clone(),
            runtime.shutdown_token.child_token(),
        );
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let attach = bx.attach(crate::litebox::AttachOptions::main());
        assert!(executor.block_on(attach).is_err());
        let persisted = runtime.box_manager.update_box(&id).unwrap();
        for state in [persisted, bx.state.read().clone()] {
            assert_eq!((state.status, state.pid), (after.status, after.pid));
        }
        return;
    }
    assert!(
        !checkpoint_dir.exists(),
        "checkpoint dir must be deleted after post-VmmSpawnTask failure"
    );
    let (_, failed_state) = runtime.box_manager.box_by_id(&id).unwrap().unwrap();
    assert_eq!(failed_state.status, BoxStatus::Failed);
    assert!(
        !failed_state.pending_memory_restore,
        "pending_memory_restore must be false after VmmSpawnTask spawned VM"
    );

    let (reuse_rootfs, skip_guest_wait, checkpoint_restore) = BoxBuilder::resolve_init_flags(
        &failed_state,
        disks_dir
            .join(crate::disk::constants::filenames::CONTAINER_DISK)
            .exists(),
    );
    assert!(
        reuse_rootfs,
        "retrying a consumed checkpoint must reuse its initialized disk"
    );
    assert!(!skip_guest_wait);
    assert!(
        !checkpoint_restore,
        "retry must cold boot rather than replaying stale vmstate"
    );
}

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
fn legacy_failed_box_state_without_rootfs_initialized_reuses_disk() {
    let legacy_json = r#"{
        "status": "failed",
        "last_updated": "2025-01-01T00:00:00Z",
        "health_status": {"state": "None", "failures": 0, "last_check": null},
        "error_reason": "previous start failed"
    }"#;
    let state: BoxState = serde_json::from_str(legacy_json).unwrap();
    assert!(state.resolved_image.is_none());
    assert!(state.started_at.is_none());
    assert_eq!(
        BoxBuilder::resolve_init_flags(&state, true),
        (true, false, false)
    );
}

fn setup_restore_guard_without_handler(
    process: crate::util::PidRecord,
) -> (
    tempfile::TempDir,
    crate::runtime::rt_impl::SharedRuntimeImpl,
    crate::BoxID,
    std::path::PathBuf,
) {
    use crate::BoxIDMint;
    use crate::litebox::archive::{GUEST_ROOTFS_FILENAME, VMSTATE_FILENAME};
    use crate::litebox::config::ContainerRuntimeConfig;
    use crate::runtime::options::{BoxOptions, BoxliteOptions};
    use crate::runtime::types::ContainerID;

    let home = tempfile::tempdir().unwrap();
    let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().join("runtime"),
        ..Default::default()
    })
    .unwrap();
    let id = BoxIDMint::mint();
    let layout = runtime.layout.box_layout(id.as_str(), false).unwrap();
    let box_home = layout.root().to_path_buf();
    let checkpoint_dir = layout.checkpoint_dir();
    let disks_dir = box_home.join("disks");
    std::fs::create_dir_all(&checkpoint_dir).unwrap();
    std::fs::create_dir_all(&disks_dir).unwrap();
    std::fs::write(checkpoint_dir.join(VMSTATE_FILENAME), b"vmstate").unwrap();
    std::fs::write(checkpoint_dir.join(GUEST_ROOTFS_FILENAME), b"rootfs").unwrap();
    let claim_json = format!(
        "{{\"DirectV1\":{{\"run\":[0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0],\"process\":{}}}}}",
        serde_json::to_string(&process).unwrap()
    );
    std::fs::write(
        checkpoint_dir.join(crate::litebox::checkpoint::CLAIMED),
        claim_json,
    )
    .unwrap();
    std::fs::write(
        disks_dir.join(crate::disk::constants::filenames::CONTAINER_DISK),
        b"rw-disk",
    )
    .unwrap();

    let config = BoxConfig {
        id: id.clone(),
        name: None,
        created_at: chrono::Utc::now(),
        container: ContainerRuntimeConfig {
            id: ContainerID::new(),
        },
        options: BoxOptions::default(),
        engine_kind: crate::vmm::VmmKind::Libkrun,
        box_home,
    };
    let mut state = BoxState::new();
    state.pending_memory_restore = true;
    state.mark_started();
    state.set_lock_id(runtime.lock_manager.allocate().unwrap());
    runtime.box_manager.add_box(&config, &state).unwrap();

    {
        let mut guard = super::types::CleanupGuard::new(Arc::clone(&runtime), id.clone());
        guard.set_layout(layout);
        guard.mark_checkpoint_restore_spawned();
        guard.set_last_error(&BoxliteError::Internal("failed before set_handler".into()));
    }

    (home, runtime, id, checkpoint_dir)
}

#[test]
fn cleanup_guard_without_handler_marks_failed_when_restore_exited() {
    let mut child = std::process::Command::new("true").spawn().unwrap();
    let pid = child.id();
    let _ = child.wait().unwrap();
    let process = crate::util::PidRecord {
        pid,
        start_time: Some(1),
    };
    let (_home, runtime, id, checkpoint_dir) = setup_restore_guard_without_handler(process);

    let after = runtime.box_manager.update_box(&id).unwrap();
    assert_eq!(after.status, BoxStatus::Failed);
    assert_eq!(after.pid, None);
    assert!(!after.pending_memory_restore);
    assert!(
        !checkpoint_dir.exists(),
        "checkpoint dir must be cleaned when RestoreOwner is Exited"
    );
}

#[test]
fn cleanup_guard_without_handler_preserves_live_owner_pid_when_restore_live() {
    let pid = std::process::id();
    let start_time = crate::util::process_start_time(pid).expect("OS reports start_time");
    let process = crate::util::PidRecord {
        pid,
        start_time: Some(start_time),
    };
    let (_home, runtime, id, checkpoint_dir) = setup_restore_guard_without_handler(process);

    let after = runtime.box_manager.update_box(&id).unwrap();
    assert_eq!(after.status, BoxStatus::Paused);
    assert_eq!(after.pid, Some(pid));
    assert!(!after.pending_memory_restore);
    assert!(
        checkpoint_dir.exists(),
        "checkpoint dir must be preserved when RestoreOwner is Live"
    );
}
