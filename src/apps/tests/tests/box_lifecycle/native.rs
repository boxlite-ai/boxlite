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

fn source(rig: &Rig) -> Source<'_> {
    Source {
        cache: &rig.cache,
        env: &rig.cfg.environment,
        region: &rig.cfg.region,
        project: &rig.inventory.verified.project_id,
    }
}

fn queue_slices() -> Vec<String> {
    (0..16).map(|i| format!("{i:x}")).collect()
}

// Read the three production hashes using the same Pod UID as the API.
async fn observe(rig: &Rig, ready: impl Fn(&Sample) -> bool) -> Test<Sample> {
    let source = source(rig);
    let pods = [rig.pod_uid.to_string()];
    let slices = queue_slices();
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
    let pending = observe(&rig, |(_, s, _)| s.sampled_through == 1).await?;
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
    let settled = observe(&rig, |(i, s, l)| {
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
    let (_, s, l) = observe(&rig, |(i, s, l)| {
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
    observe(&rig, |(i, s, l)| {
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
    observe(&rig, |(i, s, l)| {
        i.control_rev == 3 && i.can_create(s, l, now())
    })
    .await?;
    other.control_rev = rig.api.set_draining(&other).await?;
    observe(&rig, |(i, s, l)| {
        i.control_rev == 4 && i.drained_sample(s, l, now())
    })
    .await?;
    assert!(rig.api.retire_runner(&other).await?.is_none());
    assert_eq!(rig.runner.progress().control.control_version, 5);
    assert!(rig.runner.progress().control.retiring);
    observe(&rig, |(i, s, l)| {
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn autoscaler_counts_a_live_api_waiter_once_and_observes_its_departure() -> Test {
    use cp_autoscaler::effective;
    use cp_contracts::{redis::HashRecord, scheduling::CreateOperation};
    use redis::AsyncCommands;

    let rig = Rig::start(
        Resources {
            cpu_milli: 1500,
            mem_mib: 1536,
            disk_bytes: 8 << 30,
        },
        Duration::from_secs(12),
    )
    .await?;
    assert!(
        cp_api::Boxes::new(
            rig.cfg.clone(),
            Uuid::nil(),
            rig.db.clone(),
            rig.cache.clone(),
            rig.inventory.clone(),
        )
        .is_err()
    );
    let spec = json!({"image":"alpine","cpus":1,"memory_mib":1024,"disk_size_gb":10});
    let first = response(rig.post("").json(&spec), 201).await?;
    let org = &rig.inventory.org;
    let key = Uuid::new_v4().to_string();
    let id = operation_id(org, "owner", Some(&key))?;
    let slice = &id[..1];
    let limit = queue::grant(&rig, slice, 0).await?;
    let request = || rig.post("").header("Idempotency-Key", &key).json(&spec);
    let waiting = tokio::spawn(response(request(), 201));
    let mut db = rig.redis.clone();
    wait_for_queued(&rig, &limit).await?;
    response(request(), 409).await?;
    let record = rig.fields(Key::Operation(slice, &id)).await?;
    let pods = [rig.pod_uid.to_string()];
    assert_eq!(record["pod"], pods[0]);
    let slices = queue_slices();
    let source = source(&rig);
    // Only the external entitlement and slice grant are supplied by this test.
    assert!(source.sample(&pods, &slices, now()).await.is_err());
    let quota = grant_one_remaining_box(&rig, slice).await?;
    let at = now();
    let reading = source
        .sample(&pods, &slices, at)
        .await
        .expect("decode the API queue");
    assert_eq!(reading.waiting.len(), 1);
    let item = &reading.waiting[0];
    assert_eq!(item.operation.operation_id, id);
    assert_eq!(item.operation.required_caps, ["image"]);
    assert_eq!(item.operation.op_rev.to_string(), record["rev"]);
    let demand = |at, r: &cp_autoscaler::valkey_source::Reading| {
        effective(at, &rig.cfg.region, &r.waiting, &r.grants).expect("consistent queue")
    };
    let live = demand(at, &reading);
    assert_eq!(live.count, 1);
    assert_eq!(live.resources.cpu_milli, 1000);
    assert_eq!(live.resources.memory_mib, 1024);
    assert_eq!(live.resources.disk_bytes, 10 << 30);
    assert_eq!(demand(item.deadline_ms, &reading).count, 0);
    // A stale index on a replacement Pod cannot turn one request into two.
    let replacement = Uuid::new_v4().to_string();
    let extra = Key::Queue(slice, &replacement).name(&rig.cfg.environment)?;
    db.zadd::<_, _, _, ()>(&extra, &id, item.deadline_ms)
        .await?;
    let stale = source
        .sample(std::slice::from_ref(&replacement), &slices, now())
        .await?;
    assert!(effective(now(), &rig.cfg.region, &stale.waiting, &stale.grants).is_none());
    assert!(
        source
            .sample(&[pods[0].clone(), replacement], &slices, now())
            .await
            .is_err()
    );
    db.zrem::<_, _, ()>(&extra, &id).await?;

    db.hset::<_, _, _, ()>(&quota, "used", 2).await?;
    assert_eq!(
        demand(now(), &source.sample(&pods, &slices, now()).await?).count,
        0
    );
    db.hset::<_, _, _, ()>(&quota, "used", 1).await?;
    let box_id = first["box_id"].as_str().unwrap();
    response(rig.post(&format!("/{box_id}/stop")), 200).await?;
    waiting.await??;
    assert!(
        source
            .sample(&pods, &slices, now())
            .await?
            .waiting
            .is_empty()
    );
    let after = rig.fields(Key::Operation(slice, &id)).await?;
    let op = CreateOperation::read(&after)?;
    assert_ne!(op.phase, "queued");
    assert!(op.pod_uid.is_none() && op.enqueued_ms.is_none() && op.deadline_ms.is_none());
    assert_eq!(op.op_rev.to_string(), after["rev"]);
    assert_eq!(db.hget::<_, _, u64>(&limit, "queued_count").await?, 0);
    rig.shutdown().await
}

async fn wait_for_queued(rig: &Rig, limit: &str) -> Test {
    use redis::AsyncCommands;

    let mut db = rig.redis.clone();
    tokio::time::timeout(Duration::from_secs(3), async {
        while db.hget::<_, _, u64>(limit, "queued_count").await? == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Test::Ok(())
    })
    .await?
}

async fn grant_one_remaining_box(rig: &Rig, slice: &str) -> Test<String> {
    use redis::AsyncCommands;

    let org = &rig.inventory.org;
    let mut db = rig.redis.clone();
    let entitlements = Key::Entitlements(org).name(&rig.cfg.environment)?;
    let quota = Key::Quota(slice, org).name(&rig.cfg.environment)?;
    db.hset_multiple::<_, _, _, ()>(
        &entitlements,
        &[
            ("quota_version", 9),
            ("unlimited", 0),
            ("org_limit", 2),
            ("expires_at_ms", now() + 30_000),
        ],
    )
    .await?;
    db.hset_multiple::<_, _, _, ()>(
        &quota,
        &[
            ("quota_version", 9),
            ("granted", 2),
            ("held", 0),
            ("used", 1),
        ],
    )
    .await?;
    Ok(quota)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn autoscaler_counts_a_requeued_create_after_a_lost_reservation() -> Test {
    use cp_autoscaler::effective;
    use redis::AsyncCommands;
    use tokio::{net::TcpListener, sync::oneshot};

    let rig = Rig::start(
        Resources {
            cpu_milli: 1500,
            mem_mib: 1536,
            disk_bytes: 8 << 30,
        },
        Duration::from_secs(12),
    )
    .await?;
    let key = Uuid::new_v4().to_string();
    let id = operation_id(&rig.inventory.org, "owner", Some(&key))?;
    let slice = &id[..1];
    let limit = queue::grant(&rig, slice, 0).await?;
    grant_one_remaining_box(&rig, slice).await?;
    let listener = TcpListener::bind(support::LOCAL).await?;
    let proxy = format!("redis://{}", listener.local_addr()?);
    let (ranked, selected) = oneshot::channel();
    let (resume, paused) = oneshot::channel();
    let mut pause = Some((ranked, paused));
    let intercepted = id.clone();
    let task = tokio::spawn(queue::intercept_writes(listener, async move |op: Value| {
        if op["id"] == intercepted
            && op["phase"] == "Binding"
            && let Some((ranked, paused)) = pause.take()
        {
            ranked
                .send((
                    op["pod"].as_str().unwrap().to_owned(),
                    op["queue_deadline"].as_u64().unwrap(),
                ))
                .unwrap();
            paused.await?;
        }
        Ok(true)
    }));
    let (cache, api, http) = queue::api_via(&rig, &proxy).await?;
    let spec = json!({"image":"alpine","cpus":1,"memory_mib":1024});
    let request = rig
        .client
        .post(format!("http://{}/v1/boxes", http.addr()))
        .bearer_auth("owner")
        .header("Idempotency-Key", &key)
        .json(&spec);
    let original = tokio::spawn(response(request, 201));
    let (pod, deadline) = tokio::time::timeout(Duration::from_secs(3), selected).await??;
    // The other API consumes the last slot after ranking, before reservation.
    let winner = response(rig.post("").json(&spec), 201).await?;
    resume.send(()).unwrap();
    let mut db = rig.redis.clone();
    wait_for_queued(&rig, &limit).await?;

    let at = now();
    let source = source(&rig);
    let slices = queue_slices();
    let pods = [pod];
    let reading = source
        .sample(&pods, &slices, at)
        .await
        .expect("decode requeued Create");
    assert_eq!(reading.waiting.len(), 1);
    let op = &reading.waiting[0].operation;
    assert_eq!(op.operation_id, id);
    assert_eq!(op.deadline_ms, Some(deadline));
    assert_eq!(op.round_id, 2);
    assert!(op.attempt_no > 0);
    assert!(op.target_region_id.is_none() && op.runner_id.is_none());
    assert!(op.hold_id.is_none() && op.quota_hold_id.is_none());
    assert_eq!(
        effective(at, &rig.cfg.region, &reading.waiting, &reading.grants)
            .unwrap()
            .count,
        1
    );

    let box_id = winner["box_id"].as_str().unwrap();
    response(rig.post(&format!("/{box_id}/stop")), 200).await?;
    original.await??;
    assert!(
        source
            .sample(&pods, &slices, now())
            .await?
            .waiting
            .is_empty()
    );
    assert_eq!(db.hget::<_, _, u64>(&limit, "queued_count").await?, 0);
    http.shutdown().await?;
    api.shutdown().await;
    cache.close().await?;
    task.abort();
    rig.shutdown().await
}
