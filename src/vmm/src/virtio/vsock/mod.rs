// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! Stream-only virtio-vsock with explicit, nonblocking Unix socket mappings.

mod backend;
mod buffer;
mod connection;
mod packet;
mod source;

use super::queue::{Completion, QueueSnapshot, VirtQueues};
use crate::virtio::{
    ActivationContext, DeviceError, DeviceEvent, DeviceSnapshot, DeviceSpec, FeatureError,
    RestoreContext, SnapshotError, SnapshotSupport, VirtioDevice,
};
use backend::{Backend, FIRST_HOST_PORT, MAX_CONNECTIONS, MAX_PENDING, Mappings, ResetKey};
use buffer::Buffer;
use packet::{HEADER_LEN, HOST_CID, Header, Packet, RECEIVE, REQUEST, RST, SEND, SHUTDOWN};
use serde::{Deserialize, Serialize};
use source::Reschedule;
use std::{
    collections::{HashSet, VecDeque},
    io::{self, Read},
    os::unix::{fs::MetadataExt, net::UnixListener},
    path::PathBuf,
    sync::Arc,
};
use virtio_queue::{Queue, QueueOwnedT, QueueState, Reader};

const RX: usize = 0;
const TX: usize = 1;
const IO_BUDGET: usize = 256;
const SNAPSHOT_FORMAT: u32 = u32::from_le_bytes(*b"VSKT");
const SNAPSHOT_VERSION: u32 = 1;
/// The MMIO snapshot envelope: three queue snapshots and the identity backlog
/// must fit it under the transport metadata.
const MAX_SNAPSHOT_PAYLOAD_LEN: usize = 4096;
/// A snapshot holds one identity per live flow or queued packet. A backlog
/// never adds to either, because the backend stays idle until it drains.
const MAX_RESETS: usize = MAX_CONNECTIONS + MAX_PENDING;

const SPEC: DeviceSpec = DeviceSpec {
    device_id: 19,
    name: "vsock",
    features: 0,
    config_len: 8,
    queue_max: &[256, 256, 256],
    snapshot: SnapshotSupport::Stopped,
};

/// Path ownership stays with the caller. The guest can reach only these mappings.
pub(crate) enum PortMapping {
    /// Host clients connect directly; accepted bytes become guest stream data.
    Listen { port: u32, listener: UnixListener },
    /// Guest connections to host `port` connect to the supplied Unix path.
    Connect { port: u32, path: PathBuf },
}

pub(crate) struct Vsock {
    cid: u64,
    mappings: Arc<Mappings>,
    features_set: bool,
    active: Option<Active>,
    paths: Vec<BoundPath>,
}

struct Active {
    reschedule: Reschedule,
    backend: Backend,
    ctx: ActivationContext,
    // Intake captures packets/descriptor metadata before any completion lets
    // the driver reuse a head. Each deque is bounded by its queue maximum.
    tx: VecDeque<(u16, Packet)>,
    rx: VecDeque<Buffer>,
    /// Flows a restored backend must reset before it accepts new work.
    resets: VecDeque<ResetKey>,
}

/// The queue cursors and flow identities of one activated device. Host sockets
/// are never saved: a restored backend starts empty and resets every flow in
/// `resets` before it accepts new work.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct VsockSnapshot {
    cid: u64,
    /// The host port the next accepted host connection allocates.
    ports_start: u32,
    queues: [QueueSnapshot; 3],
    /// Deduplicated identities: live flows, queued RSTs and the reset backlog.
    resets: Vec<ResetKey>,
}

// Only remove the socket we bound, not a replacement at the same pathname.
struct BoundPath {
    path: PathBuf,
    device: u64,
    inode: u64,
}
impl Drop for BoundPath {
    fn drop(&mut self) {
        if std::fs::symlink_metadata(&self.path)
            .is_ok_and(|metadata| metadata.dev() == self.device && metadata.ino() == self.inode)
        {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

impl Vsock {
    pub(crate) fn bind(config: &crate::config::VsockConfig) -> io::Result<Self> {
        let mut paths = Vec::new();
        let mut mappings = Vec::new();
        for (port, path) in &config.listen {
            let listener = UnixListener::bind(path)?;
            let metadata = std::fs::symlink_metadata(path)?;
            paths.push(BoundPath {
                path: path.clone(),
                device: metadata.dev(),
                inode: metadata.ino(),
            });
            mappings.push(PortMapping::Listen {
                port: *port,
                listener,
            });
        }
        mappings.extend(
            config
                .connect
                .iter()
                .map(|(port, path)| PortMapping::Connect {
                    port: *port,
                    path: path.clone(),
                }),
        );
        let mut device = Self::new(config.cid, mappings)?;
        device.paths = paths;
        Ok(device)
    }

    pub(crate) fn new(cid: u64, ports: Vec<PortMapping>) -> io::Result<Self> {
        if !(3..u32::MAX as u64).contains(&cid) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "vsock guest CID must be in 3..0xffffffff",
            ));
        }
        let mut seen = HashSet::new();
        let mut mappings = Mappings::default();
        for mapping in ports {
            let port = match &mapping {
                PortMapping::Listen { port, .. } | PortMapping::Connect { port, .. } => *port,
            };
            if port == u32::MAX || !seen.insert(port) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "reserved or duplicate vsock port mapping",
                ));
            }
            match mapping {
                PortMapping::Listen { port, listener } => {
                    listener.set_nonblocking(true)?;
                    mappings.listeners.push((port, listener));
                }
                PortMapping::Connect { port, path } => {
                    // Validate pathname encoding/length before a guest can request a connect.
                    std::os::unix::net::SocketAddr::from_pathname(&path)?;
                    if path.as_os_str().is_empty() {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "empty vsock Unix path",
                        ));
                    }
                    mappings.connects.insert(port, path);
                }
            }
        }
        Ok(Self {
            cid,
            mappings: Arc::new(mappings),
            features_set: false,
            active: None,
            paths: Vec::new(),
        })
    }

    /// Arms `backend` on the generation in `ctx`. The prepared worker retains
    /// readiness until start, so the first pass also reaches buffers published
    /// without a kick.
    fn attach(
        &mut self,
        backend: Backend,
        ctx: ActivationContext,
        resets: VecDeque<ResetKey>,
    ) -> Result<(), DeviceError> {
        let mut reschedule = Reschedule::new(ctx.events.clone())?;
        reschedule.schedule()?;
        self.active = Some(Active {
            reschedule,
            backend,
            ctx,
            tx: VecDeque::new(),
            rx: VecDeque::new(),
            resets,
        });
        Ok(())
    }
}

impl VirtioDevice for Vsock {
    fn spec(&self) -> &DeviceSpec {
        &SPEC
    }

    fn set_features(&mut self, negotiated: u64) -> Result<(), FeatureError> {
        let unsupported = negotiated;
        if unsupported != 0 {
            return Err(FeatureError { unsupported });
        }
        self.features_set = true;
        Ok(())
    }

    fn read_config(&mut self, offset: u64, data: &mut [u8]) -> Result<(), DeviceError> {
        let bytes = self.cid.to_le_bytes();
        data.fill(0);
        for (index, byte) in data.iter_mut().enumerate() {
            *byte = offset
                .checked_add(index as u64)
                .and_then(|n| usize::try_from(n).ok())
                .and_then(|n| bytes.get(n))
                .copied()
                .unwrap_or(0);
        }
        Ok(())
    }

    fn write_config(&mut self, _offset: u64, _data: &[u8]) -> Result<(), DeviceError> {
        Ok(())
    }

    fn activate(&mut self, ctx: ActivationContext) -> Result<(), DeviceError> {
        if self.active.is_some()
            || !self.features_set
            || ctx.queues.len() != 3
            || (0..3)
                .any(|index| !ctx.queues.is_ready(index) || ctx.queues.max_size(index) != Some(256))
        {
            return Err(DeviceError::NeedsReset("vsock activation"));
        }
        let backend = Backend::new(self.cid, self.mappings.clone(), ctx.events.clone())?;
        self.attach(backend, ctx, VecDeque::new())
    }

    fn reset(&mut self) -> Result<(), DeviceError> {
        self.active = None;
        self.features_set = false;
        Ok(())
    }

    /// Saves the queue cursors with the prefetched RX chains recorded as never
    /// taken, plus every flow a restored backend must reset. Guest TX packets
    /// waiting for host capacity refuse the save, as does unconsumed teardown
    /// or reuse of a port where a synthetic reset could hit a replacement.
    fn save_state(&self) -> Result<DeviceSnapshot, SnapshotError> {
        let Some(active) = self.active.as_ref() else {
            return Err(SnapshotError::InvalidState("vsock device is not active"));
        };
        if !active.tx.is_empty() {
            return Err(SnapshotError::InvalidState(
                "vsock guest TX packets are pending",
            ));
        }
        let mut resets: Vec<ResetKey> = active
            .backend
            .reset_keys()
            .chain(active.resets.iter().copied())
            .collect();
        resets.sort_unstable();
        resets.dedup();
        let heads: Vec<u16> = active.rx.iter().map(|buffer| buffer.head).collect();
        let states = active.ctx.queues.save_rewound(RX, &heads)?;
        let Ok(states): Result<[QueueState; 3], _> = states.try_into() else {
            return Err(SnapshotError::InvalidState("vsock queue count mismatch"));
        };
        active.check_snapshot_tx(states[TX], &resets)?;
        let snap = VsockSnapshot {
            cid: self.cid,
            ports_start: active.backend.ports_start(),
            queues: states.map(QueueSnapshot::from),
            resets,
        };
        let payload = postcard::to_allocvec(&snap)
            .map_err(|_| SnapshotError::InvalidState("encoding vsock snapshot failed"))?;
        Ok(DeviceSnapshot {
            format: SNAPSHOT_FORMAT,
            version: SNAPSHOT_VERSION,
            payload,
        })
    }

    /// Rebuilds an empty backend over the restored rings and queues a reset for
    /// every inherited flow. Like activation, the first pass reaches buffers
    /// published without a kick.
    fn restore_state(
        &mut self,
        state: DeviceSnapshot,
        ctx: RestoreContext,
    ) -> Result<(), DeviceError> {
        if self.active.is_some() {
            return Err(DeviceError::NeedsReset("vsock device is already active"));
        }
        if state.format != SNAPSHOT_FORMAT {
            return Err(DeviceError::NeedsReset("invalid vsock snapshot format"));
        }
        if state.version != SNAPSHOT_VERSION {
            return Err(DeviceError::NeedsReset(
                "unsupported vsock snapshot version",
            ));
        }
        if state.payload.len() > MAX_SNAPSHOT_PAYLOAD_LEN {
            return Err(DeviceError::NeedsReset("oversized vsock snapshot payload"));
        }
        if !self.features_set {
            return Err(DeviceError::NeedsReset(
                "vsock snapshot before feature negotiation",
            ));
        }
        let (snap, trailing) = postcard::take_from_bytes::<VsockSnapshot>(&state.payload)
            .map_err(|_| DeviceError::NeedsReset("invalid vsock snapshot payload"))?;
        if !trailing.is_empty() {
            return Err(DeviceError::NeedsReset("trailing bytes in vsock snapshot"));
        }
        if snap.cid != self.cid {
            return Err(DeviceError::NeedsReset("vsock snapshot CID mismatch"));
        }
        if !(FIRST_HOST_PORT..u32::MAX).contains(&snap.ports_start) {
            return Err(DeviceError::NeedsReset(
                "vsock snapshot host port cursor is out of range",
            ));
        }
        if snap.resets.len() > MAX_RESETS {
            return Err(DeviceError::NeedsReset(
                "vsock snapshot reset identities exceed the bound",
            ));
        }
        if snap.queues.iter().any(|queue| !queue.ready) {
            return Err(DeviceError::NeedsReset("vsock snapshot queue is not ready"));
        }
        if snap
            .queues
            .iter()
            .any(|queue| queue.next_avail != queue.next_used)
        {
            return Err(DeviceError::NeedsReset(
                "vsock snapshot queue indices diverge",
            ));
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
            SnapshotError::Memory => DeviceError::NeedsReset("vsock queue memory"),
            SnapshotError::InvalidState(reason) => DeviceError::NeedsReset(reason),
            SnapshotError::Device(device_err) => device_err,
            SnapshotError::Unsupported | SnapshotError::DeferredChains { .. } => {
                DeviceError::NeedsReset("vsock queue restore")
            }
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            SnapshotError::Refused(_) => DeviceError::NeedsReset("vsock queue restore"),
        })?;
        let mut backend = Backend::new(self.cid, self.mappings.clone(), ctx.events.clone())?;
        backend.set_ports_start(snap.ports_start);
        self.attach(backend, ctx.into_activation(queues), snap.resets.into())
    }

    fn on_event(&mut self, event: DeviceEvent) -> Result<(), DeviceError> {
        if matches!(event, DeviceEvent::QueueKick(index) if index > 2) {
            return Err(DeviceError::NeedsReset("vsock queue index"));
        }
        let Some(active) = &mut self.active else {
            return Ok(());
        };
        if !active.reschedule.acknowledge(event)? && matches!(event, DeviceEvent::BackendReady(_)) {
            active.backend.rescan();
        }
        active.process()
    }
}

impl Active {
    fn check_snapshot_tx(
        &self,
        state: QueueState,
        resets: &[ResetKey],
    ) -> Result<(), SnapshotError> {
        if resets.is_empty() {
            return Ok(());
        }

        // Inspect the published TX headers using a private cursor. The source
        // keeps its descriptors and can process them normally on resume.
        let bad_tx = SnapshotError::Device(bad_queue());
        let mut queue = Queue::try_from(state).map_err(|_| bad_tx.clone())?;
        let snapshot = vm_memory::GuestAddressSpace::memory(&self.ctx.memory);
        let memory: &crate::memory::GuestMemoryMmap = &snapshot;
        for chain in queue.iter(memory).map_err(|_| bad_tx.clone())? {
            let mut reader = Reader::new(memory, chain).map_err(|_| bad_tx.clone())?;
            let mut bytes = [0; HEADER_LEN];
            reader.read_exact(&mut bytes).map_err(|_| bad_tx.clone())?;
            let header = Header::decode(&bytes);
            if header.src_cid != self.backend.cid() || header.dst_cid != HOST_CID {
                continue;
            }
            let teardown = header.op == RST
                || (header.op == SHUTDOWN && header.flags & (RECEIVE | SEND) == (RECEIVE | SEND));
            // A connecting socket can receive RST through the guest's bound
            // port even if the new REQUEST names a different host port.
            if (teardown || header.op == REQUEST)
                && resets.iter().any(|key| {
                    key.guest == header.src_port
                        && key.socket_type == header.socket_type
                        && (header.op == REQUEST || key.host == header.dst_port)
                })
            {
                return Err(SnapshotError::InvalidState(
                    "vsock guest TX conflicts with a snapshot reset",
                ));
            }
        }
        Ok(())
    }

    fn process(&mut self) -> Result<(), DeviceError> {
        self.collect_rx()?;
        // A restored backend first resets every inherited flow. Guest TX waits
        // in its ring meanwhile, so a new REQUEST for an inherited flow reaches
        // the backend only after that flow's RST; without RX buffers the
        // backlog waits for the guest's next RX kick.
        if !self.resets.is_empty() {
            self.deliver_resets()?;
            if !self.resets.is_empty() {
                return Ok(());
            }
        }
        self.collect_tx()?;
        self.transmit()?;
        let mut again = self.backend.drive()?;
        // RX frees output capacity for TX and socket I/O on the next round.
        again |= self.receive()?;
        if again {
            self.reschedule.schedule()?;
        }
        Ok(())
    }

    // No heads complete during intake, so a refilling guest cannot turn this
    // pass into an unbounded drain.
    fn collect_rx(&mut self) -> Result<(), DeviceError> {
        let pending = &mut self.rx;
        let limit = self.ctx.queues.max_size(RX).unwrap() as usize;
        self.ctx.queues.drain(RX, |chain| {
            if pending.len() >= limit {
                return Err(bad_queue());
            }
            pending.push_back(Buffer::new(chain)?);
            Ok(Completion::Deferred)
        })?;
        Ok(())
    }

    fn collect_tx(&mut self) -> Result<(), DeviceError> {
        let pending = &mut self.tx;
        let snapshot = vm_memory::GuestAddressSpace::memory(&self.ctx.memory);
        let memory: &crate::memory::GuestMemoryMmap = &snapshot;
        let limit = self.ctx.queues.max_size(TX).unwrap() as usize;
        self.ctx.queues.drain(TX, |chain| {
            if pending.len() >= limit || chain.clone().any(|descriptor| descriptor.is_write_only())
            {
                return Err(bad_queue());
            }
            let head = chain.head_index();
            let mut reader = Reader::new(memory, chain).map_err(|_| bad_queue())?;
            let packet = Packet::read(&mut reader).map_err(|_| bad_queue())?;
            pending.push_back((head, packet));
            Ok(Completion::Deferred)
        })?;
        Ok(())
    }

    fn transmit(&mut self) -> Result<(), DeviceError> {
        for _ in 0..IO_BUDGET {
            let Some((_, packet)) = self.tx.front() else {
                break;
            };
            // RST emits no reply and can free queued output; preserve TX order.
            if packet.header.op != RST && !self.backend.can_receive() {
                break;
            }
            let (head, packet) = self.tx.pop_front().unwrap();
            self.backend.receive(packet)?;
            self.complete(TX, head, 0)?;
        }
        Ok(())
    }

    fn complete(&mut self, index: usize, head: u16, length: u32) -> Result<(), DeviceError> {
        if self.ctx.queues.complete(index, head, length)? {
            self.ctx.interrupt.raise();
        }
        Ok(())
    }

    /// Writes one RST per posted RX buffer. A key leaves the backlog only
    /// after its RST completed, so a re-export during delivery still carries it.
    fn deliver_resets(&mut self) -> Result<(), DeviceError> {
        while !self.rx.is_empty() && !self.resets.is_empty() {
            let buffer = self.rx.pop_front().unwrap();
            let key = self.resets.front().copied().unwrap();
            let header = Header {
                src_cid: HOST_CID,
                dst_cid: self.backend.cid(),
                src_port: key.host,
                dst_port: key.guest,
                socket_type: key.socket_type,
                op: RST,
                ..Header::default()
            };
            buffer.write(
                &vm_memory::GuestAddressSpace::memory(&self.ctx.memory),
                &header.encode(),
            )?;
            self.complete(RX, buffer.head, HEADER_LEN as u32)?;
            self.resets.pop_front();
        }
        Ok(())
    }

    fn receive(&mut self) -> Result<bool, DeviceError> {
        let mut delivered = false;
        for _ in 0..IO_BUDGET {
            if self.rx.is_empty() || self.backend.outgoing.is_empty() {
                break;
            }
            let buffer = self.rx.pop_front().unwrap();
            let packet = self.backend.outgoing.front_mut().unwrap();
            let capacity = buffer
                .capacity
                .checked_sub(HEADER_LEN)
                .ok_or_else(bad_queue)?;
            let count = packet.payload.len().min(capacity);
            if count == 0 && !packet.payload.is_empty() {
                self.complete(RX, buffer.head, 0)?;
                continue;
            }
            let mut header = packet.header.clone();
            header.len = count as u32;
            let mut bytes = header.encode().to_vec();
            bytes.extend_from_slice(&packet.payload[..count]);
            buffer.write(
                &vm_memory::GuestAddressSpace::memory(&self.ctx.memory),
                &bytes,
            )?;
            if count == packet.payload.len() {
                self.backend.outgoing.pop_front();
            } else {
                // Keep the tail ahead of subsequent data and shutdown packets.
                packet.payload.drain(..count);
                packet.header.len = packet.payload.len() as u32;
            }
            self.backend.delivered(&header);
            self.complete(RX, buffer.head, bytes.len() as u32)?;
            delivered = true;
        }
        Ok(delivered)
    }
}

fn bad_queue() -> DeviceError {
    DeviceError::NeedsReset("vsock descriptor queue")
}

#[cfg(test)]
#[path = "../../../tests/vsock/layers.rs"]
mod tests;

#[cfg(test)]
#[path = "../../../tests/vsock/mod.rs"]
pub(crate) mod device_tests;

#[cfg(test)]
#[path = "../../../tests/vsock/binding.rs"]
mod binding_tests;
