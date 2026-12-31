use crate::{
    Backend, Limits,
    middleware::{State, serve},
};
use cp_common::telemetry::{Exporter, Service, Telemetry};
use hyper::{server::conn::http1, service::service_fn};
use hyper_util::rt::{TokioIo, TokioTimer};
use std::{io, net::SocketAddr, sync::Arc};
use tokio::{
    net::{TcpListener, TcpSocket, TcpStream},
    runtime::{Builder, Handle},
    sync::{Semaphore, oneshot},
    task::JoinSet,
    time::timeout,
};
use tokio_rustls::TlsAcceptor;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

#[derive(Debug)]
pub struct HttpServer {
    addr: SocketAddr,
    stop: CancellationToken,
    pub audit_stats: Arc<crate::audit::AuditStats>,
    task: oneshot::Receiver<io::Result<()>>,
    exporter: Option<Exporter>,
}

enum Signals<'a> {
    Shared(Telemetry),
    Standalone(&'a str),
    Disabled,
}

impl HttpServer {
    pub async fn bind<B: Backend>(
        addr: SocketAddr,
        limits: Limits,
        backend: B,
    ) -> io::Result<Self> {
        let endpoint = std::env::var("CP_OTLP_URL")
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "CP_OTLP_URL is required"))?;
        Self::bind_with_otlp(addr, limits, backend, &endpoint).await
    }

    pub async fn bind_with_otlp<B: Backend>(
        addr: SocketAddr,
        limits: Limits,
        backend: B,
        endpoint: &str,
    ) -> io::Result<Self> {
        Self::bind_inner(
            addr,
            limits,
            backend,
            None,
            Signals::Standalone(endpoint),
            || crate::audit::Audit::otlp(endpoint),
        )
        .await
    }

    /// Use a dedicated output for isolated tests and benchmarks.
    pub async fn bind_with_audit<B: Backend>(
        addr: SocketAddr,
        limits: Limits,
        backend: B,
        output: impl io::Write + Send + 'static,
    ) -> io::Result<Self> {
        Self::bind_inner(addr, limits, backend, None, Signals::Disabled, || {
            crate::audit::Audit::start(output)
        })
        .await
    }

    pub(crate) async fn bind_https<B: Backend>(
        addr: SocketAddr,
        limits: Limits,
        backend: B,
        endpoint: &str,
        tls: TlsAcceptor,
        telemetry: Option<Telemetry>,
    ) -> io::Result<Self> {
        let signals = telemetry.map_or(Signals::Standalone(endpoint), Signals::Shared);
        Self::bind_inner(addr, limits, backend, Some(tls), signals, || {
            crate::audit::Audit::otlp(endpoint)
        })
        .await
    }

    async fn bind_inner<B: Backend>(
        addr: SocketAddr,
        limits: Limits,
        backend: B,
        tls: Option<TlsAcceptor>,
        signals: Signals<'_>,
        start: impl FnOnce() -> io::Result<(crate::audit::Audit, oneshot::Receiver<()>)>,
    ) -> io::Result<Self> {
        if limits.connections == 0
            || !(1..=Semaphore::MAX_PERMITS).contains(&limits.requests)
            || limits.bytes == 0
            || limits.timeout.is_zero()
            || limits.drain.is_zero()
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let socket = match addr {
            SocketAddr::V4(_) => TcpSocket::new_v4()?,
            SocketAddr::V6(_) => TcpSocket::new_v6()?,
        };
        #[cfg(not(windows))]
        socket.set_reuseaddr(true)?;
        socket.bind(addr)?;
        let addr = socket.local_addr()?;
        // Request room for one wave of connections. listen(2) takes a signed
        // integer and the kernel can impose a smaller limit.
        let backlog = limits.connections.min(i32::MAX as usize) as u32;
        let stop = CancellationToken::new();
        let (audit, drained) = start()?;
        let (telemetry, exporter) = match signals {
            Signals::Shared(shared) => (Some(shared), None),
            Signals::Standalone(url) => {
                let (owned, worker) =
                    Telemetry::init(Service::Api, url, 1000, 1024).map_err(io::Error::other)?;
                (Some(owned), Some(worker))
            }
            Signals::Disabled => (None, None),
        };
        if let (Some(boxes), Some(signals)) = (backend.native(), telemetry.as_ref()) {
            boxes.init_completion_metrics(signals);
        }
        let audit_stats = audit.stats.clone();
        let state = State {
            audit,
            telemetry,
            backend,
            limits: limits.clone(),
            slots: Arc::new(Semaphore::new(limits.requests)),
            exec_slots: Arc::new(Semaphore::new(
                (limits.requests.min(limits.connections) / 2).max(1),
            )),
            stop: stop.clone(),
            tunnels: TaskTracker::new(),
            upgrades: Arc::new(Semaphore::new(limits.requests)),
        };
        // Poll the listener independently so a burst of requests cannot starve
        // accept(). HTTP, upgrades and the backend stay on the caller's runtime.
        let workers = Handle::current();
        let (started, ready) = oneshot::channel();
        let (finished, task) = oneshot::channel();
        let run = async move {
            let listener = socket.listen(backlog)?;
            let _ = started.send(());
            accept(listener, state, workers, drained, tls).await
        };
        std::thread::Builder::new()
            .name("api-accept".into())
            .spawn(move || {
                let result = Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .and_then(|runtime| runtime.block_on(run));
                let _ = finished.send(result);
            })?;
        let server = Self {
            addr,
            stop,
            task,
            audit_stats,
            exporter,
        };
        if let Err(error) = ready.await {
            server.shutdown().await?;
            return Err(io::Error::other(error));
        }
        Ok(server)
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }
    pub(crate) async fn closed(&self) {
        self.stop.cancelled().await;
    }
    pub async fn shutdown(mut self) -> io::Result<()> {
        self.stop.cancel();
        let result = (&mut self.task).await.map_err(io::Error::other)?;
        if let Some(exporter) = self.exporter.take()
            && exporter
                .shutdown(std::time::Duration::from_secs(3))
                .await
                .is_err()
        {
            tracing::warn!("API telemetry incomplete");
        }
        result
    }
}
impl Drop for HttpServer {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

async fn accept<B: Backend>(
    listener: TcpListener,
    state: State<B>,
    workers: Handle,
    drained: oneshot::Receiver<()>,
    tls: Option<TlsAcceptor>,
) -> io::Result<()> {
    let _stopped = state.stop.clone().drop_guard();
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            _ = state.stop.cancelled() => break,
            Some(done) = connections.join_next() => done?,
            accepted = listener.accept(), if connections.len() < state.limits.connections => {
                let (stream, _) = accepted?;
                connections.spawn_on(connection(stream, state.clone(), tls.clone()), &workers);
            }
        }
    }
    drop(listener);
    state.tunnels.close();
    timeout(state.limits.drain, async {
        while let Some(result) = connections.join_next().await {
            result?;
        }
        state.tunnels.wait().await;
        drop(state);
        drained.await.map_err(io::Error::other)?;
        Ok::<_, io::Error>(())
    })
    .await?
}

async fn connection<B: Backend>(stream: TcpStream, state: State<B>, tls: Option<TlsAcceptor>) {
    if let Some(tls) = tls {
        let handshake = tokio::select! {
            _ = state.stop.cancelled() => return,
            result = timeout(state.limits.timeout, tls.accept(stream)) => result,
        };
        if let Ok(Ok(stream)) = handshake {
            http(stream, state).await;
        }
    } else {
        http(stream, state).await;
    }
}

async fn http<B: Backend>(
    stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    state: State<B>,
) {
    let token = state.stop.clone();
    let mut builder = http1::Builder::new();
    builder
        .timer(TokioTimer::new())
        .header_read_timeout(state.limits.timeout);
    let write = Arc::new(super::exec::WriteState::default());
    let stream = super::exec::Socket(stream, write.clone());
    let lease = write.clone();
    let service = service_fn(move |request| {
        let state = state.clone();
        let lease = lease.clone();
        async move {
            let mut response = serve(state, request).await?;
            if let http_body_util::Either::Right(body) = response.body_mut() {
                body.arm(lease);
            }
            Ok::<_, std::convert::Infallible>(response)
        }
    });
    let conn = builder
        .serve_connection(TokioIo::new(stream), service)
        .with_upgrades();
    tokio::pin!(conn);
    tokio::select! {
        _ = token.cancelled() => {
            conn.as_mut().graceful_shutdown();
            let _ = conn.await;
        },
        _ = std::future::poll_fn(|cx| {
            if conn.as_mut().poll(cx).is_ready() || write.expired(cx) {
                std::task::Poll::Ready(())
            } else {
                std::task::Poll::Pending
            }
        }) => {},
    }
}
