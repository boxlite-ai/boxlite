//! Transport only. Real cp-rpc pools, sockets, prost and tarpc. No admission, SQLite or VM.
use cp_contracts::rpc::{Event, Item, Method, Reply, ReservationRef, RunnerResult};
use cp_rpc::{Config, Pool, Server};
use prost::Message;
use serde_json::json;
use std::{
    io,
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{Mutex, mpsc},
    task::JoinSet,
};

const TOTAL: usize = 1_000_000;
const BATCH: usize = 32;
const WINDOW: Duration = Duration::from_secs(60);
const MAX_BATCHES: usize = 128;
const HOSTS: usize = 4;
const POOLS: usize = 10;

fn id(n: usize) -> String {
    format!("00000000-0000-4000-8000-{n:012x}")
}

fn order(n: usize, host: usize) -> Item {
    let amount = cp_contracts::samples::unit();
    Item {
        reservation: Some(ReservationRef {
            org_id: id(5_000_000 + n % 1000),
            operation_id: id(n),
            box_id: format!("{n:012x}"),
            attempt_no: 1,
            hold_id: id(TOTAL + n),
            region_id: "us-east5".into(),
            runner_id: id(6_000_000 + host),
            host_epoch: 1,
            ledger_epoch: 1,
            stream_epoch: 1,
            policy_version: 1,
            requested: Some(amount),
            startup_estimate: Some(amount),
        }),
        request_hash: format!("v2:{n:064x}"),
        control_rev: 1,
        required_caps: vec!["isolation".into(), "resource_limits".into()],
        traceparent: format!("00-{n:032x}-{n:016x}-01"),
        payload: br#"{"image":"alpine:3.20","cpus":1,"memory_mib":512,"disk_mib":1024,"labels":{"workload":"transport-probe"}}"#.to_vec(),
        ..Default::default()
    }
}

fn response(item: &Item, kind: &str) -> Event {
    let r = item.reservation.as_ref().unwrap();
    let started = kind == "STARTED";
    let proof = RunnerResult {
        result_id: if started {
            r.hold_id.clone()
        } else {
            r.operation_id.clone()
        },
        operation_id: r.operation_id.clone(),
        org_id: r.org_id.clone(),
        box_id: r.box_id.clone(),
        attempt_no: r.attempt_no,
        hold_id: r.hold_id.clone(),
        runner_id: r.runner_id.clone(),
        host_epoch: 1,
        kind: kind.into(),
        instance_id: started.then(|| r.hold_id.clone()),
        run_epoch: started.then_some(1),
        wire_version: 1,
        occurred_at_ms: 1_800_000_000_000,
        ..Default::default()
    };
    Event {
        org_id: r.org_id.clone(),
        operation_id: r.operation_id.clone(),
        attempt_no: 1,
        traceparent: item.traceparent.clone(),
        status: kind.into(),
        result_bytes: proof.encode_to_vec(),
        ..Default::default()
    }
}

#[derive(Default)]
struct Counters {
    accepted: AtomicUsize,
    submits: AtomicUsize,
    polls: AtomicUsize,
}

async fn serve(counters: Arc<Counters>) -> io::Result<Server> {
    Server::bind_with(([127, 0, 0, 1], 0).into(), Config::default(), move || {
        counters.accepted.fetch_add(1, Relaxed);
        let stats = counters.clone();
        let (tx, rx) = mpsc::channel::<Vec<Event>>(32);
        let rx = Arc::new(Mutex::new(rx));
        move |call| {
            let (tx, rx, stats) = (tx.clone(), rx.clone(), stats.clone());
            async move {
                let mut reply = Reply::default();
                match call.method() {
                    Method::Submit if call.items.len() == BATCH => {
                        stats.submits.fetch_add(1, Relaxed);
                        // Separate ACK and terminal event polls on the same session.
                        for kind in ["ACK", "STARTED"] {
                            let events = call.items.iter().map(|i| response(i, kind)).collect();
                            tx.send(events)
                                .await
                                .map_err(|_| io::ErrorKind::BrokenPipe)?;
                        }
                    }
                    Method::Events => {
                        stats.polls.fetch_add(1, Relaxed);
                        let mut queue = rx.lock().await;
                        if let Ok(Some(events)) =
                            tokio::time::timeout(Duration::from_secs(1), queue.recv()).await
                        {
                            reply.events = events;
                        }
                    }
                    _ => return Err(io::ErrorKind::InvalidInput.into()),
                }
                Ok(reply)
            }
        }
    })
    .await
}

async fn send(pool: &Pool, addr: SocketAddr, host: usize, batch: usize) -> io::Result<()> {
    let link = pool.connection(addr).await?;
    let first = batch * BATCH + 1;
    let items = (first..first + BATCH).map(|n| order(n, host)).collect();
    let rows = link.create(items, None).await?;
    if rows.len() != BATCH {
        return Err(io::ErrorKind::InvalidData.into());
    }
    for (i, row) in rows.iter().enumerate() {
        let expected = id(first + i);
        if row.len() != 2
            || row[0].status != "ACK"
            || row[1].status != "STARTED"
            || row
                .iter()
                .any(|event| event.operation_id != expected || event.result_bytes.is_empty())
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    Ok(())
}

#[derive(Default)]
struct Report {
    latencies: Vec<u64>,
    on_time: usize,
    rejected: usize,
    failed: usize,
}

type Completion = Result<(Instant, Instant, io::Result<()>), tokio::task::JoinError>;
impl Report {
    fn record(&mut self, outcome: Completion, end: Instant) {
        match outcome {
            Ok((due, finished, Ok(()))) => {
                self.latencies.push((finished - due).as_micros() as u64);
                if finished <= end {
                    self.on_time += BATCH;
                }
            }
            Ok((_, _, Err(e))) if e.kind() == io::ErrorKind::WouldBlock => self.rejected += BATCH,
            _ => self.failed += BATCH,
        }
    }
}

#[tokio::main]
async fn main() -> io::Result<()> {
    let stats = Arc::new(Counters::default());
    let mut servers = Vec::new();
    for _ in 0..HOSTS {
        servers.push(serve(stats.clone()).await?);
    }
    let mut pools = Vec::new();
    for _ in 0..POOLS {
        let pool = Arc::new(Pool::new(Config {
            connections: HOSTS,
            ..Default::default()
        })?);
        for server in &servers {
            pool.connection(server.addr()).await?;
        }
        pools.push(pool);
    }
    let mut report = Report::default();
    let mut jobs = JoinSet::new();
    let mut peak = 0;
    let start = Instant::now();
    let end = start + WINDOW;
    let spacing = WINDOW / ((TOTAL / BATCH) as u32);
    // Absolute deadlines on the main thread. Worker threads run the network tasks.
    for batch in 0..TOTAL / BATCH {
        let due = start + spacing * batch as u32;
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
        while let Some(done) = jobs.try_join_next() {
            report.record(done, end);
        }
        if jobs.len() >= MAX_BATCHES || Instant::now() >= end {
            report.rejected += BATCH;
            continue;
        }
        let host = batch % HOSTS;
        let addr = servers[host].addr();
        let pool = pools[(batch / HOSTS) % POOLS].clone();
        jobs.spawn(async move {
            let result = send(&pool, addr, host, batch).await;
            (due, Instant::now(), result)
        });
        peak = peak.max(jobs.len());
    }
    while let Some(done) = jobs.join_next().await {
        report.record(done, end);
    }
    let elapsed = start.elapsed();
    std::thread::sleep(WINDOW.saturating_sub(elapsed));
    report.latencies.sort_unstable();
    // Every successful item in a batch has the same client-visible return time.
    let percentile = |p: usize| {
        report
            .latencies
            .get((report.latencies.len() * p).div_ceil(100).saturating_sub(1))
            .copied()
    };
    let success = report.latencies.len() * BATCH;
    assert_eq!(success + report.rejected + report.failed, TOTAL);
    for pool in pools {
        pool.close().await;
    }
    for server in servers {
        server.shutdown().await?;
    }
    println!(
        "{}",
        json!({
            "scope": "loopback cp-rpc transport only, synthetic ACK and STARTED, no SQLite, no VM startup",
            "hosts": HOSTS,
            "pools": POOLS,
            "scheduled_items": TOTAL,
            "window_s": WINDOW.as_secs(),
            "batch_items": BATCH,
            "max_batches_in_flight": MAX_BATCHES,
            "peak_batches_in_flight": peak,
            "on_time_items": report.on_time,
            "window_target_met": report.on_time == TOTAL,
            "shortfall_items": TOTAL - report.on_time,
            "on_time_items_per_second": report.on_time as f64 / WINDOW.as_secs_f64(),
            "drained_after_window_items": success - report.on_time,
            "success_after_drain_items": success,
            "drain_ms": elapsed.saturating_sub(WINDOW).as_millis(),
            "rejected_items": report.rejected,
            "failed_items": report.failed,
            "accepted_tcp_connections": stats.accepted.load(Relaxed),
            "submit_calls": stats.submits.load(Relaxed),
            "event_polls": stats.polls.load(Relaxed),
            "successful_schedule_to_return_us": {"p50": percentile(50), "p95": percentile(95), "p99": percentile(99)}
        })
    );
    if report.on_time != TOTAL {
        return Err(io::Error::other(
            "not all RPC items completed in the window",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_frames_carry_the_original_binding() {
        let item = order(TOTAL, HOSTS - 1);
        let r = item.reservation.as_ref().unwrap();
        for kind in ["ACK", "STARTED"] {
            let event = response(&item, kind);
            let result = RunnerResult::decode(event.result_bytes.as_slice()).unwrap();
            assert_eq!(event.traceparent, item.traceparent);
            assert_eq!(result.operation_id, r.operation_id);
            assert_eq!(result.hold_id, r.hold_id);
            assert_eq!(result.runner_id, r.runner_id);
            assert_eq!(result.kind, kind);
            assert_eq!(result.instance_id.is_some(), kind == "STARTED");
        }
    }

    #[test]
    fn outcomes_count_each_item_in_the_batch() {
        let end = Instant::now();
        let due = end - Duration::from_millis(2);
        let mut report = Report::default();
        report.record(Ok((due, end, Ok(()))), end);
        report.record(Ok((due, end + Duration::from_millis(1), Ok(()))), end);
        for error in [io::ErrorKind::WouldBlock, io::ErrorKind::BrokenPipe] {
            report.record(Ok((due, end, Err(error.into()))), end);
        }
        assert_eq!(report.latencies, [2000, 3000]);
        assert_eq!(report.on_time, BATCH);
        assert_eq!(report.rejected, BATCH);
        assert_eq!(report.failed, BATCH);
    }
}
