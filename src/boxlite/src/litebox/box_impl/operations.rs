//! Lifecycle admission, state refresh, and observer reports for one box.

use super::*;
use crate::lock::LockGuard;
use crate::runtime::rt_impl::RuntimeImpl;

#[derive(Clone, Copy)]
pub(crate) struct BoxRun {
    pub pid: u32,
    pub started_at: Option<chrono::DateTime<chrono::Utc>>,
}

pub(crate) enum BoxEvent {
    Exited { health_checked: bool },
    Health { healthy: bool, retries: u32 },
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
        let locker = self.operation_locker()?;
        let _guard = LockGuard::new_async(locker.as_ref()).await;
        self.refresh_state()?;
        operation.await
    }

    fn operation_locker(&self) -> BoxliteResult<Arc<dyn crate::lock::Locker>> {
        let lock_id = self.state.read().lock_id.ok_or_else(|| {
            BoxliteError::Internal(format!("box {} is missing lock_id", self.id()))
        })?;
        self.runtime.lock_manager.retrieve(lock_id)
    }

    async fn with_observation_admission<F, R>(
        &self,
        guard: LockGuard<'_>,
        operation: F,
    ) -> BoxliteResult<R>
    where
        F: Future<Output = BoxliteResult<R>>,
    {
        let current = self.runtime.box_manager.update_box(self.id())?;
        if current.lock_id != Some(guard.id()) {
            return Err(BoxliteError::Stopped("Box lifecycle lock changed".into()));
        }
        self.refresh_to(current)?;
        operation.await
    }

    /// Bring this handle's state in line with the persisted one. The caller
    /// holds the box's lifecycle lock, so nothing can move the lifecycle on
    /// between this read and the operation that follows it.
    pub(super) fn refresh_state(&self) -> BoxliteResult<crate::runtime::types::BoxState> {
        self.refresh_to(self.runtime.box_manager.update_box(self.id())?)
    }

    fn refresh_to(&self, current: BoxState) -> BoxliteResult<BoxState> {
        {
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
        }
        Ok(current)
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

    pub(crate) async fn apply_observation(
        &self,
        run: BoxRun,
        event: BoxEvent,
    ) -> BoxliteResult<Option<super::super::HealthStatus>> {
        let locker = self.operation_locker()?;
        let guard = LockGuard::new_async(locker.as_ref()).await;
        self.apply_admitted_observation(run, event, guard).await
    }

    pub(crate) async fn apply_admitted_observation(
        &self,
        run: BoxRun,
        event: BoxEvent,
        guard: LockGuard<'_>,
    ) -> BoxliteResult<Option<super::super::HealthStatus>> {
        let (health, commit) = self
            .with_observation_admission(guard, async {
                let current = self.state.read().clone();
                if self.runtime.shutdown_token.is_cancelled()
                    || current.started_at != run.started_at
                    || (current.status.is_active() && current.pid != Some(run.pid))
                {
                    return Ok((None, StopCommit::Settled));
                }
                match event {
                    BoxEvent::Exited { health_checked } => {
                        let commit = self.finish_stop(StopReason::Exited { health_checked })?;
                        Ok((None, commit))
                    }
                    BoxEvent::Health { healthy, retries } => {
                        if self.shutdown_token.is_cancelled()
                            || current.status != BoxStatus::Running
                        {
                            return Ok((None, StopCommit::Settled));
                        }
                        let mut state = self.state.write();
                        if healthy {
                            if state.health_status.state == crate::HealthState::Healthy
                                && state.health_status.failures == 0
                            {
                                return Ok((Some(state.health_status), StopCommit::Settled));
                            }
                            state.mark_health_check_success();
                        } else {
                            tracing::warn!(box_id = %self.id(), "Health check probe failed");
                            state.mark_health_check_failure(retries);
                        }
                        self.runtime.box_manager.save_box(self.id(), &state)?;
                        Ok((Some(state.health_status), StopCommit::Settled))
                    }
                }
            })
            .await?;
        if matches!(commit, StopCommit::Remove) {
            self.complete_exit_cleanup().await?;
        }
        Ok(health)
    }
}
