use super::*;
use cp_contracts::dispatch::{ExecutionOutcome, OperationProgress};
use tokio::time::{Instant, sleep};

// Leave the Create receipt in conflict while the primary commits.
async fn block_release(rig: &Rig, id: &str, create: &str) -> Test<String> {
    let org = &rig.inventory.org;
    let quota = Key::Quota("13", org).name(&rig.cfg.environment)?;
    let owners = format!("{quota}:used");
    let mut cache = rig.redis.clone();
    let receipt: String = cache.hget(&owners, id).await?;
    assert_eq!(receipt, operation_id(org, "owner", Some(create))?);
    cache.hset::<_, _, _, ()>(&owners, id, "other").await?;
    Ok(receipt)
}

async fn take_over(
    rig: &Rig,
    id: &str,
    receipt: &str,
) -> Test<(cp_api::Boxes, cp_api::HttpServer)> {
    let quota = Key::Quota("13", &rig.inventory.org).name(&rig.cfg.environment)?;
    let owners = format!("{quota}:used");
    let mut cache = rig.redis.clone();
    let until = Instant::now() + Duration::from_secs(12);
    loop {
        let state: String = sqlx::query_scalar("SELECT state FROM box_lifecycle WHERE box_id=$1")
            .bind(id)
            .fetch_one(rig.db.pool())
            .await?;
        if state == "DESTROYED" {
            break;
        }
        assert!(Instant::now() < until, "cleanup left the Box in {state}");
        sleep(Duration::from_millis(25)).await;
    }
    // Drop the original reconciler while the receipt still conflicts.
    // The next API can only finish from the committed cleanup.
    rig.api.shutdown().await;
    check_counts(rig, "13", 1, 0).await?;
    assert_eq!(cache.hget::<_, _, String>(&owners, id).await?, "other");
    cache.hset::<_, _, _, ()>(&owners, id, receipt).await?;
    let (peer, http) = rig.peer(rig.cfg.clone()).await?;
    let until = Instant::now() + Duration::from_secs(12);
    while cache.hget::<_, _, u64>(&quota, "used").await? != 0 {
        assert!(Instant::now() < until, "original grant still in use");
        sleep(Duration::from_millis(25)).await;
    }
    check_counts(rig, "13", 0, 0).await?;
    assert!(!cache.hexists::<_, _, bool>(&owners, id).await?);
    Ok((peer, http))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn failed_force_delete_settles_the_original_grant_after_cleanup() -> Test {
    let rig = pool().await?;
    plan(&rig, "13", 1).await?;
    let [create, replacement] = {
        let mut ids = keys(&rig, "13");
        [ids.next().unwrap(), ids.next().unwrap()]
    };
    let request = |url: &str, key: &str| {
        rig.client
            .post(url)
            .bearer_auth("owner")
            .header("Idempotency-Key", key)
            .json(&json!({"image":"alpine","cpus":1.125,"memory_mib":1025}))
    };
    let first = response(request(&rig.url(), &create), 201).await?;
    let id = first["box_id"].as_str().unwrap();
    let delete_key = Uuid::new_v4().to_string();
    let delete = |url: &str| {
        rig.client
            .delete(format!("{url}/{id}?force=true"))
            .bearer_auth("owner")
            .header("Idempotency-Key", &delete_key)
    };
    let receipt = block_release(&rig, id, &create).await?;
    rig.runtime.fail_remove_once.store(true, Ordering::Release);
    response(delete(&rig.url()), 502).await?;
    assert!(!rig.runtime.fail_remove_once.load(Ordering::Acquire));
    let (peer, http) = take_over(&rig, id, &receipt).await?;
    let peer_url = format!("http://{}/v1/boxes", http.addr());
    response(request(&peer_url, &replacement), 201).await?;
    response(delete(&peer_url), 502).await?;
    let (original, terminal): (String, Vec<u8>) = sqlx::query_as(
        "SELECT y.operation_id,z.terminal FROM box_lifecycle_intent y
         JOIN box_lifecycle_intent z USING (org_id,box_id)
         WHERE y.box_id=$1 AND y.target_box_op_seq=2 AND z.target_box_op_seq=3",
    )
    .bind(id)
    .fetch_one(rig.db.pool())
    .await?;
    let result = OperationProgress {
        result: Some(terminal),
        ..Default::default()
    }
    .decode_result()?
    .unwrap();
    assert_eq!(result.outcome(), ExecutionOutcome::Succeeded);
    assert_eq!(result.operation_id, format!("{original}-cleanup"));
    expiry::expire_operation(&rig, &original).await?;
    response(delete(&peer_url), 502).await?;
    assert_eq!(response(request(&peer_url, &create), 201).await?, first);
    check_counts(&rig, "13", 1, 0).await?;
    let periods = sqlx::query_as::<_, (i64, i64, i64, bool)>(
        "SELECT u.run_epoch,u.cpu_milli,u.mem_mib,
                b.usage_start_ms IS NULL AND b.usage_closed_ms=u.end_ms
                AND u.start_ms=floor(extract(epoch FROM b.created_at)*1000)::bigint
         FROM usage_outbox u JOIN box_lifecycle b USING(box_id) WHERE u.box_id=$1",
    )
    .bind(id)
    .fetch_all(rig.db.pool())
    .await?;
    assert_eq!(periods, [(1, 1125, 1025, true)]);
    http.shutdown().await?;
    peer.shutdown().await;
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn runner_cleanup_before_redispatch_preserves_the_stopped_allocation() -> Test {
    let mut rig = pool().await?;
    crate::cleanup::delay_cleanup(&mut rig, 3).await?;
    plan(&rig, "13", 1).await?;
    let create = keys(&rig, "13").next().unwrap();
    let first = response(
        rig.post("")
            .header("Idempotency-Key", &create)
            .json(&json!({"image":"alpine"})),
        201,
    )
    .await?;
    let id = first["box_id"].as_str().unwrap();
    response(rig.post(&format!("/{id}/stop")), 200).await?;
    let start: i64 = sqlx::query_scalar("SELECT usage_start_ms FROM box_lifecycle WHERE box_id=$1")
        .bind(id)
        .fetch_one(rig.db.pool())
        .await?;

    let key = Uuid::new_v4().to_string();
    let delete = |rig: &Rig, url: &str| {
        rig.client
            .delete(format!("{url}/{id}"))
            .bearer_auth("owner")
            .header("Idempotency-Key", &key)
    };
    rig.runtime.fail_remove_once.store(true, Ordering::Release);
    response(delete(&rig, &rig.url()), 502).await?;
    rig.wait_until(|| rig.runner.progress().pending_results == 0)
        .await?;
    // Startup recovery releases the disk before the API can verify the
    // inventory. Keep the original interval and grant through this gap.
    let server = rig.server.take().unwrap();
    let addr = server.addr();
    server.shutdown().await?;
    assert!(rig.runner.shutdown().await);
    rig.restart().await?;
    let released: u64 = rig.sqlite()?.query_row(
        "SELECT release_seq FROM cleanup_intent WHERE box_id=? AND state='DONE'",
        [id],
        |r| r.get(0),
    )?;
    rig.wait_until(|| rig.runner.progress().acked_seq >= released)
        .await?;
    check_counts(&rig, "13", 1, 0).await?;
    let pending: (String, i64, i64) = sqlx::query_as(
        "SELECT state,usage_start_ms,(SELECT count(*) FROM usage_outbox WHERE box_id=$1)
         FROM box_lifecycle WHERE box_id=$1",
    )
    .bind(id)
    .fetch_one(rig.db.pool())
    .await?;
    assert_eq!(pending, ("PENDING_VERIFY".into(), start, 1));

    let receipt = block_release(&rig, id, &create).await?;
    rig.server = Some(rig.runner.listen(addr).await?);
    let (peer, http) = take_over(&rig, id, &receipt).await?;
    let peer_url = format!("http://{}/v1/boxes", http.addr());
    response(delete(&rig, &peer_url), 502).await?;
    let terminal: Vec<u8> = sqlx::query_scalar(
        "SELECT terminal FROM box_lifecycle_intent WHERE box_id=$1 AND target_box_op_seq=4",
    )
    .bind(id)
    .fetch_one(rig.db.pool())
    .await?;
    let proof: Value = serde_json::from_slice(&terminal)?;
    assert_eq!(proof["source"], "api_verified_removal");
    assert_eq!(proof["release_seq"], released);
    let closed = sqlx::query_as::<_, (i64, i64, i64, bool)>(
        "SELECT u.cpu_milli,u.mem_mib,u.disk_bytes,
                b.state='DESTROYED' AND b.usage_start_ms IS NULL AND b.usage_closed_ms=u.end_ms AND u.start_ms=$2
         FROM usage_outbox u JOIN box_lifecycle b USING(box_id) WHERE u.box_id=$1 AND u.start_ms >= $2"
    ).bind(id).bind(start).fetch_all(rig.db.pool()).await?;
    assert_eq!(closed, [(0, 0, 10 << 30, true)]);
    assert_eq!(rig.runner.progress().event_seq, released);
    http.shutdown().await?;
    peer.shutdown().await;
    rig.shutdown().await
}
