use super::*;
use boxlite_rest::{BoxCommand, BoxliteRestOptions, BoxliteRuntime};

#[path = "exec_cache.rs"]
mod cache;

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
async fn asynchronous_sessions_share_wake_and_routing_without_holding_command_slots() -> Test {
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::{
        connect_async,
        tungstenite::{Error, Message, client::IntoClientRequest},
    };
    let (rig, id) = setup().await?;
    response(rig.post(&format!("/{id}/stop")), 200).await?;
    allow_wake(&rig, &id).await?;
    let url = format!("{}/{id}/executions", rig.url());
    let list = rig.client.get(&url).bearer_auth("reader");
    assert_eq!(response(list, 200).await?, json!({"executions":[]}));
    assert_eq!(rig.runtime.starts.load(Ordering::SeqCst), 1);
    let key = Uuid::new_v4().to_string();
    let launch = || {
        rig.post(&format!("/{id}/exec"))
            .header("idempotency-key", &key)
    };
    let request = json!({"command":"cat","sync":false});
    let handle = response(launch().json(&request), 201).await?;
    assert_eq!(response(launch().json(&request), 201).await?, handle);
    response(launch().json(&json!({"command":"cat","sync":true})), 409).await?;
    assert_eq!(rig.runtime.starts.load(Ordering::SeqCst), 2);
    let exec = handle["execution_id"].as_str().unwrap();
    let attach = |name: &str, token: &str| {
        let mut req = format!(
            "ws://{}/v1/boxes/{name}/executions/{exec}/attach",
            rig.http.addr()
        )
        .into_client_request()
        .unwrap();
        req.headers_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
        connect_async(req)
    };
    for (token, status) in [("reader", 403), ("other", 404), ("expired", 401)] {
        let Err(Error::Http(error)) = attach(&id, token).await else {
            panic!("unexpected upgrade")
        };
        assert_eq!(error.status(), status);
        assert!(error.headers().contains_key("x-boxlite-error-code"));
    }
    let (mut ws, _) = attach(&id, "owner").await?;
    let Err(Error::Http(conflict)) = attach("build.test", "owner").await else {
        panic!("duplicate reader")
    };
    assert_eq!(conflict.status(), 409);
    for _ in 0..9 {
        response(
            rig.post(&format!("/{id}/exec"))
                .json(&json!({"command":"cat"})),
            201,
        )
        .await?;
    }
    let sync = rig
        .post(&format!("/{id}/exec"))
        .json(&json!({"command":"pwd","sync":true}));
    assert_eq!(response(sync, 200).await?["stdout"], "2:11");
    for (token, status) in [("reader", 403), ("owner", 400)] {
        response(
            rig.client
                .post(format!("{url}/{exec}/signal"))
                .bearer_auth(token)
                .json(&json!({"signal":9})),
            status,
        )
        .await?;
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        ws.send(Message::Text(r#"{"type":"signal","sig":9}"#.into()))
            .await?;
        let error = ws.next().await.ok_or("missing refusal")??.into_text()?;
        assert_eq!(serde_json::from_str::<Value>(&error)?["type"], "error");
        ws.send(Message::Binary(vec![1, 2, 3])).await?;
        assert_eq!(ws.next().await.ok_or("no echo")??.into_data(), [1, 1, 2, 3]);
        response(rig.post(&format!("/{id}/stop")), 200).await?;
        assert!(!matches!(
            ws.next().await,
            Some(Ok(Message::Binary(_) | Message::Text(_)))
        ));
        Test::Ok(())
    })
    .await??;
    response(rig.post(&format!("/{id}/start")), 200).await?;
    response(
        rig.client.get(format!("{url}/{exec}")).bearer_auth("owner"),
        404,
    )
    .await?;
    assert_eq!(response(launch().json(&request), 201).await?, handle);
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 11);
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn sync_exec_validation_preserves_public_diagnostics() -> Test {
    let (rig, id) = setup().await?;
    let exec = || rig.post(&format!("/{id}/exec"));
    for (field, message) in [
        (json!({"command":null}), "command must not be empty"),
        (json!({"tty":true}), "exec_sync does not support tty"),
        (
            json!({"stdin":""}),
            "stdin is not supported for synchronous exec",
        ),
        (
            json!({"timeout_seconds":301}),
            "timeout_seconds must be between 0.1 and 300.0",
        ),
        (
            json!({"max_output_bytes":0}),
            "max_output_bytes must be between 1024 and 10485760",
        ),
        (
            json!({"args":["a\0b"]}),
            "boxlite: args must not contain NUL bytes (code=5)",
        ),
    ] {
        let mut body = json!({"sync":true,"command":"pwd"});
        body.as_object_mut()
            .unwrap()
            .extend(field.as_object().unwrap().clone());
        let error = response(exec().json(&body), 400).await?;
        assert_eq!(
            error,
            json!({"error":"Bad Request","code":"invalid_argument","message":message})
        );
    }
    let body = json!({"sync":true,"command":"pwd"});
    let error = response(exec().header("Idempotency-Key", "invalid").json(&body), 400).await?;
    assert_eq!(error["message"], "Idempotency-Key must be a single UUID");
    assert_eq!(error["statusCode"], 400);
    assert!(error.get("boxId").is_none());
    response(rig.post(&format!("/{id}/stop")), 200).await?;
    let stopped = response(exec().json(&body), 409).await?;
    assert_eq!(
        stopped["message"],
        format!("Box {id} is not running and auto-resume is disabled; start it first")
    );
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 0);
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn sync_exec_type_errors_name_the_field_without_echoing_its_value() -> Test {
    let (rig, id) = setup().await?;
    for (field, value, actual, expected) in [
        ("timeout_seconds", json!(true), "bool", "float64"),
        ("max_output_bytes", json!(1024.1), "number 1024.1", "int"),
        ("command", json!(false), "bool", "string"),
        ("args", json!(true), "bool", "[]string"),
        ("env", json!([]), "array", "map[string]string"),
        ("user", json!({}), "object", "string"),
        ("working_dir", json!([]), "array", "string"),
        ("stdin", json!({}), "object", "string"),
        ("args", json!([123]), "number", "string"),
        (
            "env",
            json!({"TOKEN":{"private":"value"}}),
            "object",
            "string",
        ),
        ("tty", json!("private"), "string", "bool"),
        ("sync", json!("private"), "string", "bool"),
    ] {
        let mut body = json!({"sync":true,"command":"pwd"});
        body[field] = value;
        let err = response(rig.post(&format!("/{id}/exec")).json(&body), 400).await?;
        assert_eq!(err["code"], "invalid_argument");
        assert_eq!(
            err["message"],
            format!(
                "invalid request: json: cannot unmarshal {actual} into Go struct field ExecRequest.{field} of type {expected}"
            )
        );
        assert!(err.get("boxId").is_none());
    }
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 0);
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn sync_exec_identifies_the_box_while_a_start_is_pending() -> Test {
    let (rig, id) = setup().await?;
    response(rig.post(&format!("/{id}/stop")), 200).await?;
    rig.runtime.blocked.send_replace(true);
    let start = tokio::spawn(response(rig.post(&format!("/{id}/start")), 200));
    rig.wait_until(|| rig.runtime.starts.load(Ordering::SeqCst) == 2)
        .await?;
    let get = response(
        rig.client
            .get(format!("{}/build.test", rig.url()))
            .bearer_auth("reader"),
        404,
    )
    .await?;
    let error = response(
        rig.post("/build.test/exec")
            .json(&json!({"sync":true,"command":"pwd"})),
        409,
    )
    .await?;
    rig.runtime.blocked.send_replace(false);
    start.await??;
    assert_eq!(get["boxId"], id);
    assert_eq!(get["message"], "not_found");
    assert_eq!(error["code"], "invalid_state");
    assert_eq!(error["boxId"], id);
    assert_eq!(
        error["message"],
        format!("Box {id} state change is already in progress")
    );
    assert!(error.get("recoverable").is_none());
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 0);
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn sync_exec_distinguishes_instance_lookup_timeout_from_command_timeout() -> Test {
    let (rig, id) = setup().await?;
    rig.runtime.stall_handle_once.store(true, Ordering::Relaxed);
    let error = response(
        rig.post(&format!("/{id}/exec"))
            .json(&json!({"sync":true,"command":"pwd","timeout_seconds":0.1})),
        504,
    )
    .await?;
    assert_eq!(error["code"], "timeout");
    assert_ne!(error["message"], "execution timed out");
    assert!(error.get("boxId").is_none() && error.get("path").is_none());
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 0);
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn sync_exec_runner_connection_failure_uses_the_gateway_response() -> Test {
    let (mut rig, id) = setup().await?;
    rig.server.take().unwrap().shutdown().await?;
    let error = response(
        rig.post(&format!("/{id}/exec"))
            .json(&json!({"sync":true,"command":"pwd"})),
        502,
    )
    .await?;
    assert_eq!(
        error,
        json!({"code":"upstream_unavailable","error":"Bad Gateway","message":"Failed to reach Runner"})
    );
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 0);
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn sync_exec_reuses_the_only_connection_in_a_one_slot_pool() -> Test {
    use cp_contracts::dispatch::{RunnerRequest, runner_request::Msg};
    use std::sync::{Arc, Once, atomic::AtomicUsize};

    let (mut rig, id) = setup().await?;
    let listener = rig.server.take().unwrap();
    let addr = listener.addr();
    listener.shutdown().await?;
    let runner = rig.runner.clone();
    let connections = Arc::new(AtomicUsize::new(0));
    let count = connections.clone();
    rig.server = Some(
        cp_rpc::Server::dispatch(addr, rig.cfg.rpc.clone(), move || {
            let session = runner.session();
            let first = Arc::new(Once::new());
            let count = count.clone();
            move |request: RunnerRequest| {
                if matches!(request.msg, Some(Msg::Exec(_))) {
                    first.call_once(|| {
                        count.fetch_add(1, Ordering::SeqCst);
                    });
                }
                let session = session.clone();
                async move { Ok(session.call(request).await) }
            }
        })
        .await?,
    );
    let mut cfg = rig.cfg.clone();
    cfg.rpc.connections = 1;
    let (api, http) = rig.peer(cfg).await?;
    let url = format!("http://{}/v1/boxes/{id}/exec", http.addr());
    for _ in 0..2 {
        let req = rig.client.post(&url).bearer_auth("owner");
        response(req.json(&json!({"sync":true,"command":"pwd"})), 200).await?;
    }
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 2);
    assert_eq!(connections.load(Ordering::SeqCst), 1);
    http.shutdown().await?;
    api.shutdown().await;
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn sync_exec_preserves_success_diagnostics_across_chunks_and_replay() -> Test {
    let (rig, id) = setup().await?;
    let diagnostic = "é\n\0".repeat(17_000);
    *rig.runtime.exec_diagnostic.lock().unwrap() = Some(diagnostic.clone());
    let key = Uuid::new_v4().to_string();
    for _ in 0..2 {
        let result = response(
            rig.post(&format!("/{id}/exec"))
                .header("Idempotency-Key", &key)
                .json(&json!({"sync":true,"command":"pwd","max_output_bytes":1024})),
            200,
        )
        .await?;
        let received = result["error_message"].as_str().unwrap();
        assert_eq!(received.len(), diagnostic.len());
        assert_eq!(received, diagnostic);
    }
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 1);
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn sync_exec_cannot_replay_a_result_that_exceeds_the_output_reservation() -> Test {
    let (rig, id) = setup().await?;
    *rig.runtime.exec_diagnostic.lock().unwrap() = Some("x".repeat(256 << 10));
    let key = Uuid::new_v4().to_string();
    for code in ["upstream_unavailable", "idempotency_outcome_unknown"] {
        let res = rig
            .post(&format!("/{id}/exec"))
            .header("Idempotency-Key", &key)
            .json(&json!({"sync":true,"command":"pwd","max_output_bytes":1024}))
            .send()
            .await?;
        assert_eq!(res.status(), 503);
        let error: Value = res.json().await?;
        assert_eq!(error["code"], code);
        assert!(error.get("error_message").is_none());
    }
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 1);
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn sync_exec_runtime_shutdown_preserves_the_public_diagnostic() -> Test {
    let (rig, id) = setup().await?;
    *rig.runtime.exec_failure.lock().unwrap() =
        Some(boxlite_rest::BoxliteError::Portal("runtime closed".into()));
    let err = response(
        rig.post(&format!("/{id}/exec"))
            .json(&json!({"sync":true,"command":"pwd"})),
        503,
    )
    .await?;
    assert_eq!(err["code"], "upstream_unavailable");
    assert_eq!(err["message"], "boxlite: runtime closed (code=4)");
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn sync_exec_missing_assigned_instance_is_a_runner_error() -> Test {
    let (rig, id) = setup().await?;
    rig.runtime.miss_handle_once.store(true, Ordering::Relaxed);
    let result = response(
        rig.post(&format!("/{id}/exec"))
            .json(&json!({"sync":true,"command":"pwd"})),
        502,
    )
    .await?;
    assert_eq!(
        result,
        json!({"code":"upstream_unavailable","error":"Bad Gateway",
        "message":"assigned box missing from runner"})
    );
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 0);
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn sync_exec_keeps_runtime_error_classes_and_only_hints_transient_outages() -> Test {
    use boxlite_rest::BoxliteError as E;
    let (rig, id) = setup().await?;
    let body = json!({"sync":true,"command":"pwd","user":"nobody"});
    for (failure, status, code, transient) in [
        (
            E::Network("secret".into()),
            503,
            "network_unavailable",
            false,
        ),
        (
            E::ResourceExhausted("secret".into()),
            429,
            "resource_exhausted",
            false,
        ),
        (
            E::ResourceExhausted("guest busy".into()),
            503,
            "upstream_unavailable",
            true,
        ),
        (E::Database("secret".into()), 503, "database_error", true),
        (E::Engine("secret".into()), 503, "engine_unavailable", true),
        (E::Rpc("secret".into()), 503, "upstream_unavailable", true),
        (E::Config("secret".into()), 500, "config_error", false),
        (E::Storage("secret".into()), 500, "storage_error", false),
        (
            E::MetadataError("secret".into()),
            500,
            "metadata_error",
            false,
        ),
        (E::Image("secret".into()), 422, "image_pull_failed", false),
        (
            E::Internal("I/O error: timed out secret".into()),
            500,
            "internal",
            false,
        ),
        (
            E::Execution("secret".into()),
            422,
            "execution_failed",
            false,
        ),
        (E::Stopped("secret".into()), 409, "stopped", false),
        (
            E::InvalidState("secret".into()),
            409,
            "invalid_state",
            false,
        ),
        (
            E::InvalidArgument("User 'nobody' not found in /secret/etc/passwd".into()),
            400,
            "invalid_argument",
            false,
        ),
    ] {
        *rig.runtime.exec_failure.lock().unwrap() = Some(failure);
        let response = rig.post(&format!("/{id}/exec")).json(&body).send().await?;
        assert_eq!(response.status(), status, "{code}");
        assert_eq!(
            response
                .headers()
                .get("retry-after")
                .map(|v| v.to_str().unwrap()),
            transient.then_some("5"),
            "{code}"
        );
        let error: Value = response.json().await?;
        assert_eq!(error["code"], code);
        assert_ne!(error["message"], code);
        assert!(error.get("path").is_none() && error.get("boxId").is_none());
        assert!(!error.to_string().contains("secret"));
        if code == "invalid_argument" {
            assert!(
                error["message"]
                    .as_str()
                    .unwrap()
                    .contains("User 'nobody' not found")
            );
        }
    }
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn sync_exec_unsupported_keeps_the_key_without_dispatching_again() -> Test {
    let (rig, id) = setup().await?;
    for sync in [true, false] {
        let key = Uuid::new_v4().to_string();
        let send = || {
            rig.post(&format!("/{id}/exec"))
                .header("Idempotency-Key", &key)
                .json(&json!({"command":"pwd","sync":sync}))
        };
        *rig.runtime.exec_failure.lock().unwrap() =
            Some(boxlite_rest::BoxliteError::Unsupported("secret".into()));
        assert_eq!(response(send(), 501).await?["code"], "unsupported");
        let retry = send().send().await?;
        assert_eq!(retry.status(), 503);
        assert!(!retry.headers().contains_key("retry-after"));
        let error: Value = retry.json().await?;
        assert_eq!(error["code"], "idempotency_outcome_unknown");
        assert!(
            error["message"]
                .as_str()
                .unwrap()
                .contains("not executed again")
        );
        assert_eq!(
            rig.runtime.executions.load(Ordering::SeqCst),
            if sync { 1 } else { 2 }
        );
    }
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn slow_exec_reader_keeps_its_slot_until_the_write_deadline() -> Test {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (rig, id) = setup().await?;
    let log = tempfile::NamedTempFile::new()?;
    let http = cp_api::HttpServer::bind_with_audit(
        support::LOCAL,
        cp_api::Limits {
            requests: 2,
            ..Default::default()
        },
        rig.api.clone(),
        log.reopen()?,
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
    let events = std::fs::read_to_string(log.path())?
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<Result<Vec<_>, _>>()?;
    let writes: Vec<_> = events
        .iter()
        .filter(|e| e["exec_stage"] == "exited")
        .map(|e| (&e["output_bytes"], &e["response_write"]))
        .collect();
    assert_eq!(writes.len(), 2);
    for (bytes, result) in writes {
        if bytes.as_u64().unwrap() >= 10 << 20 {
            assert_eq!(result, "incomplete");
        } else {
            assert_eq!(result, "flushed");
        }
    }
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn exec_audits_results_without_recording_arguments_or_output() -> Test {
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
        rig.client
            .post(&url)
            .header("Idempotency-Key", &key)
            .header(
                "traceparent",
                "00-0123456789abcdef0123456789abcdef-0123456789abcdef-01",
            )
            .json(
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
    let async_key = Uuid::new_v4().to_string();
    for _ in 0..2 {
        let call = rig
            .client
            .post(&url)
            .bearer_auth("owner")
            .header("Idempotency-Key", &async_key)
            .json(&json!({"command":"private-async"}));
        response(call, 201).await?;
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
    assert_eq!(events.len(), 5);
    let asynchronous: Vec<_> = events
        .iter()
        .filter(|row| row["http_status"] == 201)
        .collect();
    assert_eq!(asynchronous.len(), 2);
    assert!(
        asynchronous
            .iter()
            .all(|row| row["output_bytes"] == 0 && row["response_write"] == "flushed")
    );
    assert!(
        asynchronous
            .iter()
            .any(|row| row["exec_stage"] == "started")
    );
    assert!(asynchronous.iter().any(|row| row["exec_stage"] == "replay"));
    assert_eq!(events[0]["error_code"], "unauthenticated");
    let mut operation = None;
    for (event, stage, bytes) in replies {
        let row = events.iter().find(|e| e["event_id"] == event).unwrap();
        assert_eq!(row["action"], "exec");
        assert_eq!(row["box_id"], id);
        assert_eq!(row["org_id"], rig.inventory.org);
        assert_eq!(row["exec_stage"], stage);
        assert_eq!(row["response_write"], "flushed");
        assert_eq!(row["trace_id"], "0123456789abcdef0123456789abcdef");
        let id = row["operation_id"].as_str().unwrap();
        assert_eq!(*operation.get_or_insert(id), id);
        assert_eq!(row["output_bytes"], bytes);
        assert!(row["elapsed_ms"].is_u64());
    }
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 2);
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
    for asynchronous in [
        json!({"command":"example"}),
        json!({"command":"example","sync":false}),
    ] {
        response(exec().bearer_auth("reader").json(&asynchronous), 403).await?;
    }
    for bad in [
        json!({"tty":true}),
        json!({"stdin":"x"}),
        json!({"args":[0]}),
        json!({"env":{"key\0":"v"}}),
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
    for name in ["", "key="] {
        let key = Uuid::new_v4().to_string();
        let bad = json!({"sync":true,"command":"example","env":{(name):"secret"}});
        let submit = || {
            exec()
                .bearer_auth("owner")
                .header("idempotency-key", &key)
                .json(&bad)
        };
        assert_eq!(response(submit(), 500).await?["code"], "internal");
        assert_eq!(
            response(submit(), 503).await?["code"],
            "idempotency_outcome_unknown"
        );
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
async fn sync_exec_replays_complete_results_but_binds_retries_to_the_original_box() -> Test {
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
    let retry_key = Uuid::new_v4().to_string();
    let retry = || post("build.test", &retry_key).json(&input);
    assert_eq!(response(retry(), 409).await?["code"], "invalid_state");
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 1);
    assert_eq!(rig.runtime.starts.load(Ordering::SeqCst), 1);
    response(rig.post(&format!("/{id}/start")), 200).await?;
    let by_id = || post(&id, &stopped).json(&input);
    let resumed = by_id().send().await?;
    assert_eq!(resumed.status(), 200);
    let resumed = resumed.bytes().await?;
    assert_eq!(serde_json::from_slice::<Value>(&resumed)?["stdout"], "2:2");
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
    // The name is ambiguous. Only a completed request has a result to return.
    assert_eq!(response(retry(), 409).await?["code"], "invalid_state");
    let replay = submit().send().await?;
    assert_eq!(replay.status(), 200);
    assert_eq!(replay.bytes().await?, original);
    rig.client
        .delete(format!("{}/{id}?force=true", rig.url()))
        .bearer_auth("owner")
        .send()
        .await?
        .error_for_status()?;
    // A retry that could run a command must never follow the name to another Box.
    assert_eq!(response(retry(), 409).await?["code"], "invalid_state");
    assert_eq!(
        response(post("build.test", &key).json(&changed), 409).await?["code"],
        "idempotency_request_mismatch"
    );
    for (request, expected) in [(submit(), original), (by_id(), resumed)] {
        let replay = request.send().await?;
        assert_eq!(replay.status(), 200);
        assert_eq!(replay.bytes().await?, expected);
    }
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 3);
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn sync_exec_replay_after_name_reuse_audits_the_original_box() -> Test {
    let (rig, id) = setup().await?;
    let log = tempfile::NamedTempFile::new()?;
    let http = cp_api::HttpServer::bind_with_audit(
        support::LOCAL,
        Default::default(),
        rig.api.clone(),
        log.reopen()?,
    )
    .await?;
    let key = Uuid::new_v4().to_string();
    let url = format!("http://{}/v1/boxes/build.test/exec", http.addr());
    let request = |url: &str, who: &str| {
        rig.client
            .post(url)
            .bearer_auth(who)
            .header("Idempotency-Key", &key)
            .json(&json!({"command":"pwd","sync":true}))
    };
    let post = |who: &str| request(&url, who);
    let original = post("owner")
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;
    response(
        rig.client
            .delete(format!("{}/{id}?force=true", rig.url()))
            .bearer_auth("owner"),
        204,
    )
    .await?;
    let replacement = response(
        rig.post("")
            .json(&json!({"name":"build.test","image":"alpine"})),
        201,
    )
    .await?;
    assert_ne!(replacement["box_id"], id);
    for (who, status, code) in [
        ("reader", 403, "permission_denied"),
        ("expired", 401, "unauthenticated"),
        ("other", 404, "not_found"),
    ] {
        assert_eq!(response(post(who), status).await?["code"], code);
    }
    let scoped = format!(
        "http://{}/v1/{}/boxes/build.test/exec",
        http.addr(),
        rig.inventory.org
    );
    assert_eq!(
        response(request(&scoped, "other"), 403).await?["code"],
        "permission_denied"
    );
    let replay = post("owner").send().await?;
    assert_eq!(replay.status(), 200);
    let event = replay.headers()["x-request-id"].to_str()?.to_owned();
    assert_eq!(replay.bytes().await?, original);
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 1);
    http.shutdown().await?;
    let row = std::fs::read_to_string(log.path())?
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .find(|row| row["event_id"] == event)
        .unwrap();
    assert_eq!(row["exec_stage"], "replay");
    assert_eq!(row["box_id"], id);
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

async fn allow_wake(rig: &Rig, id: &str) -> Test {
    // Simulate a committed Box from a pool where automatic wake is allowed.
    sqlx::query("UPDATE box_lifecycle SET creation_response=convert_to(jsonb_set(
        convert_from(creation_response,'UTF8')::jsonb,'{body,auto_resume}','true')::text,'UTF8') WHERE box_id=$1")
        .bind(id).execute(rig.db.pool()).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn sync_exec_reports_a_failed_wake_without_repeating_start() -> Test {
    let (rig, id) = setup().await?;
    response(rig.post(&format!("/{id}/stop")), 200).await?;
    allow_wake(&rig, &id).await?;
    rig.runtime.fail_start_once.store(true, Ordering::Relaxed);
    let key = Uuid::new_v4().to_string();
    let exec = || {
        rig.post("/build.test/exec")
            .header("Idempotency-Key", &key)
            .json(&json!({"sync":true,"command":"pwd"}))
    };
    let res = exec().send().await?;
    let status = res.status();
    let hint = res.headers().get("retry-after").cloned();
    let err: Value = res.json().await?;
    assert_eq!(status, 503, "{err}");
    assert_eq!(hint.unwrap(), "5");
    assert_eq!(err["code"], "engine_unavailable");
    assert_eq!(err["boxId"], id);
    assert_eq!(err["message"], "Box state transition failed: Unknown error");
    assert_eq!(err["recoverable"], false);
    assert_eq!(
        response(exec(), 503).await?["code"],
        "idempotency_outcome_unknown"
    );
    assert_eq!(rig.runtime.starts.load(Ordering::SeqCst), 2);
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 0);
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn sync_exec_refreshes_the_launch_and_replays_success_during_deletion() -> Test {
    let (rig, id) = setup().await?;
    let exec = || rig.post(&format!("/{id}/exec"));
    let body = json!({"command":"pwd","sync":true,"timeout_seconds":0.1,"max_output_bytes":1024});
    let grant = Uuid::new_v4().to_string();
    let submit = || exec().header("Idempotency-Key", &grant).json(&body);
    sqlx::query("UPDATE box_lifecycle SET usage_epoch=run_epoch+1 WHERE box_id=$1")
        .bind(&id)
        .execute(rig.db.pool())
        .await?;
    let denied = response(submit(), 409).await?;
    assert_eq!(denied["code"], "invalid_state");
    assert_eq!(
        denied["message"],
        format!("Box {id} has not completed commercial admission")
    );
    assert!(denied.get("boxId").is_none());
    sqlx::query("UPDATE box_lifecycle SET usage_epoch=run_epoch WHERE box_id=$1")
        .bind(&id)
        .execute(rig.db.pool())
        .await?;
    response(rig.post(&format!("/{id}/stop")), 200).await?;
    allow_wake(&rig, &id).await?;
    for bad in [
        json!({"command":"pwd","sync":"true"}),
        json!({"command":"","sync":false}),
        json!({"command":null,"sync":null}),
    ] {
        response(exec().json(&bad), 400).await?;
    }
    assert_eq!(rig.runtime.starts.load(Ordering::SeqCst), 1);
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 0);
    let original = submit().send().await?.error_for_status()?.bytes().await?;
    assert_eq!(serde_json::from_slice::<Value>(&original)?["stdout"], "2:1");
    sqlx::query("UPDATE box_lifecycle SET delete_requested=true WHERE box_id=$1")
        .bind(&id)
        .execute(rig.db.pool())
        .await?;
    response(exec().json(&body), 404).await?;
    let replay = submit().send().await?;
    assert_eq!(replay.status(), 200);
    assert_eq!(replay.bytes().await?, original);
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 1);
    rig.shutdown().await
}
