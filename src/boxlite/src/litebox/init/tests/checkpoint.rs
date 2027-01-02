use super::*;

#[path = "checkpoint_intermediate.rs"]
mod intermediate;

use crate::BoxIDMint;
use crate::litebox::archive::{GUEST_ROOTFS_FILENAME, MEMORY_FILENAME, STATE_FILENAME};
use crate::litebox::config::ContainerRuntimeConfig;
use crate::pipeline::ExecutionMode;
use crate::runtime::layout::BoxFilesystemLayout;
use crate::runtime::options::{BoxOptions, BoxliteOptions};
use crate::runtime::types::ContainerID;
use crate::vmm::CheckpointFiles;
use std::fs;

struct ReapOnDrop(Option<std::process::Child>);
impl Drop for ReapOnDrop {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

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

fn setup_restore_box(
    runtime: &SharedRuntimeImpl,
    engine_kind: crate::vmm::VmmKind,
) -> (BoxConfig, BoxFilesystemLayout) {
    let id = BoxIDMint::mint();
    let layout = runtime.layout.box_layout(id.as_str(), false).unwrap();
    let box_home = layout.root().to_path_buf();
    let checkpoint_dir = layout.checkpoint_dir();
    let disks_dir = box_home.join("disks");
    fs::create_dir_all(&checkpoint_dir).unwrap();
    fs::create_dir_all(&disks_dir).unwrap();
    fs::write(checkpoint_dir.join(STATE_FILENAME), b"state-bytes").unwrap();
    fs::write(checkpoint_dir.join(MEMORY_FILENAME), b"memory-bytes").unwrap();
    fs::write(checkpoint_dir.join(GUEST_ROOTFS_FILENAME), b"rootfs-bytes").unwrap();
    let _ = crate::disk::Qcow2Helper::create_disk(&layout.disk_path(), true)
        .unwrap()
        .leak();

    let config = BoxConfig {
        id: id.clone(),
        name: None,
        created_at: chrono::Utc::now(),
        container: ContainerRuntimeConfig {
            id: ContainerID::new(),
        },
        options: BoxOptions::default(),
        engine_kind,
        box_home,
    };
    let mut state = BoxState::new();
    state.pending_memory_restore = true;
    state.rootfs_initialized = Some(true);
    state.set_lock_id(runtime.lock_manager.allocate().unwrap());
    runtime.box_manager.add_box(&config, &state).unwrap();
    (config, layout)
}

#[tokio::test]
async fn managed_bridge_direct_checkpoint_keeps_the_memory_restore_path() {
    let home = tempfile::tempdir().unwrap();
    let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().join("runtime"),
        ..Default::default()
    })
    .unwrap();
    let (config, layout) = setup_restore_box(&runtime, crate::vmm::VmmKind::Native);
    let mut ctx = InitPipelineContext::new(config, runtime, false, false, None);
    ctx.layout = Some(layout);
    ctx.checkpoint_restore = true;
    ctx.proxy_boot = Some(Box::new(ProxyBoot {
        launch: crate::vmm::shim_launch::Launch::Direct {},
        organization: String::new(),
        runner: String::new(),
        previous: None,
    }));
    let mut prepared = ColdStart::prepare(ctx).await.unwrap().into_context();
    prepared.guard.disarm();
    assert!(prepared.checkpoint_restore);
    assert!(prepared.proxy_boot.is_none() && prepared.proxy_pin.is_none());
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
    fs::create_dir(&disks).unwrap();
    let disk_path = disks.join(crate::disk::constants::filenames::CONTAINER_DISK);
    fs::write(&disk_path, b"created before GuestInit").unwrap();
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
fn checkpoint_failed_stop_keeps_all_files_and_blocks_retry() {
    failed_restore(true);
}

fn failed_restore(stop_fails: bool) {
    let home = tempfile::tempdir().unwrap();
    let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().join("runtime"),
        ..Default::default()
    })
    .unwrap();
    let (config, layout) = setup_restore_box(&runtime, crate::vmm::VmmKind::Native);
    let id = config.id.clone();
    let checkpoint_dir = layout.checkpoint_dir();
    let disks_dir = layout.root().join("disks");

    let (shim, vm) =
        crate::vmm::controller::stand_in_shim(&layout, &id, crate::vmm::VmmKind::Native);
    let mut shim = ReapOnDrop(Some(shim));
    if stop_fails {
        // Removing shim.pid makes VmHandle::rollback_start fail identity
        // verification without killing the still-running process.
        fs::remove_file(layout.pid_file_path()).unwrap();
    }
    {
        let mut guard = super::types::CleanupGuard::new(Arc::clone(&runtime), id.clone());
        guard.set_layout(layout.clone());
        guard.set_vm(vm);
        guard.mark_checkpoint_restore_spawned();
        guard.set_last_error(&BoxliteError::Internal("port 8080 conflict".into()));
    }

    let shim_alive = matches!(shim.0.as_mut().unwrap().try_wait(), Ok(None));
    assert_eq!(
        shim_alive, stop_fails,
        "rollback must stop the shim on confirmed stop and leave it alone when unconfirmed"
    );
    if stop_fails {
        assert!(checkpoint_dir.join(STATE_FILENAME).is_file());
        assert!(checkpoint_dir.join(MEMORY_FILENAME).is_file());
        assert!(checkpoint_dir.join(GUEST_ROOTFS_FILENAME).is_file());
        let after = runtime.box_manager.update_box(&id).unwrap();
        assert!(!after.pending_memory_restore);
        assert_eq!(after.status, BoxStatus::Paused);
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
    assert!(
        !layout.pid_file_path().exists(),
        "shim.pid must be deleted after confirmed stopped restore failure"
    );
    let (_, failed_state) = runtime.box_manager.box_by_id(&id).unwrap().unwrap();
    assert_eq!(failed_state.status, BoxStatus::Failed);
    assert_eq!(failed_state.pid, None);
    assert!(!failed_state.pending_memory_restore);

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
        "retry must cold boot rather than replaying stale checkpoint state"
    );
}

#[test]
fn checkpoint_before_write_db_failure_preserves_pending_and_artifacts() {
    let home = tempfile::tempdir().unwrap();
    let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().join("runtime"),
        ..Default::default()
    })
    .unwrap();
    let (config, layout) = setup_restore_box(&runtime, crate::vmm::VmmKind::Native);
    let id = config.id.clone();

    // Force consume_memory_restore to fail by pre-populating pid on the DB row.
    let mut blocked = runtime.box_manager.update_box(&id).unwrap();
    blocked.set_pid(Some(999));
    runtime.box_manager.save_box(&id, &blocked).unwrap();

    let (shim, _vm) =
        crate::vmm::controller::stand_in_shim(&layout, &id, crate::vmm::VmmKind::Native);
    let pid = shim.id();
    let mut shim = ReapOnDrop(Some(shim));

    let mut guard = super::types::CleanupGuard::new(Arc::clone(&runtime), id.clone());
    guard.set_layout(layout.clone());
    let err = tasks::deliver_restore_permit(&runtime, &id, &layout, pid, &mut guard)
        .expect_err("BeforeWrite must reject when DB latch cannot be consumed");
    assert!(matches!(err, BoxliteError::InvalidState(_)));
    guard.set_last_error(&err);
    drop(guard);

    // Simulate ChildGuard killing the unconfigured shim.
    if let Some(mut child) = shim.0.take() {
        let _ = child.kill();
        let _ = child.wait();
    }

    let after = runtime.box_manager.update_box(&id).unwrap();
    assert_eq!(after.status, BoxStatus::Failed);
    assert_eq!(after.pid, None);
    assert!(
        after.pending_memory_restore,
        "BeforeWrite failure must leave pending_memory_restore=true for retry"
    );
    let dir = layout.checkpoint_dir();
    assert!(dir.join(STATE_FILENAME).is_file());
    assert!(dir.join(MEMORY_FILENAME).is_file());
    assert!(dir.join(GUEST_ROOTFS_FILENAME).is_file());
}

#[test]
fn checkpoint_after_before_write_stdin_failure_cleans_artifacts_and_marks_failed() {
    let home = tempfile::tempdir().unwrap();
    let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().join("runtime"),
        ..Default::default()
    })
    .unwrap();
    let (config, layout) = setup_restore_box(&runtime, crate::vmm::VmmKind::Native);
    let id = config.id.clone();

    let (shim, _vm) =
        crate::vmm::controller::stand_in_shim(&layout, &id, crate::vmm::VmmKind::Native);
    let pid = shim.id();
    let mut shim = ReapOnDrop(Some(shim));

    let mut guard = super::types::CleanupGuard::new(Arc::clone(&runtime), id.clone());
    guard.set_layout(layout.clone());
    tasks::deliver_restore_permit(&runtime, &id, &layout, pid, &mut guard).unwrap();

    // DB latch is now consumed immediately before stdin.write_all.
    let mid = runtime.box_manager.update_box(&id).unwrap();
    assert!(!mid.pending_memory_restore);
    assert_eq!(mid.pid, Some(pid));
    assert_eq!(mid.status, BoxStatus::Configured);

    // Simulate stdin.write_all failure: ChildGuard kills and reaps the child
    // while guard.vm remains None.
    let mut child = shim.0.take().unwrap();
    let _ = child.kill();
    let _ = child.wait();
    guard.set_last_error(&BoxliteError::Engine("stdin write failed".into()));
    drop(guard);

    let after = runtime.box_manager.update_box(&id).unwrap();
    assert_eq!(after.status, BoxStatus::Failed);
    assert_eq!(after.pid, None);
    assert!(!after.pending_memory_restore);
    assert!(!layout.checkpoint_dir().exists());
    assert!(!layout.pid_file_path().exists());
}

#[test]
fn deliver_restore_permit_rejects_missing_or_mismatched_shim_pid_and_keeps_latch() {
    let home = tempfile::tempdir().unwrap();
    let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().join("runtime"),
        ..Default::default()
    })
    .unwrap();
    let (config, layout) = setup_restore_box(&runtime, crate::vmm::VmmKind::Native);
    let id = config.id.clone();

    let (shim, _vm) =
        crate::vmm::controller::stand_in_shim(&layout, &id, crate::vmm::VmmKind::Native);
    let pid = shim.id();
    let _shim = ReapOnDrop(Some(shim));

    // Mismatched PID must fail without consuming pending_memory_restore.
    let mut guard = super::types::CleanupGuard::new(Arc::clone(&runtime), id.clone());
    guard.set_layout(layout.clone());
    let err = tasks::deliver_restore_permit(&runtime, &id, &layout, pid + 1, &mut guard)
        .expect_err("mismatched PID must be rejected");
    assert!(err.to_string().contains("mismatch"), "{err}");
    guard.disarm();
    assert!(
        runtime
            .box_manager
            .update_box(&id)
            .unwrap()
            .pending_memory_restore,
        "mismatch must preserve pending_memory_restore=true"
    );

    // Missing shim.pid file must fail without consuming pending_memory_restore.
    fs::remove_file(layout.pid_file_path()).unwrap();
    let mut guard = super::types::CleanupGuard::new(Arc::clone(&runtime), id.clone());
    guard.set_layout(layout.clone());
    let err = tasks::deliver_restore_permit(&runtime, &id, &layout, pid, &mut guard)
        .expect_err("missing shim.pid must be rejected");
    assert!(err.to_string().contains("pid file"), "{err}");
    guard.disarm();
    assert!(
        runtime
            .box_manager
            .update_box(&id)
            .unwrap()
            .pending_memory_restore,
        "missing shim.pid must preserve pending_memory_restore=true"
    );
}

#[tokio::test]
async fn checkpoint_vmm_spawn_build_config_rejects_symlink_or_backed_disk() {
    let home = tempfile::tempdir().unwrap();
    let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().join("runtime"),
        ..Default::default()
    })
    .unwrap();
    let (config, layout) = setup_restore_box(&runtime, crate::vmm::VmmKind::Native);
    let box_id = config.id.clone();
    layout.prepare().unwrap();
    let mut ctx = InitPipelineContext::new(config, runtime.clone(), false, false, None);
    ctx.layout = Some(layout.clone());
    ctx.checkpoint_restore = true;

    // Symlinked disks/ directory pointing to a valid standalone disk must be rejected.
    let real_disks = home.path().join("real-disks");
    fs::rename(layout.disks_dir(), &real_disks).unwrap();
    std::os::unix::fs::symlink(&real_disks, layout.disks_dir()).unwrap();
    assert!(VmmSpawnTask::build_spec_for_test(&ctx).await.is_err());
    fs::remove_file(layout.disks_dir()).unwrap();
    fs::rename(&real_disks, layout.disks_dir()).unwrap();

    // Symlinked checkpoint/ directory pointing to valid files must be rejected.
    let real_ckpt = home.path().join("real-ckpt");
    fs::rename(layout.checkpoint_dir(), &real_ckpt).unwrap();
    std::os::unix::fs::symlink(&real_ckpt, layout.checkpoint_dir()).unwrap();
    assert!(VmmSpawnTask::build_spec_for_test(&ctx).await.is_err());
    fs::remove_file(layout.checkpoint_dir()).unwrap();
    fs::rename(&real_ckpt, layout.checkpoint_dir()).unwrap();

    // Symlinked disk.qcow2 must be rejected.
    let real_vda = home.path().join("real-vda.qcow2");
    fs::rename(layout.disk_path(), &real_vda).unwrap();
    std::os::unix::fs::symlink(&real_vda, layout.disk_path()).unwrap();
    assert!(VmmSpawnTask::build_spec_for_test(&ctx).await.is_err());
    fs::remove_file(layout.disk_path()).unwrap();

    // Truncated 20-byte pseudo-QCOW2 with valid magic and zero backing fields must be rejected.
    let mut short_hdr = [0u8; 20];
    short_hdr[0..4].copy_from_slice(&0x5146_49fbu32.to_be_bytes());
    fs::write(layout.disk_path(), short_hdr).unwrap();
    let err = VmmSpawnTask::build_spec_for_test(&ctx)
        .await
        .expect_err("truncated QCOW2 header must be rejected");
    assert!(err.to_string().contains("truncated"), "{err}");

    // QCOW2 v3 with external data file flag (QCOW2_INCOMPAT_DATA_FILE = 1 << 2) must be rejected.
    let mut ext_data_hdr = [0u8; 104];
    ext_data_hdr[0..4].copy_from_slice(&0x5146_49fbu32.to_be_bytes());
    ext_data_hdr[4..8].copy_from_slice(&3u32.to_be_bytes());
    ext_data_hdr[20..24].copy_from_slice(&16u32.to_be_bytes());
    ext_data_hdr[24..32].copy_from_slice(&(1024u64 * 1024).to_be_bytes());
    ext_data_hdr[72..80].copy_from_slice(&(1u64 << 2).to_be_bytes());
    ext_data_hdr[100..104].copy_from_slice(&104u32.to_be_bytes());
    fs::write(layout.disk_path(), ext_data_hdr).unwrap();
    let err = VmmSpawnTask::build_spec_for_test(&ctx)
        .await
        .expect_err("QCOW2 v3 external data file must be rejected");
    assert!(err.to_string().contains("external data file"), "{err}");
    fs::remove_file(layout.disk_path()).unwrap();

    // Formal restore disk with backing reference must be rejected.
    let base_path = runtime.layout.bases_dir().join("unexpected-base.ext4");
    fs::create_dir_all(base_path.parent().unwrap()).unwrap();
    fs::write(&base_path, vec![0u8; 65536]).unwrap();
    let _ = crate::disk::Qcow2Helper::create_cow_child_disk(
        &base_path,
        crate::disk::BackingFormat::Raw,
        &layout.disk_path(),
        65536,
    )
    .unwrap()
    .leak();
    let err = VmmSpawnTask::build_spec_for_test(&ctx)
        .await
        .expect_err("backed vda must be rejected on formal restore");
    assert!(err.to_string().contains("standalone"), "{err}");

    assert!(
        runtime
            .box_manager
            .update_box(&box_id)
            .unwrap()
            .pending_memory_restore,
        "build_config rejections must preserve pending_memory_restore=true"
    );
}

#[tokio::test]
async fn checkpoint_vmm_spawn_build_config_passes_dual_files_without_receipt_or_hashing() {
    let home = tempfile::tempdir().unwrap();
    let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().join("runtime"),
        ..Default::default()
    })
    .unwrap();
    let (config, layout) = setup_restore_box(&runtime, crate::vmm::VmmKind::Native);
    let checkpoint_dir = layout.checkpoint_dir();
    layout.prepare().unwrap();

    let mut ctx = InitPipelineContext::new(config, runtime, false, false, None);
    ctx.layout = Some(layout.clone());
    ctx.checkpoint_restore = true;

    // Deliberately arbitrary bytes with no manifest or receipt files.
    let spec = VmmSpawnTask::build_spec_for_test(&ctx)
        .await
        .expect("build_config must pass dual CheckpointFiles without receipts or hashing");
    let expected = CheckpointFiles::in_dir(&checkpoint_dir);
    assert_eq!(spec.checkpoint_restore, Some(expected));

    let entries: Vec<String> = fs::read_dir(&checkpoint_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(!entries.iter().any(|name| name.starts_with("restore.")));

    // Symlinked memory file must be rejected.
    let outside = home.path().join("outside-memory");
    fs::write(&outside, b"bad").unwrap();
    fs::remove_file(checkpoint_dir.join(MEMORY_FILENAME)).unwrap();
    std::os::unix::fs::symlink(&outside, checkpoint_dir.join(MEMORY_FILENAME)).unwrap();
    let err = VmmSpawnTask::build_spec_for_test(&ctx)
        .await
        .expect_err("symlinked checkpoint memory must be rejected");
    assert!(matches!(err, BoxliteError::Storage(_)));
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
    restored.pending_memory_restore_guest_rootfs = Some(false);
    let json = serde_json::to_string(&restored).unwrap();
    assert!(json.contains("\"pending_memory_restore\":true"));
    assert!(json.contains("\"pending_memory_restore_guest_rootfs\":false"));
    let decoded: BoxState = serde_json::from_str(&json).unwrap();
    assert!(decoded.pending_memory_restore);
    assert_eq!(decoded.pending_memory_restore_guest_rootfs, Some(false));

    restored.pending_memory_restore_guest_rootfs = Some(true);
    let json = serde_json::to_string(&restored).unwrap();
    assert!(json.contains("\"pending_memory_restore_guest_rootfs\":true"));
    let decoded: BoxState = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded.pending_memory_restore_guest_rootfs, Some(true));

    assert!(
        !serde_json::to_string(&BoxState::new())
            .unwrap()
            .contains("pending_memory_restore_guest_rootfs")
    );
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

#[test]
fn checkpoint_prepare_context_rejects_unresolved_live_shim_without_mutating_state() {
    let home = tempfile::tempdir().unwrap();
    let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().join("runtime"),
        ..Default::default()
    })
    .unwrap();
    let (config, layout) = setup_restore_box(&runtime, crate::vmm::VmmKind::Native);
    let id = config.id.clone();

    let (shim, _vm) =
        crate::vmm::controller::stand_in_shim(&layout, &id, crate::vmm::VmmKind::Native);
    let _shim = ReapOnDrop(Some(shim));
    let before = runtime.box_manager.update_box(&id).unwrap();

    let builder = BoxBuilder::new(runtime.clone(), config, before.clone(), None).unwrap();
    let err = builder
        .prepare_context()
        .err()
        .expect("live shim on non-Running box must be rejected");
    assert!(matches!(err, BoxliteError::InvalidState(_)));

    let after = runtime.box_manager.update_box(&id).unwrap();
    assert_eq!((after.status, after.pid), (before.status, before.pid));
    assert!(after.pending_memory_restore);
}

#[test]
fn configured_box_reuses_disk_only_when_rootfs_initialized_is_explicitly_true() {
    let mut initialized = BoxState::new();
    initialized.status = BoxStatus::Configured;
    initialized.rootfs_initialized = Some(true);
    assert_eq!(
        BoxBuilder::resolve_init_flags(&initialized, true),
        (true, false, false)
    );
    assert_eq!(
        BoxBuilder::resolve_init_flags(&initialized, false),
        (false, false, false)
    );

    let mut uninitialized = BoxState::new();
    uninitialized.status = BoxStatus::Configured;
    uninitialized.rootfs_initialized = Some(false);
    assert_eq!(
        BoxBuilder::resolve_init_flags(&uninitialized, true),
        (false, false, false)
    );

    let mut legacy = BoxState::new();
    legacy.status = BoxStatus::Configured;
    legacy.rootfs_initialized = None;
    assert_eq!(
        BoxBuilder::resolve_init_flags(&legacy, true),
        (false, false, false)
    );

    let mut restoring = BoxState::new();
    restoring.status = BoxStatus::Configured;
    restoring.rootfs_initialized = Some(true);
    restoring.pending_memory_restore = true;
    assert_eq!(
        BoxBuilder::resolve_init_flags(&restoring, true),
        (false, false, true)
    );

    for status in [BoxStatus::Configured, BoxStatus::Stopped, BoxStatus::Failed] {
        let mut app_restoring = BoxState::new();
        app_restoring.status = status;
        app_restoring.started_at = None;
        app_restoring.rootfs_initialized = Some(true);
        app_restoring.pending_app_restore = true;
        assert_eq!(
            BoxBuilder::resolve_init_flags(&app_restoring, true),
            (false, false, false),
            "uncommitted app restore in {status} must not reuse disk"
        );
    }

    // Also verify prepare_context checks disk existence for Configured + Some(true).
    let home = tempfile::tempdir().unwrap();
    let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().join("runtime"),
        ..Default::default()
    })
    .unwrap();
    let id = BoxIDMint::mint();
    let layout = runtime.layout.box_layout(id.as_str(), false).unwrap();
    fs::create_dir_all(layout.disk_path().parent().unwrap()).unwrap();
    fs::write(layout.disk_path(), b"published cow disk").unwrap();
    let config = BoxConfig {
        id: id.clone(),
        name: None,
        created_at: chrono::Utc::now(),
        container: ContainerRuntimeConfig {
            id: ContainerID::new(),
        },
        options: BoxOptions::default(),
        engine_kind: crate::vmm::VmmKind::Libkrun,
        box_home: layout.root().to_path_buf(),
    };
    let mut state = BoxState::new();
    state.status = BoxStatus::Configured;
    state.rootfs_initialized = Some(true);
    runtime.box_manager.add_box(&config, &state).unwrap();

    let (_, ctx) = BoxBuilder::new(runtime, config, state, None)
        .unwrap()
        .prepare_context()
        .unwrap();
    assert!(ctx.reuse_rootfs);
}

#[test]
fn failed_box_prepare_context_rejects_unverified_live_pid_without_shim_pid_file() {
    let home = tempfile::tempdir().unwrap();
    let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().join("runtime"),
        ..Default::default()
    })
    .unwrap();
    let id = BoxIDMint::mint();
    let layout = runtime.layout.box_layout(id.as_str(), false).unwrap();
    fs::create_dir_all(layout.root()).unwrap();
    let (shim, _vm) =
        crate::vmm::controller::stand_in_shim(&layout, &id, crate::vmm::VmmKind::Native);
    let live_pid = shim.id();
    let _shim = ReapOnDrop(Some(shim));
    fs::remove_file(layout.pid_file_path()).unwrap();

    let config = BoxConfig {
        id: id.clone(),
        name: None,
        created_at: chrono::Utc::now(),
        container: ContainerRuntimeConfig {
            id: ContainerID::new(),
        },
        options: BoxOptions::default(),
        engine_kind: crate::vmm::VmmKind::Native,
        box_home: layout.root().to_path_buf(),
    };
    let mut state = BoxState::new();
    state.mark_failed("prior unverified failure");
    state.set_pid(Some(live_pid));
    runtime.box_manager.add_box(&config, &state).unwrap();

    let err = BoxBuilder::new(runtime.clone(), config, state.clone(), None)
        .unwrap()
        .prepare_context()
        .err()
        .expect("Failed box with live state.pid and missing shim.pid must be rejected");
    assert!(
        matches!(&err, BoxliteError::InvalidState(msg) if msg == "unresolved checkpoint restore: live or unverified shim exists"),
        "unexpected error: {err:?}"
    );

    let after = runtime.box_manager.update_box(&id).unwrap();
    assert_eq!((after.status, after.pid), (state.status, state.pid));
}

#[tokio::test]
async fn checkpoint_vmm_spawn_rejects_secrets_before_ca_or_latch() {
    use crate::pipeline::PipelineTask;
    use crate::runtime::options::Secret;
    use std::collections::BTreeMap;

    let home = tempfile::tempdir().unwrap();
    let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().join("runtime"),
        ..Default::default()
    })
    .unwrap();
    let (mut config, layout) = setup_restore_box(&runtime, crate::vmm::VmmKind::Native);
    config.options.secrets.push(Secret {
        name: "api_key".into(),
        hosts: vec!["api.example.com".into()],
        placeholder: "<BOXLITE_SECRET:api_key>".into(),
        value: "sk-test".into(),
        headers: Some(BTreeMap::from([(
            "Authorization".into(),
            "Bearer {value}".into(),
        )])),
    });
    let id = config.id.clone();

    let mut ctx = InitPipelineContext::new(config, runtime.clone(), false, false, None);
    ctx.layout = Some(layout.clone());
    ctx.checkpoint_restore = true;
    ctx.guard.disarm();
    let ctx = Arc::new(tokio::sync::Mutex::new(ctx));

    let err = Box::new(VmmSpawnTask)
        .run(ctx)
        .await
        .expect_err("checkpoint restore with secrets must be rejected");
    assert!(
        matches!(&err, BoxliteError::Unsupported(msg) if msg == "full memory checkpoint restore is not supported for boxes with secrets"),
        "unexpected error: {err:?}"
    );
    assert!(!layout.ca_dir().join("cert.pem").exists());
    assert!(!layout.ca_dir().join("key.pem").exists());

    let after = runtime.box_manager.update_box(&id).unwrap();
    assert!(
        after.pending_memory_restore,
        "rejecting secrets before launch must not consume pending_memory_restore"
    );
    assert_eq!(after.pid, None);
}

#[tokio::test]
async fn checkpoint_restore_rejects_mismatched_guest_rootfs_without_consuming_latch() {
    use crate::pipeline::PipelineTask;
    // Case 1: Disk-backed restore (Some(true)) missing checkpoint/guest-rootfs.ext4.
    let home = tempfile::tempdir().unwrap();
    let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().join("runtime"),
        ..Default::default()
    })
    .unwrap();
    let (config, layout) = setup_restore_box(&runtime, crate::vmm::VmmKind::Native);
    let id = config.id.clone();
    let mut state = runtime.box_manager.update_box(&id).unwrap();
    state.pending_memory_restore_guest_rootfs = Some(true);
    runtime.box_manager.save_box(&id, &state).unwrap();
    fs::remove_file(layout.checkpoint_dir().join(GUEST_ROOTFS_FILENAME)).unwrap();

    let mut ctx = InitPipelineContext::new(config, runtime.clone(), false, false, None);
    ctx.layout = Some(layout.clone());
    ctx.checkpoint_restore = true;
    ctx.checkpoint_restore_guest_rootfs = Some(true);
    ctx.guard.disarm();
    let err = Box::new(VmmSpawnTask)
        .run(Arc::new(tokio::sync::Mutex::new(ctx)))
        .await
        .expect_err("missing expected guest-rootfs.ext4 must fail before consuming restore latch");
    assert!(
        matches!(&err, BoxliteError::Storage(msg) if msg.contains("Checkpoint guest rootfs not found")),
        "{err:?}"
    );
    let after = runtime.box_manager.update_box(&id).unwrap();
    assert!(after.pending_memory_restore);
    assert_eq!(after.pending_memory_restore_guest_rootfs, Some(true));
    assert_eq!(after.pid, None);

    // Case 2: Diskless restore (Some(false)) with unexpected checkpoint/guest-rootfs.ext4.
    let (config2, layout2) = setup_restore_box(&runtime, crate::vmm::VmmKind::Native);
    let id2 = config2.id.clone();
    let mut state2 = runtime.box_manager.update_box(&id2).unwrap();
    state2.pending_memory_restore_guest_rootfs = Some(false);
    runtime.box_manager.save_box(&id2, &state2).unwrap();

    let mut ctx2 = InitPipelineContext::new(config2, runtime.clone(), false, false, None);
    ctx2.layout = Some(layout2.clone());
    ctx2.checkpoint_restore = true;
    ctx2.checkpoint_restore_guest_rootfs = Some(false);
    ctx2.guard.disarm();
    let err2 = Box::new(VmmSpawnTask)
        .run(Arc::new(tokio::sync::Mutex::new(ctx2)))
        .await
        .expect_err("unexpected guest-rootfs.ext4 must fail before consuming restore latch");
    assert!(matches!(err2, BoxliteError::InvalidState(_)), "{err2:?}");
    let after2 = runtime.box_manager.update_box(&id2).unwrap();
    assert!(after2.pending_memory_restore);
    assert_eq!(after2.pending_memory_restore_guest_rootfs, Some(false));
    assert_eq!(after2.pid, None);
}
