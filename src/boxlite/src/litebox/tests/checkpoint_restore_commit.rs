use super::{BoxConfig, BoxImpl, BoxState, BoxStatus, StopCommit, StopReason};
use crate::litebox::archive::{GUEST_ROOTFS_FILENAME, VMSTATE_FILENAME};
use crate::litebox::config::ContainerRuntimeConfig;
use crate::portal::GuestSession;
use crate::runtime::id::BoxIDMint;
use crate::runtime::layout::BoxFilesystemLayout;
use crate::runtime::options::{BoxOptions, BoxliteOptions, RootfsSpec};
use crate::runtime::rt_impl::RuntimeImpl;
use crate::runtime::types::ContainerID;
use crate::vmm::VmmKind;
use chrono::Utc;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use tempfile::TempDir;

fn staged_box(status: BoxStatus) -> (BoxImpl, PathBuf, TempDir) {
    let home = tempfile::tempdir().unwrap();
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().to_path_buf(),
        image_registries: vec![],
        ..Default::default()
    })
    .unwrap();
    let id = BoxIDMint::mint();
    let config = BoxConfig {
        box_home: runtime.layout.boxes_dir().join(id.as_str()),
        id,
        name: None,
        created_at: Utc::now(),
        container: ContainerRuntimeConfig {
            id: ContainerID::new(),
        },
        options: BoxOptions {
            rootfs: RootfsSpec::Image("alpine:latest".into()),
            cmd: Some(vec!["/bin/true".into()]),
            detach: true,
            auto_delete: Some(0),
            ..Default::default()
        },
        engine_kind: VmmKind::Libkrun,
    };
    let checkpoint = BoxFilesystemLayout::checkpoint_dir_for(&config.box_home);
    fs::create_dir_all(&checkpoint).unwrap();
    fs::write(checkpoint.join(VMSTATE_FILENAME), b"vmstate").unwrap();
    fs::write(checkpoint.join(GUEST_ROOTFS_FILENAME), b"guest-rootfs").unwrap();

    let mut state = BoxState::new();
    state.status = status;
    state.pending_memory_restore = true;
    state.set_lock_id(runtime.lock_manager.allocate().unwrap());
    runtime.box_manager.add_box(&config, &state).unwrap();
    let token = runtime.shutdown_token.child_token();
    (
        BoxImpl::new(config, state, runtime, token),
        checkpoint,
        home,
    )
}

fn persisted_state(box_impl: &BoxImpl) -> BoxState {
    box_impl
        .runtime
        .box_manager
        .update_box(box_impl.id())
        .unwrap()
}

#[test]
fn finish_stop_clears_checkpoint_for_non_configured_boxes() {
    for (status, reason) in [
        (BoxStatus::Stopped, StopReason::Requested),
        (BoxStatus::Failed, StopReason::Requested),
        (
            BoxStatus::Running,
            StopReason::Exited {
                health_checked: false,
            },
        ),
    ] {
        let (box_impl, checkpoint, _home) = staged_box(status);
        assert!(matches!(
            box_impl.finish_stop(reason).unwrap(),
            StopCommit::Settled
        ));
        assert!(!box_impl.state.read().pending_memory_restore, "{status}");
        assert!(
            !persisted_state(&box_impl).pending_memory_restore,
            "{status}"
        );
        assert!(!checkpoint.exists(), "{status}");
    }
}

#[test]
fn finish_stop_preserves_configured_checkpoint() {
    let (box_impl, checkpoint, _home) = staged_box(BoxStatus::Configured);
    box_impl.finish_stop(StopReason::Requested).unwrap();
    let state = persisted_state(&box_impl);
    assert_eq!(state.status, BoxStatus::Configured);
    assert!(state.pending_memory_restore);
    assert!(box_impl.state.read().pending_memory_restore);
    assert!(checkpoint.join(VMSTATE_FILENAME).is_file());
    assert!(checkpoint.join(GUEST_ROOTFS_FILENAME).is_file());
}

#[test]
fn restore_finalization_sets_start_latch_and_reclaims_only_vmstate() {
    let (box_impl, checkpoint, _home) = staged_box(BoxStatus::Running);
    let extra_state = checkpoint.join("extra-one-shot-state");
    let extra_dir = checkpoint.join("extra-one-shot-dir");
    fs::write(&extra_state, b"extra").unwrap();
    fs::create_dir_all(&extra_dir).unwrap();
    fs::write(extra_dir.join("part"), b"part").unwrap();

    assert!(box_impl.container_start.get().is_none());
    box_impl.finish_checkpoint_restore();
    assert!(box_impl.container_start.get().is_some());
    assert!(!checkpoint.join(VMSTATE_FILENAME).exists());
    assert!(!extra_state.exists());
    assert!(!extra_dir.exists());
    assert_eq!(
        fs::read(checkpoint.join(GUEST_ROOTFS_FILENAME)).unwrap(),
        b"guest-rootfs"
    );
}

#[test]
fn pending_restore_permits_implicit_boot_with_user_command() {
    let (box_impl, _, _home) = staged_box(BoxStatus::Configured);
    box_impl
        .ensure_usable_without_rerunning_main("exec")
        .unwrap();
    box_impl.state.write().pending_memory_restore = false;
    let error = box_impl
        .ensure_usable_without_rerunning_main("exec")
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("starting the box would run its main command")
    );
}

#[tokio::test]
async fn init_failure_resyncs_after_cleanup_guard_persists_failed_state() {
    // Seed the persisted failure in case the build guard returns before cleanup.
    let (box_impl, checkpoint, _home) = staged_box(BoxStatus::Unknown);
    let admission = std::sync::Arc::new(box_impl.enter_operation().await.unwrap());
    let mut persisted = persisted_state(&box_impl);
    persisted.status = BoxStatus::Failed;
    persisted.error_reason = Some("restore failed".into());
    persisted.pending_memory_restore = false;
    box_impl
        .runtime
        .box_manager
        .save_box(box_impl.id(), &persisted)
        .unwrap();

    assert!(matches!(
        box_impl.init_live_state(Some(&admission), true).await,
        Err(crate::BoxliteError::Unsupported(_) | crate::BoxliteError::InvalidState(_))
    ));
    let persisted = persisted_state(&box_impl);
    let in_memory = box_impl.state.read();
    assert_eq!(persisted.status, BoxStatus::Failed);
    assert_eq!(in_memory.status, persisted.status);
    assert!(!in_memory.pending_memory_restore);
    assert_eq!(in_memory.error_reason, persisted.error_reason);
    assert!(box_impl.container_start.get().is_none());
    assert!(checkpoint.join(VMSTATE_FILENAME).is_file());
}

#[test]
fn restore_finalization_notifies_on_box_started_without_rerunning_container_start() {
    use crate::event_listener::EventListener;
    use crate::runtime::id::BoxID;
    use std::sync::{Arc, Mutex};

    struct RecordingListener {
        started: Mutex<Vec<BoxID>>,
    }

    impl EventListener for RecordingListener {
        fn on_box_started(&self, box_id: &BoxID) {
            self.started.lock().unwrap().push(box_id.clone());
        }
    }

    let listener = Arc::new(RecordingListener {
        started: Mutex::new(Vec::new()),
    });
    let home = tempfile::tempdir().unwrap();
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().to_path_buf(),
        image_registries: vec![],
        ..Default::default()
    })
    .unwrap();

    let id = BoxIDMint::mint();
    let config = BoxConfig {
        box_home: runtime.layout.boxes_dir().join(id.as_str()),
        id: id.clone(),
        name: None,
        created_at: Utc::now(),
        container: ContainerRuntimeConfig {
            id: ContainerID::new(),
        },
        options: BoxOptions {
            rootfs: RootfsSpec::Image("alpine:latest".into()),
            cmd: Some(vec!["/bin/true".into()]),
            detach: true,
            auto_delete: Some(0),
            ..Default::default()
        },
        engine_kind: VmmKind::Libkrun,
    };
    let checkpoint = BoxFilesystemLayout::checkpoint_dir_for(&config.box_home);
    fs::create_dir_all(&checkpoint).unwrap();
    fs::write(checkpoint.join(VMSTATE_FILENAME), b"vmstate").unwrap();
    fs::write(checkpoint.join(GUEST_ROOTFS_FILENAME), b"guest-rootfs").unwrap();

    let mut state = BoxState::new();
    state.status = BoxStatus::Running;
    state.pending_memory_restore = true;
    state.set_lock_id(runtime.lock_manager.allocate().unwrap());
    runtime.box_manager.add_box(&config, &state).unwrap();
    let token = runtime.shutdown_token.child_token();
    let mut box_impl = BoxImpl::new(config, state, runtime, token);
    box_impl.event_listeners.push(listener.clone());

    box_impl.finish_checkpoint_restore();
    assert!(box_impl.container_start.get().is_some());
    assert_eq!(*listener.started.lock().unwrap(), vec![id]);
}

#[tokio::test]
async fn checkpoint_restore_rejects_a_different_live_pid_at_commit() {
    let (bx, mut built, _, _home) = super::tests::commit_test_box(
        BoxStatus::Configured,
        false,
        false,
        GuestSession::new(boxlite_shared::BoxTransport::tcp(1)),
    );
    built.container_started = false;
    built.restoring_checkpoint = true;
    // The handler in commit_test_box reports the test process, not this child.
    let mut other = tokio::process::Command::new("sleep")
        .arg("30")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let pid = other.id().unwrap();
    let start = crate::util::process_start_time(pid).unwrap();
    fs::write(bx.layout.pid_file_path(), format!("{pid}\n{start}\n")).unwrap();
    let result = bx.commit_built_box(built, false, true);
    let status = persisted_state(&bx).status;
    other.kill().await.unwrap();
    assert!(result.is_err(), "committed another launch's PID");
    assert_ne!(status, BoxStatus::Running);
    assert!(!bx.is_started());
}

#[tokio::test]
async fn commit_built_box_stops_non_detached_checkpoint_restore_when_shutdown_cancelled() {
    let (box_impl, mut built, stop_calls, _temp_dir) = super::tests::commit_test_box(
        BoxStatus::Configured,
        false,
        false,
        GuestSession::new(boxlite_shared::BoxTransport::tcp(1)),
    );
    // Simulate a checkpoint restore build: GuestInitTask was skipped (container_started=false),
    // while restoring_checkpoint=true and vmstate is staged in checkpoint/.
    built.container_started = false;
    built.restoring_checkpoint = true;
    let checkpoint_dir = box_impl.layout.checkpoint_dir();
    fs::create_dir_all(&checkpoint_dir).expect("create checkpoint dir");
    let vmstate_path = checkpoint_dir.join(VMSTATE_FILENAME);
    fs::write(&vmstate_path, b"vmstate").expect("write staged vmstate");
    {
        let mut state = box_impl.state.write();
        state.pending_memory_restore = true;
        box_impl
            .runtime
            .box_manager
            .save_box(box_impl.id(), &state)
            .expect("persist pending_memory_restore");
    }
    fs::write(
        box_impl.layout.pid_file_path(),
        std::process::id().to_string(),
    )
    .expect("write pid file");
    box_impl.shutdown_token.cancel();

    let err = box_impl
        .commit_built_box(built, false, true)
        .err()
        .expect("cancelled shutdown token must abort non-detached checkpoint restore commit");
    assert!(matches!(err, crate::BoxliteError::Stopped(_)), "{err:?}");
    assert_eq!(
        stop_calls.load(Ordering::SeqCst),
        1,
        "cancelled non-detached checkpoint restore must stop the restored VM handler"
    );
    assert!(!box_impl.is_started());
    assert!(
        box_impl.state.read().pending_memory_restore,
        "aborted restore commit must preserve pending_memory_restore when guard has not marked spawn consumed"
    );
    let (_, persisted) = box_impl
        .runtime
        .box_manager
        .box_by_id(box_impl.id())
        .expect("query box")
        .expect("box record exists");
    assert!(persisted.pending_memory_restore);
    assert!(
        vmstate_path.is_file(),
        "aborted restore commit must not run finish_checkpoint_restore and delete vmstate"
    );
}

fn stage_paused_restore_with_live_child(
    box_impl: &BoxImpl,
    checkpoint: &std::path::Path,
) -> tokio::process::Child {
    let mut child = tokio::process::Command::new("sleep")
        .arg("30")
        .kill_on_drop(true)
        .spawn()
        .expect("spawn dummy shim process");
    let pid = child.id().expect("child pid");
    let start = crate::util::process_start_time(pid).expect("child start time");

    fs::create_dir_all(checkpoint).expect("create checkpoint dir");
    fs::write(checkpoint.join(VMSTATE_FILENAME), b"vmstate").expect("write vmstate");
    fs::write(checkpoint.join(GUEST_ROOTFS_FILENAME), b"guest-rootfs").expect("write guest rootfs");
    let claim = serde_json::json!({
        "DirectV1": {
            "run": crate::litebox::checkpoint::fresh_token(),
            "process": {
                "pid": pid,
                "start_time": start,
            }
        }
    });
    fs::write(
        checkpoint.join(crate::litebox::checkpoint::CLAIMED),
        claim.to_string(),
    )
    .expect("write claimed");
    fs::write(box_impl.layout.pid_file_path(), format!("{pid}\n{start}\n"))
        .expect("write pid file");

    let mut state = box_impl.state.write();
    state.set_status(BoxStatus::Paused);
    state.set_pid(Some(pid));
    state.pending_memory_restore = false;
    box_impl
        .runtime
        .box_manager
        .save_box(box_impl.id(), &state)
        .expect("persist paused state");
    drop(state);

    // Ensure the child hasn't exited immediately.
    assert!(
        child.try_wait().expect("try_wait").is_none(),
        "dummy shim must be alive"
    );
    child
}

async fn assert_child_terminated_promptly(
    child: &mut tokio::process::Child,
    pid: u32,
    started: std::time::Instant,
) {
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "child must be terminated promptly, not wait for sleep 30 to exit"
    );
    match child.try_wait() {
        Ok(Some(status)) => assert!(
            !status.success(),
            "child must be terminated by signal, not exit cleanly: {status:?}"
        ),
        Ok(None) => {
            match tokio::time::timeout(std::time::Duration::from_secs(2), child.wait()).await {
                Ok(Ok(status)) => assert!(
                    !status.success(),
                    "child must be terminated by signal, not exit cleanly: {status:?}"
                ),
                Ok(Err(e)) if e.raw_os_error() == Some(libc::ECHILD) => {}
                Ok(Err(e)) => panic!("wait on child failed: {e}"),
                Err(_) => panic!("child did not exit within 2s after stop"),
            }
        }
        Err(e) if e.raw_os_error() == Some(libc::ECHILD) => {}
        Err(e) => panic!("try_wait on child failed: {e}"),
    }
    assert!(!crate::util::is_process_alive(pid));
}

#[tokio::test]
async fn paused_restore_with_confirmed_identity_stops_and_commits_stopped() {
    let (box_impl, checkpoint, _home) = staged_box(BoxStatus::Paused);
    let mut child = stage_paused_restore_with_live_child(&box_impl, &checkpoint);
    let pid = child.id().unwrap();
    assert!(matches!(
        crate::litebox::checkpoint::RestoreOwner::read(box_impl.layout.root()).unwrap(),
        crate::litebox::checkpoint::RestoreOwner::Live(owner) if owner.pid == pid
    ));

    let started = std::time::Instant::now();
    box_impl
        .stop_inner()
        .await
        .expect("confirmed Paused restore VM must stop cleanly");

    assert_child_terminated_promptly(&mut child, pid, started).await;
    assert_eq!(box_impl.state.read().status, BoxStatus::Stopped);
    assert_eq!(persisted_state(&box_impl).status, BoxStatus::Stopped);
    assert_eq!(persisted_state(&box_impl).pid, None);
    assert!(!box_impl.layout.pid_file_path().exists());
    assert!(!checkpoint.exists());
}

#[tokio::test]
async fn paused_restore_with_confirmed_identity_force_removes_box() {
    let (box_impl, checkpoint, _home) = staged_box(BoxStatus::Paused);
    let mut child = stage_paused_restore_with_live_child(&box_impl, &checkpoint);
    let pid = child.id().unwrap();
    assert!(matches!(
        crate::litebox::checkpoint::RestoreOwner::read(box_impl.layout.root()).unwrap(),
        crate::litebox::checkpoint::RestoreOwner::Live(owner) if owner.pid == pid
    ));
    let lock_id = box_impl.state.read().lock_id.expect("lock_id");
    box_impl
        .runtime
        .disk_lock_manager
        .allocate_and_retrieve(lock_id)
        .expect("allocate disk lock");

    let started = std::time::Instant::now();
    box_impl
        .runtime
        .remove_box_locked(box_impl.id(), true)
        .expect("force remove confirmed Paused restore VM");

    assert_child_terminated_promptly(&mut child, pid, started).await;
    assert!(
        box_impl
            .runtime
            .box_manager
            .box_by_id(box_impl.id())
            .unwrap()
            .is_none()
    );
    assert!(!box_impl.layout.root().exists());
}

#[tokio::test]
async fn paused_restore_without_claim_refuses_force_remove_and_does_not_signal_live_pid() {
    let (box_impl, checkpoint, _home) = staged_box(BoxStatus::Paused);
    let mut child = tokio::process::Command::new("sleep")
        .arg("30")
        .kill_on_drop(true)
        .spawn()
        .expect("spawn live process");
    let pid = child.id().expect("child pid");
    let start = crate::util::process_start_time(pid).expect("child start time");
    fs::write(box_impl.layout.pid_file_path(), format!("{pid}\n{start}\n"))
        .expect("write pid file");

    {
        let mut state = box_impl.state.write();
        state.set_status(BoxStatus::Paused);
        state.set_pid(Some(pid));
        state.pending_memory_restore = false;
        box_impl
            .runtime
            .box_manager
            .save_box(box_impl.id(), &state)
            .expect("persist paused state");
    }
    let lock_id = box_impl.state.read().lock_id.expect("lock_id");
    box_impl
        .runtime
        .disk_lock_manager
        .allocate_and_retrieve(lock_id)
        .expect("allocate disk lock");

    let err = box_impl
        .runtime
        .remove_box_locked(box_impl.id(), true)
        .expect_err("unclaimed paused restore must refuse force remove");
    assert!(
        matches!(err, crate::BoxliteError::InvalidState(_)),
        "{err:?}"
    );
    assert!(
        child.try_wait().expect("try_wait").is_none(),
        "force remove must not signal unconfirmed process"
    );
    assert!(crate::util::is_process_alive(pid));
    assert!(box_impl.layout.root().exists());
    assert!(checkpoint.exists());

    let _ = child.kill().await;
    let _ = child.wait().await;
}

#[tokio::test]
async fn paused_restore_with_mismatched_claim_refuses_force_remove_and_does_not_signal_live_pid() {
    let (box_impl, checkpoint, _home) = staged_box(BoxStatus::Paused);
    let mut child = tokio::process::Command::new("sleep")
        .arg("30")
        .kill_on_drop(true)
        .spawn()
        .expect("spawn live process");
    let pid = child.id().expect("child pid");
    let start = crate::util::process_start_time(pid).expect("child start time");
    let claim = serde_json::json!({
        "DirectV1": {
            "run": crate::litebox::checkpoint::fresh_token(),
            "process": {
                "pid": pid,
                "start_time": start,
            }
        }
    });
    fs::write(
        checkpoint.join(crate::litebox::checkpoint::CLAIMED),
        claim.to_string(),
    )
    .expect("write claimed");
    // Write a mismatched start_time in shim.pid so 3-way identity fails.
    fs::write(
        box_impl.layout.pid_file_path(),
        format!("{pid}\n{}\n", start.saturating_add(1)),
    )
    .expect("write mismatched pid file");

    {
        let mut state = box_impl.state.write();
        state.set_status(BoxStatus::Paused);
        state.set_pid(Some(pid));
        state.pending_memory_restore = false;
        box_impl
            .runtime
            .box_manager
            .save_box(box_impl.id(), &state)
            .expect("persist paused state");
    }
    let lock_id = box_impl.state.read().lock_id.expect("lock_id");
    box_impl
        .runtime
        .disk_lock_manager
        .allocate_and_retrieve(lock_id)
        .expect("allocate disk lock");

    let err = box_impl
        .runtime
        .remove_box_locked(box_impl.id(), true)
        .expect_err("mismatched paused restore identity must refuse force remove");
    assert!(
        matches!(err, crate::BoxliteError::InvalidState(_)),
        "{err:?}"
    );
    assert!(
        child.try_wait().expect("try_wait").is_none(),
        "force remove must not signal unconfirmed process"
    );
    assert!(crate::util::is_process_alive(pid));
    assert!(box_impl.layout.root().exists());
    assert!(checkpoint.exists());

    let _ = child.kill().await;
    let _ = child.wait().await;
}

struct RecordingStartListener {
    started: std::sync::Mutex<Vec<crate::runtime::id::BoxID>>,
}

impl crate::event_listener::EventListener for RecordingStartListener {
    fn on_box_started(&self, box_id: &crate::runtime::id::BoxID) {
        self.started.lock().unwrap().push(box_id.clone());
    }
}

fn stage_real_restore_commit_fixture() -> (
    std::sync::Arc<BoxImpl>,
    crate::litebox::init::BuiltBox,
    tokio::process::Child,
    std::sync::Arc<RecordingStartListener>,
    TempDir,
) {
    use crate::disk::{Disk, DiskFormat, Qcow2Helper};
    use crate::litebox::archive::{
        FullCheckpointManifest, MemoryCheckpointMetadata, sha256_file, sparse_sha256_file,
    };
    use crate::litebox::checkpoint::{LaunchDisks, READY, verify_restore};
    use crate::metrics::BoxMetricsStorage;
    use crate::vmm::controller::ShimHandler;

    let temp_dir = TempDir::new_in("/tmp").expect("create temp dir");
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: temp_dir.path().to_path_buf(),
        image_registries: vec![],
        ..Default::default()
    })
    .expect("create test runtime");

    let id = BoxIDMint::mint();
    let config = BoxConfig {
        box_home: runtime.layout.boxes_dir().join(id.as_str()),
        id: id.clone(),
        name: None,
        created_at: Utc::now(),
        container: ContainerRuntimeConfig {
            id: ContainerID::new(),
        },
        options: BoxOptions {
            rootfs: RootfsSpec::Image("alpine:latest".into()),
            detach: false,
            auto_delete: Some(0),
            ..Default::default()
        },
        engine_kind: VmmKind::Libkrun,
    };

    let mut state = BoxState::new();
    state.status = BoxStatus::Configured;
    let lock_id = runtime.lock_manager.allocate().expect("allocate lock");
    runtime
        .disk_lock_manager
        .allocate_and_retrieve(lock_id)
        .unwrap();
    state.set_lock_id(lock_id);
    runtime
        .box_manager
        .add_box(&config, &state)
        .expect("persist test box");

    let listener = std::sync::Arc::new(RecordingStartListener {
        started: std::sync::Mutex::new(Vec::new()),
    });
    let mut box_impl = std::sync::Arc::new(BoxImpl::new(
        config.clone(),
        state,
        runtime.clone(),
        runtime.shutdown_token.child_token(),
    ));
    std::sync::Arc::get_mut(&mut box_impl)
        .expect("unique BoxImpl")
        .event_listeners
        .push(listener.clone());

    fs::create_dir_all(box_impl.layout.disks_dir()).expect("create disks dir");
    fs::create_dir_all(box_impl.runtime.layout.bases_dir()).expect("create bases dir");
    Qcow2Helper::create_disk(&box_impl.layout.disk_path(), true)
        .expect("create qcow2 disk")
        .leak();
    let checkpoint_dir = box_impl.layout.checkpoint_dir();
    fs::create_dir_all(&checkpoint_dir).expect("create checkpoint dir");
    let vmstate_path = checkpoint_dir.join(VMSTATE_FILENAME);
    let guest_path = checkpoint_dir.join(GUEST_ROOTFS_FILENAME);
    fs::write(&vmstate_path, b"vmstate").expect("write vmstate");
    fs::write(&guest_path, b"guest-rootfs").expect("write guest rootfs");
    let manifest = FullCheckpointManifest {
        format_version: FullCheckpointManifest::FORMAT_VERSION,
        box_name: None,
        image: "alpine:latest".into(),
        box_options: box_impl.config.options.clone(),
        memory_checkpoint: MemoryCheckpointMetadata {
            memory_size_bytes: 7,
            engine: "libkrun".into(),
            platform: "linux-x86_64-kvm".into(),
            container_id: box_impl.container_id().into(),
            vmstate_checksum: sparse_sha256_file(&vmstate_path).expect("vmstate checksum"),
            vmstate_size_bytes: 7,
            guest_rootfs_checksum: sha256_file(&guest_path).expect("guest checksum"),
            outbound_disabled: false,
        },
        container_disk_checksum: sha256_file(&box_impl.layout.disk_path()).expect("disk checksum"),
        exported_at: chrono::Utc::now().to_rfc3339(),
    };
    fs::write(
        checkpoint_dir.join(READY),
        serde_json::to_vec(&manifest).expect("serialize manifest"),
    )
    .expect("write READY");

    let child = tokio::process::Command::new("sleep")
        .arg("30")
        .kill_on_drop(true)
        .spawn()
        .expect("spawn dummy shim process");
    let pid = child.id().expect("child pid");
    let start = crate::util::process_start_time(pid).expect("child start time");
    fs::write(box_impl.layout.pid_file_path(), format!("{pid}\n{start}\n"))
        .expect("write pid file");

    let verified = verify_restore(
        &box_impl.layout,
        box_impl.container_id(),
        "libkrun",
        "linux-x86_64-kvm",
    )
    .expect("verify restore");
    let disks = LaunchDisks::open(
        &box_impl.layout,
        &box_impl.runtime.layout.bases_dir(),
        &guest_path,
    )
    .expect("open launch disks");
    let running_disks = verified
        .deliver(&box_impl.layout, disks, pid)
        .expect("deliver restore claim");

    let mut ctx =
        crate::litebox::init::InitPipelineContext::new(config, runtime, false, false, None);
    ctx.checkpoint_restore = true;
    ctx.guard.set_layout(box_impl.layout.clone());
    ctx.guard.mark_checkpoint_restore_spawned();
    ctx.guard
        .set_box_state(std::sync::Arc::clone(&box_impl.state));
    ctx.guard.set_handler(Box::new(ShimHandler::from_pid(
        pid,
        box_impl.config.id.clone(),
    )));
    ctx.guard.checkpoint_disks = Some(running_disks);
    ctx.guest_session = Some(GuestSession::new(boxlite_shared::BoxTransport::tcp(1)));
    ctx.container_disk = Some(Disk::new(
        box_impl.layout.disk_path(),
        DiskFormat::Qcow2,
        true,
    ));

    let built = crate::litebox::init::BuiltBox::from_context(
        &mut ctx,
        BoxStatus::Configured,
        BoxMetricsStorage::new(),
        false,
    )
    .expect("build BuiltBox");

    (box_impl, built, child, listener, temp_dir)
}

#[tokio::test]
async fn commit_built_box_aborts_before_save_when_cancelled_during_checkpoint_restore() {
    let (mut box_impl, built, mut child, listener, _temp_dir) = stage_real_restore_commit_fixture();
    let pid = child.id().expect("child pid");
    let token = box_impl.shutdown_token.clone();
    std::sync::Arc::get_mut(&mut box_impl)
        .expect("unique BoxImpl")
        .commit_before_save_hook = Some(std::sync::Arc::new(move || token.cancel()));

    let started = std::time::Instant::now();
    let err = box_impl
        .commit_built_box(built, false, true)
        .err()
        .expect("late shutdown cancel before save_box must abort non-detached restore commit");
    assert!(matches!(err, crate::BoxliteError::Stopped(_)), "{err:?}");

    assert_child_terminated_promptly(&mut child, pid, started).await;
    assert!(!box_impl.is_started());
    assert!(listener.started.lock().unwrap().is_empty());
    assert_eq!(box_impl.state.read().status, BoxStatus::Failed);
    let persisted = persisted_state(&box_impl);
    assert_eq!(persisted.status, BoxStatus::Failed);
    assert!(persisted.started_at.is_none());
    assert!(!persisted.pending_memory_restore);
    let checkpoint_dir = box_impl.layout.checkpoint_dir();
    assert!(!checkpoint_dir.exists());
    assert!(
        !checkpoint_dir
            .join(crate::litebox::checkpoint::CLAIMED)
            .exists()
    );
}

#[tokio::test]
async fn commit_built_box_aborts_before_disarm_when_cancelled_during_checkpoint_restore() {
    let (mut box_impl, built, mut child, listener, _temp_dir) = stage_real_restore_commit_fixture();
    let pid = child.id().expect("child pid");
    let token = box_impl.shutdown_token.clone();
    std::sync::Arc::get_mut(&mut box_impl)
        .expect("unique BoxImpl")
        .commit_before_disarm_hook = Some(std::sync::Arc::new(move || token.cancel()));

    let started = std::time::Instant::now();
    let err = box_impl
        .commit_built_box(built, false, true)
        .err()
        .expect("late shutdown cancel before disarm must abort non-detached restore commit");
    assert!(matches!(err, crate::BoxliteError::Stopped(_)), "{err:?}");

    assert_child_terminated_promptly(&mut child, pid, started).await;
    assert!(!box_impl.is_started());
    assert!(listener.started.lock().unwrap().is_empty());
    assert_eq!(box_impl.state.read().status, BoxStatus::Failed);
    let persisted = persisted_state(&box_impl);
    assert_eq!(persisted.status, BoxStatus::Failed);
    assert!(persisted.started_at.is_some());
    assert!(!persisted.pending_memory_restore);
    let checkpoint_dir = box_impl.layout.checkpoint_dir();
    assert!(!checkpoint_dir.exists());
    assert!(
        !checkpoint_dir
            .join(crate::litebox::checkpoint::CLAIMED)
            .exists()
    );
}

#[tokio::test]
async fn running_restore_with_confirmed_identity_rejects_non_force_and_allows_force_remove() {
    let (box_impl, checkpoint, _home) = staged_box(BoxStatus::Running);
    let mut child = stage_paused_restore_with_live_child(&box_impl, &checkpoint);
    let pid = child.id().unwrap();
    {
        let mut state = box_impl.state.write();
        state.set_status(BoxStatus::Running);
        box_impl
            .runtime
            .box_manager
            .save_box(box_impl.id(), &state)
            .expect("persist running state");
    }
    assert!(matches!(
        crate::litebox::checkpoint::RestoreOwner::read(box_impl.layout.root()).unwrap(),
        crate::litebox::checkpoint::RestoreOwner::Live(owner) if owner.pid == pid
    ));
    let lock_id = box_impl.state.read().lock_id.expect("lock_id");
    box_impl
        .runtime
        .disk_lock_manager
        .allocate_and_retrieve(lock_id)
        .expect("allocate disk lock");

    let non_force_err = box_impl
        .runtime
        .remove_box_locked(box_impl.id(), false)
        .expect_err("non-force remove must reject active Running restore VM");
    assert!(
        matches!(non_force_err, crate::BoxliteError::InvalidState(_)),
        "{non_force_err:?}"
    );
    assert!(child.try_wait().expect("try_wait").is_none());

    let started = std::time::Instant::now();
    box_impl
        .runtime
        .remove_box_locked(box_impl.id(), true)
        .expect("force remove confirmed Running restore VM");

    assert_child_terminated_promptly(&mut child, pid, started).await;
    assert!(
        box_impl
            .runtime
            .box_manager
            .box_by_id(box_impl.id())
            .unwrap()
            .is_none()
    );
    assert!(!box_impl.layout.root().exists());
}

#[tokio::test]
async fn paused_restore_with_exited_shim_allows_force_remove_db() {
    let (box_impl, checkpoint, _home) = staged_box(BoxStatus::Paused);
    let mut child = stage_paused_restore_with_live_child(&box_impl, &checkpoint);
    let _ = child.kill().await;
    let _ = child.wait().await;
    assert_eq!(
        crate::litebox::checkpoint::RestoreOwner::read(box_impl.layout.root()).unwrap(),
        crate::litebox::checkpoint::RestoreOwner::Exited
    );
    let lock_id = box_impl.state.read().lock_id.expect("lock_id");
    box_impl
        .runtime
        .disk_lock_manager
        .allocate_and_retrieve(lock_id)
        .expect("allocate disk lock");

    let non_force_err = box_impl
        .runtime
        .remove_box_locked(box_impl.id(), false)
        .expect_err("non-force remove must reject Paused box");
    assert!(
        matches!(non_force_err, crate::BoxliteError::InvalidState(_)),
        "{non_force_err:?}"
    );

    box_impl
        .runtime
        .remove_box_locked(box_impl.id(), true)
        .expect("force remove Paused restore box with exited shim");

    assert!(
        box_impl
            .runtime
            .box_manager
            .box_by_id(box_impl.id())
            .unwrap()
            .is_none()
    );
    assert!(!box_impl.layout.root().exists());
}

#[tokio::test]
async fn ensure_disk_mutable_allows_committed_running_restore_and_rejects_other_checkpoint_states()
{
    let (box_impl, checkpoint, _home) = staged_box(BoxStatus::Running);
    let mut child = stage_paused_restore_with_live_child(&box_impl, &checkpoint);
    let pid = child.id().unwrap();
    {
        let mut state = box_impl.state.write();
        state.set_status(BoxStatus::Running);
        state.set_pid(Some(pid));
        state.pending_memory_restore = false;
    }

    box_impl
        .ensure_disk_mutable()
        .expect("committed Running restore box must allow online disk operations");

    {
        let mut state = box_impl.state.write();
        state.pending_memory_restore = true;
    }
    assert!(matches!(
        box_impl.ensure_disk_mutable(),
        Err(crate::BoxliteError::InvalidState(_))
    ));

    {
        let mut state = box_impl.state.write();
        state.pending_memory_restore = false;
        state.set_status(BoxStatus::Paused);
    }
    assert!(matches!(
        box_impl.ensure_disk_mutable(),
        Err(crate::BoxliteError::InvalidState(_))
    ));

    {
        let mut state = box_impl.state.write();
        state.set_status(BoxStatus::Running);
        state.set_pid(Some(pid.saturating_add(1)));
    }
    assert!(matches!(
        box_impl.ensure_disk_mutable(),
        Err(crate::BoxliteError::InvalidState(_))
    ));

    {
        let mut state = box_impl.state.write();
        state.set_pid(Some(pid));
    }
    let _ = child.kill().await;
    let _ = child.wait().await;
    assert_eq!(
        crate::litebox::checkpoint::RestoreOwner::read(box_impl.layout.root()).unwrap(),
        crate::litebox::checkpoint::RestoreOwner::Exited
    );
    assert!(matches!(
        box_impl.ensure_disk_mutable(),
        Err(crate::BoxliteError::InvalidState(_))
    ));
}
