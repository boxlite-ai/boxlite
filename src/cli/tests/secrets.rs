//! Exercise the binary and real Rust REST client without a cloud account.
use assert_cmd::Command;
use axum::{
    Json, Router,
    body::Bytes,
    http::{HeaderMap, Method, StatusCode, Uri},
    response::IntoResponse,
};
use predicates::{prelude::*, str::contains};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};
use tempfile::TempDir;

const ID: &str = "aaaabbbb-0000-4000-8000-111122223333";
const MARKER: &str = "synthetic-private-input";
const CREATE: &[&str] = &[
    "secret",
    "create",
    "service",
    "--host",
    "api.example.org",
    "--header",
    "Authorization=Bearer {value}",
];

struct Request {
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Value,
}

struct Server {
    home: TempDir,
    url: String,
    requests: Arc<Mutex<Vec<Request>>>,
    task: tokio::task::JoinHandle<()>,
}

fn cli(home: &TempDir) -> Command {
    let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("boxlite"));
    cmd.env_clear()
        .env("HOME", home.path())
        .env("BOXLITE_HOME", home.path())
        .timeout(Duration::from_secs(20));
    cmd
}

impl Server {
    async fn new(responses: Vec<(u16, Value)>) -> Self {
        let responses = Arc::new(Mutex::new(VecDeque::from(responses)));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = requests.clone();
        let app = Router::new().fallback(
            move |method: Method, uri: Uri, headers: HeaderMap, body: Bytes| {
                let recorded = recorded.clone();
                let responses = responses.clone();
                async move {
                    recorded.lock().unwrap().push(Request {
                        method,
                        uri,
                        headers,
                        body: serde_json::from_slice(&body).unwrap_or(Value::Null),
                    });
                    let (status, body) = responses
                        .lock()
                        .unwrap()
                        .pop_front()
                        .unwrap_or((500, Value::Null));
                    (
                        StatusCode::from_u16(status).unwrap(),
                        [("location", "/redirected")],
                        Json(body),
                    )
                        .into_response()
                }
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/api", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            home: TempDir::new().unwrap(),
            url,
            requests,
            task,
        }
    }

    fn cmd(&self) -> Command {
        let mut cmd = cli(&self.home);
        cmd.args(["--url", &self.url, "--path-prefix", "team"])
            .env("BOXLITE_API_KEY", "test-key");
        cmd
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secrets_create_uses_root_api_and_private_input() {
    let identity = json!({"id":ID,"name":"service","value":MARKER});
    let server = Server::new(vec![
        (201, identity.clone()),
        (201, identity.clone()),
        (201, identity),
    ])
    .await;
    for ending in ["\n", "\r\n"] {
        server
            .cmd()
            .args(CREATE)
            .write_stdin(format!("{MARKER}{ending}"))
            .assert()
            .success()
            .stdout(format!("{ID}\n"))
            .stderr(contains(MARKER).not());
    }
    server
        .cmd()
        .args(CREATE)
        .args([
            "--from-env",
            "SERVICE_TOKEN",
            "--host",
            "other.example.org",
            "--header",
            "X-Key={value}",
            "--placeholder",
            "dummy",
        ])
        .env("SERVICE_TOKEN", format!(" {MARKER} "))
        .assert()
        .success()
        .stdout(format!("{ID}\n"))
        .stderr(contains(MARKER).not());
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    for request in requests.iter() {
        assert_eq!(request.method, Method::POST);
        assert_eq!(request.uri, "/api/v1/secrets");
        assert_eq!(request.headers["authorization"], "Bearer test-key");
    }
    for request in &requests[..2] {
        assert_eq!(
            request.body,
            json!({"name":"service","hosts":["api.example.org"],"headers":{"Authorization":"Bearer {value}"},"value":MARKER})
        );
    }
    assert_eq!(
        requests[2].body,
        json!({"name":"service","hosts":["api.example.org","other.example.org"],"headers":{"Authorization":"Bearer {value}","X-Key":"{value}"},"value":format!(" {MARKER} "),"placeholder":"dummy"})
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secrets_list_preserves_server_names_and_row_boundaries() {
    let server = Server::new(vec![(
        200,
        json!({"secrets":[
            {"id":ID,"name":"a=b"},
            {"id":ID,"name":"line\nwith\ttab\u{1b}"},
            {"id":ID,"name":"later"}
        ]}),
    )])
    .await;
    server
        .cmd()
        .args(["secret", "ls"])
        .assert()
        .success()
        .stdout(format!(
            "{ID}\ta=b\n{ID}\tline\\nwith\\ttab\\u{{1b}}\n{ID}\tlater\n"
        ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secrets_page_and_delete_by_id() {
    let server = Server::new(vec![
        (
            200,
            json!({"secrets":[{"id":ID,"name":"one","value":MARKER}],"next_page_token":"a+/="}),
        ),
        (
            200,
            json!({"secrets":[{"id":ID,"name":"two","placeholder":MARKER}]}),
        ),
        (204, Value::Null),
        (409, json!({"message":MARKER})),
        (404, Value::Null),
    ])
    .await;
    server
        .cmd()
        .args(["secret", "ls"])
        .assert()
        .success()
        .stdout(format!("{ID}\tone\n{ID}\ttwo\n"))
        .stderr(contains(MARKER).not());
    server
        .cmd()
        .args(["secret", "rm", ID])
        .assert()
        .success()
        .stdout(format!("{ID}\n"));
    for reason in ["references", "ID not found"] {
        server
            .cmd()
            .args(["secret", "rm", ID])
            .assert()
            .failure()
            .stdout("")
            .stderr(contains(reason).and(contains(MARKER).not()));
    }
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests[0].method, Method::GET);
    assert_eq!(requests[0].uri, "/api/v1/secrets");
    assert_eq!(requests[1].uri, "/api/v1/secrets?pageToken=a%2B%2F%3D");
    assert_eq!(requests[2].method, Method::DELETE);
    assert_eq!(requests[2].uri.path(), format!("/api/v1/secrets/{ID}"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secrets_do_not_print_reflections_or_follow_redirects() {
    for (status, reason) in [
        (307, "307"),
        (403, "403"),
        (404, "secret_store_not_supported"),
        (409, "already exists"),
        (503, "unavailable"),
    ] {
        let server = Server::new(vec![(status, json!({"message":MARKER}))]).await;
        server
            .cmd()
            .args(CREATE)
            .write_stdin(MARKER)
            .assert()
            .failure()
            .stdout("")
            .stderr(contains(reason).and(contains(MARKER).not()));
        assert_eq!(server.requests.lock().unwrap().len(), 1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secrets_input_limits_and_invalid_policy_fail_before_post() {
    let server = Server::new(vec![(201, json!({"id":ID,"name":"service"}))]).await;
    for value in [
        String::new(),
        "x\n\n".into(),
        "x".repeat(65537),
        "é".repeat(32769),
    ] {
        server
            .cmd()
            .args(CREATE)
            .write_stdin(value)
            .assert()
            .failure()
            .stderr(contains("1–65536"));
    }
    for args in [
        ["--from-env", "UNSET"],
        ["--header", "authorization={value}"],
        ["--header", "X-Key=literal"],
    ] {
        server
            .cmd()
            .args(CREATE)
            .args(args)
            .write_stdin(MARKER)
            .assert()
            .failure()
            .stderr(contains(MARKER).not());
    }
    assert!(server.requests.lock().unwrap().is_empty());
    server
        .cmd()
        .args(CREATE)
        .write_stdin(format!("{}\r\n", "x".repeat(65536)))
        .assert()
        .success();
    assert_eq!(
        server.requests.lock().unwrap()[0].body["value"]
            .as_str()
            .unwrap()
            .len(),
        65536
    );
}

#[test]
fn secrets_reject_local_assignments_and_immutable_operations() {
    let home = TempDir::new().unwrap();
    for verb in ["create", "run"] {
        cli(&home)
            .args([verb, "--secret", &format!("token={MARKER}"), "alpine"])
            .assert()
            .failure()
            .stdout("")
            .stderr(contains("NAME=VALUE").and(contains(MARKER).not()));
        cli(&home)
            .args([verb, "--secret", "token", "alpine"])
            .assert()
            .failure()
            .stderr(contains("secret_store_not_supported"));
    }
    cli(&home)
        .args(["create", "--checkpoint", "base", "--secret", "token"])
        .assert()
        .failure()
        .stderr(contains("only --name"));
    cli(&home)
        .args(["secret", "ls"])
        .assert()
        .failure()
        .stderr(contains("secret_store_not_supported"));
    for verb in ["update", "disable"] {
        cli(&home)
            .args(["secret", verb, "token"])
            .assert()
            .failure()
            .stderr(contains("immutable"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secrets_box_requests_preserve_prefix_order_and_omission() {
    let response = json!({"box_id":"sample","image":"alpine","status":"configured","created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z","cpus":1,"memory_mib":512});
    for verb in ["run", "create"] {
        for bind in [true, false] {
            let server = Server::new(vec![(201, response.clone()), (200, response.clone())]).await;
            let mut cmd = server.cmd();
            cmd.arg(verb);
            if verb == "run" {
                cmd.arg("-d");
            }
            if bind {
                cmd.args(["--secret", "one", "--secret", "two"]);
            }
            cmd.arg("alpine").assert().success().stdout("sample\n");
            let requests = server.requests.lock().unwrap();
            assert_eq!(requests[0].method, Method::POST);
            assert_eq!(requests[0].uri, "/api/v1/team/boxes");
            assert_eq!(requests[0].headers["authorization"], "Bearer test-key");
            if bind {
                assert_eq!(
                    requests[0].body["secrets"],
                    json!([{"secret":"one"},{"secret":"two"}])
                );
            } else {
                assert!(requests[0].body.get("secrets").is_none());
            }
            if verb == "run" {
                assert_eq!(requests[1].uri, "/api/v1/team/boxes/sample/start");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secrets_distinguish_serve_from_missing_binding() {
    for (status, message, reason) in [
        (
            422,
            "secrets[0].secret: unknown field `secret`",
            "secret_store_not_supported",
        ),
        (404, "Secret not found", "Secret not found"),
        (503, "Secret store unavailable", "Secret store unavailable"),
        (
            400,
            "secret name and value must be non-empty",
            "secret_store_not_supported",
        ),
    ] {
        let server = Server::new(vec![(
            status,
            json!({"message":message,"code":"invalid_argument"}),
        )])
        .await;
        server
            .cmd()
            .args(["create", "--secret", "one", "alpine"])
            .assert()
            .failure()
            .stderr(contains(reason));
        assert_eq!(server.requests.lock().unwrap().len(), 1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secrets_do_not_forward_stored_credentials_to_another_origin() {
    let server = Server::new(vec![(200, json!({"secrets":[]}))]).await;
    std::fs::write(
        server.home.path().join("credentials.toml"),
        format!(
            "[profiles.default]\nurl = {:?}\napi_key = \"test-key\"\n",
            server.url
        ),
    )
    .unwrap();
    cli(&server.home).args(["secret", "ls"]).assert().success();
    assert_eq!(
        server.requests.lock().unwrap()[0].headers["authorization"],
        "Bearer test-key"
    );
    let other = Server::new(vec![]).await;
    cli(&server.home)
        .args(["--url", &other.url, "secret", "ls"])
        .assert()
        .failure()
        .stderr(contains("credential's server"));
    for spec in ["shared", "env=TOKEN,host=a.test"] {
        cli(&server.home)
            .args(["--url", &other.url, "create", "--secret", spec, "alpine"])
            .env("TOKEN", MARKER)
            .assert()
            .failure()
            .stderr(contains("credential's server").and(contains(MARKER).not()));
    }
    assert!(other.requests.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secrets_reject_unexpected_arguments_and_unsupported_writes() {
    let server = Server::new(vec![(404, Value::Null)]).await;
    server
        .cmd()
        .args(["secret", MARKER])
        .assert()
        .failure()
        .stdout("")
        .stderr(contains(MARKER).not());
    server
        .cmd()
        .args(CREATE)
        .arg(MARKER)
        .assert()
        .failure()
        .stdout("")
        .stderr(contains(MARKER).not());
    server
        .cmd()
        .env_remove("BOXLITE_API_KEY")
        .args(CREATE)
        .write_stdin(MARKER)
        .assert()
        .failure()
        .stderr(contains("secret_store_not_supported"));
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, Method::GET);
    assert!(requests[0].body.is_null());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secrets_stop_on_repeated_page_token() {
    let page = json!({"secrets":[],"next_page_token":"same"});
    let server = Server::new(vec![(200, page.clone()), (200, page)]).await;
    server
        .cmd()
        .args(["secret", "ls"])
        .assert()
        .failure()
        .stderr(contains("repeated secret page token"));
    assert_eq!(server.requests.lock().unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secrets_inline_box_write_stops_at_redirect() {
    use boxlite::{BoxOptions, BoxliteRestOptions, BoxliteRuntime, Secret};

    for status in [307, 308] {
        let server = Server::new(vec![(status, Value::Null), (400, Value::Null)]).await;
        let runtime = BoxliteRuntime::rest(BoxliteRestOptions::new(&server.url)).unwrap();
        let options = BoxOptions {
            secrets: vec![Secret {
                name: "temporary".into(),
                hosts: vec!["api.example.org".into()],
                headers: Some([("X-Key".into(), "{value}".into())].into()),
                placeholder: "dummy".into(),
                value: MARKER.into(),
            }],
            ..Default::default()
        };
        assert!(runtime.create(options, None).await.is_err());
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests[0].body["secrets"][0]["value"], MARKER);
        assert_eq!(requests.len(), 1, "redirect replayed the secret body");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secrets_explicit_store_value_warns_without_echoing() {
    let server = Server::new(vec![
        (201, json!({"id":ID,"name":"service"})),
        (400, json!({"message":MARKER})),
    ])
    .await;
    let literal = format!("{MARKER},more==");
    server
        .cmd()
        .args(CREATE)
        .args(["--value", &literal])
        .assert()
        .success()
        .stdout(format!("{ID}\n"))
        .stderr(contains("WARNING:").count(1).and(contains(MARKER).not()));
    for extra in [vec![], vec!["--from-env", "TOKEN"], vec!["--value", MARKER]] {
        server
            .cmd()
            .args(CREATE)
            .args(["--value", MARKER])
            .args(extra)
            .assert()
            .failure()
            .stdout("")
            .stderr(contains(MARKER).not());
    }
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].body["value"], literal);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secrets_mixed_sources_preserve_order_and_warn_once() {
    let response = json!({"box_id":"sample","image":"alpine","status":"configured","created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z","cpus":1,"memory_mib":512});
    for verb in ["run", "create"] {
        let server = Server::new(vec![(201, response.clone()), (200, response.clone())]).await;
        let mut cmd = server.cmd();
        cmd.arg(verb);
        if verb == "run" {
            cmd.arg("-d");
        }
        let first = format!(
            "name=first,value={MARKER}==,host=b.test,host=c.test,\
             header=X-Key={{value}},header=X-Other=Prefix {{value}}"
        );
        for spec in [
            "env=TOKEN,host=a.test",
            "shared",
            &first,
            "name=second,value=two,host=d.test",
            "stdin,name=third,host=e.test",
        ] {
            cmd.args(["--secret", spec]);
        }
        cmd.arg("alpine")
            .env("TOKEN", format!("{MARKER},env"))
            .write_stdin(format!("{MARKER}\r\n"))
            .assert()
            .success()
            .stdout("sample\n")
            .stderr(contains("WARNING:").count(1).and(contains(MARKER).not()));
        let requests = server.requests.lock().unwrap();
        let entries = &requests[0].body["secrets"];
        assert_eq!(
            entries[0],
            json!({"name":"TOKEN","value":format!("{MARKER},env"),"hosts":["a.test"],"placeholder":"<BOXLITE_SECRET:TOKEN>","headers":{"Authorization":"Bearer {value}"}})
        );
        assert_eq!(entries[1], json!({"secret":"shared"}));
        assert_eq!(entries[2]["value"], format!("{MARKER}=="));
        assert_eq!(entries[2]["hosts"], json!(["b.test", "c.test"]));
        assert_eq!(
            entries[2]["headers"],
            json!({"X-Key":"{value}","X-Other":"Prefix {value}"})
        );
        assert_eq!(entries[3]["value"], "two");
        assert_eq!(entries[4]["value"], MARKER);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secrets_inline_fail_closed_without_echoing_input() {
    let server = Server::new(vec![(422, json!({"message":MARKER}))]).await;
    for spec in [
        "env=UNSET,host=a.test",
        "name=x,value=x",
        "name=x,value=,host=a.test",
        "host=a.test,value=x",
        "name=x,host=a.test,stdin,value=x",
        "name=x,host=a.test,env=A,value=x",
        "name=x,host=a.test,env=A,env=B",
        "name=x,name=y,host=a.test,value=x",
        "name=x,host=a.test,stdin,stdin",
        "name=x,host=a.test,stdin,header=X-Key=bad",
        "name=x,host=a.test,value=synthetic-private-input,unknown=x",
    ] {
        server
            .cmd()
            .args(["create", "--secret", spec, "alpine"])
            .write_stdin(MARKER)
            .assert()
            .failure()
            .stdout("")
            .stderr(contains(MARKER).not());
    }
    let stdin = "name=x,stdin,host=a.test";
    for flags in [
        vec!["run", "-i"],
        vec!["create", "--secret", "name=y,stdin,host=b.test"],
    ] {
        server
            .cmd()
            .args(flags)
            .args(["--secret", stdin, "alpine"])
            .write_stdin(MARKER)
            .assert()
            .failure()
            .stderr(contains("stdin").and(contains(MARKER).not()));
    }
    assert!(server.requests.lock().unwrap().is_empty());
    server
        .cmd()
        .args(["create", "--secret", stdin, "alpine"])
        .write_stdin(MARKER)
        .assert()
        .failure()
        .stdout("")
        .stderr(contains("WARNING:").not().and(contains(MARKER).not()));
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}
