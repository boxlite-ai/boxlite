use super::tests::{StartGate, running_box_for_start_test};
use super::*;
use crate::litebox::archive::{
    GUEST_ROOTFS_FILENAME, MEMORY_CHECKPOINT_ARCHIVE_VERSION, VMSTATE_FILENAME,
    extract_archive_with_manifest, sha256_file, sparse_sha256_file,
};
use crate::litebox::clone_export::do_export_full_finalize;
use crate::runtime::options::{
    BoxOptions, BoxliteOptions, ExportOptions, NetworkMode, OutboundNetworkConfig, Secret,
};
use crate::runtime::rt_impl::RuntimeImpl;

#[cfg(unix)]
#[tokio::test]
async fn checkpoint_staging_survives_stop_cleanup_and_cancelled_capture() {
    use crate::vmm::vmm_socket::{self, ControlOp, ControlReply};

    let gate = Arc::new(StartGate::default());
    gate.release.add_permits(1);
    let fixture = running_box_for_start_test(Arc::clone(&gate)).await;
    let bx = &fixture.box_impl;
    let mut state = bx.state.read().clone();
    state.set_pid(Some(std::process::id()));
    bx.runtime.box_manager.save_box(bx.id(), &state).unwrap();
    *bx.state.write() = state;

    let rootfs = bx.layout.checkpoint_dir().join(GUEST_ROOTFS_FILENAME);
    std::fs::create_dir_all(rootfs.parent().unwrap()).unwrap();
    std::fs::write(&rootfs, b"guest disk").unwrap();
    std::fs::create_dir_all(bx.layout.sockets_dir()).unwrap();
    bx.layout.sockets().ensure().unwrap();

    let (entered, mut capture_started) = tokio::sync::mpsc::unbounded_channel();
    let (release, wait) = std::sync::mpsc::channel();
    let (written, mut completed) = tokio::sync::mpsc::unbounded_channel();
    let guest_rootfs_path = rootfs.clone();
    vmm_socket::serve(&bx.layout.sockets().vmm_sock(), move |op, _| {
        let ControlOp::CaptureCheckpoint {
            vm_state_path,
            disk_dst_path,
        } = op
        else {
            panic!("expected checkpoint capture");
        };
        entered
            .send(vm_state_path.parent().unwrap().to_path_buf())
            .unwrap();
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
        let result = std::fs::write(vm_state_path, b"state")
            .and_then(|()| std::fs::write(disk_dst_path, b"disk"));
        written.send(result).unwrap();
        Ok(ControlReply::CheckpointCaptured {
            vm_state_bytes: 5,
            guest_rootfs_path: Some(guest_rootfs_path.clone()),
        })
    })
    .unwrap();

    for cancel in [false, true] {
        let bx = Arc::clone(bx);
        let capture = tokio::spawn(async move {
            bx.capture_full_checkpoint_with_platform("linux-x86_64-kvm")
                .await
        });
        let staging = tokio::time::timeout(Duration::from_secs(5), capture_started.recv())
            .await
            .unwrap()
            .unwrap();
        if cancel {
            capture.abort();
            assert!(capture.await.err().unwrap().is_cancelled());
            assert!(staging.is_dir(), "the shim is still writing into staging");
            release.send(()).unwrap();
            completed.recv().await.unwrap().unwrap();
        } else {
            release.send(()).unwrap();
            completed.recv().await.unwrap().unwrap();
            let captured = capture.await.unwrap().unwrap();
            std::fs::remove_file(&rootfs).unwrap();
            assert_eq!(
                std::fs::read(&captured.guest_rootfs_path).unwrap(),
                b"guest disk"
            );
        }
    }
    assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn cancelled_capture_retains_locks_and_resets_guest_session_until_shim_finishes() {
    use crate::vmm::vmm_socket::{self, ControlOp, ControlReply};

    let gate = Arc::new(StartGate::default());
    gate.release.add_permits(1);
    let mut fixture = running_box_for_start_test(Arc::clone(&gate)).await;
    let bx = Arc::clone(&fixture.box_impl);
    let mut state = bx.state.read().clone();
    state.set_pid(Some(std::process::id()));
    bx.runtime.box_manager.save_box(bx.id(), &state).unwrap();
    *bx.state.write() = state;

    let rootfs = bx.layout.checkpoint_dir().join(GUEST_ROOTFS_FILENAME);
    std::fs::create_dir_all(rootfs.parent().unwrap()).unwrap();
    std::fs::write(&rootfs, b"guest disk").unwrap();
    std::fs::create_dir_all(bx.layout.sockets_dir()).unwrap();
    bx.layout.sockets().ensure().unwrap();

    // Warm the cached guest RPC channel before capture; once `reset()` runs after
    // capture finishes, `guest()` must attempt to reconnect to the closed port and fail.
    bx.live
        .get()
        .expect("live state initialized")
        .guest_session
        .guest()
        .await
        .expect("warm cached guest channel");

    let (entered, mut capture_started) = tokio::sync::mpsc::unbounded_channel();
    let (release, wait) = std::sync::mpsc::channel();
    let (written, mut completed) = tokio::sync::mpsc::unbounded_channel();
    let guest_rootfs_path = rootfs.clone();
    vmm_socket::serve(&bx.layout.sockets().vmm_sock(), move |op, _| {
        let ControlOp::CaptureCheckpoint {
            vm_state_path,
            disk_dst_path,
        } = op
        else {
            panic!("expected checkpoint capture");
        };
        entered
            .send(vm_state_path.parent().unwrap().to_path_buf())
            .unwrap();
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
        let result = std::fs::write(vm_state_path, b"state")
            .and_then(|()| std::fs::write(disk_dst_path, b"disk"));
        written.send(result).unwrap();
        Ok(ControlReply::CheckpointCaptured {
            vm_state_bytes: 5,
            guest_rootfs_path: Some(guest_rootfs_path.clone()),
        })
    })
    .unwrap();

    let bx_capture = Arc::clone(&bx);
    let capture = tokio::spawn(async move {
        bx_capture
            .capture_full_checkpoint_with_platform("linux-x86_64-kvm")
            .await
    });
    let staging = tokio::time::timeout(Duration::from_secs(5), capture_started.recv())
        .await
        .unwrap()
        .unwrap();

    fixture.server.abort();
    let _ = (&mut fixture.server).await;

    capture.abort();
    assert!(capture.await.err().unwrap().is_cancelled());
    assert!(
        staging.is_dir(),
        "staging_dir must stay alive while shim writes"
    );

    let bx_op = Arc::clone(&bx);
    let op_waiter = tokio::spawn(async move { bx_op.with_operation(async { Ok(()) }).await });
    let bx_disk = Arc::clone(&bx);
    let disk_waiter =
        tokio::spawn(async move { bx_disk.with_disk_admission(async { Ok(()) }).await });

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!op_waiter.is_finished(), "with_operation must stay blocked");
    assert!(
        !disk_waiter.is_finished(),
        "with_disk_admission must stay blocked"
    );

    release.send(()).unwrap();
    completed.recv().await.unwrap().unwrap();

    tokio::time::timeout(Duration::from_secs(5), op_waiter)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), disk_waiter)
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    assert!(
        bx.live.get().unwrap().guest_session.guest().await.is_err(),
        "guest_session.reset() must clear the cached channel even after capture cancellation"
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
            .expect("persist running pid");
    }
    let current_revision = crate::net::OutboundRevision::initial();
    let pending_control = outbound::OutboundControl {
        revision: current_revision.clone(),
        pending: Some(outbound::PendingOutbound {
            expected: current_revision,
            candidate: crate::net::OutboundSnapshot {
                revision: crate::net::OutboundRevision::parse("pending-rev-1").unwrap(),
                policy: OutboundNetworkConfig {
                    mode: NetworkMode::Disabled,
                    allow_net: Vec::new(),
                },
            },
            process: None,
            fence: false,
        }),
        earlier: Vec::new(),
    };
    fixture
        .box_impl
        .runtime
        .box_manager
        .save_outbound_control(fixture.box_impl.id(), Some(&pending_control), None)
        .await
        .expect("persist pending outbound control");

    let error = fixture
        .box_impl
        .capture_full_checkpoint_with_platform("linux-x86_64-kvm")
        .await
        .err()
        .expect("pending outbound revision must reject full checkpoint capture");
    assert!(
        matches!(error, BoxliteError::InvalidState(ref message)
            if message.contains("outbound network update is pending")),
        "unexpected error: {error:?}"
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
        .expect("stopped box must be rejected");
    assert!(
        matches!(error, BoxliteError::InvalidState(ref message)
            if message.contains("full memory checkpoint export requires a running box")),
        "unexpected error: {error:?}"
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
        matches!(error, BoxliteError::Unsupported(ref message)
            if message == "full memory checkpoint export is not enabled on this platform"),
        "unexpected error: {error:?}"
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
        matches!(error, BoxliteError::Unsupported(ref message)
            if message == "full memory checkpoint export is not supported for boxes with secrets"),
        "{error:?}"
    );
}

#[test]
fn do_export_full_finalize_writes_v8_archive_with_outbound_disabled_and_checksums() {
    let staging_dir = tempfile::tempdir().unwrap();
    let disk_path = staging_dir.path().join("disk.qcow2");
    let vmstate_path = staging_dir.path().join(VMSTATE_FILENAME);
    let guest_rootfs_path = staging_dir.path().join(GUEST_ROOTFS_FILENAME);
    std::fs::write(&disk_path, b"container-disk-payload").unwrap();
    std::fs::write(&vmstate_path, b"vmstate-payload").unwrap();
    std::fs::write(&guest_rootfs_path, b"guest-rootfs-payload").unwrap();

    let expected_disk = sha256_file(&disk_path).unwrap();
    let expected_vmstate = sparse_sha256_file(&vmstate_path).unwrap();
    let expected_rootfs = sha256_file(&guest_rootfs_path).unwrap();

    let captured = CapturedFullCheckpoint {
        staging_dir,
        disk_path,
        vmstate_path,
        vmstate_size_bytes: 15,
        guest_rootfs_path,
        platform: "linux-x86_64-kvm",
        outbound_policy: Some(OutboundNetworkConfig {
            mode: NetworkMode::Disabled,
            allow_net: Vec::new(),
        }),
    };

    let out_dir = tempfile::tempdir().unwrap();
    let config_options = BoxOptions {
        rootfs: crate::runtime::options::RootfsSpec::Image("alpine:latest".into()),
        ..Default::default()
    };
    let archive = do_export_full_finalize(
        captured,
        Some("ckpt-box"),
        &config_options,
        "box-1",
        "container-1",
        "libkrun",
        out_dir.path(),
    )
    .unwrap();
    assert_eq!(archive.path(), out_dir.path().join("ckpt-box.boxlite"));

    let extract_dir = tempfile::tempdir().unwrap();
    let (manifest, staging) =
        extract_archive_with_manifest(archive.path(), extract_dir.path(), |m| {
            assert_eq!(m.version, MEMORY_CHECKPOINT_ARCHIVE_VERSION);
            assert_eq!(m.container_disk_checksum, expected_disk);
            let ckpt = m.memory_checkpoint.as_ref().unwrap();
            assert_eq!(ckpt.vmstate_checksum, expected_vmstate);
            assert_eq!(ckpt.guest_rootfs_checksum, expected_rootfs);
            assert_eq!(ckpt.vmstate_size_bytes, 15);
            assert_eq!(ckpt.engine, "libkrun");
            assert_eq!(ckpt.platform, "linux-x86_64-kvm");
            assert!(ckpt.outbound_disabled);
            Ok(())
        })
        .unwrap();
    assert_eq!(manifest.box_name.as_deref(), Some("ckpt-box"));
    assert_eq!(
        std::fs::read(staging.path().join(VMSTATE_FILENAME)).unwrap(),
        b"vmstate-payload"
    );
    assert_eq!(
        std::fs::read(staging.path().join(GUEST_ROOTFS_FILENAME)).unwrap(),
        b"guest-rootfs-payload"
    );
}
