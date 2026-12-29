use super::*;
use crate::runtime::options::OutboundNetworkConfig;

struct WireRequest {
    headers: String,
    body: String,
}

fn control_peer(
    status: u16,
    headers: &str,
    body: &str,
) -> (
    tempfile::TempDir,
    GvproxyBackend,
    tokio::task::JoinHandle<WireRequest>,
) {
    let dir = tempfile::Builder::new()
        .prefix("bl-outbound-")
        .tempdir_in("/tmp")
        .unwrap();
    let config = NetworkBackendConfig {
        outbound_disabled: false,
        socket_path: dir.path().join("net.sock"),
        allow_net: vec![],
        secrets: vec![],
        ca_dir: dir.path().to_path_buf(),
        rate_limit: Default::default(),
    };
    let backend = GvproxyBackend::from_config(&config);
    let listener =
        tokio::net::UnixListener::bind(super::super::control_socket_path(&config.socket_path))
            .unwrap();
    let response = format!(
        "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}",
        body.len()
    );
    let server = tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut headers = Vec::new();
            while !headers.ends_with(b"\r\n\r\n") {
                assert!(headers.len() < 4096, "unbounded request headers");
                headers.push(conn.read_u8().await.unwrap());
            }
            let headers = String::from_utf8(headers).unwrap();
            let size = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            assert!(size <= 64 << 10);
            let mut body = vec![0; size];
            conn.read_exact(&mut body).await.unwrap();
            conn.write_all(response.as_bytes()).await.unwrap();
            WireRequest {
                headers,
                body: String::from_utf8(body).unwrap(),
            }
        })
        .await
        .expect("bounded control exchange")
    });
    (dir, backend, server)
}

#[tokio::test]
async fn outbound_put_sends_only_ordinary_policy_and_bounds_body() {
    let (_dir, backend, request) = control_peer(200, "", "{}");
    let mut policy = OutboundNetworkConfig::default();
    let base = serde_json::to_string(&policy).unwrap().len();
    policy.allow_net.push("x".into());
    let extra = serde_json::to_string(&policy).unwrap().len() - base;
    policy.allow_net[0].push_str(&" ".repeat(65536 - base - extra));
    assert_eq!(serde_json::to_vec(&policy).unwrap().len(), 65536);
    policy.allow_net[0].push(' ');
    assert!(backend.set_outbound(&policy).await.is_err());
    policy.allow_net[0].pop();
    backend.set_outbound(&policy).await.unwrap();
    let sent = request.await.unwrap();
    assert!(sent.headers.starts_with("PUT /network/outbound HTTP/1.1"));
    assert!(!sent.headers.to_lowercase().contains("if-match"));
    assert!(
        !sent
            .headers
            .to_lowercase()
            .contains("x-boxlite-outbound-revision")
    );
    assert_eq!(sent.body, serde_json::to_string(&policy).unwrap());
}

#[tokio::test]
async fn outbound_read_distinguishes_interface_failure_from_other_unavailable_responses() {
    for body in [
        "outbound policy application is uncertain\n",
        "outbound policy application is pending\n",
        "unavailable",
        "outbound policy application is uncertain\nextra",
    ] {
        let (_dir, backend, request) = control_peer(503, "", body);
        let result = backend.outbound().await;
        assert_eq!(
            matches!(result, Err(BoxliteError::Network(ref message)) if message == crate::net::NIC_UNCERTAIN),
            body == "outbound policy application is uncertain\n"
        );
        assert!(
            request
                .await
                .unwrap()
                .headers
                .starts_with("GET /network/outbound HTTP/1.1")
        );
    }
}
