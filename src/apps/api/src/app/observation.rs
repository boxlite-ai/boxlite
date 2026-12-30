//! Check a retained run before reporting it live or settling a state change.
//! Neither capacity admission nor confirmation waits for an inventory sweep.
use super::boxes::Core;
use crate::{
    Action, ResultOf, UNAVAILABLE, UNKNOWN,
    store::{capacity::Run, lifecycle::Owner, operation::Operation, runner::Host},
};
use std::sync::Arc;
use tokio::{sync::mpsc, task::JoinSet};

impl Core {
    /// The primary and ledger can both lag a journaled exit. Check the
    /// original Runner before saving a successful no-op Start for replay.
    pub(super) async fn start_owner(&self, op: &Operation, owner: Owner) -> ResultOf<Owner> {
        if owner.pending.is_some() || owner.state != "STARTED" {
            return Ok(owner);
        }
        let run = Run::current(&op.org, &op.box_id, &owner);
        let host = self.runners.host(run.runner).await?;
        match self.verify_start(&run, &host, &owner).await {
            Ok(true) => return Ok(owner),
            Ok(false) => {}
            Err(e) => tracing::debug!(code = e.code, "checking whether a peer settled the exit"),
        }

        // A peer may have recorded the exit and claimed the next Start.
        // This request has not dispatched anything. Return the current owner
        // so the ordinary pending-intent check resolves that race.
        let current = self
            .lifecycle
            .read(&op.org, &op.box_id)
            .await?
            .ok_or(crate::NOT_FOUND)?;
        if current.pending.is_some() {
            return Ok(current);
        }
        if current.creation != owner.creation
            || current.runner != owner.runner
            || current.instance != owner.instance
            || current.owner != owner.owner
            || current.box_op_seq != owner.box_op_seq
            || current.epoch != owner.epoch
            || current.state != "STOPPED"
        {
            return Err(UNAVAILABLE);
        }
        Ok(current)
    }

    /// The initial lookup already selected the target. Read the primary
    /// again after the RPC to verify both the owner and the last attempt.
    async fn verify_start(&self, run: &Run<'_>, host: &Host, owner: &Owner) -> ResultOf<bool> {
        let entry = self.client.instance(host, run.id).await?.ok_or(UNKNOWN)?;
        let balance = self.capacity.balance(run, owner.amount, host).await?;
        let Some(current) = self.lifecycle.observation(run, host, None).await? else {
            return Ok(false);
        };
        if !current.matches_owner(owner) {
            return Err(UNKNOWN);
        }
        let state = current.status(run, &entry, balance)?;
        if state == "STARTED" {
            return Ok(true);
        }
        self.lifecycle
            .record_observation(run, &current, state)
            .await?;
        Ok(false)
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
        let balance = self.capacity.balance(run, old.amount, host).await?;
        let state = old.status(run, &entry, balance)?;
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
