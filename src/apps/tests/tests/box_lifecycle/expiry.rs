use super::*;
use cp_contracts::{redis::Key, scheduling::operation_id};
use redis::AsyncCommands;

const TIMEOUT: Duration = Duration::from_secs(4);
const ONE_SLOT: Resources = Resources {
    cpu_milli: 1500,
    mem_mib: 1536,
    disk_bytes: 8 << 30,
};
const TWO_SLOTS: Resources = Resources {
    cpu_milli: 3500,
    mem_mib: 4608,
    ..ONE_SLOT
};

fn create(rig: &Rig, key: &str, image: &str) -> reqwest::RequestBuilder {
    rig.post("")
        .header("Idempotency-Key", key)
        .json(&json!({"image":image}))
}

// These tests need the duplicate to reach the second host. Its registration
// can be visible before its first heartbeat. Start the retrying API after
// both samples exist so its initial directory read includes both hosts.
async fn retry_from_peer(
    rig: &Rig,
    key: &str,
    image: &str,
) -> Test<(cp_api::Boxes, cp_api::HttpServer, reqwest::RequestBuilder)> {
    let (api, http) = rig.peer(rig.cfg.clone()).await?;
    let request = rig
        .client
        .post(format!("http://{}/v1/boxes", http.addr()))
        .bearer_auth("owner")
        .header("Idempotency-Key", key)
        .json(&json!({"image":image}));
    Ok((api, http, request))
}

pub(super) async fn expire(rig: &Rig, key: &str) -> Test<String> {
    let id = operation_id(&rig.inventory.org, "owner", Some(key))?;
    expire_operation(rig, &id).await
}

// Expire only the completed operation. Keep the actual journal, holds, capacity
// stream and primary intact, just as they are when a client returns a day later.
pub(super) async fn expire_operation(rig: &Rig, id: &str) -> Test<String> {
    let name = Key::Operation(&operation_slice(id), id).name(&rig.cfg.environment)?;
    let mut redis = rig.redis.clone();
    tokio::time::timeout(TIMEOUT, async {
        while redis.pttl::<_, i64>(&name).await? <= 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let ttl: i64 = redis.pttl(&name).await?;
        assert!((86_380_000..=86_400_000).contains(&ttl));
        assert!(redis.pexpire::<_, bool>(&name, 1).await?);
        while redis.exists::<_, bool>(&name).await? {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        Test::Ok(())
    })
    .await??;
    Ok(name)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn no_spare_capacity_still_replays_the_original_create() -> Test {
    let a = Rig::start(ONE_SLOT, TIMEOUT).await?;
    let key = Uuid::new_v4().to_string();
    let op = operation_id(&a.inventory.org, "owner", Some(&key))?;
    queue::grant(&a, &operation_slice(&op), 0).await?;
    let first = response(create(&a, &key, "alpine"), 201).await?;
    expire(&a, &key).await?;
    assert_eq!(response(create(&a, &key, "alpine"), 201).await?, first);
    assert_eq!(a.runtime.starts.load(Ordering::Relaxed), 1);
    assert_eq!(a.ledger().await?["allocated_cpu_milli"], "1000");
    a.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn an_expired_create_replays_before_rejecting_a_full_or_missing_grant() -> Test {
    let rig = Rig::start(ONE_SLOT, TIMEOUT).await?;
    let key = Uuid::new_v4().to_string();
    let first = response(create(&rig, &key, "alpine"), 201).await?;
    let op = operation_id(&rig.inventory.org, "owner", Some(&key))?;
    let limit = queue::grant(&rig, &operation_slice(&op), 1).await?;
    let mut db = rig.redis.clone();
    for configured in [true, false] {
        expire(&rig, &key).await?;
        if !configured {
            db.del::<_, ()>(&limit).await?;
        }
        let (peer, http) = rig.peer(rig.cfg.clone()).await?;
        let retry = |image| {
            rig.client
                .post(format!("http://{}/v1/boxes", http.addr()))
                .bearer_auth("owner")
                .header("Idempotency-Key", &key)
                .json(&json!({"image":image}))
        };
        assert_eq!(response(retry("alpine"), 201).await?, first);
        assert_eq!(
            response(retry("busybox"), 409).await?["code"],
            "idempotency_request_mismatch"
        );
        assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 1);
        let occupied: Option<u64> = db.hget(&limit, "queued_count").await?;
        assert_eq!(occupied, configured.then_some(1));
        http.shutdown().await?;
        peer.shutdown().await;
    }
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn a_lagging_replica_uses_the_ack_at_reservation_to_exclude_an_old_admission() -> Test {
    replay_from_lagging_replica(Replay::Normal).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn a_peer_can_prove_an_old_admission_if_the_dispatch_write_is_lost() -> Test {
    replay_from_lagging_replica(Replay::LostDispatch).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn a_missing_runner_address_preserves_the_reservation_ack_for_recovery() -> Test {
    replay_from_lagging_replica(Replay::MissingAddress).await
}

#[derive(Clone, Copy)]
enum Replay {
    Normal,
    LostDispatch,
    MissingAddress,
}

async fn replay_from_lagging_replica(replay: Replay) -> Test {
    let rig = Rig::start(TWO_SLOTS, TIMEOUT).await?;
    let listener = tokio::net::TcpListener::bind(support::LOCAL).await?;
    let proxy = format!("redis://{}", listener.local_addr()?);
    let (seen, selected) = tokio::sync::oneshot::channel();
    let (resume, wait) = tokio::sync::oneshot::channel();
    let mut pause = Some((seen, wait));
    let (reserved, ready) = tokio::sync::oneshot::channel();
    let mut reserved = Some(reserved);
    let task = tokio::spawn(queue::intercept_writes(listener, async move |op: Value| {
        if op["phase"] == "Binding"
            && let Some((seen, wait)) = pause.take()
        {
            let _ = seen.send(op["target"]["acked_before"].clone());
            wait.await?;
        }
        if matches!(replay, Replay::LostDispatch) && op["phase"] == "Dispatched" {
            let _ = reserved.take().unwrap().send(());
            return std::future::pending().await;
        }
        Ok(true)
    }));
    let (cache, peer, http) = queue::api_via(&rig, &proxy).await?;
    let key = Uuid::new_v4().to_string();
    let retry = rig
        .client
        .post(format!("http://{}/v1/boxes", http.addr()))
        .bearer_auth("owner")
        .header("Idempotency-Key", &key)
        .json(&json!({"image":"alpine"}));
    let interrupted = !matches!(replay, Replay::Normal);
    let pending = tokio::spawn(response(retry, if interrupted { 422 } else { 201 }));
    // Capture a genuinely older selection. Let another API finish the
    // original request and expire its response before allowing the bind.
    assert_eq!(tokio::time::timeout(TIMEOUT, selected).await??, 0);
    let first = response(create(&rig, &key, "alpine"), 201).await?;
    let record = expire(&rig, &key).await?;
    assert_eq!(rig.ledger().await?["applied_through"], "1");
    if matches!(replay, Replay::MissingAddress) {
        // Both the reservation reply and the fallback lookup lack an address.
        // Recovery must still see the newer ACK once registration is repaired.
        let reg = Key::Registration(&rig.inventory.runner.runner_id).name(&rig.cfg.environment)?;
        let mut db = rig.redis.clone();
        let addr: String = db.hget(&reg, "rpc_addr").await?;
        assert_eq!(db.hdel::<_, _, u64>(&reg, "rpc_addr").await?, 1);
        resume.send(()).unwrap();
        assert_eq!(pending.await??["code"], "idempotency_outcome_unknown");
        let data: String = db.hget(&record, "data").await?;
        let op: Value = serde_json::from_str(&data)?;
        assert_eq!(op["phase"], "Uncertain");
        assert_eq!(op["target"]["acked_before"], 1);
        assert_eq!(rig.ledger().await?["holds"], "1");
        db.hset::<_, _, _, ()>(&reg, "rpc_addr", addr).await?;
    } else if interrupted {
        resume.send(()).unwrap();
        tokio::time::timeout(TIMEOUT, ready).await??;
        let data: String = rig.redis.clone().hget(&record, "data").await?;
        assert_eq!(serde_json::from_str::<Value>(&data)?["phase"], "Binding");
        assert_eq!(rig.ledger().await?["holds"], "1");
        task.abort();
        assert_eq!(pending.await??["code"], "idempotency_outcome_unknown");
    } else {
        resume.send(()).unwrap();
        assert_eq!(pending.await??, first);
    }
    http.shutdown().await?;
    peer.shutdown().await;
    cache.close().await?;
    task.abort();
    if interrupted {
        let mut db = rig.redis.clone();
        let until = tokio::time::Instant::now() + TIMEOUT * 2;
        while db.pttl::<_, i64>(&record).await? < 0 && tokio::time::Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(
            rig.ledger().await?["holds"],
            "0",
            "an older receipt stranded the new hold"
        );
        let data: String = db.hget(&record, "data").await?;
        assert_eq!(serde_json::from_str::<Value>(&data)?["phase"], "Done");
        assert_eq!(response(create(&rig, &key, "alpine"), 201).await?, first);
    }
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 1);
    let ledger = rig.ledger().await?;
    assert_eq!(ledger["held_cpu_milli"], "0");
    assert_eq!(ledger["holds"], "0");
    assert_eq!(ledger["allocated_cpu_milli"], "1000");
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn same_journal_conflict_retires_only_the_new_hold() -> Test {
    let a = Rig::start(TWO_SLOTS, TIMEOUT).await?;
    let key = Uuid::new_v4().to_string();
    let first = response(create(&a, &key, "alpine"), 201).await?;
    expire(&a, &key).await?;
    assert_eq!(response(create(&a, &key, "alpine"), 201).await?, first);
    assert_eq!(a.runtime.starts.load(Ordering::Relaxed), 1);
    let ledger = a.ledger().await?;
    assert_eq!(ledger["held_cpu_milli"], "0");
    assert_eq!(ledger["holds"], "0");
    assert_eq!(ledger["allocated_cpu_milli"], "1000");
    let id = first["box_id"].as_str().unwrap();
    let url = format!("{}/{id}", a.url());
    response(
        a.client
            .delete(format!("{url}?force=true"))
            .bearer_auth("owner"),
        204,
    )
    .await?;
    expire(&a, &key).await?;
    assert_eq!(response(create(&a, &key, "alpine"), 201).await?, first);
    response(a.client.get(&url).bearer_auth("owner"), 404).await?;
    assert_eq!(a.runtime.starts.load(Ordering::Relaxed), 1);
    assert_eq!(a.ledger().await?["allocated_cpu_milli"], "0");
    a.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn failed_creation_survives_expiry_and_runtime_recovery() -> Test {
    let a = Rig::start(TWO_SLOTS, TIMEOUT).await?;
    let key = Uuid::new_v4().to_string();
    a.runtime.reject.store(true, Ordering::Relaxed);
    assert_eq!(
        response(create(&a, &key, "alpine"), 503).await?["code"],
        "startup_failed"
    );
    expire(&a, &key).await?;
    a.runtime.reject.store(false, Ordering::Relaxed);
    assert_eq!(
        response(create(&a, &key, "alpine"), 503).await?["code"],
        "startup_failed"
    );
    assert_eq!(a.runtime.starts.load(Ordering::Relaxed), 0);
    assert_eq!(a.ledger().await?["held_cpu_milli"], "0");
    a.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn different_host_recovers_the_owner_and_releases_only_the_duplicate() -> Test {
    let a = Rig::start(ONE_SLOT, TIMEOUT).await?;
    let key = Uuid::new_v4().to_string();
    let first = response(create(&a, &key, "alpine"), 201).await?;
    let b = Rig::in_pool(
        ONE_SLOT,
        TIMEOUT,
        a.cfg.environment.clone(),
        a.inventory.org.clone(),
    )
    .await?;
    assert_eq!(response(create(&b, &key, "alpine"), 201).await?, first);
    assert_eq!(b.runtime.starts.load(Ordering::Relaxed), 0);
    expire(&a, &key).await?;
    let (peer, http, request) = retry_from_peer(&b, &key, "alpine").await?;
    assert_eq!(response(request, 201).await?, first);
    http.shutdown().await?;
    peer.shutdown().await;
    assert_eq!(response(create(&a, &key, "alpine"), 201).await?, first);
    b.wait_until(|| {
        let progress = b.runner.progress();
        progress.acked_seq == 2 && progress.pending_results == 0
    })
    .await?;
    assert_eq!(b.runner.progress().allocated, Resources::default());
    assert_eq!(b.runtime.starts.load(Ordering::Relaxed), 1);
    let cleaned: String = b.sqlite()?.query_row(
        "SELECT d.box_id FROM operation d JOIN operation c USING (box_id, instance_id, run_epoch)
         WHERE c.kind='CREATE' AND d.kind='DESTROY' AND d.box_version=c.box_version+1",
        [],
        |r| r.get(0),
    )?;
    assert_ne!(first["box_id"], cleaned);
    // The next retry reaches B again. ConfirmResult has already pruned the
    // first duplicate's result, but its immutable admission still fences B.
    expire(&b, &key).await?;
    let retained: (i64, i64) = b.sqlite()?.query_row(
        "SELECT count(*),count(result_bytes) FROM operation WHERE kind='CREATE'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    assert_eq!(retained, (1, 0));
    assert_eq!(response(create(&b, &key, "alpine"), 201).await?, first);
    assert_eq!(b.runtime.starts.load(Ordering::Relaxed), 1);
    assert_eq!(b.runner.progress().event_seq, 2);
    assert_eq!(b.runner.progress().allocated, Resources::default());
    response(
        b.client
            .get(format!("{}/{cleaned}", b.url()))
            .bearer_auth("owner"),
        404,
    )
    .await?;
    let ledger = b.ledger().await?;
    for k in [
        "held_cpu_milli",
        "held_mem_mib",
        "holds",
        "allocated_cpu_milli",
        "allocated_mem_mib",
    ] {
        assert_eq!(ledger[k], "0", "{k}");
    }
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT box_id,runner_id::text FROM box_lifecycle WHERE org_id=$1::text::uuid",
    )
    .bind(&a.inventory.org)
    .fetch_all(a.db.pool())
    .await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, first["box_id"]);
    assert_eq!(rows[0].1, a.inventory.runner.runner_id);
    let url = format!("{}/{}", a.url(), rows[0].0);
    assert_eq!(
        response(a.client.get(&url).bearer_auth("owner"), 200).await?["status"],
        "running"
    );
    assert_eq!(a.ledger().await?["allocated_cpu_milli"], "1000");
    assert_eq!(a.runner.progress().event_seq, 1);
    b.shutdown().await?;
    a.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn changed_payload_cannot_replace_the_original_reply_or_authorize_cleanup() -> Test {
    let a = Rig::start(ONE_SLOT, TIMEOUT).await?;
    let key = Uuid::new_v4().to_string();
    let first = response(create(&a, &key, "alpine"), 201).await?;
    let b = Rig::in_pool(
        ONE_SLOT,
        TIMEOUT,
        a.cfg.environment.clone(),
        a.inventory.org.clone(),
    )
    .await?;
    let changed = || create(&b, &key, "busybox");
    assert_eq!(
        response(changed(), 409).await?["code"],
        "idempotency_request_mismatch"
    );
    assert_eq!(b.runtime.starts.load(Ordering::Relaxed), 0);
    let name = expire(&a, &key).await?;
    let (peer, http, request) = retry_from_peer(&b, &key, "busybox").await?;
    assert_eq!(
        response(request, 409).await?["code"],
        "idempotency_request_mismatch"
    );
    http.shutdown().await?;
    peer.shutdown().await;
    assert_eq!(response(create(&b, &key, "alpine"), 201).await?, first);
    assert_eq!(
        response(changed(), 409).await?["code"],
        "idempotency_request_mismatch"
    );
    let hidden: String = b.sqlite()?.query_row(
        "SELECT box_id FROM operation WHERE kind='CREATE'",
        [],
        |r| r.get(0),
    )?;
    assert_ne!(first["box_id"], hidden);
    response(
        b.client
            .get(format!("{}/{hidden}", b.url()))
            .bearer_auth("owner"),
        404,
    )
    .await?;
    wait_for_review(&b, &name).await?;
    assert_eq!(b.redis.clone().pttl::<_, i64>(&name).await?, -1);
    assert_eq!(b.runner.progress().pending_results, 1);
    assert_eq!(b.runner.progress().event_seq, 1);
    assert_eq!(b.ledger().await?["allocated_cpu_milli"], "1000");
    assert_eq!(a.ledger().await?["allocated_cpu_milli"], "1000");
    b.shutdown().await?;
    a.shutdown().await
}

// Wait for a completed reconciliation pass beyond the operation deadline.
// An immediate absence of Destroy would also pass before the worker first ran.
async fn wait_for_review(rig: &Rig, name: &str) -> Test {
    let mut redis = rig.redis.clone();
    tokio::time::timeout(TIMEOUT * 2, async {
        loop {
            let raw: String = redis.hget(name, "data").await?;
            let data: Value = serde_json::from_str(&raw)?;
            if data["recovery"]["alerted"] == true {
                assert_eq!(data["phase"], "Quarantined");
                return Test::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await??;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn restarted_owner_prevents_cleanup_of_a_late_candidate() -> Test {
    let a = Rig::start(ONE_SLOT, TIMEOUT).await?;
    let key = Uuid::new_v4().to_string();
    let first = response(create(&a, &key, "alpine"), 201).await?;
    let id = first["box_id"].as_str().unwrap();
    let b = Rig::in_pool(
        ONE_SLOT,
        TIMEOUT,
        a.cfg.environment.clone(),
        a.inventory.org.clone(),
    )
    .await?;
    let name = expire(&a, &key).await?;
    b.runtime.blocked.send_replace(true);
    let (peer, http, request) = retry_from_peer(&b, &key, "alpine").await?;
    let retried = tokio::spawn(response(request, 201));
    b.wait_until(|| b.runtime.starts.load(Ordering::Relaxed) == 1)
        .await?;
    response(a.post(&format!("/{id}/stop")), 200).await?;
    response(a.post(&format!("/{id}/start")), 200).await?;
    b.runtime.blocked.send_replace(false);
    assert_eq!(retried.await??, first);
    http.shutdown().await?;
    peer.shutdown().await;
    wait_for_review(&b, &name).await?;
    assert_eq!(a.runner.progress().event_seq, 3);
    assert_eq!(a.ledger().await?["allocated_cpu_milli"], "1000");
    assert_eq!(b.runner.progress().pending_results, 1);
    assert_eq!(b.runner.progress().event_seq, 1);
    assert_eq!(b.ledger().await?["allocated_cpu_milli"], "1000");
    b.shutdown().await?;
    a.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn retry_pod_exit_does_not_lose_the_candidate_or_replace_the_winner() -> Test {
    let a = Rig::start(ONE_SLOT, TIMEOUT).await?;
    let key = Uuid::new_v4().to_string();
    let first = response(create(&a, &key, "alpine"), 201).await?;
    let b = Rig::in_pool(
        ONE_SLOT,
        TIMEOUT,
        a.cfg.environment.clone(),
        a.inventory.org.clone(),
    )
    .await?;
    expire(&a, &key).await?;
    let (api, http, request) = retry_from_peer(&b, &key, "alpine").await?;
    b.runtime.blocked.send_replace(true);
    let retry = tokio::spawn(response(request, 422));
    b.wait_until(|| b.runner.progress().event_seq == 1).await?;
    api.shutdown().await;
    assert_eq!(retry.await??["code"], "idempotency_outcome_unknown");
    http.shutdown().await?;
    assert_eq!(b.ledger().await?["held_cpu_milli"], "1000");
    b.runtime.blocked.send_replace(false);
    b.wait_until(|| {
        let p = b.runner.progress();
        p.pending_results == 0 && p.acked_seq == 2
    })
    .await?;
    assert_eq!(response(create(&b, &key, "alpine"), 201).await?, first);
    assert_eq!(b.runtime.starts.load(Ordering::Relaxed), 1);
    assert_eq!(b.runner.progress().allocated, Resources::default());
    assert_eq!(a.runner.progress().event_seq, 1);
    b.shutdown().await?;
    a.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn failed_duplicate_uses_its_own_release_without_destroy() -> Test {
    let a = Rig::start(ONE_SLOT, TIMEOUT).await?;
    let key = Uuid::new_v4().to_string();
    let first = response(create(&a, &key, "alpine"), 201).await?;
    let mut b = Rig::in_pool(
        ONE_SLOT,
        TIMEOUT,
        a.cfg.environment.clone(),
        a.inventory.org.clone(),
    )
    .await?;
    expire(&a, &key).await?;
    b.runtime.reject.store(true, Ordering::Relaxed);
    let (peer, http, request) = retry_from_peer(&b, &key, "alpine").await?;
    assert_eq!(response(request, 201).await?, first);
    http.shutdown().await?;
    peer.shutdown().await;
    assert_eq!(b.runner.progress().event_seq, 2);
    b.wait_until(|| {
        let p = b.runner.progress();
        p.pending_results == 0 && p.acked_seq == 2
    })
    .await?;
    let actions: String =
        b.sqlite()?
            .query_row("SELECT group_concat(kind) FROM operation", [], |r| r.get(0))?;
    assert_eq!(actions, "CREATE");
    // A later retry loses the live session. The worker must recognise
    // the confirmed admission when the journal becomes reachable again.
    let name = expire(&b, &key).await?;
    let server = b.server.take().unwrap();
    let addr = server.addr();
    server.shutdown().await?;
    b.runtime.reject.store(false, Ordering::Relaxed);
    response(create(&b, &key, "alpine"), 422).await?;
    assert_eq!(b.ledger().await?["holds"], "1");
    b.server = Some(b.runner.listen(addr).await?);
    tokio::time::timeout(TIMEOUT * 2, async {
        while b.redis.clone().pttl::<_, i64>(&name).await? <= 0 {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        Test::Ok(())
    })
    .await??;
    assert_eq!(response(create(&b, &key, "alpine"), 201).await?, first);
    assert_eq!(b.ledger().await?["holds"], "0");
    assert_eq!(b.runner.progress().event_seq, 2);
    assert_eq!(b.runtime.starts.load(Ordering::Relaxed), 0);
    assert_eq!(b.runner.progress().allocated, Resources::default());
    assert_eq!(b.ledger().await?["allocated_cpu_milli"], "0");
    assert_eq!(a.ledger().await?["allocated_cpu_milli"], "1000");
    b.shutdown().await?;
    a.shutdown().await
}
