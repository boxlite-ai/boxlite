use super::{Config, transport};
use cp_contracts::dispatch::Dispatch;
use std::{io, net::SocketAddr, time::Duration};
use tarpc::{client, context};
use tokio::{
    net::TcpStream,
    sync::{Mutex, Semaphore},
    task::JoinHandle,
    time::{Instant, timeout},
};
use tokio_util::codec::Framed;

type Link<D> = (client::Channel<D, <D as Dispatch>::Reply>, JoinHandle<()>);
struct Socket<D: Dispatch> {
    link: Option<Link<D>>,
    retry: Instant,
}

/// Multiplexed connection to one typed peer. Reconnect on the next call;
/// reconciliation of an interrupted submission belongs to the caller.
pub struct DispatchClient<D: Dispatch> {
    addr: SocketAddr,
    cfg: Config,
    socket: Mutex<Socket<D>>,
    submit: Semaphore,
    query: Semaphore,
    poll: Semaphore,
}
impl<D: Dispatch> DispatchClient<D> {
    pub fn new(addr: SocketAddr, cfg: Config) -> io::Result<Self> {
        cfg.validate()?;
        Ok(Self {
            addr,
            submit: Semaphore::new(cfg.in_flight - 2),
            query: Semaphore::new(1),
            poll: Semaphore::new(1),
            socket: Mutex::new(Socket {
                link: None,
                retry: Instant::now(),
            }),
            cfg,
        })
    }
    async fn channel(&self) -> io::Result<client::Channel<D, D::Reply>> {
        let mut s = self.socket.lock().await;
        if let Some((c, t)) = &s.link
            && !t.is_finished()
        {
            return Ok(c.clone());
        }
        if s.retry > Instant::now() {
            tokio::time::sleep_until(s.retry).await;
        }
        s.retry = Instant::now() + self.cfg.reconnect;
        let tcp = TcpStream::connect(self.addr).await?;
        tcp.set_nodelay(true)?;
        let mut limits = client::Config::default();
        limits.max_in_flight_requests = self.cfg.in_flight;
        limits.pending_request_buffer = self.cfg.in_flight;
        let client::NewClient { client, dispatch } = client::new(
            limits,
            Framed::new(tcp, transport::dispatch_client::<D>(self.cfg.frame_bytes)),
        );
        s.link = Some((
            client.clone(),
            tokio::spawn(async move {
                let _ = dispatch.await;
            }),
        ));
        Ok(client)
    }
    pub async fn call(&self, msg: D) -> io::Result<D::Reply> {
        let (slot, budget) = match msg.name() {
            "PollRunner" => (
                &self.poll,
                self.cfg.result_timeout.saturating_add(self.cfg.timeout),
            ),
            "QueryOperationProgress" | "ListInstances" | "ListUnconfirmedResults" => {
                (&self.query, self.cfg.timeout)
            }
            _ => (&self.submit, self.cfg.timeout),
        };
        self.request(msg, slot, budget).await
    }
    async fn request(&self, msg: D, slot: &Semaphore, budget: Duration) -> io::Result<D::Reply> {
        let mut ctx = context::current();
        ctx.deadline = std::time::Instant::now() + budget;
        timeout(budget, async {
            let _permit = slot.acquire().await.map_err(io::Error::other)?;
            self.channel()
                .await?
                .call(ctx, msg)
                .await
                .map_err(io::Error::other)
        })
        .await?
    }
}
