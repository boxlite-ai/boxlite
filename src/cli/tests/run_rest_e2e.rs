//! End-to-end for `boxlite run --url` — the REST data plane, over the wire.
//!
//! The other run-semantics tests drive the local runtime directly. This one
//! goes through the whole REST path a cloud user hits: the CLI builds a REST
//! runtime, `run` creates the box with `POST /v1/boxes` and attaches to its main
//! command with `GET /v1/boxes/{id}/attach`, and `boxlite serve` on the far end
//! runs it on a real local runtime and streams it back.
//!
//! It is the round-trip that unit tests can only approximate: the serve tests
//! prove the route is registered and the client method is wired; only this
//! proves a command's output and exit code actually make it back across the
//! socket. That path's *breakage* — `run --url` starting the box server-side and
//! attaching too late to see a fast command — was a release blocker; without an
//! e2e it is guarded by nothing that exercises the wire.

mod common;

use common::serve::ServeChild;
use std::process::Command;

/// `run --url IMAGE COMMAND` must stream the main command's output back and exit
/// with its code — even for a command that finishes immediately.
///
/// The command prints a line and exits non-zero in one breath. If the client
/// attached only *after* the box started (the bug the create → attach → start
/// ordering removes), a fast command could be gone before the attach landed:
/// stdout empty, and the exit code synthesized rather than real. So both halves
/// are load-bearing — the marker proves the stream connected in time, the code
/// proves it propagated across the wire.
#[test]
fn run_over_rest_streams_output_and_propagates_exit_code() {
    let serve = ServeChild::start();
    let client_home = boxlite_test_utils::home::PerTestBoxHome::new();

    let out = Command::new(env!("CARGO_BIN_EXE_boxlite"))
        .arg("--home")
        .arg(&client_home.path)
        .arg("--url")
        .arg(serve.url())
        .args([
            "run",
            "--rm",
            "alpine:latest",
            "sh",
            "-c",
            "echo hello-over-rest; exit 7",
        ])
        .output()
        .expect("run --url");

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stdout.contains("hello-over-rest"),
        "the main command's stdout must round-trip over REST — stdout={stdout:?} stderr={stderr:?}"
    );
    assert_eq!(
        out.status.code(),
        Some(7),
        "the main command's exit code must propagate over REST — stderr={stderr:?}"
    );

    // `--rm` removes the box a beat after the command exits; wait for that before
    // the server is torn down.
    serve.wait_until_no_boxes();
}

#[tokio::test]
async fn outbound_retries_the_same_key_after_the_box_starts() {
    let token = "synthetic-outbound-retry";
    let serve = ServeChild::start_with(&["--api-key", token], Some(token));
    let client = reqwest::Client::new();
    let base = serve.url();
    let created: serde_json::Value = client
        .post(format!("{base}/v1/boxes"))
        .bearer_auth(token)
        .json(&serde_json::json!({"image": "alpine:latest"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = created["box_id"].as_str().unwrap();
    let box_url = format!("{base}/v1/boxes/{id}");
    let policy_url = format!("{box_url}/network/outbound");
    let disabled = serde_json::json!({"mode": "disabled", "allow_net": []});
    let enabled = serde_json::json!({"mode": "enabled", "allow_net": []});
    let keyed = client
        .put(&policy_url)
        .bearer_auth(token)
        .header("idempotency-key", uuid::Uuid::new_v4().to_string())
        .json(&disabled);
    let stopped = keyed.try_clone().unwrap().send().await.unwrap();
    assert_eq!(stopped.status(), reqwest::StatusCode::CONFLICT);
    assert_eq!(
        stopped.json::<serde_json::Value>().await.unwrap()["error"]["code"],
        "invalid_state"
    );

    client
        .post(format!("{box_url}/start"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let details = || async {
        client
            .get(&box_url)
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<serde_json::Value>()
            .await
            .unwrap()
    };
    let apply = || async {
        keyed
            .try_clone()
            .unwrap()
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<serde_json::Value>()
            .await
            .unwrap()
    };
    assert_eq!(apply().await, disabled);
    assert_eq!(details().await["network"]["outbound"], disabled);

    client
        .put(&policy_url)
        .bearer_auth(token)
        .json(&enabled)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(apply().await, disabled);
    assert_eq!(details().await["network"]["outbound"], enabled);
    client
        .delete(&box_url)
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
}
