use super::*;
use tokio::{net::TcpListener, sync::oneshot, time::timeout};

const WAIT: Duration = Duration::from_secs(6);
const HOST: Resources = Resources {
    cpu_milli: 2000,
    mem_mib: 4096,
    disk_bytes: 8 << 30,
};

// Let another API advance the Box between a read and the next operation write.
async fn stop_before_write(
    rig: &Rig,
    id: &str,
    key: &str,
    phase: &'static str,
    advance: impl Future<Output = Test>,
) -> Test<reqwest::Response> {
    let listener = TcpListener::bind(support::LOCAL).await?;
    let proxy = format!("redis://{}", listener.local_addr()?);
    let (hit, paused) = oneshot::channel();
    let (resume, ready) = oneshot::channel();
    let mut barrier = Some((hit, ready));
    let task = tokio::spawn(queue::intercept_writes(listener, async move |op: Value| {
        if op["phase"] == phase
            && let Some((hit, ready)) = barrier.take()
        {
            let _ = hit.send(());
            ready.await?;
        }
        Ok(true)
    }));
    let (cache, api, http) = queue::api_via(rig, &proxy).await?;
    let stop = rig
        .client
        .post(format!("http://{}/v1/boxes/{id}/stop", http.addr()))
        .bearer_auth("owner")
        .header("Idempotency-Key", key);
    let reply = tokio::spawn(stop.send());
    timeout(WAIT, paused).await??;
    advance.await?;
    resume.send(()).unwrap();
    let reply = reply.await??;
    http.shutdown().await?;
    api.shutdown().await;
    cache.close().await?;
    task.abort();
    Ok(reply)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn an_early_stop_recovers_after_the_failed_create_expires() -> Test {
    let rig = Rig::start(HOST, WAIT).await?;
    rig.runtime.blocked.send_replace(true);
    rig.runtime.reject.store(true, Ordering::Relaxed);
    let key = Uuid::new_v4().to_string();
    let create = || {
        rig.post("")
            .header("Idempotency-Key", &key)
            .json(&json!({"image":"alpine"}))
    };
    let launching = tokio::spawn(create().send());
    rig.wait_until(|| rig.runner.progress().event_seq == 1)
        .await?;
    let id: String = rig.sqlite()?.query_row(
        "SELECT box_id FROM operation WHERE kind='CREATE'",
        [],
        |row| row.get(0),
    )?;
    let stop_key = Uuid::new_v4().to_string();
    let stopped = stop_before_write(&rig, &id, &stop_key, "Following", async {
        rig.runtime.blocked.send_replace(false);
        let failed = launching.await??;
        assert_eq!(failed.status().as_u16(), 503);
        assert_eq!(failed.json::<Value>().await?["code"], "startup_failed");
        expiry::expire(&rig, &key).await?;
        Ok(())
    })
    .await?;
    assert_eq!(stopped.status().as_u16(), 404);
    let pending: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM box_lifecycle_intent WHERE box_id=$1 AND target_box_op_seq=2)",
    )
    .bind(&id)
    .fetch_one(rig.db.pool())
    .await?;
    assert!(!pending);
    response(
        rig.post(&format!("/{id}/stop"))
            .header("Idempotency-Key", &stop_key),
        404,
    )
    .await?;
    rig.runtime.reject.store(false, Ordering::Relaxed);
    assert_eq!(response(create(), 503).await?["code"], "startup_failed");
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 0);
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn a_lost_box_op_seq_race_replays_the_same_terminal_conflict() -> Test {
    let rig = Rig::start(HOST, WAIT).await?;
    let created = response(rig.post("").json(&json!({"image":"alpine"})), 201).await?;
    let id = created["box_id"].as_str().unwrap();
    let stop = || rig.post(&format!("/{id}/stop"));
    let key = Uuid::new_v4().to_string();
    let lost = stop_before_write(&rig, id, &key, "Waiting", async {
        response(
            stop().header("Idempotency-Key", Uuid::new_v4().to_string()),
            200,
        )
        .await?;
        Ok(())
    })
    .await?;
    assert_eq!(lost.status().as_u16(), 409);
    let first = lost.json::<Value>().await?;
    let replay = response(stop().header("Idempotency-Key", &key), 409).await?;
    assert_eq!(first, replay);
    assert_eq!(first["code"], "stale_box_op_seq");
    assert_eq!(rig.runner.progress().event_seq, 2);
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn a_fresh_start_checks_replay_and_owner_in_one_primary_read() -> Test {
    let mut rig = Rig::start(HOST, WAIT).await?;
    let (hit, mut paused) = tokio::sync::mpsc::unbounded_channel();
    observation::inspect_inventory(&mut rig, move |page| {
        let (resume, ready) = oneshot::channel();
        hit.send(resume).unwrap();
        async move {
            ready.await.unwrap();
            page
        }
    })
    .await?;
    let created = response(rig.post("").json(&json!({"image":"alpine"})), 201).await?;
    let id = created["box_id"].as_str().unwrap();

    // Leave one session for the API so PostgreSQL can count every execution,
    // including reuses of a prepared statement. Start is already satisfied.
    let pool = rig.db.pool();
    let mut held = Vec::new();
    for _ in 1..pool.options().get_max_connections() {
        held.push(pool.acquire().await?);
    }
    let reads = || {
        sqlx::query_scalar::<_, i64>(
            "SELECT coalesce(sum(generic_plans + custom_plans), 0)::bigint
             FROM pg_prepared_statements WHERE statement LIKE '%box_lifecycle%'
               AND statement NOT LIKE '%pg_prepared_statements%'",
        )
        .fetch_one(pool)
    };
    let before = reads().await?;
    let start = rig
        .post(&format!("/{id}/start"))
        .header("Idempotency-Key", Uuid::new_v4().to_string());
    let mut reply = tokio::spawn(response(start, 200));
    let resume = tokio::select! {
        result = &mut reply => panic!("Start finished without checking the Runner: {result:?}"),
        resume = timeout(WAIT, paused.recv()) => resume?.unwrap(),
    };
    let during = timeout(WAIT, reads()).await??;
    assert_eq!(
        during - before,
        1,
        "combine replay and owner before the RPC"
    );
    resume.send(()).unwrap();
    assert_eq!(reply.await??["status"], "running");
    assert_eq!(
        reads().await? - during,
        1,
        "verify ownership once after the RPC"
    );
    drop(held);
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 1);
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn intent_pool_timeout_replays_unavailable_without_dispatch() -> Test {
    let rig = Rig::start(HOST, WAIT).await?;
    let created = response(rig.post("").json(&json!({"image":"alpine"})), 201).await?;
    let id = created["box_id"].as_str().unwrap();
    let key = Uuid::new_v4().to_string();
    let stop = || rig.post(&format!("/{id}/stop"));
    let before = rig.runner.progress().event_seq;

    // Exhaust this pool after the primary read, before the intent INSERT.
    let pool = rig.db.pool();
    let mut held = Vec::new();
    let first = stop_before_write(&rig, id, &key, "Waiting", async {
        for _ in 0..pool.options().get_max_connections() {
            held.push(pool.acquire().await?);
        }
        Ok(())
    })
    .await?;
    drop(held);
    assert_eq!(first.status().as_u16(), 503);
    let first = first.json::<Value>().await?;
    assert_eq!(first["code"], "scheduler_unavailable");

    // The original API has shut down. A peer must replay the terminal result.
    let replay = response(stop().header("Idempotency-Key", &key), 503).await?;
    assert_eq!(replay, first);
    let intents: i64 =
        sqlx::query_scalar("SELECT count(*) FROM box_lifecycle_intent WHERE box_id=$1")
            .bind(id)
            .fetch_one(pool)
            .await?;
    assert_eq!(intents, 0);
    assert_eq!(rig.runner.progress().event_seq, before);
    response(
        stop().header("Idempotency-Key", Uuid::new_v4().to_string()),
        200,
    )
    .await?;
    assert_eq!(rig.runner.progress().event_seq, before + 1);
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn peer_recovers_an_unsent_start_after_losing_the_terminal_save() -> Test {
    let rig = Rig::start(HOST, WAIT).await?;
    let created = response(rig.post("").json(&json!({"image":"alpine"})), 201).await?;
    let id = created["box_id"].as_str().unwrap();
    response(rig.post(&format!("/{id}/stop")), 200).await?;
    let before = rig.runner.progress().event_seq;
    let key = Uuid::new_v4().to_string();
    let listener = TcpListener::bind(support::LOCAL).await?;
    let proxy = format!("redis://{}", listener.local_addr()?);
    let (send, receive) = oneshot::channel();
    let mut signal = Some(send);
    let pool = rig.db.pool().clone();
    let expected = id.to_owned();
    let transport = tokio::spawn(queue::intercept_writes(listener, async move |op: Value| {
        if op["action"] != "Start" || op["box_id"] != expected {
            return Ok(true);
        }
        if op["phase"] == "Waiting"
            && let Some(tx) = signal.take()
        {
            let mut held = Vec::new();
            for _ in 0..pool.options().get_max_connections() {
                held.push(pool.acquire().await?);
            }
            tx.send((op["id"].as_str().unwrap().to_owned(), held))
                .unwrap();
        }
        // Lose the terminal save so the peer can only see the original Waiting record.
        Ok(op["phase"] != "Done")
    }));
    let (cache, api, http) = queue::api_via(&rig, &proxy).await?;
    let start = |base: String| {
        rig.client
            .post(format!("{base}/{id}/start"))
            .bearer_auth("owner")
            .header("Idempotency-Key", &key)
    };
    let first = response(start(format!("http://{}/v1/boxes", http.addr())), 422).await?;
    assert_eq!(first["code"], "idempotency_outcome_unknown");
    let (op, held) = timeout(WAIT, receive).await??;
    drop(held);
    http.shutdown().await?;
    api.shutdown().await;
    cache.close().await?;
    transport.abort();

    let slice = operation_slice(&op);
    let record = cp_contracts::redis::Key::Operation(&slice, &op);
    let saved = timeout(Duration::from_secs(10), async {
        loop {
            let op: Value = serde_json::from_str(&rig.fields(record).await?["data"])?;
            if op["phase"] == "Done" {
                return Test::Ok(op);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;
    assert_eq!(saved["attempt"], 0);
    assert!(saved["target"].is_null());
    let cancelled: bool = sqlx::query_scalar(
        "SELECT target_box_op_seq IS NULL AND terminal IS NULL FROM box_lifecycle_intent
         WHERE org_id=$1::text::uuid AND box_id=$2 AND operation_id=$3",
    )
    .bind(&rig.inventory.org)
    .bind(id)
    .bind(&op)
    .fetch_one(rig.db.pool())
    .await?;
    assert!(cancelled);
    let replay = response(start(rig.url()), 503).await?;
    assert_eq!(replay["code"], "scheduler_unavailable");
    assert_eq!(rig.runner.progress().event_seq, before);
    response(rig.post(&format!("/{id}/start")), 200).await?;
    assert_eq!(rig.runner.progress().event_seq, before + 1);
    rig.shutdown().await
}
