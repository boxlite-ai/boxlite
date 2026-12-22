//! Isolated open-loop client benchmark. Usage: mock_load MODE [items] [seconds] [concurrency].
//! All destinations are the same process's ephemeral IPv4 loopback socket.
//! The receiver counts wire batches independently from the sender's fixed-size inputs.
#![recursion_limit = "512"]
use bytes::Bytes;
use cp_api::{
    clickhouse::Client as ClickHouse,
    commerce::{Allocation, ClosedPeriod, Commerce},
};
use cp_common::{
    error::{Error, Kind},
    telemetry::{Outcome, Service, Stage, Telemetry},
};
use cp_http::{Client as Http, Config};
use cp_pubsub::{Client as Broker, Message};
use http_body_util::{BodyExt, Full};
use hyper::{Request, Response, body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use reqwest::Method;
use serde_json::{Value, json};
use std::{
    convert::Infallible,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{net::TcpListener, task::JoinSet, time::sleep_until};

const BATCH: usize = 100;
const BASE: i64 = 1_785_542_400_000;
type Shared = Arc<Mutex<Stats>>;
type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Default)]
struct Stats {
    connections: usize,
    reused: usize,
    requests: usize,
    wire_items: usize,
    invalid: usize,
    // OTLP signals are independent HTTP requests. A sampled span arrives last.
    signal_items: [usize; 3],
    signal_batches: [usize; 3],
    seen: Vec<bool>,
    issued: usize,
    rejected: usize,
    failed: usize,
    done: usize,
    window_done: usize,
    window_failed: usize,
    window_rejected: usize,
    peak_pending: usize,
    latency: Vec<u64>,
    lag: Vec<u64>,
}

impl Stats {
    fn pending(&self) -> usize {
        self.issued
            .saturating_sub(self.done + self.failed + self.rejected)
    }
    fn conserved(&self, planned: usize, unsent: usize) -> bool {
        self.issued + unsent == planned
            && self.issued == self.done + self.failed + self.rejected
            && self.issued == self.lag.len() * BATCH
            && self.latency.len() == self.done
            && self.window_done <= self.done
            && self.window_failed <= self.failed
            && self.window_rejected <= self.rejected
    }

    fn backlog(&self) -> usize {
        self.issued
            .saturating_sub(self.window_done + self.window_failed + self.window_rejected)
    }

    fn complete(&mut self, count: usize, at: Instant, due: Instant, end: Instant) {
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
struct Schedule {
    start: Instant,
    end: Instant,
    batches: usize,
}

impl Schedule {
    fn due(self, i: usize) -> Instant {
        let nanos = (self.end - self.start).as_nanos() * i as u128 / self.batches as u128;
        self.start + Duration::from_nanos(nanos as u64)
    }
}

fn response(
    path: &str,
    query: &str,
    bytes: &[u8],
    stats: &Shared,
    plan: Schedule,
) -> Option<Bytes> {
    if path == "/" {
        let params: std::collections::HashMap<_, _> =
            url::form_urlencoded::parse(query.as_bytes()).collect();
        let trace = params.get("param_trace")?;
        if &**params.get("param_rows")? != "100" || trace.len() != 32 {
            return None;
        }
        let line = format!(
            r#"{{"trace_id":"{trace}","span_id":"0000000000000001","service":"cp-api","severity":"INFO","body":"ok"}}"#
        );
        stats.lock().unwrap().wire_items += BATCH;
        return Some(Bytes::from((line + "\n").repeat(BATCH)));
    }
    let body: Value = serde_json::from_slice(bytes).ok()?;
    let (pointer, signal) = match path {
        "/load" => ("/items", None),
        "/internal/usage-events" => ("/events", None),
        "/internal/allocation-snapshot" => ("/allocations", None),
        "/v1/projects/cp-local/topics/start:publish" => ("/messages", None),
        "/v1/logs" => ("/resourceLogs/0/scopeLogs/0/logRecords", Some(0)),
        "/v1/metrics" => ("/resourceMetrics/0/scopeMetrics/0/metrics", Some(1)),
        "/v1/traces" => ("/resourceSpans/0/scopeSpans/0/spans", Some(2)),
        _ => return None,
    };
    let rows = body.pointer(pointer)?.as_array()?;
    let n = rows.len();
    let max_rows = if signal.is_some() { 128 } else { BATCH };
    if n == 0 || n > max_rows {
        return None;
    }
    if signal.is_none() && pointer != "/messages" && n != BATCH {
        return None;
    }
    let mut state = stats.lock().unwrap();
    state.wire_items += n;
    if let Some(index) = signal {
        state.signal_items[index] += n;
        state.signal_batches[index] += 1;
        if index == 2 {
            let at = Instant::now();
            for row in rows {
                let id = usize::from_str_radix(row["traceId"].as_str()?, 16)
                    .ok()?
                    .checked_sub(1)?;
                if std::mem::replace(state.seen.get_mut(id)?, true) {
                    return None;
                }
                state.complete(1, at, plan.due(id / BATCH), plan.end);
            }
        }
    }
    drop(state);
    if pointer == "/messages" {
        let ids: Option<Vec<_>> = rows
            .iter()
            .map(|row| row["attributes"]["event_id"].as_str())
            .collect();
        return Some(Bytes::from(json!({"messageIds":ids?}).to_string()));
    }
    Some(Bytes::from_static(b"{}"))
}

async fn listen(socket: TcpListener, stats: Shared, plan: Schedule) {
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
                        response(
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

enum Client {
    Http(Http),
    Usage(Commerce),
    Snapshot(Commerce),
    PubSub(Broker),
    Query(ClickHouse),
}

fn allocation(i: usize) -> Allocation {
    Allocation {
        organization_id: format!("org-{}", i % 1000),
        box_id: format!("box-{i}"),
        region: "us-east5".into(),
        start_at_ms: BASE,
        cpu: 2.0,
        gpu: 0.0,
        mem: 4.0,
        disk: 10.0,
    }
}

#[derive(Default)]
struct BatchResult {
    ok: usize,
    rejected: usize,
    failed: usize,
}

impl BatchResult {
    fn record(&mut self, count: usize, result: std::result::Result<(), Error>) {
        match result {
            Ok(()) => self.ok += count,
            Err(error) if error.kind() == Kind::Rejected => self.rejected += count,
            Err(_) => self.failed += count,
        }
    }
}

impl Client {
    async fn send(&self, index: usize) -> std::result::Result<BatchResult, Error> {
        let ids = index * BATCH..(index + 1) * BATCH;
        let mut result = BatchResult::default();
        match self {
            Self::Http(http) => {
                let rows: Vec<_> = ids.map(|i| json!({"id":i,"operation":"start"})).collect();
                let body = json!({"items":rows}).to_string();
                let _: Value = http
                    .send(
                        Method::POST,
                        &["load"],
                        &[],
                        Some((body.into(), "application/json")),
                        Stage::Http,
                    )
                    .await?
                    .json()
                    .await?;
            }
            Self::Usage(client) => {
                let periods: Vec<_> = ids
                    .map(|i| ClosedPeriod {
                        allocation: allocation(i),
                        end_at_ms: BASE + 60_000,
                    })
                    .collect();
                client.publish_usage(&periods).await?;
            }
            Self::Snapshot(client) => {
                // Each synthetic document is a complete 100-row snapshot.
                let open: Vec<_> = ids.map(allocation).collect();
                client
                    .publish_snapshot(BASE + 60_000 + index as i64, &open)
                    .await?;
            }
            Self::PubSub(client) => {
                let messages: Vec<_> = ids
                    .map(|i| Message {
                        event_id: format!("event-{i}"),
                        data: format!(r#"{{"operation":"start","id":{i}}}"#).into_bytes(),
                    })
                    .collect();
                let receipts = client.publish("start", &messages).await;
                if receipts.len() != BATCH {
                    return Err(Error::new(Kind::UnknownWrite, "missing publish receipt"));
                }
                for (message, receipt) in messages.iter().zip(receipts) {
                    match receipt {
                        Ok(id) if id == message.event_id => result.ok += 1,
                        Ok(_) => result.failed += 1,
                        Err(error) => result.record(1, Err(error)),
                    }
                }
                return Ok(result);
            }
            Self::Query(client) => {
                let trace = format!("{:032x}", index + 1);
                let rows = client.logs(&trace, BATCH as u32).await?;
                if rows.len() != BATCH || rows.iter().any(|r| r.trace_id != trace) {
                    return Err(Error::new(Kind::Permanent, "invalid test rows"));
                }
            }
        }
        result.ok = BATCH;
        Ok(result)
    }
    async fn close(&self) -> std::result::Result<(), Error> {
        match self {
            Self::Http(c) => c.close().await,
            Self::Usage(c) | Self::Snapshot(c) => c.close().await,
            Self::PubSub(c) => c.close().await,
            Self::Query(c) => c.close().await,
        }
    }
}

fn percentile(sorted: &[u64], p: usize) -> Option<u64> {
    sorted
        .get((sorted.len() * p).div_ceil(100).saturating_sub(1))
        .copied()
}

#[tokio::main]
async fn main() -> Result {
    let mut args = std::env::args().skip(1);
    let mode = args
        .next()
        .ok_or("expected http, usage, snapshot, pubsub, telemetry or clickhouse")?;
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
    let config = Config {
        max_in_flight: limit,
        ..Default::default()
    };
    let commerce = || {
        Commerce::new(
            &endpoint,
            &endpoint,
            Arc::new(|| Ok("synthetic".into())),
            config,
        )
    };
    let mut telemetry = None;
    let mut exporter = None;
    let client = match mode.as_str() {
        "http" => Some(Client::Http(Http::local(&endpoint, config)?)),
        "usage" => Some(Client::Usage(commerce()?)),
        "snapshot" => Some(Client::Snapshot(commerce()?)),
        "pubsub" => Some(Client::PubSub(Broker::new(
            Http::local(&endpoint, config)?,
            "cp-local",
            Default::default(),
        )?)),
        "clickhouse" => Some(Client::Query(ClickHouse::new(
            &endpoint,
            "otel",
            config,
            1024 * 1024,
            Arc::new(|| Some(("local".into(), "synthetic".into()))),
        )?)),
        "telemetry" => {
            let (tel, worker) = Telemetry::init(Service::Api, &endpoint, 1000, limit * BATCH)?;
            telemetry = Some(tel);
            exporter = Some(worker);
            None
        }
        _ => return Err("invalid mode".into()),
    }
    .map(Arc::new);
    let stats = Arc::new(Mutex::new(Stats {
        seen: if telemetry.is_some() {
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
    let recorder = tokio::spawn(listen(socket, stats.clone(), plan));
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
        if let Some(tel) = &telemetry {
            let before = tel.stats().dropped;
            for i in index * BATCH..(index + 1) * BATCH {
                let parent = format!("00-{:032x}-0000000000000001-01", i + 1);
                tel.start(Stage::Start, Some(&parent)).finish(Outcome::Ok);
            }
            let drops = (tel.stats().dropped - before) as usize;
            let mut s = stats.lock().unwrap();
            s.rejected += drops;
            if Instant::now() <= end {
                s.window_rejected += drops;
            }
        } else if let Some(client) = &client {
            let client = client.clone();
            let stats = stats.clone();
            tasks.spawn(async move {
                let batch = client.send(index).await.unwrap_or_else(|err| {
                    let mut b = BatchResult::default();
                    b.record(BATCH, Err(err));
                    b
                });
                let at = Instant::now();
                let mut s = stats.lock().unwrap();
                s.complete(batch.ok, at, due, end);
                s.failed += batch.failed;
                s.rejected += batch.rejected;
                if at <= end {
                    s.window_failed += batch.failed;
                    s.window_rejected += batch.rejected;
                }
            });
        }
    }
    while let Some(done) = tasks.join_next().await {
        done?;
    }
    let closed = if let Some(worker) = exporter {
        worker.shutdown(Duration::from_secs(30)).await.is_ok()
    } else {
        client.as_ref().unwrap().close().await.is_ok()
    };
    let drained = Instant::now();
    let elapsed = (drained - start).as_secs_f64().max(seconds as f64);
    sleep_until(end.into()).await;
    recorder.abort();
    let tel = telemetry.as_ref().map(Telemetry::stats).unwrap_or_default();
    let mut s = stats.lock().unwrap();
    if telemetry.is_some() {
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
    let wire_complete = if telemetry.is_some() {
        s.signal_items == [items; 3]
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

#[cfg(test)]
mod tests {
    use super::*;

    fn schedule() -> Schedule {
        let start = Instant::now();
        Schedule {
            start,
            end: start + Duration::from_secs(60),
            batches: 10_000,
        }
    }

    #[test]
    fn fixed_schedule_does_not_depend_on_completion_times() {
        let plan = schedule();
        assert_eq!(plan.due(0), plan.start);
        assert_eq!(plan.due(1) - plan.start, Duration::from_millis(6));
        assert_eq!(plan.due(plan.batches), plan.end);
    }

    #[test]
    fn a_late_completion_is_backlog_even_if_all_outcomes_are_known() {
        let plan = schedule();
        let mut stats = Stats {
            issued: BATCH,
            lag: vec![0],
            rejected: 1,
            window_rejected: 1,
            failed: 1,
            ..Default::default()
        };
        stats.complete(BATCH - 3, plan.end, plan.start, plan.end);
        stats.complete(1, plan.end + Duration::from_millis(1), plan.start, plan.end);
        assert!(stats.conserved(2 * BATCH, BATCH));
        assert_eq!(stats.backlog(), 2);
        assert_eq!(stats.pending(), 0);
        stats.failed += 1;
        assert!(!stats.conserved(2 * BATCH, BATCH));
    }

    #[test]
    fn receiver_counts_actual_batches_and_rejects_duplicate_spans() {
        let stats = Arc::new(Mutex::new(Stats {
            seen: vec![false; BATCH],
            ..Default::default()
        }));
        let plan = schedule();
        let data = br#"{"resourceSpans":[{"scopeSpans":[{"spans":[{"traceId":"1"}]}]}]}"#;
        assert!(response("/v1/traces", "", data, &stats, plan).is_some());
        assert!(response("/v1/traces", "", data, &stats, plan).is_none());
        let s = stats.lock().unwrap();
        assert_eq!(s.done, 1);
        assert_eq!(s.signal_batches, [0, 0, 2]);
    }
}
