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

const MAX_JOBS: usize = 64;
const IDLE: Duration = Duration::from_millis(20);

/// Rotate across shards while there is work. Only a complete empty sweep
/// returns to the idle rate. A store outage must never cause a busy loop.
struct Polling {
    empty: usize,
    backoff: Duration,
}

impl Polling {
    fn delay(&mut self, claimed: Option<usize>) -> Duration {
        let Some(count) = claimed else {
            self.backoff = (self.backoff * 2).clamp(IDLE, Duration::from_secs(1));
            return self.backoff;
        };
        self.backoff = Duration::ZERO;
        if count > 0 {
            self.empty = 0;
        } else {
            self.empty = (self.empty + 1).min(BUCKETS.len());
        }
        if self.empty == BUCKETS.len() {
            IDLE
        } else {
            Duration::ZERO
        }
    }
}

impl Reconciler {
    #[cfg(test)]
    pub(crate) async fn recover(core: Arc<Core>, op: &Operation) -> ResultOf<()> {
        Self(core).check(&op.check_id()).await
    }

    pub fn start(
        core: &Arc<Core>,
        background: &tokio::runtime::Handle,
        tasks: &TaskTracker,
        stop: CancellationToken,
        exits: tokio::sync::mpsc::Receiver<String>,
    ) {
        let worker = Self(core.clone());
        let observer = core.clone();
        tasks.spawn_on(
            async move {
                tokio::select! {
                    _ = stop.cancelled() => {},
                    _ = worker.run() => {},
                    _ = observer.watch_exits(exits) => {},
                }
            },
            background,
        );
    }

    async fn run(self) {
        let mut jobs = JoinSet::new();
        let mut polling = Polling {
            empty: 0,
            backoff: Duration::ZERO,
        };
        for &bucket in BUCKETS.iter().cycle() {
            if jobs.len() == MAX_JOBS {
                jobs.join_next().await;
            }
            while jobs.try_join_next().is_some() {}
            let result = self.0.ops.due(bucket, MAX_JOBS - jobs.len()).await;
            let delay = polling.delay(result.as_ref().ok().map(Vec::len));
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let Ok(ids) = result else {
                continue;
            };
            for id in ids {
                let worker = Self(self.0.clone());
                jobs.spawn(async move {
                    // A fault test may own the next recovery step. Claims and
                    // their real lease deadlines continue to run normally.
                    #[cfg(test)]
                    let _automatic = worker.0.ops.calls.automatic_recovery.read().await;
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
        if !matches!(
            op.phase,
            Phase::Confirming | Phase::Quarantined | Phase::AwaitingCapacity(_)
        ) {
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
        if let Phase::AwaitingCapacity(seq) = op.phase {
            core.settle_create(&mut op, &host, seq).await?;
            if op.phase != Phase::Confirming {
                // The journal prefix has not reached this operation yet.
                return Ok(());
            }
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
        // Once a successful result was witnessed it cannot be closed as absent.
        if let Phase::RecordingCapacity(seq) = op.phase
            && (status.state() != OperationProgressState::Finished
                || status
                    .progress
                    .as_ref()
                    .and_then(|p| p.receipt.as_ref())
                    .map(|r| r.event_seq)
                    != Some(seq)
                || status.progress.as_ref().is_none_or(|p| p.result.is_none()))
        {
            return Err(UNKNOWN);
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drain_across_empty_shards_and_back_off_on_failure() {
        let mut polling = Polling {
            empty: 0,
            backoff: Duration::ZERO,
        };
        for _ in 0..100 {
            assert_eq!(polling.delay(Some(32)), Duration::ZERO);
            for _ in 1..BUCKETS.len() {
                assert_eq!(polling.delay(Some(0)), Duration::ZERO);
            }
        }
        assert_eq!(polling.delay(Some(0)), IDLE);
        assert_eq!(polling.delay(Some(0)), IDLE);
        assert_eq!(polling.delay(Some(1)), Duration::ZERO);
        assert_eq!(polling.delay(None), IDLE);
        assert_eq!(polling.delay(None), IDLE * 2);
        for _ in 0..100 {
            polling.delay(None);
        }
        assert_eq!(polling.delay(None), Duration::from_secs(1));
        assert_eq!(polling.delay(Some(1)), Duration::ZERO);
        assert_eq!(polling.delay(None), IDLE);
    }
}
