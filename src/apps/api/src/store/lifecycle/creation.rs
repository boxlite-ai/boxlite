//! Read the immutable Create result separately from mutable lifecycle state.
//! A retry can have a different Box ID, reservation and even a different host.
use super::{LifecycleStore, Operation, ResultOf, UNAVAILABLE, UNKNOWN, route::Route};
use crate::{middleware::CreateIo, store::operation::Recovery};
use base64::{Engine, engine::general_purpose::STANDARD};
use cp_contracts::{
    dispatch::{ExecutionOutcome, ExecutionResult},
    types::Resources,
};
use prost::Message;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::Row;

#[derive(Deserialize)]
struct Proof {
    dispatch: String,
    body: Value,
    amount: Resources,
    hold: String,
    process: String,
    stream: u64,
    ledger: u64,
}

pub(crate) struct Creation {
    pub result: ExecutionResult,
    pub superseded: bool,
    hash: String,
    proof: Proof,
}

fn valid_result(result: &ExecutionResult, body: &Value) -> bool {
    let success = result.outcome() == ExecutionOutcome::Succeeded;
    result.wire_version == 1
        && result.result_version != 0
        && result.box_op_seq == 1
        && result.run_epoch == 1
        && result.outcome() != ExecutionOutcome::Unspecified
        && success == result.error_code.is_empty()
        && if success {
            !result.instance_id.is_empty() && body["box_id"] == result.box_id
        } else {
            body.is_null()
        }
}

impl Creation {
    pub fn response(&self) -> &Value {
        &self.proof.body
    }

    pub fn matches(&self, op: &Operation) -> ResultOf<bool> {
        if self.result.box_id != op.box_id {
            return Ok(false);
        }
        let t = op.target()?;
        if self.hash != op.hash
            || self.result.attempt_no != op.attempt
            || self.result.runner_id != t.runner
            || self.result.box_op_seq != op.box_op_seq
            || self.proof.amount != op.amount
            || self.proof.hold != t.hold
            || self.proof.process != t.process
            || self.proof.stream != t.stream
            || self.proof.ledger != t.ledger
        {
            return Err(UNKNOWN);
        }
        Ok(true)
    }

    pub fn disjoint_hold(&self, op: &Operation) -> ResultOf<bool> {
        let t = op.target()?;
        Ok(self.result.box_id != op.box_id
            && self.result.runner_id == t.runner
            && self.proof.stream == t.stream
            && self.proof.ledger == t.ledger
            && self.proof.hold != t.hold
            && !t.hold.is_empty())
    }

    pub fn recovery(self) -> Recovery {
        let failed = self.result.outcome() == ExecutionOutcome::Failed;
        Recovery {
            hash: self.hash,
            box_id: self.result.box_id,
            result_id: self.result.result_id,
            body: self.proof.body,
            status: if failed {
                503
            } else if self.superseded {
                409
            } else {
                201
            },
            destroy_version: None,
            alerted: false,
        }
    }
}

impl LifecycleStore {
    /// A missing candidate row alone never authorizes deletion. Require a
    /// different, unchanged winner and exclude a transfer or a newer intent.
    pub async fn verify_orphan(&self, op: &Operation) -> ResultOf<()> {
        let original = op.recovery.as_ref().ok_or(UNKNOWN)?;
        let saved = self.creation(op).await?.ok_or(UNKNOWN)?;
        let r = &saved.result;
        if saved.hash != original.hash
            || saved.hash != op.hash
            || r.box_id != original.box_id
            || r.result_id != original.result_id
            || r.box_id == op.box_id
            || r.runner_id == op.target()?.runner
            || r.instance_id == op.instance
            || op.instance.is_empty()
            || saved.proof.amount != op.amount
        {
            return Err(UNKNOWN);
        }
        let safe: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                SELECT FROM box_lifecycle b
                WHERE b.org_id=$1::text::uuid AND b.operation_id=$2 AND b.request_hash=$3
                    AND b.box_id=$4 AND b.creation_result_id=$5 AND b.runner_id=$6::text::uuid
                    AND b.owner_version=1 AND b.run_epoch=1 AND b.box_op_seq=1
                    AND b.instance_id IS NOT DISTINCT FROM $7 AND b.state IN ('STARTED','FAILED')
                    AND NOT b.delete_requested AND b.region_id=$8
                    AND NOT EXISTS (SELECT FROM box_lifecycle
                        WHERE box_id=$9 OR (runner_id=$10::text::uuid AND instance_id=$11))
                    AND NOT EXISTS (SELECT FROM box_lifecycle_intent
                        WHERE org_id=b.org_id AND box_id IN ($4,$9) AND target_box_op_seq>1))",
        )
        .bind(&op.org)
        .bind(&op.id)
        .bind(&op.hash)
        .bind(&r.box_id)
        .bind(&r.result_id)
        .bind(&r.runner_id)
        .bind((r.outcome() == ExecutionOutcome::Succeeded).then_some(&r.instance_id))
        .bind(&self.region)
        .bind(&op.box_id)
        .bind(&op.target()?.runner)
        .bind(&op.instance)
        .fetch_one(self.db.pool())
        .await
        .map_err(|_| UNAVAILABLE)?;
        if !safe {
            return Err(UNKNOWN);
        }
        Ok(())
    }

    /// A fresh success needs no read. Return the stored winner only when
    /// the caller must reconcile a conflict, a failed launch or a lost reply.
    pub async fn commit_creation(
        &self,
        op: &Operation,
        result: &ExecutionResult,
    ) -> ResultOf<Option<Creation>> {
        // Check the same identity and proof required for recovery before
        // allowing a committed insert to bypass the primary read.
        let target = op.target()?;
        if !valid_result(result, &op.body)
            || result.org_id != op.org
            || result.operation_id != op.id
            || result.box_id != op.box_id
            || result.box_op_seq != op.box_op_seq
            || result.attempt_no != op.attempt
            || result.runner_id != target.runner
            || target.hold.is_empty()
            || target.process.is_empty()
            || target.stream == 0
            || target.ledger == 0
        {
            return Err(UNKNOWN);
        }
        let started = crate::now();
        let write = CreateIo::start("api.pg_write");
        let persistence = self
            .metrics
            .get()
            .filter(|_| result.outcome() == ExecutionOutcome::Succeeded)
            .map(crate::completion::Persistence::start);
        match write.finish(
            self.writer
                .record(op, result, &self.region, persistence.clone())
                .await,
        ) {
            Ok(()) if result.outcome() == ExecutionOutcome::Succeeded => {
                if let Some(write) = persistence {
                    write.verified();
                }
                if let Some(cache) = &self.cache {
                    Route::warm_new(cache, result, started);
                }
                return Ok(None);
            }
            Ok(()) => {}
            Err(e) if matches!(e.code, "stale_box_op_seq" | "creation_result_unknown") => {}
            Err(e) => return Err(e),
        }
        let saved = CreateIo::start("api.pg_recheck")
            .finish(self.creation(op).await)?
            .ok_or(UNKNOWN)?;
        if saved.matches(op)? {
            if saved.result != *result || saved.response() != &op.body {
                return Err(UNKNOWN);
            }
            if let Some(write) = persistence {
                write.verified();
            }
        }
        Ok(Some(saved))
    }

    pub async fn creation(&self, op: &Operation) -> ResultOf<Option<Creation>> {
        // Only rows predating the decision column need to infer the outcome
        // from intents. Live access and cleanup check current state separately.
        let row = sqlx::query(
            "SELECT request_hash, creation_response, creation_result_hash, creation_result_id,
                box_id, attempt_no, runner_id::text,
                COALESCE(b.creation_superseded, EXISTS(SELECT FROM box_lifecycle_intent i
                    WHERE i.org_id=b.org_id AND i.box_id=b.box_id AND i.creation_operation_id=b.operation_id
                      AND ((i.precedes_creation AND i.target_box_op_seq=2)
                        OR (b.box_id=$4 AND i.target_box_op_seq>b.box_op_seq)))) AS superseded
             FROM box_lifecycle b WHERE org_id=$1::text::uuid AND operation_id=$2 AND region_id=$3"
        ).bind(&op.org).bind(&op.id).bind(&self.region).bind(&op.box_id)
            .fetch_optional(self.db.pool()).await.map_err(|_| UNAVAILABLE)?;
        let Some(row) = row else { return Ok(None) };
        let proof: Proof =
            serde_json::from_slice(row.get("creation_response")).map_err(|_| UNKNOWN)?;
        let raw = STANDARD.decode(&proof.dispatch).map_err(|_| UNKNOWN)?;
        if format!("{:x}", Sha256::digest(&raw)) != row.get::<&str, _>("creation_result_hash") {
            return Err(UNKNOWN);
        }
        let result = ExecutionResult::decode(raw.as_slice()).map_err(|_| UNKNOWN)?;
        if !valid_result(&result, &proof.body)
            || result.org_id != op.org
            || result.operation_id != op.id
            || result.box_id != row.get::<&str, _>("box_id")
            || result.result_id != row.get::<&str, _>("creation_result_id")
            || result.runner_id != row.get::<&str, _>("runner_id")
            || i64::from(result.attempt_no) != row.get::<i64, _>("attempt_no")
            || proof.hold.is_empty()
            || proof.process.is_empty()
            || proof.stream == 0
            || proof.ledger == 0
        {
            return Err(UNKNOWN);
        }
        Ok(Some(Creation {
            hash: row.get("request_hash"),
            superseded: row.get("superseded"),
            result,
            proof,
        }))
    }
}
