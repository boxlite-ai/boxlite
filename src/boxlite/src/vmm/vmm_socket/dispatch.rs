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
    serve_until(path, closed, move |op, file| {
        let vm = control().ok_or_else(|| ControlError::Failed("VM exited".into()))?;
        handle_control_op(vm.as_ref(), &caps, op, file)
    })?;
    Ok(shutdown)
}

// The wire carries no deadline. The engine budget is independent of the caller's wait.
const ENGINE_TIMEOUT: Duration = Duration::from_secs(10);

fn handle_control_op(
    vm: &dyn VmControl,
    caps: &EngineCapabilities,
    op: ControlOp,
    _file: Option<File>,
) -> ControlResponse {
    if !op.supported_by(caps) {
        return Err(ControlError::Unsupported("device control".into()));
    }
    match op {
        ControlOp::Vcpus { target } => {
            if let Some(count) = target {
                vm.set_vcpu_count(count, ENGINE_TIMEOUT)
                    .map_err(control_error)?;
            }
            vm.vcpu_status()
                .map(ControlReply::Vcpus)
                .map_err(control_error)
        }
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
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        ControlOp::Memory { target_mib } => match target_mib {
            Some(added_mib) => vm
                .set_memory_target_mib(added_mib, ENGINE_TIMEOUT)
                .map(|()| ControlReply::MemoryTargetPublished),
            None => vm.memory_status(ENGINE_TIMEOUT).map(|status| {
                ControlReply::Memory(MemoryObservation {
                    requested_mib: status.requested_mib,
                    plugged_mib: status.plugged_mib,
                    mapped_mib: status.mapped_mib,
                    retained_empty_mib: status.retained_empty_mib,
                })
            }),
        }
        .map_err(|error| match error {
            VmmError::Io(e) if e.kind() == io::ErrorKind::Unsupported => {
                ControlError::Unsupported(e.to_string())
            }
            VmmError::Io(e) if e.kind() == io::ErrorKind::InvalidInput => {
                ControlError::InvalidInput(e.to_string())
            }
            other => control_error(other),
        }),
        #[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
        op => mount(vm, op, _file),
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
        let resize = handle_control_op(&vm, &caps, disk, None);
        let list = handle_control_op(&vm, &caps, ControlOp::ListMounts, None);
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

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
#[test]
fn dispatch_memory_control_checks_capability_and_maps_replies_and_errors() {
    use crate::vmm::MemoryStatus;
    use std::sync::atomic::{AtomicU8, Ordering};

    struct MemoryVm {
        mode: AtomicU8,
    }
    impl VmControl for MemoryVm {
        fn set_memory_target_mib(&self, added_mib: u32, _: Duration) -> crate::vmm::VmmResult<()> {
            match self.mode.load(Ordering::Relaxed) {
                0 => {
                    assert_eq!(added_mib, 512);
                    Ok(())
                }
                1 => Err(io::Error::new(io::ErrorKind::Unsupported, "no virtio-mem").into()),
                2 => Err(io::Error::new(io::ErrorKind::InvalidInput, "unaligned").into()),
                _ => Err(io::Error::other("timeout").into()),
            }
        }
        fn memory_status(&self, _: Duration) -> crate::vmm::VmmResult<MemoryStatus> {
            match self.mode.load(Ordering::Relaxed) {
                0 => Ok(MemoryStatus {
                    requested_mib: 512,
                    plugged_mib: 384,
                    mapped_mib: 384,
                    retained_empty_mib: 128,
                }),
                _ => Err(io::Error::other("timeout").into()),
            }
        }
    }

    let vm = MemoryVm {
        mode: AtomicU8::new(0),
    };
    let disabled = EngineCapabilities::default();
    assert!(matches!(
        handle_control_op(
            &vm,
            &disabled,
            ControlOp::Memory {
                target_mib: Some(512)
            },
            None,
        ),
        Err(ControlError::Unsupported(_))
    ));
    let enabled = EngineCapabilities {
        dynamic_memory: true,
        ..Default::default()
    };
    assert_eq!(
        handle_control_op(
            &vm,
            &enabled,
            ControlOp::Memory {
                target_mib: Some(512)
            },
            None,
        ),
        Ok(ControlReply::MemoryTargetPublished)
    );
    assert_eq!(
        handle_control_op(&vm, &enabled, ControlOp::Memory { target_mib: None }, None),
        Ok(ControlReply::Memory(MemoryObservation {
            requested_mib: 512,
            plugged_mib: 384,
            mapped_mib: 384,
            retained_empty_mib: 128,
        }))
    );
    vm.mode.store(1, Ordering::Relaxed);
    assert_eq!(
        handle_control_op(
            &vm,
            &enabled,
            ControlOp::Memory {
                target_mib: Some(128)
            },
            None,
        ),
        Err(ControlError::Unsupported("no virtio-mem".into()))
    );
    vm.mode.store(2, Ordering::Relaxed);
    assert_eq!(
        handle_control_op(
            &vm,
            &enabled,
            ControlOp::Memory {
                target_mib: Some(128)
            },
            None,
        ),
        Err(ControlError::InvalidInput("unaligned".into()))
    );
    vm.mode.store(3, Ordering::Relaxed);
    assert_eq!(
        handle_control_op(&vm, &enabled, ControlOp::Memory { target_mib: None }, None),
        Err(ControlError::Failed("timeout".into()))
    );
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
