//! The public Serve HTTP API over a controlled upstream Runtime.
use super::*;
use axum::http::Method;
use boxlite::runtime::options::OutboundNetworkConfig;

#[derive(Default)]
struct PeerState {
    policy: OutboundNetworkConfig,
    writes: usize,
    interrupt_write: Option<Arc<InterruptedWrite>>,
}

#[derive(Default)]
struct InterruptedWrite {
    received: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}

struct OutboundPeer {
    base_url: String,
    state: Arc<tokio::sync::Mutex<PeerState>>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl OutboundPeer {
    fn box_url(&self) -> String {
        format!("{}/v1/boxes/{STUB_BOX_ID}", self.base_url)
    }

    fn policy_url(&self) -> String {
        format!("{}/network/outbound", self.box_url())
    }
}

impl Drop for OutboundPeer {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

async fn peer_request(
    axum::extract::State(state): axum::extract::State<Arc<tokio::sync::Mutex<PeerState>>>,
    request: axum::extract::Request,
) -> Response {
    let path = request.uri().path();
    if request.method() == Method::GET && path == format!("/v1/boxes/{STUB_BOX_ID}") {
        let state = state.lock().await;
        return Json(serde_json::json!({
            "box_id": STUB_BOX_ID,
            "name": STUB_BOX_NAME,
            "status": "running",
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
            "image": "alpine",
            "cpus": 1,
            "memory_mib": 512,
            "network": {
                "outbound": state.policy,
                "inbound": { "mode": "disabled", "allow_net": [] }
            }
        }))
        .into_response();
    }
    if request.method() == Method::PUT
        && path == format!("/v1/boxes/{STUB_BOX_ID}/network/outbound")
    {
        let body = axum::body::to_bytes(request.into_body(), 64 << 10)
            .await
            .unwrap();
        let mut state = state.lock().await;
        state.policy = serde_json::from_slice(&body).unwrap();
        state.writes += 1;
        let interrupted = state.interrupt_write.take();
        drop(state);
        if let Some(interrupted) = interrupted {
            interrupted.received.notify_one();
            interrupted.resume.notified().await;
            return StatusCode::BAD_GATEWAY.into_response();
        }
        return StatusCode::NO_CONTENT.into_response();
    }
    panic!("unexpected Runtime operation: {request:?}");
}

async fn outbound_peer(
    api_key: Option<&str>,
    replay: Option<Arc<super::outbound_replay::ReplayStore>>,
) -> OutboundPeer {
    let peer = Arc::new(tokio::sync::Mutex::new(PeerState::default()));
    let app = Router::new()
        .fallback(peer_request)
        .with_state(peer.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let mut state = lifecycle_state();
    state.api_key = api_key.map(str::to_owned);
    state.runtime = BoxliteRuntime::rest(boxlite::BoxliteRestOptions::new(upstream)).unwrap();
    let (base_url, server) = serve_with_replay(state, replay).await;
    OutboundPeer {
        base_url,
        state: peer,
        tasks: vec![task, server],
    }
}

async fn serve_with_replay(
    state: AppState,
    replay: Option<Arc<super::outbound_replay::ReplayStore>>,
) -> (String, tokio::task::JoinHandle<()>) {
    let mut app = build_router(Arc::new(state));
    if let Some(replay) = replay {
        app = app.layer(axum::Extension(replay));
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base_url, server)
}

#[tokio::test]
async fn outbound_serve_rejects_public_version_headers_without_applying() {
    let peer = outbound_peer(None, None).await;
    let client = reqwest::Client::new();
    for (name, value) in [
        ("if-match", "\"rev-a\""),
        ("x-boxlite-outbound-revision", "rev-b"),
    ] {
        let response = client
            .put(peer.policy_url())
            .header(name, value)
            .json(&serde_json::json!({"mode": "disabled"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    assert_eq!(peer.state.lock().await.writes, 0);
}

#[tokio::test]
async fn outbound_serve_reads_details_and_replaces_the_whole_policy() {
    let peer = outbound_peer(Some("synthetic-control-key"), None).await;
    let client = reqwest::Client::new();
    let url = peer.policy_url();
    let response = client
        .put(&url)
        .json(&serde_json::json!({"mode": "disabled"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(peer.state.lock().await.writes, 0);

    for input in [
        serde_json::json!({"mode":"enabled", "allow_net":["updates.example"]}),
        serde_json::json!({"mode":"disabled", "allow_net":[]}),
    ] {
        let response = client
            .put(&url)
            .bearer_auth("synthetic-control-key")
            .json(&input)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!response.headers().contains_key("etag"));
        assert_eq!(response.json::<serde_json::Value>().await.unwrap(), input);

        let response = client
            .get(peer.box_url())
            .bearer_auth("synthetic-control-key")
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let box_details = response.json::<serde_json::Value>().await.unwrap();
        assert_eq!(box_details["network"]["outbound"], input);
    }
    assert_eq!(peer.state.lock().await.writes, 2);
}

#[tokio::test]
async fn outbound_serve_reports_revision_operations_as_unsupported() {
    use boxlite::litebox::outbound_control::{self, ReadMode};
    use boxlite::net::{OutboundReplacement, OutboundRevision, OutboundSnapshot};

    let peer = outbound_peer(None, None).await;
    let runtime =
        BoxliteRuntime::rest(boxlite::BoxliteRestOptions::new(peer.base_url.clone())).unwrap();
    let handle = runtime.get(STUB_BOX_ID).await.unwrap().unwrap();
    let network = handle.network();
    let replacement = OutboundReplacement::new(
        OutboundRevision::parse("rev-a").unwrap(),
        OutboundSnapshot {
            policy: OutboundNetworkConfig::default(),
            revision: OutboundRevision::parse("rev-b").unwrap(),
        },
    )
    .unwrap();

    assert!(matches!(
        outbound_control::read(&network, ReadMode::Snapshot).await,
        Err(boxlite::BoxliteError::Unsupported(_))
    ));
    assert!(matches!(
        outbound_control::read(&network, ReadMode::Status).await,
        Err(boxlite::BoxliteError::Unsupported(_))
    ));
    assert!(matches!(
        outbound_control::replace(&network, replacement).await,
        Err(boxlite::BoxliteError::Unsupported(_))
    ));
    assert_eq!(peer.state.lock().await.writes, 0);
}

#[tokio::test]
async fn outbound_serve_replays_authorized_writes_without_applying_twice() {
    let home = tempfile::tempdir().unwrap();
    let db = home.path().join("replay.db");
    let store = Arc::new(super::outbound_replay::ReplayStore::open(&db).unwrap());
    let peer = outbound_peer(Some("synthetic-control-key"), Some(store)).await;
    let client = reqwest::Client::new();
    let key = uuid::Uuid::new_v4().to_string();
    let disabled = serde_json::json!({"mode": "disabled"});
    for _ in 0..2 {
        let response = client
            .put(peer.policy_url())
            .bearer_auth("synthetic-control-key")
            .header("idempotency-key", &key)
            .json(&disabled)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.json::<serde_json::Value>().await.unwrap(),
            serde_json::json!({"mode": "disabled", "allow_net": []})
        );
    }
    let response = client
        .put(peer.policy_url())
        .bearer_auth("synthetic-control-key")
        .header("idempotency-key", &key)
        .json(&serde_json::json!({"mode": "enabled"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(
        response.json::<serde_json::Value>().await.unwrap()["error"]["code"],
        "idempotency_request_mismatch"
    );
    let unauthenticated = client
        .put(peer.policy_url())
        .header("idempotency-key", &key)
        .json(&disabled)
        .send()
        .await
        .unwrap();
    assert_eq!(unauthenticated.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(peer.state.lock().await.writes, 1);

    drop(peer);
    let reopened = Arc::new(super::outbound_replay::ReplayStore::open(&db).unwrap());
    let restarted = outbound_peer(Some("synthetic-control-key"), Some(reopened)).await;
    let response = client
        .put(restarted.policy_url())
        .bearer_auth("synthetic-control-key")
        .header("idempotency-key", &key)
        .json(&disabled)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(restarted.state.lock().await.writes, 0);
}

#[tokio::test]
async fn outbound_serve_releases_invalid_policy_for_the_same_input_only() {
    let home = tempfile::tempdir().unwrap();
    let db = home.path().join("replay.db");
    let store = Arc::new(super::outbound_replay::ReplayStore::open(&db).unwrap());
    let peer = outbound_peer(None, Some(store)).await;
    let client = reqwest::Client::new();
    let key = uuid::Uuid::new_v4().to_string();
    let invalid = serde_json::json!({"mode":"disabled", "allow_net":["updates.example"]});
    for _ in 0..2 {
        let response = client
            .put(peer.policy_url())
            .header("idempotency-key", &key)
            .json(&invalid)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    let mismatch = client
        .put(peer.policy_url())
        .header("idempotency-key", &key)
        .json(&serde_json::json!({"mode":"enabled"}))
        .send()
        .await
        .unwrap();
    assert_eq!(mismatch.status(), StatusCode::CONFLICT);
    assert_eq!(peer.state.lock().await.writes, 0);
}

#[tokio::test]
async fn outbound_serve_releases_a_non_running_box_rejection() {
    let home = tempfile::tempdir().unwrap();
    let store = Arc::new(
        super::outbound_replay::ReplayStore::open(&home.path().join("replay.db")).unwrap(),
    );
    let mut state = lifecycle_state();
    state.runtime = BoxliteRuntime::new_for_test(boxlite::BoxliteOptions {
        home_dir: home.path().join("engine"),
        ..Default::default()
    })
    .unwrap();
    let runtime = state.runtime.clone();
    let litebox = runtime.create(BoxOptions::default(), None).await.unwrap();
    let (base, server) = serve_with_replay(state, Some(store)).await;
    let request = reqwest::Client::new()
        .put(format!("{base}/v1/boxes/{}/network/outbound", litebox.id()))
        .header("idempotency-key", uuid::Uuid::new_v4().to_string())
        .json(&serde_json::json!({"mode": "disabled"}));

    for _ in 0..2 {
        let response = request.try_clone().unwrap().send().await.unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], "invalid_state");
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("outbound policy updates require a running box")
        );
    }
    server.abort();
    runtime.shutdown(Some(1)).await.unwrap();
}

#[tokio::test]
async fn outbound_serve_keeps_an_interrupted_dispatch_reserved_across_restart() {
    let home = tempfile::tempdir().unwrap();
    let db = home.path().join("replay.db");
    let store = Arc::new(super::outbound_replay::ReplayStore::open(&db).unwrap());
    let peer = outbound_peer(None, Some(store)).await;
    let interrupted = Arc::new(InterruptedWrite::default());
    peer.state.lock().await.interrupt_write = Some(interrupted.clone());
    let key = uuid::Uuid::new_v4().to_string();
    let client = reqwest::Client::new();
    let body = serde_json::json!({"mode": "disabled"});
    let request = client
        .put(peer.policy_url())
        .header("idempotency-key", &key)
        .json(&body);
    let first = tokio::spawn(request.try_clone().unwrap().send());
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        interrupted.received.notified(),
    )
    .await
    .unwrap();

    let replay = request.send().await.unwrap();
    assert_eq!(replay.status(), StatusCode::CONFLICT);
    assert_eq!(
        replay.json::<serde_json::Value>().await.unwrap()["error"]["code"],
        "idempotency_in_progress"
    );
    interrupted.resume.notify_one();
    assert!(first.await.unwrap().unwrap().status().is_server_error());
    let upstream = Arc::clone(&peer.state);
    drop(peer);

    let reopened = Arc::new(super::outbound_replay::ReplayStore::open(&db).unwrap());
    let restarted = outbound_peer(None, Some(reopened)).await;
    let replay = client
        .put(restarted.policy_url())
        .header("idempotency-key", &key)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(replay.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        replay.json::<serde_json::Value>().await.unwrap()["error"]["code"],
        "idempotency_outcome_unknown"
    );
    assert_eq!(upstream.lock().await.writes, 1);
    assert_eq!(restarted.state.lock().await.writes, 0);
}

#[tokio::test]
async fn outbound_serve_retains_requests_with_failed_response_storage_until_expiry() {
    let home = tempfile::tempdir().unwrap();
    let db = home.path().join("replay.db");
    let store = Arc::new(super::outbound_replay::ReplayStore::open(&db).unwrap());
    let connection = rusqlite::Connection::open(&db).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER reject_response BEFORE UPDATE OF policy ON outbound_replay
         WHEN NEW.policy IS NOT NULL BEGIN SELECT RAISE(ABORT, 'fixture rejected response'); END;",
        )
        .unwrap();
    let peer = outbound_peer(None, Some(store)).await;
    let request = reqwest::Client::new()
        .put(peer.policy_url())
        .header("idempotency-key", uuid::Uuid::new_v4().to_string())
        .json(&serde_json::json!({"mode": "disabled"}));

    assert_eq!(
        request.try_clone().unwrap().send().await.unwrap().status(),
        StatusCode::OK
    );
    let replay = request.try_clone().unwrap().send().await.unwrap();
    assert_eq!(replay.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(peer.state.lock().await.writes, 1);

    connection
        .execute_batch(
            "DROP TRIGGER reject_response;
         UPDATE outbound_replay SET expires_at = 0;",
        )
        .unwrap();
    for _ in 0..2 {
        assert_eq!(
            request.try_clone().unwrap().send().await.unwrap().status(),
            StatusCode::OK
        );
    }
    assert_eq!(peer.state.lock().await.writes, 2);
}
