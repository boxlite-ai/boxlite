use std::{future::Future, io, net::SocketAddr, sync::Arc};

use cp_contracts::rpc::{Call, Reply};
use futures::StreamExt;
use tarpc::server::{self, BaseChannel, Channel};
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
            move |_| Ok(session()),
            transport::server,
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
        if tls.is_none() {
            tls::require_loopback(addr)?;
        }
        Self::listen(addr, config, tls, session, transport::dispatch_server::<D>).await
    }

    async fn listen<D, R, F, Fut>(
        addr: SocketAddr,
        config: Config,
        tls: Option<MutualTls>,
        session: impl Fn(Option<&str>) -> io::Result<F> + Send + Sync + 'static,
        codec: fn(usize) -> transport::Codec<tarpc::ClientMessage<D>, tarpc::Response<R>>,
    ) -> io::Result<Self>
    where
        D: tarpc::RequestName + Send + Unpin + 'static,
        R: Send + Unpin + 'static,
        F: Fn(D) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = io::Result<R>> + Send + 'static,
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
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    Some(done) = sessions.join_next() => done?,
                    accepted = listener.accept(), if sessions.len() < config.connections => {
                        let (stream, _) = accepted?;
                        stream.set_nodelay(true)?;
                        let session = session.clone();
                        let tls = tls.clone();
                        sessions.spawn(async move {
                            let Ok((link, peer)) =
                                tls::Connection::accept(stream, tls, config.timeout).await
                            else { return };
                            let Ok(handler) = session(peer.as_deref()) else { return };
                            let framed = Framed::new(link.stream, codec(config.frame_bytes));
                            let channel = BaseChannel::with_defaults(framed)
                                .max_concurrent_requests(config.in_flight);
                            let service = server::serve(move |_, request| {
                                let response = handler(request);
                                async move {
                                    response.await.map_err(|err| {
                                        tarpc::ServerError::new(err.kind(), "RPC failed".to_owned())
                                    })
                                }
                            });
                            tls::until_expiry(link.end, run(channel.execute(service))).await;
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
