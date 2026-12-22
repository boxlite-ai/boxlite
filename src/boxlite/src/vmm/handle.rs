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
    pub(in crate::vmm) fn verify_for_cleanup(&self, pid: u32) -> boxlite_shared::BoxliteResult<()> {
        if self.process.pid != pid {
            return Err(BoxliteError::InvalidState("shim PID changed".into()));
        }
        if crate::util::is_process_alive(pid) {
            self.verify()?;
        }
        self.check_record()
    }

    pub(in crate::vmm) fn check_record(&self) -> boxlite_shared::BoxliteResult<()> {
        if PidFileReader::at(self.layout.pid_file_path()).read().ok() != Some(self.process) {
            return Err(BoxliteError::InvalidState("shim identity changed".into()));
        }
        Ok(())
    }

    pub(in crate::vmm) fn verify_strict(&self) -> boxlite_shared::BoxliteResult<()> {
        if self.process.start_time.is_none() {
            return Err(BoxliteError::InvalidState("missing shim start time".into()));
        }
        self.verify()
    }

    pub(in crate::vmm) fn verify(&self) -> boxlite_shared::BoxliteResult<()> {
        // Compare the complete original record. A fingerprinted run can never
        // downgrade to a PID-only record, even if the file is rewritten.
        let record = PidFileReader::at(self.layout.pid_file_path()).live_shim();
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
        VmHandle::is_running(self)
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
        identity.verify_strict()?;
        Ok(Self::from_pid(identity))
    }

    /// Runtime recovery also accepts an original PID-only record.
    pub(crate) fn attach(identity: VmIdentity) -> boxlite_shared::BoxliteResult<Self> {
        identity.verify()?;
        Ok(Self::from_pid(identity))
    }

    pub(crate) fn from_pid(identity: VmIdentity) -> Self {
        tracing::debug!(pid = identity.process.pid, "VmHandle reconnected");
        let handler = ShimHandler::from_pid(identity.process.pid, identity.box_id.clone());
        Self::new(identity, handler)
    }

    pub(crate) fn new(identity: VmIdentity, handler: ShimHandler) -> Self {
        Self {
            run: Arc::new(RunningVm {
                identity,
                handler: Mutex::new(handler),
            }),
        }
    }

    /// Reuse the admitted identity even when the launcher has already exited.
    pub(crate) fn verify_for_cleanup(&self, pid: u32) -> boxlite_shared::BoxliteResult<()> {
        self.run.identity.verify_for_cleanup(pid)
    }

    pub(crate) fn is_running(&self) -> bool {
        self.run.identity.verify().is_ok()
    }

    pub fn pid(&self) -> u32 {
        self.run.identity.process.pid
    }

    #[cfg(test)]
    pub(crate) fn retention_probe(&self) -> impl Fn() -> bool + use<> {
        let weak = Arc::downgrade(&self.run);
        move || weak.upgrade().is_some()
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
        Ok(self.stop_by_signal(None).await?)
    }

    /// The startup guard owns the original child until the run is published.
    pub(crate) fn rollback_start(&self) -> boxlite_shared::BoxliteResult<()> {
        self.handler()?.rollback_start(&self.run.identity)
    }

    pub(crate) fn request_rollback_start(&self) -> boxlite_shared::BoxliteResult<Option<bool>> {
        self.handler()?.request_rollback_start(&self.run.identity)
    }

    pub(crate) fn poll_rollback_stopped(&self) -> boxlite_shared::BoxliteResult<bool> {
        self.handler()?.poll_rollback_stopped(&self.run.identity)
    }

    pub(crate) fn finish_rollback_start(&self) -> boxlite_shared::BoxliteResult<()> {
        self.handler()?.finish_rollback_start(&self.run.identity)
    }

    pub(crate) fn checked_record(&self) -> boxlite_shared::BoxliteResult<PidRecord> {
        self.run.identity.check_record()?;
        Ok(self.run.identity.process)
    }

    #[cfg(test)]
    pub(crate) async fn stop_after_guest(
        &self,
        remaining: Option<Duration>,
    ) -> boxlite_shared::BoxliteResult<()> {
        self.stop_after_guest_with_guard(remaining, ()).await
    }

    pub(crate) async fn stop_after_guest_with_guard<G: Send + 'static>(
        &self,
        remaining: Option<Duration>,
        guard: G,
    ) -> boxlite_shared::BoxliteResult<()> {
        let started = tokio::time::Instant::now();
        if Self::engine_capabilities(self.run.identity.engine).control_stop {
            // The reply only acknowledges submission. Reserve time for launcher
            // cleanup even when a device operation blocks the serial listener.
            let limit = Duration::from_secs(10);
            let budget = remaining.map_or(limit, |left| (left / 2).min(limit));
            if !budget.is_zero() {
                let _ = tokio::time::timeout(budget, async {
                    if self.request_shutdown(budget).await {
                        ProcessMonitor::from_record(self.run.identity.process)
                            .observe_exit()
                            .await;
                    }
                })
                .await;
            }
        }
        self.stop_by_signal_with_guard(
            remaining.map(|left| left.saturating_sub(started.elapsed())),
            guard,
        )
        .await
    }

    pub(crate) async fn stop_by_signal(
        &self,
        remaining: Option<Duration>,
    ) -> boxlite_shared::BoxliteResult<()> {
        self.stop_by_signal_with_guard(remaining, ()).await
    }

    pub(crate) async fn stop_by_signal_with_guard<G: Send + 'static>(
        &self,
        remaining: Option<Duration>,
        guard: G,
    ) -> boxlite_shared::BoxliteResult<()> {
        let grace = Duration::from_secs(2);
        let timeout = remaining.map_or(grace, |left| (left / 2).min(grace));
        if timeout.is_zero() {
            return Err(BoxliteError::Engine(
                "no time left for shim shutdown".into(),
            ));
        }
        let vm = self.clone();
        spawn_blocking(move || {
            let result = vm.stop_with_timeout(timeout);
            drop(guard);
            result
        })
        .await
        .map_err(VmmError::Worker)?
    }

    // Synchronous callers have no guest acknowledgment. Let the shim flush
    // through its signal handler before requesting engine shutdown.
    pub(crate) fn stop_with_timeout(&self, timeout: Duration) -> boxlite_shared::BoxliteResult<()> {
        tracing::debug!(pid = self.pid(), "VmHandle stopping shim");
        self.handler()?.stop_run(&self.run.identity, timeout)
    }

    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    pub async fn set_memory_target_mib(
        &self,
        _added_mib: u32,
        _timeout: Duration,
    ) -> VmmResult<()> {
        Err(VmmError::Unsupported("set_memory_target_mib"))
    }

    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    pub async fn memory_status(&self, _timeout: Duration) -> VmmResult<MemoryStatus> {
        Err(VmmError::Unsupported("memory_status"))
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
            directory: Option<File>,
            timeout: Duration,
        ) -> VmmResult<ControlReply> {
            if !op.supported_by(&Self::engine_capabilities(self.run.identity.engine)) {
                return Err(VmmError::Unsupported("device control"));
            }
            let deadline = tokio::time::Instant::now()
                .checked_add(timeout)
                .ok_or_else(|| BoxliteError::InvalidArgument("invalid device timeout".into()))?;
            let expired = || io::Error::new(io::ErrorKind::TimedOut, "VMM control deadline");
            let cancel = matches!(op, ControlOp::Vcpus { target: Some(_) })
                .then(tokio_util::sync::CancellationToken::new);
            let _guard = cancel.clone().map(|token| token.drop_guard());
            let vm = self.run.clone();
            let exchange = spawn_blocking(move || {
                let id = &vm.identity;
                id.verify()?;
                let timeout = deadline
                    .checked_duration_since(tokio::time::Instant::now())
                    .ok_or_else(expired)?;
                let response = vmm_socket::exchange_for_run(
                    id,
                    op,
                    directory.as_ref(),
                    timeout,
                    cancel.as_ref(),
                )
                .map_err(|error| match error.kind() {
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
                        VmmError::Unavailable(error)
                    }
                    // The second identity check runs after connect, inside
                    // the transport. Preserve the first check's error type.
                    _ => match error.downcast::<BoxliteError>() {
                        Ok(cause) => VmmError::Runtime(cause),
                        Err(error) => VmmError::Io(error),
                    },
                })?;
                response.map_err(|error| match error {
                    ControlError::Unsupported(_) => VmmError::Unsupported("device control"),
                    ControlError::InvalidInput(msg) => BoxliteError::InvalidArgument(msg).into(),
                    ControlError::InvalidState(msg) => BoxliteError::InvalidState(msg).into(),
                    ControlError::TimedOut(msg) => {
                        io::Error::new(io::ErrorKind::TimedOut, msg).into()
                    }
                    ControlError::PauseCancelled(msg) => VmmError::PauseCancelled(msg),
                    #[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
                    ControlError::Mount(errno) => io::Error::from_raw_os_error(errno).into(),
                    ControlError::Failed(message) | ControlError::ShimShutdown(message) => {
                        BoxliteError::Engine(message).into()
                    }
                })
            });
            tokio::time::timeout_at(deadline, exchange)
                .await
                .map_err(|_| expired())??
        }

        pub async fn set_vcpu_count(&self, count: u32, timeout: Duration) -> VmmResult<()> {
            let status = self.cpu_control(Some(count), timeout).await?;
            if status.target != count {
                return Err(unexpected());
            }
            Ok(())
        }

        pub async fn vcpu_status(&self) -> VmmResult<VcpuStatus> {
            self.cpu_control(None, vmm_socket::CLIENT_TIMEOUT).await
        }

        async fn cpu_control(
            &self,
            target: Option<u32>,
            timeout: Duration,
        ) -> VmmResult<VcpuStatus> {
            match self
                .exchange(ControlOp::Vcpus { target }, None, timeout)
                .await?
            {
                ControlReply::Vcpus(status) => Ok(status),
                _ => Err(unexpected()),
            }
        }

        pub(crate) async fn request_shutdown(&self, budget: Duration) -> bool {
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
                .exchange(ControlOp::Vm { command }, None, timeout)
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
            match self.exchange(op, None, timeout).await? {
                ControlReply::DiskSize(actual) => Ok(actual),
                _ => Err(unexpected()),
            }
        }

        /// Publish a hotplug memory target relative to boot RAM, in MiB.
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        pub async fn set_memory_target_mib(
            &self,
            added_mib: u32,
            timeout: Duration,
        ) -> VmmResult<()> {
            let op = ControlOp::Memory {
                target_mib: Some(added_mib),
            };
            match self.exchange(op, None, timeout).await? {
                ControlReply::MemoryTargetPublished => Ok(()),
                _ => Err(unexpected()),
            }
        }

        /// Query hotplug-window memory state relative to boot RAM, in MiB.
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        pub async fn memory_status(&self, timeout: Duration) -> VmmResult<MemoryStatus> {
            let op = ControlOp::Memory { target_mib: None };
            match self.exchange(op, None, timeout).await? {
                ControlReply::Memory(status) => Ok(MemoryStatus {
                    requested_mib: status.requested_mib,
                    plugged_mib: status.plugged_mib,
                    mapped_mib: status.mapped_mib,
                    retained_empty_mib: status.retained_empty_mib,
                }),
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
