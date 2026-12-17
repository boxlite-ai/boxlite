//! Serialize ordinary replacements with Box lifecycle operations.
use super::*;
use crate::db::SaveError;
use crate::lock::OwnedLockGuard;
use crate::runtime::options::OutboundNetworkConfig;
use crate::util::{PidFileReader, ProcessIdentity};

#[derive(Clone, Copy)]
pub(super) enum HandleOrigin {
    Local,
    Recovered(Option<BoxRun>),
}

impl HandleOrigin {
    pub(super) fn from_state(state: &BoxState) -> Self {
        if state.status == BoxStatus::Running {
            Self::Recovered(BoxRun::from_state(state))
        } else {
            Self::Local
        }
    }

    fn check(self, current: &BoxState, pid_file: &std::path::Path) -> BoxliteResult<()> {
        let Self::Recovered(original) = self else {
            return Ok(());
        };
        if let Some(run) = original
            && Some(run) == BoxRun::from_state(current)
            && matches!(PidFileReader::at(pid_file).process_identity(),
                ProcessIdentity::Verified(pid) | ProcessIdentity::Legacy(pid) if pid == run.pid)
        {
            return Ok(());
        }
        Err(BoxliteError::Stopped(
            "cannot verify the original running Box".into(),
        ))
    }
}

impl BoxImpl {
    fn outbound_backend(&self, current: &BoxState) -> BoxliteResult<Arc<dyn NetworkBackend>> {
        let network = if let Some(live) = self.live.get() {
            live.network.clone()
        } else if matches!(self.origin, HandleOrigin::Recovered(Some(_))) {
            // The control socket is independent of guest attachment and health monitoring.
            crate::litebox::init::build_network_backend(
                &self.config.options,
                &self.layout,
                &self.runtime,
                current.outbound_policy.as_ref(),
            )?
            .map(Arc::from)
        } else {
            return Err(BoxliteError::Stopped("no active VM on this handle".into()));
        };
        network.ok_or_else(|| BoxliteError::Unsupported("box networking is disabled".into()))
    }

    pub(super) async fn apply_outbound(&self, policy: OutboundNetworkConfig) -> BoxliteResult<()> {
        policy.validate()?;
        let lock_id = self.state.read().lock_id.ok_or_else(|| {
            BoxliteError::Internal(format!("box {} is missing lock_id", self.id()))
        })?;
        let guard = OwnedLockGuard::new_async(self.runtime.lock_manager.retrieve(lock_id)?).await;
        let store = self.runtime.box_manager.store().clone();
        let id = self.id().to_string();
        let origin = self.origin;
        let pid_file = self.layout.pid_file_path();
        let (store, id, current, control) = tokio::task::spawn_blocking(move || {
            let (current, control) = store.prepare_outbound(&id, false)?;
            origin.check(&current, &pid_file)?;
            Ok::<_, BoxliteError>((store, id, current, control))
        })
        .await
        .map_err(|error| BoxliteError::Database(format!("outbound preflight failed: {error}")))??;
        if self.shutdown_token.is_cancelled()
            || current.status != BoxStatus::Running
            || BoxRun::from_state(&current)
                .is_some_and(|run| self.runtime.watchers.exit_observed(self.id(), run))
        {
            return Err(BoxliteError::InvalidState(
                "outbound policy updates require a running box".into(),
            ));
        }
        self.refresh_cached_state(&current)?;
        let backend = self.outbound_backend(&current)?;
        let previous = match backend.outbound().await {
            Ok(value) => Some(value),
            Err(BoxliteError::Network(message)) if message == crate::net::NIC_UNCERTAIN => None,
            Err(error) => return Err(error),
        };
        let state = self.state.clone();
        #[cfg(test)]
        let pause = self.outbound_before_persist.clone();

        // Cancellation detaches the caller. The writer retains admission through any rollback.
        tokio::spawn(async move {
            backend.set_outbound(&policy).await?;
            #[cfg(test)]
            if let Some(barrier) = pause {
                barrier.wait().await;
                barrier.wait().await;
            }
            let (result, policy, _guard) = tokio::task::spawn_blocking(move || {
                let result = store.persist_outbound(&id, &policy, &current, control.as_deref());
                (result, policy, guard)
            })
            .await
            .map_err(|error| {
                BoxliteError::Database(format!("outbound save is uncertain: {error}"))
            })?;
            match result {
                Ok(()) => {
                    state.write().outbound_policy = Some(policy);
                    Ok(())
                }
                Err(SaveError::NotApplied(error)) => {
                    if let Some(prior) = previous.filter(|p| p.validate().is_ok())
                        && backend.set_outbound(&prior).await.is_ok()
                    {
                        return Err(error);
                    }
                    Err(BoxliteError::InvalidState(format!(
                        "outbound persistence failed ({error}); live policy is uncertain"
                    )))
                }
                Err(unknown) => Err(unknown.error()),
            }
        })
        .await
        .map_err(|error| {
            BoxliteError::InvalidState(format!("outbound update is uncertain: {error}"))
        })?
    }
}
