//! The public deletion keeps its original failure. Its recovery index stays
//! live until the private Destroy or a verified autonomous removal is durable.
use super::boxes::Core;
use crate::{
    ResultOf, UNKNOWN, now,
    store::{
        lifecycle::{CleanupProgress, VerifiedRemoval},
        operation::{Operation, Phase},
        runner::Host,
    },
};
use cp_contracts::dispatch::{
    AdmissionOutcome, AdmissionRejectReason, CloseOutcome, ExecutionOutcome, ExecutionResult,
    OperationProgressState as State,
};

impl Core {
    async fn cleanup_host(&self, op: &Operation) -> ResultOf<Host> {
        let target = op.target()?;
        let host = self.runners.host(&target.runner).await?;
        if host.position.stream_epoch != target.stream
            || host.position.ledger_epoch != target.ledger
        {
            return Err(UNKNOWN);
        }
        Ok(host)
    }

    pub(crate) async fn reconcile_delete(&self, failed: &mut Operation) -> ResultOf<()> {
        let mut cleanup = failed.cleanup(now() + self.cfg.operation_timeout.as_millis() as u64)?;
        let outcome = self.lifecycle.cleanup_progress(failed, &cleanup).await?;
        let executed = match outcome {
            CleanupProgress::Executed(result) => Some(result),
            CleanupProgress::Verified => None,
            CleanupProgress::Pending(original) => {
                let host = self.cleanup_host(failed).await?;
                self.capacity.cleanup_process(&mut cleanup, &host).await?;
                if failed.phase == Phase::VerifyingRemoval {
                    self.verify_removal(failed, &original, &cleanup, &host)
                        .await?;
                    None
                } else {
                    let Some(result) = self.resume_destroy(failed, &cleanup, &host).await? else {
                        return Ok(());
                    };
                    if result.outcome() == ExecutionOutcome::Succeeded {
                        self.client.verify_absent(&host, &cleanup).await?;
                    }
                    self.lifecycle.commit_change(&cleanup, &result).await?;
                    Some(result)
                }
            }
        };

        // Both a fresh commit and recovery of a lost PG reply must finish
        // the same work before the original check can expire.
        let destroyed = executed
            .as_ref()
            .is_none_or(|r| r.outcome() == ExecutionOutcome::Succeeded);
        if destroyed {
            self.ops.release(&cleanup).await?;
            self.capacity.retire(failed).await?;
        } else {
            tracing::warn!(
                operation = failed.id,
                box_id = failed.box_id,
                "repeated delete failure needs investigation"
            );
        }
        if let Some(result) = executed {
            cleanup.result_version = result.result_version;
            let host = self.cleanup_host(&cleanup).await?;
            self.client.confirm(&host, &cleanup).await?;
            if destroyed {
                self.capacity.retire(&cleanup).await?;
            }
        }
        self.ops.save(failed, Phase::Done).await
    }

    async fn resume_destroy(
        &self,
        failed: &mut Operation,
        cleanup: &Operation,
        host: &Host,
    ) -> ResultOf<Option<ExecutionResult>> {
        let status = self.client.query(host, cleanup).await?;
        match status.state() {
            State::Finished => self
                .account(cleanup, host, status.progress.ok_or(UNKNOWN)?, None, false)
                .await
                .map(Some),
            State::Accepted => Ok(None),
            State::NotFound => {
                if self.capacity.bind(cleanup).await?.is_none() {
                    return Err(UNKNOWN);
                }
                let reply = self
                    .client
                    .submit(host, cleanup.submit(None, String::new())?)
                    .await?;
                let receipt = reply.progress.receipt.as_ref().ok_or(UNKNOWN)?;
                if receipt.outcome() == AdmissionOutcome::Rejected {
                    if receipt.reason() != AdmissionRejectReason::VersionMismatch
                        || receipt.org_id != cleanup.org
                        || receipt.operation_id != cleanup.id
                        || receipt.attempt_no != cleanup.attempt
                        || receipt.event_seq != 0
                        || receipt.original.is_some()
                        || reply.progress.result.is_some()
                    {
                        return Err(UNKNOWN);
                    }
                    // Store the rejection before closing the attempt. A new
                    // worker can repeat CloseAttempt if either reply is lost.
                    self.ops.save(failed, Phase::VerifyingRemoval).await?;
                    return Ok(None);
                }
                self.account(cleanup, host, reply.progress, Some(&reply.events), false)
                    .await
                    .map(Some)
            }
            _ => Err(UNKNOWN),
        }
    }

    async fn verify_removal(
        &self,
        failed: &Operation,
        original: &ExecutionResult,
        cleanup: &Operation,
        host: &Host,
    ) -> ResultOf<()> {
        if !matches!(
            self.client.close(host, cleanup).await?,
            CloseOutcome::Closed | CloseOutcome::AlreadyClosed
        ) {
            return Err(UNKNOWN);
        }
        self.capacity.close(cleanup).await?;
        let seq = self
            .capacity
            .deletion_release(failed, original, host)
            .await?;
        self.client.verify_absent(host, cleanup).await?;
        let proof = VerifiedRemoval {
            failed_result_id: original.result_id.clone(),
            instance_id: failed.instance.clone(),
            owner_version: failed.owner,
            run_epoch: failed.epoch,
            runner_id: host.id.clone(),
            runner_process_id: host.process.clone(),
            stream_epoch: host.position.stream_epoch,
            ledger_epoch: host.position.ledger_epoch,
            release_seq: seq,
        };
        self.lifecycle
            .commit_verified_removal(cleanup, &proof)
            .await
    }
}
