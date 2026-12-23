//! Observe a VM run and report exit/health events to the BoxImpl facade.
//!
//! Polling and guest probes run outside lifecycle admission. An exit report carries
//! its acquired guard to the facade for the run identity check and terminal write.

use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use tokio::runtime::Handle;
#[cfg(test)]
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use boxlite_shared::errors::{BoxliteError, BoxliteResult};

use super::box_impl::{BoxEvent, BoxImpl, BoxRun};
use super::{BoxState, BoxStatus};
use crate::lock::{LockGuard, Locker};
use crate::portal::GuestSession;
use crate::runtime::rt_impl::RuntimeImpl;
use crate::util::{PidRecord, ProcessMonitor};
use crate::{BoxID, HealthCheckOptions, HealthState};
use boxlite_shared::BoxTransport;

#[cfg(test)]
#[path = "watcher/tests/operation_lock.rs"]
mod operation_lock_tests;

/// The optional health-probing half of a [`BoxWatcher`].
///
/// Installed only by a *fresh boot* (start or restart) with a HEALTHCHECK: that
/// path has the live guest and arms the watcher itself, under the state lock, so
/// its probe cannot be raced away. An *adopted* box — recovered already Running —
/// is armed exit-only during recovery and never carries a
/// probe (adopted boxes are exit-only by design). Owns the ping and its timing /
/// threshold config; state writes are reported through the BoxImpl operation gate.
pub(crate) struct HealthProbe {
    session: GuestSession,
    interval: Duration,
    check_timeout: Duration,
    retries: u32,
    start_period: Duration,
    started_at: Instant,
}

/// Outcome of a single probe.
enum Probe {
    /// Still inside `start_period` — not counted either way.
    Skipped,
    Healthy,
    Failed,
}

impl HealthProbe {
    pub(crate) fn new(transport: BoxTransport, config: HealthCheckOptions) -> Self {
        Self {
            session: GuestSession::new(transport),
            interval: config.interval,
            check_timeout: config.timeout,
            retries: config.retries,
            start_period: config.start_period,
            started_at: Instant::now(),
        }
    }

    /// Ping the guest once (after `start_period`). The shim is known alive — the
    /// watcher's `select!` would have taken the exit arm otherwise — so a failure
    /// here is a genuine health failure, not a dead box.
    async fn check(&mut self) -> Probe {
        if self.started_at.elapsed() < self.start_period {
            return Probe::Skipped;
        }
        // Connect on the watcher executor. A channel created by the boot caller
        // loses its driver when that caller drops its Tokio runtime.
        let ping = async { self.session.guest().await?.ping().await };
        match timeout(self.check_timeout, ping).await {
            Ok(Ok(_)) => Probe::Healthy,
            Ok(Err(_)) | Err(_) => Probe::Failed,
        }
    }
}

pub(crate) struct WatcherExit {
    done: CancellationToken,
}

impl WatcherExit {
    pub(crate) async fn wait(self) {
        self.done.cancelled().await;
    }
}

/// A runtime keeps observing a run between short-lived SDK handle handouts.
#[derive(Default)]
pub(crate) struct BoxWatchers {
    pub(crate) runtime_dropped: CancellationToken,
    tasks: TaskTracker,
    registry: parking_lot::Mutex<Registry>,
}

#[derive(Default)]
struct Registry {
    executor: Option<Handle>,
    // A committed stop takes the token; its task still owns the slot until it exits.
    runs: HashMap<(BoxID, BoxRun), WatchedRun>,
    // Keep ownership from exit admission through the terminal write, including retries.
    observed_exits: HashMap<(BoxID, BoxRun), ObservedExit>,
}

struct ObservedExit {
    // A later explicit stop must compare the original fingerprint even after
    // the watcher has returned or a non-child's PID has been released.
    shim: PidRecord,
    child: Option<ProcessMonitor>,
}

struct WatchedRun {
    shim: PidRecord,
    shutdown: Option<CancellationToken>,
    // Cancelled only by `BoxWatchers::cancel` once a stop or removal commits.
    // Distinct from `runtime.shutdown_token`: runtime teardown must still let
    // an in-flight `on_shim_exit` wait for admission and reap the child.
    committed_stop: CancellationToken,
    // Cancelled by `WatchRegistration::drop` once the watcher task exits and
    // drops any queued lifecycle-lock waiter.
    done: CancellationToken,
    // A stop that starts after observation can skip its signal. Shutdown may
    // reap the PID only after the watcher acquires the lifecycle lock.
    exit_seen: bool,
}

impl BoxWatchers {
    pub(crate) fn arm(
        &self,
        bx: &BoxImpl,
        state: &BoxState,
        health: Option<HealthProbe>,
        verified_shim: Option<PidRecord>,
    ) -> BoxliteResult<()> {
        if state.status != BoxStatus::Running || bx.runtime.shutdown_token.is_cancelled() {
            return Ok(());
        }
        let Some(run) = BoxRun::from_state(state) else {
            return Ok(());
        };
        let key = (bx.id().clone(), run);
        let mut registry = self.registry.lock();
        if registry.runs.contains_key(&key) {
            return Ok(());
        }
        let lock_id = state
            .lock_id
            .ok_or_else(|| BoxliteError::Internal(format!("box {} is missing lock_id", bx.id())))?;
        let locker = bx.runtime.lock_manager.retrieve(lock_id)?;
        let executor = match &registry.executor {
            Some(executor) => executor.clone(),
            None => {
                let executor = start_executor(
                    bx.runtime.shutdown_token.clone(),
                    self.tasks.clone(),
                )
                .map_err(|e| {
                    BoxliteError::Internal(format!("failed to start the box watcher thread: {e}"))
                })?;
                registry.executor = Some(executor.clone());
                executor
            }
        };
        let done = CancellationToken::new();
        let watcher = BoxWatcher::new(bx, run, verified_shim, locker, health);
        registry.runs.insert(
            key.clone(),
            WatchedRun {
                shim: watcher.shim,
                shutdown: Some(watcher.shutdown.clone()),
                committed_stop: watcher.committed_stop.clone(),
                done: done.clone(),
                exit_seen: false,
            },
        );
        drop(registry);

        // A shutting-down executor may drop the future inline and unregister it.
        let registration = WatchRegistration {
            watchers: bx.runtime.watchers.clone(),
            key,
            done,
        };
        self.tasks.spawn_on(
            async move {
                let _registration = registration;
                watcher.run().await;
            },
            &executor,
        );
        Ok(())
    }

    pub(crate) fn cancel(&self, id: &BoxID, run: BoxRun) {
        let _ = self.begin_cancel(id, run);
    }

    /// Synchronously notify the watcher for a committed stop/removal and
    /// return a handle to wait for its task to exit (dropping any queued
    /// lifecycle-lock waiter) after synchronous cleanup completes.
    pub(crate) fn begin_cancel(&self, id: &BoxID, run: BoxRun) -> Option<WatcherExit> {
        let mut registry = self.registry.lock();
        let watched = registry.runs.get_mut(&(id.clone(), run))?;
        if let Some(shutdown) = watched.shutdown.take() {
            shutdown.cancel();
        }
        watched.committed_stop.cancel();
        Some(WatcherExit {
            done: watched.done.clone(),
        })
    }

    /// Cancel the watcher for a committed stop and wait until its task exits,
    /// guaranteeing any queued lifecycle-lock waiter is dropped before the
    /// caller releases its own `LockGuard`.
    #[cfg(test)]
    pub(crate) async fn cancel_and_wait(&self, id: &BoxID, run: BoxRun) {
        if let Some(exit) = self.begin_cancel(id, run) {
            exit.wait().await;
        }
    }

    /// Called under lifecycle admission, after signals from any earlier stop.
    fn reserve_exit(
        &self,
        id: &BoxID,
        run: BoxRun,
        shim: PidRecord,
        shutdown: &CancellationToken,
    ) -> bool {
        let mut registry = self.registry.lock();
        let key = (id.clone(), run);
        if registry
            .runs
            .get(&key)
            .is_some_and(|run| run.shutdown.is_none())
        {
            return false;
        }
        let observed = registry
            .observed_exits
            .entry(key)
            .or_insert_with(|| ObservedExit {
                shim,
                child: ProcessMonitor::from_record(shim).waitable_child(),
            });
        // Shutdown may have drained existing reservations before this one arrived.
        if shutdown.is_cancelled()
            && let Some(child) = observed.child.take()
        {
            child.reap_exited_child();
        }
        true
    }

    /// The watcher outlives individual SDK handles. A later PID file must
    /// never replace an admitted fingerprint for the same run.
    pub(crate) fn verified_shim(&self, id: &BoxID, run: BoxRun) -> Option<PidRecord> {
        self.tracked_shim(id, run)
            .filter(|shim| shim.start_time.is_some())
    }

    pub(crate) fn tracked_shim(&self, id: &BoxID, run: BoxRun) -> Option<PidRecord> {
        let registry = self.registry.lock();
        let key = (id.clone(), run);
        registry
            .observed_exits
            .get(&key)
            .map(|exit| exit.shim)
            .or_else(|| registry.runs.get(&key).map(|entry| entry.shim))
    }

    pub(crate) fn exit_observed(&self, id: &BoxID, run: BoxRun) -> bool {
        let registry = self.registry.lock();
        let key = (id.clone(), run);
        registry.runs.get(&key).is_some_and(|run| run.exit_seen)
            || registry.observed_exits.contains_key(&key)
    }

    /// A missing or superseded row can settle a report without a stop commit.
    /// A stale facade or shutdown can leave the run persisted with its released PID.
    fn finish_exit_report(
        &self,
        id: &BoxID,
        run: BoxRun,
        settled: bool,
        shutdown: &CancellationToken,
    ) {
        let mut registry = self.registry.lock();
        let key = (id.clone(), run);
        if let Some(child) = registry
            .observed_exits
            .get_mut(&key)
            .and_then(|exit| exit.child.take())
        {
            child.reap_exited_child();
        }
        if settled && !shutdown.is_cancelled() {
            registry.observed_exits.remove(&key);
        }
    }

    pub(crate) fn reap_pending_exits(&self) {
        for child in self
            .registry
            .lock()
            .observed_exits
            .values_mut()
            .filter_map(|exit| exit.child.take())
        {
            child.reap_exited_child();
        }
    }

    pub(crate) fn reap_committed_exit(&self, id: &BoxID, run: BoxRun) {
        let key = (id.clone(), run);
        let mut registry = self.registry.lock();
        let child = registry
            .observed_exits
            .remove(&key)
            .map(|exit| exit.child)
            .unwrap_or_else(|| {
                Some(match registry.runs.get(&key) {
                    Some(watched) => ProcessMonitor::from_record(watched.shim),
                    None => ProcessMonitor::new(run.pid),
                })
            });
        if let Some(child) = child {
            child.reap_exited_child();
        }
    }

    #[cfg(test)]
    pub(crate) fn is_watching(&self, id: &BoxID) -> bool {
        self.registry
            .lock()
            .runs
            .keys()
            .any(|(watched, _)| watched == id)
    }

    #[cfg(test)]
    pub(crate) fn live_tasks(&self) -> usize {
        self.registry
            .lock()
            .executor
            .as_ref()
            .map_or(0, |executor| executor.metrics().num_alive_tasks())
    }
}

// One thread drives every watched run in this native runtime. The shutdown
// token lets the thread finish even if the last owner drops on the thread itself.
fn start_executor(shutdown: CancellationToken, tasks: TaskTracker) -> std::io::Result<Handle> {
    let (ready, started) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("boxlite-watchers".into())
        .spawn(move || {
            let executor = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            match executor {
                Ok(executor) => {
                    if ready.send(Ok(executor.handle().clone())).is_ok() {
                        executor.block_on(async {
                            shutdown.cancelled().await;
                            // Exit reports waiting behind a stop must keep the PID reserved
                            // until the stop releases lifecycle admission.
                            tasks.close();
                            tasks.wait().await;
                        });
                    }
                }
                Err(error) => {
                    let _ = ready.send(Err(error));
                }
            }
        })?;
    started.recv().map_err(std::io::Error::other)?
}

// The task owns its entry through exit cleanup, including cancellation before its first poll.
struct WatchRegistration {
    watchers: Arc<BoxWatchers>,
    key: (BoxID, BoxRun),
    done: CancellationToken,
}

impl Drop for WatchRegistration {
    fn drop(&mut self) {
        let mut registry = self.watchers.registry.lock();
        // Runtime shutdown can cancel observation before the stop commits.
        // Keep the identity until synchronous cleanup has had its turn.
        if !registry.runs.get(&self.key).is_some_and(|run| {
            !run.exit_seen
                && run.shim.start_time.is_some()
                && run
                    .shutdown
                    .as_ref()
                    .is_some_and(CancellationToken::is_cancelled)
        }) {
            registry.runs.remove(&self.key);
        }
        drop(registry);
        self.done.cancel();
    }
}

/// A single task that observes one box's process for its whole life.
pub(crate) struct BoxWatcher {
    // Keep the descriptor opened at registration through exit and cleanup.
    locker: Arc<dyn Locker>,
    watchers: Arc<BoxWatchers>,
    run: BoxRun,
    shim: PidRecord,
    /// Weak, and load-bearing. The task parks on the shim for the box's life, and
    /// `RuntimeImpl::Drop` runs `shutdown_sync` to kill shims. A strong `Arc`
    /// would deadlock the two — Drop cannot run until the task lets go, and the
    /// task does not let go until the shim dies, which is Drop's job — leaking
    /// VMs. Both arms upgrade it when they need to persist.
    runtime: Weak<RuntimeImpl>,
    shutdown: CancellationToken,
    committed_stop: CancellationToken,
    box_id: BoxID,
    /// `None` ⇒ exit-only watcher. `Some` ⇒ also probe the guest's health.
    health: Option<HealthProbe>,
}

impl BoxWatcher {
    /// Build a watcher for `box`'s shim. `health` is `Some` only when the box has
    /// a HEALTHCHECK and a reachable guest (the caller supplies the probe).
    pub(crate) fn new(
        bx: &BoxImpl,
        run: BoxRun,
        shim: Option<PidRecord>,
        locker: Arc<dyn Locker>,
        health: Option<HealthProbe>,
    ) -> Self {
        Self {
            run,
            shim: shim.unwrap_or(PidRecord {
                pid: run.pid,
                start_time: None,
            }),
            locker,
            watchers: bx.runtime.watchers.clone(),
            runtime: Arc::downgrade(&bx.runtime),
            shutdown: bx.runtime.shutdown_token.child_token(),
            committed_stop: CancellationToken::new(),
            box_id: bx.config.id.clone(),
            health,
        }
    }

    /// Spawn the watcher onto the current tokio runtime. Must be called from a
    /// tokio context.
    #[cfg(test)]
    pub(crate) fn spawn(self) -> JoinHandle<()> {
        tokio::spawn(self.run())
    }

    async fn run(mut self) {
        let shim = ProcessMonitor::from_record(self.shim);
        // Cloned so the nested probe select can watch shim-exit/cancellation with
        // locals while `on_health_tick` borrows `self` mutably.
        let shutdown = self.shutdown.clone();
        // Copied out so the sleep future borrows nothing of `self`. Cleared once
        // the box is unhealthy: stop *probing*, but keep watching for exit.
        let mut interval = self.health.as_ref().map(|h| h.interval);

        loop {
            tokio::select! {
                biased;
                // A committed stop or native runtime shutdown ends observation.
                _ = shutdown.cancelled() => return,
                _ = shim.observe_exit() => {
                    self.on_shim_exit().await;
                    return;
                }
                // Disabled (never fires) when there is no probe, degenerating to a
                // pure exit watcher.
                _ = tick(interval) => {
                    // Keep shim-exit and cancellation live *while* probing: a shim
                    // that dies mid-probe must still be recorded, not mistaken for a
                    // health failure and left Running forever.
                    tokio::select! {
                        biased;
                        _ = shutdown.cancelled() => return,
                        _ = shim.observe_exit() => {
                            self.on_shim_exit().await;
                            return;
                        }
                        flow = self.on_health_tick() => {
                            // Unhealthy: stop probing, keep observing the shim.
                            if flow.is_break() {
                                interval = None;
                            }
                        }
                    }
                }
            }
        }
    }

    /// Report process exit; BoxImpl owns state changes and configured cleanup.
    async fn on_shim_exit(&mut self) {
        if self.committed_stop.is_cancelled() {
            return;
        }
        const FIRST_RETRY: Duration = Duration::from_millis(250);
        let mut delay = FIRST_RETRY;
        let run = self.run;
        if let Some(entry) = self
            .watchers
            .registry
            .lock()
            .runs
            .get_mut(&(self.box_id.clone(), run))
        {
            entry.exit_seen = true;
        }
        loop {
            // A committed stop/removal has already persisted terminal state and
            // reaped the shim, so exit immediately without queueing on or taking
            // the lifecycle lock. After the last runtime owner finishes
            // synchronous teardown, no stop can signal this PID; settle any
            // waitable child even if a locker survives.
            let admission = tokio::select! {
                biased;
                _ = self.committed_stop.cancelled() => return,
                guard = LockGuard::new_async(self.locker.as_ref()) => Some(guard),
                _ = self.watchers.runtime_dropped.cancelled() => None,
            };
            if !self
                .watchers
                .reserve_exit(&self.box_id, run, self.shim, &self.shutdown)
            {
                return;
            }
            let (Some(admission), Some(runtime)) = (admission, self.runtime.upgrade()) else {
                return;
            };
            let result = runtime
                .apply_box_observation(
                    &self.box_id,
                    run,
                    BoxEvent::Exited {
                        health_checked: self.health.is_some(),
                        admission,
                    },
                )
                .await;
            match result {
                Ok(_) | Err(BoxliteError::Stopped(_)) => {
                    self.watchers.finish_exit_report(
                        &self.box_id,
                        run,
                        result.is_ok(),
                        &runtime.shutdown_token,
                    );
                    return;
                }
                Err(error @ (BoxliteError::Database(_) | BoxliteError::NotFound(_))) => {
                    if delay == FIRST_RETRY {
                        tracing::warn!(box_id = %self.box_id, %error, "Retrying box exit observation");
                    }
                }
                Err(error) => {
                    tracing::warn!(box_id = %self.box_id, %error, "Failed to report box exit");
                    return;
                }
            }
            // The native runtime must be able to shut down during a database outage.
            drop(runtime);
            tokio::select! {
                _ = self.shutdown.cancelled() => return,
                _ = tokio::time::sleep(delay) => {}
            }
            delay = (delay * 2).min(Duration::from_secs(5));
        }
    }

    async fn on_health_tick(&mut self) -> std::ops::ControlFlow<()> {
        use std::ops::ControlFlow::{Break, Continue};
        let Some(probe) = self.health.as_mut() else {
            return Continue(());
        };
        let outcome = probe.check().await;
        let healthy = match outcome {
            Probe::Skipped => return Continue(()),
            Probe::Healthy => true,
            Probe::Failed => false,
        };
        let retries = probe.retries;
        if self.shutdown.is_cancelled() {
            return Break(());
        }
        let Some(runtime) = self.runtime.upgrade() else {
            return Break(());
        };
        match runtime
            .apply_box_observation(
                &self.box_id,
                self.run,
                BoxEvent::Health { healthy, retries },
            )
            .await
        {
            Ok(Some(status)) => {
                if status.state == HealthState::Unhealthy {
                    Break(())
                } else {
                    Continue(())
                }
            }
            Ok(None) => Break(()),
            Err(error) => {
                tracing::warn!(box_id = %self.box_id, %error, "Failed to report box health");
                Continue(())
            }
        }
    }
}

/// The health arm's future: sleep one interval, or — with no probe — never fire.
async fn tick(interval: Option<Duration>) {
    match interval {
        Some(interval) => tokio::time::sleep(interval).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod cancel_race_tests {
    use super::*;
    use crate::runtime::options::{BoxOptions, BoxliteOptions};

    struct ReapOnDrop(std::process::Child);

    impl Drop for ReapOnDrop {
        fn drop(&mut self) {
            let _ = self.0.wait();
        }
    }

    async fn create_exited_running_box(
        runtime: &Arc<RuntimeImpl>,
    ) -> (Arc<BoxImpl>, BoxRun, Arc<dyn Locker>, ReapOnDrop) {
        let handle = runtime
            .create(
                BoxOptions {
                    detach: true,
                    auto_delete: Some(0),
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();
        let bx = handle
            .box_backend
            .clone()
            .as_any_arc()
            .downcast::<BoxImpl>()
            .ok()
            .unwrap();
        let process = std::process::Command::new("true").spawn().unwrap();
        let pid = process.id();
        // Wait until the child is waitable without reaping it, pinning the PID so
        // it cannot be recycled before remove_box(..., force=true) completes.
        // SAFETY: waitid writes into info for this test's own child process.
        let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::uninit();
        let wait_rc = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        assert_eq!(wait_rc, 0, "{}", std::io::Error::last_os_error());
        let child = ReapOnDrop(process);
        let started_at = {
            let mut state = bx.state.write();
            state.mark_started();
            state.status = BoxStatus::Running;
            state.pid = Some(pid);
            runtime.box_manager.save_box(bx.id(), &state).unwrap();
            state.started_at
        };
        let locker = runtime
            .lock_manager
            .retrieve(bx.state.read().lock_id.unwrap())
            .unwrap();
        (bx, BoxRun { pid, started_at }, locker, child)
    }

    #[tokio::test]
    async fn stop_cancel_releases_lock_gate_before_immediate_remove() {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: home.path().to_owned(),
            ..Default::default()
        })
        .unwrap();

        for round in 0..50 {
            let (bx, run, locker, _child) = create_exited_running_box(&runtime).await;
            let stop_guard = LockGuard::new_async(locker.as_ref()).await;

            // Arm the real watcher on the background watcher executor while stop holds the lock.
            bx.watch_running_box().unwrap();

            // Wait until the watcher observes exit and enters on_shim_exit() -> LockGuard::new_async.
            timeout(Duration::from_secs(5), async {
                while !runtime.watchers.exit_observed(bx.id(), run) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("watcher must observe exited shim");
            // Give the watcher thread a moment to park inside LockGuard::new_async.
            tokio::time::sleep(Duration::from_millis(5)).await;

            // Simulate stop_inner() committing and cancelling the watcher before releasing the lock.
            runtime.watchers.cancel_and_wait(bx.id(), run).await;
            drop(stop_guard);

            // Simulate immediate remove(..., force=true) right after stop() returns.
            let try_guard = LockGuard::try_new(locker.as_ref());
            assert!(
                try_guard.is_some(),
                "round {round}: immediate LockGuard::try_new failed after stop cancelled watcher \
                 (box {} has an operation in progress; retry removal)",
                bx.id()
            );
            drop(try_guard);
            runtime.remove_box(bx.id(), true).unwrap();
        }
    }

    #[tokio::test]
    async fn on_shim_exit_drops_lock_waiter_immediately_on_committed_stop() {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: home.path().to_owned(),
            ..Default::default()
        })
        .unwrap();

        for round in 0..50 {
            let (bx, run, locker, _child) = create_exited_running_box(&runtime).await;
            let mut watcher = BoxWatcher::new(&bx, run, None, locker.clone(), None);
            let committed_stop = watcher.committed_stop.clone();

            let stop_guard = LockGuard::new_async(locker.as_ref()).await;
            let mut exit = Box::pin(watcher.on_shim_exit());
            assert!(
                futures::poll!(&mut exit).is_pending(),
                "round {round}: watcher must park on LockGuard::new_async while stop holds admission"
            );

            // Cancel while stop still holds admission; on_shim_exit must exit immediately
            // and drop its queued RwLock waiter.
            committed_stop.cancel();
            assert!(
                futures::poll!(&mut exit).is_ready(),
                "round {round}: on_shim_exit must return immediately after committed_stop.cancel()"
            );

            drop(stop_guard);
            let try_guard = LockGuard::try_new(locker.as_ref());
            assert!(
                try_guard.is_some(),
                "round {round}: LockGuard::try_new must succeed immediately once stop releases admission"
            );
            drop(try_guard);
            runtime.remove_box(bx.id(), true).unwrap();
        }
    }

    #[tokio::test]
    async fn begin_cancel_allows_sync_removal_before_waiting_watcher_exit() {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: home.path().to_owned(),
            ..Default::default()
        })
        .unwrap();

        let (bx, run, locker, _child) = create_exited_running_box(&runtime).await;
        let box_dir = bx.layout.root().to_path_buf();
        std::fs::create_dir_all(&box_dir).unwrap();
        let stop_guard = LockGuard::new_async(locker.as_ref()).await;

        bx.watch_running_box().unwrap();
        timeout(Duration::from_secs(5), async {
            while !runtime.watchers.exit_observed(bx.id(), run) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("watcher must observe exited shim");
        tokio::time::sleep(Duration::from_millis(5)).await;

        // Notify watcher synchronously, commit Stopped state + synchronous removal
        // with no .await in between, and only then wait for the watcher task to exit.
        {
            let mut state = bx.state.write();
            state.status = BoxStatus::Stopped;
            state.pid = None;
            runtime.box_manager.save_box(bx.id(), &state).unwrap();
        }
        runtime.watchers.reap_committed_exit(bx.id(), run);
        let exit = runtime
            .watchers
            .begin_cancel(bx.id(), run)
            .expect("watcher must be registered");
        assert!(box_dir.exists());
        runtime.remove_box_locked(bx.id(), false).unwrap();
        assert!(!box_dir.exists());

        exit.wait().await;
        assert!(!runtime.watchers.is_watching(bx.id()));

        drop(stop_guard);
        assert!(LockGuard::try_new(locker.as_ref()).is_some());
    }
}
