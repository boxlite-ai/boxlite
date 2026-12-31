mod candidates;
mod pressure;
mod queue;
mod replica;
mod score;

use crate::{
    Action, ResultOf,
    middleware::{CreateIo, ScheduleStep::BindRunner},
    now,
    store::{
        capacity::CapacityStore,
        operation::{Operation, OperationStore, Phase, Target},
        runner::{Host, RunnerStore},
    },
};
use serde_json::Value;
use std::time::Duration;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

pub(crate) enum Placement {
    Bound(Host),
    Replay(ResultOf<Value>),
    Unavailable,
}

pub(crate) struct Scheduler {
    replica: replica::Replica,
    pressure: pressure::Pressure,
    queue: queue::QueueReader,
    runners: RunnerStore,
    operations: OperationStore,
    capacity: CapacityStore,
    hints: tokio::sync::mpsc::Sender<String>,
}

impl Scheduler {
    pub fn new(
        capacity: CapacityStore,
        operations: OperationStore,
        tasks: &TaskTracker,
        stop: CancellationToken,
    ) -> Self {
        let runners = capacity.runners.clone();
        Self {
            pressure: Default::default(),
            hints: runners.reservation_hints(tasks, stop.clone()),
            queue: queue::QueueReader::new(operations.clone(), tasks, stop.clone()),
            replica: replica::Replica::new(runners.clone(), tasks, stop),
            operations,
            capacity,
            runners,
        }
    }

    pub async fn bind(&self, op: &mut Operation) -> ResultOf<Placement> {
        if matches!(op.action, Action::Stop | Action::Delete) {
            let host = self.runners.host(&op.runner).await?;
            let target = Target {
                runner: host.id,
                process: host.process,
                stream: host.position.stream_epoch,
                ledger: host.position.ledger_epoch,
                acked_before: host.position.acked_seq,
                revision: 0,
                heartbeat: 0,
                policy_version: 0,
                control_rev: host.control.control_version,
                hold: String::new(),
                token: String::new(),
            };
            return self.try_host(op, target).await;
        }
        let until = op.queue_deadline;
        let mut changes = self.replica.hosts.clone();
        loop {
            for round in 0..2 {
                if round == 1 {
                    CreateIo::start("api.replica_refresh").finish(self.replica.refresh().await)?;
                }
                let selection = CreateIo::start("api.select_candidates");
                let hosts = changes.borrow_and_update().clone();
                let mut targets = candidates::targets(
                    &hosts,
                    op,
                    self.runners.minimum_score,
                    self.runners.catalog.version(op.action),
                );
                let mut binding = if op.action == Action::Create {
                    self.pressure
                        .prefer(&hosts, &mut targets, op.id.ends_with("00"))
                } else {
                    None
                };
                selection.ok();
                if round == 0
                    && targets.is_empty()
                    && op.rev == 0
                    && op.keyed
                    && let Some(saved) = self.operations.find(&op.id).await?
                {
                    return Ok(Placement::Replay(saved.replay(&op.org, &op.hash)));
                }
                for target in targets {
                    let placed = self.try_host(op, target).await?;
                    drop(binding.take());
                    match placed {
                        Placement::Unavailable => continue,
                        selected => return Ok(selected),
                    }
                }
            }
            let remaining = until.saturating_sub(now());
            if remaining == 0 {
                return Ok(Placement::Unavailable);
            }
            if (op.rev == 0 || op.phase != Phase::Waiting)
                && let Some(saved) = self.operations.schedule(op, None).await?
            {
                return Ok(Placement::Replay(saved.replay(&op.org, &op.hash)));
            }
            // Waiters share the local view. Only the host slot can actually
            // reserve resources, even when several waiters pick the same host.
            let wait = CreateIo::start("api.queue_wait");
            let _ =
                tokio::time::timeout(Duration::from_millis(remaining.min(500)), changes.changed())
                    .await;
            wait.ok();
            if now() >= until {
                return Ok(Placement::Unavailable);
            }
            if op.action == Action::Create
                && let Some(saved) = self.queue.check(op).await?
            {
                return Ok(Placement::Replay(saved.replay(&op.org, &op.hash)));
            }
        }
    }

    async fn try_host(&self, op: &mut Operation, target: Target) -> ResultOf<Placement> {
        if let Some(saved) = self.operations.schedule(op, Some(target)).await? {
            return Ok(Placement::Replay(saved.replay(&op.org, &op.hash)));
        }
        BindRunner.trace(std::pin::pin!(self.bind_runner(op))).await
    }

    async fn bind_runner(&self, op: &mut Operation) -> ResultOf<Placement> {
        let Some(reservation) = self.capacity.bind(op).await? else {
            return Ok(Placement::Unavailable);
        };
        let target = op.target.as_mut().ok_or(crate::UNKNOWN)?;
        target.acked_before = reservation.through;
        if op.action == Action::Create {
            self.runners
                .notify_reservation(&self.hints, &target.runner)
                .await;
        }
        let host = match reservation.lease {
            Some(lease) if lease.covers(&target.runner, op.deadline) => lease.host,
            _ => self.runners.host(&target.runner).await?,
        };
        if host.process != target.process
            || host.position.acked_seq < reservation.through
            || now() >= op.deadline
        {
            return Err(crate::UNKNOWN);
        }
        BindRunner
            .child("api.save_dispatched")
            .finish(self.operations.save(op, Phase::Dispatched).await)?;
        Ok(Placement::Bound(host))
    }
}
