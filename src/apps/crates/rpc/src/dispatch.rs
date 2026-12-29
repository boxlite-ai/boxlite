use super::{
    Config,
    tls::{self, MutualTls},
    transport,
};
use cp_contracts::dispatch::Dispatch;
use cp_contracts::dispatch::{
    ExecRequest, ExecResponse, RunnerRequest, RunnerResponse, runner_request, runner_response,
};
use futures::{SinkExt, StreamExt};
use std::{io, net::SocketAddr, time::Duration};
use tarpc::{client, context};
use tokio::{
    net::TcpStream,
    sync::{Mutex, Semaphore},
    task::JoinHandle,
    time::{Instant, timeout},
};
use tokio_util::codec::Framed;

/// Only idle links can be checked out. Cancellation drops the in-flight
/// connection, so neither a partial frame nor a late reply can be reused.
pub struct ExecLink {
    wire: Framed<
        Box<dyn tls::Stream>,
        transport::Codec<tarpc::Response<RunnerResponse>, tarpc::ClientMessage<RunnerRequest>>,
    >,
    end: Option<Instant>,
    usable: bool,
}

impl DispatchClient<RunnerRequest> {
    pub async fn connect_exec(&self) -> io::Result<ExecLink> {
        let tcp = TcpStream::connect(self.addr).await?;
        tcp.set_nodelay(true)?;
        let link = match &self.target {
            Some((tls, name)) => tls.connect(tcp, name).await?,
            None => tcp.into(),
        };
        let wire = Framed::new(link.stream, transport::exec_client(self.cfg.frame_bytes));
        Ok(ExecLink {
            wire,
            end: link.end,
            usable: true,
        })
    }
}

impl ExecLink {
    pub fn valid(&self) -> bool {
        self.usable && self.end.is_none_or(|end| end > Instant::now())
    }

    pub async fn execute(
        &mut self,
        request: ExecRequest,
        send_by: Instant,
        until: Instant,
    ) -> io::Result<ExecResponse> {
        use tokio::time::timeout_at;
        if !self.valid() {
            return Err(io::ErrorKind::NotConnected.into());
        }
        // A cancelled send or receive may leave a partial frame behind.
        self.usable = false;
        let mut context = context::current();
        let until = self.end.map_or(until, |end| end.min(until));
        context.deadline = until.into_std();
        let message = RunnerRequest {
            msg: Some(runner_request::Msg::Exec(Box::new(request))),
        };
        if Instant::now() >= send_by.min(until) {
            return Err(io::ErrorKind::TimedOut.into());
        }
        timeout_at(
            send_by.min(until),
            self.wire
                .send(tarpc::ClientMessage::Request(tarpc::Request {
                    context,
                    id: 1,
                    message,
                })),
        )
        .await??;
        let frame = timeout_at(until, self.wire.next())
            .await?
            .ok_or(io::ErrorKind::UnexpectedEof)??;
        if frame.request_id == 1
            && let Ok(RunnerResponse {
                msg: Some(runner_response::Msg::Exec(reply)),
            }) = frame.message
        {
            self.usable = self.wire.read_buffer().is_empty() && Instant::now() < until;
            if !self.usable {
                return Err(io::ErrorKind::InvalidData.into());
            }
            if self.wire.read_buffer().capacity() > 65536 {
                *self.wire.read_buffer_mut() = Default::default();
            }
            return Ok(*reply);
        }
        Err(io::ErrorKind::InvalidData.into())
    }
}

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
    target: Option<(MutualTls, String)>,
    socket: Mutex<Socket<D>>,
    submit: Semaphore,
    query: Semaphore,
    poll: Semaphore,
}
impl<D: Dispatch> DispatchClient<D> {
    pub fn new(addr: SocketAddr, cfg: Config) -> io::Result<Self> {
        tls::require_loopback(addr)?;
        Self::build(addr, cfg, None)
    }

    pub fn authenticated(
        addr: SocketAddr,
        cfg: Config,
        tls: MutualTls,
        peer: String,
    ) -> io::Result<Self> {
        Self::build(addr, cfg, Some((tls, peer)))
    }

    fn build(
        addr: SocketAddr,
        cfg: Config,
        target: Option<(MutualTls, String)>,
    ) -> io::Result<Self> {
        cfg.validate()?;
        Ok(Self {
            addr,
            target,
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
        let link = match &self.target {
            Some((tls, name)) => tls.connect(tcp, name).await?,
            None => tcp.into(),
        };
        let mut limits = client::Config::default();
        limits.max_in_flight_requests = self.cfg.in_flight;
        limits.pending_request_buffer = self.cfg.in_flight;
        let client::NewClient { client, dispatch } = client::new(
            limits,
            Framed::new(
                link.stream,
                transport::dispatch_client::<D>(self.cfg.frame_bytes),
            ),
        );
        s.link = Some((
            client.clone(),
            tokio::spawn(tls::until_expiry(link.end, dispatch)),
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
