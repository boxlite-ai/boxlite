use super::*;
use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tower::Service;

const CHILD: &str = "BOXLITE_TEST_PROXY_CASE";
const INVALID_CERT: &str = "-----BEGIN CERTIFICATE-----\nAQID\n-----END CERTIFICATE-----\n";

fn private_issuer(name: &str) -> (String, TlsAcceptor) {
    let key = KeyPair::generate().unwrap();
    let mut params = CertificateParams::default();
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, name);
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = params.self_signed(&key).unwrap();
    let leaf_key = KeyPair::generate().unwrap();
    let leaf = CertificateParams::new(vec!["api.test".into(), "127.0.0.1".into()])
        .unwrap()
        .signed_by(&leaf_key, &ca, &key)
        .unwrap();
    let private_key = rustls::pki_types::PrivatePkcs8KeyDer::from(leaf_key.serialize_der());
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![leaf.der().clone()], private_key.into())
    .unwrap();
    (ca.pem(), TlsAcceptor::from(Arc::new(config)))
}

async fn headers(stream: &mut (impl tokio::io::AsyncRead + Unpin)) -> String {
    let mut data = Vec::new();
    while !data.ends_with(b"\r\n\r\n") {
        assert!(data.len() < 8192);
        data.push(stream.read_u8().await.unwrap());
    }
    String::from_utf8(data).unwrap()
}

async fn serve(listener: TcpListener, tls: TlsAcceptor, case: &str) {
    for _ in 0..3 {
        let (mut socket, _) = listener.accept().await.unwrap();
        if case != "direct" {
            let connect = headers(&mut socket).await;
            assert!(connect.starts_with("CONNECT "));
            let status = match case {
                "407" => "407 Proxy Authentication Required",
                "502" => "502 Bad Gateway",
                _ => "200 OK",
            };
            socket
                .write_all(format!("HTTP/1.1 {status}\r\n\r\n").as_bytes())
                .await
                .unwrap();
            if matches!(case, "407" | "502") {
                return;
            }
        }
        let handshake = tls.accept(socket).await;
        if matches!(case, "issuer" | "name") {
            assert!(handshake.is_err());
            return;
        }
        let mut stream = handshake.unwrap();
        assert!(headers(&mut stream).await.starts_with("GET /v1/boxes?"));
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
    }
    if case == "direct" {
        let (socket, _) = listener.accept().await.unwrap();
        tls.accept(socket).await.unwrap();
    }
}

async fn check_client(case: &str) {
    let url = std::env::var("BOXLITE_TEST_PROXY_URL").unwrap();
    let result = ApiClient::new(&BoxliteRestOptions::new(&url));
    if case == "invalid" {
        assert!(matches!(result, Err(BoxliteError::Config(_))));
        return;
    }
    let client = result.unwrap();
    for http in [&client.http, &client.single_attempt, &client.stream_http] {
        let response = http
            .get(format!("{url}/v1/boxes?token=query-canary"))
            .send()
            .await
            .map_err(transport_error);
        let expected = match case {
            "407" => "407",
            "502" => "connect failed",
            "issuer" => "unknown issuer",
            "name" => "hostname",
            _ => {
                assert_eq!(response.unwrap().status(), StatusCode::OK);
                continue;
            }
        };
        let error = response.unwrap_err();
        let BoxliteError::Network(message) = error else {
            panic!("{error:?}")
        };
        assert!(message.contains(expected), "{message}");
        assert!(!message.contains("canary"), "{message}");
        if case == "502" {
            assert!(!message.contains("407") && !message.contains("certificate"));
        }
        return;
    }
    if case == "direct" {
        client
            .tunnel_connector
            .clone()
            .call(url.parse::<http::Uri>().unwrap())
            .await
            .unwrap();
    }
}

// Isolate proxy and CA environment variables from other tests in the same binary.
#[tokio::test]
async fn rest_proxy_tls() {
    if let Ok(case) = std::env::var(CHILD) {
        check_client(&case).await;
        return;
    }
    let (pem, tls) = private_issuer("proxy CA");
    let (other, _) = private_issuer("unrelated CA");
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("roots.pem");
    let mut failed = Vec::new();
    for case in [
        "file",
        "directory",
        "direct",
        "issuer",
        "name",
        "407",
        "502",
        "invalid",
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let url = match case {
            "direct" => format!("https://{address}"),
            "name" => "https://wrong.test".into(),
            _ => "https://api.test".into(),
        };
        let root = match case {
            "invalid" => "",
            "issuer" => &other,
            _ => &pem,
        };
        std::fs::write(&file, format!("{INVALID_CERT}{root}")).unwrap();
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "rest::client::tests::proxy::rest_proxy_tls",
                "--nocapture",
            ])
            .env_clear()
            .env(CHILD, case)
            .env("BOXLITE_TEST_PROXY_URL", url)
            .env("HTTPS_PROXY", format!("http://user:proxy-canary@{address}"))
            .env("NO_PROXY", "127.0.0.1")
            .kill_on_drop(true);
        if case == "directory" {
            child.env("SSL_CERT_DIR", directory.path());
        } else {
            child.env("SSL_CERT_FILE", &file);
        }
        let server = tokio::spawn(serve(listener, tls.clone(), case));
        let status = timeout(Duration::from_secs(10), child.status())
            .await
            .unwrap()
            .unwrap();
        if !status.success() {
            server.abort();
            failed.push(case);
        } else if case == "invalid" {
            server.abort();
        } else {
            timeout(Duration::from_secs(5), server)
                .await
                .unwrap()
                .unwrap();
        }
    }
    assert!(failed.is_empty(), "failed cases: {failed:?}");
}

#[tokio::test]
async fn agent_authentication_survives_a_truncated_error_body() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let client = ApiClient::new(&BoxliteRestOptions::new(url)).unwrap();
    let server = tokio::spawn(async move {
        for status in [401, 407] {
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().await.unwrap();
                if headers(&mut stream).await.starts_with("POST ") {
                    let mut body = [0; 2];
                    stream.read_exact(&mut body).await.unwrap();
                    assert_eq!(&body, b"{}");
                }
                let reply = format!(
                    "HTTP/1.1 {status} Error\r\nContent-Length: 100\r\nConnection: close\r\n\r\ncanary"
                );
                stream.write_all(reply.as_bytes()).await.unwrap();
                stream.shutdown().await.unwrap();
            }
        }
    });
    for status in [401, 407] {
        let errors = [
            client
                .get_agent::<serde_json::Value>("/agents/a")
                .await
                .unwrap_err(),
            client
                .post_agent_no_content("/agents/a/close", None)
                .await
                .unwrap_err(),
            client
                .agent_events("/agents/a/events", None, None)
                .await
                .unwrap_err(),
        ];
        for error in errors {
            assert!(!error.to_string().contains("canary"));
            match status {
                401 => assert!(
                    matches!(&error, BoxliteError::Config(m) if m.starts_with("auth:") && m.contains("401")),
                    "{error:?}"
                ),
                _ => assert!(
                    matches!(&error, BoxliteError::Network(m) if m.contains("407")),
                    "{error:?}"
                ),
            }
        }
    }
    server.await.unwrap();
}

#[test]
fn api_authentication_does_not_echo_response_bodies() {
    for body in [
        "body-canary",
        r#"{"error":{"code":"not_found","message":"body-canary"}}"#,
    ] {
        let err = map_http_body(StatusCode::UNAUTHORIZED, body);
        assert!(
            matches!(&err, BoxliteError::Config(m) if m.starts_with("auth:") && m.contains("401") && !m.contains("canary")),
            "{err:?}"
        );
    }
    let forbidden = map_http_body(StatusCode::FORBIDDEN, "wrong scope");
    assert!(
        matches!(forbidden, BoxliteError::Config(m) if m.starts_with("auth:") && m.contains("wrong scope"))
    );
    let coded = map_http_body(
        StatusCode::BAD_REQUEST,
        r#"{"error":{"code":"unauthenticated","message":"bad token"}}"#,
    );
    assert!(
        matches!(coded, BoxliteError::Config(m) if m.starts_with("auth:") && m.contains("bad token"))
    );
}

#[test]
fn proxy_authentication_precedes_conflicting_body_codes() {
    for body in [
        r#"{"error":{"code":"unauthenticated","message":"body-canary"}}"#,
        "body-canary",
    ] {
        let err = map_http_body(StatusCode::PROXY_AUTHENTICATION_REQUIRED, body);
        assert!(
            matches!(&err, BoxliteError::Network(m) if m.contains("407") && !m.contains("canary")),
            "{err:?}"
        );
    }
}
