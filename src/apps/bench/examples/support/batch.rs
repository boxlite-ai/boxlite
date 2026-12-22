//! Shared open-loop schedule and receiver accounting for loopback batches.
use bytes::Bytes;
use cp_common::telemetry::Stats as ExportStats;
use http_body_util::{BodyExt, Full};
use hyper::{Request, Response, body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use serde_json::json;
use std::{
    convert::Infallible,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{net::TcpListener, task::JoinSet, time::sleep_until};

pub const BATCH: usize = 100;
pub type Shared = Arc<Mutex<Stats>>;
pub type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Default)]
pub struct Stats {
    pub connections: usize,
    pub reused: usize,
    pub requests: usize,
    pub wire_items: usize,
    pub invalid: usize,
    // OTLP signals are independent HTTP requests. A sampled span arrives last.
    pub signal_items: [usize; 3],
    pub signal_batches: [usize; 3],
    pub seen: Vec<bool>,
    pub issued: usize,
    pub rejected: usize,
    pub failed: usize,
    pub done: usize,
    pub window_done: usize,
    pub window_failed: usize,
    pub window_rejected: usize,
    pub peak_pending: usize,
    pub latency: Vec<u64>,
    pub lag: Vec<u64>,
}

impl Stats {
    pub fn pending(&self) -> usize {
        self.issued
            .saturating_sub(self.done + self.failed + self.rejected)
    }
    pub fn conserved(&self, planned: usize, unsent: usize) -> bool {
        self.issued + unsent == planned
            && self.issued == self.done + self.failed + self.rejected
            && self.issued == self.lag.len() * BATCH
            && self.latency.len() == self.done
            && self.window_done <= self.done
            && self.window_failed <= self.failed
            && self.window_rejected <= self.rejected
    }

    pub fn backlog(&self) -> usize {
        self.issued
            .saturating_sub(self.window_done + self.window_failed + self.window_rejected)
    }

    pub fn complete(&mut self, count: usize, at: Instant, due: Instant, end: Instant) {
        self.done += count;
        if at <= end {
            self.window_done += count;
        }
        self.latency.extend(std::iter::repeat_n(
            at.saturating_duration_since(due).as_micros() as u64,
            count,
        ));
    }
}

#[derive(Clone, Copy)]
pub struct Schedule {
    pub start: Instant,
    pub end: Instant,
    pub batches: usize,
}

impl Schedule {
    pub fn due(self, i: usize) -> Instant {
        let nanos = (self.end - self.start).as_nanos() * i as u128 / self.batches as u128;
        self.start + Duration::from_nanos(nanos as u64)
    }
}

pub trait Workload: Sized + 'static {
    const TELEMETRY: bool = false;

    fn response(
        path: &str,
        query: &str,
        bytes: &[u8],
        stats: &Shared,
        plan: Schedule,
    ) -> Option<Bytes>;
    fn submit(&self, index: usize, plan: Schedule, stats: &Shared, tasks: &mut JoinSet<()>);
    async fn close(self) -> (bool, ExportStats);
}

async fn listen<T: Workload>(socket: TcpListener, stats: Shared, plan: Schedule) {
    while let Ok((stream, _)) = socket.accept().await {
        let stats = stats.clone();
        stats.lock().unwrap().connections += 1;
        let used = Arc::new(AtomicBool::new(false));
        tokio::spawn(async move {
            let service = service_fn(move |request: Request<Incoming>| {
                let shared = stats.clone();
                let reused = used.swap(true, Ordering::Relaxed);
                async move {
                    let (parts, body) = request.into_parts();
                    let payload = body.collect().await.ok().and_then(|data| {
                        T::response(
                            parts.uri.path(),
                            parts.uri.query().unwrap_or_default(),
                            &data.to_bytes(),
                            &shared,
                            plan,
                        )
                    });
                    let mut stats = shared.lock().unwrap();
                    stats.requests += 1;
                    stats.reused += usize::from(reused);
                    stats.invalid += usize::from(payload.is_none());
                    let status = if payload.is_some() { 200 } else { 400 };
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(status)
                            .body(Full::new(payload.unwrap_or_default()))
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

fn percentile(sorted: &[u64], p: usize) -> Option<u64> {
    sorted
        .get((sorted.len() * p).div_ceil(100).saturating_sub(1))
        .copied()
}

pub async fn run<T: Workload>(
    mode: &str,
    mut args: impl Iterator<Item = String>,
    connect: impl FnOnce(&str, usize) -> Result<T>,
) -> Result {
    let items: usize = args.next().unwrap_or_else(|| "1000000".into()).parse()?;
    let seconds: u64 = args.next().unwrap_or_else(|| "60".into()).parse()?;
    let limit: usize = args.next().unwrap_or_else(|| "32".into()).parse()?;
    if !(BATCH..=10_000_000).contains(&items)
        || !items.is_multiple_of(BATCH)
        || !(1..=3600).contains(&seconds)
        || !(1..=1024).contains(&limit)
        || args.next().is_some()
    {
        return Err(
            "items must be a multiple of 100 up to 10M, 1..3600 seconds, 1..1024 concurrency"
                .into(),
        );
    }
    let socket = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", socket.local_addr()?);
    let client = connect(&endpoint, limit)?;
    let stats = Arc::new(Mutex::new(Stats {
        seen: if T::TELEMETRY {
            vec![false; items]
        } else {
            vec![]
        },
        latency: Vec::with_capacity(items),
        ..Default::default()
    }));
    let start = Instant::now() + Duration::from_millis(100);
    let end = start + Duration::from_secs(seconds);
    let plan = Schedule {
        start,
        end,
        batches: items / BATCH,
    };
    let recorder = tokio::spawn(listen::<T>(socket, stats.clone(), plan));
    let mut tasks = JoinSet::<()>::new();
    let mut saturated = 0;
    let mut missed = 0;
    for index in 0..plan.batches {
        let due = plan.due(index);
        sleep_until(due.into()).await;
        while let Some(done) = tasks.try_join_next() {
            done?;
        }
        let now = Instant::now();
        if now >= end {
            missed = (plan.batches - index) * BATCH;
            break;
        }
        if tasks.len() >= limit {
            saturated += BATCH;
            continue;
        }
        {
            let mut s = stats.lock().unwrap();
            s.issued += BATCH;
            s.lag
                .push(now.saturating_duration_since(due).as_micros() as u64);
            s.peak_pending = s.peak_pending.max(s.pending());
        }
        client.submit(index, plan, &stats, &mut tasks);
    }
    while let Some(done) = tasks.join_next().await {
        done?;
    }
    let (closed, tel) = client.close().await;
    let drained = Instant::now();
    let elapsed = (drained - start).as_secs_f64().max(seconds as f64);
    sleep_until(end.into()).await;
    recorder.abort();
    let mut s = stats.lock().unwrap();
    if T::TELEMETRY {
        // A missing trace becomes a failed point at shutdown. The independent
        // signal counters below also catch a missing logs or metrics request.
        let pending = s.pending();
        s.failed += pending;
        if drained <= end {
            s.window_failed += pending;
        }
    }
    s.latency.sort_unstable();
    s.lag.sort_unstable();
    let unsent = saturated + missed;
    let rejected = s.rejected + saturated;
    let conserved = s.conserved(items, unsent);
    let wire_complete = if T::TELEMETRY {
        s.signal_items == [items; 3]
            && s.seen.iter().all(|seen| *seen)
            && s.signal_batches.iter().sum::<usize>() == s.requests
            && s.wire_items == items * 3
    } else {
        s.wire_items == items
    };
    let pass = conserved
        && closed
        && wire_complete
        && s.done == items
        && s.invalid == 0
        && tel.failed_exports == 0
        && tel.dropped == 0;
    let met_window = pass && s.window_done == items;
    let report = json!({
        "mode":mode,"scope":"loopback","planned":items,"window_seconds":seconds,"batch":BATCH,
        "concurrency_or_queue_batches":limit,"issued":s.issued,"offered_batches":plan.batches,
        "submitted_batches":s.issued/BATCH,"unsent":unsent,"client_rejected":s.rejected,
        "scheduler_rejected":saturated,"missed_deadline":missed,"counts_conserved":conserved,
        "rejected_total":rejected,"failed":s.failed,"completed":s.done,
        "completed_in_window":s.window_done,"backlog_at_deadline":s.backlog(),"peak_outstanding":s.peak_pending,
        "failed_in_window":s.window_failed,"client_rejected_in_window":s.window_rejected,
        "completed_after_deadline":s.done-s.window_done,"failed_after_deadline":s.failed-s.window_failed,
        "client_rejected_after_deadline":s.rejected-s.window_rejected,
        "drain_s":drained.saturating_duration_since(end).as_secs_f64(),
        "window_items_per_second":s.window_done as f64/seconds as f64,"elapsed_with_drain_s":elapsed,
        "scheduled_to_completion_p50_us":percentile(&s.latency,50),
        "scheduled_to_completion_p95_us":percentile(&s.latency,95),
        "scheduled_to_completion_p99_us":percentile(&s.latency,99),
        "launch_lag_p99_us":percentile(&s.lag,99),
        "wire_http_batches":s.requests,"wire_items":s.wire_items,"invalid_requests":s.invalid,
        "accepted_connections":s.connections,"reused_http_requests":s.reused,
        "signal_order":["logs","metrics","traces"],"signal_items":s.signal_items,"signal_batches":s.signal_batches,
        "dropped":tel.dropped,"failed_exports":tel.failed_exports,"closed":closed,"all_confirmed_after_drain":pass,
        "met_window":met_window
    });
    println!("{report}");
    if !met_window {
        return Err("synthetic batches failed validation or missed the deadline".into());
    }
    Ok(())
}
