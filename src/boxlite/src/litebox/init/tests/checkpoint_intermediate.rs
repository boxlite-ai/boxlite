use crate::disk::Qcow2Helper;
use crate::litebox::archive::{
    FullCheckpointManifest, GUEST_ROOTFS_FILENAME, MemoryCheckpointMetadata, VMSTATE_FILENAME,
    sha256_file, sparse_sha256_file,
};
use crate::litebox::box_impl::BoxImpl;
use crate::litebox::checkpoint::{LaunchDisks, READY, verify_restore};
use crate::litebox::init::types::CleanupGuard;
use crate::runtime::options::{BoxOptions, BoxliteOptions, ExportOptions, RootfsSpec};
use crate::runtime::rt_impl::{RuntimeImpl, SharedRuntimeImpl};
use crate::runtime::types::{BoxStatus, ContainerID};
use crate::vmm::controller::{VmmHandler, VmmMetrics};
use boxlite_shared::{BoxliteError, BoxliteResult};
use std::{fs, path::Path};

fn open(home: &Path) -> SharedRuntimeImpl {
    RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.to_owned(),
        ..Default::default()
    })
    .expect("one restore must not prevent reopening the runtime")
}

async fn fixture(runtime: &SharedRuntimeImpl, restore: bool) -> BoxImpl {
    let staging = tempfile::tempdir_in(runtime.layout.temp_dir()).unwrap();
    let options = BoxOptions {
        rootfs: RootfsSpec::Image("alpine:latest".into()),
        detach: true,
        auto_delete: Some(0),
        ..Default::default()
    };
    let status = if restore {
        BoxStatus::Configured
    } else {
        BoxStatus::Stopped
    };
    let handle = runtime
        .provision_box_with_restore(
            staging.path().to_owned(),
            None,
            options,
            status,
            None,
            None,
            restore.then(ContainerID::new),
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
    Qcow2Helper::create_disk(&bx.layout.disk_path(), true)
        .unwrap()
        .leak();
    if restore {
        let dir = bx.layout.checkpoint_dir();
        fs::create_dir_all(&dir).unwrap();
        let vm = dir.join(VMSTATE_FILENAME);
        let guest = dir.join(GUEST_ROOTFS_FILENAME);
        fs::write(&vm, b"state").unwrap();
        fs::write(&guest, b"guest").unwrap();
        let manifest = FullCheckpointManifest {
            format_version: FullCheckpointManifest::FORMAT_VERSION,
            box_name: None,
            image: "alpine:latest".into(),
            box_options: bx.config.options.clone(),
            memory_checkpoint: MemoryCheckpointMetadata {
                memory_size_bytes: 5,
                engine: "libkrun".into(),
                platform: "linux-x86_64-kvm".into(),
                container_id: bx.container_id().into(),
                vmstate_checksum: sparse_sha256_file(&vm).unwrap(),
                vmstate_size_bytes: 5,
                guest_rootfs_checksum: sha256_file(&guest).unwrap(),
                outbound_disabled: false,
            },
            container_disk_checksum: sha256_file(&bx.layout.disk_path()).unwrap(),
            exported_at: chrono::Utc::now().to_rfc3339(),
        };
        fs::write(dir.join(READY), serde_json::to_vec(&manifest).unwrap()).unwrap();
        verify(&bx);
    }
    bx
}

fn verify(bx: &BoxImpl) -> crate::litebox::checkpoint::VerifiedRestore {
    verify_restore(&bx.layout, bx.container_id(), "libkrun", "linux-x86_64-kvm").unwrap()
}

fn deliver(bx: &BoxImpl) -> tokio::process::Child {
    let child = tokio::process::Command::new("sleep")
        .arg("60")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let pid = child.id().unwrap();
    let start = crate::util::process_start_time(pid).unwrap();
    fs::write(bx.layout.pid_file_path(), format!("{pid}\n{start}\n")).unwrap();
    let guest = bx.layout.checkpoint_dir().join(GUEST_ROOTFS_FILENAME);
    let disks = LaunchDisks::open(&bx.layout, &bx.runtime.layout.bases_dir(), &guest).unwrap();
    verify(bx).deliver(&bx.layout, disks, pid).unwrap();
    let mut state = bx.runtime.box_manager.update_box(bx.id()).unwrap();
    state.pending_memory_restore = false;
    bx.runtime.box_manager.save_box(bx.id(), &state).unwrap();
    child
}

#[tokio::test]
async fn checkpoint_reopen_live_delivery_before_running_commit() {
    let home = tempfile::tempdir().unwrap();
    let runtime = open(home.path());
    let other = fixture(&runtime, false).await.id().clone();
    let bx = fixture(&runtime, true).await;
    let id = bx.id().clone();
    let dir = bx.layout.checkpoint_dir();
    let mut child = deliver(&bx);
    drop((bx, runtime));
    let reopened = open(home.path());
    assert_eq!(
        reopened.box_manager.update_box(&other).unwrap().status,
        BoxStatus::Stopped
    );
    let state = reopened.box_manager.update_box(&id).unwrap();
    assert!(!state.pending_memory_restore);
    assert_eq!(state.pid, child.id());
    assert!(state.status.is_active());
    assert!(dir.join(VMSTATE_FILENAME).is_file());
    assert!(dir.join(GUEST_ROOTFS_FILENAME).is_file());
    child.kill().await.unwrap();
}

#[tokio::test]
async fn checkpoint_reopen_cancelled_ready_after_stop_commit() {
    let home = tempfile::tempdir().unwrap();
    let runtime = open(home.path());
    let other = fixture(&runtime, false).await.id().clone();
    let bx = fixture(&runtime, true).await;
    let id = bx.id().clone();
    let dir = bx.layout.checkpoint_dir();
    let disk = bx.layout.disk_path();
    drop(CleanupGuard::new(runtime.clone(), id.clone()));
    assert_eq!(
        runtime.box_manager.update_box(&id).unwrap().status,
        BoxStatus::Failed
    );
    let staged = [READY, VMSTATE_FILENAME, GUEST_ROOTFS_FILENAME]
        .map(|name| (name, fs::read(dir.join(name)).unwrap()));
    bx.stop().await.unwrap();
    let stopped = runtime.box_manager.update_box(&id).unwrap();
    assert_eq!(stopped.status, BoxStatus::Stopped);
    assert!(!stopped.pending_memory_restore);
    drop((bx, runtime));
    // Crash boundary: stop committed its DB row but hadn't removed the files.
    fs::create_dir_all(&dir).unwrap();
    for (name, bytes) in staged {
        fs::write(dir.join(name), bytes).unwrap();
    }
    let reopened = open(home.path());
    assert_eq!(
        reopened.box_manager.update_box(&other).unwrap().status,
        BoxStatus::Stopped
    );
    let state = reopened.box_manager.update_box(&id).unwrap();
    assert_eq!(state.status, BoxStatus::Stopped);
    assert!(!state.pending_memory_restore);
    assert!(!dir.join(READY).exists());
    assert!(disk.is_file());
}

#[tokio::test]
async fn checkpoint_failed_stop_cannot_publish_offline_disk_export() {
    struct Unconfirmed(u32);
    impl VmmHandler for Unconfirmed {
        fn stop(&mut self) -> BoxliteResult<()> {
            Err(BoxliteError::Engine("stop failed".into()))
        }
        fn metrics(&self) -> BoxliteResult<VmmMetrics> {
            unreachable!()
        }
        fn is_running(&self) -> bool {
            true
        }
        fn pid(&self) -> u32 {
            self.0
        }
    }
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
    let mut child = deliver(&bx);
    let mut guard = CleanupGuard::new(runtime.clone(), bx.id().clone());
    guard.set_layout(bx.layout.clone());
    guard.set_handler(Box::new(Unconfirmed(child.id().unwrap())));
    guard.mark_checkpoint_restore_spawned();
    drop(guard);
    assert_eq!(
        runtime.box_manager.update_box(bx.id()).unwrap().status,
        BoxStatus::Paused
    );
    let dest = home.path().join("paused.boxlite");
    let result = bx.export_box(ExportOptions::default(), &dest).await;
    child.kill().await.unwrap();
    assert!(!dest.exists(), "published an unquiesced live restore disk");
    assert!(matches!(result, Err(BoxliteError::InvalidState(_))));
}
