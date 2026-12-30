#[path = "box_lifecycle/cleanup.rs"]
mod cleanup;
#[path = "box_lifecycle/commerce.rs"]
mod commerce;
#[path = "box_lifecycle/control.rs"]
mod control;
#[path = "box_lifecycle/exec.rs"]
mod exec;
#[path = "box_lifecycle/expiry.rs"]
mod expiry;
#[path = "box_lifecycle/ingress.rs"]
mod ingress;
#[path = "box_lifecycle/intent.rs"]
mod intent;
#[path = "box_lifecycle/ledger.rs"]
mod ledger;
#[path = "box_lifecycle/native.rs"]
mod native;
#[path = "box_lifecycle/observation.rs"]
mod observation;
#[path = "box_lifecycle/overcommit.rs"]
mod overcommit;
#[path = "box_lifecycle/queue.rs"]
mod queue;
#[path = "box_lifecycle/recovery.rs"]
mod recovery;
#[path = "box_lifecycle/refresh.rs"]
mod refresh;
mod support;
use cp_contracts::dispatch::Resources;
use serde_json::{Value, json};
use std::{sync::atomic::Ordering, time::Duration};
use support::{Rig, Test, response};
use uuid::Uuid;

fn operation_slice(id: &str) -> String {
    let index = u8::from_str_radix(&id[..1], 16).unwrap();
    format!("{index:02}")
}

fn queue_slices() -> Vec<String> {
    (0..16).map(|i| format!("{i:02}")).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn generated_names_can_be_looked_up_and_explicitly_reused() -> Test {
    let rig = Rig::start(
        Resources {
            cpu_milli: 4000,
            mem_mib: 8192,
            disk_bytes: 64 << 30,
        },
        Duration::from_secs(5),
    )
    .await?;
    let key = Uuid::new_v4().to_string();
    let create = || rig.post("").header("Idempotency-Key", &key);
    let input = json!({"image":"alpine","name":null});
    let first = response(create().json(&input), 201).await?;
    let name = first["name"].as_str().expect("null requests a name");
    let get = |target: &str| {
        rig.client
            .get(format!("{}/{target}", rig.url()))
            .bearer_auth("owner")
    };
    let found = response(get(name), 200).await?;
    assert_eq!(found["box_id"], first["box_id"]);
    assert_eq!(found["name"], name);

    let omitted = create().json(&json!({"image":"alpine"}));
    assert_eq!(
        response(omitted, 409).await?["code"],
        "idempotency_request_mismatch"
    );
    let duplicate = rig.post("").json(&json!({"image":"alpine","name":name}));
    let second = response(duplicate, 201).await?;
    assert_ne!(first["box_id"], second["box_id"]);
    assert_eq!(response(get(name), 409).await?["code"], "invalid_state");
    for created in [&first, &second] {
        let id = created["box_id"].as_str().unwrap();
        let found = response(get(id), 200).await?;
        assert_eq!(found["box_id"], id);
        assert_eq!(found["name"], name);
    }
    assert_eq!(response(create().json(&input), 201).await?, first);
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn start_supplies_the_first_curated_digest() -> Test {
    let rig = Rig::start(
        Resources {
            cpu_milli: 4000,
            mem_mib: 8192,
            disk_bytes: 64 << 30,
        },
        Duration::from_secs(5),
    )
    .await?;
    let create = || rig.post("").json(&json!({"image":"base"}));
    rig.runtime.hide_image.store(true, Ordering::Release);
    let first = response(create(), 201).await?;
    let id = first["box_id"].as_str().unwrap();
    response(rig.post(&format!("/{id}/stop")), 200).await?;
    rig.runtime.hide_image.store(false, Ordering::Release);
    response(rig.post(&format!("/{id}/start")), 200).await?;
    response(create(), 201).await?;
    let images = rig.runtime.images.lock().unwrap().clone();
    assert_eq!(
        images[1],
        format!(
            "{}@sha256:{}",
            images[0].rsplit_once(':').unwrap().0,
            "a".repeat(64)
        )
    );
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn image_catalog_pins_the_second_dispatch_and_excludes_curated_images() -> Test {
    let rig = Rig::start(
        Resources {
            cpu_milli: 8000,
            mem_mib: 16384,
            disk_bytes: 64 << 30,
        },
        Duration::from_secs(5),
    )
    .await?;
    let create = |image: &str| rig.post("").json(&json!({"image":image}));
    let first = response(create("acme/app:v1"), 201).await?;
    let digest = format!("sha256:{}", "a".repeat(64));
    let pinned = format!("docker.io/acme/app@{digest}");
    let second = response(create("docker.io/acme/app:v1"), 201).await?;
    assert_eq!(second["image"], pinned);
    let curated = response(create("base"), 201).await?;
    let reference = curated["image"].as_str().unwrap();
    response(create(reference), 201).await?;
    let actual = rig.runtime.images.lock().unwrap().clone();
    assert_eq!(actual[0], "acme/app:v1");
    assert_eq!(actual[1], pinned);
    assert_eq!(actual[2], reference);
    assert_eq!(
        actual[3],
        format!("{}@{digest}", reference.rsplit_once(':').unwrap().0)
    );
    let data: (i64, i64, i64, String) = sqlx::query_as(
        r#"
        SELECT (SELECT count(*) FROM image WHERE "organizationId"=b.org_id),
            (SELECT count(*) FROM image_tag_event WHERE "imageId"=i.id),
            v."sizeBytes",b.image_digest
        FROM box_lifecycle b JOIN image i ON i."organizationId"=b.org_id AND i.name=b.image_name
        JOIN image_version v ON v."imageId"=i.id AND v.digest=b.image_digest
        WHERE b.box_id=$1"#,
    )
    .bind(first["box_id"].as_str().unwrap())
    .fetch_one(rig.db.pool())
    .await?;
    assert_eq!(data, (1, 1, 1234, digest));
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn create_stop_start_delete_uses_one_journal_and_one_owner() -> Test {
    let rig = Rig::start(
        Resources {
            cpu_milli: 2500,
            mem_mib: 4608,
            disk_bytes: 8 << 30,
        },
        Duration::from_secs(5),
    )
    .await?;
    let key = Uuid::new_v4().to_string();
    let spec = json!({"image":"alpine","cpus":2,"memory_mib":4096,"disk_size_gb":20,"labels":{"team":"api"}});
    let create = || rig.post("").header("Idempotency-Key", &key).json(&spec);
    let first = response(create(), 201).await?;
    let id = first["box_id"].as_str().unwrap();
    let name = first["name"].as_str().expect("Create supplies a Box name");
    assert_ne!(name, id);
    let url = format!("{}/{id}", rig.url());
    assert_eq!(first["status"], "running");
    let read = || rig.client.get(&url).bearer_auth("owner");
    assert_eq!(response(read(), 200).await?["labels"]["team"], "api");
    let ledger = rig.ledger().await?;
    assert_eq!(ledger["held_cpu_milli"], "0");
    assert_eq!(ledger["allocated_cpu_milli"], "2000");
    assert_eq!(ledger["allocated_mem_mib"], "4096");
    assert_eq!(rig.runner.progress().allocated.disk_bytes, 20 << 30);
    assert_eq!(ledger["allocated_disk_bytes"], "0");
    assert_eq!(ledger["held_disk_bytes"], "0");
    assert_eq!(ledger["applied_through"], "1");
    let record = || rig.record(id);
    let (state, box_op_seq, epoch, instance) = record().await?;
    assert_eq!((state.as_str(), box_op_seq, epoch), ("STARTED", 1, 1));
    assert_eq!(response(create(), 201).await?, first);
    response(
        rig.post("")
            .header("Idempotency-Key", &key)
            .json(&json!({"image":"other"})),
        409,
    )
    .await?;
    response(rig.client.delete(&url).bearer_auth("owner"), 409).await?;
    let stop_key = Uuid::new_v4().to_string();
    let stop = || {
        rig.post(&format!("/{id}/stop"))
            .header("Idempotency-Key", &stop_key)
    };
    let stopped = response(stop(), 200).await?;
    assert_eq!(stopped["status"], "stopped");
    assert_eq!(stopped["name"], name);
    let ledger = rig.ledger().await?;
    assert_eq!(ledger["allocated_cpu_milli"], "0");
    assert_eq!(ledger["allocated_disk_bytes"], "0");
    assert_eq!(rig.runner.progress().allocated.disk_bytes, 20 << 30);
    assert_eq!(
        record().await?,
        ("STOPPED".to_owned(), 2, 1, instance.clone())
    );
    let restarted = response(rig.post(&format!("/{id}/start")), 200).await?;
    assert_eq!(restarted["status"], "running");
    assert_eq!(restarted["name"], name);
    assert_eq!(rig.ledger().await?["allocated_disk_bytes"], "0");
    assert_eq!(
        record().await?,
        ("STARTED".to_owned(), 3, 2, instance.clone())
    );
    assert_eq!(response(stop(), 200).await?, stopped);
    assert_eq!(response(read(), 200).await?["status"], "running");
    let delete_key = Uuid::new_v4().to_string();
    let delete = || {
        rig.client
            .delete(format!("{url}?force=true"))
            .bearer_auth("owner")
            .header("Idempotency-Key", &delete_key)
    };
    response(delete(), 204).await?;
    response(delete(), 204).await?;
    response(read(), 404).await?;
    // With no live owner and no cached reply, the primary still decides
    // both exact replay and key reuse against a different Box.
    let stop_id: String = rig.sqlite()?.query_row(
        "SELECT operation_id FROM operation WHERE box_id=? AND kind='STOP'",
        [id],
        |row| row.get(0),
    )?;
    expiry::expire_operation(&rig, &stop_id).await?;
    assert_eq!(response(stop(), 200).await?, stopped);
    let mismatch = rig
        .post("/K7mQ2xP9aB1c/stop")
        .header("Idempotency-Key", &stop_key);
    assert_eq!(
        response(mismatch, 409).await?["code"],
        "idempotency_request_mismatch"
    );
    assert_eq!(record().await?, ("DESTROYED".to_owned(), 4, 2, instance));
    assert_eq!(response(create(), 201).await?, first);
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 2);
    rig.assert_lifecycle_settled(id).await?;
    let (hold, attempt): (String, u32) = rig.sqlite()?.query_row(
        "SELECT hold_id,accepted_attempt_no FROM operation WHERE kind='CREATE' AND box_id=?",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let key = cp_contracts::redis::Key::Hold(&rig.inventory.runner.runner_id, &hold, attempt)
        .name(&rig.cfg.environment)?;
    tokio::time::timeout(Duration::from_secs(2), async {
        use redis::AsyncCommands;
        while rig.redis.clone().pttl::<_, i64>(&key).await? <= 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Test::Ok(())
    })
    .await??;
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn sdk_runs_on_the_typed_path_and_enforces_access_and_input() -> Test {
    use boxlite_rest::{BoxOptions, BoxStatus, BoxliteRestOptions, BoxliteRuntime};
    let rig = Rig::start(
        Resources {
            cpu_milli: 4000,
            mem_mib: 8192,
            disk_bytes: 8 << 30,
        },
        Duration::from_secs(4),
    )
    .await?;
    let request = || rig.client.post(rig.url()).json(&json!({"image":"alpine"}));
    response(request(), 401).await?;
    response(request().bearer_auth("expired"), 401).await?;
    response(request().bearer_auth("reader"), 403).await?;
    for input in [
        json!({"image":"alpine","memory_mib":0}),
        json!({"image":"alpine","privileged":true}),
        json!({"image":"alpine","volumes":[{"source":"/tmp"}]}),
        json!({"rootfs_path":"/tmp"}),
    ] {
        response(rig.post("").json(&input), 400).await?;
    }
    assert_eq!(rig.runner.progress().event_seq, 0);
    let sdk = BoxliteRuntime::rest(
        BoxliteRestOptions::new(format!("http://{}", rig.http.addr())).with_api_key("owner"),
    )?;
    let bx = sdk.create(BoxOptions::default(), None).await?;
    assert_eq!(bx.info().await?.status, BoxStatus::Running);
    let url = format!("{}/{}", rig.url(), bx.id());
    response(rig.client.get(&url).bearer_auth("other"), 404).await?;
    response(
        rig.client.post(format!("{url}/stop")).bearer_auth("other"),
        404,
    )
    .await?;
    response(
        rig.client
            .delete(format!("{url}?force=true"))
            .bearer_auth("other"),
        404,
    )
    .await?;
    response(
        rig.client.post(format!("{url}/stop")).bearer_auth("reader"),
        403,
    )
    .await?;
    response(
        rig.client
            .delete(format!("{url}?force=true&force=false"))
            .bearer_auth("owner"),
        400,
    )
    .await?;
    assert_eq!(rig.runner.progress().event_seq, 1);
    bx.stop().await?;
    assert_eq!(bx.info().await?.status, BoxStatus::Stopped);
    bx.start().await?;
    assert_eq!(bx.info().await?.status, BoxStatus::Running);
    sdk.remove(bx.id().as_ref(), true).await?;
    response(rig.client.get(&url).bearer_auth("reader"), 404).await?;
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn occupied_prefix_waits_for_result_and_later_stop_wins() -> Test {
    let rig = Rig::start(
        Resources {
            cpu_milli: 1500,
            mem_mib: 1536,
            disk_bytes: 8 << 30,
        },
        Duration::from_secs(6),
    )
    .await?;
    rig.runtime.blocked.send_replace(true);
    let key = Uuid::new_v4().to_string();
    let create = || {
        rig.post("")
            .header("Idempotency-Key", &key)
            .json(&json!({"image":"alpine"}))
    };
    let job = tokio::spawn(response(create(), 409));
    rig.wait_until(|| rig.runtime.starts.load(Ordering::Relaxed) == 1)
        .await?;
    let id: String = rig.sqlite()?.query_row(
        "SELECT box_id FROM operation WHERE kind='CREATE'",
        [],
        |r| r.get(0),
    )?;
    let read = || {
        rig.client
            .get(format!("{}/{id}", rig.url()))
            .bearer_auth("owner")
    };
    response(read(), 404).await?;
    assert_eq!(
        response(create(), 409).await?["code"],
        "idempotency_in_progress"
    );
    assert_eq!(rig.runner.progress().event_seq, 1);
    let ledger = rig.ledger().await?;
    assert_eq!(ledger["held_cpu_milli"], "1000");
    assert_eq!(ledger["allocated_cpu_milli"], "0");
    assert_eq!(ledger["applied_through"], "0");
    assert_eq!(ledger["held_disk_bytes"], "0");
    assert_eq!(ledger["allocated_disk_bytes"], "0");
    assert!(!job.is_finished());
    let stop = || rig.post(&format!("/{id}/stop"));
    let follow = tokio::spawn(response(stop(), 200));
    tokio::time::timeout(Duration::from_secs(3),async {
        loop {
            let pending:bool=sqlx::query_scalar("SELECT EXISTS(SELECT FROM box_lifecycle_intent WHERE box_id=$1 AND desired_state='STOPPED')")
                .bind(&id).fetch_one(rig.db.pool()).await?;
            if pending {return Test::Ok(())}
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }).await??;
    rig.runtime.blocked.send_replace(false);
    job.await??;
    assert_eq!(follow.await??["status"], "stopped");
    assert_eq!(response(read(), 200).await?["status"], "stopped");
    response(create(), 409).await?;
    expiry::expire(&rig, &key).await?;
    assert_eq!(response(create(), 409).await?["code"], "stale_box_op_seq");
    assert_eq!(rig.runner.progress().event_seq, 2);
    assert_eq!(rig.ledger().await?["allocated_cpu_milli"], "0");
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn another_api_recovers_after_losing_the_poll_session() -> Test {
    let rig = Rig::start(
        Resources {
            cpu_milli: 2000,
            mem_mib: 4096,
            disk_bytes: 8 << 30,
        },
        Duration::from_secs(3),
    )
    .await?;
    let peer = cp_api::Boxes::new(
        rig.cfg.clone(),
        Uuid::new_v4(),
        rig.db.clone(),
        rig.cache.clone(),
        rig.inventory.clone(),
        rig.commerce.clone(),
    )?;
    let http = cp_api::HttpServer::bind_with_audit(
        support::LOCAL,
        Default::default(),
        peer.clone(),
        std::io::sink(),
    )
    .await?;
    let key = Uuid::new_v4().to_string();
    let request = |url: String| {
        rig.client
            .post(url)
            .bearer_auth("owner")
            .header("Idempotency-Key", &key)
            .json(&json!({"image":"alpine"}))
    };
    rig.runtime.blocked.send_replace(true);
    let first = tokio::spawn(response(
        request(format!("http://{}/v1/boxes", http.addr())),
        422,
    ));
    rig.wait_until(|| rig.runner.progress().event_seq == 1)
        .await?;
    peer.shutdown().await;
    first.await??;
    http.shutdown().await?;
    assert_eq!(rig.ledger().await?["held_cpu_milli"], "1000");
    assert_eq!(
        response(request(rig.url()), 422).await?["code"],
        "idempotency_outcome_unknown"
    );
    rig.runtime.blocked.send_replace(false);
    rig.wait_until(|| {
        let p = rig.runner.progress();
        p.acked_seq == 1 && p.pending_results == 0
    })
    .await?;
    let original = response(request(rig.url()), 201).await?;
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 1);
    assert_eq!(rig.ledger().await?["held_cpu_milli"], "0");
    assert_eq!(rig.ledger().await?["allocated_cpu_milli"], "1000");
    let original_id: String = rig.sqlite()?.query_row(
        "SELECT box_id FROM operation WHERE kind='CREATE'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(original["box_id"], original_id);
    rig.shutdown().await
}

#[path = "../../crates/clients/database/tests/support/mod.rs"]
pub mod pg_fault;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn missing_primary_commit_reply_recovers_original_evidence() -> Test {
    recover_create_after_stop(false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn early_stop_still_suppresses_create_after_commit_reply_loss_and_expiry() -> Test {
    recover_create_after_stop(true).await
}

async fn recover_create_after_stop(early: bool) -> Test {
    use tokio::net::TcpListener;
    let rig = Rig::start(
        Resources {
            cpu_milli: 4000,
            mem_mib: 8192,
            disk_bytes: 8 << 30,
        },
        Duration::from_secs(6),
    )
    .await?;
    let mut url = pg_fault::local_url();
    let primary = std::net::SocketAddr::from(([127, 0, 0, 1], url.port().unwrap()));
    let listener = TcpListener::bind(support::LOCAL).await?;
    url.set_port(Some(listener.local_addr()?.port())).unwrap();
    url.set_query(Some("sslmode=disable"));
    let (resume, hold) = tokio::sync::watch::channel(early);
    let (done, mut shutdown) = tokio::sync::watch::channel(());
    let fault = tokio::spawn(async move {
        let mut clients = tokio::task::JoinSet::new();
        loop {
            let (mut client, _) = tokio::select! {
                _ = shutdown.changed() => break,
                result = listener.accept() => result?,
            };
            let mut gate = hold.clone();
            let mut closed = shutdown.clone();
            clients.spawn(async move {
                let intercepted = tokio::select! {
                    result = pg_fault::forward_until_commit(&mut client, primary) => result?,
                    _ = closed.changed() => false,
                };
                if intercepted {
                    let _ = gate.wait_for(|blocked| !*blocked).await;
                }
                std::io::Result::Ok(intercepted)
            });
        }
        let mut intercepted = 0;
        while let Some(result) = clients.join_next().await {
            intercepted += usize::from(result??);
        }
        std::io::Result::Ok(intercepted)
    });
    let db = cp_database::Database::connect(url.as_str(), &Default::default()).await?;
    let api = cp_api::Boxes::new(
        rig.cfg.clone(),
        Uuid::new_v4(),
        db.clone(),
        rig.cache.clone(),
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
    let key = Uuid::new_v4().to_string();
    let create = |url: String| {
        rig.client
            .post(url)
            .bearer_auth("owner")
            .header("Idempotency-Key", &key)
            .json(&json!({"image":"alpine"}))
    };
    rig.runtime.blocked.send_replace(early);
    let expected = if early { 409 } else { 201 };
    let job = tokio::spawn(response(
        create(format!("http://{}/v1/boxes", http.addr())),
        expected,
    ));
    if early {
        rig.wait_until(|| rig.runtime.starts.load(Ordering::Relaxed) == 1)
            .await?;
        let id: String = rig.sqlite()?.query_row(
            "SELECT box_id FROM operation WHERE kind='CREATE'",
            [],
            |r| r.get(0),
        )?;
        let stop = tokio::spawn(response(rig.post(&format!("/{id}/stop")), 200));
        tokio::time::timeout(Duration::from_secs(2), async {
            while !sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (SELECT FROM box_lifecycle_intent WHERE box_id=$1 AND target_box_op_seq=2)",
            )
            .bind(&id)
            .fetch_one(rig.db.pool())
            .await?
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Test::Ok(())
        })
        .await??;
        rig.runtime.blocked.send_replace(false);
        // Either worker can finish the Stop before the creator observes reply loss.
        assert_eq!(stop.await??["status"], "stopped");
    }
    resume.send_replace(false);
    let first = job.await??;
    if early {
        assert_eq!(first["code"], "stale_box_op_seq");
    } else {
        let id = first["box_id"].as_str().unwrap();
        response(rig.post(&format!("/{id}/stop")), 200).await?;
    }
    http.shutdown().await?;
    api.shutdown().await;
    db.close().await?;
    // End idle relays when the pool closes, even if their sockets have no traffic.
    drop(done);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(4), fault)
            .await
            .expect("commit proxy did not drain")??,
        1
    );
    assert_eq!(response(create(rig.url()), expected).await?, first);
    expiry::expire(&rig, &key).await?;
    assert_eq!(response(create(rig.url()), expected).await?, first);
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM box_lifecycle WHERE org_id=$1::text::uuid")
            .bind(&rig.inventory.org)
            .fetch_one(rig.db.pool())
            .await?;
    assert_eq!(count, 1);
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 1);
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn start_reuses_the_stopped_instance_even_when_create_has_filled_the_host() -> Test {
    let rig = Rig::start(
        Resources {
            cpu_milli: 1500,
            mem_mib: 1536,
            disk_bytes: 8 << 30,
        },
        Duration::from_secs(3),
    )
    .await?;
    queue::grant_each_slice(&rig, 0).await?;
    let create = || rig.post("").json(&json!({"image":"alpine"}));
    let (a, b) = tokio::join!(create().send(), create().send());
    let (a, b) = (a?, b?);
    let (success, busy) = if a.status() == 201 { (a, b) } else { (b, a) };
    assert_eq!(success.status(), 201);
    assert_eq!(busy.status(), 503);
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 1);
    let first = success.json::<Value>().await?["box_id"]
        .as_str()
        .unwrap()
        .to_string();
    response(rig.post(&format!("/{first}/stop")), 200).await?;
    let second = response(create(), 201).await?["box_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(first, second);
    let start = || rig.post(&format!("/{first}/start"));
    assert_eq!(response(start(), 200).await?["box_id"], first);
    assert_eq!(rig.runner.progress().event_seq, 4);
    let ledger = rig.ledger().await?;
    assert_eq!(ledger["holds"], "0");
    assert_eq!(ledger["allocated_cpu_milli"], "2000");
    assert_eq!(ledger["allocated_mem_mib"], "2048");
    assert_eq!(response(create(), 503).await?["code"], "no_capacity");

    // A concurrent Start of the same Box still conflicts during guest startup.
    response(rig.post(&format!("/{first}/stop")), 200).await?;
    rig.runtime.blocked.send_replace(true);
    let job = tokio::spawn(response(start(), 200));
    rig.wait_until(|| rig.runtime.starts.load(Ordering::Relaxed) == 4)
        .await?;
    response(start(), 409).await?;
    assert!(!job.is_finished());
    assert_eq!(rig.ledger().await?["holds"], "0");
    rig.runtime.blocked.send_replace(false);
    assert_eq!(job.await??["box_id"], first);
    assert_eq!(rig.runner.progress().event_seq, 6);
    response(rig.post(&format!("/{second}/stop")), 200).await?;
    assert_eq!(rig.ledger().await?["allocated_cpu_milli"], "1000");
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn registration_and_capacity_reports_are_fenced_and_ordered() -> Test {
    use cp_contracts::dispatch::{
        CapacityEvent, CapacityEventKind, ControlPlaneRequest, ReportCapacityEventsRequest,
        control_plane_request::Msg as Q, control_plane_response::Msg as R,
    };
    let rig = ledger::controlled().await?;
    let peer = cp_rpc::DispatchClient::<ControlPlaneRequest>::new(
        rig.control.addr(),
        rig.cfg.rpc.clone(),
    )?;
    let call = |q| peer.call(ControlPlaneRequest { msg: Some(q) });
    let mut registration = rig.registration();
    let reg_key = || cp_contracts::redis::Key::Registration(&registration.runner_id);
    let reg = rig.fields(reg_key()).await?;
    assert_eq!(reg.get("runner_id"), Some(&registration.runner_id));
    assert_eq!(reg["runner_process_id"], rig.runner.process_id());
    assert_eq!(reg["project_id"], rig.inventory.verified.project_id);
    assert_eq!(reg["zone"], rig.inventory.verified.zone);
    assert_eq!(reg["vm_instance_id"], rig.inventory.verified.vm_instance_id);
    assert_eq!(reg["data_disk_ref"], rig.inventory.verified.data_disk_ref);
    assert!(!reg.contains_key("identity_proof"));
    assert_eq!(reg["control_rev"], "1");
    assert_eq!(rig.runner.progress().control.control_version, 1);
    assert_eq!(reg["tag"], "default");
    assert_eq!(
        reg["physical_disk_bytes"],
        registration.physical.unwrap().disk_bytes.to_string()
    );
    assert_eq!(reg["runtime_version"], registration.runtime_version);
    assert_eq!(reg["rpc_version"], registration.protocol_version);
    assert_eq!(reg["image_digest"], registration.image_digest);
    assert_eq!(reg["binary_digest"], registration.binary_digest);
    assert_eq!(reg["boot_seq"], "1");
    assert_eq!(reg["supported_wire_formats"], r#"["prost-v1"]"#);
    let ledger = rig.ledger().await?;
    assert_eq!(ledger["runner_id"], registration.runner_id);
    assert_eq!(ledger["runner_process_id"], registration.runner_process_id);
    assert_eq!(ledger["region_id"], rig.cfg.region);
    assert_eq!(ledger["applied_through"], "0");
    let mut forged = registration.clone();
    forged.identity_proof.clear();
    assert!(matches!(
        call(Q::RegisterRunner(forged)).await?.msg,
        Some(R::Error(_))
    ));
    let mut reset = registration.clone();
    reset.stream_epoch += 1;
    assert!(matches!(
        call(Q::RegisterRunner(reset)).await?.msg,
        Some(R::Error(_))
    ));
    let first = response(rig.post("").json(&json!({"image":"alpine"})), 201).await?;
    let occupied = rig.runner.progress();
    ledger::publish(&rig, 100, occupied).await?;
    let mut ledger = ledger::adopted(&rig, 100).await?;
    assert_eq!(ledger["sampled_through"], "1");
    assert_eq!(ledger["allocated_cpu_milli"], "1000");
    let (operation_id, hold_id, attempt_no): (String, String, u32) = rig.sqlite()?.query_row(
        "SELECT operation_id,hold_id,accepted_attempt_no FROM operation WHERE kind='CREATE'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let event = CapacityEvent {
        event_seq: 1,
        runner_id: registration.runner_id.clone(),
        runner_process_id: registration.runner_process_id.clone(),
        stream_epoch: registration.stream_epoch,
        ledger_epoch: ledger["ledger_epoch"].parse()?,
        org_id: rig.inventory.org.clone(),
        box_id: first["box_id"].as_str().unwrap().into(),
        operation_id,
        hold_id,
        attempt_no,
        kind: CapacityEventKind::Occupy as i32,
        resources: Some(rig.runner.progress().allocated),
    };
    let report = |e: CapacityEvent, sender: &str| {
        Q::ReportCapacityEvents(ReportCapacityEventsRequest {
            runner_id: e.runner_id.clone(),
            runner_process_id: sender.into(),
            stream_epoch: e.stream_epoch,
            from_seq: e.event_seq,
            events: vec![e],
        })
    };
    // A key in the right slot is insufficient if its record describes another host.
    let mut cache = rig.redis.clone();
    let ledger_key =
        cp_contracts::redis::Key::Ledger(&registration.runner_id).name(&rig.cfg.environment)?;
    for field in ["runner_id", "region_id"] {
        redis::cmd("HSET")
            .arg(&ledger_key)
            .arg(field)
            .arg("wrong")
            .query_async::<()>(&mut cache)
            .await?;
        assert!(
            matches!(
                call(report(event.clone(), &registration.runner_process_id))
                    .await?
                    .msg,
                Some(R::Error(_))
            ),
            "acknowledged another host's {field}"
        );
        redis::cmd("HSET")
            .arg(&ledger_key)
            .arg(field)
            .arg(&ledger[field])
            .query_async::<()>(&mut cache)
            .await?;
    }
    let mut gap = event.clone();
    gap.event_seq = 3;
    gap.kind = CapacityEventKind::Release as i32;
    let mut spoof = gap.clone();
    spoof.event_seq = 2;
    spoof.operation_id = Uuid::new_v4().to_string();
    for (seq, e) in (101..).zip([event.clone(), gap, spoof]) {
        ledger::publish(&rig, seq, occupied).await?;
        let Some(R::ReportCapacityEvents(reply)) =
            call(report(e, &registration.runner_process_id)).await?.msg
        else {
            panic!("missing ack")
        };
        let ack = reply.position.unwrap();
        assert_eq!(ack.acked_seq, 1);
        assert_eq!(ack.ledger_epoch, rig.cfg.ledger_epoch);
        assert_eq!(ack.stream_epoch, registration.stream_epoch);
        // Each heartbeat advances the sample and revision once. Replays,
        // gaps and unrelated operations must leave every other field intact.
        let revision = ledger["revision"].parse::<u64>()?;
        ledger.insert("revision".into(), (revision + 1).to_string());
        ledger.insert("applied_snapshot_seq".into(), seq.to_string());
        assert_eq!(ledger::adopted(&rig, seq).await?, ledger);
    }
    assert!(matches!(
        call(report(event.clone(), "previous")).await?.msg,
        Some(R::Error(_))
    ));
    let id = first["box_id"].as_str().unwrap();
    response(rig.post(&format!("/{id}/stop")), 200).await?;
    response(rig.post(&format!("/{id}/start")), 200).await?;
    let mut stale = event;
    stale.event_seq = 4;
    stale.kind = CapacityEventKind::Release as i32;
    let Some(R::ReportCapacityEvents(reply)) = call(report(stale, &registration.runner_process_id))
        .await?
        .msg
    else {
        panic!("missing ack")
    };
    assert_eq!(
        reply.position.unwrap().acked_seq,
        3,
        "an earlier run cannot release today's occupancy"
    );
    assert_eq!(rig.ledger().await?["allocated_cpu_milli"], "1000");
    let mut next = registration.clone();
    next.runner_process_id = Uuid::new_v4().to_string();
    next.boot_seq += 1;
    next.event_seq = 3;
    let Some(R::RegisterRunner(accepted)) = call(Q::RegisterRunner(next)).await?.msg else {
        panic!("restart rejected")
    };
    assert_eq!(accepted.position.unwrap().acked_seq, 3);
    assert_eq!(
        rig.fields(reg_key()).await?["runner_process_id"],
        accepted.runner_process_id
    );
    assert_eq!(
        rig.ledger().await?["runner_process_id"],
        accepted.runner_process_id
    );
    assert_eq!(rig.ledger().await?["applied_through"], "3");
    registration.event_seq = 3;
    assert!(matches!(
        call(Q::RegisterRunner(registration)).await?.msg,
        Some(R::Error(_))
    ));
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn failed_creation_replays_failure_after_the_release_is_accounted() -> Test {
    let rig = Rig::start(
        Resources {
            cpu_milli: 2000,
            mem_mib: 4096,
            disk_bytes: 8 << 30,
        },
        Duration::from_secs(4),
    )
    .await?;
    rig.runtime.reject.store(true, Ordering::Relaxed);
    let key = Uuid::new_v4().to_string();
    let create = || {
        rig.post("")
            .header("Idempotency-Key", &key)
            .json(&json!({"image":"alpine"}))
    };
    assert_eq!(response(create(), 503).await?["code"], "startup_failed");
    rig.runtime.reject.store(false, Ordering::Relaxed);
    assert_eq!(response(create(), 503).await?["code"], "startup_failed");
    let saved: String =
        sqlx::query_scalar("SELECT state FROM box_lifecycle WHERE org_id=$1::text::uuid")
            .bind(&rig.inventory.org)
            .fetch_one(rig.db.pool())
            .await?;
    assert_eq!(saved, "FAILED");
    let id: String =
        sqlx::query_scalar("SELECT box_id FROM box_lifecycle WHERE org_id=$1::text::uuid")
            .bind(&rig.inventory.org)
            .fetch_one(rig.db.pool())
            .await?;
    let rejected = response(
        rig.post(&format!("/{id}/exec"))
            .json(&json!({"sync":true,"command":"pwd"})),
        503,
    )
    .await?;
    assert_eq!(rejected["code"], "engine_unavailable");
    assert_eq!(rejected["boxId"], id);
    assert_eq!(rejected["recoverable"], false);
    assert!(
        rejected["message"]
            .as_str()
            .unwrap()
            .starts_with("Box state transition failed: ")
    );
    assert!(rejected.get("progress").is_none() && rejected.get("jobStatus").is_none());
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 0);
    let ledger = rig.ledger().await?;
    assert_eq!(ledger["applied_through"], "2");
    assert_eq!(ledger["allocated_disk_bytes"], "0");
    assert_eq!(ledger["holds"], "0");
    assert_eq!(ledger["allocated_cpu_milli"], "0");
    assert_eq!(rig.runner.progress().allocated, Resources::default());
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 0);
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn unreachable_host_keeps_the_hold_until_the_journal_closes_it() -> Test {
    let mut rig = Rig::start(
        Resources {
            cpu_milli: 2000,
            mem_mib: 4096,
            disk_bytes: 8 << 30,
        },
        Duration::from_secs(3),
    )
    .await?;
    let server = rig.server.take().unwrap();
    let addr = server.addr();
    server.shutdown().await?;
    let key = Uuid::new_v4().to_string();
    let create = || {
        rig.post("")
            .header("Idempotency-Key", &key)
            .json(&json!({"image":"alpine"}))
    };
    response(create(), 422).await?;
    assert_eq!(rig.ledger().await?["held_cpu_milli"], "1000");
    assert_eq!(rig.runner.progress().event_seq, 0);
    rig.server = Some(rig.runner.listen(addr).await?);
    tokio::time::timeout(Duration::from_secs(6), async {
        while rig.ledger().await?["holds"] != "0" {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        Test::Ok(())
    })
    .await??;
    let closed: bool = rig.sqlite()?.query_row(
        "SELECT closed_through_attempt>0 AND accepted_attempt_no IS NULL FROM operation",
        [],
        |r| r.get(0),
    )?;
    assert!(closed);
    assert_eq!(rig.runner.progress().event_seq, 0);
    assert_eq!(rig.ledger().await?["allocated_cpu_milli"], "0");
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn no_eligible_runner_removes_only_its_waiter_and_preserves_replay() -> Test {
    use cp_contracts::{redis::Key, scheduling::operation_id};
    use redis::AsyncCommands;
    let rig = Rig::start(
        Resources {
            cpu_milli: 2000,
            mem_mib: 4096,
            disk_bytes: 8 << 30,
        },
        Duration::from_secs(3),
    )
    .await?;
    let mut cfg = rig.cfg.clone();
    cfg.operation_timeout = Duration::from_millis(800);
    cfg.execution_reserve = Duration::from_millis(400);
    cfg.required_capabilities = vec!["absent".into()];
    let (other, http) = rig.peer(cfg).await?;
    let url = format!("http://{}/v1/boxes", http.addr());
    let key = Uuid::new_v4().to_string();
    let org = &rig.inventory.org;
    let op = operation_id(org, "owner", Some(&key))?;
    let slice = operation_slice(&op);
    let limit = queue::grant(&rig, &slice, 0).await?;
    let record = Key::Operation(&slice, &op).name(&rig.cfg.environment)?;
    let submit = || {
        rig.client
            .post(&url)
            .bearer_auth("owner")
            .header("Idempotency-Key", &key)
            .json(&json!({"image":"alpine"}))
    };
    let task = tokio::spawn(response(submit(), 503));
    let mut redis = rig.redis.clone();
    tokio::time::timeout(Duration::from_secs(2), async {
        while !redis.hexists::<_, _, bool>(&record, "pod").await? {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Test::Ok(())
    })
    .await??;
    let pod: String = redis.hget(&record, "pod").await?;
    let queue = Key::Queue(&slice, &pod).name(&rig.cfg.environment)?;
    assert_eq!(redis.zcard::<_, u64>(&queue).await?, 1);
    assert_eq!(redis.hget::<_, _, u64>(&limit, "queued_count").await?, 1);
    assert_eq!(redis.pttl::<_, i64>(&record).await?, -1);
    response(submit(), 409).await?;
    assert_eq!(task.await??["code"], "no_capacity");
    assert_eq!(redis.zcard::<_, u64>(&queue).await?, 0);
    assert_eq!(redis.hget::<_, _, u64>(&limit, "queued_count").await?, 0);
    assert!(redis.pttl::<_, i64>(&record).await? > 86_000_000);
    assert_eq!(rig.runner.progress().event_seq, 0);
    let next = Uuid::new_v4().to_string();
    let spec = json!({"image":"alpine"});
    let created = response(
        rig.post("").header("Idempotency-Key", &next).json(&spec),
        201,
    )
    .await?;
    let replay = rig
        .client
        .post(&url)
        .bearer_auth("owner")
        .header("Idempotency-Key", &next)
        .json(&spec);
    assert_eq!(response(replay, 201).await?, created);
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 1);
    http.shutdown().await?;
    other.shutdown().await;
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn failed_startup_resolves_early_stop_and_releases_the_target() -> Test {
    let rig = Rig::start(
        Resources {
            cpu_milli: 2000,
            mem_mib: 4096,
            disk_bytes: 8 << 30,
        },
        Duration::from_secs(5),
    )
    .await?;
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
    let stop = || {
        rig.post(&format!("/{id}/stop"))
            .header("Idempotency-Key", &stop_key)
    };
    let stopping = tokio::spawn(stop().send());
    let pending = || {
        sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT FROM box_lifecycle_intent WHERE box_id=$1 AND target_box_op_seq=2 AND terminal IS NULL)"
    ).bind(&id).fetch_one(rig.db.pool())
    };
    tokio::time::timeout(Duration::from_secs(2), async {
        while !pending().await? {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Test::Ok(())
    })
    .await??;
    rig.runtime.blocked.send_replace(false);
    let launched = launching.await??;
    let stopped = stopping.await??;
    assert_eq!(
        (launched.status().as_u16(), stopped.status().as_u16()),
        (503, 404)
    );
    assert!(!pending().await?);
    assert_eq!(response(create(), 503).await?["code"], "startup_failed");
    response(stop(), 404).await?;
    assert_eq!(rig.runner.progress().allocated, Resources::default());
    assert_eq!(rig.ledger().await?["applied_through"], "2");
    rig.shutdown().await
}

// Let the real Runner discover a guest-initiated exit. Only the maintenance
// timer advances, so neither journal nor ledger is manufactured by the test.
async fn journal_exit(rig: &Rig, id: &str, seq: u64) -> Test {
    use cp_runner::next::InstanceRuntime;
    rig.wait_until(|| {
        let p = rig.runner.progress();
        p.pending_results == 0 && p.acked_seq == seq - 1
    })
    .await?;
    rig.runtime
        .get(id.to_owned(), true)
        .await
        .unwrap()
        .stop()
        .await
        .unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(61)).await;
    tokio::time::resume();
    rig.wait_until(|| rig.runner.progress().event_seq == seq)
        .await?;
    let local: (String, i64) = rig.sqlite()?.query_row(
        "SELECT state,allocated_cpu_milli FROM instance WHERE box_id=?",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!(local, ("EXITED".into(), 0));
    Ok(())
}

async fn guest_exit(rig: &Rig, id: &str, seq: u64) -> Test {
    journal_exit(rig, id, seq).await?;
    rig.wait_until(|| rig.runner.progress().acked_seq == seq)
        .await?;
    assert_eq!(rig.ledger().await?["allocated_cpu_milli"], "0");
    assert_eq!(rig.ledger().await?["allocated_mem_mib"], "0");
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn stop_after_guest_exit_reuses_the_journaled_compute_release() -> Test {
    let rig = Rig::start(
        Resources {
            cpu_milli: 2500,
            mem_mib: 4096,
            disk_bytes: 20 << 30,
        },
        Duration::from_secs(4),
    )
    .await?;
    let first = response(rig.post("").json(&json!({"image":"alpine"})), 201).await?;
    let id = first["box_id"].as_str().unwrap();
    guest_exit(&rig, id, 2).await?;
    let key = Uuid::new_v4().to_string();
    let stop = || {
        rig.post(&format!("/{id}/stop"))
            .header("Idempotency-Key", &key)
    };
    let stopped = response(stop(), 200).await?;
    assert_eq!(stopped["status"], "stopped");
    assert_eq!(response(stop(), 200).await?, stopped);
    assert_eq!(rig.runner.progress().event_seq, 2);
    assert_eq!(rig.runner.progress().allocated.disk_bytes, 10 << 30);
    response(rig.post(&format!("/{id}/start")), 200).await?;
    assert_eq!(rig.ledger().await?["allocated_cpu_milli"], "1000");
    response(rig.post(&format!("/{id}/stop")), 200).await?;
    assert_eq!(rig.runner.progress().event_seq, 4);
    assert_eq!(rig.ledger().await?["allocated_cpu_milli"], "0");
    rig.shutdown().await
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn force_delete_after_guest_exit_releases_only_the_disk() -> Test {
    let rig = Rig::start(
        Resources {
            cpu_milli: 2500,
            mem_mib: 4096,
            disk_bytes: 20 << 30,
        },
        Duration::from_secs(4),
    )
    .await?;
    let first = response(rig.post("").json(&json!({"image":"alpine"})), 201).await?;
    let id = first["box_id"].as_str().unwrap();
    response(rig.post(&format!("/{id}/stop")), 200).await?;
    response(rig.post(&format!("/{id}/start")), 200).await?;
    guest_exit(&rig, id, 4).await?;
    let url = format!("{}/{id}", rig.url());
    response(
        rig.client
            .delete(format!("{url}?force=true"))
            .bearer_auth("owner"),
        204,
    )
    .await?;
    response(rig.client.get(&url).bearer_auth("owner"), 404).await?;
    rig.wait_until(|| {
        let p = rig.runner.progress();
        p.acked_seq == 5 && p.pending_results == 0
    })
    .await?;
    assert_eq!(rig.runner.progress().allocated, Resources::default());
    let row: (String, i64, i64) = sqlx::query_as(
        "SELECT state,box_op_seq,(SELECT count(*) FROM box_lifecycle_intent WHERE box_id=$1 AND terminal IS NULL)
         FROM box_lifecycle WHERE box_id=$1"
    ).bind(id).fetch_one(rig.db.pool()).await?;
    assert_eq!(row, ("DESTROYED".into(), 4, 0));
    let ledger = rig.ledger().await?;
    assert_eq!(ledger["allocated_cpu_milli"], "0");
    assert_eq!(ledger["allocated_mem_mib"], "0");
    rig.shutdown().await
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn stop_waits_for_exit_evidence_from_its_own_run() -> Test {
    use cp_contracts::redis::Key;
    use redis::AsyncCommands;
    let mut rig = Rig::start(
        Resources {
            cpu_milli: 2500,
            mem_mib: 4096,
            disk_bytes: 20 << 30,
        },
        Duration::from_secs(2),
    )
    .await?;
    observation::withhold_inventory(&mut rig).await?;
    let created = response(rig.post("").json(&json!({"image":"alpine"})), 201).await?;
    let id = created["box_id"].as_str().unwrap();
    guest_exit(&rig, id, 2).await?;
    let url = format!("{}/{id}", rig.url());
    assert_eq!(
        response(rig.client.get(url).bearer_auth("owner"), 200).await?["status"],
        "running"
    );
    let ledger = Key::Ledger(&rig.inventory.runner.runner_id).name(&rig.cfg.environment)?;
    let binding = format!("{ledger}:box:{}:{id}", rig.inventory.org);
    let mut redis = rig.redis.clone();
    let run: u64 = redis.hget(&binding, "run").await?;
    redis.hset::<_, _, _, ()>(&binding, "run", run + 1).await?;
    let key = Uuid::new_v4().to_string();
    let stop = || {
        rig.post(&format!("/{id}/stop"))
            .header("Idempotency-Key", &key)
    };
    assert_eq!(
        response(stop(), 422).await?["code"],
        "idempotency_outcome_unknown"
    );
    assert_eq!(rig.runner.progress().pending_results, 1);
    redis.hset::<_, _, _, ()>(&binding, "run", run).await?;
    rig.wait_until(|| rig.runner.progress().pending_results == 0)
        .await?;
    assert_eq!(response(stop(), 200).await?["status"], "stopped");
    assert_eq!(rig.runner.progress().event_seq, 2);
    assert_eq!(rig.ledger().await?["allocated_cpu_milli"], "0");
    rig.shutdown().await
}
