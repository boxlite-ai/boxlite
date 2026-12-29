//! A cloud stop can be acknowledged while the box is still running.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::Request;
use axum::http::{Method, StatusCode};
use axum::response::IntoResponse;
use axum::{Json, Router};
use serde_json::json;
use tokio::net::TcpListener;
use tokio::process::Command;

async fn restart(final_status: &'static str) -> (std::process::Output, Vec<&'static str>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let events = Arc::new(Mutex::new(Vec::new()));
    let recorded = events.clone();
    let app = Router::new().fallback(move |request: Request| {
        let recorded = recorded.clone();
        async move {
            let mut events = recorded.lock().unwrap();
            let (code, status) = match (request.method(), request.uri().path()) {
                (&Method::GET, "/v1/boxes/demo") if events.is_empty() => {
                    (StatusCode::OK, "running")
                }
                (&Method::POST, "/v1/boxes/box123/stop") => {
                    events.push("stop");
                    (StatusCode::CREATED, "running")
                }
                (&Method::GET, "/v1/boxes/demo" | "/v1/boxes/box123") => {
                    let status = match events.last() {
                        Some(&"stop") => "running",
                        Some(&"running") => "stopping",
                        _ => final_status,
                    };
                    events.push(status);
                    if status == "missing" {
                        return StatusCode::NOT_FOUND.into_response();
                    }
                    (StatusCode::OK, status)
                }
                (&Method::POST, "/v1/boxes/box123/start") => {
                    let ready = events.last() == Some(&"stopped");
                    events.push("start");
                    if !ready {
                        return (StatusCode::CONFLICT, "State change in progress").into_response();
                    }
                    (StatusCode::CREATED, "running")
                }
                _ => return StatusCode::BAD_REQUEST.into_response(),
            };
            let body = json!({
                "box_id": "box123", "name": "demo", "status": status,
                "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
                "image": "alpine:latest", "cpus": 1, "memory_mib": 512
            });
            (code, Json(body)).into_response()
        }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let home = tempfile::tempdir().unwrap();
    let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("boxlite"));
    cmd.env_clear()
        .env("BOXLITE_TELEMETRY", "off")
        .env("HOME", home.path())
        .arg("--home")
        .arg(home.path())
        .args(["--url", &url, "restart", "demo"])
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(30), cmd.output())
        .await
        .expect("restart did not finish promptly")
        .unwrap();
    let events = events.lock().unwrap().clone();
    (output, events)
}

#[tokio::test]
async fn restart_waits_for_stop_before_starting() {
    let (output, events) = restart("stopped").await;
    assert!(output.status.success(), "{output:?} {events:?}");
    assert_eq!(output.stdout, b"demo\n");
    assert!(events.starts_with(&["stop", "running", "stopping", "stopped"]));
    assert_eq!(events.iter().filter(|&&e| e == "start").count(), 1);
}

#[rstest::rstest]
#[case("failed")]
#[case("unknown")]
#[case("missing")]
#[tokio::test]
async fn restart_skips_start_when_stop_cannot_be_confirmed(#[case] status: &'static str) {
    let (output, events) = restart(status).await;
    assert!(!output.status.success(), "{output:?}");
    assert_eq!(events, ["stop", "running", "stopping", status]);
}
