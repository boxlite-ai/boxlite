//! Exercise the executable and the real Rust transport without an organization or guest.
use std::sync::mpsc;
use std::time::Duration;

use assert_cmd::Command;
use axum::{
    Json, Router, body::to_bytes, extract::Request, http::StatusCode, response::IntoResponse,
};
use predicates::{prelude::PredicateBooleanExt, str::contains};
use serde_json::{Value, json};
use tempfile::TempDir;

const ID: &str = "fa4f9e01-5724-4267-ab80-2b6be06ec90d";
const CREATE: &[&str] = &[
    "secret",
    "create",
    "service",
    "--host",
    "api.example.org",
    "--header",
    "Authorization=Bearer {value}",
];

struct Recorder {
    home: TempDir,
    url: String,
    requests: mpsc::Receiver<(String, Value)>,
}

impl Recorder {
    async fn start() -> Self {
        let (tx, requests) = mpsc::channel();
        let app = Router::new().fallback(move |request: Request| {
            let tx = tx.clone();
            async move {
                let (head, body) = request.into_parts();
                let bytes = to_bytes(body, 1024 * 1024).await.unwrap();
                let body = if bytes.is_empty() { Value::Null } else { serde_json::from_slice(&bytes).unwrap() };
                let route = format!("{} {}", head.method, head.uri);
                tx.send((route.clone(), body.clone())).unwrap();
                assert_eq!(head.headers["authorization"], "Bearer test-key");
                match route.as_str() {
                    "POST /v1/secrets" if body["value"] == "echo-canary" => {
                        (StatusCode::FORBIDDEN, Json(body)).into_response()
                    }
                    "POST /v1/secrets" => {
                        (StatusCode::CREATED, Json(json!({"id": ID, "name": body["name"]}))).into_response()
                    }
                    "GET /v1/secrets" => Json(json!({
                        "secrets": [{"id":ID,"name":"service\tdemo\n","hosts":["api.example.org"],
                            "headers":{"Authorization":"Bearer {value}"},"placeholder":"guest"}],
                        "next_page_token":"a+b"
                    })).into_response(),
                    "GET /v1/secrets?pageToken=a%2Bb" => Json(json!({"secrets":[]})).into_response(),
                    _ if route == format!("DELETE /v1/secrets/{ID}") => StatusCode::NO_CONTENT.into_response(),
                    "POST /v1/team/boxes" | "POST /v1/team/boxes/cloudBox1234/start" => {
                        Json(json!({"box_id":"cloudBox1234", "status":"running","image":"alpine",
                            "created_at":"2026-11-05T00:00:00Z", "updated_at":"2026-11-05T00:00:00Z",
                            "cpus":1, "memory_mib":512})).into_response()
                    }
                    _ => StatusCode::NOT_FOUND.into_response(),
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            home: TempDir::new().unwrap(),
            url,
            requests,
        }
    }

    fn cli(&self, args: &[&str]) -> Command {
        let mut cmd = super::cli();
        cmd.env("BOXLITE_HOME", self.home.path())
            .env("BOXLITE_API_KEY", "test-key")
            .timeout(Duration::from_secs(10))
            .args(["--url", &self.url, "--path-prefix", "team"])
            .args(args);
        cmd
    }

    fn body(&self, expected: &str) -> Value {
        let (route, body) = self.requests.try_recv().unwrap();
        assert_eq!(route, expected);
        body
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secrets_create_list_and_delete_use_root_routes_and_print_only_identities() {
    let api = Recorder::start().await;
    api.cli(CREATE)
        .args([
            "--host",
            "other.example.org",
            "--header",
            "X-Key={value}",
            "--placeholder",
            "guest",
        ])
        .write_stdin("  stdin-canary  \r\n")
        .assert()
        .success()
        .stdout(format!("{ID}\n"))
        .stderr("");
    assert_eq!(
        api.body("POST /v1/secrets"),
        json!({
            "name":"service", "value":"  stdin-canary  ", "placeholder":"guest",
            "hosts":["api.example.org","other.example.org"],
            "headers":{"Authorization":"Bearer {value}", "X-Key":"{value}"}
        })
    );
    api.cli(CREATE)
        .args(["--from-env", "API_TOKEN"])
        .env("API_TOKEN", "env-canary ")
        .write_stdin("unused-stdin-canary")
        .assert()
        .success()
        .stdout(format!("{ID}\n"))
        .stderr("");
    let stored = api.body("POST /v1/secrets");
    assert_eq!(stored["value"], "env-canary ");
    assert_eq!(stored["placeholder"], "<BOXLITE_SECRET:service>");
    api.cli(&["secret", "ls"])
        .assert()
        .success()
        .stdout(format!("{ID}\tservice\\tdemo\\n\n"))
        .stderr("");
    api.body("GET /v1/secrets");
    api.body("GET /v1/secrets?pageToken=a%2Bb");
    api.cli(&["secret", "rm", ID])
        .assert()
        .success()
        .stdout(format!("{ID}\n"))
        .stderr("");
    api.body(&format!("DELETE /v1/secrets/{ID}"));
    assert!(api.requests.try_recv().is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secrets_bind_in_order_without_a_list_and_omit_the_field_by_default() {
    let api = Recorder::start().await;
    for command in [&["run", "-d"][..], &["create"]] {
        for flags in [&[][..], &["--secret", "second", "--secret", "first"]] {
            api.cli(command)
                .args(flags)
                .arg("alpine")
                .assert()
                .success()
                .stdout("cloudBox1234\n");
            let body = api.body("POST /v1/team/boxes");
            if flags.is_empty() {
                assert!(body.get("secrets").is_none());
            } else {
                assert_eq!(
                    body["secrets"],
                    json!([{"secret":"second"},{"secret":"first"}])
                );
            }
            if command[0] == "run" {
                api.body("POST /v1/team/boxes/cloudBox1234/start");
            }
        }
    }
    assert!(api.requests.try_recv().is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secrets_validate_input_and_suppress_reflected_errors() {
    let api = Recorder::start().await;
    let max = "x".repeat(65_536);
    api.cli(CREATE)
        .write_stdin(format!("{max}\r\n"))
        .assert()
        .success();
    assert_eq!(api.body("POST /v1/secrets")["value"], max);
    for bytes in [
        vec![],
        vec![0xff],
        b"echo-canary\n\n".to_vec(),
        vec![b'x'; 65_537],
    ] {
        api.cli(CREATE)
            .write_stdin(bytes)
            .assert()
            .failure()
            .stdout("")
            .stderr(contains("echo-canary").not());
    }
    for extra in [
        &["--from-env", "MISSING"][..],
        &["--from-env", "API_TOKEN"],
        &["--header", "bad"],
        &["--header", "Authorization={value}"],
        &["--header", "authorization={value}"],
        &["--value", "echo-canary"],
        &["echo-canary"],
    ] {
        api.cli(CREATE)
            .args(extra)
            .env("API_TOKEN", "echo-canary\n")
            .write_stdin("placeholder")
            .assert()
            .failure()
            .stdout("")
            .stderr(contains("echo-canary").not());
    }
    for args in [
        &["secret", "rm", "../echo-canary"][..],
        &["secret", "ls", "--help=echo-canary"],
        &["run", "--secret", "service=echo-canary", "alpine"],
        &["create", "--secret=service=echo-canary", "alpine"],
        &["create", "--checkpoint", "base", "--secret", "service"],
        &[
            "secret",
            "create",
            "service=echo-canary",
            "--host",
            "example.org",
            "--header",
            "X-Key={value}",
        ],
    ] {
        api.cli(args)
            .write_stdin("placeholder")
            .assert()
            .failure()
            .stdout("")
            .stderr(contains("echo-canary").not());
    }
    api.cli(&["secret", "create", "service"])
        .assert()
        .failure()
        .stderr(contains("--host <HOST>").and(contains("--header <NAME=TEMPLATE>")));
    assert!(api.requests.try_recv().is_err());
    api.cli(CREATE)
        .write_stdin("echo-canary\n")
        .assert()
        .failure()
        .stdout("")
        .stderr(contains("echo-canary").not());
    assert_eq!(api.body("POST /v1/secrets")["value"], "echo-canary");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secrets_refuse_local_targets_and_cross_origin_profile_reuse() {
    let api = Recorder::start().await;
    for args in [
        &["secret", "list"][..],
        &["run", "--secret", "service", "alpine"],
        &["create", "--secret", "service", "alpine"],
    ] {
        super::cli()
            .env("BOXLITE_HOME", api.home.path())
            .args(args)
            .assert()
            .failure()
            .stderr(contains("secret_store_not_supported"));
    }
    std::fs::write(
        api.home.path().join("credentials.toml"),
        "[profiles.default]\nurl='https://example.org'\napi_key='stored-canary'\n",
    )
    .unwrap();
    for args in [
        &["secret", "ls"][..],
        &["create", "--secret", "service", "alpine"],
    ] {
        api.cli(args)
            .env_remove("BOXLITE_API_KEY")
            .assert()
            .failure()
            .stderr(contains("credential's server").and(contains("stored-canary").not()));
    }
    assert!(api.requests.try_recv().is_err());
    api.cli(&["secret", "delete", ID]).assert().success();
    api.body(&format!("DELETE /v1/secrets/{ID}"));
}
