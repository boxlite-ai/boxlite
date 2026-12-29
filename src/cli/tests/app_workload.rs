//! Hosted workload requests cross the control-plane and App origins with different credentials.

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::Request,
    http::{Response, StatusCode, header},
    response::IntoResponse,
};
use serde_json::{Value, json};
use std::{
    fs,
    net::SocketAddr,
    sync::{Arc, Mutex},
};
use tokio::net::TcpListener;

#[derive(Debug)]
struct Received {
    path: String,
    bearer: Option<String>,
    cookie: Option<String>,
    body: Vec<u8>,
}
type Log = Arc<Mutex<Vec<Received>>>;

async fn server(
    handle: impl Fn(&Received) -> Response<Body> + Send + Sync + 'static,
) -> (SocketAddr, Log) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let log = Log::default();
    let recorded = log.clone();
    let handle = Arc::new(handle);
    let app = Router::new().fallback(move |request: Request| {
        let recorded = recorded.clone();
        let handle = handle.clone();
        async move {
            let (head, body) = request.into_parts();
            let get = |name| {
                head.headers
                    .get(name)
                    .and_then(|h| h.to_str().ok())
                    .map(str::to_owned)
            };
            let observed = Received {
                path: head.uri.to_string(),
                bearer: get(header::AUTHORIZATION),
                cookie: get(header::COOKIE),
                body: to_bytes(body, 65536).await.unwrap().to_vec(),
            };
            let result = handle(&observed);
            recorded.lock().unwrap().push(observed);
            result
        }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (address, log)
}

async fn run(home: &std::path::Path, args: &[&str], success: bool) -> Value {
    let mut command = tokio::process::Command::new(assert_cmd::cargo::cargo_bin!("boxlite"));
    command.env_clear().env("BOXLITE_TELEMETRY", "off");
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        command.env("LLVM_PROFILE_FILE", profile);
    }
    let result = command
        .env("HOME", home)
        .env("PATH", "")
        .current_dir(home)
        .arg("--home")
        .arg(home)
        .args(["--context", "team", "app", "--app", "shop", "--json"])
        .args(args)
        .output()
        .await
        .unwrap();
    assert_eq!(
        result.status.success(),
        success,
        "{args:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    serde_json::from_slice(if success {
        &result.stdout
    } else {
        &result.stderr
    })
    .unwrap()
}

#[tokio::test]
async fn app_workload_exchanges_oidc_ticket_and_keeps_redirects_and_credentials_on_their_origin() {
    let (app, site) = server(|r| {
        if r.path.starts_with("/.boxlite/open?") {
            Response::builder()
                .status(302)
                .header(header::LOCATION, "/")
                .header(
                    header::SET_COOKIE,
                    "__Host-bxl_access=one-use; Path=/; HttpOnly",
                )
                .body(Body::empty())
                .unwrap()
        } else {
            Response::builder()
                .status(307)
                .header(header::LOCATION, "https://example.invalid/next")
                .header(header::SET_COOKIE, "user=private; HttpOnly")
                .body(Body::from("redirect"))
                .unwrap()
        }
    })
    .await;
    let (control,requests)=server(move|r|{
        let body=match r.path.as_str(){
            "/v1/org/apps/shop/envs/main"=>json!({"url":format!("http://{app}")}),
            "/v1/org/apps/shop/envs/main/auth/test-sessions"=>json!({"cookie":"end_user=test","user":{"email":"qa@example.test"}}),
            "/v1/org/apps/shop/envs/main/open-ticket"=>json!({"url":format!("http://{app}/.boxlite/open?t=one"),"expires_at":"2040-01-01T00:00:00Z"}),
            _=>return axum::http::StatusCode::NOT_FOUND.into_response(),
        };
        axum::Json(body).into_response()
    }).await;
    let home = tempfile::tempdir().unwrap();
    fs::write(home.path().join("credentials.toml"),format!("[profiles.team]\nurl='http://{control}'\npath_prefix='org'\nauth_method='oidc'\naccess_token='platform-token'\nexpires_at='2040-01-01T00:00:00Z'\n")).unwrap();
    let result = run(
        home.path(),
        &[
            "request",
            "/submit",
            "--data",
            "hello",
            "--as",
            "qa@example.test",
            "--role",
            "owner",
            "--expect",
            "307",
        ],
        true,
    )
    .await;
    assert_eq!(result["status"], 307);
    assert_eq!(result["redirect"], "https://example.invalid/next");
    assert_eq!(
        result["headers"]["set-cookie"][0],
        "user=<redacted>; HttpOnly"
    );
    {
        let site = site.lock().unwrap();
        assert_eq!(site.len(), 2);
        assert!(site.iter().all(|r| r.bearer.is_none()));
        assert_eq!(
            site[1].cookie.as_deref(),
            Some("end_user=test; __Host-bxl_access=one-use")
        );
        assert_eq!(site[1].body, b"hello");
    }
    let ticket = run(
        home.path(),
        &[
            "status",
            "--open",
            "--print-url",
            "--as",
            "qa@example.test",
            "--role",
            "owner",
            "--path",
            "/admin",
        ],
        true,
    )
    .await;
    assert_eq!(ticket["opened"], false);
    let requests = requests.lock().unwrap();
    assert!(
        requests
            .iter()
            .all(|r| r.bearer.as_deref() == Some("Bearer platform-token"))
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&requests.last().unwrap().body).unwrap(),
        json!({"next":"/admin","as":"qa@example.test","role":"owner"})
    );
}

#[tokio::test]
async fn app_workload_reports_insufficient_balance_without_status_flags() {
    let reason = json!({"code":"insufficient_balance","message":"Insufficient balance. Top up your organization to continue.","next":"Top up the organization, wait for the balance to sync, then retry."});
    let expected = reason.clone();
    let server_reason = json!({"code":"insufficient_balance","message":"Server balance reason","next":"Server next step"});
    let expected_server_reason = server_reason.clone();
    let (site, _) = server(move |request| {
        if request.path == "/server-message" {
            return Response::builder()
                .status(403)
                .header("X-BoxLite-Error-Code", "insufficient_balance")
                .header("Content-Type", "application/json")
                .body(Body::from(json!({ "error": server_reason }).to_string()))
                .unwrap();
        }
        if request.path == "/headers" {
            return Response::builder()
                .status(403)
                .header("X-BoxLite-Error-Code", "insufficient_balance")
                .body(Body::empty())
                .unwrap();
        }
        (StatusCode::FORBIDDEN, axum::Json(json!({"error":reason}))).into_response()
    })
    .await;
    let probe_refusal = expected.clone();
    let (control, _) = server(move |request| {
        if request.path.ends_with("/context") {
            return axum::Json(json!({"live":{"deployment":1}})).into_response();
        }
        if request.path.ends_with("/probe") {
            return (
                StatusCode::FORBIDDEN,
                axum::Json(json!({"error":probe_refusal})),
            )
                .into_response();
        }
        axum::Json(json!({"url":format!("http://{site}")})).into_response()
    })
    .await;
    let home = tempfile::tempdir().unwrap();
    fs::write(
        home.path().join("credentials.toml"),
        format!("[profiles.team]\nurl='http://{control}'\npath_prefix='org'\napi_key='org-key'\n"),
    )
    .unwrap();
    for args in [
        &["request", "/", "-X", "GET"][..],
        &["curl", "/headers", "-X", "HEAD"][..],
    ] {
        let refusal = run(home.path(), args, false).await;
        assert_eq!(refusal["error"], expected);
    }
    let refusal = run(
        home.path(),
        &["curl", "/server-message", "-X", "GET"],
        false,
    )
    .await;
    assert_eq!(refusal["error"], expected_server_reason);
    let report = run(home.path(), &["status", "--diagnostics"], true).await;
    let problem = &report["problems"][0];
    assert_eq!(problem["id"], "reachable");
    assert_eq!(problem["code"], expected["code"]);
    assert_eq!(problem["message"], expected["message"]);
    assert_eq!(report["ok"], false);
}

#[tokio::test]
async fn private_app_request_reports_insufficient_balance_when_exchanging_its_ticket() {
    let (app, requests) = server(|_| {
        (
            StatusCode::FORBIDDEN,
            axum::Json(json!({"code":"insufficient_balance","message":"Insufficient balance. Top up your organization to continue."})),
        )
            .into_response()
    })
    .await;
    let (control, _) = server(move |r| {
        let url = match r.path.as_str() {
            "/v1/org/apps/shop/envs/main" => format!("http://{app}"),
            "/v1/org/apps/shop/envs/main/open-ticket" => {
                format!("http://{app}/.boxlite/open?t=one")
            }
            _ => return StatusCode::NOT_FOUND.into_response(),
        };
        axum::Json(json!({"url":url})).into_response()
    })
    .await;
    let home = tempfile::tempdir().unwrap();
    fs::write(
        home.path().join("credentials.toml"),
        format!("[profiles.team]\nurl='http://{control}'\npath_prefix='org'\nauth_method='oidc'\naccess_token='platform-token'\nexpires_at='2040-01-01T00:00:00Z'\n"),
    )
    .unwrap();
    let refusal = run(home.path(), &["request", "/private"], false).await;
    assert_eq!(
        refusal["error"],
        json!({"code":"insufficient_balance","message":"Insufficient balance. Top up your organization to continue.","next":"Top up the organization, wait for the balance to sync, then retry."})
    );
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/.boxlite/open?t=one");
}

#[tokio::test]
async fn app_workload_requests_check_the_destination_and_never_replay_a_redirect_with_the_organization_key()
 {
    let (other, other_requests) = server(|_| axum::Json(json!({})).into_response()).await;
    let (site, app_requests) = server(move |r| {
        if r.path == "/shop/health" {
            Response::builder()
                .status(302)
                .header(header::LOCATION, format!("http://{other}/next"))
                .body(Body::empty())
                .unwrap()
        } else if r.path == "/shop/unavailable" {
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        } else {
            axum::Json(json!({"healthy":true})).into_response()
        }
    })
    .await;
    let (control, control_requests) =
        server(move |_| axum::Json(json!({"url":format!("http://{site}/shop")})).into_response())
            .await;
    let home = tempfile::tempdir().unwrap();
    fs::create_dir(home.path().join(".boxlite")).unwrap();
    fs::write(
        home.path().join("credentials.toml"),
        format!("[profiles.team]\nurl='http://{control}'\npath_prefix='org'\napi_key='org-key'\n"),
    )
    .unwrap();
    let direct = run(home.path(), &["curl", "/read", "--body"], true).await;
    assert_eq!(direct, json!({"healthy":true}));
    let cached = run(home.path(), &["request", "/read"], true).await;
    assert_eq!(cached["timing"]["cached"]["url"], true);
    let failure = run(home.path(), &["request", "/unavailable", "--fail"], false).await;
    assert_eq!(failure["error"]["code"], "http_error");
    assert_eq!(failure["error"]["status"], 503);
    let wrong = run(
        home.path(),
        &["request", "/health", "--expect", "200"],
        false,
    )
    .await;
    assert_eq!(wrong["error"]["code"], "http_unexpected");
    run(
        home.path(),
        &["request", &format!("http://{other}/foreign")],
        false,
    )
    .await;
    assert!(other_requests.lock().unwrap().is_empty());
    assert_eq!(control_requests.lock().unwrap().len(), 1);
    let app = app_requests.lock().unwrap();
    assert_eq!(app.len(), 4);
    assert!(
        app.iter()
            .all(|r| r.bearer.as_deref() == Some("Bearer org-key"))
    );
}
