// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! Reporting-only balloon: the guest retains its capacity while the host
//! returns backing for isolated free pages. The configured [`ReclaimPolicy`]
//! chooses immediate discard or pressure-driven reclaim. No inflate/deflate
//! target is ever requested.

use std::io;

use serde::{Deserialize, Serialize};
use virtio_queue::{DescriptorChain, QueueState};
use vm_memory::GuestAddress;

use crate::memory::{GuestMemoryMmap, ReclaimPolicy, ReclaimRange, host_page_size};
use crate::virtio::{
    ActivationContext, DeviceError, DeviceEvent, DeviceSnapshot, DeviceSpec, FeatureError,
    RestoreContext, SnapshotError, SnapshotSupport, VirtioDevice,
    queue::{Completion, QueueSnapshot, VirtQueues},
};

const REPORTING: u64 = 1 << 5;
const MAX_DESCRIPTORS: usize = 256;
const MAX_CONTROL_RANGES: usize = 9;
const SNAPSHOT_FORMAT: u32 = u32::from_le_bytes(*b"VBLN");
const SNAPSHOT_VERSION: u32 = 1;
const MAX_SNAPSHOT_PAYLOAD_LEN: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct BalloonSnapshot {
    negotiated_features: u64,
    actual: u32,
    queues: [QueueSnapshot; 3],
}

const SPEC: DeviceSpec = DeviceSpec {
    device_id: 5,
    name: "balloon",
    features: REPORTING,
    config_len: 8,
    queue_max: &[256; 3],
    snapshot: SnapshotSupport::Stopped,
};

pub(crate) struct VirtioBalloon {
    actual: u32,
    features: u64,
    page_size: usize,
    reclaim: ReclaimPolicy,
    context: Option<ActivationContext>,
    control_ranges: [(GuestAddress, usize, usize); MAX_CONTROL_RANGES],
    control_count: usize,
}

impl VirtioBalloon {
    pub(crate) fn new(reclaim: ReclaimPolicy) -> io::Result<Self> {
        Ok(Self {
            actual: 0,
            features: 0,
            page_size: host_page_size()?,
            reclaim,
            context: None,
            control_ranges: [(GuestAddress(0), 0, 0); MAX_CONTROL_RANGES],
            control_count: 0,
        })
    }

    fn attach_active(&mut self, ctx: ActivationContext) -> Result<(), DeviceError> {
        if self.context.is_some()
            || ctx.queues.len() != 3
            || !ctx.queues.is_ready(0)
            || !ctx.queues.is_ready(1)
            || (self.features & REPORTING != 0 && !ctx.queues.is_ready(2))
        {
            return Err(DeviceError::NeedsReset("balloon queues"));
        }
        let mut control_ranges = [(GuestAddress(0), 0, 0); MAX_CONTROL_RANGES];
        let mut control_count = 0;
        let snapshot = vm_memory::GuestAddressSpace::memory(&ctx.memory);
        for range in ctx.queues.control_ranges() {
            let slot = control_ranges
                .get_mut(control_count)
                .ok_or(DeviceError::NeedsReset("balloon queue control ranges"))?;
            if range.0.0.checked_add(range.1 as u64).is_none() {
                return Err(DeviceError::NeedsReset(
                    "balloon queue control range overflow",
                ));
            }
            let slice = vm_memory::GuestMemoryBackend::get_slice(&*snapshot, range.0, range.1)
                .map_err(|_| DeviceError::NeedsReset("balloon queue control region"))?;
            let host = slice.ptr_guard().as_ptr() as usize;
            host.checked_add(range.1).ok_or(DeviceError::NeedsReset(
                "balloon queue control host overflow",
            ))?;
            *slot = (range.0, range.1, host);
            control_count += 1;
        }
        drop(snapshot);
        self.control_ranges = control_ranges;
        self.control_count = control_count;
        self.context = Some(ctx);
        Ok(())
    }
}

/// Adds the reporting device on `slot`, the way `blk::add_disk` adds a disk:
/// the slot supplies the window, the interrupt line and the command-line
/// argument, so the device names no platform resource of its own.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(crate) fn add(
    chipset: &mut crate::chipset::ChipsetBuilder,
    ctx: &crate::virtio::DeviceContext<'_>,
    slot: crate::virtio::mmio::Slot,
    reclaim: ReclaimPolicy,
) -> crate::error::Result<()> {
    let device: std::sync::Arc<std::sync::Mutex<dyn VirtioDevice>> =
        std::sync::Arc::new(std::sync::Mutex::new(
            VirtioBalloon::new(reclaim).map_err(crate::error::Error::CreateBalloon)?,
        ));
    crate::virtio::mmio::add_device(chipset, ctx, SPEC.name, slot, device)
}

impl VirtioDevice for VirtioBalloon {
    fn spec(&self) -> &DeviceSpec {
        &SPEC
    }

    fn set_features(&mut self, negotiated: u64) -> Result<(), FeatureError> {
        let unsupported = negotiated & !REPORTING;
        if unsupported != 0 {
            return Err(FeatureError { unsupported });
        }
        self.features = negotiated;
        Ok(())
    }

    fn read_config(&mut self, offset: u64, data: &mut [u8]) -> Result<(), DeviceError> {
        let mut config = [0; 8];
        config[4..].copy_from_slice(&self.actual.to_le_bytes());
        for (index, byte) in data.iter_mut().enumerate() {
            *byte = offset
                .checked_add(index as u64)
                .and_then(|address| config.get(address as usize))
                .copied()
                .unwrap_or(0);
        }
        Ok(())
    }

    fn write_config(&mut self, offset: u64, data: &[u8]) -> Result<(), DeviceError> {
        let mut actual = self.actual.to_le_bytes();
        for (index, byte) in data.iter().enumerate() {
            if let Some(address @ 4..=7) = offset.checked_add(index as u64) {
                actual[address as usize - 4] = *byte;
            }
        }
        self.actual = u32::from_le_bytes(actual);
        Ok(())
    }

    fn activate(&mut self, ctx: ActivationContext) -> Result<(), DeviceError> {
        self.attach_active(ctx)
    }

    fn reset(&mut self) -> Result<(), DeviceError> {
        self.actual = 0;
        self.features = 0;
        self.context = None;
        self.control_ranges.fill((GuestAddress(0), 0, 0));
        self.control_count = 0;
        Ok(())
    }

    fn on_event(&mut self, event: DeviceEvent) -> Result<(), DeviceError> {
        let DeviceEvent::QueueKick(index) = event else {
            return Err(DeviceError::Unsupported("balloon backend event"));
        };
        if index == 2 && self.features & REPORTING == 0 {
            return Ok(());
        }
        let ctx = self
            .context
            .as_mut()
            .ok_or(DeviceError::NeedsReset("inactive balloon"))?;
        let notify = match index {
            0 | 1 => ctx.queues.drain(index as usize, |_| {
                Err(DeviceError::NeedsReset(
                    "reporting-only balloon quota request",
                ))
            })?,
            2 => {
                let controls = &self.control_ranges[..self.control_count];
                let snapshot = vm_memory::GuestAddressSpace::memory(&ctx.memory);
                let memory: &GuestMemoryMmap = &snapshot;
                let page_size = self.page_size;
                let reclaim = self.reclaim;
                ctx.queues.drain(2, |chain| {
                    report(chain, memory, controls, page_size, reclaim)
                })?
            }
            _ => return Err(DeviceError::NeedsReset("balloon queue index")),
        };
        if notify {
            ctx.interrupt.raise();
        }
        Ok(())
    }

    fn save_state(&self) -> Result<DeviceSnapshot, SnapshotError> {
        let Some(ctx) = self.context.as_ref() else {
            return Err(SnapshotError::InvalidState("balloon device is not active"));
        };
        let states = ctx.queues.save()?;
        let Ok(states): Result<[QueueState; 3], _> = states.try_into() else {
            return Err(SnapshotError::InvalidState("balloon queue count mismatch"));
        };
        if states.iter().any(|q| q.next_avail != q.next_used) {
            return Err(SnapshotError::InvalidState("balloon queue indices diverge"));
        }
        let queues = states.map(QueueSnapshot::from);
        let snap = BalloonSnapshot {
            negotiated_features: self.features,
            actual: self.actual,
            queues,
        };
        let payload = postcard::to_allocvec(&snap)
            .map_err(|_| SnapshotError::InvalidState("encoding balloon snapshot failed"))?;
        Ok(DeviceSnapshot {
            format: SNAPSHOT_FORMAT,
            version: SNAPSHOT_VERSION,
            payload,
        })
    }

    fn restore_state(
        &mut self,
        state: DeviceSnapshot,
        ctx: RestoreContext,
    ) -> Result<(), DeviceError> {
        if self.context.is_some() {
            return Err(DeviceError::NeedsReset("balloon device is already active"));
        }
        if state.format != SNAPSHOT_FORMAT {
            return Err(DeviceError::NeedsReset("invalid balloon snapshot format"));
        }
        if state.version != SNAPSHOT_VERSION {
            return Err(DeviceError::NeedsReset(
                "unsupported balloon snapshot version",
            ));
        }
        if state.payload.len() > MAX_SNAPSHOT_PAYLOAD_LEN {
            return Err(DeviceError::NeedsReset(
                "oversized balloon snapshot payload",
            ));
        }
        let (snap, trailing) = postcard::take_from_bytes::<BalloonSnapshot>(&state.payload)
            .map_err(|_| DeviceError::NeedsReset("invalid balloon snapshot payload"))?;
        if !trailing.is_empty() {
            return Err(DeviceError::NeedsReset(
                "trailing bytes in balloon snapshot",
            ));
        }
        if snap.negotiated_features != self.features {
            return Err(DeviceError::NeedsReset("balloon snapshot feature mismatch"));
        }
        if ctx.event_idx {
            return Err(DeviceError::NeedsReset(
                "balloon snapshot event_idx unsupported",
            ));
        }
        if ctx.indirect {
            return Err(DeviceError::NeedsReset(
                "balloon snapshot indirect unsupported",
            ));
        }
        if snap.queues.iter().any(|q| q.next_avail != q.next_used) {
            return Err(DeviceError::NeedsReset(
                "balloon snapshot queue indices diverge",
            ));
        }
        let states = snap.queues.map(QueueState::from);
        let queues = VirtQueues::restore(
            &states,
            &[256; 3],
            ctx.event_idx,
            ctx.indirect,
            ctx.memory.clone(),
        )
        .map_err(|err| match err {
            SnapshotError::Memory => DeviceError::NeedsReset("balloon queue memory"),
            SnapshotError::InvalidState(reason) => DeviceError::NeedsReset(reason),
            SnapshotError::Device(device_err) => device_err,
            SnapshotError::Unsupported | SnapshotError::DeferredChains { .. } => {
                DeviceError::NeedsReset("balloon queue restore")
            }
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            SnapshotError::Refused(_) => DeviceError::NeedsReset("balloon queue restore"),
        })?;
        self.attach_active(ctx.into_activation(queues))?;
        self.actual = snap.actual;
        Ok(())
    }
}

fn report(
    mut chain: DescriptorChain<&GuestMemoryMmap>,
    memory: &GuestMemoryMmap,
    controls: &[(GuestAddress, usize, usize)],
    page_size: usize,
    reclaim: ReclaimPolicy,
) -> Result<Completion, DeviceError> {
    let invalid = || DeviceError::NeedsReset("balloon report descriptor");
    let mut ranges = [None; MAX_DESCRIPTORS];
    let mut count = 0;
    let mut terminated = false;
    for descriptor in chain.by_ref() {
        let address = descriptor.addr();
        let len = descriptor.len() as usize;
        if !descriptor.is_write_only() {
            return Err(invalid());
        }
        let end = address.0.checked_add(len as u64).ok_or_else(invalid)?;
        if controls
            .iter()
            .any(|(start, size, _)| address.0 < start.0 + *size as u64 && start.0 < end)
        {
            return Err(invalid());
        }
        let range = ReclaimRange::new(memory, address, len, page_size).map_err(|_| invalid())?;
        let host_end = range.host_start + range.len;
        if range.len != 0
            && controls
                .iter()
                .any(|(_, size, host)| range.host_start < host + size && *host < host_end)
        {
            return Err(invalid());
        }
        *ranges.get_mut(count).ok_or_else(invalid)? = Some((range, address, len));
        count += 1;
        terminated = !descriptor.has_next();
    }
    // The dependency silently ends on bad next indices, exhausted cycle TTL or
    // total-byte overflow. Only a nonempty chain whose final NEXT is clear is
    // normal termination; do not reclaim even a valid prefix otherwise.
    if count == 0 || !terminated {
        return Err(invalid());
    }
    // Metadata, inward HVA arithmetic and both control guards are complete
    // before the first syscall. Preserve descriptor order and duplicates:
    // reclaim is advisory, not released-byte accounting. Other devices/vCPUs
    // can still access RAM, so only volatile handles are retained here; the
    // reporting protocol makes the guest keep these free pages isolated until
    // used. A malicious guest can lose its own data; these guards protect this
    // device's ready queue control ranges even against HVA aliases.
    for (range, address, len) in ranges[..count].iter().flatten() {
        if let Err(error) = range.reclaim(reclaim) {
            tracing::warn!(
                guest_addr = address.0,
                len,
                actual_offset = range.offset,
                actual_len = range.len,
                errno = error.raw_os_error(),
                %error,
                "balloon reporting reclaim failed"
            );
        }
    }
    // Every advice syscall is finished before drain publishes used. Immediate
    // reclaim therefore cannot drop a page after the guest reuses it. Lazy
    // reclaim only marks the range: the kernel drops it under pressure, and a
    // guest write before then cancels the marking.
    Ok(Completion::Used(0))
}

#[cfg(test)]
#[path = "../../tests/virtio/balloon.rs"]
mod tests;
