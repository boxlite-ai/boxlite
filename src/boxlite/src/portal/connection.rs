//! Connection management.
//!
//! Converts BoxTransport to tonic Channel with lazy initialization.

use std::io::{self, ErrorKind};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use boxlite_shared::{BoxTransport, BoxliteError, BoxliteResult};
use hyper_util::rt::TokioIo;
use tokio::net::UnixStream;
use tokio::sync::OnceCell;
use tonic::transport::{Channel, Endpoint, Uri};
use tower::service_fn;

const INITIAL_BACKOFF_MS: u64 = 1;
const BACKOFF_FACTOR: f64 = 2.0;
const MAX_RETRY_INTERVAL_MS: u64 = 100;
// Leave enough attempts for the 30-second connection deadline to take precedence.
const MAX_RETRIES: u32 = 320;

/// Lazy connection to guest.
///
/// Connects on first use to ensure connection happens in the correct async runtime.
#[derive(Clone)]
pub struct Connection {
    transport: BoxTransport,
    channel: Arc<OnceCell<Channel>>,
}

impl Connection {
    /// Create a lazy connection (does not connect immediately).
    pub fn new(transport: BoxTransport) -> Self {
        Self {
            transport,
            channel: Arc::new(OnceCell::new()),
        }
    }

    /// Get or establish the channel.
    pub async fn channel(&self) -> BoxliteResult<Channel> {
        let channel = self
            .channel
            .get_or_try_init(|| async { connect_transport(&self.transport).await })
            .await?;

        Ok(channel.clone())
    }
}

/// Connect to a transport.
async fn connect_transport(transport: &BoxTransport) -> BoxliteResult<Channel> {
    match transport {
        BoxTransport::Unix { socket_path } => {
            tracing::debug!("Connecting via Unix: {}", socket_path.display());
            connect_unix(socket_path).await
        }
        BoxTransport::Tcp { port } => {
            tracing::debug!("Connecting via TCP: 127.0.0.1:{}", port);
            connect_tcp(*port).await
        }
        BoxTransport::Vsock { port } => Err(BoxliteError::Internal(format!(
            "Vsock client not yet implemented (port: {})",
            port
        ))),
    }
}

async fn connect_unix(socket_path: &Path) -> BoxliteResult<Channel> {
    let socket_path = socket_path.to_path_buf();

    let channel = Endpoint::try_from("http://[::]:50051")?
        .connect_timeout(Duration::from_secs(30))
        .connect_with_connector(service_fn(move |_: Uri| {
            let socket_path = socket_path.clone();
            async move { connect_with_retry(&socket_path).await.map(TokioIo::new) }
        }))
        .await?;

    tracing::debug!("Connected via Unix socket");
    Ok(channel)
}

async fn connect_with_retry(socket_path: &Path) -> io::Result<UnixStream> {
    // Guest readiness can precede libkrun's host listener. Tonic's connect
    // timeout bounds this entire future, including the sleeps.
    let mut backoff_ms = INITIAL_BACKOFF_MS;
    let mut retries = 0;
    loop {
        match UnixStream::connect(socket_path).await {
            Ok(stream) => return Ok(stream),
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::NotFound | ErrorKind::ConnectionRefused
                ) =>
            {
                tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                retries += 1;
                if retries >= MAX_RETRIES {
                    return Err(error);
                }
                backoff_ms =
                    ((backoff_ms as f64 * BACKOFF_FACTOR) as u64).min(MAX_RETRY_INTERVAL_MS);
            }
            Err(error) => return Err(error),
        }
    }
}

async fn connect_tcp(port: u16) -> BoxliteResult<Channel> {
    let addr = format!("http://127.0.0.1:{}", port);
    let channel = Endpoint::try_from(addr)?
        .connect_timeout(Duration::from_secs(30))
        .connect()
        .await?;

    tracing::debug!("Connected via TCP");
    Ok(channel)
}

#[cfg(test)]
mod tests;
