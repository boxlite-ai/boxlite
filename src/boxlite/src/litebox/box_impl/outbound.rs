//! Serialize ordinary replacements with Box lifecycle operations.
use super::*;
use crate::db::SaveError;
use crate::lock::OwnedLockGuard;
use crate::net::gvproxy::link::NATIVE_REJECTED;
use crate::runtime::options::{NetworkMode, OutboundNetworkConfig};
use crate::util::{PidFileReader, process_start_time};

#[derive(Clone, Copy)]
pub(super) enum HandleOrigin {
    Local,
    Recovered(Option<BoxRun>, Option<u64>),
}

impl HandleOrigin {
    pub(super) fn from_state(state: &BoxState, layout: &BoxFilesystemLayout) -> Self {
        if state.status != BoxStatus::Running {
            return Self::Local;
        }
        // A later file can describe a replacement shim even when both Box
        // start times are unknown. Never acquire missing evidence on refresh.
        let record = PidFileReader::at(layout.pid_file_path()).read().ok();
        let run = BoxRun::from_state(state).filter(|run| {
            run.pid != 0 && run.pid <= i32::MAX as u32 && record.is_some_and(|r| r.pid == run.pid)
        });
        Self::Recovered(run, record.and_then(|r| r.start_time))
    }

    fn check(self, current: &BoxState, pid_file: &std::path::Path) -> BoxliteResult<()> {
        let Self::Recovered(original, fingerprint) = self else {
            return Ok(());
        };
        if let Some(run) = original
            && Some(run) == BoxRun::from_state(current)
            && let Some(shim) = PidFileReader::at(pid_file).live_shim()
            && shim.identity().pid == run.pid
            && fingerprint.is_none_or(|start| process_start_time(run.pid) == Some(start))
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
        } else if matches!(self.origin, HandleOrigin::Recovered(Some(_), _)) {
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

    pub(super) async fn running_outbound(
        &self,
    ) -> BoxliteResult<(OwnedLockGuard, BoxState, Option<String>)> {
        let guard = self.acquire_operation_lock().await?;
        let store = self.runtime.box_manager.store().clone();
        let id = self.id().to_string();
        let origin = self.origin;
        let pid_file = self.layout.pid_file_path();
        let (current, control) = tokio::task::spawn_blocking(move || {
            let (current, control) = store.prepare_outbound(&id, false)?;
            origin.check(&current, &pid_file)?;
            Ok::<_, BoxliteError>((current, control))
        })
        .await
        .map_err(|error| BoxliteError::Database(format!("outbound preflight failed: {error}")))??;
        if self.shutdown_token.is_cancelled()
            || BoxRun::from_state(&current)
                .is_some_and(|run| self.runtime.watchers.exit_observed(self.id(), run))
        {
            return Err(BoxliteError::InvalidState(
                "outbound policy updates require a running box".into(),
            ));
        }
        let effective = self.refresh_cached_state(&current)?;
        if effective.status != BoxStatus::Running {
            return Err(BoxliteError::InvalidState(
                "outbound policy updates require a running box".into(),
            ));
        }
        Ok((guard, effective, control))
    }

    pub(super) async fn apply_outbound(&self, policy: OutboundNetworkConfig) -> BoxliteResult<()> {
        policy.validate_write()?;
        let (guard, current, control) = self.running_outbound().await?;
        self.replace_outbound_locked(guard, current, control, policy)
            .await
            .map(drop)
    }

    // A retried unbind must keep the same boot locked through the final bridge read.
    pub(super) async fn replace_outbound_locked(
        &self,
        guard: OwnedLockGuard,
        current: BoxState,
        control: Option<String>,
        policy: OutboundNetworkConfig,
    ) -> BoxliteResult<OwnedLockGuard> {
        let store = self.runtime.box_manager.store().clone();
        let id = self.id().to_string();
        let backend = self.outbound_backend(&current)?;
        if matches!(self.origin, HandleOrigin::Recovered(..)) {
            crate::net::gvproxy::link::verify_recovered(
                &self.layout.net_backend_socket_path(),
                &id,
                policy.mode == NetworkMode::Disabled,
            )
            .await?;
        }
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
        // Keep both the Box admission and its Runtime home lock until the
        // last write finishes, even if the caller drops the update future.
        let ownership = (guard, self.runtime.clone());
        let state = self.state.clone();
        #[cfg(test)]
        let pause = self.outbound_before_persist.clone();

        tokio::spawn(async move {
            match backend.set_outbound(&policy).await {
                Err(BoxliteError::Network(reason)) if reason == NATIVE_REJECTED => {
                    return Err(BoxliteError::Network(
                        "IPv6 link or route unavailable".into(),
                    ));
                }
                result => result?,
            }
            let policy = policy.for_storage();
            #[cfg(test)]
            if let Some(barrier) = pause {
                barrier.wait().await;
                barrier.wait().await;
            }
            let (result, policy, (guard, _runtime)) = tokio::task::spawn_blocking(move || {
                let result = store.persist_outbound(&id, &policy, &current, control.as_deref());
                (result, policy, ownership)
            })
            .await
            .map_err(|error| {
                BoxliteError::Database(format!("outbound save is uncertain: {error}"))
            })?;
            match result {
                Ok(()) => {
                    state.write().outbound_policy = Some(policy);
                    Ok(guard)
                }
                Err(SaveError::NotApplied(error)) => {
                    Err(
                        restore_outbound(backend.as_ref(), previous, policy.has_denies(), error)
                            .await,
                    )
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

async fn restore_outbound(
    backend: &dyn NetworkBackend,
    previous: Option<OutboundNetworkConfig>,
    clear_denies: bool,
    error: BoxliteError,
) -> BoxliteError {
    // Replaying an unmarked legacy port as a strict grant can open a different port.
    let mut replay =
        previous.filter(|p| p.validate().is_ok() && (p.deny_net.is_some() || p.valid_legacy()));
    if clear_denies && let Some(prior) = replay.as_mut() {
        prior.deny_net.get_or_insert_default();
    }
    if let Some(prior) = replay.filter(|p| p.wire_body().is_ok()) {
        match backend.set_outbound(&prior).await {
            Ok(()) => return error,
            Err(BoxliteError::Network(reason)) if reason == NATIVE_REJECTED => {
                // A confirmed pre-apply rejection leaves the unsaved policy live.
                let closed = OutboundNetworkConfig {
                    mode: NetworkMode::Disabled,
                    deny_net: clear_denies.then(Vec::new),
                    ..Default::default()
                };
                if backend.set_outbound(&closed).await.is_ok() {
                    return BoxliteError::InvalidState(format!(
                        "outbound persistence failed ({error}), live networking disabled"
                    ));
                }
            }
            Err(_) => {}
        }
    }
    BoxliteError::InvalidState(format!(
        "outbound persistence failed ({error}); live policy is uncertain"
    ))
}
