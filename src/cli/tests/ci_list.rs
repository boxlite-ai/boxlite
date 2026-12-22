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
            assert_eq!(query["limit"], "200");
            let pages = match query["page"].as_str() {
                "1" => vec![json!({"name":"ci-jit-ready","id":"TN5ExHE9eEZL","image":"runner:v1","state":"started","createdAt":"2026-11-02T01:02:03Z","githubRun":null})],
                "2" => vec![
                    json!({"name":"ci-jit-assigned","id":"ark5VtvxkN4c","image":"runner:v1","state":"started","createdAt":"2026-11-01T01:02:03Z","githubRun":{"repository":"boxlite-ai/boxlite","id":48622787851_u64},"jobId":149425331404_u64}),
                    json!({"name":"ci-jit-stopped","id":"old-box","state":"stopped","githubRun":null}),
                ],
                _ => return Err(StatusCode::BAD_REQUEST),
            };
            Ok(Json(json!({"page":query["page"].parse::<u32>().unwrap(),"totalPages":2,"total":3,"items":pages})))
        },
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let home = tempfile::tempdir().unwrap();
    let cli = || {
        let mut command = Command::from(isolated_cli(home.path()));
        command.args(["--url", &url, "--path-prefix", "team", "ci", "list"]);
        command
    };
    let output = cli().output().await.unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let table = String::from_utf8(output.stdout).unwrap();
    let columns: Vec<_> = table
        .lines()
        .nth(1)
        .unwrap()
        .split('│')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    assert_eq!(
        columns,
        [
            "ID",
            "IMAGE",
            "STATUS",
            "CREATED",
            "NAMES",
            "GITHUB RUN",
            "JOB ID"
        ]
    );
    for value in [
        "runner:v1",
        "2026-11-02 01:02:03 UTC",
        "boxlite-ai/boxlite:48622787851",
        "149425331404",
        "—",
    ] {
        assert!(table.contains(value), "{table}");
    }
    assert!(!table.contains("old-box"));
    let quiet = cli().args(["-aq"]).output().await.unwrap();
    assert_eq!(
        String::from_utf8(quiet.stdout).unwrap(),
        "TN5ExHE9eEZL\nark5VtvxkN4c\nold-box\n"
    );
    let output = cli().args(["--format", "json"]).output().await.unwrap();
    let rows: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["jobId"], Value::Null);
    assert_eq!(rows[1]["jobId"], 149425331404_u64);
    let output = cli()
        .args(["-a", "--format", "yaml"])
        .output()
        .await
        .unwrap();
    let rows: Vec<Value> = serde_yaml::from_slice(&output.stdout).unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[2]["image"], Value::Null);
    for args in [
        &["-q", "--format", "json"][..],
        &["--limit", "4"],
        &["--page", "1"],
        &["--name", "ci"],
    ] {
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

#[tokio::test]
async fn ci_repo_list_groups_installation_pages_and_filters_before_fetching() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let org = "eb95031a-adac-4d27-b81c-62ed1f601e22";
    let user = "795d457f-54b7-4072-9d62-22719677be98";
    let settings = get(move || async move {
        Json(json!({"connections": [
            {"binding_id": org, "github_account": "octo", "account_type": "Organization",
             "listener_status": "ready", "allow_private_repositories": false},
            {"binding_id": user, "github_account": "alice", "account_type": "User",
             "listener_status": "ready", "allow_private_repositories": true}
        ]}))
    });
    let pages = get(
        |headers: HeaderMap, Query(query): Query<HashMap<String, u64>>| async move {
            assert_eq!(headers["authorization"], "Bearer fixture-key");
            assert_eq!(query["limit"], 100);
            let page = query["page"];
            let repository = |id: u64, name: &str, private: bool| json!({"id": id, "name": name, "private": private, "owner": {"id": 3, "login": "octo"}});
            let server = repository(101, "server", false);
            let (repos, next) = match page {
                1 => (vec![server], Some(2)),
                2 => (vec![server, repository(102, "client", true)], None),
                _ => panic!("unexpected page {page}"),
            };
            Json(json!({"page": page, "next_page": next, "repositories": repos}))
        },
    );
    let deny_user = Arc::new(AtomicBool::new(false));
    let denied = deny_user.clone();
    let empty = get(move || {
        let deny = denied.load(Ordering::SeqCst);
        async move {
            if deny {
                return Err(StatusCode::FORBIDDEN);
            }
            Ok(Json(
                json!({"page": 1, "next_page": null, "repositories": []}),
            ))
        }
    });
    let router = Router::new()
        .route("/v1/team/ci/settings", settings)
        .route(
            &format!("/v1/team/ci/connections/{org}/repositories"),
            pages,
        )
        .route(
            &format!("/v1/team/ci/connections/{user}/repositories"),
            empty,
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let home = tempfile::tempdir().unwrap();
    let cli = |args: &[&str]| {
        let mut cmd = Command::from(isolated_cli(home.path()));
        cmd.args(["--url", &url, "--path-prefix", "team", "ci", "repo", "list"])
            .args(args);
        cmd
    };
    let table = cli(&[]).output().await.unwrap();
    assert!(
        table.status.success(),
        "{}",
        String::from_utf8_lossy(&table.stderr)
    );
    let table = String::from_utf8(table.stdout).unwrap();
    for column in [
        "GITHUB ACCOUNT",
        "ACCOUNT TYPE",
        "REPOSITORIES",
        "server",
        "client",
        "alice",
        "—",
    ] {
        assert!(table.contains(column), "{table}");
    }
    let expected = json!([
        {"github_account": "octo", "account_type": "Organization", "repositories": ["server", "client"]},
        {"github_account": "alice", "account_type": "User", "repositories": []}
    ]);
    let json = cli(&["--format", "json"]).output().await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&json.stdout).unwrap(),
        expected
    );
    let yaml = cli(&["--format", "yaml"]).output().await.unwrap();
    assert_eq!(
        serde_yaml::from_slice::<Value>(&yaml.stdout).unwrap(),
        expected
    );
    deny_user.store(true, Ordering::SeqCst);
    let denied = cli(&[]).output().await.unwrap();
    assert!(!denied.status.success());
    assert!(denied.stdout.is_empty());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("403"));
    let quiet = cli(&["--account", "OCTO", "-q"]).output().await.unwrap();
    assert!(quiet.status.success());
    assert_eq!(quiet.stdout, b"octo/server\nocto/client\n");
    for args in [
        ["--account", "oct"].as_slice(),
        &["--quiet", "--format", "json"],
    ] {
        assert!(!cli(args).output().await.unwrap().status.success());
    }
    server.abort();
}

#[rstest::rstest]
#[case::bad_gateway(502)]
#[case::unavailable(503)]
#[case::timeout(504)]
#[case::rate_limited(429)]
#[tokio::test]
async fn ci_disconnect_never_replays_an_uncertain_delete(#[case] code: u16) {
    use axum::routing::delete;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let binding = "eb95031a-adac-4d27-b81c-62ed1f601e22";
    let deletes = Arc::new(AtomicUsize::new(0));
    let received = deletes.clone();
    let router = Router::new()
        .route(
            "/v1/team/ci/settings",
            get(move || async move {
                Json(json!({"connections": [{
                    "binding_id": binding, "github_account": "octo",
                    "account_type": "Organization", "listener_status": "ready",
                    "allow_private_repositories": true
                }]}))
            }),
        )
        .route(
            &format!("/v1/team/ci/connections/{binding}"),
            delete(move || {
                let first = received.fetch_add(1, Ordering::SeqCst) == 0;
                async move {
                    let status = if first {
                        StatusCode::from_u16(code).unwrap()
                    } else {
                        StatusCode::NO_CONTENT
                    };
                    (status, [("retry-after", "0")])
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/team", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let home = tempfile::tempdir().unwrap();
    let output = Command::from(isolated_cli(home.path()))
        .env("BOXLITE_API_URL", url)
        .args(["ci", "connection", "remove", "octo"])
        .output()
        .await
        .unwrap();
    server.abort();
    assert_eq!(deletes.load(Ordering::SeqCst), 1);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains(&code.to_string()));
}

#[tokio::test]
async fn ci_management_uses_dashboard_routes_and_reports_confirmed_changes() {
    use axum::routing::delete;
    use std::sync::{Arc, Mutex};
    let changes = Arc::new(Mutex::new(Vec::<Value>::new()));
    let recorded = changes.clone();
    let binding = "eb95031a-adac-4d27-b81c-62ed1f601e22";
    let forbidden_binding = "795d457f-54b7-4072-9d62-22719677be98";
    let connection = |account: &str, id: &str| {
        json!({
            "binding_id": id,
            "github_account": account,
            "account_type": "Organization",
            "listener_status": "ready",
            "allow_private_repositories": true
        })
    };
    let accounts = vec![
        connection("boxlite-ai", binding),
        connection("ambiguous", binding),
        connection("Ambiguous", forbidden_binding),
        connection("denied", forbidden_binding),
    ];
    let settings = get(move || {
        let accounts = accounts.clone();
        async move {
            Json(json!({
                "available": true, "connections": accounts,
                "max_concurrent_jobs": null, "effective_limit": 8
            }))
        }
    })
    .patch(move |Json(body): Json<Value>| {
        let recorded = recorded.clone();
        async move {
            recorded.lock().unwrap().push(body.clone());
            let configured = &body["max_concurrent_jobs"];
            Json(json!({
                "available": true, "max_concurrent_jobs": configured,
                "effective_limit": configured.as_u64().unwrap_or(8)
            }))
        }
    });
    let job = get(|Query(query): Query<HashMap<String, String>>| async move {
        assert_eq!(query["repo"], "boxlite-ai/boxlite");
        Json(json!({
            "repository": "boxlite-ai/boxlite", "jobId": 149425331404_u64,
            "runId": 48622787851_u64, "status": "in_progress",
            "labels": ["boxlite"], "boxId": "ark5VtvxkN4c"
        }))
    });
    let capacity = get(|| async {
        Json(json!({"capacity": {"available": true, "used": 2, "effective_limit": 8}}))
    });
    let deleted = changes.clone();
    let disconnect = delete(move || {
        let deleted = deleted.clone();
        async move {
            deleted.lock().unwrap().push(json!("disconnect"));
            StatusCode::NO_CONTENT
        }
    });
    let router = Router::new()
        .route("/v1/team/ci/jobs/149425331404", job)
        .route("/v1/team/ci/runners", capacity)
        .route("/v1/team/ci/settings", settings)
        .route(&format!("/v1/team/ci/connections/{binding}"), disconnect)
        .route(
            &format!("/v1/team/ci/connections/{forbidden_binding}"),
            delete(|| async { StatusCode::FORBIDDEN }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let home = tempfile::tempdir().unwrap();
    let cli = |args: &[&str]| {
        let mut cmd = Command::from(isolated_cli(home.path()));
        cmd.args(["--url", &url, "--path-prefix", "team", "ci"])
            .args(args);
        cmd
    };
    for (args, expected) in [
        (
            &["job", "149425331404", "--repo", "boxlite-ai/boxlite"][..],
            vec!["REPOSITORY", "149425331404", "48622787851", "ark5VtvxkN4c"],
        ),
        (&["status"], vec!["AVAILABLE", "SLOTS USED", "SLOTS LIMIT"]),
        (
            &["connection", "list"],
            vec!["GITHUB ACCOUNT", "ALLOW PRIVATE REPOSITORIES", "boxlite-ai"],
        ),
        (
            &["limit"],
            vec!["CONFIGURED LIMIT", "SLOTS LIMIT", "—", "8"],
        ),
        (&["limit", "4"], vec!["4"]),
        (&["limit", "0"], vec!["0"]),
        (&["limit", "--reset"], vec!["—", "8"]),
        (
            &["connection", "remove", "BOXLITE-AI"],
            vec!["Disconnected."],
        ),
    ] {
        let out = cli(args).output().await.unwrap();
        assert!(
            out.status.success(),
            "{args:?} {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8(out.stdout).unwrap();
        for value in expected {
            assert!(stdout.contains(value), "{stdout}");
        }
    }
    for args in [
        &["connection", "remove", "boxlite"][..],
        &["connection", "remove", "ambiguous"],
        &["limit", "0", "--reset"],
        &["limit", "-1"],
        &["job", "0", "--repo", "o/r"],
    ] {
        assert!(
            !cli(args).output().await.unwrap().status.success(),
            "{args:?}"
        );
    }
    let denied = cli(&["connection", "remove", "denied"])
        .output()
        .await
        .unwrap();
    assert!(!denied.status.success());
    assert!(denied.stdout.is_empty());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("403"));
    assert_eq!(
        *changes.lock().unwrap(),
        vec![
            json!({"max_concurrent_jobs":4}),
            json!({"max_concurrent_jobs":0}),
            json!({"max_concurrent_jobs":null}),
            json!("disconnect")
        ]
    );
    server.abort();
}
