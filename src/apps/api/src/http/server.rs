use crate::{
    Backend, Limits,
    middleware::{State, serve},
};
use hyper::{server::conn::http1, service::service_fn};
use hyper_util::rt::{TokioIo, TokioTimer};
use std::{io, net::SocketAddr, sync::Arc};
use tokio::{
    net::TcpListener,
    sync::Semaphore,
    task::{JoinHandle, JoinSet},
    time::timeout,
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

#[derive(Debug)]
pub struct HttpServer {
    addr: SocketAddr,
    stop: CancellationToken,
    pub audit_stats: Arc<crate::audit::AuditStats>,
    task: JoinHandle<io::Result<()>>,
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
        Self::bind_inner(addr, limits, backend, || {
            crate::audit::Audit::otlp(endpoint)
        })
        .await
    }

    /// Use a dedicated output for isolated tests and benchmarks.
    pub async fn bind_with_audit<B: Backend>(
        addr: SocketAddr,
        limits: Limits,
        backend: B,
        output: impl io::Write + Send + 'static,
    ) -> io::Result<Self> {
        Self::bind_inner(addr, limits, backend, || crate::audit::Audit::start(output)).await
    }

    async fn bind_inner<B: Backend>(
        addr: SocketAddr,
        limits: Limits,
        backend: B,
        start: impl FnOnce() -> io::Result<(crate::audit::Audit, tokio::sync::oneshot::Receiver<()>)>,
    ) -> io::Result<Self> {
        if limits.connections == 0
            || !(1..=Semaphore::MAX_PERMITS).contains(&limits.requests)
            || limits.bytes == 0
            || limits.timeout.is_zero()
            || limits.drain.is_zero()
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let listener = TcpListener::bind(addr).await?;
        let addr = listener.local_addr()?;
        let stop = CancellationToken::new();
        let (audit, drained) = start()?;
        let audit_stats = audit.stats.clone();
        let state = State {
            audit,
            backend,
            limits: limits.clone(),
            slots: Arc::new(Semaphore::new(limits.requests)),
            stop: stop.clone(),
            tunnels: TaskTracker::new(),
            upgrades: Arc::new(Semaphore::new(limits.requests)),
        };
        let task = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    biased;
                    _=state.stop.cancelled()=>break,
                    Some(done)=connections.join_next()=>done?,
                    accepted=listener.accept(), if connections.len()<limits.connections=>{
                        let (stream,_)=accepted?;
                        let state=state.clone();
                        connections.spawn(async move {
                            let token=state.stop.clone();
                            let mut builder=http1::Builder::new();
                            builder.timer(TokioTimer::new()).header_read_timeout(state.limits.timeout);
                            let service=service_fn(move |request|serve(state.clone(),request));
                            let conn=builder.serve_connection(TokioIo::new(stream),service).with_upgrades();
                            tokio::pin!(conn);
                            tokio::select! {
                                _=token.cancelled()=>{
                                    conn.as_mut().graceful_shutdown();
                                    let _=conn.await;
                                },
                                _=&mut conn=>{},
                            }
                        });
                    }
                }
            }
            drop(listener);
            state.tunnels.close();
            timeout(limits.drain, async {
                while let Some(result) = connections.join_next().await {
                    result?;
                }
                state.tunnels.wait().await;
                drop(state);
                drained.await.map_err(io::Error::other)?;
                Ok::<_, io::Error>(())
            })
            .await?
        });
        Ok(Self {
            addr,
            stop,
            task,
            audit_stats,
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }
    pub async fn shutdown(mut self) -> io::Result<()> {
        self.stop.cancel();
        (&mut self.task).await?
    }
}
impl Drop for HttpServer {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}
