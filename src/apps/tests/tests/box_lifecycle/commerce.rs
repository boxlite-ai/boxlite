#[path = "commerce/authorization.rs"]
mod authorization;
#[path = "commerce/cleanup.rs"]
mod cleanup;
#[path = "commerce/observation.rs"]
mod observation;
#[path = "commerce/queue_repair.rs"]
mod queue_repair;
#[path = "commerce/recovery.rs"]
mod recovery;
#[path = "commerce/settlement.rs"]
mod settlement;

use super::*;
use cp_contracts::{redis::Key, scheduling::operation_id};
use redis::AsyncCommands;

async fn pool() -> Test<Rig> {
    Rig::start(
        Resources {
            cpu_milli: 8000,
            mem_mib: 16384,
            disk_bytes: 100 << 30,
        },
        Duration::from_secs(6),
    )
    .await
}

pub(super) async fn entitlement(rig: &Rig, version: u64, limit: u64) -> Test {
    let org = &rig.inventory.org;
    let env = &rig.cfg.environment;
    let mut cache = rig.redis.clone();
    let expires = chrono::Utc::now().timestamp_millis() + 30_000;
    cache
        .hset_multiple::<_, _, _, ()>(
            Key::Entitlements(org).name(env)?,
            &[
                ("quota_version", version.to_string()),
                ("expires_at_ms", expires.to_string()),
                ("plan_id", "pro".into()),
                ("entitlements", "active".into()),
                ("unlimited", "0".into()),
                ("org_limit", limit.to_string()),
                (
                    "per_box_limits",
                    serde_json::to_string(&cp_api::commerce::PerBoxLimits::default())?,
                ),
            ],
        )
        .await?;
    Ok(())
}

// Put the entire organization grant on the tested operation's slice.
pub(super) async fn plan(rig: &Rig, bucket: &str, limit: u64) -> Test {
    entitlement(rig, 9, limit).await?;
    let org = &rig.inventory.org;
    let env = &rig.cfg.environment;
    let mut cache = rig.redis.clone();
    for slice in queue_slices() {
        let granted = if slice == bucket { limit } else { 0 };
        cache
            .hset_multiple::<_, _, _, ()>(
                Key::Quota(&slice, org).name(env)?,
                &[
                    ("quota_version", 9),
                    ("granted", granted),
                    ("used", 0),
                    ("held", 0),
                ],
            )
            .await?;
    }
    Ok(())
}

pub(super) fn keys(rig: &Rig, bucket: &str) -> impl Iterator<Item = String> {
    (1..=4096)
        .map(|n| Uuid::from_u128(n).to_string())
        .filter(move |key| {
            operation_id(&rig.inventory.org, "owner", Some(key))
                .is_ok_and(|id| operation_slice(&id) == bucket)
        })
}

pub(super) async fn check_counts(rig: &Rig, bucket: &str, used: u64, held: u64) -> Test {
    let counts = rig.fields(Key::Quota(bucket, &rig.inventory.org)).await?;
    assert_eq!(counts["used"], used.to_string());
    assert_eq!(counts["held"], held.to_string());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn two_apis_contend_for_the_last_organization_grant() -> Test {
    let rig = pool().await?;
    let listener = tokio::net::TcpListener::bind(support::LOCAL).await?;
    let proxy = format!("redis://{}", listener.local_addr()?);
    let (at_delete, pending) = tokio::sync::oneshot::channel();
    let (resume, ready) = tokio::sync::oneshot::channel();
    let mut gate = Some((at_delete, ready));
    let intercept = queue::intercept_writes(listener, async move |op: Value| {
        // The primary has saved the intent, but the Runner cannot act yet.
        if op["action"] == "Delete"
            && op["phase"] == "Dispatched"
            && let Some((at_delete, ready)) = gate.take()
        {
            at_delete.send(()).unwrap();
            ready.await?;
        }
        Ok(true)
    });
    let exercise = async {
        let (cache, other, http) = queue::api_via(&rig, &proxy).await?;
        let peer = format!("http://{}/v1/boxes", http.addr());
        let result = contend_and_delete(&rig, peer, pending, resume).await;
        http.shutdown().await?;
        other.shutdown().await;
        result?;
        Test::Ok(cache)
    };
    // Drive the proxy through HTTP shutdown. Drop it before closing the cache
    // so the expected client EOF cannot mask an earlier forwarding error.
    let cache = tokio::select! {
        biased;
        result = intercept => {
            result?;
            return Err("cache proxy closed early".into());
        }
        result = tokio::time::timeout(Duration::from_secs(30), exercise) => result??,
    };
    cache.close().await?;
    rig.shutdown().await
}

async fn contend_and_delete(
    rig: &Rig,
    peer: String,
    pending: tokio::sync::oneshot::Receiver<()>,
    resume: tokio::sync::oneshot::Sender<()>,
) -> Test {
    plan(rig, "10", 1).await?;
    let mut ids = keys(rig, "10");
    let (left, right) = (ids.next().unwrap(), ids.next().unwrap());
    drop(ids);
    let request = |url: &str, key: &str| {
        rig.client
            .post(url)
            .bearer_auth("owner")
            .header("Idempotency-Key", key)
            .json(&json!({"image":"alpine"}))
    };
    let (a, b) = tokio::try_join!(
        request(&rig.url(), &left).send(),
        request(&peer, &right).send(),
    )?;
    let (winner, denied, key, denied_key, replay_url) = if a.status() == 201 {
        (a, b, left, right, peer.clone())
    } else {
        (b, a, right, left, rig.url())
    };
    assert_eq!(winner.status(), 201);
    assert_eq!(denied.status(), 429);
    assert_eq!(denied.json::<Value>().await?["code"], "resource_exhausted");
    let denied_id = operation_id(&rig.inventory.org, "owner", Some(&denied_key))?;
    queue::assert_no_submission(rig, &denied_id)?;
    assert!(
        rig.fields(Key::Operation("10", &denied_id))
            .await?
            .is_empty()
    );
    let first = winner.json::<Value>().await?;
    let id = first["box_id"].as_str().unwrap();
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM box_lifecycle WHERE org_id=$1::text::uuid AND state='STARTED'",
    )
    .bind(&rig.inventory.org)
    .fetch_one(rig.db.pool())
    .await?;
    assert_eq!(count, 1);
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 1);
    check_counts(rig, "10", 1, 0).await?;
    let replay = || request(&replay_url, &key);
    assert_eq!(response(replay(), 201).await?, first);
    let change = |url: &str, action: &str, key: &str| {
        rig.client
            .post(format!("{url}/{id}/{action}"))
            .bearer_auth("owner")
            .header("Idempotency-Key", key)
    };
    let stop_key = Uuid::new_v4().to_string();
    let start_key = Uuid::new_v4().to_string();
    let stopped = response(change(&rig.url(), "stop", &stop_key), 200).await?;
    assert_eq!(stopped["status"], "stopped");
    check_counts(rig, "10", 1, 0).await?;
    let started = response(change(&rig.url(), "start", &start_key), 200).await?;
    assert_eq!(started["status"], "running");
    assert_eq!(
        response(change(&peer, "stop", &stop_key), 200).await?,
        stopped
    );
    assert_eq!(
        response(change(&peer, "start", &start_key), 200).await?,
        started
    );
    check_counts(rig, "10", 1, 0).await?;
    let delete_key = Uuid::new_v4().to_string();
    let delete = |url: &str| {
        rig.client
            .delete(format!("{url}/{id}?force=true"))
            .bearer_auth("owner")
            .header("Idempotency-Key", &delete_key)
    };
    let quota = Key::Quota("10", &rig.inventory.org);
    let revision = rig.fields(quota).await?["revision"].parse::<u64>()?;
    let before_dispatch = async {
        tokio::time::timeout(Duration::from_secs(3), pending).await??;
        let intent: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM box_lifecycle_intent WHERE box_id=$1
             AND desired_state='DESTROYED' AND terminal IS NULL)",
        )
        .bind(id)
        .fetch_one(rig.db.pool())
        .await?;
        assert!(intent);
        assert_eq!(rig.record(id).await?.0, "STARTED");
        check_counts(rig, "10", 1, 0).await?;
        resume.send(()).unwrap();
        Test::Ok(())
    };
    tokio::try_join!(response(delete(&peer), 204), before_dispatch)?;
    assert_eq!(rig.record(id).await?.0, "DESTROYED");
    check_counts(rig, "10", 0, 0).await?;
    let refunded = rig.fields(quota).await?;
    assert_eq!(refunded["revision"], (revision + 1).to_string());
    response(delete(&rig.url()), 204).await?;
    assert_eq!(rig.fields(quota).await?, refunded);
    assert_eq!(response(replay(), 201).await?, first);
    check_counts(rig, "10", 0, 0).await?;
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 2);
    rig.assert_lifecycle_settled(id).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn a_stopped_box_keeps_the_grant_until_confirmed_delete() -> Test {
    let rig = pool().await?;
    plan(&rig, "03", 1).await?;
    let mut ids = keys(&rig, "03");
    let key = ids.next().unwrap();
    let other = ids.next().unwrap();
    drop(ids);
    let request = |key: &str| {
        rig.post("")
            .header("Idempotency-Key", key)
            .json(&json!({"image":"alpine"}))
    };
    let first = response(request(&key), 201).await?;
    let id = first["box_id"].as_str().unwrap();
    let command = json!({"command":"pwd","sync":true});
    let path = format!("/{id}/exec");
    response(
        rig.post(&path)
            .header("Idempotency-Key", &key)
            .json(&command),
        200,
    )
    .await?;
    check_counts(&rig, "03", 1, 0).await?;
    response(rig.post(&format!("/{id}/stop")), 200).await?;
    check_counts(&rig, "03", 1, 0).await?;
    assert_eq!(
        response(request(&other), 429).await?["code"],
        "resource_exhausted"
    );
    assert_eq!(response(request(&key), 201).await?, first);
    response(rig.post(&format!("/{id}/start")), 200).await?;
    check_counts(&rig, "03", 1, 0).await?;
    response(
        rig.client
            .delete(format!("{}/{id}?force=true", rig.url()))
            .bearer_auth("owner"),
        204,
    )
    .await?;
    check_counts(&rig, "03", 0, 0).await?;
    assert_eq!(response(request(&key), 201).await?, first);
    check_counts(&rig, "03", 0, 0).await?;
    response(request(&other), 201).await?;
    check_counts(&rig, "03", 1, 0).await?;
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn oversized_box_never_reaches_the_runner() -> Test {
    let rig = pool().await?;
    plan(&rig, "03", 3).await?;
    queue::grant(&rig, "03", 0).await?;
    let mut ids = keys(&rig, "03");
    let create = |key: &str, spec: Value| rig.post("").header("Idempotency-Key", key).json(&spec);
    for spec in [
        json!({"image":"alpine","cpus":4.001}),
        json!({"image":"alpine","memory_mib":8193}),
        json!({"image":"alpine","disk_size_gb":11}),
    ] {
        let key = ids.next().unwrap();
        let denied = response(create(&key, spec), 429).await?;
        assert_eq!(denied["code"], "resource_exhausted");
        check_counts(&rig, "03", 0, 0).await?;
        queue::assert_not_admitted(&rig, &key, rig.pod_uid, 0).await?;
    }
    let limit = json!({"image":"alpine","cpus":4,"memory_mib":8192,"disk_size_gb":10});
    response(create(&ids.next().unwrap(), limit), 201).await?;
    check_counts(&rig, "03", 1, 0).await?;
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 1);
    drop(ids);
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn unavailable_subscription_leaves_the_create_key_free_to_retry() -> Test {
    let rig = pool().await?;
    let mut plans = support::recorder::Server::start(|req| match req.uri().path() {
        "/plan" => support::recorder::reply(200, r#"[{"id":"pro","concurrencyLimit":1}]"#),
        _ => support::recorder::reply(503, "{}"),
    })
    .await;
    let unavailable = cp_api::commerce::Commerce::new(
        &plans.url,
        &rig.plans.url,
        std::sync::Arc::new(|| Ok("loopback".into())),
        Default::default(),
    )?;
    let pod = Uuid::new_v4();
    let peer = cp_api::Boxes::new(
        rig.cfg.clone(),
        pod,
        rig.db.clone(),
        rig.cache.clone(),
        rig.inventory.clone(),
        unavailable.clone(),
    )?;
    let http = cp_api::HttpServer::bind_with_audit(
        support::LOCAL,
        Default::default(),
        peer.clone(),
        std::io::sink(),
    )
    .await?;
    let key = keys(&rig, "03").next().unwrap();
    let create = |url: String| {
        rig.client
            .post(url)
            .bearer_auth("owner")
            .header("Idempotency-Key", &key)
            .json(&json!({"image":"alpine"}))
    };
    queue::grant(&rig, "03", 0).await?;
    let denied = response(create(format!("http://{}/v1/boxes", http.addr())), 503).await?;
    assert_eq!(denied["code"], "commerce_unavailable");
    assert_eq!(plans.next().await.1.uri().path(), "/plan");
    assert_eq!(
        plans.next().await.1.uri().path(),
        format!("/organization/{}/plan", rig.inventory.org)
    );
    assert!(
        rig.fields(Key::Quota("03", &rig.inventory.org))
            .await?
            .is_empty()
    );
    queue::assert_not_admitted(&rig, &key, pod, 0).await?;
    response(create(rig.url()), 201).await?;
    check_counts(&rig, "03", 1, 0).await?;
    http.shutdown().await?;
    peer.shutdown().await;
    unavailable.close().await?;
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn dequeuing_two_pods_rechecks_the_one_remaining_grant() -> Test {
    dequeue(1).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn a_downgrade_rejects_both_waiters_and_restores_the_queue() -> Test {
    dequeue(0).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn two_waiters_can_rebuild_a_missing_queue_count_and_use_both_grants() -> Test {
    dequeue(2).await
}

async fn dequeue(free: u64) -> Test {
    let rig = Rig::start(
        Resources {
            cpu_milli: 2500,
            mem_mib: 4096,
            disk_bytes: 100 << 30,
        },
        Duration::from_secs(8),
    )
    .await?;
    plan(&rig, "15", 1 + free.max(1)).await?;
    let limit = queue::grant(&rig, "15", 0).await?;
    let mut cache = rig.redis.clone();
    cache
        .hset::<_, _, _, ()>(&limit, "queue_granted", 2)
        .await?;
    let mut ids = keys(&rig, "15");
    let full = response(
        rig.post("")
            .header("Idempotency-Key", ids.next().unwrap())
            .json(&json!({"image":"alpine", "cpus":2})),
        201,
    )
    .await?;
    // Start both schedulers after the host is full. A stale candidate on
    // the seed Pod would exercise direct admission before either queue.
    let (first, first_http) = rig.peer(rig.cfg.clone()).await?;
    let (other, http) = rig.peer(rig.cfg.clone()).await?;
    let mut enqueue = |url: String| {
        tokio::spawn(
            rig.client
                .post(url)
                .bearer_auth("owner")
                .header("Idempotency-Key", ids.next().unwrap())
                .json(&json!({"image":"alpine"}))
                .send(),
        )
    };
    let a = enqueue(format!("http://{}/v1/boxes", first_http.addr()));
    let b = enqueue(format!("http://{}/v1/boxes", http.addr()));
    tokio::time::timeout(Duration::from_secs(3), async {
        while cache.hget::<_, _, u64>(&limit, "queued_count").await? != 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Test::Ok(())
    })
    .await??;
    let before = rig.fields(Key::Quota("15", &rig.inventory.org)).await?;
    if free == 0 {
        entitlement(&rig, 10, 1).await?;
        let (peer, server) = rig.peer(rig.cfg.clone()).await?;
        // This Pod has the new plan. Its denial also fences the old Pods.
        response(
            rig.client
                .post(format!("http://{}/v1/boxes", server.addr()))
                .bearer_auth("owner")
                .header("Idempotency-Key", keys(&rig, "14").next().unwrap())
                .json(&json!({"image":"alpine"})),
            429,
        )
        .await?;
        server.shutdown().await?;
        peer.shutdown().await;
    } else if free == 2 {
        cache.hdel::<_, _, ()>(&limit, "queued_count").await?;
    }
    response(
        rig.post(&format!("/{}/stop", full["box_id"].as_str().unwrap())),
        200,
    )
    .await?;
    let mut codes = [a.await??.status().as_u16(), b.await??.status().as_u16()];
    codes.sort();
    assert_eq!(
        codes,
        match free {
            0 => [429, 429],
            1 => [201, 429],
            _ => [201, 201],
        }
    );
    assert_eq!((&*before["used"], &*before["held"]), ("1", "0"));
    assert_eq!(cache.hget::<_, _, u64>(&limit, "queued_count").await?, 0);
    check_counts(&rig, "15", 1 + free, 0).await?;
    first_http.shutdown().await?;
    first.shutdown().await;
    http.shutdown().await?;
    other.shutdown().await;
    drop(ids);
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn stop_and_start_cut_contiguous_exact_usage_then_delete_closes_it() -> Test {
    let rig = pool().await?;
    let create = response(
        rig.post("").json(&json!({
            "image":"alpine","cpus":1.125,"memory_mib":1025,"disk_size_gb":11
        })),
        201,
    )
    .await?;
    let id = create["box_id"].as_str().unwrap();
    let opened = || {
        sqlx::query_scalar::<_, Option<i64>>(
            "SELECT usage_start_ms FROM box_lifecycle WHERE box_id=$1",
        )
        .bind(id)
        .fetch_one(rig.db.pool())
    };
    let start = opened().await?.unwrap();
    response(rig.post(&format!("/{id}/stop")), 200).await?;
    let stop = opened().await?.unwrap();
    response(rig.post(&format!("/{id}/start")), 200).await?;
    let restart = opened().await?.unwrap();
    response(
        rig.client
            .delete(format!("{}/{id}?force=true", rig.url()))
            .bearer_auth("owner"),
        204,
    )
    .await?;
    assert_eq!(opened().await?, None);
    let periods = sqlx::query_as::<_, (i64, i64, i64, i64, i64, i64)>(
        "SELECT start_ms,end_ms,run_epoch,cpu_milli,mem_mib,disk_bytes FROM usage_outbox
         WHERE box_id=$1 ORDER BY start_ms",
    )
    .bind(id)
    .fetch_all(rig.db.pool())
    .await?;
    assert_eq!(periods.len(), 3);
    assert_eq!(periods[0], (start, stop, 1, 1125, 1025, 11 << 30));
    assert_eq!(periods[1], (stop, restart, 1, 0, 0, 11 << 30));
    assert!(periods[2].1 > restart);
    assert_eq!(periods[2], (restart, periods[2].1, 2, 1125, 1025, 11 << 30));
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn negative_balance_blocks_new_compute_but_preserves_replay_stop_and_delete() -> Test {
    let rig = pool().await?;
    let key = Uuid::new_v4().to_string();
    let first = response(
        rig.post("")
            .header("Idempotency-Key", &key)
            .json(&json!({"image":"alpine"})),
        201,
    )
    .await?;
    let id = first["box_id"].as_str().unwrap();
    let command = json!({"command":"pwd","sync":true});
    let path = format!("/{id}/exec");
    response(
        rig.post(&path)
            .header("Idempotency-Key", &key)
            .json(&command),
        200,
    )
    .await?;
    let set = |negative| {
        sqlx::query(
        "UPDATE commerce_task SET generation=generation+1, negative_orgs=CASE WHEN $1
         THEN array_append(negative_orgs,$2) ELSE array_remove(negative_orgs,$2) END WHERE task='balances'"
    ).bind(negative).bind(&rig.inventory.org).execute(rig.db.pool())
    };
    set(true).await?;
    let (peer, http) = rig.peer(rig.cfg.clone()).await?;
    let url = format!("http://{}/v1/boxes", http.addr());
    let post = |path: &str| rig.client.post(format!("{url}{path}")).bearer_auth("owner");
    for req in [post(&path), post(&path).header("Idempotency-Key", &key)] {
        assert_eq!(
            response(req.json(&command), 403).await?["code"],
            "insufficient_balance"
        );
    }
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 1);
    let compact = rig
        .client
        .post(&url)
        .bearer_auth("compact-owner")
        .json(&json!({"image":"alpine"}));
    assert_eq!(
        response(compact, 403).await?["code"],
        "insufficient_balance"
    );
    let replay = response(
        post("")
            .header("Idempotency-Key", &key)
            .json(&json!({"image":"alpine"})),
        201,
    )
    .await?;
    assert_eq!(replay, first);
    assert_eq!(
        response(post("").json(&json!({"image":"alpine"})), 403).await?["code"],
        "insufficient_balance"
    );
    response(post(&format!("/{id}/stop")), 200).await?;
    assert_eq!(
        response(post(&format!("/{id}/start")), 403).await?["code"],
        "insufficient_balance"
    );
    response(
        rig.client
            .delete(format!("{url}/{id}"))
            .bearer_auth("owner"),
        204,
    )
    .await?;
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 1);
    set(false).await?;
    let (fresh, server) = rig.peer(rig.cfg.clone()).await?;
    response(
        rig.client
            .post(format!("http://{}/v1/boxes", server.addr()))
            .bearer_auth("owner")
            .json(&json!({"image":"alpine"})),
        201,
    )
    .await?;
    server.shutdown().await?;
    fresh.shutdown().await;
    http.shutdown().await?;
    peer.shutdown().await;
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn organization_uuid_spellings_share_replay_and_the_last_grant() -> Test {
    let rig = pool().await?;
    plan(&rig, "10", 1).await?;
    let mut ids = keys(&rig, "10");
    let key = ids.next().unwrap();
    let create = |token: &str, id: &str| {
        rig.client
            .post(rig.url())
            .bearer_auth(token)
            .header("Idempotency-Key", id)
            .json(&json!({"image":"alpine"}))
    };
    let first = response(create("owner", &key), 201).await?;
    let replay = response(create("compact-owner", &key), 201).await?;
    assert_eq!(replay, first);
    response(create("compact-owner", &ids.next().unwrap()), 429).await?;
    check_counts(&rig, "10", 1, 0).await?;
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 1);
    drop(ids);
    rig.shutdown().await
}
