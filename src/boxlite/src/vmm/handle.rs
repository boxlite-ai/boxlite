use super::*;
use crate::{
    BoxID,
    runtime::layout::BoxFilesystemLayout,
    util::{PidFileReader, PidRecord, ProcessMonitor},
    vmm::controller::{ShimHandler, VmmHandler, VmmMetrics},
};
use boxlite_shared::BoxliteError;
use std::sync::Mutex;
use tokio::task::spawn_blocking;

/// Identity from the runtime's saved state, checked against the live shim.
#[derive(Clone)]
pub struct VmIdentity {
    pub box_id: BoxID,
    pub layout: BoxFilesystemLayout,
    pub engine: VmmKind,
    pub process: PidRecord,
}

impl VmIdentity {
    pub(in crate::vmm) fn verify(&self) -> boxlite_shared::BoxliteResult<()> {
        let record = PidFileReader::at(self.layout.pid_file_path()).verified_shim();
        if self.layout.root().file_name() != Some(self.box_id.as_str().as_ref())
            || record.map(|r| r.identity()) != Some(self.process)
        {
            return Err(BoxliteError::InvalidState("shim identity mismatch".into()));
        }
        Ok(())
    }
}

struct RunningVm {
    identity: VmIdentity,
    handler: Mutex<ShimHandler>,
}

/// Shared host access to one generation of a shim process.
#[derive(Clone)]
pub struct VmHandle(Arc<RunningVm>);

impl VmHandle {
    pub fn engine_capabilities(kind: VmmKind) -> EngineCapabilities {
        EngineCapabilities::for_engine(kind)
    }

    pub async fn reconnect(identity: VmIdentity) -> VmmResult<Self> {
        identity.verify()?;
        let handler = ShimHandler::from_pid(identity.process.pid, identity.box_id.clone());
        Ok(Self::new(identity, handler))
    }

    pub(in crate::vmm) fn new(identity: VmIdentity, handler: ShimHandler) -> Self {
        Self(Arc::new(RunningVm {
            identity,
            handler: Mutex::new(handler),
        }))
    }

    pub fn pid(&self) -> u32 {
        self.0.identity.process.pid
    }

    async fn with_handler<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut ShimHandler, &VmIdentity) -> boxlite_shared::BoxliteResult<T>
        + Send
        + 'static,
    ) -> VmmResult<T> {
        let vm = self.0.clone();
        spawn_blocking(move || {
            let mut handler = vm
                .handler
                .lock()
                .map_err(|_| io::Error::other("shim lock poisoned"))?;
            Ok(f(&mut handler, &vm.identity)?)
        })
        .await?
    }

    pub async fn metrics(&self) -> VmmResult<VmmMetrics> {
        self.with_handler(|handler, id| {
            id.verify()?;
            handler.metrics()
        })
        .await
    }

    /// Observing exit leaves the child's wait status for the stop owner.
    pub async fn wait_exit(&self) -> VmmResult<VmExitReason> {
        ProcessMonitor::from_record(self.0.identity.process)
            .observe_exit()
            .await;
        Ok(VmExitReason::Unknown)
    }

    pub async fn stop(&self) -> VmmResult<()> {
        self.with_handler(ShimHandler::stop_run).await
    }

    pub async fn pause(&self, _timeout: Duration) -> VmmResult<()> {
        Err(VmmError::Unsupported("pause"))
    }

    pub async fn resume(&self) -> VmmResult<()> {
        Err(VmmError::Unsupported("resume"))
    }

    pub async fn set_memory_target_mib(
        &self,
        _total_mib: u32,
        _timeout: Duration,
    ) -> VmmResult<()> {
        Err(VmmError::Unsupported("set_memory_target_mib"))
    }

    pub async fn memory_status(&self, _timeout: Duration) -> VmmResult<MemoryStatus> {
        Err(VmmError::Unsupported("memory_status"))
    }

    pub async fn set_vcpu_count(&self, _count: u32, _timeout: Duration) -> VmmResult<()> {
        Err(VmmError::Unsupported("set_vcpu_count"))
    }

    pub async fn vcpu_status(&self) -> VmmResult<VcpuStatus> {
        Err(VmmError::Unsupported("vcpu_status"))
    }

    pub async fn save_checkpoint(
        &self,
        _target: &CheckpointTarget,
        _timeout: Duration,
    ) -> VmmResult<()> {
        Err(VmmError::Unsupported("save_checkpoint"))
    }

    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    pub async fn resize_disk(&self, _bytes: u64, _timeout: Duration) -> VmmResult<u64> {
        Err(VmmError::Unsupported("resize_disk"))
    }

    #[cfg(not(all(feature = "native", target_os = "linux", target_arch = "x86_64")))]
    pub async fn register_mount(
        &self,
        _request: MountRegistration,
        _directory: File,
    ) -> VmmResult<ControlMount> {
        Err(VmmError::Unsupported("register_mount"))
    }

    #[cfg(not(all(feature = "native", target_os = "linux", target_arch = "x86_64")))]
    pub async fn find_registered_mount(
        &self,
        _request_id: MountRequestId,
    ) -> VmmResult<Option<ControlMount>> {
        Err(VmmError::Unsupported("find_registered_mount"))
    }

    #[cfg(not(all(feature = "native", target_os = "linux", target_arch = "x86_64")))]
    pub async fn list_mounts(&self) -> VmmResult<Vec<ControlMount>> {
        Err(VmmError::Unsupported("list_mounts"))
    }

    #[cfg(not(all(feature = "native", target_os = "linux", target_arch = "x86_64")))]
    pub async fn remove_mount(&self, _export: &str) -> VmmResult<()> {
        Err(VmmError::Unsupported("remove_mount"))
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod devices {
    use super::*;
    #[cfg(feature = "native")]
    use crate::vmm::controller::mount_control::CONTROL_TIMEOUT;
    use crate::vmm::vmm_socket::{self, ControlError, ControlOp, ControlReply};

    fn unexpected() -> VmmError {
        io::Error::new(io::ErrorKind::InvalidData, "unexpected shim response").into()
    }

    impl VmHandle {
        async fn exchange(
            &self,
            op: ControlOp,
            directory: Option<File>,
            timeout: Duration,
        ) -> VmmResult<ControlReply> {
            let vm = self.0.clone();
            spawn_blocking(move || {
                let id = &vm.identity;
                if id.engine != VmmKind::Native {
                    return Err(VmmError::Unsupported("device control"));
                }
                id.verify()?;
                let path = id.layout.sockets().vmm_sock();
                if std::time::Instant::now().checked_add(timeout).is_none() {
                    return Err(
                        BoxliteError::InvalidArgument("invalid device timeout".into()).into(),
                    );
                }
                let response = vmm_socket::exchange(&path, op, directory.as_ref(), timeout)
                    .map_err(|error| match error.kind() {
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
                            VmmError::Unavailable(error)
                        }
                        _ => VmmError::Io(error),
                    })?;
                response.map_err(|error| match error {
                    ControlError::Unsupported(_) => VmmError::Unsupported("device control"),
                    ControlError::InvalidInput(msg) => BoxliteError::InvalidArgument(msg).into(),
                    #[cfg(feature = "native")]
                    ControlError::Mount(errno) => io::Error::from_raw_os_error(errno).into(),
                    error => io::Error::other(error).into(),
                })
            })
            .await?
        }

        pub async fn resize_disk(&self, bytes: u64, timeout: Duration) -> VmmResult<u64> {
            let op = ControlOp::ResizeDisk {
                block_id: "vda".into(),
                bytes,
            };
            match self.exchange(op, None, timeout).await? {
                ControlReply::DiskSize(actual) => Ok(actual),
                _ => Err(unexpected()),
            }
        }
    }
    #[cfg(feature = "native")]
    impl VmHandle {
        pub async fn register_mount(
            &self,
            request: MountRegistration,
            directory: File,
        ) -> VmmResult<ControlMount> {
            let op = ControlOp::RegisterMount {
                source: request.source,
                target: request.target,
                read_only: request.read_only,
                request_id: request.request_id,
            };
            match self.exchange(op, Some(directory), CONTROL_TIMEOUT).await? {
                ControlReply::MountRegistered(mount) => Ok(mount),
                _ => Err(unexpected()),
            }
        }
        pub async fn find_registered_mount(
            &self,
            request_id: MountRequestId,
        ) -> VmmResult<Option<ControlMount>> {
            let op = ControlOp::FindRegisteredMount { request_id };
            match self.exchange(op, None, CONTROL_TIMEOUT).await? {
                ControlReply::RegisteredMount(mount) => Ok(mount),
                _ => Err(unexpected()),
            }
        }
        pub async fn list_mounts(&self) -> VmmResult<Vec<ControlMount>> {
            match self
                .exchange(ControlOp::ListMounts, None, CONTROL_TIMEOUT)
                .await?
            {
                ControlReply::Mounts(mounts) => Ok(mounts),
                _ => Err(unexpected()),
            }
        }
        pub async fn remove_mount(&self, export: &str) -> VmmResult<()> {
            let op = ControlOp::RemoveMount {
                export: export.into(),
            };
            match self.exchange(op, None, CONTROL_TIMEOUT).await? {
                ControlReply::MountUpdated => Ok(()),
                _ => Err(unexpected()),
            }
        }
    }
}
