//! Runner integration with a durable local attempt journal and a simulated runtime.
pub mod heartbeat;
pub mod next;
pub mod registration;
mod store;
use cp_common::telemetry::{Outcome, Stage, Telemetry};

use cp_contracts::rpc::*;
use cp_rpc::{Config, Pool, Server};
use std::{io, net::SocketAddr, path::Path, sync::Arc, time::Duration};
use store::Store;
use tokio::{
    sync::{Mutex, Notify, Semaphore, mpsc},
    time::{Instant, sleep, sleep_until, timeout},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

#[derive(Debug, Clone)]
pub struct Settings {
    pub runner_id: String,
    pub region_id: String,
    pub host_epoch: u64,
    pub ledger_epoch: u64,
    pub stream_epoch: u64,
    pub control_rev: u64,
    pub capabilities: Vec<String>,
    pub startup: Duration,
    pub ttl: Duration,
    pub rpc: Config,
    pub parallel_starts: usize,
    pub report_to: Option<SocketAddr>,
    pub cooldown: Duration,
    pub retry: Duration,
    pub telemetry: Option<Telemetry>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            runner_id: "r7".to_owned(),
            region_id: "us-east5".to_owned(),
            host_epoch: 1,
            ledger_epoch: 1,
            stream_epoch: 1,
            control_rev: 1,
            capabilities: vec!["isolation".into(), "resource_limits".into()],
            startup: Duration::from_millis(300),
            ttl: Duration::from_secs(3600),
            rpc: Config::default(),
            parallel_starts: 1024,
            report_to: None,
            cooldown: Duration::from_millis(20),
            retry: Duration::from_millis(500),
            telemetry: None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Progress {
    pub event_seq: u64,
    pub acked_seq: u64,
    pub allocated: Resources,
    pub control_rev: u64,
    pub draining: bool,
}

struct State {
    settings: Settings,
    db: Arc<Mutex<Store>>,
    starts: Arc<Semaphore>,
    tasks: TaskTracker,
    cooldown: Mutex<Instant>,
    notify: Arc<Notify>,
    stop: CancellationToken,
}

impl Drop for State {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

#[derive(Clone)]
pub struct Runner(Arc<State>);

impl std::fmt::Debug for Runner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Runner")
            .field("id", &self.0.settings.runner_id)
            .finish_non_exhaustive()
    }
}

type Queue = mpsc::Sender<Event>;

impl Runner {
    pub async fn open(path: impl AsRef<Path>, settings: Settings) -> io::Result<Self> {
        if settings.parallel_starts == 0
            || settings.parallel_starts > Semaphore::MAX_PERMITS
            || settings.rpc.pending_items == 0
            || settings.rpc.pending_items > Semaphore::MAX_PERMITS
            || settings.ttl.as_millis() == 0
            || settings.ttl.as_millis() > i64::MAX as u128
            || settings.cooldown.is_zero()
            || settings.retry.is_zero()
            || settings.runner_id.is_empty()
            || settings.region_id.is_empty()
            || [
                settings.host_epoch,
                settings.ledger_epoch,
                settings.stream_epoch,
                settings.control_rev,
            ]
            .contains(&0)
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let file = path.as_ref().to_owned();
        let s = settings.clone();
        let db = tokio::task::spawn_blocking(move || Store::open(&file, s)).await??;
        let runner = Self(Arc::new(State {
            db: Arc::new(Mutex::new(db)),
            starts: Arc::new(Semaphore::new(settings.parallel_starts)),
            settings,
            tasks: TaskTracker::new(),
            cooldown: Mutex::new(Instant::now()),
            notify: Arc::default(),
            stop: CancellationToken::new(),
        }));
        runner.maintenance()?;
        Ok(runner)
    }

    // Serialise access before spawning: contending writes cannot exhaust Tokio's blocking pool.
    async fn access<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Store) -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let mut store = self.0.db.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || work(&mut store)).await?
    }

    pub async fn progress(&self) -> io::Result<Progress> {
        self.access(Store::progress).await
    }

    pub async fn cleanup(&self) -> io::Result<usize> {
        self.access(Store::cleanup).await
    }

    pub async fn report_capacity(&self, pool: &Pool, target: SocketAddr) -> io::Result<bool> {
        let batch = self.access(|db| db.batch(512)).await?;
        if batch.events.is_empty() {
            return Ok(false);
        }
        let ack = pool
            .connection(target)
            .await?
            .report_capacity(batch)
            .await?;
        self.access(move |db| db.confirm(ack)).await
    }

    fn maintenance(&self) -> io::Result<()> {
        let weak = Arc::downgrade(&self.0);
        let stop = self.0.stop.clone();
        let notify = self.0.notify.clone();
        let pool = Pool::new(self.0.settings.rpc.clone())?;
        let s = self.0.settings.clone();
        self.0.tasks.spawn(async move {
            let mut retry=s.retry;
            let mut tick=tokio::time::interval(s.ttl.min(Duration::from_secs(60)));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _=stop.cancelled()=>break,
                    _=tick.tick()=>{
                        let Some(state)=weak.upgrade() else {break};
                        if Runner(state).cleanup().await.is_err() {tracing::error!("Runner expiry sweep failed");}
                        continue;
                    }
                    _=notify.notified()=>{},
                    _=sleep(retry),if s.report_to.is_some()=>{},
                }
                let Some(addr)=s.report_to else {continue};
                let Some(state)=weak.upgrade() else {break};
                let runner=Runner(state);
                let result=tokio::select! {
                    _=stop.cancelled()=>break,
                    result=runner.report_capacity(&pool,addr)=>result,
                };
                match result {
                    Ok(true)=>{ retry=s.retry;notify.notify_one(); },
                    Ok(false)=>retry=s.retry,
                    Err(_)=>{
                        tracing::warn!("capacity report failed, retaining prefix");
                        retry=retry.saturating_mul(2).min(Duration::from_secs(10));
                        tokio::select! { _=stop.cancelled()=>break, _=sleep(retry)=>{} }
                    }
                }
            }
            pool.close().await;
        });
        Ok(())
    }

    pub async fn serve(&self, addr: SocketAddr) -> io::Result<Server> {
        let runner = self.clone();
        Server::bind_with(addr, self.0.settings.rpc.clone(), move || {
            let (tx, rx) = mpsc::channel(runner.0.settings.rpc.pending_items);
            let rx = Arc::new(Mutex::new(rx));
            let runner = runner.clone();
            move |request: Call| {
                let runner = runner.clone();
                let tx = tx.clone();
                let rx = rx.clone();
                async move { runner.handle(request, tx, rx).await }
            }
        })
        .await
    }

    pub async fn shutdown(&self) {
        self.0.starts.close();
        self.0.stop.cancel();
        self.0.tasks.close();
        self.0.tasks.wait().await;
    }

    async fn handle(
        &self,
        call: Call,
        tx: Queue,
        rx: Arc<Mutex<mpsc::Receiver<Event>>>,
    ) -> io::Result<Reply> {
        let mut reply = Reply::default();
        let method = call.method();
        if call.items.len() > self.0.settings.rpc.pending_items {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        if matches!(method, Method::Submit | Method::Events)
            && let Some(ack) = call.capacity_ack
        {
            self.access(move |db| db.confirm(ack)).await?;
        }
        match method {
            Method::Submit => {
                for item in call.items {
                    let permit = self
                        .0
                        .starts
                        .clone()
                        .try_acquire_owned()
                        .map_err(|_| io::ErrorKind::WouldBlock)?;
                    let runner = self.clone();
                    let tx = tx.clone();
                    // Once dispatched locally an attempt must reach durable evidence even
                    // if the calling API pod disappears during the SQLite transaction.
                    self.0.tasks.spawn(async move {
                        let _permit=permit;
                        if let Err(error)=runner.submit_item(item,tx).await {
                            tracing::error!(kind=?error.kind(),"Runner attempt requires reconciliation");
                        }
                    });
                }
            }
            Method::Events => {
                let mut queue = rx.try_lock().map_err(|_| io::ErrorKind::WouldBlock)?;
                if let Ok(Some(first)) =
                    timeout(self.0.settings.rpc.timeout / 2, queue.recv()).await
                {
                    reply.events.push(first);
                    while reply.events.len() < 512 {
                        let Ok(event) = queue.try_recv() else { break };
                        reply.events.push(event);
                    }
                }
            }
            Method::GetResults | Method::Exec | Method::Stop => {
                let telemetry = self.0.settings.telemetry.clone();
                reply.events = self
                    .access(move |db| {
                        call.items
                            .iter()
                            .map(|item| {
                                if method == Method::GetResults {
                                    let span = telemetry
                                        .as_ref()
                                        .map(|t| t.start(Stage::Replay, Some(&item.traceparent)));
                                    let result = db.get(item);
                                    if let Some(span) = span {
                                        span.finish(match &result {
                                            Ok(event) => replay_outcome(&event.status),
                                            Err(_) => Outcome::Error,
                                        });
                                    }
                                    result
                                } else {
                                    db.operate(item, method == Method::Stop)
                                }
                            })
                            .collect()
                    })
                    .await?;
                if method == Method::Stop {
                    self.0.notify.notify_one();
                }
            }
            Method::ListInventory => {
                let request = call.inventory.ok_or(io::ErrorKind::InvalidInput)?;
                reply.inventory = Some(self.access(move |db| db.inventory(request)).await?);
            }
            Method::Control => {
                let control = call.control.ok_or(io::ErrorKind::InvalidInput)?;
                if !self.access(move |db| db.control(control)).await? {
                    reply.error = "stale_control".into();
                }
            }
            _ => return Err(io::ErrorKind::Unsupported.into()),
        }
        Ok(reply)
    }

    async fn submit_item(&self, item: Item, tx: Queue) -> io::Result<()> {
        let reservation = item
            .reservation
            .clone()
            .ok_or(io::ErrorKind::InvalidInput)?;
        let fail = item.payload == b"fail";
        let trace = item.traceparent.clone();
        let telemetry = self.0.settings.telemetry.as_ref();
        let accept = telemetry.map(|t| t.start(Stage::Accept, Some(&trace)));
        let admission = self.access(move |db| db.admit(&item)).await;
        if let Some(span) = accept {
            let outcome = match &admission {
                Err(_) => Outcome::Error,
                Ok((_, true)) => Outcome::Ok,
                Ok((events, false)) if events.first().is_some_and(|e| e.status == "ACK") => {
                    Outcome::Retry
                }
                Ok(_) => Outcome::Rejected,
            };
            span.finish(outcome);
        }
        let (events, start) = admission?;
        // A duplicate admission only requeues the stored bytes. It must not
        // count as another runtime startup or extend the original result TTL.
        let replay = if !start && events.first().is_some_and(|e| e.status == "ACK") {
            telemetry.map(|t| t.start(Stage::Replay, Some(&trace)))
        } else {
            None
        };
        let outcome = events.last().map(|e| replay_outcome(&e.status));
        for mut event in events {
            if event.status == "ACK" {
                let mut next = self.0.cooldown.lock().await;
                if Instant::now() >= *next {
                    let batch = self.access(|db| db.batch(16)).await?;
                    if !batch.events.is_empty() {
                        event.capacity_batch = Some(batch);
                        *next = Instant::now() + self.0.settings.cooldown;
                    }
                } else if self.0.settings.report_to.is_some() {
                    let progress = self.progress().await?;
                    if progress.event_seq - progress.acked_seq >= 17 {
                        self.0.notify.notify_one();
                    } else {
                        let when = *next;
                        let signal = self.0.notify.clone();
                        self.0.tasks.spawn(async move {
                            sleep_until(when).await;
                            signal.notify_one();
                        });
                    }
                }
            }
            event.traceparent = trace.clone();
            enqueue(&tx, event);
        }
        if let Some(span) = replay {
            span.finish(outcome.unwrap_or(Outcome::Error));
        }
        if start {
            let span = telemetry.map(|t| t.start(Stage::Start, Some(&trace)));
            sleep(self.0.settings.startup).await;
            let result = self.access(move |db| db.finish(&reservation, fail)).await;
            if let Some(span) = span {
                span.finish(if fail || result.is_err() {
                    Outcome::Error
                } else {
                    Outcome::Ok
                });
            }
            let mut terminal = result?;
            terminal.traceparent = trace;
            enqueue(&tx, terminal);
            if fail {
                self.0.notify.notify_one();
            }
        }
        Ok(())
    }
}

fn replay_outcome(status: &str) -> Outcome {
    match status {
        "ACK" => Outcome::Retry,
        "CONFLICT" => Outcome::Rejected,
        "UNKNOWN" | "EXPIRED" => Outcome::Error,
        _ => Outcome::Ok,
    }
}

// A blocked or disconnected API cannot stall the runtime. The journal is the
// recovery path when this connection's bounded report queue cannot accept data.
fn enqueue(tx: &Queue, event: Event) {
    if tx.try_send(event).is_err() {
        tracing::warn!("report retained for get_results");
    }
}
