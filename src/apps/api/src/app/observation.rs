//! Inventory is read on an independent exit or a failed state transition.
//! Neither capacity admission nor confirmation waits for an inventory sweep.
use super::boxes::Core;
use crate::{
    Action, ResultOf, UNAVAILABLE, UNKNOWN,
    store::{capacity::Run, lifecycle::Owner, operation::Operation, runner::Host},
};
use std::sync::Arc;
use tokio::{sync::mpsc, task::JoinSet};

impl Core {
    /// The primary may still say "running" when the journal already records
    /// an exit. Only a would-be no-op Start needs this extra read.
    pub(super) async fn start_owner(&self, op: &Operation, owner: Owner) -> ResultOf<Owner> {
        if owner.pending.is_some()
            || owner.state != "STARTED"
            || self.has_compute(op, &owner).await?
        {
            return Ok(owner);
        }
        let run = Run::current(&op.org, &op.box_id, &owner);
        let host = self.runners.host(run.runner).await?;
        if let Err(e) = self.observe(&run, &host, None).await {
            tracing::debug!(code = e.code, "checking whether a peer settled the exit");
        }

        // A peer may have recorded the exit and claimed the next Start.
        // This request has not dispatched anything. Return the current owner
        // so the ordinary pending-intent check resolves that race.
        let current = self
            .lifecycle
            .read(&op.org, &op.box_id)
            .await?
            .ok_or(crate::NOT_FOUND)?;
        if current.pending.is_none()
            && current.state == "STARTED"
            && (current.epoch == owner.epoch || !self.has_compute(op, &current).await?)
        {
            return Err(UNAVAILABLE);
        }
        Ok(current)
    }

    async fn has_compute(&self, op: &Operation, owner: &Owner) -> ResultOf<bool> {
        let run = Run::current(&op.org, &op.box_id, owner);
        self.capacity
            .running(&run, owner.amount, None)
            .await
            .map_err(|_| UNAVAILABLE)
    }

    pub(crate) async fn check_failed_change(&self, op: &Operation) -> ResultOf<()> {
        let target = op.target()?;
        let host = self.runners.host(&target.runner).await?;
        if host.position.ledger_epoch != target.ledger
            || host.position.stream_epoch != target.stream
        {
            return Err(UNKNOWN);
        }
        let run = Run {
            org: &op.org,
            id: &op.box_id,
            runner: &op.runner,
            owner: op.owner,
            epoch: op.epoch + u64::from(op.action == Action::Start),
        };
        self.observe(&run, &host, Some(op)).await
    }

    async fn observe(
        &self,
        run: &Run<'_>,
        host: &Host,
        failed: Option<&Operation>,
    ) -> ResultOf<()> {
        let Some(old) = self.lifecycle.observation(run, host, failed).await? else {
            return Ok(());
        };
        let entry = self.client.instance(host, run.id).await?.ok_or(UNKNOWN)?;
        let running = self.capacity.running(run, old.amount, Some(host)).await?;
        let state = old.status(run, &entry, running)?;
        self.lifecycle.record_observation(run, &old, state).await
    }

    /// Use the ordinary replica refresh to discover unfinished exits on
    /// changed hosts. Other APIs see the same bounded retry schedule.
    pub(crate) async fn watch_exits(self: Arc<Self>, mut pending: mpsc::Receiver<String>) {
        let mut jobs = JoinSet::new();
        while let Some(id) = pending.recv().await {
            while jobs.try_join_next().is_some() {}
            if let Err(e) = self.schedule_exits(&id, &mut jobs).await {
                tracing::debug!(runner = id, code = e.code, "exit reconciliation deferred");
            }
        }
    }

    async fn schedule_exits(self: &Arc<Self>, id: &str, jobs: &mut JoinSet<()>) -> ResultOf<()> {
        const BATCH: usize = 16;
        let members = self.capacity.due_exits(id, BATCH).await?;
        if members.is_empty() {
            return Ok(());
        }
        let host = self.runners.host(id).await?;
        if members.len() == BATCH {
            let _ = self.runners.exits.try_send(id.to_owned());
        }
        for member in members {
            if jobs.len() >= 64 {
                jobs.join_next().await;
            }
            let core = self.clone();
            let host = host.clone();
            jobs.spawn(async move {
                if let Err(e) = core.check_exit(&host, &member).await {
                    tracing::debug!(runner = host.id, code = e.code, "run observation deferred");
                }
            });
        }
        Ok(())
    }

    async fn check_exit(&self, host: &Host, member: &str) -> ResultOf<()> {
        let (identity, launch) = member.split_once('|').ok_or(UNKNOWN)?;
        let run = Run::released(host, identity)?;
        self.observe(&run, host, None).await?;
        self.capacity.finish_exit(&run, member, launch).await
    }
}
