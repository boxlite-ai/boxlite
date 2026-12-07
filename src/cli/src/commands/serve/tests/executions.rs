//! No-VM execution status and lifetime boundaries.

use std::future::ready;

use super::super::handlers::executions::{finish_sync_execution, get_execution, start_execution};
use super::*;

async fn sync_response_json(response: axum::response::Response) -> serde_json::Value {
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&body).unwrap()
}

#[tokio::test]
async fn sync_exec_returns_output_and_truncates_each_stream_independently() {
    for truncated in [false, true] {
        let (execution, stdout, stderr, mut stdin, result) = Execution::stub("sync");
        let out = "a".repeat(if truncated { 1025 } else { 1024 });
        stdout.send(out).unwrap();
        stderr.send("err".into()).unwrap();
        result
            .send(boxlite::ExecResult {
                exit_code: 7,
                error_message: None,
            })
            .unwrap();
        drop((stdout, stderr, result));
        let response =
            finish_sync_execution(ready(Ok(execution)), Duration::from_secs(1), 1024).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(stdin.recv().await.is_none());
        assert_eq!(
            sync_response_json(response).await,
            serde_json::json!({
                "exit_code": 7,
                "stdout": "a".repeat(1024),
                "stderr": "err",
                "stdout_truncated": truncated,
                "stderr_truncated": false,
            })
        );
    }
}

#[tokio::test]
async fn sync_exec_times_out_and_kills_the_execution() {
    let (killed_tx, mut killed_rx) = tokio::sync::mpsc::unbounded_channel();
    let (execution, stdout, stderr, _stdin, result) =
        Execution::stub_with_kill_hook("sync", move || {
            killed_tx.send(()).unwrap();
        });
    let response =
        finish_sync_execution(ready(Ok(execution)), Duration::from_millis(100), 1024).await;
    drop((stdout, stderr, result));
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
    killed_rx
        .try_recv()
        .expect("timeout did not kill the execution");
    let body = sync_response_json(response).await;
    assert_eq!(body["error"]["type"], "TimeoutError");
    assert_eq!(body["error"]["code"], "timeout");
    assert_eq!(body["error"]["message"], "execution timed out");
}

#[tokio::test]
async fn config_advertises_sync_exec() {
    let (url, server) = serve_router(Arc::new(lifecycle_state())).await;
    let response = reqwest::get(format!("{url}/v1/config")).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["capabilities"]["sync_exec_enabled"], true);
    server.abort();
}

#[tokio::test]
async fn sync_exec_route_rejects_invalid_arguments() {
    let (url, server) = serve_router(Arc::new(lifecycle_state())).await;
    let client = reqwest::Client::new();
    for request in [
        r#"{"command":"","sync":true}"#,
        r#"{"command":"true","sync":true,"timeout_seconds":0.09}"#,
        r#"{"command":"true","sync":true,"timeout_seconds":301}"#,
        r#"{"command":"true","sync":true,"timeout_seconds":true}"#,
        r#"{"command":"true","sync":true,"timeout_seconds":false}"#,
        r#"{"command":"true","sync":true,"max_output_bytes":true}"#,
        r#"{"command":"true","sync":true,"max_output_bytes":false}"#,
        r#"{"command":"true","sync":true,"max_output_bytes":-1}"#,
        r#"{"command":"true","sync":true,"max_output_bytes":1023}"#,
        r#"{"command":"true","sync":true,"max_output_bytes":10485761}"#,
        r#"{"command":"true","sync":true,"tty":true}"#,
        r#"{"command":"true","sync":true,"stdin":""}"#,
    ] {
        let response = client
            .post(format!("{url}/v1/boxes/does-not-exist/exec"))
            .header("content-type", "application/json")
            .body(request)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{request}");
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["error"]["type"], "InvalidArgumentError");
        assert_eq!(body["error"]["code"], "invalid_argument");
    }
    server.abort();
}

#[tokio::test]
async fn async_exec_route_returns_created_when_sync_is_false_or_omitted() {
    let upstream_app = axum::Router::new()
        .route(
            "/v1/boxes/{id}",
            axum::routing::get(|| async {
                axum::Json(serde_json::json!({
                    "box_id": STUB_BOX_ID,
                    "name": STUB_BOX_NAME,
                    "status": "running",
                    "created_at": "2026-01-01T00:00:00Z",
                    "updated_at": "2026-01-01T00:00:00Z",
                    "pid": null,
                    "image": "alpine:latest",
                    "cpus": 1,
                    "memory_mib": 512,
                    "auto_stop": 0,
                    "auto_delete": 0,
                    "auto_resume": true,
                }))
            }),
        )
        .route(
            "/v1/boxes/{id}/exec",
            axum::routing::post(|| async {
                (
                    StatusCode::CREATED,
                    axum::Json(serde_json::json!({"execution_id": "exec-async-1"})),
                )
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_url = format!("http://{}", listener.local_addr().unwrap());
    let upstream_task = tokio::spawn(async move {
        let _ = axum::serve(listener, upstream_app).await;
    });

    let mut state = lifecycle_state();
    state.runtime = BoxliteRuntime::rest(boxlite::BoxliteRestOptions::new(upstream_url)).unwrap();
    let (url, server) = serve_router(Arc::new(state)).await;
    let client = reqwest::Client::new();

    for request in [
        r#"{"command":"true"}"#,
        r#"{"command":"true","sync":false}"#,
    ] {
        let response = client
            .post(format!("{url}/v1/boxes/{STUB_BOX_ID}/exec"))
            .header("content-type", "application/json")
            .body(request)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED, "{request}");
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["execution_id"], "exec-async-1");
    }

    server.abort();
    upstream_task.abort();
}

#[tokio::test]
async fn sync_exec_times_out_while_starting_execution() {
    let upstream = stub_upstream_with_pending_exec(
        "running",
        true,
        Some(Arc::new(tokio::sync::Notify::new())),
    )
    .await;
    let mut state = lifecycle_state();
    state.runtime =
        BoxliteRuntime::rest(boxlite::BoxliteRestOptions::new(upstream.url.clone())).unwrap();
    let (url, server) = serve_router(Arc::new(state)).await;
    let response = reqwest::Client::new()
        .post(format!("{url}/v1/boxes/{STUB_BOX_ID}/exec"))
        .timeout(Duration::from_secs(5))
        .json(&serde_json::json!({"command": "true", "sync": true, "timeout_seconds": 0.25}))
        .send()
        .await
        .expect("server should time out before the client");
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], "timeout");
    assert_eq!(upstream.execs(), 1, "exec should reach upstream once");
    server.abort();
    upstream.task.abort();
}

#[tokio::test]
async fn sync_exec_prevents_auto_stop_and_cancellation_restarts_the_idle_window() {
    let started = Arc::new(tokio::sync::Notify::new());
    let upstream = stub_upstream_with_pending_exec("running", true, Some(started.clone())).await;
    let mut state = lifecycle_state();
    state.runtime =
        BoxliteRuntime::rest(boxlite::BoxliteRestOptions::new(upstream.url.clone())).unwrap();
    let state = Arc::new(state);
    state
        .set_lifecycle(
            STUB_BOX_ID,
            LifecyclePolicy {
                auto_stop: 60,
                auto_delete: 0,
            },
        )
        .await;
    let now = Instant::now();
    state
        .last_activity
        .write()
        .await
        .insert(STUB_BOX_ID.to_owned(), now - Duration::from_secs(600));

    {
        let request =
            serde_json::from_value(serde_json::json!({"command": "true", "sync": true})).unwrap();
        let handler = start_execution(
            axum::extract::State(state.clone()),
            axum::extract::Path(STUB_BOX_NAME.to_owned()),
            Ok(Json(request)),
        );
        tokio::pin!(handler);
        tokio::select! {
            _ = started.notified() => {},
            response = &mut handler => panic!("sync exec returned early: {}", response.status()),
            _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("exec did not reach upstream"),
        }
        run_lifecycle_once(&state, now).await;
        assert_eq!(
            upstream.stops(),
            0,
            "in-flight sync exec must prevent AutoStop"
        );
    } // Cancel the handler before the upstream responds.

    let finished = Instant::now();
    run_lifecycle_once(&state, finished).await;
    assert_eq!(
        upstream.stops(),
        0,
        "cancellation must refresh the idle clock"
    );
    run_lifecycle_once(&state, finished + Duration::from_secs(61)).await;
    assert_eq!(
        upstream.stops(),
        1,
        "the cancelled exec must no longer pin the box"
    );
    upstream.task.abort();
}

async fn recorded_exit(state: &AppState, box_id: &str, exec_id: &str, code: i32) {
    let (execution, _out, _err, _input, result) = Execution::stub(exec_id);
    state
        .watch_recovered(box_id, exec_id, execution, false)
        .await;
    result
        .send(boxlite::ExecResult {
            exit_code: code,
            error_message: None,
        })
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while state.recovered_terminal(box_id, exec_id).await.is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("watcher did not record exit");
}

#[tokio::test]
async fn recovered_status_uses_the_canonical_box_after_exit() {
    let upstream = stub_upstream("stopped", true).await;
    let mut state = lifecycle_state();
    state.runtime =
        BoxliteRuntime::rest(boxlite::BoxliteRestOptions::new(upstream.url.clone())).unwrap();
    let state = Arc::new(state);
    recorded_exit(&state, STUB_BOX_ID, "exec-1", 42).await;
    let response = get_execution(
        axum::extract::State(state),
        axum::extract::Path((STUB_BOX_NAME.to_string(), "exec-1".to_string())),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["status"], "completed");
    assert_eq!(body["exit_code"], 42);
}

#[tokio::test]
async fn repeated_pending_recovery_drops_the_duplicate_waiter() {
    let state = lifecycle_state();
    let (first, _out1, _err1, _input1, result1) = Execution::stub("exec-1");
    state.watch_recovered("box-1", "exec-1", first, false).await;
    let (second, _out2, _err2, _input2, result2) = Execution::stub("exec-1");
    state
        .watch_recovered("box-1", "exec-1", second, false)
        .await;
    let duplicate_released = tokio::time::timeout(Duration::from_secs(1), result2.closed()).await;
    result1
        .send(boxlite::ExecResult {
            exit_code: 3,
            error_message: None,
        })
        .unwrap();
    assert!(
        duplicate_released.is_ok(),
        "a second pending watcher retained its execution"
    );
}

#[tokio::test]
async fn recovered_wait_failure_is_not_an_execution_exit() {
    let upstream = stub_upstream("stopped", true).await;
    let mut state = lifecycle_state();
    state.runtime =
        BoxliteRuntime::rest(boxlite::BoxliteRestOptions::new(upstream.url.clone())).unwrap();
    let state = Arc::new(state);
    let (execution, _out, _err, _input, result) = Execution::stub("exec-1");
    state
        .watch_recovered(STUB_BOX_ID, "exec-1", execution, false)
        .await;
    drop(result);
    tokio::time::timeout(Duration::from_secs(5), async {
        while state
            .recovered_terminal(STUB_BOX_ID, "exec-1")
            .await
            .is_none()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let response = get_execution(
        axum::extract::State(state),
        axum::extract::Path((STUB_BOX_ID.to_string(), "exec-1".to_string())),
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn inventory_polling_does_not_refresh_the_idle_clock() {
    let state = Arc::new(lifecycle_state());
    let (url, server) = serve_router(Arc::clone(&state)).await;
    let client = reqwest::Client::new();
    for method in [reqwest::Method::GET, reqwest::Method::HEAD] {
        let _ = client
            .request(method, format!("{url}/v1/boxes/box-1/executions"))
            .send()
            .await
            .unwrap();
        assert!(state.last_activity.read().await.is_empty());
    }
    let _ = client
        .get(format!("{url}/v1/boxes/box-1/executions/exec-1"))
        .send()
        .await
        .unwrap();
    assert!(state.last_activity.read().await.contains_key("box-1"));
    server.abort();
}

#[tokio::test]
async fn implicit_resume_forgets_the_previous_main_status() {
    let upstream = stub_upstream("stopped", true).await;
    let mut state = lifecycle_state();
    state.runtime =
        BoxliteRuntime::rest(boxlite::BoxliteRestOptions::new(upstream.url.clone())).unwrap();
    recorded_exit(&state, STUB_BOX_ID, "main-session", 42).await;
    let _box = get_or_resume_box(&state, STUB_BOX_NAME)
        .await
        .expect("resume is allowed");
    assert!(
        state
            .recovered_terminal(STUB_BOX_ID, "main-session")
            .await
            .is_none(),
        "the next main process must not inherit the previous run's exit"
    );
}

#[tokio::test]
async fn recovered_terminal_uses_the_existing_retention_grace() {
    let state = lifecycle_state();
    recorded_exit(&state, "box-1", "exec-1", 42).await;
    run_reap_once(
        &state,
        Instant::now() + COMPLETED_RETENTION_GRACE + Duration::from_secs(1),
        DEFAULT_RECONNECT_GRACE,
        DEFAULT_SHUTDOWN_GRACE,
        DEFAULT_MAX_SESSION_LIFETIME,
    )
    .await;
    assert!(
        state.recovered_terminal("box-1", "exec-1").await.is_none(),
        "recovered status outlived the server's execution retention grace"
    );
}

#[tokio::test]
async fn completed_recovery_records_result_before_returning() {
    let state = lifecycle_state();
    let (execution, _out, _err, _input, result) = Execution::stub("completed");
    result
        .send(boxlite::ExecResult {
            exit_code: 42,
            error_message: None,
        })
        .unwrap();
    state
        .watch_recovered("box-1", "completed", execution, true)
        .await;
    let terminal = state
        .recovered_terminal("box-1", "completed")
        .await
        .unwrap();
    assert_eq!(terminal.exit_code, Some(42));
    assert_eq!(terminal.error, None);
}

#[tokio::test]
async fn completed_recovery_settles_an_existing_pending_observer() {
    let state = lifecycle_state();
    let (pending, _out1, _err1, _input1, _result1) = Execution::stub("completed");
    state
        .watch_recovered("box-1", "completed", pending, false)
        .await;
    let (completed, _out2, _err2, _input2, result) = Execution::stub("completed");
    result
        .send(boxlite::ExecResult {
            exit_code: 7,
            error_message: None,
        })
        .unwrap();
    state
        .watch_recovered("box-1", "completed", completed, true)
        .await;
    assert_eq!(
        state
            .recovered_terminal("box-1", "completed")
            .await
            .unwrap()
            .exit_code,
        Some(7),
    );
}

#[tokio::test]
async fn fresh_status_recovery_distinguishes_running_completed_and_evicted() {
    for status in ["running", "completed", "evicted"] {
        let app = axum::Router::new()
            .route(
                "/v1/boxes/{id}",
                axum::routing::get(|| async {
                    Json(serde_json::json!({
                        "box_id": STUB_BOX_ID, "name": STUB_BOX_NAME, "status": "running",
                        "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
                        "pid": null, "image": "alpine:latest", "cpus": 1, "memory_mib": 512,
                        "auto_stop": 0, "auto_delete": 0, "auto_resume": true,
                    }))
                }),
            )
            .route(
                "/v1/boxes/{id}/executions",
                axum::routing::get(move || async move {
                    Json(serde_json::json!({"executions": [{
                        "execution_id": "exec-1", "argv": ["sh", "-c", "exit 7"],
                        "started_at": 1, "tty": false, "is_main_session": false,
                        "status": if status == "running" { "running" } else { "completed" },
                    }]}))
                }),
            )
            .route(
                "/v1/boxes/{id}/executions/{exec_id}",
                axum::routing::get(move || async move {
                    if status == "evicted" {
                        return (
                            StatusCode::NOT_FOUND,
                            Json(serde_json::json!({
                                "error": {"message": "execution not found", "type": "NotFoundError", "code": "not_found"}
                            })),
                        )
                            .into_response();
                    }
                    Json(serde_json::json!({
                        "execution_id": "exec-1", "status": status,
                        "exit_code": if status == "completed" { Some(7) } else { None },
                    }))
                    .into_response()
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut state = lifecycle_state();
        state.runtime = BoxliteRuntime::rest(boxlite::BoxliteRestOptions::new(format!(
            "http://{address}"
        )))
        .unwrap();
        let state = Arc::new(state);
        for _ in 0..2 {
            let response = tokio::time::timeout(
                Duration::from_secs(1),
                get_execution(
                    axum::extract::State(Arc::clone(&state)),
                    axum::extract::Path((STUB_BOX_NAME.to_string(), "exec-1".to_string())),
                ),
            )
            .await
            .expect("running recovery must not wait for process exit");
            if status == "evicted" {
                assert_eq!(response.status(), StatusCode::NOT_FOUND);
            } else {
                assert_eq!(response.status(), StatusCode::OK);
                let body = sync_response_json(response).await;
                assert_eq!(body["status"], status);
                if status == "completed" {
                    assert_eq!(body["exit_code"], 7);
                }
            }
        }
        server.abort();
    }
}

const OTHER_BOX_ID: &str = "01HJK4TNRPQSXYZ8WM6NCVT9R6";

struct CompletedRecoveryFixture {
    url: String,
    state: Arc<AppState>,
    requests: Arc<std::sync::Mutex<Vec<String>>>,
    control_calls: Arc<std::sync::atomic::AtomicUsize>,
    servers: [tokio::task::JoinHandle<()>; 2],
}

impl Drop for CompletedRecoveryFixture {
    fn drop(&mut self) {
        for server in &self.servers {
            server.abort();
        }
    }
}

/// `status` is what the guest inventory reports for `exec-1`. `fail_wait`
/// makes its status observation fail after the control handle opens.
async fn completed_recovery_fixture(
    fail_wait: bool,
    status: &'static str,
) -> CompletedRecoveryFixture {
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded_requests = Arc::clone(&requests);
    let status_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let control_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let app = axum::Router::new()
        .route(
            "/v1/boxes/{id}",
            axum::routing::get(|axum::extract::Path(id): axum::extract::Path<String>| async move {
                let (box_id, name) = match id.as_str() {
                    STUB_BOX_ID | STUB_BOX_NAME => (STUB_BOX_ID, STUB_BOX_NAME),
                    OTHER_BOX_ID => (OTHER_BOX_ID, "other-box"),
                    _ => return StatusCode::NOT_FOUND.into_response(),
                };
                Json(serde_json::json!({
                    "box_id": box_id, "name": name, "status": "running",
                    "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
                    "pid": null, "image": "alpine:latest", "cpus": 1, "memory_mib": 512,
                    "auto_stop": 0, "auto_delete": 0, "auto_resume": true,
                }))
                .into_response()
            }),
        )
        .route(
            "/v1/boxes/{id}/executions",
            axum::routing::get(move |axum::extract::Path(id): axum::extract::Path<String>| async move {
                let executions = if id == STUB_BOX_ID {
                    serde_json::json!([{
                        "execution_id": "exec-1", "argv": ["sh", "-c", "exit 7"],
                        "started_at": 1, "tty": false, "is_main_session": false,
                        "status": status,
                    }])
                } else {
                    serde_json::json!([])
                };
                Json(serde_json::json!({"executions": executions}))
            }),
        )
        .route(
            "/v1/boxes/{id}/executions/{exec_id}",
            axum::routing::get(
                move |axum::extract::Path((id, exec_id)): axum::extract::Path<(String, String)>| {
                    let call = status_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    async move {
                        if id != STUB_BOX_ID || exec_id != "exec-1" || (fail_wait && call > 0) {
                            return (
                                StatusCode::NOT_FOUND,
                                Json(serde_json::json!({
                                    "error": {"message": "execution not found", "type": "NotFoundError", "code": "not_found"}
                                })),
                            )
                                .into_response();
                        }
                        // Inventory has observed completion, but retention can end
                        // after the control handle opens and before its wait settles.
                        Json(serde_json::json!({
                            "execution_id": "exec-1",
                            "status": if fail_wait { "running" } else { status },
                            "exit_code": if fail_wait || status == "running" { None } else { Some(7) },
                        }))
                        .into_response()
                    }
                },
            )
            .delete(count_control(Arc::clone(&control_calls))),
        )
        .route(
            "/v1/boxes/{id}/executions/{exec_id}/signal",
            axum::routing::post(count_control(Arc::clone(&control_calls))),
        )
        .route(
            "/v1/boxes/{id}/executions/{exec_id}/resize",
            axum::routing::post(count_control(Arc::clone(&control_calls))),
        )
        .layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                recorded_requests
                    .lock()
                    .unwrap()
                    .push(request.uri().path().to_string());
                async move { next.run(request).await }
            },
        ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut state = lifecycle_state();
    state.runtime = BoxliteRuntime::rest(boxlite::BoxliteRestOptions::new(format!(
        "http://{address}"
    )))
    .unwrap();
    let state = Arc::new(state);
    let (url, server) = serve_router(Arc::clone(&state)).await;
    CompletedRecoveryFixture {
        url,
        state,
        requests,
        control_calls,
        servers: [upstream, server],
    }
}

/// Answers a mutating control request and counts it.
fn count_control(
    calls: Arc<std::sync::atomic::AtomicUsize>,
) -> impl Fn() -> std::future::Ready<StatusCode> + Clone + Send + 'static {
    move || {
        calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        std::future::ready(StatusCode::NO_CONTENT)
    }
}

#[tokio::test]
async fn fresh_completed_recovery_wait_failure_remains_an_error() {
    let fixture = completed_recovery_fixture(true, "completed").await;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .unwrap();
    for _ in 0..2 {
        let response = client
            .get(format!(
                "{}/v1/boxes/{STUB_BOX_NAME}/executions/exec-1",
                fixture.url
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body: serde_json::Value = response.json().await.unwrap();
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("no longer observable"),
            "wait failure must retain the SDK error: {body}"
        );
        assert!(body.get("status").is_none(), "invented status: {body}");
        assert!(body.get("exit_code").is_none(), "invented exit: {body}");
    }
    assert!(fixture.state.executions.read().await.is_empty());
    let requests = fixture.requests.lock().unwrap();
    let status_path = format!("/v1/boxes/{STUB_BOX_ID}/executions/exec-1");
    assert_eq!(
        requests.iter().filter(|path| **path == status_path).count(),
        2,
        "recovery must open a handle, fail its subsequent wait, then retain the error"
    );
    assert!(requests.iter().all(|path| !path.ends_with("/attach")));
}

#[tokio::test]
async fn completed_inventory_entry_rejects_attach_and_preserves_status() {
    let fixture = completed_recovery_fixture(false, "completed").await;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .unwrap();
    let status_url = format!("{}/v1/boxes/{STUB_BOX_ID}/executions/exec-1", fixture.url);
    let ws_url = status_url.replacen("http://", "ws://", 1);
    for _ in 0..2 {
        let error = tokio::time::timeout(
            Duration::from_secs(2),
            tokio_tungstenite::connect_async(format!("{ws_url}/attach")),
        )
        .await
        .expect("attach of a completed entry did not settle")
        .expect_err("a completed entry must reject the attach handshake");
        match error {
            tokio_tungstenite::tungstenite::Error::Http(response) => {
                assert_eq!(response.status().as_u16(), 404);
            }
            other => panic!("expected a not-found HTTP rejection, got {other:?}"),
        }
        let response = client.get(&status_url).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["status"], "completed");
        assert_eq!(body["exit_code"], 7);
        assert!(fixture.state.executions.read().await.is_empty());
    }
    assert!(
        fixture
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|path| !path.ends_with("/attach")),
        "a completed inventory entry must not acquire output"
    );
}

#[tokio::test]
async fn control_handlers_admit_only_running_recovered_executions() {
    for status in ["running", "completed"] {
        let fixture = completed_recovery_fixture(false, status).await;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let execution_url = format!("{}/v1/boxes/{STUB_BOX_ID}/executions/exec-1", fixture.url);
        let expected = if status == "running" {
            StatusCode::NO_CONTENT
        } else {
            StatusCode::NOT_FOUND
        };
        let response = client.delete(&execution_url).send().await.unwrap();
        assert_eq!(response.status(), expected, "kill on a {status} execution");
        let response = client
            .post(format!("{execution_url}/signal"))
            .json(&serde_json::json!({"signal": 15}))
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            expected,
            "signal on a {status} execution"
        );
        let response = client
            .post(format!("{execution_url}/resize"))
            .json(&serde_json::json!({"rows": 24, "cols": 80}))
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            expected,
            "resize on a {status} execution"
        );
        let expected_calls = usize::from(status == "running") * 3;
        assert_eq!(
            fixture
                .control_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            expected_calls,
            "guest control calls for a {status} execution"
        );
    }
}

#[tokio::test]
async fn completed_recovery_cache_is_scoped_to_its_box_for_get_and_attach() {
    let fixture = completed_recovery_fixture(false, "completed").await;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .unwrap();
    let owner_url = format!("{}/v1/boxes/{STUB_BOX_ID}/executions/exec-1", fixture.url);
    let response = client.get(&owner_url).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["status"], "completed");
    assert_eq!(body["exit_code"], 7);

    let other_url = format!("{}/v1/boxes/{OTHER_BOX_ID}/executions/exec-1", fixture.url);
    let response = client.get(&other_url).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body: serde_json::Value = response.json().await.unwrap();
    assert!(body.get("exit_code").is_none(), "leaked owner exit: {body}");
    let ws_url = other_url.replacen("http://", "ws://", 1);
    let error = tokio::time::timeout(
        Duration::from_secs(2),
        tokio_tungstenite::connect_async(format!("{ws_url}/attach")),
    )
    .await
    .expect("wrong-box attach did not settle")
    .expect_err("another existing box must not attach the owner's cached execution");
    match error {
        tokio_tungstenite::tungstenite::Error::Http(response) => {
            assert_eq!(response.status().as_u16(), 404);
        }
        other => panic!("expected a box-scoped HTTP rejection, got {other:?}"),
    }

    let response = client.get(&owner_url).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["status"], "completed");
    assert_eq!(body["exit_code"], 7);
    let requests = fixture.requests.lock().unwrap();
    assert!(requests.contains(&format!("/v1/boxes/{OTHER_BOX_ID}")));
    assert!(requests.iter().all(|path| !path.ends_with("/attach")));
}
