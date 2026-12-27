use super::*;
use tokio::{net::TcpListener, sync::oneshot, task::JoinSet};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn a_dequeue_between_the_pending_index_and_count_reads_retries_repair() -> Test {
    concurrent_dequeue(Read::PendingCount).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn a_dequeue_between_operation_and_queue_reads_retries_repair() -> Test {
    concurrent_dequeue(Read::Membership).await
}

enum Read {
    PendingCount,
    Membership,
}

async fn concurrent_dequeue(at: Read) -> Test {
    let rig = Rig::start(
        Resources {
            cpu_milli: 2500,
            mem_mib: 4096,
            disk_bytes: 100 << 30,
        },
        Duration::from_secs(8),
    )
    .await?;
    plan(&rig, "15", 3).await?;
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

    // Both waiters see the same full host. Hold B's promotion until A is
    // between two reads, then let B settle before forwarding A's next read.
    let a = TcpListener::bind(support::LOCAL).await?;
    let b = TcpListener::bind(support::LOCAL).await?;
    let a_url = format!("redis://{}", a.local_addr()?);
    let b_url = format!("redis://{}", b.local_addr()?);
    let (resume, mut proxies) = pause_repair(a, b, at);
    let (a_cache, a_api, a_http) = queue::api_via(&rig, &a_url).await?;
    let (b_cache, b_api, b_http) = queue::api_via(&rig, &b_url).await?;
    let create = |api: &cp_api::HttpServer, key: &str| {
        rig.client
            .post(format!("http://{}/v1/boxes", api.addr()))
            .bearer_auth("owner")
            .header("Idempotency-Key", key)
            .json(&json!({"image":"alpine"}))
    };
    let first = ids.next().unwrap();
    let second = ids.next().unwrap();
    drop(ids);
    let pending = tokio::spawn(response(create(&a_http, &first), 201));
    let peer = tokio::spawn(response(create(&b_http, &second), 201));
    tokio::time::timeout(Duration::from_secs(3), async {
        while cache.hget::<_, _, u64>(&limit, "queued_count").await? != 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Test::Ok(())
    })
    .await??;
    let quota = Key::Quota("15", &rig.inventory.org).name(&rig.cfg.environment)?;
    let before: u64 = cache.hget(&quota, "revision").await?;
    assert_eq!(cache.hdel::<_, _, u64>(&limit, "queued_count").await?, 1);
    response(
        rig.post(&format!("/{}/stop", full["box_id"].as_str().unwrap())),
        200,
    )
    .await?;

    let promoted = peer.await??;
    assert!(cache.hget::<_, _, u64>(&quota, "revision").await? > before);
    assert_eq!(cache.hget::<_, _, u64>(&limit, "queued_count").await?, 1);
    check_counts(&rig, "15", 2, 0).await?;
    resume.send(()).map_err(|_| "repair did not pause")?;
    let created = pending.await??;
    assert_ne!(created["box_id"], promoted["box_id"]);
    assert_eq!(response(create(&b_http, &first), 201).await?, created);
    assert_eq!(response(create(&a_http, &second), 201).await?, promoted);
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 3);
    assert_eq!(cache.hget::<_, _, u64>(&limit, "queued_count").await?, 0);
    check_counts(&rig, "15", 3, 0).await?;

    if let Some(result) = proxies.try_join_next() {
        result??;
        return Err("cache proxy closed early".into());
    }
    for (server, api, client) in [(a_http, a_api, a_cache), (b_http, b_api, b_cache)] {
        server.shutdown().await?;
        api.shutdown().await;
        client.close().await?;
    }
    proxies.shutdown().await;
    rig.shutdown().await
}

fn pause_repair(a: TcpListener, b: TcpListener, at: Read) -> (oneshot::Sender<()>, JoinSet<Test>) {
    let (promote, blocked) = oneshot::channel();
    let (resume, paused) = oneshot::channel();
    let mut pause = Some((promote, paused));
    let mut blocked = Some(blocked);
    let mut index_reads = 0;
    let mut proxies = JoinSet::new();
    proxies.spawn(queue::intercept_commands(
        a,
        async move |cmd: &[Vec<u8>]| {
            let stop = match at {
                Read::PendingCount => {
                    // The two pipelines can reach this connection in either order.
                    if (cmd.len() == 2 && cmd[0] == b"HGETALL" && cmd[1].ends_with(b":pending"))
                        || (cmd.len() == 3 && cmd[0] == b"ZSCORE" && cmd[2].ends_with(b":pending"))
                    {
                        index_reads += 1;
                    }
                    index_reads == 2
                }
                Read::Membership => {
                    cmd.len() == 3 && cmd[0] == b"ZSCORE" && !cmd[1].ends_with(b":checks")
                }
            };
            if stop && let Some((promote, paused)) = pause.take() {
                promote.send(()).map_err(|_| "peer promotion ended early")?;
                tokio::time::timeout(Duration::from_secs(2), paused).await??;
            }
            Ok(())
        },
        async |_| Ok(true),
    ));
    proxies.spawn(queue::intercept_writes(b, async move |op: Value| {
        if op["phase"] == "Binding"
            && let Some(blocked) = blocked.take()
        {
            tokio::time::timeout(Duration::from_secs(2), blocked).await??;
        }
        Ok(true)
    }));
    (resume, proxies)
}
