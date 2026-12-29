use super::*;
use boxlite_rest::{BoxCommand, BoxliteRestOptions, BoxliteRuntime};

async fn setup() -> Test<(Rig, String)> {
    let rig = Rig::start(
        Resources {
            cpu_milli: 8000,
            mem_mib: 16384,
            disk_bytes: 64 << 30,
        },
        Duration::from_secs(8),
    )
    .await?;
    let result = response(
        rig.post("")
            .json(&json!({"image":"alpine","name":"build.test"})),
        201,
    )
    .await?;
    Ok((rig, result["box_id"].as_str().unwrap().to_owned()))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn slow_exec_reader_keeps_its_slot_until_the_write_deadline() -> Test {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (rig, id) = setup().await?;
    let http = cp_api::HttpServer::bind_with_audit(
        support::LOCAL,
        cp_api::Limits {
            requests: 2,
            ..Default::default()
        },
        rig.api.clone(),
        std::io::sink(),
    )
    .await?;
    let root = format!("http://{}/v1/boxes/{id}", http.addr());
    let exec = || {
        rig.client
            .post(format!("{root}/exec"))
            .bearer_auth("owner")
            .json(&json!({"sync":true, "command":"pwd"}))
    };
    let socket = tokio::net::TcpSocket::new_v4()?;
    socket.set_recv_buffer_size(8192)?;
    let mut stalled = socket.connect(http.addr()).await?;
    let data =
        r#"{"command":"large","sync":true,"max_output_bytes":10485760,"timeout_seconds":0.1}"#;
    stalled.write_all(format!(
        "POST /v1/boxes/{id}/exec HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer owner\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{data}",
        data.len()
    ).as_bytes()).await?;
    let mut start = [0; 12];
    tokio::time::timeout(Duration::from_secs(5), stalled.read_exact(&mut start)).await??;
    assert_eq!(&start, b"HTTP/1.1 200");
    assert_eq!(response(exec(), 429).await?["code"], "resource_exhausted");
    response(rig.client.get(&root).bearer_auth("owner"), 200).await?;
    // Don't read or close this socket. The connection task must wake up even
    // when hyper cannot advance the body and a write stays pending.
    tokio::time::sleep(Duration::from_secs(26)).await;
    assert_eq!(response(exec(), 200).await?["stdout"], "1:2");
    let mut partial = Vec::new();
    tokio::time::timeout(Duration::from_secs(4), stalled.read_to_end(&mut partial)).await??;
    assert!(partial.len() < 10 << 20);
    http.shutdown().await?;
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn sync_exec_audits_results_without_recording_arguments_or_output() -> Test {
    let (rig, id) = setup().await?;
    let log = tempfile::NamedTempFile::new()?;
    let http = cp_api::HttpServer::bind_with_audit(
        support::LOCAL,
        Default::default(),
        rig.api.clone(),
        log.reopen()?,
    )
    .await?;
    let url = format!("http://{}/v1/boxes/{id}/exec", http.addr());
    let key = Uuid::new_v4().to_string();
    let request = || {
        rig.client.post(&url).header("Idempotency-Key", &key).json(
            &json!({"sync":true,"command":"private-command","args":["private-arg"],
            "env":{"TOKEN":"private-env"}}),
        )
    };
    let denied = request().send().await?;
    assert_eq!(denied.status(), 401);
    assert_eq!(denied.headers()["www-authenticate"], "Bearer");
    let err: Value = denied.json().await?;
    assert_eq!(err["statusCode"], 401);
    assert_eq!(err["path"], format!("/v1/boxes/{id}/exec"));
    assert!(err["timestamp"].is_string());
    let mut replies = Vec::new();
    for stage in ["exited", "replay"] {
        let response = request()
            .bearer_auth("owner")
            .send()
            .await?
            .error_for_status()?;
        let event = response.headers()["x-request-id"].to_str()?.to_owned();
        let body: Value = response.json().await?;
        let count = body["stdout"].as_str().unwrap().len() + body["stderr"].as_str().unwrap().len();
        replies.push((event, stage, count));
    }
    http.shutdown().await?;
    let log = std::fs::read_to_string(log.path())?;
    for private in ["private-", "diagnostic", "owner", &key] {
        assert!(!log.contains(private));
    }
    let events = log
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(events.len(), 3);
    for (event, stage, bytes) in replies {
        let row = events.iter().find(|e| e["event_id"] == event).unwrap();
        assert_eq!(row["action"], "exec");
        assert_eq!(row["box_id"], id);
        assert_eq!(row["org_id"], rig.inventory.org);
        assert_eq!(row["exec_stage"], stage);
        assert_eq!(row["output_bytes"], bytes);
        assert!(row["elapsed_ms"].is_u64());
    }
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 1);
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn sync_exec_uses_the_sdk_and_checks_write_permission_for_every_post() -> Test {
    let (rig, id) = setup().await?;
    let url = format!("http://{}", rig.http.addr());
    for path in ["/v1/config", "/api/v1/config"] {
        let config = response(rig.client.get(format!("{url}{path}")), 200).await?;
        assert_eq!(config["capabilities"]["sync_exec_enabled"], true);
        assert_eq!(config["capabilities"]["exec_user_enabled"], true);
        assert_eq!(config["capabilities"]["idempotency_key_lifetime"], "PT24H");
    }
    let sdk = BoxliteRuntime::rest(BoxliteRestOptions::new(url.clone()).with_api_key("owner"))?;
    let bx = sdk.get("build.test").await?.unwrap();
    assert_eq!(bx.id().as_str(), id);
    let out = bx
        .exec_sync(BoxCommand::new("example").user("root"))
        .await?;
    assert_eq!(out.stdout, "1:1");
    assert_eq!(out.exit_code, 7);
    assert_eq!(out.stderr, "diagnostic\n\"\\\0");
    let path = format!("{url}/api/v1/default/boxes/build%2Etest");
    let info = response(rig.client.get(&path).bearer_auth("reader"), 200).await?;
    assert_eq!(info["auto_stop"], 0);
    let exec = || rig.client.post(format!("{path}/exec"));
    let body = json!({"sync":true,"command":"example"});
    for (who, status, code) in [
        ("reader", 403, "permission_denied"),
        ("expired", 401, "unauthenticated"),
        ("other", 404, "not_found"),
    ] {
        assert_eq!(
            response(exec().bearer_auth(who).json(&body), status).await?["code"],
            code
        );
    }
    for bad in [
        json!({"command":"example"}),
        json!({"command":"example","sync":false}),
    ] {
        assert_eq!(
            response(exec().bearer_auth("owner").json(&bad), 501).await?["code"],
            "unsupported"
        );
    }
    for bad in [
        json!({"tty":true}),
        json!({"stdin":"x"}),
        json!({"args":[0]}),
        json!({"env":{"key=":"v"}}),
        json!({"timeout_seconds":0.09}),
        json!({"max_output_bytes":1023}),
    ] {
        let mut input = body.clone();
        input
            .as_object_mut()
            .unwrap()
            .extend(bad.as_object().unwrap().clone());
        response(exec().bearer_auth("owner").json(&input), 400).await?;
    }
    response(
        exec().header("content-type", "application/json").body("["),
        400,
    )
    .await?;
    let key = Uuid::new_v4().to_string();
    response(
        exec()
            .bearer_auth("owner")
            .header("idempotency-key", &key)
            .header("idempotency-key", &key)
            .json(&body),
        400,
    )
    .await?;
    response(
        exec()
            .bearer_auth("owner")
            .header("content-encoding", "unsupported")
            .json(&body),
        415,
    )
    .await?;
    response(
        exec()
            .bearer_auth("owner")
            .header("content-type", "application/json; charset=latin1")
            .body(body.to_string()),
        415,
    )
    .await?;
    for path in ["a%2Fb", "%2e%2e%2fetc", "a%00b", "a%252fb"] {
        response(rig.post(&format!("/{path}/exec")).json(&body), 400).await?;
    }
    response(
        exec()
            .header("content-type", "application/json")
            .body(" ".repeat(102401)),
        413,
    )
    .await?;
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 1);
    assert_eq!(rig.runner.progress().event_seq, 1);
    let explicit = format!("{url}/v1/{}/boxes/{id}/exec", rig.inventory.org);
    let result = response(
        rig.client.post(explicit).bearer_auth("owner").json(&body),
        200,
    )
    .await?;
    assert_eq!(result["stdout"], "1:2");
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn sync_exec_replay_binds_the_first_target_and_never_repeats_unknown_work() -> Test {
    let (rig, id) = setup().await?;
    let key = Uuid::new_v4().to_string();
    let input = json!({"command":"example","sync":true,"env":{"BOXLITE_EXECUTOR":"guest"}});
    let post = |name: &str, key: &str| {
        rig.post(&format!("/{name}/exec"))
            .header("Idempotency-Key", key)
    };
    let submit = || post("build.test", &key).json(&input);
    rig.runtime.blocked.send_replace(true);
    let first = tokio::spawn(submit().send());
    rig.wait_until(|| rig.runtime.executions.load(Ordering::SeqCst) == 1)
        .await?;
    assert_eq!(
        response(submit(), 409).await?["code"],
        "idempotency_in_progress"
    );
    rig.runtime.blocked.send_replace(false);
    let original = first.await??.error_for_status()?.bytes().await?;
    assert_eq!(submit().send().await?.bytes().await?, original);
    assert_eq!(
        response(post(&id, &key).json(&input), 409).await?["code"],
        "idempotency_request_mismatch"
    );
    let changed = json!({"command":"example","sync":true,"env":{"BOXLITE_EXECUTOR":"other"}});
    assert_eq!(
        response(post("build.test", &key).json(&changed), 409).await?["code"],
        "idempotency_request_mismatch"
    );
    let missing = Uuid::new_v4().to_string();
    response(post("unknown", &missing).json(&input), 404).await?;
    assert_eq!(
        response(post("unknown", &missing).json(&input), 422).await?["code"],
        "idempotency_outcome_unknown"
    );
    response(post("unknown", &missing).json(&json!({})), 409).await?;
    response(rig.post(&format!("/{id}/stop")), 200).await?;
    assert_eq!(submit().send().await?.bytes().await?, original);
    let stopped = Uuid::new_v4().to_string();
    assert_eq!(
        response(post(&id, &stopped).json(&input), 409).await?["code"],
        "invalid_state"
    );
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 1);
    assert_eq!(rig.runtime.starts.load(Ordering::SeqCst), 1);
    response(rig.post(&format!("/{id}/start")), 200).await?;
    assert_eq!(
        response(post(&id, &stopped).json(&input), 200).await?["stdout"],
        "2:2"
    );
    let large = Uuid::new_v4().to_string();
    let big = || {
        post(&id, &large).json(&json!({"command":"large","sync":true,"max_output_bytes":10485760}))
    };
    assert_eq!(
        response(big(), 200).await?["stdout"]
            .as_str()
            .unwrap()
            .len(),
        10 << 20
    );
    response(big(), 422).await?;
    let other = response(
        rig.post("")
            .json(&json!({"name":"build.test","image":"alpine"})),
        201,
    )
    .await?;
    assert_ne!(other["box_id"], id);
    assert_eq!(response(submit(), 409).await?["code"], "invalid_state");
    rig.client
        .delete(format!("{}/{id}?force=true", rig.url()))
        .bearer_auth("owner")
        .send()
        .await?
        .error_for_status()?;
    assert_eq!(response(submit(), 409).await?["code"], "invalid_state");
    response(post(&id, &stopped).json(&input), 404).await?;
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 3);
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn sync_exec_late_success_replays_on_another_api_after_http_disconnect() -> Test {
    use tokio::io::AsyncWriteExt;
    let (rig, id) = setup().await?;
    let (peer, http) = rig.peer(rig.cfg.clone()).await?;
    let key = Uuid::new_v4();
    let first = r#"{"sync":true,"command":"pwd","env":{"B":"2","A":"1"}}"#;
    let path = format!("/v1/boxes/{id}/exec?x=1&x=2");
    rig.runtime.blocked.send_replace(true);
    let mut socket = tokio::net::TcpStream::connect(rig.http.addr()).await?;
    socket.write_all(format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer owner\r\nContent-Type: application/json\r\nIdempotency-Key: {key}\r\nContent-Length: {}\r\n\r\n{first}",
        first.len()
    ).as_bytes()).await?;
    rig.wait_until(|| rig.runtime.executions.load(Ordering::SeqCst) == 1)
        .await?;
    drop(socket);
    let request = |path: &str| {
        rig.client
            .post(format!("http://{}{path}", http.addr()))
            .bearer_auth("owner")
            .header("idempotency-key", key.to_string())
            .json(&json!({"command":"pwd","env":{"A":"1","B":"2"},"sync":true}))
    };
    assert_eq!(
        response(request(&path), 409).await?["code"],
        "idempotency_in_progress"
    );
    assert_eq!(
        response(request(&path.replace("x=1&x=2", "x=2&x=1")), 409).await?["code"],
        "idempotency_request_mismatch"
    );
    rig.runtime.blocked.send_replace(false);
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let res = request(&path).send().await?;
            if res.status() != 409 {
                assert_eq!(res.status(), 200);
                assert_eq!(res.json::<Value>().await?["stdout"], "1:1");
                break Test::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 1);
    http.shutdown().await?;
    peer.shutdown().await;
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn sync_exec_refreshes_the_launch_and_refuses_old_or_revoked_targets() -> Test {
    use cp_contracts::redis::Key;
    let (rig, id) = setup().await?;
    let exec = || rig.post(&format!("/{id}/exec"));
    let body = json!({"command":"pwd","sync":true,"timeout_seconds":0.1,"max_output_bytes":1024});
    let grant = Uuid::new_v4().to_string();
    let submit = || exec().header("Idempotency-Key", &grant).json(&body);
    sqlx::query("UPDATE box_lifecycle SET usage_epoch=run_epoch+1 WHERE box_id=$1")
        .bind(&id)
        .execute(rig.db.pool())
        .await?;
    assert_eq!(response(submit(), 409).await?["code"], "invalid_state");
    sqlx::query("UPDATE box_lifecycle SET usage_epoch=run_epoch WHERE box_id=$1")
        .bind(&id)
        .execute(rig.db.pool())
        .await?;
    let host = Key::Registration(&rig.inventory.runner.runner_id).name(&rig.cfg.environment)?;
    let mut cache = rig.redis.clone();
    redis::cmd("HSET")
        .arg(&host)
        .arg("supported_wire_formats")
        .arg(r#"["prost-v1"]"#)
        .query_async::<()>(&mut cache)
        .await?;
    assert_eq!(
        response(exec().json(&body), 501).await?["code"],
        "unsupported"
    );
    redis::cmd("HSET")
        .arg(&host)
        .arg("supported_wire_formats")
        .arg(serde_json::to_string(
            &rig.registration().supported_wire_formats,
        )?)
        .query_async::<()>(&mut cache)
        .await?;
    response(rig.post(&format!("/{id}/stop")), 200).await?;
    // Simulate a committed Box from a pool where automatic wake is allowed.
    sqlx::query("UPDATE box_lifecycle SET creation_response=convert_to(jsonb_set(
        convert_from(creation_response,'UTF8')::jsonb,'{body,auto_resume}','true')::text,'UTF8') WHERE box_id=$1")
        .bind(&id).execute(rig.db.pool()).await?;
    for sync in [json!(false), json!("true")] {
        let status = if sync.is_boolean() { 501 } else { 400 };
        response(exec().json(&json!({"command":"pwd","sync":sync})), status).await?;
    }
    assert_eq!(rig.runtime.starts.load(Ordering::SeqCst), 1);
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 0);
    assert_eq!(response(submit(), 200).await?["stdout"], "2:1");
    sqlx::query("UPDATE box_lifecycle SET delete_requested=true WHERE box_id=$1")
        .bind(&id)
        .execute(rig.db.pool())
        .await?;
    response(exec().json(&body), 404).await?;
    response(submit(), 404).await?;
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 1);
    rig.shutdown().await
}
