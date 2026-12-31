use super::*;
use cp_contracts::{redis::Key, scheduling::operation_id};
use redis::AsyncCommands;
use std::collections::HashSet;
use tokio::{
    net::TcpListener,
    sync::{mpsc, oneshot},
};

#[derive(Clone, Copy)]
enum Change {
    Ledger,
    Heartbeat,
    RegistrationDrain,
    ExpiredRoute,
    LedgerProcess,
    PolicyVersion,
    MissingPolicy,
    MissingEncoding,
    MissingEstimate,
    Draining,
    Unhealthy,
    ControlLag,
    LedgerEpoch,
    SnapshotExpired,
    CutAhead,
    Overloaded,
    Replaced,
    Expired,
    LostCapability,
    InsufficientMemory,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn newer_eligible_ledger_does_not_discard_the_selected_runner() -> Test {
    change_before_reservation(Change::Ledger, 201).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn newer_eligible_heartbeat_does_not_discard_the_selected_runner() -> Test {
    change_before_reservation(Change::Heartbeat, 201).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn pre_dispatch_drain_fences_a_ranked_runner() -> Test {
    change_before_reservation(Change::RegistrationDrain, 503).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn pre_dispatch_expiry_requires_reverification() -> Test {
    change_before_reservation(Change::ExpiredRoute, 503).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn pre_dispatch_ledger_process_must_match() -> Test {
    change_before_reservation(Change::LedgerProcess, 503).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn pre_dispatch_policy_advance_rejects_an_outdated_api() -> Test {
    change_before_reservation(Change::PolicyVersion, 503).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn pre_dispatch_requires_the_registered_wire_format() -> Test {
    change_before_reservation(Change::MissingEncoding, 503).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn pre_dispatch_requires_the_ledger_policy() -> Test {
    change_before_reservation(Change::MissingPolicy, 503).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn pre_dispatch_requires_the_complete_sample_estimate() -> Test {
    change_before_reservation(Change::MissingEstimate, 503).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn an_ineligible_new_heartbeat_prevents_submission() -> Test {
    for change in [
        Change::Draining,
        Change::Unhealthy,
        Change::ControlLag,
        Change::LedgerEpoch,
        Change::SnapshotExpired,
        Change::CutAhead,
        Change::Overloaded,
        Change::Replaced,
        Change::Expired,
        Change::LostCapability,
        Change::InsufficientMemory,
    ] {
        change_before_reservation(change, 503).await?;
    }
    Ok(())
}

async fn change_before_reservation(change: Change, expected: u16) -> Test {
    let physical = Resources {
        cpu_milli: 2000,
        mem_mib: 4096,
        disk_bytes: 8 << 30,
    };
    // Keep the injected sample in place until bind.lua checks it. A periodic
    // heartbeat can otherwise replace it or repair a missing ledger field.
    let rig = ledger::controlled_with_capacity(physical).await?;
    let missing = match change {
        Change::MissingEstimate => Some("held_estimate_cpu_milli"),
        Change::MissingPolicy => Some("policy_version"),
        _ => None,
    };
    if let Some(field) = missing {
        assert!(rig.ledger().await?.contains_key(field));
    }
    let listener = TcpListener::bind(support::LOCAL).await?;
    let proxy = format!("redis://{}", listener.local_addr()?);
    let mut db = rig.redis.clone();
    let id = &rig.inventory.runner.runner_id;
    let ledger = Key::Ledger(id).name(&rig.cfg.environment)?;
    let registration = Key::Registration(id).name(&rig.cfg.environment)?;
    let snapshot = Key::Snapshot(id).name(&rig.cfg.environment)?;
    // Advance the selected host after ranking, before each reservation.
    let task = tokio::spawn(queue::intercept_writes(listener, async move |op: Value| {
        if op["phase"] == "Binding" {
            if matches!(change, Change::Ledger) {
                db.hincr::<_, _, _, ()>(&ledger, "revision", 1).await?;
            } else if matches!(change, Change::RegistrationDrain) {
                db.hset::<_, _, _, ()>(&registration, "draining", 1).await?;
            } else if matches!(change, Change::ExpiredRoute) {
                db.hset::<_, _, _, ()>(&registration, "route_until_ms", 1)
                    .await?;
            } else if matches!(change, Change::LedgerProcess) {
                db.hset::<_, _, _, ()>(&ledger, "runner_process_id", Uuid::new_v4().to_string())
                    .await?;
            } else if matches!(change, Change::PolicyVersion) {
                db.hset::<_, _, _, ()>(&ledger, "policy_version", 9).await?;
            } else if let Some(field) = missing {
                db.hdel::<_, _, ()>(&ledger, field).await?;
            } else if matches!(change, Change::MissingEncoding) {
                db.hdel::<_, _, ()>(&registration, "supported_wire_formats")
                    .await?;
            } else {
                let seq = db.hget::<_, _, u64>(&snapshot, "heartbeat_seq").await? + 1;
                db.hset_multiple::<_, _, _, ()>(
                    &snapshot,
                    &[("heartbeat_seq", seq), ("snapshot_seq", seq)],
                )
                .await?;
                match change {
                    Change::Draining => db.hset::<_, _, _, ()>(&snapshot, "draining", 1).await?,
                    Change::Unhealthy => {
                        db.hset::<_, _, _, ()>(&snapshot, "health", "degraded")
                            .await?
                    }
                    Change::ControlLag => {
                        db.hset::<_, _, _, ()>(&snapshot, "applied_control_rev", 0)
                            .await?
                    }
                    Change::LedgerEpoch => {
                        db.hset::<_, _, _, ()>(&snapshot, "ledger_epoch", 0).await?
                    }
                    Change::SnapshotExpired => {
                        db.hset::<_, _, _, ()>(&snapshot, "snapshot_valid_until_ms", 1)
                            .await?
                    }
                    Change::CutAhead => {
                        db.hset_multiple::<_, _, _, ()>(
                            &snapshot,
                            &[("sampled_through", 1), ("event_seq", 1)],
                        )
                        .await?
                    }
                    Change::Expired => {
                        db.hset::<_, _, _, ()>(&snapshot, "heartbeat_at_ms", 0)
                            .await?
                    }
                    Change::Replaced => {
                        db.hset::<_, _, _, ()>(
                            &snapshot,
                            "runner_process_id",
                            Uuid::new_v4().to_string(),
                        )
                        .await?
                    }
                    Change::LostCapability => {
                        db.hset::<_, _, _, ()>(&registration, "capabilities", "[]")
                            .await?;
                        db.hset::<_, _, _, ()>(&snapshot, "capabilities", "[]")
                            .await?;
                    }
                    Change::InsufficientMemory => {
                        db.hset::<_, _, _, ()>(&snapshot, "reserved_mem_mib", 4096)
                            .await?
                    }
                    Change::Overloaded => {
                        db.hset_multiple::<_, _, _, ()>(
                            &snapshot,
                            &[("usage_cpu_milli", 2000), ("usage_mem_mib", 4096)],
                        )
                        .await?
                    }
                    _ => {}
                }
            }
        }
        Ok(true)
    }));
    let (cache, api, http) = queue::api_via(&rig, &proxy).await?;
    let key = Uuid::new_v4().to_string();
    let request = rig
        .client
        .post(format!("http://{}/v1/boxes", http.addr()))
        .bearer_auth("owner")
        .header("Idempotency-Key", &key)
        .json(&json!({"image":"alpine"}));
    response(request, expected).await?;
    let op = operation_id(&rig.inventory.org, "owner", Some(&key))?;
    let slice = operation_slice(&op);
    // Result confirmation is asynchronous after the HTTP response.
    let saved = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let saved: Value =
                serde_json::from_str(&rig.fields(Key::Operation(&slice, &op)).await?["data"])?;
            if saved["phase"] == "Done" {
                return Test::Ok(saved);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    if expected == 201 {
        assert_eq!(saved["attempt"], 1);
        assert_eq!(saved["target"]["runner"], id.as_str());
        assert_eq!(rig.runner.progress().event_seq, 1);
    } else {
        assert!(saved["attempt"].as_u64().unwrap() > 0);
        assert_eq!(rig.runner.progress().event_seq, 0);
    }
    let final_ledger = rig.ledger().await?;
    assert_eq!(final_ledger["holds"], "0");
    if let Some(field) = missing {
        assert!(!final_ledger.contains_key(field));
    }
    http.shutdown().await?;
    api.shutdown().await;
    cache.close().await?;
    task.abort();
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn start_can_run_while_another_api_holds_the_last_create_slot() -> Test {
    let rig = Rig::start(
        Resources {
            cpu_milli: 1500,
            mem_mib: 1536,
            disk_bytes: 8 << 30,
        },
        Duration::from_secs(4),
    )
    .await?;
    let first = response(rig.post("").json(&json!({"image":"alpine"})), 201).await?;
    let id = first["box_id"].as_str().unwrap();
    response(rig.post(&format!("/{id}/stop")), 200).await?;

    // Pause the other API between the host reservation and Runner submission.
    let listener = TcpListener::bind(support::LOCAL).await?;
    let proxy = format!("redis://{}", listener.local_addr()?);
    let (held, ready) = oneshot::channel();
    let (resume, go) = oneshot::channel();
    let mut pause = Some((held, go));
    let task = tokio::spawn(queue::intercept_writes(listener, async move |op: Value| {
        if op["phase"] == "Dispatched"
            && let Some((held, go)) = pause.take()
        {
            held.send(()).unwrap();
            go.await?;
        }
        Ok(true)
    }));
    let (cache, api, http) = queue::api_via(&rig, &proxy).await?;
    let request = rig
        .client
        .post(format!("http://{}/v1/boxes", http.addr()))
        .bearer_auth("owner")
        .json(&json!({"image":"alpine"}));
    let create = tokio::spawn(request.send());
    tokio::time::timeout(Duration::from_secs(2), ready).await??;
    assert_eq!(rig.ledger().await?["held_cpu_milli"], "1000");
    assert_eq!(
        response(rig.post(&format!("/{id}/start")), 200).await?["box_id"],
        id
    );
    let ledger = rig.ledger().await?;
    assert_eq!(ledger["holds"], "1");
    assert_eq!(ledger["held_cpu_milli"], "1000");
    assert_eq!(ledger["held_mem_mib"], "1024");
    assert_eq!(ledger["allocated_cpu_milli"], "1000");
    assert_eq!(ledger["allocated_mem_mib"], "1024");
    resume.send(()).unwrap();
    let second = create.await??;
    assert_eq!(second.status(), 201);
    assert_ne!(second.json::<Value>().await?["box_id"], id);
    // Create can return 201 before its capacity event replaces the hold.
    let create_seq = rig.runner.progress().event_seq;
    rig.wait_until(|| rig.runner.progress().acked_seq == create_seq)
        .await?;
    let ledger = rig.ledger().await?;
    assert_eq!(ledger["holds"], "0");
    assert_eq!(ledger["allocated_cpu_milli"], "2000");
    assert_eq!(ledger["allocated_mem_mib"], "2048");
    http.shutdown().await?;
    api.shutdown().await;
    cache.close().await?;
    task.abort();
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn refreshed_capacity_replaces_all_three_candidates_before_queueing() -> Test {
    let slot = Resources {
        cpu_milli: 1500,
        mem_mib: 1536,
        disk_bytes: 8 << 30,
    };
    let timeout = Duration::from_secs(8);
    let env = Uuid::new_v4().simple().to_string();
    let org = Uuid::new_v4().to_string();
    let mut pool = Vec::new();
    for _ in 0..6 {
        pool.push(Rig::in_pool(slot, timeout, env.clone(), org.clone()).await?);
    }
    let rig = &pool[0];
    let spec = json!({"image":"alpine"});
    let mut occupied = Vec::new();
    for _ in 0..3 {
        let b = response(rig.post("").json(&spec), 201).await?;
        occupied.push(b["box_id"].as_str().unwrap().to_owned());
    }
    let available: HashSet<_> = pool
        .iter()
        .filter(|r| r.runner.progress().event_seq == 0)
        .map(|r| r.inventory.runner.runner_id.clone())
        .collect();
    assert_eq!(available.len(), 3);

    let listener = TcpListener::bind(support::LOCAL).await?;
    let proxy = format!("redis://{}", listener.local_addr()?);
    let (seen, mut choices) = mpsc::unbounded_channel();
    let (go, wait) = oneshot::channel();
    let mut pause = Some(wait);
    let task = tokio::spawn(queue::intercept_writes(listener, async move |op: Value| {
        if op["phase"] == "Binding" {
            seen.send(op["target"]["runner"].as_str().unwrap().to_owned())?;
            if let Some(wait) = pause.take() {
                wait.await?;
            }
        }
        Ok(true)
    }));
    let (cache, api, http) = queue::api_via(rig, &proxy).await?;
    let submit = || {
        rig.client
            .post(format!("http://{}/v1/boxes", http.addr()))
            .bearer_auth("owner")
    };
    // Prime this Pod's replica with a request no host can fit.
    response(submit().json(&json!({"image":"alpine", "cpus":2})), 503).await?;
    let key = Uuid::new_v4().to_string();
    let request = || submit().header("Idempotency-Key", &key).json(&spec);
    let job = tokio::spawn(response(request(), 201));
    let first = tokio::time::timeout(Duration::from_secs(3), choices.recv())
        .await?
        .unwrap();

    // Another API fills the three selected hosts and frees the other three.
    // Only the test Pod's first binding write is paused.
    for _ in 0..3 {
        response(rig.post("").json(&spec), 201).await?;
    }
    for id in occupied {
        response(rig.post(&format!("/{id}/stop")), 200).await?;
    }
    go.send(()).unwrap();
    let created = job.await??;
    let mut tried = vec![first];
    while let Ok(id) = choices.try_recv() {
        tried.push(id);
    }
    assert!((4..=6).contains(&tried.len()), "{tried:?}");
    assert_eq!(
        tried[..3].iter().cloned().collect::<HashSet<_>>(),
        available
    );
    assert!(tried[3..].iter().all(|id| !available.contains(id)));
    let op = operation_id(&org, "owner", Some(&key))?;
    let slice = operation_slice(&op);
    let saved: Value =
        serde_json::from_str(&rig.fields(Key::Operation(&slice, &op)).await?["data"])?;
    assert_eq!(saved["target"]["runner"], tried.last().unwrap().as_str());
    assert!(rig.fields(Key::QueueLimit(&slice, &org)).await?.is_empty());
    assert_eq!(response(request(), 201).await?, created);
    assert_eq!(
        pool.iter()
            .map(|r| r.runtime.starts.load(Ordering::Relaxed))
            .sum::<usize>(),
        7
    );
    http.shutdown().await?;
    api.shutdown().await;
    cache.close().await?;
    task.abort();
    for runner in pool {
        runner.shutdown().await?;
    }
    Ok(())
}
