//! Exercise the native App management CLI against the hosted application's HTTP contract.

use assert_cmd::Command;
use axum::{
    Router,
    body::Bytes,
    extract::Request,
    http::{HeaderMap, Method, Uri, header},
    response::IntoResponse,
};
use serde_json::{Value, json};
use std::{
    fs,
    sync::{Arc, Mutex},
};
use tempfile::TempDir;

fn cli(dir: &TempDir, url: Option<&str>, args: &[&str]) -> Command {
    let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("boxlite"));
    cmd.env_clear()
        .env("BOXLITE_TELEMETRY", "off")
        .env("HOME", dir.path())
        .current_dir(dir.path());
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        cmd.env("LLVM_PROFILE_FILE", profile);
    }
    if let Some(url) = url {
        cmd.args(["--url", url, "--path-prefix", "org"])
            .env("BOXLITE_API_KEY", "test-key");
    }
    cmd.args(["app", "--json"]).args(args);
    cmd
}

async fn server(
    handler: impl Fn(Method, Uri, HeaderMap, Bytes) -> (&'static str, String)
    + Clone
    + Send
    + Sync
    + 'static,
) -> String {
    let app = Router::new().fallback(move |req: Request| {
        let handler = handler.clone();
        async move {
            let (parts, body) = req.into_parts();
            assert_eq!(parts.headers[header::AUTHORIZATION], "Bearer test-key");
            let bytes = axum::body::to_bytes(body, 1024 * 1024).await.unwrap();
            let (kind, content) = handler(parts.method, parts.uri, parts.headers, bytes);
            ([(header::CONTENT_TYPE, kind)], content).into_response()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

fn output(mut cmd: Command) -> Value {
    let assertion = cmd.assert().success();
    serde_json::from_slice(&assertion.get_output().stdout).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn app_lifecycle_uses_selected_target_and_requires_confirmation() {
    let dir = tempfile::tempdir().unwrap();
    let url = server(|method,uri,headers,body| {
        let path = uri.path().strip_prefix("/v1/org/").unwrap();
        let doc = match (method.as_str(),path) {
            ("POST","apps") => {
                assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(),json!({"name":"shop"}));
                json!({"app":"shop","prompt":"start here"})
            }
            ("GET","apps/deleted/view") => {
                assert_eq!(uri.query(),Some("env=main"));
                json!({"appId":"id1"})
            }
            ("GET","apps/shop") => json!({"name":"shop","envs":[{"name":"main"}]}),
            ("GET","apps/id1") => json!({"name":"deleted","envs":[{"name":"stage","url":null,"status":"not_deployed","access":"private"}]}),
            ("GET","apps/deleted") => json!([{"name":"shop","deletedAt":"today"}]),
            ("GET","apps") => json!([{"name":"shop"}]),
            ("DELETE","apps/shop"|"apps/deleted/shop") => json!({}),
            ("POST","apps/deleted/shop/restore") => {
                assert_eq!(headers.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()), Some("0"));
                assert!(body.is_empty());
                json!({"name":"shop"})
            }
            _ => panic!("unexpected {method} {uri}"),
        };
        ("application/json",doc.to_string())
    }).await;
    let call = |args: &[&str]| cli(&dir, Some(&url), args);
    let project = tempfile::tempdir().unwrap();
    let linked = output(cli(&project, Some(&url), &["init", "shop", "--create"]));
    assert_eq!(linked["app"], "shop");
    assert!(project.path().join(".boxlite/link.json").is_file());
    assert_eq!(output(call(&["ls"]))[0]["name"], "shop");
    assert_eq!(
        output(call(&["--app", "deleted", "--env", "stage", "status"]))["status"],
        "not_deployed"
    );
    for args in [
        &["delete", "shop"][..],
        &["--app", "shop", "rollback", "3", "--with-database"],
    ] {
        let refused = cli(&dir, None, args).assert().code(10).stdout("");
        let error: Value = serde_json::from_slice(&refused.get_output().stderr).unwrap();
        assert_eq!(error["error"]["code"], "confirmation_required");
    }
    assert_eq!(
        output(call(&["delete", "shop", "--yes"]))["permanent"],
        false
    );
    assert_eq!(
        output(call(&["list", "--deleted"]))[0]["deletedAt"],
        "today"
    );
    assert_eq!(output(call(&["restore", "shop"]))["name"], "shop");
    assert_eq!(
        output(call(&["delete", "shop", "--permanent", "--yes"]))["permanent"],
        true
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn app_vars_preserve_manifest_and_keep_secret_values_off_disk_and_stdout() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = dir.path().join("boxlite.toml");
    fs::write(
        &manifest,
        "# project settings\n[variables]\nLOG_LEVEL = 'warn' # displayed level\n",
    )
    .unwrap();
    let actions = Arc::new(Mutex::new(Vec::new()));
    let seen = actions.clone();
    let url = server(move |method,uri,_,body| {
        let response = match (method.as_str(),uri.path()) {
            ("PUT","/v1/org/apps/shop/secrets/api-token") => {
                assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(),json!({"value":"test-only-value"}));
                json!({"name":"app/api-token","created":true})
            }
            ("GET","/v1/org/apps/shop/envs/stage/vars") => json!([
                {"name":"LOG_LEVEL","value":"warn","source":"boxlite.toml","secret":false,"resolved":true},
                {"name":"API_TOKEN","value":null,"source":"secret app/api-token","secret":true,"resolved":true}
            ]),
            ("POST","/v1/org/apps/shop/actions") => {
                assert_eq!(uri.query(),Some("env=stage"));
                seen.lock().unwrap().push(serde_json::from_slice::<Value>(&body).unwrap());
                json!({"app":"shop"})
            }
            _ => panic!("unexpected {method} {uri}"),
        };
        ("application/json",response.to_string())
    }).await;
    let call = |args: &[&str]| {
        let mut argv = vec!["--app", "shop", "--env", "stage", "vars"];
        argv.extend_from_slice(args);
        cli(&dir, Some(&url), &argv)
    };
    output(call(&["set", "LOG_LEVEL=debug"]));
    let mut bind = call(&["set", "API_TOKEN", "--secret"]);
    bind.write_stdin("test-only-value\r\n");
    let result = output(bind);
    assert_eq!(result["secrets"]["API_TOKEN"], "app/api-token");
    assert!(!result.to_string().contains("test-only-value"));
    let file = fs::read_to_string(&manifest).unwrap();
    assert!(file.contains("# displayed level"));
    assert!(file.contains("app/api-token"));
    assert!(!file.contains("test-only-value"));
    let listed = output(call(&["list"]));
    assert_eq!(listed[0]["local_change"], "changed");
    assert_eq!(listed[1]["value"], Value::Null);
    output(call(&["set", "LOG_LEVEL=trace", "--online"]));
    let mut secret = call(&["set", "API_TOKEN", "--secret", "--online"]);
    secret.write_stdin("another-test-value");
    output(secret);
    output(call(&["set", "TOKEN", "--from", "org/shared", "--online"]));
    output(call(&["unset", "API_TOKEN", "--secret", "--online"]));
    assert_eq!(
        *actions.lock().unwrap(),
        vec![
            json!({"type":"setVariable","name":"LOG_LEVEL","value":"trace"}),
            json!({"type":"addSecret","name":"API_TOKEN","value":"another-test-value"}),
            json!({"type":"referenceSecret","name":"TOKEN","from":"org/shared"}),
            json!({"type":"removeSecret","name":"API_TOKEN"}),
        ]
    );
    assert_eq!(
        output(call(&["unset", "API_TOKEN", "--secret"]))["unset"],
        json!(["API_TOKEN"])
    );
    assert!(
        !fs::read_to_string(&manifest)
            .unwrap()
            .contains("app/api-token")
    );
    let bad = call(&["set", "API_TOKEN=test-only-value", "--secret"])
        .assert()
        .failure()
        .stdout("");
    assert!(!String::from_utf8_lossy(&bad.get_output().stderr).contains("test-only-value"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn app_logs_filters_search_and_follow() {
    let dir = tempfile::tempdir().unwrap();
    let url = server(|method, uri, _, _| {
        assert_eq!(method, Method::GET);
        let logs = [
            json!({"level":"error","source":"web","line":"Timeout","deployment":3}),
            json!({"level":"info","source":"web","line":"Timeout","deployment":3}),
            json!({"level":"error","source":"web","line":"Starting","deployment":3}),
        ];
        match uri.path() {
            "/v1/org/apps/shop/envs/main/logs/search" => {
                let q = uri.query().unwrap();
                assert!(
                    q.contains("limit=5000")
                        && q.contains("level=error")
                        && q.contains("deployment=3")
                );
                ("application/json", json!(logs).to_string())
            }
            "/v1/org/apps/shop/envs/main/logs" => {
                assert_eq!(uri.query(), Some("follow=1"));
                let body = logs
                    .iter()
                    .map(|line| format!("event: log\ndata: {line}\n\n"))
                    .collect();
                ("text/event-stream", body)
            }
            _ => panic!("unexpected {uri}"),
        }
    })
    .await;
    let mut args = vec![
        "--app",
        "shop",
        "logs",
        "--grep",
        "timeout",
        "--level",
        "error",
        "--deployment",
        "3",
    ];
    let records = output(cli(&dir, Some(&url), &args));
    assert_eq!(records.as_array().unwrap().len(), 1);
    args.push("--follow");
    let row = output(cli(&dir, Some(&url), &args));
    assert_eq!(row, records[0]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn app_rollback_waits_for_the_new_release_and_updates_only_its_environment() {
    let dir = tempfile::tempdir().unwrap();
    let url = server(|method,uri,_,body| match (method.as_str(),uri.path()) {
        ("POST","/v1/org/apps/shop/envs/qa/deployments") => {
            assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(),
                json!({"kind":"rollback","to":2,"with_database":true,"message":"previous release"}));
            ("application/json", json!({"number":8,"kind":"rollback","status":"queued"}).to_string())
        }
        ("GET","/v1/org/apps/shop/envs/qa/deployments/8/events") => ("text/event-stream",
            format!("id: 1\nevent: done\ndata: {}\n\n",json!({"status":"live","deployment":{"kind":"rollback","number":8,"status":"live","spec_version":9}}))),
        _ => panic!("unexpected {method} {uri}"),
    }).await;
    fs::create_dir(dir.path().join(".boxlite")).unwrap();
    let link = dir.path().join(".boxlite/link.json");
    fs::write(
        &link,
        json!({"app":"shop","env":"main","api_url":format!("{url}/v1/org"),"base_version":4})
            .to_string(),
    )
    .unwrap();
    assert_eq!(
        output(cli(
            &dir,
            Some(&url),
            &[
                "--env",
                "qa",
                "rollback",
                "2",
                "--yes",
                "--with-database",
                "-m",
                "previous release"
            ]
        ))["status"],
        "live"
    );
    let saved: Value = serde_json::from_slice(&fs::read(link).unwrap()).unwrap();
    assert_eq!(saved["base_version"], 4);
    assert_eq!(saved["base_versions"]["qa"], 9);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn app_rollback_reports_the_billing_refusal_from_the_failed_deployment() {
    let dir = tempfile::tempdir().unwrap();
    let url = server(|method, uri, _, _| {
        let path = uri
            .path()
            .strip_prefix("/v1/org/apps/shop/envs/main/")
            .unwrap();
        match (method.as_str(), path) {
            ("POST", "deployments") => (
                "application/json",
                json!({"number":8,"kind":"rollback","status":"queued"}).to_string(),
            ),
            ("GET", "deployments/8/events") => (
                "text/event-stream",
                format!(
                    "event: done\ndata: {}\n\n",
                    json!({"deployment":{"status":"failed"}})
                ),
            ),
            ("GET", "deployments/8") => (
                "application/json",
                json!({"error":{"code":"insufficient_balance","message":"Insufficient balance. Top up your organization to continue."}})
                    .to_string(),
            ),
            _ => panic!("unexpected {method} {uri}"),
        }
    })
    .await;
    let refused = cli(
        &dir,
        Some(&url),
        &["--app", "shop", "rollback", "2", "--yes"],
    )
    .assert()
    .failure()
    .stdout("");
    let detail: Value = serde_json::from_slice(&refused.get_output().stderr).unwrap();
    assert_eq!(
        detail["error"],
        json!({"code":"insufficient_balance","message":"Insufficient balance. Top up your organization to continue.","next":"Top up the organization, wait for the balance to sync, then retry.","deployment":8})
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_environment_deletion_and_database_only_restore_stay_scoped() {
    let dir = tempfile::tempdir().unwrap();
    let url = server(|method, uri, _, body| {
        let doc = match (method.as_str(), uri.path()) {
            ("DELETE", "/v1/org/apps/shop/envs/staging") => json!({"deleted":"staging"}),
            ("POST", "/v1/org/apps/shop/envs/staging/db/restore") => {
                let body: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(body, json!({"snapshot":"backup-1"}));
                json!({"restored_to":"backup-1", "preserved_as":"before-restore"})
            }
            _ => panic!("unexpected {method} {uri}"),
        };
        ("application/json", doc.to_string())
    })
    .await;
    let call = |args: &[&str]| cli(&dir, Some(&url), args);
    call(&["delete", "shop", "--env", "main", "--yes"])
        .assert()
        .code(5);
    call(&["delete", "shop", "--env", "staging"])
        .assert()
        .code(10);
    call(&["delete", "shop", "--env", "staging", "--permanent", "--yes"])
        .assert()
        .failure();
    assert_eq!(
        output(call(&["delete", "shop", "--env", "staging", "--yes"]))["deleted"],
        "staging"
    );
    let mut rollback = vec![
        "--app",
        "shop",
        "--env",
        "staging",
        "rollback",
        "--snapshot",
        "backup-1",
    ];
    call(&rollback).assert().code(10);
    rollback.push("--yes");
    assert_eq!(output(call(&rollback))["preserved_as"], "before-restore");
}
