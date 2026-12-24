use std::{future::Future, io, net::SocketAddr};

use cp_contracts::rpc::{Call, Reply};
use futures::StreamExt;
use tarpc::server::{self, BaseChannel, Channel};
use tokio::{
    net::TcpListener,
    task::{JoinHandle, JoinSet},
};
use tokio_util::{codec::Framed, sync::CancellationToken};

use crate::{Config, transport};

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
        session: impl Fn() -> F + Send + 'static,
    ) -> io::Result<Self>
    where
        F: Fn(Call) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = io::Result<Reply>> + Send + 'static,
    {
        Self::listen(addr, config, session, transport::server).await
    }

    pub async fn dispatch<D, F, Fut>(
        addr: SocketAddr,
        config: Config,
        session: impl Fn() -> F + Send + 'static,
    ) -> io::Result<Self>
    where
        D: cp_contracts::dispatch::Dispatch,
        F: Fn(D) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = io::Result<D::Reply>> + Send + 'static,
    {
        Self::listen(addr, config, session, transport::dispatch_server::<D>).await
    }

    async fn listen<D, R, F, Fut>(
        addr: SocketAddr,
        config: Config,
        session: impl Fn() -> F + Send + 'static,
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
        let task = tokio::spawn(async move {
            let mut sessions = JoinSet::new();
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    Some(done) = sessions.join_next() => done?,
                    accepted = listener.accept(), if sessions.len() < config.connections => {
                        let (stream, _) = accepted?;
                        stream.set_nodelay(true)?;
                        let framed = Framed::new(stream, codec(config.frame_bytes));
                        let handler = session();
                        let channel = BaseChannel::with_defaults(framed).max_concurrent_requests(config.in_flight);
                        let service = server::serve(move |_, request| {
                            let response = handler(request);
                            async move {
                                response.await.map_err(|err| tarpc::ServerError::new(err.kind(), "RPC failed".to_owned()))
                            }
                        });
                        sessions.spawn(channel.execute(service).for_each_concurrent(None, |task| task));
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
