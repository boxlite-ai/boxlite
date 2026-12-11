//! Runtime ownership of revision publication and durable pending attempts.

use super::*;
use crate::net::constants::OUTBOUND_REQUIRES_RUNNING;
use crate::net::{
    OutboundApplicationState, OutboundRecoveryStatus, OutboundReplaceOutcome, OutboundReplacement,
    OutboundRevision, OutboundSnapshot, OutboundSnapshotStatus, OutboundStatus,
};
use crate::runtime::options::OutboundNetworkConfig;

// Bound observation independently of an updater and of custom backend behavior.
const STATUS_READBACK_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_OUTBOUND_DISPATCHES: usize = 16;
const GVPROXY_REPLACEMENT_BODY_LIMIT: usize = 64 * 1024;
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

impl BoxImpl {
    pub(super) async fn persisted_outbound(&self) -> BoxliteResult<OutboundSnapshot> {
        let (state, control) = self.read_committed_outbound().await?;
        Ok(self.snapshot_from_state(&state, control.as_ref()))
    }

    async fn read_committed_outbound(&self) -> BoxliteResult<(BoxState, Option<OutboundControl>)> {
        let runtime = self.runtime.clone();
        let id = self.config.id.clone();
        tokio::task::spawn_blocking(move || runtime.box_manager.outbound_state(&id))
            .await
            .map_err(|error| {
                BoxliteError::Internal(format!("outbound state read failed: {error}"))
            })?
    }

    async fn read_outbound_observation_state(
        &self,
        run: Option<BoxRun>,
    ) -> BoxliteResult<Option<(BoxState, Option<OutboundControl>)>> {
        let runtime = self.runtime.clone();
        let id = self.config.id.clone();
        tokio::task::spawn_blocking(move || {
            let check = |exited| {
                if exited {
                    return Ok(None);
                }
                match runtime.box_manager.outbound_state(&id) {
                    Ok(current) => Ok(Some(current)),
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

    fn snapshot_from_state(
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
            let Some((current, current_control)) = self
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
        candidate.policy.validate()?;
        self.with_operation_lock(self.replace_outbound_locked(candidate, write))
            .await
    }

    async fn replace_outbound_locked(
        &self,
        candidate: OutboundSnapshot,
        write: OutboundWrite<'_>,
    ) -> BoxliteResult<OutboundReplaceOutcome> {
        let (state, mut stored) = self.read_committed_outbound().await?;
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

fn outbound_policy_fits(policy: &OutboundNetworkConfig) -> BoxliteResult<bool> {
    serde_json::to_vec(policy)
        .map(|bytes| bytes.len() <= GVPROXY_REPLACEMENT_BODY_LIMIT)
        .map_err(|error| BoxliteError::Internal(error.to_string()))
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
