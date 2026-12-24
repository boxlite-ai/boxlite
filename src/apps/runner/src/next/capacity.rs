use super::*;
use tokio::time::{Instant, sleep};

#[derive(Default)]
pub(super) struct Capacity {
    cooldown: tokio::sync::Mutex<Option<Instant>>,
    report: Notify,
}

impl State {
    pub async fn update(
        &self,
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
                && p.acked_seq > stats.acked_seq
                && p.acked_seq <= stats.event_seq
        });
        if control.is_none() && pos.is_none() {
            return Ok(false);
        }
        let advanced = self
            .db
            .run(false, move |tx| {
                if let Some(c) = control {
                    tx.control(c)?;
                }
                match pos {
                    Some(p) => tx.advance(p),
                    None => Ok(false),
                }
            })
            .await?;
        if control.is_some() {
            self.changed.notify_waiters();
            self.beat.notify_one();
        } else if advanced {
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
    async fn prefix(&self, attach: bool) -> io::Result<Vec<CapacityEvent>> {
        let host = self.cfg.registration.runner_id.clone();
        let ledger = self.ledger.load(Ordering::Acquire);
        self.db
            .run(false, move |tx| tx.prefix(&host, ledger, attach))
            .await
    }
    pub async fn attach(&self, release: bool) -> io::Result<Vec<CapacityEvent>> {
        let mut cooldown = self.capacity.cooldown.lock().await;
        if !release && cooldown.is_some_and(|end| Instant::now() < end) {
            return Ok(vec![]);
        }
        let events = self.prefix(true).await?;
        if !release && !events.is_empty() {
            *cooldown = Some(Instant::now() + Duration::from_millis(20));
            self.capacity.report.notify_one();
        }
        Ok(events)
    }
    async fn report(&self) -> io::Result<bool> {
        let events = self.prefix(false).await?;
        let Some(first) = events.first() else {
            return Ok(false);
        };
        let r = &self.cfg.registration;
        let request = ReportCapacityEventsRequest {
            runner_id: r.runner_id.clone(),
            runner_process_id: r.runner_process_id.clone(),
            stream_epoch: first.stream_epoch,
            from_seq: first.event_seq,
            events,
        };
        let reply =
            tokio::time::timeout(self.cfg.rpc.timeout, self.api.capacity(request)).await??;
        if !reply.ok
            || r.runner_id != reply.runner_id
            || r.runner_process_id != reply.runner_process_id
        {
            return Err(invalid("invalid capacity response"));
        }
        self.ledger.fetch_max(reply.ledger_epoch, Ordering::AcqRel);
        self.update(None, reply.position).await
    }
    pub async fn reports(&self, replay: bool) {
        let mut backoff = 500;
        let mut due = Instant::now()
            + if replay {
                Duration::ZERO
            } else {
                self.cfg.report_interval
            };
        loop {
            let end = *self.capacity.cooldown.lock().await;
            let timer = end.unwrap_or(due).min(due);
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
            let s = self.db.stats();
            if Instant::now() < due
                && s.event_seq.saturating_sub(s.acked_seq) < 17
                && !(expired && s.event_seq > s.attached)
            {
                continue;
            }
            due = Instant::now() + self.cfg.report_interval;
            if s.event_seq <= s.acked_seq {
                continue;
            }
            if self.report().await.unwrap_or(false) {
                backoff = 500;
                let s = self.db.stats();
                if s.event_seq > s.acked_seq {
                    due = Instant::now();
                }
            } else {
                let jitter = uuid::Uuid::new_v4().as_u128() as u64 % (backoff / 5);
                sleep(Duration::from_millis((backoff + jitter).min(10000))).await;
                backoff = (backoff * 2).min(10000);
                due = Instant::now();
            }
        }
    }
}
