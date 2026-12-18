use super::*;
use crate::vmm::vmm_socket::{self, ControlOp, VmCommand, dispatch::serve_control};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};

const WAIT: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Devices {
    paused: AtomicBool,
    stopped: AtomicBool,
    #[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
    stored: Mutex<Option<ControlMount>>,
}

impl VmControl for Devices {
    fn stop(&self) -> VmmResult<()> {
        self.stopped.store(true, Ordering::SeqCst);
        Ok(())
    }
    fn pause(&self, timeout: Duration) -> VmmResult<()> {
        assert_eq!(timeout, Duration::from_secs(10));
        self.paused.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn resume(&self) -> VmmResult<()> {
        assert!(self.paused.swap(false, Ordering::SeqCst));
        Ok(())
    }

    fn resize_disk(&self, block_id: &str, bytes: u64, timeout: Duration) -> VmmResult<u64> {
        assert_eq!(block_id, "vda");
        assert_eq!(timeout, Duration::from_secs(10));
        match bytes {
            4096 | 8192 => Ok(4096),
            16384 => Err(VmmError::Unsupported("resize_disk")),
            0 => Err(io::Error::from(io::ErrorKind::InvalidInput).into()),
            _ => Err(io::Error::from(io::ErrorKind::PermissionDenied).into()),
        }
    }

    #[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
    fn register_mount(
        &self,
        request: MountRegistration,
        directory: File,
    ) -> VmmResult<ControlMount> {
        assert_eq!(request.request_id, [7; 16]);
        assert!(directory.metadata()?.is_dir());
        let mount = ControlMount {
            source: request.source,
            target: request.target,
            read_only: request.read_only,
            export: "export".into(),
        };
        assert!(self.stored.lock().unwrap().replace(mount.clone()).is_none());
        Ok(mount)
    }

    #[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
    fn find_registered_mount(&self, id: MountRequestId) -> VmmResult<Option<ControlMount>> {
        if id != [7; 16] {
            return Err(io::Error::from_raw_os_error(libc::ENOENT).into());
        }
        Ok(self.stored.lock().unwrap().clone())
    }

    #[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
    fn list_mounts(&self) -> VmmResult<Vec<ControlMount>> {
        Ok(self.stored.lock().unwrap().iter().cloned().collect())
    }

    #[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
    fn remove_mount(&self, export: &str) -> VmmResult<()> {
        assert_eq!(export, self.stored.lock().unwrap().take().unwrap().export);
        Ok(())
    }
}

#[tokio::test]
async fn vm_contract_pause_resume_and_listener_reuse() {
    let (_dir, id, layout) = test_layout();
    let vm = reconnect_process(id, &layout, VmmKind::Libkrun, PidRecord::current()).await;
    let path = layout.sockets().vmm_sock();
    for _ in 0..2 {
        let (tx, rx) = mpsc::channel::<()>();
        let devices = Arc::new(Devices::default());
        let control = devices.clone();
        let listener = serve_control(&path, VmmKind::Libkrun, move || {
            let _keep_alive = &tx;
            Some(control.clone())
        })
        .unwrap();
        vm.pause(WAIT).await.unwrap();
        assert!(devices.paused.load(Ordering::SeqCst));
        vm.resume().await.unwrap();
        assert!(!devices.paused.load(Ordering::SeqCst));
        drop(listener);
        assert_eq!(
            rx.recv_timeout(WAIT),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }
    layout.cleanup().unwrap();
}

#[test]
fn vm_contract_libkrun_listener_rejects_native_devices() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vmm.sock");
    let _listener = serve_control(&path, VmmKind::Libkrun, || {
        Some(Arc::new(Devices::default()))
    })
    .unwrap();
    let assert_unsupported = |op| {
        let result = vmm_socket::exchange(&path, op, &[], WAIT).unwrap();
        assert!(matches!(
            result,
            Err(vmm_socket::ControlError::Unsupported(_))
        ));
    };
    assert_unsupported(ControlOp::ResizeDisk {
        block_id: "vda".into(),
        bytes: 4096,
    });
    #[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
    assert_unsupported(ControlOp::ListMounts);
}

#[test]
fn vm_contract_dispatch_attach_disk_respects_engine_capabilities_and_errors() {
    use crate::vmm::DiskFormat;

    let dir = tempfile::tempdir().unwrap();
    let libkrun_path = dir.path().join("libkrun.sock");
    let _libkrun = serve_control(&libkrun_path, VmmKind::Libkrun, || {
        Some(Arc::new(Devices::default()))
    })
    .unwrap();
    let file = tempfile::tempfile().unwrap();
    let result = vmm_socket::exchange(
        &libkrun_path,
        ControlOp::AttachDisk {
            block_id: "vda".into(),
            formats: vec![DiskFormat::Raw],
        },
        std::slice::from_ref(&file),
        WAIT,
    )
    .unwrap();
    assert!(
        matches!(result, Err(vmm_socket::ControlError::Unsupported(_))),
        "libkrun must reject AttachDisk, got {result:?}"
    );

    let native_path = dir.path().join("native.sock");
    let _native = serve_control(&native_path, VmmKind::Native, || {
        Some(Arc::new(Devices::default()))
    })
    .unwrap();
    let result = vmm_socket::exchange(
        &native_path,
        ControlOp::AttachDisk {
            block_id: "vda".into(),
            formats: vec![DiskFormat::Raw],
        },
        std::slice::from_ref(&file),
        WAIT,
    )
    .unwrap();
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    assert_eq!(
        result,
        Err(vmm_socket::ControlError::Unsupported("attach_disk".into()))
    );
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    assert_eq!(
        result,
        Err(vmm_socket::ControlError::Unsupported(
            "device control".into()
        ))
    );

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        struct Attacher;
        impl VmControl for Attacher {
            fn attach_disk(
                &self,
                block_id: &str,
                layers: Vec<(File, DiskFormat)>,
                timeout: Duration,
            ) -> VmmResult<u64> {
                assert_eq!(timeout, Duration::from_secs(10));
                assert_eq!(layers.len(), 2);
                assert_eq!(layers[0].1, DiskFormat::Qcow2);
                assert_eq!(layers[1].1, DiskFormat::Raw);
                match block_id {
                    "vda" => Ok(64 * 1024 * 1024),
                    "bound" => Err(io::Error::new(io::ErrorKind::AlreadyExists, "busy").into()),
                    "bad" => Err(io::Error::from(io::ErrorKind::InvalidData).into()),
                    _ => Err(io::Error::from(io::ErrorKind::PermissionDenied).into()),
                }
            }
        }
        let path = dir.path().join("attach.sock");
        let _listener = serve_control(&path, VmmKind::Native, || Some(Arc::new(Attacher))).unwrap();
        let f1 = tempfile::tempfile().unwrap();
        let f2 = tempfile::tempfile().unwrap();
        let op = |id: &str| ControlOp::AttachDisk {
            block_id: id.into(),
            formats: vec![DiskFormat::Qcow2, DiskFormat::Raw],
        };
        assert_eq!(
            vmm_socket::exchange(
                &path,
                op("vda"),
                &[f1.try_clone().unwrap(), f2.try_clone().unwrap()],
                WAIT
            )
            .unwrap(),
            Ok(vmm_socket::ControlReply::DiskSize(64 * 1024 * 1024))
        );
        assert!(matches!(
            vmm_socket::exchange(
                &path,
                op("bound"),
                &[f1.try_clone().unwrap(), f2.try_clone().unwrap()],
                WAIT
            )
            .unwrap(),
            Err(vmm_socket::ControlError::AlreadyBound(_))
        ));
        assert!(matches!(
            vmm_socket::exchange(
                &path,
                op("bad"),
                &[f1.try_clone().unwrap(), f2.try_clone().unwrap()],
                WAIT
            )
            .unwrap(),
            Err(vmm_socket::ControlError::InvalidInput(_))
        ));
        assert!(matches!(
            vmm_socket::exchange(&path, op("denied"), &[f1, f2], WAIT).unwrap(),
            Err(vmm_socket::ControlError::InvalidInput(_))
        ));
    }
}

#[test]
fn vm_contract_replacement_listener_survives_old_request_completion() {
    struct Blocked(mpsc::Sender<()>, Mutex<mpsc::Receiver<()>>);
    impl VmControl for Blocked {
        fn pause(&self, _: Duration) -> VmmResult<()> {
            self.0.send(()).unwrap();
            self.1.lock().unwrap().recv_timeout(WAIT).unwrap();
            Ok(())
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vmm.sock");
    let (entered, busy) = mpsc::channel();
    let (release, blocked) = mpsc::channel();
    let (owner, closed) = mpsc::channel::<()>();
    let old = Arc::new(Blocked(entered, Mutex::new(blocked)));
    let listener = serve_control(&path, VmmKind::Libkrun, move || {
        let _keep_alive = &owner;
        Some(old.clone())
    })
    .unwrap();
    let request = |command| {
        vmm_socket::exchange(&path, ControlOp::Vm { command }, &[], WAIT)
            .unwrap()
            .unwrap()
    };
    std::thread::scope(|scope| {
        let first = scope.spawn(|| request(VmCommand::Pause));
        busy.recv_timeout(WAIT).unwrap();
        drop(listener);
        let next = Arc::new(Devices::default());
        let control = next.clone();
        let _replacement =
            serve_control(&path, VmmKind::Libkrun, move || Some(control.clone())).unwrap();
        request(VmCommand::Pause);
        assert!(next.paused.load(Ordering::SeqCst));
        release.send(()).unwrap();
        first.join().unwrap();
        assert_eq!(
            closed.recv_timeout(WAIT),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        request(VmCommand::Resume);
        assert!(!next.paused.load(Ordering::SeqCst));
    });
}

#[tokio::test]
async fn vm_contract_pause_deadline_does_not_cancel_control() {
    struct Slow(Mutex<mpsc::Receiver<()>>, mpsc::Sender<()>);
    impl VmControl for Slow {
        fn pause(&self, _: Duration) -> VmmResult<()> {
            self.0.lock().unwrap().recv_timeout(WAIT).unwrap();
            self.1.send(()).unwrap();
            Ok(())
        }

        fn resize_disk(&self, _: &str, bytes: u64, timeout: Duration) -> VmmResult<u64> {
            assert_eq!(timeout, Duration::from_secs(10));
            self.pause(timeout)?;
            Ok(bytes)
        }
    }
    let (_dir, id, layout) = test_layout();
    let vm = reconnect_process(id, &layout, VmmKind::Native, PidRecord::current()).await;
    let (release, block) = mpsc::channel();
    let (done, finished) = mpsc::channel();
    let control = Arc::new(Slow(Mutex::new(block), done));
    let _listener = serve_control(&layout.sockets().vmm_sock(), VmmKind::Native, move || {
        Some(control.clone())
    })
    .unwrap();
    assert!(
        matches!(vm.pause(Duration::from_millis(200)).await, Err(VmmError::Io(e)) if e.kind() == io::ErrorKind::TimedOut)
    );
    release.send(()).unwrap();
    finished.recv_timeout(WAIT).unwrap();
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        assert!(matches!(
            vm.resize_disk(4096, Duration::from_millis(200)).await,
            Err(VmmError::Io(e)) if e.kind() == io::ErrorKind::TimedOut
        ));
        release.send(()).unwrap();
        finished.recv_timeout(WAIT).unwrap();
    }
    unsupported(vm.resume().await);
    layout.cleanup().unwrap();
}

#[test]
fn vm_contract_save_is_unsupported() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vmm.sock");
    let _listener = serve_control(&path, VmmKind::Libkrun, || {
        Some(Arc::new(Devices::default()))
    })
    .unwrap();
    let op = ControlOp::Vm {
        command: VmCommand::Save,
    };
    assert!(matches!(
        vmm_socket::exchange(&path, op, &[], WAIT).unwrap(),
        Err(vmm_socket::ControlError::Unsupported(_))
    ));
}
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[tokio::test]
async fn vm_contract_device_roundtrip() {
    let (_dir, id, layout) = test_layout();
    let process = PidRecord::current();
    let vm = reconnect_process(id, &layout, VmmKind::Native, process).await;
    let timeout = Duration::from_secs(5);
    assert!(matches!(
        vm.resize_disk(4096, timeout).await,
        Err(VmmError::Unavailable(_))
    ));
    #[cfg(feature = "native")]
    assert!(matches!(
        vm.list_mounts().await,
        Err(VmmError::Unavailable(_))
    ));
    let devices = Arc::new(Devices::default());
    let _listener = serve_control(&layout.sockets().vmm_sock(), VmmKind::Native, move || {
        Some(devices.clone())
    })
    .unwrap();
    for bytes in [0, 1] {
        assert!(matches!(
            vm.resize_disk(bytes, timeout).await,
            Err(VmmError::Runtime(
                boxlite_shared::BoxliteError::InvalidArgument(_)
            ))
        ));
    }
    assert!(matches!(
        vm.resize_disk(4096, Duration::MAX).await,
        Err(VmmError::Runtime(
            boxlite_shared::BoxliteError::InvalidArgument(_)
        ))
    ));
    assert_eq!(vm.resize_disk(4096, timeout).await.unwrap(), 4096);
    assert_eq!(vm.resize_disk(8192, timeout).await.unwrap(), 4096);
    unsupported(vm.resize_disk(16384, timeout).await);
    #[cfg(feature = "native")]
    {
        let mount = vm
            .register_mount(registration(), File::open(_dir.path()).unwrap())
            .await
            .unwrap();
        assert_eq!(mount.source, "/host");
        assert_eq!(mount.target, "/guest");
        assert!(mount.read_only);
        assert_eq!(
            vm.find_registered_mount([7; 16]).await.unwrap(),
            Some(mount.clone())
        );
        assert_eq!(vm.list_mounts().await.unwrap(), vec![mount]);
        assert!(
            matches!(vm.find_registered_mount([9;16]).await, Err(VmmError::Io(err)) if err.raw_os_error()==Some(libc::ENOENT))
        );
        vm.remove_mount("export").await.unwrap();
        assert_eq!(vm.find_registered_mount([7; 16]).await.unwrap(), None);
    }
    #[cfg(not(feature = "native"))]
    unsupported(vm.list_mounts().await);
    layout.cleanup().unwrap();
}

#[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
#[tokio::test]
async fn vm_contract_mount_recovers_an_unconfirmed_registration_without_replay() {
    struct Unconfirmed(Devices);
    impl VmControl for Unconfirmed {
        fn register_mount(
            &self,
            request: MountRegistration,
            directory: File,
        ) -> VmmResult<ControlMount> {
            self.0.register_mount(request, directory)?;
            Err(io::Error::from_raw_os_error(libc::ETIMEDOUT).into())
        }

        fn find_registered_mount(&self, id: MountRequestId) -> VmmResult<Option<ControlMount>> {
            self.0.find_registered_mount(id)
        }
    }
    let (dir, id, layout) = test_layout();
    let vm = reconnect_process(id, &layout, VmmKind::Native, PidRecord::current()).await;
    let control = Arc::new(Unconfirmed(Devices::default()));
    let _listener = serve_control(&layout.sockets().vmm_sock(), VmmKind::Native, move || {
        Some(control.clone())
    })
    .unwrap();
    let request = registration();
    let id = request.request_id;
    let result = vm
        .register_mount(request, File::open(dir.path()).unwrap())
        .await;
    assert!(matches!(result, Err(VmmError::Io(e)) if e.raw_os_error() == Some(libc::ETIMEDOUT)));
    assert_eq!(
        vm.find_registered_mount(id).await.unwrap().unwrap().export,
        "export"
    );
    layout.cleanup().unwrap();
}

#[test]
fn stop_request_waits_for_control_acknowledgment() {
    use crate::vmm::vmm_socket::{ControlReply, VmReply};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vmm.sock");
    let vm = Arc::new(Devices::default());
    let control = vm.clone();
    let _listener = serve_control(&path, VmmKind::Libkrun, move || Some(control.clone())).unwrap();
    let op = ControlOp::Vm {
        command: VmCommand::Stop,
    };
    assert_eq!(
        vmm_socket::request(&path, op, WAIT).unwrap(),
        ControlReply::Vm(VmReply::StopRequested)
    );
    assert!(vm.stopped.load(Ordering::SeqCst));
}

#[tokio::test]
async fn sdk_shutdown_requires_a_live_control_acknowledgment() {
    let (_dir, id, layout) = test_layout();
    let handle = reconnect_process(id, &layout, VmmKind::Native, PidRecord::current()).await;
    assert!(!handle.request_shutdown(WAIT).await);
    let devices = Arc::new(Devices::default());
    let control = devices.clone();
    let path = layout.sockets().vmm_sock();
    let listener = serve_control(&path, VmmKind::Native, move || Some(control.clone())).unwrap();
    assert!(handle.request_shutdown(WAIT).await);
    assert!(devices.stopped.swap(false, Ordering::SeqCst));
    std::fs::remove_file(layout.pid_file_path()).unwrap();
    assert!(!handle.request_shutdown(WAIT).await);
    assert!(!devices.stopped.load(Ordering::SeqCst));
    drop(listener);
    layout.cleanup().unwrap();
}

#[tokio::test]
async fn stale_sync_stop_sends_nothing_to_replacement() {
    check_stale_stop(true).await;
}

#[tokio::test]
async fn stale_async_stop_sends_nothing_to_replacement() {
    check_stale_stop(false).await;
}

async fn check_stale_stop(sync: bool) {
    use nix::{sys::stat::Mode, unistd::mkfifo};
    use std::io::Write;
    use tokio::{io::AsyncReadExt, net::UnixListener};

    let (_dir, id, layout) = test_layout();
    let mut child = std::process::Command::new("cat")
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let original = PidRecord {
        pid: child.id(),
        start_time: crate::util::process_start_time(child.id()),
    };
    let vm = reconnect_process(id, &layout, VmmKind::Native, original).await;
    let path = layout.sockets().vmm_sock();
    let old = UnixListener::bind(&path).unwrap();
    let pid = layout.pid_file_path();
    let record = std::fs::read(&pid).unwrap();
    std::fs::remove_file(&pid).unwrap();
    mkfifo(&pid, Mode::S_IRUSR | Mode::S_IWUSR).unwrap();
    let stop = if sync {
        tokio::task::spawn_blocking(move || vm.stop_with_timeout(WAIT).is_err())
    } else {
        tokio::spawn(async move { vm.stop_after_guest(None).await.is_err() })
    };

    // The first verification has opened the old record. Publish the new
    // generation before letting that read finish with the original identity.
    use std::os::unix::fs::OpenOptionsExt;
    let mut writer = tokio::time::timeout(WAIT, async {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).custom_flags(libc::O_NONBLOCK);
        loop {
            match options.open(&pid) {
                Err(err) if err.raw_os_error() == Some(libc::ENXIO) => {
                    tokio::task::yield_now().await
                }
                result => break result.unwrap(),
            }
        }
    })
    .await
    .unwrap();
    std::fs::remove_file(&pid).unwrap();
    let mut buf = [0; 128];
    let len = PidRecord::current().encode(&mut buf);
    std::fs::write(&pid, &buf[..len]).unwrap();
    drop(old);
    std::fs::remove_file(&path).unwrap();
    let replacement = UnixListener::bind(&path).unwrap();
    writer.write_all(&record).unwrap();
    drop(writer);

    if sync {
        assert!(stop.await.unwrap());
        assert!(child.try_wait().unwrap().is_none());
        drop(child.stdin.take());
        child.wait().unwrap();
        drop(replacement);
        layout.cleanup().unwrap();
        return;
    }
    let (mut peer, _) = tokio::time::timeout(WAIT, replacement.accept())
        .await
        .unwrap()
        .unwrap();
    let mut byte = [0];
    let received = tokio::time::timeout(WAIT, peer.read(&mut byte))
        .await
        .unwrap()
        .unwrap();
    drop(peer);
    let rejected = stop.await.unwrap();
    drop(child.stdin.take());
    child.wait().unwrap();
    drop(replacement);
    layout.cleanup().unwrap();
    assert_eq!(received, 0, "replacement received byte {byte:?}");
    assert!(rejected);
}
