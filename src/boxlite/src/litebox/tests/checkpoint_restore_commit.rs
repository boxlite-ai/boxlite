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
        box_impl.init_live_state(true, true).await,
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
async fn commit_built_box_stops_non_detached_checkpoint_restore_when_shutdown_cancelled() {
    let (box_impl, mut built, stop_calls, _temp_dir) = super::tests::commit_test_box(
        BoxStatus::Configured,
        false,
        false,
        GuestSession::new(boxlite_shared::BoxTransport::tcp(1)),
    );
    // Simulate a checkpoint restore build: GuestInitTask was skipped (container_started=false),
    // while restoring_checkpoint=true and vmstate.krun is staged in checkpoint/.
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
        "aborted restore commit must not run finish_checkpoint_restore and delete vmstate.krun"
    );
}
