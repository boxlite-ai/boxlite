use std::{
    collections::HashMap,
    io,
    net::SocketAddr,
    sync::{Arc, Mutex, Weak},
};

use cp_contracts::rpc::{
    Call, CapacityAck, Event, InventoryPage, InventoryRequest, Item, Method, RegisterReply,
    RegisterRunner, Reply,
};
use tarpc::{client, context};
use tokio::{
    net::TcpStream,
    sync::{Mutex as AsyncMutex, Notify, Semaphore, oneshot},
    task::JoinHandle,
    time::{Instant, sleep_until, timeout},
};
use tokio_util::{codec::Framed, sync::CancellationToken};

use crate::{Config, transport};

#[derive(Debug)]
pub struct Pool {
    closed: CancellationToken,
    config: Config,
    peers: Mutex<HashMap<SocketAddr, Arc<Connection>>>,
}

impl Pool {
    pub fn new(config: Config) -> io::Result<Self> {
        config.validate()?;
        Ok(Self {
            config,
            closed: CancellationToken::new(),
            peers: Mutex::default(),
        })
    }

    /// The per-peer lock, never the directory lock, spans a TCP connect.
    pub async fn connection(&self, addr: SocketAddr) -> io::Result<Arc<Connection>> {
        let peer = {
            let mut peers = self.peers.lock().unwrap();
            if self.closed.is_cancelled() {
                return Err(io::ErrorKind::NotConnected.into());
            }
            if peers.len() >= self.config.connections && !peers.contains_key(&addr) {
                peers.retain(|_, peer| Arc::strong_count(peer) > 1 || !peer.idle());
                if peers.len() >= self.config.connections {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "connection limit",
                    ));
                }
            }
            peers
                .entry(addr)
                .or_insert_with(|| Connection::new(addr, self.config.clone()))
                .clone()
        };
        timeout(self.config.timeout, peer.channel()).await??;
        Ok(peer)
    }

    pub async fn close(&self) {
        self.closed.cancel();
        let peers = std::mem::take(&mut *self.peers.lock().unwrap());
        for peer in peers.into_values() {
            peer.stop.cancel();
            peer.user_slots.close();
            peer.query_slot.close();
            peer.event_slot.close();
            peer.pending.lock().unwrap().clear();
            peer.socket.lock().await.active.take();
        }
    }
}

type Submission = (String, String, u32);
type Channel = client::Channel<Call, Reply>;

#[derive(Debug)]
struct Active {
    channel: Channel,
    task: JoinHandle<()>,
}

impl Drop for Active {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Debug, Default)]
struct Socket {
    active: Option<Active>,
    next_connect: Option<Instant>,
}

#[derive(Debug)]
struct Waiter {
    ack: Option<Event>,
    reply: oneshot::Sender<io::Result<Vec<Event>>>,
}

#[derive(Debug)]
pub struct Connection {
    addr: SocketAddr,
    config: Config,
    socket: AsyncMutex<Socket>,
    user_slots: Semaphore,
    query_slot: Semaphore,
    event_slot: Semaphore,
    pending: Mutex<HashMap<Submission, Waiter>>,
    wake: Arc<Notify>,
    stop: CancellationToken,
    last_use: Mutex<Instant>,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

/// Cancellation removes only this generation's waiters, even after key reuse.
struct Registration<'a> {
    peer: &'a Connection,
    keys: Vec<Submission>,
    replies: Vec<oneshot::Receiver<io::Result<Vec<Event>>>>,
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        let mut pending = self.peer.pending.lock().unwrap();
        for (key, rx) in self.keys.iter().zip(&mut self.replies) {
            rx.close();
            if let Some(waiter) = pending.get(key)
                && waiter.reply.is_closed()
            {
                pending.remove(key);
            }
        }
    }
}

impl Connection {
    fn new(addr: SocketAddr, config: Config) -> Arc<Self> {
        let peer = Arc::new(Self {
            addr,
            user_slots: Semaphore::new(config.in_flight - 2),
            query_slot: Semaphore::new(1),
            event_slot: Semaphore::new(1),
            config,
            socket: AsyncMutex::default(),
            pending: Mutex::default(),
            wake: Arc::default(),
            stop: CancellationToken::new(),
            last_use: Mutex::new(Instant::now()),
        });
        tokio::spawn(Self::receive(
            Arc::downgrade(&peer),
            peer.wake.clone(),
            peer.stop.clone(),
            peer.config.idle,
        ));
        peer
    }

    fn idle(&self) -> bool {
        self.last_use.lock().unwrap().elapsed() >= self.config.idle
            && self.pending.lock().unwrap().is_empty()
            && self.user_slots.available_permits() == self.config.in_flight - 2
            && self.query_slot.available_permits() == 1
            && self.event_slot.available_permits() == 1
    }

    async fn channel(&self) -> io::Result<Channel> {
        let mut socket = self.socket.lock().await;
        *self.last_use.lock().unwrap() = Instant::now();
        if self.stop.is_cancelled() {
            return Err(io::Error::from(io::ErrorKind::NotConnected));
        }
        if let Some(link) = &socket.active
            && !link.task.is_finished()
        {
            return Ok(link.channel.clone());
        }
        if let Some(next) = socket.next_connect {
            sleep_until(next).await;
        }
        socket.next_connect = Some(Instant::now() + self.config.reconnect);
        let stream = TcpStream::connect(self.addr).await?;
        stream.set_nodelay(true)?;
        let mut limits = client::Config::default();
        limits.max_in_flight_requests = self.config.in_flight;
        limits.pending_request_buffer = self.config.in_flight;
        let client::NewClient { client, dispatch } = client::new(
            limits,
            Framed::new(stream, transport::client(self.config.frame_bytes)),
        );
        socket.active = Some(Active {
            channel: client.clone(),
            task: tokio::spawn(async move {
                let _ = dispatch.await;
            }),
        });
        Ok(client)
    }

    /// A write timeout or disconnect requires the original attempt to be queried.
    /// Never repeat a submit on a replacement channel.
    pub async fn call(&self, request: Call) -> io::Result<Reply> {
        let slots = match request.method() {
            Method::Events => &self.event_slot,
            Method::GetResults | Method::ListInventory => &self.query_slot,
            _ => &self.user_slots,
        };
        let mut ctx = context::current();
        ctx.deadline = std::time::Instant::now() + self.config.timeout;
        timeout(self.config.timeout, async {
            let _slot = slots.acquire().await.map_err(io::Error::other)?;
            let reply = self
                .channel()
                .await?
                .call(ctx, request)
                .await
                .map_err(io::Error::other)?;
            *self.last_use.lock().unwrap() = Instant::now();
            Ok(reply)
        })
        .await?
    }

    /// Registration travels from Runner to API. Never advance capacity on registration alone.
    pub async fn register(&self, request: RegisterRunner) -> io::Result<RegisterReply> {
        let stream = request.stream_epoch;
        let ceiling = request.event_seq;
        let floor = request.acked_seq;
        let reply = self
            .call(Call {
                method: Method::Register as i32,
                register: Some(request),
                ..Default::default()
            })
            .await?;
        let grant = reply.register.ok_or(io::ErrorKind::InvalidData)?;
        if !reply.error.is_empty()
            || grant.runner_id.is_empty()
            || grant.region_id.is_empty()
            || grant.host_epoch == 0
            || grant.ledger_epoch == 0
            || grant.control_rev == 0
            || grant.capacity_ack.as_ref().is_some_and(|a| {
                a.runner_id != grant.runner_id
                    || a.stream_epoch != stream
                    || a.host_epoch != grant.host_epoch
                    || a.ledger_epoch != grant.ledger_epoch
                    || a.applied_through > ceiling
                    || a.applied_through < floor
            })
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(grant)
    }

    /// Scan one Runner's live inventory in durable acceptance order. Start over if
    /// a continuation is rejected after a restart, epoch change or cursor eviction.
    pub async fn list_inventory(
        &self,
        cursor: Option<String>,
        limit: u32,
    ) -> io::Result<InventoryPage> {
        let reply = self
            .call(Call {
                method: Method::ListInventory as i32,
                inventory: Some(InventoryRequest { cursor, limit }),
                ..Default::default()
            })
            .await?;
        let page = reply.inventory.ok_or(io::ErrorKind::InvalidData)?;
        if !reply.error.is_empty()
            || page.entries.len() > limit as usize
            || page.runner_id.is_empty()
            || page.host_epoch == 0
            || page.stream_epoch == 0
            || page
                .entries
                .windows(2)
                .any(|w| w[1].accepted_seq <= w[0].accepted_seq)
            || page.entries.iter().any(|e| {
                e.accepted_seq == 0
                    || !e.reservation.as_ref().is_some_and(|r| {
                        r.runner_id == page.runner_id && r.stream_epoch == page.stream_epoch
                    })
            })
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(page)
    }

    /// Deliver each attempt's ACK (if observed) and terminal event in input order.
    /// A dropped transport leaves the caller responsible for get_results.
    pub async fn create(
        &self,
        items: Vec<Item>,
        capacity_ack: Option<CapacityAck>,
    ) -> io::Result<Vec<Vec<Event>>> {
        let mut registered = Registration {
            peer: self,
            keys: vec![],
            replies: vec![],
        };
        {
            let mut pending = self.pending.lock().unwrap();
            if items.is_empty() || items.len() > self.config.pending_items - pending.len() {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "pending item budget",
                ));
            }
            let first = pending.is_empty();
            for item in &items {
                let binding = item
                    .reservation
                    .as_ref()
                    .ok_or(io::ErrorKind::InvalidInput)?;
                let key = (
                    binding.org_id.clone(),
                    binding.operation_id.clone(),
                    binding.attempt_no,
                );
                if pending.contains_key(&key) {
                    return Err(io::ErrorKind::AlreadyExists.into());
                }
                let (reply, rx) = oneshot::channel();
                pending.insert(key.clone(), Waiter { ack: None, reply });
                registered.keys.push(key);
                registered.replies.push(rx);
            }
            if first {
                self.wake.notify_one();
            }
        }
        let reply = self
            .call(Call {
                method: Method::Submit as i32,
                items,
                capacity_ack,
                ..Default::default()
            })
            .await?;
        if !reply.error.is_empty() {
            return Err(io::Error::other("submit refused"));
        }
        timeout(self.config.result_timeout, async {
            let mut batches = Vec::new();
            for rx in &mut registered.replies {
                batches.push(rx.await.map_err(io::Error::other)??);
            }
            Ok(batches)
        })
        .await?
    }

    async fn receive(
        weak: Weak<Self>,
        wake: Arc<Notify>,
        stop: CancellationToken,
        idle: std::time::Duration,
    ) {
        loop {
            tokio::select! {
                _ = stop.cancelled() => return,
                _ = wake.notified() => {},
                _ = tokio::time::sleep(idle) => {
                    let Some(peer) = weak.upgrade() else { return };
                    let mut socket = peer.socket.lock().await;
                    if peer.idle() { socket.active.take(); }
                    continue;
                },
            }
            while let Some(peer) = weak.upgrade() {
                if peer.pending.lock().unwrap().is_empty() {
                    break;
                }
                let response = tokio::select! {
                    _ = stop.cancelled() => return,
                    response = peer.call(Call {method: Method::Events as i32, ..Default::default()}) => response,
                };
                let mut pending = peer.pending.lock().unwrap();
                match response {
                    Ok(reply) if reply.error.is_empty() => {
                        for event in reply.events {
                            let key = (
                                event.org_id.clone(),
                                event.operation_id.clone(),
                                event.attempt_no,
                            );
                            match event.status.as_str() {
                                "ACK" => {
                                    if let Some(waiter) = pending.get_mut(&key) {
                                        waiter.ack.get_or_insert(event);
                                    }
                                }
                                "STARTED" | "FAILED" | "REJECTED" | "EXPIRED" | "UNKNOWN"
                                | "CONFLICT" => {
                                    if let Some(waiter) = pending.remove(&key) {
                                        let mut events = Vec::from_iter(waiter.ack);
                                        events.push(event);
                                        let _ = waiter.reply.send(Ok(events));
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => {
                        for (_, waiter) in pending.drain() {
                            let _ = waiter
                                .reply
                                .send(Err(io::ErrorKind::ConnectionAborted.into()));
                        }
                    }
                }
            }
        }
    }
}
