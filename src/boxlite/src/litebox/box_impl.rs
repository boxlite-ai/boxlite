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
use crate::lock::{LockGuard, Locker};
use crate::metrics::{BoxMetrics, BoxMetricsStorage};
use crate::net::NetworkBackend;
use crate::portal::GuestSession;
use crate::runtime::layout::BoxFilesystemLayout;
use crate::runtime::rt_impl::SharedRuntimeImpl;
use crate::runtime::types::BoxStatus;
use crate::vmm::controller::SharedVmmHandler;
#[cfg(test)]
use crate::vmm::controller::VmmHandler;
use crate::{BoxID, BoxInfo};

#[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
pub(super) mod mounts;
mod operations;
pub(crate) mod outbound;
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

// ============================================================================
// LIVE STATE
// ============================================================================

/// Live state - lazily initialized when VM is started.
///
/// Contains all resources related to a running VM instance.
/// Separated from BoxImpl to allow operations like `info()` without initializing LiveState.
pub(crate) struct LiveState {
    // VM process control
    handler: SharedVmmHandler,
    pub(super) guest_session: GuestSession,

    /// Host-side network control backend (gvproxy ServicesMux client), owned
    /// beside `guest_session`. `None` when the box was created network-disabled.
    /// Read via [`BoxImpl::network`]; the first caller lands with the outer
    /// (SDK/CLI) layer — held now so the box owns the abstraction from birth.
    #[allow(dead_code)]
    network: Option<Arc<dyn NetworkBackend>>,

    /// Port bindings confirmed while constructing this live VM. Retaining them
    /// here lets `info()` report the current lifecycle without backend I/O.
    published_ports: Option<crate::litebox::ports::LivePublishedPorts>,

    // Metrics
    metrics: BoxMetricsStorage,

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

    /// Active warm-VM carrier directory when this box was started from a warm VM.
    /// Taken and archived into `boxes/{box_id}` on stop/exit.
    pub(crate) carrier: parking_lot::Mutex<Option<crate::runtime::carrier::VmCarrier>>,
}

impl LiveState {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        handler: SharedVmmHandler,
        guest_session: GuestSession,
        network: Option<Box<dyn NetworkBackend>>,
        published_ports: Option<crate::litebox::ports::LivePublishedPorts>,
        metrics: BoxMetricsStorage,
        container_rootfs_disk: Disk,
        guest_rootfs_disk: Option<Disk>,
        #[cfg(target_os = "linux")] bind_mount: Option<BindMountHandle>,
    ) -> Self {
        Self {
            handler,
            guest_session,
            network: network.map(Arc::from),
            published_ports,
            metrics,
            _container_rootfs_disk: container_rootfs_disk,
            guest_rootfs_disk,
            #[cfg(target_os = "linux")]
            bind_mount,
            agent_installs: tokio::sync::Mutex::new(()),
            agents_mounted: OnceCell::new(),
            carrier: parking_lot::Mutex::new(None),
        }
    }

    pub(crate) fn with_carrier(self, carrier: Option<crate::runtime::carrier::VmCarrier>) -> Self {
        *self.carrier.lock() = carrier;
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

    /// Event listeners (from runtime options).
    pub(crate) event_listeners: Vec<Arc<dyn EventListener>>,

    // --- Lazily initialized ---
    live: OnceCell<LiveState>,

    /// Single-flights Container.Start across implicit and explicit callers.
    /// Bootstrap and reattach pre-set the cell when init is already running.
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
    outbound_before_persist: Option<Arc<tokio::sync::Notify>>,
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
        Self {
            config,
            state: Arc::new(RwLock::new(state)),
            runtime,
            layout,
            shutdown_token,
            exec_shutdown_token,
            auto_removed: AtomicBool::new(false),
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
        self.config.container.id.as_str()
    }

    /// Layout where the live VM's runtime files (pid, sockets, disk, logs) live.
    /// Checks `LiveState.carrier` first, then falls back to an on-disk `.claimed_by`
    /// carrier (covering fresh handles created after the original handle was dropped),
    /// and finally falls back to `self.layout`.
    pub(crate) fn active_layout(&self) -> BoxFilesystemLayout {
        self.live
            .get()
            .and_then(|live| live.carrier.lock().as_ref().map(|c| c.layout().clone()))
            .or_else(|| {
                self.runtime
                    .find_claimed_carrier(&self.config.id)
                    .map(|(_, layout)| layout)
            })
            .unwrap_or_else(|| self.layout.clone())
    }

    /// VM/cgroup/socket namespace ID for the currently running shim.
    /// Checks `LiveState.carrier` first, then falls back to an on-disk `.claimed_by`
    /// carrier, and finally falls back to `self.config.id`.
    pub(crate) fn active_vm_id(&self) -> BoxID {
        self.live
            .get()
            .and_then(|live| live.carrier.lock().as_ref().map(|c| c.vm_id().clone()))
            .or_else(|| {
                self.runtime
                    .find_claimed_carrier(&self.config.id)
                    .map(|(vm_id, _)| vm_id)
            })
            .unwrap_or_else(|| self.config.id.clone())
    }

    /// Take the active carrier out of `LiveState` (used by force-remove teardown).
    pub(crate) fn take_carrier(&self) -> Option<crate::runtime::carrier::VmCarrier> {
        self.live.get().and_then(|live| live.carrier.lock().take())
    }

    /// Archive the active carrier into `self.layout` after the shim has stopped.
    /// Restores the carrier on archival error so retries or crash recovery can complete it.
    /// Falls back to on-disk `.claimed_by` when `LiveState` is absent (e.g. watcher epoch
    /// or fresh handle after the original `LiteBox` handle was dropped).
    pub(super) fn archive_carrier_if_any(&self) -> BoxliteResult<()> {
        let preserve_payload = !self.config.options.removes_on_stop();
        if let Some(live) = self.live.get() {
            let carrier = live.carrier.lock().take();
            if let Some(carrier) = carrier {
                if let Err(err) =
                    carrier.archive_to_box(&self.layout, self.container_id(), preserve_payload)
                {
                    *live.carrier.lock() = Some(carrier);
                    return Err(err);
                }
                return Ok(());
            }
        }
        if let Some((vm_id, carrier_layout)) = self.runtime.find_claimed_carrier(&self.config.id) {
            let carrier = crate::runtime::carrier::VmCarrier::new(vm_id, carrier_layout);
            carrier.archive_to_box(&self.layout, self.container_id(), preserve_payload)?;
        }
        Ok(())
    }

    /// Metadata for this box. Local reads are synchronous: everything comes
    /// from persisted state plus the bindings this handle itself published.
    pub(crate) fn info(&self) -> BoxInfo {
        let state = self.state.read();
        let mut info = BoxInfo::new(&self.config, &state);
        // Bindings are only reportable while the shim that owns their listeners
        // is still the live one — a recycled PID must not inherit them.
        if state.status.is_active()
            && let Some(lifecycle) =
                crate::util::PidFileReader::at(self.active_layout().pid_file_path())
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

    /// Start the box (initialize VM).
    ///
    /// For Configured boxes: full pipeline (filesystem, rootfs, spawn, connect, init)
    /// For Stopped boxes: restart pipeline (reuse rootfs, spawn, connect, init)
    ///
    /// A Running VM may still have an unstarted container; this starts its main command once.
    pub(crate) async fn start(&self) -> BoxliteResult<()> {
        let t0 = Instant::now();
        match self.with_operation(self.start_inner(t0)).await {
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
                Err(BoxliteError::Stopped(
                    "Handle invalidated after stop(). Use runtime.get() to get a new handle."
                        .into(),
                ))
            }
            Err(error) => Err(error),
        }
    }

    /// Returns true if this call started init as part of Bootstrap.
    async fn start_inner(&self, t0: Instant) -> BoxliteResult<bool> {
        // Check if already shutdown (via stop() or runtime shutdown)
        if self.shutdown_token.is_cancelled() {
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
            return Err(BoxliteError::InvalidState(format!(
                "Cannot start box in {} state",
                status
            )));
        }

        // A fresh default-command boot can start init inside Bootstrap. User
        // commands and containers already created by attach use Container.Start.
        let (live, started_here) = self.ensure_booted_with_start_locked(true).await?;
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
        let status = self.state.read().status;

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
        if self.has_user_main_command() {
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

        let mut exec_interface = live.guest_session.execution().await?;
        let result = exec_interface
            .exec(command, self.exec_shutdown_token.clone())
            .await;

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
        let exit_file = self
            .active_layout()
            .container_exit_file(self.container_id());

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
        self.live
            .get_or_try_init(|| async {
                let (live, _) = self.init_live_state(false, false).await?;
                Ok(live)
            })
            .await
    }

    /// Caller holds lifecycle admission. Reattach to a running VM if needed, never boot one.
    pub(super) async fn capture_memory_checkpoint(
        &self,
        dest_dir: &std::path::Path,
    ) -> BoxliteResult<()> {
        let live = self.existing_live_state_locked().await?;
        let handler = live
            .handler
            .lock()
            .map_err(|e| BoxliteError::Internal(format!("handler lock poisoned: {e}")))?;
        handler.capture_memory_checkpoint(dest_dir)
    }

    pub(crate) async fn metrics(&self) -> BoxliteResult<BoxMetrics> {
        // Check if box is stopped before proceeding (via stop() or runtime shutdown)
        if self.shutdown_token.is_cancelled() {
            return Err(BoxliteError::Stopped(
                "Handle invalidated after stop(). Use runtime.get() to get a new handle.".into(),
            ));
        }
        self.ensure_usable_without_rerunning_main("metrics")?;

        let live = self.live_state().await?;
        let handler = live
            .handler
            .lock()
            .map_err(|e| BoxliteError::Internal(format!("handler lock poisoned: {}", e)))?;
        let raw = handler.metrics()?;

        Ok(BoxMetrics::from_storage(
            &live.metrics,
            raw.cpu_percent,
            raw.memory_bytes,
            None,
            None,
            None,
            None,
        ))
    }

    pub(crate) async fn stop(&self) -> BoxliteResult<()> {
        match self.with_operation(self.stop_inner()).await {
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

    async fn stop_inner(&self) -> BoxliteResult<()> {
        let t0 = Instant::now();

        // Early exit if already stopped (idempotent, prevents double-counting)
        // Note: We check status, not shutdown_token, because the token may be cancelled
        // by runtime.shutdown() before stop() is called on each box.
        if self.state.read().status == BoxStatus::Stopped {
            if self.config.options.removes_on_stop() && !self.auto_removed.load(Ordering::Acquire) {
                self.runtime.remove_box_locked(self.id(), false)?;
                self.auto_removed.store(true, Ordering::Release);
            }
            return Ok(());
        }

        let run = BoxRun::from_state(&self.state.read());
        self.shutdown_token.cancel();
        self.exec_shutdown_token.cancel();

        // Only attempt graceful shutdown for boxes that should have a live
        // shim. Calling live_state() on Configured/Failed would route
        // through the restart pipeline and spawn a new VM — exactly what
        // stop() must NOT do.
        let should_attach = self.state.read().status == BoxStatus::Running;
        let exit_observed =
            run.is_some_and(|run| self.runtime.watchers.exit_observed(self.id(), run));
        let active_vm_id = self.active_vm_id();
        let pid_path = self.active_layout().pid_file_path();
        let mut stopped_by_handler = false;
        if exit_observed {
            crate::jailer::reap_box(&active_vm_id);
        } else if should_attach && let Ok(live) = self.ensure_booted_locked(false).await {
            // Recovered boxes lazy-attach here via vmm_attach (now
            // ProcessIdentity-gated). Live boxes hit the cached LiveState.
            // Either way the teardown is identical:
            let guest_shutdown = async {
                if let Ok(mut guest) = live.guest_session.guest().await {
                    let _ = guest.shutdown().await;
                }
            };
            if tokio::time::timeout(Duration::from_secs(10), guest_shutdown)
                .await
                .is_err()
            {
                tracing::warn!(box_id = %self.config.id, "Guest shutdown timed out after 10s");
            }

            // Stop handler; on error, do NOT archive or remove the carrier.
            match live.handler.lock() {
                Ok(mut handler) => {
                    handler.stop()?;
                    stopped_by_handler = true;
                }
                Err(_) => {
                    return Err(BoxliteError::Internal("VMM handler lock poisoned".into()));
                }
            }
        }
        // If live_state() failed (vmm_attach said Absent — shim is gone),
        // or status wasn't Running, fall through to cleanup.

        // Clean up PID file (single source of truth)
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

        // Archive carrier disk/logs/exit.json into `boxes/{box_id}` before
        // `finish_stop` publishes `Stopped` and clears caches.
        self.archive_carrier_if_any()?;

        let commit = self.finish_stop(StopReason::Requested)?;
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

        // Publish the terminal state only after persistence succeeds, so a failed
        // write cannot make this run look like a stale handle on the next retry.
        {
            let mut current = self.state.write();
            let mut state = current.clone();

            let exit_file = self
                .active_layout()
                .container_exit_file(self.container_id());
            match reason {
                StopReason::Requested => {
                    state.clear_health_status();
                    // Only transition to Stopped if we were Running (or another active
                    // state). A Configured box (never started) stays Configured so the
                    // next start() triggers full initialization (creating disks).
                    if !state.status.is_configured() {
                        crate::runtime::rt_impl::record_main_command_exit(&mut state, &exit_file);
                    }
                }
                StopReason::Exited { health_checked } => {
                    if state.status.is_active() {
                        crate::runtime::rt_impl::record_main_command_exit(&mut state, &exit_file);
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

            if was_persisted {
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
                    Ok(()) => {}
                    Err(BoxliteError::NotFound(_)) => {
                        tracing::debug!(
                            box_id = %self.config.id,
                            "Box already removed from DB during stop (likely cleanup after init failure)"
                        );
                        *current = state;
                        return Ok(StopCommit::Settled);
                    }
                    Err(e) => return Err(e),
                }
            } else {
                // Box was never started - persist now so it survives restarts
                self.runtime.box_manager.add_box(&self.config, &state)?;
            }
            *current = state;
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
        // Own the session and id across stream polling; boxing the upload
        // isolates its Send bounds from VM startup, as in copy_into.
        let cid = self.container_id().to_string();
        // Isolate implicit VM boot from upload cancellation so cancelling a
        // copy-in cannot drop CleanupGuard mid-boot and mark the box Failed.
        let this = std::sync::Arc::clone(&self);
        let session = tokio::spawn(async move {
            this.live_state()
                .await
                .map(|live| live.guest_session.clone())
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
        let cid = self.container_id().to_string();
        let live = self.live_state().await?;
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
                    .unwrap_or_else(|| {
                        GuestSession::new(boxlite_shared::BoxTransport::unix(
                            self.active_layout().socket_path(),
                        ))
                    }),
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
    /// and before `ensure_booted_locked` can implicitly boot a new VM.
    async fn live_state_for_exec(&self) -> BoxliteResult<&LiveState> {
        self.live_state_inner(true).await
    }

    async fn live_state_inner(&self, check_exec_token: bool) -> BoxliteResult<&LiveState> {
        let live = self
            .with_operation(async {
                if self.shutdown_token.is_cancelled()
                    || (check_exec_token && self.exec_shutdown_token.is_cancelled())
                {
                    return Err(BoxliteError::Stopped("Box handle has been stopped".into()));
                }
                self.ensure_usable_without_rerunning_main("use")?;
                self.ensure_booted_locked(true).await
            })
            .await?;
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
    /// in `ensure_booted_locked`, shared by `live_state`, `start`, and `attach`.
    ///
    /// A `Stopped` box whose cell is empty is fine: that is a fresh handle, and
    /// booting it is the restart. Only an *initialized* cell on a box that is no
    /// longer Running means the VM behind it is dead.
    async fn ensure_booted(&self) -> BoxliteResult<&LiveState> {
        self.with_operation(async {
            if self.shutdown_token.is_cancelled() || self.exec_shutdown_token.is_cancelled() {
                return Err(BoxliteError::Stopped("Box handle has been stopped".into()));
            }
            self.ensure_booted_locked(false).await
        })
        .await
    }

    /// Caller owns lifecycle admission, including when stop attaches for teardown.
    async fn ensure_booted_locked(&self, start_container: bool) -> BoxliteResult<&LiveState> {
        let (live, _) = self
            .ensure_booted_with_start_locked(start_container)
            .await?;
        Ok(live)
    }

    /// Only the caller that initializes the cell can claim a Bootstrap start.
    async fn ensure_booted_with_start_locked(
        &self,
        start_container: bool,
    ) -> BoxliteResult<(&LiveState, bool)> {
        if self.live.initialized() && self.state.read().status != BoxStatus::Running {
            return Err(BoxliteError::Stopped(format!(
                "Box {} is no longer running and this handle is spent — it still holds the \
                 stopped VM, and cannot boot another. Drop it and call runtime.get() for a \
                 fresh one; the runtime hands back the same handle while any reference to it \
                 is alive.",
                self.config.id
            )));
        }

        let mut started_here = false;
        let live = self
            .live
            .get_or_try_init(|| async {
                let (live, container_started) = self.init_live_state(true, start_container).await?;
                started_here = container_started;
                Ok::<_, BoxliteError>(live)
            })
            .await?;
        Ok((live, started_here))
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

    /// Run the container's init exactly once. Bootstrap and reattach pre-set
    /// the cell; otherwise it single-flights Container.Start.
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

    /// Initialize LiveState via the warm pool (when eligible and available) or
    /// cold boot via `BoxBuilder`.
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
    ) -> BoxliteResult<(LiveState, bool)> {
        use super::BoxBuilder;
        use std::sync::Arc;

        let state = self.state.read().clone();
        if !allow_start && state.status != BoxStatus::Running {
            return Err(BoxliteError::InvalidState(format!(
                "Box {} is not running",
                self.config.id
            )));
        }
        let is_first_start = state.status == BoxStatus::Configured;
        // Reattaching to a live box: its init is already running, so mark the
        // container-start done up front — `ensure_container_started` must not try
        // to run it a second time.
        let adopting_running = state.status == BoxStatus::Running;

        // Build the box (lock is held)
        // New and restarted VMs remain guarded until DB persistence succeeds.
        // Running adoption disarms cleanup before reconnecting to the live VM.
        let mut state = state;
        let persisted = self.runtime.box_manager.update_box(self.id())?;
        state.outbound_policy = persisted.outbound_policy;
        let mut config = self.config.clone();
        config.options.disk_size_gb = persisted.disk_size_gb.or(config.options.disk_size_gb);
        let auto_start = start_container && !self.has_user_main_command();

        let mut built = if let Some(built) = self
            .try_boot_from_warm_pool(&config, &state, auto_start)
            .await?
        {
            built
        } else {
            let builder = BoxBuilder::new(
                Arc::clone(&self.runtime),
                config,
                state,
                Some(Arc::clone(&self.state)),
            )?;
            builder
                .build(auto_start, self.bootstrap_shutdown_token())
                .await?
        };
        if let Some(revision) = built.outbound_revision.clone()
            && let Err(e) = self
                .runtime
                .box_manager
                .save_outbound_control(
                    &self.config.id,
                    Some(&outbound::OutboundControl::settled(revision)),
                    None,
                )
                .await
        {
            built.set_last_error(&e);
            return Err(e);
        }
        self.commit_built_box(built, adopting_running, is_first_start)
    }

    /// Attempt to satisfy a box boot from the runtime's warm VM pool.
    ///
    /// Returns `Ok(Some(built))` on a successful Stage 2 bind, `Ok(None)` on
    /// any transparent bypass/fallback/miss (so the caller falls back to cold
    /// `BoxBuilder::build`), or `Err(err)` if Stage 2 itself fails after the
    /// carrier has already been claimed (the carrier is destroyed and the box
    /// is marked `Failed` by `finish_stage2`).
    async fn try_boot_from_warm_pool(
        &self,
        config: &BoxConfig,
        state: &BoxState,
        auto_start: bool,
    ) -> BoxliteResult<Option<super::init::BuiltBox>> {
        use super::{BoxBuilder, Stage2Input};
        use crate::runtime::options::NetworkSpec;
        use crate::runtime::warm_pool::{WarmVmSpecKey, WarmVmTemplate};

        let Some(pool) = self.runtime.warm_pool.as_ref() else {
            return Ok(None);
        };
        if state.status == BoxStatus::Running {
            return Ok(None);
        }

        let has_declared_mounts = if config.engine_kind == crate::vmm::VmmKind::Native {
            match self.runtime.box_manager.store().mounts(config.id.as_str()) {
                Ok(declared) => !declared.declarations.is_empty() || !declared.files.is_empty(),
                Err(_) => true,
            }
        } else {
            false
        };

        let network_backend_available = if matches!(config.options.network, NetworkSpec::Disabled) {
            false
        } else {
            let probe_config = crate::net::NetworkBackendConfig {
                outbound_disabled: true,
                socket_path: std::path::PathBuf::new(),
                allow_net: Vec::new(),
                secrets: Vec::new(),
                ca_dir: std::path::PathBuf::new(),
                rate_limit: config.options.advanced.network_rate_limit,
            };
            self.runtime.network_factory.create(&probe_config).is_some()
        };

        let outbound_control_unsettled = match self.runtime.box_manager.outbound_control(&config.id)
        {
            Ok(Some(ctrl)) => ctrl.pending.is_some() || !ctrl.earlier.is_empty(),
            Ok(None) => false,
            Err(_) => true,
        };

        let image_ref = match check_warm_pool_eligibility(
            true,
            state.status,
            &config.options,
            state.outbound_policy.as_ref(),
            has_declared_mounts,
            network_backend_available,
            outbound_control_unsettled,
        ) {
            WarmPoolEligibility::Bypass => return Ok(None),
            WarmPoolEligibility::Fallback(reason) => {
                tracing::debug!(
                    box_id = %config.id,
                    reason,
                    "Warm pool ineligible; falling back to cold boot"
                );
                self.runtime.runtime_metrics.record_warm_pool_fallback();
                return Ok(None);
            }
            WarmPoolEligibility::Eligible { image_ref } => image_ref,
        };

        let cached_image = match self.runtime.image_manager.get_cached(&image_ref).await {
            Ok(Some(image)) => image,
            Ok(None) => {
                tracing::debug!(
                    box_id = %config.id,
                    image_ref = %image_ref,
                    "Image not cached locally; counting warm pool miss and falling back to cold boot"
                );
                self.runtime.runtime_metrics.record_warm_pool_miss();
                return Ok(None);
            }
            Err(err) => {
                tracing::warn!(
                    box_id = %config.id,
                    image_ref = %image_ref,
                    error = %err,
                    "Local image cache lookup failed; falling back to cold boot"
                );
                self.runtime.runtime_metrics.record_warm_pool_fallback();
                return Ok(None);
            }
        };

        let key = match WarmVmSpecKey::from_options(
            &config.options,
            &cached_image,
            config.options.disk_size_gb,
        ) {
            Ok(key) => key,
            Err(err) => {
                tracing::debug!(
                    box_id = %config.id,
                    error = %err,
                    "Failed to build warm VM spec key; falling back to cold boot"
                );
                self.runtime.runtime_metrics.record_warm_pool_fallback();
                return Ok(None);
            }
        };
        let template = WarmVmTemplate::from_options(
            &image_ref,
            cached_image.manifest_digest(),
            &config.options,
            &key,
        );

        let Some(mut warm_vm) = pool.try_claim(&key, template).await else {
            return Ok(None);
        };

        if let Err(err) = warm_vm.carrier.mark_claimed(&config.id) {
            tracing::warn!(
                box_id = %config.id,
                vm_id = %warm_vm.carrier.vm_id(),
                error = %err,
                "Failed to mark warm VM carrier claimed; destroying carrier and falling back to cold boot"
            );
            self.runtime.runtime_metrics.record_warm_pool_evictions(1);
            let _ = tokio::task::spawn_blocking(move || warm_vm.destroy()).await;
            return Ok(None);
        }
        pool.record_hit();

        let input = Stage2Input {
            config: config.clone(),
            outbound_policy: state.outbound_policy.clone(),
            box_state: Some(Arc::clone(&self.state)),
            auto_start,
            shutdown_token: self.bootstrap_shutdown_token(),
        };
        match BoxBuilder::finish_stage2(Arc::clone(&self.runtime), warm_vm, input).await {
            Ok(built) => Ok(Some(built)),
            Err(failure) => Err(failure.error),
        }
    }

    /// Persist a built box's PID and Running state, arm its watcher, and only
    /// then disarm the cleanup guard and move the VMM handler into `LiveState`.
    ///
    /// Keeping `built` (and its armed guard + handler) alive across every
    /// fallible step ensures a newly started VM — including a detached shim
    /// whose default workload Bootstrap already launched — is stopped on error
    /// or early drop, while disarmed adoption guards leave adopted VMs untouched.
    /// Runtime shutdown aborts `commit_built_box` only for non-detached
    /// auto-started boots; detached boxes still publish `Running` so
    /// `runtime.get()` can reattach later.
    fn commit_built_box(
        &self,
        mut built: crate::litebox::init::BuiltBox,
        adopting_running: bool,
        is_first_start: bool,
    ) -> BoxliteResult<(LiveState, bool)> {
        let container_started = built.container_started;

        let commit_result: BoxliteResult<()> = (|| {
            // If shutdown cancelled a non-detached box after Bootstrap(auto_start=true)
            // returned and before persistence, abort with the guard still armed
            // so the newly started VM is torn down rather than committed Running.
            // Detached boxes continue committing Running so runtime.get() can adopt them.
            if !adopting_running
                && !self.config.options.detach
                && container_started
                && self.shutdown_token.is_cancelled()
            {
                return Err(BoxliteError::Stopped(format!(
                    "Container start cancelled for container {}",
                    self.container_id()
                )));
            }

            // Read PID from file (single source of truth) and update state.
            //
            // The PID file is written by pre_exec hook immediately after fork().
            // This is crash-safe: if we reach this point, the shim is running
            // and the PID file exists.
            //
            // For reattach (status=Running), the PID file was written during
            // the original spawn and is still valid.
            let active_layout = built
                .carrier
                .as_ref()
                .map(|c| c.layout())
                .unwrap_or(&self.layout);
            let pid_path = active_layout.pid_file_path();
            let record = crate::util::PidFileReader::at(&pid_path).read()?;
            let pid = record.pid;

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
            let mut next_state = state.clone();
            next_state.set_pid(Some(pid));
            next_state.set_status(BoxStatus::Running);
            next_state.error_reason = None;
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

            next_state.record_resolved_image(built.resolved_image.take());

            // Initialize health status if health check is configured
            if self.config.options.advanced.health_check.is_some() {
                next_state.init_health_status();
            }

            // Save to DB (cache for queries and recovery). A new native VM
            // writes the mounts its start confirmed in the same transaction;
            // every other start only saves the state.
            if adopting_running || self.config.engine_kind != crate::vmm::VmmKind::Native {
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
                    super::watcher::HealthProbe::new(
                        boxlite_shared::BoxTransport::unix(active_layout.socket_path()),
                        options.clone(),
                    )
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
            built.set_last_error(&err);
            return Err(err);
        }

        // All operations succeeded - disarm the cleanup guard and move the
        // handler into LiveState.
        let live_state = built.disarm_into_live_state();

        // Archive any leftover crash artifact from a prior lifecycle so
        // the next attach preflight doesn't trip on stale evidence.
        // Stash (rename → exit.previous) preserves forensic data.
        crate::runtime::rt_impl::stash_exit_file(&self.layout);
        if let Some(carrier) = live_state.carrier.lock().as_ref() {
            crate::runtime::rt_impl::stash_exit_file(carrier.layout());
        }

        if adopting_running || container_started {
            let _ = self.container_start.set(());
        }

        tracing::info!(
            box_id = %self.config.id,
            "Box booted successfully (first_start={})",
            is_first_start
        );
        Ok((live_state, container_started))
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
        let Ok(live) = self.ensure_booted_locked(false).await else {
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
        let Ok(live) = self.ensure_booted_locked(false).await else {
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

    async fn start(&self) -> BoxliteResult<()> {
        self.start().await
    }

    async fn resize(&self, options: crate::ResizeOptions) -> BoxliteResult<crate::BoxResources> {
        self.resize(options).await
    }

    async fn exec_sync(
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
    async fn outbound_status(&self) -> BoxliteResult<crate::net::OutboundStatus> {
        self.read_outbound_status().await
    }

    async fn outbound_snapshot(&self) -> BoxliteResult<crate::net::OutboundSnapshot> {
        self.persisted_outbound().await
    }

    async fn replace_outbound_snapshot(
        &self,
        replacement: crate::net::OutboundReplacement,
    ) -> BoxliteResult<crate::net::OutboundReplaceOutcome> {
        self.replace_outbound_control(
            replacement.candidate().clone(),
            Some(replacement.expected().clone()),
        )
        .await
    }

    async fn update_outbound(
        &self,
        policy: crate::runtime::options::OutboundNetworkConfig,
    ) -> BoxliteResult<()> {
        let candidate = crate::net::OutboundSnapshot {
            policy,
            revision: crate::net::OutboundRevision::fresh(),
        };
        match self.replace_outbound_control(candidate, None).await? {
            crate::net::OutboundReplaceOutcome::Applied => Ok(()),
            crate::net::OutboundReplaceOutcome::PreconditionFailed => {
                Err(BoxliteError::InvalidState(
                    "outbound backend revision changed; retry the complete update".into(),
                ))
            }
        }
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

/// Matches `outbound::GVPROXY_REPLACEMENT_BODY_LIMIT` (64 KiB) so warm-pool
/// Stage 2 CAS outbound replacement never fails due to an oversized policy body.
const WARM_POOL_OUTBOUND_BODY_LIMIT: usize = 64 * 1024;

/// Outcome of evaluating whether a box boot is eligible for the warm VM pool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WarmPoolEligibility {
    /// Warm pool is disabled or the box is reattaching to a `Running` VM:
    /// bypass the pool without incrementing `warm_pool_fallbacks`.
    Bypass,
    /// Warm pool is enabled for a cold/restart boot, but an option or persisted
    /// state is incompatible with Stage 2 binding: increment
    /// `warm_pool_fallbacks` and fall back to cold boot.
    Fallback(&'static str),
    /// Eligible for warm-pool lookup and claim for `image_ref`.
    Eligible { image_ref: String },
}

/// Pure admission predicate for `BoxImpl::try_boot_from_warm_pool`.
///
/// Every incompatible option, lifecycle state, network/outbound constraint, or
/// advanced feature returns `Fallback` so the caller transparently falls back
/// to the standard cold boot pipeline.
pub(crate) fn check_warm_pool_eligibility(
    warm_pool_enabled: bool,
    status: BoxStatus,
    options: &crate::runtime::options::BoxOptions,
    outbound_policy: Option<&crate::runtime::options::OutboundNetworkConfig>,
    has_declared_mounts: bool,
    network_backend_available: bool,
    outbound_control_unsettled: bool,
) -> WarmPoolEligibility {
    use crate::runtime::advanced_options::SecurityOptions;
    use crate::runtime::options::{NetworkSpec, RootfsSpec};

    if !warm_pool_enabled {
        return WarmPoolEligibility::Bypass;
    }
    if status == BoxStatus::Running {
        return WarmPoolEligibility::Bypass;
    }
    if status != BoxStatus::Configured {
        return WarmPoolEligibility::Fallback("box status is not Configured");
    }
    if options.detach {
        return WarmPoolEligibility::Fallback("detach is enabled");
    }

    let image_ref = match &options.rootfs {
        RootfsSpec::Image(image_ref) => image_ref,
        RootfsSpec::RootfsPath(_) => {
            return WarmPoolEligibility::Fallback("rootfs is RootfsPath");
        }
        RootfsSpec::Checkpoint(_) => {
            return WarmPoolEligibility::Fallback("rootfs is Checkpoint");
        }
    };

    if !options.volumes.is_empty() {
        return WarmPoolEligibility::Fallback("volumes are configured");
    }
    if !options.mounts.is_empty() {
        return WarmPoolEligibility::Fallback("mounts are configured");
    }
    if has_declared_mounts {
        return WarmPoolEligibility::Fallback("declared mounts are configured");
    }
    if !options.secrets.is_empty() {
        return WarmPoolEligibility::Fallback("secrets are configured");
    }

    if matches!(options.network, NetworkSpec::Disabled) {
        return WarmPoolEligibility::Fallback("network is disabled");
    }
    if !network_backend_available {
        return WarmPoolEligibility::Fallback("network backend unavailable");
    }

    let target_policy = outbound_policy
        .cloned()
        .unwrap_or_else(|| (&options.network).into());
    if target_policy.validate().is_err() {
        return WarmPoolEligibility::Fallback("outbound policy validation failed");
    }
    if serde_json::to_vec(&target_policy)
        .map_or(true, |bytes| bytes.len() > WARM_POOL_OUTBOUND_BODY_LIMIT)
    {
        return WarmPoolEligibility::Fallback("outbound policy exceeds 64 KiB body limit");
    }
    if outbound_control_unsettled {
        return WarmPoolEligibility::Fallback("outbound control has unsettled records");
    }

    match options.cpu_count() {
        Err(_) => return WarmPoolEligibility::Fallback("invalid cpu count"),
        Ok(Some(cpu)) if cpu.is_fractional() => {
            return WarmPoolEligibility::Fallback("fractional cpus");
        }
        Ok(_) => {}
    }

    if options.advanced.security != SecurityOptions::default() {
        return WarmPoolEligibility::Fallback("custom security options");
    }
    if options.advanced.kernel.is_some() {
        return WarmPoolEligibility::Fallback("custom kernel configured");
    }
    if options.advanced.isolate_mounts {
        return WarmPoolEligibility::Fallback("isolate_mounts is enabled");
    }
    if options.advanced.nested_virtualization {
        return WarmPoolEligibility::Fallback("nested_virtualization is enabled");
    }
    if !options.advanced.network_rate_limit.is_unlimited() {
        return WarmPoolEligibility::Fallback("network_rate_limit is configured");
    }

    WarmPoolEligibility::Eligible {
        image_ref: image_ref.clone(),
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
    use crate::runtime::options::{
        BoxOptions, BoxliteOptions, ExportOptions, PortProtocol, PortSpec, RootfsSpec,
    };
    use crate::runtime::rt_impl::RuntimeImpl;
    use crate::runtime::types::{ContainerID, PublishedPort};
    use crate::util::{PidFileWriter, PidRecord, ShimPidRecord, is_process_alive};
    use crate::vmm::VmmKind;
    use crate::vmm::controller::VmmMetrics;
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
    #[cfg(feature = "gvproxy")]
    mod outbound_recovery;
    mod outbound_revision;
    mod watcher_lifetime;

    fn published_ports(info: &BoxInfo) -> Option<&[PublishedPort]> {
        info.network
            .as_ref()
            .and_then(|network| network.published_ports.as_deref())
    }

    /// RAII guard so a panic between spawn and the end of the test still
    /// reaps the helper process — without it a failed assertion would leak a
    /// `sleep 300` for five minutes.
    struct ChildGuard(std::process::Child);

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if matches!(self.0.try_wait(), Ok(None)) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }

    struct InfoTestHandler(u32);

    struct MetadataReadTrapFactory;

    impl NetworkBackendFactory for MetadataReadTrapFactory {
        fn create(&self, _: &NetworkBackendConfig) -> Option<Box<dyn NetworkBackend>> {
            panic!("info() must not create or query a network backend");
        }
    }

    impl VmmHandler for InfoTestHandler {
        fn stop(&mut self) -> BoxliteResult<()> {
            Ok(())
        }

        fn metrics(&self) -> BoxliteResult<VmmMetrics> {
            Ok(VmmMetrics::default())
        }

        fn is_running(&self) -> bool {
            true
        }

        fn pid(&self) -> u32 {
            self.0
        }
    }

    #[test]
    fn default_vmm_memory_checkpoint_is_unsupported() {
        let error = InfoTestHandler(0)
            .capture_memory_checkpoint(std::path::Path::new("unused"))
            .unwrap_err();
        assert!(matches!(error, BoxliteError::Unsupported(message)
            if message == "full memory checkpoint capture is not supported by this VMM backend"));
    }

    struct CheckpointTestHandler {
        expected_temp_root: std::path::PathBuf,
        captured_dir: Arc<std::sync::Mutex<Option<std::path::PathBuf>>>,
        succeeds: bool,
    }

    impl CheckpointTestHandler {
        fn install(
            fixture: &mut StartFixture,
            succeeds: bool,
        ) -> Arc<std::sync::Mutex<Option<std::path::PathBuf>>> {
            let box_impl = Arc::get_mut(&mut fixture.box_impl).unwrap();
            let captured_dir = Arc::new(std::sync::Mutex::new(None));
            *box_impl.live.get().unwrap().handler.lock().unwrap() = Box::new(Self {
                expected_temp_root: box_impl.runtime.layout.temp_dir(),
                captured_dir: Arc::clone(&captured_dir),
                succeeds,
            });
            captured_dir
        }
    }

    impl VmmHandler for CheckpointTestHandler {
        fn stop(&mut self) -> BoxliteResult<()> {
            Ok(())
        }

        fn metrics(&self) -> BoxliteResult<VmmMetrics> {
            Ok(VmmMetrics::default())
        }

        fn is_running(&self) -> bool {
            true
        }

        fn pid(&self) -> u32 {
            0
        }

        fn capture_memory_checkpoint(&self, dest_dir: &std::path::Path) -> BoxliteResult<()> {
            assert!(dest_dir.is_dir());
            assert!(dest_dir.starts_with(&self.expected_temp_root));
            *self.captured_dir.lock().unwrap() = Some(dest_dir.to_path_buf());
            if self.succeeds {
                std::fs::write(dest_dir.join("memory"), b"checkpoint").unwrap();
                Ok(())
            } else {
                Err(BoxliteError::Unsupported("checkpoint test handler".into()))
            }
        }
    }

    #[tokio::test]
    async fn full_checkpoint_export_requires_running_box() {
        let fixture = running_box_for_start_test(Arc::new(StartGate::default())).await;
        let mut state = fixture.box_impl.state.read().clone();
        state.status = BoxStatus::Stopped;
        fixture
            .box_impl
            .runtime
            .box_manager
            .save_box(fixture.box_impl.id(), &state)
            .unwrap();
        let error = fixture
            .box_impl
            .export_box(ExportOptions::full(), fixture._temp_dir.path())
            .await
            .unwrap_err();
        assert!(matches!(error, BoxliteError::InvalidState(message)
            if message == "full checkpoint export requires a running box"));
    }

    #[tokio::test]
    async fn full_checkpoint_export_routes_to_vmm_handler() {
        let mut fixture = running_box_for_start_test(Arc::new(StartGate::default())).await;
        CheckpointTestHandler::install(&mut fixture, false);
        let dest = fixture._temp_dir.path().join("checkpoint.boxlite");
        let error = fixture
            .box_impl
            .export_box(ExportOptions::full(), &dest)
            .await
            .unwrap_err();
        assert!(matches!(error, BoxliteError::Unsupported(message)
            if message == "checkpoint test handler"));
    }

    #[tokio::test]
    async fn full_checkpoint_export_rejects_cancelled_shutdown_token() {
        let mut fixture = running_box_for_start_test(Arc::new(StartGate::default())).await;
        let captured_dir = CheckpointTestHandler::install(&mut fixture, false);
        fixture.box_impl.shutdown_token.cancel();
        let dest = fixture.box_impl.runtime.layout.temp_dir();
        let error = fixture
            .box_impl
            .export_box(ExportOptions::full(), &dest)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, BoxliteError::Stopped(message)
                if message == "Handle invalidated after stop(). Use runtime.get() to get a new handle."),
            "unexpected error: {error:?}"
        );
        assert!(captured_dir.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn full_checkpoint_export_fails_closed_when_handler_succeeds() {
        let mut fixture = running_box_for_start_test(Arc::new(StartGate::default())).await;
        let captured_dir = CheckpointTestHandler::install(&mut fixture, true);
        let dest = fixture._temp_dir.path().join("checkpoint.boxlite");
        let error = fixture
            .box_impl
            .export_box(ExportOptions::full(), &dest)
            .await
            .unwrap_err();
        assert!(matches!(error, BoxliteError::Unsupported(message)
            if message == "full memory checkpoint archive creation is not supported"));
        let captured_dir = captured_dir.lock().unwrap().take().expect("handler called");
        assert!(!captured_dir.exists());
    }

    struct StartGate {
        calls: AtomicUsize,
        should_fail: AtomicBool,
        entered: Semaphore,
        release: Semaphore,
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

    struct StartFixture {
        box_impl: Arc<BoxImpl>,
        listener: Arc<StartedCounter>,
        _temp_dir: TempDir,
        server: JoinHandle<()>,
    }

    impl Drop for StartFixture {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    async fn running_box_for_start_test(gate: Arc<StartGate>) -> StartFixture {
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
            state,
            runtime.clone(),
            runtime.shutdown_token.child_token(),
        );
        box_impl
            .event_listeners
            .push(listener.clone() as Arc<dyn EventListener>);

        let mut live = LiveState::new(
            std::sync::Arc::new(std::sync::Mutex::new(Box::new(InfoTestHandler(0)))),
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

    pub(super) struct RecordingStopHandler {
        pub(super) pid: u32,
        pub(super) stop_calls: Arc<AtomicUsize>,
    }

    impl VmmHandler for RecordingStopHandler {
        fn stop(&mut self) -> BoxliteResult<()> {
            self.stop_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn metrics(&self) -> BoxliteResult<VmmMetrics> {
            Ok(VmmMetrics::default())
        }

        fn is_running(&self) -> bool {
            self.stop_calls.load(Ordering::SeqCst) == 0
        }

        fn pid(&self) -> u32 {
            self.pid
        }
    }

    pub(super) fn commit_test_box(
        status: BoxStatus,
        detach: bool,
        health_check: bool,
        guest_session: GuestSession,
    ) -> (
        Arc<BoxImpl>,
        crate::litebox::init::BuiltBox,
        Arc<AtomicUsize>,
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

        let stop_calls = Arc::new(AtomicUsize::new(0));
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
        ctx.guard.set_box_state(Arc::clone(&box_impl.state));
        ctx.guard.set_handler(Box::new(RecordingStopHandler {
            pid: std::process::id(),
            stop_calls: Arc::clone(&stop_calls),
        }));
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

        (box_impl, built, stop_calls, temp_dir)
    }

    #[tokio::test]
    async fn commit_built_box_stops_fresh_detached_handler_on_db_save_failure() {
        let (box_impl, built, stop_calls, _temp_dir) = commit_test_box(
            BoxStatus::Configured,
            true,
            false,
            GuestSession::new(boxlite_shared::BoxTransport::tcp(1)),
        );
        std::fs::write(
            box_impl.layout.pid_file_path(),
            std::process::id().to_string(),
        )
        .expect("write pid file");
        // Force save_box() to fail by removing the DB record before commit.
        box_impl
            .runtime
            .box_manager
            .remove_box(box_impl.id())
            .expect("remove box row");

        let err = box_impl
            .commit_built_box(built, false, true)
            .err()
            .expect("missing DB row must fail commit");
        assert!(matches!(err, BoxliteError::NotFound(_)), "{err:?}");
        assert_eq!(
            stop_calls.load(Ordering::SeqCst),
            1,
            "failed persistence must stop the newly started detached handler"
        );
        assert_eq!(box_impl.state.read().status, BoxStatus::Configured);
        assert!(!box_impl.is_started());
    }

    #[tokio::test]
    async fn commit_built_box_stops_fresh_detached_handler_on_drop_before_commit() {
        let (box_impl, built, stop_calls, _temp_dir) = commit_test_box(
            BoxStatus::Configured,
            true,
            false,
            GuestSession::new(boxlite_shared::BoxTransport::tcp(1)),
        );

        // Dropping BuiltBox before commit (e.g., if start is cancelled right
        // after BoxBuilder::build returns) must tear down the detached handler.
        drop(built);

        assert_eq!(
            stop_calls.load(Ordering::SeqCst),
            1,
            "dropping BuiltBox before persistence must stop the detached handler"
        );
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
        let (box_impl, built, stop_calls, _temp_dir) = commit_test_box(
            BoxStatus::Configured,
            false,
            false,
            GuestSession::new(boxlite_shared::BoxTransport::tcp(1)),
        );
        std::fs::write(
            box_impl.layout.pid_file_path(),
            std::process::id().to_string(),
        )
        .expect("write pid file");
        box_impl.shutdown_token.cancel();

        let err = box_impl
            .commit_built_box(built, false, true)
            .err()
            .expect("cancelled shutdown token must abort non-detached auto-started commit");
        assert!(matches!(err, BoxliteError::Stopped(_)), "{err:?}");
        assert_eq!(
            stop_calls.load(Ordering::SeqCst),
            1,
            "cancelled non-detached auto-started commit must keep guard armed and stop handler"
        );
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
        let (box_impl, built, stop_calls, _temp_dir) = commit_test_box(
            BoxStatus::Running,
            true,
            false,
            GuestSession::new(boxlite_shared::BoxTransport::tcp(1)),
        );
        // No PID file -> PidFileReader fails before commit completes.
        let err = box_impl
            .commit_built_box(built, true, false)
            .err()
            .expect("missing PID file must fail adoption commit");
        assert!(!err.to_string().is_empty());
        assert_eq!(
            stop_calls.load(Ordering::SeqCst),
            0,
            "adoption failure must never stop the live VM handler"
        );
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
        let (box_impl, built, stop_calls, _temp_dir) = commit_test_box(
            BoxStatus::Configured,
            true,
            false,
            GuestSession::new(boxlite_shared::BoxTransport::tcp(1)),
        );
        std::fs::write(
            box_impl.layout.pid_file_path(),
            std::process::id().to_string(),
        )
        .expect("write pid file");

        let (_live_state, started) = box_impl
            .commit_built_box(built, false, true)
            .expect("commit succeeds");
        assert!(started);
        assert!(box_impl.is_started());
        assert_eq!(
            stop_calls.load(Ordering::SeqCst),
            0,
            "successful commit must disarm the guard without stopping the handler"
        );
        let (_, persisted) = box_impl
            .runtime
            .box_manager
            .box_by_id(box_impl.id())
            .expect("query box")
            .expect("box record exists");
        assert_eq!(persisted.status, BoxStatus::Running);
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
            std::sync::Arc::new(std::sync::Mutex::new(Box::new(InfoTestHandler(pid)))),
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

    struct CarrierTestHandler {
        pid: u32,
        fail_stop: bool,
    }

    impl crate::vmm::controller::VmmHandler for CarrierTestHandler {
        fn stop(&mut self) -> BoxliteResult<()> {
            if self.fail_stop {
                Err(BoxliteError::Internal(
                    "simulated handler stop error".into(),
                ))
            } else {
                Ok(())
            }
        }

        fn metrics(&self) -> BoxliteResult<crate::vmm::controller::VmmMetrics> {
            Ok(crate::vmm::controller::VmmMetrics::default())
        }

        fn is_running(&self) -> bool {
            true
        }

        fn pid(&self) -> u32 {
            self.pid
        }
    }

    fn setup_box_with_carrier(
        fail_stop: bool,
    ) -> (
        TempDir,
        SharedRuntimeImpl,
        BoxImpl,
        crate::runtime::id::BoxID,
        BoxFilesystemLayout,
    ) {
        let temp_dir = TempDir::new_in("/tmp").expect("create temp dir");
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: temp_dir.path().to_path_buf(),
            image_registries: vec![],
            ..Default::default()
        })
        .expect("create runtime");

        runtime.layout.ensure_warm_vms_dir().unwrap();
        let vm_id = crate::runtime::carrier::mint_warm_vm_id();
        let carrier_layout = runtime.layout.warm_vm_layout(vm_id.as_str());
        carrier_layout.prepare().unwrap();

        let box_id = crate::runtime::id::BoxIDMint::mint();
        let box_layout = runtime.layout.box_layout(box_id.as_str(), false).unwrap();
        let config = BoxConfig {
            id: box_id.clone(),
            name: None,
            created_at: chrono::Utc::now(),
            container: ContainerRuntimeConfig {
                id: ContainerID::new(),
            },
            options: BoxOptions {
                auto_delete: Some(0),
                ..Default::default()
            },
            engine_kind: crate::vmm::VmmKind::Native,
            box_home: box_layout.root().to_path_buf(),
        };
        let lock_id = runtime.lock_manager.allocate().unwrap();
        let mut state = BoxState::new();
        state.set_lock_id(lock_id);
        let fake_pid = 999_999;
        state.set_pid(Some(fake_pid));
        state.set_status(BoxStatus::Running);
        state.mark_started();
        runtime.box_manager.add_box(&config, &state).unwrap();

        // Populate carrier disk, logs, and container exit.json.
        std::fs::write(carrier_layout.disk_path(), b"carrier-qcow2").unwrap();
        std::fs::write(
            carrier_layout.logs_dir().join("console.log"),
            b"carrier-log",
        )
        .unwrap();
        let exit_json = carrier_layout.container_exit_file(config.container.id.as_str());
        std::fs::create_dir_all(exit_json.parent().unwrap()).unwrap();
        std::fs::write(&exit_json, r#"{"exit_code":9}"#).unwrap();

        let mut carrier =
            crate::runtime::carrier::VmCarrier::new(vm_id.clone(), carrier_layout.clone());

        let box_impl = BoxImpl::new(
            config,
            state,
            runtime.clone(),
            runtime.shutdown_token.child_token(),
        );
        // Before `.claimed_by` or `LiveState` exist, active_layout / active_vm_id fall back to box layout / id.
        assert_eq!(box_impl.active_layout().root(), box_layout.root());
        assert_eq!(box_impl.active_vm_id(), box_id);

        carrier.mark_claimed(&box_id).unwrap();
        // Once `.claimed_by` is on disk, even a handle without `LiveState` resolves the carrier.
        assert_eq!(box_impl.active_layout().root(), carrier_layout.root());
        assert_eq!(box_impl.active_vm_id(), vm_id);

        let live = LiveState::new(
            std::sync::Arc::new(std::sync::Mutex::new(Box::new(CarrierTestHandler {
                pid: fake_pid,
                fail_stop,
            }))),
            GuestSession::new(BoxTransport::tcp(0)),
            None,
            None,
            BoxMetricsStorage::new(),
            Disk::new(carrier_layout.disk_path(), DiskFormat::Qcow2, true),
            None,
            #[cfg(target_os = "linux")]
            None,
        )
        .with_carrier(Some(carrier));
        assert!(box_impl.live.set(live).is_ok());

        (temp_dir, runtime, box_impl, vm_id, carrier_layout)
    }

    #[tokio::test]
    async fn active_layout_and_stop_inner_archive_carrier_on_success() {
        let (_dir, runtime, box_impl, vm_id, carrier_layout) = setup_box_with_carrier(false);
        let binding_dir = carrier_layout.sockets().binding_dir();

        assert_eq!(box_impl.active_layout().root(), carrier_layout.root());
        assert_eq!(box_impl.active_vm_id(), vm_id);
        assert!(!box_impl.layout.disk_path().exists());

        box_impl.stop_inner().await.expect("stop_inner succeeds");

        assert_eq!(box_impl.active_layout().root(), box_impl.layout.root());
        assert_eq!(box_impl.active_vm_id(), box_impl.config.id);
        assert!(!carrier_layout.root().exists());
        assert!(std::fs::symlink_metadata(&binding_dir).is_err());
        assert_eq!(
            std::fs::read(box_impl.layout.disk_path()).unwrap(),
            b"carrier-qcow2"
        );
        assert_eq!(
            std::fs::read(box_impl.layout.logs_dir().join("console.log")).unwrap(),
            b"carrier-log"
        );
        let (_, persisted) = runtime
            .box_manager
            .box_by_id(&box_impl.config.id)
            .unwrap()
            .unwrap();
        assert_eq!(persisted.status, BoxStatus::Stopped);
        assert_eq!(persisted.exit_code, Some(9));
    }

    #[tokio::test]
    async fn stop_inner_preserves_carrier_when_handler_stop_fails() {
        let (_dir, _runtime, box_impl, vm_id, carrier_layout) = setup_box_with_carrier(true);

        let err = box_impl.stop_inner().await.unwrap_err();
        assert!(err.to_string().contains("simulated handler stop error"));

        // Carrier must remain untouched and attached to LiveState.
        assert_eq!(box_impl.active_vm_id(), vm_id);
        assert!(carrier_layout.disk_path().exists());
        assert!(!box_impl.layout.disk_path().exists());
    }

    #[tokio::test]
    async fn apply_observation_exited_archives_carrier_before_finish_stop() {
        let (_dir, runtime, box_impl, _vm_id, carrier_layout) = setup_box_with_carrier(false);
        let run = BoxRun::from_state(&box_impl.state.read()).expect("running box has BoxRun");
        let locker = runtime.box_locker(box_impl.id()).unwrap().unwrap();
        let admission = LockGuard::new_async(locker.as_ref()).await;

        box_impl
            .apply_observation(
                run,
                BoxEvent::Exited {
                    health_checked: false,
                    admission,
                },
            )
            .await
            .expect("apply_observation Exited succeeds");

        assert!(!carrier_layout.root().exists());
        assert_eq!(
            std::fs::read(box_impl.layout.disk_path()).unwrap(),
            b"carrier-qcow2"
        );
        let (_, persisted) = runtime
            .box_manager
            .box_by_id(&box_impl.config.id)
            .unwrap()
            .unwrap();
        assert_eq!(persisted.status, BoxStatus::Stopped);
        assert_eq!(persisted.exit_code, Some(9));
    }

    #[tokio::test]
    async fn fresh_handle_without_live_state_archives_carrier_on_exited_and_stop_inner() {
        // Case 1: watcher epoch creates a fresh BoxImpl without LiveState on StopReason::Exited.
        {
            let (_dir, runtime, orig_box, vm_id, carrier_layout) = setup_box_with_carrier(false);
            let box_id = orig_box.config.id.clone();
            let (config, state) = runtime.box_manager.box_by_id(&box_id).unwrap().unwrap();
            drop(orig_box);

            let fresh_box = BoxImpl::new(
                config,
                state,
                runtime.clone(),
                runtime.shutdown_token.child_token(),
            );
            assert!(fresh_box.live.get().is_none());
            assert_eq!(fresh_box.active_vm_id(), vm_id);
            assert_eq!(fresh_box.active_layout().root(), carrier_layout.root());

            let run = BoxRun::from_state(&fresh_box.state.read()).expect("running box has BoxRun");
            let locker = runtime.box_locker(fresh_box.id()).unwrap().unwrap();
            let admission = LockGuard::new_async(locker.as_ref()).await;

            fresh_box
                .apply_observation(
                    run,
                    BoxEvent::Exited {
                        health_checked: false,
                        admission,
                    },
                )
                .await
                .expect("fresh handle Exited archives via .claimed_by");

            assert!(!carrier_layout.root().exists());
            assert_eq!(
                std::fs::read(fresh_box.layout.disk_path()).unwrap(),
                b"carrier-qcow2"
            );
            let (_, persisted) = runtime.box_manager.box_by_id(&box_id).unwrap().unwrap();
            assert_eq!(persisted.status, BoxStatus::Stopped);
            assert_eq!(persisted.exit_code, Some(9));
        }

        // Case 2: fresh handle without LiveState calls stop_inner after shim is already gone.
        {
            let (_dir, runtime, orig_box, vm_id, carrier_layout) = setup_box_with_carrier(false);
            let box_id = orig_box.config.id.clone();
            let (config, state) = runtime.box_manager.box_by_id(&box_id).unwrap().unwrap();
            drop(orig_box);

            let fresh_box = BoxImpl::new(
                config,
                state,
                runtime.clone(),
                runtime.shutdown_token.child_token(),
            );
            assert!(fresh_box.live.get().is_none());
            assert_eq!(fresh_box.active_vm_id(), vm_id);

            fresh_box
                .stop_inner()
                .await
                .expect("fresh handle stop_inner archives via .claimed_by");

            assert!(!carrier_layout.root().exists());
            assert_eq!(
                std::fs::read(fresh_box.layout.disk_path()).unwrap(),
                b"carrier-qcow2"
            );
            let (_, persisted) = runtime.box_manager.box_by_id(&box_id).unwrap().unwrap();
            assert_eq!(persisted.status, BoxStatus::Stopped);
            assert_eq!(persisted.exit_code, Some(9));
        }
    }

    #[tokio::test]
    async fn archive_carrier_if_any_restores_carrier_on_archive_error() {
        let (_dir, _runtime, box_impl, vm_id, carrier_layout) = setup_box_with_carrier(false);

        // Block `create_dir_all(target.disks_dir())` by placing a regular file at `boxes/{id}/disks`.
        std::fs::create_dir_all(box_impl.layout.root()).unwrap();
        std::fs::write(box_impl.layout.disks_dir(), b"not-a-directory").unwrap();

        let err = box_impl.archive_carrier_if_any().unwrap_err();
        assert!(matches!(err, BoxliteError::Storage(_)));

        // Carrier must be put back into LiveState and its directory must remain intact.
        assert!(box_impl.live.get().is_some_and(|live| {
            live.carrier
                .lock()
                .as_ref()
                .is_some_and(|c| c.vm_id() == &vm_id)
        }));
        assert!(carrier_layout.disk_path().exists());
    }

    #[test]
    fn warm_pool_eligibility_matrix_covers_all_bypass_and_fallback_branches() {
        use crate::experimental::custom_kernel::{KernelFormat, KernelOptions};
        use crate::runtime::advanced_options::{NetworkRateLimit, SecurityOptions};
        use crate::runtime::options::{
            MountSpec, MountType, NetworkMode, NetworkSpec, OutboundNetworkConfig, Secret,
            VolumeSpec,
        };

        let base_options = || BoxOptions {
            rootfs: RootfsSpec::Image("alpine:3.21".into()),
            ..BoxOptions::default()
        };

        // Eligible baseline.
        assert_eq!(
            check_warm_pool_eligibility(
                true,
                BoxStatus::Configured,
                &base_options(),
                None,
                false,
                true,
                false,
            ),
            WarmPoolEligibility::Eligible {
                image_ref: "alpine:3.21".into()
            }
        );

        // Eligible with valid persisted outbound policy within 64 KiB.
        let valid_policy = OutboundNetworkConfig {
            mode: NetworkMode::Enabled,
            allow_net: vec!["example.com".into()],
        };
        assert_eq!(
            check_warm_pool_eligibility(
                true,
                BoxStatus::Configured,
                &base_options(),
                Some(&valid_policy),
                false,
                true,
                false,
            ),
            WarmPoolEligibility::Eligible {
                image_ref: "alpine:3.21".into()
            }
        );

        // 1) Pool disabled -> Bypass (never counts fallback).
        assert_eq!(
            check_warm_pool_eligibility(
                false,
                BoxStatus::Configured,
                &base_options(),
                None,
                false,
                true,
                false,
            ),
            WarmPoolEligibility::Bypass
        );

        // 2) Running reattach -> Bypass (never counts fallback).
        assert_eq!(
            check_warm_pool_eligibility(
                true,
                BoxStatus::Running,
                &base_options(),
                None,
                false,
                true,
                false,
            ),
            WarmPoolEligibility::Bypass
        );

        // 3) Stopped / Failed -> Fallback.
        for status in [BoxStatus::Stopped, BoxStatus::Failed] {
            assert_eq!(
                check_warm_pool_eligibility(
                    true,
                    status,
                    &base_options(),
                    None,
                    false,
                    true,
                    false
                ),
                WarmPoolEligibility::Fallback("box status is not Configured")
            );
        }

        // 4) detach == true -> Fallback.
        let mut opt = base_options();
        opt.detach = true;
        assert_eq!(
            check_warm_pool_eligibility(
                true,
                BoxStatus::Configured,
                &opt,
                None,
                false,
                true,
                false
            ),
            WarmPoolEligibility::Fallback("detach is enabled")
        );

        // 5) RootfsPath / Checkpoint -> Fallback.
        for (rootfs, expected_reason) in [
            (
                RootfsSpec::RootfsPath("/tmp/rootfs".into()),
                "rootfs is RootfsPath",
            ),
            (
                RootfsSpec::Checkpoint("ckpt-1".into()),
                "rootfs is Checkpoint",
            ),
        ] {
            let mut opt = base_options();
            opt.rootfs = rootfs;
            assert_eq!(
                check_warm_pool_eligibility(
                    true,
                    BoxStatus::Configured,
                    &opt,
                    None,
                    false,
                    true,
                    false
                ),
                WarmPoolEligibility::Fallback(expected_reason)
            );
        }

        // 6a) volumes non-empty -> Fallback.
        let mut opt = base_options();
        opt.volumes.push(VolumeSpec {
            managed_volume: None,
            cloud_volume: false,
            host_path: "/tmp".into(),
            guest_path: "/data".into(),
            read_only: false,
            sub_path: None,
        });
        assert_eq!(
            check_warm_pool_eligibility(
                true,
                BoxStatus::Configured,
                &opt,
                None,
                false,
                true,
                false
            ),
            WarmPoolEligibility::Fallback("volumes are configured")
        );

        // 6b) mounts non-empty -> Fallback.
        let mut opt = base_options();
        opt.mounts.push(MountSpec {
            mount_type: MountType::Bind,
            source: Some("/tmp".into()),
            target: "/mnt/data".into(),
            read_only: false,
            sub_path: None,
        });
        assert_eq!(
            check_warm_pool_eligibility(
                true,
                BoxStatus::Configured,
                &opt,
                None,
                false,
                true,
                false
            ),
            WarmPoolEligibility::Fallback("mounts are configured")
        );

        // 6c) Native store.mounts(id) declared mounts non-empty -> Fallback.
        assert_eq!(
            check_warm_pool_eligibility(
                true,
                BoxStatus::Configured,
                &base_options(),
                None,
                true,
                true,
                false
            ),
            WarmPoolEligibility::Fallback("declared mounts are configured")
        );

        // 7) secrets non-empty -> Fallback.
        let mut opt = base_options();
        opt.secrets.push(Secret {
            name: "api_key".into(),
            hosts: vec!["api.example.com".into()],
            placeholder: "<SECRET>".into(),
            value: "top-secret".into(),
            headers: Default::default(),
        });
        assert_eq!(
            check_warm_pool_eligibility(
                true,
                BoxStatus::Configured,
                &opt,
                None,
                false,
                true,
                false
            ),
            WarmPoolEligibility::Fallback("secrets are configured")
        );

        // 8a) NetworkSpec::Disabled -> Fallback.
        let mut opt = base_options();
        opt.network = NetworkSpec::Disabled;
        assert_eq!(
            check_warm_pool_eligibility(
                true,
                BoxStatus::Configured,
                &opt,
                None,
                false,
                true,
                false
            ),
            WarmPoolEligibility::Fallback("network is disabled")
        );

        // 8b) network_factory unavailable -> Fallback.
        assert_eq!(
            check_warm_pool_eligibility(
                true,
                BoxStatus::Configured,
                &base_options(),
                None,
                false,
                false,
                false
            ),
            WarmPoolEligibility::Fallback("network backend unavailable")
        );

        // 9a) Invalid outbound policy -> Fallback.
        let invalid_policy = OutboundNetworkConfig {
            mode: NetworkMode::Enabled,
            allow_net: vec!["".into()],
        };
        assert_eq!(
            check_warm_pool_eligibility(
                true,
                BoxStatus::Configured,
                &base_options(),
                Some(&invalid_policy),
                false,
                true,
                false
            ),
            WarmPoolEligibility::Fallback("outbound policy validation failed")
        );

        // 9b) Outbound policy serialized JSON > 64 KiB -> Fallback.
        let oversized_rules: Vec<String> = (0..3000)
            .map(|i| format!("host-{i:04}.very-long-subdomain.example.com"))
            .collect();
        let oversized_policy = OutboundNetworkConfig {
            mode: NetworkMode::Enabled,
            allow_net: oversized_rules,
        };
        assert!(
            serde_json::to_vec(&oversized_policy).unwrap().len() > WARM_POOL_OUTBOUND_BODY_LIMIT
        );
        assert_eq!(
            check_warm_pool_eligibility(
                true,
                BoxStatus::Configured,
                &base_options(),
                Some(&oversized_policy),
                false,
                true,
                false
            ),
            WarmPoolEligibility::Fallback("outbound policy exceeds 64 KiB body limit")
        );

        // 9c) Unsettled outbound_control (pending/earlier) -> Fallback.
        assert_eq!(
            check_warm_pool_eligibility(
                true,
                BoxStatus::Configured,
                &base_options(),
                None,
                false,
                true,
                true
            ),
            WarmPoolEligibility::Fallback("outbound control has unsettled records")
        );

        // 10a) Invalid cpu_count (Err) -> Fallback.
        let mut opt = base_options();
        opt.cpus = Some(0.0);
        assert_eq!(
            check_warm_pool_eligibility(
                true,
                BoxStatus::Configured,
                &opt,
                None,
                false,
                true,
                false
            ),
            WarmPoolEligibility::Fallback("invalid cpu count")
        );

        // 10b) Fractional cpus -> Fallback.
        let mut opt = base_options();
        opt.cpus = Some(1.5);
        assert_eq!(
            check_warm_pool_eligibility(
                true,
                BoxStatus::Configured,
                &opt,
                None,
                false,
                true,
                false
            ),
            WarmPoolEligibility::Fallback("fractional cpus")
        );

        // 11) Custom advanced.security -> Fallback.
        let mut opt = base_options();
        opt.advanced.security = SecurityOptions {
            jailer_enabled: !SecurityOptions::default().jailer_enabled,
            ..SecurityOptions::default()
        };
        assert_eq!(
            check_warm_pool_eligibility(
                true,
                BoxStatus::Configured,
                &opt,
                None,
                false,
                true,
                false
            ),
            WarmPoolEligibility::Fallback("custom security options")
        );

        // 12) Custom advanced.kernel -> Fallback.
        let mut opt = base_options();
        opt.advanced.kernel = Some(KernelOptions {
            path: std::path::PathBuf::from("/tmp/vmlinux"),
            format: KernelFormat::Raw,
            initramfs: None,
            command_line: None,
        });
        assert_eq!(
            check_warm_pool_eligibility(
                true,
                BoxStatus::Configured,
                &opt,
                None,
                false,
                true,
                false
            ),
            WarmPoolEligibility::Fallback("custom kernel configured")
        );

        // 13) advanced.isolate_mounts -> Fallback.
        let mut opt = base_options();
        opt.advanced.isolate_mounts = true;
        assert_eq!(
            check_warm_pool_eligibility(
                true,
                BoxStatus::Configured,
                &opt,
                None,
                false,
                true,
                false
            ),
            WarmPoolEligibility::Fallback("isolate_mounts is enabled")
        );

        // 14) advanced.nested_virtualization -> Fallback.
        let mut opt = base_options();
        opt.advanced.nested_virtualization = true;
        assert_eq!(
            check_warm_pool_eligibility(
                true,
                BoxStatus::Configured,
                &opt,
                None,
                false,
                true,
                false
            ),
            WarmPoolEligibility::Fallback("nested_virtualization is enabled")
        );

        // 15) Non-unlimited advanced.network_rate_limit -> Fallback.
        let mut opt = base_options();
        opt.advanced.network_rate_limit = NetworkRateLimit {
            tx_kbps: Some(1000),
            rx_kbps: None,
        };
        assert_eq!(
            check_warm_pool_eligibility(
                true,
                BoxStatus::Configured,
                &opt,
                None,
                false,
                true,
                false
            ),
            WarmPoolEligibility::Fallback("network_rate_limit is configured")
        );
    }

    fn make_test_box_impl(
        runtime: &SharedRuntimeImpl,
        options: BoxOptions,
        status: BoxStatus,
    ) -> (BoxImpl, BoxConfig, BoxState) {
        let id = BoxIDMint::mint();
        let config = BoxConfig {
            id: id.clone(),
            name: None,
            created_at: chrono::Utc::now(),
            container: ContainerRuntimeConfig {
                id: ContainerID::new(),
            },
            options,
            engine_kind: VmmKind::default(),
            box_home: runtime.layout.boxes_dir().join(id.as_str()),
        };
        let mut state = BoxState::new();
        state.set_status(status);
        runtime
            .box_manager
            .add_box(&config, &state)
            .expect("persist test box");
        let box_impl = BoxImpl::new(
            config.clone(),
            state.clone(),
            Arc::clone(runtime),
            runtime.shutdown_token.child_token(),
        );
        (box_impl, config, state)
    }

    #[tokio::test]
    async fn try_boot_from_warm_pool_metrics_distinguish_bypass_fallback_and_miss() {
        use crate::runtime::warm_pool::WarmPoolConfig;

        // 1) Pool disabled: bypass records 0 fallbacks and 0 misses.
        let dir_disabled = TempDir::new_in("/tmp").expect("create temp dir");
        let rt_disabled = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: dir_disabled.path().to_path_buf(),
            image_registries: vec![],
            ..Default::default()
        })
        .expect("create runtime");
        let (bx, cfg, st) = make_test_box_impl(
            &rt_disabled,
            BoxOptions {
                rootfs: RootfsSpec::Image("alpine:3.21".into()),
                ..BoxOptions::default()
            },
            BoxStatus::Configured,
        );
        assert!(
            bx.try_boot_from_warm_pool(&cfg, &st, true)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            rt_disabled
                .runtime_metrics
                .warm_pool_fallbacks
                .load(Ordering::Relaxed),
            0
        );
        assert_eq!(
            rt_disabled
                .runtime_metrics
                .warm_pool_misses
                .load(Ordering::Relaxed),
            0
        );

        // 2) Pool enabled: Running bypass -> 0, ineligible -> fallback, uncached image -> miss,
        //    cached image with empty pool -> miss.
        let dir_enabled = TempDir::new_in("/tmp").expect("create temp dir");
        let rt_enabled = RuntimeImpl::new_for_test_with_warm_pool(
            BoxliteOptions {
                home_dir: dir_enabled.path().to_path_buf(),
                image_registries: vec![],
                ..Default::default()
            },
            WarmPoolConfig::default(),
        )
        .expect("create runtime with warm pool");

        // 2a) Running reattach -> 0 fallbacks, 0 misses.
        let (bx_running, cfg_running, st_running) = make_test_box_impl(
            &rt_enabled,
            BoxOptions {
                rootfs: RootfsSpec::Image("alpine:3.21".into()),
                ..BoxOptions::default()
            },
            BoxStatus::Running,
        );
        assert!(
            bx_running
                .try_boot_from_warm_pool(&cfg_running, &st_running, true)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            rt_enabled
                .runtime_metrics
                .warm_pool_fallbacks
                .load(Ordering::Relaxed),
            0
        );
        assert_eq!(
            rt_enabled
                .runtime_metrics
                .warm_pool_misses
                .load(Ordering::Relaxed),
            0
        );

        // 2b) Ineligible (detach = true) -> +1 fallback, 0 misses.
        let (bx_detach, cfg_detach, st_detach) = make_test_box_impl(
            &rt_enabled,
            BoxOptions {
                detach: true,
                rootfs: RootfsSpec::Image("alpine:3.21".into()),
                ..BoxOptions::default()
            },
            BoxStatus::Configured,
        );
        assert!(
            bx_detach
                .try_boot_from_warm_pool(&cfg_detach, &st_detach, true)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            rt_enabled
                .runtime_metrics
                .warm_pool_fallbacks
                .load(Ordering::Relaxed),
            1
        );
        assert_eq!(
            rt_enabled
                .runtime_metrics
                .warm_pool_misses
                .load(Ordering::Relaxed),
            0
        );

        // 2c) Unsettled outbound_control in DB -> +1 fallback, 0 misses.
        let (bx_unsettled, cfg_unsettled, st_unsettled) = make_test_box_impl(
            &rt_enabled,
            BoxOptions {
                rootfs: RootfsSpec::Image("alpine:3.21".into()),
                ..BoxOptions::default()
            },
            BoxStatus::Configured,
        );
        let pending_ctrl = outbound::OutboundControl {
            revision: crate::net::OutboundRevision::initial(),
            pending: Some(outbound::PendingOutbound {
                expected: crate::net::OutboundRevision::initial(),
                candidate: crate::net::OutboundSnapshot {
                    policy: crate::runtime::options::OutboundNetworkConfig::default(),
                    revision: crate::net::OutboundRevision::fresh(),
                },
                process: None,
                fence: false,
            }),
            earlier: Vec::new(),
        };
        rt_enabled
            .box_manager
            .save_outbound_control(&cfg_unsettled.id, Some(&pending_ctrl), None)
            .await
            .expect("save unsettled outbound_control");
        assert!(
            bx_unsettled
                .try_boot_from_warm_pool(&cfg_unsettled, &st_unsettled, true)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            rt_enabled
                .runtime_metrics
                .warm_pool_fallbacks
                .load(Ordering::Relaxed),
            2
        );
        assert_eq!(
            rt_enabled
                .runtime_metrics
                .warm_pool_misses
                .load(Ordering::Relaxed),
            0
        );

        // 2d) Eligible box with uncached image -> +1 miss, fallbacks unchanged.
        let (bx_uncached, cfg_uncached, st_uncached) = make_test_box_impl(
            &rt_enabled,
            BoxOptions {
                rootfs: RootfsSpec::Image("alpine:uncached".into()),
                ..BoxOptions::default()
            },
            BoxStatus::Configured,
        );
        assert!(
            bx_uncached
                .try_boot_from_warm_pool(&cfg_uncached, &st_uncached, true)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            rt_enabled
                .runtime_metrics
                .warm_pool_fallbacks
                .load(Ordering::Relaxed),
            2
        );
        assert_eq!(
            rt_enabled
                .runtime_metrics
                .warm_pool_misses
                .load(Ordering::Relaxed),
            1
        );

        // 2e) Eligible box with locally cached image but empty pool -> +1 miss, fallbacks unchanged.
        // Disable background replenish so the unit test does not attempt to boot a real VM.
        rt_enabled
            .warm_pool
            .as_ref()
            .expect("warm pool attached")
            .disable_replenish_for_test();
        let cached_ref = "docker.io/library/alpine:3.21";
        rt_enabled
            .image_manager
            .seed_cached_build_for_test(
                cached_ref,
                "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            )
            .await;
        let (bx_cached, cfg_cached, st_cached) = make_test_box_impl(
            &rt_enabled,
            BoxOptions {
                rootfs: RootfsSpec::Image(cached_ref.into()),
                ..BoxOptions::default()
            },
            BoxStatus::Configured,
        );
        assert!(
            bx_cached
                .try_boot_from_warm_pool(&cfg_cached, &st_cached, true)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            rt_enabled
                .runtime_metrics
                .warm_pool_fallbacks
                .load(Ordering::Relaxed),
            2
        );
        assert_eq!(
            rt_enabled
                .runtime_metrics
                .warm_pool_misses
                .load(Ordering::Relaxed),
            2
        );

        rt_enabled.shutdown(Some(2)).await.expect("drain warm pool");
    }
}

#[cfg(test)]
#[path = "box_impl/tests/bootstrap_shutdown.rs"]
mod bootstrap_shutdown_tests;

#[cfg(test)]
#[path = "ssh_tests.rs"]
mod ssh_tests;
