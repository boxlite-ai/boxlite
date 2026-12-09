use axum::{
    Json, Router,
    extract::Query,
    http::{HeaderMap, StatusCode},
    routing::get,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use tokio::process::Command;

#[tokio::test]
async fn ci_list_uses_the_context_inventory_for_table_and_structured_output() {
    let router = Router::new().route("/v1/team/ci/runners", get(
        |headers: HeaderMap, Query(query): Query<HashMap<String, String>>| async move {
            if headers.get("authorization").and_then(|v| v.to_str().ok()) != Some("Bearer fixture-key") {
                return Err(StatusCode::FORBIDDEN);
            }
            let page = query["page"].parse::<u32>().unwrap();
            let items = match (page, query["limit"].as_str()) {
                (1, "25") => vec![
                    json!({"name":"ci-jit-running","id":"box1","state":"started","createdAt":"2026-11-01T01:02:03Z","githubRun":{"repository":"octo/project","id":48278807173_u64}}),
                    json!({"name":"ci-jit-ready","id":"box2","state":"started","createdAt":"2026-11-02T01:02:03Z","githubRun":null}),
                ],
                (2, "2") => vec![],
                _ => return Err(StatusCode::BAD_REQUEST),
            };
            Ok(Json(json!({"page":page, "totalPages":1, "total":2, "items":items})))
        },
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let home = tempfile::TempDir::new().unwrap();
    let cli = || {
        let mut command = Command::new(assert_cmd::cargo::cargo_bin!("boxlite"));
        command
            .arg("--home")
            .arg(home.path())
            .args(["--url", &url, "--path-prefix", "team", "ci", "list"])
            .env("BOXLITE_API_KEY", "fixture-key");
        command
    };
    let table = cli().output().await.unwrap();
    assert!(
        table.status.success(),
        "{}",
        String::from_utf8_lossy(&table.stderr)
    );
    let table = String::from_utf8(table.stdout).unwrap();
    for expected in [
        "box1",
        "octo/project:48278807173",
        "2026-11-01 01:02:03 UTC",
        "ci-jit-ready",
        "—",
    ] {
        assert!(table.contains(expected), "{table}");
    }
    let output = cli().args(["--format", "json"]).output().await.unwrap();
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["items"][0]["githubRun"]["id"], 48278807173_u64);
    assert_eq!(value["items"][0]["createdAt"], "2026-11-01T01:02:03Z");
    assert_eq!(value["items"][1]["githubRun"], Value::Null);
    let empty = cli()
        .args(["--page", "2", "--limit", "2", "--format", "yaml"])
        .output()
        .await
        .unwrap();
    let value: Value = serde_yaml::from_slice(&empty.stdout).unwrap();
    assert_eq!(value, json!({"items":[],"page":2,"totalPages":1,"total":2}));
    for args in [["--page", "0"], ["--limit", "0"], ["--limit", "201"]] {
        assert!(!cli().args(args).output().await.unwrap().status.success());
    }
    let denied = cli()
        .env("BOXLITE_API_KEY", "other-key")
        .output()
        .await
        .unwrap();
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("403"));
    server.abort();
}
