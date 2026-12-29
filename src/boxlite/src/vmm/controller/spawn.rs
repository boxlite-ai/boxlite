//! Subprocess spawning for boxlite-shim binary.

use std::{
    path::{Path, PathBuf},
    process::{Child, Stdio},
};

use crate::jailer::{Jail, JailerBuilder, PathAccess, StagedShim};
use crate::runtime::layout::BoxFilesystemLayout;
use crate::runtime::options::{BoxOptions, NetworkSpec};
use crate::util::HostDiagnostic;
use crate::util::configure_library_env;
use boxlite_shared::errors::{BoxliteError, BoxliteResult};

use super::watchdog;

/// Files libkrun and the native VMM read on Linux to decide whether the loaded
/// KVM module allows nesting. Absent on macOS, where the probe is a syscall.
const NESTED_VIRT_PROBE_PATHS: [&str; 2] = [
    "/sys/module/kvm_intel/parameters/nested",
    "/sys/module/kvm_amd/parameters/nested",
];

const STDIN_FAILURE_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(50);

/// Handle to a spawned shim process, either via `std::process::Command` or
/// Linux's no-fork `clone3` fast path.
pub(crate) enum SpawnedChild {
    Std(Child),
    #[cfg(target_os = "linux")]
    Pid {
        pid: u32,
        status: Option<std::process::ExitStatus>,
    },
}

impl SpawnedChild {
    #[cfg(target_os = "linux")]
    pub(crate) fn from_pid(pid: u32) -> Self {
        Self::Pid { pid, status: None }
    }

    pub(crate) fn id(&self) -> u32 {
        match self {
            Self::Std(child) => child.id(),
            #[cfg(target_os = "linux")]
            Self::Pid { pid, .. } => *pid,
        }
    }

    #[cfg(target_os = "linux")]
    fn waitpid_retry(pid: u32, options: i32) -> std::io::Result<Option<std::process::ExitStatus>> {
        use std::os::unix::process::ExitStatusExt;
        let mut raw_status: i32 = 0;
        loop {
            let ret = unsafe { libc::waitpid(pid as libc::pid_t, &mut raw_status, options) };
            if ret == 0 {
                return Ok(None);
            }
            if ret > 0 {
                return Ok(Some(std::process::ExitStatus::from_raw(raw_status)));
            }
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EINTR) {
                return Err(err);
            }
        }
    }

    pub(crate) fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        match self {
            Self::Std(child) => child.try_wait(),
            #[cfg(target_os = "linux")]
            Self::Pid { pid, status } => {
                if let Some(st) = *status {
                    return Ok(Some(st));
                }
                let res = Self::waitpid_retry(*pid, libc::WNOHANG)?;
                if let Some(st) = res {
                    *status = Some(st);
                }
                Ok(res)
            }
        }
    }

    pub(crate) fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        match self {
            Self::Std(child) => child.wait(),
            #[cfg(target_os = "linux")]
            Self::Pid { pid, status } => {
                if let Some(st) = *status {
                    return Ok(st);
                }
                let st =
                    Self::waitpid_retry(*pid, 0)?.expect("blocking waitpid(0) must return status");
                *status = Some(st);
                Ok(st)
            }
        }
    }

    pub(crate) fn kill(&mut self) -> std::io::Result<()> {
        match self {
            Self::Std(child) => child.kill(),
            #[cfg(target_os = "linux")]
            Self::Pid { pid, status } => {
                if status.is_some() {
                    return Ok(());
                }
                let ret = unsafe { libc::kill(*pid as libc::pid_t, libc::SIGKILL) };
                if ret == 0 {
                    Ok(())
                } else {
                    let err = std::io::Error::last_os_error();
                    if err.raw_os_error() == Some(libc::ESRCH) {
                        Ok(())
                    } else {
                        Err(err)
                    }
                }
            }
        }
    }
}

/// RAII guard that kills and reaps a spawned child if an error occurs before
/// ownership is transferred to `SpawnedShim`.
struct ChildGuard(Option<SpawnedChild>);

pub(super) type RestorePermit<'a> = Box<dyn FnOnce(u32) -> BoxliteResult<()> + Send + 'a>;
pub(super) type ChildRecorder = Box<dyn FnOnce(u32) -> BoxliteResult<()> + Send + 'static>;

/// Restore borrows the caller's cleanup guard. Managed boot owns its SQLite write.
pub(super) enum BeforeWrite<'a> {
    Inline(RestorePermit<'a>),
    RecordChild {
        restore: Option<RestorePermit<'a>>,
        record: ChildRecorder,
    },
}

impl ChildGuard {
    fn new(child: SpawnedChild) -> Self {
        Self(Some(child))
    }

    fn try_wait_briefly(
        &mut self,
        timeout: std::time::Duration,
    ) -> Option<std::process::ExitStatus> {
        let child = self.0.as_mut()?;
        let deadline = std::time::Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return Some(status),
                Ok(None) => {
                    let now = std::time::Instant::now();
                    if now >= deadline {
                        return None;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(5).min(deadline - now));
                }
                Err(_) => return None,
            }
        }
    }

    async fn try_wait_briefly_async(
        &mut self,
        timeout: std::time::Duration,
    ) -> Option<std::process::ExitStatus> {
        let child = self.0.as_mut()?;
        let deadline = std::time::Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return Some(status),
                Ok(None) => {
                    let now = std::time::Instant::now();
                    if now >= deadline {
                        return None;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(5).min(deadline - now))
                        .await;
                }
                Err(_) => return None,
            }
        }
    }

    fn disarm(mut self) -> SpawnedChild {
        self.0.take().expect("ChildGuard already disarmed")
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

enum ChildStdinHandle {
    Std(std::process::ChildStdin),
    #[cfg(target_os = "linux")]
    File(std::fs::File),
}

impl std::io::Write for ChildStdinHandle {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Std(stdin) => stdin.write(buf),
            #[cfg(target_os = "linux")]
            Self::File(file) => file.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Std(stdin) => stdin.flush(),
            #[cfg(target_os = "linux")]
            Self::File(file) => file.flush(),
        }
    }
}

/// A shim that was spawned, with its child process handle and optional keepalive.
///
/// The `keepalive` holds the parent side of the watchdog pipe. While it exists,
/// the shim's watchdog thread blocks on `poll()`. Dropping it closes the pipe
/// write end, delivering POLLHUP to the shim and triggering graceful shutdown.
pub struct SpawnedShim {
    pub(crate) child: SpawnedChild,
    /// Parent-side watchdog keepalive. Dropping triggers shim shutdown.
    /// `None` for detached boxes (no watchdog).
    pub keepalive: Option<watchdog::Keepalive>,
}

/// Spawns `boxlite-shim` with full isolation, environment, and watchdog.
///
/// Composes: Jailer (isolation) + watchdog (lifecycle) + env/stdio setup.
///
/// # Fields
///
/// Stable inputs grouped into the struct; variable inputs (`config_json`, `detach`)
/// are passed to [`spawn()`](Self::spawn).
pub struct ShimSpawner<'a> {
    binary_path: &'a Path,
    layout: &'a BoxFilesystemLayout,
    shim_cache_dir: Option<PathBuf>,
    staged_shim: StagedShim,
    box_id: &'a str,
    options: &'a BoxOptions,
    nested_virtualization: bool,
    network_launch: Option<String>,
    volume_access: Vec<PathAccess>,
    extra_ro_paths: Vec<PathBuf>,
}

impl<'a> ShimSpawner<'a> {
    pub fn new(
        binary_path: &'a Path,
        layout: &'a BoxFilesystemLayout,
        box_id: &'a str,
        options: &'a BoxOptions,
    ) -> Self {
        Self {
            binary_path,
            layout,
            shim_cache_dir: None,
            staged_shim: StagedShim::Unstaged,
            box_id,
            options,
            nested_virtualization: false,
            network_launch: None,
            volume_access: Vec::new(),
            extra_ro_paths: Vec::new(),
        }
    }

    #[cfg(target_os = "linux")]
    fn apply_cpu_quota(&self) -> BoxliteResult<()> {
        use crate::runtime::constants::vm_defaults::DEFAULT_CPUS;
        use crate::runtime::cpu_count::CpuCount;

        let limit = CpuCount::new(self.options.cpus.unwrap_or(f64::from(DEFAULT_CPUS)))?;
        let security = &self.options.advanced.security;
        if !security.jailer_enabled {
            if limit.is_fractional() {
                return Err(BoxliteError::Engine("CPU limit requires the jailer".into()));
            }
            tracing::info!(
                box_id = self.box_id,
                cpus = limit.cores(),
                reason = "jailer_disabled",
                "CPU quota skipped"
            );
            return Ok(());
        }
        // Best-effort, like cgroup setup and membership: a host without a
        // delegated CPU controller must still be able to start the Box.
        if let Err(error) =
            crate::jailer::cgroup::set_cpu_max(self.box_id, limit, &security.resource_limits)
        {
            tracing::error!(
                box_id = %self.box_id,
                cpus = limit.cores(),
                error = %error,
                "Cannot apply CPU limit; starting the Box without a CPU bandwidth limit"
            );
        }
        Ok(())
    }

    /// Grant the confined shim the host files libkrun and the native VMM probe
    /// for nested virtualization. The caller passes the value from the VM request
    /// it is about to serialize, which is the authority on what the shim runs.
    pub fn with_nested_virtualization(mut self, enabled: bool) -> Self {
        self.nested_virtualization = enabled;
        self
    }

    pub(crate) fn with_network_launch(mut self, launch: Option<String>) -> Self {
        self.network_launch = launch;
        self
    }

    pub(crate) fn with_shim_cache_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.shim_cache_dir = Some(dir.into());
        self
    }

    pub(crate) fn with_staged_shim(mut self, staged_shim: StagedShim) -> Self {
        self.staged_shim = staged_shim;
        self
    }

    pub fn with_volume_access(mut self, paths: Vec<PathAccess>) -> Self {
        self.volume_access = paths;
        self
    }

    pub fn with_extra_ro_paths(mut self, paths: Vec<PathBuf>) -> Self {
        self.extra_ro_paths = paths;
        self
    }

    /// Host files this shim's VM request needs to read. Empty unless the box
    /// asked for nesting, so an ordinary box widens its sandbox by nothing.
    fn required_probe_paths(&self) -> &'static [&'static str] {
        if self.nested_virtualization {
            &NESTED_VIRT_PROBE_PATHS
        } else {
            &[]
        }
    }

    /// Filesystem grants beyond the jailer's standard set: read-only, and only
    /// the probes this host actually has — bwrap refuses to bind a missing one.
    fn additional_path_access(&self) -> Vec<PathAccess> {
        let mut access: Vec<PathAccess> = self
            .required_probe_paths()
            .iter()
            .map(PathBuf::from)
            .filter(|path| path.exists())
            .map(|path| PathAccess {
                path,
                writable: false,
            })
            .chain(self.volume_access.clone())
            .collect();

        for path in &self.extra_ro_paths {
            if !access.iter().any(|existing| existing.path == *path) {
                access.push(PathAccess {
                    path: path.clone(),
                    writable: false,
                });
            }
        }
        access
    }

    fn jailer_builder(&self, detach: bool) -> JailerBuilder {
        let mut builder = JailerBuilder::new()
            .with_box_id(self.box_id)
            .with_layout(self.layout.clone())
            .with_security(self.options.advanced.security.clone())
            .with_volumes(self.options.volumes.clone())
            .with_mounts(self.options.mounts.clone())
            .with_additional_path_access(self.additional_path_access())
            .with_network_backend_enabled(matches!(
                &self.options.network,
                NetworkSpec::Enabled { .. }
            ))
            .with_detach(detach)
            .with_network_launch(self.network_launch.clone())
            .with_staged_shim(self.staged_shim.clone());

        if let Some(dir) = &self.shim_cache_dir {
            builder = builder.with_shim_cache_dir(dir);
        }
        builder
    }

    fn build_jail_and_watchdog(
        &self,
        detach: bool,
    ) -> BoxliteResult<(
        crate::jailer::Jailer<crate::jailer::PlatformSandbox>,
        Option<watchdog::Keepalive>,
        Option<watchdog::ChildSetup>,
    )> {
        // 1. Create watchdog pipe (non-detached only)
        let (keepalive, child_setup) = if !detach {
            let (k, s) = watchdog::create()?;
            (Some(k), Some(s))
        } else {
            (None, None)
        };

        // 2. Build jailer with optional FD preservation for watchdog pipe.
        // `with_detach(detach)` threads the lifecycle choice into the
        // jailer's pre_exec chain (setsid vs. process_group).
        let mut builder = self.jailer_builder(detach);
        if let Some(ref setup) = child_setup {
            builder = builder.with_preserved_fd(setup.raw_fd(), watchdog::PIPE_FD);
        }

        let jail = builder.build()?;
        Ok((jail, keepalive, child_setup))
    }

    fn spawn_child(
        &self,
        jail: &crate::jailer::Jailer<crate::jailer::PlatformSandbox>,
        require_cgroup: bool,
    ) -> BoxliteResult<(ChildGuard, Option<ChildStdinHandle>)> {
        #[cfg(target_os = "linux")]
        self.apply_cpu_quota()?;

        // 4. Build isolated command / Linux no-fork spawn — no CLI args, config sent via stdin pipe
        let no_args: &[String] = &[];
        let stderr_file = self.create_stderr_file()?;

        #[cfg(target_os = "linux")]
        if let Some(spawned) =
            self.try_spawn_no_fork_child(jail, no_args, &stderr_file, require_cgroup)?
        {
            return Ok(spawned);
        }

        #[cfg(target_os = "linux")]
        let skip_host_env =
            jail.is_native_landlock() && self.options.advanced.security.jailer_enabled;
        #[cfg(not(target_os = "linux"))]
        let skip_host_env = false;

        self.spawn_command_child(
            jail.try_command_with_cgroup(self.binary_path, no_args, require_cgroup)?,
            stderr_file,
            skip_host_env,
        )
    }

    fn finish_spawn(
        &self,
        jail: &crate::jailer::Jailer<crate::jailer::PlatformSandbox>,
        keepalive: Option<watchdog::Keepalive>,
        child_setup: Option<watchdog::ChildSetup>,
        config_json: &str,
    ) -> BoxliteResult<SpawnedShim> {
        let (mut guard, stdin) = self.spawn_child(jail, false)?;
        if let Some(stdin) = stdin {
            self.write_config_stdin(&mut guard, stdin, config_json)?;
        }

        // 9. Close read end in parent (child inherited it via fork/clone)
        drop(child_setup);

        Ok(SpawnedShim {
            child: guard.disarm(),
            keepalive,
        })
    }

    async fn finish_spawn_async(
        &self,
        prepare: impl Future<Output = BoxliteResult<(ChildGuard, Option<ChildStdinHandle>)>>,
        keepalive: Option<watchdog::Keepalive>,
        child_setup: Option<watchdog::ChildSetup>,
        config_json: &str,
        permit: Option<BeforeWrite<'_>>,
    ) -> BoxliteResult<SpawnedShim> {
        let (mut guard, stdin) = prepare.await?;
        self.deliver_config(&mut guard, stdin, config_json, permit)
            .await?;

        // 9. Close read end in parent (child inherited it via fork/clone)
        drop(child_setup);

        Ok(SpawnedShim {
            child: guard.disarm(),
            keepalive,
        })
    }

    async fn deliver_config(
        &self,
        guard: &mut ChildGuard,
        stdin: Option<ChildStdinHandle>,
        config_json: &str,
        permit: Option<BeforeWrite<'_>>,
    ) -> BoxliteResult<()> {
        let Some(stdin) = stdin else {
            return if permit.is_some() {
                Err(BoxliteError::Engine(
                    "missing authorized config pipe".into(),
                ))
            } else {
                Ok(())
            };
        };
        if let Some(permit) = permit {
            let pid = guard.0.as_ref().expect("new child").id();
            match permit {
                BeforeWrite::Inline(check) => check(pid)?,
                BeforeWrite::RecordChild { restore, record } => {
                    if let Some(permit) = restore {
                        permit(pid)?;
                    }
                    tokio::task::spawn_blocking(move || record(pid))
                        .await
                        .map_err(|e| {
                            BoxliteError::Internal(format!("Recording shim PID failed: {e}"))
                        })??
                }
            }
        }
        // write_all runs on the first poll; only error diagnostics suspend.
        self.write_config_stdin_async(guard, stdin, config_json)
            .await
    }

    /// Spawn the shim subprocess with jailer isolation and optional watchdog.
    ///
    /// When `detach` is false, creates a watchdog pipe so the shim detects
    /// parent death via POLLHUP. When `detach` is true, no watchdog is created.
    ///
    /// # Returns
    /// * `SpawnedShim` containing the child process and optional keepalive
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn spawn(&self, config_json: &str, detach: bool) -> BoxliteResult<SpawnedShim> {
        let (jail, keepalive, child_setup) = self.build_jail_and_watchdog(detach)?;

        // 3. Setup pre-spawn isolation (cgroups on Linux, no-op on macOS)
        jail.prepare()?;

        self.finish_spawn(&jail, keepalive, child_setup, config_json)
    }

    /// Async counterpart to [`spawn`](Self::spawn) that awaits `jail.prepare_async()`
    /// and uses `tokio::time::sleep` for cgroup drain retries and stdin-failure
    /// diagnostics so async worker threads are never blocked and cancellation stops
    /// immediately without leaving a background thread running, while keeping
    /// `clone3` / `cmd.spawn()` on the caller thread to preserve `--die-with-parent`
    /// and cancellation semantics.
    pub(crate) async fn spawn_async(
        &self,
        config_json: &str,
        detach: bool,
    ) -> BoxliteResult<SpawnedShim> {
        self.spawn_with_permit(config_json, detach, None, false)
            .await
    }

    pub(super) async fn spawn_with_permit(
        &self,
        config_json: &str,
        detach: bool,
        permit: Option<BeforeWrite<'_>>,
        restoring: bool,
    ) -> BoxliteResult<SpawnedShim> {
        let require_cgroup = restoring && self.options.advanced.security.jailer_enabled;
        let (jail, keepalive, child_setup) = self.build_jail_and_watchdog(detach)?;
        let prepare = async {
            jail.prepare_async(require_cgroup).await?;
            self.spawn_child(&jail, require_cgroup)
        };
        self.finish_spawn_async(prepare, keepalive, child_setup, config_json, permit)
            .await
    }

    #[cfg(target_os = "linux")]
    fn try_spawn_no_fork_child(
        &self,
        jail: &crate::jailer::Jailer<crate::jailer::PlatformSandbox>,
        args: &[String],
        stderr_file: &std::fs::File,
        require_cgroup: bool,
    ) -> BoxliteResult<Option<(ChildGuard, Option<ChildStdinHandle>)>> {
        let Some(mut plan) = jail.build_linux_spawn_plan(self.binary_path, args, require_cgroup)?
        else {
            return Ok(None);
        };
        if !plan.native_landlock {
            self.configure_env(&mut plan.cmd);
        }
        match super::linux_spawn::spawn_no_fork(&plan, stderr_file)? {
            super::linux_spawn::NoForkOutcome::Spawned { pid, stdin_write } => Ok(Some((
                ChildGuard::new(SpawnedChild::from_pid(pid)),
                Some(ChildStdinHandle::File(stdin_write)),
            ))),
            super::linux_spawn::NoForkOutcome::FallbackToCommand => Ok(None),
        }
    }

    // Write config to stdin, then close (shim reads until EOF).
    // For typical configs (~2-5KB), write_all completes immediately. For large
    // configs (>16KB on macOS, >64KB on Linux), write_all blocks until the
    // child drains the buffer — which it does as its first action in main().
    fn write_config_stdin(
        &self,
        guard: &mut ChildGuard,
        mut stdin: impl std::io::Write,
        config_json: &str,
    ) -> BoxliteResult<()> {
        if let Err(e) = stdin.write_all(config_json.as_bytes()) {
            drop(stdin);
            let diagnostic = self.diagnose_stdin_failure(guard, &e);
            return Err(self.log_and_wrap_stdin_error(diagnostic, &e));
        }
        Ok(())
    }

    async fn write_config_stdin_async(
        &self,
        guard: &mut ChildGuard,
        mut stdin: impl std::io::Write,
        config_json: &str,
    ) -> BoxliteResult<()> {
        if let Err(e) = stdin.write_all(config_json.as_bytes()) {
            drop(stdin);
            let status = guard
                .try_wait_briefly_async(STDIN_FAILURE_WAIT_TIMEOUT)
                .await;
            let diagnostic = self.build_stdin_failure_diagnostic(status, &e);
            return Err(self.log_and_wrap_stdin_error(diagnostic, &e));
        }
        Ok(())
    }

    fn log_and_wrap_stdin_error(
        &self,
        diagnostic: HostDiagnostic,
        e: &std::io::Error,
    ) -> BoxliteError {
        tracing::error!(box_id = %self.box_id, error = %e, "{}", diagnostic.operator());
        BoxliteError::Engine(diagnostic.into_client())
    }

    fn diagnose_stdin_failure(
        &self,
        guard: &mut ChildGuard,
        err: &std::io::Error,
    ) -> HostDiagnostic {
        let status = guard.try_wait_briefly(STDIN_FAILURE_WAIT_TIMEOUT);
        self.build_stdin_failure_diagnostic(status, err)
    }

    fn build_stdin_failure_diagnostic(
        &self,
        status: Option<std::process::ExitStatus>,
        err: &std::io::Error,
    ) -> HostDiagnostic {
        use std::io::{Read, Seek, SeekFrom};
        use std::os::unix::process::ExitStatusExt;

        const STDERR_TAIL_BYTES: u64 = 2048;

        let client = if status.is_some() {
            "Failed to start box: startup process exited while receiving configuration"
        } else {
            "Failed to start box: could not deliver startup configuration"
        };
        let mut details = Vec::new();
        if let Some(status) = status {
            if let Some(sig) = status.signal() {
                details.push(format!("child killed by signal {sig}"));
            } else if let Some(code) = status.code() {
                details.push(format!("child exited with status {code}"));
            } else {
                details.push(format!("child exited ({status})"));
            }
        }

        if let Ok(mut file) = std::fs::File::open(self.layout.stderr_file_path())
            && let Ok(meta) = file.metadata()
        {
            let start = meta.len().saturating_sub(STDERR_TAIL_BYTES);
            if file.seek(SeekFrom::Start(start)).is_ok() {
                let mut buf = Vec::with_capacity(STDERR_TAIL_BYTES as usize);
                if file.take(STDERR_TAIL_BYTES).read_to_end(&mut buf).is_ok() {
                    let text = String::from_utf8_lossy(&buf);
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        details.push(format!("shim stderr: {trimmed}"));
                    }
                }
            }
        }

        let operator = if details.is_empty() {
            format!(
                "box_id={}: Failed to write config to shim stdin: {err}",
                self.box_id
            )
        } else {
            format!(
                "box_id={}: Failed to write config to shim stdin: {err} ({})",
                self.box_id,
                details.join("; ")
            )
        };
        HostDiagnostic::new(client, operator)
    }

    fn spawn_command_child(
        &self,
        mut cmd: std::process::Command,
        stderr_file: std::fs::File,
        skip_host_env: bool,
    ) -> BoxliteResult<(ChildGuard, Option<ChildStdinHandle>)> {
        if !skip_host_env {
            self.configure_env(&mut cmd);
        }

        // stdin=piped: config JSON is sent via stdin to avoid /proc/cmdline exposure
        // (config contains CA private keys and secret values)
        cmd.stdin(Stdio::piped());
        cmd.stdout(Stdio::null());
        cmd.stderr(Stdio::from(stderr_file));

        let mut child = cmd.spawn().map_err(|e| {
            let err_msg = format!(
                "Failed to spawn VM subprocess at {}: {}",
                self.binary_path.display(),
                e
            );
            tracing::error!("{}", err_msg);
            BoxliteError::Engine(err_msg)
        })?;

        let stdin = child.stdin.take().map(ChildStdinHandle::Std);
        Ok((ChildGuard::new(SpawnedChild::Std(child)), stdin))
    }

    fn configure_env(&self, cmd: &mut std::process::Command) {
        // Non-sensitive process marker used by recovery to validate shim PIDs
        // without putting the full InstanceSpec back into /proc/<pid>/cmdline.
        cmd.env("BOXLITE_BOX_ID", self.box_id);
        let key = crate::net::gvproxy::link::SHIM_LINK;
        cmd.env_remove(key);
        if let Some(launch) = &self.network_launch {
            cmd.env(key, launch);
        }

        // Pass debugging environment variables to subprocess
        if let Ok(rust_log) = std::env::var("RUST_LOG") {
            cmd.env("RUST_LOG", rust_log);
        }
        if let Ok(rust_backtrace) = std::env::var("RUST_BACKTRACE") {
            cmd.env("RUST_BACKTRACE", rust_backtrace);
        }

        // Keep temp artifacts inside the box-scoped allowlist when using the
        // built-in macOS seatbelt profile. libkrun may create a transient
        // `krun-empty-root-*` under `env::temp_dir()` when booting from block
        // devices; under deny-default seatbelt this must resolve to an
        // explicitly granted path.
        if self.options.advanced.security.jailer_enabled
            && self.options.advanced.security.sandbox_profile.is_none()
        {
            let tmp_dir = self.layout.tmp_dir();
            cmd.env("TMPDIR", &tmp_dir);
            cmd.env("TMP", &tmp_dir);
            cmd.env("TEMP", &tmp_dir);
        }

        // Set library search paths for bundled dependencies (e.g., libkrunfw.so)
        configure_library_env(cmd, std::ptr::null());
    }

    fn create_stderr_file(&self) -> BoxliteResult<std::fs::File> {
        // Create stderr file BEFORE spawn to capture ALL errors including pre-main dyld errors.
        // This is critical: dyld errors happen before main() and would go to /dev/null otherwise.
        let stderr_file_path = self.layout.stderr_file_path();
        std::fs::File::create(&stderr_file_path).map_err(|e| {
            BoxliteError::Storage(format!(
                "Failed to create stderr file {}: {}",
                stderr_file_path.display(),
                e
            ))
        })
    }
}

#[cfg(all(test, target_os = "linux"))]
#[path = "tests/fractional_cpus_membership.rs"]
mod fractional_cpus_membership_tests;

#[cfg(all(test, target_os = "linux"))]
#[path = "tests/no_fork_spawn.rs"]
mod no_fork_spawn_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::layout::{BoxFilesystemLayout, FsLayoutConfig};
    use std::ffi::OsStr;

    #[tokio::test]
    async fn checkpoint_cancelled_or_failed_preparation_never_requests_delivery() {
        let home = tempfile::tempdir().unwrap();
        let layout = BoxFilesystemLayout::new(
            home.path().join("box"),
            FsLayoutConfig::without_bind_mount(),
            false,
        );
        layout.prepare().unwrap();
        let mut options = BoxOptions::default();
        options.advanced.security.jailer_enabled = false;
        let missing = home.path().join("absent-shim");
        let spawner = ShimSpawner::new(&missing, &layout, "box", &options);
        let permit = || BeforeWrite::Inline(Box::new(|_| panic!("no child")));
        tokio::select! {
            biased;
            _ = spawner.finish_spawn_async(std::future::pending(), None, None, "config", Some(permit())) => panic!(),
            _ = std::future::ready(()) => (),
        }
        // Make stderr_file_path a directory so spawn_child fails before fork/exec on all platforms.
        std::fs::create_dir_all(layout.stderr_file_path()).unwrap();
        let failed = spawner
            .spawn_with_permit("config", true, Some(permit()), true)
            .await;
        assert!(failed.is_err());
    }

    #[tokio::test]
    async fn managed_child_recording_runs_off_the_executor_before_delivery() {
        use std::io::Read;
        let layout = test_layout();
        let options = BoxOptions::default();
        let spawner = ShimSpawner::new(Path::new("/bin/cat"), &layout, "test-box", &options);
        let mut child = std::process::Command::new("/bin/cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = ChildStdinHandle::Std(child.stdin.take().unwrap());
        let mut stdout = child.stdout.take().unwrap();
        let mut guard = ChildGuard::new(SpawnedChild::Std(child));
        let executor = std::thread::current().id();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let record = BeforeWrite::RecordChild {
            restore: None,
            record: Box::new(move |_| {
                tx.send(std::thread::current().id()).unwrap();
                Err(BoxliteError::InvalidState("record refused".into()))
            }),
        };
        let result = spawner
            .deliver_config(&mut guard, Some(stdin), "config", Some(record))
            .await;
        assert!(result.is_err());
        assert_ne!(rx.await.unwrap(), executor);
        let mut received = String::new();
        stdout.read_to_string(&mut received).unwrap();
        assert!(received.is_empty());
    }

    #[tokio::test]
    async fn checkpoint_config_requires_a_pipe_and_one_successful_permission() {
        use std::io::Read;
        let layout = test_layout();
        let options = BoxOptions::default();
        let spawner = ShimSpawner::new(Path::new("/bin/cat"), &layout, "test-box", &options);
        for (allow, managed) in [(false, false), (true, false), (false, true), (true, true)] {
            let mut child = std::process::Command::new("/bin/cat")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let pid = child.id();
            let stdin = ChildStdinHandle::Std(child.stdin.take().unwrap());
            let mut stdout = child.stdout.take().unwrap();
            let mut guard = ChildGuard::new(SpawnedChild::Std(child));
            let no_pipe = spawner.deliver_config(
                &mut guard,
                None,
                "config",
                Some(BeforeWrite::Inline(Box::new(|_| panic!()))),
            );
            assert!(no_pipe.await.is_err());
            let mut admitted = None;
            let restore: RestorePermit<'_> = Box::new(|actual| {
                admitted = Some(actual);
                if !allow {
                    return Err(BoxliteError::InvalidState("refused".into()));
                }
                Ok(())
            });
            let (tx, mut rx) = tokio::sync::oneshot::channel();
            let permit = if managed {
                BeforeWrite::RecordChild {
                    restore: Some(restore),
                    record: Box::new(move |actual| {
                        tx.send(actual).unwrap();
                        Ok(())
                    }),
                }
            } else {
                BeforeWrite::Inline(restore)
            };
            let result = spawner
                .deliver_config(&mut guard, Some(stdin), "config", Some(permit))
                .await;
            assert_eq!(admitted, Some(pid));
            assert_eq!(rx.try_recv().ok(), (allow && managed).then_some(pid));
            assert_eq!(result.is_ok(), allow);
            let mut received = String::new();
            stdout.read_to_string(&mut received).unwrap();
            assert_eq!(received, if allow { "config" } else { "" });
        }
    }

    fn test_layout() -> BoxFilesystemLayout {
        BoxFilesystemLayout::new(
            PathBuf::from("/tmp/box"),
            FsLayoutConfig::without_bind_mount(),
            false,
        )
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn fractional_cpus_quota_write_failure_does_not_block_start() {
        let layout = test_layout();
        let mut options = BoxOptions::default();
        options.advanced.security.jailer_enabled = false;
        let unlimited = ShimSpawner::new(Path::new("/unused"), &layout, "test-box", &options);
        assert!(unlimited.apply_cpu_quota().is_ok());
        options.cpus = Some(2.0);
        let integer = ShimSpawner::new(Path::new("/unused"), &layout, "test-box", &options);
        assert!(integer.apply_cpu_quota().is_ok());
        options.cpus = Some(0.125);
        let limited = ShimSpawner::new(Path::new("/unused"), &layout, "test-box", &options);
        assert!(
            limited.apply_cpu_quota().is_err(),
            "disabled jailer still rejects a fractional allocation"
        );
        options.advanced.security.jailer_enabled = true;
        let limited = ShimSpawner::new(
            Path::new("/unused"),
            &layout,
            "missing-fractional-cpus-test",
            &options,
        );
        assert!(
            limited.apply_cpu_quota().is_ok(),
            "a failed cpu.max write must not block start"
        );
    }

    #[test]
    fn test_build_shim_args() {
        let layout = test_layout();
        let options = BoxOptions::default();

        let spawner = ShimSpawner::new(
            Path::new("/usr/bin/boxlite-shim"),
            &layout,
            "test-box",
            &options,
        );

        // No CLI args — config is sent via stdin pipe
        // Just verify the spawner was created without error
        assert_eq!(spawner.box_id, "test-box");
    }

    #[test]
    fn unmanaged_jailer_clears_inherited_network_launch() {
        let layout = test_layout();
        let options = BoxOptions::default();
        let spawner = ShimSpawner::new(Path::new("/bin/true"), &layout, "test-box", &options);
        let jailer = spawner.jailer_builder(false).build().unwrap();
        let cmd = jailer.try_command(Path::new("/bin/true"), &[]).unwrap();
        let key = crate::net::gvproxy::link::SHIM_LINK;
        let args: Vec<_> = cmd.get_args().collect();
        if args.iter().any(|arg| *arg == "--clearenv") {
            assert!(!args.windows(2).any(|w| w[0] == "--setenv" && w[1] == key));
        } else {
            assert!(cmd.get_envs().any(|(k, v)| k == key && v.is_none()));
        }
    }

    #[test]
    fn managed_network_reaches_jailer_command() {
        let layout = test_layout();
        let options = BoxOptions::default();
        let key = crate::net::gvproxy::link::SHIM_LINK;
        let spawner = ShimSpawner::new(Path::new("/bin/true"), &layout, "test-box", &options)
            .with_network_launch(Some("managed-launch".into()));
        let jailer = spawner.jailer_builder(false).build().unwrap();
        let cmd = jailer.try_command(Path::new("/bin/true"), &[]).unwrap();
        let args: Vec<_> = cmd.get_args().collect();
        if let Some(i) = args.iter().position(|arg| *arg == "--clearenv") {
            assert!(
                args[i..]
                    .windows(3)
                    .any(|w| w[0] == "--setenv" && w[1] == key && w[2] == "managed-launch")
            );
        } else {
            assert!(
                cmd.get_envs()
                    .any(|(k, v)| k == key && v == Some("managed-launch".as_ref()))
            );
        }
    }

    #[test]
    fn spawn_forwards_explicit_shim_cache_dir_to_jailer() {
        let layout = test_layout();
        let options = BoxOptions::default();
        let cache_dir = PathBuf::from("/tmp/custom-shim-cache");
        let spawner = ShimSpawner::new(Path::new("/bin/true"), &layout, "test-box", &options)
            .with_shim_cache_dir(&cache_dir);

        let jailer = spawner.jailer_builder(false).build().unwrap();

        assert_eq!(jailer.resolve_shim_cache_dir(), Some(cache_dir));
    }

    /// The probe grant widens the shim's sandbox, so only a box that asked for
    /// nesting may request it.
    ///
    /// Asserted on the requested set rather than the resolved grants: the
    /// grants are filtered by what this host has, which would make the
    /// off-by-default half vacuously true anywhere `/sys/module/kvm_*` is
    /// absent — every macOS dev machine.
    #[test]
    fn only_nested_virtualization_requests_the_probe_paths() {
        let layout = test_layout();
        let options = BoxOptions::default();
        let spawner = ShimSpawner::new(
            Path::new("/usr/bin/boxlite-shim"),
            &layout,
            "test-box",
            &options,
        );

        assert!(
            spawner.required_probe_paths().is_empty(),
            "a box that did not ask for nesting must request no extra paths"
        );
        assert_eq!(
            spawner
                .with_nested_virtualization(true)
                .required_probe_paths(),
            NESTED_VIRT_PROBE_PATHS,
        );
    }

    /// Whatever survives the host filter must be read-only and inside the probe
    /// set — a grant is sandbox surface, so it may never widen beyond that.
    #[test]
    fn probe_path_grants_are_read_only_and_confined() {
        let layout = test_layout();
        let options = BoxOptions::default();

        for grant in ShimSpawner::new(
            Path::new("/usr/bin/boxlite-shim"),
            &layout,
            "test-box",
            &options,
        )
        .with_nested_virtualization(true)
        .additional_path_access()
        {
            assert!(!grant.writable, "probe grants must be read-only: {grant:?}");
            assert!(
                grant.path.exists(),
                "must not grant a path that is not there: {grant:?}"
            );
            assert!(
                NESTED_VIRT_PROBE_PATHS
                    .iter()
                    .any(|probe| Path::new(probe) == grant.path),
                "must not grant anything outside the probe set: {grant:?}"
            );
        }
    }

    #[test]
    fn managed_volume_grants_include_only_the_payload() {
        let layout = test_layout();
        let options = BoxOptions::default();
        let volume_root = PathBuf::from("/home/test/volumes/volume-id");
        let payload = volume_root.join("_data");
        let spawner = ShimSpawner::new(Path::new("/bin/true"), &layout, "box", &options)
            .with_volume_access(vec![PathAccess {
                path: payload.clone(),
                writable: false,
            }]);

        let paths = spawner.additional_path_access();
        assert!(
            paths
                .iter()
                .any(|entry| entry.path == payload && !entry.writable)
        );
        assert!(!paths.iter().any(|entry| entry.path == volume_root));
    }

    #[test]
    fn extra_ro_paths_grants_read_only_access_without_duplicates() {
        let layout = test_layout();
        let options = BoxOptions::default();
        let state = PathBuf::from("/home/test/checkpoints/c1/state");
        let memory = PathBuf::from("/home/test/checkpoints/c1/memory");
        let rootfs = PathBuf::from("/home/test/checkpoints/c1/guest-rootfs.ext4");
        let spawner = ShimSpawner::new(Path::new("/bin/true"), &layout, "box", &options)
            .with_volume_access(vec![PathAccess {
                path: rootfs.clone(),
                writable: false,
            }])
            .with_extra_ro_paths(vec![state.clone(), memory.clone(), rootfs.clone()]);

        let paths = spawner.additional_path_access();
        assert!(paths.iter().any(|p| p.path == state && !p.writable));
        assert!(paths.iter().any(|p| p.path == memory && !p.writable));
        assert_eq!(paths.iter().filter(|p| p.path == rootfs).count(), 1);
    }

    #[test]
    fn test_configure_env_sets_box_scoped_temp_dir() {
        use crate::runtime::advanced_options::{AdvancedBoxOptions, SecurityOptions};
        use crate::runtime::layout::{BoxFilesystemLayout, FsLayoutConfig};
        use std::path::PathBuf;

        let layout = BoxFilesystemLayout::new(
            PathBuf::from("/tmp/box"),
            FsLayoutConfig::without_bind_mount(),
            false,
        );
        let mut advanced = AdvancedBoxOptions::default();
        advanced.security = SecurityOptions {
            jailer_enabled: true,
            ..SecurityOptions::default()
        };
        let options = BoxOptions {
            advanced,
            ..BoxOptions::default()
        };

        let spawner = ShimSpawner::new(
            Path::new("/usr/bin/boxlite-shim"),
            &layout,
            "test-box",
            &options,
        );

        let mut cmd = std::process::Command::new("/usr/bin/true");
        spawner.configure_env(&mut cmd);

        let envs: std::collections::HashMap<_, _> = cmd.get_envs().collect();
        let expected = layout.tmp_dir();

        assert_eq!(
            envs.get(OsStr::new("BOXLITE_BOX_ID")).and_then(|v| *v),
            Some(OsStr::new("test-box"))
        );
        assert_eq!(
            envs.get(OsStr::new("TMPDIR")).and_then(|v| *v),
            Some(expected.as_os_str())
        );
        assert_eq!(
            envs.get(OsStr::new("TMP")).and_then(|v| *v),
            Some(expected.as_os_str())
        );
        assert_eq!(
            envs.get(OsStr::new("TEMP")).and_then(|v| *v),
            Some(expected.as_os_str())
        );
    }

    #[test]
    fn test_configure_env_does_not_override_temp_for_custom_profile() {
        use crate::runtime::advanced_options::{AdvancedBoxOptions, SecurityOptions};
        use crate::runtime::layout::{BoxFilesystemLayout, FsLayoutConfig};
        use std::path::PathBuf;

        let layout = BoxFilesystemLayout::new(
            PathBuf::from("/tmp/box"),
            FsLayoutConfig::without_bind_mount(),
            false,
        );
        let mut advanced = AdvancedBoxOptions::default();
        advanced.security = SecurityOptions {
            jailer_enabled: true,
            sandbox_profile: Some(PathBuf::from("/tmp/custom.sbpl")),
            ..SecurityOptions::default()
        };
        let options = BoxOptions {
            advanced,
            ..BoxOptions::default()
        };

        let spawner = ShimSpawner::new(
            Path::new("/usr/bin/boxlite-shim"),
            &layout,
            "test-box",
            &options,
        );

        let mut cmd = std::process::Command::new("/usr/bin/true");
        spawner.configure_env(&mut cmd);

        let envs: std::collections::HashMap<_, _> = cmd.get_envs().collect();
        assert!(!envs.contains_key(OsStr::new("TMPDIR")));
        assert!(!envs.contains_key(OsStr::new("TMP")));
        assert!(!envs.contains_key(OsStr::new("TEMP")));
    }

    /// Detached spawn must produce a child that is its own session
    /// leader. Without `setsid`, a SIGHUP to the parent's controlling
    /// terminal cascades into the daemon — breaking detach.
    ///
    /// Revert procedure: comment out the
    /// `.with_detach(detach)` builder call in `spawn()`.
    /// This test must then fail with `child_sid == parent_sid`.
    #[cfg(unix)]
    #[test]
    fn shim_spawner_detached_creates_new_session() {
        use crate::runtime::advanced_options::SecurityOptions;
        use crate::runtime::layout::{BoxFilesystemLayout, FsLayoutConfig};
        use std::time::Duration;
        use tempfile::TempDir;

        let parent_sid = unsafe { libc::getsid(0) };

        let tmp = TempDir::new_in("/tmp").expect("tempdir");
        let box_dir = tmp.path().join("box");
        std::fs::create_dir_all(&box_dir).expect("mkdir box");
        let layout = BoxFilesystemLayout::new(box_dir, FsLayoutConfig::without_bind_mount(), false);
        // Disable jailer: on macOS the default wraps the child in
        // sandbox-exec, which would block the `/usr/bin/yes` stand-in.
        // The setsid pre_exec hook is unaffected by sandbox state.
        let mut options = BoxOptions::default();
        options.advanced.security = SecurityOptions::disabled();
        let spawner = ShimSpawner::new(
            std::path::Path::new("/usr/bin/yes"),
            &layout,
            "shimspawnertest",
            &options,
        );

        let spawned = spawner.spawn("", true).expect("spawn detached");
        let pid = spawned.child.id();

        std::thread::sleep(Duration::from_millis(100));
        let child_sid = unsafe { libc::getsid(pid as i32) };

        unsafe {
            libc::kill(pid as i32, libc::SIGKILL);
            libc::waitpid(pid as i32, std::ptr::null_mut(), 0);
        }

        assert_eq!(
            child_sid, pid as i32,
            "detached ShimSpawner::spawn must produce a session-leader child. \
             Got sid={child_sid}, expected {pid}. parent_sid={parent_sid}. \
             Without setsid, a SIGHUP to the parent's controlling terminal \
             would cascade into the detached shim."
        );
        assert_ne!(
            child_sid, parent_sid,
            "shim's session id must differ from parent's"
        );
    }

    /// Non-detached spawn must produce a child that is its own
    /// process-group leader so `killpg(shim_pid, SIGKILL)` reaps the
    /// shim + grandchildren (libkrun threads, gvproxy) atomically.
    ///
    /// Revert procedure: comment out the
    /// `.with_detach(detach)` builder call in `spawn()`.
    /// This test must then fail with `child_pgid == parent_pgid`.
    #[cfg(unix)]
    #[test]
    fn shim_spawner_non_detached_creates_new_pgroup() {
        use crate::runtime::advanced_options::SecurityOptions;
        use crate::runtime::layout::{BoxFilesystemLayout, FsLayoutConfig};
        use std::time::Duration;
        use tempfile::TempDir;

        let parent_pgid = unsafe { libc::getpgid(0) };

        let tmp = TempDir::new_in("/tmp").expect("tempdir");
        let box_dir = tmp.path().join("box");
        std::fs::create_dir_all(&box_dir).expect("mkdir box");
        let layout = BoxFilesystemLayout::new(box_dir, FsLayoutConfig::without_bind_mount(), false);
        let mut options = BoxOptions::default();
        options.advanced.security = SecurityOptions::disabled();
        let spawner = ShimSpawner::new(
            std::path::Path::new("/usr/bin/yes"),
            &layout,
            "shimspawnertest",
            &options,
        );

        let spawned = spawner.spawn("", false).expect("spawn non-detached");
        let pid = spawned.child.id();

        std::thread::sleep(Duration::from_millis(100));
        let child_pgid = unsafe { libc::getpgid(pid as i32) };

        unsafe {
            libc::kill(pid as i32, libc::SIGKILL);
            libc::waitpid(pid as i32, std::ptr::null_mut(), 0);
        }

        assert_eq!(
            child_pgid, pid as i32,
            "non-detached ShimSpawner::spawn must produce a pgroup-leader child. \
             Got pgid={child_pgid}, expected {pid}. parent_pgid={parent_pgid}. \
             Without process_group(0), killpg(shim_pid) would target the \
             parent's pgroup."
        );
        assert_ne!(
            child_pgid, parent_pgid,
            "shim's pgid must differ from parent's"
        );
    }

    #[cfg(unix)]
    #[test]
    fn write_config_stdin_async_live_child_does_not_block_tokio_and_uses_neutral_client_error() {
        use std::os::fd::FromRawFd;

        let tmp = tempfile::tempdir().expect("tempdir");
        let box_id = "test-live-box";
        let box_dir = tmp.path().join(box_id);
        std::fs::create_dir_all(&box_dir).expect("mkdir box");
        let layout = BoxFilesystemLayout::new(box_dir, FsLayoutConfig::without_bind_mount(), false);
        let options = BoxOptions::default();
        let spawner = ShimSpawner::new(Path::new("/bin/sleep"), &layout, box_id, &options);

        let child = std::process::Command::new("sleep")
            .arg("5")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn live child");
        let child_pid = child.id();
        let mut guard = ChildGuard::new(SpawnedChild::Std(child));

        let mut fds = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        unsafe { libc::close(fds[0]) };
        let broken_pipe = unsafe { std::fs::File::from_raw_fd(fds[1]) };

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build current_thread runtime");

        let err = rt.block_on(async {
            let write =
                spawner.write_config_stdin_async(&mut guard, broken_pipe, "{\"test\":true}");
            tokio::pin!(write);
            let first_poll =
                std::future::poll_fn(|cx| std::task::Poll::Ready(write.as_mut().poll(cx))).await;
            assert!(
                first_poll.is_pending(),
                "write_config_stdin_async must yield Pending while waiting on a live child instead of blocking the worker"
            );
            write.await.expect_err("write to broken pipe must fail")
        });

        match err {
            BoxliteError::Engine(msg) => {
                assert_eq!(
                    msg,
                    "Failed to start box: could not deliver startup configuration"
                );
                crate::util::assert_client_safe(&msg, box_id);
            }
            other => panic!("expected BoxliteError::Engine, got {other:?}"),
        }

        drop(guard);
        let mut raw_status: libc::c_int = 0;
        let ret =
            unsafe { libc::waitpid(child_pid as libc::pid_t, &mut raw_status, libc::WNOHANG) };
        assert_eq!(
            ret, -1,
            "ChildGuard drop must have killed and reaped child {child_pid}"
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD),
            "expected ECHILD proving no zombie child remains"
        );
    }

    #[cfg(unix)]
    #[test]
    fn write_config_stdin_async_exited_child_reports_exit_client_error() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let box_id = "test-exited-box";
        let box_dir = tmp.path().join(box_id);
        std::fs::create_dir_all(&box_dir).expect("mkdir box");
        let layout = BoxFilesystemLayout::new(box_dir, FsLayoutConfig::without_bind_mount(), false);
        let options = BoxOptions::default();
        let spawner = ShimSpawner::new(Path::new("/bin/sh"), &layout, box_id, &options);

        let mut child = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg("exit 42")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn exiting child");
        let stdin = child.stdin.take().expect("piped stdin");
        let status = child.wait().expect("wait exiting child");
        assert_eq!(status.code(), Some(42));
        let mut guard = ChildGuard::new(SpawnedChild::Std(child));

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build current_thread runtime");

        let err = rt.block_on(async {
            spawner
                .write_config_stdin_async(&mut guard, stdin, "{\"test\":true}")
                .await
                .expect_err("write to exited child stdin must fail")
        });

        match err {
            BoxliteError::Engine(msg) => {
                assert_eq!(
                    msg,
                    "Failed to start box: startup process exited while receiving configuration"
                );
                crate::util::assert_client_safe(&msg, box_id);
            }
            other => panic!("expected BoxliteError::Engine, got {other:?}"),
        }
    }
}
