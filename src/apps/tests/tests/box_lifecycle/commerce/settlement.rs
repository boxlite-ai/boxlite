use super::*;

#[derive(Clone, Copy, PartialEq)]
enum Interrupt {
    AfterInsert,
    AfterSettlement,
    DeleteBeforeSettlement,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn primary_commit_outlives_the_api_that_was_settling_the_hold() -> Test {
    interrupt(Interrupt::AfterInsert).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn api_exit_after_settlement_does_not_charge_the_next_pod_again() -> Test {
    interrupt(Interrupt::AfterSettlement).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn a_late_confirmation_does_not_resurrect_a_deleted_owner() -> Test {
    interrupt(Interrupt::DeleteBeforeSettlement).await
}

async fn interrupt(point: Interrupt) -> Test {
    use tokio::{
        net::TcpListener,
        sync::oneshot,
        time::{sleep, timeout},
    };
    let rig = pool().await?;
    let key = keys(&rig, "12").next().unwrap();
    let id = operation_id(&rig.inventory.org, "owner", Some(&key))?;
    plan(&rig, "12", 1).await?;
    let listener = TcpListener::bind(support::LOCAL).await?;
    let proxy = format!("redis://{}", listener.local_addr()?);
    let (at_write, intercepted) = oneshot::channel();
    let (resume, wait) = oneshot::channel();
    let mut gate = Some((at_write, wait));
    let task = tokio::spawn(queue::intercept_writes(listener, async move |op: Value| {
        // The first reply write settles the organization grant, even when
        // the host ledger still needs to apply this Create's occupancy.
        let phase = &op["phase"];
        if (phase == "Confirming" || phase["AwaitingCapacity"].as_u64().is_some())
            && let Some((at_write, wait)) = gate.take()
        {
            assert_eq!(op["status"], 201);
            assert!(op["quota_hold_id"].is_null());
            at_write.send(()).unwrap();
            wait.await?;
            return Ok(point != Interrupt::AfterInsert);
        }
        Ok(true)
    }));
    let (cache, api, http) = queue::api_via(&rig, &proxy).await?;
    let request = |url: String| {
        rig.client
            .post(url)
            .bearer_auth("owner")
            .header("Idempotency-Key", &key)
            .json(&json!({"image":"alpine"}))
    };
    let first = tokio::spawn(request(format!("http://{}/v1/boxes", http.addr())).send());
    timeout(Duration::from_secs(3), intercepted).await??;
    let owner: String = sqlx::query_scalar(
        "SELECT box_id FROM box_lifecycle WHERE operation_id=$1 AND state='STARTED'",
    )
    .bind(&id)
    .fetch_one(rig.db.pool())
    .await?;
    check_counts(&rig, "12", 0, 1).await?;
    if point == Interrupt::DeleteBeforeSettlement {
        response(
            rig.client
                .delete(format!("{}/{owner}?force=true", rig.url()))
                .bearer_auth("owner"),
            204,
        )
        .await?;
        check_counts(&rig, "12", 0, 0).await?;
    }
    let reply = if point == Interrupt::AfterInsert {
        // Cancel the originating reconciler before releasing the fault.
        // Shutdown may itself be draining an in-flight read on this socket.
        let ((), reply) = tokio::join!(biased; api.shutdown(), async {
            resume.send(()).unwrap();
            first.await
        });
        reply??
    } else {
        // Let the original writer settle before taking its API offline.
        resume.send(()).unwrap();
        let reply = first.await??;
        api.shutdown().await;
        reply
    };
    let status = if point == Interrupt::AfterInsert {
        422
    } else {
        201
    };
    assert_eq!(reply.status().as_u16(), status);
    http.shutdown().await?;
    cache.close().await?;
    task.abort();
    timeout(Duration::from_secs(10), async {
        loop {
            let row = rig.fields(Key::Operation("12", &id)).await?;
            if row.get("phase").is_some_and(|s| s == "done") {
                break;
            }
            sleep(Duration::from_millis(25)).await;
        }
        Test::Ok(())
    })
    .await??;
    let used = u64::from(point != Interrupt::DeleteBeforeSettlement);
    check_counts(&rig, "12", used, 0).await?;
    assert_eq!(response(request(rig.url()), 201).await?["box_id"], owner);
    check_counts(&rig, "12", used, 0).await?;
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 1);
    rig.shutdown().await
}
