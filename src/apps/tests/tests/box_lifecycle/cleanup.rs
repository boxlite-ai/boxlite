use super::*;
use cp_contracts::{
    dispatch::{
        ExecutionOutcome, ListInstancesRequest, OperationKind, OperationProgress, RunnerRequest,
        RunnerResponse, runner_request::Msg as Request, runner_response::Msg as Reply,
    },
    redis::Key,
};
use redis::AsyncCommands;
use std::sync::{Arc, atomic::AtomicUsize};

const HOST: Resources = Resources {
    cpu_milli: 4000,
    mem_mib: 8192,
    disk_bytes: 100 << 30,
};
const WAIT: Duration = Duration::from_secs(8);

async fn fail_delete(rig: &Rig, id: &str, key: &str) -> Test {
    rig.runtime.fail_remove_once.store(true, Ordering::Relaxed);
    let delete = rig
        .client
        .delete(format!("{}/{id}?force=true", rig.url()))
        .bearer_auth("owner")
        .header("Idempotency-Key", key);
    response(delete, 502).await?;
    assert!(!rig.runtime.fail_remove_once.load(Ordering::Relaxed));
    Ok(())
}

async fn check_cleanup(rig: &Rig, id: &str, box_op_seq: i64, state: &str) -> Test {
    let deadline = tokio::time::Instant::now() + WAIT * 2;
    loop {
        let row: (String, bool, i64, i64) = sqlx::query_as(
            "SELECT state,delete_requested,box_op_seq,
                (SELECT count(*) FROM box_lifecycle_intent i WHERE i.box_id=b.box_id
                 AND i.desired_state='DESTROYED' AND terminal IS NOT NULL)
             FROM box_lifecycle b WHERE b.org_id=$1::text::uuid AND b.box_id=$2",
        )
        .bind(&rig.inventory.org)
        .bind(id)
        .fetch_one(rig.db.pool())
        .await?;
        if row.3 == 2 || tokio::time::Instant::now() >= deadline {
            assert_eq!(
                row,
                (state.into(), true, box_op_seq, 2),
                "both outcomes must be durable without losing the deletion target"
            );
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn cleanup_preserves_the_failed_delete_and_allows_retirement() -> Test {
    let rig = Rig::start(HOST, WAIT).await?;
    let (peer, http) = rig.peer(rig.cfg.clone()).await?;
    let create = || rig.post("").json(&json!({"image":"alpine","name":"demo"}));
    let running = response(create(), 201).await?;
    let stopped = response(create(), 201).await?;
    assert_eq!(running["name"], "demo");
    assert_eq!(stopped["name"], running["name"]);
    assert_ne!(running["box_id"], stopped["box_id"]);
    let other = stopped["box_id"].as_str().unwrap();
    response(rig.post(&format!("/{other}/stop")), 200).await?;
    for (id, box_op_seq) in [(running["box_id"].as_str().unwrap(), 3), (other, 4)] {
        let key = Uuid::new_v4().to_string();
        fail_delete(&rig, id, &key).await?;
        check_cleanup(&rig, id, box_op_seq, "DESTROYED").await?;
        let results: Vec<Vec<u8>> = sqlx::query_scalar(
            "SELECT terminal FROM box_lifecycle_intent WHERE box_id=$1 AND desired_state='DESTROYED'
             ORDER BY target_box_op_seq"
        ).bind(id).fetch_all(rig.db.pool()).await?;
        let mut decoded = Vec::new();
        for bytes in results {
            let result = OperationProgress {
                result: Some(bytes),
                ..Default::default()
            }
            .decode_result()?
            .unwrap();
            decoded.push(result);
        }
        let [y, z] = decoded.as_slice() else {
            panic!("expected exactly two attempts")
        };
        assert_eq!(y.error_code, "REMOVE_FAILED");
        assert_eq!(y.outcome(), ExecutionOutcome::Failed);
        assert_eq!(z.outcome(), ExecutionOutcome::Succeeded);
        assert_ne!(z.operation_id, y.operation_id);
        assert_eq!(z.instance_id, y.instance_id);
        assert_eq!(z.run_epoch, y.run_epoch);
        assert_eq!(z.box_op_seq, y.box_op_seq + 1);
        let url = format!("http://{}/v1/boxes/{id}?force=true", http.addr());
        let replay = || {
            rig.client
                .delete(&url)
                .bearer_auth("owner")
                .header("Idempotency-Key", &key)
        };
        response(replay(), 502).await?;
        // Expire just the response after confirmation. A peer must recover Y from PG.
        let cache_key = Key::Operation(&operation_slice(&y.operation_id), &y.operation_id)
            .name(&rig.cfg.environment)?;
        let mut db = rig.redis.clone();
        tokio::time::timeout(WAIT, async {
            while db.ttl::<_, i64>(&cache_key).await? < 1 {
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
            Test::Ok(())
        })
        .await??;
        db.del::<_, ()>(&cache_key).await?;
        response(replay(), 502).await?;
        if box_op_seq == 3 {
            let get = rig
                .client
                .get(format!("{}/{other}", rig.url()))
                .bearer_auth("owner");
            let survivor = response(get, 200).await?;
            assert_eq!(survivor["box_id"], other);
            assert_eq!(survivor["status"], "stopped");
            assert_eq!(rig.runner.progress().allocated.disk_bytes, 10 << 30);
        }
    }
    let counts: (i64, i64) = rig.sqlite()?.query_row(
        "SELECT count(*),count(result_confirmed_ms) FROM operation WHERE kind='DESTROY'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    assert_eq!(counts, (4, 4));
    let mut drain = cp_api::DrainChange {
        runner_id: rig.inventory.runner.runner_id.clone(),
        runner_process_id: rig.runner.process_id().into(),
        plan_id: "scale-in".into(),
        control_rev: 1,
        draining: true,
    };
    drain.control_rev = rig.api.set_draining(&drain).await?;
    native::observe(&rig, |(i, s, l)| {
        s.event_seq == 5 && i.drained_sample(s, l, chrono::Utc::now().timestamp_millis() as u64)
    })
    .await?;
    assert!(peer.retire_runner(&drain).await?.is_none());
    http.shutdown().await?;
    peer.shutdown().await;
    rig.shutdown().await
}

// A second Destroy cannot reach this process. Restart recovery gets the
// first opportunity to clean the original instance on the same journal.
pub(super) async fn delay_cleanup(rig: &mut Rig, delete_box_op_seq: u64) -> Test {
    let listener = rig.server.take().unwrap();
    let addr = listener.addr();
    listener.shutdown().await?;
    let runner = rig.runner.clone();
    rig.server = Some(
        cp_rpc::Server::dispatch(addr, rig.cfg.rpc.clone(), move || {
            let session = runner.session();
            move |r: RunnerRequest| {
                let session = session.clone();
                async move {
                    if let Some(Request::Submit(request)) = &r.msg
                        && request.items.iter().any(|i| {
                            i.kind() == OperationKind::Destroy && i.box_op_seq > delete_box_op_seq
                        })
                    {
                        return Ok(RunnerResponse {
                            msg: Some(Reply::Error("disconnected".into())),
                        });
                    }
                    Ok(session.call(r).await)
                }
            }
        })
        .await?,
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn cleanup_after_restart_needs_the_original_release_before_closing() -> Test {
    let mut rig = Rig::start(HOST, WAIT).await?;
    delay_cleanup(&mut rig, 2).await?;
    let created = response(rig.post("").json(&json!({"image":"alpine"})), 201).await?;
    let id = created["box_id"].as_str().unwrap();
    let key = Uuid::new_v4().to_string();
    fail_delete(&rig, id, &key).await?;
    rig.wait_until(|| rig.runner.progress().pending_results == 0)
        .await?;
    let (y, attempt): (String, u32) = rig.sqlite()?.query_row(
        "SELECT operation_id,accepted_attempt_no FROM operation WHERE kind='DESTROY' AND box_id=?",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let old = rig.runner.process_id().to_owned();
    let stream = rig.runner.progress().stream_epoch;
    let snapshot = rig
        .runner
        .session()
        .call(RunnerRequest {
            msg: Some(Request::ListInstances(ListInstancesRequest {
                runner_process_id: old.clone(),
                cursor: String::new(),
                limit: 1,
            })),
        })
        .await;
    let Some(Reply::ListInstances(mut page)) = snapshot.msg else {
        panic!("expected the original cleanup target");
    };
    let pending = page.entries.pop().unwrap();
    assert_eq!(pending.box_id, id);
    assert!(pending.cleanup_pending);
    let listener = rig.server.take().unwrap();
    let addr = listener.addr();
    listener.shutdown().await?;
    assert!(rig.runner.shutdown().await);
    rig.restart().await?;
    assert_ne!(old, rig.runner.process_id());
    assert_eq!(stream, rig.runner.progress().stream_epoch);
    rig.wait_until(|| rig.runner.progress().acked_seq == 2)
        .await?;
    assert_eq!(rig.runner.progress().allocated, Resources::default());

    // Even an empty inventory and a matching ledger prefix are insufficient
    // while this delete's own disk-release evidence is missing.
    let hold =
        Key::Hold(&rig.inventory.runner.runner_id, &y, attempt).name(&rig.cfg.environment)?;
    let mut db = rig.redis.clone();
    let disk: u64 = db.hget(&hold, "released_disk").await?;
    assert_eq!(disk, 10 << 30);
    db.hdel::<_, _, ()>(&hold, "released_disk").await?;
    let runner = rig.runner.clone();
    let closes = Arc::new(AtomicUsize::new(0));
    let checks = Arc::new(AtomicUsize::new(0));
    let (closed_count, checked_count) = (closes.clone(), checks.clone());
    rig.server = Some(
        cp_rpc::Server::dispatch(addr, rig.cfg.rpc.clone(), move || {
            let session = runner.session();
            let pending = pending.clone();
            let closes = closed_count.clone();
            let checks = checked_count.clone();
            move |r: RunnerRequest| {
                let session = session.clone();
                let pending = pending.clone();
                let closes = closes.clone();
                let checks = checks.clone();
                async move {
                    if let Some(Request::ListInstances(req)) = &r.msg {
                        assert_eq!(req.limit, 1);
                        assert!(req.cursor < pending.box_id);
                    }
                    let mut response = session.call(r).await;
                    match &mut response.msg {
                        Some(Reply::CloseAttempt(_)) => {
                            closes.fetch_add(1, Ordering::Relaxed);
                        }
                        Some(Reply::ListInstances(page)) => {
                            assert!(page.entries.is_empty());
                            // Each contradiction must keep the check live. Only the
                            // fourth response is the unmodified empty inventory.
                            match checks.fetch_add(1, Ordering::Relaxed) {
                                0 => {
                                    let mut newer = pending;
                                    newer.instance_id.push_str("-new");
                                    newer.run_epoch += 1;
                                    newer.cleanup_pending = false;
                                    page.entries.push(newer);
                                }
                                1 => page.entries.push(pending),
                                2 => page.stream_epoch += 1,
                                _ => {}
                            }
                        }
                        _ => {}
                    }
                    Ok(response)
                }
            }
        })
        .await?,
    );
    let closed = || -> Test<bool> {
        Ok(rig.sqlite()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM operation
             WHERE closed_through_attempt>0 AND accepted_attempt_no IS NULL)",
            [],
            |r| r.get(0),
        )?)
    };
    let deadline = tokio::time::Instant::now() + WAIT;
    while closes.load(Ordering::Relaxed) < 2 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert!(
        closed()?,
        "must fence the rejected cleanup on the original journal"
    );
    assert!(closes.load(Ordering::Relaxed) >= 2);
    assert_eq!(checks.load(Ordering::Relaxed), 0);
    let state: String = sqlx::query_scalar("SELECT state FROM box_lifecycle WHERE box_id=$1")
        .bind(id)
        .fetch_one(rig.db.pool())
        .await?;
    assert_eq!(state, "PENDING_VERIFY");
    db.hset::<_, _, _, ()>(&hold, "released_disk", disk).await?;
    check_cleanup(&rig, id, 3, "DESTROYED").await?;
    assert_eq!(checks.load(Ordering::Relaxed), 4);
    let terminal: Vec<u8> = sqlx::query_scalar(
        "SELECT terminal FROM box_lifecycle_intent WHERE box_id=$1 AND target_box_op_seq=3",
    )
    .bind(id)
    .fetch_one(rig.db.pool())
    .await?;
    let proof: Value = serde_json::from_slice(&terminal)?;
    assert_eq!(proof["source"], "api_verified_removal");
    assert_eq!(proof["runner_process_id"], rig.runner.process_id());
    assert_eq!(proof["stream_epoch"], stream);
    assert_eq!(proof["release_seq"], rig.runner.progress().acked_seq);
    assert_eq!(rig.runner.progress().event_seq, 2);
    let attempts: i64 = rig.sqlite()?.query_row(
        "SELECT count(*) FROM operation WHERE kind='DESTROY'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(
        attempts, 1,
        "a rejected cleanup has no successful Runner result"
    );
    let delete = rig
        .client
        .delete(format!("{}/{id}?force=true", rig.url()))
        .bearer_auth("owner")
        .header("Idempotency-Key", key);
    response(delete, 502).await?;
    rig.shutdown().await
}

// Change the owner after the failed result is durable and before the next dispatch.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn cleanup_rechecks_the_original_owner_before_dispatch() -> Test {
    let mut rig = Rig::start(HOST, Duration::from_secs(3)).await?;
    let listener = rig.server.take().unwrap();
    let addr = listener.addr();
    listener.shutdown().await?;
    let runner = rig.runner.clone();
    let (deleted, mut target) = tokio::sync::watch::channel(String::new());
    let (arrival, mut arrived) = tokio::sync::watch::channel(0_u32);
    let (resume, gate) = tokio::sync::watch::channel(false);
    let confirmations = Arc::new(AtomicUsize::new(0));
    let calls = confirmations.clone();
    rig.server = Some(
        cp_rpc::Server::dispatch(addr, rig.cfg.rpc.clone(), move || {
            let session = runner.session();
            let deleted = deleted.clone();
            let arrival = arrival.clone();
            let gate = gate.clone();
            let calls = calls.clone();
            move |r: RunnerRequest| {
                let session = session.clone();
                let deleted = deleted.clone();
                let arrival = arrival.clone();
                let mut gate = gate.clone();
                let calls = calls.clone();
                async move {
                    if let Some(Request::Submit(req)) = &r.msg {
                        for item in req
                            .items
                            .iter()
                            .filter(|i| i.kind() == OperationKind::Destroy)
                        {
                            if item.box_op_seq == 2 {
                                deleted.send_replace(item.operation_id.clone());
                            } else {
                                arrival.send_replace(2);
                            }
                        }
                    }
                    if let Some(Request::ConfirmResult(c)) = &r.msg {
                        if c.operation_id == *deleted.borrow() {
                            arrival.send_replace(1);
                            let _ = gate.wait_for(|open| *open).await;
                        } else if *arrival.borrow() == 2
                            && calls.fetch_add(1, Ordering::Relaxed) == 0
                        {
                            // PG committed Z. Runner pruned it, but the API
                            // missed the acknowledgement and must reread PG.
                            let _ = session.call(r).await;
                            return Ok(RunnerResponse {
                                msg: Some(Reply::Error("lost confirm".into())),
                            });
                        }
                    }
                    Ok(session.call(r).await)
                }
            }
        })
        .await?,
    );
    let created = response(rig.post("").json(&json!({"image":"alpine"})), 201).await?;
    let id = created["box_id"].as_str().unwrap();
    fail_delete(&rig, id, &Uuid::new_v4().to_string()).await?;
    tokio::time::timeout(WAIT, arrived.wait_for(|n| *n == 1)).await??;
    let original = target.borrow_and_update().clone();
    let owner = |value: i64| {
        sqlx::query("UPDATE box_lifecycle SET owner_version=$2 WHERE box_id=$1")
            .bind(id)
            .bind(value)
            .execute(rig.db.pool())
    };
    owner(2).await?;
    resume.send_replace(true);
    assert!(
        tokio::time::timeout(Duration::from_secs(2), arrived.wait_for(|n| *n == 2))
            .await
            .is_err(),
        "a different owner must block dispatch"
    );
    let row: (String, bool) =
        sqlx::query_as("SELECT state,delete_requested FROM box_lifecycle WHERE box_id=$1")
            .bind(id)
            .fetch_one(rig.db.pool())
            .await?;
    assert_eq!(
        row,
        ("PENDING_VERIFY".into(), true),
        "retain the original delete while the owner differs"
    );
    let key = Key::Operation(&operation_slice(&original), &original).name(&rig.cfg.environment)?;
    let mut db = rig.redis.clone();
    tokio::time::timeout(WAIT, async {
        loop {
            let raw: String = db.hget(&key, "data").await?;
            let record: Value = serde_json::from_str(&raw)?;
            if record["cleanup_alerted_at"].is_number() {
                assert_eq!(record["phase"], "Cleaning");
                return Test::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    })
    .await??;
    assert_eq!(*arrived.borrow(), 1, "the owner changed before dispatch");
    assert_eq!(db.ttl::<_, i64>(&key).await?, -1);
    owner(1).await?;
    check_cleanup(&rig, id, 3, "DESTROYED").await?;
    rig.wait_until(|| confirmations.load(Ordering::Relaxed) >= 2)
        .await?;
    assert_eq!(rig.runner.progress().event_seq, 2);
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn cleanup_records_a_second_failure_without_claiming_removal() -> Test {
    let mut rig = Rig::start(HOST, WAIT).await?;
    delay_cleanup(&mut rig, 2).await?;
    let created = response(rig.post("").json(&json!({"image":"alpine"})), 201).await?;
    let id = created["box_id"].as_str().unwrap();
    let key = Uuid::new_v4().to_string();
    fail_delete(&rig, id, &key).await?;
    rig.wait_until(|| rig.runner.progress().pending_results == 0)
        .await?;
    let listener = rig.server.take().unwrap();
    let addr = listener.addr();
    listener.shutdown().await?;
    rig.runtime.fail_remove_once.store(true, Ordering::Relaxed);
    rig.server = Some(rig.runner.listen(addr).await?);
    check_cleanup(&rig, id, 3, "PENDING_VERIFY").await?;
    assert!(!rig.runtime.fail_remove_once.load(Ordering::Relaxed));
    assert_eq!(rig.runner.progress().allocated.disk_bytes, 10 << 30);
    response(
        rig.client
            .delete(format!("{}/{id}?force=true", rig.url()))
            .bearer_auth("owner")
            .header("Idempotency-Key", key),
        502,
    )
    .await?;
    rig.shutdown().await
}
