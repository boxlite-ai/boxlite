//! Only the writer committing Draining -> Deleting may issue a GCE delete.
//! A successor observing Deleting reconciles the original request instead.
use crate::observations::idle;
use crate::{Result, Sample};
use cp_contracts::redis::native::RunnerInfo;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Planned,
    Draining,
    Cancelling,
    Resuming,
    Cancelled,
    Deleting,
    Deleted,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Target {
    pub plan_id: String,
    pub project_id: String,
    pub zone: String,
    pub name: String,
    pub vm_instance_id: String,
    pub runner_id: String,
    pub runner_process_id: String,
    pub data_disk_ref: String,
    pub control_rev: u64,
    pub stage: Stage,
    pub delete_request_id: String,
    pub operation_id: Option<String>,
}

impl Target {
    pub fn new(plan_id: &str, name: &str, info: &RunnerInfo) -> Result<Self> {
        if [
            plan_id,
            name,
            &info.project_id,
            &info.zone,
            &info.vm_instance_id,
            &info.runner_id,
            &info.runner_process_id,
            &info.data_disk_ref,
        ]
        .iter()
        .any(|s| s.trim().is_empty())
            || info.boot_seq == 0
            || info.draining
            || info.control_rev == u64::MAX
        {
            return Err("missing scale-in identity or host already fenced".into());
        }
        Ok(Self {
            plan_id: plan_id.to_owned(),
            project_id: info.project_id.clone(),
            zone: info.zone.clone(),
            name: name.to_owned(),
            vm_instance_id: info.vm_instance_id.clone(),
            runner_id: info.runner_id.clone(),
            runner_process_id: info.runner_process_id.clone(),
            data_disk_ref: info.data_disk_ref.clone(),
            control_rev: info.control_rev,
            stage: Stage::Planned,
            delete_request_id: uuid::Uuid::new_v4().to_string(),
            operation_id: None,
        })
    }

    pub fn settled(
        &self,
        original_gone: bool,
        disks_reconciled: bool,
        credentials_revoked: bool,
    ) -> Result<Self> {
        if self.stage != Stage::Deleting
            || !original_gone
            || !disks_reconciled
            || !credentials_revoked
        {
            return Err("incomplete VM retirement evidence".into());
        }
        Ok(self.transition(Stage::Deleted, self.control_rev))
    }

    fn transition(&self, stage: Stage, control_rev: u64) -> Self {
        let mut next = self.clone();
        next.stage = stage;
        next.control_rev = control_rev;
        next
    }

    fn matches(&self, info: &RunnerInfo) -> bool {
        self.vm_instance_id == info.vm_instance_id
            && self.runner_id == info.runner_id
            && self.project_id == info.project_id
            && self.zone == info.zone
            && self.runner_process_id == info.runner_process_id
            && self.data_disk_ref == info.data_disk_ref
    }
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
        advance(self, target, sample, now_ms, intent).await
    }

    pub async fn confirm_removed(&self, target: &Target) -> Result<bool> {
        if target.stage != Stage::Deleting {
            return Err("no deletion to confirm".into());
        }
        let r = report(self, "removed", target).await?;
        Ok(r.disks_reconciled && r.credentials_revoked)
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
            let r = report(api, "inspect", target).await?;
            if !r.other_stops_cleared
                || !r.migration_settled
                || r.control_rev != info.control_rev
                || r.control_rev < revision
            {
                return Err("cannot release a fence of unknown ownership".into());
            }
            // With the same plan key, resume atomically closes a still-undelivered
            // stop or returns the revision of an already committed resume.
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
