use axum::{
    Json, Router,
    extract::Query,
    http::{HeaderMap, StatusCode},
    routing::get,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;
use tokio::process::Command;

fn isolated_cli(home: &Path) -> std::process::Command {
    let mut cli = std::process::Command::new(assert_cmd::cargo::cargo_bin!("boxlite"));
    cli.env_clear()
        .current_dir(home)
        .env("HOME", home)
        .env("BOXLITE_API_KEY", "fixture-key");
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        cli.env("LLVM_PROFILE_FILE", profile);
    }
    cli
}

#[rstest::rstest]
#[case::empty_prefix("", Some(""), "/v1/ci/runners")]
#[case::nested_prefix("", Some("region/team"), "/v1/region/team/ci/runners")]
#[case::versioned_url("/v1", Some("team"), "/v1/team/ci/runners")]
#[case::env_org_url("/v1/team", None, "/v1/team/ci/runners")]
#[tokio::test]
async fn ci_list_routes_to_context(
    #[case] base_path: &str,
    #[case] prefix: Option<&str>,
    #[case] expected: &str,
) {
    let router = Router::new().route(
        expected,
        get(|| async { Json(json!({"items": [], "page": 1, "totalPages": 1, "total": 0})) }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}{base_path}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let home = tempfile::tempdir().unwrap();
    let mut cli = Command::from(isolated_cli(home.path()));
    if let Some(prefix) = prefix {
        cli.args(["--url", &url, "--path-prefix", prefix]);
    } else {
        cli.env("BOXLITE_API_URL", &url);
    }
    let output = cli.args(["ci", "list"]).output().await.unwrap();
    server.abort();
    assert!(
        output.status.success(),
        "expected GET {expected}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn ci_list_rejects_plaintext_remote_environment_url() {
    let home = tempfile::tempdir().unwrap();
    assert_cmd::Command::from_std(isolated_cli(home.path()))
        .env("BOXLITE_API_URL", "http://ci.invalid/v1/team")
        .env("HTTP_PROXY", "http://127.0.0.1:0")
        .args(["ci", "list"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("CI requires HTTPS"));
}

#[tokio::test]
async fn ci_list_uses_the_context_inventory_for_table_and_structured_output() {
    let router = Router::new().route("/v1/team/ci/runners", get(
        |headers: HeaderMap, Query(query): Query<HashMap<String, String>>| async move {
            if headers.get("authorization").and_then(|v| v.to_str().ok()) != Some("Bearer fixture-key") {
                return Err(StatusCode::FORBIDDEN);
            }
            let page = query["page"].parse::<u32>().unwrap();
            let ready = json!({"name":"ci-jit-ready","id":"box2","state":"started","createdAt":"2026-11-02T01:02:03Z","githubRun":null});
            let (items, total_pages) = match (page, query["limit"].as_str()) {
                (1, "25") => (vec![
                    json!({"name":"ci-jit-running","id":"box1","state":"started","createdAt":"2026-11-01T01:02:03Z","githubRun":{"repository":"octo/project","id":48278807173_u64}}),
                    ready,
                ], 1),
                (2, "1") => (vec![ready], 2),
                (2, "2") => (vec![], 1),
                _ => return Err(StatusCode::BAD_REQUEST),
            };
            Ok(Json(json!({"page":page, "totalPages":total_pages, "total":2, "items":items})))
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
    let second = cli()
        .args(["--page", "2", "--limit", "1"])
        .output()
        .await
        .unwrap();
    let second = String::from_utf8(second.stdout).unwrap();
    assert!(
        second.contains("ci-jit-ready") && !second.contains("ci-jit-running"),
        "{second}"
    );
    assert!(second.contains("Page 2 of 2 (2 runners)"), "{second}");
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
