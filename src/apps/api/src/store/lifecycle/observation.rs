//! A status observation can settle an outstanding run, never replace a
//! command result. Check the observed operation sequence number again on write. No database
//! connection is held during the network call.
use super::*;
use crate::store::{
    capacity::{Run, RunBalance},
    runner::Host,
};
use cp_contracts::dispatch::{InstanceEntry, InstanceState};

pub(crate) struct Observed {
    creation: String,
    instance: String,
    box_op_seq: i64,
    state: String,
    last_was_stop: bool,
    operation: String,
    attempt: u32,
    pub amount: Resources,
}

impl Observed {
    // The query already checked the Runner, owner version and run epoch.
    pub fn matches_owner(&self, owner: &Owner) -> bool {
        self.creation == owner.creation
            && self.instance == owner.instance
            && u64::try_from(self.box_op_seq) == Ok(owner.box_op_seq)
            && self.amount == owner.amount
            && self.state == owner.state
    }

    pub fn status(
        &self,
        run: &Run<'_>,
        entry: &InstanceEntry,
        balance: RunBalance,
    ) -> ResultOf<&'static str> {
        let resources = entry.allocated.ok_or(UNKNOWN)?;
        // A Stop can fail and leave the guest running. It has no OCCUPY
        // sequence of its own, while the ledger retains the launch's sequence.
        let expected_seq = if self.last_was_stop {
            0
        } else {
            balance.accepted_seq
        };
        if entry.org_id != run.org
            || entry.box_id != run.id
            || entry.instance_id != self.instance
            || entry.run_epoch != run.epoch
            || entry.last_operation_id != self.operation
            || entry.last_attempt_no != self.attempt
            || entry.accepted_seq != expected_seq
            || entry.cleanup_pending
            || resources.disk_bytes != self.amount.disk_bytes
            || entry.spec_cpu_milli != Some(self.amount.cpu_milli)
            || entry.spec_mem_mib != Some(self.amount.memory_mib)
        {
            return Err(UNKNOWN);
        }
        match entry.state() {
            InstanceState::Started
                if balance.running
                    && matches!(self.state.as_str(), "PENDING_VERIFY" | "STARTED")
                    && resources.cpu_milli == self.amount.cpu_milli
                    && resources.mem_mib == self.amount.memory_mib =>
            {
                Ok("STARTED")
            }
            InstanceState::Exited | InstanceState::Stopped
                if !balance.running && resources.cpu_milli == 0 && resources.mem_mib == 0 =>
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
            "SELECT b.operation_id,b.instance_id,b.box_op_seq,b.run_epoch,b.state,b.delete_requested,
                    b.attempt_no,b.creation_response,i.operation_id AS latest,i.terminal,i.desired_state,
                    EXISTS(SELECT FROM box_lifecycle_intent n WHERE n.org_id=b.org_id
                        AND n.box_id=b.box_id AND n.target_box_op_seq>b.box_op_seq) AS pending
             FROM box_lifecycle b LEFT JOIN box_lifecycle_intent i
               ON i.org_id=b.org_id AND i.box_id=b.box_id AND i.creation_operation_id=b.operation_id
              AND i.target_box_op_seq=b.box_op_seq
             WHERE b.org_id=$1::text::uuid AND b.box_id=$2 AND b.runner_id=$3::text::uuid
               AND b.owner_version=$4 AND b.region_id=$5"
        ).bind(run.org).bind(run.id).bind(run.runner).bind(number(run.owner)?).bind(&self.region)
            .fetch_optional(self.db.pool()).await.map_err(|_|UNAVAILABLE)?.ok_or(UNKNOWN)?;
        let box_op_seq: i64 = row.get("box_op_seq");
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
        let (operation, attempt) = if box_op_seq == 1 && state == "STARTED" {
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
                || number(result.box_op_seq)? != box_op_seq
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
                || number(op.box_op_seq)? != box_op_seq)
        {
            return Err(UNKNOWN);
        }
        Ok(Some(Observed {
            creation,
            instance,
            box_op_seq,
            state,
            last_was_stop: row.get::<Option<&str>, _>("desired_state") == Some("STOPPED"),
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
        // An unchanged live run cannot settle a pending exit check.
        if old.state == state {
            return Err(UNKNOWN);
        }
        let recorded = sqlx::query_scalar::<_, bool>(concat!(
            include_str!("observe.sql"),
            include_str!("../usage/close.sql"),
            " SELECT EXISTS (SELECT FROM changed)"
        ))
        .bind(run.org)
        .bind(run.id)
        .bind(run.runner)
        .bind(number(run.owner)?)
        .bind(number(run.epoch)?)
        .bind(&old.creation)
        .bind(&old.instance)
        .bind(old.box_op_seq)
        .bind(&old.state)
        .bind(state)
        .bind(&self.region)
        .fetch_one(self.db.pool())
        .await
        .map_err(|_| UNKNOWN)?;
        recorded.then_some(()).ok_or(UNKNOWN)?;
        if let Some(cache) = &self.cache {
            cache.invalidate_route(run.org, run.id);
        }
        Ok(())
    }
}
