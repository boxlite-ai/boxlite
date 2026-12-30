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

// Read the three production hashes using the same Pod UID as the API.
pub(super) async fn observe(rig: &Rig, ready: impl Fn(&Sample) -> bool) -> Test<Sample> {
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

macro_rules! waiter_slice {
    ($name:ident, $slice:literal) => {
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        #[ignore = "requires isolated PostgreSQL and Envoy"]
        async fn $name() -> Test {
            for departure in [
                Departure::Promotion,
                Departure::Cancellation,
                Departure::Expiry,
            ] {
                api_waiter($slice, departure)
                    .await
                    .map_err(|err| format!("slice {} {departure:?}: {err}", $slice))?;
            }
            Ok(())
        }
    };
}

waiter_slice!(autoscaler_waiter_slice_00, "00");
waiter_slice!(autoscaler_waiter_slice_01, "01");
waiter_slice!(autoscaler_waiter_slice_02, "02");
waiter_slice!(autoscaler_waiter_slice_03, "03");
waiter_slice!(autoscaler_waiter_slice_04, "04");
waiter_slice!(autoscaler_waiter_slice_05, "05");
waiter_slice!(autoscaler_waiter_slice_06, "06");
waiter_slice!(autoscaler_waiter_slice_07, "07");
waiter_slice!(autoscaler_waiter_slice_08, "08");
waiter_slice!(autoscaler_waiter_slice_09, "09");
waiter_slice!(autoscaler_waiter_slice_10, "10");
waiter_slice!(autoscaler_waiter_slice_11, "11");
waiter_slice!(autoscaler_waiter_slice_12, "12");
waiter_slice!(autoscaler_waiter_slice_13, "13");
waiter_slice!(autoscaler_waiter_slice_14, "14");
waiter_slice!(autoscaler_waiter_slice_15, "15");

#[derive(Clone, Copy, Debug)]
enum Departure {
    Promotion,
    Cancellation,
    Expiry,
}

// Keep forwarding through API shutdown. Drop the proxy before closing the
// cache so a normal client EOF cannot hide an earlier forwarding failure.
async fn proxied_owner(
    rig: &Rig,
    pod: Uuid,
    url: &str,
    proxy: impl Future<Output = Test>,
    exercise: impl AsyncFnOnce(String) -> Test,
) -> Test {
    let owner = async {
        let (cache, api, http) = queue::api_via_pod(rig, url, pod).await?;
        let result = exercise(format!("http://{}/v1/boxes", http.addr())).await;
        let shutdown = http.shutdown().await;
        api.shutdown().await;
        Test::Ok((cache, result, shutdown))
    };
    let (cache, result, shutdown) = tokio::select! {
        biased;
        result = proxy => {
            result?;
            return Err("queue proxy exited early".into());
        }
        result = owner => result?,
    };
    let closed = cache.close().await;
    result?;
    shutdown?;
    closed?;
    Ok(())
}

async fn api_waiter(slice: &str, departure: Departure) -> Test {
    let rig = Rig::start(
        Resources {
            cpu_milli: 1500,
            mem_mib: 1536,
            disk_bytes: 8 << 30,
        },
        Duration::from_secs(8),
    )
    .await
    .map_err(|err| format!("starting Runner and API: {err}"))?;
    assert!(
        cp_api::Boxes::new(
            rig.cfg.clone(),
            Uuid::nil(),
            rig.db.clone(),
            rig.cache.clone(),
            rig.inventory.clone(),
            rig.commerce.clone(),
        )
        .is_err()
    );
    let exercise = async {
        if matches!(departure, Departure::Promotion) {
            return observe_waiter(&rig, slice, departure, rig.pod_uid, rig.url()).await;
        }
        let pod = Uuid::new_v4();
        let listener = tokio::net::TcpListener::bind(support::LOCAL).await?;
        let url = format!("redis://{}", listener.local_addr()?);
        let mut expired = false;
        let mut owner_done = None;
        let mut peer_done = None;
        {
            // The proxy forwards one command at a time. Gate the next command
            // after Cancelling, including a poll by the owner's reconciler.
            // Such a poll could otherwise defer the peer's work by 1500 ms.
            let cancelling = std::cell::Cell::new(None::<Value>);
            let proxy = queue::intercept_commands(
                listener,
                async |_| {
                    if let Some(write) = cancelling.take() {
                        peer_done = Some(await_peer_completion(&rig, slice, &write).await?);
                    }
                    Ok(())
                },
                async |write: Value| {
                    if !expired && write["action"] == "Create" {
                        match departure {
                            Departure::Cancellation
                                if write["phase"] == "Cancelling" && write["status"] == 429 =>
                            {
                                cancelling.set(Some(write));
                            }
                            Departure::Expiry if write["phase"] == "Cancelling" => {
                                let id = write["id"].as_str().unwrap();
                                let deadline = write["queue_deadline"].as_u64().unwrap();
                                assert!(now() >= deadline);
                                let record =
                                    Key::Operation(slice, id).name(&rig.cfg.environment)?;
                                queue::wait_for_shard_deadline(
                                    &mut rig.redis.clone(),
                                    &record,
                                    deadline,
                                )
                                .await?;
                                assert_expired_waiter(&rig, id, &pod.to_string(), deadline).await?;
                                expired = true;
                            }
                            Departure::Cancellation
                                if write["phase"] == "Done" && write["status"] == 429 =>
                            {
                                assert!(owner_done.replace(write).is_none());
                            }
                            _ => {}
                        }
                    }
                    Ok(true)
                },
            );
            proxied_owner(&rig, pod, &url, proxy, async |boxes| {
                observe_waiter(&rig, slice, departure, pod, boxes).await
            })
            .await?;
        }
        if matches!(departure, Departure::Expiry) {
            assert!(expired);
        } else {
            assert_eq!(
                owner_done.expect("owner attempted Done"),
                peer_done.expect("peer committed Done")
            );
        }
        Ok(())
    };
    let result = tokio::time::timeout(Duration::from_secs(20), exercise)
        .await
        .map_err(|_| "20s waiting for the sample, departure, replay and owner shutdown");
    rig.shutdown().await?;
    result?
}

async fn await_peer_completion(rig: &Rig, slice: &str, write: &Value) -> Test<Value> {
    let id = write["id"].as_str().unwrap();
    let rev = write["rev"].as_u64().unwrap();
    tokio::time::timeout(Duration::from_millis(1500), async {
        loop {
            let fields = rig.fields(Key::Operation(slice, id)).await?;
            let saved: Value = serde_json::from_str(&fields["data"])?;
            if saved["phase"] == "Done" {
                assert_eq!(saved["rev"], rev + 1);
                let limit = rig
                    .fields(Key::QueueLimit(slice, &rig.inventory.org))
                    .await?;
                assert_eq!(limit["queued_count"], "0");
                return Test::Ok(saved);
            }
            // A pipelined command can arrive before the cancellation is visible.
            if saved["phase"] == "Waiting" {
                assert_eq!(saved["rev"], rev - 1);
            } else {
                assert_eq!(saved["phase"], "Cancelling");
                assert_eq!(&saved, write);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "1500ms waiting for the peer's Done after the queue slot was released")?
}

// Seed the same two-seat slice for the real and delayed waiter checks.
pub(super) async fn waiter_keys(rig: &Rig, slice: &str) -> Test<(String, String, String)> {
    let org = &rig.inventory.org;
    let mut keys = commerce::keys(rig, slice);
    let seed = keys.next().ok_or("no first key")?;
    let key = keys.next().ok_or("no second key")?;
    drop(keys);
    let id = operation_id(org, "owner", Some(&key))?;
    commerce::plan(rig, slice, 2).await?;
    Ok((seed, key, id))
}

async fn observe_waiter(
    rig: &Rig,
    slice: &str,
    departure: Departure,
    pod: Uuid,
    url: String,
) -> Test {
    use cp_autoscaler::effective;
    use cp_contracts::{redis::HashRecord, scheduling::CreateOperation};
    use futures::FutureExt;
    use redis::AsyncCommands;

    let spec = json!({"image":"alpine","cpus":1,"memory_mib":1024,"disk_size_gb":10});
    let org = &rig.inventory.org;
    let (seed, key, id) = waiter_keys(rig, slice).await?;
    let create = |key: &str| {
        rig.client
            .post(&url)
            .bearer_auth("owner")
            .header("Idempotency-Key", key)
    };
    let first = response(create(&seed).json(&spec), 201).await?;
    let limit = queue::grant(rig, slice, 0).await?;
    let request = || create(&key);
    let (status, starts) = match departure {
        Departure::Promotion => (201, 2),
        Departure::Cancellation => (429, 1),
        Departure::Expiry => (503, 1),
    };
    let waiting = response(request().json(&spec), status);
    tokio::pin!(waiting);
    let mut db = rig.redis.clone();
    tokio::select! {
        biased;
        result = &mut waiting => {
            result?;
            return Err("Create completed before queue admission was observed".into());
        }
        result = wait_for_queued(rig, &limit) => result?,
    }
    let record = rig.fields(Key::Operation(slice, &id)).await?;
    assert_eq!(
        response(request().json(&spec), 409).await?["code"],
        "idempotency_in_progress"
    );
    let changed = request().json(&json!({"image":"busybox"}));
    assert_eq!(
        response(changed, 409).await?["code"],
        "idempotency_request_mismatch"
    );
    assert_eq!(rig.fields(Key::Operation(slice, &id)).await?, record);
    if let Some(result) = waiting.as_mut().now_or_never() {
        result?;
        return Err("Create finished before its queue sample".into());
    }
    let mut pods = vec![pod.to_string()];
    if rig.pod_uid != pod {
        pods.push(rig.pod_uid.to_string());
    }
    assert_eq!(record["pod"], pods[0]);
    let queue = Key::Queue(slice, &pods[0]).name(&rig.cfg.environment)?;
    assert_eq!(db.zcard::<_, u64>(&queue).await?, 1);
    assert_eq!(db.hget::<_, _, u64>(&limit, "queued_count").await?, 1);
    commerce::check_counts(rig, slice, 1, 0).await?;
    let quota = Key::Quota(slice, org).name(&rig.cfg.environment)?;
    let revision: u64 = db.hget(&quota, "revision").await?;
    assert_eq!(rig.ledger().await?["holds"], "0");
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 1);
    let slices = queue_slices();
    let source = source(rig);
    let at = now();
    let demand = |at, r: &cp_autoscaler::valkey_source::Reading| {
        effective(at, &rig.cfg.region, &r.waiting, &r.grants).expect("consistent queue")
    };
    if slice == "13" {
        // Read the same live queue at the same timestamp with each slice list.
        let partial = source.sample(&pods, &["07".into()], at).await?;
        assert!(partial.waiting.is_empty());
        assert_eq!(demand(at, &partial).count, 0);
    }
    let reading = source
        .sample(&pods, &slices, at)
        .await
        .expect("decode the API queue");
    assert_eq!(reading.waiting.len(), 1);
    let item = &reading.waiting[0];
    assert_eq!(item.operation.operation_id, id);
    assert_eq!(item.operation.slice_id, slice);
    assert_eq!(item.operation.org_id, *org);
    assert_eq!(item.operation.pod_uid.as_ref(), Some(&pods[0]));
    assert!(item.operation.hold_id.is_none() && item.operation.quota_hold_id.is_none());
    assert_eq!(item.operation.required_caps, ["image"]);
    assert_eq!(item.operation.op_rev.to_string(), record["rev"]);
    assert_eq!(db.zscore::<_, _, u64>(&queue, &id).await?, item.deadline_ms);
    let live = demand(at, &reading);
    assert_eq!(live.count, 1);
    assert_eq!(live.resources.cpu_milli, 1000);
    assert_eq!(live.resources.memory_mib, 1024);
    assert_eq!(live.resources.disk_bytes, 10 << 30);
    check_physical_waiter(rig, item).await?;
    let before = item.deadline_ms - 1;
    let last = source.sample(&pods, &slices, before).await?;
    assert_eq!(last.waiting, reading.waiting);
    assert_eq!(demand(before, &last), live);
    let cutoff = source.sample(&pods, &slices, item.deadline_ms).await?;
    assert_eq!(cutoff.waiting, reading.waiting);
    assert_eq!(demand(item.deadline_ms, &cutoff).count, 0);
    assert!(now() < item.deadline_ms);
    assert_eq!(rig.fields(Key::Operation(slice, &id)).await?, record);

    match departure {
        Departure::Promotion => invalid_queue_samples(rig, &item.operation).await?,
        Departure::Cancellation => {
            downgrade(rig, slice).await?;
            let at = now();
            let denied = source.sample(&pods, &slices, at).await?;
            assert_eq!(denied.waiting, reading.waiting);
            assert!(at < item.deadline_ms);
            assert_eq!(demand(at, &denied).count, 0);
        }
        // Only the proxied owner can remove the waiter at expiry.
        Departure::Expiry => rig.api.shutdown().await,
    }
    if !matches!(departure, Departure::Expiry) {
        let box_id = first["box_id"].as_str().unwrap();
        response(rig.post(&format!("/{box_id}/stop")), 200).await?;
    }
    let reply = tokio::time::timeout(Duration::from_secs(12), waiting)
        .await
        .map_err(|_| format!("12s waiting for the queued Create to return HTTP {status}"))?
        .map_err(|err| format!("queued Create expected HTTP {status}: {err}"))?;
    let replay = response(request().json(&spec), status).await?;
    match departure {
        Departure::Promotion => {
            assert_eq!(reply["box_id"], item.operation.box_id);
            assert_eq!(replay, reply);
        }
        Departure::Cancellation => {
            assert_eq!(reply["code"], "resource_exhausted");
            assert_eq!(replay["code"], reply["code"]);
            let peer = rig.post("").header("Idempotency-Key", &key).json(&spec);
            assert_eq!(response(peer, status).await?, reply);
        }
        Departure::Expiry => {
            assert!(now() >= item.deadline_ms);
            assert_eq!(reply["code"], "no_capacity");
            assert_eq!(replay["code"], reply["code"]);
        }
    }
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), starts);
    commerce::check_counts(rig, slice, starts as u64, 0).await?;
    let at = now();
    let settled = source.sample(&pods, &slices, at).await?;
    assert!(settled.waiting.is_empty());
    assert_eq!(demand(at, &settled).count, 0);
    let after = rig.fields(Key::Operation(slice, &id)).await?;
    let op = CreateOperation::read(&after)?;
    if matches!(departure, Departure::Promotion) {
        assert!(matches!(op.phase.as_str(), "confirming" | "done"));
    } else {
        assert_eq!(op.phase, "done");
        assert_eq!(op.op_rev, item.operation.op_rev + 2);
        assert_eq!(
            db.hget::<_, _, u64>(&quota, "revision").await?,
            revision + 1
        );
        assert_eq!(op.attempt_no, item.operation.attempt_no);
        assert!(op.target_region_id.is_none() && op.runner_id.is_none());
        assert!(op.hold_id.is_none() && op.quota_hold_id.is_none());
        let saved: Value = serde_json::from_str(&after["data"])?;
        assert_eq!(saved["phase"], "Done");
        assert_eq!(saved["status"], status);
        assert_eq!(saved["rev"], op.op_rev);
        if matches!(departure, Departure::Cancellation) {
            assert_eq!(saved["denial"], "Exhausted");
        } else {
            assert!(saved["denial"].is_null());
        }
        queue::assert_no_submission(rig, &id)?;
    }
    assert!(op.pod_uid.is_none() && op.enqueued_ms.is_none() && op.deadline_ms.is_none());
    assert!(op.op_rev > item.operation.op_rev);
    assert_eq!(op.op_rev.to_string(), after["rev"]);
    assert_eq!(db.zcard::<_, u64>(&queue).await?, 0);
    assert_eq!(db.hget::<_, _, u64>(&limit, "queued_count").await?, 0);
    assert_eq!(db.hlen::<_, u64>(format!("{quota}:pending")).await?, 0);
    Ok(())
}

// In this single-waiter fixture the complete index and the pending receipts
// must agree on the same operation, owner and revision, even after expiry.
async fn check_physical_waiter(rig: &Rig, item: &cp_autoscaler::Waiting) -> Test {
    use cp_contracts::{
        redis::{Fields, HashRecord},
        scheduling::CreateOperation,
    };
    use redis::AsyncCommands;

    let op = &item.operation;
    let slice = &op.slice_id;
    let id = &op.operation_id;
    let env = &rig.cfg.environment;
    let mut db = rig.redis.clone();
    let queue = Key::Queue(slice, &item.pod).name(env)?;
    let quota = Key::Quota(slice, &op.org_id).name(env)?;
    let index: Vec<(String, u64)> = db.zrange_withscores(queue, 0, -1).await?;
    assert_eq!(index, [(id.clone(), item.deadline_ms)]);
    let pending: Fields = db.hgetall(format!("{quota}:pending")).await?;
    assert_eq!(pending, Fields::from([(id.clone(), op.box_id.clone())]));
    assert_eq!(db.hlen::<_, u64>(format!("{quota}:held")).await?, 0);
    let count = rig.fields(Key::QueueLimit(slice, &op.org_id)).await?;
    assert_eq!(count["queued_count"], "1");
    let fields = rig.fields(Key::Operation(slice, id)).await?;
    assert_eq!(fields["state"], "wait");
    assert_eq!(&CreateOperation::read(&fields)?, op);
    let saved: Value = serde_json::from_str(&fields["data"])?;
    assert_eq!(saved["phase"], "Waiting");
    assert_eq!(saved["id"], *id);
    assert_eq!(saved["org"], op.org_id);
    assert_eq!(saved["box_id"], op.box_id);
    assert_eq!(saved["pod"], item.pod);
    assert_eq!(saved["rev"], op.op_rev);
    assert_eq!(saved["queue_deadline"], item.deadline_ms);
    assert!(op.enqueued_ms.unwrap() < item.deadline_ms);
    Ok(())
}

async fn downgrade(rig: &Rig, slice: &str) -> Test {
    // The peer publishes the lower grant before Stop makes this host available.
    commerce::entitlement(rig, 10, 1).await?;
    let other = if slice == "00" { "01" } else { "00" };
    let key = commerce::keys(rig, other).next().unwrap();
    let request = rig
        .post("")
        .header("Idempotency-Key", key)
        .json(&json!({"image":"alpine"}));
    assert_eq!(response(request, 429).await?["code"], "resource_exhausted");
    Ok(())
}

async fn invalid_queue_samples(rig: &Rig, op: &cp_contracts::scheduling::CreateOperation) -> Test {
    use cp_autoscaler::effective;
    use redis::AsyncCommands;

    let slice = &op.slice_id;
    let id = &op.operation_id;
    let pods = [rig.pod_uid.to_string()];
    let slices = queue_slices();
    let source = source(rig);
    let mut db = rig.redis.clone();
    interrupted_queue_sample(rig, slice, &pods).await?;
    let at = now();
    let retry = source.sample(&pods, &slices, at).await?;
    assert_eq!(retry.waiting.len(), 1);
    assert_eq!(&retry.waiting[0].operation, op);
    assert!(op.waiting(&pods[0], at));
    let demand = |region, grants| effective(at, region, &retry.waiting, grants);
    assert_eq!(demand(&rig.cfg.region, &retry.grants).unwrap().count, 1);
    let excluded =
        demand("us-west1", &retry.grants).expect("complete sample outside allowed region");
    assert_eq!(excluded.count, 0);
    assert_eq!(excluded.resources, Default::default());
    let mut inconsistent = retry.grants.clone();
    assert_eq!(inconsistent[0].queued_count, 1);
    inconsistent[0].queued_count = 0;
    assert!(demand(&rig.cfg.region, &inconsistent).is_none());

    // Move the reader's clock across the entitlement boundary while the same
    // indexed Create is still live on both sides of it.
    let entitlement = Key::Entitlements(&op.org_id).name(&rig.cfg.environment)?;
    let expires: u64 = db.hget(&entitlement, "expires_at_ms").await?;
    let boundary = op.deadline_ms.unwrap() - 1;
    assert!(at < boundary && boundary < expires && op.waiting(&pods[0], boundary));
    db.hset::<_, _, _, ()>(&entitlement, "expires_at_ms", boundary)
        .await?;
    let before = source.sample(&pods, &slices, boundary - 1).await?;
    let expired = source.sample(&pods, &slices, boundary).await;
    db.hset::<_, _, _, ()>(&entitlement, "expires_at_ms", expires)
        .await?;
    assert_eq!(before.waiting, retry.waiting);
    assert_eq!(before.grants, retry.grants);
    assert_eq!(
        expired.err().expect("expired entitlement").to_string(),
        "expired or inconsistent quota"
    );
    // An unverified slice cannot establish demand, even with a valid waiter.
    let quota = Key::Quota(slice, &op.org_id).name(&rig.cfg.environment)?;
    let version: u64 = db.hget(&quota, "quota_version").await?;
    db.hdel::<_, _, ()>(&quota, "quota_version").await?;
    assert!(source.sample(&pods, &slices, now()).await.is_err());
    db.hset::<_, _, _, ()>(&quota, "quota_version", version)
        .await?;
    // A stale index on a replacement Pod cannot turn one request into two.
    let replacement = Uuid::new_v4().to_string();
    let extra = Key::Queue(slice, &replacement).name(&rig.cfg.environment)?;
    db.zadd::<_, _, _, ()>(&extra, id, op.deadline_ms.unwrap())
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
    db.zrem::<_, _, ()>(&extra, id).await?;
    // Exhaust the same grant, then restore it while the original waiter lives.
    assert_eq!(db.hget::<_, _, u64>(&quota, "used").await?, 1);
    db.hset::<_, _, _, ()>(&quota, "used", 2).await?;
    let full_at = now();
    let full = source.sample(&pods, &slices, full_at).await?;
    assert_eq!(full.waiting, retry.waiting);
    assert_eq!(full.grants[0].quota_version, version);
    assert_eq!(full.grants[0].used, 2);
    assert!(op.waiting(&pods[0], full_at));
    assert_eq!(
        effective(full_at, &rig.cfg.region, &full.waiting, &full.grants)
            .unwrap()
            .count,
        0
    );
    db.hset::<_, _, _, ()>(&quota, "used", 1).await?;
    let restored_at = now();
    let recovered = source.sample(&pods, &slices, restored_at).await?;
    assert_eq!(recovered.waiting, retry.waiting);
    assert_eq!(recovered.grants, retry.grants);
    assert_eq!(
        effective(
            restored_at,
            &rig.cfg.region,
            &recovered.waiting,
            &recovered.grants
        )
        .unwrap()
        .count,
        1
    );
    assert!(op.waiting(&pods[0], now()));
    Ok(())
}

async fn interrupted_queue_sample(rig: &Rig, slice: &str, pods: &[String]) -> Test {
    let listener = tokio::net::TcpListener::bind(support::LOCAL).await?;
    let url = format!("redis://{}", listener.local_addr()?);
    let queue = Key::Queue(slice, &pods[0]).name(&rig.cfg.environment)?;
    let proxy = queue::intercept_commands(
        listener,
        async move |args: &[Vec<u8>]| {
            // Disconnect after the reader counted the live waiter, before it reads the page.
            if args.len() >= 2 && args[0] == b"ZRANGE" && args[1] == queue.as_bytes() {
                return Err("interrupted queue read".into());
            }
            Ok(())
        },
        async |_| Ok(true),
    );
    let read = async {
        let cache = cp_valkey::Valkey::connect(&url, &Default::default()).await?;
        let reader = Source {
            cache: &cache,
            ..source(rig)
        };
        let result = reader.sample(pods, &queue_slices(), now()).await;
        cache.close().await?;
        assert!(matches!(
            result.err().as_deref().and_then(|e| e.downcast_ref()),
            Some(cp_valkey::Error::RetryRead(_))
        ));
        Test::Ok(())
    };
    tokio::time::timeout(Duration::from_secs(3), async {
        let fault = async {
            let error = proxy.await.expect_err("proxy must interrupt ZRANGE");
            if error.to_string() != "interrupted queue read" {
                return Err(error);
            }
            Test::Ok(())
        };
        tokio::try_join!(fault, read)?;
        Test::Ok(())
    })
    .await
    .map_err(|_| "3s waiting for ZRANGE interruption and RetryRead")?
}

pub(super) async fn assert_expired_waiter(rig: &Rig, id: &str, pod: &str, deadline: u64) -> Test {
    let reading = source(rig)
        .sample(&[pod.to_owned()], &queue_slices(), deadline)
        .await?;
    assert_eq!(reading.waiting.len(), 1);
    assert_eq!(reading.waiting[0].operation.operation_id, id);
    assert_eq!(reading.waiting[0].deadline_ms, deadline);
    check_physical_waiter(rig, &reading.waiting[0]).await?;
    assert_eq!(reading.grants[0].queued_count, 1);
    assert!(reading.grants[0].available() > 0);
    let demand =
        cp_autoscaler::effective(deadline, &rig.cfg.region, &reading.waiting, &reading.grants)
            .expect("expired waiter still occupies its queue position");
    assert_eq!(demand.count, 0);
    assert_eq!(demand.resources, Default::default());
    Ok(())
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
    .await
    .map_err(|_| "3s waiting for queued_count to become positive")?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn autoscaler_counts_a_requeued_create_after_a_lost_reservation() -> Test {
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
    let listener = TcpListener::bind(support::LOCAL).await?;
    let proxy = format!("redis://{}", listener.local_addr()?);
    let (ranked, selected) = oneshot::channel();
    let (resume, paused) = oneshot::channel();
    let mut pause = Some((ranked, paused));
    let intercept = queue::intercept_writes(listener, async |op: Value| {
        if op["id"] == id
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
    });
    let owner = proxied_owner(&rig, Uuid::new_v4(), &proxy, intercept, async |boxes| {
        observe_requeue(&rig, boxes, &key, &id, selected, resume).await
    });
    let result = tokio::time::timeout(Duration::from_secs(20), owner).await;
    rig.shutdown().await?;
    result.map_err(|_| "20s waiting for requeue, promotion and owner shutdown")?
}

async fn observe_requeue(
    rig: &Rig,
    boxes: String,
    key: &str,
    id: &str,
    selected: tokio::sync::oneshot::Receiver<(String, u64)>,
    resume: tokio::sync::oneshot::Sender<()>,
) -> Test {
    use cp_autoscaler::effective;
    use redis::AsyncCommands;

    let slice = &operation_slice(id);
    let limit = queue::grant(rig, slice, 0).await?;
    commerce::plan(rig, slice, 2).await?;
    let spec = json!({"image":"alpine","cpus":1,"memory_mib":1024});
    let request = rig
        .client
        .post(boxes)
        .bearer_auth("owner")
        .header("Idempotency-Key", key)
        .json(&spec);
    let original = response(request, 201);
    tokio::pin!(original);
    let (pod, deadline) = tokio::select! {
        result = &mut original => {
            result?;
            return Err("Create completed before the reservation was paused".into());
        }
        result = tokio::time::timeout(Duration::from_secs(3), selected) =>
            result.map_err(|_| "3s waiting for the first Binding write")??,
    };
    // The other API consumes the last slot after ranking, before reservation.
    let seed = commerce::keys(rig, slice).find(|k| k != key).unwrap();
    let winner = response(
        rig.post("").header("Idempotency-Key", seed).json(&spec),
        201,
    )
    .await?;
    resume.send(()).unwrap();
    let mut db = rig.redis.clone();
    wait_for_queued(rig, &limit).await?;

    let at = now();
    let source = source(rig);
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
    let quota = rig.fields(Key::Quota(slice, &rig.inventory.org)).await?;
    assert_eq!((&*quota["used"], &*quota["held"]), ("1", "0"));
    assert_eq!(
        effective(at, &rig.cfg.region, &reading.waiting, &reading.grants)
            .unwrap()
            .count,
        1
    );

    let box_id = winner["box_id"].as_str().unwrap();
    response(rig.post(&format!("/{box_id}/stop")), 200).await?;
    original.await?;
    assert!(
        source
            .sample(&pods, &slices, now())
            .await?
            .waiting
            .is_empty()
    );
    assert_eq!(db.hget::<_, _, u64>(&limit, "queued_count").await?, 0);
    Ok(())
}
