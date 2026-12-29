//! Connection management.
//!
//! Converts BoxTransport to tonic Channel with lazy initialization.

use std::io::{self, ErrorKind};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::util::NoSigpipeUnixStream;
use boxlite_shared::{BoxTransport, BoxliteError, BoxliteResult};
use hyper_util::rt::TokioIo;
use tokio::net::UnixStream;
use tokio::sync::Mutex;
use tonic::transport::{Channel, Endpoint, Uri};
use tower::service_fn;

const INITIAL_CONNECT_RETRY_DELAY: Duration = Duration::from_millis(1);
const MAX_CONNECT_RETRY_DELAY: Duration = Duration::from_millis(100);

/// Lazy connection to guest.
///
/// Connects on first use to ensure connection happens in the correct async runtime.
#[derive(Clone)]
pub struct Connection {
    transport: BoxTransport,
    channel: Arc<Mutex<Channels>>,
}

#[derive(Default)]
struct Channels {
    general: Option<Channel>,
    pinned: Option<Arc<Pinned>>,
}

pub(crate) struct Pinned {
    pub channel: Channel,
    supported: tokio::sync::OnceCell<bool>,
    pub broken: std::sync::atomic::AtomicBool,
}

impl Pinned {
    pub async fn verify(&self) -> BoxliteResult<()> {
        let supported = self
            .supported
            .get_or_try_init(|| async {
                boxlite_shared::GuestClient::new(self.channel.clone())
                    .ping(boxlite_shared::PingRequest {})
                    .await
                    .map(|reply| reply.into_inner().bounded_sync_exec)
            })
            .await?;
        if !supported {
            return Err(BoxliteError::Unsupported(
                "guest lacks bounded sync exec".into(),
            ));
        }
        Ok(())
    }
}

impl Connection {
    /// Create a lazy connection (does not connect immediately).
    pub fn new(transport: BoxTransport) -> Self {
        Self {
            transport,
            channel: Arc::default(),
        }
    }

    /// Get or establish the channel.
    pub async fn channel(&self) -> BoxliteResult<Channel> {
        let mut guard = self.channel.lock().await;
        if let Some(ref channel) = guard.general {
            return Ok(channel.clone());
        }
        let channel = connect_transport(&self.transport).await?;
        guard.general = Some(channel.clone());
        Ok(channel)
    }

    /// Drop any cached channel so the next request establishes a fresh connection.
    pub async fn reset(&self) {
        let mut guard = self.channel.lock().await;
        *guard = Channels::default();
    }

    /// Called under lifecycle admission. Tonic may reconnect after a reset:
    /// every connector clone shares exactly one already-connected stream.
    pub(crate) async fn pinned(&self) -> BoxliteResult<Arc<Pinned>> {
        let mut channels = self.channel.lock().await;
        if let Some(link) = &channels.pinned
            && !link.broken.load(std::sync::atomic::Ordering::Acquire)
        {
            return Ok(link.clone());
        }
        let BoxTransport::Unix { socket_path } = &self.transport else {
            return Err(BoxliteError::Unsupported(
                "local guest socket required".into(),
            ));
        };
        let stream = UnixStream::connect(socket_path)
            .await
            .map_err(|e| BoxliteError::Portal(e.to_string()))?;
        let stream =
            NoSigpipeUnixStream::new(stream).map_err(|e| BoxliteError::Portal(e.to_string()))?;
        let once = Arc::new(std::sync::Mutex::new(Some(stream)));
        let channel = Endpoint::try_from("http://[::]:50051")?.connect_with_connector_lazy(
            service_fn(move |_: Uri| {
                let stream = once.lock().unwrap().take();
                async move {
                    stream
                        .map(TokioIo::new)
                        .ok_or_else(|| io::Error::from(ErrorKind::NotConnected))
                }
            }),
        );
        let link = Arc::new(Pinned {
            channel,
            supported: Default::default(),
            broken: false.into(),
        });
        channels.pinned = Some(link.clone());
        Ok(link)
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

/// Connect once the guest listener exists.
///
/// The stream reports a guest agent that closed its end as `EPIPE`, so a pending
/// HTTP/2 write cannot raise `SIGPIPE` on the thread that owns the runtime.
async fn connect_with_retry(socket_path: &Path) -> io::Result<NoSigpipeUnixStream> {
    // Guest readiness can precede libkrun's host listener. Tonic's connect
    // timeout bounds this entire future, including every asynchronous backoff.
    let mut retry_delay = INITIAL_CONNECT_RETRY_DELAY;
    loop {
        match UnixStream::connect(socket_path).await {
            Ok(stream) => return NoSigpipeUnixStream::new(stream),
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::NotFound | ErrorKind::ConnectionRefused
                ) =>
            {
                tokio::time::sleep(retry_delay).await;
                retry_delay = (retry_delay * 2).min(MAX_CONNECT_RETRY_DELAY);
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
