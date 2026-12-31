//! The executor, primary plan and live registration are independent checks.
//! Never infer a stop owner from a draining heartbeat.
mod removal;
use super::{Boxes, DrainChange};
use crate::{ApiError, INVALID, ResultOf, UNAVAILABLE, now};
use cp_contracts::redis::{
    HashRecord,
    native::{RunnerInfo, RunnerLedger, RunnerSnapshot},
};
use cp_contracts::runner::drain::{Stage, Target};
pub use removal::{Deletion, DiskCheck, DiskState, RemovalChecks};
use serde_json::{Value, json};

const CHANGED: ApiError = ApiError::new(409, "runner_control_changed");
const FORBIDDEN: ApiError = ApiError::new(403, "plan_forbidden");
const MISSING: ApiError = ApiError::new(503, "runner_evidence_unavailable");

/// Independently verified facts for exactly one incoming request. The verifier
/// sets the earliest applicable deadline and checks the original VM and disks.
#[derive(Clone)]
pub struct RunnerAuthority {
    pub plan_id: String,
    pub writer_term: String,
    pub plan_revision: i64,
    pub pool_revision: i64,
    pub config_version: i64,
    pub boot_seq: u64,
    pub stream_epoch: u64,
    pub valid_until_ms: u64,
    pub migration_settled: bool,
    pub other_stops_cleared: bool,
    pub deletion: Option<Deletion>,
}

fn plan_status(action: &str, target: &Target) -> ResultOf<&'static str> {
    if !target.valid_request() {
        return Err(INVALID);
    }
    match (action, target.stage) {
        ("stop" | "inspect", Stage::Planned) | ("retire" | "inspect", Stage::Draining) => {
            Ok("draining")
        }
        ("inspect" | "resume" | "stop", Stage::Cancelling) => Ok("cancelling"),
        ("inspect" | "resume", Stage::Resuming) => Ok("resuming"),
        ("removed", Stage::Deleting) => Ok("deleting"),
        _ => Err(INVALID),
    }
}

impl Boxes {
    pub(crate) async fn runner_operation(
        &self,
        bearer: &str,
        operation: &str,
        body: &[u8],
    ) -> ResultOf<Value> {
        let core = &self.core;
        let authority = core
            .access
            .runner_authority(bearer, operation, body)
            .await?;
        let action = operation.strip_prefix("drain/").ok_or(FORBIDDEN)?;
        let target: Target = serde_json::from_slice(body).map_err(|_| INVALID)?;
        let status = plan_status(action, &target)?;
        if authority.plan_id != target.plan_id
            || authority.writer_term.trim().is_empty()
            || authority.valid_until_ms <= now()
            || authority.plan_revision < 0
            || authority.pool_revision <= 0
            || authority.config_version <= 0
        {
            return Err(FORBIDDEN);
        }
        // Both the request and the saved plan could carry the same wrong
        // Runner UUID. Reconstruct it without a live host or mutable VM name.
        if !cp_contracts::config::in_region(&target.zone, &core.cfg.region)
            || target.runner_id
                != crate::backend::registration::runner_id(
                    &core.cfg.environment,
                    &target.project_id,
                    &target.zone,
                    &target.vm_instance_id,
                )
        {
            return Err(CHANGED);
        }
        let plan = core
            .lifecycle
            .check_drain_plan(&core.cfg.environment, &authority, status, &target)
            .await?;
        let initial = plan.initial_revision;
        if core.stop.is_cancelled() || now() >= authority.valid_until_ms {
            return Err(FORBIDDEN);
        }
        // Expiry and a pending pool pause prevent new stops and retirements.
        // A published stop must reach the process before it can resume.
        if plan.retry_only && action != "stop" {
            return Err(CHANGED);
        }
        if action == "removed" {
            return self
                .removed(
                    &authority,
                    &target,
                    plan.operation_id.as_deref(),
                    plan.attachments.as_deref(),
                )
                .await;
        }
        let row = core.runners.inspect(&target.runner_id).await?;
        let info = RunnerInfo::read(&row.registration).map_err(|_| UNAVAILABLE)?;
        let sample = RunnerSnapshot::read(&row.sample).map_err(|_| UNAVAILABLE)?;
        let ledger = RunnerLedger::read(&row.ledger).map_err(|_| UNAVAILABLE)?;
        info.check_identity(&target.project_id, &core.cfg.region)
            .map_err(|_| CHANGED)?;
        if !target.matches(&info)
            || info.boot_seq != authority.boot_seq
            || ledger.stream_epoch != authority.stream_epoch
            || ledger.ledger_epoch != core.cfg.ledger_epoch
        {
            return Err(CHANGED);
        }
        let at = now();
        if core.stop.is_cancelled() || at >= authority.valid_until_ms {
            return Err(FORBIDDEN);
        }
        if info.route_until_ms <= at {
            return Err(MISSING);
        }
        let owned = row.registration.get("drain_plan_id") == Some(&target.plan_id);
        let can_change = authority.other_stops_cleared && authority.migration_settled;
        let heartbeat = row.sample.get("draining").map(String::as_str);
        // Cancellation can win the first revision. If a stop won instead,
        // reopening requires the second revision.
        let resume_revision = match target.stage {
            Stage::Cancelling => {
                info.control_rev == initial + 2
                    || (target.control_rev == initial && info.control_rev == initial + 1)
            }
            Stage::Resuming => info.control_rev == target.control_rev,
            _ => false,
        };
        let mut change = DrainChange {
            runner_id: target.runner_id.clone(),
            runner_process_id: target.runner_process_id.clone(),
            plan_id: target.plan_id.clone(),
            control_rev: info.control_rev,
            draining: action != "resume",
        };
        let verified = Some((&row, authority.valid_until_ms));
        if !info.sample_matches(&sample, &ledger, at) {
            // Never deliver from inspect. Recheck the exact three hashes
            // and grant in the slot before retrying the original version.
            let original = match action {
                "stop" => {
                    info.draining
                        && target.control_rev == initial
                        && info.control_rev == initial + 1
                }
                "resume" => !info.draining && resume_revision,
                _ => false,
            };
            let prior = if info.control_rev == initial + 2 {
                heartbeat == Some("1")
                    && row
                        .sample
                        .get("draining_reason")
                        .is_some_and(|v| v == "api_control")
                    && !sample.accepting_create
                    && !sample.accepting_start
            } else {
                heartbeat == Some("0")
            };
            if !original
                || !prior
                || !owned
                || !can_change
                || row.host.control.retiring
                || row.registration.get("last_heartbeat") != row.sample.get("heartbeat_seq")
                || !info.pending_control(&sample, &ledger, at)
            {
                return Err(MISSING);
            }
            change.control_rev = info.control_rev - 1;
            let revision = self.apply_drain(&change, verified).await?;
            return Ok(authority.report(action, &target, revision, false));
        }
        if action == "stop" && (plan.retry_only || target.stage == Stage::Cancelling) {
            return Err(CHANGED);
        }
        let accepting = !row.host.control.retiring
            && info.can_create(&sample, &ledger, at)
            && sample.accepting_start
            && heartbeat == Some("0");
        let stopped = owned
            && info.control_rev == initial + 1
            && info.drain_confirmed(&sample, at)
            && !row.host.control.retiring
            && !sample.retiring
            && !sample.retired
            && heartbeat == Some("1");
        let resumed = owned && resume_revision && accepting && can_change;
        let unissued =
            target.control_rev == initial && info.control_rev == initial && !owned && accepting;
        let (revision, open) = match action {
            "stop" if info.control_rev == initial && accepting && can_change => {
                (self.apply_drain(&change, verified).await?, false)
            }
            "stop" | "inspect" if stopped && target.stage != Stage::Resuming => {
                (info.control_rev, false)
            }
            "inspect" | "resume" if resumed => (info.control_rev, true),
            "resume"
                if (stopped || unissued) && target.stage == Stage::Cancelling && can_change =>
            {
                // The decision can be recovered by revision. Only the next matching
                // heartbeat can report that the same process is accepting work.
                (self.apply_drain(&change, verified).await?, false)
            }
            "retire" if stopped => {
                let checks = core.access.verify_retirement(&change, &info, &sample)?;
                if !checks.clear()
                    || !info.drained_sample(&sample, &ledger, at)
                    || core.lifecycle.has_dependents(&target.runner_id).await?
                    || !core.client.inventory_empty(&row.host).await?
                {
                    return Err(ApiError::new(409, "runner_not_drained"));
                }
                // Continuous protection through retirement is not attested by this sample.
                return Err(MISSING);
            }
            _ => return Err(CHANGED),
        };
        Ok(authority.report(action, &target, revision, open))
    }
}

impl RunnerAuthority {
    fn report(&self, action: &str, target: &Target, revision: u64, open: bool) -> Value {
        json!({
            "action":action, "target":target, "control_rev":revision, "fence_owner":target.plan_id,
            "reservations_closed":!open, "prior_dispatches_checked":false,
            "other_stops_cleared":self.other_stops_cleared,
            "migration_settled":self.migration_settled, "runner_accepting":open,
            "inventory":null, "disks_reconciled":false, "credentials_revoked":false,
        })
    }
}
