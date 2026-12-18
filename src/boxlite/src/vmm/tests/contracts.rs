use super::*;
use crate::vmm::tests::instance_spec as spec;

struct Empty;
impl VmControl for Empty {}

struct Reporting;
impl VmControl for Reporting {
    fn memory_status(&self, _: Duration) -> VmmResult<MemoryStatus> {
        Ok(MemoryStatus {
            boot_mib: 512,
            max_mib: 2048,
            target_mib: 1024,
            plugged_mib: Some(768),
            mapped_mib: None,
        })
    }
}

fn registration() -> MountRegistration {
    MountRegistration {
        source: "/host".into(),
        target: "/guest".into(),
        request_id: [7; 16],
        read_only: true,
    }
}

fn unsupported<T>(result: VmmResult<T>) {
    assert!(matches!(result, Err(VmmError::Unsupported(_))));
}

#[test]
fn vm_contract_all_controls_are_optional() {
    let vm: &dyn VmControl = &Empty;
    let timeout = Duration::ZERO;
    unsupported(vm.status());
    unsupported(vm.pause(timeout));
    unsupported(vm.resume());
    unsupported(vm.stop());
    unsupported(vm.resize_disk("vda", 4096, timeout));
    unsupported(vm.attach_disk("vda", Vec::new(), timeout));
    unsupported(vm.register_mount(registration(), File::open(".").unwrap()));
    unsupported(vm.find_registered_mount([7; 16]));
    unsupported(vm.list_mounts());
    unsupported(vm.remove_mount("export"));
    unsupported(vm.set_memory_target_mib(1024, timeout));
    unsupported(vm.memory_status(timeout));
    unsupported(vm.set_vcpu_count(2, timeout));
    unsupported(vm.vcpu_status());
    unsupported(vm.save_checkpoint(&CheckpointTarget("checkpoint".into())));
    let reporting: &dyn VmControl = &Reporting;
    unsupported(reporting.stop());
    let status = reporting.memory_status(timeout).unwrap();
    assert_eq!(status.target_mib, 1024);
    assert_eq!(status.plugged_mib, Some(768));
    assert_eq!(status.mapped_mib, None);
}

use std::sync::mpsc;

struct Stop(mpsc::Sender<()>);
impl VmControl for Stop {
    fn stop(&self) -> VmmResult<()> {
        self.0.send(()).unwrap();
        Ok(())
    }
}

struct Blocking;
impl VmInstance for Blocking {
    fn create(_: InstanceSpec) -> VmmResult<Self> {
        Ok(Self)
    }
    fn run(self: Box<Self>, ctx: RunContext) -> VmmResult<VmExitReason> {
        let (tx, rx) = mpsc::channel();
        ctx.register_control(Arc::new(Stop(tx)))?;
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        Ok(VmExitReason::StopRequested)
    }
}

#[test]
fn vm_contract_shared_stop_while_instance_is_running() {
    let vm: Box<dyn VmInstance> = Box::new(Blocking::create(spec()).unwrap());
    let (tx, rx) = mpsc::channel::<Arc<dyn VmControl>>();
    let thread = std::thread::spawn(move || rx.recv().unwrap().stop().unwrap());
    let reason = vm
        .run(RunContext::new(move |control| {
            tx.send(control).unwrap();
            Ok(())
        }))
        .unwrap();
    thread.join().unwrap();
    assert_eq!(reason, VmExitReason::StopRequested);
}

#[test]
fn vm_contract_listener_failure_preserves_signal_control() {
    let (tx, rx) = mpsc::channel();
    let (signal, retained) = mpsc::channel();
    let ctx = RunContext::new(move |control| {
        signal.send(control).unwrap();
        Err(io::Error::from_raw_os_error(libc::EADDRINUSE).into())
    });
    assert!(
        matches!(ctx.register_control(Arc::new(Stop(tx))), Err(VmmError::Io(error)) if error.raw_os_error() == Some(libc::EADDRINUSE))
    );
    retained.recv().unwrap().stop().unwrap();
    rx.try_recv().unwrap();
}

#[test]
fn vm_contract_control_registration_is_optional() {
    struct Passive;
    impl VmInstance for Passive {
        fn create(_: InstanceSpec) -> VmmResult<Self> {
            Ok(Self)
        }
        fn run(self: Box<Self>, _: RunContext) -> VmmResult<VmExitReason> {
            Ok(VmExitReason::GuestShutdown)
        }
    }
    let vm: Box<dyn VmInstance> = Box::new(Passive::create(spec()).unwrap());
    assert_eq!(
        vm.run(RunContext::new(|_| panic!("unexpected registration")))
            .unwrap(),
        VmExitReason::GuestShutdown
    );
}

use crate::{
    BoxID, BoxIDMint,
    runtime::{
        layout::{BoxFilesystemLayout, FsLayoutConfig},
        options::BoxOptions,
    },
    util::{PidFileReader, PidRecord},
    vmm::controller::ShimController,
};

fn test_layout() -> (tempfile::TempDir, BoxID, BoxFilesystemLayout) {
    let dir = tempfile::tempdir().unwrap();
    let id = BoxIDMint::mint();
    let layout = BoxFilesystemLayout::new(
        dir.path().join(id.as_str()),
        FsLayoutConfig::without_bind_mount(),
        false,
    );
    layout.prepare().unwrap();
    (dir, id, layout)
}

async fn reconnect_process(
    id: BoxID,
    layout: &BoxFilesystemLayout,
    engine: VmmKind,
    process: PidRecord,
) -> VmHandle {
    let mut buf = [0; 128];
    let len = process.encode(&mut buf);
    std::fs::write(layout.pid_file_path(), &buf[..len]).unwrap();
    VmHandle::reconnect(VmIdentity {
        box_id: id,
        layout: layout.clone(),
        engine,
        process,
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn vm_contract_start_and_reconnect() {
    let (dir, id, layout) = test_layout();
    let mut options = BoxOptions::default();
    options.advanced.security = crate::jailer::SecurityOptions::disabled();
    let binary = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|d| d.join("yes"))
        .find(|p| p.is_file())
        .unwrap();
    let ctx = ShimController::new(
        binary,
        VmmKind::Libkrun,
        id.clone(),
        options,
        layout.clone(),
    )
    .unwrap();
    assert!(VmHandle::start(&ctx, spec()).await.is_err());
    let mut boot = spec();
    boot.box_id = id.to_string();
    boot.hotplug_mib = 128;
    unsupported(VmHandle::start(&ctx, boot).await);
    let mut boot = spec();
    boot.box_id = id.to_string();
    boot.home_dir = dir.path().to_owned();
    boot.transport = boxlite_shared::BoxTransport::Unix {
        socket_path: dir.path().join("guest.sock"),
    };
    let vm = VmHandle::start(&ctx, boot).await.unwrap();
    let process = PidFileReader::at(layout.pid_file_path()).read().unwrap();
    let mut identity = VmIdentity {
        box_id: id,
        layout: layout.clone(),
        engine: VmmKind::Libkrun,
        process,
    };
    let attached = VmHandle::reconnect(identity.clone()).await.unwrap();
    assert_eq!(attached.pid(), vm.pid());
    assert!(attached.metrics().await.unwrap().memory_bytes.is_some());
    identity.process.start_time = None;
    assert!(VmHandle::reconnect(identity.clone()).await.is_err());
    identity.process.start_time = Some(process.start_time.unwrap().wrapping_add(1));
    assert!(VmHandle::reconnect(identity.clone()).await.is_err());
    identity.process = process;
    identity.box_id = BoxIDMint::mint();
    assert!(VmHandle::reconnect(identity).await.is_err());
    let pid_path = layout.pid_file_path();
    let original = std::fs::read(&pid_path).unwrap();
    std::fs::write(&pid_path, b"invalid").unwrap();
    assert!(attached.stop().await.is_err());
    std::fs::write(&pid_path, original).unwrap();
    drop(attached);
    let timeout = Duration::from_millis(10);
    assert!(tokio::time::timeout(timeout, vm.wait_exit()).await.is_err());
    assert!(crate::util::is_process_alive(vm.pid()));
    assert!(matches!(
        vm.pause(timeout).await,
        Err(VmmError::Unavailable(_))
    ));
    assert!(matches!(vm.resume().await, Err(VmmError::Unavailable(_))));
    unsupported(vm.set_memory_target_mib(1024, timeout).await);
    unsupported(vm.memory_status(timeout).await);
    unsupported(vm.set_vcpu_count(2, timeout).await);
    unsupported(vm.vcpu_status().await);
    unsupported(
        vm.save_checkpoint(&CheckpointTarget(dir.path().to_owned()), timeout)
            .await,
    );
    unsupported(vm.resize_disk(4096, timeout).await);
    unsupported(vm.list_mounts().await);
    let waiter = vm.clone();
    let (exit, stop) = tokio::join!(waiter.wait_exit(), vm.stop());
    stop.unwrap();
    assert_eq!(exit.unwrap(), VmExitReason::Unknown);
    assert!(crate::util::process_start_time(vm.pid()).is_none());
    vm.stop().await.unwrap();
    layout.cleanup().unwrap();
}

#[tokio::test]
async fn vm_contract_reconnected_stop_reaps_a_naturally_exited_child() {
    check_reconnected_stop(true).await;
}

#[tokio::test]
async fn vm_contract_reconnected_stop_reaps_a_live_child() {
    check_reconnected_stop(false).await;
}

async fn check_reconnected_stop(natural_exit: bool) {
    let (_dir, id, layout) = test_layout();
    let mut child = std::process::Command::new("cat")
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let process = PidRecord {
        pid: child.id(),
        start_time: crate::util::process_start_time(child.id()),
    };
    let vm = reconnect_process(id, &layout, VmmKind::Libkrun, process).await;
    if natural_exit {
        drop(child.stdin.take());
        assert_eq!(vm.wait_exit().await.unwrap(), VmExitReason::Unknown);
    }
    let socket = std::os::unix::net::UnixListener::bind(layout.sockets().vmm_sock()).unwrap();
    socket.set_nonblocking(true).unwrap();
    vm.stop().await.unwrap();
    assert_eq!(
        socket.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert_eq!(child.wait().unwrap_err().raw_os_error(), Some(libc::ECHILD));
    vm.clone().stop().await.unwrap();
    layout.cleanup().unwrap();
}

#[tokio::test]
async fn only_runtime_recovery_accepts_an_original_pid_only_record() {
    let (_dir, id, layout) = test_layout();
    let pid = std::process::id();
    std::fs::write(layout.pid_file_path(), pid.to_string()).unwrap();
    let identity = VmIdentity {
        box_id: id,
        layout: layout.clone(),
        engine: VmmKind::Native,
        process: PidRecord {
            pid,
            start_time: None,
        },
    };
    assert!(VmHandle::reconnect(identity.clone()).await.is_err());
    let vm = VmHandle::attach(identity).unwrap();
    assert!(vm.is_running());
    std::fs::write(layout.pid_file_path(), "invalid").unwrap();
    assert!(!vm.is_running());
    assert!(vm.metrics().await.is_err());
    layout.cleanup().unwrap();
}

#[tokio::test]
async fn acknowledged_stop_still_reaps_a_launcher_that_does_not_exit() {
    check_stop_fallback(false).await;
}

#[tokio::test]
async fn blocked_stop_can_finish_after_signal_fallback_reaps_the_launcher() {
    check_stop_fallback(true).await;
}

async fn check_stop_fallback(blocked: bool) {
    use crate::vmm::vmm_socket::dispatch::serve_control;
    struct DelayedStop {
        release: std::sync::Mutex<mpsc::Receiver<()>>,
        done: mpsc::Sender<()>,
    }
    impl VmControl for DelayedStop {
        fn stop(&self) -> VmmResult<()> {
            self.release
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            self.done.send(()).unwrap();
            Ok(())
        }
    }
    let (_dir, id, layout) = test_layout();
    let mut child = std::process::Command::new("cat")
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let process = PidRecord {
        pid: child.id(),
        start_time: crate::util::process_start_time(child.id()),
    };
    let vm = reconnect_process(id, &layout, VmmKind::Native, process).await;
    let (tx, rx) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let control = Arc::new(DelayedStop {
        release: std::sync::Mutex::new(gate),
        done: tx,
    });
    let listener = serve_control(&layout.sockets().vmm_sock(), VmmKind::Native, move || {
        Some(control.clone())
    })
    .unwrap();
    if !blocked {
        release.send(()).unwrap();
    }
    let budget = Duration::from_secs(1);
    tokio::time::timeout(budget, vm.stop_after_guest(Some(budget)))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(child.wait().unwrap_err().raw_os_error(), Some(libc::ECHILD));
    if blocked {
        release.send(()).unwrap();
    }
    rx.recv_timeout(budget).unwrap();
    vm.stop_with_timeout(Duration::ZERO).unwrap();
    drop(listener);
    layout.cleanup().unwrap();
}

#[tokio::test]
async fn synchronous_cleanup_preserves_guest_shutdown_via_signal() {
    check_unconfirmed_shutdown(true).await;
}

#[tokio::test]
async fn public_stop_preserves_guest_shutdown_via_signal() {
    check_unconfirmed_shutdown(false).await;
}

async fn check_unconfirmed_shutdown(sync: bool) {
    use crate::vmm::vmm_socket::dispatch::serve_control;

    let (_dir, id, layout) = test_layout();
    let mut child = std::process::Command::new("cat")
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let process = PidRecord {
        pid: child.id(),
        start_time: crate::util::process_start_time(child.id()),
    };
    let vm = reconnect_process(id, &layout, VmmKind::Native, process).await;
    let (tx, rx) = mpsc::channel();
    let control = Arc::new(Stop(tx));
    let listener = serve_control(&layout.sockets().vmm_sock(), VmmKind::Native, move || {
        Some(control.clone())
    })
    .unwrap();
    if sync {
        vm.stop_with_timeout(Duration::from_secs(2)).unwrap();
    } else {
        vm.stop().await.unwrap();
    }
    assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Empty));
    assert_eq!(child.wait().unwrap_err().raw_os_error(), Some(libc::ECHILD));
    drop(listener);
    layout.cleanup().unwrap();
}

#[path = "dispatch.rs"]
mod dispatch;

#[tokio::test]
async fn vm_contract_handler_adapter_stops_the_recorded_run_synchronously() {
    use crate::vmm::controller::VmmHandler;

    let (_dir, id, layout) = test_layout();
    let mut child = std::process::Command::new("cat")
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let process = PidRecord {
        pid: child.id(),
        start_time: crate::util::process_start_time(child.id()),
    };
    let vm = reconnect_process(id, &layout, VmmKind::Libkrun, process).await;
    let mut handler: Box<dyn VmmHandler> = Box::new(vm.clone());
    let shared = handler.vm_handle().unwrap();
    assert_eq!(shared.pid(), vm.pid());
    assert!(shared.is_running());
    assert!(handler.metrics().unwrap().memory_bytes.is_some());

    // A changed record names another run, which stop must leave alone.
    let pid_path = layout.pid_file_path();
    let original = std::fs::read(&pid_path).unwrap();
    let replaced = PidRecord {
        start_time: process.start_time.map(|start| start.wrapping_add(1)),
        ..process
    };
    let mut buf = [0; 128];
    let len = replaced.encode(&mut buf);
    std::fs::write(&pid_path, &buf[..len]).unwrap();
    assert!(!shared.is_running());
    assert!(matches!(
        shared.stop_with_timeout(Duration::from_secs(2)),
        Err(boxlite_shared::BoxliteError::InvalidState(_))
    ));
    assert!(matches!(
        handler.stop(),
        Err(boxlite_shared::BoxliteError::InvalidState(_))
    ));
    assert!(crate::util::is_process_alive(process.pid));

    std::fs::write(&pid_path, original).unwrap();
    let socket = std::os::unix::net::UnixListener::bind(layout.sockets().vmm_sock()).unwrap();
    socket.set_nonblocking(true).unwrap();
    handler.stop().unwrap();
    assert_eq!(
        socket.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    handler.stop().unwrap();
    assert_eq!(child.wait().unwrap_err().raw_os_error(), Some(libc::ECHILD));
    assert!(!shared.is_running());
    vm.stop().await.unwrap();
    layout.cleanup().unwrap();
}

#[tokio::test]
async fn concurrent_stop_escalates_and_reaps_once_when_launcher_ignores_term() {
    use std::io::Read;
    use std::process::{Command, Stdio};

    let (_dir, id, layout) = test_layout();
    // Keep stdin open until stop completes. Dropping the test child closes it on panic.
    let mut child = Command::new("sh")
        .args(["-c", "trap '' TERM; printf R; exec cat"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut ready = [0];
    child.stdout.take().unwrap().read_exact(&mut ready).unwrap();
    assert_eq!(ready, *b"R");
    let process = PidRecord {
        pid: child.id(),
        start_time: crate::util::process_start_time(child.id()),
    };
    let vm = reconnect_process(id, &layout, VmmKind::Libkrun, process).await;
    let other = vm.clone();
    let start = std::time::Instant::now();
    let (first, second) = tokio::join!(vm.stop(), other.stop());
    first.unwrap();
    second.unwrap();
    assert!(start.elapsed() >= Duration::from_secs(2));
    assert_eq!(child.wait().unwrap_err().raw_os_error(), Some(libc::ECHILD));
    layout.cleanup().unwrap();
}

#[test]
fn vm_contract_deferred_disk_validation() {
    use crate::rootfs::guest::{GuestRootfs, Strategy};
    use crate::vmm::{BlockDevice, DiskFormat};

    // Non-native engines must reject deferred disks.
    for engine in [VmmKind::Libkrun, VmmKind::Firecracker] {
        let mut s = spec();
        s.engine = engine;
        s.block_devices.add(BlockDevice {
            block_id: "vda".into(),
            disk_path: PathBuf::new(),
            read_only: false,
            format: DiskFormat::Raw,
            deferred: true,
        });
        assert!(matches!(
            s.validate_capabilities(),
            Err(VmmError::Unsupported("deferred disk"))
        ));
    }

    // Native engine must reject deferred disks with a non-empty disk_path.
    let mut s = spec();
    s.engine = VmmKind::Native;
    s.guest_rootfs = GuestRootfs::new(
        PathBuf::from("/tmp/rootfs.ext4"),
        Strategy::Disk {
            disk_path: PathBuf::from("/tmp/rootfs.ext4"),
            device_path: Some("/dev/vdb".into()),
        },
        None,
        None,
        Vec::new(),
    )
    .unwrap();
    s.block_devices.add(BlockDevice {
        block_id: "vda".into(),
        disk_path: PathBuf::from("/tmp/non-empty.raw"),
        read_only: false,
        format: DiskFormat::Raw,
        deferred: true,
    });
    assert!(matches!(
        s.validate_capabilities(),
        Err(VmmError::Runtime(
            boxlite_shared::BoxliteError::InvalidArgument(_)
        ))
    ));

    // Native engine must reject read-only deferred disks (attach_disk only binds writable disks).
    let mut s = spec();
    s.engine = VmmKind::Native;
    s.guest_rootfs = GuestRootfs::new(
        PathBuf::from("/tmp/rootfs.ext4"),
        Strategy::Disk {
            disk_path: PathBuf::from("/tmp/rootfs.ext4"),
            device_path: Some("/dev/vdb".into()),
        },
        None,
        None,
        Vec::new(),
    )
    .unwrap();
    s.block_devices.add(BlockDevice {
        block_id: "vda".into(),
        disk_path: PathBuf::new(),
        read_only: true,
        format: DiskFormat::Raw,
        deferred: true,
    });
    assert!(matches!(
        s.validate_capabilities(),
        Err(VmmError::Runtime(
            boxlite_shared::BoxliteError::InvalidArgument(_)
        ))
    ));

    // VmmError::Io(AlreadyExists) must preserve BoxliteError::AlreadyExists across conversion.
    let vmm_err: VmmError =
        io::Error::new(io::ErrorKind::AlreadyExists, "disk already bound").into();
    let boxlite_err: boxlite_shared::BoxliteError = vmm_err.into();
    assert!(matches!(
        boxlite_err,
        boxlite_shared::BoxliteError::AlreadyExists(msg) if msg == "disk already bound"
    ));
}
