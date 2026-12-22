//! Open-loop HTTP or SQLite Runner load. The window includes the optional drain
//! budget between CP_OFFER_MS and 60 seconds. Each process reports its own run.
use cp_api::{ApiError, Backend, Create, Exec, HttpServer, Identity, Limits};
use cp_common::{error::Kind, telemetry::Stage};
use cp_contracts::{rpc::*, samples};
use cp_http::Client;
use cp_rpc::{Config, Connection, Pool, Server};
use cp_runner::{Runner, Settings};
use prost::Message;
use serde_json::{Value, json};
use std::{
    error::Error as _,
    future::Future,
    io,
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};
use tokio::task::JoinSet;

const WINDOW: Duration = Duration::from_secs(60);
const LOCAL: ([u8; 4], u16) = ([127, 0, 0, 1], 0);
const HTTP_LIMIT: usize = 256;

type Probe<T> = Result<T, Box<dyn std::error::Error>>;
enum Outcome {
    Success,
    Rejected,
    Failed,
}

#[derive(Clone, Copy)]
enum Mode {
    Http,
    Runner,
}

#[derive(Clone, Copy)]
struct Plan {
    mode: Mode,
    total: usize,
    size: usize,
    offer: Duration,
}

fn setting(name: &str, default: &str) -> Probe<String> {
    match std::env::var(name) {
        Ok(value) => Ok(value),
        Err(std::env::VarError::NotPresent) => Ok(default.to_owned()),
        Err(error) => Err(error.into()),
    }
}

impl Plan {
    fn from_env() -> Probe<Self> {
        let (mode, key) = match std::env::args().nth(1).as_deref() {
            Some("http") => (Mode::Http, "CP_HTTP_ITEMS"),
            Some("runner") => (Mode::Runner, "CP_RUNNER_ITEMS"),
            _ => return Err("usage: edge_load http|runner".into()),
        };
        let offer = setting("CP_OFFER_MS", "60000")?;
        let items = setting(key, "1000000")?;
        Self::parse(mode, &items, &offer)
    }

    // Whole batches keep each successful item's weight identical in the latency sample.
    fn parse(mode: Mode, items: &str, offer: &str) -> Probe<Self> {
        let total = items.parse::<usize>()?;
        let size = match total {
            1_000_000 | 500_000 => 32,
            250_000 => 16,
            125_000 => 8,
            62_500 => 4,
            31_250 | 25_000 => 10,
            15_625 => 5,
            _ => {
                return Err(
                    "items must be 1000000, 500000, 250000, 125000, 62500, 31250, 25000 or 15625"
                        .into(),
                );
            }
        };
        let size = if matches!(mode, Mode::Http) { 1 } else { size };
        let offer = Duration::from_millis(offer.parse()?);
        if offer.is_zero() || offer > WINDOW {
            return Err("CP_OFFER_MS must be between 1 and 60000".into());
        }
        Ok(Self {
            mode,
            total,
            size,
            offer,
        })
    }
}

#[derive(Default)]
struct Counts {
    latency: Vec<u64>,
    on_time: usize,
    rejected: usize,
    failed: usize,
}

impl Counts {
    fn add(
        &mut self,
        result: Result<(Instant, Instant, Outcome), tokio::task::JoinError>,
        end: Instant,
        size: usize,
    ) {
        match result {
            Ok((due, done, Outcome::Success)) => {
                self.latency.push((done - due).as_micros() as u64);
                if done <= end {
                    self.on_time += size;
                }
            }
            Ok((_, _, Outcome::Rejected)) => self.rejected += size,
            _ => self.failed += size,
        }
    }
}

// The scheduler runs on the main thread. Tokio's worker threads drive both endpoints.
// No arrival waits for earlier responses. Backpressure is counted, not hidden.
async fn measure<F, Fut>(plan: Plan, limit: usize, submit: F) -> Value
where
    F: Fn(usize) -> Fut,
    Fut: Future<Output = Outcome> + Send + 'static,
{
    let Plan {
        total, size, offer, ..
    } = plan;
    let mut counts = Counts::default();
    let mut skipped = 0;
    let mut peak = 0;
    let mut jobs = JoinSet::new();
    let start = Instant::now();
    let end = start + WINDOW;
    // CP_OFFER_MS moves scheduled arrivals. The hard deadline remains 60 seconds.
    let mut last_submit = None;
    let step = offer / (total / size) as u32;
    for batch in 0..total / size {
        let due = start + step * batch as u32;
        let remaining = due.saturating_duration_since(Instant::now());
        if !remaining.is_zero() {
            std::thread::sleep(remaining);
        }
        while let Some(result) = jobs.try_join_next() {
            counts.add(result, end, size);
        }
        let now = Instant::now();
        if jobs.len() >= limit || now >= end {
            skipped += size;
            continue;
        }
        last_submit = Some(now.duration_since(start).as_micros());
        let request = submit(batch * size + 1);
        jobs.spawn(async move {
            let result = request.await;
            (due, Instant::now(), result)
        });
        peak = peak.max(jobs.len());
    }
    while let Some(result) = jobs.join_next().await {
        counts.add(result, end, size);
    }
    let elapsed = start.elapsed();
    std::thread::sleep(WINDOW.saturating_sub(elapsed));
    let mut report = counts.summary(plan, skipped, peak, limit, elapsed);
    report["last_submission_us"] = json!(last_submit);
    report
}

impl Counts {
    fn summary(
        mut self,
        plan: Plan,
        skipped: usize,
        peak: usize,
        limit: usize,
        elapsed: Duration,
    ) -> Value {
        self.latency.sort_unstable();
        let pct = |p: usize| {
            let rank = (self.latency.len() * p).div_ceil(100);
            self.latency.get(rank.saturating_sub(1)).copied()
        };
        let success = self.latency.len() * plan.size;
        assert_eq!(plan.total, success + skipped + self.failed + self.rejected);
        json!({
            "scheduled_items": plan.total,
            "window_s": WINDOW.as_secs(),
            "offer_ms": plan.offer.as_millis(),
            "batch_items": plan.size,
            "max_batches_in_flight": limit,
            "peak_batches_in_flight": peak,
            "submitted_items": plan.total - skipped,
            "not_submitted_items": skipped,
            "on_time_items": self.on_time,
            "window_target_met": self.on_time == plan.total,
            "shortfall_items": plan.total - self.on_time,
            "on_time_items_per_second": self.on_time as f64 / WINDOW.as_secs_f64(),
            "success_after_drain_items": success,
            "drained_after_window_items": success - self.on_time,
            "rejected_items": skipped + self.rejected,
            "rejected_after_submission_items": self.rejected,
            "failed_items": self.failed,
            "drain_ms": elapsed.saturating_sub(WINDOW).as_millis(),
            "successful_schedule_to_return_us": {"p50": pct(50), "p95": pct(95), "p99": pct(99)}
        })
    }
}

// A point-in-time Linux count of established sockets, not a cumulative accept count.
fn established(addr: SocketAddr) -> Option<usize> {
    let table = std::fs::read_to_string("/proc/net/tcp").ok()?;
    let local = format!("0100007F:{:04X}", addr.port());
    Some(
        table
            .lines()
            .filter(|line| {
                let mut columns = line.split_whitespace();
                columns.nth(1) == Some(local.as_str()) && columns.nth(1) == Some("01")
            })
            .count(),
    )
}

#[derive(Clone, Default)]
struct Echo(Arc<AtomicUsize>);

impl Backend for Echo {
    async fn authenticate(&self, token: String) -> Result<Identity, ApiError> {
        if token != "loopback-probe" {
            return Err(ApiError::new(401, "unauthorized"));
        }
        Ok(Identity {
            org_id: samples::ORG.into(),
            caller_id: "probe".into(),
        })
    }
    async fn create(&self, who: Identity, request: Create) -> Result<Value, ApiError> {
        if who.org_id != samples::ORG
            || request.operation_id.is_empty()
            || request.request_hash.is_empty()
            || request.body["image"] != "alpine"
        {
            return Err(ApiError::new(400, "unexpected_request"));
        }
        self.0.fetch_add(1, Relaxed);
        Ok(json!({
            "box_id": request.body["labels"]["probe"],
            "status": "running",
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
            "image": "alpine",
            "cpus": 1,
            "memory_mib": 512,
            "labels": request.body["labels"]
        }))
    }
    async fn exec(&self, _: Identity, _: String, _: Exec) -> Result<Value, ApiError> {
        Err(ApiError::new(404, "unsupported"))
    }
    async fn stop(&self, _: Identity, _: String) -> Result<Value, ApiError> {
        Err(ApiError::new(404, "unsupported"))
    }
}

async fn post(client: Client, n: usize) -> Outcome {
    let id = format!("{n:012x}");
    let payload = json!({"image":"alpine","cpus":1,"memory_mib":512,"labels":{"probe":id}});
    let response = client
        .send(
            reqwest::Method::POST,
            &["v1", "boxes"],
            &[],
            Some((payload.to_string().into(), "application/json")),
            Stage::Http,
        )
        .await;
    let response = match response {
        Ok(r) => r,
        Err(e)
            if e.kind() == Kind::Rejected
                || e.source()
                    .and_then(|s| s.downcast_ref::<reqwest::Error>())
                    .and_then(reqwest::Error::status)
                    == Some(reqwest::StatusCode::TOO_MANY_REQUESTS) =>
        {
            return Outcome::Rejected;
        }
        Err(_) => return Outcome::Failed,
    };
    if response.status() != 201
        || response
            .header("x-request-id")
            .and_then(|s| uuid::Uuid::parse_str(s).ok())
            .is_none()
    {
        return Outcome::Failed;
    }
    match response.json::<Value>().await {
        Ok(v)
            if v["box_id"] == id
                && v["labels"]["probe"] == id
                && v["status"] == "running"
                && v["image"] == "alpine"
                && v["cpus"] == 1
                && v["memory_mib"] == 512 =>
        {
            Outcome::Success
        }
        _ => Outcome::Failed,
    }
}

async fn http(plan: Plan) -> Probe<Value> {
    let backend = Echo::default();
    let server = HttpServer::bind(LOCAL.into(), Limits::default(), backend.clone()).await?;
    let client = Client::authenticated(
        &format!("http://{}", server.addr()),
        cp_http::Config {
            max_in_flight: HTTP_LIMIT,
            request: Duration::from_secs(5),
            ..Default::default()
        },
        Arc::new(|| Ok("loopback-probe".into())),
    )?;
    let mut report = measure(plan, HTTP_LIMIT, |n| post(client.clone(), n)).await;
    report["scope"] = json!(
        "cp_http to cp_api HTTP/1.1 loopback, synthetic auth and in-memory create, no PG, cache or Runner"
    );
    report["backend_creates"] = json!(backend.0.load(Relaxed));
    report["established_http_sockets_after_drain"] = json!(established(server.addr()));
    client.close().await?;
    drop(client);
    server.shutdown().await?;
    Ok(report)
}

fn order(n: usize) -> Item {
    let unit = samples::unit();
    Item {
        reservation: Some(ReservationRef {
            org_id: samples::ORG.into(),
            operation_id: format!("00000000-0000-4000-8000-{n:012x}"),
            box_id: format!("{n:012x}"),
            hold_id: format!("00000001-0000-4000-8000-{n:012x}"),
            runner_id: samples::RUNNER.into(),
            region_id: "us-east5".into(),
            attempt_no: 1,
            host_epoch: 1,
            ledger_epoch: 1,
            stream_epoch: 1,
            policy_version: 1,
            requested: Some(unit),
            startup_estimate: Some(unit),
        }),
        request_hash: format!("v2:{n:064x}"),
        control_rev: 1,
        required_caps: vec!["isolation".into()],
        traceparent: format!("00-{n:032x}-{n:016x}-01"),
        payload: br#"{"image":"alpine","cpus":1,"memory_mib":512}"#.to_vec(),
        ..Default::default()
    }
}

async fn create(link: Arc<Connection>, first: usize, size: usize) -> Outcome {
    let items = (first..first + size).map(order).collect();
    let rows = match link.create(items, None).await {
        Ok(rows) if rows.len() == size => rows,
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Outcome::Rejected,
        _ => return Outcome::Failed,
    };
    for (i, row) in rows.iter().enumerate() {
        if row.len() != 2 {
            return Outcome::Failed;
        }
        let expected = format!("{:012x}", first + i);
        for (event, kind) in row.iter().zip(["ACK", "STARTED"]) {
            let Ok(proof) = RunnerResult::decode(event.result_bytes.as_slice()) else {
                return Outcome::Failed;
            };
            if event.status != kind
                || proof.kind != kind
                || proof.box_id != expected
                || proof.operation_id != event.operation_id
                || proof.attempt_no != 1
                || proof.runner_id != samples::RUNNER
            {
                return Outcome::Failed;
            }
        }
    }
    Outcome::Success
}

#[derive(Default)]
struct Receipt {
    through: u64,
    batches: u64,
    largest: usize,
}

impl Receipt {
    fn confirm(&mut self, call: Call) -> io::Result<Reply> {
        if call.method() != Method::ReportCapacity {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let b = call.capacity_batch.ok_or(io::ErrorKind::InvalidInput)?;
        if b.runner_id != samples::RUNNER
            || (b.host_epoch, b.ledger_epoch, b.stream_epoch) != (1, 1, 1)
            || b.events.is_empty()
            || b.events.len() > 512
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut next = self.through;
        for e in &b.events {
            if e.event_seq == 0
                || e.event_seq > next + 1
                || e.kind != CapacityKind::Accept as i32
                || e.resources != Some(samples::unit())
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
            next = next.max(e.event_seq);
        }
        self.through = next;
        self.batches += 1;
        self.largest = self.largest.max(b.events.len());
        Ok(Reply {
            capacity_ack: Some(CapacityAck {
                runner_id: b.runner_id,
                host_epoch: 1,
                ledger_epoch: 1,
                stream_epoch: 1,
                applied_through: next,
            }),
            ..Default::default()
        })
    }
}

fn runner_limit(value: &str, batch: usize) -> Probe<usize> {
    let limit = value.parse::<usize>()?;
    if !(1..=512 / batch).contains(&limit) {
        return Err("CP_RUNNER_INFLIGHT must allow 1 to 512 pending starts".into());
    }
    Ok(limit)
}

async fn runner(plan: Plan) -> Probe<Value> {
    let limit = runner_limit(&setting("CP_RUNNER_INFLIGHT", "8")?, plan.size)?;
    let receipt = Arc::new(Mutex::new(Receipt::default()));
    let seen = receipt.clone();
    let receiver = Server::bind(LOCAL.into(), Config::default(), move |call| {
        let seen = seen.clone();
        async move { seen.lock().unwrap().confirm(call) }
    })
    .await?;
    let home = tempfile::tempdir()?;
    let file = home.path().join("runner.db");
    let runner = Runner::open(
        &file,
        Settings {
            runner_id: samples::RUNNER.into(),
            startup: Duration::ZERO,
            report_to: Some(receiver.addr()),
            parallel_starts: 512,
            ..Default::default()
        },
    )
    .await?;
    let server = runner.serve(LOCAL.into()).await?;
    let pool = Pool::new(Config {
        connections: 2,
        result_timeout: Duration::from_secs(8),
        ..Default::default()
    })?;
    let link = pool.connection(server.addr()).await?;
    let mut report = measure(plan, limit, |first| create(link.clone(), first, plan.size)).await;
    report["established_runner_sockets_after_drain"] = json!(established(server.addr()));
    let tail = Instant::now();
    server.shutdown().await?;
    runner.shutdown().await;
    let before = runner.progress().await?;
    let drain = tokio::time::timeout(Duration::from_secs(5), async {
        while runner.report_capacity(&pool, receiver.addr()).await? {}
        Ok::<(), io::Error>(())
    })
    .await;
    let progress = runner.progress().await?;
    pool.close().await;
    receiver.shutdown().await?;
    drop(runner);
    let check = Runner::open(
        &file,
        Settings {
            runner_id: samples::RUNNER.into(),
            ..Default::default()
        },
    )
    .await?;
    let persisted = check.progress().await?;
    check.shutdown().await;
    report["scope"] = json!(
        "one real cp_runner SQLite WAL FULL over tarpc, simulated zero-delay start, in-memory capacity receiver, no VM or Valkey"
    );
    report["post_load_shutdown_ack_reopen_ms"] = json!(tail.elapsed().as_millis());
    report["sqlite_file_bytes"] = json!(std::fs::metadata(&file)?.len());
    report["capacity"] = {
        let r = receipt.lock().unwrap();
        json!({
            "accepted_events": progress.event_seq,
            "acked_before_final_flush": before.acked_seq,
            "acked_after_final_flush": progress.acked_seq,
            "receiver_through": r.through,
            "batches": r.batches,
            "largest_batch": r.largest,
            "manual_flush_ok": matches!(drain, Ok(Ok(()))),
            "reopen_matches": persisted.event_seq == progress.event_seq
                && persisted.acked_seq == progress.acked_seq
                && persisted.allocated == progress.allocated,
            "all_confirmed": progress.acked_seq == progress.event_seq && r.through == progress.event_seq,
            "accepted_matches_success": Some(progress.event_seq) == report["success_after_drain_items"].as_u64()
        })
    };
    drop(check);
    home.close()?;
    Ok(report)
}

#[tokio::main]
async fn main() -> Probe<()> {
    let plan = Plan::from_env()?;
    let report = match plan.mode {
        Mode::Http => http(plan).await?,
        Mode::Runner => runner(plan).await?,
    };
    let capacity_ok = match plan.mode {
        Mode::Http => report["backend_creates"] == plan.total,
        Mode::Runner => {
            let c = &report["capacity"];
            [
                "manual_flush_ok",
                "all_confirmed",
                "accepted_matches_success",
                "reopen_matches",
            ]
            .iter()
            .all(|key| c[*key] == true)
        }
    };
    println!("{report}");
    if report["window_target_met"] != true || !capacity_ok {
        return Err("missed the completion or reconciliation target".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runner_bounds_outstanding_starts_by_batch_size() {
        assert_eq!(runner_limit("32", 10).unwrap(), 32);
        assert_eq!(runner_limit("16", 32).unwrap(), 16);
        assert!(runner_limit("17", 32).is_err());
        assert!(runner_limit("0", 10).is_err());
    }

    #[test]
    fn each_process_offers_whole_batches_inside_the_window() {
        for (total, size) in [
            (1_000_000, 32),
            (500_000, 32),
            (250_000, 16),
            (125_000, 8),
            (62_500, 4),
            (31_250, 10),
            (25_000, 10),
            (15_625, 5),
        ] {
            let items = total.to_string();
            let plan = Plan::parse(Mode::Runner, &items, "59000").unwrap();
            assert_eq!(plan.size, size);
            assert_eq!(plan.total % plan.size, 0);
            assert_eq!(WINDOW - plan.offer, Duration::from_secs(1));
            let plan = Plan::parse(Mode::Http, &items, "60000").unwrap();
            assert_eq!(plan.total, total);
            assert_eq!(plan.size, 1);
            assert_eq!(plan.offer, WINDOW);
        }
        for (items, offer) in [
            ("0", "59000"),
            ("99999", "59000"),
            ("250000", "0"),
            ("250000", "60001"),
            ("bad", "x"),
        ] {
            assert!(Plan::parse(Mode::Runner, items, offer).is_err());
        }
    }

    #[test]
    fn late_success_and_backpressure_remain_visible() {
        let plan = Plan::parse(Mode::Runner, "62500", "59000").unwrap();
        let end = Instant::now();
        let mut counts = Counts::default();
        let due = end - Duration::from_millis(1);
        for (at, outcome) in [
            (end, Outcome::Success),
            (end + Duration::from_millis(1), Outcome::Success),
            (end, Outcome::Rejected),
            (end, Outcome::Failed),
        ] {
            counts.add(Ok((due, at, outcome)), end, plan.size);
        }
        let report = counts.summary(
            plan,
            plan.total - 16,
            4,
            8,
            WINDOW + Duration::from_millis(1),
        );
        assert_eq!(report["window_target_met"], false);
        assert_eq!(report["shortfall_items"], plan.total - 4);
        assert_eq!(report["on_time_items"], 4);
        assert_eq!(report["drained_after_window_items"], 4);
        assert_eq!(report["rejected_items"], plan.total - 12);
        assert_eq!(report["failed_items"], 4);
        assert_eq!(report["successful_schedule_to_return_us"]["p95"], 2000);
    }

    #[test]
    fn capacity_receiver_fences_gaps_and_idempotent_replays() {
        let call = |seq| Call {
            method: Method::ReportCapacity as i32,
            capacity_batch: Some(CapacityBatch {
                runner_id: samples::RUNNER.into(),
                host_epoch: 1,
                ledger_epoch: 1,
                stream_epoch: 1,
                events: vec![CapacityEvent {
                    event_seq: seq,
                    kind: CapacityKind::Accept as i32,
                    resources: Some(samples::unit()),
                    ..Default::default()
                }],
            }),
            ..Default::default()
        };
        let mut receipt = Receipt::default();
        assert!(receipt.confirm(call(2)).is_err());
        for seq in [1, 1, 2] {
            let ack = receipt.confirm(call(seq)).unwrap().capacity_ack.unwrap();
            assert_eq!(ack.applied_through, seq);
        }
        assert!(receipt.confirm(call(4)).is_err());
        assert_eq!(receipt.through, 2);
    }
}
