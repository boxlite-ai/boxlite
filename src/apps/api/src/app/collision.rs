//! Resolve the public outcome independently of the retry's reservation or
//! instance. Every cleanup command targets the candidate, never the winner.
use super::boxes::Core;
use crate::{
    Action, ResultOf, UNKNOWN, now,
    store::{
        lifecycle::Creation,
        operation::{Operation, Phase},
        runner::Host,
    },
};
use cp_contracts::dispatch::{
    AdmissionOutcome, ExecutionOutcome, ExecutionResult, OperationProgressState as State,
};
use serde_json::Value;

impl Core {
    /// A confirmed result can have no remaining result bytes. The journal
    /// retains the immutable accepted attempt and OCCUPY sequence in that case.
    pub(super) async fn retire_duplicate_hold(
        &self,
        op: &mut Operation,
        saved: &Creation,
        host: &Host,
    ) -> ResultOf<()> {
        let t = op.target()?;
        let winner_here = saved.result.runner_id == t.runner;
        if saved.result.box_id == op.box_id
            || t.hold.is_empty()
            || (winner_here && !saved.disjoint_hold(op)?)
            || host.id != t.runner
            || host.position.ledger_epoch != t.ledger
            || host.position.stream_epoch != t.stream
            || t.acked_before > host.position.acked_seq
        {
            return Err(UNKNOWN);
        }
        let mut original = op.clone();
        if winner_here {
            original.attempt = saved.result.attempt_no;
        }
        let status = self.client.query(host, &original).await?;
        if status.state() != State::Finished {
            return Err(UNKNOWN);
        }
        let progress = status.progress.ok_or(UNKNOWN)?;
        let receipt = progress.receipt.as_ref().ok_or(UNKNOWN)?;
        // A confirmed result can be pruned, but its receipt must still
        // identify the same operation on this journal.
        if receipt.outcome() != AdmissionOutcome::Accepted
            || receipt.org_id != op.org
            || receipt.operation_id != op.id
            || receipt.attempt_no == 0
            || (winner_here && receipt.attempt_no != original.attempt)
            || receipt.event_seq == 0
            || receipt.event_seq > host.position.acked_seq
            || progress
                .decode_result()
                .map_err(|_| UNKNOWN)?
                .is_some_and(|r| r != saved.result)
        {
            return Err(UNKNOWN);
        }
        if receipt.event_seq > t.acked_before {
            // The owner may have died before saving the reservation reply.
            // Only an expired, still unauthorized binding can establish a
            // later prefix. Fence its dispatch by revision before cleanup.
            if op.phase != Phase::Binding || now() < op.deadline {
                return Err(UNKNOWN);
            }
            op.target.as_mut().ok_or(UNKNOWN)?.acked_before = host.position.acked_seq;
            self.ops.save(op, Phase::Uncertain).await?;
        }
        self.capacity.close(op).await
    }

    pub(super) async fn quarantine(
        &self,
        op: &mut Operation,
        saved: Creation,
        result: &ExecutionResult,
    ) -> ResultOf<Value> {
        if !op.keyed {
            return Err(UNKNOWN);
        }
        op.recovery = Some(saved.recovery());
        op.instance = result.instance_id.clone();
        op.result_version = result.result_version;
        op.status = if result.outcome() == ExecutionOutcome::Succeeded {
            201
        } else {
            503
        };
        self.ops.save(op, Phase::Quarantined).await?;
        op.replay(&op.org, &op.hash)
    }

    // Derive one stable journal identity for this specific candidate. Lost
    // replies are recovered by querying that same command on the same stream.
    fn destroy_candidate(&self, op: &Operation) -> ResultOf<Operation> {
        let mut destroy = op.clone();
        destroy.action = Action::Delete;
        destroy.id = format!("discard-{}-{}", op.id, op.box_id);
        destroy.box_op_seq = op.box_op_seq.checked_add(1).ok_or(UNKNOWN)?;
        destroy.epoch = op.epoch.checked_add(1).ok_or(UNKNOWN)?;
        destroy.attempt = 1;
        destroy.required_caps.clear();
        destroy.deadline = now() + self.cfg.operation_timeout.as_millis() as u64;
        let target = destroy.target.as_mut().ok_or(UNKNOWN)?;
        target.hold.clear();
        target.token.clear();
        Ok(destroy)
    }

    pub(crate) async fn reconcile_candidate(
        &self,
        op: &mut Operation,
        host: &Host,
    ) -> ResultOf<()> {
        let original = op.recovery.as_ref().ok_or(UNKNOWN)?;
        if original.hash != op.hash || original.box_id == op.box_id {
            return Err(UNKNOWN);
        }
        let status = self.client.query(host, op).await?;
        if status.state() != State::Finished {
            return Err(UNKNOWN);
        }
        let r = self
            .account(op, host, status.progress.ok_or(UNKNOWN)?, None, false)
            .await?;
        if r.instance_id != op.instance
            || r.result_version != op.result_version
            || r.residual.is_some()
        {
            return Err(UNKNOWN);
        }
        if r.outcome() == ExecutionOutcome::Failed {
            let freed = r.released.unwrap_or_default();
            if freed.cpu_milli != op.amount.cpu_milli
                || freed.mem_mib != op.amount.memory_mib
                || freed.disk_bytes != op.amount.disk_bytes
            {
                return Err(UNKNOWN);
            }
        } else {
            let destroy = self.destroy_candidate(op)?;
            let status = self.client.query(host, &destroy).await?;
            let removed = match status.state() {
                State::Finished => {
                    self.account(&destroy, host, status.progress.ok_or(UNKNOWN)?, None, false)
                        .await?
                }
                State::NotFound => {
                    self.lifecycle.verify_orphan(op).await?;
                    if self.capacity.bind(&destroy).await?.is_none() {
                        return Err(UNKNOWN);
                    }
                    let reply = self
                        .client
                        .submit(host, destroy.submit(None, String::new())?)
                        .await?;
                    self.account(&destroy, host, reply.progress, Some(&reply.events), false)
                        .await?
                }
                State::Accepted => return Ok(()),
                _ => return Err(UNKNOWN),
            };
            if removed.outcome() != ExecutionOutcome::Succeeded {
                return Err(UNKNOWN);
            }
            op.recovery.as_mut().ok_or(UNKNOWN)?.destroy_version = Some(removed.result_version);
        }
        // Persist both result versions before either ConfirmResult can discard bytes.
        self.ops.save(op, Phase::Confirming).await
    }

    pub(crate) async fn confirm_results(&self, op: &mut Operation, host: &Host) -> ResultOf<()> {
        if op.action == Action::Delete && op.status == 502 {
            // The failed reply can be pruned only after its cleanup target
            // has an independent, durable intent on the primary.
            self.lifecycle
                .plan_cleanup(op, &op.cleanup(op.deadline)?)
                .await?;
            self.client.confirm(host, op).await?;
            return self.ops.save(op, Phase::Cleaning).await;
        }
        if let Some(version) = op.recovery.as_ref().and_then(|r| r.destroy_version) {
            let mut destroy = self.destroy_candidate(op)?;
            destroy.result_version = version;
            self.client.confirm(host, &destroy).await?;
            self.capacity.retire(&destroy).await?;
        }
        self.client.confirm(host, op).await?;
        if matches!(op.action, Action::Start | Action::Stop) && op.status == 502 {
            return self.ops.save(op, Phase::VerifyingState).await;
        }
        self.capacity.retire(op).await?;
        self.ops.save(op, Phase::Done).await
    }
}
