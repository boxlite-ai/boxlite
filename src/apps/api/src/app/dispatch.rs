use super::boxes::Core;
use crate::{
    Action, ApiError, INVALID, ResultOf, UNKNOWN,
    middleware::{CreateIo, create_stage, finish_stage, trace_stage},
    now,
    scheduler::Placement,
    store::{
        capacity::{Attached, Proof},
        operation::{NO_CAPACITY, Operation, Phase, QUEUE_FULL},
        quota::Denial,
        runner::Host,
    },
};
use cp_common::telemetry::Span;
use cp_contracts::dispatch::{
    AdmissionOutcome, CloseOutcome, CreateInput, ExecutionOutcome, ExecutionResult, InstanceTarget,
    OperationKind, OperationProgress, OperationSubmission, Resources,
    operation_submission::Payload,
};
use serde_json::Value;
use std::{pin::pin, time::Duration};

#[cfg(test)]
mod tests;

impl Operation {
    pub(super) fn submit(
        &self,
        runtime: Option<Vec<u8>>,
        traceparent: String,
    ) -> ResultOf<OperationSubmission> {
        let target = self.target()?;
        let kind = match self.action {
            Action::Create => OperationKind::Create,
            Action::Start => OperationKind::Start,
            Action::Stop => OperationKind::Stop,
            Action::Delete => OperationKind::Destroy,
            Action::Get => return Err(INVALID),
        };
        let payload = if kind == OperationKind::Create {
            Payload::Create(CreateInput {
                runtime_spec: runtime.ok_or(INVALID)?,
            })
        } else {
            Payload::Target(InstanceTarget {
                instance_id: self.instance.clone(),
                run_epoch: self.epoch,
            })
        };
        Ok(OperationSubmission {
            org_id: self.org.clone(),
            operation_id: self.id.clone(),
            attempt_no: self.attempt,
            kind: kind as i32,
            box_id: self.box_id.clone(),
            box_op_seq: self.box_op_seq,
            // The first owner exists only after Create is accepted.
            owner_version: if kind == OperationKind::Create {
                0
            } else {
                self.owner
            },
            dispatch_token: target.token.clone(),
            hold_id: target.hold.clone(),
            reserved: (kind == OperationKind::Create).then_some(Resources {
                cpu_milli: self.amount.cpu_milli,
                mem_mib: self.amount.memory_mib,
                disk_bytes: self.amount.disk_bytes,
            }),
            input_fingerprint: self.hash.clone(),
            traceparent,
            deadline_ms: self.deadline,
            required_caps: self.required_caps.clone(),
            payload: Some(payload),
            ..Default::default()
        })
    }

    fn verify(&self, host: &Host, progress: OperationProgress) -> ResultOf<(u64, ExecutionResult)> {
        let receipt = progress.receipt.as_ref().ok_or(UNKNOWN)?;
        let r = progress
            .decode_result()
            .map_err(|_| UNKNOWN)?
            .ok_or(UNKNOWN)?;
        let target = self.target()?;
        let launch = matches!(self.action, Action::Create | Action::Start);
        let succeeded = r.outcome() == ExecutionOutcome::Succeeded;
        if receipt.outcome() != AdmissionOutcome::Accepted
            || receipt.org_id != self.org
            || receipt.operation_id != self.id
            || receipt.attempt_no != self.attempt
            || (receipt.event_seq > 0) != launch
            || receipt.event_seq > cp_contracts::types::MAX_LUA
            || r.org_id != self.org
            || r.operation_id != self.id
            || r.attempt_no != self.attempt
            || r.box_id != self.box_id
            || r.box_op_seq != self.box_op_seq
            || r.runner_id != target.runner
            || host.id != target.runner
            || host.position.ledger_epoch != target.ledger
            || host.position.stream_epoch != target.stream
            || r.wire_version != 1
            || r.result_version == 0
            || r.result_id.is_empty()
            || r.outcome() == ExecutionOutcome::Unspecified
            || succeeded != r.error_code.is_empty()
            || r.run_epoch != self.epoch + u64::from(launch)
            || (self.action != Action::Create && self.instance != r.instance_id)
            || (succeeded && (r.instance_id.is_empty() || r.residual.is_some()))
            || (succeeded && launch && r.released.is_some())
        {
            return Err(UNKNOWN);
        }
        if succeeded && matches!(self.action, Action::Stop | Action::Delete) {
            let release = r.released.unwrap_or_default();
            // An independent exit may have released compute before the RPC.
            // The ledger must prove that release for this owner and run.
            let full = release.cpu_milli == self.amount.cpu_milli
                && release.mem_mib == self.amount.memory_mib;
            let empty = release.cpu_milli == 0 && release.mem_mib == 0;
            if !(full || empty)
                || release.disk_bytes
                    != if self.action == Action::Delete {
                        self.amount.disk_bytes
                    } else {
                        0
                    }
            {
                return Err(UNKNOWN);
            }
        }
        Ok((receipt.event_seq, r))
    }

    fn set_response(&mut self, result: &ExecutionResult) -> ResultOf<()> {
        if result.outcome() == ExecutionOutcome::Failed || self.action == Action::Delete {
            self.body = Value::Null;
            return Ok(());
        }
        let ts = chrono::DateTime::from_timestamp_millis(
            result.occurred_at_ms.try_into().map_err(|_| UNKNOWN)?,
        )
        .ok_or(UNKNOWN)?;
        self.body["updated_at"] = ts
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
            .into();
        self.body["status"] = if self.action == Action::Stop {
            "stopped"
        } else {
            "running"
        }
        .into();
        Ok(())
    }
}

impl Core {
    pub(crate) async fn execute(
        &self,
        op: &mut Operation,
        runtime: Option<Vec<u8>>,
        trace: String,
    ) -> ResultOf<Value> {
        let budget = Duration::from_millis(op.deadline.saturating_sub(now()));
        let run = async {
            #[cfg(test)]
            self.ops
                .calls
                .bind
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            // Keep large futures in place as they enter the tracing scope.
            let placement = trace_stage("api.schedule", pin!(self.scheduler.bind(op))).await;
            let host = match placement {
                Ok(Placement::Bound(host)) => host,
                Ok(Placement::Replay(reply)) => return reply,
                Ok(Placement::Unavailable) => return self.reject_unplaced(op, NO_CAPACITY).await,
                Err(e)
                    if e.code == NO_CAPACITY.code
                        || e.code == QUEUE_FULL.code
                        || Denial::from_error(e).is_some() =>
                {
                    return self.reject_unplaced(op, e).await;
                }
                Err(e) => return Err(e),
            };
            let rpc = create_stage("api.runner_rpc");
            let parent = rpc.as_ref().map(Span::traceparent).unwrap_or(trace);
            let item = op.submit(runtime, parent);
            let delivery = match item {
                Ok(item) => {
                    #[cfg(test)]
                    self.ops
                        .calls
                        .submit
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    self.client.submit(&host, item).await
                }
                Err(error) => Err(error),
            };
            let delivery = finish_stage(rpc, delivery)?;
            if delivery
                .progress
                .receipt
                .as_ref()
                .is_some_and(|r| r.outcome() == AdmissionOutcome::Rejected)
            {
                self.close_attempt(op, &host).await?;
                return op.replay(&op.org, &op.hash);
            }
            trace_stage(
                "api.commit_result",
                pin!(self.complete(op, &host, delivery.progress, Some(&delivery.events), true)),
            )
            .await
        };
        let outcome = tokio::time::timeout(budget, run)
            .await
            .unwrap_or(Err(UNKNOWN));
        if outcome.is_err() && matches!(op.phase, Phase::Binding | Phase::Dispatched) {
            // An unknown host write or lost response never authorizes a second placement.
            let _ = self.ops.save(op, Phase::Uncertain).await;
            return Err(UNKNOWN);
        }
        outcome
    }

    async fn reject_unplaced(&self, op: &mut Operation, reason: ApiError) -> ResultOf<Value> {
        // Without admission there is no attempt to close or error to cache.
        // A completed Create can still outlive its cached response.
        if op.rev == 0 {
            if !op.keyed || op.action != Action::Create {
                return Err(reason);
            }
            let Some(saved) = self.lifecycle.creation(op).await? else {
                return Err(reason);
            };
            op.recovery = Some(saved.recovery());
            self.ops.save(op, Phase::Done).await?;
            return op.replay(&op.org, &op.hash);
        }
        op.status = reason.status;
        op.denial = Denial::from_error(reason);
        self.abandon(op).await?;
        op.replay(&op.org, &op.hash)
    }

    pub(crate) async fn abandon(&self, op: &mut Operation) -> ResultOf<()> {
        if op.status == 0 {
            // An interrupted lifecycle request can leave only its initial
            // Waiting record. No host or queue rejected that operation.
            if op.action != Action::Create && op.attempt == 0 {
                op.reject_unavailable();
            } else {
                op.status = NO_CAPACITY.status;
            }
        }
        // Fence a late dequeue before releasing the durable target sequence number.
        if op.phase != Phase::Cancelling {
            self.ops.save(op, Phase::Cancelling).await?;
            if op.phase == Phase::Done {
                return Ok(());
            }
        }
        self.lifecycle.cancel(op).await?;
        // A retry can exhaust the pool without ever reaching the unique write.
        // Look for a prior result only once this attempt is fenced.
        if op.keyed
            && op.action == Action::Create
            && let Some(saved) = self.lifecycle.creation(op).await?
        {
            if saved.result.box_id == op.box_id {
                return Err(UNKNOWN);
            }
            op.recovery = Some(saved.recovery());
        }
        self.ops.save(op, Phase::Done).await
    }

    pub(crate) async fn close_attempt(&self, op: &mut Operation, host: &Host) -> ResultOf<()> {
        match self.client.close(host, op).await? {
            CloseOutcome::Closed | CloseOutcome::AlreadyClosed => {
                self.capacity.close(op).await?;
                self.abandon(op).await
            }
            CloseOutcome::Accepted if op.keyed && op.action == Action::Create => {
                let saved = self.lifecycle.creation(op).await?.ok_or(UNKNOWN)?;
                self.retire_duplicate_hold(op, &saved, host).await?;
                op.recovery = Some(saved.recovery());
                self.ops.save(op, Phase::Done).await
            }
            _ => Err(UNKNOWN),
        }
    }

    pub(super) async fn account(
        &self,
        op: &Operation,
        host: &Host,
        progress: OperationProgress,
        events: Option<&Attached>,
        wait: bool,
    ) -> ResultOf<ExecutionResult> {
        self.account_delivery(op, host, progress, events, wait, false)
            .await
            .map(|(result, _)| result)
    }

    async fn account_delivery(
        &self,
        op: &Operation,
        host: &Host,
        progress: OperationProgress,
        events: Option<&Attached>,
        wait: bool,
        allow_defer: bool,
    ) -> ResultOf<(ExecutionResult, Option<u64>)> {
        let (seq, result) = op.verify(host, progress)?;
        let create =
            wait && op.action == Action::Create && result.outcome() == ExecutionOutcome::Succeeded;
        let journal = create.then(|| self.capacity.journals.session(host));
        let proof = Proof::new(&self.capacity, op, &host.process, seq, &result)?;
        let defer = create
            && allow_defer
            && op.phase == Phase::Dispatched
            && seq > op.target()?.acked_before;
        let mut applied = CreateIo::start("api.capacity_terminal")
            .finish(proof.record_for(&self.capacity, defer).await)?;
        if let Some(events) = events.filter(|e| !e.is_empty()) {
            CreateIo::start("api.capacity_apply")
                .finish(events.apply(&self.capacity, host, seq).await)?;
            if !create {
                applied = proof.record(&self.capacity).await?;
            }
        }
        if defer && !applied {
            return Ok((result, Some(seq)));
        }
        if !applied && let Some(journal) = journal {
            CreateIo::start("api.capacity_wait").finish(
                Box::pin(journal.wait_create(
                    &self.capacity,
                    op,
                    proof,
                    self.cfg.capacity_poll_interval,
                ))
                .await,
            )?;
            return Ok((result, None));
        }
        while !applied {
            if !wait || now() >= op.deadline {
                return Err(UNKNOWN);
            }
            #[cfg(test)]
            let _ = tests::CAPACITY_WAITS.try_with(|waits| waits.set(waits.get() + 1));
            tokio::time::sleep(self.cfg.capacity_poll_interval).await;
            applied = proof.record(&self.capacity).await?;
        }
        Ok((result, None))
    }

    pub(crate) async fn complete(
        &self,
        op: &mut Operation,
        host: &Host,
        progress: OperationProgress,
        events: Option<&Attached>,
        wait: bool,
    ) -> ResultOf<Value> {
        let (result, pending) = trace_stage(
            "api.sync_capacity",
            Box::pin(self.account_delivery(op, host, progress, events, wait, true)),
        )
        .await?;
        if let Some(seq) = pending {
            CreateIo::start("api.capacity_pending")
                .finish(self.ops.save(op, Phase::RecordingCapacity(seq)).await)?;
        }
        op.set_response(&result)?;
        let saved = if op.action == Action::Create {
            self.lifecycle.commit_creation(op, &result).await?
        } else {
            self.lifecycle.commit_change(op, &result).await?;
            None
        };
        let superseded = if let Some(saved) = saved {
            if saved.result.box_id != op.box_id {
                return self.quarantine(op, saved, &result).await;
            }
            saved.superseded
        } else {
            false
        };
        self.deliver(op, &result, superseded).await
    }

    /// Run only on the persisted recovery path, never inside a detached HTTP task.
    /// The runner may not discard a result until the operation's own host proof matches.
    pub(crate) async fn settle_create(
        &self,
        op: &mut Operation,
        host: &Host,
        seq: u64,
    ) -> ResultOf<()> {
        let target = op.target()?;
        if op.phase != Phase::AwaitingCapacity(seq)
            || op.action != Action::Create
            || op.recovery.is_some()
            || host.id != target.runner
            || host.position.stream_epoch != target.stream
            || host.position.ledger_epoch != target.ledger
            || seq <= target.acked_before
        {
            return Err(UNKNOWN);
        }
        if host.position.acked_seq < seq {
            return self.ops.recheck_capacity(op).await;
        }
        let saved = self.lifecycle.creation(op).await?.ok_or(UNKNOWN)?;
        if !saved.matches(op)?
            || saved.result.outcome() != ExecutionOutcome::Succeeded
            || saved.result.result_version != op.result_version
            || saved.response() != &op.body
            || op.status != if saved.superseded { 409 } else { 201 }
        {
            return Err(UNKNOWN);
        }
        let proof = Proof::new(&self.capacity, op, &host.process, seq, &saved.result)?;
        let journal = self.capacity.journals.session(host);
        if !proof
            .checked(&self.capacity, &journal, self.cfg.capacity_coalesce_window)
            .await?
        {
            return Err(UNKNOWN);
        }
        self.ops.save(op, Phase::Confirming).await
    }

    pub(crate) async fn deliver(
        &self,
        op: &mut Operation,
        result: &ExecutionResult,
        superseded: bool,
    ) -> ResultOf<Value> {
        op.result_version = result.result_version;
        // A failed launch leaves no owner. The waiting Stop or Delete must
        // see that terminal failure to relinquish its target sequence number.
        op.status = match (superseded, result.outcome(), op.action) {
            (_, ExecutionOutcome::Failed, Action::Create) => 503,
            (_, ExecutionOutcome::Failed, _) => 502,
            (true, _, _) => 409,
            (_, _, Action::Create) => 201,
            (_, _, Action::Delete) => 204,
            _ => 200,
        };
        // A Delete operation may be in a different slot. Release in the
        // original Create slot before confirming, so a retry repeats it safely.
        if op.status == 204 {
            self.ops.release(op).await?;
        }
        let phase = if let Phase::RecordingCapacity(seq) = op.phase {
            if op.action != Action::Create || result.outcome() != ExecutionOutcome::Succeeded {
                return Err(UNKNOWN);
            }
            Phase::AwaitingCapacity(seq)
        } else {
            Phase::Confirming
        };
        CreateIo::start("api.save_reply").finish(self.ops.save(op, phase).await)?;
        op.replay(&op.org, &op.hash)
    }
}
