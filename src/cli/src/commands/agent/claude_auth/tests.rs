use super::*;
use crate::ssh_cloud_fixture::cli;
use axum::{Json, Router, http::HeaderMap, routing::post};
use std::fs;
use tokio::net::TcpListener;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn imports_under_selected_context_and_omits_secrets_even_when_echoed() {
    let home = tempfile::tempdir().unwrap();
    let token = format!("sk-ant-oat01-{}", Uuid::new_v4().simple());
    let id = Uuid::new_v4().to_string();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, mut received) = tokio::sync::mpsc::channel(2);
    let app = Router::new().route(
        "/api/v1/selected/agent-accounts/claude-plan/complete",
        post(move |headers: HeaderMap, Json(body): Json<Value>| {
            let tx = tx.clone();
            async move {
                tx.send((headers, body.clone())).await.unwrap();
                let response =
                    json!({"id": body["id"], "error": {"code":"denied", "message":body["token"]}});
                let status = if body["scope"] == "organization" {
                    200
                } else {
                    403
                };
                (
                    reqwest::StatusCode::from_u16(status).unwrap(),
                    Json(response),
                )
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let credentials = home.path().join("credentials.toml");
    let profile = format!(
        "[profiles.test]\nurl='http://{addr}/api'\npath_prefix='other'\nauth_method='oidc'\naccess_token='session'\nexpires_at='2040-01-01T00:00:00Z'\n"
    );
    fs::write(&credentials, &profile).unwrap();
    let command = || {
        let mut command = cli(home.path());
        command
            .env_remove("BOXLITE_API_URL")
            .env("BOXLITE_TELEMETRY", "off")
            .args([
                "--context",
                "test",
                "--path-prefix",
                "selected",
                "agent",
                "claude-auth",
                "--label",
                "Team",
            ])
            .write_stdin(format!("{token}\r\n"));
        command
    };
    let ok = command().args(["--org", "--id", &id]).assert().success();
    assert_eq!(
        ok.get_output().stdout,
        format!("{{\"id\":\"{id}\"}}\n").as_bytes()
    );
    assert!(!String::from_utf8_lossy(&ok.get_output().stderr).contains(&token));
    let (headers, body) = received.try_recv().unwrap();
    assert_eq!(headers["authorization"], "Bearer session");
    assert_eq!(
        body,
        json!({"label":"Team","scope":"organization","id":id,"token":token})
    );
    command()
        .args(["--org", "--id", &id, "--keep-chats"])
        .assert()
        .success();
    assert_eq!(
        received.try_recv().unwrap().1,
        json!({"label":"Team","scope":"organization","id":id,"token":token,"keep_chats":true})
    );
    let refused = command().assert().failure().stdout("");
    let stderr = String::from_utf8_lossy(&refused.get_output().stderr);
    assert!(stderr.contains("HTTP 403"));
    assert!(!stderr.contains(&token));
    assert_eq!(
        received.try_recv().unwrap().1,
        json!({"label":"Team","scope":"personal","token":token})
    );
    assert_eq!(fs::read_to_string(credentials).unwrap(), profile);
}

#[test]
fn keeping_chats_requires_a_connection_to_replace() {
    let home = tempfile::tempdir().unwrap();
    let output = cli(home.path())
        .args(["agent", "claude-auth", "--label", "Account", "--keep-chats"])
        .assert()
        .code(2)
        .stdout("");
    assert!(String::from_utf8_lossy(&output.get_output().stderr).contains("--id"));
}

#[test]
fn rejects_extra_lines_overflow_and_token_arguments_without_echoing_them() {
    let token = format!("sk-ant-oat01-{}", Uuid::new_v4().simple());
    for invalid in [String::new(), format!("{token}\nextra"), token.repeat(100)] {
        let error = read_token(invalid.as_bytes()).unwrap_err();
        assert!(!error.to_string().contains(&token));
    }
    let home = tempfile::tempdir().unwrap();
    let output = cli(home.path())
        .args(["agent", "claude-auth", "--label", "Account", &token])
        .assert()
        .code(2)
        .stdout("");
    assert!(!String::from_utf8_lossy(&output.get_output().stderr).contains(&token));
}

#[tokio::test]
async fn accepts_only_the_manual_claude_link() {
    let id = Uuid::new_v4();
    let link = format!("https://claude.ai/oauth/authorize?{}", "a".repeat(44));
    for (url, accepted) in [
        (link.clone(), true),
        (format!("{link}_"), true),
        (link.replace("claude.ai", "claude.ai.invalid"), false),
        (link[..link.len() - 1].to_owned(), false),
        (format!("{link}&"), false),
        (format!("{link}aa"), false),
    ] {
        let line = format!("{}\n", json!({"id":id.to_string(),"url":url}));
        let response = axum::http::Response::new(line);
        let result = read_attempt(&mut response.into()).await;
        if accepted {
            assert_eq!(result.unwrap(), (id, url));
        } else {
            assert!(result.is_err());
        }
    }
}
