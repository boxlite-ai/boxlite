//! Only the writer committing Draining -> Deleting may issue a GCE delete.
//! A successor observing Deleting reconciles the original request instead.
use crate::observations::idle;
use crate::{Result, Sample};
pub use cp_contracts::runner::drain::{Stage, Target};
use serde::{Deserialize, Serialize};

/// Preserve both observations until the controller has checked each one.
#[derive(Debug, PartialEq, Eq)]
pub struct Removal {
    pub disks_reconciled: bool,
    pub credentials_revoked: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Intent {
    Proceed,
    Cancel,
    Hold,
}

#[derive(Debug, Serialize, Deserialize)]
struct Inventory {
    reservations: u64,
    authorized_attempts: u64,
    pg_owners: u64,
    local_boxes: u64,
    active_sessions: u64,
    retained_data: u64,
    pending_cleanup: u64,
    pending_results: u64,
    accepted_operations: u64,
    usage_persisted: bool,
    inventory_complete: bool,
    runner_retired: bool,
    ledger_epoch: u64,
    stream_epoch: u64,
    event_seq: u64,
    snapshot_seq: u64,
}

impl Inventory {
    fn empty(&self, sample: &Sample, now_ms: u64) -> bool {
        let (info, snap, ledger) = sample;
        self.inventory_complete
            && self.runner_retired
            && self.usage_persisted
            && [
                self.reservations,
                self.authorized_attempts,
                self.pg_owners,
                self.local_boxes,
                self.active_sessions,
                self.retained_data,
                self.pending_cleanup,
                self.pending_results,
                self.accepted_operations,
            ]
            .iter()
            .all(|&n| n == 0)
            && info.drained_sample(snap, ledger, now_ms)
            && self.ledger_epoch == snap.ledger_epoch
            && self.stream_epoch == snap.stream_epoch
            && self.event_seq == snap.event_seq
            && self.snapshot_seq == snap.snapshot_seq
            && idle(sample)
    }
}

/// The API must atomically reject a changed owner, control revision or
/// additional stop during resume. A fresh heartbeat alone proves none of them.
#[derive(Debug, Serialize, Deserialize)]
struct Report {
    target: Target,
    action: String,
    control_rev: u64,
    fence_owner: String,
    reservations_closed: bool,
    prior_dispatches_checked: bool,
    other_stops_cleared: bool,
    migration_settled: bool,
    runner_accepting: bool,
    inventory: Option<Inventory>,
    operation_id: Option<String>,
    disks_reconciled: bool,
    credentials_revoked: bool,
}

trait Control {
    fn call(&self, action: &str, target: &Target) -> impl Future<Output = Result<Report>> + Send;
}

#[derive(Clone)]
pub struct Api(cp_http::Client);
impl Control for Api {
    async fn call(&self, action: &str, target: &Target) -> Result<Report> {
        Ok(self
            .0
            .send(
                reqwest::Method::POST,
                &["internal", "runner", "drain", action],
                &[],
                Some((serde_json::to_vec(target)?.into(), "application/json")),
                cp_common::telemetry::Stage::Http,
            )
            .await?
            .json()
            .await?)
    }
}

async fn report(api: &impl Control, action: &str, target: &Target) -> Result<Report> {
    let r = api.call(action, target).await?;
    if r.action != action || r.target != *target || r.fence_owner != target.plan_id {
        return Err("wrong plan or stale drain response".into());
    }
    Ok(r)
}

impl Api {
    pub fn new(client: cp_http::Client) -> Self {
        Self(client)
    }

    /// Persist each result with a revision check before taking the next step.
    pub async fn advance(
        &self,
        target: &Target,
        sample: &Sample,
        now_ms: u64,
        intent: Intent,
    ) -> Result<Target> {
        if intent != Intent::Hold
            && sample.1.applied_control_rev != Some(sample.0.control_rev)
            && matches!(
                target.stage,
                Stage::Planned | Stage::Cancelling | Stage::Resuming
            )
        {
            self.redeliver(target, sample, now_ms).await?;
            return Ok(target.clone());
        }
        advance(self, target, sample, now_ms, intent).await
    }

    /// Only a subsequent adopted heartbeat may advance the plan.
    pub(crate) async fn redeliver(
        &self,
        target: &Target,
        sample: &Sample,
        now_ms: u64,
    ) -> Result<()> {
        let (info, snap, ledger) = sample;
        if !target.matches(info) || !info.pending_control(snap, ledger, now_ms) {
            return Err("unverified Runner heartbeat".into());
        }
        let delta = info.control_rev.checked_sub(target.control_rev);
        let action = match (target.stage, info.draining, delta) {
            (Stage::Planned | Stage::Cancelling, true, Some(1)) => "stop",
            (Stage::Cancelling, false, Some(1 | 2)) | (Stage::Resuming, false, Some(0)) => "resume",
            _ => return Err("unexpected pending control".into()),
        };
        let r = report(self, action, target).await?;
        if r.control_rev != info.control_rev || !r.other_stops_cleared || !r.migration_settled {
            return Err("changed control during delivery".into());
        }
        Ok(())
    }

    /// Match the independently verified operation even when the original
    /// writer did not save a receipt before handing off the plan.
    pub async fn confirm_removed(&self, target: &Target, operation: &str) -> Result<Removal> {
        if target.stage != Stage::Deleting {
            return Err("no deletion to confirm".into());
        }
        let r = report(self, "removed", target).await?;
        if r.control_rev != target.control_rev {
            return Err("stale retirement revision".into());
        }
        if operation.trim().is_empty() || r.operation_id.as_deref() != Some(operation) {
            return Err("unconfirmed deletion operation".into());
        }
        Ok(Removal {
            disks_reconciled: r.disks_reconciled,
            credentials_revoked: r.credentials_revoked,
        })
    }
}

async fn advance(
    api: &impl Control,
    target: &Target,
    sample: &Sample,
    now_ms: u64,
    intent: Intent,
) -> Result<Target> {
    let (info, snap, ledger) = sample;
    if intent == Intent::Hold
        || matches!(
            target.stage,
            Stage::Deleting | Stage::Deleted | Stage::Cancelled
        )
    {
        return Ok(target.clone());
    }
    if !target.matches(info) || !info.sample_matches(snap, ledger, now_ms) {
        return Err("drain target changed or stale heartbeat".into());
    }
    let revision = target.control_rev;
    let next = match target.stage {
        Stage::Planned => {
            // A lost stop response can leave the registration one revision ahead.
            // Reconcile by plan ID, never infer ownership from draining=true.
            let action = if info.draining { "inspect" } else { "stop" };
            if !info.draining
                && (info.control_rev != revision || !info.can_create(snap, ledger, now_ms))
            {
                return Err("registration changed before stop".into());
            }
            if intent == Intent::Cancel {
                return Ok(target.transition(Stage::Cancelling, revision));
            }
            let r = report(api, action, target).await?;
            if !r.reservations_closed
                || r.control_rev <= revision
                || (info.draining && info.control_rev != r.control_rev)
            {
                return Err("stop not confirmed".into());
            }
            target.transition(Stage::Draining, r.control_rev)
        }
        Stage::Draining => {
            // The plan retains its original stop revision across retries.
            // Only the plan owner can attest to the later retirement command.
            if info.control_rev < revision || !info.drain_confirmed(snap, now_ms) {
                return Err("Runner has not applied the plan fence".into());
            }
            if intent == Intent::Cancel {
                if info.control_rev != revision || snap.retiring || snap.retired {
                    return Err("cannot cancel a superseded stop".into());
                }
                target.transition(Stage::Cancelling, revision)
            } else {
                let r = report(api, "retire", target).await?;
                if r.control_rev <= revision
                    || r.control_rev != info.control_rev
                    || !snap.retiring
                    || !snap.retired
                    || !r.reservations_closed
                    || !r.prior_dispatches_checked
                    || !r.migration_settled
                    || !r.other_stops_cleared
                    || !r.inventory.is_some_and(|inv| inv.empty(sample, now_ms))
                {
                    return Err("retirement not confirmed by API and Runner".into());
                }
                target.transition(Stage::Deleting, r.control_rev)
            }
        }
        Stage::Cancelling => {
            // Only a new non-draining revision can exclude a delayed stop.
            // There is no owned decision for inspect to return yet.
            if !info.draining && info.control_rev == revision {
                if !info.can_create(snap, ledger, now_ms) || !snap.accepting_start {
                    return Err("waiting for the original Runner".into());
                }
                let sealed = report(api, "resume", target).await?;
                if revision.checked_add(1) != Some(sealed.control_rev)
                    || !sealed.other_stops_cleared
                    || !sealed.migration_settled
                {
                    return Err("unconfirmed cancellation before stop".into());
                }
                return Ok(target.transition(Stage::Resuming, sealed.control_rev));
            }
            let r = report(api, "inspect", target).await?;
            if !r.other_stops_cleared
                || !r.migration_settled
                || r.control_rev != info.control_rev
                || r.control_rev < revision
            {
                return Err("cannot release a fence of unknown ownership".into());
            }
            // A previous writer may have lost its reply after the Runner
            // applied the resume. Adopt that decision without another write.
            if !info.draining {
                if r.control_rev <= revision
                    || !r.runner_accepting
                    || r.reservations_closed
                    || !info.can_create(snap, ledger, now_ms)
                    || !snap.accepting_start
                {
                    return Err("inconsistent resume evidence".into());
                }
                return Ok(target.transition(Stage::Resuming, r.control_rev));
            }
            if r.runner_accepting || !r.reservations_closed || !info.drain_confirmed(snap, now_ms) {
                return Err("waiting for the stopped Runner".into());
            }
            let resumed = report(api, "resume", target).await?;
            if resumed.control_rev <= revision
                || resumed.control_rev < r.control_rev
                || !resumed.other_stops_cleared
                || !resumed.migration_settled
            {
                return Err("resume not confirmed".into());
            }
            target.transition(Stage::Resuming, resumed.control_rev)
        }
        Stage::Resuming => {
            if revision != info.control_rev
                || !info.can_create(snap, ledger, now_ms)
                || !snap.accepting_start
            {
                return Err("waiting for resumed Runner".into());
            }
            let r = report(api, "inspect", target).await?;
            if r.control_rev != revision
                || !r.runner_accepting
                || r.reservations_closed
                || !r.other_stops_cleared
                || !r.migration_settled
            {
                return Err("scheduling has not resumed".into());
            }
            target.transition(Stage::Cancelled, revision)
        }
        _ => unreachable!(),
    };
    Ok(next)
}

#[cfg(test)]
mod tests;
