//! A failed Destroy remains replayable while a separate intent owns cleanup.
//! Both intents must still describe the same creation, instance and run.
use super::*;
use crate::store::operation::Phase;
use serde::{Deserialize, Serialize};

pub(crate) enum CleanupProgress {
    Pending(ExecutionResult),
    Executed(ExecutionResult),
    Verified,
}

/// A rejected attempt has no Runner result to confirm. Persist the API's
/// evidence against the private intent, separately from the failed result.
#[derive(Serialize, Deserialize)]
#[serde(tag = "source", rename = "api_verified_removal")]
pub(crate) struct VerifiedRemoval {
    pub failed_result_id: String,
    pub instance_id: String,
    pub owner_version: u64,
    pub run_epoch: u64,
    pub runner_id: String,
    pub runner_process_id: String,
    pub stream_epoch: u64,
    pub ledger_epoch: u64,
    pub release_seq: u64,
}

impl LifecycleStore {
    pub async fn plan_cleanup(&self, failed: &Operation, cleanup: &Operation) -> ResultOf<()> {
        let inserted = sqlx::query(
            "INSERT INTO box_lifecycle_intent
                (org_id,box_id,operation_id,creation_operation_id,desired_state,target_box_op_seq,request_hash)
             SELECT b.org_id,b.box_id,$3,b.operation_id,'DESTROYED',$5,y.request_hash
             FROM box_lifecycle b JOIN box_lifecycle_intent y USING (org_id,box_id)
             WHERE b.org_id=$1::text::uuid AND b.box_id=$2 AND b.operation_id=$4 AND b.box_op_seq=$5-1
               AND b.runner_id=$6::text::uuid AND b.owner_version=$7 AND b.instance_id=$8 AND b.run_epoch=$9
               AND b.region_id=$10 AND b.delete_requested AND b.state='PENDING_VERIFY'
               AND y.operation_id=$11 AND y.request_hash=$12 AND y.terminal IS NOT NULL
               AND y.target_box_op_seq=b.box_op_seq AND y.creation_operation_id=b.operation_id
               AND y.desired_state='DESTROYED' ON CONFLICT DO NOTHING"
        ).bind(&cleanup.org).bind(&cleanup.box_id).bind(&cleanup.id).bind(&cleanup.creation)
            .bind(number(cleanup.box_op_seq)?).bind(&cleanup.runner).bind(number(cleanup.owner)?)
            .bind(&cleanup.instance).bind(number(cleanup.epoch)?).bind(&self.region)
            .bind(&failed.id).bind(&failed.hash).execute(self.db.pool()).await.map_err(|_|UNKNOWN)?;
        if inserted.rows_affected() == 0 {
            self.cleanup_progress(failed, cleanup).await?;
        }
        self.invalidate(cleanup);
        Ok(())
    }

    /// Recheck the primary before dispatch and after a lost commit reply.
    /// Only the private operation can complete the next operation in the sequence.
    pub async fn cleanup_progress(
        &self,
        failed: &Operation,
        cleanup: &Operation,
    ) -> ResultOf<CleanupProgress> {
        let row=sqlx::query(
            "SELECT y.box_id,y.request_hash,y.response,y.terminal,z.terminal AS resolution,b.state
             FROM box_lifecycle b JOIN box_lifecycle_intent y USING (org_id,box_id)
             JOIN box_lifecycle_intent z USING (org_id,box_id)
             WHERE b.org_id=$1::text::uuid AND b.box_id=$2 AND b.operation_id=$4 AND b.delete_requested
               AND b.runner_id=$6::text::uuid AND b.owner_version=$7 AND b.instance_id=$8 AND b.run_epoch=$9
               AND b.region_id=$10 AND y.operation_id=$11 AND y.terminal IS NOT NULL
               AND z.operation_id=$3 AND z.request_hash=y.request_hash AND z.target_box_op_seq=$5
               AND y.creation_operation_id=b.operation_id AND z.creation_operation_id=b.operation_id
               AND y.desired_state='DESTROYED' AND z.desired_state=y.desired_state
               AND y.target_box_op_seq=z.target_box_op_seq-1
               AND b.box_op_seq=CASE WHEN z.terminal IS NULL THEN y.target_box_op_seq ELSE z.target_box_op_seq END"
        ).bind(&cleanup.org).bind(&cleanup.box_id).bind(&cleanup.id).bind(&cleanup.creation)
            .bind(number(cleanup.box_op_seq)?).bind(&cleanup.runner).bind(number(cleanup.owner)?)
            .bind(&cleanup.instance).bind(number(cleanup.epoch)?).bind(&self.region)
            .bind(&failed.id).fetch_optional(self.db.pool()).await.map_err(|_|UNAVAILABLE)?.ok_or(UNKNOWN)?;
        let original = Self::decode_committed(&row, failed)?.result;
        if original.outcome() != ExecutionOutcome::Failed
            || original.result_version != failed.result_version
            || original.run_epoch != failed.epoch
            || original.instance_id != failed.instance
            || original.result_id.is_empty()
        {
            return Err(UNKNOWN);
        }
        let state: &str = row.get("state");
        let Some(raw) = row.get::<Option<&[u8]>, _>("resolution") else {
            return (state == "PENDING_VERIFY")
                .then_some(CleanupProgress::Pending(original))
                .ok_or(UNKNOWN);
        };
        if failed.phase == Phase::VerifyingRemoval {
            let proof: VerifiedRemoval = serde_json::from_slice(raw).map_err(|_| UNKNOWN)?;
            let target = failed.target()?;
            if state != "DESTROYED"
                || proof.failed_result_id != original.result_id
                || proof.instance_id != failed.instance
                || proof.owner_version != failed.owner
                || proof.run_epoch != failed.epoch
                || proof.runner_id != target.runner
                || proof.stream_epoch != target.stream
                || proof.ledger_epoch != target.ledger
                || proof.runner_process_id.is_empty()
                || proof.release_seq <= target.acked_before
            {
                return Err(UNKNOWN);
            }
            return Ok(CleanupProgress::Verified);
        }
        let result = ExecutionResult::decode(raw).map_err(|_| UNKNOWN)?;
        if result.org_id != cleanup.org
            || result.box_id != cleanup.box_id
            || result.operation_id != cleanup.id
            || result.attempt_no != cleanup.attempt
            || result.box_op_seq != cleanup.box_op_seq
            || result.runner_id != cleanup.runner
            || result.instance_id != cleanup.instance
            || result.run_epoch != cleanup.epoch
            || result.result_version == 0
            || !matches!(
                (state, result.outcome()),
                ("DESTROYED", ExecutionOutcome::Succeeded)
                    | ("PENDING_VERIFY", ExecutionOutcome::Failed)
            )
        {
            return Err(UNKNOWN);
        }
        Ok(CleanupProgress::Executed(result))
    }

    pub async fn commit_verified_removal(
        &self,
        cleanup: &Operation,
        proof: &VerifiedRemoval,
    ) -> ResultOf<()> {
        let terminal = serde_json::to_vec(proof).map_err(|_| UNKNOWN)?;
        self.write_change(cleanup, "DESTROYED", cleanup.epoch, "", 0, &terminal)
            .await
    }
}
