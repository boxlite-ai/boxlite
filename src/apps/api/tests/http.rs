use boxlite_rest::{BoxCommand, BoxOptions, BoxliteRestOptions, BoxliteRuntime};
use cp_api::*;
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::Notify,
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{Message, client::IntoClientRequest, protocol::Role},
};

#[derive(Clone, Default)]
struct TestApi {
    upstream: Option<SocketAddr>,
    waiting: Arc<Notify>,
}

fn record(status: &str) -> Value {
    json!({"box_id":"K7mQ2xP9aB1c","status":status,"created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z",
        "image":"alpine","cpus":1,"memory_mib":256,"labels":{}})
}

impl Backend for TestApi {
    const SYNC_EXEC: bool = true;
    async fn authenticate(&self, token: String) -> Result<Identity, ApiError> {
        if token != "test" {
            return Err(ApiError::new(401, "unauthorized"));
        }
        Ok(Identity {
            permissions: Default::default(),
            org_id: "org".into(),
            caller_id: "caller".into(),
        })
    }
    async fn create(&self, _: Identity, req: Create) -> Result<Value, ApiError> {
        if req.body["block"] == true {
            self.waiting.notify_one();
            std::future::pending::<()>().await;
        }
        let mut result = record("running");
        result["operation"] = req.operation_id.into();
        result["hash"] = req.request_hash.into();
        Ok(result)
    }
    async fn exec(&self, _: Identity, box_id: String, req: Exec) -> Result<Value, ApiError> {
        assert_eq!(box_id, "K7mQ2xP9aB1c");
        assert_eq!(req.body["command"], "example");
        Ok(
            json!({"exit_code":0,"stdout":"done","stderr":"","stdout_truncated":false,"stderr_truncated":false}),
        )
    }
    async fn lifecycle(
        &self,
        _: Identity,
        box_id: String,
        request: cp_api::Lifecycle,
    ) -> Result<Value, ApiError> {
        if request.action != cp_api::Action::Stop {
            return Err(ApiError::new(404, "unsupported"));
        }
        assert_eq!(box_id, "K7mQ2xP9aB1c");
        Ok(record("stopped"))
    }
    async fn attach(
        &self,
        _: Identity,
        id: String,
        execution_id: String,
    ) -> Result<TcpStream, ApiError> {
        if id != "b" || execution_id != "e" {
            return Err(ApiError::new(403, "denied"));
        }
        TcpStream::connect(self.upstream.unwrap())
            .await
            .map_err(|_| ApiError::new(502, "upstream"))
    }
}

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires net.core.somaxconn >= 400 and a file descriptor limit of at least 1280"]
async fn a_full_server_can_queue_one_more_wave_of_connections() -> TestResult {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const CONNECTIONS: usize = 400;
    let server = HttpServer::bind_with_audit(
        ([127, 0, 0, 1], 0).into(),
        Limits {
            connections: CONNECTIONS,
            ..Default::default()
        },
        TestApi::default(),
        std::io::sink(),
    )
    .await?;

    // Keep each HTTP slot occupied so the kernel has to queue the next wave.
    let mut active = Vec::new();
    for _ in 0..CONNECTIONS {
        let mut stream = TcpStream::connect(server.addr()).await?;
        stream
            .write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await?;
        let mut status = [0; 15];
        stream.read_exact(&mut status).await?;
        assert_eq!(&status, b"HTTP/1.1 200 OK");
        active.push(stream);
    }
    let mut queued = Vec::new();
    for _ in 0..CONNECTIONS {
        let next = TcpStream::connect(server.addr());
        let Ok(stream) = tokio::time::timeout(Duration::from_millis(500), next).await else {
            break;
        };
        queued.push(stream?);
    }
    let connected = queued.len();
    drop(queued);
    drop(active);
    server.shutdown().await?;
    assert_eq!(
        connected, CONNECTIONS,
        "the listen queue rejected a connection"
    );
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn accepts_and_drains_while_the_request_worker_is_busy() -> TestResult {
    let backend = TestApi::default();
    let waiting = backend.waiting.clone();
    let server = HttpServer::bind_with_audit(
        ([127, 0, 0, 1], 0).into(),
        Limits::default(),
        backend,
        std::io::sink(),
    )
    .await?;
    // Keep the only request worker occupied until the connection owns its
    // backend. A socket still in the listen queue gets reset on shutdown.
    let idle = Arc::strong_count(&waiting);
    let limit = Duration::from_secs(2);
    let mut client = std::net::TcpStream::connect_timeout(&server.addr(), limit)?;
    client.set_read_timeout(Some(limit))?;
    let start = std::time::Instant::now();
    while Arc::strong_count(&waiting) == idle && start.elapsed() < limit {
        std::thread::sleep(Duration::from_millis(1));
    }
    server.shutdown().await?;
    let received = std::io::Read::read(&mut client, &mut [0]);
    assert!(matches!(received, Ok(0)), "expected EOF, got {received:?}");
    Ok(())
}

#[tokio::test]
async fn rust_rest_client_creates_executes_and_stops() -> TestResult {
    let server = HttpServer::bind_with_audit(
        ([127, 0, 0, 1], 0).into(),
        Limits::default(),
        TestApi::default(),
        std::io::sink(),
    )
    .await?;
    let rt = BoxliteRuntime::rest(
        BoxliteRestOptions::new(format!("http://{}", server.addr())).with_api_key("test"),
    )?;
    let b = rt.create(BoxOptions::default(), None).await?;
    assert_eq!(
        b.exec_sync(BoxCommand::new("example")).await?.stdout,
        "done"
    );
    b.stop().await?;
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn admission_limits_auth_and_canonical_request_hash() -> TestResult {
    let backend = TestApi::default();
    let waiting = backend.waiting.clone();
    let log = tempfile::NamedTempFile::new()?;
    let server = HttpServer::bind_with_audit(
        ([127, 0, 0, 1], 0).into(),
        Limits {
            requests: 1,
            bytes: 64,
            timeout: Duration::from_millis(500),
            ..Default::default()
        },
        backend,
        log.reopen()?,
    )
    .await?;
    let url = format!("http://{}/v1/boxes", server.addr());
    let client = reqwest::Client::builder().no_proxy().build()?;
    let post = || client.post(&url).bearer_auth("test");
    assert_eq!(client.post(&url).send().await?.status(), 401);
    assert_eq!(
        post()
            .json(&json!({"field":"x".repeat(80)}))
            .send()
            .await?
            .status(),
        413
    );
    let key = "01234567-1234-4333-8999-111111111111";
    assert_eq!(
        post()
            .header("idempotency-key", key)
            .header("idempotency-key", key)
            .send()
            .await?
            .status(),
        400
    );
    let request = post()
        .header("idempotency-key", key)
        .json(&json!({"image":"alpine","cpus":1.0}))
        .send()
        .await?;
    assert_eq!(request.status(), 201);
    assert!(request.headers().contains_key("x-request-id"));
    let response = request.json::<Value>().await?;
    assert_eq!(
        response["hash"],
        "v2:a893fafb56df1576ecaff17924cba20827501277b04cf797596e88b9410c56e1"
    );
    let second = post()
        .header("idempotency-key", key)
        .json(&json!({"image":"ubuntu"}))
        .send()
        .await?
        .json::<Value>()
        .await?;
    assert_eq!(second["operation"], response["operation"]);
    assert_ne!(second["hash"], response["hash"]);
    let blocked = tokio::spawn(post().json(&json!({"block":true})).send());
    tokio::time::timeout(Duration::from_secs(2), waiting.notified()).await?;
    assert_eq!(post().send().await?.status(), 429);
    assert_eq!(blocked.await??.status(), 504);
    assert_eq!(post().json(&json!({})).send().await?.status(), 201);
    server.shutdown().await?;
    let raw = std::fs::read_to_string(log.path())?;
    assert!(!raw.contains("alpine") && !raw.contains("ubuntu") && !raw.contains(key));
    let rows = raw
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(rows.len(), 8);
    assert!(
        rows.iter()
            .any(|r| r["http_status"] == 401 && r["outcome"] == "denied")
    );
    assert!(
        rows.iter()
            .any(|r| r["http_status"] == 429 && r["outcome"] == "rejected")
    );
    assert!(
        rows.iter()
            .any(|r| r["http_status"] == 504 && r["outcome"] == "unknown")
    );
    let success: Vec<_> = rows
        .iter()
        .filter(|r| r["operation_id"] == response["operation"])
        .collect();
    assert_eq!(success.len(), 2);
    assert_ne!(success[0]["event_id"], success[1]["event_id"]);
    assert!(
        success.iter().all(|r| r["http_status"] == 201
            && r["org_id"] == "org"
            && r["box_id"] == "K7mQ2xP9aB1c")
    );
    Ok(())
}

#[tokio::test]
async fn upgrade_relays_binary_and_control_frames() -> TestResult {
    let upstream = TcpListener::bind("127.0.0.1:0").await?;
    let server = HttpServer::bind_with_audit(
        ([127, 0, 0, 1], 0).into(),
        Limits::default(),
        TestApi {
            upstream: Some(upstream.local_addr()?),
            ..Default::default()
        },
        std::io::sink(),
    )
    .await?;
    let mut req =
        format!("ws://{}/v1/boxes/b/executions/e/attach", server.addr()).into_client_request()?;
    req.headers_mut()
        .insert("authorization", "Bearer test".parse()?);
    let (mut client, response) = tokio_tungstenite::connect_async(req).await?;
    assert_eq!(response.status(), 101);
    let mut runner =
        WebSocketStream::from_raw_socket(upstream.accept().await?.0, Role::Server, None).await;
    client.send(Message::Binary(vec![0, 255])).await?;
    assert_eq!(runner.next().await.unwrap()?, Message::Binary(vec![0, 255]));
    runner.send(Message::Binary(vec![1, 2, 3])).await?;
    assert_eq!(
        client.next().await.unwrap()?,
        Message::Binary(vec![1, 2, 3])
    );
    let exit = Message::Text(json!({"type":"exit","exit_code":0}).to_string());
    runner.send(exit.clone()).await?;
    assert_eq!(client.next().await.unwrap()?, exit);
    server.shutdown().await?;
    Ok(())
}
