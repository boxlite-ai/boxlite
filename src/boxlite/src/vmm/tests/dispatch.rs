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
        let listener = serve_control(
            &path,
            layout.tmp_dir().as_path(),
            VmmKind::Libkrun,
            move || {
                let _keep_alive = &tx;
                Some(control.clone())
            },
        )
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
    let _listener = serve_control(&path, dir.path(), VmmKind::Libkrun, || {
        Some(Arc::new(Devices::default()))
    })
    .unwrap();
    let assert_unsupported = |op| {
        let result = vmm_socket::exchange(&path, op, None, WAIT).unwrap();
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
    let listener = serve_control(&path, dir.path(), VmmKind::Libkrun, move || {
        let _keep_alive = &owner;
        Some(old.clone())
    })
    .unwrap();
    let request = |command| {
        vmm_socket::exchange(&path, ControlOp::Vm { command }, None, WAIT)
            .unwrap()
            .unwrap()
    };
    std::thread::scope(|scope| {
        let first = scope.spawn(|| request(VmCommand::Pause));
        busy.recv_timeout(WAIT).unwrap();
        drop(listener);
        let next = Arc::new(Devices::default());
        let control = next.clone();
        let _replacement = serve_control(&path, dir.path(), VmmKind::Libkrun, move || {
            Some(control.clone())
        })
        .unwrap();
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

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn cancelled_cpu_write_never_reaches_the_shim() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let (_dir, id, layout) = test_layout();
        let vm = reconnect_process(id, &layout, VmmKind::Native, PidRecord::current()).await;
        let (tx, calls) = mpsc::channel();
        let path = layout.sockets().vmm_sock();
        let _listener = serve_control(&path, VmmKind::Native, move || {
            tx.send(()).unwrap();
            Some(Arc::new(Devices::default()))
        })
        .unwrap();
        // Hold the only blocking thread past the outer resize timeout.
        let (release, block) = mpsc::channel();
        let occupied = tokio::task::spawn_blocking(move || block.recv_timeout(WAIT).unwrap());
        assert!(
            tokio::time::timeout(Duration::from_millis(20), vm.set_vcpu_count(2, WAIT))
                .await
                .is_err()
        );
        release.send(()).unwrap();
        occupied.await.unwrap();
        vm.pause(WAIT).await.unwrap();
        assert_eq!(calls.try_iter().count(), 1, "only pause should arrive");
        layout.cleanup().unwrap();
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
    let _listener = serve_control(
        &layout.sockets().vmm_sock(),
        &layout.tmp_dir(),
        VmmKind::Native,
        move || Some(control.clone()),
    )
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
fn vm_contract_save_publishes_dual_files_and_maps_typed_errors() {
    use crate::litebox::archive::{MEMORY_FILENAME, STATE_FILENAME};
    use crate::vmm::checkpoint::checkpoint_capture_dir;
    use crate::vmm::vmm_socket::{
        ControlError, ControlReply, VmReply, dispatch::serve_control_for_test,
    };
    use std::os::unix::fs::PermissionsExt;

    struct Saving;
    impl VmControl for Saving {
        fn save_checkpoint(&self, target: &CheckpointTarget) -> VmmResult<()> {
            std::fs::write(&target.state_path, b"saved-state")?;
            std::fs::write(&target.memory_path, b"saved-memory")?;
            Ok(())
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = tmp.path().join("vmm.sock");
    let _listener = serve_control_for_test(
        &path,
        tmp.path(),
        EngineCapabilities {
            checkpoint_export: true,
            ..Default::default()
        },
        || Some(Arc::new(Saving)),
    )
    .unwrap();
    let reply = vmm_socket::exchange(
        &path,
        ControlOp::Vm {
            command: VmCommand::Save,
        },
        None,
        WAIT,
    )
    .unwrap();
    assert_eq!(reply, Ok(ControlReply::Vm(VmReply::Saved)));
    let slot = checkpoint_capture_dir(tmp.path());
    assert_eq!(
        std::fs::read(slot.join(STATE_FILENAME)).unwrap(),
        b"saved-state"
    );
    assert_eq!(
        std::fs::read(slot.join(MEMORY_FILENAME)).unwrap(),
        b"saved-memory"
    );

    struct Failing;
    impl VmControl for Failing {
        fn pause(&self, _: Duration) -> VmmResult<()> {
            Err(io::Error::new(io::ErrorKind::TimedOut, "pause deadline").into())
        }
        fn resume(&self) -> VmmResult<()> {
            Err(boxlite_shared::BoxliteError::InvalidState("not paused".into()).into())
        }
    }
    let fail_path = tmp.path().join("fail.sock");
    let _fail_listener = serve_control(&fail_path, tmp.path(), VmmKind::Native, || {
        Some(Arc::new(Failing))
    })
    .unwrap();
    assert!(matches!(
        vmm_socket::exchange(
            &fail_path,
            ControlOp::Vm {
                command: VmCommand::Pause,
            },
            None,
            WAIT,
        )
        .unwrap(),
        Err(ControlError::TimedOut(msg)) if msg.contains("pause deadline")
    ));
    assert!(matches!(
        vmm_socket::exchange(
            &fail_path,
            ControlOp::Vm {
                command: VmCommand::Resume,
            },
            None,
            WAIT,
        )
        .unwrap(),
        Err(ControlError::InvalidState(msg)) if msg == "not paused"
    ));

    struct CancelledPause;
    impl VmControl for CancelledPause {
        fn pause(&self, _: Duration) -> VmmResult<()> {
            Err(VmmError::PauseCancelled(
                "pause: timed out before taking effect and was cancelled".into(),
            ))
        }
    }
    let cancel_path = tmp.path().join("cancel.sock");
    let _cancel_listener = serve_control(&cancel_path, tmp.path(), VmmKind::Native, || {
        Some(Arc::new(CancelledPause))
    })
    .unwrap();
    assert!(matches!(
        vmm_socket::exchange(
            &cancel_path,
            ControlOp::Vm {
                command: VmCommand::Pause,
            },
            None,
            WAIT,
        )
        .unwrap(),
        Err(ControlError::PauseCancelled(msg))
            if msg.contains("pause") && msg.contains("cancelled")
    ));
}

#[test]
fn vm_contract_save_is_unsupported() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = dir.path().join("vmm.sock");
    let _listener = serve_control(&path, dir.path(), VmmKind::Libkrun, || {
        Some(Arc::new(Devices::default()))
    })
    .unwrap();
    let op = ControlOp::Vm {
        command: VmCommand::Save,
    };
    assert!(matches!(
        vmm_socket::exchange(&path, op, None, WAIT).unwrap(),
        Err(vmm_socket::ControlError::Unsupported(_))
    ));
    assert!(!dir.path().join(".checkpoint.tmp").exists());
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
    let _listener = serve_control(
        &layout.sockets().vmm_sock(),
        &layout.tmp_dir(),
        VmmKind::Native,
        move || Some(devices.clone()),
    )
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
    let _listener = serve_control(
        &layout.sockets().vmm_sock(),
        &layout.tmp_dir(),
        VmmKind::Native,
        move || Some(control.clone()),
    )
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
    let _listener = serve_control(&path, dir.path(), VmmKind::Libkrun, move || {
        Some(control.clone())
    })
    .unwrap();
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
    let listener = serve_control(&path, &layout.tmp_dir(), VmmKind::Native, move || {
        Some(control.clone())
    })
    .unwrap();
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
