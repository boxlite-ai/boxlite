use crate::disk::Qcow2Helper;
use crate::litebox::archive::{GUEST_ROOTFS_FILENAME, MEMORY_FILENAME, STATE_FILENAME};
use crate::litebox::box_impl::BoxImpl;
use crate::litebox::checkpoint::LaunchDisks;
use crate::litebox::init::tasks::deliver_restore_permit;
use crate::litebox::init::types::CleanupGuard;
use crate::runtime::options::{BoxOptions, BoxliteOptions, ExportOptions, RootfsSpec};
use crate::runtime::rt_impl::{RuntimeImpl, SharedRuntimeImpl};
use crate::runtime::types::{BoxStatus, ContainerID};
use boxlite_shared::errors::BoxliteError;
use std::fs;
use std::path::Path;

fn open(home: &Path) -> SharedRuntimeImpl {
    RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.to_path_buf(),
        ..Default::default()
    })
    .unwrap()
}

async fn fixture(runtime: &SharedRuntimeImpl, restore: bool) -> BoxImpl {
    let staging = tempfile::tempdir_in(runtime.layout.temp_dir()).unwrap();
    let options = BoxOptions {
        rootfs: RootfsSpec::Image("alpine:latest".into()),
        detach: true,
        auto_delete: Some(0),
        ..Default::default()
    };
    let handle = runtime
        .provision_box_with_restore(
            staging.path().to_owned(),
            None,
            options,
            None,
            None,
            None,
            restore.then(ContainerID::new),
            None,
            restore.then_some(true),
            None,
        )
        .await
        .unwrap();
    let (config, mut state) = runtime.box_manager.box_by_id(handle.id()).unwrap().unwrap();
    state.rootfs_initialized = Some(true);
    runtime.box_manager.save_box(handle.id(), &state).unwrap();
    let bx = BoxImpl::new(
        config,
        state,
        runtime.clone(),
        runtime.shutdown_token.child_token(),
    );
    fs::create_dir_all(bx.layout.disks_dir()).unwrap();
    let _ = Qcow2Helper::create_disk(&bx.layout.disk_path(), true)
        .unwrap()
        .leak();
    if restore {
        let dir = bx.layout.checkpoint_dir();
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(STATE_FILENAME), b"state").unwrap();
        fs::write(dir.join(MEMORY_FILENAME), b"memory").unwrap();
        fs::write(dir.join(GUEST_ROOTFS_FILENAME), b"guest").unwrap();
    }
    bx
}

fn deliver(bx: &BoxImpl) -> (std::process::Child, crate::vmm::VmHandle) {
    let (child, vm) =
        crate::vmm::controller::stand_in_shim(&bx.layout, bx.id(), bx.config.engine_kind);
    let pid = child.id();
    let guest = bx.layout.checkpoint_dir().join(GUEST_ROOTFS_FILENAME);
    let disks = LaunchDisks::open(&bx.layout, &bx.runtime.layout.bases_dir(), &guest).unwrap();
    let mut guard = CleanupGuard::new(bx.runtime.clone(), bx.id().clone());
    guard.set_layout(bx.layout.clone());
    deliver_restore_permit(&bx.runtime, bx.id(), &bx.layout, disks, pid, &mut guard).unwrap();
    guard.disarm();
    (child, vm)
}

#[tokio::test]
async fn checkpoint_reopen_live_delivery_before_running_commit() {
    let home = tempfile::tempdir().unwrap();
    let runtime = open(home.path());
    let other = fixture(&runtime, false).await.id().clone();
    let bx = fixture(&runtime, true).await;
    let id = bx.id().clone();
    let dir = bx.layout.checkpoint_dir();
    let pid_file = bx.layout.pid_file_path();
    let (mut child, _vm) = deliver(&bx);
    let child_pid = child.id();
    drop((bx, runtime));
    assert!(
        matches!(child.try_wait(), Ok(None)),
        "Drop/shutdown_sync_inner must leave Configured uncommitted checkpoint shim for reopen recovery"
    );

    let reopened = open(home.path());
    assert_eq!(
        reopened.box_manager.update_box(&other).unwrap().status,
        BoxStatus::Stopped
    );
    let state = reopened.box_manager.update_box(&id).unwrap();
    assert_eq!(state.status, BoxStatus::Stopped);
    assert_eq!(state.pid, None);
    assert!(!state.pending_memory_restore);
    assert!(!dir.exists());
    assert!(!pid_file.exists());
    assert!(
        !crate::util::is_process_alive(child_pid),
        "reopen recovery must stop live uncommitted checkpoint shim"
    );
    let wait = child.try_wait();
    assert!(
        matches!(&wait, Ok(Some(_)))
            || matches!(&wait, Err(e) if e.raw_os_error() == Some(libc::ECHILD)),
        "live uncommitted checkpoint shim must already be exited or reaped without test kill(): {wait:?}"
    );
}

#[tokio::test]
async fn checkpoint_failed_stop_cannot_publish_offline_disk_export() {
    let home = tempfile::tempdir().unwrap();
    let runtime = open(home.path());
    let ordinary = fixture(&runtime, false).await;
    let control = home.path().join("stopped.boxlite");
    ordinary
        .export_box(ExportOptions::default(), &control)
        .await
        .unwrap();
    assert!(control.is_file());

    let bx = fixture(&runtime, true).await;
    let (mut child, vm) = deliver(&bx);
    // Removing shim.pid makes VmHandle::rollback_start fail identity
    // verification while the delivered child remains alive.
    fs::remove_file(bx.layout.pid_file_path()).unwrap();
    let mut guard = CleanupGuard::new(runtime.clone(), bx.id().clone());
    guard.set_layout(bx.layout.clone());
    guard.set_vm(vm);
    guard.mark_checkpoint_restore_spawned();
    let _ = guard.cleanup().await;

    let after = runtime.box_manager.update_box(bx.id()).unwrap();
    assert_eq!(after.status, BoxStatus::Paused);
    *bx.state.write() = after;
    let dest = home.path().join("paused.boxlite");
    let result = bx.export_box(ExportOptions::default(), &dest).await;
    let _ = child.kill();
    let _ = child.wait();
    assert!(!dest.exists(), "published an unquiesced live restore disk");
    assert!(matches!(result, Err(BoxliteError::InvalidState(_))));
}
