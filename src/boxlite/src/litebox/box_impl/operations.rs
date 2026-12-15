//! Lifecycle admission, state refresh, and observer reports for one box.

use super::*;
use crate::lock::LockGuard;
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
        self.with_operation_lock(async {
            self.refresh_state()?;
            operation.await
        })
        .await
    }

    /// Acquires lifecycle admission for callers that refresh state through their own read path.
    pub(super) async fn with_operation_lock<F, R>(&self, operation: F) -> BoxliteResult<R>
    where
        F: Future<Output = BoxliteResult<R>>,
    {
        let lock_id = self.state.read().lock_id.ok_or_else(|| {
            BoxliteError::Internal(format!("box {} is missing lock_id", self.id()))
        })?;
        let locker = self.runtime.lock_manager.retrieve(lock_id)?;
        let _guard = LockGuard::new_async(locker.as_ref()).await;
        operation.await
    }

    /// Bring this handle's state in line with the persisted one. The caller
    /// holds the box's lifecycle lock, so nothing can move the lifecycle on
    /// between this read and the operation that follows it.
    pub(super) fn refresh_state(&self) -> BoxliteResult<crate::runtime::types::BoxState> {
        let current = self.runtime.box_manager.update_box(self.id())?;
        self.refresh_cached_state(&current)?;
        Ok(current)
    }

    pub(super) fn refresh_cached_state(&self, current: &BoxState) -> BoxliteResult<()> {
        let mut state = self.state.write();
        let live_initialized = self.live.initialized();
        let vm_owned = live_initialized || self.vm_owned.load(Ordering::Acquire);
        if vm_owned
            && ((current.status == BoxStatus::VmReady
                && (live_initialized
                    || state.status != BoxStatus::VmReady
                    || state.pid != current.pid))
                || (current.status == BoxStatus::Running
                    && (state.status != BoxStatus::Running
                        || state.pid != current.pid
                        || state.started_at != current.started_at)))
        {
            return Err(BoxliteError::Stopped(
                "Box handle belongs to an earlier VM; use runtime.get()".into(),
            ));
        }
        *state = current.clone();
        Ok(())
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
                let commit = self.finish_stop(StopReason::Exited { health_checked })?;
                // Drop any Stage 1 PreparedVm (including Linux BindMountHandle)
                // before releasing admission and running auto-remove cleanup.
                let _ = self.prepared_vm.lock().await.take();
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
