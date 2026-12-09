//! One authenticated WebSocket carries one PostgreSQL client connection.

use anyhow::{Context, Result, anyhow, bail};
use futures::{SinkExt, StreamExt};
use secrecy::{ExposeSecret, SecretString};
use std::{future::Future, net::Ipv4Addr, sync::Arc};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinSet,
};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};
use url::Url;

use super::super::Context as AppContext;

pub(super) struct Proxy {
    listener: TcpListener,
    target: Arc<Target>,
    pub database_url: Url,
}

struct Target {
    endpoint: Url,
    token: SecretString,
    session: String,
}

impl Proxy {
    pub async fn start(
        ctx: &AppContext<'_>,
        database: &str,
        port: u16,
        write: bool,
    ) -> Result<Self> {
        let api = ctx.api().await?;
        let endpoint = api
            .connect_database(ctx.app()?, &ctx.env)?
            .build()?
            .url()
            .clone();
        Self::bind(endpoint, api.token.clone(), database, port, write).await
    }

    async fn bind(
        mut endpoint: Url,
        token: SecretString,
        database: &str,
        port: u16,
        write: bool,
    ) -> Result<Self> {
        let scheme = match endpoint.scheme() {
            "https" => {
                // The CLI links both rustls providers. A direct organization URL can
                // open this tunnel before any Box SDK client has selected a provider.
                let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
                "wss"
            }
            "http" => "ws",
            other => bail!("unsupported App API scheme {other}"),
        };
        endpoint
            .set_scheme(scheme)
            .map_err(|_| anyhow!("invalid WebSocket URL"))?;
        if write {
            endpoint.query_pairs_mut().append_pair("write", "1");
        }
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))
            .await
            .with_context(|| format!("listen for PostgreSQL on 127.0.0.1:{port}"))?;
        let mut database_url =
            Url::parse(&format!("postgresql://boxlite@{}", listener.local_addr()?))?;
        database_url.path_segments_mut().unwrap().push(database);
        database_url.set_query(Some("sslmode=disable"));
        let target = Arc::new(Target {
            endpoint,
            token,
            session: ulid::Ulid::new().to_string(),
        });
        Ok(Self {
            listener,
            target,
            database_url,
        })
    }

    pub async fn run_until<T>(self, done: impl Future<Output = Result<T>>) -> Result<T> {
        let mut clients = JoinSet::new();
        tokio::pin!(done);
        loop {
            tokio::select! {
                result = &mut done => return result,
                conn = self.listener.accept() => {
                    let (socket, _) = conn?;
                    let target = self.target.clone();
                    clients.spawn(async move { bridge(socket, &target).await });
                }
                result = clients.join_next(), if !clients.is_empty() => {
                    if let Some(Ok(Err(error))) = result {
                        tracing::debug!(%error, "PostgreSQL client disconnected");
                    }
                }
            }
        }
    }
}

async fn bridge(mut local: TcpStream, target: &Target) -> Result<()> {
    let mut request = target.endpoint.as_str().into_client_request()?;
    request.headers_mut().insert(
        "authorization",
        format!("Bearer {}", target.token.expose_secret()).parse()?,
    );
    request
        .headers_mut()
        .insert("x-boxlite-proxy-session", target.session.parse()?);
    let mut remote = match connect_async(request).await {
        Ok((remote, _)) => remote,
        Err(error) => {
            // libpq expects a PostgreSQL ErrorResponse before a failed startup closes.
            let fields = format!("SFATAL\0C08001\0MBoxLite database tunnel: {error}\0\0");
            let mut packet = vec![b'E'];
            packet.extend_from_slice(&(fields.len() as u32 + 4).to_be_bytes());
            packet.extend(fields.bytes());
            local.write_all(&packet).await?;
            return Err(error.into());
        }
    };
    let mut chunk = [0; 16 * 1024];
    loop {
        tokio::select! {
            bytes = local.read(&mut chunk) => {
                let bytes = bytes?;
                if bytes == 0 {
                    remote.close(None).await?;
                    break;
                }
                remote.send(Message::binary(chunk[..bytes].to_vec())).await?;
            }
            frame = remote.next() => match frame.transpose()? {
                Some(Message::Binary(bytes)) => local.write_all(&bytes).await?,
                Some(Message::Ping(_)) => remote.flush().await?,
                Some(Message::Close(_)) | None => break,
                _ => {}
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tokio_tungstenite::{
        accept_hdr_async,
        tungstenite::handshake::server::{Request, Response},
    };

    #[tokio::test]
    async fn orm_pool_and_cancel_share_one_owner_session() -> Result<()> {
        let backend = TcpListener::bind(("127.0.0.1", 0)).await?;
        let endpoint = Url::parse(&format!(
            "http://{}/api/v1/org/apps/a/envs/staging/db/connect",
            backend.local_addr()?
        ))?;
        let proxy = Proxy::bind(endpoint, "key".into(), "records", 0, true).await?;
        assert_eq!(proxy.database_url.password(), None);
        assert_eq!(proxy.database_url.path(), "/records");
        let port = proxy.database_url.port().unwrap();
        let seen_sessions = Arc::new(Mutex::new(Vec::new()));
        let sessions = seen_sessions.clone();
        let server = async {
            let mut clients = JoinSet::new();
            for _ in 0..3 {
                let (client, _) = backend.accept().await?;
                let sessions = sessions.clone();
                clients.spawn(async move {
                    #[expect(
                        clippy::result_large_err,
                        reason = "tungstenite fixes the handshake callback's ErrorResponse type"
                    )]
                    let handshake = |req: &Request, res: Response| {
                        assert_eq!(req.headers()["authorization"], "Bearer key");
                        assert_eq!(
                            req.uri().to_string(),
                            "/api/v1/org/apps/a/envs/staging/db/connect?write=1"
                        );
                        sessions
                            .lock()
                            .unwrap()
                            .push(req.headers()["x-boxlite-proxy-session"].clone());
                        Ok(res)
                    };
                    let mut ws = accept_hdr_async(client, handshake).await?;
                    let payload = ws.next().await.context("expected PG data")??.into_data();
                    match payload[0] {
                        0 => assert_eq!(
                            &payload[..],
                            &[0, 0, 0, 16, 4, 210, 22, 46, 0, 0, 0, 42, 0, 0, 0, 99]
                        ),
                        _ => ws.send(Message::binary(payload)).await?,
                    }
                    Ok::<_, anyhow::Error>(())
                });
            }
            while let Some(result) = clients.join_next().await {
                result??;
            }
            Ok(())
        };
        let client = async {
            let (mut one, mut two, mut cancel) = tokio::try_join!(
                TcpStream::connect(("127.0.0.1", port)),
                TcpStream::connect(("127.0.0.1", port)),
                TcpStream::connect(("127.0.0.1", port))
            )?;
            cancel
                .write_all(&[0, 0, 0, 16, 4, 210, 22, 46, 0, 0, 0, 42, 0, 0, 0, 99])
                .await?;
            cancel.shutdown().await?;
            one.write_all(b"one").await?;
            two.write_all(b"two").await?;
            let mut left = [0; 3];
            let mut right = [0; 3];
            tokio::try_join!(one.read_exact(&mut left), two.read_exact(&mut right))?;
            assert_eq!((&left, &right), (b"one", b"two"));
            Ok::<_, anyhow::Error>(())
        };
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            proxy.run_until(async {
                tokio::try_join!(server, client)?;
                Ok(())
            }),
        )
        .await??;
        let sessions = seen_sessions.lock().unwrap();
        assert_eq!(sessions.len(), 3);
        assert!(sessions.iter().all(|session| session == sessions[0]));
        Ok(())
    }

    #[tokio::test]
    async fn first_secure_connection_reports_tls_errors_to_postgres() -> Result<()> {
        // Other test cases initialize the process-wide TLS provider via the Box SDK.
        const CHILD: &str = "BOXLITE_TEST_FIRST_APP_TLS";
        if std::env::var_os(CHILD).is_none() {
            let module = module_path!().split_once("::").unwrap().1;
            let test = format!("{module}::first_secure_connection_reports_tls_errors_to_postgres");
            let result = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", &test, "--nocapture"])
                .env(CHILD, "1")
                .output()?;
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            return Ok(());
        }
        let backend = TcpListener::bind(("127.0.0.1", 0)).await?;
        let endpoint = Url::parse(&format!("https://{}/db/connect", backend.local_addr()?))?;
        let proxy = Proxy::bind(endpoint, "test".into(), "db", 0, false).await?;
        let port = proxy.database_url.port().unwrap();
        let reject = async {
            let (mut socket, _) = backend.accept().await?;
            socket.write_all(b"not a TLS server").await?;
            Ok::<_, anyhow::Error>(())
        };
        let client = async {
            let mut local = TcpStream::connect(("127.0.0.1", port)).await?;
            let mut bytes = Vec::new();
            local.read_to_end(&mut bytes).await?;
            assert_eq!(
                bytes.first(),
                Some(&b'E'),
                "TLS failure must reach the PostgreSQL client"
            );
            Ok::<_, anyhow::Error>(())
        };
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            proxy.run_until(async {
                tokio::try_join!(reject, client)?;
                Ok(())
            }),
        )
        .await??;
        Ok(())
    }

    #[tokio::test]
    async fn denied_reader_upgrade_returns_postgres_error() -> Result<()> {
        let backend = TcpListener::bind(("127.0.0.1", 0)).await?;
        let endpoint = Url::parse(&format!("http://{}/db/connect", backend.local_addr()?))?;
        let proxy = Proxy::bind(endpoint, "read-key".into(), "records", 0, false).await?;
        let port = proxy.database_url.port().unwrap();
        let reject = async {
            let (client, _) = backend.accept().await?;
            #[expect(
                clippy::result_large_err,
                reason = "tungstenite fixes the handshake callback's ErrorResponse type"
            )]
            let reject_handshake = |req: &Request, _: Response| {
                assert!(req.uri().query().is_none());
                Err(axum::http::Response::builder()
                    .status(403)
                    .body(None)
                    .unwrap())
            };
            let result = accept_hdr_async(client, reject_handshake).await;
            assert!(result.is_err());
            Ok::<_, anyhow::Error>(())
        };
        let client = async {
            let mut local = TcpStream::connect(("127.0.0.1", port)).await?;
            let mut bytes = Vec::new();
            local.read_to_end(&mut bytes).await?;
            assert_eq!(bytes[0], b'E');
            assert_eq!(
                u32::from_be_bytes(bytes[1..5].try_into().unwrap()) as usize,
                bytes.len() - 1
            );
            assert!(String::from_utf8_lossy(&bytes[5..]).contains("403"));
            Ok::<_, anyhow::Error>(())
        };
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            proxy.run_until(async {
                tokio::try_join!(reject, client)?;
                Ok(())
            }),
        )
        .await??;
        Ok(())
    }
}
