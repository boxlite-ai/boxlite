use super::*;
use cp_contracts::{redis::Key, scheduling::operation_id};
use redis::AsyncCommands;
use std::sync::Arc;
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream},
};

#[derive(Clone, Copy)]
enum Fault {
    Disconnect,
    Full,
    PeerFinished,
    MissingGrant,
}

// Pause or drop a chosen operation write before forwarding it to real Envoy.
pub(super) async fn intercept_writes(
    listener: TcpListener,
    forward_write: impl AsyncFnMut(Value) -> Test<bool>,
) -> Test {
    intercept_commands(listener, async |_| Ok(()), forward_write).await
}

pub(super) async fn intercept_commands(
    listener: TcpListener,
    mut observe: impl AsyncFnMut(&[Vec<u8>]) -> Test,
    mut forward_write: impl AsyncFnMut(Value) -> Test<bool>,
) -> Test {
    let url = url::Url::parse(&std::env::var("CP_VALKEY_URL")?)?;
    assert_eq!(url.host_str(), Some("127.0.0.1"));
    let upstream = url.socket_addrs(|| None)?[0];
    {
        let (mut api, _) = listener.accept().await?;
        let mut envoy = TcpStream::connect(upstream).await?;
        let (mut requests, mut responses) = api.split();
        let (mut replies, mut commands) = envoy.split();
        let mut decoder = Default::default();
        let forward = async {
            loop {
                let frame = redis::parse_redis_value_async(&mut decoder, &mut requests).await?;
                let args: Vec<Vec<u8>> = redis::from_redis_value(&frame)?;
                observe(&args).await?;
                for arg in args.iter().filter(|v| v.starts_with(b"{")) {
                    let Ok(op) = serde_json::from_slice::<Value>(arg) else {
                        continue;
                    };
                    if op.get("phase").is_some() && !forward_write(op).await? {
                        return Test::Ok(());
                    }
                }
                commands
                    .write_all(
                        &redis::cmd(std::str::from_utf8(&args[0])?)
                            .arg(&args[1..])
                            .get_packed_command(),
                    )
                    .await?;
            }
        };
        tokio::select! {
            done = forward => done?,
            _ = tokio::io::copy(&mut replies,&mut responses) => return Err("upstream closed before requeue".into()),
        }
    }
    let (mut api, _) = listener.accept().await?;
    tokio::io::copy_bidirectional(&mut api, &mut TcpStream::connect(upstream).await?).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn interrupted_requeue_cannot_strand_a_keyed_create() -> Test {
    requeue(Fault::Disconnect).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn full_requeue_rejects_the_unplaced_request_without_contacting_runner() -> Test {
    requeue(Fault::Full).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn a_peer_finishing_the_same_rejection_preserves_the_first_http_response() -> Test {
    requeue(Fault::PeerFinished).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn missing_grant_after_declined_candidates_closes_the_attempt_without_submission() -> Test {
    requeue(Fault::MissingGrant).await
}

async fn requeue(fault: Fault) -> Test {
    let rig = Rig::start(
        Resources {
            cpu_milli: 2000,
            mem_mib: 4096,
            disk_bytes: 8 << 30,
        },
        Duration::from_secs(4),
    )
    .await?;
    let listener = TcpListener::bind(support::LOCAL).await?;
    let proxy = format!("redis://{}", listener.local_addr()?);
    let (tx, rx) = tokio::sync::oneshot::channel();
    let (release, ready) = tokio::sync::oneshot::channel();
    let mut hit = Some((tx, ready));
    let mut db = rig.redis.clone();
    let (ranked, selected) = tokio::sync::oneshot::channel();
    let (resume, paused) = tokio::sync::oneshot::channel();
    let mut pause = Some((ranked, paused));
    let environment = rig.cfg.environment.clone();
    let (finished, observed) = tokio::sync::oneshot::channel();
    let mut finished = Some(finished);
    let key = Uuid::new_v4().to_string();
    let op = operation_id(&rig.inventory.org, "owner", Some(&key))?;
    let intercepted = op.clone();
    let task = tokio::spawn(intercept_writes(listener, async move |op: Value| {
        if op["id"] != intercepted {
            return Ok(true);
        }
        if op["phase"] == "Binding"
            && let Some((ranked, paused)) = pause.take()
        {
            ranked.send(()).unwrap();
            paused.await?;
        }
        if op["phase"] == "Waiting"
            && op["attempt"].as_u64().unwrap_or(0) > 0
            && let Some((signal, ready)) = hit.take()
        {
            let _ = signal.send(());
            if matches!(fault, Fault::PeerFinished) {
                ready.await?;
            }
            return Ok(!matches!(fault, Fault::Disconnect));
        }
        if matches!(fault, Fault::PeerFinished) && op["phase"] == "Done" {
            // Let the other API's reconciler commit the cancellation first.
            let record =
                Key::Operation(&operation_slice(&intercepted), &intercepted).name(&environment)?;
            tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    let data: String = db.hget(&record, "data").await?;
                    let current: Value = serde_json::from_str(&data)?;
                    if current["phase"] == "Done" {
                        let _ = finished.take().unwrap().send(current == op);
                        return Test::Ok(());
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await??;
        }
        Ok(true)
    }));
    let (cache, api, http) = api_via(&rig, &proxy).await?;
    let occupied = u64::from(matches!(fault, Fault::Full | Fault::PeerFinished));
    let slice = operation_slice(&op);
    let limit = Key::QueueLimit(&slice, &rig.inventory.org).name(&rig.cfg.environment)?;
    if !matches!(fault, Fault::MissingGrant) {
        grant(&rig, &slice, occupied).await?;
    }
    let request = |url| {
        rig.client
            .post(url)
            .bearer_auth("owner")
            .header("Idempotency-Key", &key)
            .json(&json!({"image":"alpine"}))
    };
    let first = tokio::spawn(request(format!("http://{}/v1/boxes", http.addr())).send());
    tokio::time::timeout(Duration::from_secs(2), selected).await??;
    // A competing Create wins after ranking. Its Stop publishes the release
    // through the same regional stream the replacement request reads.
    let winner = response(
        rig.post("").json(&json!({"image":"alpine","cpus":1.5})),
        201,
    )
    .await?;
    let id = winner["box_id"].as_str().unwrap();
    resume.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), rx).await??;
    if matches!(fault, Fault::PeerFinished) {
        // Cancel the origin's reconciler before it can claim the rejection.
        // Let the HTTP request and draining tasks keep using the same proxy.
        tokio::join!(biased; api.shutdown(), async { release.send(()).unwrap() });
    }
    let first = first.await??;
    if matches!(fault, Fault::PeerFinished) {
        assert!(tokio::time::timeout(Duration::from_secs(1), observed).await??);
    }
    let (status, replay, code) = match fault {
        Fault::Disconnect => (422, 503, "no_capacity"),
        Fault::Full | Fault::PeerFinished => (429, 429, "queue_full"),
        Fault::MissingGrant => (503, 503, "no_capacity"),
    };
    assert_eq!(first.status().as_u16(), status);
    let record = Key::Operation(&slice, &op);
    let mut saved;
    let until = tokio::time::Instant::now() + Duration::from_secs(7);
    loop {
        saved = serde_json::from_str::<Value>(&rig.fields(record).await?["data"])?;
        if saved["phase"] == "Done" || tokio::time::Instant::now() >= until {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert_eq!(
        saved["phase"], "Done",
        "unresolved attempt {} with target {}",
        saved["attempt"], saved["target"]
    );
    assert_eq!(response(request(rig.url()), replay).await?["code"], code);
    if !matches!(fault, Fault::Disconnect) {
        assert_eq!(first.json::<Value>().await?["code"], code);
    }
    // Only the winner was admitted. A lost queue write also requires
    // CloseAttempt, which records the unaccepted operation without a Box.
    let (rows, accepted, closed): (u32, u32, u32) = rig.sqlite()?.query_row(
        "SELECT count(*),
                count(*) FILTER (WHERE box_id = ?1 AND accepted_attempt_no IS NOT NULL),
                count(*) FILTER (WHERE operation_id = ?2 AND closed_through_attempt > 0
                                 AND accepted_attempt_no IS NULL AND box_id IS NULL)
         FROM operation",
        [id, &op],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    assert_eq!(accepted, 1);
    assert_eq!(closed, u32::from(matches!(fault, Fault::Disconnect)));
    assert_eq!(rows, accepted + closed);
    assert_eq!(rig.ledger().await?["holds"], "0");
    assert_eq!(rig.runner.progress().event_seq, 1);
    let count: Option<u64> = rig.redis.clone().hget(&limit, "queued_count").await?;
    if matches!(fault, Fault::MissingGrant) {
        assert_eq!(count, None);
        response(rig.post(&format!("/{id}/stop")), 200).await?;
        assert_eq!(response(request(rig.url()), replay).await?["code"], code);
        let replacement = Uuid::new_v4().to_string();
        response(
            rig.post("")
                .header("Idempotency-Key", replacement)
                .json(&json!({"image":"alpine"})),
            201,
        )
        .await?;
    } else {
        assert_eq!(count, Some(occupied));
    }
    http.shutdown().await?;
    api.shutdown().await;
    cache.close().await?;
    task.abort();
    rig.shutdown().await
}

pub(super) async fn api_via(
    rig: &Rig,
    proxy: &str,
) -> Test<(Arc<cp_valkey::Valkey>, cp_api::Boxes, cp_api::HttpServer)> {
    api_via_pod(rig, proxy, Uuid::new_v4()).await
}

pub(super) async fn api_via_pod(
    rig: &Rig,
    proxy: &str,
    pod: Uuid,
) -> Test<(Arc<cp_valkey::Valkey>, cp_api::Boxes, cp_api::HttpServer)> {
    let cache = Arc::new(cp_valkey::Valkey::connect(proxy, &Default::default()).await?);
    let api = cp_api::Boxes::new(
        rig.cfg.clone(),
        pod,
        rig.db.clone(),
        cache.clone(),
        rig.inventory.clone(),
        rig.commerce.clone(),
    )?;
    let http = cp_api::HttpServer::bind_with_audit(
        support::LOCAL,
        Default::default(),
        api.clone(),
        std::io::sink(),
    )
    .await?;
    Ok((cache, api, http))
}

pub(super) async fn grant(rig: &Rig, bucket: &str, occupied: u64) -> Test<String> {
    let limit = Key::QueueLimit(bucket, &rig.inventory.org).name(&rig.cfg.environment)?;
    rig.redis
        .clone()
        .hset_multiple::<_, _, _, ()>(
            &limit,
            &[
                ("limit_version", 3),
                ("queue_granted", 1),
                ("queued_count", occupied),
            ],
        )
        .await?;
    Ok(limit)
}

pub(super) async fn grant_each_slice(rig: &Rig, occupied: u64) -> Test {
    for slice in queue_slices() {
        grant(rig, &slice, occupied).await?;
    }
    Ok(())
}

pub(super) fn assert_no_submission(rig: &Rig, id: &str) -> Test {
    let submissions: u64 = rig.sqlite()?.query_row(
        "SELECT count(*) FROM operation WHERE operation_id=?",
        [id],
        |r| r.get(0),
    )?;
    assert_eq!(submissions, 0);
    Ok(())
}

pub(super) async fn assert_not_admitted(rig: &Rig, key: &str, pod: Uuid, occupied: u64) -> Test {
    let org = &rig.inventory.org;
    let id = operation_id(org, "owner", Some(key))?;
    let slice = operation_slice(&id);
    assert!(rig.fields(Key::Operation(&slice, &id)).await?.is_empty());
    let limit = rig.fields(Key::QueueLimit(&slice, org)).await?;
    assert_eq!(limit["queued_count"], occupied.to_string());
    let queue = Key::Queue(&slice, &pod.to_string()).name(&rig.cfg.environment)?;
    let mut db = rig.redis.clone();
    assert_eq!(db.zcard::<_, u64>(&queue).await?, occupied);
    assert_eq!(db.zscore::<_, _, Option<u64>>(&queue, &id).await?, None);
    assert_no_submission(rig, &id)?;
    assert_eq!(rig.ledger().await?["holds"], "0");
    assert_eq!(rig.runner.progress().event_seq, 0);
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn zero_or_reduced_queue_grants_reject_new_waiters_without_side_effects() -> Test {
    let rig = Rig::start(
        Resources {
            cpu_milli: 1500,
            mem_mib: 1536,
            disk_bytes: 8 << 30,
        },
        Duration::from_secs(8),
    )
    .await?;
    let slice = "07";
    commerce::plan(&rig, slice, 3).await?;
    let limit = grant(&rig, slice, 0).await?;
    let mut db = rig.redis.clone();
    let mut keys = commerce::keys(&rig, slice);
    let rejected = keys.next().unwrap();
    let submit = |key: &str| {
        rig.post("")
            .header("Idempotency-Key", key)
            .json(&json!({"image":"alpine","cpus":2}))
    };
    let assert_full = async |granted: u64, occupied: u64| -> Test {
        rig.redis
            .clone()
            .hset::<_, _, _, ()>(&limit, "queue_granted", granted)
            .await?;
        let quota = Key::Quota(slice, &rig.inventory.org);
        let before = rig.fields(quota).await?;
        assert_eq!(
            response(submit(&rejected), 429).await?["code"],
            "queue_full"
        );
        assert_not_admitted(&rig, &rejected, rig.pod_uid, occupied).await?;
        assert_eq!(rig.fields(quota).await?, before);
        commerce::check_counts(&rig, slice, 0, 0).await
    };
    assert_full(0, 0).await?;
    // Admit both requests before lowering the grant below real occupancy.
    db.hset::<_, _, _, ()>(&limit, "queue_granted", 2).await?;
    let waiters = [keys.next().unwrap(), keys.next().unwrap()]
        .map(|key| tokio::spawn(response(submit(&key), 503)));
    drop(keys);
    tokio::time::timeout(Duration::from_secs(2), async {
        while db.hget::<_, _, u64>(&limit, "queued_count").await? != 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Test::Ok(())
    })
    .await??;
    assert_full(1, 2).await?;
    for waiter in waiters {
        assert_eq!(waiter.await??["code"], "no_capacity");
    }
    assert_eq!(db.hget::<_, _, u64>(&limit, "queued_count").await?, 0);
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn a_peer_expiring_the_waiter_first_preserves_no_capacity() -> Test {
    let rig = Rig::start(
        Resources {
            cpu_milli: 1500,
            mem_mib: 1536,
            disk_bytes: 8 << 30,
        },
        Duration::from_secs(6),
    )
    .await?;
    let key = Uuid::new_v4().to_string();
    let id = operation_id(&rig.inventory.org, "owner", Some(&key))?;
    let slice = operation_slice(&id);
    let limit = grant(&rig, &slice, 0).await?;
    let record = Key::Operation(&slice, &id).name(&rig.cfg.environment)?;
    let listener = TcpListener::bind(support::LOCAL).await?;
    let proxy = format!("redis://{}", listener.local_addr()?);
    let mut db = rig.redis.clone();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let mut hit = Some(tx);
    let task = tokio::spawn(intercept_writes(listener, async move |op: Value| {
        if op["phase"] == "Cancelling"
            && let Some(tx) = hit.take()
        {
            // Let the peer expire the same queued revision before this write.
            tokio::time::timeout(Duration::from_millis(2400), async {
                loop {
                    let data: String = db.hget(&record, "data").await?;
                    let saved: Value = serde_json::from_str(&data)?;
                    if saved["phase"] == "Done" {
                        let _ = tx.send(saved);
                        return Test::Ok(());
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await??;
        }
        Ok(true)
    }));
    let (cache, api, http) = api_via(&rig, &proxy).await?;
    let request = |url| {
        rig.client
            .post(url)
            .bearer_auth("owner")
            .header("Idempotency-Key", &key)
            .json(&json!({"image":"alpine", "cpus":2}))
    };
    let original = request(format!("http://{}/v1/boxes", http.addr()))
        .send()
        .await?;
    let saved = tokio::time::timeout(Duration::from_secs(3), rx).await??;
    assert_eq!(saved["status"], 503);
    assert_eq!(original.status().as_u16(), 503);
    assert_eq!(original.json::<Value>().await?["code"], "no_capacity");
    assert_eq!(
        response(request(rig.url()), 503).await?["code"],
        "no_capacity"
    );
    assert_eq!(
        rig.redis
            .clone()
            .hget::<_, _, u64>(&limit, "queued_count")
            .await?,
        0
    );
    assert_eq!(rig.runner.progress().event_seq, 0);
    http.shutdown().await?;
    api.shutdown().await;
    cache.close().await?;
    task.abort();
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn missing_grant_without_a_candidate_leaves_the_key_free_to_retry() -> Test {
    let rig = Rig::start(
        Resources {
            cpu_milli: 1500,
            mem_mib: 1536,
            disk_bytes: 8 << 30,
        },
        Duration::from_secs(4),
    )
    .await?;
    let spec = json!({"image":"alpine"});
    let running = response(rig.post("").json(&spec), 201).await?;
    let id = running["box_id"].as_str().unwrap();
    // The second Pod starts with an empty snapshot of a full pool.
    let (peer, http) = rig.peer(rig.cfg.clone()).await?;
    let key = Uuid::new_v4().to_string();
    let op = operation_id(&rig.inventory.org, "owner", Some(&key))?;
    let request = || {
        rig.client
            .post(format!("http://{}/v1/boxes", http.addr()))
            .bearer_auth("owner")
            .header("Idempotency-Key", &key)
            .json(&spec)
    };
    assert_eq!(response(request(), 503).await?["code"], "no_capacity");
    let slice = operation_slice(&op);
    assert!(rig.fields(Key::Operation(&slice, &op)).await?.is_empty());
    assert!(
        rig.fields(Key::QueueLimit(&slice, &rig.inventory.org))
            .await?
            .is_empty()
    );
    assert_eq!(rig.runner.progress().event_seq, 1);
    response(rig.post(&format!("/{id}/stop")), 200).await?;
    let retry = response(request(), 201).await?;
    assert_ne!(retry["box_id"], id);
    assert_eq!(response(request(), 201).await?, retry);
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 2);
    http.shutdown().await?;
    peer.shutdown().await;
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn a_full_creation_queue_cannot_block_available_hosts_or_lifecycle_changes() -> Test {
    let rig = Rig::start(
        Resources {
            cpu_milli: 2000,
            mem_mib: 4096,
            disk_bytes: 8 << 30,
        },
        Duration::from_secs(3),
    )
    .await?;
    grant_each_slice(&rig, 1).await?;
    let key = Uuid::new_v4().to_string();
    let create = || {
        rig.post("")
            .header("Idempotency-Key", &key)
            .json(&json!({"image":"alpine"}))
    };
    let first = response(create(), 201).await?;
    let id = first["box_id"].as_str().unwrap();
    assert_eq!(response(create(), 201).await?, first);
    response(rig.post(&format!("/{id}/stop")), 200).await?;
    response(rig.post(&format!("/{id}/start")), 200).await?;
    response(
        rig.client
            .delete(format!("{}/{id}?force=true", rig.url()))
            .bearer_auth("owner"),
        204,
    )
    .await?;
    assert_eq!(rig.runner.progress().event_seq, 4);
    assert_eq!(rig.ledger().await?["holds"], "0");
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn two_api_pods_share_one_queue_grant_and_only_the_waiter_dispatches() -> Test {
    let rig = Rig::start(
        Resources {
            cpu_milli: 1500,
            mem_mib: 1536,
            disk_bytes: 8 << 30,
        },
        Duration::from_secs(6),
    )
    .await?;
    let spec = json!({"image":"alpine"});
    let first = response(rig.post("").json(&spec), 201).await?;
    let id = first["box_id"].as_str().unwrap();
    let org = &rig.inventory.org;
    let key = Uuid::new_v4().to_string();
    let op = operation_id(org, "owner", Some(&key))?;
    let bucket = &operation_slice(&op);
    let record = Key::Operation(bucket, &op).name(&rig.cfg.environment)?;
    let limit = grant(&rig, bucket, 0).await?;
    let mut db = rig.redis.clone();
    let listener = TcpListener::bind(support::LOCAL).await?;
    let proxy = format!("redis://{}", listener.local_addr()?);
    let (reads, mut observed) = tokio::sync::mpsc::unbounded_channel();
    let watched = record.clone();
    let task = tokio::spawn(intercept_commands(
        listener,
        async move |cmd: &[Vec<u8>]| {
            if cmd.len() == 3
                && cmd[0] == b"HGET"
                && cmd[1] == watched.as_bytes()
                && cmd[2] == b"data"
            {
                let _ = reads.send(());
            }
            Ok(())
        },
        async |_| Ok(true),
    ));
    let (cache, peer, http) = api_via(&rig, &proxy).await?;
    let waiting = tokio::spawn(response(
        rig.client
            .post(format!("http://{}/v1/boxes", http.addr()))
            .bearer_auth("owner")
            .header("Idempotency-Key", &key)
            .json(&spec),
        201,
    ));
    let pod: String = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(pod) = db.hget::<_, _, Option<String>>(&record, "pod").await? {
                return Test::Ok(pod);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    let queue = Key::Queue(bucket, &pod).name(&rig.cfg.environment)?;
    let state: String = db.hget(&record, "data").await?;
    let operation: Value = serde_json::from_str(&state)?;
    assert_eq!(operation["phase"], "Waiting");
    // Discard the pre-admission replay lookup. The waiting Pod must poll
    // its own operation even while there is no new capacity.
    while observed.try_recv().is_ok() {}
    assert!(
        matches!(
            tokio::time::timeout(Duration::from_millis(1500), observed.recv()).await,
            Ok(Some(()))
        ),
        "the waiting Pod never re-read the queued operation"
    );
    let count: u64 = db.hget(&limit, "queued_count").await?;
    let due: Option<u64> = db.zscore(&queue, &op).await?;
    assert_eq!(
        (count, due),
        (
            1,
            Some(
                operation["deadline"].as_u64().unwrap()
                    - rig.cfg.execution_reserve.as_millis() as u64
            )
        )
    );
    let other_key = (1..=1024)
        .map(|i| Uuid::from_u128(i).to_string())
        .find(|k| {
            operation_id(org, "owner", Some(k)).is_ok_and(|id| operation_slice(&id) == *bucket)
        })
        .unwrap();
    let submit = |k: &str| rig.post("").header("Idempotency-Key", k).json(&spec);
    response(submit(&key), 409).await?;
    assert_eq!(
        response(submit(&other_key), 429).await?["code"],
        "queue_full"
    );
    assert_eq!(db.hget::<_, _, u64>(&limit, "queued_count").await?, 1);
    assert_eq!(rig.ledger().await?["holds"], "0");
    response(rig.post(&format!("/{id}/stop")), 200).await?;
    let second = waiting.await??;
    assert_ne!(first["box_id"], second["box_id"]);
    assert_eq!(response(submit(&key), 201).await?, second);
    assert_eq!(db.zcard::<_, u64>(&queue).await?, 0);
    assert_eq!(db.hget::<_, _, u64>(&limit, "queued_count").await?, 0);
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 2);
    http.shutdown().await?;
    peer.shutdown().await;
    cache.close().await?;
    task.abort();
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn a_peer_cleans_an_abandoned_waiter_at_its_queue_deadline_without_dispatch() -> Test {
    let rig = Rig::start(
        Resources {
            cpu_milli: 2000,
            mem_mib: 4096,
            disk_bytes: 8 << 30,
        },
        Duration::from_secs(12),
    )
    .await?;
    // The original Pod cannot place the request. The surviving Pod could,
    // but it must only retire the dead HTTP waiter after its two-second budget.
    let mut cfg = rig.cfg.clone();
    cfg.required_capabilities = vec!["absent".into()];
    cfg.execution_reserve = Duration::from_secs(10);
    let api = cp_api::Boxes::new(
        cfg,
        Uuid::new_v4(),
        rig.db.clone(),
        rig.cache.clone(),
        rig.inventory.clone(),
        rig.commerce.clone(),
    )?;
    let http = cp_api::HttpServer::bind_with_audit(
        support::LOCAL,
        cp_api::Limits {
            timeout: Duration::from_millis(500),
            ..Default::default()
        },
        api.clone(),
        std::io::sink(),
    )
    .await?;
    let key = Uuid::new_v4().to_string();
    let op = operation_id(&rig.inventory.org, "owner", Some(&key))?;
    let bucket = &operation_slice(&op);
    let limit = grant(&rig, bucket, 0).await?;
    let record = Key::Operation(bucket, &op).name(&rig.cfg.environment)?;
    let request = |url| {
        rig.client
            .post(url)
            .bearer_auth("owner")
            .header("Idempotency-Key", &key)
            .json(&json!({"image":"alpine"}))
    };
    response(request(format!("http://{}/v1/boxes", http.addr())), 504).await?;
    http.shutdown().await?;
    api.shutdown().await;
    let mut db = rig.redis.clone();
    let pod: String = db.hget(&record, "pod").await?;
    let queue = Key::Queue(bucket, &pod).name(&rig.cfg.environment)?;
    assert_eq!(db.hget::<_, _, u64>(&limit, "queued_count").await?, 1);
    assert_eq!(db.zcard::<_, u64>(&queue).await?, 1);
    tokio::time::timeout(Duration::from_secs(5), async {
        while db.pttl::<_, i64>(&record).await? < 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Test::Ok(())
    })
    .await??;
    assert_eq!(db.hget::<_, _, u64>(&limit, "queued_count").await?, 0);
    assert_eq!(db.zcard::<_, u64>(&queue).await?, 0);
    assert_eq!(
        response(request(rig.url()), 503).await?["code"],
        "no_capacity"
    );
    assert_eq!(rig.runner.progress().event_seq, 0);
    rig.shutdown().await
}

#[derive(Clone, Copy)]
enum Delay {
    Admission,
    Promotion,
    PeerExpired,
}

// The admission script uses TIME on the queue's shard. Docker's clock
// can lag the test process by more than a tick.
pub(super) async fn wait_for_shard_deadline(
    db: &mut redis::aio::ConnectionManager,
    record: &str,
    due: u64,
) -> Test {
    loop {
        let (seconds, micros): (u64, u64) = redis::cmd("EVAL")
            .arg("return redis.call('time')")
            .arg(1)
            .arg(record)
            .query_async(db)
            .await?;
        let at = seconds * 1_000 + micros / 1_000;
        if at >= due {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(due - at)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn delayed_queue_admission_does_not_record_an_expired_request() -> Test {
    delayed_queue_write(Delay::Admission).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn delayed_queue_promotion_cannot_spend_the_execution_reserve() -> Test {
    delayed_queue_write(Delay::Promotion).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn delayed_queue_promotion_replays_expiry_by_another_api() -> Test {
    delayed_queue_write(Delay::PeerExpired).await
}

async fn delayed_queue_write(delay: Delay) -> Test {
    let mut rig = Rig::start(
        Resources {
            cpu_milli: 1500,
            mem_mib: 1536,
            disk_bytes: 8 << 30,
        },
        Duration::from_secs(6),
    )
    .await?;
    let spec = json!({"image":"alpine"});
    let first = response(rig.post("").json(&spec), 201).await?;
    let id = first["box_id"].as_str().unwrap();
    rig.cfg.execution_reserve = Duration::from_millis(4850);
    let key = Uuid::new_v4().to_string();
    let op = operation_id(&rig.inventory.org, "owner", Some(&key))?;
    let bucket = &operation_slice(&op);
    let record = Key::Operation(bucket, &op).name(&rig.cfg.environment)?;
    let limit = grant(&rig, bucket, 0).await?;
    let listener = TcpListener::bind(support::LOCAL).await?;
    let proxy = format!("redis://{}", listener.local_addr()?);
    let delayed = match delay {
        Delay::Admission => "Waiting",
        _ => "Binding",
    };
    let (hit, paused) = tokio::sync::oneshot::channel();
    let (resume, checked) = tokio::sync::oneshot::channel();
    let mut hit = Some((hit, checked));
    let mut observer = rig.redis.clone();
    let watched = record.clone();
    let task = tokio::spawn(intercept_writes(listener, async move |write: Value| {
        if write["phase"] == delayed
            && let Some((hit, checked)) = hit.take()
        {
            let due = write["queue_deadline"].as_u64().unwrap();
            let now = chrono::Utc::now().timestamp_millis() as u64;
            assert!(due > now);
            tokio::time::sleep(Duration::from_millis(due - now)).await;
            wait_for_shard_deadline(&mut observer, &watched, due).await?;
            if matches!(delay, Delay::PeerExpired) {
                while observer.pttl::<_, i64>(&watched).await? <= 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
            let _ = hit.send(write);
            if matches!(delay, Delay::Promotion) {
                checked.await?;
            }
        }
        Ok(true)
    }));
    let (cache, peer, http) = api_via(&rig, &proxy).await?;
    let request = || {
        rig.client
            .post(format!("http://{}/v1/boxes", http.addr()))
            .bearer_auth("owner")
            .header("Idempotency-Key", &key)
            .json(&spec)
    };
    let waiter = tokio::spawn(request().send());
    let mut db = rig.redis.clone();
    if !matches!(delay, Delay::Admission) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while db.hget::<_, _, u64>(&limit, "queued_count").await? == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Test::Ok(())
        })
        .await??;
        response(rig.post(&format!("/{id}/stop")), 200).await?;
        if matches!(delay, Delay::Promotion) {
            // No peer can expire the waiter while the owner's write is in flight.
            rig.api.shutdown().await;
        }
    }
    let write = tokio::time::timeout(Duration::from_secs(3), paused).await??;
    let pod = write["pod"].as_str().unwrap();
    let queue = Key::Queue(bucket, pod).name(&rig.cfg.environment)?;
    if matches!(delay, Delay::Promotion) {
        // The shard clock passed the deadline. The exit write is still paused.
        let deadline = write["queue_deadline"].as_u64().unwrap();
        assert_eq!(db.zscore::<_, _, u64>(&queue, &op).await?, deadline);
        assert_eq!(db.hget::<_, _, u64>(&limit, "queued_count").await?, 1);
        native::assert_expired_waiter(&rig, &op, pod, deadline).await?;
        resume.send(()).unwrap();
    }
    let reply = waiter.await??;
    assert_eq!(reply.status().as_u16(), 503);
    let body = reply.json::<Value>().await?;
    assert_eq!(body["code"], "no_capacity");
    if matches!(delay, Delay::Admission) {
        assert!(!db.exists::<_, bool>(&record).await?);
    } else {
        assert_eq!(response(request(), 503).await?, body);
        let data: String = db.hget(&record, "data").await?;
        let saved: Value = serde_json::from_str(&data)?;
        assert_eq!(saved["phase"], "Done");
        assert_eq!(saved["attempt"], 0);
    }
    assert_eq!(db.zcard::<_, u64>(&queue).await?, 0);
    assert_eq!(db.hget::<_, _, u64>(&limit, "queued_count").await?, 0);
    assert_eq!(rig.ledger().await?["holds"], "0");
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 1);
    http.shutdown().await?;
    peer.shutdown().await;
    cache.close().await?;
    task.abort();
    rig.shutdown().await
}
