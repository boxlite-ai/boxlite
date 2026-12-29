//! Real CLI commands against a loopback REST endpoint; no guest VM is used.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use assert_cmd::Command;
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
    response::IntoResponse,
};
use predicates::str::contains;
use serde_json::{Value, json};
use tempfile::TempDir;

#[derive(Clone, Debug)]
struct Recorded {
    method: String,
    path: String,
    query: String,
    body: Value,
    bearer: String,
    content_type: String,
    bytes: Vec<u8>,
}

struct Server {
    url: String,
    requests: Arc<Mutex<Vec<Recorded>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Server {
    async fn start(
        handler: impl Fn(&Recorded) -> (StatusCode, Value) + Send + Sync + 'static,
    ) -> Self {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = requests.clone();
        let handler = Arc::new(handler);
        let app = Router::new().fallback(move |request: Request<Body>| {
            let captured = captured.clone();
            let handler = handler.clone();
            async move {
                let mut recorded = Recorded {
                    method: request.method().to_string(),
                    path: request.uri().path().into(),
                    query: request.uri().query().unwrap_or_default().into(),
                    body: Value::Null,
                    bearer: request
                        .headers()
                        .get("authorization")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .into(),
                    content_type: request
                        .headers()
                        .get("content-type")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .into(),
                    bytes: Vec::new(),
                };
                let body = to_bytes(request.into_body(), 65536).await.unwrap();
                if !body.is_empty() && recorded.content_type == "application/json" {
                    recorded.body = serde_json::from_slice(&body).unwrap();
                }
                recorded.bytes = body.to_vec();
                let response = handler(&recorded);
                captured.lock().unwrap().push(recorded);
                (response.0, Json(response.1)).into_response()
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            url,
            requests,
            task,
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn cli(home: &TempDir, server: &Server) -> Command {
    let mut command = Command::new(assert_cmd::cargo::cargo_bin!("boxlite"));
    command
        .env("BOXLITE_HOME", home.path())
        .env("BOXLITE_API_KEY", "cp-key")
        .env_remove("BOXLITE_REST_URL")
        .env_remove("BOXLITE_CONTEXT")
        .env_remove("BOXLITE_PROFILE")
        .env_remove("BOXLITE_REST_PATH_PREFIX")
        .env_remove("BOXLITE_SECURITY")
        .timeout(Duration::from_secs(15))
        .args(["--url", &server.url, "--path-prefix", "tenant"]);
    for variable in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ] {
        command.env_remove(variable);
    }
    command
}

fn info(id: &str) -> Value {
    json!({"id": id, "name": "base", "source_box_id": "source-box",
        "created_at": "2026-11-05T00:00:00Z", "size_bytes": 4096, "state": "ready"})
}

fn box_info() -> Value {
    json!({"box_id": "cloudBox1234", "name": "worker", "status": "stopped",
        "created_at": "2026-11-05T00:00:00Z", "updated_at": "2026-11-05T00:00:00Z",
        "image": "example/app:base", "cpus": 3, "memory_mib": 768})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkpoint_create_list_get_delete_use_the_tenant_and_expected_request_shapes() {
    let home = TempDir::new().unwrap();
    let server = Server::start(|request| {
        if request.method == "DELETE" {
            return (StatusCode::OK, json!({}));
        }
        if request.method == "GET" && request.path.ends_with("/checkpoints") {
            (
                StatusCode::OK,
                json!({"checkpoints": [info("checkpoint-1")]}),
            )
        } else {
            (StatusCode::OK, info("checkpoint-1"))
        }
    })
    .await;
    for kind in [None, Some("disk")] {
        let mut command = cli(&home, &server);
        command.args(["checkpoint", "create", "source", "--name", "base"]);
        if let Some(kind) = kind {
            command.args(["--kind", kind]);
        }
        command.assert().success().stdout("checkpoint-1\n");
    }
    cli(&home, &server)
        .args(["checkpoint", "list", "--format", "json"])
        .assert()
        .success()
        .stdout(contains("checkpoint-1"));
    cli(&home, &server)
        .args(["checkpoint", "get", "checkpoint-1"])
        .assert()
        .success()
        .stdout(contains("\"state\": \"ready\""));
    cli(&home, &server)
        .args(["checkpoint", "delete", "checkpoint-1"])
        .assert()
        .success()
        .stdout("checkpoint-1\n");
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 5);
    assert!(
        requests
            .iter()
            .all(|request| request.bearer == "Bearer cp-key")
    );
    for request in &requests[..2] {
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/v1/tenant/checkpoints");
        assert_eq!(
            request.body,
            json!({"source_box_id":"source","name":"base"})
        );
    }
    assert_eq!(requests[2].path, "/v1/tenant/checkpoints");
    assert_eq!(requests[3].path, "/v1/tenant/checkpoints/checkpoint-1");
    assert_eq!(requests[4].method, "DELETE");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_checkpoint_creation_checks_server_capability_before_posting() {
    let home = TempDir::new().unwrap();
    for enabled in [true, false] {
        let server = Server::start(move |request| {
            if request.path == "/v1/config" {
                return (
                    StatusCode::OK,
                    json!({"capabilities":{"memory_checkpoints_enabled":enabled}}),
                );
            }
            let mut checkpoint = info("checkpoint-1");
            checkpoint["kind"] = json!("full");
            (StatusCode::CREATED, checkpoint)
        })
        .await;
        let result = cli(&home, &server)
            .args(["checkpoint", "create", "source", "--kind", "full"])
            .assert();
        let requests = server.requests.lock().unwrap();
        if enabled {
            result.success().stdout("checkpoint-1\n");
            assert_eq!(requests.len(), 2);
            assert_eq!(requests[1].method, "POST");
            assert_eq!(requests[1].path, "/v1/tenant/checkpoints");
            assert_eq!(
                requests[1].body,
                json!({"source_box_id":"source","kind":"full"})
            );
        } else {
            result
                .failure()
                .stderr(contains("does not support full checkpoint"));
            assert_eq!(requests.len(), 1);
        }
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].path, "/v1/config");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkpoint_create_rejects_an_invalid_kind_before_http() {
    let home = TempDir::new().unwrap();
    let server = Server::start(|_| (StatusCode::CREATED, info("checkpoint-1"))).await;
    cli(&home, &server)
        .args(["checkpoint", "create", "source", "--kind", "bogus"])
        .assert()
        .failure()
        .stderr(contains("invalid value 'bogus' for '--kind <KIND>'"));
    assert!(server.requests.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_from_a_checkpoint_sends_only_the_checkpoint_and_name() {
    let home = TempDir::new().unwrap();
    let server = Server::start(|_| (StatusCode::OK, box_info())).await;
    cli(&home, &server)
        .args(["create", "--checkpoint", "checkpoint-1", "--name", "worker"])
        .assert()
        .success()
        .stdout("cloudBox1234\n");
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/v1/tenant/boxes");
    assert_eq!(
        requests[0].body,
        json!({"checkpoint_id":"checkpoint-1","name":"worker"})
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkpoint_list_and_get_render_kind_and_memory_metadata() {
    let home = TempDir::new().unwrap();
    let mut full = info("checkpoint-2");
    full["kind"] = json!("full");
    full["memory_size_bytes"] = json!(8192);
    let mut zero = full.clone();
    zero["id"] = json!("checkpoint-3");
    zero["memory_size_bytes"] = json!(0);
    let mut future = info("checkpoint-4");
    future["kind"] = json!("future");
    let mut expected = [info("checkpoint-1"), full, zero, future];
    let responses = expected.clone();
    let server = Server::start(move |request| {
        let body = if request.path.ends_with("/checkpoints") {
            json!({"checkpoints": responses})
        } else {
            let id = request.path.rsplit('/').next().unwrap();
            responses
                .iter()
                .find(|info| info["id"] == id)
                .unwrap()
                .clone()
        };
        (StatusCode::OK, body)
    })
    .await;
    cli(&home, &server)
        .args(["checkpoint", "list"])
        .assert()
        .success()
        .stdout(contains("KIND"))
        .stdout(contains(" disk "))
        .stdout(contains(" full "))
        .stdout(contains(" unknown "));
    expected[0]["kind"] = json!("disk");
    expected[3]["kind"] = json!("unknown");
    for format in ["json", "yaml"] {
        let list = cli(&home, &server)
            .args(["checkpoint", "list", "--format", format])
            .assert()
            .success();
        let stdout = &list.get_output().stdout;
        let actual: Value = if format == "json" {
            serde_json::from_slice(stdout).unwrap()
        } else {
            serde_yaml::from_slice(stdout).unwrap()
        };
        assert_eq!(actual, json!(expected), "list --format {format}");
    }
    for checkpoint in expected {
        let id = checkpoint["id"].as_str().unwrap();
        let kind = checkpoint["kind"].as_str().unwrap();
        cli(&home, &server)
            .args(["checkpoint", "get", id, "--format", "table"])
            .assert()
            .success()
            .stdout(contains("ID"))
            .stdout(contains("SOURCE"))
            .stdout(contains("KIND"))
            .stdout(contains(format!(" {kind} ")))
            .stdout(contains(id))
            .stdout(contains("source-box"))
            .stdout(contains("ready"));
        let get = cli(&home, &server)
            .args(["checkpoint", "get", id])
            .assert()
            .success();
        assert_eq!(
            serde_json::from_slice::<Value>(&get.get_output().stdout).unwrap(),
            checkpoint
        );
        let get = cli(&home, &server)
            .args(["checkpoint", "get", id, "--format", "yaml"])
            .assert()
            .success();
        assert_eq!(
            serde_yaml::from_slice::<Value>(&get.get_output().stdout).unwrap(),
            checkpoint,
            "get {id} --format yaml"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkpoint_import_entry_keeps_ordinary_binary_archive_uploads() {
    let home = TempDir::new().unwrap();
    let server = Server::start(|request| {
        let body = if request.path.ends_with("/config") {
            json!({"capabilities":{"import_enabled":true}})
        } else {
            box_info()
        };
        (StatusCode::OK, body)
    })
    .await;
    let bytes = b"archive\x00\xffbytes";
    let archive = home.path().join("saved.boxlite");
    std::fs::write(&archive, bytes).unwrap();
    cli(&home, &server)
        .arg("import")
        .arg(&archive)
        .args(["--name", "worker"])
        .assert()
        .success()
        .stdout("cloudBox1234\n");
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].path, "/v1/config");
    assert_eq!(requests[1].method, "POST");
    assert_eq!(requests[1].path, "/v1/tenant/boxes/import");
    assert_eq!(requests[1].query, "name=worker");
    assert_eq!(requests[1].content_type, "application/octet-stream");
    assert_eq!(requests[1].bytes, bytes);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkpoint_flag_does_not_add_fields_to_ordinary_box_creation() {
    let home = TempDir::new().unwrap();
    let server = Server::start(|_| (StatusCode::OK, box_info())).await;
    cli(&home, &server)
        .args(["create", "example/app:base", "--name", "worker"])
        .assert()
        .success();
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/v1/tenant/boxes");
    assert_eq!(requests[0].body["image"], "example/app:base");
    assert!(requests[0].body.get("checkpoint_id").is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkpoint_creation_refuses_execution_overrides_before_sending_requests() {
    let home = TempDir::new().unwrap();
    let server = Server::start(|_| panic!("a rejected command must not reach the server")).await;
    for flags in [
        vec!["--cpus", "2"],
        vec!["--memory", "256"],
        vec!["-e", "A=B"],
        vec!["--entrypoint", "/bin/sh"],
        vec!["--network", "disabled"],
        vec!["-v", "/tmp:/tmp"],
    ] {
        let mut command = cli(&home, &server);
        command
            .args(["create", "--checkpoint", "checkpoint-1"])
            .args(flags)
            .assert()
            .failure()
            .stderr(contains("inherits its saved settings"));
    }
    for sources in [
        vec!["create", "--checkpoint", "checkpoint-1", "alpine"],
        vec![
            "create",
            "--checkpoint",
            "checkpoint-1",
            "--rootfs",
            "/tmp/rootfs",
        ],
    ] {
        cli(&home, &server)
            .args(sources)
            .assert()
            .failure()
            .stderr(contains("provide only one of"));
    }
    // The checkpoint import entry point is gone, as is in-place replacement.
    for removed in [
        vec!["checkpoint", "import", "checkpoint-1", "--name", "worker"],
        vec![
            "create",
            "--checkpoint",
            "checkpoint-1",
            "--box",
            "cloudBox1234",
        ],
    ] {
        cli(&home, &server).args(removed).assert().failure();
    }
    assert!(server.requests.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkpoint_list_follows_encoded_pagination_and_refuses_repeated_tokens() {
    let home = TempDir::new().unwrap();
    let server = Server::start(|request| {
        if request.query.is_empty() {
            (
                StatusCode::OK,
                json!({"checkpoints":[info("first")],"next_page_token":"next&not=another"}),
            )
        } else {
            (StatusCode::OK, json!({"checkpoints":[info("second")]}))
        }
    })
    .await;
    cli(&home, &server)
        .args(["checkpoint", "list", "--quiet"])
        .assert()
        .success()
        .stdout("first\nsecond\n");
    assert_eq!(
        server.requests.lock().unwrap()[1].query,
        "page_token=next%26not%3Danother"
    );

    let repeating = Server::start(|_| {
        (
            StatusCode::OK,
            json!({"checkpoints":[],"next_page_token":"same"}),
        )
    })
    .await;
    cli(&home, &repeating)
        .args(["checkpoint", "list"])
        .assert()
        .failure()
        .stderr(contains("repeated a pagination token"));
    assert_eq!(repeating.requests.lock().unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkpoint_force_deletion_suppresses_absence_but_not_in_use_errors() {
    let home = TempDir::new().unwrap();
    let absent = Server::start(|_| (StatusCode::NOT_FOUND, json!({"message":"missing"}))).await;
    cli(&home, &absent)
        .args(["checkpoint", "delete", "missing", "--force"])
        .assert()
        .success();
    let busy =
        Server::start(|_| (StatusCode::CONFLICT, json!({"message":"checkpoint in use"}))).await;
    cli(&home, &busy)
        .args(["checkpoint", "delete", "busy", "--force"])
        .assert()
        .failure();
    assert_eq!(busy.requests.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkpoint_storage_flag_is_not_supported() {
    let home = TempDir::new().unwrap();
    let server = Server::start(|_| panic!("client directory must not be sent remotely")).await;
    cli(&home, &server)
        .args([
            "checkpoint",
            "--checkpoints-dir",
            "/private/checkpoints",
            "list",
        ])
        .assert()
        .failure()
        .stderr(contains("unexpected argument '--checkpoints-dir'"));
    assert!(server.requests.lock().unwrap().is_empty());
}

#[test]
fn checkpoint_commands_require_a_rest_context_without_initializing_a_local_runtime() {
    let home = TempDir::new().unwrap();
    for args in [
        vec!["checkpoint", "list"],
        vec!["checkpoint", "create", "source"],
        vec!["create", "--checkpoint", "base", "--name", "worker"],
    ] {
        Command::new(assert_cmd::cargo::cargo_bin!("boxlite"))
            .env("BOXLITE_HOME", home.path())
            .env_remove("BOXLITE_REST_URL")
            .env_remove("BOXLITE_API_KEY")
            .env_remove("BOXLITE_CONTEXT")
            .env_remove("BOXLITE_PROFILE")
            .env_remove("BOXLITE_REST_PATH_PREFIX")
            .timeout(Duration::from_secs(15))
            .args(args)
            .assert()
            .failure()
            .stderr(contains(
                "checkpoints are only implemented for REST runtimes",
            ));
    }
    assert!(!home.path().join("checkpoints").exists());
    assert!(!home.path().join("boxes").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkpoint_flags_are_rejected_by_ordinary_archive_import() {
    let home = TempDir::new().unwrap();
    let server =
        Server::start(|_| panic!("archive import must reject checkpoint flags before HTTP")).await;
    for flags in [["--checkpoint", "base"], ["--box", "target"]] {
        cli(&home, &server)
            .args(["import", "saved.boxlite"])
            .args(flags)
            .assert()
            .failure()
            .stderr(contains("unexpected argument"));
    }
    assert!(server.requests.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkpoint_create_without_wait_handles_non_terminal_and_terminal_states() {
    let home = TempDir::new().unwrap();

    let creating = Server::start(|_| {
        let mut checkpoint = info("checkpoint-creating");
        checkpoint["state"] = json!("creating");
        checkpoint["size_bytes"] = json!(0);
        (StatusCode::ACCEPTED, checkpoint)
    })
    .await;
    cli(&home, &creating)
        .args(["checkpoint", "create", "source"])
        .assert()
        .success()
        .stdout("checkpoint-creating\n")
        .stderr(contains("checkpoint-creating"))
        .stderr(contains("boxlite checkpoint inspect checkpoint-creating"))
        .stderr(contains("--wait"));

    let ready = Server::start(|_| (StatusCode::OK, info("checkpoint-ready"))).await;
    cli(&home, &ready)
        .args(["checkpoint", "create", "source"])
        .assert()
        .success()
        .stdout("checkpoint-ready\n")
        .stderr("");

    let failed = Server::start(|_| {
        let mut checkpoint = info("checkpoint-failed");
        checkpoint["state"] = json!("failed");
        checkpoint["size_bytes"] = json!(0);
        checkpoint["error_reason"] = json!("disk export failed");
        (StatusCode::OK, checkpoint)
    })
    .await;
    cli(&home, &failed)
        .args(["checkpoint", "create", "source"])
        .assert()
        .failure()
        .stdout("")
        .stderr(contains("checkpoint-failed"))
        .stderr(contains("disk export failed"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkpoint_create_wait_polls_until_ready() {
    let home = TempDir::new().unwrap();
    let polls = Arc::new(Mutex::new(0usize));
    let polls_clone = polls.clone();
    let server = Server::start(move |request| {
        if request.method == "POST" {
            let mut checkpoint = info("checkpoint-wait-ok");
            checkpoint["state"] = json!("creating");
            checkpoint["size_bytes"] = json!(0);
            return (StatusCode::ACCEPTED, checkpoint);
        }
        let mut count = polls_clone.lock().unwrap();
        *count += 1;
        let mut checkpoint = info("checkpoint-wait-ok");
        if *count < 3 {
            checkpoint["state"] = json!("creating");
            checkpoint["size_bytes"] = json!(0);
        }
        (StatusCode::OK, checkpoint)
    })
    .await;
    cli(&home, &server)
        .args(["checkpoint", "create", "source", "--wait"])
        .assert()
        .success()
        .stdout("checkpoint-wait-ok\n")
        .stderr("");
    assert_eq!(*polls.lock().unwrap(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkpoint_create_wait_reports_failed_state_with_reason() {
    let home = TempDir::new().unwrap();
    let server = Server::start(|request| {
        let mut checkpoint = info("checkpoint-wait-fail");
        checkpoint["size_bytes"] = json!(0);
        if request.method == "POST" {
            checkpoint["state"] = json!("creating");
            (StatusCode::ACCEPTED, checkpoint)
        } else {
            checkpoint["state"] = json!("failed");
            checkpoint["error_reason"] = json!("guest timed out during quiesce");
            (StatusCode::OK, checkpoint)
        }
    })
    .await;
    cli(&home, &server)
        .args(["checkpoint", "create", "source", "--wait"])
        .assert()
        .failure()
        .stdout("")
        .stderr(contains("checkpoint-wait-fail"))
        .stderr(contains("guest timed out during quiesce"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkpoint_create_wait_handles_initial_terminal_states_without_polling() {
    let home = TempDir::new().unwrap();

    let ready = Server::start(|_| (StatusCode::OK, info("checkpoint-init-ready"))).await;
    cli(&home, &ready)
        .args(["checkpoint", "create", "source", "--wait"])
        .assert()
        .success()
        .stdout("checkpoint-init-ready\n")
        .stderr("");
    assert_eq!(ready.requests.lock().unwrap().len(), 1);

    let failed = Server::start(|_| {
        let mut checkpoint = info("checkpoint-init-failed");
        checkpoint["state"] = json!("failed");
        checkpoint["size_bytes"] = json!(0);
        checkpoint["error_reason"] = json!("box not running");
        (StatusCode::OK, checkpoint)
    })
    .await;
    cli(&home, &failed)
        .args(["checkpoint", "create", "source", "--wait"])
        .assert()
        .failure()
        .stdout("")
        .stderr(contains("checkpoint-init-failed"))
        .stderr(contains("box not running"));
    assert_eq!(failed.requests.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkpoint_create_wait_fails_on_unexpected_state() {
    let home = TempDir::new().unwrap();
    let server = Server::start(|request| {
        let mut checkpoint = info("checkpoint-wait-1");
        checkpoint["size_bytes"] = json!(0);
        if request.method == "POST" {
            checkpoint["state"] = json!("creating");
            (StatusCode::ACCEPTED, checkpoint)
        } else {
            checkpoint["state"] = json!("deleting");
            (StatusCode::OK, checkpoint)
        }
    })
    .await;
    cli(&home, &server)
        .args(["checkpoint", "create", "source", "--wait"])
        .assert()
        .failure()
        .stdout("")
        .stderr(contains("checkpoint-wait-1"))
        .stderr(contains("unexpected state deleting"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkpoint_create_wait_includes_id_when_polling_fails() {
    let home = TempDir::new().unwrap();
    let server = Server::start(|request| {
        if request.method == "POST" {
            let mut checkpoint = info("checkpoint-poll-err");
            checkpoint["state"] = json!("creating");
            checkpoint["size_bytes"] = json!(0);
            (StatusCode::ACCEPTED, checkpoint)
        } else {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"message": "backend unavailable"}),
            )
        }
    })
    .await;
    cli(&home, &server)
        .args(["checkpoint", "create", "source", "--wait"])
        .assert()
        .failure()
        .stdout("")
        .stderr(contains("checkpoint-poll-err"))
        .stderr(contains("boxlite checkpoint inspect checkpoint-poll-err"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkpoint_create_wait_performs_final_poll_before_timeout() {
    let home = TempDir::new().unwrap();
    let polls = Arc::new(Mutex::new(0usize));
    let polls_clone = polls.clone();
    let started_at = Arc::new(Mutex::new(None::<std::time::Instant>));
    let started_at_clone = started_at.clone();
    let third_poll_elapsed = Arc::new(Mutex::new(None::<Duration>));
    let third_poll_elapsed_clone = third_poll_elapsed.clone();

    let server = Server::start(move |request| {
        if request.method == "POST" {
            *started_at_clone.lock().unwrap() = Some(std::time::Instant::now());
            let mut checkpoint = info("checkpoint-final-poll");
            checkpoint["state"] = json!("creating");
            checkpoint["size_bytes"] = json!(0);
            return (StatusCode::ACCEPTED, checkpoint);
        }
        let mut count = polls_clone.lock().unwrap();
        *count += 1;
        let mut checkpoint = info("checkpoint-final-poll");
        if *count < 3 {
            checkpoint["state"] = json!("creating");
            checkpoint["size_bytes"] = json!(0);
        } else if let Some(started) = *started_at_clone.lock().unwrap() {
            *third_poll_elapsed_clone.lock().unwrap() = Some(started.elapsed());
        }
        (StatusCode::OK, checkpoint)
    })
    .await;

    // With 250ms -> 500ms -> 1s backoff and a 1s timeout, poll #3 only runs
    // because FINAL_POLL_RESERVE triggers one last check before the deadline.
    cli(&home, &server)
        .args(["checkpoint", "create", "source", "--wait", "--timeout", "1"])
        .assert()
        .success()
        .stdout("checkpoint-final-poll\n")
        .stderr("");
    assert_eq!(*polls.lock().unwrap(), 3);
    let elapsed = third_poll_elapsed.lock().unwrap().unwrap();
    assert!(
        elapsed >= Duration::from_millis(750),
        "expected final poll near deadline, got {elapsed:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkpoint_create_wait_times_out_when_still_creating() {
    let home = TempDir::new().unwrap();
    let server = Server::start(|_| {
        let mut checkpoint = info("checkpoint-wait-timeout");
        checkpoint["state"] = json!("creating");
        checkpoint["size_bytes"] = json!(0);
        (StatusCode::OK, checkpoint)
    })
    .await;
    cli(&home, &server)
        .args(["checkpoint", "create", "source", "--wait", "--timeout", "1"])
        .assert()
        .failure()
        .stdout("")
        .stderr(contains("timed out"))
        .stderr(contains("1s"))
        .stderr(contains("checkpoint-wait-timeout"))
        .stderr(contains(
            "boxlite checkpoint inspect checkpoint-wait-timeout",
        ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkpoint_create_wait_times_out_during_slow_poll() {
    let home = TempDir::new().unwrap();
    let app = Router::new().fallback(|request: Request<Body>| async move {
        if request.method() == "POST" {
            let mut checkpoint = info("checkpoint-slow-poll");
            checkpoint["state"] = json!("creating");
            checkpoint["size_bytes"] = json!(0);
            return (StatusCode::ACCEPTED, Json(checkpoint)).into_response();
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
        (StatusCode::OK, Json(info("checkpoint-slow-poll"))).into_response()
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let mut command = Command::new(assert_cmd::cargo::cargo_bin!("boxlite"));
    command
        .env("BOXLITE_HOME", home.path())
        .env("BOXLITE_API_KEY", "cp-key")
        .env_remove("BOXLITE_REST_URL")
        .env_remove("BOXLITE_CONTEXT")
        .env_remove("BOXLITE_PROFILE")
        .env_remove("BOXLITE_REST_PATH_PREFIX")
        .env_remove("BOXLITE_SECURITY")
        .timeout(Duration::from_secs(4))
        .args([
            "--url",
            &url,
            "--path-prefix",
            "tenant",
            "checkpoint",
            "create",
            "source",
            "--wait",
            "--timeout",
            "1",
        ]);
    for variable in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ] {
        command.env_remove(variable);
    }
    command
        .assert()
        .failure()
        .stdout("")
        .stderr(contains("timed out"))
        .stderr(contains("1s"))
        .stderr(contains("checkpoint-slow-poll"))
        .stderr(contains("boxlite checkpoint inspect checkpoint-slow-poll"));

    task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkpoint_create_rejects_invalid_wait_timeout_combinations_before_http() {
    let home = TempDir::new().unwrap();
    let server = Server::start(|_| panic!("rejected flags must not hit HTTP")).await;
    cli(&home, &server)
        .args(["checkpoint", "create", "source", "--timeout", "10"])
        .assert()
        .failure()
        .stderr(contains("--wait"));
    cli(&home, &server)
        .args(["checkpoint", "create", "source", "--wait", "--timeout", "0"])
        .assert()
        .failure()
        .stderr(contains("invalid value '0' for '--timeout <TIMEOUT>'"));
    cli(&home, &server)
        .args([
            "checkpoint",
            "create",
            "source",
            "--wait",
            "--timeout",
            "18446744073709551615",
        ])
        .assert()
        .failure()
        .stderr(contains("invalid value '18446744073709551615'"));
    assert!(server.requests.lock().unwrap().is_empty());
}

fn table_cells_for_row(table: &str, id: &str) -> Vec<String> {
    let line = table
        .lines()
        .find(|line| line.split('│').nth(1).is_some_and(|cell| cell.trim() == id))
        .unwrap_or_else(|| panic!("row for {id} not found in:\n{table}"));
    line.split('│')
        .skip(1)
        .map(|cell| cell.trim().to_string())
        .filter(|cell| !cell.is_empty())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkpoint_list_formats_zero_size_and_error_column_only_when_needed() {
    let home = TempDir::new().unwrap();
    let long_reason = format!("上传失败\n详细原因: {}", "中".repeat(60));
    let mut creating = info("cp-creating");
    creating["state"] = json!("creating");
    creating["size_bytes"] = json!(0);
    let mut failed = info("cp-failed");
    failed["state"] = json!("failed");
    failed["size_bytes"] = json!(0);
    failed["error_reason"] = json!(long_reason);
    let ready = info("cp-ready");
    let mixed = vec![ready.clone(), creating, failed.clone()];
    let mixed_resp = mixed.clone();

    let server = Server::start(move |request| {
        let checkpoints = if request.path.ends_with("/checkpoints") {
            mixed_resp.clone()
        } else {
            vec![failed.clone()]
        };
        if request.path.ends_with("/checkpoints") {
            (StatusCode::OK, json!({"checkpoints": checkpoints}))
        } else {
            (StatusCode::OK, checkpoints[0].clone())
        }
    })
    .await;

    let table_output = cli(&home, &server)
        .args(["checkpoint", "list"])
        .assert()
        .success()
        .stdout(contains("ERROR"))
        .stdout(contains("上传失败 详细原因:"))
        .stdout(contains("..."))
        .get_output()
        .stdout
        .clone();
    let table_str = String::from_utf8(table_output).unwrap();
    assert!(!table_str.contains("0B"), "unexpected 0B in:\n{table_str}");
    let ready_cells = table_cells_for_row(&table_str, "cp-ready");
    let creating_cells = table_cells_for_row(&table_str, "cp-creating");
    let failed_cells = table_cells_for_row(&table_str, "cp-failed");
    assert_eq!(ready_cells[5], "4.0KiB", "{ready_cells:?}");
    assert_eq!(ready_cells[7], "-", "{ready_cells:?}");
    assert_eq!(creating_cells[5], "-", "{creating_cells:?}");
    assert_eq!(creating_cells[7], "-", "{creating_cells:?}");
    assert_eq!(failed_cells[5], "-", "{failed_cells:?}");
    assert!(failed_cells[7].ends_with("..."), "{failed_cells:?}");

    cli(&home, &server)
        .args(["checkpoint", "get", "cp-failed", "--format", "table"])
        .assert()
        .success()
        .stdout(contains("ERROR"))
        .stdout(contains("上传失败 详细原因:"))
        .stdout(contains("..."));

    let json_output = cli(&home, &server)
        .args(["checkpoint", "list", "--format", "json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let parsed: Value = serde_json::from_slice(&json_output).unwrap();
    assert_eq!(parsed[2]["error_reason"], json!(long_reason));
    assert_eq!(parsed[1]["size_bytes"], json!(0));

    let yaml_output = cli(&home, &server)
        .args(["checkpoint", "list", "--format", "yaml"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let parsed_yaml: Value = serde_yaml::from_slice(&yaml_output).unwrap();
    assert_eq!(parsed_yaml[2]["error_reason"], json!(long_reason));
    assert_eq!(parsed_yaml[1]["size_bytes"], json!(0));

    cli(&home, &server)
        .args(["checkpoint", "list", "-q"])
        .assert()
        .success()
        .stdout("cp-ready\ncp-creating\ncp-failed\n");

    let mut ready_with_reason = ready.clone();
    ready_with_reason["id"] = json!("cp-warn");
    ready_with_reason["error_reason"] = json!("transient warning");
    let reason_only_server = Server::start(move |_| {
        (
            StatusCode::OK,
            json!({"checkpoints": [ready_with_reason.clone()]}),
        )
    })
    .await;
    let reason_only_output = cli(&home, &reason_only_server)
        .args(["checkpoint", "list"])
        .assert()
        .success()
        .stdout(contains("ERROR"))
        .stdout(contains("transient warning"))
        .get_output()
        .stdout
        .clone();
    let reason_only_table = String::from_utf8(reason_only_output).unwrap();
    assert_eq!(
        table_cells_for_row(&reason_only_table, "cp-warn")[7],
        "transient warning"
    );

    let healthy_server =
        Server::start(move |_| (StatusCode::OK, json!({"checkpoints": [ready.clone()]}))).await;
    let healthy_output = cli(&home, &healthy_server)
        .args(["checkpoint", "list"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let healthy_table = String::from_utf8(healthy_output).unwrap();
    assert!(
        !healthy_table.contains("ERROR"),
        "healthy list must omit ERROR column:\n{healthy_table}"
    );
}

#[test]
fn checkpoint_list_help_mentions_creating_and_failed_states() {
    Command::new(assert_cmd::cargo::cargo_bin!("boxlite"))
        .args(["checkpoint", "list", "--help"])
        .assert()
        .success()
        .stdout(contains("creating"))
        .stdout(contains("failed"));
}
