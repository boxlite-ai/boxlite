//! ShimController and ShimHandler - Universal process management for all Box engines.

use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

use crate::{
    BoxID,
    runtime::layout::{BoxFilesystemLayout, FilesystemLayout},
    util::{PidRecord, ProcessMonitor},
    vmm::{InstanceSpec, VmHandle, VmIdentity, VmmError, VmmKind, VmmResult},
};

use boxlite_shared::errors::{BoxliteError, BoxliteResult};

use super::watchdog;
use super::{
    VmmController, VmmHandler as VmmHandlerTrait,
    spawn::{ShimSpawner, SpawnedChild, SpawnedShim},
};
use crate::vmm::shim_launch::Launch;

// ============================================================================
// SHIM HANDLER - Runtime operations on running VM
// ============================================================================

/// Graceful shutdown timeout before escalating to SIGKILL.
const GRACEFUL_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
const STOP_POLL_INTERVAL: Duration = Duration::from_millis(50);

fn is_already_reaped_child(pid: libc::pid_t, error: &std::io::Error) -> bool {
    // A host can consume the child's wait status. Signal zero checks
    // whether the recorded PID is absent without signalling a new owner.
    error.raw_os_error() == Some(libc::ECHILD)
        && unsafe { libc::kill(pid, 0) } == -1
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// Runtime handler for a running VM subprocess.
///
/// Provides lifecycle operations (stop, metrics, status) for a VM identified by PID.
/// Works for both spawned VMs and reconnected VMs (same operations).
pub struct ShimHandler {
    pid: u32,
    #[allow(dead_code)]
    box_id: BoxID,
    /// Child process handle for proper lifecycle management.
    /// When we spawn the process, we keep the handle to properly wait() on stop.
    /// When we attach to an existing process, this is None.
    process: Option<SpawnedChild>,
    // A failed state write can retry stop on this handler after its PID was released.
    stopped: bool,
    /// Watchdog keepalive. Dropping closes the pipe write end, delivering
    /// POLLHUP to the shim and triggering graceful shutdown.
    /// Defense-in-depth: even if `stop()` is never called, dropping the
    /// handler closes this, triggering shim cleanup automatically.
    #[allow(dead_code)]
    keepalive: Option<watchdog::Keepalive>,
}

impl ShimHandler {
    /// Graceful shutdown wait timeout before escalating to `SIGKILL`.
    pub(crate) const GRACEFUL_SHUTDOWN_TIMEOUT: Duration = GRACEFUL_SHUTDOWN_TIMEOUT;
    /// Poll interval while waiting for graceful exit.
    pub(crate) const STOP_POLL_INTERVAL: Duration = STOP_POLL_INTERVAL;

    /// Create a handler from a spawned shim.
    ///
    /// Takes ownership of the `SpawnedShim` (child process + keepalive) for
    /// proper lifecycle management. The keepalive keeps the watchdog pipe
    /// alive; dropping it triggers shim shutdown.
    pub fn from_spawned(spawned: SpawnedShim, box_id: BoxID) -> Self {
        let pid = spawned.child.id();
        Self {
            pid,
            box_id,
            process: Some(spawned.child),
            stopped: false,
            keepalive: spawned.keepalive,
        }
    }

    /// Create a handler for an existing VM (attach mode).
    ///
    /// Used when reconnecting to a running box. We don't have a Child handle
    /// or keepalive, so we manage the process by PID only.
    ///
    /// # Arguments
    /// * `pid` - Process ID of the running VM
    /// * `box_id` - Box identifier (for logging)
    pub fn from_pid(pid: u32, box_id: BoxID) -> Self {
        Self {
            pid,
            box_id,
            process: None,
            stopped: false,
            keepalive: None,
        }
    }

    pub(in crate::vmm) fn rollback_start(&mut self, run: &VmIdentity) -> BoxliteResult<()> {
        // The child handle remains authoritative if publication of shim.pid failed.
        if self.process.is_some() {
            self.stop()
        } else {
            self.stop_run(run, Duration::from_secs(2))
        }
    }

    fn check_start_time(
        pid: u32,
        start_time: Option<u64>,
        monitor: &ProcessMonitor,
    ) -> BoxliteResult<bool> {
        if let Some(expected) = start_time {
            match crate::util::process_start_time(pid) {
                Some(actual) if actual == expected => Ok(false),
                None if !monitor.is_alive() => Ok(true),
                _ => Err(BoxliteError::InvalidState("shim identity changed".into())),
            }
        } else {
            Ok(false)
        }
    }

    fn try_exit_for_start_time(
        monitor: &ProcessMonitor,
        start_time: Option<u64>,
    ) -> BoxliteResult<bool> {
        match start_time {
            Some(_) => Ok(monitor.try_wait().is_some()),
            None => monitor.try_reap_or_gone().map_err(Into::into),
        }
    }

    pub(in crate::vmm) fn request_rollback_start(
        &mut self,
        run: &VmIdentity,
    ) -> BoxliteResult<Option<bool>> {
        // The child handle remains authoritative if publication of shim.pid failed.
        if self.process.is_some() {
            return self.request_graceful_stop();
        }
        if self.stopped {
            return Ok(Some(true));
        }
        run.verify_for_cleanup(self.pid)?;
        let pid = self.valid_pid()?;
        let monitor = ProcessMonitor::from_record(PidRecord {
            pid: self.pid,
            start_time: run.process.start_time,
        });
        if Self::check_start_time(self.pid, run.process.start_time, &monitor)?
            || Self::try_exit_for_start_time(&monitor, run.process.start_time)?
        {
            return Ok(Some(true));
        }
        if unsafe { libc::kill(pid, libc::SIGTERM) } < 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                return Ok(Some(true));
            }
            return Err(error.into());
        }
        Ok(Some(Self::try_exit_for_start_time(
            &monitor,
            run.process.start_time,
        )?))
    }

    pub(in crate::vmm) fn poll_rollback_stopped(
        &mut self,
        run: &VmIdentity,
    ) -> BoxliteResult<bool> {
        if self.process.is_some() {
            return self.poll_stopped();
        }
        if self.stopped {
            return Ok(true);
        }
        let monitor = ProcessMonitor::from_record(PidRecord {
            pid: self.pid,
            start_time: run.process.start_time,
        });
        Self::try_exit_for_start_time(&monitor, run.process.start_time)
    }

    pub(in crate::vmm) fn finish_rollback_start(&mut self, run: &VmIdentity) -> BoxliteResult<()> {
        if self.process.is_some() {
            return self.finish_stop();
        }
        if self.stopped {
            return Ok(());
        }
        run.verify_for_cleanup(self.pid)?;
        let pid = self.valid_pid()?;
        let monitor = ProcessMonitor::from_record(PidRecord {
            pid: self.pid,
            start_time: run.process.start_time,
        });
        if !Self::try_exit_for_start_time(&monitor, run.process.start_time)?
            && !Self::check_start_time(self.pid, run.process.start_time, &monitor)?
        {
            if unsafe { libc::kill(pid, libc::SIGKILL) } < 0 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ESRCH) {
                    return Err(error.into());
                }
            }
            let deadline = Instant::now() + Self::GRACEFUL_SHUTDOWN_TIMEOUT;
            loop {
                if Self::try_exit_for_start_time(&monitor, run.process.start_time)? {
                    break;
                }
                if Instant::now() >= deadline {
                    return Err(BoxliteError::Engine(format!(
                        "shim {pid} did not exit after SIGKILL"
                    )));
                }
                std::thread::sleep(STOP_POLL_INTERVAL);
            }
        }
        run.check_record()?;
        crate::jailer::reap_box(&self.box_id);
        self.stopped = true;
        Ok(())
    }

    pub(in crate::vmm) fn stop_run(
        &mut self,
        run: &VmIdentity,
        timeout: Duration,
    ) -> BoxliteResult<()> {
        if self.stopped {
            return Ok(());
        }
        run.verify_for_cleanup(self.pid)?;
        self.graceful_stop(run.process.start_time, timeout)?;
        run.check_record()?;
        crate::jailer::reap_box(&self.box_id);
        self.stopped = true;
        Ok(())
    }

    fn valid_pid(&self) -> BoxliteResult<libc::pid_t> {
        i32::try_from(self.pid)
            .ok()
            .filter(|pid| *pid > 0)
            .ok_or_else(|| BoxliteError::InvalidArgument(format!("invalid shim PID {}", self.pid)))
    }

    /// Graceful shutdown of the recorded process: SIGTERM, wait, then SIGKILL.
    ///
    /// Signals only `self.pid` (the outer launcher). The full process-tree
    /// sweep happens in `stop()` after this returns — see the comment there for
    /// why the order matters (libkrun must flush before the hard cgroup kill).
    fn graceful_stop(&mut self, start_time: Option<u64>, timeout: Duration) -> BoxliteResult<()> {
        // Graceful shutdown: SIGTERM first, wait, then SIGKILL if needed.
        // This gives libkrun time to flush its virtio-blk buffers to disk,
        // preventing qcow2 corruption.
        if self.stopped {
            return Ok(());
        }
        if let Some(child) = self.process.as_mut() {
            let pid = child.id() as libc::pid_t;
            Self::stop_spawned_child(child, timeout).or_else(|error| {
                if is_already_reaped_child(pid, &error) {
                    Ok(())
                } else {
                    Err(error.into())
                }
            })
        } else {
            // A reattached shim can still be our child. Both signal phases
            // wait for its exit status, including after escalation.
            let pid = self.valid_pid()?;
            let monitor = ProcessMonitor::from_record(PidRecord {
                pid: self.pid,
                start_time,
            });
            for signal in [libc::SIGTERM, libc::SIGKILL] {
                if let Some(expected) = start_time {
                    match crate::util::process_start_time(self.pid) {
                        Some(actual) if actual == expected => {}
                        None if !monitor.is_alive() => return Ok(()),
                        _ => {
                            return Err(BoxliteError::InvalidState("shim identity changed".into()));
                        }
                    }
                }
                if unsafe { libc::kill(pid, signal) } < 0 {
                    let error = std::io::Error::last_os_error();
                    if error.raw_os_error() != Some(libc::ESRCH) {
                        return Err(error.into());
                    }
                }
                let deadline = Instant::now() + timeout;
                loop {
                    let exited = match start_time {
                        Some(_) => monitor.try_wait().is_some(),
                        None => monitor.try_reap_or_gone()?,
                    };
                    if exited {
                        return Ok(());
                    }
                    if Instant::now() >= deadline {
                        break;
                    }
                    std::thread::sleep(STOP_POLL_INTERVAL);
                }
            }
            Err(BoxliteError::Engine(format!(
                "shim {pid} did not exit after SIGKILL"
            )))
        }
    }

    fn stop_spawned_child(child: &mut SpawnedChild, timeout: Duration) -> std::io::Result<()> {
        if child.try_wait()?.is_some() {
            return Ok(());
        }
        // SAFETY: the PID comes from a successfully spawned child.
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
        let deadline = Instant::now() + timeout;
        while child.try_wait()?.is_none() {
            if Instant::now() >= deadline {
                if let Err(error) = child.kill()
                    && error.raw_os_error() != Some(libc::ESRCH)
                {
                    return Err(error);
                }
                child.wait()?;
                break;
            }
            std::thread::sleep(STOP_POLL_INTERVAL);
        }
        Ok(())
    }

    fn force_stop_spawned_child(child: &mut SpawnedChild) -> std::io::Result<()> {
        if child.try_wait()?.is_some() {
            return Ok(());
        }
        if let Err(error) = child.kill()
            && error.raw_os_error() != Some(libc::ESRCH)
        {
            return Err(error);
        }
        child.wait()?;
        Ok(())
    }

    fn force_stop_attached_pid(&self, timeout: Duration) -> BoxliteResult<()> {
        let pid = self.valid_pid()?;
        let monitor = crate::util::ProcessMonitor::new(self.pid);
        if monitor.try_reap_or_gone()? {
            return Ok(());
        }
        if unsafe { libc::kill(pid, libc::SIGKILL) } < 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ESRCH) {
                return Err(error.into());
            }
        }
        let deadline = Instant::now() + timeout;
        loop {
            if monitor.try_reap_or_gone()? {
                return Ok(());
            }
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(STOP_POLL_INTERVAL);
        }
        Err(BoxliteError::Engine(format!(
            "shim {pid} did not exit after SIGKILL"
        )))
    }
}

impl VmmHandlerTrait for ShimHandler {
    fn pid(&self) -> u32 {
        self.pid
    }

    fn stop(&mut self) -> BoxliteResult<()> {
        // Graceful shutdown of the recorded pid first, then sweep the box's
        // whole tree. `graceful_stop` only signals the recorded pid — the outer
        // bwrap launcher — and a detached box's inner pid-ns tree (inner bwrap +
        // shim + VM) outlives it, since #851 stopped applying `--die-with-parent`
        // to detached boxes. The whole tree lives in the box's cgroup, so reap it
        // by id — *after* graceful shutdown, so libkrun can flush its virtio-blk
        // buffers first (a cgroup kill is a hard kill; reaping mid-flush risks
        // qcow2 corruption). Best-effort and idempotent.
        let result = self.graceful_stop(None, GRACEFUL_SHUTDOWN_TIMEOUT);
        if result.is_ok() {
            self.stopped = true;
        }
        crate::jailer::reap_box(&self.box_id);
        result
    }

    fn request_graceful_stop(&mut self) -> BoxliteResult<Option<bool>> {
        if self.stopped {
            return Ok(Some(true));
        }
        if let Some(child) = self.process.as_mut() {
            let pid = child.id() as libc::pid_t;
            match child.try_wait() {
                Ok(Some(_)) => {
                    self.stopped = true;
                    return Ok(Some(true));
                }
                Ok(None) => {}
                Err(error) if is_already_reaped_child(pid, &error) => {
                    self.stopped = true;
                    return Ok(Some(true));
                }
                Err(error) => return Err(error.into()),
            }
            // SAFETY: the PID comes from a successfully spawned child.
            if unsafe { libc::kill(pid, libc::SIGTERM) } < 0 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ESRCH) {
                    return Err(error.into());
                }
            }
            match child.try_wait() {
                Ok(Some(_)) => {
                    self.stopped = true;
                    Ok(Some(true))
                }
                Ok(None) => Ok(Some(false)),
                Err(error) if is_already_reaped_child(pid, &error) => {
                    self.stopped = true;
                    Ok(Some(true))
                }
                Err(error) => Err(error.into()),
            }
        } else {
            let pid = self.valid_pid()?;
            let monitor = crate::util::ProcessMonitor::new(self.pid);
            if monitor.try_reap_or_gone()? {
                self.stopped = true;
                return Ok(Some(true));
            }
            if unsafe { libc::kill(pid, libc::SIGTERM) } < 0 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::ESRCH) {
                    self.stopped = true;
                    return Ok(Some(true));
                }
                return Err(error.into());
            }
            if monitor.try_reap_or_gone()? {
                self.stopped = true;
                return Ok(Some(true));
            }
            Ok(Some(false))
        }
    }

    fn poll_stopped(&mut self) -> BoxliteResult<bool> {
        if self.stopped {
            return Ok(true);
        }
        if let Some(child) = self.process.as_mut() {
            let pid = child.id() as libc::pid_t;
            match child.try_wait() {
                Ok(Some(_)) => {
                    self.stopped = true;
                    Ok(true)
                }
                Ok(None) => Ok(false),
                Err(error) if is_already_reaped_child(pid, &error) => {
                    self.stopped = true;
                    Ok(true)
                }
                Err(error) => Err(error.into()),
            }
        } else {
            let monitor = crate::util::ProcessMonitor::new(self.pid);
            let gone = monitor.try_reap_or_gone()?;
            if gone {
                self.stopped = true;
            }
            Ok(gone)
        }
    }

    fn finish_stop(&mut self) -> BoxliteResult<()> {
        let result = if self.stopped {
            Ok(())
        } else if let Some(child) = self.process.as_mut() {
            let pid = child.id() as libc::pid_t;
            Self::force_stop_spawned_child(child).or_else(|error| {
                if is_already_reaped_child(pid, &error) {
                    Ok(())
                } else {
                    Err(error.into())
                }
            })
        } else {
            self.force_stop_attached_pid(GRACEFUL_SHUTDOWN_TIMEOUT)
        };
        if result.is_ok() {
            self.stopped = true;
        }
        crate::jailer::reap_box(&self.box_id);
        result
    }

    fn is_running(&self) -> bool {
        !self.stopped && crate::util::is_process_alive(self.pid)
    }
}

/// Emit the post-spawn TRACE event with the serialized `InstanceSpec`'s
/// secrets stripped out.
///
/// The serialized `InstanceSpec` (`config_json`) carries
/// `NetworkBackendConfig.secrets` (user-provided secret values) and, when a
/// MITM proxy is configured, `ca_key_pem` — the PKCS8 CA private key. The
/// config is deliberately piped via stdin rather than CLI args so those bytes
/// stay out of `/proc/<pid>/cmdline` (see `spawn.rs:97-99`); serializing them
/// into a TRACE log would defeat that mitigation.
///
/// This helper is the single audited site for that trace event so that
/// `redacted_box_config_trace_does_not_emit_config_json` can pin the
/// behavior with a real subscriber capture rather than relying on
/// source-grep heuristics.
fn emit_redacted_box_config_trace(engine: VmmKind, box_id: &str, config_json: &str) {
    tracing::trace!(
        engine = ?engine,
        box_id = %box_id,
        json_bytes = config_json.len(),
        "Box configuration prepared (raw config not logged; contains secrets)"
    );
}

// ============================================================================
// SHIM CONTROLLER - Spawning operations
// ============================================================================

/// Controller for spawning VM subprocesses.
///
/// Spawns the `boxlite-shim` binary in a subprocess and returns a ShimHandler
/// for runtime operations. The subprocess isolation ensures that VM process
/// takeover doesn't affect the host application.
pub struct ShimController {
    binary_path: PathBuf,
    engine_type: VmmKind,
    box_id: BoxID,
    /// Box options (includes security and volumes for jailer isolation)
    options: crate::runtime::options::BoxOptions,
    /// Box filesystem layout (provides paths for stderr, sockets, etc.)
    layout: BoxFilesystemLayout,
}

impl ShimController {
    /// Create a new ShimController.
    ///
    /// # Arguments
    /// * `binary_path` - Path to the boxlite-shim binary
    /// * `engine_type` - Type of VM engine to use (libkrun, firecracker, etc.)
    /// * `box_id` - Unique identifier for this box
    /// * `options` - Box options (includes security and volumes)
    /// * `layout` - Box filesystem layout
    ///
    /// # Returns
    /// * `Ok(ShimController)` - Successfully created controller
    /// * `Err(...)` - Failed to create controller (e.g., binary not found)
    pub fn new(
        binary_path: PathBuf,
        engine_type: VmmKind,
        box_id: BoxID,
        options: crate::runtime::options::BoxOptions,
        layout: BoxFilesystemLayout,
    ) -> BoxliteResult<Self> {
        // Verify that the shim binary exists
        if !binary_path.exists() {
            return Err(BoxliteError::Engine(format!(
                "Box runner binary not found: {}",
                binary_path.display()
            )));
        }

        Ok(Self {
            binary_path,
            engine_type,
            box_id,
            options,
            layout,
        })
    }
}

fn build_serializable_config(
    engine: VmmKind,
    box_id: &BoxID,
    security: &crate::jailer::SecurityOptions,
    config: &InstanceSpec,
    guest_entrypoint: crate::vmm::Entrypoint,
) -> InstanceSpec {
    InstanceSpec {
        engine,
        box_id: box_id.to_string(),
        security: security.clone(),
        nested_virtualization: config.nested_virtualization,
        cpus: config.cpus,
        max_cpus: config.max_cpus,
        memory_mib: config.memory_mib,
        hotplug_mib: config.hotplug_mib,
        kernel: config.kernel.clone(),
        fs_shares: config.fs_shares.clone(),
        volume_access: Vec::new(),
        block_devices: config.block_devices.clone(),
        guest_entrypoint,
        transport: config.transport.clone(),
        ready_transport: config.ready_transport.clone(),
        guest_rootfs: config.guest_rootfs.clone(),
        network_backend_spec: config.network_backend_spec.clone(),
        network_backend_endpoint: None,
        disable_network: config.disable_network,
        home_dir: config.home_dir.clone(),
        console_output: config.console_output.clone(),
        exit_file: config.exit_file.clone(),
        detach: config.detach,
        checkpoint_restore: config.checkpoint_restore.clone(),
        signal_ready_on_restore: config.signal_ready_on_restore,
    }
}

fn collect_extra_ro_paths(config: &InstanceSpec) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(ref files) = config.checkpoint_restore {
        for path in [&files.state_path, &files.memory_path] {
            if !paths.contains(path) {
                paths.push(path.clone());
            }
        }
        for device in config.block_devices.devices() {
            if device.read_only && !paths.contains(&device.disk_path) {
                paths.push(device.disk_path.clone());
            }
        }
    }
    paths
}

/// Error returned by [`VmHandle::start_inner`] distinguishing failures where
/// no shim remains running from failures where stopping a spawned shim failed.
#[derive(Debug)]
pub(crate) enum StartError {
    /// Failed before shim spawn, or after the spawned shim was confirmed stopped.
    Stopped(VmmError),
    /// Shim was spawned, identity verification failed, and stopping it failed.
    /// Callers must preserve the disk and PID file and avoid cold-boot fallback.
    StopFailed { pid: u32, error: VmmError },
}

impl StartError {
    pub(crate) fn into_vmm_error(self) -> VmmError {
        match self {
            Self::Stopped(error) | Self::StopFailed { error, .. } => error,
        }
    }
}

fn classify_post_spawn_stop(
    pid: u32,
    verify_error: BoxliteError,
    exited_before_stop: bool,
    layout: &BoxFilesystemLayout,
    box_id: &str,
    stop_result: Result<BoxliteResult<()>, tokio::task::JoinError>,
) -> StartError {
    match stop_result {
        Ok(Ok(())) => {
            if exited_before_stop {
                let report = crate::litebox::CrashReport::from_exit_file(
                    &layout.exit_file_path(),
                    &layout.console_output_path(),
                    &layout.stderr_file_path(),
                    box_id,
                    None,
                );
                StartError::Stopped(report.into_start_error().into())
            } else {
                StartError::Stopped(verify_error.into())
            }
        }
        Ok(Err(stop_err)) => StartError::StopFailed {
            pid,
            error: stop_err.into(),
        },
        Err(join_err) => StartError::StopFailed {
            pid,
            error: join_err.into(),
        },
    }
}

pub(crate) struct ManagedStart<'a> {
    pub launch: &'a Launch,
    pub record: super::spawn::ChildRecorder,
}

impl VmHandle {
    /// A successful spawn does not imply guest readiness.
    pub async fn start(ctx: &ShimController, spec: InstanceSpec) -> VmmResult<Self> {
        Self::start_inner(ctx, spec, None, None)
            .await
            .map_err(StartError::into_vmm_error)
    }

    pub(crate) async fn start_restore(
        ctx: &ShimController,
        spec: InstanceSpec,
        managed: Option<ManagedStart<'_>>,
        permit: impl FnOnce(u32) -> BoxliteResult<()> + Send,
    ) -> Result<Self, StartError> {
        Self::start_inner(ctx, spec, Some(Box::new(permit)), managed).await
    }

    pub(crate) async fn start_managed(
        ctx: &ShimController,
        spec: InstanceSpec,
        managed: ManagedStart<'_>,
    ) -> VmmResult<Self> {
        Self::start_inner(ctx, spec, None, Some(managed))
            .await
            .map_err(StartError::into_vmm_error)
    }

    async fn start_inner(
        ctx: &ShimController,
        spec: InstanceSpec,
        restore: Option<super::spawn::RestorePermit<'_>>,
        managed: Option<ManagedStart<'_>>,
    ) -> Result<Self, StartError> {
        use super::spawn::BeforeWrite;
        if spec.checkpoint_restore.is_some() != restore.is_some() {
            return Err(StartError::Stopped(
                BoxliteError::InvalidState("restore requires a matching permit".into()).into(),
            ));
        }
        let launch = managed.as_ref().map(|start| start.launch);
        let permit = match managed {
            Some(ManagedStart {
                launch: Launch::Bound { .. },
                record,
            }) => Some(BeforeWrite::RecordChild { restore, record }),
            Some(start) => Some(BeforeWrite::Inline(restore.unwrap_or(start.record))),
            None => restore.map(BeforeWrite::Inline),
        };
        if spec.box_id != ctx.box_id.as_str() || spec.engine != ctx.engine_type {
            return Err(StartError::Stopped(
                BoxliteError::InvalidArgument("invalid instance identity".into()).into(),
            ));
        }
        spec.validate_capabilities().map_err(StartError::Stopped)?;
        let mut handler = ctx
            .spawn_inner(&spec, permit, launch)
            .await
            .map_err(|e| StartError::Stopped(e.into()))?;
        let pid = handler.pid();
        let identity = VmIdentity {
            box_id: ctx.box_id.clone(),
            layout: ctx.layout.clone(),
            engine: spec.engine,
            process: PidRecord {
                pid,
                start_time: crate::util::process_start_time(pid),
            },
        };
        if let Err(error) = identity.verify_strict() {
            let exited_before_stop = !crate::util::is_process_alive(pid);
            let stop_result = tokio::task::spawn_blocking(move || handler.stop()).await;
            return Err(classify_post_spawn_stop(
                pid,
                error,
                exited_before_stop,
                &ctx.layout,
                ctx.box_id.as_str(),
                stop_result,
            ));
        }
        tracing::debug!(pid, "VmHandle started shim");
        Ok(Self::new(identity, handler))
    }
}

#[async_trait::async_trait]
impl VmmController for ShimController {
    async fn start(&mut self, config: &InstanceSpec) -> BoxliteResult<Box<dyn VmmHandlerTrait>> {
        Ok(Box::new(self.spawn(config).await?))
    }
}

impl ShimController {
    async fn spawn(&self, config: &InstanceSpec) -> BoxliteResult<ShimHandler> {
        self.spawn_inner(config, None, None).await
    }

    async fn spawn_inner(
        &self,
        config: &InstanceSpec,
        permit: Option<super::spawn::BeforeWrite<'_>>,
        launch: Option<&Launch>,
    ) -> BoxliteResult<ShimHandler> {
        if config.checkpoint_restore.is_some() {
            self.engine_type
                .validate_memory_checkpoint("restore", config.nested_virtualization)?;
            if permit.is_none() {
                return Err(BoxliteError::Unsupported(
                    "restore requires a direct, authorized launch".into(),
                ));
            }
            if self.options.advanced.security.jailer_enabled {
                crate::jailer::verify_jailed_restore_ready(&self.box_id)?;
            }
        } else if permit.is_some() && launch.is_none() {
            return Err(BoxliteError::InvalidState(
                "missing checkpoint restore spec".into(),
            ));
        }

        tracing::debug!(
            "Preparing config: entrypoint.executable={}, entrypoint.args={:?}",
            config.guest_entrypoint.executable,
            config.guest_entrypoint.args
        );

        // Prepare environment with RUST_LOG if present
        // Note: We clone the config components needed for subprocess serialization
        let mut env = config.guest_entrypoint.env.clone();
        if let Ok(rust_log) = std::env::var("RUST_LOG") {
            env.push(("RUST_LOG".to_string(), rust_log.clone()));
        }

        // Create a temporary struct for serialization with modified env
        // This avoids cloning the config which now contains non-clonable NetworkBackend
        let mut guest_entrypoint = config.guest_entrypoint.clone();
        guest_entrypoint.env = env; // Use the modified env with RUST_LOG

        let serializable_config = build_serializable_config(
            self.engine_type,
            &self.box_id,
            &self.options.advanced.security,
            config,
            guest_entrypoint,
        );

        // Serialize the config for passing to subprocess
        let config_json = match launch {
            Some(net) => net.encode(&serializable_config)?,
            None => serde_json::to_string(&serializable_config)
                .map_err(|e| BoxliteError::Engine(format!("Failed to serialize config: {}", e)))?,
        };

        // Clean up stale socket file if it exists (defense in depth)
        // Only relevant for Unix sockets
        if let boxlite_shared::BoxTransport::Unix { socket_path } = &config.transport
            && socket_path.exists()
        {
            tracing::warn!("Removing stale Unix socket: {}", socket_path.display());
            let _ = std::fs::remove_file(socket_path);
        }

        // Spawn Box subprocess with piped stdio
        tracing::info!(
            engine = ?self.engine_type,
            transport = ?config.transport,
            "Starting Box subprocess"
        );
        tracing::debug!(binary = %self.binary_path.display(), "Box runner binary");
        if launch.is_none() {
            emit_redacted_box_config_trace(self.engine_type, self.box_id.as_str(), &config_json);
        }

        // Measure subprocess spawn time
        let shim_spawn_start = Instant::now();
        let shim_cache_dir = FilesystemLayout::shims_dir_for(&config.home_dir);
        // Reuse an already-staged shim directly on the caller; only cold misses
        // enter `spawn_blocking` via singleflight. Keep `cmd.spawn()` on the
        // caller thread so Linux `--die-with-parent` isn't tied to a transient
        // blocking-pool thread and cancelled starts cannot spawn orphaned shims.
        let staged_shim = if self.options.advanced.security.jailer_enabled {
            match crate::jailer::shim_cache::stage_shim_async(&self.binary_path, &shim_cache_dir)
                .await
            {
                Ok(staged) => crate::jailer::StagedShim::Staged(staged),
                Err(err @ BoxliteError::Engine(_)) => return Err(err),
                Err(err) => {
                    tracing::warn!(error = %err, "Failed to stage shim, using original");
                    crate::jailer::StagedShim::Fallback
                }
            }
        } else {
            crate::jailer::StagedShim::Unstaged
        };
        let spawner = ShimSpawner::new(
            &self.binary_path,
            &self.layout,
            self.box_id.as_str(),
            &self.options,
        )
        .with_shim_cache_dir(shim_cache_dir)
        .with_staged_shim(staged_shim)
        .with_nested_virtualization(config.nested_virtualization)
        .with_network_launch(crate::net::gvproxy::link::launch(config).await?)
        .with_volume_access(config.volume_access.clone())
        .with_extra_ro_paths(collect_extra_ro_paths(config));
        let spawned = if permit.is_some() {
            spawner
                .spawn_with_permit(
                    &config_json,
                    config.detach,
                    permit,
                    config.checkpoint_restore.is_some(),
                )
                .await?
        } else {
            spawner.spawn_async(&config_json, config.detach).await?
        };
        // spawn_duration: time to create Box subprocess
        let shim_spawn_duration = shim_spawn_start.elapsed();

        let pid = spawned.child.id();
        tracing::info!(
            box_id = %self.box_id,
            pid = pid,
            shim_spawn_duration_ms = shim_spawn_duration.as_millis(),
            "boxlite-shim subprocess spawned"
        );

        // Note: We don't wait for guest readiness here anymore.
        // GuestConnectTask handles waiting for guest readiness,
        // which allows reusing that task across spawn/restart/reconnect.

        // Create handler from spawned shim (takes ownership of child + keepalive)
        let handler = ShimHandler::from_spawned(spawned, self.box_id.clone());

        tracing::info!(
            box_id = %self.box_id,
            "VM subprocess started successfully"
        );

        Ok(handler)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// Captures `tracing` output into a shared byte buffer so a test can
    /// assert what was (and wasn't) written by an event emitted within
    /// `tracing::subscriber::with_default`.
    #[derive(Clone)]
    struct BufWriter(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for BufWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for BufWriter {
        type Writer = BufWriter;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// Behavioral regression for the leak fixed in this commit: feed a
    /// `config_json` whose body contains sentinel CA-key / secret bytes
    /// into the helper that is the *only* site allowed to emit the
    /// post-spawn TRACE event, capture every byte the subscriber writes,
    /// and assert the sentinels never appear — while the redacted fields
    /// (`box_id`, `json_bytes`) do. If any future change reintroduces
    /// `config = %config_json` (or any other form that lets the raw bytes
    /// reach the subscriber), the sentinel assertion fires.
    #[test]
    fn redacted_box_config_trace_does_not_emit_config_json() {
        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(BufWriter(buf.clone()))
            .with_ansi(false)
            .finish();

        let key_sentinel = "PKCS8_PRIVATE_KEY_SENTINEL_DO_NOT_LEAK";
        let secret_sentinel = "USER_SECRET_VALUE_SENTINEL_DO_NOT_LEAK";
        let config_json = format!(
            r#"{{"secrets":[{{"name":"db","value":"{}"}}],"ca_key_pem":"-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----"}}"#,
            secret_sentinel, key_sentinel
        );
        let expected_len = config_json.len();

        tracing::subscriber::with_default(subscriber, || {
            emit_redacted_box_config_trace(VmmKind::Libkrun, "test-box-id", &config_json);
        });

        let output = String::from_utf8(buf.lock().unwrap().clone()).expect("utf8 trace output");

        assert!(
            !output.contains(key_sentinel),
            "CA private key sentinel leaked into trace output: {output}"
        );
        assert!(
            !output.contains(secret_sentinel),
            "user secret sentinel leaked into trace output: {output}"
        );
        assert!(
            output.contains("test-box-id"),
            "box_id (non-sensitive) should appear in trace output: {output}"
        );
        assert!(
            output.contains(&format!("json_bytes={expected_len}")),
            "json_bytes redacted summary should appear: {output}"
        );
    }

    /// Workspace-wide regression: the behavioral test above pins the helper
    /// itself. It does **not** pin the invariant that the helper is the
    /// *only* site emitting `config_json` to a `tracing::*` macro — a new
    /// `tracing::trace!(config = %config_json, ...)` added anywhere else in
    /// the workspace (this crate, the shim binary which reads the same
    /// JSON from stdin, etc.) would slip past it.
    ///
    /// `tracing`'s `%` (Display) and `?` (Debug) field-value sigils are
    /// unambiguous markers for "this expression's formatted output goes
    /// into the event". Forbid both `%config_json` and `?config_json`
    /// anywhere in production source under the workspace's `src/`. Test
    /// code (anything past the first `#[cfg(test)]` in each file) is
    /// exempt so this patrol can talk about the patterns it catches
    /// without tripping over itself.
    #[test]
    fn no_config_json_in_tracing_sigil_workspace_wide() {
        fn walk_rs(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            let entries = match std::fs::read_dir(dir) {
                Ok(e) => e,
                Err(_) => return,
            };
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    walk_rs(&p, out);
                } else if p.extension().is_some_and(|e| e == "rs") {
                    out.push(p);
                }
            }
        }

        // CARGO_MANIFEST_DIR points at this crate (src/boxlite); the
        // workspace root is two levels up, and the workspace-level source
        // tree (which also includes src/shim, src/cli, …) lives at
        // <workspace-root>/src.
        let workspace_src = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("src");
        let mut files = Vec::new();
        walk_rs(&workspace_src, &mut files);
        assert!(
            !files.is_empty(),
            "patrol found zero .rs files under {}",
            workspace_src.display()
        );

        let forbidden = ["%config_json", "?config_json"];
        let mut offenders = Vec::new();
        for path in &files {
            let src = match std::fs::read_to_string(path) {
                Ok(s) => s,
                Err(_) => continue,
            };
            // Strip every `#[cfg(test)]` block (only the first one is
            // sufficient because tests sit at the bottom of a file by
            // convention; if a project ever puts a `#[cfg(test)]` in the
            // middle, the patrol still gates everything above the first
            // such marker).
            let production = match src.find("#[cfg(test)]") {
                Some(idx) => &src[..idx],
                None => &src,
            };
            for needle in &forbidden {
                if production.contains(needle) {
                    offenders.push(format!("{}: contains {needle:?}", path.display()));
                }
            }
        }

        assert!(
            offenders.is_empty(),
            "`config_json` reached a `tracing::*` field sigil in production code — \
             that string carries secrets and a PKCS8 CA private key. Route the \
             log through `emit_redacted_box_config_trace` instead.\n  {}",
            offenders.join("\n  ")
        );
    }

    #[tokio::test]
    async fn classify_post_spawn_stop_distinguishes_stopped_and_stop_failed() {
        use crate::runtime::layout::FsLayoutConfig;

        let dir = tempfile::tempdir().unwrap();
        let layout = BoxFilesystemLayout::new(
            dir.path().join("box"),
            FsLayoutConfig::without_bind_mount(),
            false,
        );
        std::fs::create_dir_all(layout.root()).unwrap();
        std::fs::write(
            layout.exit_file_path(),
            r#"{"exit_code":1,"type":"error","message":"boom","error_kind":"unsupported"}"#,
        )
        .unwrap();

        // Confirmed stop while alive -> Stopped with verify error.
        let alive_stopped = classify_post_spawn_stop(
            1234,
            BoxliteError::InvalidState("shim identity mismatch".into()),
            false,
            &layout,
            "test-box",
            Ok(Ok(())),
        );
        assert!(matches!(
            alive_stopped,
            StartError::Stopped(VmmError::Runtime(BoxliteError::InvalidState(msg)))
                if msg == "shim identity mismatch"
        ));

        // Confirmed stop after exit -> Stopped with crash report start error.
        let exited_stopped = classify_post_spawn_stop(
            1234,
            BoxliteError::InvalidState("shim identity mismatch".into()),
            true,
            &layout,
            "test-box",
            Ok(Ok(())),
        );
        assert!(matches!(
            exited_stopped,
            StartError::Stopped(VmmError::Runtime(BoxliteError::Unsupported(msg)))
                if msg.contains("boom")
        ));

        // handler.stop() failed -> StopFailed carrying PID.
        let stop_err = classify_post_spawn_stop(
            5678,
            BoxliteError::InvalidState("shim identity mismatch".into()),
            false,
            &layout,
            "test-box",
            Ok(Err(BoxliteError::Engine("still alive".into()))),
        );
        assert!(matches!(
            stop_err,
            StartError::StopFailed {
                pid: 5678,
                error: VmmError::Runtime(BoxliteError::Engine(msg)),
            } if msg == "still alive"
        ));

        // spawn_blocking panicked -> StopFailed carrying PID.
        let join_err = tokio::task::spawn_blocking(|| -> BoxliteResult<()> {
            panic!("stop task panicked");
        })
        .await;
        let panic_err = classify_post_spawn_stop(
            9012,
            BoxliteError::InvalidState("shim identity mismatch".into()),
            false,
            &layout,
            "test-box",
            join_err,
        );
        assert!(matches!(
            panic_err,
            StartError::StopFailed {
                pid: 9012,
                error: VmmError::Worker(_),
            }
        ));
    }
}

#[cfg(test)]
#[path = "tests/shim_checkpoint.rs"]
mod checkpoint_tests;
