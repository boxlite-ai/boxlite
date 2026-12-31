use super::{
    operation::Operation,
    runner::{Host, Lease, RunnerStore},
};
use crate::{Action, INVALID, ResultOf, UNKNOWN, middleware::ScheduleStep::BindRunner, now};
use cp_contracts::{
    dispatch::{
        CapacityEvent, CapacityEventKind, CapacityPosition, ExecutionOutcome, ExecutionResult,
        ReportCapacityEventsRequest, ReportCapacityEventsResponse,
    },
    redis::Key,
    types::MAX_LUA,
};
use prost::Message;
use redis::FromRedisValue;
use serde_json::json;
use sha2::{Digest, Sha256};

mod exits;
pub(crate) use exits::{Run, RunBalance};

#[derive(Clone)]
pub(crate) struct CapacityStore {
    pub runners: RunnerStore,
}

pub(crate) struct Reservation {
    pub through: u64,
    pub lease: Option<Lease>,
}

impl CapacityStore {
    fn binding(&self, op: &Operation) -> ResultOf<String> {
        let t = op.target()?;
        let id = if t.hold.is_empty() { &op.id } else { &t.hold };
        self.runners.cache.key(Key::Hold(&t.runner, id, op.attempt))
    }

    /// A running instance may report an independent exit against its launch.
    /// Keep that binding until the corresponding release has been confirmed.
    pub async fn retire(&self, op: &Operation) -> ResultOf<()> {
        if matches!(op.action, Action::Create | Action::Start) && op.status < 500 {
            return Ok(());
        }
        let db = &self.runners.cache;
        let current = self.binding(op)?;
        let release: Option<String> = db
            .read(redis::cmd("HGET").arg(&current).arg("released_launch"))
            .await?;
        let mut keys = vec![current];
        if let Some(key) = release {
            let prefix = keys[0].split_once(":hold:").ok_or(UNKNOWN)?.0;
            if key.split_once(":hold:").map(|p| p.0) != Some(prefix) {
                return Err(UNKNOWN);
            }
            keys.push(key);
        }
        let _: i32 = db
            .eval(
                "if ARGV[1]=='cleaned' or redis.call('hget',KEYS[1],'residual')=='0' then
                redis.call('expire',KEYS[1],86400)
                if KEYS[2] and redis.call('hget',KEYS[1],'released_launch')==KEYS[2] then
                    redis.call('expire',KEYS[2],86400)
                end
             end
             return 1",
                &keys,
                &[
                    if op.cleaning() || (op.action == Action::Stop && op.status == 502) {
                        "cleaned"
                    } else {
                        "terminal"
                    },
                ],
            )
            .await?;
        Ok(())
    }

    /// A restart can fall on either side of the private Destroy binding.
    /// Keep its original admission process if that binding already exists.
    pub async fn cleanup_process(&self, op: &mut Operation, host: &Host) -> ResultOf<()> {
        let process: Option<String> = self
            .runners
            .cache
            .read(redis::cmd("HGET").arg(self.binding(op)?).arg("process"))
            .await?;
        op.target.as_mut().ok_or(UNKNOWN)?.process =
            process.unwrap_or_else(|| host.process.clone());
        Ok(())
    }

    /// events.lua records released_launch only after checking the original
    /// run, including a prior Stop. The disk must be released by this Delete.
    pub async fn deletion_release(
        &self,
        op: &Operation,
        failed: &ExecutionResult,
        host: &Host,
    ) -> ResultOf<u64> {
        let target = op.target()?;
        let disk = op.amount.disk_bytes;
        if disk == 0
            || failed
                .residual
                .as_ref()
                .is_none_or(|r| r.retained_disk_bytes != disk)
        {
            return Err(UNKNOWN);
        }
        let db = &self.runners.cache;
        let ledger = db.key(Key::Ledger(&target.runner))?;
        let seq: u64 = db
            .eval(
                include_str!("deletion.lua"),
                &[
                    self.binding(op)?,
                    format!("{ledger}:box:{}:{}", op.org, op.box_id),
                    ledger,
                    db.key(Key::Registration(&target.runner))?,
                ],
                &[
                    &op.id,
                    &op.org,
                    &op.box_id,
                    &op.owner.to_string(),
                    &op.epoch.to_string(),
                    &format!("{:x}", Sha256::digest(failed.encode_to_vec())),
                    &disk.to_string(),
                    &target.ledger.to_string(),
                    &target.stream.to_string(),
                    &host.process,
                    &target.process,
                    &op.amount.cpu_milli.to_string(),
                    &op.amount.memory_mib.to_string(),
                ],
            )
            .await?;
        (seq > target.acked_before && seq <= host.position.acked_seq)
            .then_some(seq)
            .ok_or(UNKNOWN)
    }

    /// A successful bind returns the Runner's contiguous prefix at reservation.
    pub async fn bind(&self, op: &Operation) -> ResultOf<Option<Reservation>> {
        self.reservation(op, "bind").await
    }

    /// The journal must exclude this binding permanently, either through
    /// CloseAttempt or a verified, immutable admission for a different Box.
    pub async fn close(&self, op: &Operation) -> ResultOf<()> {
        if self.reservation(op, "close").await?.is_some() {
            if op.action == Action::Create {
                self.runners.notify(&op.target()?.runner).await;
            }
            Ok(())
        } else {
            Err(UNKNOWN)
        }
    }

    async fn reservation(&self, op: &Operation, command: &str) -> ResultOf<Option<Reservation>> {
        let t = op.target()?;
        if command == "bind"
            && matches!(op.action, Action::Create | Action::Start)
            && self.runners.catalog.version(op.action) != Some(t.policy_version)
        {
            return Ok(None);
        }
        let r = &t.runner;
        let db = &self.runners.cache;
        let bind = BindRunner.child("api.capacity_bind");
        let result = db
            .eval::<(i32, u64, Option<redis::Value>)>(
                concat!(
                    include_str!("../backend/core.lua"),
                    "\n",
                    include_str!("sample.lua"),
                    "\n",
                    include_str!("score.lua"),
                    "\n",
                    include_str!("route.lua"),
                    "\n",
                    include_str!("bind.lua")
                ),
                &[
                    db.key(Key::Registration(r))?,
                    db.key(Key::Snapshot(r))?,
                    db.key(Key::Ledger(r))?,
                    self.binding(op)?,
                    db.key(Key::Uncovered(r))?,
                ],
                &[
                    command,
                    &t.process,
                    &t.stream.to_string(),
                    &t.ledger.to_string(),
                    &t.revision.to_string(),
                    &t.heartbeat.to_string(),
                    &now().to_string(),
                    &op.org,
                    &op.box_id,
                    &format!("{:?}", op.action),
                    &t.hold,
                    &t.token,
                    &op.amount.cpu_milli.to_string(),
                    &op.amount.memory_mib.to_string(),
                    &op.amount.disk_bytes.to_string(),
                    &op.id,
                    &op.owner.to_string(),
                    &(op.epoch + u64::from(matches!(op.action, Action::Create | Action::Start)))
                        .to_string(),
                    &self.runners.overcommit.cpu_bps.to_string(),
                    &self.runners.overcommit.memory_bps.to_string(),
                    &self.runners.minimum_score.to_string(),
                    &serde_json::to_string(&op.required_caps).map_err(|_| INVALID)?,
                    r,
                    &db.region,
                    &t.acked_before.to_string(),
                    &t.policy_version.to_string(),
                    &t.control_rev.to_string(),
                ],
            )
            .await;
        bind.finish(result.and_then(|(code, through, route)| match code {
            code if code < 0 => Err(UNKNOWN),
            1 => {
                // Recovery needs the reservation ACK even if the route is unusable.
                let lease = route
                    .and_then(|value| <(String, u64)>::from_owned_redis_value(value).ok())
                    .and_then(|(addr, until)| self.runners.bound_lease(t, through, &addr, until));
                Ok(Some(Reservation { through, lease }))
            }
            _ => Ok(None),
        }))
    }

    pub async fn recorded(
        &self,
        op: &Operation,
        sender: &str,
        seq: u64,
        result: &ExecutionResult,
        metrics: Option<&crate::completion::Metrics>,
    ) -> ResultOf<bool> {
        let t = op.target()?;
        let db = &self.runners.cache;
        let released = result.released.unwrap_or_default();
        let ledger = db.key(Key::Ledger(&t.runner))?;
        let reg = db.key(Key::Registration(&t.runner))?;
        let prior_release = matches!(op.action, Action::Stop | Action::Delete)
            && result.outcome() == ExecutionOutcome::Succeeded
            && released.cpu_milli == 0;
        let code: i32 = db
            .eval(
                include_str!("terminal.lua"),
                &[
                    ledger.clone(),
                    self.binding(op)?,
                    format!("{ledger}:box:{}:{}", op.org, op.box_id),
                    reg.clone(),
                    format!("{reg}:processes"),
                ],
                &[
                    &t.ledger.to_string(),
                    &t.stream.to_string(),
                    &t.token,
                    &format!("{:x}", Sha256::digest(result.encode_to_vec())),
                    &seq.to_string(),
                    &released.cpu_milli.to_string(),
                    &released.mem_mib.to_string(),
                    &released.disk_bytes.to_string(),
                    if result.residual.is_some() { "1" } else { "0" },
                    if prior_release { "prior" } else { "current" },
                    sender,
                    &t.process,
                    &result.runner_process_id,
                ],
            )
            .await?;
        match code {
            0 => Ok(false),
            1 => Ok(true),
            2 => {
                if op.action == Action::Create
                    && result.outcome() == ExecutionOutcome::Succeeded
                    && let Some(metrics) = metrics
                {
                    metrics.occupied();
                }
                Ok(true)
            }
            _ => Err(UNKNOWN),
        }
    }

    pub async fn report(
        &self,
        r: ReportCapacityEventsRequest,
    ) -> ResultOf<ReportCapacityEventsResponse> {
        let first = r.events.first().ok_or(INVALID)?;
        if first.event_seq != r.from_seq
            || first.runner_id != r.runner_id
            || first.stream_epoch != r.stream_epoch
        {
            return Err(INVALID);
        }
        let position = self
            .apply(
                &r.runner_id,
                &r.runner_process_id,
                first.ledger_epoch,
                r.stream_epoch,
                &r.events,
            )
            .await?;
        Ok(ReportCapacityEventsResponse {
            runner_id: r.runner_id,
            runner_process_id: r.runner_process_id,
            ok: true,
            error: String::new(),
            ledger_epoch: first.ledger_epoch,
            position: Some(position),
        })
    }

    /// Both PollRunner and independent reports carry a prefix of the same
    /// SQLite journal. Do not infer the producer process from today's sender.
    pub async fn apply(
        &self,
        id: &str,
        sender: &str,
        epoch: u64,
        stream: u64,
        events: &[CapacityEvent],
    ) -> ResultOf<CapacityPosition> {
        if events.is_empty() || events.len() > 512 || epoch != self.runners.cache.epoch {
            return Err(INVALID);
        }
        let db = &self.runners.cache;
        let reg = db.key(Key::Registration(id))?;
        let ledger = db.key(Key::Ledger(id))?;
        let mut keys = vec![
            reg.clone(),
            ledger.clone(),
            format!("{reg}:processes"),
            db.key(Key::Uncovered(id))?,
        ];
        let mut batch = Vec::with_capacity(events.len());
        let mut may_exit = false;
        for e in events {
            let r = e.resources.ok_or(INVALID)?;
            if e.runner_id != id
                || e.ledger_epoch != epoch
                || e.stream_epoch != stream
                || !(1..=MAX_LUA).contains(&e.event_seq)
                || e.kind() == CapacityEventKind::Unspecified
                || r.cpu_milli > MAX_LUA
                || r.mem_mib > MAX_LUA
                || r.disk_bytes > MAX_LUA
                || uuid::Uuid::parse_str(&e.org_id).is_err()
                || e.box_id.len() != 12
                || !e.box_id.bytes().all(|c| c.is_ascii_alphanumeric())
            {
                return Err(INVALID);
            }
            may_exit |=
                e.kind() == CapacityEventKind::Release && r.cpu_milli > 0 && r.disk_bytes == 0;
            keys.push(db.key(Key::Hold(
                id,
                if e.hold_id.is_empty() {
                    &e.operation_id
                } else {
                    &e.hold_id
                },
                e.attempt_no,
            ))?);
            keys.push(format!("{ledger}:box:{}:{}", e.org_id, e.box_id));
            batch.push(json!({
                "seq":e.event_seq, "org":e.org_id, "box":e.box_id, "hold":e.hold_id, "op":e.operation_id,
                "process":e.runner_process_id,"occupy":e.kind()==CapacityEventKind::Occupy,
                "cpu":r.cpu_milli,"mem":r.mem_mib,"disk":r.disk_bytes,
            }));
        }
        if may_exit {
            keys.push(format!("{ledger}:exits"));
        }
        let (seq, advanced): (i64, u64) = db
            .eval(
                include_str!("events.lua"),
                &keys,
                &[
                    sender,
                    &stream.to_string(),
                    &epoch.to_string(),
                    &serde_json::to_string(&batch).map_err(|_| INVALID)?,
                    id,
                    &db.region,
                ],
            )
            .await?;
        if advanced > 0 {
            self.runners.notify(id).await;
        }
        Ok(CapacityPosition {
            ledger_epoch: epoch,
            stream_epoch: stream,
            acked_seq: seq.try_into().map_err(|_| UNKNOWN)?,
        })
    }
}
