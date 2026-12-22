//! Open-loop tarpc creates against a durable SQLite Runner with simulated starts.
#[path = "support/create_load.rs"]
pub mod create_load;
use cp_contracts::{rpc::*, samples};
use cp_rpc::{Config, Connection, Pool, Server};
use cp_runner::{Runner, Settings};
use create_load::setting;
use create_load::{LOCAL, Mode, Outcome, Plan, Probe, established, measure};
use prost::Message;
use serde_json::{Value, json};
use std::{
    io,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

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
    let plan = Plan::from_env(Mode::Runner)?;
    let report = runner(plan).await?;
    let c = &report["capacity"];
    let capacity_ok = [
        "manual_flush_ok",
        "all_confirmed",
        "accepted_matches_success",
        "reopen_matches",
    ]
    .iter()
    .all(|key| c[*key] == true);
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
