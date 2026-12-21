//! Loopback HTTP and HTTPS with a per-test certificate and DNS override.
use super::*;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tokio_rustls::{TlsAcceptor, server::TlsStream};

const HOST: &str = "opensource.telemetry.boxlite.ai";
pub(super) const CUSTOM_HOST: &str = "reports.example.org";
const LIMIT: Duration = Duration::from_secs(4);

pub(crate) struct Receiver {
    listener: TcpListener,
    accept: TlsAcceptor,
    pub client: reqwest::Client,
}

impl Receiver {
    pub async fn bind() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cert =
            rcgen::generate_simple_self_signed(vec![HOST.into(), CUSTOM_HOST.into()]).unwrap();
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der());
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.cert.der().clone()], key.into())
        .unwrap();
        let client = http::client_builder()
            .no_proxy()
            .resolve(HOST, listener.local_addr().unwrap())
            .resolve(CUSTOM_HOST, listener.local_addr().unwrap())
            .add_root_certificate(reqwest::Certificate::from_der(cert.cert.der()).unwrap())
            .build()
            .unwrap();
        Self {
            listener,
            accept: TlsAcceptor::from(Arc::new(config)),
            client,
        }
    }

    pub fn start(&self, home: &Path, sdk: Sdk) -> Telemetry {
        // A developer's shell must not redirect test traffic off loopback.
        let source = config::Source {
            home: home.into(),
            env_url: None,
        };
        Telemetry::connect(source, sdk, Some(self.client.clone()))
    }

    pub async fn next(&self) -> Request {
        self.next_at(HOST, "/v1/events").await
    }

    pub(super) fn custom_authority(&self) -> String {
        let port = self.listener.local_addr().unwrap().port();
        format!("{CUSTOM_HOST}:{port}")
    }

    pub async fn next_at(&self, host: &str, path: &str) -> Request {
        timeout(LIMIT, async {
            let (stream, _) = self.listener.accept().await.unwrap();
            Self::read(self.accept.accept(stream).await.unwrap(), host, path).await
        })
        .await
        .expect("no HTTPS telemetry request")
    }

    pub(super) async fn next_http_at(&self, host: &str, path: &str) -> Request<TcpStream> {
        timeout(LIMIT, async {
            let (stream, _) = self.listener.accept().await.unwrap();
            Self::read(stream, host, path).await
        })
        .await
        .expect("no HTTP telemetry request")
    }

    async fn read<S: AsyncRead + Unpin>(stream: S, host: &str, path: &str) -> Request<S> {
        let mut stream = BufReader::new(stream);
        let mut headers = String::new();
        while !headers.ends_with("\r\n\r\n") {
            assert!(stream.read_line(&mut headers).await.unwrap() > 0);
        }
        assert_eq!(
            headers.lines().next().unwrap(),
            format!("POST {path} HTTP/1.1")
        );
        let headers = headers.to_ascii_lowercase();
        assert!(headers.contains(&format!("\r\nhost: {host}\r\n")));
        assert!(headers.contains("content-type: application/json"));
        assert!(!headers.contains("authorization:"));
        let length = headers
            .lines()
            .find_map(|h| h.strip_prefix("content-length: "))
            .unwrap()
            .parse::<usize>()
            .unwrap();
        assert!(length <= 64 * 1024);
        let mut body = vec![0; length];
        stream.read_exact(&mut body).await.unwrap();
        Request {
            body: serde_json::from_slice(&body).unwrap(),
            stream: stream.into_inner(),
        }
    }

    pub async fn idle(&self) {
        assert!(
            timeout(Duration::from_millis(100), self.listener.accept())
                .await
                .is_err()
        );
    }
}

pub(crate) struct Request<S = TlsStream<TcpStream>> {
    pub body: Value,
    stream: S,
}

impl<S: AsyncWrite + Unpin> Request<S> {
    pub async fn reply(mut self, status: u16, fields: &str, body: &str) {
        let response = format!(
            "HTTP/1.1 {status} Test\r\n{fields}Connection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        self.stream.write_all(response.as_bytes()).await.unwrap();
        self.stream.shutdown().await.unwrap();
    }

    pub async fn accept(self) {
        let count = self.body["events"].as_array().unwrap().len();
        let body = serde_json::json!({"accepted":count,"duplicate":0,"filtered":0});
        self.reply(202, "", &body.to_string()).await;
    }
}
