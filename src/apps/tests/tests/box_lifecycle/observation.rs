use super::*;
use cp_contracts::dispatch::{
    ListInstancesResponse, RunnerRequest, runner_request::Msg as Request,
    runner_response::Msg as Reply,
};
use cp_contracts::redis::Key;
use redis::AsyncCommands;
use std::sync::{Arc, atomic::AtomicBool};

const HOST: Resources = Resources {
    cpu_milli: 4000,
    mem_mib: 8192,
    disk_bytes: 100 << 30,
};
const WAIT: Duration = Duration::from_secs(7);

// Preserve the real journal and capacity reports. Only the evidence returned
// by ListInstances is for a different run until the test lifts the fault.
pub(super) async fn withhold_inventory(rig: &mut Rig) -> Test<Arc<AtomicBool>> {
    let mismatch = Arc::new(AtomicBool::new(true));
    let blocked = mismatch.clone();
    inspect_inventory(rig, move |mut page| {
        if blocked.load(Ordering::Relaxed)
            && let Some(entry) = page.entries.first_mut()
        {
            entry.run_epoch += 1;
        }
        std::future::ready(page)
    })
    .await?;
    Ok(mismatch)
}

pub(super) async fn inspect_inventory<F>(
    rig: &mut Rig,
    inspect: impl Fn(ListInstancesResponse) -> F + Clone + Send + Sync + 'static,
) -> Test
where
    F: Future<Output = ListInstancesResponse> + Send,
{
    let listener = rig.server.take().unwrap();
    let addr = listener.addr();
    listener.shutdown().await?;
    let runner = rig.runner.clone();
    rig.server = Some(
        cp_rpc::Server::dispatch(addr, rig.cfg.rpc.clone(), move || {
            let session = runner.session();
            let inspect = inspect.clone();
            move |r: RunnerRequest| {
                let session = session.clone();
                let inspect = inspect.clone();
                async move {
                    if let Some(Request::ListInstances(request)) = &r.msg {
                        assert_eq!(request.limit, 1);
                    }
                    let mut response = session.call(r).await;
                    if let Some(Reply::ListInstances(page)) = response.msg {
                        response.msg = Some(Reply::ListInstances(inspect(page).await));
                    }
                    Ok(response)
                }
            }
        })
        .await?,
    );
    Ok(())
}

pub(super) async fn wait_state(rig: &Rig, id: &str, state: &str, epoch: i64) -> Test {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let row: (String, i64) = sqlx::query_as(
            "SELECT state,run_epoch FROM box_lifecycle WHERE box_id=$1 AND org_id=$2::text::uuid",
        )
        .bind(id)
        .bind(&rig.inventory.org)
        .fetch_one(rig.db.pool())
        .await?;
        if row.0 == state || tokio::time::Instant::now() >= deadline {
            assert_eq!(
                row,
                (state.to_string(), epoch),
                "the primary must converge on the retained instance"
            );
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn start_during_an_unreported_exit_retries_the_same_key() -> Test {
    let rig = Rig::start(HOST, WAIT).await?;
    let first = response(rig.post("").json(&json!({"image":"alpine"})), 201).await?;
    let id = first["box_id"].as_str().unwrap();
    let key = Uuid::new_v4().to_string();
    let start = || {
        rig.post(&format!("/{id}/start"))
            .header("Idempotency-Key", &key)
    };
    rig.wait_until(|| {
        let p = rig.runner.progress();
        p.pending_results == 0 && p.acked_seq == 1
    })
    .await?;

    // Keep the Runner reachable but defer accepting this producer's RELEASE.
    let reg = Key::Registration(&rig.inventory.runner.runner_id).name(&rig.cfg.environment)?;
    let known = format!("{reg}:processes");
    let mut cache = rig.redis.clone();
    let producer = rig.runner.process_id();
    assert_eq!(cache.srem::<_, _, u32>(&known, producer).await?, 1);
    journal_exit(&rig, id, 2).await?;
    assert_eq!(rig.runner.progress().acked_seq, 1);
    assert_eq!(rig.ledger().await?["allocated_cpu_milli"], "1000");
    let denial = response(start(), 503).await?;
    assert_eq!(denial["code"], "scheduler_unavailable");
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 1);
    wait_state(&rig, id, "STARTED", 1).await?;

    cache.sadd::<_, _, ()>(&known, producer).await?;
    rig.wait_until(|| rig.runner.progress().acked_seq == 2)
        .await?;
    let resumed = response(start(), 200).await?;
    assert_eq!(response(start(), 200).await?, resumed);
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 2);
    wait_state(&rig, id, "STARTED", 2).await?;
    rig.shutdown().await
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn a_running_start_requires_matching_inventory_but_replay_does_not() -> Test {
    let mut rig = Rig::start(HOST, WAIT).await?;
    let mismatch = withhold_inventory(&mut rig).await?;
    let first = response(rig.post("").json(&json!({"image":"alpine"})), 201).await?;
    let id = first["box_id"].as_str().unwrap();
    let get = || {
        rig.client
            .get(format!("{}/{id}", rig.url()))
            .bearer_auth("owner")
    };
    let before = response(get(), 200).await?;
    let key = Uuid::new_v4().to_string();
    let start = || {
        rig.post(&format!("/{id}/start"))
            .header("Idempotency-Key", &key)
    };
    let denial = response(start(), 503).await?;
    assert_eq!(denial["code"], "scheduler_unavailable");
    mismatch.store(false, Ordering::Relaxed);
    let current = response(start(), 200).await?;
    assert_eq!(current, before);
    assert_eq!(response(get(), 200).await?, before);
    mismatch.store(true, Ordering::Relaxed);
    assert_eq!(response(start(), 200).await?, current);
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 1);
    rig.shutdown().await
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn a_running_start_checks_the_launch_sequence() -> Test {
    let rig = Rig::start(HOST, WAIT).await?;
    let first = response(rig.post("").json(&json!({"image":"alpine"})), 201).await?;
    let id = first["box_id"].as_str().unwrap();
    let ledger = Key::Ledger(&rig.inventory.runner.runner_id).name(&rig.cfg.environment)?;
    let balance = format!("{ledger}:box:{}:{id}", rig.inventory.org);
    let mut cache = rig.redis.clone();
    let seq: u64 = cache.hget(&balance, "accepted_seq").await?;
    let key = Uuid::new_v4().to_string();
    let start = || {
        rig.post(&format!("/{id}/start"))
            .header("Idempotency-Key", &key)
    };
    cache
        .hset::<_, _, _, ()>(&balance, "accepted_seq", seq + 1)
        .await?;
    assert_eq!(
        response(start(), 503).await?["code"],
        "scheduler_unavailable"
    );
    cache
        .hset::<_, _, _, ()>(&balance, "accepted_seq", seq)
        .await?;
    assert_eq!(response(start(), 200).await?["status"], "running");
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 1);
    rig.shutdown().await
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn start_after_an_exit_launches_the_next_run_without_stop() -> Test {
    let rig = Rig::start(HOST, WAIT).await?;
    let first = response(rig.post("").json(&json!({"image":"alpine"})), 201).await?;
    let id = first["box_id"].as_str().unwrap();
    guest_exit(&rig, id, 2).await?;
    let start = || rig.post(&format!("/{id}/start"));
    assert_eq!(response(start(), 200).await?["status"], "running");
    assert_eq!(
        rig.runtime.starts.load(Ordering::Relaxed),
        2,
        "a completed Start must launch the retained instance"
    );
    wait_state(&rig, id, "STARTED", 2).await?;
    assert_eq!(response(start(), 200).await?["status"], "running");
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 2);
    guest_exit(&rig, id, 4).await?;
    wait_state(&rig, id, "STOPPED", 2).await?;
    let get = rig
        .client
        .get(format!("{}/{id}", rig.url()))
        .bearer_auth("owner");
    assert_eq!(response(get, 200).await?["status"], "stopped");
    rig.shutdown().await
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn concurrent_starts_after_an_exit_launch_only_once() -> Test {
    let rig = Rig::start(HOST, WAIT).await?;
    let (peer, http) = rig.peer(rig.cfg.clone()).await?;
    let first = response(rig.post("").json(&json!({"image":"alpine"})), 201).await?;
    let id = first["box_id"].as_str().unwrap();
    let endpoints = [rig.url(), format!("http://{}/v1/boxes", http.addr())];
    guest_exit(&rig, id, 2).await?;

    // Hold the winning launch until all contenders have received a reply.
    // No contender can be replaying a completed Start or an uncertain write.
    rig.runtime.blocked.send_replace(true);
    let mut requests = tokio::task::JoinSet::new();
    for base in endpoints.iter().cycle().take(16) {
        let start = rig
            .client
            .post(format!("{base}/{id}/start"))
            .bearer_auth("owner")
            .header("Idempotency-Key", Uuid::new_v4().to_string());
        requests.spawn(start.send());
    }
    let mut replies = Vec::new();
    while let Some(reply) = requests.join_next().await {
        let reply = reply??;
        let status = reply.status().as_u16();
        let body = reply.json::<Value>().await?;
        replies.push((status, body["code"].clone()));
        if requests.len() == 1 {
            rig.runtime.blocked.send_replace(false);
        }
    }
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 2, "{replies:?}");
    assert_eq!(
        replies.iter().filter(|r| r.0 == 200).count(),
        1,
        "{replies:?}"
    );
    for (status, code) in &replies {
        assert!(
            matches!(
                (status, code.as_str()),
                (200, None)
                    | (409, Some("idempotency_in_progress" | "stale_box_op_seq"))
                    | (503, Some("scheduler_unavailable"))
            ),
            "unexpected response before dispatch: {replies:?}"
        );
    }
    wait_state(&rig, id, "STARTED", 2).await?;
    http.shutdown().await?;
    peer.shutdown().await;
    rig.shutdown().await
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn peer_rechecks_the_exit_after_losing_the_first_api_and_cached_reply() -> Test {
    let mut rig = Rig::start(HOST, WAIT).await?;
    let mismatch = withhold_inventory(&mut rig).await?;
    let key = Uuid::new_v4().to_string();
    let first = response(
        rig.post("")
            .header("Idempotency-Key", &key)
            .json(&json!({"image":"alpine"})),
        201,
    )
    .await?;
    let id = first["box_id"].as_str().unwrap();
    expiry::expire(&rig, &key).await?;
    guest_exit(&rig, id, 2).await?;
    let denial = response(rig.post(&format!("/{id}/start")), 503).await?;
    assert_eq!(denial["code"], "scheduler_unavailable");
    wait_state(&rig, id, "STARTED", 1).await?;
    rig.api.shutdown().await;
    mismatch.store(false, Ordering::Relaxed);
    let (peer, http) = rig.peer(rig.cfg.clone()).await?;
    wait_state(&rig, id, "STOPPED", 1).await?;
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 1);
    http.shutdown().await?;
    peer.shutdown().await;
    rig.shutdown().await
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn an_independent_exit_retires_its_launch_binding() -> Test {
    let rig = Rig::start(HOST, WAIT).await?;
    let first = response(rig.post("").json(&json!({"image":"alpine"})), 201).await?;
    let id = first["box_id"].as_str().unwrap();
    let ledger = Key::Ledger(&rig.inventory.runner.runner_id).name(&rig.cfg.environment)?;
    let mut cache = rig.redis.clone();
    let key = format!("{ledger}:box:{}:{id}", rig.inventory.org);
    let launch: String = cache.hget(&key, "launch").await?;
    assert_eq!(cache.ttl::<_, i64>(&launch).await?, -1);
    guest_exit(&rig, id, 2).await?;
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let ttl: i64 = cache.ttl(&launch).await?;
        if ttl > 0 || tokio::time::Instant::now() >= deadline {
            assert!(
                (1..=86400).contains(&ttl),
                "settled launch must expire, ttl={ttl}"
            );
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert_eq!(cache.hget::<_, _, u64>(&key, "disk").await?, 10 << 30);
    rig.shutdown().await
}

#[derive(Clone, Copy)]
pub(super) enum Fault {
    LostStopObservation,
    StopLookup,
    StartLookup,
}

pub(super) async fn interrupt(rig: &mut Rig, id: &str, fault: Fault) -> Test<String> {
    let (key, addr) = recover_offline(rig, id, fault).await?;
    rig.server = Some(rig.runner.listen(addr).await?);
    Ok(key)
}

async fn recover_offline(
    rig: &mut Rig,
    id: &str,
    fault: Fault,
) -> Test<(String, std::net::SocketAddr)> {
    rig.wait_until(|| rig.runner.progress().pending_results == 0)
        .await?;
    let key = Uuid::new_v4().to_string();
    let action = match fault {
        Fault::StartLookup => "start",
        _ => "stop",
    };
    match fault {
        Fault::LostStopObservation => rig
            .runtime
            .lose_stop_observation
            .store(true, Ordering::Relaxed),
        _ => rig.runtime.miss_handle_once.store(true, Ordering::Relaxed),
    }
    let req = rig
        .post(&format!("/{id}/{action}"))
        .header("Idempotency-Key", &key);
    response(req, 502).await?;
    assert!(!rig.runtime.lose_stop_observation.load(Ordering::Relaxed));
    assert!(!rig.runtime.miss_handle_once.load(Ordering::Relaxed));
    rig.wait_until(|| rig.runner.progress().pending_results == 0)
        .await?;
    let listener = rig.server.take().unwrap();
    let addr = listener.addr();
    listener.shutdown().await?;
    assert!(rig.runner.shutdown().await);
    rig.restart().await?;
    rig.wait_until(|| rig.runner.progress().acked_seq == rig.runner.progress().event_seq)
        .await?;
    Ok((key, addr))
}

async fn recover(fault: Fault) -> Test {
    let mut rig = Rig::start(HOST, WAIT).await?;
    let grant = "03";
    commerce::plan(&rig, grant, 1).await?;
    let create = commerce::keys(&rig, grant).next().unwrap();
    let first = response(
        rig.post("")
            .header("Idempotency-Key", create)
            .json(&json!({"image":"alpine"})),
        201,
    )
    .await?;
    let id = first["box_id"].as_str().unwrap();
    let (action, state, epoch, starts) = match fault {
        Fault::StartLookup => {
            response(rig.post(&format!("/{id}/stop")), 200).await?;
            ("start", "STOPPED", 2, 2)
        }
        Fault::StopLookup => ("stop", "STARTED", 1, 1),
        Fault::LostStopObservation => ("stop", "STOPPED", 1, 2),
    };
    let (key, addr) = recover_offline(&mut rig, id, fault).await?;
    let local: (String, i64) = rig.sqlite()?.query_row(
        "SELECT state,run_epoch FROM instance WHERE box_id=?",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!(local, (state.into(), epoch));
    // Hold inventory offline until the peer has replayed the failed operation.
    wait_state(&rig, id, "PENDING_VERIFY", epoch).await?;
    rig.api.shutdown().await;
    commerce::check_counts(&rig, grant, 1, 0).await?;
    let op: String = sqlx::query_scalar(
        "SELECT operation_id FROM box_lifecycle_intent WHERE box_id=$1 ORDER BY target_box_op_seq DESC LIMIT 1",
    )
    .bind(id)
    .fetch_one(rig.db.pool())
    .await?;
    let bucket = operation_slice(&op);
    let checks = Key::Queue(&bucket, "sched").name(&rig.cfg.environment)?;
    let mut cache = rig.redis.clone();
    let member: String = cache
        .hget(
            Key::Operation(&bucket, &op).name(&rig.cfg.environment)?,
            "check",
        )
        .await?;
    assert!(
        cache
            .zscore::<_, _, Option<f64>>(format!("{checks}:checks"), member)
            .await?
            .is_some()
    );
    let (peer, http) = rig.peer(rig.cfg.clone()).await?;
    let url = format!("http://{}/v1/boxes/{id}", http.addr());
    let post = |suffix: &str| {
        rig.client
            .post(format!("{url}/{suffix}"))
            .bearer_auth("owner")
    };
    let replay = || post(action).header("Idempotency-Key", &key);
    response(replay(), 502).await?;
    wait_state(&rig, id, "PENDING_VERIFY", epoch).await?;
    rig.server = Some(rig.runner.listen(addr).await?);
    wait_state(&rig, id, state, epoch).await?;
    expiry::expire_operation(&rig, &op).await?;
    response(replay(), 502).await?;
    let current = response(rig.client.get(&url).bearer_auth("owner"), 200).await?;
    assert_eq!(
        current["status"],
        if state == "STARTED" {
            "running"
        } else {
            "stopped"
        }
    );
    response(post("start"), 200).await?;
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), starts);
    commerce::check_counts(&rig, grant, 1, 0).await?;
    response(
        rig.client
            .delete(format!("{url}?force=true"))
            .bearer_auth("owner"),
        204,
    )
    .await?;
    commerce::check_counts(&rig, grant, 0, 0).await?;
    http.shutdown().await?;
    peer.shutdown().await;
    rig.shutdown().await
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn lost_stop_observation_does_not_leave_a_phantom_run() -> Test {
    recover(Fault::LostStopObservation).await
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn failed_stop_lookup_can_recover_a_running_instance() -> Test {
    recover(Fault::StopLookup).await
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn failed_start_lookup_can_recover_a_stopped_instance() -> Test {
    recover(Fault::StartLookup).await
}
