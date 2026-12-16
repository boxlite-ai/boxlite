//! Serialize ordinary replacements with Box lifecycle operations.
use super::*;
use crate::db::SaveError;
use crate::lock::OwnedLockGuard;
use crate::runtime::options::OutboundNetworkConfig;

impl BoxImpl {
    pub(super) async fn apply_outbound(&self, policy: OutboundNetworkConfig) -> BoxliteResult<()> {
        policy.validate()?;
        let lock_id = self.state.read().lock_id.ok_or_else(|| {
            BoxliteError::Internal(format!("box {} is missing lock_id", self.id()))
        })?;
        let guard = OwnedLockGuard::new_async(self.runtime.lock_manager.retrieve(lock_id)?).await;
        let current = self.refresh_state()?;
        if self.shutdown_token.is_cancelled()
            || current.status != BoxStatus::Running
            || BoxRun::from_state(&current)
                .is_some_and(|run| self.runtime.watchers.exit_observed(self.id(), run))
        {
            return Err(BoxliteError::InvalidState(
                "outbound policy updates require a running box".into(),
            ));
        }
        let store = self.runtime.box_manager.store().clone();
        let id = self.id().to_string();
        let control = store.prepare_outbound(&id, false)?;
        let live = self.existing_live_state_locked().await?;
        let backend = live
            .network
            .clone()
            .ok_or_else(|| BoxliteError::Unsupported("box networking is disabled".into()))?;
        let previous = match backend.outbound().await {
            Ok(value) => Some(value),
            Err(BoxliteError::Network(message)) if message == crate::net::NIC_UNCERTAIN => None,
            Err(error) => return Err(error),
        };
        let saved_denies = current.outbound_policy.as_ref().map_or_else(
            || {
                self.config
                    .options
                    .deny_net
                    .as_ref()
                    .is_some_and(|d| !d.is_empty())
            },
            OutboundNetworkConfig::has_denies,
        );
        if policy.deny_net.is_none()
            && (saved_denies
                || previous
                    .as_ref()
                    .is_none_or(OutboundNetworkConfig::has_denies))
        {
            return Err(BoxliteError::InvalidArgument(
                "specify deny_net to replace the outbound policy".into(),
            ));
        }
        backend.set_outbound(&policy).await?;
        let policy = policy.for_storage();
        let state = self.state.clone();
        #[cfg(test)]
        let pause = self.outbound_before_persist.clone();

        // Cancellation detaches the caller. The writer retains admission through any rollback.
        tokio::spawn(async move {
            #[cfg(test)]
            if let Some(barrier) = pause {
                barrier.wait().await;
                barrier.wait().await;
            }
            let (result, policy, _guard) = tokio::task::spawn_blocking(move || {
                let result = store.save_policy(&id, &policy, control.as_deref());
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
                    if let Some(mut prior) = previous.filter(|p| {
                        p.validate().is_ok() && (p.deny_net.is_some() || p.valid_legacy())
                    }) {
                        if policy.has_denies() {
                            prior.deny_net.get_or_insert_default();
                        }
                        if backend.set_outbound(&prior).await.is_ok() {
                            return Err(error);
                        }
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
