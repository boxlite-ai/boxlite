use super::*;
mod ack;
mod retry;
use retry::{Outcome, Schedule};
use tokio::time::Instant;

// A u32-sized nested message needs one tag byte and at most five length bytes.
// Poll has two wrappers and the request ID. Reports also carry timeout, trace
// (16-byte trace ID), stream/sequence and two length-delimited identifiers.
const POLL_HEADER: usize = 2 * 6 + 11;
const REPORT_HEADER: usize = 128;

#[derive(Clone, Copy)]
pub(super) enum Prefix {
    Attach,
    Report,
    Probe { acked_seq: u64 },
}

impl Settings {
    fn report_budget(&self) -> usize {
        self.rpc.frame_bytes
            - REPORT_HEADER
            - self.registration.runner_id.len()
            - self.registration.runner_process_id.len()
    }

    pub(super) fn can_report(&self, item: &OperationSubmission) -> bool {
        // Allow for six string headers, the repeated field header, resources
        // and maximum-width event numbers, including a future ledger epoch.
        const EVENT_OVERHEAD: usize = 6 * 6 + 6 + (6 + 3 * 11) + 3 * 11 + 6 + 2;
        item.hold_id.len()
            + item.org_id.len()
            + item.operation_id.len()
            + item.box_id.len()
            + self.registration.runner_id.len()
            + self.registration.runner_process_id.len()
            + EVENT_OVERHEAD
            <= self.report_budget()
    }
}

#[derive(Default)]
pub(super) struct Capacity {
    acks: ack::Pending,
    cooldown: tokio::sync::Mutex<Option<Instant>>,
    report: Notify,
    completed: AtomicBool,
}

impl State {
    pub async fn update(
        &self,
        control: Option<ControlState>,
        pos: Option<CapacityPosition>,
    ) -> io::Result<bool> {
        self.update_ledger(0, control, pos).await
    }
    pub async fn update_ledger(
        &self,
        epoch: u64,
        control: Option<ControlState>,
        pos: Option<CapacityPosition>,
    ) -> io::Result<bool> {
        let stats = self.db.stats();
        let control = control.filter(|c| {
            c.control_version > stats.control.control_version
                && c.control_version <= cp_contracts::types::MAX_LUA
        });
        let pos = pos.filter(|p| {
            p.stream_epoch == stats.stream_epoch
                && p.ledger_epoch == stats.ledger_epoch.max(epoch)
                && p.acked_seq > stats.acked_seq
                && p.acked_seq <= stats.event_seq
        });
        if control.is_none() && pos.is_none() && epoch <= stats.ledger_epoch {
            return Ok(false);
        }
        let advanced = if let (None, Some(position)) = (control, pos)
            && position.ledger_epoch == stats.ledger_epoch
            && (epoch == 0 || epoch == stats.ledger_epoch)
        {
            self.capacity.acks.apply(&self.db, position).await?
        } else {
            // An ACK cannot carry another caller's control or authorize a new ledger.
            self.capacity.acks.fence();
            self.db
                .run_kind(store::KindOfJob::Capacity, move |tx| {
                    if let Some(c) = control {
                        tx.control(c)?;
                    }
                    tx.position(epoch, pos)
                })
                .await?
        };
        if control.is_some() {
            self.changed.notify_waiters();
            self.beat.notify_one();
        }
        if advanced {
            self.capacity.report.notify_one();
            self.check_retired();
        }
        Ok(advanced)
    }
    pub fn trigger(&self) {
        let s = self.db.stats();
        if s.event_seq.saturating_sub(s.acked_seq) >= 17 {
            self.capacity.report.notify_one();
        }
    }
    /// Wake an existing stationary wait even below the 17-event threshold.
    /// The admission path alone must never shorten that wait.
    pub(super) fn terminal_ready(&self) {
        if !self.capacity.completed.swap(true, Ordering::Release) {
            self.capacity.report.notify_one();
        }
    }

    async fn prefix(&self, mode: Prefix, budget: usize) -> io::Result<Vec<CapacityEvent>> {
        let host = self.cfg.registration.runner_id.clone();
        self.db
            .run(false, move |tx| tx.prefix(&host, mode, budget))
            .await
    }
    pub async fn attach(&self, release: bool, used: usize) -> io::Result<Vec<CapacityEvent>> {
        let mut cooldown = self.capacity.cooldown.lock().await;
        if !release && cooldown.is_some_and(|end| Instant::now() < end) {
            return Ok(vec![]);
        }
        let budget = self.cfg.rpc.frame_bytes.saturating_sub(POLL_HEADER + used);
        let events = self.prefix(Prefix::Attach, budget).await?;
        if !release && !events.is_empty() {
            *cooldown = Some(Instant::now() + Duration::from_millis(20));
            self.capacity.report.notify_one();
        }
        Ok(events)
    }
    async fn send_report(&self, events: Vec<CapacityEvent>) -> Outcome {
        let Some(first) = events.first() else {
            return Outcome::Empty;
        };
        let r = &self.cfg.registration;
        let stream = first.stream_epoch;
        let from_seq = first.event_seq;
        let request = ReportCapacityEventsRequest {
            runner_id: r.runner_id.clone(),
            runner_process_id: r.runner_process_id.clone(),
            stream_epoch: stream,
            from_seq,
            events,
        };
        let Ok(Ok(reply)) =
            tokio::time::timeout(self.cfg.rpc.timeout, self.api.capacity(request)).await
        else {
            return Outcome::Transport;
        };
        let Some(pos) = reply.position else {
            return Outcome::Invalid;
        };
        let stats = self.db.stats();
        if !reply.ok
            || !(1..=cp_contracts::types::MAX_LUA).contains(&reply.ledger_epoch)
            || r.runner_id != reply.runner_id
            || r.runner_process_id != reply.runner_process_id
            || pos.ledger_epoch != reply.ledger_epoch
            || pos.stream_epoch != stream
            || pos.acked_seq > stats.event_seq
        {
            return Outcome::Invalid;
        }
        if reply.ledger_epoch < stats.ledger_epoch
            || pos.stream_epoch != stats.stream_epoch
            || (reply.ledger_epoch == stats.ledger_epoch
                && pos.acked_seq < from_seq.saturating_sub(1))
        {
            return Outcome::Stale;
        }
        match self
            .update_ledger(reply.ledger_epoch, None, Some(pos))
            .await
        {
            Ok(true) => Outcome::Advanced,
            Ok(false) => Outcome::Stationary,
            Err(_) => Outcome::Journal,
        }
    }

    #[cfg(test)]
    pub(super) async fn report(&self) -> io::Result<bool> {
        let events = self
            .prefix(Prefix::Report, self.cfg.report_budget())
            .await?;
        match self.send_report(events).await {
            Outcome::Advanced => Ok(true),
            Outcome::Stationary | Outcome::Stale | Outcome::Empty => Ok(false),
            other => Err(invalid(other.label())),
        }
    }

    pub async fn reports(&self, replay: bool) {
        let mut schedule =
            Schedule::new(self.cfg.report_interval, replay, self.db.stats().acked_seq);
        let mut next_sample = Instant::now();
        let mut previous = None;
        loop {
            let end = *self.capacity.cooldown.lock().await;
            let timer = end.unwrap_or(schedule.due).min(schedule.due);
            tokio::select! {
                _=tokio::time::sleep_until(timer)=>{},
                _=self.capacity.report.notified()=>{}
            }
            let mut expired = false;
            if end.is_some_and(|t| t <= Instant::now()) {
                let mut window = self.capacity.cooldown.lock().await;
                if *window == end {
                    *window = None;
                    expired = true;
                }
            }
            let completed = self.capacity.completed.swap(false, Ordering::Acquire);
            let before = self.db.stats();
            if before.acked_seq == before.event_seq {
                previous = None;
            }
            // Attachment proves delivery was attempted, not that the API
            // advanced its ledger. Recheck even a fully attached prefix.
            if !schedule.ready(&before, completed, expired) {
                continue;
            }
            let start = Instant::now();
            let (first, last, outcome) = match self
                .prefix(schedule.prefix(), self.cfg.report_budget())
                .await
            {
                Ok(events) => (
                    events.first().map_or(0, |e| e.event_seq),
                    events.last().map_or(0, |e| e.event_seq),
                    self.send_report(events).await,
                ),
                Err(_) => (0, 0, Outcome::Journal),
            };
            let after = self.db.stats();
            let delay = schedule.finish(outcome, &after);
            let pending = after.event_seq.saturating_sub(after.acked_seq);
            let wait = previous.map_or(Duration::ZERO, |end| start.duration_since(end));
            previous = (pending > 0).then(Instant::now);
            if outcome == Outcome::Empty && pending == 0 {
                continue;
            }
            let failure = !matches!(outcome, Outcome::Advanced | Outcome::Stationary);
            // Sample the busy path, but always emit (rate-limited) failures.
            if failure || start >= next_sample {
                next_sample = start + Duration::from_millis(50);
                macro_rules! log_report {
                    ($level:expr) => {
                        tracing::event!(
                            $level,
                            reason = outcome.label(),
                            first,
                            last,
                            pending,
                            ledger_epoch = after.ledger_epoch,
                            stream_epoch = after.stream_epoch,
                            ack_before = before.acked_seq,
                            ack_after = after.acked_seq,
                            elapsed_us = start.elapsed().as_micros() as u64,
                            wait_ms = wait.as_millis() as u64,
                            retry_ms = if pending == 0 {
                                0
                            } else {
                                delay.as_millis() as u64
                            },
                            "runner capacity report"
                        )
                    };
                }
                if failure {
                    log_report!(tracing::Level::WARN);
                } else {
                    log_report!(tracing::Level::INFO);
                }
            }
        }
    }
}
