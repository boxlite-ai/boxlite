// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! A modern virtio-net queue pair over gvproxy's QEMU Unix stream.
//!
//! Snapshots record the queue cursors with the prefetched RX chains as never
//! taken, plus the MAC. Host I/O stays with the source: a frame still being
//! written refuses the save, and a restored device reconnects to its own
//! gvproxy and re-prefetches RX from the restored rings.

use crate::virtio::{
    ActivationContext, DeviceError, DeviceEvent, DeviceSnapshot, DeviceSpec, EventSource,
    FeatureError, RestoreContext, SnapshotError, SnapshotSupport, SourceId, VirtioDevice,
    queue::{Completion, QueueSnapshot, VirtQueues},
};
use mio::{Interest, Registry, Token, event::Source};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    io::{self, Read, Write},
    net::Shutdown,
    os::unix::net::UnixStream,
    path::PathBuf,
};
use virtio_queue::{QueueState, desc::split::Descriptor};
use vm_memory::{Bytes, GuestAddressSpace, GuestMemory, Permissions};

const RX: usize = 0;
const TX: usize = 1;
const FEATURES: u64 = 1 << 5; // MAC; VERSION_1 belongs to the transport.
const QUEUE_SIZE: u16 = 256;
const HEADER_LEN: usize = 12; // Modern virtio_net_hdr, including num_buffers.
const MAX_FRAME_LEN: usize = 65_549; // gvproxy's IPv4 ceiling plus Ethernet header.
const IO_BUDGET: usize = 256;
const SNAPSHOT_FORMAT: u32 = u32::from_le_bytes(*b"VNET");
const SNAPSHOT_VERSION: u32 = 1;
const MAX_SNAPSHOT_PAYLOAD_LEN: usize = 128;
const SPEC: DeviceSpec = DeviceSpec {
    device_id: 1,
    name: "net",
    features: FEATURES,
    config_len: 6,
    queue_max: &[QUEUE_SIZE, QUEUE_SIZE],
    snapshot: SnapshotSupport::Stopped,
};

/// The queue cursors and MAC of one activated device. The gvproxy stream, a
/// frame in flight and a partially read frame are host I/O and never saved.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct NetSnapshot {
    mac: [u8; 6],
    queues: [QueueSnapshot; 2],
}

pub(crate) struct Net {
    socket_path: PathBuf,
    mac: [u8; 6],
    active: Option<Active>,
    failed: bool,
}

impl Net {
    pub(crate) fn new(socket_path: PathBuf, mac: [u8; 6]) -> Self {
        Self {
            socket_path,
            mac,
            active: None,
            failed: false,
        }
    }

    fn queues_valid(ctx: &ActivationContext) -> bool {
        ctx.queues.len() == 2
            && (0..2).all(|index| {
                ctx.queues.is_ready(index) && ctx.queues.max_size(index) == Some(QUEUE_SIZE)
            })
    }

    /// Connects to gvproxy and takes the queues. `prefetch` collects the RX
    /// buffers the driver already posted, as the first readiness event would.
    fn attach(&mut self, ctx: ActivationContext, prefetch: bool) -> Result<(), DeviceError> {
        self.failed = true;
        let stream: UnixStream = mio::net::UnixStream::connect(&self.socket_path)
            .map_err(|e| fault("connect gvproxy", e))?
            .into();
        let connecting = stream.peer_addr().is_err();
        let source_id = register(&stream, &ctx)?;
        let mut active = Active {
            ctx,
            stream,
            source_id,
            connecting,
            pending: [VecDeque::new(), VecDeque::new()],
            tx: None,
            rx: RxBuffer::default(),
        };
        if prefetch && !connecting {
            active.collect(RX)?;
        }
        self.active = Some(active);
        self.failed = false;
        Ok(())
    }
}

impl VirtioDevice for Net {
    fn spec(&self) -> &DeviceSpec {
        &SPEC
    }

    fn set_features(&mut self, negotiated: u64) -> Result<(), FeatureError> {
        let unsupported = negotiated & !FEATURES;
        if unsupported != 0 {
            return Err(FeatureError { unsupported });
        }
        Ok(())
    }

    fn read_config(&mut self, offset: u64, data: &mut [u8]) -> Result<(), DeviceError> {
        // The MMIO transport validates the whole configuration access.
        data.copy_from_slice(&self.mac[offset as usize..offset as usize + data.len()]);
        Ok(())
    }

    fn write_config(&mut self, _: u64, _: &[u8]) -> Result<(), DeviceError> {
        Ok(())
    }

    fn activate(&mut self, ctx: ActivationContext) -> Result<(), DeviceError> {
        if self.failed || self.active.is_some() || !Self::queues_valid(&ctx) {
            return Err(fault("activate", "invalid state or RX/TX queues"));
        }
        self.attach(ctx, false)
    }

    fn reset(&mut self) -> Result<(), DeviceError> {
        self.active = None;
        self.failed = false;
        Ok(())
    }

    /// Pushes a TX frame the peer refused while the device ran: it may have
    /// drained since. A frame that still cannot finish stays in flight, and
    /// `save_state` refuses it. A device without a stream, failed or never
    /// activated, has nothing to push; `save_state` refuses a failed device.
    fn quiesce(&mut self) -> Result<(), DeviceError> {
        let result = match self.active.as_mut() {
            Some(active) if !active.connecting => active.transmit(),
            _ => Ok(()),
        };
        if let Err(error) = result {
            self.failed = true;
            self.active = None;
            return Err(error);
        }
        Ok(())
    }

    /// Saves the queue cursors with the prefetched RX chains recorded as never
    /// taken, and the MAC. RX chains are only taken as deferred and completed
    /// in take order, so the pending heads are the consumed tail. A TX frame
    /// still in flight is host I/O, so it refuses the save; a partially read
    /// frame stays with the source.
    fn save_state(&self) -> Result<DeviceSnapshot, SnapshotError> {
        if self.failed {
            return Err(SnapshotError::InvalidState("net device failed"));
        }
        let Some(active) = self.active.as_ref() else {
            return Err(SnapshotError::InvalidState("net device is not active"));
        };
        if active.tx.is_some() || !active.pending[TX].is_empty() {
            return Err(SnapshotError::InvalidState("net TX frame is in flight"));
        }
        let heads: Vec<u16> = active.pending[RX].iter().map(|chain| chain.head).collect();
        let states = active.ctx.queues.save_rewound(RX, &heads)?;
        let Ok(states): Result<[QueueState; 2], _> = states.try_into() else {
            return Err(SnapshotError::InvalidState("net queue count mismatch"));
        };
        let snap = NetSnapshot {
            mac: self.mac,
            queues: states.map(QueueSnapshot::from),
        };
        let payload = postcard::to_allocvec(&snap)
            .map_err(|_| SnapshotError::InvalidState("encoding net snapshot failed"))?;
        Ok(DeviceSnapshot {
            format: SNAPSHOT_FORMAT,
            version: SNAPSHOT_VERSION,
            payload,
        })
    }

    /// Reconnects to the configured gvproxy path over the restored rings and
    /// re-prefetches the RX chains the source had taken.
    fn restore_state(
        &mut self,
        state: DeviceSnapshot,
        ctx: RestoreContext,
    ) -> Result<(), DeviceError> {
        if self.failed || self.active.is_some() {
            return Err(DeviceError::NeedsReset("net device is already active"));
        }
        // Like a failed activation, any refusal leaves the device unusable
        // until reset; `attach` clears the flag once the device is connected.
        self.failed = true;
        if state.format != SNAPSHOT_FORMAT {
            return Err(DeviceError::NeedsReset("invalid net snapshot format"));
        }
        if state.version != SNAPSHOT_VERSION {
            return Err(DeviceError::NeedsReset("unsupported net snapshot version"));
        }
        if state.payload.len() > MAX_SNAPSHOT_PAYLOAD_LEN {
            return Err(DeviceError::NeedsReset("oversized net snapshot payload"));
        }
        let (snap, trailing) = postcard::take_from_bytes::<NetSnapshot>(&state.payload)
            .map_err(|_| DeviceError::NeedsReset("invalid net snapshot payload"))?;
        if !trailing.is_empty() {
            return Err(DeviceError::NeedsReset("trailing bytes in net snapshot"));
        }
        if snap.mac != self.mac {
            return Err(DeviceError::NeedsReset("net snapshot MAC mismatch"));
        }
        let states = snap.queues.map(QueueState::from);
        let queues = VirtQueues::restore(
            &states,
            SPEC.queue_max,
            ctx.event_idx,
            ctx.indirect,
            ctx.memory.clone(),
        )
        .map_err(|err| match err {
            SnapshotError::Memory => DeviceError::NeedsReset("net queue memory"),
            SnapshotError::InvalidState(reason) => DeviceError::NeedsReset(reason),
            SnapshotError::Device(device_err) => device_err,
            SnapshotError::Unsupported | SnapshotError::DeferredChains { .. } => {
                DeviceError::NeedsReset("net queue restore")
            }
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            SnapshotError::Refused(_) => DeviceError::NeedsReset("net queue restore"),
        })?;
        let ctx = ctx.into_activation(queues);
        if !Self::queues_valid(&ctx) {
            return Err(DeviceError::NeedsReset(
                "net snapshot RX/TX queue is not ready",
            ));
        }
        self.attach(ctx, true)
    }

    fn on_event(&mut self, event: DeviceEvent) -> Result<(), DeviceError> {
        if self.failed {
            return Err(DeviceError::NeedsReset("net"));
        }
        let Some(active) = self.active.as_mut() else {
            return Ok(());
        };
        if event != DeviceEvent::BackendReady(active.source_id)
            && !matches!(event, DeviceEvent::QueueKick(0 | 1))
        {
            return Ok(());
        }
        let result = active.process(event);
        if result.is_err() {
            self.failed = true;
            self.active = None;
        }
        result
    }
}

// Fixed read/write interests use Unix edge-triggered readiness for backpressure.
struct SocketSource(mio::net::UnixStream);
impl EventSource for SocketSource {
    fn as_source(&mut self) -> &mut dyn Source {
        self
    }
}

impl Source for SocketSource {
    fn register(&mut self, registry: &Registry, token: Token, _: Interest) -> io::Result<()> {
        self.0
            .register(registry, token, Interest::READABLE | Interest::WRITABLE)
    }

    fn reregister(&mut self, registry: &Registry, token: Token, _: Interest) -> io::Result<()> {
        self.0
            .reregister(registry, token, Interest::READABLE | Interest::WRITABLE)
    }

    fn deregister(&mut self, registry: &Registry) -> io::Result<()> {
        self.0.deregister(registry)
    }
}

struct Chain {
    head: u16,
    descriptors: Vec<Descriptor>,
}

struct TxBuffer {
    head: u16,
    bytes: Vec<u8>,
    written: usize,
}

struct RxBuffer {
    bytes: Vec<u8>,
    read: usize,
}

impl Default for RxBuffer {
    fn default() -> Self {
        Self {
            bytes: vec![0; 4],
            read: 0,
        }
    }
}

impl RxBuffer {
    fn complete(&self) -> bool {
        self.bytes.len() > 4 && self.read == self.bytes.len()
    }
}

struct Active {
    ctx: ActivationContext,
    stream: UnixStream,
    source_id: SourceId,
    connecting: bool,
    pending: [VecDeque<Chain>; 2],
    tx: Option<TxBuffer>,
    rx: RxBuffer,
}

impl Drop for Active {
    fn drop(&mut self) {
        self.ctx.events.deregister(self.source_id);
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

impl Active {
    fn process(&mut self, event: DeviceEvent) -> Result<(), DeviceError> {
        if matches!(event, DeviceEvent::BackendReady(_)) {
            if let Some(error) = self
                .stream
                .take_error()
                .map_err(|e| fault("gvproxy status", e))?
            {
                return Err(fault("gvproxy readiness", error));
            }
            self.stream
                .peer_addr()
                .map_err(|e| fault("complete gvproxy connect", e))?;
            self.connecting = false;
        }
        if self.connecting {
            return Ok(());
        }
        // Backend readiness and either queue kick can unblock both directions.
        self.collect(TX)?;
        self.collect(RX)?;
        self.transmit()?;
        self.receive()
    }

    fn collect(&mut self, index: usize) -> Result<(), DeviceError> {
        let pending = &mut self.pending[index];
        let in_flight = usize::from(index == TX && self.tx.is_some());
        self.ctx.queues.drain(index, |chain| {
            if pending.len() + in_flight >= usize::from(QUEUE_SIZE) {
                return Err(fault("collect queue", "too many outstanding chains"));
            }
            let head = chain.head_index();
            let descriptors: Vec<_> = chain.clone().collect();
            let access = if index == RX {
                Permissions::Write
            } else {
                Permissions::Read
            };
            if descriptors.is_empty()
                || descriptors.iter().any(|d| {
                    d.flags() & !3 != 0
                        || d.is_write_only() != (index == RX)
                        || !chain
                            .memory()
                            .check_range(d.addr(), d.len() as usize, access)
                })
            {
                return Err(fault("validate chain", "invalid descriptor or guest range"));
            }
            pending.push_back(Chain { head, descriptors });
            Ok(Completion::Deferred)
        })?;
        Ok(())
    }

    fn transmit(&mut self) -> Result<(), DeviceError> {
        self.transmit_with(UnixStream::write)
    }

    fn transmit_with(
        &mut self,
        mut write: impl FnMut(&mut UnixStream, &[u8]) -> io::Result<usize>,
    ) -> Result<(), DeviceError> {
        for _ in 0..IO_BUDGET {
            if self.tx.is_none() {
                let Some(chain) = self.pending[TX].pop_front() else {
                    return Ok(());
                };
                let len: usize = chain.descriptors.iter().map(|d| d.len() as usize).sum();
                if !(HEADER_LEN + 14..=HEADER_LEN + MAX_FRAME_LEN).contains(&len) {
                    return Err(fault("TX packet", "invalid length"));
                }
                let mut bytes = vec![0; len];
                let mut offset = 0;
                for d in chain.descriptors {
                    let end = offset + d.len() as usize;
                    self.ctx
                        .memory
                        .memory()
                        .read_slice(&mut bytes[offset..end], d.addr())
                        .map_err(|e| fault("read TX buffer", e))?;
                    offset = end;
                }
                // Ignore unknown flags and unused TX num_buffers, including Linux's nonzero values.
                if bytes[0] & 7 != 0 || bytes[1] != 0 {
                    return Err(fault("TX header", "unnegotiated offload"));
                }
                // Replace the header tail with QEMU length; skip the preceding eight bytes.
                bytes[HEADER_LEN - 4..HEADER_LEN]
                    .copy_from_slice(&((len - HEADER_LEN) as u32).to_be_bytes());
                self.tx = Some(TxBuffer {
                    head: chain.head,
                    bytes,
                    written: HEADER_LEN - 4,
                });
            }
            let tx = self.tx.as_mut().unwrap();
            if !advance(
                write(&mut self.stream, &tx.bytes[tx.written..]),
                &mut tx.written,
            )? {
                return Ok(());
            }
            if tx.written == tx.bytes.len() {
                if self.ctx.queues.complete(TX, tx.head, 0)? {
                    self.ctx.interrupt.raise();
                }
                self.tx = None;
            }
        }
        if self.tx.is_some() || !self.pending[TX].is_empty() {
            self.rearm()?;
        }
        Ok(())
    }

    fn receive(&mut self) -> Result<(), DeviceError> {
        for _ in 0..IO_BUDGET {
            if !self.rx.complete() {
                if !advance(
                    self.stream.read(&mut self.rx.bytes[self.rx.read..]),
                    &mut self.rx.read,
                )? {
                    return Ok(());
                }
                if self.rx.bytes.len() == 4 && self.rx.read == 4 {
                    let len = u32::from_be_bytes(self.rx.bytes[..].try_into().unwrap()) as usize;
                    if !(14..=MAX_FRAME_LEN).contains(&len) {
                        return Err(fault("RX prefix", "invalid frame length"));
                    }
                    self.rx.bytes.resize(HEADER_LEN + len, 0);
                    self.rx.bytes[..HEADER_LEN].fill(0);
                    self.rx.bytes[10] = 1; // num_buffers, little endian.
                    self.rx.read = HEADER_LEN;
                }
            }
            if self.rx.complete() {
                let Some(chain) = self.pending[RX].pop_front() else {
                    return Ok(());
                };
                let capacity: usize = chain.descriptors.iter().map(|d| d.len() as usize).sum();
                let mut written = 0;
                if capacity >= self.rx.bytes.len() {
                    for d in chain.descriptors {
                        let end = (written + d.len() as usize).min(self.rx.bytes.len());
                        if end > written {
                            self.ctx
                                .memory
                                .memory()
                                .write_slice(&self.rx.bytes[written..end], d.addr())
                                .map_err(|e| fault("write RX buffer", e))?;
                        }
                        written = end;
                    }
                }
                if self.ctx.queues.complete(RX, chain.head, written as u32)? {
                    self.ctx.interrupt.raise();
                }
                self.rx = RxBuffer::default();
            }
        }
        self.rearm()
    }

    // Re-register before dropping the old source to recheck socket readiness.
    // RX completes buffered packets before yielding; remaining work needs I/O.
    fn rearm(&mut self) -> Result<(), DeviceError> {
        let id = register(&self.stream, &self.ctx)?;
        self.ctx.events.deregister(self.source_id);
        self.source_id = id;
        Ok(())
    }
}

fn register(stream: &UnixStream, ctx: &ActivationContext) -> Result<SourceId, DeviceError> {
    let source = SocketSource(mio::net::UnixStream::from_std(
        stream.try_clone().map_err(|e| fault("clone gvproxy", e))?,
    ));
    ctx.events
        .register(Box::new(source))
        .map_err(|e| fault("register gvproxy", e))
}

fn advance(result: io::Result<usize>, offset: &mut usize) -> Result<bool, DeviceError> {
    match result {
        Ok(0) => Err(fault("gvproxy I/O", "EOF or zero-byte write")),
        Ok(n) => {
            *offset += n;
            Ok(true)
        }
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(false),
        Err(e) if e.kind() == io::ErrorKind::Interrupted => Ok(true),
        Err(e) => Err(fault("gvproxy I/O", e)),
    }
}

fn fault(operation: &'static str, reason: impl std::fmt::Display) -> DeviceError {
    tracing::warn!(device = "net", operation, %reason, "virtio-net requires reset");
    DeviceError::NeedsReset(operation)
}

#[cfg(test)]
#[path = "../../tests/net/mod.rs"]
pub(crate) mod tests;
