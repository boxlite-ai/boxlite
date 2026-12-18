use super::*;
use crate::vmm::{EngineCapabilities, VmControl, VmmError, VmmKind};
use std::sync::Arc;
use tokio::sync::oneshot;

/// Dropping the sender wakes an idle accept. An in-flight command may finish.
pub(in crate::vmm) type ControlListener = oneshot::Sender<()>;

pub(in crate::vmm) fn serve_control(
    path: &Path,
    kind: VmmKind,
    control: impl Fn() -> Option<Arc<dyn VmControl>> + Send + 'static,
) -> io::Result<ControlListener> {
    let caps = EngineCapabilities::for_engine(kind);
    let (shutdown, closed) = oneshot::channel();
    serve_until(path, closed, move |op, files| {
        let vm = control().ok_or_else(|| ControlError::Failed("VM exited".into()))?;
        handle_control_op(vm.as_ref(), &caps, op, files)
    })?;
    Ok(shutdown)
}

// The wire carries no deadline. The engine budget is independent of the caller's wait.
const ENGINE_TIMEOUT: Duration = Duration::from_secs(10);

fn handle_control_op(
    vm: &dyn VmControl,
    caps: &EngineCapabilities,
    op: ControlOp,
    files: Vec<File>,
) -> ControlResponse {
    if !op.supported_by(caps) {
        return Err(ControlError::Unsupported("device control".into()));
    }
    match op {
        ControlOp::Vm { command } => match command {
            VmCommand::Pause => vm
                .pause(ENGINE_TIMEOUT)
                .map(|_| ControlReply::Vm(VmReply::Paused)),
            VmCommand::Resume => vm.resume().map(|_| ControlReply::Vm(VmReply::Resumed)),
            VmCommand::Stop => vm.stop().map(|_| ControlReply::Vm(VmReply::StopRequested)),
            VmCommand::Save => Err(VmmError::Unsupported("save_checkpoint")),
        }
        .map_err(control_error),
        ControlOp::ResizeDisk { block_id, bytes } => vm
            .resize_disk(&block_id, bytes, ENGINE_TIMEOUT)
            .map(ControlReply::DiskSize)
            .map_err(|error| match error {
                VmmError::Io(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::InvalidInput | io::ErrorKind::PermissionDenied
                    ) =>
                {
                    ControlError::InvalidInput(e.to_string())
                }
                other => control_error(other),
            }),
        ControlOp::AttachDisk { block_id, formats } => {
            if files.is_empty() || files.len() != formats.len() {
                return Err(ControlError::InvalidInput(format!(
                    "attach_disk expected {} file descriptor(s), got {}",
                    formats.len(),
                    files.len()
                )));
            }
            let layers = files.into_iter().zip(formats).collect();
            vm.attach_disk(&block_id, layers, ENGINE_TIMEOUT)
                .map(ControlReply::DiskSize)
                .map_err(|error| match error {
                    VmmError::Io(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                        ControlError::AlreadyBound(e.to_string())
                    }
                    VmmError::Io(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::InvalidInput
                                | io::ErrorKind::InvalidData
                                | io::ErrorKind::PermissionDenied
                        ) =>
                    {
                        ControlError::InvalidInput(e.to_string())
                    }
                    other => control_error(other),
                })
        }
        #[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
        op => mount(vm, op, files.into_iter().next()),
    }
}

#[cfg(all(test, feature = "native", target_os = "linux", target_arch = "x86_64"))]
#[test]
fn dispatch_checks_each_device_before_calling_the_engine() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct Devices(AtomicUsize);
    impl VmControl for Devices {
        fn resize_disk(&self, _: &str, bytes: u64, _: Duration) -> crate::vmm::VmmResult<u64> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(bytes)
        }
        fn list_mounts(&self) -> crate::vmm::VmmResult<Vec<crate::vmm::ControlMount>> {
            self.0.fetch_add(2, Ordering::Relaxed);
            Ok(Vec::new())
        }
    }
    for (disk_resize, hot_mounts) in [(false, false), (true, false), (false, true), (true, true)] {
        let vm = Devices(AtomicUsize::new(0));
        let caps = EngineCapabilities {
            disk_resize,
            hot_mounts,
            ..Default::default()
        };
        let disk = ControlOp::ResizeDisk {
            block_id: "vda".into(),
            bytes: 4096,
        };
        let resize = handle_control_op(&vm, &caps, disk, Vec::new());
        let list = handle_control_op(&vm, &caps, ControlOp::ListMounts, Vec::new());
        if disk_resize {
            assert!(matches!(resize, Ok(ControlReply::DiskSize(4096))));
        } else {
            assert!(matches!(resize, Err(ControlError::Unsupported(_))));
        }
        if hot_mounts {
            assert!(matches!(list, Ok(ControlReply::Mounts(_))));
        } else {
            assert!(matches!(list, Err(ControlError::Unsupported(_))));
        }
        assert_eq!(
            vm.0.load(Ordering::Relaxed),
            disk_resize as usize + 2 * hot_mounts as usize
        );
    }
}

fn control_error(error: VmmError) -> ControlError {
    match error {
        VmmError::Unsupported(op) => ControlError::Unsupported(op.into()),
        VmmError::Runtime(BoxliteError::InvalidArgument(msg)) => ControlError::InvalidInput(msg),
        other => ControlError::Failed(other.to_string()),
    }
}

#[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
fn mount(vm: &dyn VmControl, op: ControlOp, file: Option<File>) -> ControlResponse {
    use crate::vmm::MountRegistration;
    match op {
        ControlOp::RegisterMount {
            source,
            target,
            read_only,
            request_id,
        } => {
            let request = MountRegistration {
                source,
                target,
                read_only,
                request_id,
            };
            vm.register_mount(request, file.ok_or(ControlError::Mount(libc::EINVAL))?)
                .map(ControlReply::MountRegistered)
        }
        ControlOp::FindRegisteredMount { request_id } => vm
            .find_registered_mount(request_id)
            .map(ControlReply::RegisteredMount),
        ControlOp::ListMounts => vm.list_mounts().map(ControlReply::Mounts),
        ControlOp::RemoveMount { export } => {
            vm.remove_mount(&export).map(|_| ControlReply::MountUpdated)
        }
        _ => {
            return Err(ControlError::InvalidInput(
                "expected mount operation".into(),
            ));
        }
    }
    .map_err(|error| match error {
        VmmError::Io(e) => ControlError::Mount(e.raw_os_error().unwrap_or(libc::EIO)),
        other => control_error(other),
    })
}
