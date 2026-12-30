use std::{future::Future, io, net::SocketAddr, sync::Arc};

use cp_contracts::rpc::{Call, Reply};
use futures::{SinkExt, StreamExt, stream::Peekable};
use tarpc::ClientMessage;
use tarpc::server::{self, BaseChannel, Channel};
use tokio::time::{Duration, Instant, timeout, timeout_at};
use tokio::{
    net::TcpListener,
    task::{JoinHandle, JoinSet},
};
use tokio_util::{codec::Framed, sync::CancellationToken};

use crate::{
    Config,
    tls::{self, MutualTls},
    transport,
};

/// Invoked only after the final RPC response has been flushed. Dropping it
/// before then also releases any reservation made by the handler.
pub type Upgrade =
    Box<dyn FnOnce(Box<dyn tls::Stream>) -> futures::future::BoxFuture<'static, ()> + Send>;

async fn plain<R>(reply: impl Future<Output = io::Result<R>>) -> io::Result<(R, Option<Upgrade>)> {
    Ok((reply.await?, None))
}

#[derive(Debug)]
pub struct Server {
    addr: SocketAddr,
    stop: CancellationToken,
    task: JoinHandle<io::Result<()>>,
}

impl Server {
    pub async fn bind<F, Fut>(addr: SocketAddr, config: Config, handler: F) -> io::Result<Self>
    where
        F: Fn(Call) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = io::Result<Reply>> + Send + 'static,
    {
        Self::bind_with(addr, config, move || handler.clone()).await
    }

    /// A new session per socket keeps reports for different API pods separate.
    pub async fn bind_with<F, Fut>(
        addr: SocketAddr,
        config: Config,
        session: impl Fn() -> F + Send + Sync + 'static,
    ) -> io::Result<Self>
    where
        F: Fn(Call) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = io::Result<Reply>> + Send + 'static,
    {
        Self::listen(
            addr,
            config,
            None,
            move |_| {
                let handler = session();
                Ok(move |r| plain(handler(r)))
            },
            transport::server,
            |_| None,
        )
        .await
    }

    pub async fn dispatch<D, F, Fut>(
        addr: SocketAddr,
        config: Config,
        session: impl Fn() -> F + Send + Sync + 'static,
    ) -> io::Result<Self>
    where
        D: cp_contracts::dispatch::Dispatch,
        F: Fn(D) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = io::Result<D::Reply>> + Send + 'static,
    {
        Self::dispatch_on(addr, config, None, move |_| Ok(session())).await
    }

    /// Resolve the authenticated peer once per connection, before decoding requests.
    pub async fn dispatch_on<D, F, Fut>(
        addr: SocketAddr,
        config: Config,
        tls: Option<MutualTls>,
        session: impl Fn(Option<&str>) -> io::Result<F> + Send + Sync + 'static,
    ) -> io::Result<Self>
    where
        D: cp_contracts::dispatch::Dispatch,
        F: Fn(D) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = io::Result<D::Reply>> + Send + 'static,
    {
        Self::dispatch_upgradable(addr, config, tls, move |peer| {
            let handler = session(peer)?;
            Ok(move |r| plain(handler(r)))
        })
        .await
    }

    pub async fn dispatch_upgradable<D, F, Fut>(
        addr: SocketAddr,
        config: Config,
        tls: Option<MutualTls>,
        session: impl Fn(Option<&str>) -> io::Result<F> + Send + Sync + 'static,
    ) -> io::Result<Self>
    where
        D: cp_contracts::dispatch::Dispatch,
        F: Fn(D) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = io::Result<(D::Reply, Option<Upgrade>)>> + Send + 'static,
    {
        if tls.is_none() {
            tls::require_loopback(addr)?;
        }
        Self::listen(
            addr,
            config,
            tls,
            session,
            transport::dispatch_server::<D>,
            D::exec_limit,
        )
        .await
    }

    async fn listen<D, R, F, Fut>(
        addr: SocketAddr,
        config: Config,
        tls: Option<MutualTls>,
        session: impl Fn(Option<&str>) -> io::Result<F> + Send + Sync + 'static,
        codec: fn(usize) -> transport::Codec<tarpc::ClientMessage<D>, tarpc::Response<R>>,
        exec_limit: fn(&D) -> Option<u32>,
    ) -> io::Result<Self>
    where
        D: tarpc::RequestName + Send + Unpin + 'static,
        R: Send + Unpin + 'static,
        F: Fn(D) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = io::Result<(R, Option<Upgrade>)>> + Send + 'static,
    {
        config.validate()?;
        let listener = TcpListener::bind(addr).await?;
        let addr = listener.local_addr()?;
        let stop = CancellationToken::new();
        let cancel = stop.clone();
        let session = Arc::new(session);
        let task = tokio::spawn(async move {
            let _stopped = cancel.clone().drop_guard();
            let mut sessions = JoinSet::new();
            let output = Arc::new(tokio::sync::Semaphore::new(512 << 20));
            let exec = Arc::new(tokio::sync::Semaphore::new((config.connections / 2).max(1)));
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    Some(done) = sessions.join_next() => done?,
                    accepted = listener.accept(), if sessions.len() < config.connections => {
                        let (stream, _) = accepted?;
                        stream.set_nodelay(true)?;
                        let session = session.clone();
                        let tls = tls.clone();
                        let output = output.clone();
                        let exec = exec.clone();
                        sessions.spawn(async move {
                            let Ok((link, peer)) =
                                tls::Connection::accept(stream, tls, config.timeout).await
                            else { return };
                            let Ok(handler) = session(peer.as_deref()) else { return };
                            let wire = Framed::new(link.stream, codec(config.frame_bytes)).peekable();
                            tls::until_expiry(link.end, serve_session(
                                wire, handler, exec_limit, &exec, &output, config.in_flight,
                                config.idle + config.timeout,
                            )).await;
                        });
                    }
                }
            }
            sessions.shutdown().await;
            Ok(())
        });
        Ok(Self { addr, stop, task })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub async fn closed(&self) {
        self.stop.cancelled().await;
    }

    pub async fn shutdown(mut self) -> io::Result<()> {
        self.stop.cancel();
        (&mut self.task).await?
    }
}

type Wire<D, R> =
    Peekable<Framed<Box<dyn tls::Stream>, transport::Codec<ClientMessage<D>, tarpc::Response<R>>>>;

async fn serve_session<D, R, F, Fut>(
    mut wire: Wire<D, R>,
    handler: F,
    exec_limit: fn(&D) -> Option<u32>,
    exec: &tokio::sync::Semaphore,
    output: &tokio::sync::Semaphore,
    in_flight: usize,
    idle: Duration,
) where
    D: tarpc::RequestName + Send + Unpin + 'static,
    R: Send + Unpin + 'static,
    F: Fn(D) -> Fut + Clone + Send + Sync + 'static,
    Fut: Future<Output = io::Result<(R, Option<Upgrade>)>> + Send + 'static,
{
    if matches!(std::pin::Pin::new(&mut wire).peek().await,
        Some(Ok(ClientMessage::Request(r))) if exec_limit(&r.message).is_some())
    {
        let Ok(session) = exec.try_acquire() else {
            return;
        };
        // Exactly one outstanding command per connection. Disconnect or an
        // unexpected frame cancels the waiter. Never replay a partial frame.
        while let Ok(Some(Ok(ClientMessage::Request(r)))) = timeout(idle, wire.next()).await {
            let Some(limit) = exec_limit(&r.message) else {
                return;
            };
            let bytes = limit.min(10 << 20) * 6 + (256 << 10);
            let end = Instant::from_std(r.context.deadline)
                .min(Instant::now() + Duration::from_secs(315));
            let send = async {
                let _budget = output.acquire_many(bytes).await.ok()?;
                let (reply, upgrade) = tokio::select! {
                    biased;
                    _ = wire.next() => return None,
                    result = handler(r.message) => result.ok()?,
                };
                if Instant::now() >= end
                    || (upgrade.is_some() && !wire.get_ref().read_buffer().is_empty())
                {
                    return None;
                }
                wire.send(tarpc::Response {
                    request_id: r.id,
                    message: Ok(reply),
                })
                .await
                .ok()?;
                // Release a large buffer before returning the byte reservation.
                let framed = wire.get_mut();
                if framed.write_buffer().capacity() > 65536 {
                    *framed.write_buffer_mut() = Default::default();
                }
                Some(upgrade)
            };
            match timeout_at(end, send).await {
                Ok(Some(None)) => {}
                Ok(Some(Some(upgrade))) => {
                    drop(session);
                    upgrade(wire.into_inner().into_inner()).await;
                    return;
                }
                _ => return,
            }
        }
        return;
    }
    let channel = BaseChannel::with_defaults(wire).max_concurrent_requests(in_flight);
    let service = server::serve(move |_, request| {
        let mixed = exec_limit(&request).is_some();
        let handler = handler.clone();
        async move {
            if mixed {
                return Err(tarpc::ServerError::new(
                    io::ErrorKind::InvalidInput,
                    "separate exec connection required".into(),
                ));
            }
            handler(request)
                .await
                .map(|(reply, _)| reply)
                .map_err(|err| tarpc::ServerError::new(err.kind(), "RPC failed".to_owned()))
        }
    });
    run(channel.execute(service)).await;
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

fn run<T>(tasks: impl futures::Stream<Item = T> + Send) -> impl Future<Output = ()> + Send
where
    T: Future<Output = ()> + Send,
{
    tasks.for_each_concurrent(None, std::convert::identity)
}
