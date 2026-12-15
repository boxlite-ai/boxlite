use super::tests::{StartGate, running_box_for_start_test};
use super::*;
use crate::litebox::archive::{
    FullCheckpointManifest, GUEST_ROOTFS_FILENAME, VMSTATE_FILENAME,
    extract_with_manifest_precheck, sha256_file, sparse_sha256_file,
};
use crate::litebox::clone_export::do_export_full_finalize;
use crate::runtime::options::{
    BoxOptions, BoxliteOptions, ExportOptions, NetworkMode, OutboundNetworkConfig, Secret,
};
use crate::runtime::rt_impl::RuntimeImpl;
use crate::vmm::checkpoint::{capture_vmstate, vmstate_capture_path};
use crate::vmm::vmm_socket::{self, ControlError, ControlOp, ControlReply, VmCommand, VmReply};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize},
        mpsc,
    },
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum BackendState {
    Running,
    Paused,
    Terminated,
}

struct Backend {
    entered: tokio::sync::mpsc::UnboundedSender<PathBuf>,
    release: mpsc::Receiver<()>,
    disk: PathBuf,
    tmp_dir: PathBuf,
    resumed: Arc<AtomicBool>,
    save_error: Option<ControlError>,
    on_resume: fn(&Path),
    state: BackendState,
}

impl Backend {
    fn execute(&mut self, command: VmCommand) -> Result<VmReply, ControlError> {
        let rejected = || ControlError::InvalidInput("stale or out-of-order VM operation".into());
        match (self.state, command) {
            (BackendState::Terminated, _) => Err(rejected()),
            (BackendState::Running, VmCommand::Pause) => {
                self.state = BackendState::Paused;
                Ok(VmReply::Paused)
            }
            (BackendState::Paused, VmCommand::Save) => {
                let result = capture_vmstate(&self.tmp_dir, |path| {
                    self.entered.send(path.to_owned()).unwrap();
                    self.release.recv_timeout(Duration::from_secs(10)).unwrap();
                    if let Some(err) = self.save_error.take() {
                        return Err(err);
                    }
                    fs::write(path, b"state").unwrap();
                    Ok(())
                });
                if matches!(result, Err(ControlError::ShimShutdown(_))) {
                    self.state = BackendState::Terminated;
                }
                result.map(|()| VmReply::Saved)
            }
            (BackendState::Paused, VmCommand::Resume) => {
                self.resumed.store(true, Ordering::SeqCst);
                let slot = vmstate_capture_path(&self.tmp_dir);
                (self.on_resume)(&slot);
                // Any flatten that reopens the top after resume will read garbage.
                fs::write(&self.disk, b"guest wrote after resume").unwrap();
                self.state = BackendState::Running;
                Ok(VmReply::Resumed)
            }
            _ => Err(rejected()),
        }
    }
}

struct InstalledVm {
    entered: tokio::sync::mpsc::UnboundedReceiver<PathBuf>,
    release: mpsc::Sender<()>,
    resumed: Arc<AtomicBool>,
}

fn prepare_checkpoint_disks(bx: &BoxImpl) -> PathBuf {
    use crate::disk::{BackingFormat, Qcow2Helper};
    use crate::litebox::checkpoint::LaunchDisks;
    use crate::util::{PidFileWriter, ShimPidRecord};

    let pid = std::process::id();
    let mut state = bx.state.read().clone();
    state.set_pid(Some(pid));
    bx.runtime.box_manager.save_box(bx.id(), &state).unwrap();
    *bx.state.write() = state;
    bx.layout.prepare().unwrap();
    bx.layout.sockets().ensure().unwrap();
    PidFileWriter::at(&bx.layout.pid_file_path())
        .unwrap()
        .write_shim(&ShimPidRecord::current())
        .unwrap();
    let bases = bx.runtime.layout.bases_dir();
    let base = bases.join("test.raw");
    let root = bases.join("guest.ext4");
    fs::write(&base, vec![17u8; 262144]).unwrap();
    fs::write(&root, b"guest disk").unwrap();
    let top = bx.layout.disk_path();
    Qcow2Helper::create_cow_child_disk(&base, BackingFormat::Raw, &top, 262144)
        .unwrap()
        .leak();
    let disks = LaunchDisks::open(&bx.layout, &bases, &root).unwrap();
    assert!(
        bx.live
            .get()
            .unwrap()
            .checkpoint_disks
            .set(Arc::new(disks.bind(&bx.layout, pid).unwrap()))
            .is_ok()
    );
    fs::remove_file(&base).unwrap();
    fs::remove_file(&root).unwrap();
    fs::write(&root, b"wrong generation").unwrap();
    top
}

fn install_vm(bx: &BoxImpl) -> InstalledVm {
    install_vm_with(bx, None, |_| {})
}

fn install_vm_with(
    bx: &BoxImpl,
    save_error: Option<ControlError>,
    on_resume: fn(&Path),
) -> InstalledVm {
    let top = prepare_checkpoint_disks(bx);
    let (entered, receiver) = tokio::sync::mpsc::unbounded_channel();
    let (sender, release) = mpsc::channel();
    let resumed = Arc::new(AtomicBool::new(false));
    let mut backend = Backend {
        entered,
        release,
        disk: top,
        tmp_dir: bx.layout.tmp_dir(),
        resumed: Arc::clone(&resumed),
        save_error,
        on_resume,
        state: BackendState::Running,
    };
    vmm_socket::serve(&bx.layout.sockets().vmm_sock(), move |op, _| {
        let ControlOp::Vm { command } = op else {
            panic!()
        };
        let reply = backend.execute(command)?;
        Ok(ControlReply::Vm(reply))
    })
    .unwrap();
    InstalledVm {
        entered: receiver,
        release: sender,
        resumed,
    }
}

#[tokio::test]
async fn checkpoint_bind_rejects_replaced_guest_before_launch_confirmation() {
    use crate::disk::{BackingFormat, Qcow2Helper};
    use crate::litebox::checkpoint::LaunchDisks;
    use crate::util::{PidFileWriter, ShimPidRecord};
    let fixture = running_box_for_start_test(Arc::new(StartGate::default())).await;
    let bx = &fixture.box_impl;
    bx.layout.prepare().unwrap();
    PidFileWriter::at(&bx.layout.pid_file_path())
        .unwrap()
        .write_shim(&ShimPidRecord::current())
        .unwrap();
    let bases = bx.runtime.layout.bases_dir();
    let guest = bases.join("guest.ext4");
    let base = bases.join("base.raw");
    fs::write(&guest, b"guest disk").unwrap();
    fs::write(&base, vec![17u8; 262144]).unwrap();
    Qcow2Helper::create_cow_child_disk(&base, BackingFormat::Raw, &bx.layout.disk_path(), 262144)
        .unwrap()
        .leak();
    let disks = LaunchDisks::open(&bx.layout, &bases, &guest).unwrap();
    fs::remove_file(&guest).unwrap();
    fs::write(&guest, b"other disk").unwrap();
    assert!(disks.bind(&bx.layout, std::process::id()).is_err());
}

#[tokio::test]
async fn checkpoint_resume_cannot_substitute_a_different_save_slot_generation() {
    let gate = Arc::new(StartGate::default());
    gate.release.add_permits(1);
    let fixture = running_box_for_start_test(gate).await;
    let bx = &fixture.box_impl;
    let mut vm = install_vm_with(bx, None, |slot| {
        if slot.exists() {
            fs::remove_file(slot).unwrap();
        }
        fs::write(slot, b"other").unwrap();
    });
    vm.release.send(()).unwrap();
    let captured = bx
        .capture_full_checkpoint_with_platform("test")
        .await
        .unwrap();
    assert!(vm.entered.try_recv().is_ok());
    assert!(!vmstate_capture_path(&bx.layout.tmp_dir()).exists());
    assert_eq!(fs::read(captured.vmstate_path).unwrap(), b"state");
}

#[tokio::test]
async fn checkpoint_pins_image_overlay_and_guest_from_distinct_stores() {
    use crate::disk::{BackingFormat, Qcow2Helper};
    use crate::litebox::checkpoint::LaunchDisks;
    let fixture = running_box_for_start_test(Arc::new(StartGate::default())).await;
    let bx = &fixture.box_impl;
    bx.layout.prepare().unwrap();
    let bases = bx.runtime.layout.bases_dir();
    let guest = bases.join("guest.ext4");
    let images = bx.runtime.layout.image_layout().disk_images_dir();
    let base = images.join("sha256-abc123def456-r0.ext4");
    fs::write(&guest, b"guest disk").unwrap();
    fs::write(&base, vec![17u8; 262144]).unwrap();
    Qcow2Helper::create_cow_child_disk(&base, BackingFormat::Raw, &bx.layout.disk_path(), 262144)
        .unwrap()
        .leak();
    LaunchDisks::open(&bx.layout, &bases, &guest).expect("managed image-backed launch");
}

#[tokio::test]
async fn checkpoint_rejects_redirected_box_disk_directory() {
    use crate::disk::{BackingFormat, Qcow2Helper};
    use crate::litebox::checkpoint::LaunchDisks;
    let fixture = running_box_for_start_test(Arc::new(StartGate::default())).await;
    let bx = &fixture.box_impl;
    bx.layout.prepare().unwrap();
    let bases = bx.runtime.layout.bases_dir();
    let guest = bases.join("guest.ext4");
    let base = bases.join("base.raw");
    fs::write(&guest, b"guest disk").unwrap();
    fs::write(&base, vec![17u8; 262144]).unwrap();
    Qcow2Helper::create_cow_child_disk(&base, BackingFormat::Raw, &bx.layout.disk_path(), 262144)
        .unwrap()
        .leak();
    let other = bx.runtime.layout.boxes_dir().join("other");
    fs::rename(bx.layout.disks_dir(), &other).unwrap();
    std::os::unix::fs::symlink(other, bx.layout.disks_dir()).unwrap();
    assert!(LaunchDisks::open(&bx.layout, &bases, &guest).is_err());
}

#[tokio::test]
async fn checkpoint_uses_frozen_chain_and_cleans_vmstate_slot() {
    let gate = Arc::new(StartGate::default());
    gate.release.add_permits(1);
    let fixture = running_box_for_start_test(gate.clone()).await;
    let bx = &fixture.box_impl;
    let mut vm = install_vm(bx);
    vm.release.send(()).unwrap();
    let captured = bx
        .capture_full_checkpoint_with_platform("linux-x86_64-kvm")
        .await
        .unwrap();
    assert!(vm.entered.try_recv().is_ok());
    assert!(vm.resumed.load(Ordering::SeqCst));
    assert!(!vmstate_capture_path(&bx.layout.tmp_dir()).exists());
    assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        fs::read(&captured.guest_rootfs_path).unwrap(),
        b"guest disk"
    );
    assert_eq!(fs::read(&captured.vmstate_path).unwrap(), b"state");
    assert!(
        crate::disk::read_backing_file_path(&captured.disk_path)
            .unwrap()
            .is_none()
    );
    assert!(
        fs::read(&captured.disk_path)
            .unwrap()
            .windows(4096)
            .any(|w| w == [17u8; 4096])
    );
    assert!(!captured._staging_dir.path().starts_with(bx.layout.root()));
}

#[tokio::test]
async fn cancelled_capture_retains_locks_resumes_vm_and_resets_guest_session() {
    let gate = Arc::new(StartGate::default());
    gate.release.add_permits(1);
    let mut fixture = running_box_for_start_test(gate).await;
    let bx = Arc::clone(&fixture.box_impl);
    let mut vm = install_vm(&bx);
    bx.live.get().unwrap().guest_session.guest().await.unwrap();
    let task = bx.clone();
    let capture = tokio::spawn(async move {
        task.capture_full_checkpoint_with_platform("linux-x86_64-kvm")
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), vm.entered.recv())
        .await
        .unwrap()
        .unwrap();
    fixture.server.abort();
    let _ = (&mut fixture.server).await;
    capture.abort();
    assert!(capture.await.err().unwrap().is_cancelled());
    let task = bx.clone();
    let op = tokio::spawn(async move { task.with_operation(async { Ok(()) }).await });
    let task = bx.clone();
    let disk = tokio::spawn(async move { task.with_disk_admission(async { Ok(()) }).await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!op.is_finished() && !disk.is_finished());
    vm.release.send(()).unwrap();
    for waiter in [op, disk] {
        tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
    assert!(vm.resumed.load(Ordering::SeqCst));
    assert!(!vmstate_capture_path(&bx.layout.tmp_dir()).exists());
    assert!(bx.live.get().unwrap().guest_session.guest().await.is_err());
}

#[tokio::test]
async fn checkpoint_cancel_last_handle_keeps_handler_through_save() {
    let gate = Arc::new(StartGate::default());
    gate.release.add_permits(1);
    let mut fixture = running_box_for_start_test(gate).await;
    let bx = &fixture.box_impl;
    let mut vm = install_vm(bx);
    let handler = Arc::downgrade(&bx.live.get().unwrap().handler);
    // Keep the fixture's tempdir and server, but give the task the sole live handle.
    let fresh = BoxImpl::new(
        bx.config.clone(),
        bx.state.read().clone(),
        bx.runtime.clone(),
        bx.runtime.shutdown_token.child_token(),
    );
    let task = std::mem::replace(&mut fixture.box_impl, Arc::new(fresh));
    let capture = tokio::spawn(async move {
        task.capture_full_checkpoint_with_platform("linux-x86_64-kvm")
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), vm.entered.recv())
        .await
        .unwrap()
        .unwrap();
    capture.abort();
    assert!(capture.await.err().unwrap().is_cancelled());
    let retained = handler.upgrade().is_some();
    vm.release.send(()).unwrap();
    fixture
        .box_impl
        .with_operation(async { Ok(()) })
        .await
        .unwrap();
    assert!(retained, "handler dropped while Save still owned the pause");
    assert!(vm.resumed.load(Ordering::SeqCst));
}

#[tokio::test]
async fn checkpoint_rejects_replaced_vda_before_pause() {
    let gate = Arc::new(StartGate::default());
    gate.release.add_permits(1);
    let fixture = running_box_for_start_test(gate).await;
    let bx = &fixture.box_impl;
    let mut vm = install_vm(bx);
    fs::remove_file(bx.layout.disk_path()).unwrap();
    fs::write(bx.layout.disk_path(), b"replacement").unwrap();
    assert!(
        bx.capture_full_checkpoint_with_platform("test")
            .await
            .is_err()
    );
    assert!(vm.entered.try_recv().is_err());
}

#[tokio::test]
async fn checkpoint_rejects_symlink_and_non_regular_vmstate_slot_and_resumes() {
    for is_symlink in [true, false] {
        let gate = Arc::new(StartGate::default());
        gate.release.add_permits(1);
        let fixture = running_box_for_start_test(gate).await;
        let bx = &fixture.box_impl;
        prepare_checkpoint_disks(bx);
        let tmp_dir = bx.layout.tmp_dir();
        let target = tmp_dir.join("real-target");
        fs::write(&target, b"state").unwrap();
        let resumes = Arc::new(AtomicUsize::new(0));
        let resumes_server = Arc::clone(&resumes);
        vmm_socket::serve(&bx.layout.sockets().vmm_sock(), move |op, _| {
            let ControlOp::Vm { command } = op else {
                panic!()
            };
            match command {
                VmCommand::Pause => Ok(ControlReply::Vm(VmReply::Paused)),
                VmCommand::Save => {
                    let slot = vmstate_capture_path(&tmp_dir);
                    if is_symlink {
                        std::os::unix::fs::symlink(&target, &slot).unwrap();
                    } else {
                        fs::create_dir(&slot).unwrap();
                    }
                    Ok(ControlReply::Vm(VmReply::Saved))
                }
                VmCommand::Resume => {
                    resumes_server.fetch_add(1, Ordering::SeqCst);
                    Ok(ControlReply::Vm(VmReply::Resumed))
                }
                VmCommand::Stop => panic!("unexpected stop command"),
            }
        })
        .unwrap();
        let result = bx.capture_full_checkpoint_with_platform("test").await;
        assert!(result.is_err());
        assert_eq!(resumes.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn checkpoint_propagates_shim_shutdown_error() {
    let gate = Arc::new(StartGate::default());
    gate.release.add_permits(1);
    let fixture = running_box_for_start_test(gate).await;
    let bx = &fixture.box_impl;
    let top = prepare_checkpoint_disks(bx);
    let (entered, _receiver) = tokio::sync::mpsc::unbounded_channel();
    let (sender, release) = mpsc::channel();
    let resumed = Arc::new(AtomicBool::new(false));
    let saw_shim_shutdown = Arc::new(AtomicBool::new(false));
    let saw_shim_shutdown_server = Arc::clone(&saw_shim_shutdown);
    let mut backend = Backend {
        entered,
        release,
        disk: top,
        tmp_dir: bx.layout.tmp_dir(),
        resumed: Arc::clone(&resumed),
        save_error: Some(ControlError::ShimShutdown(
            "shim terminated during save".into(),
        )),
        on_resume: |_| {},
        state: BackendState::Running,
    };
    vmm_socket::serve(&bx.layout.sockets().vmm_sock(), move |op, _| {
        let ControlOp::Vm { command } = op else {
            panic!()
        };
        match backend.execute(command) {
            Ok(reply) => Ok(ControlReply::Vm(reply)),
            // Mirror vmm_socket's wire translation without terminating the in-process test runner.
            Err(ControlError::ShimShutdown(message)) => {
                saw_shim_shutdown_server.store(true, Ordering::SeqCst);
                Err(ControlError::Failed(message))
            }
            Err(err) => Err(err),
        }
    })
    .unwrap();
    sender.send(()).unwrap();
    let error = bx
        .capture_full_checkpoint_with_platform("linux-x86_64-kvm")
        .await
        .err()
        .unwrap();
    assert!(saw_shim_shutdown.load(Ordering::SeqCst));
    assert!(!resumed.load(Ordering::SeqCst));
    assert!(
        matches!(error, BoxliteError::Engine(ref message) if message.contains("shim terminated during save")),
        "{error:?}"
    );
}

#[tokio::test]
async fn full_checkpoint_capture_rejects_pending_outbound_revision() {
    let fixture = running_box_for_start_test(Arc::new(StartGate::default())).await;
    {
        let mut state = fixture.box_impl.state.write();
        state.set_pid(Some(std::process::id()));
        fixture
            .box_impl
            .runtime
            .box_manager
            .save_box(fixture.box_impl.id(), &state)
            .unwrap();
    }
    let pending_control = serde_json::json!({
        "revision": "initial",
        "pending": {
            "expected": "initial",
            "candidate": {
                "revision": "pending-rev-1",
                "policy": {
                    "mode": "disabled",
                    "allow_net": []
                }
            }
        }
    });
    rusqlite::Connection::open(fixture.box_impl.runtime.layout.db_dir().join("boxlite.db"))
        .unwrap()
        .execute(
            "UPDATE box_state SET json=json_set(json,'$.outbound_control',json(?1)) WHERE id=?2",
            rusqlite::params![pending_control.to_string(), fixture.box_impl.id().as_str()],
        )
        .unwrap();
    let error = fixture
        .box_impl
        .capture_full_checkpoint_with_platform("linux-x86_64-kvm")
        .await
        .err()
        .unwrap();
    assert!(
        matches!(error, BoxliteError::InvalidState(ref message) if message.contains("unresolved outbound update")),
        "{error:?}"
    );
}

#[tokio::test]
async fn full_checkpoint_export_requires_running_box() {
    let fixture = running_box_for_start_test(Arc::new(StartGate::default())).await;
    let mut state = fixture.box_impl.state.read().clone();
    state.status = BoxStatus::Stopped;
    fixture
        .box_impl
        .runtime
        .box_manager
        .save_box(fixture.box_impl.id(), &state)
        .unwrap();
    *fixture.box_impl.state.write() = state;
    let error = fixture
        .box_impl
        .capture_full_checkpoint_with_platform("linux-x86_64-kvm")
        .await
        .err()
        .unwrap();
    assert!(
        matches!(error, BoxliteError::InvalidState(ref message) if message.contains("full memory checkpoint export requires a running box")),
        "{error:?}"
    );
}

#[tokio::test]
async fn full_checkpoint_export_fails_closed_when_platform_unsupported() {
    let fixture = running_box_for_start_test(Arc::new(StartGate::default())).await;
    let out_dir = tempfile::tempdir().unwrap();
    let error = fixture
        .box_impl
        .export_box(ExportOptions::full(), out_dir.path())
        .await
        .unwrap_err();
    assert!(
        matches!(error, BoxliteError::Unsupported(ref message) if message == "full memory checkpoint export is not enabled on this platform"),
        "{error:?}"
    );
}

#[tokio::test]
async fn full_export_rejects_boxes_with_secrets_before_capture() {
    let home = tempfile::tempdir().unwrap();
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().join("runtime"),
        ..Default::default()
    })
    .unwrap();
    let mut options = BoxOptions::default();
    options.secrets.push(Secret {
        name: "test".into(),
        hosts: vec!["example.com".into()],
        placeholder: "dummy".into(),
        value: "test-value".into(),
        headers: Some([("x-test".into(), "{value}".into())].into()),
    });
    let handle = runtime.create(options, None).await.unwrap();
    let error = handle
        .export(ExportOptions::full(), home.path())
        .await
        .unwrap_err();
    assert!(
        matches!(error, BoxliteError::Unsupported(ref message) if message == "full memory checkpoint export is not supported for boxes with secrets"),
        "{error:?}"
    );
}

#[test]
fn do_export_full_finalize_writes_v8_archive_with_outbound_disabled_and_checksums() {
    let staging_dir = tempfile::tempdir().unwrap();
    let disk_path = staging_dir.path().join("disk.qcow2");
    let vmstate_path = staging_dir.path().join(VMSTATE_FILENAME);
    let guest_rootfs_path = staging_dir.path().join(GUEST_ROOTFS_FILENAME);
    crate::disk::qcow2::write_test_qcow2(&disk_path, None);
    fs::write(&vmstate_path, b"vmstate-payload").unwrap();
    fs::write(&guest_rootfs_path, b"guest-rootfs-payload").unwrap();
    let expected_disk = sha256_file(&disk_path).unwrap();
    let expected_vmstate = sparse_sha256_file(&vmstate_path).unwrap();
    let expected_rootfs = sha256_file(&guest_rootfs_path).unwrap();
    let config_options = BoxOptions {
        rootfs: crate::runtime::options::RootfsSpec::Image("alpine:latest".into()),
        ..Default::default()
    };
    let captured = CapturedFullCheckpoint {
        _staging_dir: staging_dir,
        disk_path,
        vmstate_path,
        options: config_options.clone(),
        guest_rootfs_path,
        platform: "linux-x86_64-kvm",
        outbound_policy: Some(OutboundNetworkConfig {
            mode: NetworkMode::Disabled,
            allow_net: Vec::new(),
        }),
    };
    let out_dir = tempfile::tempdir().unwrap();
    let pending = do_export_full_finalize(
        captured,
        Some("ckpt-box"),
        &config_options,
        "box-1",
        "container-1",
        "libkrun",
        out_dir.path(),
    )
    .unwrap();
    assert!(!out_dir.path().join("ckpt-box.boxlite").exists());
    let archive = pending.publish().unwrap();
    assert_eq!(archive.path(), out_dir.path().join("ckpt-box.boxlite"));
    let extract_dir = tempfile::tempdir().unwrap();
    let (manifest, staging) =
        extract_with_manifest_precheck(archive.path(), extract_dir.path(), |raw| {
            let m = FullCheckpointManifest::from_json_slice(raw)?;
            assert_eq!(m.format_version, FullCheckpointManifest::FORMAT_VERSION);
            assert_eq!(m.container_disk_checksum, expected_disk);
            let ckpt = &m.memory_checkpoint;
            assert_eq!(ckpt.vmstate_checksum, expected_vmstate);
            assert_eq!(ckpt.guest_rootfs_checksum, expected_rootfs);
            assert_eq!(ckpt.vmstate_size_bytes, 15);
            assert_eq!(ckpt.memory_size_bytes, 15);
            assert_eq!(ckpt.engine, "libkrun");
            assert_eq!(ckpt.platform, "linux-x86_64-kvm");
            assert!(ckpt.outbound_disabled);
            Ok(m)
        })
        .unwrap();
    assert_eq!(manifest.box_name.as_deref(), Some("ckpt-box"));
    assert_eq!(
        fs::read(staging.path().join(VMSTATE_FILENAME)).unwrap(),
        b"vmstate-payload"
    );
    assert_eq!(
        fs::read(staging.path().join(GUEST_ROOTFS_FILENAME)).unwrap(),
        b"guest-rootfs-payload"
    );

    use crate::litebox::checkpoint::{READY, claim_restore, verify_restore};
    let layout = BoxFilesystemLayout::new(
        staging.path().to_owned(),
        crate::runtime::layout::FsLayoutConfig::without_bind_mount(),
        false,
    );
    fs::create_dir_all(layout.disks_dir()).unwrap();
    fs::create_dir_all(layout.checkpoint_dir()).unwrap();
    fs::rename(staging.path().join("disk.qcow2"), layout.disk_path()).unwrap();
    for file in [VMSTATE_FILENAME, GUEST_ROOTFS_FILENAME] {
        fs::rename(
            staging.path().join(file),
            layout.checkpoint_dir().join(file),
        )
        .unwrap();
    }
    fs::write(
        layout.checkpoint_dir().join(READY),
        manifest.to_json_bytes().unwrap(),
    )
    .unwrap();
    let verify = || verify_restore(&layout, "container-1", "libkrun", "linux-x86_64-kvm");
    verify().unwrap();
    for path in [
        layout.disk_path(),
        layout.checkpoint_dir().join(VMSTATE_FILENAME),
        layout.checkpoint_dir().join(GUEST_ROOTFS_FILENAME),
    ] {
        let original = fs::read(&path).unwrap();
        fs::write(&path, vec![0; original.len()]).unwrap();
        assert!(verify().is_err());
        fs::write(&path, original).unwrap();
    }
    verify().unwrap();
    check_checkpoint_delivery(&layout);
    claim_restore(&layout).unwrap();
    assert!(verify().is_err());
    assert!(claim_restore(&layout).is_err());
}

// Cross the real v8 export/verification boundary above before exercising the
// private delivery capability independently of the disabled backend.
fn check_checkpoint_delivery(source: &BoxFilesystemLayout) {
    use crate::litebox::checkpoint::{LaunchDisks, READY, RestoreOwner, verify_restore};
    struct Child(std::process::Child);
    impl Drop for Child {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let home = tempfile::tempdir().unwrap();
    let layout = BoxFilesystemLayout::new(
        home.path().join("box"),
        crate::runtime::layout::FsLayoutConfig::without_bind_mount(),
        false,
    );
    let dir = layout.checkpoint_dir();
    fs::create_dir_all(layout.disks_dir()).unwrap();
    fs::create_dir_all(&dir).unwrap();
    fs::copy(source.disk_path(), layout.disk_path()).unwrap();
    for name in [READY, VMSTATE_FILENAME, GUEST_ROOTFS_FILENAME] {
        fs::copy(source.checkpoint_dir().join(name), dir.join(name)).unwrap();
    }
    let child = Child(
        std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap(),
    );
    let pid = child.0.id();
    let start = crate::util::process_start_time(pid).unwrap();
    fs::write(layout.pid_file_path(), format!("{pid}\n{start}\n")).unwrap();
    let verify = || verify_restore(&layout, "container-1", "libkrun", "linux-x86_64-kvm");
    let pin = || LaunchDisks::open(&layout, home.path(), &dir.join(GUEST_ROOTFS_FILENAME)).unwrap();
    let stale = verify().unwrap();
    fs::remove_file(dir.join(VMSTATE_FILENAME)).unwrap();
    fs::copy(
        source.checkpoint_dir().join(VMSTATE_FILENAME),
        dir.join(VMSTATE_FILENAME),
    )
    .unwrap();
    assert!(stale.deliver(&layout, pin(), pid).is_err());
    assert!(verify().unwrap().deliver(&layout, pin(), 0).is_err());
    assert_eq!(
        RestoreOwner::read(layout.root()).unwrap(),
        RestoreOwner::Ready
    );
    let second = verify().unwrap();
    let bound = verify().unwrap().deliver(&layout, pin(), pid).unwrap();
    assert!(RestoreOwner::require_inactive(layout.root()).is_err());
    assert!(second.deliver(&layout, pin(), pid).is_err());
    assert!(verify().is_err());
    bound.confirm(&layout, pid).unwrap();
    let other = pin().bind(&layout, pid).unwrap();
    assert!(other.confirm(&layout, pid).is_err());
    drop(child);
    assert_eq!(
        RestoreOwner::read(layout.root()).unwrap(),
        RestoreOwner::Exited
    );
}

#[tokio::test]
async fn checkpoint_pause_transport_failure_resumes_and_explicit_rejection_does_not() {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;

    // Part A: transport disconnect during Pause must keep ResumeGuard armed and send Resume.
    let gate = Arc::new(StartGate::default());
    gate.release.add_permits(1);
    let fixture = running_box_for_start_test(gate).await;
    let bx = &fixture.box_impl;
    prepare_checkpoint_disks(bx);

    let sock_path = bx.layout.sockets().vmm_sock();
    if sock_path.exists() {
        fs::remove_file(&sock_path).unwrap();
    }
    let listener = UnixListener::bind(&sock_path).unwrap();
    listener.set_nonblocking(true).unwrap();

    let saw_resume = Arc::new(AtomicBool::new(false));
    let saw_resume_server = Arc::clone(&saw_resume);
    let done = Arc::new(AtomicBool::new(false));
    let done_server = Arc::clone(&done);

    let server = std::thread::spawn(move || {
        let mut handled_pause = false;
        while !done_server.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if !handled_pause && req.contains("pause") {
                        handled_pause = true;
                        // Drop connection immediately without HTTP response to simulate disconnect.
                        drop(stream);
                    } else if req.contains("resume") {
                        saw_resume_server.store(true, Ordering::SeqCst);
                        let body = serde_json::to_vec(&vmm_socket::ControlResponse::Ok(
                            ControlReply::Vm(VmReply::Resumed),
                        ))
                        .unwrap();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.write_all(&body);
                        break;
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let result = bx
        .capture_full_checkpoint_with_platform("linux-x86_64-kvm")
        .await;
    done.store(true, Ordering::SeqCst);
    server.join().unwrap();
    assert!(result.is_err());
    assert!(
        saw_resume.load(Ordering::SeqCst),
        "expected ResumeGuard to send Resume after Pause transport disconnect"
    );

    // Part B: explicit shim rejection (Unsupported) must disarm ResumeGuard and not send Resume.
    let gate = Arc::new(StartGate::default());
    gate.release.add_permits(1);
    let fixture = running_box_for_start_test(gate).await;
    let bx = &fixture.box_impl;
    prepare_checkpoint_disks(bx);
    let resumes = Arc::new(AtomicUsize::new(0));
    let resumes_server = Arc::clone(&resumes);
    vmm_socket::serve(&bx.layout.sockets().vmm_sock(), move |op, _| {
        let ControlOp::Vm { command } = op else {
            panic!()
        };
        match command {
            VmCommand::Pause => Err(ControlError::Unsupported("pause unsupported".into())),
            VmCommand::Save => Ok(ControlReply::Vm(VmReply::Saved)),
            VmCommand::Resume => {
                resumes_server.fetch_add(1, Ordering::SeqCst);
                Ok(ControlReply::Vm(VmReply::Resumed))
            }
            VmCommand::Stop => panic!("unexpected stop command"),
        }
    })
    .unwrap();
    let result = bx
        .capture_full_checkpoint_with_platform("linux-x86_64-kvm")
        .await;
    assert!(result.is_err());
    assert_eq!(resumes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn checkpoint_resume_guard_drops_slot_after_resume() {
    let gate = Arc::new(StartGate::default());
    gate.release.add_permits(1);
    let fixture = running_box_for_start_test(gate).await;
    let bx = &fixture.box_impl;
    prepare_checkpoint_disks(bx);
    let tmp_dir = bx.layout.tmp_dir();
    let slot = vmstate_capture_path(&tmp_dir);
    let resumes = Arc::new(AtomicUsize::new(0));
    let resumes_server = Arc::clone(&resumes);
    vmm_socket::serve(&bx.layout.sockets().vmm_sock(), move |op, _| {
        let ControlOp::Vm { command } = op else {
            panic!()
        };
        match command {
            VmCommand::Pause => Ok(ControlReply::Vm(VmReply::Paused)),
            VmCommand::Save => Err(ControlError::Failed("save timed out".into())),
            VmCommand::Resume => {
                // Simulate shim's serial control loop finishing the vmstate rename before Resume completes.
                fs::write(vmstate_capture_path(&tmp_dir), b"late-vmstate-rename").unwrap();
                resumes_server.fetch_add(1, Ordering::SeqCst);
                Ok(ControlReply::Vm(VmReply::Resumed))
            }
            VmCommand::Stop => panic!("unexpected stop command"),
        }
    })
    .unwrap();
    let result = bx
        .capture_full_checkpoint_with_platform("linux-x86_64-kvm")
        .await;
    assert!(result.is_err());
    assert_eq!(resumes.load(Ordering::SeqCst), 1);
    assert!(
        !slot.exists(),
        "vmstate must be removed after Resume completes"
    );
}
