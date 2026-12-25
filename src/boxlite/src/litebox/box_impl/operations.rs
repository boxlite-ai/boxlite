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

    // The watcher may have waited for admission while the shim record changed.
    pub(super) fn check_exit_identity(&self, run: BoxRun) -> BoxliteResult<()> {
        if let Some(expected) = self.runtime.watchers.verified_shim(self.id(), run)
            && crate::util::PidFileReader::at(self.layout.pid_file_path()).read()? != expected
        {
            return Err(BoxliteError::InvalidState(
                "shim identity changed before cleanup".into(),
            ));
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
                    self.check_exit_identity(run)?;
                }
                if cfg!(target_os = "linux")
                    && current.status.is_active()
                    && self.config.options.detach
                    && self.config.options.advanced.security.jailer_enabled
                {
                    crate::jailer::reap_box_and_verify_empty_if_available(
                        self.id(),
                        std::time::Duration::from_secs(5),
                    )
                    .await?;
                    self.check_exit_identity(run)?;
                    if self.runtime.shutdown_token.is_cancelled() {
                        return Ok(None);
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
