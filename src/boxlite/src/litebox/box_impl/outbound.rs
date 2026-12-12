//! Runtime ownership of revision publication and durable pending attempts.

use super::*;
use crate::net::constants::OUTBOUND_REQUIRES_RUNNING;
use crate::net::{
    CompleteOutboundObservation, CompleteOutboundPolicy, CompleteOutboundSnapshot,
    CompleteOutboundStatus, OutboundAdmission, OutboundApplicationState, OutboundCapabilities,
    OutboundRecoveryStatus, OutboundReplaceOutcome, OutboundReplacement, OutboundRevision,
    OutboundSnapshot, OutboundSnapshotStatus, OutboundStatus, outbound_policy_fits,
};
use crate::runtime::options::OutboundNetworkConfig;

// Bound observation independently of an updater and of custom backend behavior.
const STATUS_READBACK_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_OUTBOUND_DISPATCHES: usize = 16;
// One observed candidate is evidence rather than a dispatch. One extra slot
// lets the coordinator advance the live revision even at capacity.
pub(crate) const MAX_OUTBOUND_RECORDS: usize = MAX_OUTBOUND_DISPATCHES + 2;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OutboundControl {
    pub revision: OutboundRevision,
    pub pending: Option<PendingOutbound>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub earlier: Vec<PendingOutbound>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PendingOutbound {
    pub expected: OutboundRevision,
    pub candidate: OutboundSnapshot,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process: Option<OutboundProcess>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fence: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OutboundProcess {
    pid: u32,
    started_at: chrono::DateTime<chrono::Utc>,
}

impl OutboundProcess {
    fn running(state: &BoxState) -> Option<Self> {
        if state.status != BoxStatus::Running {
            return None;
        }
        let (pid, started_at) = state.pid.zip(state.started_at)?;
        Some(Self { pid, started_at })
    }

    fn boot_id(self) -> String {
        format!(
            "{}_{}_{}",
            self.pid,
            self.started_at.timestamp(),
            self.started_at.timestamp_subsec_nanos()
        )
    }
}

pub(super) enum OutboundWrite<'a> {
    Complete,
    Conditional(OutboundRevision),
    // Only the Runner bridge constructs this variant outside the Runtime tests.
    #[cfg_attr(not(any(test, feature = "runner-outbound-control")), allow(dead_code))]
    Recovery {
        expected: OutboundRevision,
        boot_id: &'a str,
    },
}

impl OutboundControl {
    pub(crate) fn settled(revision: OutboundRevision) -> Self {
        Self {
            revision,
            pending: None,
            earlier: Vec::new(),
        }
    }

    pub(crate) fn attempts(&self) -> impl Iterator<Item = &PendingOutbound> {
        self.earlier.iter().chain(self.pending.iter())
    }

    fn reserve(
        &mut self,
        replacement: &OutboundReplacement,
        process: Option<OutboundProcess>,
        fence: bool,
    ) {
        self.earlier.extend(self.pending.take());
        self.pending = Some(PendingOutbound {
            expected: replacement.expected().clone(),
            candidate: replacement.candidate().clone(),
            process,
            fence,
        });
    }

    fn retain_attempts(&mut self, keep: impl FnMut(&PendingOutbound) -> bool) {
        self.earlier.extend(self.pending.take());
        self.earlier.retain(keep);
        self.pending = self.earlier.pop();
    }

    fn recognize(&self, observed: &OutboundSnapshot) -> bool {
        self.attempts()
            .any(|attempt| attempt.candidate == *observed)
    }

    fn retain_reachable(&mut self, live: &OutboundRevision) {
        // Each candidate is unique. Follow every still-valid predecessor edge,
        // including a queued restoration that expects the current candidate.
        let mut reachable = vec![live.clone()];
        loop {
            let len = reachable.len();
            for attempt in self.attempts() {
                if reachable.contains(&attempt.expected)
                    && !reachable.contains(&attempt.candidate.revision)
                {
                    reachable.push(attempt.candidate.revision.clone());
                }
            }
            if reachable.len() == len {
                break;
            }
        }
        self.retain_attempts(|attempt| reachable.contains(&attempt.candidate.revision));
        // Once observed, the fence is live evidence rather than a reserved slot.
        for attempt in self.earlier.iter_mut().chain(self.pending.iter_mut()) {
            if attempt.candidate.revision == *live {
                attempt.fence = false;
            }
        }
    }
}

impl PendingOutbound {
    fn replacement(&self) -> BoxliteResult<OutboundReplacement> {
        OutboundReplacement::new(self.expected.clone(), self.candidate.clone())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CompleteOutboundControl {
    pub committed: CompleteOutboundSnapshot,
    pub pending: Option<CompleteOutboundAttempt>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CompleteOutboundAttempt {
    pub expected: OutboundRevision,
    pub candidate: CompleteOutboundSnapshot,
    pub possible: OutboundCapabilities,
    pub restoration: Option<CompleteOutboundSnapshot>,
}

impl CompleteOutboundControl {
    pub(crate) fn validate(&self) -> BoxliteResult<()> {
        self.committed.validate_installed()?;
        if let Some(attempt) = &self.pending {
            attempt.candidate.validate_installed()?;
            if attempt.candidate.revision == attempt.expected
                || attempt.candidate.revision == OutboundRevision::initial()
            {
                return Err(BoxliteError::InvalidArgument(
                    "invalid pending outbound revision".into(),
                ));
            }
            if let Some(restoration) = &attempt.restoration
                && (restoration.revision == OutboundRevision::initial()
                    || restoration.revision == attempt.candidate.revision
                    || restoration.revision == self.committed.revision
                    || restoration.policy != self.committed.policy
                    || restoration.admission != self.committed.admission)
            {
                return Err(BoxliteError::InvalidArgument(
                    "invalid outbound restoration identity".into(),
                ));
            }
        }
        Ok(())
    }

    pub(super) fn from_legacy(
        committed: OutboundSnapshot,
        legacy: Option<&OutboundControl>,
    ) -> Self {
        Self {
            committed: committed.into(),
            pending: legacy
                .and_then(|control| control.pending.as_ref())
                .map(|attempt| CompleteOutboundAttempt {
                    expected: attempt.expected.clone(),
                    candidate: attempt.candidate.clone().into(),
                    possible: OutboundCapabilities::default(),
                    restoration: None,
                }),
        }
    }

    pub(crate) fn requirements(&self) -> OutboundCapabilities {
        let mut required = self.committed.requirements();
        if let Some(pending) = &self.pending {
            required = required
                .union(pending.possible)
                .union(pending.candidate.requirements());
            if let Some(restoration) = &pending.restoration {
                required = required.union(restoration.requirements());
            }
        }
        required
    }

    pub(crate) fn legacy(&self) -> Option<(OutboundNetworkConfig, OutboundControl)> {
        if self.requirements() != OutboundCapabilities::default() {
            return None;
        }
        let pending = match &self.pending {
            None => None,
            Some(pending) if pending.restoration.is_none() => Some(PendingOutbound {
                expected: pending.expected.clone(),
                candidate: pending.candidate.legacy().ok()?,
                process: None,
                fence: false,
            }),
            Some(_) => return None,
        };
        let snapshot = self.committed.legacy().ok()?;
        Some((
            snapshot.policy,
            OutboundControl {
                revision: snapshot.revision,
                pending,
                earlier: Vec::new(),
            },
        ))
    }
}

impl CompleteOutboundAttempt {
    fn confirmation(&self) -> &CompleteOutboundSnapshot {
        self.restoration.as_ref().unwrap_or(&self.candidate)
    }
}

impl BoxImpl {
    pub(super) fn read_complete_control(
        &self,
    ) -> BoxliteResult<(BoxState, CompleteOutboundControl)> {
        let (state, legacy, complete) = self.runtime.box_manager.outbound_state(&self.config.id)?;
        let control = self.complete_control_from_row(&state, legacy.as_ref(), complete);
        Ok((state, control))
    }

    fn complete_control_from_row(
        &self,
        state: &BoxState,
        legacy: Option<&OutboundControl>,
        complete: Option<CompleteOutboundControl>,
    ) -> CompleteOutboundControl {
        complete.unwrap_or_else(|| {
            CompleteOutboundControl::from_legacy(self.snapshot_from_state(state, legacy), legacy)
        })
    }

    pub(super) async fn read_complete_outbound_status(
        &self,
    ) -> BoxliteResult<CompleteOutboundStatus> {
        let (state, control) = self.read_complete_control()?;
        let durable_status = |control: &CompleteOutboundControl| CompleteOutboundStatus {
            persisted: control.committed.clone(),
            observed: None,
            pending_revision: control
                .pending
                .as_ref()
                .map(|attempt| attempt.confirmation().revision.clone()),
            observation_error: None,
            application_state: OutboundApplicationState::Uncertain,
        };
        let mut status = durable_status(&control);
        if state.status != BoxStatus::Running {
            status.observation_error = Some("box is not running".into());
            return Ok(status);
        }
        let backend = match self.observation_backend(
            &state,
            &status.persisted.policy.mode,
            &status.persisted.policy.allow_net,
        ) {
            Ok(backend) => backend,
            Err(BoxliteError::InvalidState(error)) => {
                status.observation_error = Some(error);
                return Ok(status);
            }
            Err(error) => return Err(error),
        };
        match tokio::time::timeout(
            STATUS_READBACK_TIMEOUT,
            backend.complete_outbound_snapshot(),
        )
        .await
        {
            Ok(Ok((observation, _))) => {
                let Some((current, legacy, complete)) = self
                    .read_outbound_observation_state(BoxRun::from_state(&state))
                    .await?
                else {
                    status.observation_error =
                        Some("box run ended during outbound observation".into());
                    return Ok(status);
                };
                let current_control =
                    self.complete_control_from_row(&current, legacy.as_ref(), complete);
                if current.status != BoxStatus::Running
                    || current.pid != state.pid
                    || current.started_at != state.started_at
                    || current_control != control
                {
                    status = durable_status(&current_control);
                    status.observation_error =
                        Some("outbound state changed during observation".into());
                    return Ok(status);
                }
                status.application_state = match observation.application_state {
                    OutboundApplicationState::Pending => OutboundApplicationState::Pending,
                    OutboundApplicationState::Confirmed
                        if status.pending_revision.is_none()
                            && observation.snapshot == status.persisted =>
                    {
                        OutboundApplicationState::Confirmed
                    }
                    _ => OutboundApplicationState::Uncertain,
                };
                status.observed = Some(observation);
            }
            Ok(Err(error @ BoxliteError::Unsupported(_))) => return Err(error),
            Ok(Err(error)) => status.observation_error = Some(error.to_string()),
            Err(_) => {
                status.observation_error =
                    Some("outbound status readback timed out after 10s".into())
            }
        }
        Ok(status)
    }

    pub(super) fn observation_backend(
        &self,
        state: &BoxState,
        mode: &crate::runtime::options::NetworkMode,
        allow_net: &[String],
    ) -> BoxliteResult<Arc<dyn NetworkBackend>> {
        let backend = if let Some(live) = self.live.get() {
            let cached = self.state.read();
            if cached.status != BoxStatus::Running
                || cached.pid != state.pid
                || cached.started_at != state.started_at
            {
                return Err(BoxliteError::InvalidState(
                    "Box handle belongs to an earlier VM; use runtime.get()".into(),
                ));
            }
            live.network.clone()
        } else if matches!(
            self.config.options.network,
            crate::runtime::options::NetworkSpec::Disabled
        ) {
            None
        } else {
            let config = crate::net::NetworkBackendConfig {
                outbound_disabled: *mode == crate::runtime::options::NetworkMode::Disabled,
                allow_net: allow_net.to_vec(),
                socket_path: self.layout.net_backend_socket_path(),
                secrets: self.config.options.secrets.clone(),
                ca_dir: self.layout.ca_dir(),
                rate_limit: self.config.options.advanced.network_rate_limit,
            };
            self.runtime.network_factory.create(&config).map(Arc::from)
        };
        backend.ok_or_else(|| BoxliteError::Unsupported("box networking is disabled".into()))
    }

    pub(super) async fn replace_complete_outbound_control(
        &self,
        policy: CompleteOutboundPolicy,
        revision: OutboundRevision,
        expected: Option<OutboundRevision>,
    ) -> BoxliteResult<OutboundReplaceOutcome> {
        policy.validate()?;
        if revision == OutboundRevision::initial() || expected.as_ref() == Some(&revision) {
            return Err(BoxliteError::InvalidArgument(
                "candidate outbound revision must be fresh".into(),
            ));
        }

        // A complete replacement can change whether a source may be copied.
        self.with_disk_admission(self.with_operation(async {
            if self.shutdown_token.is_cancelled() || self.state.read().status != BoxStatus::Running {
                return Err(BoxliteError::InvalidState("outbound policy updates require a running box".into()));
            }
            let store = &self.runtime.box_manager;
            let (state, legacy, complete) = store.outbound_state(&self.config.id)?;
            if self.has_hosted_outbound_owner(complete.is_some())? {
                return Err(complete_only());
            }
            let mut control = complete.clone().unwrap_or_else(|| CompleteOutboundControl::from_legacy(
                self.snapshot_from_state(&state, legacy.as_ref()), legacy.as_ref(),
            ));
            let live = self.ensure_booted_locked(false).await?;
            let backend = live.network.as_deref().ok_or_else(|| BoxliteError::Unsupported("box networking is disabled".into()))?;
            let (observed, capabilities) = backend.complete_outbound_snapshot().await?;

            let mut reconciled = false;
            if let Some(attempt) = &control.pending
                && confirms(&observed, attempt.confirmation())
            {
                let committed = attempt.confirmation().clone();
                self.confirm_complete_outbound(&committed).await?;
                control = CompleteOutboundControl { committed, pending: None };
                reconciled = true;
            }
            if let Some(expected) = &expected {
                if expected != &control.committed.revision {
                    return Ok(OutboundReplaceOutcome::PreconditionFailed);
                }
                if control.pending.is_some() || !confirms(&observed, &control.committed) {
                    return Err(BoxliteError::InvalidState("conditional replace requires confirmed matching outbound state".into()));
                }
            }
            if observed.snapshot.revision == revision {
                return Err(BoxliteError::InvalidArgument("candidate outbound revision must be fresh".into()));
            }

            let possible = control.requirements().union(observed.snapshot.requirements());
            if possible.deny && policy.deny_net.is_none() {
                return Err(BoxliteError::InvalidArgument("deny_net is required while outbound denies may be active".into()));
            }
            let candidate = if control.committed.ipv6.is_some() {
                control.committed.prepare_replacement(&policy, revision)?
            } else {
                let admission = if possible.admission { OutboundAdmission::ExtendedIpv4 } else { OutboundAdmission::Legacy };
                policy.prepare(admission, revision)?
            };
            let deny_supplied = policy.deny_net.is_some();
            let mut required = possible.union(candidate.requirements());
            required.deny |= deny_supplied;
            capabilities.require(required)?;
            let versioned = required != OutboundCapabilities::default();
            prepare_ipv6_enable(backend, &live.guest_session, &observed.snapshot, &candidate).await?;
            let mut restoration = control.committed.clone();
            restoration.revision = OutboundRevision::fresh();
            candidate.encode_replacement(deny_supplied, false, versioned)?;
            restoration.encode_replacement(false, true, versioned)?;

            let expected_live = observed.snapshot.revision;
            let mut reserved = CompleteOutboundControl {
                committed: control.committed.clone(),
                pending: Some(CompleteOutboundAttempt {
                    expected: expected_live.clone(), candidate: candidate.clone(), possible, restoration: None,
                }),
            };
            store.save_complete_outbound(&self.config.id, &reserved).await?;
            let result = apply_complete(backend, &expected_live, &candidate, deny_supplied, false, versioned).await;
            if matches!(result, Ok(OutboundReplaceOutcome::PreconditionFailed) | Err(BoxliteError::Unsupported(_))) {
                if complete.is_some() || reconciled {
                    store.save_complete_outbound(&self.config.id, &control).await?;
                } else {
                    store.restore_legacy_outbound(&self.config.id, &state, legacy.as_ref()).await?;
                }
                return result;
            }
            if let Err(error) = result
                && !backend_confirms(backend, &candidate).await
            {
                return Err(BoxliteError::Network(format!("outbound application is uncertain: {error}")));
            }
            #[cfg(test)]
            if let Some(entered) = &self.outbound_before_persist {
                entered.notify_one();
                std::future::pending::<()>().await;
            }
            if let Err(error) = self.confirm_complete_outbound(&candidate).await {
                if let Some(pending) = &mut reserved.pending {
                    pending.restoration = Some(restoration.clone());
                }
                store.save_complete_outbound(&self.config.id, &reserved).await.map_err(|restore_error| {
                    restoration_write_error("restoration intent write", &error, restore_error)
                })?;
                let restored = match prepare_ipv6_enable(backend, &live.guest_session, &candidate, &restoration).await {
                    Ok(()) => apply_complete(backend, &candidate.revision, &restoration, false, true, versioned).await,
                    Err(error) => Err(error),
                };
                if !matches!(restored, Ok(OutboundReplaceOutcome::Applied))
                    && !backend_confirms(backend, &restoration).await
                {
                    return Err(BoxliteError::InvalidState(format!("outbound persistence failed ({error}); restoration is uncertain ({restored:?})")));
                }
                self.confirm_complete_outbound(&restoration).await.map_err(|restore_error| {
                    restoration_write_error("restored snapshot commit", &error, restore_error)
                })?;
                return Err(error);
            }
            Ok(OutboundReplaceOutcome::Applied)
        })).await
    }

    async fn confirm_complete_outbound(
        &self,
        snapshot: &CompleteOutboundSnapshot,
    ) -> BoxliteResult<()> {
        let committed = CompleteOutboundControl {
            committed: snapshot.clone(),
            pending: None,
        };
        self.runtime
            .box_manager
            .save_complete_outbound(&self.config.id, &committed)
            .await?;
        self.state.write().outbound_policy = snapshot.legacy().ok().map(|snapshot| snapshot.policy);
        Ok(())
    }

    pub(super) async fn persisted_outbound(&self) -> BoxliteResult<OutboundSnapshot> {
        let (state, control) = self.read_committed_outbound().await?;
        Ok(self.snapshot_from_state(&state, control.as_ref()))
    }

    async fn read_committed_outbound(&self) -> BoxliteResult<(BoxState, Option<OutboundControl>)> {
        let runtime = self.runtime.clone();
        let id = self.config.id.clone();
        let (state, control, complete) =
            tokio::task::spawn_blocking(move || runtime.box_manager.outbound_state(&id))
                .await
                .map_err(|error| {
                    BoxliteError::Internal(format!("outbound state read failed: {error}"))
                })??;
        if complete.is_some() {
            return Err(complete_only());
        }
        Ok((state, control))
    }

    async fn read_outbound_observation_state(
        &self,
        run: Option<BoxRun>,
    ) -> BoxliteResult<
        Option<(
            BoxState,
            Option<OutboundControl>,
            Option<CompleteOutboundControl>,
        )>,
    > {
        let runtime = self.runtime.clone();
        let id = self.config.id.clone();
        tokio::task::spawn_blocking(move || {
            let check = |exited| {
                if exited {
                    return Ok(None);
                }
                match runtime.box_manager.outbound_state(&id) {
                    Ok(row) => Ok(Some(row)),
                    Err(BoxliteError::NotFound(_)) => Ok(None),
                    Err(error) => Err(error),
                }
            };
            match run {
                Some(run) => runtime.watchers.with_exit_observation(&id, run, check),
                None => check(false),
            }
        })
        .await
        .map_err(|error| BoxliteError::Internal(format!("outbound run check failed: {error}")))?
    }

    pub(super) fn snapshot_from_state(
        &self,
        state: &BoxState,
        control: Option<&OutboundControl>,
    ) -> OutboundSnapshot {
        OutboundSnapshot {
            policy: state
                .outbound_policy
                .clone()
                .unwrap_or_else(|| (&self.config.options.network).into()),
            revision: control
                .map_or_else(OutboundRevision::initial, |value| value.revision.clone()),
        }
    }

    pub(super) async fn read_outbound_status(&self) -> BoxliteResult<OutboundStatus> {
        Ok(self.read_outbound_recovery_status().await?.status)
    }

    pub(super) async fn read_outbound_recovery_status(
        &self,
    ) -> BoxliteResult<OutboundRecoveryStatus> {
        // GET must remain readable while an updater owns the operation lock.
        // Policy/control come from one SQLite row version; no reconciliation occurs here.
        let (state, control) = self.read_committed_outbound().await?;
        let mut status = self
            .observe_outbound_status(&state, control.as_ref())
            .await?;
        let boot = OutboundProcess::running(&state);
        if status.observed.is_some() {
            let Some((current, current_control, complete)) = self
                .read_outbound_observation_state(BoxRun::from_state(&state))
                .await?
            else {
                status = self.durable_outbound_status(&state, control.as_ref());
                status.observation_error = Some("box run ended during outbound observation".into());
                return Ok(OutboundRecoveryStatus {
                    status,
                    boot_id: None,
                });
            };
            if complete.is_some() {
                return Err(complete_only());
            }
            if current.status != BoxStatus::Running
                || current.pid != state.pid
                || current.started_at != state.started_at
                || control != current_control
                || status.persisted != self.snapshot_from_state(&current, current_control.as_ref())
            {
                status = self.durable_outbound_status(&current, current_control.as_ref());
                status.observation_error = Some("outbound state changed during observation".into());
                return Ok(OutboundRecoveryStatus {
                    status,
                    boot_id: None,
                });
            }
        }
        Ok(OutboundRecoveryStatus {
            status,
            boot_id: boot.map(OutboundProcess::boot_id),
        })
    }

    fn durable_outbound_status(
        &self,
        state: &BoxState,
        control: Option<&OutboundControl>,
    ) -> OutboundStatus {
        OutboundStatus {
            persisted: self.snapshot_from_state(state, control),
            pending_revision: control
                .and_then(|value| value.pending.as_ref())
                .map(|pending| pending.candidate.revision.clone()),
            observed: None,
            application_state: OutboundApplicationState::Uncertain,
            observation_error: None,
        }
    }

    async fn observe_outbound_status(
        &self,
        state: &BoxState,
        control: Option<&OutboundControl>,
    ) -> BoxliteResult<OutboundStatus> {
        let mut status = self.durable_outbound_status(state, control);
        if state.status != BoxStatus::Running {
            status.observation_error = Some("box is not running".into());
            return Ok(status);
        }
        if self.live.initialized() {
            let cached = self.state.read();
            if cached.status != BoxStatus::Running
                || cached.pid != state.pid
                || cached.started_at != state.started_at
            {
                status.observation_error =
                    Some("Box handle belongs to an earlier VM; use runtime.get()".into());
                return Ok(status);
            }
        }
        let backend = self.running_outbound_backend(&status.persisted)?;
        let observation =
            tokio::time::timeout(STATUS_READBACK_TIMEOUT, backend.outbound_snapshot())
                .await
                .unwrap_or_else(|_| {
                    Err(BoxliteError::Network(
                        "outbound status readback timed out after 10s".into(),
                    ))
                });
        match observation {
            Err(error @ BoxliteError::Unsupported(_)) => return Err(error),
            Err(error) => status.observation_error = Some(error.to_string()),
            Ok(observed) => {
                status.application_state = match observed.application_state {
                    OutboundApplicationState::Pending => OutboundApplicationState::Pending,
                    OutboundApplicationState::Confirmed
                        if status.pending_revision.is_none()
                            && observed.snapshot == status.persisted =>
                    {
                        OutboundApplicationState::Confirmed
                    }
                    _ => OutboundApplicationState::Uncertain,
                };
                status.observed = Some(observed);
            }
        }
        Ok(status)
    }

    /// The network control socket belongs to the VM and can be used without
    /// attaching the guest lifecycle to a newly recovered handle.
    fn running_outbound_backend(
        &self,
        persisted: &OutboundSnapshot,
    ) -> BoxliteResult<Arc<dyn NetworkBackend>> {
        let backend = if let Some(live) = self.live.get() {
            live.network.clone()
        } else if matches!(
            self.config.options.network,
            crate::runtime::options::NetworkSpec::Disabled
        ) {
            None
        } else {
            let config = crate::net::NetworkBackendConfig {
                outbound_disabled: persisted.policy.mode
                    == crate::runtime::options::NetworkMode::Disabled,
                allow_net: persisted.policy.allow_net.clone(),
                socket_path: self.layout.net_backend_socket_path(),
                secrets: self.config.options.secrets.clone(),
                ca_dir: self.layout.ca_dir(),
                rate_limit: self.config.options.advanced.network_rate_limit,
            };
            self.runtime.network_factory.create(&config).map(Arc::from)
        };
        backend.ok_or_else(|| BoxliteError::Unsupported("box networking is disabled".into()))
    }

    pub(super) async fn replace_outbound_control(
        &self,
        candidate: OutboundSnapshot,
        write: OutboundWrite<'_>,
    ) -> BoxliteResult<OutboundReplaceOutcome> {
        crate::net::require_legacy_outbound_write(&candidate.policy)?;
        self.with_operation_lock(self.replace_outbound_locked(candidate, write))
            .await
    }

    async fn replace_outbound_locked(
        &self,
        candidate: OutboundSnapshot,
        write: OutboundWrite<'_>,
    ) -> BoxliteResult<OutboundReplaceOutcome> {
        let (state, mut stored) = self.read_committed_outbound().await?;
        if self.has_hosted_outbound_owner(false)? {
            return Err(complete_only());
        }
        self.refresh_cached_state(&state)?;
        if self.shutdown_token.is_cancelled()
            || state.status != BoxStatus::Running
            || BoxRun::from_state(&state)
                .is_some_and(|run| self.runtime.watchers.exit_observed(self.id(), run))
        {
            return Err(BoxliteError::InvalidState(OUTBOUND_REQUIRES_RUNNING.into()));
        }
        let process = OutboundProcess::running(&state);
        if let OutboundWrite::Recovery { boot_id, .. } = &write
            && process.map(OutboundProcess::boot_id).as_deref() != Some(*boot_id)
        {
            return Ok(OutboundReplaceOutcome::PreconditionFailed);
        }
        let mut previous = self.snapshot_from_state(&state, stored.as_ref());
        let backend = self.running_outbound_backend(&previous)?;
        let backend = backend.as_ref();
        let (mut observed, bounded_retry) = match backend.outbound_recovery_status().await {
            Ok(value) => value,
            Err(BoxliteError::Unsupported(_))
                if matches!(&write, OutboundWrite::Complete) && stored.is_none() =>
            {
                return self
                    .replace_legacy_outbound(backend, &candidate.policy)
                    .await;
            }
            Err(error) => return Err(error),
        };

        let mut control = stored
            .clone()
            .unwrap_or_else(|| OutboundControl::settled(previous.revision.clone()));
        control.retain_attempts(|attempt| {
            !matches!((attempt.process, process), (Some(old), Some(current)) if old != current)
        });
        let known_attempt = control.recognize(&observed.snapshot);
        if known_attempt || observed.snapshot == previous {
            control.retain_reachable(&observed.snapshot.revision);
        }
        if known_attempt
            && observed.application_state == OutboundApplicationState::Confirmed
            && !control
                .attempts()
                .any(|attempt| attempt.expected == observed.snapshot.revision)
        {
            self.confirm_outbound(&observed.snapshot).await?;
            previous = observed.snapshot.clone();
            control = OutboundControl::settled(previous.revision.clone());
            stored = Some(control.clone());
        } else if stored.as_ref().is_some_and(|old| old != &control) {
            self.save_outbound_attempts(Some(&control)).await?;
            stored = Some(control.clone());
        }

        if let OutboundWrite::Conditional(expected) = &write {
            if expected != &previous.revision {
                return Ok(OutboundReplaceOutcome::PreconditionFailed);
            }
            if control.pending.is_some()
                || observed.application_state != OutboundApplicationState::Confirmed
                || observed.snapshot != previous
            {
                return Err(BoxliteError::InvalidState(
                    "outbound application is uncertain; conditional replacement requires confirmed matching live and persisted state".into(),
                ));
            }
        }
        let recovery = matches!(&write, OutboundWrite::Recovery { .. });
        if let OutboundWrite::Recovery { expected, .. } = &write {
            if observed.application_state == OutboundApplicationState::Confirmed
                && observed.snapshot == candidate
                && previous == candidate
                && control.pending.is_none()
            {
                return Ok(OutboundReplaceOutcome::Applied);
            }
            if *expected != observed.snapshot.revision {
                return Ok(OutboundReplaceOutcome::PreconditionFailed);
            }
        }

        if !outbound_policy_fits(&candidate.policy)? {
            return Err(BoxliteError::InvalidArgument(
                "requested outbound policy exceeds gvproxy's replacement body limit".into(),
            ));
        }
        let mut can_restore_locally = matches!(&write, OutboundWrite::Complete)
            && observed.application_state == OutboundApplicationState::Confirmed
            && observed.snapshot == previous;
        let fence_pending = control.attempts().any(|attempt| attempt.fence);
        let outstanding = control
            .attempts()
            .filter(|attempt| attempt.candidate.revision != observed.snapshot.revision)
            .count();
        let mut retry = None;
        if recovery && bounded_retry {
            retry = control
                .attempts()
                .find(|attempt| {
                    attempt.expected == observed.snapshot.revision && attempt.candidate == candidate
                })
                .cloned();
        } else if outstanding >= MAX_OUTBOUND_DISPATCHES && !fence_pending && bounded_retry {
            retry = control
                .pending
                .as_ref()
                .filter(|attempt| {
                    attempt.expected == observed.snapshot.revision
                        && attempt.candidate.policy == candidate.policy
                })
                .cloned();
        }
        if retry.is_none() && (outstanding >= MAX_OUTBOUND_DISPATCHES || fence_pending) {
            if recovery {
                return Err(BoxliteError::InvalidState(
                    "outbound recovery has no room for a distinct reservation".into(),
                ));
            }
            observed = self
                .advance_outbound_fence(
                    backend,
                    &mut control,
                    &observed.snapshot,
                    &candidate.policy,
                    bounded_retry,
                    process,
                )
                .await?;
            can_restore_locally = can_restore_locally
                && observed.application_state == OutboundApplicationState::Confirmed
                && (observed.snapshot.policy == previous.policy
                    || previous
                        .policy
                        .equivalent_gvproxy_policy()
                        .is_ok_and(|policy| policy == observed.snapshot.policy));
            stored = Some(control.clone());
        }

        let replacement = if let Some(attempt) = &retry {
            attempt.replacement()?
        } else {
            let replacement = OutboundReplacement::new(observed.snapshot.revision, candidate)?;
            if control
                .attempts()
                .any(|attempt| attempt.candidate.revision == replacement.candidate().revision)
            {
                return Err(BoxliteError::InvalidArgument(
                    "candidate outbound revision must be fresh".into(),
                ));
            }
            control.reserve(&replacement, process, false);
            self.save_outbound_attempts(Some(&control)).await?;
            replacement
        };
        let applied = replacement.candidate();
        let result = backend.replace_outbound_snapshot(&replacement).await;
        match result {
            Ok(OutboundReplaceOutcome::PreconditionFailed) | Err(BoxliteError::Unsupported(_)) => {
                if retry.is_none() {
                    self.save_outbound_attempts(stored.as_ref()).await?;
                }
                return result;
            }
            Err(error) => {
                if let Err(readback) = read_confirmed_candidate(backend, applied).await {
                    return Err(BoxliteError::Network(format!(
                        "outbound application is uncertain ({error}); readback did not confirm completion ({readback})"
                    )));
                }
            }
            Ok(OutboundReplaceOutcome::Applied) => {}
        }
        #[cfg(test)]
        if let Some(entered) = &self.outbound_before_persist {
            entered.notify_one();
            std::future::pending::<()>().await;
        }
        if let Err(error) = self.confirm_outbound(applied).await {
            if !can_restore_locally {
                return Err(BoxliteError::InvalidState(format!(
                    "outbound persistence failed ({error}); application is uncertain"
                )));
            }
            return self
                .restore_outbound(backend, previous, applied, control, process, error)
                .await;
        }
        Ok(OutboundReplaceOutcome::Applied)
    }

    async fn advance_outbound_fence(
        &self,
        backend: &dyn NetworkBackend,
        control: &mut OutboundControl,
        observed: &OutboundSnapshot,
        requested: &OutboundNetworkConfig,
        bounded_retry: bool,
        process: Option<OutboundProcess>,
    ) -> BoxliteResult<OutboundSnapshotStatus> {
        let fence = control.attempts().find(|attempt| attempt.fence).cloned();
        let replacement = if let Some(attempt) = &fence {
            if !bounded_retry || attempt.expected != observed.revision {
                return Err(BoxliteError::InvalidState(
                    "outbound capacity fence is unresolved; read back its revision or restart the Box".into(),
                ));
            }
            if attempt.candidate.policy != *requested
                && !observed
                    .policy
                    .equivalent_gvproxy_policy()
                    .is_ok_and(|policy| policy == attempt.candidate.policy)
            {
                return Err(BoxliteError::InvalidState(
                    "outbound capacity fence holds a different policy; read back its revision or restart the Box".into(),
                ));
            }
            attempt.replacement()?
        } else {
            let replacement = OutboundReplacement::new(
                observed.revision.clone(),
                OutboundSnapshot {
                    policy: outbound_fence_policy(&observed.policy, requested)?,
                    revision: OutboundRevision::fresh(),
                },
            )?;
            control.reserve(&replacement, process, true);
            self.save_outbound_attempts(Some(control)).await?;
            replacement
        };
        let result = backend.replace_outbound_snapshot(&replacement).await;
        if fence.is_none()
            && matches!(
                &result,
                Ok(OutboundReplaceOutcome::PreconditionFailed) | Err(BoxliteError::Unsupported(_))
            )
        {
            control.retain_attempts(|attempt| attempt.candidate != *replacement.candidate());
            self.save_outbound_attempts(Some(control)).await?;
        }
        let current = backend.outbound_snapshot().await?;
        if current.snapshot != *replacement.candidate() {
            return Err(BoxliteError::InvalidState(format!(
                "outbound capacity fence has not become live ({result:?}); retry the complete update"
            )));
        }
        control.retain_reachable(&current.snapshot.revision);
        self.save_outbound_attempts(Some(control)).await?;
        Ok(current)
    }

    async fn save_outbound_attempts(&self, control: Option<&OutboundControl>) -> BoxliteResult<()> {
        self.runtime
            .box_manager
            .save_outbound_control(&self.config.id, control, None)
            .await
    }

    async fn confirm_outbound(&self, snapshot: &OutboundSnapshot) -> BoxliteResult<()> {
        let control = OutboundControl::settled(snapshot.revision.clone());
        self.runtime
            .box_manager
            .save_outbound_control(&self.config.id, Some(&control), Some(&snapshot.policy))
            .await?;
        self.state.write().outbound_policy = Some(snapshot.policy.clone());
        Ok(())
    }

    async fn restore_outbound(
        &self,
        backend: &dyn NetworkBackend,
        mut previous: OutboundSnapshot,
        candidate: &OutboundSnapshot,
        mut control: OutboundControl,
        process: Option<OutboundProcess>,
        persistence_error: BoxliteError,
    ) -> BoxliteResult<OutboundReplaceOutcome> {
        // Compensation is permitted only after confirmed application. Its
        // fresh identity prevents an old precondition becoming valid again.
        previous.policy = match previous.policy.equivalent_gvproxy_policy() {
            Ok(policy) if outbound_policy_fits(&policy)? => policy,
            _ => {
                return Err(BoxliteError::InvalidState(format!(
                    "outbound persistence failed ({persistence_error}); installed predecessor cannot be restored; application is uncertain"
                )));
            }
        };
        previous.revision = OutboundRevision::fresh();
        let Ok(restoration) =
            OutboundReplacement::new(candidate.revision.clone(), previous.clone())
        else {
            return Err(persistence_error);
        };
        control.retain_reachable(&candidate.revision);
        let applied_control = control.clone();
        control.reserve(&restoration, process, false);
        if let Err(error) = self.save_outbound_attempts(Some(&control)).await {
            return Err(BoxliteError::InvalidState(format!(
                "outbound persistence failed ({persistence_error}); restoration intent could not be saved ({error}); application is uncertain"
            )));
        }
        let result = backend.replace_outbound_snapshot(&restoration).await;
        if matches!(
            &result,
            Ok(OutboundReplaceOutcome::PreconditionFailed) | Err(BoxliteError::Unsupported(_))
        ) {
            self.save_outbound_attempts(Some(&applied_control)).await?;
        }
        let restored = matches!(result, Ok(OutboundReplaceOutcome::Applied))
            || result.is_err() && read_confirmed_candidate(backend, &previous).await.is_ok();
        if !restored {
            return Err(BoxliteError::InvalidState(format!(
                "outbound persistence failed ({persistence_error}); conditional restoration could not be confirmed ({result:?}); application is uncertain"
            )));
        }
        if let Err(error) = self.confirm_outbound(&previous).await {
            return Err(BoxliteError::InvalidState(format!(
                "outbound persistence failed ({persistence_error}); restoration persistence failed ({error}); application is uncertain"
            )));
        }
        Err(persistence_error)
    }

    async fn replace_legacy_outbound(
        &self,
        backend: &dyn NetworkBackend,
        policy: &OutboundNetworkConfig,
    ) -> BoxliteResult<OutboundReplaceOutcome> {
        let previous = backend.outbound().await?;
        backend.set_outbound(policy).await?;
        if let Err(error) = self
            .runtime
            .box_manager
            .save_outbound(&self.config.id, policy)
        {
            if let Err(rollback) = backend.set_outbound(&previous).await {
                return Err(BoxliteError::InvalidState(format!(
                    "outbound policy persistence failed ({error}); rollback failed ({rollback}); live policy is uncertain, retry the complete update"
                )));
            }
            return Err(error);
        }
        self.state.write().outbound_policy = Some(policy.clone());
        Ok(OutboundReplaceOutcome::Applied)
    }
}

fn outbound_fence_policy(
    observed: &OutboundNetworkConfig,
    requested: &OutboundNetworkConfig,
) -> BoxliteResult<OutboundNetworkConfig> {
    if let Ok(same_policy) = observed.equivalent_gvproxy_policy()
        && outbound_policy_fits(&same_policy)?
    {
        return Ok(same_policy);
    }
    // If the installed policy cannot be written back, the same CAS can
    // advance the revision with the caller's authorized replacement.
    Ok(requested.clone())
}

fn restoration_write_error(
    step: &str,
    publication_error: &BoxliteError,
    restore_error: BoxliteError,
) -> BoxliteError {
    match restore_error {
        BoxliteError::Database(details) => BoxliteError::Database(format!(
            "outbound persistence failed ({publication_error}); {step} failed ({details}); application is uncertain"
        )),
        other => other,
    }
}

pub(super) fn confirms(
    observation: &CompleteOutboundObservation,
    candidate: &CompleteOutboundSnapshot,
) -> bool {
    observation.application_state == OutboundApplicationState::Confirmed
        && observation.snapshot == *candidate
}

pub(super) async fn backend_confirms(
    backend: &dyn NetworkBackend,
    candidate: &CompleteOutboundSnapshot,
) -> bool {
    backend
        .complete_outbound_snapshot()
        .await
        .is_ok_and(|(observed, _)| confirms(&observed, candidate))
}

pub(super) async fn prepare_ipv6_enable(
    backend: &dyn NetworkBackend,
    guest: &crate::portal::GuestSession,
    previous: &CompleteOutboundSnapshot,
    next: &CompleteOutboundSnapshot,
) -> BoxliteResult<()> {
    let Some(plan) = &next.ipv6 else {
        return Ok(());
    };
    if previous.policy.mode != crate::runtime::options::NetworkMode::Disabled
        || next.policy.mode != crate::runtime::options::NetworkMode::Enabled
    {
        return Ok(());
    }
    let readiness = backend.ipv6_readiness().await?;
    if readiness.plan != *plan || readiness.revision != previous.revision {
        return Err(BoxliteError::Network(
            "Guest IPv6 challenge differs from disabled snapshot".into(),
        ));
    }
    guest
        .guest()
        .await?
        .confirm_ipv6(readiness.guest_check())
        .await?;
    backend.confirm_ipv6_readiness(&readiness).await
}

pub(super) async fn apply_complete(
    backend: &dyn NetworkBackend,
    expected: &OutboundRevision,
    candidate: &CompleteOutboundSnapshot,
    deny_supplied: bool,
    restore: bool,
    versioned: bool,
) -> BoxliteResult<OutboundReplaceOutcome> {
    if versioned {
        backend
            .replace_complete_outbound_snapshot(expected, candidate, deny_supplied, restore)
            .await
    } else {
        let replacement = OutboundReplacement::new(expected.clone(), candidate.legacy()?)?;
        backend.replace_outbound_snapshot(&replacement).await
    }
}

fn complete_only() -> BoxliteError {
    BoxliteError::Unsupported("outbound policy requires the complete policy interface".into())
}

async fn read_confirmed_candidate(
    backend: &dyn NetworkBackend,
    candidate: &OutboundSnapshot,
) -> BoxliteResult<()> {
    let observed = backend.outbound_snapshot().await?;
    if observed.application_state == OutboundApplicationState::Confirmed
        && observed.snapshot == *candidate
    {
        return Ok(());
    }
    Err(BoxliteError::InvalidState(format!(
        "observed outbound revision {} in phase {:?} does not confirm candidate {}",
        observed.snapshot.revision, observed.application_state, candidate.revision
    )))
}
