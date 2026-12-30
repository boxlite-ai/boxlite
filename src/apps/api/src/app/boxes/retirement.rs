use super::{Boxes, DrainChange};
use crate::{ApiError, INVALID, ResultOf, UNAVAILABLE, now};
use cp_contracts::{
    redis::{
        HashRecord,
        native::{RunnerInfo, RunnerLedger, RunnerSnapshot},
    },
    types::MAX_LUA,
};

/// Evidence owned by the plan, migration, session and usage services. A
/// Runner heartbeat cannot establish any of these facts on their behalf.
pub struct RetirementChecks {
    pub prior_dispatches_checked: bool,
    pub authorized_attempts: u64,
    pub accepted_operations: u64,
    pub active_sessions: u64,
    pub retained_data: u64,
    pub pending_cleanup: u64,
    pub migration_settled: bool,
    pub other_stops_cleared: bool,
    pub usage_persisted: bool,
}

impl RetirementChecks {
    pub(super) fn clear(&self) -> bool {
        self.prior_dispatches_checked
            && self.migration_settled
            && self.other_stops_cleared
            && self.usage_persisted
            && self.authorized_attempts == 0
            && self.accepted_operations == 0
            && self.active_sessions == 0
            && self.retained_data == 0
            && self.pending_cleanup == 0
    }
}

/// Point-in-time proof for the plan owner. A later snapshot or process
/// requires a new check. This receipt cannot authorize cloud deletion.
#[derive(Debug)]
pub struct RetirementReceipt {
    pub runner_id: String,
    pub runner_process_id: String,
    pub plan_id: String,
    pub control_rev: u64,
    pub ledger_epoch: u64,
    pub stream_epoch: u64,
    pub event_seq: u64,
    pub snapshot_seq: u64,
}

impl Boxes {
    /// Pass the confirmed stop revision on every retry. None means that
    /// delivery or a fresh Runner acknowledgement is still outstanding.
    pub async fn retire_runner(&self, stop: &DrainChange) -> ResultOf<Option<RetirementReceipt>> {
        let core = &self.core;
        if core.stop.is_cancelled() {
            return Err(UNAVAILABLE);
        }
        if !stop.draining
            || stop.plan_id.trim().is_empty()
            || !(1..MAX_LUA).contains(&stop.control_rev)
        {
            return Err(INVALID);
        }
        core.access.authorize_drain(stop)?;
        let changed = ApiError::new(409, "runner_control_changed");
        let mut row = core
            .runners
            .snapshots(std::slice::from_ref(&stop.runner_id))
            .await?
            .pop()
            .ok_or(UNAVAILABLE)?;
        let host = &row.host;
        let retiring = host.control.retiring;
        if host.process != stop.runner_process_id
            || !host.control.draining
            || host.control.control_version != stop.control_rev + u64::from(retiring)
            || row.registration.get("drain_plan_id") != Some(&stop.plan_id)
        {
            return Err(changed);
        }
        let info = RunnerInfo::read(&row.registration).map_err(|_| UNAVAILABLE)?;
        info.check_identity(&info.project_id, &core.cfg.region)
            .map_err(|_| UNAVAILABLE)?;
        if info.route_until_ms <= now() {
            return Err(UNAVAILABLE);
        }
        let sample = RunnerSnapshot::read(&row.sample).map_err(|_| UNAVAILABLE)?;
        if retiring && !info.drain_confirmed(&sample, now()) {
            // Publication may have succeeded just before the RPC was lost.
            core.client.deliver_control(host).await?;
            return Ok(None);
        }
        core.runners.reconcile_sample(&mut row).await?;
        let ledger = RunnerLedger::read(&row.ledger).map_err(|_| UNAVAILABLE)?;
        let busy = ApiError::new(409, "runner_not_drained");
        if !info.drained_sample(&sample, &ledger, now())
            || sample.retiring != retiring
            || (!retiring && sample.retired)
            || row.sample.get("pending_results").map(String::as_str) != Some("0")
            || row.ledger.get("holds").map(String::as_str) != Some("0")
        {
            return Err(busy);
        }
        let (dependent, empty) = tokio::try_join!(
            core.lifecycle.has_dependents(&stop.runner_id),
            core.client.inventory_empty(&row.host),
        )?;
        if dependent || !empty || !core.access.verify_retirement(stop, &info, &sample)?.clear() {
            return Err(busy);
        }
        // Recheck the same process, sample and ledger revision after the
        // independent reads, both when publishing and when confirming.
        let check = crate::store::runner::ControlCheck::Retire(&row);
        let rev = core.runners.control(stop, Some(check)).await?;
        if !retiring {
            let host = core.runners.host(&stop.runner_id).await?;
            if host.process != stop.runner_process_id
                || host.control.control_version != rev
                || !host.control.retiring
            {
                return Err(changed);
            }
            core.client.deliver_control(&host).await?;
            return Ok(None);
        }
        Ok(sample.retired.then(|| RetirementReceipt {
            runner_id: info.runner_id,
            runner_process_id: info.runner_process_id,
            plan_id: stop.plan_id.clone(),
            control_rev: rev,
            ledger_epoch: sample.ledger_epoch,
            stream_epoch: sample.stream_epoch,
            event_seq: sample.event_seq,
            snapshot_seq: sample.snapshot_seq,
        }))
    }
}
