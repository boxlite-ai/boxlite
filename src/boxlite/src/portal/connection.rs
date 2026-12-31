//! Connection management.
//!
//! Converts BoxTransport to tonic Channel with lazy initialization.

use std::io::{self, ErrorKind};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::util::NoSigpipeUnixStream;
use boxlite_shared::{BoxTransport, BoxliteError, BoxliteResult};
use hyper_util::rt::TokioIo;
use tokio::net::UnixStream;
use tokio::sync::Mutex;
use tonic::transport::{Channel, Endpoint, Uri};
use tower::service_fn;

const INITIAL_CONNECT_RETRY_DELAY: Duration = Duration::from_millis(1);
const MAX_CONNECT_RETRY_DELAY: Duration = Duration::from_millis(5);

/// Lazy connection to guest.
///
/// Connects on first use (or when warmed via `preconnect`) to ensure connection
/// happens in the correct async runtime.
#[derive(Clone)]
pub struct Connection {
    inner: Arc<ConnectionInner>,
}

struct ConnectionInner {
    transport: BoxTransport,
    state: Mutex<ConnectionState>,
    control: std::sync::Mutex<PreconnectControl>,
}

#[derive(Default)]
struct PreconnectControl {
    abort: Option<tokio::task::AbortHandle>,
    generation: u64,
}

#[derive(Default)]
struct ConnectionState {
    pinned: Option<Arc<Pinned>>,
    channel: Option<Channel>,
    preconnect: Option<(u64, tokio::task::JoinHandle<BoxliteResult<Channel>>)>,
}

impl ConnectionInner {
    fn control(&self) -> std::sync::MutexGuard<'_, PreconnectControl> {
        self.control.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Drop for ConnectionInner {
    fn drop(&mut self) {
        if let Some(handle) = self.control().abort.take() {
            handle.abort();
        }
    }
}

pub(crate) struct Pinned {
    pub channel: Channel,
    pub broken: std::sync::atomic::AtomicBool,
}

impl Connection {
    /// Create a lazy connection (does not connect immediately).
    pub fn new(transport: BoxTransport) -> Self {
        Self {
            inner: Arc::new(ConnectionInner {
                transport,
                state: Mutex::default(),
                control: std::sync::Mutex::default(),
            }),
        }
    }

    /// Start establishing the channel in the background so the transport and
    /// HTTP/2 handshake overlaps with subsequent initialization work.
    pub fn preconnect(&self) {
        let Ok(mut state) = self.inner.state.try_lock() else {
            return;
        };
        if state.channel.is_some() {
            return;
        }
        let mut control = self.inner.control();
        if let Some((preconnect_gen, _)) = &state.preconnect {
            if *preconnect_gen == control.generation {
                return;
            }
            state.preconnect = None;
        }
        let transport = self.inner.transport.clone();
        let handle = tokio::spawn(async move { connect_transport(&transport).await });
        control.generation = control.generation.wrapping_add(1);
        control.abort = Some(handle.abort_handle());
        state.preconnect = Some((control.generation, handle));
    }

    /// Get or establish the channel.
    pub async fn channel(&self) -> BoxliteResult<Channel> {
        let mut state = self.inner.state.lock().await;
        if let Some(ref channel) = state.channel {
            return Ok(channel.clone());
        }
        let channel = if let Some((preconnect_gen, handle)) = state.preconnect.as_mut() {
            let preconnect_gen = *preconnect_gen;
            if preconnect_gen != self.inner.control().generation {
                state.preconnect = None;
                connect_transport(&self.inner.transport).await?
            } else {
                let result = handle.await;
                state.preconnect = None;
                let mut control = self.inner.control();
                if control.generation == preconnect_gen {
                    control.abort = None;
                }
                match result {
                    Ok(res) => res?,
                    Err(e) => {
                        return Err(BoxliteError::Internal(format!(
                            "Guest preconnect task failed: {e}"
                        )));
                    }
                }
            }
        } else {
            connect_transport(&self.inner.transport).await?
        };
        state.channel = Some(channel.clone());
        Ok(channel)
    }

    /// Drop any cached channel so the next request establishes a fresh connection.
    pub async fn reset(&self) {
        {
            let mut control = self.inner.control();
            control.generation = control.generation.wrapping_add(1);
            if let Some(handle) = control.abort.take() {
                handle.abort();
            }
        }
        let mut state = self.inner.state.lock().await;
        if let Some((_, handle)) = state.preconnect.take() {
            handle.abort();
            self.inner.control().abort = None;
        }
        state.channel = None;
        state.pinned = None;
    }

    /// Called under lifecycle admission. Tonic may reconnect after a reset:
    /// every connector clone shares exactly one already-connected stream.
    pub(crate) async fn pinned(&self) -> BoxliteResult<Arc<Pinned>> {
        let mut channels = self.inner.state.lock().await;
        if let Some(link) = &channels.pinned
            && !link.broken.load(std::sync::atomic::Ordering::Acquire)
        {
            return Ok(link.clone());
        }
        let BoxTransport::Unix { socket_path } = &self.inner.transport else {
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
    let started = Instant::now();
    let mut attempts: u64 = 0;
    let mut retry_delay = INITIAL_CONNECT_RETRY_DELAY;
    loop {
        attempts += 1;
        match UnixStream::connect(socket_path).await {
            Ok(stream) => {
                let stream = NoSigpipeUnixStream::new(stream)?;
                tracing::debug!(
                    attempts,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "Guest unix socket connected"
                );
                return Ok(stream);
            }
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
