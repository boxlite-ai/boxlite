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
        let backend = self.outbound_backend(&effective)?;
        if matches!(origin, HandleOrigin::Recovered(..)) {
            #[cfg(target_os = "linux")]
            if self.runtime.shared_gvproxy {
                backend.attach_shared_network().await?;
            }
            crate::net::gvproxy::link::verify_recovered(
                &self.runtime.network_socket_path(&self.layout),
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
        let state = self.state.clone();
        #[cfg(test)]
        let pause = self.outbound_before_persist.clone();

        // A cancelled caller may drop the last detached Box. Keep both the
        // Box guard and the Runtime home lock through save and compensation.
        let ownership = (guard, self.runtime.clone());
        tokio::spawn(async move {
            match backend.set_outbound(&policy).await {
                Err(BoxliteError::Network(reason)) if reason == NATIVE_REJECTED => {
                    return Err(BoxliteError::Network(
                        "IPv6 link or route unavailable".into(),
                    ));
                }
                result => result?,
            }
            #[cfg(test)]
            if let Some(barrier) = pause {
                barrier.wait().await;
                barrier.wait().await;
            }
            #[cfg(target_os = "linux")]
            if ownership.1.shared_gvproxy {
                backend.attach_shared_network().await?;
            }
            let (result, policy, _ownership) = tokio::task::spawn_blocking(move || {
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
                    Ok(())
                }
                Err(SaveError::NotApplied(error)) => {
                    Err(restore_outbound(backend.as_ref(), previous, error).await)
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
    error: BoxliteError,
) -> BoxliteError {
    if let Some(prior) = previous.filter(|p| p.validate().is_ok()) {
        match backend.set_outbound(&prior).await {
            Ok(()) => return error,
            Err(BoxliteError::Network(reason)) if reason == NATIVE_REJECTED => {
                // A confirmed pre-apply rejection leaves the unsaved policy live.
                let closed = OutboundNetworkConfig {
                    mode: NetworkMode::Disabled,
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
