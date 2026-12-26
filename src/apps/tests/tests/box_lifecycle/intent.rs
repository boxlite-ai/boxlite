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
        "SELECT EXISTS(SELECT FROM box_lifecycle_intent WHERE box_id=$1 AND target_version=2)",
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
async fn a_lost_version_race_replays_the_same_terminal_conflict() -> Test {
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
    assert_eq!(first["code"], "stale_box_version");
    assert_eq!(rig.runner.progress().event_seq, 2);
    rig.shutdown().await
}
