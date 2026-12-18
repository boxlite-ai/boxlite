// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! The virtio block device: the [`VirtioDevice`] contract over one request
//! queue and a [`DiskBackend`].

use std::io;

use serde::{Deserialize, Serialize};

use super::{
    DEVICE_ID, QUEUE_MAXIMUM, SECTOR_SIZE, VIRTIO_BLK_F_DISCARD, VIRTIO_BLK_F_FLUSH,
    VIRTIO_BLK_F_RO, VIRTIO_BLK_F_SEG_MAX, VIRTIO_BLK_S_IOERR, VIRTIO_BLK_S_OK,
    backend::{CompletedRequest, DiskBackend, DiskInfo, RequestKind, SubmitOutcome},
    config::BlkConfig,
    control::{BlockControlRequest, Controls},
    inflight::Inflight,
    request::{self, Decoded, WriteTargets},
};
use crate::{
    memory::GuestMemoryMmap,
    virtio::{
        ActivationContext, DeviceError, DeviceEvent, DeviceSnapshot, DeviceSpec, FeatureError,
        RestoreContext, SnapshotError, SnapshotSupport, SourceId, VirtioDevice,
        VirtioDeviceSnapshot,
        mmio::VIRTIO_F_VERSION_1,
        queue::{Completion, QueueSnapshot, VIRTIO_F_INDIRECT_DESC},
    },
};

const SNAPSHOT_FORMAT: u32 = u32::from_le_bytes(*b"VBLK");
const SNAPSHOT_VERSION: u32 = 1;
const MAX_SNAPSHOT_PAYLOAD_LEN: usize = 512;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct BlkSnapshot {
    block_id: String,
    negotiated_features: u64,
    capacity_sectors: u64,
    read_only: bool,
    discard_sector_alignment: u32,
}

/// A virtio block device.
pub(crate) struct VirtioBlk {
    spec: DeviceSpec,
    block_id: String,
    negotiated: u64,
    config: BlkConfig,
    disk_info: DiskInfo,
    backend: Box<dyn DiskBackend>,
    controls: Controls,
    active: Option<ActiveState>,
}

/// What the device holds between DRIVER_OK and the next reset.
struct ActiveState {
    ctx: ActivationContext,
    /// The backend's registered source, when it has one.
    source: Option<SourceId>,
    /// The registered doorbell of [`Controls`].
    control: SourceId,
    inflight: Inflight,
    /// Scratch for `completions`, kept so no event allocates.
    completed: Vec<CompletedRequest>,
}

impl VirtioBlk {
    /// Builds the device over an open backend; `block_id` binds the slot's
    /// snapshot identity, and `controls` brings its grow requests.
    ///
    /// A synchronous backend runs every request inside `on_event`, so one
    /// kick does at most the queue size times `MAX_REQUEST_BYTES` of I/O on
    /// the shared worker thread before another device runs.
    pub(crate) fn new(block_id: String, backend: Box<dyn DiskBackend>, controls: Controls) -> Self {
        let disk_info = backend.disk_info();
        let mut features = VIRTIO_F_VERSION_1 | VIRTIO_BLK_F_SEG_MAX | VIRTIO_F_INDIRECT_DESC;
        if disk_info.read_only {
            features |= VIRTIO_BLK_F_RO;
        } else {
            features |= VIRTIO_BLK_F_FLUSH | VIRTIO_BLK_F_DISCARD;
        }
        Self {
            spec: DeviceSpec {
                device_id: DEVICE_ID,
                name: "block",
                features,
                config_len: super::config::CONFIG_LEN,
                queue_max: QUEUE_MAXIMUM,
                snapshot: SnapshotSupport::Stopped,
            },
            block_id,
            negotiated: 0,
            config: BlkConfig::new(&disk_info),
            disk_info,
            backend,
            controls,
            active: None,
        }
    }

    /// Validates readiness, registers backend and control sources, and stores
    /// the active state. Rolls back any registered backend source on failure.
    fn attach_active(&mut self, ctx: ActivationContext) -> Result<(), DeviceError> {
        if self.active.is_some() {
            return Err(DeviceError::NeedsReset("block device is already active"));
        }
        if !ctx.queues.is_ready(0) {
            return Err(DeviceError::NeedsReset("block queue is not ready"));
        }
        let source = match self.backend.event_source() {
            Some(source) => Some(ctx.events.register(source).map_err(|error| {
                tracing::warn!(%error, "the block backend source was not registered");
                DeviceError::NeedsReset("block backend source")
            })?),
            None => None,
        };
        let control = self
            .controls
            .event_source()
            .and_then(|bell| ctx.events.register(bell).map_err(io::Error::other));
        let control = match control {
            Ok(id) => id,
            Err(error) => {
                tracing::warn!(%error, "the block control source was not registered");
                if let Some(id) = source {
                    ctx.events.deregister(id);
                }
                return Err(DeviceError::NeedsReset("block control source"));
            }
        };
        self.active = Some(ActiveState {
            ctx,
            source,
            control,
            inflight: Inflight::default(),
            completed: Vec::new(),
        });
        Ok(())
    }

    /// Applies queued device control requests on the worker thread.
    fn apply_controls(&mut self) {
        for request in self.controls.take() {
            match request {
                BlockControlRequest::Resize { bytes, reply } => {
                    let result = self.grow(bytes);
                    // A caller may have timed out; the admitted operation still completes.
                    let _ = reply.try_send(result);
                }
                BlockControlRequest::Attach { payload, reply } => {
                    let Some((backend, lease)) =
                        payload.lock().unwrap_or_else(|e| e.into_inner()).take()
                    else {
                        continue;
                    };
                    let result = self.attach(backend);
                    if result.is_ok() {
                        lease.commit_bound();
                    } else {
                        // Release the slot before replying so an immediate
                        // retry never observes a transient WouldBlock.
                        drop(lease);
                    }
                    let _ = reply.try_send(result);
                }
            }
        }
    }

    /// Attaches a real synchronous backend to an unbound deferred disk,
    /// updates configuration space, and raises a configuration interrupt.
    fn attach(&mut self, backend: Box<dyn DiskBackend>) -> io::Result<u64> {
        if !self.backend.is_unbound() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "the disk backend is already bound",
            ));
        }
        if self
            .active
            .as_ref()
            .is_some_and(|active| !active.inflight.is_empty())
        {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "cannot attach a disk while requests are in flight",
            ));
        }
        self.disk_info = self.backend.attach(backend)?;
        self.config = BlkConfig::new(&self.disk_info);
        if let Some(active) = &self.active {
            active.ctx.interrupt.raise_config();
        }
        Ok(self.disk_info.capacity_sectors * SECTOR_SIZE)
    }

    /// Actual growth updates configuration space before raising the config
    /// interrupt and advancing its generation. The current size is a no-op.
    fn grow(&mut self, bytes: u64) -> io::Result<u64> {
        if self.backend.is_unbound() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot resize an unbound deferred disk",
            ));
        }
        let current = self.disk_info.capacity_sectors * SECTOR_SIZE;
        if self.disk_info.read_only {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the disk is read-only",
            ));
        }
        if !bytes.is_multiple_of(SECTOR_SIZE) || bytes < current {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("a disk of {current} bytes grows only to a larger multiple of 512"),
            ));
        }
        if bytes == current {
            return Ok(current);
        }
        self.disk_info = self.backend.resize_grow(bytes)?;
        self.config = BlkConfig::new(&self.disk_info);
        if let Some(active) = &self.active {
            active.ctx.interrupt.raise_config();
        }
        Ok(self.disk_info.capacity_sectors * SECTOR_SIZE)
    }

    /// Drains the request queue: every chain is parsed and submitted, and a
    /// chain the backend keeps is deferred until its completion arrives.
    fn process_queue(&mut self) -> Result<(), DeviceError> {
        let (negotiated, disk_info) = (self.negotiated, self.disk_info);
        let unbound = self.backend.is_unbound();
        let backend = &mut *self.backend;
        let active = self
            .active
            .as_mut()
            .ok_or(DeviceError::NeedsReset("block device is not active"))?;
        let ActiveState { ctx, inflight, .. } = active;
        let snapshot = vm_memory::GuestAddressSpace::memory(&ctx.memory);
        let memory: &GuestMemoryMmap = &snapshot;
        let notify = ctx.queues.drain(0, |chain| {
            let head = chain.head_index();
            match request::parse(chain, memory, &disk_info, negotiated)? {
                Decoded::Reject { status, targets } => {
                    let status = if unbound { VIRTIO_BLK_S_IOERR } else { status };
                    targets.finish(memory, status, None).map(Completion::Used)
                }
                Decoded::Submit { request, targets } => {
                    let token = inflight.next_token();
                    match backend.submit(token, request) {
                        SubmitOutcome::Done(completed) => {
                            complete_request(memory, &targets, completed).map(Completion::Used)
                        }
                        SubmitOutcome::Pending => {
                            inflight.insert(token, head, targets);
                            Ok(Completion::Deferred)
                        }
                    }
                }
            }
        })?;
        if notify {
            ctx.interrupt.raise();
        }
        Ok(())
    }

    /// Completes every deferred chain the backend finished.
    fn backend_ready(&mut self, id: SourceId) -> Result<(), DeviceError> {
        let backend = &mut *self.backend;
        let active = self
            .active
            .as_mut()
            .ok_or(DeviceError::NeedsReset("block device is not active"))?;
        if active.source != Some(id) {
            return Ok(());
        }
        let ActiveState {
            ctx,
            inflight,
            completed,
            ..
        } = active;
        let snapshot = vm_memory::GuestAddressSpace::memory(&ctx.memory);
        let memory: &GuestMemoryMmap = &snapshot;
        let mut notify = false;
        loop {
            backend.completions(completed);
            if completed.is_empty() {
                break;
            }
            for done in completed.drain(..) {
                let (head, targets) = inflight
                    .remove(done.token)
                    .ok_or(DeviceError::NeedsReset("block completion token"))?;
                let used = complete_request(memory, &targets, done)?;
                notify |= ctx.queues.complete(0, head, used)?;
            }
        }
        if notify {
            ctx.interrupt.raise();
        }
        Ok(())
    }
}

/// Writes a finished request's results to its targets and returns the used
/// length: the data and status of a successful read, else the status alone.
fn complete_request(
    memory: &GuestMemoryMmap,
    targets: &WriteTargets,
    completed: CompletedRequest,
) -> Result<u32, DeviceError> {
    let data = match (&completed.request.kind, completed.status) {
        (RequestKind::In { buf, .. }, VIRTIO_BLK_S_OK) => Some(buf.as_slice()),
        _ => None,
    };
    targets.finish(memory, completed.status, data)
}

impl VirtioDevice for VirtioBlk {
    fn spec(&self) -> &DeviceSpec {
        &self.spec
    }

    fn set_features(&mut self, negotiated: u64) -> Result<(), FeatureError> {
        let unsupported = negotiated & !self.spec.features;
        if unsupported != 0 {
            return Err(FeatureError { unsupported });
        }
        self.negotiated = negotiated;
        Ok(())
    }

    fn read_config(&mut self, offset: u64, data: &mut [u8]) -> Result<(), DeviceError> {
        self.config.read(offset, data);
        Ok(())
    }

    fn write_config(&mut self, _offset: u64, _data: &[u8]) -> Result<(), DeviceError> {
        Err(DeviceError::Unsupported("block configuration write"))
    }

    fn activate(&mut self, ctx: ActivationContext) -> Result<(), DeviceError> {
        self.attach_active(ctx)
    }

    fn reset(&mut self) -> Result<(), DeviceError> {
        self.negotiated = 0;
        if let Some(active) = self.active.take() {
            if let Some(id) = active.source {
                active.ctx.events.deregister(id);
            }
            active.ctx.events.deregister(active.control);
            // The worker is stopped, so no completion can arrive, and the
            // guest may reuse the memory a request in flight would write: a
            // backend that still holds one cannot continue. A bounded wait
            // comes with the first asynchronous engine.
            if !active.inflight.is_empty() {
                return Err(DeviceError::Fatal("block requests in flight at reset"));
            }
        }
        self.backend
            .flush()
            .map_err(|_| DeviceError::Fatal("block flush"))
    }

    fn on_event(&mut self, event: DeviceEvent) -> Result<(), DeviceError> {
        match event {
            DeviceEvent::QueueKick(0) => self.process_queue(),
            DeviceEvent::QueueKick(_) => Err(DeviceError::Unsupported("block queue index")),
            DeviceEvent::BackendReady(id)
                if self
                    .active
                    .as_ref()
                    .is_some_and(|active| active.control == id) =>
            {
                self.apply_controls();
                Ok(())
            }
            DeviceEvent::BackendReady(id) => self.backend_ready(id),
        }
    }

    fn quiesce(&mut self) -> Result<(), DeviceError> {
        if self
            .active
            .as_ref()
            .is_some_and(|active| !active.inflight.is_empty())
        {
            return Err(DeviceError::Fatal("block requests in flight at quiesce"));
        }
        self.backend
            .flush()
            .map_err(|_| DeviceError::Fatal("block flush"))
    }

    fn save_state(&self) -> Result<VirtioDeviceSnapshot, SnapshotError> {
        let Some(active) = self.active.as_ref() else {
            return Err(SnapshotError::InvalidState("block device is not active"));
        };
        let states = active.ctx.queues.save()?;
        if states.len() != 1 {
            return Err(SnapshotError::InvalidState("block queue count mismatch"));
        }
        let queues = states.into_iter().map(QueueSnapshot::from).collect();
        let snap = BlkSnapshot {
            block_id: self.block_id.clone(),
            negotiated_features: self.negotiated,
            capacity_sectors: self.disk_info.capacity_sectors,
            read_only: self.disk_info.read_only,
            discard_sector_alignment: self.disk_info.discard_sector_alignment,
        };
        let payload = postcard::to_allocvec(&snap)
            .map_err(|_| SnapshotError::InvalidState("encoding block snapshot failed"))?;
        if payload.len() > MAX_SNAPSHOT_PAYLOAD_LEN {
            return Err(SnapshotError::InvalidState(
                "block snapshot payload exceeds limit",
            ));
        }
        Ok(VirtioDeviceSnapshot {
            queues,
            device: DeviceSnapshot {
                format: SNAPSHOT_FORMAT,
                version: SNAPSHOT_VERSION,
                payload,
            },
        })
    }

    fn restore_state(
        &mut self,
        state: DeviceSnapshot,
        ctx: RestoreContext,
    ) -> Result<(), DeviceError> {
        if self.active.is_some() {
            return Err(DeviceError::NeedsReset("block device is already active"));
        }
        if state.format != SNAPSHOT_FORMAT {
            return Err(DeviceError::NeedsReset("invalid block snapshot format"));
        }
        if state.version != SNAPSHOT_VERSION {
            return Err(DeviceError::NeedsReset(
                "unsupported block snapshot version",
            ));
        }
        if state.payload.len() > MAX_SNAPSHOT_PAYLOAD_LEN {
            return Err(DeviceError::NeedsReset("oversized block snapshot payload"));
        }
        let (snap, trailing) = postcard::take_from_bytes::<BlkSnapshot>(&state.payload)
            .map_err(|_| DeviceError::NeedsReset("invalid block snapshot payload"))?;
        if !trailing.is_empty() {
            return Err(DeviceError::NeedsReset("trailing bytes in block snapshot"));
        }
        if snap.block_id.is_empty() || snap.block_id != self.block_id {
            return Err(DeviceError::NeedsReset("block snapshot id mismatch"));
        }
        if snap.negotiated_features != self.negotiated {
            return Err(DeviceError::NeedsReset("block snapshot feature mismatch"));
        }
        let Some(queue_state) = (ctx.queues.len() == 1)
            .then(|| ctx.queues.state(0))
            .flatten()
        else {
            return Err(DeviceError::NeedsReset("block queue count mismatch"));
        };
        if queue_state.event_idx_enabled {
            return Err(DeviceError::NeedsReset(
                "block snapshot event_idx unsupported",
            ));
        }
        if ctx.queues.indirect() != (snap.negotiated_features & VIRTIO_F_INDIRECT_DESC != 0) {
            return Err(DeviceError::NeedsReset(
                "block snapshot indirect feature mismatch",
            ));
        }
        if snap.read_only != self.disk_info.read_only {
            return Err(DeviceError::NeedsReset("block snapshot read-only mismatch"));
        }
        if snap.capacity_sectors != self.disk_info.capacity_sectors {
            return Err(DeviceError::NeedsReset("block snapshot capacity mismatch"));
        }
        if snap.discard_sector_alignment != self.disk_info.discard_sector_alignment {
            return Err(DeviceError::NeedsReset(
                "block snapshot discard alignment mismatch",
            ));
        }
        if queue_state.next_avail != queue_state.next_used {
            return Err(DeviceError::NeedsReset(
                "block snapshot queue indices diverge",
            ));
        }
        self.attach_active(ctx.into_activation())
    }
}
