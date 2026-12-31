use super::*;
use cp_contracts::redis::{Fields, Key};
use cp_runner::next::{HeartbeatSink, RedisHeartbeat, Stats};
use futures::future::BoxFuture;
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
};

// Stop only periodic snapshots. Native RPC, SQLite and capacity events keep
// running while the test supplies a physical sample at a chosen journal cut.
#[derive(Default)]
pub(super) struct PeriodicReports {
    paused: AtomicBool,
    sending: AtomicUsize,
}

impl PeriodicReports {
    pub(super) fn resume(&self) {
        self.paused.store(false, SeqCst);
    }

    pub(super) async fn pause(&self) {
        self.paused.store(true, SeqCst);
        while self.sending.load(SeqCst) != 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
}

// The Runner can drop the send future on timeout.
struct Sending<'a>(&'a AtomicUsize);

impl Drop for Sending<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, SeqCst);
    }
}

struct Heartbeats(RedisHeartbeat, Arc<PeriodicReports>);

impl HeartbeatSink for Heartbeats {
    fn send(&self, commands: Vec<redis::Cmd>) -> BoxFuture<'_, io::Result<()>> {
        // Count first so either pause sees this send or the send sees the pause.
        self.1.sending.fetch_add(1, SeqCst);
        let sending = Sending(&self.1.sending);
        if self.1.paused.load(SeqCst) {
            return Box::pin(async { Ok(()) });
        }
        Box::pin(async move {
            let _sending = sending;
            self.0.send(commands).await
        })
    }
}

pub(super) async fn controlled() -> Test<Rig> {
    controlled_with_capacity(Resources {
        cpu_milli: 6000,
        mem_mib: 8192,
        disk_bytes: 80 << 30,
    })
    .await
}

pub(super) async fn controlled_with_capacity(physical: Resources) -> Test<Rig> {
    let (rig, _) = paused_runner(physical, Uuid::new_v4().simple().to_string()).await?;
    Ok(rig)
}

pub(super) async fn paused_runner(
    physical: Resources,
    env: String,
) -> Test<(Rig, Arc<PeriodicReports>)> {
    let reports = Arc::new(PeriodicReports::default());
    let rig = Rig::with_sink(
        physical,
        Duration::from_secs(5),
        env,
        Uuid::new_v4().to_string(),
        |heartbeat| Arc::new(Heartbeats(heartbeat, reports.clone())),
    )
    .await?;
    tokio::time::timeout(Duration::from_secs(5), reports.pause()).await?;
    Ok((rig, reports))
}

pub(super) async fn publish(rig: &Rig, seq: u64, cut: Stats) -> Test {
    sample_with(rig, seq, cut, &[]).await
}

async fn sample_with(rig: &Rig, seq: u64, cut: Stats, changes: &[(&str, &str)]) -> Test {
    let now = chrono::Utc::now().timestamp_millis() as u64;
    let key = Key::Snapshot(&rig.inventory.runner.runner_id).name(&rig.cfg.environment)?;
    let mut sample = Fields::new();
    for (k, v) in [
        ("heartbeat_seq", seq),
        ("heartbeat_at_ms", now),
        ("heartbeat_valid_until_ms", now + 60_000),
        ("snapshot_seq", seq),
        ("snapshot_at_ms", now),
        ("snapshot_valid_until_ms", now + 60_000),
        ("ledger_epoch", rig.cfg.ledger_epoch),
        ("applied_control_rev", cut.control.control_version),
        ("sampled_through", cut.event_seq),
        ("event_seq", cut.event_seq),
        ("acked_seq", cut.acked_seq),
        (
            "physical_disk_bytes",
            rig.inventory.runner.physical.unwrap().disk_bytes,
        ),
        ("allocated_cpu_milli", cut.allocated.cpu_milli),
        ("allocated_mem_mib", cut.allocated.mem_mib),
        ("allocated_disk_bytes", cut.allocated.disk_bytes),
        ("usage_cpu_milli", 600),
        ("usage_mem_mib", 1229),
        ("usage_disk_bytes", 2 << 30),
        ("pending_start_cpu_milli", 0),
        ("pending_start_mem_mib", 0),
        ("pending_start_disk_bytes", 0),
        ("pending_write_bytes", 0),
        ("pending_exec_events", 0),
    ] {
        sample.insert(k.into(), v.to_string());
    }
    sample.insert("health".into(), "ready".into());
    sample.insert(
        "runner_process_id".into(),
        rig.runner.process_id().to_owned(),
    );
    for &(name, value) in changes {
        sample.insert(name.into(), value.into());
    }
    redis::cmd("HSET")
        .arg(key)
        .arg(&sample)
        .query_async::<()>(&mut rig.redis.clone())
        .await?;
    Ok(())
}

pub(super) async fn adopted(rig: &Rig, seq: u64) -> Test<Fields> {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let fields = rig.ledger().await?;
            if fields.get("applied_snapshot_seq") == Some(&seq.to_string()) {
                return Test::Ok(fields);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn lagging_sample_retires_only_covered_occupancy_and_never_moves_ack() -> Test {
    let rig = controlled().await?;
    let empty = rig.runner.progress();
    assert_eq!(rig.ledger().await?["sampled_through"], "0");
    publish(&rig, 100, empty).await?;
    let baseline = adopted(&rig, 100).await?;
    assert_eq!(baseline["held_estimate_cpu_milli"], "0");
    let create = |n| rig.post("").json(&json!({"image":"alpine","cpus":n}));
    let a = response(create(1), 201).await?;
    let one = rig.runner.progress();
    let b = response(create(2), 201).await?;
    let both = rig.runner.progress();
    assert_eq!(both.event_seq, 2);
    // A 201 can precede the capacity report. Establish the two-event prefix
    // before injecting a sample that covers only its first event.
    rig.wait_until(|| rig.runner.progress().acked_seq == 2)
        .await?;
    let before = rig.ledger().await?;
    assert_eq!(before["applied_through"], "2");
    assert_eq!(before["held_cpu_milli"], "0");
    assert_eq!(before["held_estimate_cpu_milli"], "3000");
    assert_eq!(before["held_estimate_mem_mib"], "2048");
    assert_eq!(before["held_estimate_disk_bytes"], "0");
    publish(&rig, 101, one).await?;
    let lagging = adopted(&rig, 101).await?;
    assert_eq!(lagging["sampled_through"], "1");
    assert_eq!(lagging["applied_through"], "2");
    assert_eq!(lagging["allocated_cpu_milli"], "3000");
    assert_eq!(lagging["held_estimate_cpu_milli"], "2000");
    assert_eq!(lagging["held_estimate_mem_mib"], "1024");
    let a = a["box_id"].as_str().unwrap();
    let b = b["box_id"].as_str().unwrap();
    response(rig.post(&format!("/{a}/stop")), 200).await?;
    assert_eq!(rig.ledger().await?["held_estimate_cpu_milli"], "2000");
    response(rig.post(&format!("/{b}/stop")), 200).await?;
    assert_eq!(rig.ledger().await?["held_estimate_cpu_milli"], "0");
    response(rig.post(&format!("/{a}/start")), 200).await?;
    assert_eq!(rig.ledger().await?["held_estimate_cpu_milli"], "1000");
    publish(&rig, 102, rig.runner.progress()).await?;
    let latest = adopted(&rig, 102).await?;
    assert_eq!(latest["sampled_through"], "5");
    assert_eq!(latest["applied_through"], "5");
    assert_eq!(latest["held_estimate_cpu_milli"], "0");
    assert_eq!(latest["allocated_cpu_milli"], "1000");
    assert!(
        rig.fields(Key::Uncovered(&rig.inventory.runner.runner_id))
            .await?
            .is_empty()
    );
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn a_sample_ahead_of_a_pending_create_cannot_discharge_the_hold() -> Test {
    let rig = controlled().await?;
    publish(&rig, 100, rig.runner.progress()).await?;
    adopted(&rig, 100).await?;
    rig.runtime.blocked.send_replace(true);
    let launch = tokio::spawn(response(rig.post("").json(&json!({"image":"alpine"})), 201));
    rig.wait_until(|| rig.runner.progress().event_seq == 1)
        .await?;
    let cut = rig.runner.progress();
    publish(&rig, 101, cut).await?;
    // A cold peer must complete its read of the new sample before ranking.
    let (api, http) = rig.peer(rig.cfg.clone()).await?;
    let oversized = rig
        .client
        .post(format!("http://{}/v1/boxes", http.addr()))
        .bearer_auth("owner")
        .json(&json!({"image":"alpine","cpus":10}));
    response(oversized, 503).await?;
    let before = rig.ledger().await?;
    assert_eq!(before["applied_through"], "0");
    assert_eq!(before["sampled_through"], "0");
    assert_eq!(before["held_cpu_milli"], "1000");
    assert_eq!(before["held_estimate_cpu_milli"], "1000");
    assert_eq!(before["applied_snapshot_seq"], "100");
    rig.runtime.blocked.send_replace(false);
    launch.await??;
    let after = adopted(&rig, 101).await?;
    assert_eq!(after["held_cpu_milli"], "0");
    assert_eq!(after["held_estimate_cpu_milli"], "0");
    assert_eq!(after["allocated_cpu_milli"], "1000");
    assert_eq!(after["sampled_through"], "1");
    assert_eq!(after["applied_through"], "1");
    http.shutdown().await?;
    api.shutdown().await;
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn invalid_evidence_cannot_change_the_accepted_sample_or_its_estimates() -> Test {
    let rig = controlled().await?;
    let empty = rig.runner.progress();
    publish(&rig, 100, empty).await?;
    adopted(&rig, 100).await?;
    response(rig.post("").json(&json!({"image":"alpine"})), 201).await?;
    let before = rig.ledger().await?;
    let occupied = rig.runner.progress();
    for (i, pair) in [
        ("applied_control_rev", "0"),
        ("ledger_epoch", "7"),
        ("snapshot_valid_until_ms", "1"),
        ("health", "unhealthy"),
        ("allocated_cpu_milli", "0"),
        ("usage_mem_mib", "invalid"),
        ("sampled_through", "2"),
        ("acked_seq", "2"),
        ("pending_start_disk_bytes", "1"),
        ("pending_exec_events", "invalid"),
        ("physical_disk_bytes", "0"),
    ]
    .into_iter()
    .enumerate()
    {
        sample_with(&rig, 101 + i as u64, occupied, &[pair]).await?;
        let (api, http) = rig.peer(rig.cfg.clone()).await?;
        let oversized = rig
            .client
            .post(format!("http://{}/v1/boxes", http.addr()))
            .bearer_auth("owner")
            .json(&json!({"image":"alpine","cpus":10}));
        response(oversized, 503).await?;
        assert_eq!(rig.ledger().await?, before, "accepted {pair:?}");
        http.shutdown().await?;
        api.shutdown().await;
    }
    publish(&rig, 120, occupied).await?;
    assert_eq!(adopted(&rig, 120).await?["held_estimate_cpu_milli"], "0");
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn restart_keeps_event_coverage_but_requires_a_sample_from_the_new_process() -> Test {
    let mut rig = controlled().await?;
    let first = response(rig.post("").json(&json!({"image":"alpine"})), 201).await?;
    let first_id = first["box_id"].as_str().unwrap();
    let covered = rig.runner.progress();
    publish(&rig, 100, covered).await?;
    adopted(&rig, 100).await?;
    response(rig.post("").json(&json!({"image":"alpine","cpus":2})), 201).await?;
    let old = rig.runner.process_id().to_owned();
    let server = rig.server.take().unwrap();
    let addr = server.addr();
    rig.wait_until(|| rig.runner.progress().pending_results == 0)
        .await?;
    server.shutdown().await?;
    assert!(rig.runner.shutdown().await);
    rig.restart().await?;
    rig.server = Some(rig.runner.listen(addr).await?);
    assert_ne!(old, rig.runner.process_id());
    let ledger = rig.ledger().await?;
    assert_eq!(ledger["runner_process_id"], rig.runner.process_id());
    assert_eq!(ledger["applied_through"], "2");
    assert_eq!(ledger["allocated_cpu_milli"], "3000");
    assert!(!ledger.contains_key("applied_snapshot_seq"));
    assert!(!ledger.contains_key("sampled_through"));
    assert!(!ledger.contains_key("held_estimate_cpu_milli"));
    assert_eq!(ledger["uncovered_count"], "1");
    sample_with(
        &rig,
        101,
        rig.runner.progress(),
        &[("runner_process_id", &old)],
    )
    .await?;
    let (api, http) = rig.peer(rig.cfg.clone()).await?;
    response(
        rig.client
            .post(format!("http://{}/v1/boxes", http.addr()))
            .bearer_auth("owner")
            .json(&json!({"image":"alpine"})),
        503,
    )
    .await?;
    assert_eq!(ledger, rig.ledger().await?);
    http.shutdown().await?;
    api.shutdown().await;

    // Sample numbering restarts, while the SQLite event stream continues.
    let current = rig.runner.progress();
    assert_eq!(current.event_seq, 2);
    publish(&rig, 1, current).await?;
    let renewed = adopted(&rig, 1).await?;
    assert_eq!(renewed["sampled_through"], "2");
    assert_eq!(renewed["held_estimate_cpu_milli"], "0");
    assert_eq!(renewed["uncovered_count"], "0");
    response(rig.post(&format!("/{first_id}/stop")), 200).await?;
    assert_eq!(rig.ledger().await?["held_estimate_cpu_milli"], "0");
    assert_eq!(rig.ledger().await?["allocated_cpu_milli"], "2000");
    publish(&rig, 2, rig.runner.progress()).await?;
    assert_eq!(adopted(&rig, 2).await?["held_estimate_cpu_milli"], "0");
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn a_live_disk_resize_updates_registration_without_changing_compute() -> Test {
    let rig = controlled().await?;
    let id = &rig.inventory.runner.runner_id;
    let reg = || rig.fields(Key::Registration(id));
    let before = reg().await?;
    let larger = (160_u64 << 30).to_string();
    sample_with(
        &rig,
        100,
        rig.runner.progress(),
        &[("physical_disk_bytes", &larger)],
    )
    .await?;
    adopted(&rig, 100).await?;
    let after = reg().await?;
    assert_eq!(after["physical_disk_bytes"], larger);
    let client = cp_rpc::DispatchClient::<cp_contracts::dispatch::ControlPlaneRequest>::new(
        rig.control.addr(),
        rig.cfg.rpc.clone(),
    )?;
    let retry = client
        .call(cp_contracts::dispatch::ControlPlaneRequest {
            msg: Some(
                cp_contracts::dispatch::control_plane_request::Msg::RegisterRunner(
                    rig.registration(),
                ),
            ),
        })
        .await?;
    assert!(matches!(
        retry.msg,
        Some(cp_contracts::dispatch::control_plane_response::Msg::RegisterRunner(_))
    ));
    assert_eq!(reg().await?["physical_disk_bytes"], larger);
    for key in [
        "runner_process_id",
        "physical_cpu_milli",
        "physical_mem_mib",
    ] {
        assert_eq!(after[key], before[key]);
    }
    assert_eq!(rig.ledger().await?["applied_through"], "0");
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn late_load_reading_uses_the_journal_position_for_allocated_compute() -> Test {
    let rig = controlled().await?;
    publish(&rig, 100, rig.runner.progress()).await?;
    adopted(&rig, 100).await?;
    response(rig.post("").json(&json!({"image":"alpine"})), 201).await?;
    let occupied = rig.runner.progress();
    // The load reading predates admission. The heartbeat already includes it.
    sample_with(
        &rig,
        101,
        occupied,
        &[("sampled_through", "0"), ("allocated_cpu_milli", "0")],
    )
    .await?;
    let (api, http) = rig.peer(rig.cfg.clone()).await?;
    response(
        rig.client
            .post(format!("http://{}/v1/boxes", http.addr()))
            .bearer_auth("owner")
            .json(&json!({"image":"alpine","cpus":10})),
        503,
    )
    .await?;
    assert_eq!(rig.ledger().await?["applied_snapshot_seq"], "100");
    sample_with(&rig, 102, occupied, &[("sampled_through", "0")]).await?;
    let ledger = adopted(&rig, 102).await?;
    assert_eq!(ledger["held_estimate_cpu_milli"], "1000");
    assert_eq!(ledger["allocated_cpu_milli"], "1000");
    http.shutdown().await?;
    api.shutdown().await;
    rig.shutdown().await
}
