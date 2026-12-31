//! Box implementation - holds config, state, and lazily-initialized VM resources.

// ============================================================================
// IMPORTS
// ============================================================================

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use futures::stream::BoxStream;
use parking_lot::{Mutex, RwLock};
use tokio::sync::{OnceCell, oneshot};
use tokio_util::sync::CancellationToken;

use boxlite_shared::errors::{BoxliteError, BoxliteResult};

use super::attach::AttachOptions;
use super::config::BoxConfig;
use super::exec::{
    BoxCommand, ExecStderr, ExecStdin, ExecStdout, Execution, SyncExecResult,
    collect_sync_execution,
};
use super::state::BoxState;
use crate::disk::Disk;
use crate::event_listener::EventListener;
#[cfg(target_os = "linux")]
use crate::fs::BindMountHandle;
use crate::litebox::copy::CopyOptions;
use crate::litebox::{
    BoxConnection, BoxTunnel, SshConfig, SshStatus, SshUsageBatch, TunnelOptions,
};
use crate::lock::{LockGuard, Locker, OwnedLockGuard};
use crate::metrics::{BoxMetrics, BoxMetricsStorage, LiveMetricsSample};
use crate::net::NetworkBackend;
use crate::portal::GuestSession;
use crate::runtime::layout::BoxFilesystemLayout;
use crate::runtime::rt_impl::SharedRuntimeImpl;
use crate::runtime::types::{BoxStatus, ContainerID};
use crate::vmm::VmHandle;
use crate::{BoxID, BoxInfo};

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod cpu;
mod host_cpu;
#[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
pub(super) mod mounts;
mod operations;
mod outbound;
#[cfg(any(feature = "runner-internal", all(test, feature = "gvproxy")))]
mod proxy;
pub(crate) use operations::{BoxEvent, BoxRun};
use operations::{StopCommit, StopReason};

// ============================================================================
// TYPE ALIASES
// ============================================================================

/// Shared reference to BoxImpl.
pub type SharedBoxImpl = Arc<BoxImpl>;

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
#[path = "box_impl/tests/resize.rs"]
mod resize_tests;

/// Reaps a test helper process on drop, so a failed assertion does not leak a
/// `sleep` stand-in for the rest of its lifetime.
#[cfg(test)]
pub(crate) struct ChildGuard(pub(crate) std::process::Child);

#[cfg(test)]
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

// ============================================================================
// LIVE STATE
// ============================================================================

/// Timeout applied independently to guest `GetMetrics` and host `gvproxy /stats`.
const METRICS_SOURCE_TIMEOUT: Duration = Duration::from_secs(2);

/// Live state - lazily initialized when VM is started.
///
/// Contains all resources related to a running VM instance.
/// Separated from BoxImpl to allow operations like `info()` without initializing LiveState.
pub(crate) struct LiveState {
    /// Host access to this box's shim generation: stop, metrics and device control.
    pub(super) vm: VmHandle,
    pub(super) guest_session: GuestSession,
    #[allow(
        dead_code,
        reason = "read by restore commit and full checkpoint capture"
    )]
    pub(super) checkpoint_disks: std::sync::OnceLock<Arc<super::checkpoint::RunningDisks>>,

    /// Host-side network control backend (gvproxy ServicesMux client), owned
    /// beside `guest_session`. `None` when the box was created network-disabled.
    network: Option<Arc<dyn NetworkBackend>>,

    /// Port bindings confirmed while constructing this live VM. Retaining them
    /// here lets `info()` report the current lifecycle without backend I/O.
    published_ports: Option<crate::litebox::ports::LivePublishedPorts>,

    // Metrics
    metrics: BoxMetricsStorage,
    cpu: Mutex<host_cpu::CpuSampler>,

    // Disk resources (kept for lifecycle management)
    _container_rootfs_disk: Disk,
    #[allow(dead_code)]
    guest_rootfs_disk: Option<Disk>,

    // Platform-specific
    #[cfg(target_os = "linux")]
    #[allow(dead_code)]
    bind_mount: Option<BindMountHandle>,

    /// Agent installs of this VM run: one at a time, and the agents folder
    /// mounted at most once. A stop drops the mount along with this state.
    #[cfg_attr(
        not(feature = "test-support"),
        allow(
            dead_code,
            reason = "first production installer is the agent catalog (#2322)"
        )
    )]
    agent_installs: tokio::sync::Mutex<()>,
    agents_mounted: OnceCell<()>,
    /// Effective boot configuration for this live VM generation (including
    /// offline CPU/memory overrides applied when the VM started).
    #[cfg_attr(
        not(all(target_os = "linux", target_arch = "x86_64")),
        allow(dead_code)
    )]
    pub(super) boot_config: Option<BoxConfig>,

    /// Restored container ID overriding `config.container.id` for app-level
    /// snapshot boxes and their reattached handles.
    container_id_override: Option<ContainerID>,
}

impl LiveState {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        vm: VmHandle,
        guest_session: GuestSession,
        network: Option<Box<dyn NetworkBackend>>,
        published_ports: Option<crate::litebox::ports::LivePublishedPorts>,
        metrics: BoxMetricsStorage,
        container_rootfs_disk: Disk,
        guest_rootfs_disk: Option<Disk>,
        #[cfg(target_os = "linux")] bind_mount: Option<BindMountHandle>,
    ) -> Self {
        Self {
            vm,
            guest_session,
            checkpoint_disks: std::sync::OnceLock::new(),
            network: network.map(Arc::from),
            published_ports,
            metrics,
            cpu: Mutex::default(),
            _container_rootfs_disk: container_rootfs_disk,
            guest_rootfs_disk,
            #[cfg(target_os = "linux")]
            bind_mount,
            agent_installs: tokio::sync::Mutex::new(()),
            agents_mounted: OnceCell::new(),
            boot_config: None,
            container_id_override: None,
        }
    }

    pub(crate) fn with_container_id_override(
        mut self,
        container_id_override: Option<ContainerID>,
    ) -> Self {
        self.container_id_override = container_id_override;
        self
    }
}

// ============================================================================
// BOX IMPL
// ============================================================================

/// Box implementation - created immediately, holds config and state.
///
/// VM resources are held in LiveState and lazily initialized on first use.
pub(crate) struct BoxImpl {
    // --- Always available ---
    pub(crate) config: BoxConfig,
    pub(crate) state: Arc<RwLock<BoxState>>,
    // Persisted active container id observed when this handle was built; used
    // before `live` is populated without locking `state`.
    initial_container_id: Option<ContainerID>,
    // A later refresh can observe another VM before attachment succeeds.
    origin: outbound::HandleOrigin,
    pub(crate) runtime: SharedRuntimeImpl,
    pub(crate) layout: BoxFilesystemLayout,
    /// Cancellation token for this box (child of runtime's token).
    /// When cancelled (via stop() or runtime shutdown), all operations abort gracefully.
    pub(crate) shutdown_token: CancellationToken,
    /// Cancellation token for execution operations on this handle.
    /// Cancelled on handle stop() or force box removal after passing admission
    /// (before active-box teardown, or on confirmed inactive-box removal),
    /// independent of handle lifetime.
    pub(crate) exec_shutdown_token: CancellationToken,
    auto_removed: AtomicBool,
    pub(super) pending_logs: parking_lot::Mutex<Option<super::logs::LogSender>>,

    /// Event listeners (from runtime options).
    pub(crate) event_listeners: Vec<Arc<dyn EventListener>>,

    // --- Lazily initialized ---
    live: OnceCell<LiveState>,

    /// Single-flights Container.Start across implicit and explicit callers.
    /// Bootstrap, reattach, and checkpoint restore pre-set the cell when init
    /// is already running or restored.
    container_start: Arc<OnceCell<()>>,
    /// Completion of the one background start scheduled by explicit callers.
    started_rx: Mutex<Option<oneshot::Receiver<()>>>,

    #[cfg(test)]
    background_starts: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    background_starts_finished: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    background_start_finished: Arc<tokio::sync::Notify>,
    #[cfg(test)]
    outbound_before_persist: Option<Arc<tokio::sync::Barrier>>,
    #[cfg(test)]
    pub(crate) commit_before_save_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    pub(crate) commit_before_disarm_hook: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl BoxImpl {
    // ========================================================================
    // CONSTRUCTION
    // ========================================================================

    /// Create BoxImpl with config and state (LiveState not initialized yet).
    ///
    /// LiveState will be lazily initialized when operations requiring it are called.
    ///
    /// # Arguments
    /// * `config` - Box configuration
    /// * `state` - Initial box state
    /// * `runtime` - Shared runtime reference
    /// * `shutdown_token` - Child token from runtime for coordinated shutdown
    pub(crate) fn new(
        config: BoxConfig,
        state: BoxState,
        runtime: SharedRuntimeImpl,
        shutdown_token: CancellationToken,
    ) -> Self {
        let layout = runtime
            .layout
            .box_layout(config.id.as_str(), config.options.advanced.isolate_mounts)
            .expect(
                "box_layout is structurally infallible — only warns on isolate_mounts mismatch",
            );
        let exec_shutdown_token = shutdown_token.child_token();
        let initial_container_id = state.container_id.clone();
        Self {
            config,
            origin: outbound::HandleOrigin::from_state(&state, &layout),
            state: Arc::new(RwLock::new(state)),
            initial_container_id,
            runtime,
            layout,
            shutdown_token,
            exec_shutdown_token,
            auto_removed: AtomicBool::new(false),
            pending_logs: Default::default(),
            event_listeners: Vec::new(), // populated from runtime options
            live: OnceCell::new(),
            container_start: Arc::new(OnceCell::new()),
            started_rx: Mutex::new(None),
            #[cfg(test)]
            background_starts: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            background_starts_finished: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            #[cfg(test)]
            background_start_finished: Arc::new(tokio::sync::Notify::new()),
            #[cfg(test)]
            outbound_before_persist: None,
            #[cfg(test)]
            commit_before_save_hook: None,
            #[cfg(test)]
            commit_before_disarm_hook: None,
        }
    }

    pub(crate) fn with_exec_shutdown_token(
        mut self,
        exec_shutdown_token: CancellationToken,
    ) -> Self {
        self.exec_shutdown_token = exec_shutdown_token;
        self
    }

    #[cfg(test)]
    pub(crate) fn set_live_for_test(&self, live: LiveState) -> bool {
        self.live.set(live).is_ok()
    }

    /// The shim generation this handle's cached live state holds.
    pub(crate) fn live_vm(&self) -> Option<VmHandle> {
        self.live.get().map(|live| live.vm.clone())
    }

    #[cfg(test)]
    pub(crate) fn exec_token_for_test(&self) -> &CancellationToken {
        &self.exec_shutdown_token
    }

    #[cfg(test)]
    pub(crate) fn is_live_initialized_for_test(&self) -> bool {
        self.live.initialized()
    }

    /// Adopted runs need exit observation even after callers release their handles.
    pub(crate) fn watch_running_box(&self) -> BoxliteResult<()> {
        self.runtime
            .watchers
            .arm(self, &self.state.read(), None, None)
    }

    // ========================================================================
    // ACCESSORS (no LiveState required)
    // ========================================================================

    pub(crate) fn id(&self) -> &BoxID {
        &self.config.id
    }

    /// Resolve disk admission without holding state while waiting for it.
    pub(crate) fn disk_locker(&self) -> BoxliteResult<Arc<dyn Locker>> {
        let lock_id = self.state.read().lock_id.ok_or_else(|| {
            BoxliteError::Internal(format!("box {} is missing lock_id", self.id()))
        })?;
        self.runtime.disk_lock_manager.retrieve(lock_id)
    }

    /// Hold disk admission and recheck that the box row still exists before running disk work.
    pub(crate) async fn with_disk_admission<Fut, R>(&self, fut: Fut) -> BoxliteResult<R>
    where
        Fut: Future<Output = BoxliteResult<R>>,
    {
        let locker = self.disk_locker()?;
        let _lock = LockGuard::new_async(locker.as_ref()).await;
        self.ensure_box_exists()?;
        fut.await
    }

    /// Confirm the box row still exists after acquiring disk admission, so waiters
    /// holding an old FD cannot perform disk work after the box has been removed.
    pub(crate) fn ensure_box_exists(&self) -> BoxliteResult<()> {
        self.runtime.box_manager.update_box(self.id())?;
        Ok(())
    }

    async fn complete_exit_cleanup(&self, lifecycle: &dyn Locker) -> BoxliteResult<()> {
        let disk = self.disk_locker()?;
        let _disk_guard = LockGuard::new_async(disk.as_ref()).await;
        self.ensure_box_exists()?;
        let _lifecycle_guard = LockGuard::new_async(lifecycle).await;
        let state = self.refresh_state()?;
        if state.status != BoxStatus::Stopped
            || state.pid.is_some()
            || !self.config.options.removes_on_stop()
            || self.auto_removed.load(Ordering::Acquire)
            || state.lock_id != Some(lifecycle.id())
            || disk.id() != lifecycle.id()
        {
            return Ok(());
        }
        self.runtime.remove_box_holding_admissions(
            self.id(),
            false,
            self.config.clone(),
            state,
            lifecycle.id(),
        )?;
        self.auto_removed.store(true, Ordering::Release);
        Ok(())
    }

    pub(crate) fn container_id(&self) -> &str {
        if let Some(live) = self.live.get() {
            return live
                .container_id_override
                .as_ref()
                .map_or_else(|| self.config.container.id.as_str(), ContainerID::as_str);
        }
        self.initial_container_id
            .as_ref()
            .map_or_else(|| self.config.container.id.as_str(), ContainerID::as_str)
    }

    fn container_id_for_state<'a>(&'a self, state: &'a BoxState) -> &'a str {
        if let Some(live) = self.live.get() {
            return live
                .container_id_override
                .as_ref()
                .map_or_else(|| self.config.container.id.as_str(), ContainerID::as_str);
        }
        state
            .container_id
            .as_ref()
            .map_or_else(|| self.config.container.id.as_str(), ContainerID::as_str)
    }

    fn effective_container_id(&self) -> String {
        if let Some(live) = self.live.get() {
            return live
                .container_id_override
                .as_ref()
                .map_or_else(|| self.config.container.id.as_str(), ContainerID::as_str)
                .to_owned();
        }
        self.state
            .read()
            .container_id
            .as_ref()
            .map_or_else(|| self.config.container.id.as_str(), ContainerID::as_str)
            .to_owned()
    }

    /// Metadata for this box. Local reads are synchronous: everything comes
    /// from persisted state plus the bindings this handle itself published.
    pub(crate) fn info(&self) -> BoxInfo {
        let state = self.state.read();
        let mut info = BoxInfo::new(&self.config, &state);
        // Bindings are only reportable while the shim that owns their listeners
        // is still the live one — a recycled PID must not inherit them.
        if state.status.is_active()
            && let Some(lifecycle) = crate::util::PidFileReader::at(self.layout.pid_file_path())
                .verified_shim()
                .map(|shim| shim.identity())
            && state.pid == Some(lifecycle.pid)
            && let Some(bindings) = self
                .live
                .get()
                .and_then(|live| live.published_ports.as_ref())
                .and_then(|published_ports| published_ports.bindings_for(lifecycle))
            && let Some(network) = info.network.as_mut()
        {
            network.published_ports = Some(bindings.to_vec());
        }
        info
    }

    pub(crate) fn refresh_network_policy(&self) -> BoxliteResult<()> {
        let persisted = self.runtime.box_manager.update_box(&self.config.id)?;
        self.state.write().outbound_policy = persisted.outbound_policy;
        Ok(())
    }

    // ========================================================================
    // OPERATIONS (require LiveState)
    // ========================================================================

    /// Whether this local handle is fresh and eligible to arm runtime logs before boot.
    #[cfg(any(test, feature = "runner-internal"))]
    pub(super) fn can_configure_runtime_logs(&self) -> bool {
        self.state.read().status.can_start()
            && !self.live.initialized()
            && !self.shutdown_token.is_cancelled()
    }

    #[cfg(test)]
    pub(crate) async fn start(&self) -> BoxliteResult<()> {
        self.start_with_limits(None).await
    }

    /// Start the box (initialize VM).
    ///
    /// For Configured boxes: full pipeline (filesystem, rootfs, spawn, connect, init)
    /// For Stopped boxes: restart pipeline (reuse rootfs, spawn, connect, init)
    ///
    /// A Running VM may still have an unstarted container; this starts its main command once.
    pub(super) async fn start_with_limits(
        &self,
        limits: Option<super::state::BootLimits>,
    ) -> BoxliteResult<()> {
        self.start_with_network(limits, None).await
    }

    async fn start_with_network(
        &self,
        limits: Option<super::state::BootLimits>,
        boot: Option<Box<super::init::ProxyBoot>>,
    ) -> BoxliteResult<()> {
        self.start_with_mode(limits, false, boot).await
    }

    #[cfg_attr(
        not(all(feature = "native", target_os = "linux", target_arch = "x86_64")),
        allow(dead_code)
    )]
    pub(crate) async fn start_cold_without_app_snapshot(
        &self,
        limits: Option<super::state::BootLimits>,
    ) -> BoxliteResult<()> {
        self.start_with_mode(limits, true, None).await
    }

    async fn start_with_mode(
        &self,
        limits: Option<super::state::BootLimits>,
        skip_app_snapshot: bool,
        boot: Option<Box<super::init::ProxyBoot>>,
    ) -> BoxliteResult<()> {
        let t0 = Instant::now();
        match self.start_inner(t0, limits, skip_app_snapshot, boot).await {
            Ok(bootstrapped) => {
                if bootstrapped {
                    for listener in &self.event_listeners {
                        listener.on_box_started(&self.config.id);
                    }
                    tracing::info!(
                        box_id = %self.config.id,
                        elapsed_ms = t0.elapsed().as_millis() as u64,
                        "Box started"
                    );
                }
                Ok(())
            }
            Err(BoxliteError::NotFound(_)) if self.shutdown_token.is_cancelled() => {
                self.close_pending_logs();
                Err(BoxliteError::Stopped(
                    "Handle invalidated after stop(). Use runtime.get() to get a new handle."
                        .into(),
                ))
            }
            Err(error @ BoxliteError::NotFound(_)) => {
                self.close_pending_logs();
                Err(error)
            }
            Err(error) => {
                if self.shutdown_token.is_cancelled() {
                    self.close_pending_logs();
                }
                Err(error)
            }
        }
    }

    /// Returns true if this call started init as part of Bootstrap.
    async fn start_inner(
        &self,
        t0: Instant,
        limits: Option<super::state::BootLimits>,
        skip_app_snapshot: bool,
        boot: Option<Box<super::init::ProxyBoot>>,
    ) -> BoxliteResult<bool> {
        let op_lock = self.enter_operation().await?;
        // Check if already shutdown (via stop() or runtime shutdown)
        if self.shutdown_token.is_cancelled() {
            self.close_pending_logs();
            return Err(BoxliteError::Stopped(
                "Handle invalidated after stop(). Use runtime.get() to get a new handle.".into(),
            ));
        }

        let status = self.state.read().status;

        // `Running` is admitted alongside `can_start()` on purpose: a box brought
        // up by a bare `attach()` reports Running with its container *created but
        // not started*, and this call is what runs it. A spent handle (initialized
        // but no longer Running) is still refused, by `ensure_booted` below.
        if status != BoxStatus::Running && !status.can_start() {
            self.close_pending_logs();
            return Err(BoxliteError::InvalidState(format!(
                "Cannot start box in {} state",
                status
            )));
        }

        if boot.is_some() && (status == BoxStatus::Running || self.live.initialized()) {
            self.close_pending_logs();
            return Err(BoxliteError::InvalidState(
                "Managed launch requires a fresh VM run".into(),
            ));
        }
        if status != BoxStatus::Running && self.config.engine_kind == crate::vmm::VmmKind::Native {
            let mut state = self.state.write();
            if !state.pending_memory_restore {
                state.boot_limits = limits;
            }
        }

        // A fresh default-command boot can start init inside Bootstrap. User
        // commands and containers already created by attach use Container.Start.
        // Hold `_op_lock` (returned on success or already-running) until the
        // background start check completes; on build failure or cancellation
        // `CleanupGuard`/`CleanupPayload` retains it until rollback finishes.
        let (live, started_here, _op_lock) = self
            .ensure_booted_with_start_locked(true, skip_app_snapshot, op_lock, boot)
            .await?;
        if started_here || self.is_started() {
            return Ok(started_here);
        }
        let mut started_rx = self.started_rx.lock();
        if started_rx
            .as_mut()
            .is_some_and(|rx| matches!(rx.try_recv(), Err(oneshot::error::TryRecvError::Empty)))
            || self.is_started()
        {
            return Ok(false);
        }
        // A completed or cancelled worker may be replaced on retry. Only the
        // caller that actually runs Container.Start can emit the started event.
        let (started_tx, rx) = oneshot::channel();
        *started_rx = Some(rx);
        let guest_session = live.guest_session.clone();
        let container_start = Arc::clone(&self.container_start);
        let shutdown_token = self.shutdown_token.child_token();
        let container_id = self.container_id().to_owned();
        let box_id = self.config.id.clone();
        let event_listeners = self.event_listeners.clone();
        #[cfg(test)]
        self.background_starts.fetch_add(1, Ordering::SeqCst);
        #[cfg(test)]
        let background_starts_finished = Arc::clone(&self.background_starts_finished);
        #[cfg(test)]
        let background_start_finished = Arc::clone(&self.background_start_finished);

        tokio::spawn(async move {
            match Self::ensure_container_started_owned(
                container_start,
                guest_session,
                container_id,
                shutdown_token,
            )
            .await
            {
                Ok(true) => {
                    for listener in &event_listeners {
                        listener.on_box_started(&box_id);
                    }
                    tracing::info!(
                        box_id = %box_id,
                        elapsed_ms = t0.elapsed().as_millis() as u64,
                        "Box started"
                    );
                }
                Ok(false) => {}
                Err(BoxliteError::Stopped(_)) => {
                    tracing::debug!(
                        box_id = %box_id,
                        "Container start cancelled because the box is stopping"
                    );
                }
                Err(error) => {
                    tracing::error!(
                        box_id = %box_id,
                        error = %error,
                        "Container start failed in background"
                    );
                }
            }

            let _ = started_tx.send(());
            #[cfg(test)]
            {
                background_starts_finished.fetch_add(1, Ordering::SeqCst);
                background_start_finished.notify_waiters();
            }
        });
        Ok(false)
    }

    /// Guard every operation that would lazily boot the VM.
    ///
    /// Booting is no longer neutral. The box's init *is* its main command now,
    /// so a lazy start re-runs the user's workload — and `live_state()` both
    /// boots silently, from any status `can_start()` admits, *and* runs init.
    /// `exec` / `cp` / `metrics` on a box that already ran to completion would
    /// therefore execute it a second time:
    ///
    ///   boxlite run --name job alpine sh -c 'send-payment'   # runs, exits
    ///   boxlite cp job:/receipt .                            # sends it again
    ///
    /// The hazard is not "the box is stopped" — it is "restarting it would run
    /// the user's workload again", and only a box with an explicit `cmd` has
    /// that property. Its init *is* that command. A box without one boots the
    /// image's own default (a daemon, an agent), and restarting that is not just
    /// harmless but load-bearing:
    ///
    /// - the SDK's create-then-exec model boots a `Configured` box on first use;
    /// - the cloud stops idle boxes on a reaper and revives them on the next SDK
    ///   call, which goes straight to `/exec` and never calls start.
    ///
    /// So the gate keys on the config, not just the status. A stopped *job* is
    /// refused (docker refuses `exec` on a non-running container too); a stopped
    /// *box* is still woken up.
    fn ensure_usable_without_rerunning_main(&self, op: &str) -> BoxliteResult<()> {
        let (status, pending_memory_restore) = {
            let state = self.state.read();
            (state.status, state.pending_memory_restore)
        };

        // Already up: nothing to boot, nothing to re-run.
        if status == BoxStatus::Running {
            return Ok(());
        }

        if !status.can_exec() {
            return Err(BoxliteError::InvalidState(format!(
                "Cannot {op} box {}: it is {}",
                self.config.id, status
            )));
        }

        // Startable, but not up — so this call would boot the box, which runs the
        // container's init. If the user chose that command, running it is a
        // *decision*, and an exec or a file copy is not the place to make it on
        // their behalf. Not once, and certainly not twice:
        //
        //   boxlite run --name job alpine sh -c 'send-payment'  # runs, exits
        //   boxlite cp job:/receipt .                           # must not re-send
        //
        //   boxlite create --name job alpine sh -c 'send-payment'
        //   boxlite cp ./input job:/in                          # must not send at all
        //
        // A box with no command of its own boots the image's default — the
        // cloud's agent daemon, the SDK's boot-and-exec — and waking that is the
        // whole point of the implicit start, so it stays.
        // A pending memory restore resumes the existing init instead of re-running it.
        if !pending_memory_restore && self.has_user_main_command() {
            let already = if status == BoxStatus::Stopped {
                "its main command has already run, and starting the box again would run it \
                 a second time"
            } else {
                "starting the box would run its main command"
            };
            return Err(BoxliteError::InvalidState(format!(
                "Cannot {op} box {}: it is {}, and {}. That is a decision for you, not for \
                 a side effect — start the box explicitly if it is what you want.",
                self.config.id, status, already
            )));
        }

        Ok(())
    }

    /// Whether this box's init is a command the *user* chose.
    ///
    /// Both `cmd` and `entrypoint` land in init's argv — `final_cmd()` is
    /// entrypoint ++ cmd — so either one makes init the user's workload, and
    /// restarting the box re-runs it. Keying only on `cmd` would miss
    /// `run --entrypoint /bin/send-payment`, whose init is *entirely* the
    /// user's command and whose `cmd` is None.
    ///
    /// A box with neither boots the image's own default, which is the cloud's
    /// agent daemon and the SDK's boot-and-exec model: restarting it is intended.
    fn has_user_main_command(&self) -> bool {
        self.config.options.cmd.is_some() || self.config.options.entrypoint.is_some()
    }

    pub(crate) async fn exec(&self, command: BoxCommand) -> BoxliteResult<Execution> {
        use boxlite_shared::constants::executor as executor_const;

        // Check if box is stopped before proceeding (via stop(), runtime shutdown, or force remove)
        if self.shutdown_token.is_cancelled() || self.exec_shutdown_token.is_cancelled() {
            return Err(BoxliteError::Stopped(
                "Handle invalidated after stop(). Use runtime.get() to get a new handle.".into(),
            ));
        }
        self.ensure_usable_without_rerunning_main("exec")?;

        let live = self.live_state_for_exec().await?;

        // Inject container ID into environment if not already set
        let command = if command
            .env
            .as_ref()
            .map(|env| env.iter().any(|(k, _)| k == executor_const::ENV_VAR))
            .unwrap_or(false)
        {
            command
        } else {
            command.env(
                executor_const::ENV_VAR,
                format!("{}={}", executor_const::CONTAINER_KEY, self.container_id()),
            )
        };

        // Set working directory from BoxOptions if not set in command
        let command = match (&command.working_dir, &self.config.options.working_dir) {
            (None, Some(dir)) => command.working_dir(dir),
            _ => command,
        };

        for listener in &self.event_listeners {
            listener.on_exec_started(&self.config.id, &command.command, &command.args);
        }

        let t_connect = Instant::now();
        let mut exec_interface = live.guest_session.execution().await?;
        let execution_connect_ms = t_connect.elapsed().as_millis() as u64;
        let t_rpc = Instant::now();
        let result = exec_interface
            .exec(command, self.exec_shutdown_token.clone())
            .await;
        let exec_rpc_ms = t_rpc.elapsed().as_millis() as u64;
        tracing::debug!(
            box_id = %self.config.id,
            execution_connect_ms,
            exec_rpc_ms,
            "exec: guest execution interface and RPC completed"
        );

        // Instrument metrics
        live.metrics.increment_commands_executed();
        self.runtime
            .runtime_metrics
            .total_commands
            .fetch_add(1, Ordering::Relaxed);

        if result.is_err() {
            live.metrics.increment_exec_errors();
            self.runtime
                .runtime_metrics
                .total_exec_errors
                .fetch_add(1, Ordering::Relaxed);
        }

        let components = result?;
        Ok(Execution::new(
            components.execution_id,
            Box::new(exec_interface),
            components.result_rx,
            components.stdin_tx.map(ExecStdin::new),
            Some(ExecStdout::new(components.stdout_rx)),
            Some(ExecStderr::new(components.stderr_rx)),
        )
        .with_output_drops(components.output_drops))
    }

    /// The guest writes init's exit code before powering the VM off. Recover
    /// that record if Wait loses its transport or reports a negative signal;
    /// ordinary exec sessions retain their original signal convention.
    fn exit_code_from_file_when_portal_has_none(
        &self,
        mut upstream: tokio::sync::mpsc::UnboundedReceiver<crate::litebox::ExecResult>,
    ) -> tokio::sync::mpsc::UnboundedReceiver<crate::litebox::ExecResult> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let cid = self.effective_container_id();
        let exit_file = self.layout.container_exit_file(&cid);

        tokio::spawn(async move {
            let mut result = tokio::select! {
                _ = tx.closed() => return,
                result = upstream.recv() => result,
            };
            if result.as_ref().is_none_or(|result| result.exit_code < 0) {
                let record = tokio::select! {
                    _ = tx.closed() => return,
                    record = Self::read_exit_record_soon(&exit_file) => record,
                };
                if let Some(record) = record {
                    match &mut result {
                        Some(result) => result.exit_code = record.exit_code,
                        None => {
                            result = Some(crate::litebox::ExecResult {
                                exit_code: record.exit_code,
                                error_message: None,
                            })
                        }
                    }
                }
            }
            if let Some(result) = result {
                let _ = tx.send(result);
            }
        });

        rx
    }

    /// Read the exit record, polling briefly for the guest's asynchronous write.
    ///
    /// On a signal death the guest's Wait RPC returns a clean `-n` before its
    /// watcher has finished writing the exit file — nothing orders the two,
    /// unlike the poweroff path where `sync()` precedes power-off. A bounded poll
    /// closes that window; if the record never lands (a hard stop that wrote
    /// nothing), the caller keeps the honest negative code.
    async fn read_exit_record_soon(
        exit_file: &std::path::Path,
    ) -> Option<boxlite_shared::layout::ExitRecord> {
        const ATTEMPTS: u32 = 10;
        const INTERVAL: Duration = Duration::from_millis(20);
        for attempt in 0..ATTEMPTS {
            if let Some(record) = boxlite_shared::layout::ExitRecord::read(exit_file) {
                return Some(record);
            }
            if attempt + 1 < ATTEMPTS {
                tokio::time::sleep(INTERVAL).await;
            }
        }
        None
    }

    /// Attach to a session. Main attachment retains create-before-start for
    /// foreground run; explicit IDs may only use an already-running guest.
    pub(crate) async fn attach(&self, options: AttachOptions) -> BoxliteResult<Execution> {
        let existing_id = options.execution_id().map(str::to_owned);

        if self.shutdown_token.is_cancelled() || self.exec_shutdown_token.is_cancelled() {
            return Err(BoxliteError::Stopped(
                "Handle invalidated after stop(). Use runtime.get() to get a new handle.".into(),
            ));
        }

        // Attach follows a box that is running or about to be started (`run`
        // boots a fresh, `Configured` one and starts it right after). A box that
        // already stopped has no session to follow, and rebooting it to attach
        // would be a surprise — refuse it, as docker refuses attaching to a
        // stopped container.
        let status = self.state.read().status;
        if (existing_id.is_some() && status != BoxStatus::Running)
            || (existing_id.is_none()
                && !matches!(
                    status,
                    BoxStatus::Configured | BoxStatus::Running | BoxStatus::Paused
                ))
        {
            return Err(BoxliteError::InvalidState(format!(
                "Cannot attach to box {}: it is {}",
                self.config.id, status
            )));
        }

        let live = if existing_id.is_some() {
            self.existing_live_state().await?
        } else {
            self.ensure_booted().await?
        };
        let mut exec_interface = live.guest_session.execution().await?;
        let components = exec_interface
            .attach_existing(
                existing_id
                    .as_deref()
                    .unwrap_or_else(|| self.container_id()),
                options.wants_stdin(),
                self.exec_shutdown_token.clone(),
            )
            .await?;

        let result_rx = if existing_id
            .as_deref()
            .is_none_or(|id| id == self.container_id())
        {
            self.exit_code_from_file_when_portal_has_none(components.result_rx)
        } else {
            components.result_rx
        };

        Ok(Execution::new(
            components.execution_id,
            Box::new(exec_interface),
            result_rx,
            components.stdin_tx.map(ExecStdin::new),
            Some(ExecStdout::new(components.stdout_rx)),
            Some(ExecStderr::new(components.stderr_rx)),
        )
        .with_output_drops(components.output_drops))
    }

    /// Live sessions in the box. Inactive boxes have none; paused boxes reject
    /// discovery until resumed. Listing never starts or resumes a VM.
    pub(crate) async fn list_executions(&self) -> BoxliteResult<Vec<crate::ExecutionInfo>> {
        if self.shutdown_token.is_cancelled() || !self.state.read().status.is_active() {
            return Ok(Vec::new());
        }
        let live = self.existing_live_state().await?;
        live.guest_session
            .execution()
            .await?
            .list_executions()
            .await
    }

    pub(crate) async fn get_execution(&self, execution_id: &str) -> BoxliteResult<Execution> {
        if self.shutdown_token.is_cancelled() || self.exec_shutdown_token.is_cancelled() {
            return Err(BoxliteError::Stopped(
                "Handle invalidated after stop(). Use runtime.get() to get a new handle.".into(),
            ));
        }
        let live = self.existing_live_state().await?;
        let mut interface = live.guest_session.execution().await?;
        if !interface
            .list_executions()
            .await?
            .iter()
            .any(|info| info.execution_id == execution_id)
        {
            return Err(BoxliteError::NotFound(format!(
                "Live execution {execution_id} not found in box {}",
                self.config.id
            )));
        }
        if self.shutdown_token.is_cancelled() || self.exec_shutdown_token.is_cancelled() {
            return Err(BoxliteError::Stopped(
                "Handle invalidated after stop(). Use runtime.get() to get a new handle.".into(),
            ));
        }
        if execution_id != self.container_id() {
            return Ok(interface.control_existing(execution_id, self.exec_shutdown_token.clone()));
        }
        let result_rx = self.exit_code_from_file_when_portal_has_none(
            interface.wait_existing(execution_id, self.exec_shutdown_token.clone()),
        );
        Ok(Execution::new(
            execution_id.to_owned(),
            Box::new(interface),
            result_rx,
            None,
            None,
            None,
        ))
    }

    /// Recover a running VM only. Unlike ensure_booted, this path can never
    /// select a create/restart pipeline, even if status changes during attach.
    async fn existing_live_state(&self) -> BoxliteResult<&LiveState> {
        if self.shutdown_token.is_cancelled() || self.state.read().status != BoxStatus::Running {
            return Err(BoxliteError::InvalidState(format!(
                "Box {} is not running",
                self.config.id
            )));
        }
        self.with_operation(self.existing_live_state_locked()).await
    }

    /// Caller holds lifecycle admission; attaching here must never boot a new VM.
    pub(super) async fn existing_live_state_locked(&self) -> BoxliteResult<&LiveState> {
        if self.shutdown_token.is_cancelled() || self.state.read().status != BoxStatus::Running {
            return Err(BoxliteError::InvalidState(format!(
                "Box {} is not running",
                self.id()
            )));
        }
        self.attach_live_state_locked().await
    }

    /// Caller holds lifecycle admission. Reattach to an already-Running VM without
    /// ever starting a new VM (so `CleanupGuard` is disarmed immediately and the
    /// caller retains its lifecycle lock).
    async fn attach_live_state_locked(&self) -> BoxliteResult<&LiveState> {
        if self.live.initialized() && self.state.read().status != BoxStatus::Running {
            return Err(BoxliteError::Stopped(format!(
                "Box {} is no longer running and this handle is spent — it still holds the \
                 stopped VM, and cannot boot another. Drop it and call runtime.get() for a \
                 fresh one; the runtime hands back the same handle while any reference to it \
                 is alive.",
                self.config.id
            )));
        }
        self.live
            .get_or_try_init(|| async {
                let (live, _, _) = self
                    .init_live_state(false, false, false, None, None)
                    .await?;
                Ok(live)
            })
            .await
    }

    /// Invalidate in-flight host samples before resuming the VM.
    pub(super) fn reset_cpu_window(&self) {
        if let Some(live) = self.live.get() {
            live.cpu.lock().reset();
        }
    }

    /// CPU budget for host CPU percentages, following live CPU resizes.
    fn cpu_budget_cores(&self) -> f64 {
        self.state
            .read()
            .cpu_allocation
            .map(|cpu| cpu.cores())
            .or(self.config.options.cpus)
            .unwrap_or(f64::from(
                crate::runtime::constants::vm_defaults::DEFAULT_CPUS,
            ))
    }

    pub(crate) async fn metrics(&self) -> BoxliteResult<BoxMetrics> {
        // Check if box is stopped before proceeding (via stop() or runtime shutdown)
        if self.shutdown_token.is_cancelled() {
            return Err(BoxliteError::Stopped(
                "Handle invalidated after stop(). Use runtime.get() to get a new handle.".into(),
            ));
        }

        // Never wake a Configured/Stopped/Paused box to read metrics.
        let live = self.existing_live_state().await?;

        let guest_session = live.guest_session.clone();
        let container_id = self.container_id().to_string();
        let cpu_window = live.cpu.lock().window;
        let cpu_fut = host_cpu::sample(&live.vm, self.id(), self.cpu_budget_cores());
        let guest_fut = async move {
            match tokio::time::timeout(METRICS_SOURCE_TIMEOUT, async {
                let mut guest = guest_session.guest().await?;
                guest.get_metrics(Some(container_id)).await
            })
            .await
            {
                Ok(Ok(resp)) => resp,
                Ok(Err(error)) => {
                    tracing::debug!(%error, "guest GetMetrics failed; degrading guest metrics to None");
                    None
                }
                Err(_) => {
                    tracing::debug!("guest GetMetrics timed out; degrading guest metrics to None");
                    None
                }
            }
        };

        let network = live.network.clone();
        let net_fut = async move {
            let net = network?;
            match tokio::time::timeout(METRICS_SOURCE_TIMEOUT, net.stats()).await {
                Ok(Ok(stats)) => Some(stats),
                Ok(Err(error)) => {
                    tracing::debug!(%error, "gvproxy /stats failed; degrading network metrics to None");
                    None
                }
                Err(_) => {
                    tracing::debug!("gvproxy /stats timed out; degrading network metrics to None");
                    None
                }
            }
        };

        let (guest_metrics, net_stats, cpu) = tokio::join!(guest_fut, net_fut, cpu_fut);

        let mut sample = LiveMetricsSample {
            cpu_percent: cpu.and_then(|reading| live.cpu.lock().observe(cpu_window, reading)),
            ..Default::default()
        };
        if let Some(gm) = guest_metrics {
            sample.memory_bytes = gm.memory_used_bytes;
            sample.memory_total_bytes = gm.memory_total_bytes;
            sample.disk_used_bytes = gm.disk_used_bytes;
            sample.disk_total_bytes = gm.disk_total_bytes;
        }
        if let Some(net) = net_stats {
            // gvproxy BytesSent = host -> guest (Box RX); BytesReceived = guest -> host (Box TX).
            sample.network_bytes_sent = Some(net.bytes_sent());
            sample.network_bytes_received = Some(net.bytes_received());
            sample.network_tcp_connections = Some(net.tcp_established());
            sample.network_tcp_errors = Some(net.tcp_failed_connections());
        }

        Ok(BoxMetrics::from_storage(&live.metrics, sample))
    }

    /// Read internal network shaper throttle metrics from gvproxy `/stats`
    /// without touching guest RPCs or advancing the host CPU sampling baseline.
    pub(crate) async fn runner_network_throttle_metrics(
        &self,
    ) -> BoxliteResult<crate::metrics::NetworkThrottleMetrics> {
        const METRICS_SOURCE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

        let live = self.existing_live_state().await?;
        let Some(network) = live.network.clone() else {
            return Ok(crate::metrics::NetworkThrottleMetrics::default());
        };
        match tokio::time::timeout(METRICS_SOURCE_TIMEOUT, network.stats()).await {
            Ok(Ok(stats)) => Ok(crate::metrics::NetworkThrottleMetrics::from_backend_stats(
                &stats,
            )),
            Ok(Err(error)) => {
                tracing::debug!(%error, "gvproxy /stats failed; degrading throttle metrics to None");
                Ok(crate::metrics::NetworkThrottleMetrics::default())
            }
            Err(_) => {
                tracing::debug!("gvproxy /stats timed out; degrading throttle metrics to None");
                Ok(crate::metrics::NetworkThrottleMetrics::default())
            }
        }
    }

    pub(crate) async fn stop(&self) -> BoxliteResult<()> {
        self.stop_with_deadline(None).await
    }

    /// Stop the box, finishing VM teardown within `deadline` when one is set.
    ///
    /// Each teardown step is cut to the time left. A deadline that runs out
    /// before the shim is confirmed stopped leaves the box `Running`, so the
    /// caller's synchronous cleanup retries instead of reporting a stop.
    pub(crate) async fn stop_with_deadline(
        &self,
        deadline: Option<tokio::time::Instant>,
    ) -> BoxliteResult<()> {
        let result = async {
            let op_guard = Arc::new(self.enter_operation().await?);
            self.stop_inner_with_guard(deadline, Some(op_guard)).await
        }
        .await;
        match result {
            Err(BoxliteError::NotFound(_))
                if (self.auto_removed.load(Ordering::Acquire)
                    || (self.shutdown_token.is_cancelled()
                        && self.state.read().status == BoxStatus::Stopped))
                    && self.runtime.box_manager.box_by_id(self.id())?.is_none() =>
            {
                Ok(())
            }
            result => result,
        }
    }

    #[cfg(test)]
    async fn stop_inner(&self, deadline: Option<tokio::time::Instant>) -> BoxliteResult<()> {
        self.stop_inner_with_guard(deadline, None).await
    }

    async fn stop_inner_with_guard(
        &self,
        deadline: Option<tokio::time::Instant>,
        op_guard: Option<Arc<crate::lock::OwnedLockGuard>>,
    ) -> BoxliteResult<()> {
        /// Keeps box and runtime locks plus the pending-rollback count held
        /// until a detached stop worker returns from `stop_with_timeout`.
        ///
        /// Field drop order is significant:
        /// 1. Release the per-box lifecycle lock first.
        /// 2. Release the runtime home lock second.
        /// 3. Decrement the pending-rollback count last so
        ///    `drain_pending_rollbacks()` only returns after both locks are
        ///    released (matching `CleanupPayload`).
        struct StopWorkerGuard {
            _op_guard: Option<Arc<crate::lock::OwnedLockGuard>>,
            _runtime_lock: Arc<crate::runtime::lock::RuntimeLock>,
            _pending_rollback: crate::runtime::rt_impl::PendingRollbackGuard,
        }

        let make_stop_guard = || StopWorkerGuard {
            _op_guard: op_guard.as_ref().map(Arc::clone),
            _runtime_lock: Arc::clone(&self.runtime._runtime_lock),
            _pending_rollback: self.runtime.begin_rollback(),
        };

        let t0 = Instant::now();

        let (status, state_pid, pending_app_restore, pending_memory_restore, run) = {
            let state = self.state.read();
            (
                state.status,
                state.pid,
                state.pending_app_restore,
                state.pending_memory_restore,
                BoxRun::from_state(&state),
            )
        };
        let has_checkpoint = status != BoxStatus::Running
            && self.layout.checkpoint_dir().try_exists().unwrap_or(true);
        // Pre-verify non-Running boxes that may still own a live shim,
        // checkpoint, or uncommitted app restore before early exit or
        // cancelling handle tokens so an identity refusal leaves the handle,
        // shim.pid, checkpoint/, disk.qcow2, and DB state intact.
        let non_running_shim = if status != BoxStatus::Running
            && (status == BoxStatus::Paused
                || state_pid.is_some()
                || has_checkpoint
                || pending_app_restore)
        {
            match crate::util::PidFileReader::at(self.layout.pid_file_path())
                .inspect_for_pid(state_pid)
            {
                crate::util::PausedShimState::Live(shim) => Some(shim.identity()),
                crate::util::PausedShimState::Exited => None,
                crate::util::PausedShimState::UnverifiedLive => {
                    return Err(BoxliteError::InvalidState(format!(
                        "Box {} cannot stop {} shim without verified shim.pid identity",
                        self.id(),
                        status
                    )));
                }
            }
        } else {
            None
        };
        let remove_pid_file = || {
            let pid_path = self.layout.pid_file_path();
            match std::fs::remove_file(&pid_path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => tracing::warn!(
                    box_id = %self.config.id,
                    path = %pid_path.display(),
                    error = %e,
                    "Failed to remove PID file"
                ),
            }
        };

        // Drop any unsubscribed pending receiver before any early return so callers
        // blocked on `recv()` observe an error instead of waiting forever on a stopped handle.
        self.pending_logs.lock().take();

        // Early exit if already stopped with no live shim or pending restore
        // (idempotent, prevents double-counting).
        // Note: We check status, not shutdown_token, because the token may be cancelled
        // by runtime.shutdown() before stop() is called on each box.
        if status == BoxStatus::Stopped
            && !pending_app_restore
            && !pending_memory_restore
            && non_running_shim.is_none()
            && state_pid.is_none()
        {
            if has_checkpoint {
                crate::runtime::rt_impl::clear_aborted_checkpoint(
                    self.id(),
                    &self.layout.checkpoint_dir(),
                );
                remove_pid_file();
            }
            if self.config.options.removes_on_stop() && !self.auto_removed.load(Ordering::Acquire) {
                self.runtime.remove_box_locked(self.id(), false)?;
                self.auto_removed.store(true, Ordering::Release);
            }
            return Ok(());
        }
        self.shutdown_token.cancel();
        self.exec_shutdown_token.cancel();

        // Only attempt graceful shutdown for boxes that should have a live
        // shim. Calling live_state() on Configured/Failed would route
        // through the restart pipeline and spawn a new VM — exactly what
        // stop() must NOT do.
        let should_attach = status == BoxStatus::Running;
        let exit_observed = status != BoxStatus::Paused
            && non_running_shim.is_none()
            && run.is_some_and(|run| self.runtime.watchers.exit_observed(self.id(), run));
        let mut stopped_by_handler = false;
        if exit_observed {
            crate::jailer::reap_box(self.id());
        } else if should_attach {
            // Recovered boxes lazy-attach here via vmm_attach (identity-gated).
            // Live boxes hit the cached LiveState. A shim that cannot be
            // attached while its recorded PID is alive is left untouched:
            // committing `Stopped` would misreport a process this host cannot
            // identify, and the caller keeps a retryable error.
            let live = match self.attach_live_state_locked().await {
                Ok(live) => Some(live),
                Err(_) if !run.is_some_and(|run| crate::util::is_process_alive(run.pid)) => None,
                Err(error) => {
                    return Err(BoxliteError::InvalidState(format!(
                        "Box {} cannot attach to its running shim to stop it: {error}",
                        self.id()
                    )));
                }
            };
            if let Some(live) = live {
                let started = Instant::now();
                let remaining = deadline.map(|deadline| {
                    deadline.saturating_duration_since(tokio::time::Instant::now())
                });
                // A live Guest gets its flush window first. Only its confirmed
                // shutdown is followed by the engine Stop; a failed or timed-out
                // RPC takes the signal path so the shim flushes within bounds.
                let flushed = live.vm.is_running()
                    && {
                        let budget = remaining.map_or(Duration::from_secs(10), |left| {
                            left.min(Duration::from_secs(10))
                        });
                        let guest_shutdown = async {
                            let mut guest = live.guest_session.guest().await?;
                            guest.shutdown().await
                        };
                        match tokio::time::timeout(budget, guest_shutdown).await {
                            Ok(Ok(())) => true,
                            Ok(Err(error)) => {
                                tracing::warn!(box_id = %self.config.id, %error, "Guest shutdown failed");
                                false
                            }
                            Err(_) => {
                                tracing::warn!(box_id = %self.config.id, "Guest shutdown timed out");
                                false
                            }
                        }
                    };
                // A shim that already exited is only reaped: the stop of a dead
                // process signals nothing and keeps the original exit record.
                let remaining = remaining.map(|left| left.saturating_sub(started.elapsed()));
                if flushed {
                    live.vm
                        .stop_after_guest_with_guard(remaining, make_stop_guard())
                        .await?;
                } else {
                    live.vm
                        .stop_by_signal_with_guard(remaining, make_stop_guard())
                        .await?;
                }
                stopped_by_handler = true;
            }
        } else if let Some(process) = non_running_shim {
            let remaining = deadline
                .map(|deadline| deadline.saturating_duration_since(tokio::time::Instant::now()));
            let vm = VmHandle::from_pid(crate::vmm::VmIdentity {
                box_id: self.id().clone(),
                layout: self.layout.clone(),
                engine: self.config.engine_kind,
                process,
            });
            vm.stop_by_signal_with_guard(remaining, make_stop_guard())
                .await?;
            match crate::util::PidFileReader::at(self.layout.pid_file_path())
                .inspect_for_pid(state_pid)
            {
                crate::util::PausedShimState::Exited => {}
                crate::util::PausedShimState::Live(_)
                | crate::util::PausedShimState::UnverifiedLive => {
                    return Err(BoxliteError::InvalidState(format!(
                        "Box {} shim remained alive after stop",
                        self.id()
                    )));
                }
            }
            stopped_by_handler = true;
        } else if (status == BoxStatus::Paused
            || (status != BoxStatus::Running && pending_app_restore))
            && !(cfg!(target_os = "linux") && self.config.options.advanced.security.jailer_enabled)
        {
            // Reap any surviving detached sandbox process tree by box ID
            // without signalling a potentially reused bare PID.
            crate::jailer::reap_box(self.id());
        }
        // Always drain and verify the cgroup process tree before settling
        // a paused or uncommitted app-restore jailed Linux box, including
        // after stopping a verified `non_running_shim` PID.
        if (status == BoxStatus::Paused || (status != BoxStatus::Running && pending_app_restore))
            && cfg!(target_os = "linux")
            && self.config.options.advanced.security.jailer_enabled
        {
            let timeout = deadline
                .map(|d| d.saturating_duration_since(tokio::time::Instant::now()))
                .unwrap_or(Duration::from_secs(5));
            crate::jailer::reap_box_and_verify_empty_if_available(self.id(), timeout).await?;
        }
        // If the shim is gone (attach found nothing to attach to, or a
        // non-Running shim is provably exited / PID-reused), fall through to
        // cleanup without signalling an unrelated process.
        let commit = self.finish_stop(StopReason::Requested)?;
        if !self.state.read().status.is_configured() {
            // Clean up PID file only after DB persistence succeeds so a failed
            // save keeps the start_time fingerprint available for retry.
            remove_pid_file();
        }
        let watcher_exit = run.and_then(|run| {
            if !stopped_by_handler {
                // A shim that exited before attach can still be our waitable child.
                self.runtime.watchers.reap_committed_exit(self.id(), run);
            }
            self.runtime.watchers.begin_cancel(self.id(), run)
        });
        if matches!(commit, StopCommit::Remove) {
            self.runtime.remove_box_locked(self.id(), false)?;
            self.auto_removed.store(true, Ordering::Release);
        }
        if let Some(exit) = watcher_exit {
            exit.wait().await;
        }
        tracing::info!(box_id = %self.id(), elapsed_ms = t0.elapsed().as_millis() as u64, "Box stopped");
        Ok(())
    }

    fn finish_stop(&self, reason: StopReason) -> BoxliteResult<StopCommit> {
        // Check if box was persisted
        let was_persisted = self.state.read().lock_id.is_some();
        let disk_exists = self.layout.disk_path().exists();

        // Publish the terminal state only after persistence succeeds, so a failed
        // write cannot make this run look like a stale handle on the next retry.
        let (remove_checkpoint, remove_uncommitted_app_disk, row_exists) = {
            let mut current = self.state.write();
            let mut state = current.clone();
            let was_uncommitted_app_restore = state.pending_app_restore
                && state.started_at.is_none()
                && !state.pending_memory_restore;

            let exit_file = self
                .layout
                .container_exit_file(self.container_id_for_state(&current));
            match reason {
                StopReason::Requested => {
                    let has_reusable_rootfs = !was_uncommitted_app_restore
                        && !state.pending_memory_restore
                        && disk_exists
                        && state.rootfs_initialized.unwrap_or(true);
                    state.clear_health_status();
                    // Only transition to Stopped if we were Running (or another active
                    // state). A Configured box stays Configured so the next start()
                    // triggers full initialization (or pending restore), while any
                    // stale PID from a confirmed-exited shim is cleared.
                    if state.status.is_configured() {
                        if state.pid.is_some() {
                            state.set_pid(None);
                        }
                        if was_uncommitted_app_restore {
                            state.pending_app_restore = false;
                            state.container_id = None;
                            state.rootfs_initialized = Some(false);
                            state.resolved_image = None;
                            state.mark_failed(
                                "uncommitted app snapshot restore stopped before commit",
                            );
                        }
                    // Keep a never-started Failed box in Failed unless an
                    // initialized rootfs disk exists to reuse with no pending
                    // uncommitted app-snapshot or memory restore.
                    } else if state.status == BoxStatus::Failed
                        && state.started_at.is_none()
                        && !has_reusable_rootfs
                    {
                        if state.pid.is_some() {
                            state.set_pid(None);
                        }
                        state.pending_memory_restore = false;
                        state.pending_memory_restore_guest_rootfs = None;
                        state.pending_app_restore = false;
                        if was_uncommitted_app_restore {
                            state.container_id = None;
                            state.rootfs_initialized = Some(false);
                            state.resolved_image = None;
                        }
                    } else {
                        crate::runtime::rt_impl::record_main_command_exit(&mut state, &exit_file);
                        state.pending_memory_restore = false;
                        state.pending_memory_restore_guest_rootfs = None;
                        state.pending_app_restore = false;
                        if was_uncommitted_app_restore {
                            state.container_id = None;
                            state.rootfs_initialized = Some(false);
                            state.resolved_image = None;
                            state.mark_failed(
                                "uncommitted app snapshot restore stopped before commit",
                            );
                        }
                    }
                }
                StopReason::Exited { health_checked } => {
                    if state.status.is_active() {
                        crate::runtime::rt_impl::record_main_command_exit(&mut state, &exit_file);
                        state.pending_app_restore = false;
                        if was_uncommitted_app_restore {
                            state.container_id = None;
                            state.rootfs_initialized = Some(false);
                            state.resolved_image = None;
                            state.mark_failed(
                                "uncommitted app snapshot restore exited before commit",
                            );
                        }
                    } else if state.exit_code.is_none()
                        && let Some(record) = boxlite_shared::layout::ExitRecord::read(&exit_file)
                    {
                        state.exit_code = Some(record.exit_code);
                    } else {
                        return Ok(StopCommit::Settled);
                    }
                    if health_checked {
                        state.health_status.state = crate::HealthState::Unhealthy;
                    }
                }
            }

            let remove_checkpoint = !state.status.is_configured();
            if remove_checkpoint {
                state.pending_memory_restore = false;
                state.pending_memory_restore_guest_rootfs = None;
                state.pending_app_restore = false;
            }

            let row_exists = if was_persisted {
                // Box was persisted - sync to DB
                // Note: If the box was already removed (e.g., by cleanup after init failure),
                // this will return NotFound. We ignore that error since the box is already gone.
                let result = match reason {
                    StopReason::Requested => self.runtime.box_manager.save_box(self.id(), &state),
                    StopReason::Exited { .. } => crate::db::BoxStore::try_write_exit(
                        &self.runtime.layout.db_path(),
                        self.id().as_str(),
                        &state,
                    ),
                };
                match result {
                    Ok(()) => true,
                    Err(BoxliteError::NotFound(_)) => {
                        tracing::debug!(
                            box_id = %self.config.id,
                            "Box already removed from DB during stop (likely cleanup after init failure)"
                        );
                        false
                    }
                    Err(e) => return Err(e),
                }
            } else {
                // Box was never started - persist now so it survives restarts
                self.runtime.box_manager.add_box(&self.config, &state)?;
                true
            };
            *current = state;
            (remove_checkpoint, was_uncommitted_app_restore, row_exists)
        };

        let had_checkpoint = self.layout.checkpoint_dir().exists();
        // Reclaim the checkpoint directory (including guest-rootfs.ext4) only
        // after DB persistence records the non-Configured stop.
        if remove_checkpoint {
            let path = self.layout.checkpoint_dir();
            if let Err(error) = std::fs::remove_dir_all(&path)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(
                    box_id = %self.id(),
                    path = %path.display(),
                    %error,
                    "Failed to remove checkpoint directory on stop"
                );
            }
        }
        if remove_uncommitted_app_disk && !had_checkpoint {
            let disk_path = self.layout.disk_path();
            if let Err(error) = std::fs::remove_file(&disk_path)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(
                    box_id = %self.id(),
                    path = %disk_path.display(),
                    %error,
                    "Failed to remove uncommitted app snapshot disk on stop"
                );
            }
        }
        if !row_exists {
            return Ok(StopCommit::Settled);
        }

        // Invalidate cache so new handles get fresh BoxImpl
        self.runtime
            .invalidate_box_impl(self.id(), self.config.name.as_deref());

        if matches!(reason, StopReason::Requested) {
            for listener in &self.event_listeners {
                listener.on_box_stopped(&self.config.id, None);
            }
            self.runtime
                .runtime_metrics
                .boxes_stopped
                .fetch_add(1, Ordering::Relaxed);
        }

        Ok(if self.config.options.removes_on_stop() {
            StopCommit::Remove
        } else {
            StopCommit::Settled
        })
    }

    // ========================================================================
    // FILE COPY
    // ========================================================================

    // NOTE(copy_in): destinations under a container mount (e.g. /tmp, /dev/shm,
    // volumes) are refused, not transferred.
    //
    // Transfer works on the rootfs layer from outside the container's mount
    // namespace, so a path under one of those mounts resolves to a different
    // inode than the one the workload sees: writes would be invisible forever
    // and reads would return the shadowed layer. `docker cp` has the same
    // blind spot and answers from the shadow silently
    // (https://github.com/moby/moby/issues/22020 — note that issue is the
    // read direction); we refuse instead.
    //
    // Workaround: use exec() to pipe tar into the container, which runs inside
    // the namespace and therefore sees the real mount:
    //   exec(["tar", "xf", "-", "-C", "/tmp"]) + stream tar bytes via stdin
    pub(crate) async fn copy_into(
        &self,
        host_src: &std::path::Path,
        container_dst: &str,
        opts: CopyOptions,
    ) -> BoxliteResult<()> {
        let t0 = Instant::now();

        // Check if box is stopped before proceeding
        if self.shutdown_token.is_cancelled() {
            return Err(BoxliteError::Stopped(
                "Handle invalidated after stop(). Use runtime.get() to get a new handle.".into(),
            ));
        }
        self.ensure_usable_without_rerunning_main("copy into")?;

        // Ensure box is running
        let session = self.live_state().await?.guest_session.clone();
        let cid = self.container_id().to_string();

        if host_src.is_dir() {
            opts.validate_for_dir()?;
        }

        if container_dst.is_empty() {
            return Err(BoxliteError::Config(
                "destination path cannot be empty".into(),
            ));
        }

        let stream = boxlite_shared::tar::pack_stream(
            host_src.to_path_buf(),
            boxlite_shared::tar::PackContext {
                follow_symlinks: opts.follow_symlinks,
                include_parent: !boxlite_shared::tar::specifies_current_dir(host_src.as_os_str()),
            },
        )
        .await?;

        let mut files_iface = session.files().await?;
        // Isolate the upload future's Send bounds from VM startup's borrowed
        // future; otherwise async_trait triggers a higher-ranked lifetime error.
        futures::FutureExt::boxed(files_iface.upload_stream(
            stream,
            container_dst,
            Some(&cid),
            true,
            opts.overwrite,
        ))
        .await?;

        for listener in &self.event_listeners {
            listener.on_file_copied_in(
                &self.config.id,
                &host_src.display().to_string(),
                container_dst,
            );
        }

        tracing::info!(
            box_id = %self.config.id,
            elapsed_ms = t0.elapsed().as_millis() as u64,
            src = %host_src.display(),
            dst = container_dst,
            "copy_into completed"
        );
        Ok(())
    }

    pub(crate) async fn copy_out(
        &self,
        container_src: &str,
        host_dst: &std::path::Path,
        opts: CopyOptions,
    ) -> BoxliteResult<()> {
        let t0 = Instant::now();

        // Check if box is stopped before proceeding
        if self.shutdown_token.is_cancelled() {
            return Err(BoxliteError::Stopped(
                "Handle invalidated after stop(). Use runtime.get() to get a new handle.".into(),
            ));
        }
        self.ensure_usable_without_rerunning_main("copy out")?;

        // Ensure box is running
        let live = self.live_state().await?;

        if container_src.is_empty() {
            return Err(BoxliteError::Config("source path cannot be empty".into()));
        }

        let mut files_iface = live.guest_session.files().await?;
        let stream = files_iface
            .download_stream(
                container_src,
                Some(self.container_id()),
                opts.follow_symlinks,
            )
            .await?;

        boxlite_shared::tar::unpack_stream(
            stream,
            host_dst.to_path_buf(),
            boxlite_shared::tar::UnpackContext {
                overwrite: opts.overwrite,
                mkdir_parents: true,
                force_directory: host_dst.as_os_str().to_string_lossy().ends_with('/'),
            },
        )
        .await?;

        for listener in &self.event_listeners {
            listener.on_file_copied_out(
                &self.config.id,
                container_src,
                &host_dst.display().to_string(),
            );
        }

        tracing::info!(
            box_id = %self.config.id,
            elapsed_ms = t0.elapsed().as_millis() as u64,
            src = container_src,
            dst = %host_dst.display(),
            "copy_out completed"
        );
        Ok(())
    }

    /// Stream tar bytes into the guest at `container_dst`, landed by the
    /// archive's first entry. The caller supplies the archive, so
    /// `opts.recursive` is not checked against its entries.
    pub(crate) async fn copy_in_stream<S>(
        self: std::sync::Arc<Self>,
        stream: S,
        container_dst: String,
        opts: CopyOptions,
    ) -> BoxliteResult<()>
    where
        S: futures::Stream<Item = std::io::Result<Vec<u8>>> + Send + 'static,
    {
        if self.shutdown_token.is_cancelled() {
            return Err(BoxliteError::Stopped(
                "Handle invalidated after stop(). Use runtime.get() to get a new handle.".into(),
            ));
        }
        self.ensure_usable_without_rerunning_main("copy into")?;
        if container_dst.is_empty() {
            return Err(BoxliteError::Config(
                "destination path cannot be empty".into(),
            ));
        }
        // Isolate implicit VM boot from upload cancellation so cancelling a
        // copy-in cannot drop CleanupGuard mid-boot and mark the box Failed.
        // Resolve the container id after live_state() so an app-snapshot
        // restore override is visible before the upload starts.
        let this = std::sync::Arc::clone(&self);
        let (session, cid) = tokio::spawn(async move {
            let live = this.live_state().await?;
            Ok::<_, BoxliteError>((live.guest_session.clone(), this.container_id().to_string()))
        })
        .await
        .map_err(|e| BoxliteError::Internal(format!("box startup task failed: {e}")))??;
        let mut files_iface = session.files().await?;
        futures::FutureExt::boxed(files_iface.upload_stream(
            stream,
            &container_dst,
            Some(&cid),
            true,
            opts.overwrite,
        ))
        .await
    }

    /// Download `container_src` as a tar byte stream for the caller to consume.
    pub(crate) async fn copy_out_stream(
        self: std::sync::Arc<Self>,
        container_src: String,
        opts: CopyOptions,
    ) -> BoxliteResult<boxlite_shared::BoxByteStream> {
        if self.shutdown_token.is_cancelled() {
            return Err(BoxliteError::Stopped(
                "Handle invalidated after stop(). Use runtime.get() to get a new handle.".into(),
            ));
        }
        self.ensure_usable_without_rerunning_main("copy out")?;
        if container_src.is_empty() {
            return Err(BoxliteError::Config("source path cannot be empty".into()));
        }
        let live = self.live_state().await?;
        let cid = self.container_id().to_string();
        let mut files_iface = live.guest_session.files().await?;
        files_iface
            .download_stream(&container_src, Some(&cid), opts.follow_symlinks)
            .await
    }

    // ========================================================================
    // LIVE STATE INITIALIZATION (internal)
    // ========================================================================

    /// Acquire the SSH session without implicitly rerunning an explicit main command.
    pub(crate) async fn ssh_session(&self) -> BoxliteResult<GuestSession> {
        self.ensure_usable_without_rerunning_main("control SSH on")?;
        Ok(self.live_state().await?.guest_session.clone())
    }

    /// Observe the current VM without booting it or starting its main command.
    pub(crate) fn existing_ssh_session(&self) -> BoxliteResult<Option<GuestSession>> {
        match self.state.read().status {
            BoxStatus::Running => Ok(Some(
                self.live
                    .get()
                    .map(|live| live.guest_session.clone())
                    // Recovered handles have a transport but no cached LiveState.
                    .unwrap_or_else(|| GuestSession::new(self.config.transport())),
            )),
            BoxStatus::Configured | BoxStatus::Stopped if self.live.initialized() => {
                Err(BoxliteError::Stopped(format!(
                    "Box {} SSH handle still holds a stopped VM; drop it and call runtime.get()",
                    self.config.id
                )))
            }
            BoxStatus::Configured | BoxStatus::Stopped => Ok(None),
            status => Err(BoxliteError::InvalidState(format!(
                "Cannot control SSH on box {}: it is {}",
                self.config.id, status
            ))),
        }
    }

    /// The implicit-boot funnel: boot the box and make sure its container's init
    /// is running. `exec`, `metrics`, `copy_into` and `copy_out` pass through
    /// here and get a box whose container is *running*. Bootstrap can start a
    /// default command during boot; otherwise this starts it exactly once.
    /// `attach` deliberately boots without starting init.
    async fn live_state(&self) -> BoxliteResult<&LiveState> {
        self.live_state_inner(false).await
    }

    /// Like `live_state`, but also rejects handles whose `exec_shutdown_token`
    /// was cancelled (e.g., by force remove) after acquiring the lifecycle lock
    /// and before `ensure_booted_with_start_locked` can implicitly boot a new VM.
    async fn live_state_for_exec(&self) -> BoxliteResult<&LiveState> {
        self.live_state_inner(true).await
    }

    async fn live_state_inner(&self, check_exec_token: bool) -> BoxliteResult<&LiveState> {
        let live = {
            let op_lock = self.enter_implicit_boot(check_exec_token).await?;
            self.ensure_usable_without_rerunning_main("use")?;
            let (live, _, _op_lock) = self
                .ensure_booted_with_start_locked(true, false, op_lock, None)
                .await?;
            live
        };
        self.ensure_container_started(live).await?;
        Ok(live)
    }

    /// Boot the box without running init, so the caller can attach first.
    ///
    /// Refuses to hand back a **spent** handle. A box can now stop *itself* — its
    /// main command exits, the guest powers the VM off, the watcher marks it
    /// Stopped — and this `OnceCell` still holds that dead VM's `LiveState`.
    /// `OnceCell` cannot be re-initialized, so `get_or_try_init` would return the
    /// corpse and the promised restart would silently not happen. The guard lives
    /// in `ensure_booted_with_start_locked`, shared by `live_state`, `start`, and
    /// `attach`.
    ///
    /// A `Stopped` box whose cell is empty is fine: that is a fresh handle, and
    /// booting it is the restart. Only an *initialized* cell on a box that is no
    /// longer Running means the VM behind it is dead.
    async fn ensure_booted(&self) -> BoxliteResult<&LiveState> {
        let op_lock = self.enter_implicit_boot(true).await?;
        let (live, _, _op_lock) = self
            .ensure_booted_with_start_locked(false, false, op_lock, None)
            .await?;
        Ok(live)
    }

    async fn enter_implicit_boot(&self, check_exec_token: bool) -> BoxliteResult<OwnedLockGuard> {
        let op_lock = self.enter_operation().await?;
        if self.shutdown_token.is_cancelled()
            || (check_exec_token && self.exec_shutdown_token.is_cancelled())
        {
            return Err(BoxliteError::Stopped("Box handle has been stopped".into()));
        }
        Ok(op_lock)
    }

    /// Only the caller that initializes the cell can claim a Bootstrap start.
    ///
    /// Transfers `op_lock` into `CleanupGuard` when building a VM so rollback
    /// keeps exclusive lifecycle admission until stop, cgroup reap, and `Failed`
    /// persistence complete; returns the lock on success or when `self.live` was
    /// already initialized.
    async fn ensure_booted_with_start_locked(
        &self,
        start_container: bool,
        skip_app_snapshot: bool,
        op_lock: OwnedLockGuard,
        boot: Option<Box<super::init::ProxyBoot>>,
    ) -> BoxliteResult<(&LiveState, bool, Option<OwnedLockGuard>)> {
        if self.live.initialized() && self.state.read().status != BoxStatus::Running {
            return Err(BoxliteError::Stopped(format!(
                "Box {} is no longer running and this handle is spent — it still holds the \
                 stopped VM, and cannot boot another. Drop it and call runtime.get() for a \
                 fresh one; the runtime hands back the same handle while any reference to it \
                 is alive.",
                self.config.id
            )));
        }

        let mut op_lock = Some(op_lock);
        let mut started_here = false;
        let live = self
            .live
            .get_or_try_init(|| async {
                let (live, container_started, returned_lock) = self
                    .init_live_state(
                        true,
                        start_container,
                        skip_app_snapshot,
                        op_lock.take(),
                        boot,
                    )
                    .await?;
                started_here = container_started;
                op_lock = returned_lock;
                Ok::<_, BoxliteError>(live)
            })
            .await?;
        Ok((live, started_here, op_lock))
    }

    /// Hold the agent-install lock of this VM run, booting the Box if needed.
    #[cfg_attr(
        not(feature = "test-support"),
        allow(
            dead_code,
            reason = "first production installer is the agent catalog (#2322)"
        )
    )]
    pub(crate) async fn lock_agent_installs(
        &self,
    ) -> BoxliteResult<tokio::sync::MutexGuard<'_, ()>> {
        Ok(self.live_state().await?.agent_installs.lock().await)
    }

    /// Mount the share folder `source` read-only at `destination` in the
    /// container, at most once per VM run. A failed mount is retried by the
    /// next call; it never stops the Box.
    pub(crate) async fn mount_agents_once(
        &self,
        source: &str,
        destination: &str,
    ) -> BoxliteResult<()> {
        let live = self.live_state().await?;
        live.agents_mounted
            .get_or_try_init(|| async {
                live.guest_session
                    .container()
                    .await?
                    .mount(self.container_id(), source, destination)
                    .await
                    .map_err(|error| {
                        BoxliteError::InvalidState(format!(
                            "could not mount the agents folder at {destination}: {error}"
                        ))
                    })
            })
            .await?;
        Ok(())
    }

    fn is_started(&self) -> bool {
        self.container_start.initialized()
    }

    /// Run the container's init exactly once. Bootstrap, reattach, and
    /// checkpoint restore pre-set the cell; otherwise it single-flights
    /// Container.Start.
    async fn ensure_container_started(&self, live: &LiveState) -> BoxliteResult<()> {
        if self.is_started() && !self.shutdown_token.is_cancelled() {
            return Ok(());
        }
        Self::ensure_container_started_owned(
            Arc::clone(&self.container_start),
            live.guest_session.clone(),
            self.container_id().to_owned(),
            self.shutdown_token.child_token(),
        )
        .await?;
        Ok(())
    }

    /// Owned form used by explicit `start()` so the RPC can outlive that call.
    ///
    /// Returns `true` only when this call actually executes and successfully
    /// completes the `Container.Start` initializer.
    async fn ensure_container_started_owned(
        container_start: Arc<OnceCell<()>>,
        guest_session: GuestSession,
        container_id: String,
        shutdown_token: CancellationToken,
    ) -> BoxliteResult<bool> {
        // Cancellation or an RPC error leaves the cell empty, allowing a later
        // explicit or implicit operation to retry.
        let mut started_here = false;
        {
            let start = container_start.get_or_try_init(|| async {
                guest_session
                    .container()
                    .await?
                    .start(&container_id)
                    .await?;
                started_here = true;
                Ok::<(), BoxliteError>(())
            });
            tokio::select! {
                biased;
                _ = shutdown_token.cancelled() => {
                    return Err(BoxliteError::Stopped(format!(
                        "Container start cancelled for container {container_id}"
                    )));
                }
                result = start => {
                    result?;
                }
            }
        }
        Ok(started_here)
    }

    /// The box's network control backend (gvproxy ServicesMux client), owned in
    /// `LiveState` beside `guest_session`. Lazily starts the box like any live
    /// operation. `Unsupported` when the box was created network-disabled.
    ///
    /// The owner accessor; the first caller lands with the outer SDK/CLI layer.
    #[allow(dead_code)]
    pub(crate) async fn network(&self) -> BoxliteResult<&dyn NetworkBackend> {
        self.live_state()
            .await?
            .network
            .as_deref()
            .ok_or_else(|| BoxliteError::Unsupported("box networking is disabled".into()))
    }

    /// Complete one-shot checkpoint restore housekeeping after `Running` is
    /// persisted and the cleanup guard is disarmed.
    ///
    /// Deletes `checkpoint/state` and `checkpoint/memory` (safe on POSIX even
    /// while mapped with `MAP_PRIVATE`) and keeps `checkpoint/guest-rootfs.ext4`
    /// until `stop()`.
    fn finish_checkpoint_restore(&self) {
        let _ = self.container_start.set(());
        for listener in &self.event_listeners {
            listener.on_box_started(self.id());
        }

        let checkpoint_dir = self.layout.checkpoint_dir();
        for name in [
            super::archive::STATE_FILENAME,
            super::archive::MEMORY_FILENAME,
        ] {
            let path = checkpoint_dir.join(name);
            if let Err(error) = std::fs::remove_file(&path)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(
                    box_id = %self.id(),
                    path = %path.display(),
                    %error,
                    "Failed to remove one-shot checkpoint artifact after restore"
                );
            }
        }
    }

    /// Return the cancellation token for VM/container bootstrap.
    ///
    /// Detached boxes ignore runtime shutdown during bootstrap so `runtime.get()`
    /// can reattach after `runtime.shutdown()` returns. Non-detached boxes
    /// inherit `self.shutdown_token` so runtime shutdown cancels and rolls back
    /// in-progress auto-started boots.
    fn bootstrap_shutdown_token(&self) -> CancellationToken {
        if self.config.options.detach {
            CancellationToken::new()
        } else {
            self.shutdown_token.child_token()
        }
    }

    /// Release any unsubscribed runtime-log sender so awaiting receivers observe closure.
    pub(crate) fn close_pending_logs(&self) {
        self.pending_logs.lock().take();
    }

    /// Initialize LiveState via BoxBuilder.
    ///
    /// BoxBuilder handles all status types with different execution plans:
    /// - Configured: full pipeline (filesystem, rootfs, spawn, connect, init)
    /// - Stopped: restart pipeline (reuse rootfs, spawn, connect, init)
    /// - Running: attach pipeline (attach, connect, reconcile port publication)
    ///
    /// Note: Lock is allocated in create(), not here. DB persistence also
    /// happens in create().
    async fn init_live_state(
        &self,
        allow_start: bool,
        start_container: bool,
        skip_app_snapshot: bool,
        operation_lock: Option<OwnedLockGuard>,
        boot: Option<Box<super::init::ProxyBoot>>,
    ) -> BoxliteResult<(LiveState, bool, Option<OwnedLockGuard>)> {
        let state = self.state.read().clone();
        if !allow_start && state.status != BoxStatus::Running {
            return Err(BoxliteError::InvalidState(format!(
                "Box {} is not running",
                self.config.id
            )));
        }
        let adopting_running = state.status == BoxStatus::Running;
        let result = self
            .build_live_state(
                state,
                adopting_running,
                start_container,
                skip_app_snapshot,
                operation_lock,
                boot,
            )
            .await;
        if result.is_err() {
            // Spawn or cleanup may have persisted a newer state (for example,
            // clearing pending_memory_restore or fencing as Paused/Failed).
            let mut state = self.state.write();
            if let Ok(persisted) = self.runtime.box_manager.update_box(self.id()) {
                *state = persisted;
            }
        }
        result
    }

    async fn build_live_state(
        &self,
        mut state: BoxState,
        adopting_running: bool,
        start_container: bool,
        skip_app_snapshot: bool,
        operation_lock: Option<OwnedLockGuard>,
        boot: Option<Box<super::init::ProxyBoot>>,
    ) -> BoxliteResult<(LiveState, bool, Option<OwnedLockGuard>)> {
        use super::BoxBuilder;
        use std::sync::Arc;

        // Consume any armed runtime-log sender while holding `operation_lock`
        // so an early failure drops this attempt's sender before releasing the lock.
        let pending_logs = self.pending_logs.lock().take();
        let is_first_start = state.status == BoxStatus::Configured;
        // Build the box (lock is held)
        // New and restarted VMs remain guarded until DB persistence succeeds.
        // Running adoption disarms cleanup before reconnecting to the live VM.
        let persisted = self.runtime.box_manager.update_box(self.id())?;
        state.outbound_policy = persisted.outbound_policy;
        state.memory_resize = persisted.memory_resize;
        state.cpu_allocation = persisted.cpu_allocation;
        state.memory_mib = persisted.memory_mib;
        state.disk_size_gb = persisted.disk_size_gb;
        let mut config = self.config.clone();
        state.apply_cpu_allocation(&mut config.options, self.config.engine_kind)?;
        state.apply_memory_override(&mut config.options);
        if let Some(limits) = state.boot_limits {
            let current_mib = state.effective_memory_mib(config.options.memory_mib);
            limits.apply(&mut config.options, current_mib)?;
        }
        config.options.disk_size_gb = persisted.disk_size_gb.or(config.options.disk_size_gb);
        let boot_config = config.clone();
        let mut builder = BoxBuilder::new(
            Arc::clone(&self.runtime),
            config,
            state,
            Some(Arc::clone(&self.state)),
        )?;
        builder.logs = pending_logs;
        if let Some(op_lock) = operation_lock {
            builder = builder.with_operation_lock(op_lock);
        }
        builder = builder.with_skip_app_snapshot(skip_app_snapshot);
        builder.proxy_boot = boot;
        let auto_start = start_container && !self.has_user_main_command();
        let built = builder
            .build(auto_start, self.bootstrap_shutdown_token())
            .await?;
        let (mut live_state, container_started, op_lock) = self
            .commit_built_box(built, adopting_running, is_first_start)
            .await?;
        live_state.boot_config = Some(boot_config);
        Ok((live_state, container_started, op_lock))
    }

    /// Persist a built box's PID and Running state, arm its watcher, and only
    /// then disarm the cleanup guard and move the VMM handler into `LiveState`.
    ///
    /// Keeping `built` (and its armed guard + handler + `op_lock`) alive across
    /// every fallible step ensures a newly started VM — including a detached shim
    /// whose default workload Bootstrap already launched — is stopped on error
    /// or early drop while holding `op_lock` until cleanup completes, while
    /// disarmed adoption guards leave adopted VMs untouched.
    /// Runtime shutdown aborts `commit_built_box` only for non-detached
    /// auto-started boots; detached boxes still publish `Running` so
    /// `runtime.get()` can reattach later.
    async fn commit_built_box(
        &self,
        mut built: crate::litebox::init::BuiltBox,
        adopting_running: bool,
        is_first_start: bool,
    ) -> BoxliteResult<(LiveState, bool, Option<OwnedLockGuard>)> {
        let container_started = built.container_started;
        let restoring_checkpoint = !adopting_running && built.is_restoring_checkpoint();
        let abort_on_shutdown = !adopting_running
            && !self.config.options.detach
            && (container_started || restoring_checkpoint);

        let commit_result: BoxliteResult<()> = (|| {
            // If shutdown cancelled a non-detached box after Bootstrap(auto_start=true)
            // or checkpoint restore returned and before persistence, abort with the guard
            // still armed so the newly started VM is torn down rather than committed Running.
            // Detached boxes continue committing Running so runtime.get() can adopt them.
            if abort_on_shutdown && self.shutdown_token.is_cancelled() {
                return Err(BoxliteError::Stopped(format!(
                    "Container start cancelled for container {}",
                    built
                        .container_id_override
                        .as_ref()
                        .map_or_else(|| self.container_id(), ContainerID::as_str)
                )));
            }

            let record = built.vm().checked_record()?;
            let pid = record.pid;
            if restoring_checkpoint {
                built.confirm_restore(&self.layout, pid)?;
            }

            // Invariant: `state` stays scoped inside this closure so the write
            // lock is always released before `built` (and CleanupGuard::drop)
            // runs on error or unwind.
            let mut state = self.state.write();
            // An adopted box can lose its shim between the build's last live
            // operation and this publish: the exit-only watcher armed during
            // recovery records `Stopped` here first. Publishing
            // `Running` over that would report a live box with a dead PID, and
            // its exit has already been observed. A fresh start always publishes
            // from `Configured` or `Stopped`, so this check is adoption-only; its
            // cleanup guard is already disarmed, so returning here does not tear
            // the box down.
            if adopting_running && state.status != BoxStatus::Running {
                return Err(BoxliteError::InvalidState(format!(
                    "Box {} stopped while it was being adopted ({})",
                    self.config.id, state.status
                )));
            }
            if restoring_checkpoint {
                let durable = self.runtime.box_manager.update_box(self.id())?;
                if durable.pid != Some(pid)
                    || durable.pending_memory_restore
                    || durable.status.is_active()
                    || durable.status != state.status
                {
                    return Err(BoxliteError::InvalidState(
                        "restore state changed before commit".into(),
                    ));
                }
            } else if !adopting_running && state.pending_memory_restore {
                return Err(BoxliteError::InvalidState(
                    "cannot commit cold start while memory restore is pending".into(),
                ));
            }
            let mut next_state = state.clone();
            next_state.set_pid(Some(pid));
            next_state.set_status(BoxStatus::Running);
            next_state.error_reason = None;
            if restoring_checkpoint {
                next_state.pending_memory_restore = false;
                next_state.pending_memory_restore_guest_rootfs = None;
            }
            next_state.pending_app_restore = false;
            // A box entering Running publishes its PID, status, and `started_at`
            // timestamp atomically. An adopted Running box is the same lifecycle,
            // so its existing Some/None value must be preserved.
            if !adopting_running {
                next_state.mark_started();
            }

            // This is a fresh run of the box's main command, so the exit code
            // recorded for the previous one no longer describes it (docker
            // clears ExitCode on start too). The guest drops its matching
            // exit file in Container.Init.
            next_state.exit_code = None;
            next_state.container_id = built.container_id_override.clone();

            next_state.record_resolved_image(built.resolved_image.take());

            // Initialize health status if health check is configured
            if self.config.options.advanced.health_check.is_some() {
                next_state.init_health_status();
            }

            #[cfg(test)]
            if let Some(hook) = &self.commit_before_save_hook {
                hook();
            }

            if abort_on_shutdown && self.shutdown_token.is_cancelled() {
                return Err(BoxliteError::Stopped(format!(
                    "Container start cancelled for container {}",
                    built
                        .container_id_override
                        .as_ref()
                        .map_or_else(|| self.container_id(), ContainerID::as_str)
                )));
            }

            // Save to DB (cache for queries and recovery). A new VM of an engine
            // that persists mounts writes the mounts its start confirmed in the
            // same transaction; every other start only saves the state.
            if adopting_running
                || !VmHandle::engine_capabilities(self.config.engine_kind).persisted_mounts
            {
                self.runtime
                    .box_manager
                    .save_box(&self.config.id, &next_state)?;
            } else {
                let mounts = std::mem::take(&mut built.mounts);
                self.runtime.box_manager.store().update_mounts(
                    self.config.id.as_str(),
                    |recorded| {
                        recorded.state = next_state.clone();
                        recorded.progress = mounts;
                        Ok(())
                    },
                )?;
            }
            *state = next_state;

            // Arm the watcher under the *same* lock that publishes Running+pid.
            // A concurrent handout runs `watch_running_box`, which reads the state
            // first: it either sees a not-yet-Running box and skips, or blocks
            // here and finds the watcher already armed. So it can never slip an
            // exit-only watcher in ahead of us and strand the health probe.
            let health = self
                .config
                .options
                .advanced
                .health_check
                .as_ref()
                .filter(|_| !adopting_running)
                .map(|options| {
                    super::watcher::HealthProbe::new(self.config.transport(), options.clone())
                });
            self.runtime
                .watchers
                .arm(self, &state, health, Some(record))?;

            tracing::debug!(
                box_id = %self.config.id,
                pid = pid,
                "Read PID from file and saved to DB"
            );

            Ok(())
        })();

        if let Err(err) = commit_result {
            built.cleanup(&err).await;
            return Err(err);
        }

        #[cfg(test)]
        if let Some(hook) = &self.commit_before_disarm_hook {
            hook();
        }

        if abort_on_shutdown && self.shutdown_token.is_cancelled() {
            let err = BoxliteError::Stopped(format!(
                "Container start cancelled for container {}",
                self.effective_container_id()
            ));
            if let Some(run) = BoxRun::from_state(&self.state.read()) {
                self.runtime.watchers.cancel(self.id(), run);
            }
            built.cleanup(&err).await;
            return Err(err);
        }

        // Archive any leftover crash artifact from a prior lifecycle so
        // the next attach preflight doesn't trip on stale evidence.
        // Stash (rename → exit.previous) preserves forensic data.
        crate::runtime::rt_impl::stash_exit_file(&self.layout);

        if adopting_running || container_started {
            let _ = self.container_start.set(());
        }

        // All operations succeeded - disarm the cleanup guard and move the
        // handler into LiveState, returning any transferred operation lock so
        // the caller retains it until `self.live` finishes initializing.
        let (live_state, op_lock) = built.disarm_into_live_state();
        if restoring_checkpoint {
            self.finish_checkpoint_restore();
        }

        tracing::info!(
            box_id = %self.config.id,
            "Box booted successfully (first_start={})",
            is_first_start
        );
        Ok((live_state, container_started, op_lock))
    }
}

/// Captured full checkpoint artifacts staged outside the box directory.
///
/// Produced under disk and lifecycle admission while the VM was atomically
/// paused and resumed; callers finalize checksums and archive packaging
/// after the VM has already resumed.
pub(crate) struct CapturedFullCheckpoint {
    pub(crate) _staging_dir: tempfile::TempDir,
    pub(crate) disk_path: std::path::PathBuf,
    pub(crate) state_path: std::path::PathBuf,
    pub(crate) memory_path: std::path::PathBuf,
    pub(crate) guest_rootfs_path: Option<std::path::PathBuf>,
    pub(crate) state_size_bytes: u64,
    pub(crate) memory_size_bytes: u64,
    pub(crate) container_id: String,
    pub(crate) outbound_disabled: bool,
    pub(crate) engine: &'static str,
    pub(crate) options: crate::runtime::options::BoxOptions,
    pub(crate) platform: &'static str,
    pub(crate) outbound_policy: Option<crate::runtime::options::OutboundNetworkConfig>,
}

/// Reject full checkpoint export when active hot mounts are present.
/// Engines without hot-mount support (`VmmError::Unsupported`) are allowed;
/// all other errors fail closed.
pub(super) fn ensure_no_active_mounts(
    result: crate::vmm::VmmResult<Vec<crate::vmm::ControlMount>>,
) -> BoxliteResult<()> {
    match result {
        Ok(mounts) if mounts.is_empty() => Ok(()),
        Ok(mounts) => Err(BoxliteError::Unsupported(format!(
            "full memory checkpoint export is not supported while {} active hot mount(s) are \
             attached; unmount them before exporting",
            mounts.len()
        ))),
        Err(crate::vmm::VmmError::Unsupported(_)) => Ok(()),
        Err(err) => Err(BoxliteError::from(err)),
    }
}

fn fence_box_paused(
    box_id: &BoxID,
    state: &RwLock<BoxState>,
    runtime: &crate::runtime::rt_impl::RuntimeImpl,
) -> bool {
    let mut guard = state.write();
    let mut snapshot = guard.clone();
    snapshot.force_status(BoxStatus::Paused);
    if let Err(error) = runtime.box_manager.save_box(box_id, &snapshot) {
        tracing::error!(
            box_id = %box_id,
            %error,
            "failed to persist paused fence after checkpoint resume failure; keeping previous in-memory state"
        );
        return false;
    }
    *guard = snapshot;
    true
}

fn paused_fence_error(error: BoxliteError, box_id: &BoxID, fence_persisted: bool) -> BoxliteError {
    let note = if fence_persisted {
        format!(
            "box {box_id} remains fenced as paused because VM resume failed; call stop() to clean up"
        )
    } else {
        format!(
            "VM resume failed and persisting paused state for box {box_id} also failed; call stop() to clean up"
        )
    };
    match error {
        BoxliteError::Engine(msg) => BoxliteError::Engine(format!("{msg}; {note}")),
        BoxliteError::InvalidState(msg) => BoxliteError::InvalidState(format!("{msg}; {note}")),
        BoxliteError::Stopped(msg) => BoxliteError::Stopped(format!("{msg}; {note}")),
        other => BoxliteError::InvalidState(format!("{other}; {note}")),
    }
}

impl BoxImpl {
    /// Run an app-snapshot capture inside an independent task owning `op_guard`
    /// and the live VM handle, fencing the box as `Paused` on `ResumeFailed`
    /// before releasing the lifecycle lock. Caller cancellation cannot abandon
    /// a paused VM or let `fence_box_paused` race with concurrent `stop()`.
    #[cfg(any(
        test,
        all(feature = "native", target_os = "linux", target_arch = "x86_64")
    ))]
    async fn run_guarded_app_snapshot_capture<T, F, Fut>(
        &self,
        op_guard: OwnedLockGuard,
        capture: F,
    ) -> BoxliteResult<T>
    where
        T: Send + 'static,
        F: FnOnce(BoxID) -> Fut + Send + 'static,
        Fut: std::future::Future<
                Output = Result<T, crate::litebox::app_snapshot_capture::AppSnapshotCaptureError>,
            > + Send
            + 'static,
    {
        use crate::litebox::app_snapshot_capture::AppSnapshotCaptureError;

        let box_id = self.id().clone();
        let state = Arc::clone(&self.state);
        let runtime = Arc::clone(&self.runtime);
        let vm = self.live.get().map(|live| live.vm.clone());
        let join = tokio::spawn(async move {
            let _op_guard = op_guard;
            let _vm = vm;
            match capture(box_id.clone()).await {
                Ok(meta) => Ok(meta),
                Err(AppSnapshotCaptureError::Failed(err)) => Err(err),
                Err(AppSnapshotCaptureError::ResumeFailed(err)) => {
                    // Fence as Paused so subsequent teardown skips Guest.Shutdown on a paused VM.
                    let fence_persisted = fence_box_paused(&box_id, &state, &runtime);
                    Err(paused_fence_error(err, &box_id, fence_persisted))
                }
            }
        });
        join.await.map_err(|err| {
            BoxliteError::Engine(format!("app snapshot capture task failed: {err}"))
        })?
    }

    /// Capture and atomically publish an app-level snapshot template from this
    /// running, warmed-up builder box.
    #[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
    pub(crate) async fn capture_app_snapshot_template(
        &self,
        target: crate::litebox::app_snapshot_capture::AppSnapshotCaptureTarget,
    ) -> BoxliteResult<crate::litebox::init::tasks::snapshot_template::AppTemplateMeta> {
        use crate::litebox::app_snapshot_capture::capture_and_publish_app_snapshot;
        use crate::runtime::constants::vm_defaults::DEFAULT_MEMORY_MIB;

        let op_guard = self.enter_operation().await?;

        if self.shutdown_token.is_cancelled() {
            return Err(BoxliteError::Stopped(
                "Handle invalidated after stop(). Use runtime.get() to get a new handle.".into(),
            ));
        }

        let status = self.state.read().status;
        if status != BoxStatus::Running {
            return Err(BoxliteError::InvalidState(format!(
                "app snapshot capture requires a running builder box (box {} is {status})",
                self.id()
            )));
        }

        let live = self.live.get().ok_or_else(|| {
            BoxliteError::InvalidState(format!(
                "app snapshot builder box {} has no live VM handle",
                self.id()
            ))
        })?;
        self.ensure_container_started(live).await?;

        let memory_mib = self.config.options.memory_mib.unwrap_or(DEFAULT_MEMORY_MIB);
        let vmm_sock = self.layout.sockets().vmm_sock();
        let disk_path = self.layout.disk_path();
        let box_tmp_dir = self.layout.tmp_dir();
        let container_id = self.effective_container_id();
        let guest_session = live.guest_session.clone();

        self.run_guarded_app_snapshot_capture(op_guard, move |box_id| async move {
            capture_and_publish_app_snapshot(
                &box_id,
                guest_session,
                target,
                memory_mib,
                &vmm_sock,
                &disk_path,
                &box_tmp_dir,
                &container_id,
            )
            .await
        })
        .await
    }

    /// Capture a full (disk + state + memory) checkpoint of this running box
    /// into an isolated runtime staging directory.
    pub(crate) async fn capture_full_checkpoint_to_dir(
        &self,
    ) -> BoxliteResult<CapturedFullCheckpoint> {
        let platform = self.config.engine_kind.validate_memory_checkpoint(
            "export",
            self.config.options.advanced.nested_virtualization,
        )?;
        self.capture_full_checkpoint_with_platform(platform).await
    }

    /// Coordinate disk and lifecycle admission so no concurrent stop, snapshot,
    /// or remove races with the pause transaction over `vmm.sock`.
    pub(super) async fn capture_full_checkpoint_with_platform(
        &self,
        platform: &'static str,
    ) -> BoxliteResult<CapturedFullCheckpoint> {
        use crate::disk::constants::filenames as disk_filenames;
        use crate::litebox::archive::{MEMORY_FILENAME, STATE_FILENAME};
        use crate::runtime::options::NetworkMode;

        let disk_locker = self.disk_locker()?;
        let disk_guard = OwnedLockGuard::new_async(disk_locker).await;
        self.ensure_box_exists()?;

        let op_lock_id = self.state.read().lock_id.ok_or_else(|| {
            BoxliteError::Internal(format!("box {} is missing lock_id", self.id()))
        })?;
        let op_locker = self.runtime.lock_manager.retrieve(op_lock_id)?;
        let op_guard = OwnedLockGuard::new_async(op_locker).await;
        self.refresh_state()?;

        if self.shutdown_token.is_cancelled() {
            return Err(BoxliteError::Stopped(
                "Handle invalidated after stop(). Use runtime.get() to get a new handle.".into(),
            ));
        }

        let (status, pid) = {
            let state = self.state.read();
            (state.status, state.pid)
        };
        if status != BoxStatus::Running {
            return Err(BoxliteError::InvalidState(format!(
                "full memory checkpoint export requires a running box (box {} is {})",
                self.id(),
                status
            )));
        }
        let pid = pid.ok_or_else(|| {
            BoxliteError::InvalidState(format!("box {} is running without a shim PID", self.id()))
        })?;
        if !crate::util::is_process_alive(pid) {
            return Err(BoxliteError::InvalidState(format!(
                "box {} shim process {pid} is not alive",
                self.id()
            )));
        }
        // Read persisted outbound policy and control under admission so
        // cross-process or interrupted updates cannot export an uncommitted transition.
        let (persisted_state, _) = {
            let store = self.runtime.box_manager.store().clone();
            let id = self.id().to_string();
            tokio::task::spawn_blocking(move || {
                if store.proxy_pin(&id)?.is_some() {
                    return Err(BoxliteError::Unsupported(
                        "Full memory capture requires a settled direct Box".into(),
                    ));
                }
                store.prepare_outbound(&id, false)
            })
            .await
            .map_err(|e| BoxliteError::Internal(format!("outbound state read failed: {e}")))??
        };
        let outbound_policy = persisted_state.outbound_policy;
        let outbound_disabled = outbound_policy
            .as_ref()
            .is_some_and(|policy| policy.mode == NetworkMode::Disabled);

        let live = self.live.get().ok_or_else(|| {
            BoxliteError::Unsupported("checkpoint needs the original VM launch".into())
        })?;
        let disks = live.checkpoint_disks.get().cloned().ok_or_else(|| {
            BoxliteError::Unsupported("checkpoint disk generation unavailable".into())
        })?;
        self.ensure_container_started(live).await?;
        ensure_no_active_mounts(live.vm.list_mounts().await)?;
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        crate::litebox::memory_resize::ensure_checkpoint_ready(
            &self.runtime.box_manager,
            live.boot_config.as_ref().unwrap_or(&self.config),
            &live.vm,
        )
        .await?;
        let options = self.options_for_copy().await?;
        let container_id = self.container_id().to_owned();
        let engine = self.config.engine_kind.as_checkpoint_engine_id();
        let guest = live.guest_session.clone();
        let vm = live.vm.clone();
        let runtime = self.runtime.clone();
        let layout = self.layout.clone();
        let box_id = self.id().clone();
        let state = Arc::clone(&self.state);
        let cancel = self.shutdown_token.child_token();
        let _cancel_on_drop = cancel.clone().drop_guard();

        // Executor shutdown can drop async tasks during an exchange or copy.
        // The blocking owner itself retains both admissions and the home lock.
        tokio::task::spawn_blocking(move || {
            let _disk_guard = disk_guard;
            let _op_guard = op_guard;
            let _vm = vm;
            let staging_dir = tempfile::Builder::new()
                .prefix("export-ckpt-")
                .tempdir_in(runtime.layout.temp_dir())?;
            let resume_failed = AtomicBool::new(false);
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                disks.capture(&layout, pid, staging_dir.path(), &cancel, &resume_failed)
            }));

            let vm_left_paused = resume_failed.load(Ordering::Acquire);
            let fence_persisted = if vm_left_paused {
                fence_box_paused(&box_id, &state, &runtime)
            } else {
                false
            };

            // Pause/resume can reset host vsock connections.
            // Reset the cached H2 channel so subsequent RPCs on this handle reconnect.
            tokio::runtime::Handle::current().block_on(guest.reset());
            let result = match result {
                Ok(inner) => inner,
                Err(_) => Err(BoxliteError::Engine("checkpoint worker panicked".into())),
            };
            if vm_left_paused {
                let error = result.err().unwrap_or_else(|| {
                    BoxliteError::Engine("VM resume failed after checkpoint capture".into())
                });
                return Err(paused_fence_error(error, &box_id, fence_persisted));
            }
            let guest_rootfs_path = result?;

            let disk_path = staging_dir.path().join(disk_filenames::CONTAINER_DISK);
            let state_path = staging_dir.path().join(STATE_FILENAME);
            let memory_path = staging_dir.path().join(MEMORY_FILENAME);
            let state_size_bytes = std::fs::metadata(&state_path)?.len();
            let memory_size_bytes = std::fs::metadata(&memory_path)?.len();
            if state_size_bytes == 0 {
                return Err(BoxliteError::Storage(
                    "Captured checkpoint state is empty".into(),
                ));
            }
            if memory_size_bytes == 0 {
                return Err(BoxliteError::Storage(
                    "Captured checkpoint memory is empty".into(),
                ));
            }

            Ok(CapturedFullCheckpoint {
                _staging_dir: staging_dir,
                disk_path,
                state_path,
                memory_path,
                guest_rootfs_path,
                state_size_bytes,
                memory_size_bytes,
                container_id,
                outbound_disabled,
                engine,
                options,
                platform,
                outbound_policy,
            })
        })
        .await
        .map_err(|e| BoxliteError::Internal(format!("checkpoint capture task panicked: {e}")))?
    }
}

// ============================================================================
// QUIESCE / THAW (QEMU+libvirt style bracket pattern)
// ============================================================================

impl BoxImpl {
    /// Execute a future with the VM quiesced for point-in-time consistency.
    ///
    /// Follows the QEMU+libvirt quiesce protocol:
    ///   1. Guest Quiesce RPC (FIFREEZE — flush dirty pages + block new writes)
    ///   2. SIGSTOP shim process (pause vCPUs)
    ///   3. `fut` — caller's operation (disk copy, export, etc.)
    ///   4. SIGCONT shim process (resume vCPUs)
    ///   5. Guest Thaw RPC (FITHAW — unblock writes)
    ///
    /// If the VM is not running, `fut` is executed directly with no quiesce.
    /// Guest RPCs are best-effort with timeout — failure degrades to
    /// crash-consistent (SIGSTOP-only), not operation failure.
    pub(crate) async fn with_quiesce_async<Fut, R>(&self, fut: Fut) -> BoxliteResult<R>
    where
        Fut: Future<Output = BoxliteResult<R>>,
    {
        self.with_operation(self.quiesce_inner(fut)).await
    }

    /// The caller holds lifecycle admission. A synchronous copy keeps SIGSTOP
    /// and SIGCONT in the same poll of the calling task.
    pub(super) async fn copy_with_quiesce<R>(
        &self,
        copy: impl FnOnce() -> BoxliteResult<R>,
    ) -> BoxliteResult<R> {
        self.quiesce_inner(async { copy() }).await
    }

    async fn quiesce_inner<Fut, R>(&self, fut: Fut) -> BoxliteResult<R>
    where
        Fut: Future<Output = BoxliteResult<R>>,
    {
        let (pid, was_running) = {
            let state = self.state.read();
            let running = state.status.is_running();
            let pid = if running {
                state.pid.map(|p| p as i32)
            } else {
                None
            };
            (pid, running)
        };

        let Some(pid) = pid else {
            if was_running {
                return Err(BoxliteError::Internal(
                    "Box is running but has no PID".to_string(),
                ));
            }
            // Refuse offline quiesce while a memory checkpoint restore is
            // pending, the box is paused, or a non-Running box still has a live shim.
            self.ensure_disk_mutable()?;
            // Not running — execute directly, no quiesce needed.
            return fut.await;
        };

        let t0 = Instant::now();

        // Phase 1: Freeze guest I/O (best-effort, 5s timeout)
        let t_quiesce = Instant::now();
        let frozen = self.guest_quiesce().await;
        let quiesce_ms = t_quiesce.elapsed().as_millis() as u64;

        // Phase 2: SIGSTOP — pause vCPUs
        // SAFETY: sending SIGSTOP to a known valid PID that we own (shim process).
        let ret = unsafe { libc::kill(pid, libc::SIGSTOP) };
        if ret != 0 {
            // If SIGSTOP fails, thaw before returning error
            if frozen {
                self.guest_thaw().await;
            }
            return Err(BoxliteError::Internal(format!(
                "Failed to SIGSTOP shim process (pid={}): {}",
                pid,
                std::io::Error::last_os_error()
            )));
        }
        {
            let mut state = self.state.write();
            state.force_status(BoxStatus::Paused);
            let _ = self.runtime.box_manager.save_box(self.id(), &state);
        }

        // Phase 3: Caller's operation
        let t_op = Instant::now();
        let result = fut.await;
        let operation_ms = t_op.elapsed().as_millis() as u64;

        // Phase 4: SIGCONT — resume vCPUs (always, even if f() failed)
        // Invalidate pending reads before the guest can respond or accept new samples.
        self.reset_cpu_window();
        // SAFETY: Always send SIGCONT — harmless ESRCH if process already dead.
        unsafe {
            libc::kill(pid, libc::SIGCONT);
        }
        // Only transition to Running if process is still alive after resume.
        if unsafe { libc::kill(pid, 0) } == 0 {
            let mut state = self.state.write();
            state.force_status(BoxStatus::Running);
            let _ = self.runtime.box_manager.save_box(self.id(), &state);
        }

        // Phase 5: Thaw guest I/O (always, best-effort)
        let t_thaw = Instant::now();
        if frozen {
            self.guest_thaw().await;
        }
        let thaw_ms = t_thaw.elapsed().as_millis() as u64;

        tracing::info!(
            box_id = %self.id(),
            total_ms = t0.elapsed().as_millis() as u64,
            quiesce_ms,
            operation_ms,
            thaw_ms,
            frozen,
            "Quiesce bracket completed"
        );

        result
    }

    /// Best-effort guest filesystem quiesce (FIFREEZE) with timeout.
    /// Returns true if quiesce succeeded.
    async fn guest_quiesce(&self) -> bool {
        let Ok(live) = self.attach_live_state_locked().await else {
            tracing::warn!("Cannot quiesce: LiveState not available");
            return false;
        };

        let result = tokio::time::timeout(Duration::from_secs(5), async {
            let mut guest = live.guest_session.guest().await?;
            guest.quiesce().await
        })
        .await;

        match result {
            Ok(Ok(count)) => {
                tracing::debug!(frozen_count = count, "Guest filesystems quiesced");
                true
            }
            Ok(Err(e)) => {
                tracing::warn!(
                    "Guest quiesce RPC failed: {}, proceeding with crash-consistent snapshot",
                    e
                );
                false
            }
            Err(_) => {
                tracing::warn!(
                    "Guest quiesce timed out, proceeding with crash-consistent snapshot"
                );
                false
            }
        }
    }

    /// Best-effort guest filesystem thaw (FITHAW) with timeout.
    async fn guest_thaw(&self) {
        let Ok(live) = self.attach_live_state_locked().await else {
            tracing::warn!("Cannot thaw: LiveState not available");
            return;
        };

        let result = tokio::time::timeout(Duration::from_secs(5), async {
            let mut guest = live.guest_session.guest().await?;
            guest.thaw().await
        })
        .await;

        match result {
            Ok(Ok(count)) => {
                tracing::debug!(thawed_count = count, "Guest filesystems thawed");
            }
            Ok(Err(e)) => {
                tracing::warn!("Guest thaw RPC failed: {}", e);
            }
            Err(_) => {
                tracing::warn!("Guest thaw timed out");
            }
        }
    }
}

// BoxBackend trait implementation
// ============================================================================

#[async_trait::async_trait]
impl crate::runtime::backend::BoxBackend for BoxImpl {
    fn id(&self) -> &BoxID {
        self.id()
    }

    fn name(&self) -> Option<&str> {
        self.config.name.as_deref()
    }

    fn as_any_arc(self: std::sync::Arc<Self>) -> std::sync::Arc<dyn std::any::Any + Send + Sync> {
        self
    }

    async fn info(&self) -> BoxliteResult<BoxInfo> {
        self.refresh_network_policy()?;
        Ok(BoxImpl::info(self))
    }

    async fn start(&self, limits: Option<super::state::BootLimits>) -> BoxliteResult<()> {
        self.start_with_limits(limits).await
    }

    async fn resize(&self, options: crate::ResizeOptions) -> BoxliteResult<crate::BoxResources> {
        self.resize(options).await
    }

    async fn run_sync(
        &self,
        mut command: BoxCommand,
        max_output_bytes: Option<usize>,
    ) -> BoxliteResult<SyncExecResult> {
        let (timeout, limit) = command.sync_exec_limits(max_output_bytes)?;
        // Let the host deadline fire first, but keep a guest fallback on cancellation.
        command.timeout = Some(timeout + Duration::from_secs(5));
        let mut execution = None;
        let result = tokio::time::timeout(timeout, async {
            let execution = execution.insert(self.exec(command).await?);
            collect_sync_execution(execution, limit).await
        })
        .await;
        match result {
            Ok(result) => result,
            Err(_) => {
                if let Some(execution) = execution {
                    let _ = tokio::time::timeout(Duration::from_secs(1), execution.kill()).await;
                }
                Err(BoxliteError::Internal("execution timed out".into()))
            }
        }
    }

    async fn exec(&self, command: BoxCommand) -> BoxliteResult<Execution> {
        self.exec(command).await
    }

    async fn list_executions(&self) -> BoxliteResult<Vec<crate::ExecutionInfo>> {
        self.list_executions().await
    }

    async fn get_execution(&self, execution_id: &str) -> BoxliteResult<Execution> {
        self.get_execution(execution_id).await
    }

    async fn attach(&self, options: AttachOptions) -> BoxliteResult<Execution> {
        self.attach(options).await
    }

    #[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
    async fn mount_add(
        &self,
        options: crate::litebox::mounts::MountOptions,
    ) -> BoxliteResult<crate::litebox::mounts::MountInfo> {
        BoxImpl::mount_add(self, options).await
    }

    #[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
    async fn mount_remove(&self, target: &std::path::Path) -> BoxliteResult<()> {
        BoxImpl::mount_remove(self, target).await
    }

    #[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
    async fn mount_list(&self) -> BoxliteResult<Vec<crate::litebox::mounts::MountInfo>> {
        BoxImpl::mount_list(self).await
    }

    #[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
    async fn mount_get(
        &self,
        target: &std::path::Path,
    ) -> BoxliteResult<Option<crate::litebox::mounts::MountInfo>> {
        BoxImpl::mount_get(self, target).await
    }

    async fn metrics(&self) -> BoxliteResult<BoxMetrics> {
        self.metrics().await
    }

    async fn runner_network_throttle_metrics(
        &self,
    ) -> BoxliteResult<crate::metrics::NetworkThrottleMetrics> {
        BoxImpl::runner_network_throttle_metrics(self).await
    }

    async fn stop(&self) -> BoxliteResult<()> {
        self.stop().await
    }

    async fn copy_into(
        &self,
        host_src: &std::path::Path,
        container_dst: &str,
        opts: CopyOptions,
    ) -> BoxliteResult<()> {
        self.copy_into(host_src, container_dst, opts).await
    }

    async fn copy_out(
        &self,
        container_src: &str,
        host_dst: &std::path::Path,
        opts: CopyOptions,
    ) -> BoxliteResult<()> {
        self.copy_out(container_src, host_dst, opts).await
    }

    async fn copy_in_stream(
        self: std::sync::Arc<Self>,
        stream: boxlite_shared::BoxByteStream,
        container_dst: String,
        opts: CopyOptions,
    ) -> BoxliteResult<()> {
        BoxImpl::copy_in_stream(self, stream, container_dst, opts).await
    }

    async fn copy_out_stream(
        self: std::sync::Arc<Self>,
        container_src: String,
        opts: CopyOptions,
    ) -> BoxliteResult<boxlite_shared::BoxByteStream> {
        BoxImpl::copy_out_stream(self, container_src, opts).await
    }

    async fn clone_box(
        &self,
        options: crate::runtime::options::CloneOptions,
        name: Option<String>,
    ) -> BoxliteResult<crate::LiteBox> {
        BoxImpl::clone_box(self, options, name).await
    }

    async fn clone_boxes(
        &self,
        options: crate::runtime::options::CloneOptions,
        count: usize,
        names: Vec<String>,
    ) -> BoxliteResult<Vec<crate::LiteBox>> {
        BoxImpl::clone_boxes(self, options, count, names).await
    }

    async fn export_box(
        &self,
        options: crate::runtime::options::ExportOptions,
        dest: &std::path::Path,
    ) -> BoxliteResult<crate::runtime::options::BoxArchive> {
        BoxImpl::export_box(self, options, dest).await
    }

    async fn ssh_configure(&self, config: SshConfig) -> BoxliteResult<SshStatus> {
        BoxImpl::ssh_configure(self, config).await
    }

    async fn ssh_enable(&self) -> BoxliteResult<SshStatus> {
        BoxImpl::ssh_enable(self).await
    }

    async fn ssh_status(&self) -> BoxliteResult<SshStatus> {
        BoxImpl::ssh_status(self).await
    }

    async fn ssh_watch_usage(
        &self,
    ) -> BoxliteResult<BoxStream<'static, BoxliteResult<SshUsageBatch>>> {
        BoxImpl::ssh_watch_usage(self).await
    }

    async fn ssh_take_usage(&self) -> BoxliteResult<SshUsageBatch> {
        BoxImpl::ssh_take_usage(self).await
    }

    async fn ssh_disable(&self) -> BoxliteResult<SshStatus> {
        BoxImpl::ssh_disable(self).await
    }
}

#[async_trait::async_trait]
impl crate::runtime::backend::BoxNetworkBackend for BoxImpl {
    async fn update_outbound(
        &self,
        policy: crate::runtime::options::OutboundNetworkConfig,
    ) -> BoxliteResult<()> {
        self.apply_outbound(policy).await
    }

    async fn tunnel(&self, target: SocketAddr, options: TunnelOptions) -> BoxliteResult<BoxTunnel> {
        if !options.is_public {
            return Err(BoxliteError::Unsupported(
                "private tunnels require a cloud runtime".into(),
            ));
        }
        let network = self
            .live_state()
            .await?
            .network
            .clone()
            .ok_or_else(|| BoxliteError::Unsupported("box networking is disabled".into()))?;
        Ok(BoxTunnel::new(None, move || {
            let network = network.clone();
            async move { BoxConnection::from_fd(network.tunnel(target).await?.into_owned_fd()?) }
        }))
    }
}

// ============================================================================
// TESTS
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::DiskFormat;
    use crate::litebox::config::ContainerRuntimeConfig;
    use crate::net::{NetworkBackendConfig, NetworkBackendFactory};
    use crate::runtime::id::BoxIDMint;
    use crate::runtime::options::{BoxOptions, BoxliteOptions, PortProtocol, PortSpec, RootfsSpec};
    use crate::runtime::rt_impl::RuntimeImpl;
    use crate::runtime::types::{ContainerID, PublishedPort};
    use crate::util::{PidFileWriter, PidRecord, ShimPidRecord, is_process_alive};
    use crate::vmm::VmmKind;
    use boxlite_shared::{
        BoxTransport, Container as ContainerService, ContainerInitRequest, ContainerInitResponse,
        ContainerInitSuccess, ContainerServer, ContainerStartRequest, ContainerStartResponse,
        ContainerStartSuccess, container_init_response, container_start_response,
    };
    use chrono::Utc;
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use tempfile::TempDir;
    use tokio::sync::{Notify, Semaphore};
    use tokio::task::JoinHandle;
    use tonic::transport::{Endpoint, Server};
    use tonic::{Request, Response, Status};

    mod execution_recovery;
    mod host_reaping;
    mod operation_lock;
    mod outbound_recovery;
    mod watcher_lifetime;

    fn published_ports(info: &BoxInfo) -> Option<&[PublishedPort]> {
        info.network
            .as_ref()
            .and_then(|network| network.published_ports.as_deref())
    }

    struct MetadataReadTrapFactory;

    impl NetworkBackendFactory for MetadataReadTrapFactory {
        fn create(&self, _: &NetworkBackendConfig) -> Option<Box<dyn NetworkBackend>> {
            panic!("info() must not create or query a network backend");
        }
    }

    pub(super) struct StartGate {
        pub(super) calls: AtomicUsize,
        should_fail: AtomicBool,
        entered: Semaphore,
        pub(super) release: Semaphore,
    }

    impl Default for StartGate {
        fn default() -> Self {
            Self {
                calls: AtomicUsize::new(0),
                should_fail: AtomicBool::new(false),
                entered: Semaphore::new(0),
                release: Semaphore::new(0),
            }
        }
    }

    #[derive(Clone)]
    struct StartStubGuest {
        gate: Arc<StartGate>,
    }

    #[tonic::async_trait]
    impl ContainerService for StartStubGuest {
        async fn init(
            &self,
            request: Request<ContainerInitRequest>,
        ) -> Result<Response<ContainerInitResponse>, Status> {
            let container_id = request.into_inner().container_id;
            Ok(Response::new(ContainerInitResponse {
                result: Some(container_init_response::Result::Success(
                    ContainerInitSuccess { container_id },
                )),
            }))
        }

        async fn start(
            &self,
            request: Request<ContainerStartRequest>,
        ) -> Result<Response<ContainerStartResponse>, Status> {
            let container_id = request.into_inner().container_id;
            self.gate.calls.fetch_add(1, Ordering::SeqCst);
            self.gate.entered.add_permits(1);
            self.gate
                .release
                .acquire()
                .await
                .expect("start release semaphore closed")
                .forget();

            if self.gate.should_fail.load(Ordering::SeqCst) {
                return Err(Status::internal("injected Container.Start failure"));
            }

            Ok(Response::new(ContainerStartResponse {
                result: Some(container_start_response::Result::Success(
                    ContainerStartSuccess { container_id },
                )),
            }))
        }

        async fn mount(
            &self,
            _: Request<boxlite_shared::ContainerMountRequest>,
        ) -> Result<Response<boxlite_shared::ContainerMountResponse>, Status> {
            Err(Status::unimplemented("not used by these tests"))
        }

        async fn detach(
            &self,
            _: Request<boxlite_shared::ContainerDetachRequest>,
        ) -> Result<Response<boxlite_shared::ContainerDetachResponse>, Status> {
            Err(Status::unimplemented("not used by these tests"))
        }

        async fn post_restore(
            &self,
            _: Request<boxlite_shared::ContainerPostRestoreRequest>,
        ) -> Result<Response<boxlite_shared::ContainerPostRestoreResponse>, Status> {
            Err(Status::unimplemented("not used by these tests"))
        }
    }

    #[derive(Default)]
    struct StartedCounter {
        count: AtomicUsize,
        changed: Notify,
    }

    impl StartedCounter {
        async fn wait_for(&self, expected: usize) {
            loop {
                let notified = self.changed.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.count.load(Ordering::SeqCst) >= expected {
                    return;
                }
                notified.await;
            }
        }
    }

    impl EventListener for StartedCounter {
        fn on_box_started(&self, _: &BoxID) {
            self.count.fetch_add(1, Ordering::SeqCst);
            self.changed.notify_waiters();
        }
    }

    async fn start_stub_guest(gate: Arc<StartGate>) -> (GuestSession, JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stub guest");
        let address = listener.local_addr().expect("read stub guest address");
        let incoming = tonic::transport::server::TcpIncoming::from_listener(listener, true, None)
            .expect("configure stub guest listener");

        let server = tokio::spawn(async move {
            Server::builder()
                .add_service(ContainerServer::new(StartStubGuest { gate }))
                .serve_with_incoming(incoming)
                .await
                .expect("serve stub guest");
        });

        let endpoint =
            Endpoint::from_shared(format!("http://{address}")).expect("build stub guest endpoint");
        let mut attempts = 0;
        loop {
            match endpoint.connect().await {
                Ok(_) => break,
                Err(error) => {
                    attempts += 1;
                    assert!(attempts < 100, "stub guest did not start: {error}");
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        }

        (GuestSession::new(BoxTransport::tcp(address.port())), server)
    }

    pub(super) struct StartFixture {
        pub(super) box_impl: Arc<BoxImpl>,
        listener: Arc<StartedCounter>,
        /// The stand-in shim the fixture's live VM handle refers to.
        _shim: ChildGuard,
        _temp_dir: TempDir,
        pub(super) server: JoinHandle<()>,
    }

    impl Drop for StartFixture {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    pub(super) async fn running_box_for_start_test(gate: Arc<StartGate>) -> StartFixture {
        running_box_for_start_test_with_live(gate, |_| {}).await
    }

    async fn running_box_for_start_test_with_live(
        gate: Arc<StartGate>,
        configure: impl FnOnce(&mut LiveState),
    ) -> StartFixture {
        running_box_for_start_test_with_runtime(gate, |_| {}, configure).await
    }

    async fn running_box_for_start_test_with_runtime(
        gate: Arc<StartGate>,
        configure_runtime: impl FnOnce(&mut RuntimeImpl),
        configure_live: impl FnOnce(&mut LiveState),
    ) -> StartFixture {
        let temp_dir = TempDir::new_in("/tmp").expect("create temp dir");
        let mut runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: temp_dir.path().to_path_buf(),
            image_registries: vec![],
            ..Default::default()
        })
        .expect("create runtime");
        configure_runtime(Arc::get_mut(&mut runtime).expect("new runtime has one owner"));
        let (guest_session, server) = start_stub_guest(gate).await;

        let id = BoxIDMint::mint();
        let config = BoxConfig {
            id: id.clone(),
            name: None,
            created_at: Utc::now(),
            container: ContainerRuntimeConfig {
                id: ContainerID::new(),
            },
            options: BoxOptions {
                rootfs: RootfsSpec::Image("alpine:latest".into()),
                detach: true,
                auto_delete: Some(0),
                ..Default::default()
            },
            engine_kind: VmmKind::Libkrun,
            box_home: runtime.layout.boxes_dir().join(id.as_str()),
        };
        let mut state = BoxState::new();
        state.status = BoxStatus::Running;
        state.mark_started();
        let lock_id = runtime.lock_manager.allocate().expect("allocate lock");
        runtime
            .disk_lock_manager
            .allocate_and_retrieve(lock_id)
            .unwrap();
        state.set_lock_id(lock_id);
        runtime
            .box_manager
            .add_box(&config, &state)
            .expect("persist test box");

        let listener = Arc::new(StartedCounter::default());
        let mut box_impl = BoxImpl::new(
            config,
            BoxState::new(),
            runtime.clone(),
            runtime.shutdown_token.child_token(),
        );
        // This fixture installs a local live VM after construction.
        *box_impl.state.write() = state;
        box_impl
            .event_listeners
            .push(listener.clone() as Arc<dyn EventListener>);

        let (shim, vm) =
            crate::vmm::controller::stand_in_shim(&box_impl.layout, &id, VmmKind::Libkrun);
        let mut live = LiveState::new(
            vm,
            guest_session,
            None,
            None,
            BoxMetricsStorage::new(),
            Disk::new(
                temp_dir.path().join("container.qcow2"),
                DiskFormat::Qcow2,
                true,
            ),
            None,
            #[cfg(target_os = "linux")]
            None,
        );
        configure_live(&mut live);
        assert!(box_impl.live.set(live).is_ok(), "install live state");

        StartFixture {
            box_impl: Arc::new(box_impl),
            listener,
            _shim: ChildGuard(shim),
            _temp_dir: temp_dir,
            server,
        }
    }

    async fn wait_for_background_starts(box_impl: &BoxImpl, expected: usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let notified = box_impl.background_start_finished.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if box_impl.background_starts_finished.load(Ordering::SeqCst) >= expected {
                    return;
                }
                notified.await;
            }
        })
        .await
        .expect("background Container.Start task did not finish");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn explicit_start_returns_before_container_start_rpc_finishes() {
        let gate = Arc::new(StartGate::default());
        let fixture = running_box_for_start_test(Arc::clone(&gate)).await;

        tokio::time::timeout(Duration::from_millis(250), fixture.box_impl.start())
            .await
            .expect("start() waited for Container.Start")
            .expect("start() failed before spawning Container.Start");
        gate.entered
            .acquire()
            .await
            .expect("entered semaphore closed")
            .forget();
        assert_eq!(fixture.listener.count.load(Ordering::SeqCst), 0);

        let implicit_box = Arc::clone(&fixture.box_impl);
        let implicit = tokio::spawn(async move { implicit_box.live_state().await.map(|_| ()) });
        fixture
            .box_impl
            .start()
            .await
            .expect("concurrent explicit start failed");

        gate.release.add_permits(1);
        implicit
            .await
            .expect("implicit start task panicked")
            .expect("implicit start failed");
        tokio::time::timeout(Duration::from_secs(5), fixture.listener.wait_for(1))
            .await
            .expect("successful Container.Start did not emit started event");
        wait_for_background_starts(&fixture.box_impl, 1).await;

        fixture
            .box_impl
            .start()
            .await
            .expect("idempotent explicit start failed");
        assert_eq!(
            fixture.box_impl.background_starts.load(Ordering::SeqCst),
            1,
            "concurrent and repeated explicit starts share one background start"
        );
        assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.listener.count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn explicit_start_does_not_announce_when_implicit_start_wins_single_flight() {
        let gate = Arc::new(StartGate::default());
        let fixture = running_box_for_start_test(Arc::clone(&gate)).await;

        let implicit_box = Arc::clone(&fixture.box_impl);
        let implicit = tokio::spawn(async move { implicit_box.live_state().await.map(|_| ()) });
        gate.entered
            .acquire()
            .await
            .expect("entered semaphore closed")
            .forget();

        fixture
            .box_impl
            .start()
            .await
            .expect("concurrent explicit start failed");
        gate.release.add_permits(1);

        implicit
            .await
            .expect("implicit start task panicked")
            .expect("implicit start failed");
        wait_for_background_starts(&fixture.box_impl, 1).await;

        assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            fixture.listener.count.load(Ordering::SeqCst),
            0,
            "explicit waiter must not claim implicit start success"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn background_start_failure_preserves_state_and_can_retry() {
        let gate = Arc::new(StartGate::default());
        gate.should_fail.store(true, Ordering::SeqCst);
        let fixture = running_box_for_start_test(Arc::clone(&gate)).await;
        let started_at = fixture.box_impl.state.read().started_at;

        fixture.box_impl.start().await.expect("spawn failed start");
        gate.entered
            .acquire()
            .await
            .expect("entered semaphore closed")
            .forget();
        gate.release.add_permits(1);
        wait_for_background_starts(&fixture.box_impl, 1).await;

        assert_eq!(fixture.box_impl.state.read().status, BoxStatus::Running);
        assert_eq!(fixture.box_impl.state.read().started_at, started_at);
        assert_eq!(fixture.listener.count.load(Ordering::SeqCst), 0);

        gate.should_fail.store(false, Ordering::SeqCst);
        fixture.box_impl.start().await.expect("spawn retry");
        gate.entered
            .acquire()
            .await
            .expect("retry entered semaphore closed")
            .forget();
        gate.release.add_permits(1);
        tokio::time::timeout(Duration::from_secs(5), fixture.listener.wait_for(1))
            .await
            .expect("successful retry did not emit started event");
        wait_for_background_starts(&fixture.box_impl, 2).await;
        assert_eq!(gate.calls.load(Ordering::SeqCst), 2);
        assert_eq!(fixture.listener.count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stop_cancels_in_flight_background_container_start() {
        let gate = Arc::new(StartGate::default());
        let fixture = running_box_for_start_test(Arc::clone(&gate)).await;

        fixture.box_impl.start().await.expect("spawn start");
        gate.entered
            .acquire()
            .await
            .expect("entered semaphore closed")
            .forget();
        fixture.box_impl.stop().await.expect("stop booted box");
        wait_for_background_starts(&fixture.box_impl, 1).await;
        gate.release.add_permits(1);

        assert_eq!(fixture.listener.count.load(Ordering::SeqCst), 0);
        assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.box_impl.state.read().status, BoxStatus::Stopped);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stopping_booted_box_does_not_start_container() {
        let gate = Arc::new(StartGate::default());
        let fixture = running_box_for_start_test(Arc::clone(&gate)).await;

        fixture.box_impl.stop().await.expect("stop booted box");

        assert_eq!(gate.calls.load(Ordering::SeqCst), 0);
        assert_eq!(fixture.listener.count.load(Ordering::SeqCst), 0);
    }

    /// A rollback stopped and reaped the new shim: no wait status is left to
    /// collect, so a repeated stop has nothing left to reap.
    pub(super) fn assert_shim_rolled_back(shim: &mut ChildGuard) {
        assert_eq!(
            shim.0.try_wait().unwrap_err().raw_os_error(),
            Some(libc::ECHILD),
            "the rollback must stop and reap the new shim"
        );
    }

    /// The start was adopted or committed: nothing may have stopped the shim.
    pub(super) fn assert_shim_untouched(shim: &mut ChildGuard) {
        assert!(
            matches!(shim.0.try_wait(), Ok(None)),
            "the shim must keep running"
        );
    }

    pub(super) fn commit_test_box(
        status: BoxStatus,
        detach: bool,
        health_check: bool,
        guest_session: GuestSession,
    ) -> (
        Arc<BoxImpl>,
        crate::litebox::init::BuiltBox,
        ChildGuard,
        TempDir,
    ) {
        commit_test_box_with_restore(status, detach, health_check, guest_session, false)
    }

    fn commit_test_box_with_restore(
        status: BoxStatus,
        detach: bool,
        health_check: bool,
        guest_session: GuestSession,
        restoring_checkpoint: bool,
    ) -> (
        Arc<BoxImpl>,
        crate::litebox::init::BuiltBox,
        ChildGuard,
        TempDir,
    ) {
        let temp_dir = TempDir::new_in("/tmp").expect("create temp dir");
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: temp_dir.path().to_path_buf(),
            image_registries: vec![],
            ..Default::default()
        })
        .expect("create test runtime");

        let id = BoxIDMint::mint();
        let mut options = BoxOptions {
            rootfs: RootfsSpec::Image("alpine:latest".into()),
            detach,
            auto_delete: Some(0),
            ..Default::default()
        };
        if health_check {
            options.advanced.health_check = Some(crate::HealthCheckOptions::default());
        }
        let config = BoxConfig {
            id: id.clone(),
            name: None,
            created_at: chrono::Utc::now(),
            container: ContainerRuntimeConfig {
                id: ContainerID::new(),
            },
            options,
            engine_kind: VmmKind::Libkrun,
            box_home: runtime.layout.boxes_dir().join(id.as_str()),
        };
        std::fs::create_dir_all(&config.box_home).expect("create box home");

        let mut state = BoxState::new();
        state.status = status;
        state.pending_memory_restore = restoring_checkpoint;
        if status == BoxStatus::Running {
            state.mark_started();
        }
        let lock_id = runtime.lock_manager.allocate().expect("allocate lock");
        runtime
            .disk_lock_manager
            .allocate_and_retrieve(lock_id)
            .unwrap();
        state.set_lock_id(lock_id);
        runtime
            .box_manager
            .add_box(&config, &state)
            .expect("persist test box");

        let box_impl = Arc::new(BoxImpl::new(
            config.clone(),
            state,
            runtime.clone(),
            runtime.shutdown_token.child_token(),
        ));

        let (shim, vm) =
            crate::vmm::controller::stand_in_shim(&box_impl.layout, &id, VmmKind::Libkrun);
        let mut ctx = crate::litebox::init::InitPipelineContext::new(
            config,
            runtime,
            false,
            status == BoxStatus::Running,
            None,
        );
        if status == BoxStatus::Running {
            ctx.guard.disarm();
        }
        if restoring_checkpoint {
            std::fs::create_dir_all(box_impl.layout.disks_dir()).expect("create disks dir");
            std::fs::create_dir_all(box_impl.layout.checkpoint_dir())
                .expect("create checkpoint dir");
            std::fs::create_dir_all(box_impl.runtime.layout.bases_dir()).expect("create bases dir");
            crate::disk::Qcow2Helper::create_disk(&box_impl.layout.disk_path(), true)
                .expect("create container disk")
                .leak();
            let guest = box_impl
                .layout
                .checkpoint_dir()
                .join(crate::litebox::archive::GUEST_ROOTFS_FILENAME);
            std::fs::write(&guest, b"guest").expect("create guest rootfs");
            let disks = crate::litebox::checkpoint::LaunchDisks::open(
                &box_impl.layout,
                &box_impl.runtime.layout.bases_dir(),
                &guest,
            )
            .expect("open restore disks");
            let running = disks
                .bind(&box_impl.layout, shim.id())
                .expect("bind restore disks");
            ctx.guard.set_layout(box_impl.layout.clone());
            ctx.guard.mark_checkpoint_restore_spawned();
            ctx.guard.checkpoint_disks = Some(running);
        }
        ctx.guard.set_box_state(Arc::clone(&box_impl.state));
        ctx.guard.set_vm(vm);
        ctx.guest_session = Some(guest_session);
        ctx.container_disk = Some(Disk::new(
            temp_dir.path().join("container.qcow2"),
            DiskFormat::Qcow2,
            true,
        ));

        let built = crate::litebox::init::BuiltBox::from_context(
            &mut ctx,
            status,
            BoxMetricsStorage::new(),
            status != BoxStatus::Running,
        )
        .expect("build BuiltBox from context");

        (box_impl, built, ChildGuard(shim), temp_dir)
    }

    #[tokio::test]
    async fn commit_built_box_stops_fresh_detached_handler_on_db_save_failure() {
        let (box_impl, built, mut shim, _temp_dir) = commit_test_box(
            BoxStatus::Configured,
            true,
            false,
            GuestSession::new(boxlite_shared::BoxTransport::tcp(1)),
        );
        // Force save_box() to fail by removing the DB record before commit.
        box_impl
            .runtime
            .box_manager
            .remove_box(box_impl.id())
            .expect("remove box row");

        let err = box_impl
            .commit_built_box(built, false, true)
            .await
            .err()
            .expect("missing DB row must fail commit");
        assert!(matches!(err, BoxliteError::NotFound(_)), "{err:?}");
        assert_shim_rolled_back(&mut shim);
        assert_eq!(box_impl.state.read().status, BoxStatus::Configured);
        assert!(!box_impl.is_started());
    }

    #[tokio::test]
    async fn commit_built_box_stops_fresh_detached_handler_on_drop_before_commit() {
        let (box_impl, built, mut shim, _temp_dir) = commit_test_box(
            BoxStatus::Configured,
            true,
            false,
            GuestSession::new(boxlite_shared::BoxTransport::tcp(1)),
        );

        // Dropping BuiltBox before commit (e.g., if start is cancelled right
        // after BoxBuilder::build returns) must tear down the detached handler
        // asynchronously via the non-blocking Drop fallback.
        let pid = shim.0.id();
        drop(built);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if box_impl.state.read().status == BoxStatus::Failed
                && !crate::util::is_process_alive(pid)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        assert_shim_rolled_back(&mut shim);
        assert_eq!(box_impl.state.read().status, BoxStatus::Failed);
        let (_, persisted) = box_impl
            .runtime
            .box_manager
            .box_by_id(box_impl.id())
            .expect("query box")
            .expect("box record preserved");
        assert_eq!(persisted.status, BoxStatus::Failed);
    }

    #[tokio::test]
    async fn commit_built_box_stops_fresh_non_detached_handler_when_shutdown_cancelled() {
        let (box_impl, built, mut shim, _temp_dir) = commit_test_box(
            BoxStatus::Configured,
            false,
            false,
            GuestSession::new(boxlite_shared::BoxTransport::tcp(1)),
        );
        box_impl.shutdown_token.cancel();

        let err = box_impl
            .commit_built_box(built, false, true)
            .await
            .err()
            .expect("cancelled shutdown token must abort non-detached auto-started commit");
        assert!(matches!(err, BoxliteError::Stopped(_)), "{err:?}");
        assert_shim_rolled_back(&mut shim);
        assert_eq!(box_impl.state.read().status, BoxStatus::Failed);
        assert!(!box_impl.is_started());
        let (_, persisted) = box_impl
            .runtime
            .box_manager
            .box_by_id(box_impl.id())
            .expect("query box")
            .expect("box record preserved");
        assert_eq!(persisted.status, BoxStatus::Failed);
    }

    #[tokio::test]
    async fn commit_built_box_preserves_adopted_handler_on_failure() {
        let (box_impl, built, mut shim, _temp_dir) = commit_test_box(
            BoxStatus::Running,
            true,
            false,
            GuestSession::new(boxlite_shared::BoxTransport::tcp(1)),
        );
        // Without its record the adoption commit cannot identify the live shim.
        std::fs::remove_file(box_impl.layout.pid_file_path()).expect("remove PID file");
        let err = box_impl
            .commit_built_box(built, true, false)
            .await
            .err()
            .expect("missing PID file must fail adoption commit");
        assert!(!err.to_string().is_empty());
        assert_shim_untouched(&mut shim);
        let (_, persisted) = box_impl
            .runtime
            .box_manager
            .box_by_id(box_impl.id())
            .expect("query box")
            .expect("box record preserved");
        assert_eq!(persisted.status, BoxStatus::Running);
    }

    #[tokio::test]
    async fn commit_built_box_disarms_guard_on_success() {
        let (box_impl, built, mut shim, _temp_dir) = commit_test_box(
            BoxStatus::Configured,
            true,
            false,
            GuestSession::new(boxlite_shared::BoxTransport::tcp(1)),
        );

        let (_live_state, started, _op_lock) = box_impl
            .commit_built_box(built, false, true)
            .await
            .expect("commit succeeds");
        assert!(started);
        assert!(box_impl.is_started());
        assert_shim_untouched(&mut shim);
        let (_, persisted) = box_impl
            .runtime
            .box_manager
            .box_by_id(box_impl.id())
            .expect("query box")
            .expect("box record exists");
        assert_eq!(persisted.status, BoxStatus::Running);
    }

    #[tokio::test]
    async fn commit_built_box_clears_pending_memory_restore_for_checkpoint_restore() {
        let (box_impl, built, mut shim, _temp_dir) = commit_test_box_with_restore(
            BoxStatus::Configured,
            true,
            false,
            GuestSession::new(boxlite_shared::BoxTransport::tcp(1)),
            true,
        );
        let pid = shim.0.id();
        box_impl
            .runtime
            .box_manager
            .consume_memory_restore(box_impl.id(), pid)
            .expect("consume restore latch");
        let durable = box_impl
            .runtime
            .box_manager
            .update_box(box_impl.id())
            .expect("query box");
        assert!(!durable.pending_memory_restore);
        assert_eq!(durable.pid, Some(pid));
        assert!(built.is_restoring_checkpoint());
        assert!(box_impl.state.read().pending_memory_restore);

        let (_live_state, started, _op_lock) = box_impl
            .commit_built_box(built, false, true)
            .await
            .expect("commit succeeds");
        assert!(started);
        assert_shim_untouched(&mut shim);
        assert!(!box_impl.state.read().pending_memory_restore);
        let (_, persisted) = box_impl
            .runtime
            .box_manager
            .box_by_id(box_impl.id())
            .expect("query box")
            .expect("box record exists");
        assert_eq!(persisted.status, BoxStatus::Running);
        assert!(!persisted.pending_memory_restore);
    }

    #[tokio::test]
    async fn container_id_override_flows_through_restore_reattach_and_clears_on_cold_restart() {
        let (box_impl, mut built, shim, temp_dir) = commit_test_box(
            BoxStatus::Configured,
            false,
            false,
            GuestSession::new(boxlite_shared::BoxTransport::tcp(0)),
        );
        let original_cid = box_impl.config.container.id.clone();
        let override_cid = ContainerID::new();
        assert_ne!(original_cid.as_str(), override_cid.as_str());

        let pid = shim.0.id();
        let pid_path = box_impl.layout.pid_file_path();
        std::fs::create_dir_all(pid_path.parent().unwrap()).unwrap();
        let st = crate::util::process_start_time(pid).unwrap();
        std::fs::write(&pid_path, format!("{pid}\n{st}\n")).unwrap();

        // 1. Fresh app-snapshot restore: BuiltBox -> commit_built_box -> LiveState -> container_id()
        //    Does not mark formal checkpoint restore, so template dir is never touched.
        assert!(!built.is_restoring_checkpoint());
        box_impl.state.write().pending_app_restore = true;
        built.container_id_override = Some(override_cid.clone());
        let (live, _, _) = box_impl
            .commit_built_box(built, false, true)
            .await
            .expect("commit fresh app snapshot restore");
        assert!(!box_impl.state.read().pending_app_restore);
        assert_eq!(
            box_impl.state.read().container_id,
            Some(override_cid.clone())
        );
        let (_, persisted) = box_impl
            .runtime
            .box_manager
            .box_by_id(box_impl.id())
            .expect("query box")
            .expect("box row exists");
        assert!(!persisted.pending_app_restore);
        assert_eq!(persisted.container_id, Some(override_cid.clone()));
        assert!(box_impl.set_live_for_test(live));
        assert_eq!(box_impl.container_id(), override_cid.as_str());

        // 2. Running reattach restores container_id_override from persisted BoxState.container_id.
        let builder = crate::litebox::init::BoxBuilder::new(
            Arc::clone(&box_impl.runtime),
            box_impl.config.clone(),
            persisted.clone(),
            Some(Arc::clone(&box_impl.state)),
        )
        .expect("reattach builder");
        let (status, ctx) = builder.prepare_context().expect("prepare reattach context");
        assert_eq!(status, BoxStatus::Running);
        assert_eq!(ctx.app_snapshot_container_id, Some(override_cid.clone()));

        // 3. Stopped cold restart clears container_id_override and BoxState.container_id.
        drop(shim);
        let _ = std::fs::remove_file(&pid_path);
        let mut stopped_state = persisted;
        stopped_state.status = BoxStatus::Stopped;
        stopped_state.pid = None;
        let stopped_box = BoxImpl::new(
            box_impl.config.clone(),
            stopped_state.clone(),
            Arc::clone(&box_impl.runtime),
            CancellationToken::new(),
        );
        let cold_builder = crate::litebox::init::BoxBuilder::new(
            Arc::clone(&stopped_box.runtime),
            stopped_box.config.clone(),
            stopped_state,
            Some(Arc::clone(&stopped_box.state)),
        )
        .expect("cold restart builder");
        let (cold_status, cold_ctx) = cold_builder
            .prepare_context()
            .expect("prepare cold restart context");
        assert_eq!(cold_status, BoxStatus::Stopped);
        assert_eq!(cold_ctx.app_snapshot_container_id, None);

        let (cold_shim, cold_vm) = crate::vmm::controller::stand_in_shim(
            &stopped_box.layout,
            stopped_box.id(),
            VmmKind::Libkrun,
        );
        let cold_pid = cold_shim.id();
        let _cold_shim = ChildGuard(cold_shim);
        let cold_st = crate::util::process_start_time(cold_pid).unwrap();
        let _ = std::fs::remove_file(&pid_path);
        std::fs::write(&pid_path, format!("{cold_pid}\n{cold_st}\n")).unwrap();
        let mut cold_init_ctx = crate::litebox::init::InitPipelineContext::new(
            stopped_box.config.clone(),
            Arc::clone(&stopped_box.runtime),
            true,
            false,
            None,
        );
        cold_init_ctx
            .guard
            .set_box_state(Arc::clone(&stopped_box.state));
        cold_init_ctx.guard.set_vm(cold_vm);
        cold_init_ctx.guest_session = Some(GuestSession::new(boxlite_shared::BoxTransport::tcp(0)));
        cold_init_ctx.container_disk = Some(Disk::new(
            temp_dir.path().join("cold-container.qcow2"),
            DiskFormat::Qcow2,
            true,
        ));
        cold_init_ctx.app_snapshot_container_id = cold_ctx.app_snapshot_container_id;
        let cold_built = crate::litebox::init::BuiltBox::from_context(
            &mut cold_init_ctx,
            BoxStatus::Stopped,
            BoxMetricsStorage::new(),
            true,
        )
        .expect("build cold restart BuiltBox");
        let (cold_live, _, _) = stopped_box
            .commit_built_box(cold_built, false, false)
            .await
            .expect("commit cold restart");
        assert_eq!(stopped_box.state.read().container_id, None);
        let (_, persisted_after_cold) = stopped_box
            .runtime
            .box_manager
            .box_by_id(stopped_box.id())
            .expect("query box")
            .expect("box row exists");
        assert_eq!(persisted_after_cold.container_id, None);
        assert!(stopped_box.set_live_for_test(cold_live));
        assert_eq!(stopped_box.container_id(), original_cid.as_str());
        drop(temp_dir);
    }

    #[tokio::test]
    async fn commit_built_box_post_save_rollback_preserves_image_digest_for_disk_reuse() {
        let temp_dir = tempfile::tempdir_in("/tmp").expect("create temp dir");
        let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: temp_dir.path().join("home"),
            image_registries: vec![],
            ..Default::default()
        })
        .expect("create test runtime");

        let id = crate::runtime::id::BoxIDMint::mint();
        let config = BoxConfig {
            id: id.clone(),
            name: None,
            created_at: chrono::Utc::now(),
            container: crate::litebox::config::ContainerRuntimeConfig {
                id: ContainerID::new(),
            },
            options: BoxOptions {
                rootfs: crate::runtime::options::RootfsSpec::Image("alpine:latest".into()),
                detach: false,
                ..Default::default()
            },
            engine_kind: VmmKind::Native,
            box_home: runtime.layout.boxes_dir().join(id.as_str()),
        };
        let layout = runtime
            .layout
            .box_layout(id.as_str(), false)
            .expect("box layout");
        layout.prepare().expect("prepare layout");

        let mut state = BoxState::new();
        let lock_id = runtime.lock_manager.allocate().expect("allocate lock");
        runtime
            .disk_lock_manager
            .allocate_and_retrieve(lock_id)
            .expect("allocate disk lock");
        state.set_lock_id(lock_id);
        runtime
            .box_manager
            .add_box(&config, &state)
            .expect("seed box");

        let shutdown = CancellationToken::new();
        let mut box_impl = BoxImpl::new(config.clone(), state, runtime.clone(), shutdown.clone());
        box_impl.commit_before_disarm_hook = Some(Arc::new(move || shutdown.cancel()));
        let box_impl = Arc::new(box_impl);

        let disk_path = layout.disk_path();
        std::fs::create_dir_all(disk_path.parent().unwrap()).expect("create disk parent");
        std::fs::write(&disk_path, b"persistent-cow-disk").expect("write disk");

        let pinned_image = crate::images::ResolvedImage {
            manifest_digest:
                "sha256:dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd"
                    .to_string(),
            total_layer_size: 4096,
        };
        let override_cid = ContainerID::new();
        let (shim, vm) =
            crate::vmm::controller::stand_in_shim(&box_impl.layout, &id, VmmKind::Native);
        let mut shim = ChildGuard(shim);
        let mut init_ctx = crate::litebox::init::InitPipelineContext::new(
            config.clone(),
            Arc::clone(&runtime),
            false,
            false,
            Some(pinned_image.clone()),
        );
        init_ctx.guard.set_layout(layout.clone());
        init_ctx.guard.set_box_state(Arc::clone(&box_impl.state));
        init_ctx.guard.set_vm(vm);
        init_ctx.guard.mark_preserve_unstopped_vm_on_stop_failure();
        init_ctx.guard.mark_rootfs_initialized();
        init_ctx
            .guard
            .set_resolved_image(Some(pinned_image.clone()));
        init_ctx.guest_session = Some(GuestSession::new(boxlite_shared::BoxTransport::tcp(0)));
        init_ctx.container_disk = Some(Disk::new(disk_path.clone(), DiskFormat::Qcow2, true));
        init_ctx.app_snapshot_container_id = Some(override_cid.clone());

        let built = crate::litebox::init::BuiltBox::from_context(
            &mut init_ctx,
            BoxStatus::Configured,
            BoxMetricsStorage::new(),
            true,
        )
        .expect("build BuiltBox");

        let err = box_impl
            .commit_built_box(built, false, true)
            .await
            .err()
            .expect("shutdown hook after save must roll back commit");
        assert!(matches!(err, BoxliteError::Stopped(_)), "{err:?}");
        assert_shim_rolled_back(&mut shim);

        let after = runtime
            .box_manager
            .update_box(&id)
            .expect("load rolled-back box");
        assert_eq!(after.status, BoxStatus::Failed);
        assert_eq!(after.pid, None);
        assert!(after.started_at.is_some());
        assert!(disk_path.exists());
        assert_eq!(
            after.rootfs_initialized,
            Some(true),
            "post-save rollback must keep rootfs_initialized consistent with preserved disk"
        );
        assert_eq!(
            after.resolved_image.as_ref(),
            Some(&pinned_image),
            "post-save rollback must preserve resolved_image when disk.qcow2 and started_at are kept"
        );
        assert_eq!(after.container_id.as_ref(), Some(&override_cid));

        let (_, retry_ctx) = crate::litebox::init::BoxBuilder::new(runtime, config, after, None)
            .expect("retry builder")
            .prepare_context()
            .expect("prepare retry context");
        assert!(retry_ctx.reuse_rootfs);
        assert_eq!(retry_ctx.built_from.as_ref(), Some(&pinned_image));
        assert!(retry_ctx.resolved_image.is_none());
    }

    #[tokio::test]
    async fn persisted_container_id_is_used_without_live_state_and_for_exit_record() {
        let (box_impl, _, shim, temp_dir) = commit_test_box(
            BoxStatus::Running,
            false,
            false,
            GuestSession::new(boxlite_shared::BoxTransport::tcp(0)),
        );
        let original_cid = box_impl.config.container.id.clone();
        let restored_cid = ContainerID::new();
        assert_ne!(original_cid.as_str(), restored_cid.as_str());

        let mut persisted_state = box_impl.state.read().clone();
        persisted_state.container_id = Some(restored_cid.clone());
        let recovered = BoxImpl::new(
            box_impl.config.clone(),
            persisted_state,
            Arc::clone(&box_impl.runtime),
            CancellationToken::new(),
        );
        assert!(!recovered.is_live_initialized_for_test());
        assert_eq!(recovered.container_id(), restored_cid.as_str());
        assert_eq!(recovered.effective_container_id(), restored_cid.as_str());

        // Write exit record under the restored container id (not config.container.id).
        let exit_file = recovered.layout.container_exit_file(restored_cid.as_str());
        std::fs::create_dir_all(exit_file.parent().unwrap()).unwrap();
        boxlite_shared::layout::ExitRecord { exit_code: 42 }
            .write(&exit_file)
            .unwrap();

        // Exit watcher reads the restored container id's exit file even without live state.
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        drop(tx);
        let mut watched = recovered.exit_code_from_file_when_portal_has_none(rx);
        let result = watched.recv().await.expect("exit code recovered from file");
        assert_eq!(result.exit_code, 42);

        // finish_stop also reads the restored container id's exit file without deadlocking.
        let stop_commit = recovered
            .finish_stop(StopReason::Exited {
                health_checked: false,
            })
            .expect("finish_stop succeeds");
        assert!(matches!(stop_commit, StopCommit::Settled));
        assert_eq!(recovered.state.read().exit_code, Some(42));
        assert_eq!(recovered.state.read().status, BoxStatus::Stopped);

        drop(shim);
        drop(temp_dir);
    }

    #[tokio::test]
    async fn finish_stop_clears_uncommitted_app_restore_and_prevents_disk_reuse() {
        let (box_impl, _built, shim, _temp_dir) = commit_test_box(
            BoxStatus::Paused,
            false,
            false,
            GuestSession::new(boxlite_shared::BoxTransport::tcp(0)),
        );
        let restored_cid = ContainerID::new();
        let resolved_image = crate::images::ResolvedImage {
            manifest_digest:
                "sha256:5555555555555555555555555555555555555555555555555555555555555555"
                    .to_string(),
            total_layer_size: 4096,
        };
        {
            let mut state = box_impl.state.write();
            state.status = BoxStatus::Paused;
            state.started_at = None;
            state.pending_app_restore = true;
            state.container_id = Some(restored_cid);
            state.rootfs_initialized = Some(true);
            state.resolved_image = Some(resolved_image);
            box_impl
                .runtime
                .box_manager
                .save_box(box_impl.id(), &state)
                .unwrap();
        }
        let disk_path = box_impl.layout.disk_path();
        std::fs::create_dir_all(disk_path.parent().unwrap()).unwrap();
        std::fs::write(&disk_path, b"uncommitted-template-cow").unwrap();

        let _ = box_impl
            .finish_stop(StopReason::Requested)
            .expect("finish_stop succeeds");

        let loaded = box_impl
            .runtime
            .box_manager
            .update_box(box_impl.id())
            .unwrap();
        assert_eq!(loaded.status, BoxStatus::Failed);
        assert!(!loaded.pending_app_restore);
        assert_eq!(loaded.container_id, None);
        assert_eq!(loaded.rootfs_initialized, Some(false));
        assert_eq!(loaded.resolved_image, None);
        assert!(!disk_path.exists());

        drop(shim);
        let _ = std::fs::remove_file(box_impl.layout.pid_file_path());
        let (_status, next_ctx) = crate::litebox::init::BoxBuilder::new(
            Arc::clone(&box_impl.runtime),
            box_impl.config.clone(),
            loaded,
            None,
        )
        .expect("builder")
        .prepare_context()
        .expect("prepare_context");
        assert!(!next_ctx.reuse_rootfs);
    }

    #[tokio::test]
    async fn stop_uncommitted_app_restore_configured_without_pid_refuses_unverified_shim() {
        let (box_impl, _built, shim, _temp_dir) = commit_test_box(
            BoxStatus::Configured,
            false,
            false,
            GuestSession::new(boxlite_shared::BoxTransport::tcp(0)),
        );
        let restored_cid = ContainerID::new();
        {
            let mut state = box_impl.state.write();
            state.status = BoxStatus::Configured;
            state.pid = None;
            state.started_at = None;
            state.pending_app_restore = true;
            state.container_id = Some(restored_cid);
            state.rootfs_initialized = Some(true);
            box_impl
                .runtime
                .box_manager
                .save_box(box_impl.id(), &state)
                .unwrap();
        }
        let disk_path = box_impl.layout.disk_path();
        std::fs::create_dir_all(disk_path.parent().unwrap()).unwrap();
        std::fs::write(&disk_path, b"uncommitted-template-cow").unwrap();
        // Legacy single-line PID file for a live process yields UnverifiedLive.
        let pid_path = box_impl.layout.pid_file_path();
        std::fs::write(&pid_path, format!("{}\n", shim.0.id())).unwrap();

        let err = box_impl
            .stop()
            .await
            .expect_err("stop must fail closed on UnverifiedLive pending app restore");
        assert!(
            matches!(&err, BoxliteError::InvalidState(msg) if msg.contains("without verified shim.pid identity")),
            "unexpected error: {err:?}"
        );
        assert!(disk_path.exists());
        assert!(pid_path.exists());
        let still_pending = box_impl
            .runtime
            .box_manager
            .update_box(box_impl.id())
            .unwrap();
        assert_eq!(still_pending.status, BoxStatus::Configured);
        assert_eq!(still_pending.pid, None);
        assert!(still_pending.pending_app_restore);
        assert_eq!(still_pending.rootfs_initialized, Some(true));

        // prepare_context must fail closed while pending_app_restore is set,
        // both with an unverified shim.pid and after shim.pid is removed.
        let start_err = crate::litebox::init::BoxBuilder::new(
            Arc::clone(&box_impl.runtime),
            box_impl.config.clone(),
            still_pending.clone(),
            None,
        )
        .expect("builder")
        .prepare_context()
        .err()
        .expect("prepare_context must reject unresolved pending app restore");
        assert!(
            matches!(&start_err, BoxliteError::InvalidState(msg) if msg.contains("unresolved app snapshot restore")),
            "unexpected error: {start_err:?}"
        );

        drop(shim);
        let _ = std::fs::remove_file(&pid_path);
        let start_err_no_pid = crate::litebox::init::BoxBuilder::new(
            Arc::clone(&box_impl.runtime),
            box_impl.config.clone(),
            still_pending,
            None,
        )
        .expect("builder")
        .prepare_context()
        .err()
        .expect("prepare_context must still reject pending app restore without shim.pid");
        assert!(
            matches!(&start_err_no_pid, BoxliteError::InvalidState(msg) if msg.contains("unresolved app snapshot restore")),
            "unexpected error: {start_err_no_pid:?}"
        );

        // Once the shim is confirmed gone, stop() settles to Failed and cleans up.
        box_impl.stop().await.expect("stop after shim exit");
        let settled = box_impl
            .runtime
            .box_manager
            .update_box(box_impl.id())
            .unwrap();
        assert_eq!(settled.status, BoxStatus::Failed);
        assert!(!settled.pending_app_restore);
        assert_eq!(settled.rootfs_initialized, Some(false));
        assert!(!disk_path.exists());
    }

    #[tokio::test]
    async fn stop_twice_on_uncommitted_app_restore_stays_failed_and_prevents_disk_reuse() {
        let (box_impl, _built, shim, _temp_dir) = commit_test_box(
            BoxStatus::Paused,
            false,
            false,
            GuestSession::new(boxlite_shared::BoxTransport::tcp(0)),
        );
        let restored_cid = ContainerID::new();
        let resolved_image = crate::images::ResolvedImage {
            manifest_digest:
                "sha256:6666666666666666666666666666666666666666666666666666666666666666"
                    .to_string(),
            total_layer_size: 4096,
        };
        {
            let mut state = box_impl.state.write();
            state.status = BoxStatus::Paused;
            state.pid = None;
            state.started_at = None;
            state.pending_app_restore = true;
            state.container_id = Some(restored_cid);
            state.rootfs_initialized = Some(true);
            state.resolved_image = Some(resolved_image);
            box_impl
                .runtime
                .box_manager
                .save_box(box_impl.id(), &state)
                .unwrap();
        }
        let disk_path = box_impl.layout.disk_path();
        std::fs::create_dir_all(disk_path.parent().unwrap()).unwrap();
        std::fs::write(&disk_path, b"uncommitted-template-cow").unwrap();
        drop(shim);
        let _ = std::fs::remove_file(box_impl.layout.pid_file_path());

        box_impl.stop().await.expect("first stop succeeds");
        box_impl.stop().await.expect("second stop stays idempotent");

        let loaded = box_impl
            .runtime
            .box_manager
            .update_box(box_impl.id())
            .unwrap();
        assert_eq!(loaded.status, BoxStatus::Failed);
        assert!(!loaded.pending_app_restore);
        assert_eq!(loaded.container_id, None);
        assert_eq!(loaded.rootfs_initialized, Some(false));
        assert_eq!(loaded.resolved_image, None);
        assert!(!disk_path.exists());

        let (_status, next_ctx) = crate::litebox::init::BoxBuilder::new(
            Arc::clone(&box_impl.runtime),
            box_impl.config.clone(),
            loaded,
            None,
        )
        .expect("builder")
        .prepare_context_for_test()
        .expect("prepare_context");
        assert!(!next_ctx.reuse_rootfs);
    }

    #[tokio::test]
    async fn stop_on_failed_cold_boot_with_initialized_rootfs_transitions_to_stopped() {
        let resolved_image = crate::images::ResolvedImage {
            manifest_digest:
                "sha256:7777777777777777777777777777777777777777777777777777777777777777"
                    .to_string(),
            total_layer_size: 4096,
        };
        for expected_image in [Some(resolved_image), None] {
            let (box_impl, built, shim, _temp_dir) = commit_test_box(
                BoxStatus::Failed,
                false,
                false,
                GuestSession::new(boxlite_shared::BoxTransport::tcp(0)),
            );
            let _ = built.disarm_into_live_state();
            {
                let mut state = box_impl.state.write();
                state.status = BoxStatus::Failed;
                state.pid = None;
                state.started_at = None;
                state.pending_app_restore = false;
                state.pending_memory_restore = false;
                state.rootfs_initialized = Some(true);
                state.resolved_image = expected_image.clone();
                state.error_reason = Some("startup cancelled".to_string());
                box_impl
                    .runtime
                    .box_manager
                    .save_box(box_impl.id(), &state)
                    .unwrap();
            }
            let disk_path = box_impl.layout.disk_path();
            std::fs::create_dir_all(disk_path.parent().unwrap()).unwrap();
            std::fs::write(&disk_path, b"initialized-cold-boot-disk").unwrap();
            drop(shim);
            let _ = std::fs::remove_file(box_impl.layout.pid_file_path());

            box_impl.stop().await.expect("stop succeeds");

            let loaded = box_impl
                .runtime
                .box_manager
                .update_box(box_impl.id())
                .unwrap();
            assert_eq!(loaded.status, BoxStatus::Stopped);
            assert_eq!(loaded.pid, None);
            assert_eq!(loaded.rootfs_initialized, Some(true));
            assert_eq!(loaded.resolved_image, expected_image);
            assert!(disk_path.exists());

            let (_status, mut next_ctx) = crate::litebox::init::BoxBuilder::new(
                Arc::clone(&box_impl.runtime),
                box_impl.config.clone(),
                loaded,
                None,
            )
            .expect("builder")
            .prepare_context_for_test()
            .expect("prepare_context");
            next_ctx.guard.disarm();
            assert!(next_ctx.reuse_rootfs);
        }
    }

    #[tokio::test]
    async fn stop_on_failed_box_without_disk_stays_failed_and_disables_reuse() {
        let resolved_image = crate::images::ResolvedImage {
            manifest_digest:
                "sha256:8888888888888888888888888888888888888888888888888888888888888888"
                    .to_string(),
            total_layer_size: 4096,
        };
        let cases = [
            (Some(true), Some(resolved_image.clone())),
            (Some(true), None),
            (Some(false), Some(resolved_image)),
            (None, None),
        ];
        for (rootfs_initialized, expected_image) in cases {
            let (box_impl, built, shim, _temp_dir) = commit_test_box(
                BoxStatus::Failed,
                false,
                false,
                GuestSession::new(boxlite_shared::BoxTransport::tcp(0)),
            );
            let _ = built.disarm_into_live_state();
            {
                let mut state = box_impl.state.write();
                state.status = BoxStatus::Failed;
                state.pid = None;
                state.started_at = None;
                state.pending_app_restore = false;
                state.pending_memory_restore = false;
                state.rootfs_initialized = rootfs_initialized;
                state.resolved_image = expected_image.clone();
                state.error_reason = Some("startup failed without disk".to_string());
                box_impl
                    .runtime
                    .box_manager
                    .save_box(box_impl.id(), &state)
                    .unwrap();
            }
            let disk_path = box_impl.layout.disk_path();
            assert!(!disk_path.exists());
            drop(shim);
            let _ = std::fs::remove_file(box_impl.layout.pid_file_path());

            box_impl.stop().await.expect("stop succeeds");

            let loaded = box_impl
                .runtime
                .box_manager
                .update_box(box_impl.id())
                .unwrap();
            assert_eq!(
                loaded.status,
                BoxStatus::Failed,
                "case rootfs_initialized={rootfs_initialized:?} image={expected_image:?}"
            );
            assert_eq!(loaded.pid, None);

            let (_status, mut next_ctx) = crate::litebox::init::BoxBuilder::new(
                Arc::clone(&box_impl.runtime),
                box_impl.config.clone(),
                loaded,
                None,
            )
            .expect("builder")
            .prepare_context_for_test()
            .expect("prepare_context");
            next_ctx.guard.disarm();
            assert!(!next_ctx.reuse_rootfs);
        }
    }

    // Regression test for the silent-orphan bug in stop().
    //
    // Invariant: when stop() is called on a box whose self.live is None (the
    // recovered-box path — process started by a prior runtime instance, live
    // state never re-initialized in this one), the shim process recorded in
    // state.pid must be terminated. Otherwise the box transitions to Stopped
    // while the process keeps running and the runtime loses track of it.
    #[tokio::test]
    async fn test_stop_recovered_box_kills_orphan_process() {
        assert_recovered_stop_kills_process(false).await;
    }

    #[tokio::test]
    async fn test_stop_recovered_legacy_secret_kills_orphan_process() {
        assert_recovered_stop_kills_process(true).await;
    }

    async fn assert_recovered_stop_kills_process(legacy_secret: bool) {
        let temp_dir = TempDir::new_in("/tmp").expect("create temp dir");
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: temp_dir.path().to_path_buf(),
            image_registries: vec![],
            ..Default::default()
        })
        .expect("create runtime");

        // Plain sleep — identity is established by the start-time
        // fingerprint we write into shim.pid below.
        let child = ChildGuard(
            std::process::Command::new("sleep")
                .arg("300")
                .spawn()
                .expect("spawn stand-in process"),
        );
        let pid = child.0.id();

        let id = BoxIDMint::mint();
        let box_home = runtime.layout.boxes_dir().join(id.as_str());
        let config = BoxConfig {
            id: id.clone(),
            name: None,
            created_at: Utc::now(),
            container: ContainerRuntimeConfig {
                id: ContainerID::new(),
            },
            options: BoxOptions {
                rootfs: RootfsSpec::Image("alpine:latest".into()),
                secrets: if legacy_secret {
                    vec![serde_json::from_str(r#"{"name":"x","value":"token","hosts":["api.test.com"],"placeholder":"dummy"}"#).unwrap()]
                } else {
                    vec![]
                },
                detach: false,
                auto_delete: Some(0),
                ..Default::default()
            },
            engine_kind: VmmKind::Libkrun,
            box_home: box_home.clone(),
        };

        let mut state = BoxState::new();
        state.status = BoxStatus::Running;
        state.pid = Some(pid);
        let lock_id = runtime.lock_manager.allocate().expect("allocate lock");
        runtime
            .disk_lock_manager
            .allocate_and_retrieve(lock_id)
            .unwrap();
        state.set_lock_id(lock_id);

        std::fs::create_dir_all(&box_home).expect("create box dir");
        let st = crate::util::process_start_time(pid).expect("OS reports start_time");
        let layout = runtime
            .layout
            .box_layout(config.id.as_str(), false)
            .expect("box_layout is infallible");
        let pid_file = layout.pid_file_path();
        std::fs::write(&pid_file, format!("{pid}\n{st}\n")).expect("write pid file");

        runtime
            .box_manager
            .add_box(&config, &state)
            .expect("add box to manager");

        // runtime.get returns a fresh LiteBox — its inner BoxImpl has self.live = OnceCell::new().
        // This is the precondition that exercises the recovered-box branch in stop().
        let litebox = runtime
            .get(config.id.as_str())
            .await
            .expect("get box")
            .expect("box exists");

        litebox.stop().await.expect("stop should succeed");

        // Give SIGKILL a moment to land.
        tokio::time::sleep(Duration::from_millis(200)).await;

        assert!(
            !is_process_alive(pid),
            "stop() must kill the recovered shim process when self.live is None"
        );

        if legacy_secret {
            let fresh = runtime.get(id.as_str()).await.unwrap().unwrap();
            let error = fresh.start().await.unwrap_err().to_string();
            assert!(error.contains("recreate the box with headers"), "{error}");
        }

        // ChildGuard's Drop reaps the (now-dead) child.
        drop(child);
    }

    /// Set up a Running box backed by a live stand-in process (the fake shim),
    /// with the exit record the guest would have written. `runtime.get()` on it
    /// arms a `BoxWatcher` on the stand-in — exactly the adopt path. Returns the
    /// child (keep it alive), the box id, and the shim pid.
    fn running_box_with_standin(
        runtime: &SharedRuntimeImpl,
        removes_on_stop: bool,
        exit_code: i32,
        ports: Vec<PortSpec>,
    ) -> (ChildGuard, BoxID, u32) {
        let child = ChildGuard(
            std::process::Command::new("sleep")
                .arg("300")
                .spawn()
                .expect("spawn stand-in process"),
        );
        register_running_standin(runtime, removes_on_stop, exit_code, ports, child)
    }

    fn register_running_standin(
        runtime: &SharedRuntimeImpl,
        removes_on_stop: bool,
        exit_code: i32,
        ports: Vec<PortSpec>,
        child: ChildGuard,
    ) -> (ChildGuard, BoxID, u32) {
        let pid = child.0.id();

        let id = BoxIDMint::mint();
        let box_home = runtime.layout.boxes_dir().join(id.as_str());
        let config = BoxConfig {
            id: id.clone(),
            name: None,
            created_at: Utc::now(),
            container: ContainerRuntimeConfig {
                id: ContainerID::new(),
            },
            options: BoxOptions {
                rootfs: RootfsSpec::Image("alpine:latest".into()),
                detach: false,
                auto_delete: Some(u32::from(removes_on_stop)),
                ports,
                ..Default::default()
            },
            engine_kind: VmmKind::Libkrun,
            box_home: box_home.clone(),
        };

        let mut state = BoxState::new();
        state.status = BoxStatus::Running;
        state.pid = Some(pid);
        let lock_id = runtime.lock_manager.allocate().expect("allocate lock");
        runtime
            .disk_lock_manager
            .allocate_and_retrieve(lock_id)
            .unwrap();
        state.set_lock_id(lock_id);

        std::fs::create_dir_all(&box_home).expect("create box dir");
        let st = crate::util::process_start_time(pid).expect("OS reports start_time");
        let layout = runtime
            .layout
            .box_layout(config.id.as_str(), false)
            .expect("box_layout is infallible");
        let lifecycle = ShimPidRecord::with_runtime_port_control(PidRecord {
            pid,
            start_time: Some(st),
        });
        PidFileWriter::at(&layout.pid_file_path())
            .expect("create PID writer")
            .write_shim(&lifecycle)
            .expect("write shim PID record");

        // The exit record the guest writes on its way down — what on_shim_exit
        // reads for the code.
        let exit_file = layout.container_exit_file(config.container.id.as_str());
        if let Some(parent) = exit_file.parent() {
            std::fs::create_dir_all(parent).expect("create exit-file dir");
        }
        boxlite_shared::layout::ExitRecord { exit_code }
            .write(&exit_file)
            .expect("write exit record");

        runtime
            .box_manager
            .add_box(&config, &state)
            .expect("add box to manager");

        (child, id, pid)
    }

    /// Poll `get_info` until the predicate holds or the deadline passes.
    async fn wait_for_box<F>(runtime: &SharedRuntimeImpl, id: &str, done: F) -> Option<BoxInfo>
    where
        F: Fn(&Option<BoxInfo>) -> bool,
    {
        for _ in 0..40 {
            let info = runtime.get_info(id).await.expect("query box");
            if done(&info) {
                return info;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        runtime.get_info(id).await.expect("query box")
    }

    #[tokio::test]
    async fn get_info_without_live_state_does_not_touch_running_shim() {
        let temp_dir = TempDir::new_in("/tmp").expect("create temp dir");
        let mut runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: temp_dir.path().to_path_buf(),
            image_registries: vec![],
            ..Default::default()
        })
        .expect("create runtime");
        Arc::get_mut(&mut runtime)
            .expect("new runtime has one owner")
            .network_factory = Arc::new(MetadataReadTrapFactory);
        let requested = PortSpec {
            host_port: None,
            guest_port: 3000,
            protocol: PortProtocol::Tcp,
            host_ip: Some("127.0.0.1".to_string()),
        };
        let (child, id, pid) = running_box_with_standin(&runtime, false, 0, vec![requested]);
        let layout = runtime
            .layout
            .box_layout(id.as_str(), false)
            .expect("box layout");
        assert!(
            !crate::net::gvproxy::control_socket_path(&layout.net_backend_socket_path()).exists(),
            "missing control socket is the reconciliation failure under test"
        );

        let litebox = runtime
            .get(id.as_str())
            .await
            .expect("get box")
            .expect("box exists");
        let info = runtime
            .get_info(id.as_str())
            .await
            .expect("query box")
            .expect("box remains registered");
        assert!(
            published_ports(&info).is_none(),
            "a handle that has not attached must leave live bindings unresolved"
        );
        assert!(
            is_process_alive(pid),
            "a metadata read must not touch an already-running shim"
        );
        assert_eq!(info.status, BoxStatus::Running);
        assert_eq!(info.pid, Some(pid));
        drop(litebox);
        drop(child);
    }

    #[tokio::test]
    async fn info_reports_live_ports_for_the_current_shim_only() {
        let temp_dir = TempDir::new_in("/tmp").expect("create temp dir");
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: temp_dir.path().to_path_buf(),
            image_registries: vec![],
            ..Default::default()
        })
        .expect("create runtime");
        let requested = PortSpec {
            host_port: None,
            guest_port: 3000,
            protocol: PortProtocol::Tcp,
            host_ip: Some("127.0.0.1".to_string()),
        };
        let resolved = PublishedPort {
            guest_port: requested.guest_port,
            host_ip: requested.host_ip.clone().unwrap(),
            host_port: 49152,
            protocol: requested.protocol,
        };
        let (mut child, id, pid) = running_box_with_standin(&runtime, false, 0, vec![requested]);
        let (config, state) = runtime
            .box_manager
            .box_by_id(&id)
            .expect("load box")
            .expect("box exists");
        let box_impl = BoxImpl::new(
            config,
            state,
            runtime.clone(),
            runtime.shutdown_token.child_token(),
        );
        let before_reattach = box_impl.info();
        assert!(published_ports(&before_reattach).is_none());

        let live = LiveState::new(
            crate::vmm::controller::attach_stand_in_shim(
                &child.0,
                &box_impl.layout,
                box_impl.id(),
                VmmKind::Libkrun,
            ),
            GuestSession::new(BoxTransport::tcp(0)),
            None,
            Some(crate::litebox::ports::LivePublishedPorts::new(
                crate::util::PidFileReader::at(box_impl.layout.pid_file_path())
                    .verified_shim()
                    .expect("verified stand-in lifecycle")
                    .identity(),
                vec![resolved.clone()],
            )),
            BoxMetricsStorage::new(),
            Disk::new(
                temp_dir.path().join("container.qcow2"),
                DiskFormat::Qcow2,
                true,
            ),
            None,
            #[cfg(target_os = "linux")]
            None,
        );
        assert!(box_impl.live.set(live).is_ok());

        let info = box_impl.info();
        assert_eq!(published_ports(&info), Some([resolved.clone()].as_slice()));

        assert!(crate::util::kill_process(pid));
        child.0.wait().expect("reap stopped stand-in");
        let dead_lifecycle = box_impl.info();
        assert!(
            published_ports(&dead_lifecycle).is_none(),
            "live bindings must not outlive their shim lifecycle"
        );

        {
            let mut state = box_impl.state.write();
            state.status = BoxStatus::Stopped;
            state.pid = None;
        }
        let stopped = box_impl.info();
        assert!(
            published_ports(&stopped).is_some_and(<[PublishedPort]>::is_empty),
            "a stopped box with no live shim has no published ports"
        );

        drop(child);
    }

    /// Short-lived handles share one exit watcher even when the facade is recreated.
    #[tokio::test]
    async fn box_watcher_survives_handle_churn_and_records_shim_exit() {
        let temp_dir = TempDir::new_in("/tmp").expect("create temp dir");
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: temp_dir.path().to_path_buf(),
            image_registries: vec![],
            ..Default::default()
        })
        .expect("create runtime");

        let (mut child, id, pid) = running_box_with_standin(&runtime, false, 7, Vec::new());

        let baseline = runtime.watchers.live_tasks();
        for _ in 0..8 {
            drop(runtime.get(id.as_str()).await.unwrap().unwrap());
        }
        assert_eq!(
            runtime.watchers.live_tasks() - baseline,
            1,
            "repeated handle handouts for the same live shim must share one task"
        );

        // The watcher observes the dead shim and records its exit.
        assert!(crate::util::kill_process(pid), "kill the stand-in shim");

        let info = wait_for_box(&runtime, id.as_str(), |i| {
            i.as_ref().is_some_and(|i| i.status != BoxStatus::Running)
        })
        .await
        .expect("box still present");

        assert_eq!(
            info.status,
            BoxStatus::Stopped,
            "the watcher must stop the box when its shim dies"
        );
        assert_eq!(
            info.exit_code,
            Some(7),
            "and deliver the exit code the guest recorded, not invent one"
        );

        // The DB row becomes visible before the observer releases admission.
        let locker = runtime.box_locker(&id).unwrap().unwrap();
        let _admission = LockGuard::new_async(locker.as_ref()).await;
        let error = child
            .0
            .try_wait()
            .expect_err("natural exit must reap the child");
        assert_eq!(error.raw_os_error(), Some(libc::ECHILD));
    }

    /// A remove-on-stop box is cleaned up by the watcher after its shim dies —
    /// the "other death" tail that used to depend on someone calling `stop()`.
    #[tokio::test]
    async fn box_watcher_removes_the_box_after_its_shim_dies() {
        let temp_dir = TempDir::new_in("/tmp").expect("create temp dir");
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: temp_dir.path().to_path_buf(),
            image_registries: vec![],
            ..Default::default()
        })
        .expect("create runtime");

        let (child, id, pid) = running_box_with_standin(&runtime, true, 0, Vec::new());

        let litebox = runtime
            .get(id.as_str())
            .await
            .expect("get box")
            .expect("box exists");

        assert!(crate::util::kill_process(pid), "kill the stand-in shim");

        let gone = wait_for_box(&runtime, id.as_str(), |i| i.is_none()).await;
        assert!(
            gone.is_none(),
            "a remove-on-stop box must be gone after its shim dies, found {gone:?}"
        );

        drop((litebox, child));
    }

    fn with_save_box_failure<T>(bx: &BoxImpl, f: impl FnOnce() -> T) -> T {
        let conn =
            rusqlite::Connection::open(bx.runtime.layout.db_dir().join("boxlite.db")).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_box_state_update BEFORE UPDATE ON box_state \
             BEGIN SELECT RAISE(ABORT, 'injected save failure'); END;",
        )
        .unwrap();
        let result = f();
        conn.execute_batch("DROP TRIGGER fail_box_state_update;")
            .unwrap();
        result
    }

    #[tokio::test]
    async fn fence_box_paused_does_not_mutate_memory_when_db_save_fails() {
        let gate = Arc::new(StartGate::default());
        let fixture = running_box_for_start_test(gate).await;
        let bx = &fixture.box_impl;
        let before = bx.state.read().clone();
        let db_before = bx.runtime.box_manager.update_box(bx.id()).unwrap();

        let fence_persisted =
            with_save_box_failure(bx, || fence_box_paused(bx.id(), &bx.state, &bx.runtime));
        assert!(!fence_persisted);

        let after = bx.state.read().clone();
        assert_eq!(after.status, before.status);
        assert_eq!(after.pid, before.pid);
        assert_eq!(after.started_at, before.started_at);
        let db_after = bx.runtime.box_manager.update_box(bx.id()).unwrap();
        assert_eq!(db_after.status, db_before.status);
        assert_eq!(db_after.pid, db_before.pid);
        assert_eq!(db_after.started_at, db_before.started_at);

        let unpersisted_err = paused_fence_error(
            BoxliteError::Engine("resume failed".into()),
            bx.id(),
            fence_persisted,
        );
        let unpersisted_msg = unpersisted_err.to_string();
        assert!(!unpersisted_msg.contains("remains fenced as paused"));
        assert!(unpersisted_msg.contains("persisting paused state"));
        assert!(unpersisted_msg.contains("also failed"));

        let persisted_err =
            paused_fence_error(BoxliteError::Engine("resume failed".into()), bx.id(), true);
        let persisted_msg = persisted_err.to_string();
        assert!(persisted_msg.contains("remains fenced as paused"));
    }

    #[tokio::test]
    async fn guarded_app_snapshot_capture_fences_paused_on_cancel_and_blocks_stop() {
        let gate = Arc::new(StartGate::default());
        let fixture = running_box_for_start_test(gate).await;
        let bx = Arc::clone(&fixture.box_impl);

        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let started_bg = Arc::clone(&started);
        let release_bg = Arc::clone(&release);

        let op_guard = bx.enter_operation().await.expect("acquire op guard");
        let mut capture_fut = Box::pin(bx.run_guarded_app_snapshot_capture(
            op_guard,
            move |_box_id| async move {
                started_bg.notify_one();
                release_bg.notified().await;
                Err::<(), _>(
                    crate::litebox::app_snapshot_capture::AppSnapshotCaptureError::ResumeFailed(
                        BoxliteError::Engine("resume failed".into()),
                    ),
                )
            },
        ));

        // Drive spawn, wait until capture task is running, then cancel caller future.
        let waker = futures::task::noop_waker();
        let mut cx = std::task::Context::from_waker(&waker);
        assert!(matches!(
            capture_fut.as_mut().poll(&mut cx),
            std::task::Poll::Pending
        ));
        started.notified().await;
        drop(capture_fut);

        // Concurrent stop()/lifecycle operation must stay blocked on op_guard.
        let bx_waiter = Arc::clone(&bx);
        let mut waiter = tokio::spawn(async move {
            let _guard = bx_waiter
                .enter_operation()
                .await
                .expect("waiter acquires op");
            (
                bx_waiter.state.read().status,
                bx_waiter
                    .runtime
                    .box_manager
                    .update_box(bx_waiter.id())
                    .unwrap()
                    .status,
            )
        });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), &mut waiter)
                .await
                .is_err(),
            "concurrent lifecycle operation must wait until capture finishes fencing"
        );

        release.notify_one();
        let (mem_status, db_status) =
            tokio::time::timeout(std::time::Duration::from_secs(5), waiter)
                .await
                .expect("waiter unblocks after capture exits")
                .expect("waiter task ok");
        assert_eq!(mem_status, BoxStatus::Paused);
        assert_eq!(db_status, BoxStatus::Paused);
    }
}

#[cfg(test)]
#[path = "box_impl/tests/bootstrap_shutdown.rs"]
mod bootstrap_shutdown_tests;

#[cfg(test)]
#[path = "ssh_tests.rs"]
mod ssh_tests;

#[cfg(test)]
#[path = "box_impl/tests/metrics.rs"]
mod metrics_tests;

#[cfg(test)]
#[path = "tests/checkpoint_box_impl.rs"]
mod checkpoint_box_impl_tests;

#[cfg(test)]
#[path = "tests/checkpoint_restore_commit.rs"]
mod checkpoint_restore_commit_tests;
