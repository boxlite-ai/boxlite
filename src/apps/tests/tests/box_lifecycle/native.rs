use super::*;
use cp_autoscaler::{Demand, Sample, assess, valkey_source::Source};
use cp_contracts::{
    dispatch::{
        CapacityPosition, PollRunnerRequest, RunnerRequest, SubmitRequest,
        runner_request::Msg as Request, runner_response::Msg as Reply,
    },
    redis::Key,
    scheduling::operation_id,
};

fn now() -> u64 {
    chrono::Utc::now().timestamp_millis() as u64
}

// Read the directory and all three hashes through the Autoscaler's production
// source. The test supplies the pod directory from the actual API operation.
async fn observe(rig: &Rig, pod: &str, ready: impl Fn(&Sample) -> bool) -> Test<Sample> {
    let source = Source {
        cache: &rig.cache,
        env: &rig.cfg.environment,
        region: &rig.cfg.region,
        project: &rig.inventory.verified.project_id,
    };
    let pods = [pod.to_owned()];
    let slices: Vec<_> = (0..16).map(|i| format!("{i:x}")).collect();
    tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            let mut reading = source.sample(&pods, &slices, now()).await?;
            assert_eq!(reading.samples.len(), 1);
            let sample = reading.samples.pop().unwrap();
            if ready(&sample) {
                return Test::Ok(sample);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn native_pending_start_and_old_acks_do_not_discharge_a_live_hold() -> Test {
    let rig = Rig::start(
        Resources {
            cpu_milli: 4000,
            mem_mib: 8192,
            disk_bytes: 8 << 30,
        },
        Duration::from_secs(10),
    )
    .await?;
    rig.runtime.blocked.send_replace(true);
    let key = Uuid::new_v4().to_string();
    let launch = tokio::spawn(response(
        rig.post("")
            .header("Idempotency-Key", &key)
            .json(&json!({"image":"alpine","cpus":1,"memory_mib":1024})),
        201,
    ));
    rig.wait_until(|| rig.runner.progress().event_seq == 1)
        .await?;
    let id = operation_id(&rig.inventory.org, "owner", Some(&key))?;
    let op = rig.fields(Key::Operation(&id[..1], &id)).await?;
    let pod = op["pod"].clone();
    let pending = observe(&rig, &pod, |(_, s, _)| s.sampled_through == 1).await?;
    let (info, sample, ledger) = &pending;
    assert_eq!(sample.pending_start.cpu_milli, 1000);
    assert_eq!(sample.pending_start.memory_mib, 1024);
    assert_eq!(sample.pending_start.disk_bytes, 0);
    assert_eq!(ledger.applied_through, 0);
    assert_eq!(ledger.sampled_through, 0);
    assert_eq!(ledger.held, sample.pending_start);
    assert_eq!(ledger.held_estimate, ledger.held);
    assert!(!info.can_create(sample, ledger, now()));
    let demand = Demand {
        count: 1,
        resources: info.physical,
    };
    assert!(
        !assess(
            now(),
            &rig.cfg.region,
            std::slice::from_ref(&pending),
            &demand,
            info.physical
        )
        .unwrap()
        .complete
    );
    response(rig.post("").json(&json!({"image":"alpine"})), 503).await?;

    let client = cp_rpc::DispatchClient::<RunnerRequest>::new(
        rig.server.as_ref().unwrap().addr(),
        rig.cfg.rpc.clone(),
    )?;
    let old = Some(CapacityPosition {
        stream_epoch: ledger.stream_epoch,
        ledger_epoch: 8,
        acked_seq: 1,
    });
    assert_eq!(ledger.ledger_epoch, 12);
    let process = rig.runner.process_id().to_owned();
    for msg in [
        Request::Submit(SubmitRequest {
            target_runner_process_id: process.clone(),
            position: old,
            ..Default::default()
        }),
        Request::PollRunner(PollRunnerRequest {
            runner_process_id: process.clone(),
            ledger_epoch: ledger.ledger_epoch,
            position: old,
            ..Default::default()
        }),
    ] {
        let reply = client.call(RunnerRequest { msg: Some(msg) }).await?;
        assert!(matches!(
            reply.msg,
            Some(Reply::Submit(_) | Reply::PollRunner(_))
        ));
        assert_eq!(rig.runner.progress().acked_seq, 0);
        assert_eq!(
            rig.sqlite()?
                .query_row("SELECT seq FROM capacity_event", [], |r| r.get::<_, u64>(0))?,
            1
        );
    }
    rig.runtime.blocked.send_replace(false);
    launch.await??;
    let settled = observe(&rig, &pod, |(i, s, l)| {
        s.acked_seq == 1 && s.pending_start.cpu_milli == 0 && i.can_create(s, l, now())
    })
    .await?;
    let (info, sample, ledger) = &settled;
    assert_eq!(sample.sampled_through, 1);
    assert_eq!(ledger.applied_through, 1);
    assert_eq!(ledger.allocated.cpu_milli, 1000);
    assert_eq!(ledger.allocated.disk_bytes, 0);
    assert_eq!(ledger.held_estimate, Default::default());
    let capacity = assess(
        now(),
        &rig.cfg.region,
        std::slice::from_ref(&settled),
        &demand,
        info.physical,
    )
    .unwrap();
    assert!(capacity.complete);
    assert_eq!(capacity.deficit, sample.usage);
    assert_eq!(
        rig.sqlite()?
            .query_row("SELECT count(*) FROM capacity_event", [], |r| r
                .get::<_, u64>(0))?,
        0
    );
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn retirement_needs_a_later_control_ack_and_two_empty_inventories() -> Test {
    let rig = Rig::start(
        Resources {
            cpu_milli: 4000,
            mem_mib: 8192,
            disk_bytes: 8 << 30,
        },
        Duration::from_secs(6),
    )
    .await?;
    let key = Uuid::new_v4().to_string();
    let created = response(
        rig.post("")
            .header("Idempotency-Key", &key)
            .json(&json!({"image":"alpine"})),
        201,
    )
    .await?;
    let id = operation_id(&rig.inventory.org, "owner", Some(&key))?;
    let pod = rig.fields(Key::Operation(&id[..1], &id)).await?["pod"].clone();
    let mut stop = cp_api::DrainChange {
        runner_id: rig.inventory.runner.runner_id.clone(),
        runner_process_id: rig.runner.process_id().into(),
        control_rev: 1,
        plan_id: "unsettled".into(),
        draining: true,
    };
    assert!(rig.api.retire_runner(&stop).await.is_err());
    stop.control_rev = rig.api.set_draining(&stop).await?;
    let id = created["box_id"].as_str().unwrap();
    response(rig.post(&format!("/{id}/stop")), 200).await?;
    let (_, s, l) = observe(&rig, &pod, |(i, s, l)| {
        i.drain_confirmed(s, now()) && i.sample_matches(s, l, now()) && s.sampled_through == 2
    })
    .await?;
    assert_eq!(s.applied_control_rev, Some(2));
    assert!(s.allocated.disk_bytes > 0);
    assert_eq!(l.allocated.disk_bytes, 0);
    assert!(rig.api.retire_runner(&stop).await.is_err());
    response(
        rig.client
            .delete(format!("{}/{id}?force=true", rig.url()))
            .bearer_auth("owner"),
        204,
    )
    .await?;
    observe(&rig, &pod, |(i, s, l)| {
        s.event_seq == 3 && i.drained_sample(s, l, now())
    })
    .await?;
    // An empty host still needs evidence that usage was persisted.
    assert_eq!(
        rig.api.retire_runner(&stop).await.unwrap_err().code,
        "runner_not_drained"
    );
    let mut other = stop.clone();
    other.plan_id = "scale-in".into();
    assert_eq!(
        rig.api.retire_runner(&other).await.unwrap_err().code,
        "runner_control_changed"
    );
    stop.draining = false;
    other.control_rev = rig.api.set_draining(&stop).await?;
    observe(&rig, &pod, |(i, s, l)| {
        i.control_rev == 3 && i.can_create(s, l, now())
    })
    .await?;
    other.control_rev = rig.api.set_draining(&other).await?;
    observe(&rig, &pod, |(i, s, l)| {
        i.control_rev == 4 && i.drained_sample(s, l, now())
    })
    .await?;
    assert!(rig.api.retire_runner(&other).await?.is_none());
    assert_eq!(rig.runner.progress().control.control_version, 5);
    assert!(rig.runner.progress().control.retiring);
    observe(&rig, &pod, |(i, s, l)| {
        s.retired && s.retiring && i.drained_sample(s, l, now())
    })
    .await?;
    let (peer, http) = rig.peer(rig.cfg.clone()).await?;
    let receipt = peer
        .retire_runner(&other)
        .await?
        .expect("current retired sample");
    assert_eq!(receipt.control_rev, 5);
    assert_eq!(receipt.plan_id, other.plan_id);
    assert_eq!(receipt.runner_process_id, rig.runner.process_id());
    assert_eq!(receipt.event_seq, 3);
    assert_eq!(receipt.ledger_epoch, rig.cfg.ledger_epoch);
    assert_eq!(receipt.stream_epoch, rig.runner.progress().stream_epoch);
    other.draining = false;
    other.control_rev = 5;
    assert!(peer.set_draining(&other).await.is_err());
    response(rig.post("").json(&json!({"image":"alpine"})), 503).await?;
    http.shutdown().await?;
    peer.shutdown().await;
    rig.shutdown().await
}
