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
pub struct VmHandle {
    run: Arc<RunningVm>,
}

impl VmmHandler for VmHandle {
    fn vm_handle(&self) -> Option<VmHandle> {
        Some(self.clone())
    }

    fn pid(&self) -> u32 {
        VmHandle::pid(self)
    }

    fn is_running(&self) -> bool {
        self.run.identity.verify().is_ok()
    }

    fn metrics(&self) -> boxlite_shared::BoxliteResult<VmmMetrics> {
        let handler = self.handler()?;
        self.run.identity.verify()?;
        handler.metrics()
    }

    fn stop(&mut self) -> boxlite_shared::BoxliteResult<()> {
        self.stop_with_timeout(Duration::from_secs(2))
    }
}

impl VmHandle {
    pub fn engine_capabilities(kind: VmmKind) -> EngineCapabilities {
        EngineCapabilities::for_engine(kind)
    }

    pub async fn reconnect(identity: VmIdentity) -> VmmResult<Self> {
        identity.verify()?;
        tracing::debug!(pid = identity.process.pid, "VmHandle reconnected");
        let handler = ShimHandler::from_pid(identity.process.pid, identity.box_id.clone());
        Ok(Self::new(identity, handler))
    }

    pub(crate) fn new(identity: VmIdentity, handler: ShimHandler) -> Self {
        Self {
            run: Arc::new(RunningVm {
                identity,
                handler: Mutex::new(handler),
            }),
        }
    }

    pub fn pid(&self) -> u32 {
        self.run.identity.process.pid
    }

    fn handler(&self) -> boxlite_shared::BoxliteResult<std::sync::MutexGuard<'_, ShimHandler>> {
        self.run
            .handler
            .lock()
            .map_err(|_| io::Error::other("shim lock poisoned").into())
    }

    pub async fn metrics(&self) -> VmmResult<VmmMetrics> {
        let vm = self.clone();
        Ok(spawn_blocking(move || VmmHandler::metrics(&vm)).await??)
    }

    /// Observing exit leaves the child's wait status for the stop owner.
    pub async fn wait_exit(&self) -> VmmResult<VmExitReason> {
        ProcessMonitor::from_record(self.run.identity.process)
            .observe_exit()
            .await;
        Ok(VmExitReason::Unknown)
    }

    /// Stop and reap the recorded launcher. Libkrun has no engine control listener.
    pub async fn stop(&self) -> VmmResult<()> {
        if self.run.identity.engine != VmmKind::Libkrun {
            self.request_shutdown().await;
        }
        let vm = self.clone();
        Ok(spawn_blocking(move || vm.stop_launcher(Duration::from_secs(2))).await??)
    }

    pub(crate) fn stop_with_timeout(&self, timeout: Duration) -> boxlite_shared::BoxliteResult<()> {
        // Synchronous cleanup can run on an SDK executor thread.
        if self.run.identity.engine != VmmKind::Libkrun && self.run.identity.verify().is_ok() {
            use crate::vmm::vmm_socket::{
                ControlOp, ControlReply, VmCommand, VmReply, exchange_for_run,
            };
            let run = self.run.clone();
            let op = ControlOp::Vm {
                command: VmCommand::Stop,
            };
            let submit = || -> io::Result<_> {
                std::thread::Builder::new()
                    .name("vm-stop".into())
                    .spawn(move || exchange_for_run(&run.identity, op, &[], timeout))?
                    .join()
                    .map_err(|_| io::Error::other("stop thread panicked"))??
                    .map_err(io::Error::other)
            };
            match submit() {
                Ok(ControlReply::Vm(VmReply::StopRequested)) => {}
                Ok(_) => tracing::warn!(pid = self.pid(), "Unexpected VM stop reply"),
                Err(error) => tracing::debug!(pid = self.pid(), %error, "VM control unavailable"),
            }
        }
        self.stop_launcher(timeout)
    }

    fn stop_launcher(&self, timeout: Duration) -> boxlite_shared::BoxliteResult<()> {
        tracing::debug!(pid = self.pid(), "VmHandle stopping shim");
        self.handler()?.stop_run(&self.run.identity, timeout)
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

    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    pub async fn attach_disk(
        &self,
        _block_id: &str,
        _path: &std::path::Path,
        _format: crate::vmm::DiskFormat,
        _timeout: Duration,
    ) -> VmmResult<u64> {
        Err(VmmError::Unsupported("attach_disk"))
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

mod devices {
    use super::*;
    #[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
    use crate::vmm::controller::mount_control::CONTROL_TIMEOUT;
    use crate::vmm::vmm_socket::{self, ControlError, ControlOp, ControlReply, VmCommand, VmReply};

    fn unexpected() -> VmmError {
        io::Error::new(io::ErrorKind::InvalidData, "unexpected shim response").into()
    }

    impl VmHandle {
        async fn exchange(
            &self,
            op: ControlOp,
            files: Vec<File>,
            timeout: Duration,
        ) -> VmmResult<ControlReply> {
            let vm = self.run.clone();
            spawn_blocking(move || {
                let id = &vm.identity;
                if !matches!(op, ControlOp::Vm { .. }) && id.engine != VmmKind::Native {
                    return Err(VmmError::Unsupported("device control"));
                }
                id.verify()?;
                if std::time::Instant::now().checked_add(timeout).is_none() {
                    return Err(
                        BoxliteError::InvalidArgument("invalid device timeout".into()).into(),
                    );
                }
                let response =
                    vmm_socket::exchange_for_run(id, op, &files, timeout).map_err(|error| {
                        match error.kind() {
                            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
                                VmmError::Unavailable(error)
                            }
                            _ => VmmError::Io(error),
                        }
                    })?;
                response.map_err(|error| match error {
                    ControlError::Unsupported(_) => VmmError::Unsupported("device control"),
                    ControlError::InvalidInput(msg) => BoxliteError::InvalidArgument(msg).into(),
                    ControlError::AlreadyBound(msg) => {
                        io::Error::new(io::ErrorKind::AlreadyExists, msg).into()
                    }
                    #[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
                    ControlError::Mount(errno) => io::Error::from_raw_os_error(errno).into(),
                    error => io::Error::other(error).into(),
                })
            })
            .await?
        }

        pub(crate) async fn request_shutdown(&self) -> bool {
            let budget = Duration::from_secs(10);
            if let Err(error) = self
                .command(VmCommand::Stop, VmReply::StopRequested, budget)
                .await
            {
                tracing::debug!(pid = self.pid(), %error, "VM control unavailable");
                return false;
            }
            tracing::debug!(pid = self.pid(), "VmHandle received stop acknowledgment");
            true
        }

        pub async fn pause(&self, timeout: Duration) -> VmmResult<()> {
            self.command(VmCommand::Pause, VmReply::Paused, timeout)
                .await
        }

        pub async fn resume(&self) -> VmmResult<()> {
            self.command(
                VmCommand::Resume,
                VmReply::Resumed,
                vmm_socket::CLIENT_TIMEOUT,
            )
            .await
        }

        async fn command(
            &self,
            command: VmCommand,
            expected: VmReply,
            timeout: Duration,
        ) -> VmmResult<()> {
            match self
                .exchange(ControlOp::Vm { command }, Vec::new(), timeout)
                .await?
            {
                ControlReply::Vm(reply) if reply == expected => Ok(()),
                _ => Err(unexpected()),
            }
        }

        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        pub async fn resize_disk(&self, bytes: u64, timeout: Duration) -> VmmResult<u64> {
            let op = ControlOp::ResizeDisk {
                block_id: "vda".into(),
                bytes,
            };
            match self.exchange(op, Vec::new(), timeout).await? {
                ControlReply::DiskSize(actual) => Ok(actual),
                _ => Err(unexpected()),
            }
        }

        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        pub async fn attach_disk(
            &self,
            block_id: &str,
            path: &std::path::Path,
            format: crate::vmm::DiskFormat,
            timeout: Duration,
        ) -> VmmResult<u64> {
            let path = path.to_path_buf();
            let chain = spawn_blocking(move || {
                crate::vmm::disk_chain::open_disk_chain(&path, format, false)
            })
            .await?
            .map_err(|error| match error.kind() {
                io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData => {
                    VmmError::Runtime(BoxliteError::InvalidArgument(error.to_string()))
                }
                _ => VmmError::Io(error),
            })?;
            let op = ControlOp::AttachDisk {
                block_id: block_id.into(),
                formats: chain.formats,
            };
            match self.exchange(op, chain.files, timeout).await? {
                ControlReply::DiskSize(actual) => Ok(actual),
                _ => Err(unexpected()),
            }
        }
    }
    #[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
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
            match self.exchange(op, vec![directory], CONTROL_TIMEOUT).await? {
                ControlReply::MountRegistered(mount) => Ok(mount),
                _ => Err(unexpected()),
            }
        }
        pub async fn find_registered_mount(
            &self,
            request_id: MountRequestId,
        ) -> VmmResult<Option<ControlMount>> {
            let op = ControlOp::FindRegisteredMount { request_id };
            match self.exchange(op, Vec::new(), CONTROL_TIMEOUT).await? {
                ControlReply::RegisteredMount(mount) => Ok(mount),
                _ => Err(unexpected()),
            }
        }
        pub async fn list_mounts(&self) -> VmmResult<Vec<ControlMount>> {
            match self
                .exchange(ControlOp::ListMounts, Vec::new(), CONTROL_TIMEOUT)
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
            match self.exchange(op, Vec::new(), CONTROL_TIMEOUT).await? {
                ControlReply::MountUpdated => Ok(()),
                _ => Err(unexpected()),
            }
        }
    }
}
