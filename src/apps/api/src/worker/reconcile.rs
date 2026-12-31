//! A new Pod can resume any due item from the primary and original journal.
use crate::{
    Action, ResultOf, UNKNOWN,
    app::boxes::Core,
    now,
    store::operation::{BUCKETS, Operation, Phase},
};
use cp_contracts::dispatch::OperationProgressState;
use std::{sync::Arc, time::Duration};
use tokio::task::JoinSet;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

pub(crate) struct Reconciler(Arc<Core>);

impl Reconciler {
    pub fn start(
        core: &Arc<Core>,
        tasks: &TaskTracker,
        stop: CancellationToken,
        exits: tokio::sync::mpsc::Receiver<String>,
    ) {
        let worker = Self(core.clone());
        let observer = core.clone();
        tasks.spawn(async move {
            tokio::select! {
                _ = stop.cancelled() => {},
                _ = worker.run() => {},
                _ = observer.watch_exits(exits) => {},
            }
        });
    }

    async fn run(self) {
        let mut jobs = JoinSet::new();
        let mut timer = tokio::time::interval(Duration::from_millis(20));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        for &bucket in BUCKETS.iter().cycle() {
            timer.tick().await;
            while jobs.try_join_next().is_some() {}
            if jobs.len() >= 64 {
                continue;
            }
            let Ok(ids) = self.0.ops.due(bucket, 64 - jobs.len()).await else {
                continue;
            };
            for id in ids {
                let worker = Self(self.0.clone());
                jobs.spawn(async move {
                    if let Err(e) = worker.check(&id).await
                        && e.status != 409
                    {
                        tracing::debug!(
                            operation = id,
                            code = e.code,
                            "operation reconciliation deferred"
                        );
                    }
                });
            }
        }
    }

    async fn check(&self, member: &str) -> ResultOf<()> {
        let core = &self.0;
        let (id, _) = member.split_once(':').ok_or(UNKNOWN)?;
        let Some(mut op) = core.ops.find(id).await? else {
            return Ok(());
        };
        // A later attempt may have replaced the index entry while this
        // worker was waiting for a connection.
        if op.check_id() != member {
            return Ok(());
        }
        match op.phase {
            Phase::Done => return Ok(()),
            Phase::VerifyingState => {
                core.check_failed_change(&op).await?;
                core.capacity.retire(&op).await?;
                return core.ops.save(&mut op, Phase::Done).await;
            }
            Phase::Waiting | Phase::Cancelling => {
                if op.phase == Phase::Cancelling || op.waiting_until() <= now() {
                    if op.phase == Phase::Waiting
                        && op.instance.is_empty()
                        && !op.creation.is_empty()
                        && core.lifecycle.has_intent(&op).await?
                    {
                        return core.ops.save(&mut op, Phase::Following).await;
                    }
                    core.abandon(&mut op).await?;
                }
                return Ok(());
            }
            Phase::Following => return self.follow(&mut op).await,
            Phase::Confirming | Phase::Cleaning | Phase::VerifyingRemoval
                if op.action == Action::Delete
                    && op.status == 502
                    && op.cleanup_alerted_at.is_none()
                    && op.deadline <= now() =>
            {
                let phase = op.phase;
                op.cleanup_alerted_at = Some(now());
                core.ops.save(&mut op, phase).await?;
                tracing::warn!(
                    operation = op.id,
                    box_id = op.box_id,
                    ?phase,
                    "unresolved delete needs investigation"
                );
            }
            Phase::Quarantined if op.deadline <= now() => {
                let recovery = op.recovery.as_mut().ok_or(UNKNOWN)?;
                if !recovery.alerted {
                    recovery.alerted = true;
                    core.ops.save(&mut op, Phase::Quarantined).await?;
                    tracing::warn!(
                        operation = op.id,
                        candidate = op.box_id,
                        "unresolved Create candidate exceeded its operation deadline"
                    );
                }
            }
            _ => {}
        }
        if op.cleaning() {
            return tokio::time::timeout(
                core.cfg.operation_timeout,
                core.reconcile_delete(&mut op),
            )
            .await
            .map_err(|_| UNKNOWN)?;
        }
        if !matches!(op.phase, Phase::Confirming | Phase::Quarantined) {
            if op.action == Action::Create {
                if let Some(saved) = core.lifecycle.creation(&op).await? {
                    if saved.matches(&op)? {
                        op.body = saved.response().clone();
                        core.deliver(&mut op, &saved.result, saved.superseded)
                            .await?;
                        return Ok(());
                    }
                    if saved.disjoint_hold(&op)? {
                        let host = core.runners.host(&op.target()?.runner).await?;
                        return core.close_attempt(&mut op, &host).await;
                    }
                }
            } else if let Some(saved) = core.lifecycle.committed(&op).await? {
                op.body = saved.response;
                core.deliver(&mut op, &saved.result, false).await?;
                return Ok(());
            }
        }
        let target = op.target()?;
        let host = core.runners.host(&target.runner).await?;
        if host.position.ledger_epoch != target.ledger
            || host.position.stream_epoch != target.stream
        {
            return Err(UNKNOWN);
        }
        if op.phase == Phase::Confirming {
            return core.confirm_results(&mut op, &host).await;
        }
        if op.phase == Phase::Quarantined {
            return tokio::time::timeout(
                core.cfg.operation_timeout,
                core.reconcile_candidate(&mut op, &host),
            )
            .await
            .map_err(|_| UNKNOWN)?;
        }
        let status = core.client.query(&host, &op).await?;
        match status.state() {
            OperationProgressState::Finished => {
                let progress = status.progress.ok_or(UNKNOWN)?;
                if op.action == Action::Create && op.keyed && progress.result.is_none() {
                    return core.close_attempt(&mut op, &host).await;
                }
                core.complete(&mut op, &host, progress, None, false).await?;
            }
            OperationProgressState::NotFound | OperationProgressState::Closed => {
                core.close_attempt(&mut op, &host).await?;
            }
            OperationProgressState::Accepted => {}
            OperationProgressState::Unspecified => return Err(UNKNOWN),
        }
        Ok(())
    }

    async fn follow(&self, op: &mut Operation) -> ResultOf<()> {
        let core = &self.0;
        let Some(owner) = core.lifecycle.read(&op.org, &op.box_id).await? else {
            let failed = match core.ops.find(&op.creation).await? {
                Some(creation) if creation.box_id == op.box_id => {
                    creation.recovery.is_some()
                        || (matches!(creation.phase, Phase::Done | Phase::Confirming)
                            && creation.status >= 500)
                }
                _ => core.lifecycle.failed_creation(op).await?,
            };
            if failed {
                core.lifecycle.cancel(op).await?;
                op.status = 404;
                core.ops.save(op, Phase::Done).await?;
            }
            return Ok(());
        };
        if owner.pending.as_deref() != Some(&op.id)
            || owner.creation != op.creation
            || owner.box_op_seq + 1 != op.box_op_seq
        {
            return Err(UNKNOWN);
        }
        Core::pin(op, owner);
        op.deadline = now() + core.cfg.operation_timeout.as_millis() as u64;
        core.execute(op, None, String::new()).await?;
        Ok(())
    }
}
