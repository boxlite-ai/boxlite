//! A status observation can settle an outstanding run, never replace a
//! command result. Read the primary before the RPC and check the same version
//! again on write. No database connection is held during the network call.
use super::*;
use crate::store::{capacity::Run, runner::Host};
use cp_contracts::dispatch::{InstanceEntry, InstanceState};

pub(crate) struct Observed {
    creation: String,
    instance: String,
    version: i64,
    state: String,
    operation: String,
    attempt: u32,
    pub amount: Resources,
}

impl Observed {
    pub fn status(
        &self,
        run: &Run<'_>,
        entry: &InstanceEntry,
        running: bool,
    ) -> ResultOf<&'static str> {
        let resources = entry.allocated.ok_or(UNKNOWN)?;
        if entry.org_id != run.org
            || entry.box_id != run.id
            || entry.instance_id != self.instance
            || entry.run_epoch != run.epoch
            || entry.last_operation_id != self.operation
            || entry.last_attempt_no != self.attempt
            || entry.cleanup_pending
            || resources.disk_bytes != self.amount.disk_bytes
            || entry.spec_cpu_milli != Some(self.amount.cpu_milli)
            || entry.spec_mem_mib != Some(self.amount.memory_mib)
        {
            return Err(UNKNOWN);
        }
        match entry.state() {
            InstanceState::Started
                if running
                    && self.state == "PENDING_VERIFY"
                    && resources.cpu_milli == self.amount.cpu_milli
                    && resources.mem_mib == self.amount.memory_mib =>
            {
                Ok("STARTED")
            }
            InstanceState::Exited | InstanceState::Stopped
                if !running && resources.cpu_milli == 0 && resources.mem_mib == 0 =>
            {
                Ok("STOPPED")
            }
            _ => Err(UNKNOWN),
        }
    }
}

impl LifecycleStore {
    /// A release may arrive before the original command commits. Keep its
    /// check until this generation is visible or a later one supersedes it.
    pub async fn observation(
        &self,
        run: &Run<'_>,
        host: &Host,
        failed: Option<&Operation>,
    ) -> ResultOf<Option<Observed>> {
        let row=sqlx::query(
            "SELECT b.operation_id,b.instance_id,b.box_version,b.run_epoch,b.state,b.delete_requested,
                    b.attempt_no,b.creation_response,i.operation_id AS latest,i.terminal,
                    EXISTS(SELECT FROM box_lifecycle_intent n WHERE n.org_id=b.org_id
                        AND n.box_id=b.box_id AND n.target_version>b.box_version) AS pending
             FROM box_lifecycle b LEFT JOIN box_lifecycle_intent i
               ON i.org_id=b.org_id AND i.box_id=b.box_id AND i.creation_operation_id=b.operation_id
              AND i.target_version=b.box_version
             WHERE b.org_id=$1::text::uuid AND b.box_id=$2 AND b.runner_id=$3::text::uuid
               AND b.owner_version=$4 AND b.region_id=$5"
        ).bind(run.org).bind(run.id).bind(run.runner).bind(number(run.owner)?).bind(&self.region)
            .fetch_optional(self.db.pool()).await.map_err(|_|UNAVAILABLE)?.ok_or(UNKNOWN)?;
        let version: i64 = row.get("box_version");
        let epoch: i64 = row.get("run_epoch");
        let state: String = row.get("state");
        if row.get::<bool, _>("delete_requested")
            || matches!(state.as_str(), "FAILED" | "DESTROYED")
            || epoch > number(run.epoch)?
        {
            return Ok(None);
        }
        if epoch != number(run.epoch)? || row.get::<bool, _>("pending") {
            return Err(UNKNOWN);
        }
        if state == "STOPPED" || (failed.is_some() && state != "PENDING_VERIFY") {
            return Ok(None);
        }
        let creation: String = row.get("operation_id");
        let instance: String = row.get::<Option<_>, _>("instance_id").ok_or(UNKNOWN)?;
        let mut proof = value(row.get("creation_response"))?;
        if proof["stream"] != host.position.stream_epoch
            || proof["ledger"] != host.position.ledger_epoch
        {
            return Err(UNKNOWN);
        }
        let (operation, attempt) = if version == 1 && state == "STARTED" {
            (
                creation.clone(),
                u32::try_from(row.get::<i64, _>("attempt_no")).map_err(|_| UNKNOWN)?,
            )
        } else {
            let raw = row.get::<Option<&[u8]>, _>("terminal").ok_or(UNKNOWN)?;
            let result = ExecutionResult::decode(raw).map_err(|_| UNKNOWN)?;
            if result.org_id != run.org
                || result.box_id != run.id
                || result.runner_id != run.runner
                || result.instance_id != instance
                || result.run_epoch != run.epoch
                || number(result.box_version)? != version
                || row.get::<Option<&str>, _>("latest") != Some(&result.operation_id)
                || (state == "PENDING_VERIFY" && result.outcome() != ExecutionOutcome::Failed)
            {
                return Err(UNKNOWN);
            }
            (result.operation_id, result.attempt_no)
        };
        if let Some(op) = failed
            && (op.id != operation
                || op.attempt != attempt
                || op.creation != creation
                || op.instance != instance
                || number(op.version)? != version)
        {
            return Err(UNKNOWN);
        }
        Ok(Some(Observed {
            creation,
            instance,
            version,
            state,
            operation,
            attempt,
            amount: serde_json::from_value(proof["amount"].take()).map_err(|_| UNKNOWN)?,
        }))
    }

    pub async fn record_observation(
        &self,
        run: &Run<'_>,
        old: &Observed,
        state: &str,
    ) -> ResultOf<()> {
        let result = sqlx::query(
            "UPDATE box_lifecycle b SET state=$10,updated_at=clock_timestamp()
             WHERE b.org_id=$1::text::uuid AND b.box_id=$2 AND b.runner_id=$3::text::uuid
               AND b.owner_version=$4 AND b.run_epoch=$5 AND b.operation_id=$6 AND b.instance_id=$7
               AND b.box_version=$8 AND b.state=$9 AND NOT b.delete_requested AND b.region_id=$11
               AND NOT EXISTS (SELECT FROM box_lifecycle_intent n WHERE n.org_id=b.org_id
                               AND n.box_id=b.box_id AND n.target_version>b.box_version)",
        )
        .bind(run.org)
        .bind(run.id)
        .bind(run.runner)
        .bind(number(run.owner)?)
        .bind(number(run.epoch)?)
        .bind(&old.creation)
        .bind(&old.instance)
        .bind(old.version)
        .bind(&old.state)
        .bind(state)
        .bind(&self.region)
        .execute(self.db.pool())
        .await
        .map_err(|_| UNKNOWN)?;
        (result.rows_affected() == 1).then_some(()).ok_or(UNKNOWN)
    }
}
