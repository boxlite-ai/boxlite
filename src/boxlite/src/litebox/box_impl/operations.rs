//! Lifecycle admission, state refresh, and observer reports for one box.

use super::*;
use crate::lock::{LockGuard, OwnedLockGuard};
use crate::runtime::rt_impl::RuntimeImpl;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct BoxRun {
    pub pid: u32,
    pub started_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl BoxRun {
    pub(crate) fn from_state(state: &BoxState) -> Option<Self> {
        Some(Self {
            pid: state.pid?,
            started_at: state.started_at,
        })
    }
}

pub(crate) enum BoxEvent<'a> {
    Exited {
        health_checked: bool,
        // Acquired before reserving the exited child.
        admission: LockGuard<'a>,
    },
    Health {
        healthy: bool,
        retries: u32,
    },
}

pub(super) enum StopReason {
    Requested,
    Exited { health_checked: bool },
}

pub(super) enum StopCommit {
    Settled,
    Remove,
}

impl BoxImpl {
    pub(crate) async fn with_operation<F, R>(&self, operation: F) -> BoxliteResult<R>
    where
        F: Future<Output = BoxliteResult<R>>,
    {
        let _guard = self.enter_operation().await?;
        operation.await
    }

    pub(super) async fn enter_operation(&self) -> BoxliteResult<OwnedLockGuard> {
        let guard = self.acquire_operation_lock().await?;
        self.refresh_state()?;
        Ok(guard)
    }

    /// Acquire the box's exclusive lifecycle lock as an owned guard so it can be
    /// transferred into `CleanupGuard` / `CleanupPayload` and held until rollback
    /// finishes.
    pub(super) async fn acquire_operation_lock(&self) -> BoxliteResult<OwnedLockGuard> {
        let lock_id = self.state.read().lock_id.ok_or_else(|| {
            BoxliteError::Internal(format!("box {} is missing lock_id", self.id()))
        })?;
        let locker = self.runtime.lock_manager.retrieve(lock_id)?;
        Ok(OwnedLockGuard::new_async(locker).await)
    }

    /// Bring this handle's state in line with the persisted one. The caller
    /// holds the box's lifecycle lock, so nothing can move the lifecycle on
    /// between this read and the operation that follows it.
    pub(super) fn refresh_state(&self) -> BoxliteResult<crate::runtime::types::BoxState> {
        let current = self.runtime.box_manager.update_box(self.id())?;
        self.refresh_cached_state(&current)
    }

    pub(super) fn refresh_cached_state(&self, current: &BoxState) -> BoxliteResult<BoxState> {
        let mut state = self.state.write();
        if self.live.initialized()
            && current.status == BoxStatus::Running
            && (state.status != BoxStatus::Running
                || state.pid != current.pid
                || state.started_at != current.started_at)
        {
            return Err(BoxliteError::Stopped(
                "Box handle belongs to an earlier VM; use runtime.get()".into(),
            ));
        }
        *state = current.clone();
        Ok(current.clone())
    }

    pub(crate) fn try_with_operation<F, R>(
        runtime: &RuntimeImpl,
        id: &BoxID,
        operation: F,
    ) -> BoxliteResult<R>
    where
        F: FnOnce() -> BoxliteResult<R>,
    {
        let locker = runtime.box_locker(id)?;
        let _guard = locker
            .as_ref()
            .map(|locker| {
                LockGuard::try_new(locker.as_ref()).ok_or_else(|| {
                    BoxliteError::InvalidState(format!(
                        "box {id} has an operation in progress; retry removal"
                    ))
                })
            })
            .transpose()?;
        operation()
    }

    pub(super) async fn verify_exited_run(&self, run: BoxRun) -> BoxliteResult<()> {
        let captured = self.runtime.watchers.tracked_shim(self.id(), run);
        let record = crate::util::PidFileReader::at(self.layout.pid_file_path()).read();
        if let Ok(record) = &record
            && (record.pid != run.pid
                || captured.is_some_and(|shim| shim.start_time.is_some() && *record != shim))
        {
            return Err(BoxliteError::InvalidState(
                "shim identity changed before cleanup".into(),
            ));
        }
        if captured.is_some_and(|shim| shim.start_time.is_some()) {
            record
                .as_ref()
                .map_err(|error| BoxliteError::InvalidState(error.to_string()))?;
        }
        #[cfg(target_os = "linux")]
        if self.config.options.detach && self.config.options.advanced.security.jailer_enabled {
            let launcher = record?;
            let lock_id = self.state.read().lock_id;
            let shutdown = &self.runtime.shutdown_token;
            let current = || {
                self.runtime
                    .box_manager
                    .update_box(self.id())
                    .is_ok_and(|state| {
                        state.status.is_active()
                            && state.lock_id == lock_id
                            && BoxRun::from_state(&state) == Some(run)
                    })
                    && crate::util::PidFileReader::at(self.layout.pid_file_path())
                        .read()
                        .ok()
                        == Some(launcher)
            };
            // An explicit stop can finish an empty sandbox after shutdown.
            // Never signal survivors once the runtime has begun shutting down.
            let may_signal = || !shutdown.is_cancelled() && current();
            crate::jailer::detached::settle(self.id(), &self.layout, launcher, may_signal)
                .await.map_err(|e| BoxliteError::InvalidState(format!(
                    "cannot verify detached sandbox exit: {e}. Check process visibility and retry stop"
                )))?;
            if !current() {
                return Err(BoxliteError::InvalidState(
                    "run changed during cleanup".into(),
                ));
            }
        }
        Ok(())
    }

    pub(crate) async fn apply_observation(
        &self,
        run: BoxRun,
        event: BoxEvent<'_>,
    ) -> BoxliteResult<Option<super::super::HealthStatus>> {
        match event {
            BoxEvent::Exited {
                health_checked,
                admission,
            } => {
                let locker = admission.locker();
                let current = self.refresh_state()?;
                if self.runtime.shutdown_token.is_cancelled()
                    || current.lock_id != Some(locker.id())
                    || current.started_at != run.started_at
                    || (current.status.is_active() && current.pid != Some(run.pid))
                {
                    return Ok(None);
                }
                if current.status.is_active() {
                    self.verify_exited_run(run).await?;
                    if self.runtime.shutdown_token.is_cancelled() {
                        return Err(BoxliteError::InvalidState(
                            "runtime shut down during exit observation".into(),
                        ));
                    }
                }
                let commit = self.finish_stop(StopReason::Exited { health_checked })?;
                if current.status.is_active() {
                    self.runtime.watchers.reap_committed_exit(self.id(), run);
                }
                // Cleanup waits for disk admission before retaking this lifecycle lock.
                drop(admission);
                if matches!(commit, StopCommit::Remove)
                    && let Err(error) = self.complete_exit_cleanup(locker).await
                    && !matches!(error, BoxliteError::NotFound(_) | BoxliteError::Stopped(_))
                {
                    tracing::warn!(box_id = %self.id(), %error, "Failed to clean up exited box");
                }
                Ok(None)
            }
            BoxEvent::Health { healthy, retries } => {
                self.with_operation(async {
                    let mut state = self.state.write();
                    if self.runtime.shutdown_token.is_cancelled()
                        || state.status != BoxStatus::Running
                        || BoxRun::from_state(&state) != Some(run)
                    {
                        return Ok(None);
                    }
                    if healthy {
                        if state.health_status.state == crate::HealthState::Healthy
                            && state.health_status.failures == 0
                        {
                            return Ok(Some(state.health_status));
                        }
                        state.mark_health_check_success();
                    } else {
                        tracing::warn!(box_id = %self.id(), "Health check probe failed");
                        state.mark_health_check_failure(retries);
                    }
                    self.runtime.box_manager.save_box(self.id(), &state)?;
                    Ok(Some(state.health_status))
                })
                .await
            }
        }
    }
}
