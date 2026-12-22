//! One authenticated HTTP operation per arrival. CP_OFFER_MS controls the offer interval.
use bytes::Bytes;
use cp_common::error::{Error, Kind};
use cp_http::{Client as Http, Config};
use http_body_util::{BodyExt, Full};
use hyper::{Request, Response, body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use std::{
    convert::Infallible,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};
use tokio::{net::TcpListener, task::JoinSet};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub trait Operation: Send + Sync + Sized + 'static {
    const MODE: &'static str;
    fn new(http: Http, items: usize) -> Result<Self>;
    fn check(&self, parts: &hyper::http::request::Parts, body: &[u8]) -> Option<&'static [u8]>;
    fn send(&self, index: usize) -> impl Future<Output = std::result::Result<(), Error>> + Send;
    async fn close(&self) -> std::result::Result<(), Error>;
}

#[derive(Default)]
struct Recorder {
    connections: AtomicUsize,
    requests: AtomicUsize,
    reused: AtomicUsize,
    valid: AtomicUsize,
}

impl Recorder {
    async fn serve(self: Arc<Self>, socket: TcpListener, operation: Arc<impl Operation>) {
        while let Ok((stream, _)) = socket.accept().await {
            self.connections.fetch_add(1, Relaxed);
            let _ = stream.set_nodelay(true);
            let recorder = self.clone();
            let operation = operation.clone();
            let reused = AtomicBool::new(false);
            tokio::spawn(async move {
                let service = service_fn(move |request: Request<Incoming>| {
                    recorder.requests.fetch_add(1, Relaxed);
                    if reused.swap(true, Relaxed) {
                        recorder.reused.fetch_add(1, Relaxed);
                    }
                    let recorder = recorder.clone();
                    let operation = operation.clone();
                    async move {
                        let (parts, body) = request.into_parts();
                        let checked = body.collect().await.ok().and_then(|b| {
                            if parts.headers.get("authorization")? != "Bearer synthetic" {
                                return None;
                            }
                            operation.check(&parts, &b.to_bytes())
                        });
                        let status = if checked.is_some() {
                            recorder.valid.fetch_add(1, Relaxed);
                            200
                        } else {
                            400
                        };
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(status)
                                .body(Full::new(Bytes::from_static(checked.unwrap_or(b"invalid"))))
                                .unwrap(),
                        )
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    }
}

pub struct Finished {
    pub scheduled: Instant,
    pub finished: Instant,
    pub result: std::result::Result<(), Error>,
}

#[derive(Default)]
pub struct Counts {
    pub completed: usize,
    pub failed: usize,
    pub rejected: usize,
}

impl Counts {
    pub fn total(&self) -> usize {
        self.completed + self.failed + self.rejected
    }
}

pub fn offer_length(window: Duration, value: Option<&str>) -> Result<Duration> {
    let Some(ms) = value else {
        return Ok(window);
    };
    let offer = Duration::from_millis(ms.parse()?);
    if offer.is_zero() || offer > window {
        return Err("CP_OFFER_MS must be positive and fit in the observation window".into());
    }
    Ok(offer)
}

pub fn record(
    item: Finished,
    end: Instant,
    window: &mut Counts,
    after: &mut Counts,
    latency: &mut Vec<u64>,
) {
    let counts = if item.finished <= end { window } else { after };
    match item.result {
        Ok(()) => {
            counts.completed += 1;
            latency.push((item.finished - item.scheduled).as_micros() as u64);
        }
        Err(error) if error.kind() == Kind::Rejected => counts.rejected += 1,
        Err(_) => counts.failed += 1,
    }
}

pub fn percentiles(mut values: Vec<u64>) -> Value {
    values.sort_unstable();
    let p = |q: usize| {
        values
            .get((values.len() * q).div_ceil(100).saturating_sub(1))
            .copied()
    };
    json!({"p50":p(50),"p95":p(95),"p99":p(99)})
}

fn wait_until(due: Instant) {
    // Linux timers can wake late. Preserve sub-millisecond arrival spacing
    // without sleeping on or blocking any Tokio worker thread.
    let remaining = due.saturating_duration_since(Instant::now());
    if remaining > Duration::from_micros(100) {
        std::thread::sleep(remaining - Duration::from_micros(80));
    }
    while Instant::now() < due {
        std::hint::spin_loop();
    }
}

pub async fn run<T: Operation>() -> Result<()> {
    let mode = T::MODE;
    let mut args = std::env::args().skip(1);
    let items: usize = args.next().unwrap_or_else(|| "1000000".into()).parse()?;
    let seconds: u64 = args.next().unwrap_or_else(|| "60".into()).parse()?;
    let limit: usize = args.next().unwrap_or_else(|| "64".into()).parse()?;
    if !(1..=10_000_000).contains(&items)
        || !(1..=3600).contains(&seconds)
        || !(1..=4096).contains(&limit)
        || args.next().is_some()
    {
        return Err("expected 1..10M items, 1..3600 seconds, 1..4096 in flight".into());
    }
    let period = Duration::from_secs(seconds);
    let configured = match std::env::var("CP_OFFER_MS") {
        Ok(ms) => Some(ms),
        Err(std::env::VarError::NotPresent) => None,
        Err(error) => return Err(error.into()),
    };
    let offer = offer_length(period, configured.as_deref())?;
    let socket = TcpListener::bind("127.0.0.1:0").await?;
    let http = Http::authenticated(
        &format!("http://{}", socket.local_addr()?),
        Config {
            max_in_flight: limit,
            ..Default::default()
        },
        Arc::new(|| Ok("synthetic".into())),
    )?;
    let client = Arc::new(T::new(http, items)?);
    let recorder = Arc::new(Recorder::default());
    let server = tokio::spawn(recorder.clone().serve(socket, client.clone()));
    let mut tasks = JoinSet::<Finished>::new();
    let mut window = Counts::default();
    let mut after = Counts::default();
    let mut latency = Vec::with_capacity(items);
    let mut lag = Vec::with_capacity(items);
    let (mut saturated, mut missed, mut peak) = (0usize, 0usize, 0usize);
    let start = Instant::now();
    let end = start + period;
    for i in 0..items {
        let scheduled =
            start + Duration::from_nanos((offer.as_nanos() * i as u128 / items as u128) as u64);
        wait_until(scheduled);
        // A full driver rejects immediately. Completions never set the next due time.
        while let Some(done) = tasks.try_join_next() {
            record(done?, end, &mut window, &mut after, &mut latency);
        }
        let now = Instant::now();
        if now >= end {
            missed = items - i;
            break;
        }
        if tasks.len() >= limit {
            saturated += 1;
            continue;
        }
        lag.push((now - scheduled).as_micros() as u64);
        let client = client.clone();
        tasks.spawn(async move {
            let result = client.send(i).await;
            Finished {
                scheduled,
                finished: Instant::now(),
                result,
            }
        });
        peak = peak.max(tasks.len());
    }
    while let Some(done) = tasks.join_next().await {
        record(done?, end, &mut window, &mut after, &mut latency);
    }
    let closed = client.close().await.is_ok();
    let drain = Instant::now().saturating_duration_since(end);
    tokio::time::sleep_until(end.into()).await;
    server.abort();
    let issued = lag.len();
    let completed = window.completed + after.completed;
    let failed = window.failed + after.failed;
    let rejected = window.rejected + after.rejected;
    let requests = recorder.requests.load(Relaxed);
    let valid = recorder.valid.load(Relaxed);
    let conserved = issued + saturated + missed == items
        && issued == window.total() + after.total()
        && completed == latency.len();
    let passed = conserved && completed == items && valid == items && requests == items && closed;
    let met_window = passed && window.completed == items;
    let report = json!({
        "scope":"loopback","mode":mode,"planned":items,"window_seconds":seconds,"batch":1,
        "offer_ms":offer.as_millis(),"counts_conserved":conserved,
        "concurrency":limit,"peak_outstanding":peak,"issued":issued,
        "unsent":saturated+missed,"scheduler_rejected":saturated,"missed_deadline":missed,
        "client_rejected":rejected,"rejected_total":saturated+rejected,"failed":failed,
        "completed":completed,"completed_in_window":window.completed,
        "failed_in_window":window.failed,"client_rejected_in_window":window.rejected,
        "backlog_at_deadline":after.total(),
        "completed_after_deadline":after.completed,"failed_after_deadline":after.failed,
        "client_rejected_after_deadline":after.rejected,"drain_s":drain.as_secs_f64(),
        "window_items_per_second":window.completed as f64/seconds as f64,
        "scheduled_to_completion_us":percentiles(latency),"launch_lag_us":percentiles(lag),
        "accepted_connections":recorder.connections.load(Relaxed),"wire_http_requests":requests,
        "valid_requests":valid,"reused_http_requests":recorder.reused.load(Relaxed),
        "closed":closed,"all_confirmed_after_drain":passed,"met_window":met_window
    });
    println!("{report}");
    if !met_window {
        return Err("synthetic requests failed validation or missed the deadline".into());
    }
    Ok(())
}
