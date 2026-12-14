// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! One output-only virtio console port, sharing the serial console's queue.
//!
//! TX completion waits only for a copy into the bounded host queue, never for
//! its sink. The VM stops vCPUs and device callbacks before the final TX scan,
//! then finishes the shared host console worker.

use std::io::Write;

use serde::{Deserialize, Serialize};
use virtio_queue::{DescriptorChain, QueueState, desc::split::Descriptor};
use vm_memory::{Address, Bytes, GuestMemoryBackend};

use super::console::ConsoleWriter;
use crate::{
    memory::GuestMemoryMmap,
    virtio::{
        ActivationContext, DeviceError, DeviceEvent, DeviceSnapshot, DeviceSpec, FeatureError,
        RestoreContext, SnapshotError, SnapshotSupport, VirtioDevice,
        queue::{Completion, QueueSnapshot, VirtQueues},
    },
};

const QUEUE_SIZE: usize = 256;
const TX: usize = 1;
/// Bytes copied between guest RAM and the host queue per iteration.
const CHUNK_BYTES: usize = 4096;
const SNAPSHOT_FORMAT: u32 = u32::from_le_bytes(*b"VCON");
const SNAPSHOT_VERSION: u32 = 1;
const MAX_SNAPSHOT_PAYLOAD_LEN: usize = 256;
/// The chipset and snapshot name of the port.
pub(crate) const NAME: &str = "virtio-console";
const SPEC: DeviceSpec = DeviceSpec {
    device_id: 3,
    name: NAME,
    features: 0,
    config_len: 12,
    queue_max: &[QUEUE_SIZE as u16, QUEUE_SIZE as u16],
    snapshot: SnapshotSupport::Stopped,
};

/// The queue cursors of one activated port.
///
/// TX bytes never wait inside the device: `transmit` completes every accepted
/// head before returning, and the shared host console queue is not device
/// state. RX is never consumed, so its cursor is only saved for the queue
/// count.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ConsoleSnapshot {
    queues: [QueueSnapshot; 2],
}

pub(crate) struct VirtioConsole {
    writer: ConsoleWriter,
    activation: Option<ActivationContext>,
    /// A failed ring or uncertain completion must not be retried before reset.
    broken: bool,
    /// Set by [`VirtioDevice::quiesce`]: kicks wait for resume or activation.
    stopped: bool,
}

impl VirtioConsole {
    /// Builds the port over a writer shared with the serial console.
    pub(crate) fn new(writer: ConsoleWriter) -> Self {
        Self {
            writer,
            activation: None,
            broken: false,
            stopped: false,
        }
    }

    /// Validates and copies every available TX chain, then publishes the used
    /// entries for the heads it accepted, even if a later head failed.
    fn transmit(&mut self) -> Result<(), DeviceError> {
        let Some(ctx) = self.activation.as_mut() else {
            return Ok(());
        };
        if self.broken {
            return Err(DeviceError::NeedsReset("virtio-console TX"));
        }
        let mut heads = [0u16; QUEUE_SIZE];
        let mut count = 0;
        // Reused across chains: a console batch can hold many tiny heads, so
        // the snapshot and copy buffers are allocated once per kick.
        let mut descriptors = [Descriptor::default(); QUEUE_SIZE];
        let mut buffer = [0u8; CHUNK_BYTES];
        let writer = &mut self.writer;
        let snapshot = vm_memory::GuestAddressSpace::memory(&ctx.memory);
        let memory: &GuestMemoryMmap = &snapshot;
        // Defer used publication until drain returns: if a later head is
        // malformed, complete the earlier heads and resolve their notifications
        // anyway. drain's inline Used path loses that decision on an error.
        let mut result = ctx.queues.drain(TX, |chain| {
            let head = chain.head_index();
            if count == heads.len() || heads[..count].contains(&head) {
                return Err(DeviceError::NeedsReset("virtio-console TX head"));
            }
            copy_tx(chain, memory, writer, &mut descriptors, &mut buffer)?;
            heads[count] = head;
            count += 1;
            Ok(Completion::Deferred)
        });
        for head in &heads[..count] {
            match ctx.queues.complete(TX, *head, 0) {
                Ok(true) => ctx.interrupt.raise(),
                Ok(false) => {}
                Err(error) => {
                    // Keep the first failure, but attempt the remaining heads.
                    if result.is_ok() {
                        result = Err(error);
                    }
                }
            }
        }
        self.broken = result.is_err();
        result.map(|_| ())
    }
}

/// Adds the port on `slot` over `writer`, the way `balloon::add` adds the
/// balloon: the slot supplies the window and the interrupt line.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(crate) fn add(
    chipset: &mut crate::chipset::ChipsetBuilder,
    ctx: &crate::virtio::DeviceContext<'_>,
    slot: crate::virtio::mmio::Slot,
    writer: ConsoleWriter,
) -> crate::error::Result<()> {
    let device = std::sync::Arc::new(std::sync::Mutex::new(VirtioConsole::new(writer)));
    crate::virtio::mmio::add_device(chipset, ctx, NAME, slot, device)
}

impl VirtioDevice for VirtioConsole {
    fn spec(&self) -> &DeviceSpec {
        &SPEC
    }

    /// Accepts no device-specific feature bits.
    fn set_features(&mut self, negotiated: u64) -> Result<(), FeatureError> {
        if negotiated != 0 {
            return Err(FeatureError {
                unsupported: negotiated,
            });
        }
        Ok(())
    }

    /// Reports the all-zero 12-byte console configuration.
    fn read_config(&mut self, _offset: u64, data: &mut [u8]) -> Result<(), DeviceError> {
        data.fill(0);
        Ok(())
    }

    /// Accepts and ignores configuration writes.
    fn write_config(&mut self, _offset: u64, _data: &[u8]) -> Result<(), DeviceError> {
        Ok(())
    }

    /// Takes the queues once; TX must be ready and RX is not required.
    fn activate(&mut self, ctx: ActivationContext) -> Result<(), DeviceError> {
        if self.activation.is_some() || !ctx.queues.is_ready(TX) {
            return Err(DeviceError::NeedsReset("virtio-console activation"));
        }
        self.activation = Some(ctx);
        self.broken = false;
        self.stopped = false;
        Ok(())
    }

    /// Drops activation and failed state but keeps the shared writer.
    fn reset(&mut self) -> Result<(), DeviceError> {
        self.activation = None;
        self.broken = false;
        self.stopped = false;
        Ok(())
    }

    /// Processes a TX kick unless the device is quiesced.
    fn on_event(&mut self, event: DeviceEvent) -> Result<(), DeviceError> {
        if event == DeviceEvent::QueueKick(TX as u16) && !self.stopped {
            self.transmit()?;
        }
        Ok(())
    }

    /// Stops kicks and scans published TX once, including heads without a
    /// final kick. A broken ring is never retried; activation stays for resume.
    fn quiesce(&mut self) -> Result<(), DeviceError> {
        if self.stopped {
            return Ok(());
        }
        self.stopped = true;
        if self.broken { Ok(()) } else { self.transmit() }
    }

    /// Saves the queue cursors of an activated, healthy port. `quiesce` has
    /// already completed every published TX chain, so no chain is deferred.
    fn save_state(&self) -> Result<DeviceSnapshot, SnapshotError> {
        let Some(ctx) = self.activation.as_ref() else {
            return Err(SnapshotError::InvalidState(
                "virtio-console device is not active",
            ));
        };
        if self.broken {
            return Err(SnapshotError::InvalidState("virtio-console TX failed"));
        }
        let states = ctx.queues.save()?;
        let Ok(states): Result<[QueueState; 2], _> = states.try_into() else {
            return Err(SnapshotError::InvalidState(
                "virtio-console queue count mismatch",
            ));
        };
        let snap = ConsoleSnapshot {
            queues: states.map(QueueSnapshot::from),
        };
        let payload = postcard::to_allocvec(&snap)
            .map_err(|_| SnapshotError::InvalidState("encoding virtio-console snapshot failed"))?;
        Ok(DeviceSnapshot {
            format: SNAPSHOT_FORMAT,
            version: SNAPSHOT_VERSION,
            payload,
        })
    }

    /// Rebuilds the port over the restored queues; a saved TX queue must have
    /// been ready, exactly as activation requires.
    fn restore_state(
        &mut self,
        state: DeviceSnapshot,
        ctx: RestoreContext,
    ) -> Result<(), DeviceError> {
        if self.activation.is_some() {
            return Err(DeviceError::NeedsReset(
                "virtio-console device is already active",
            ));
        }
        if state.format != SNAPSHOT_FORMAT {
            return Err(DeviceError::NeedsReset(
                "invalid virtio-console snapshot format",
            ));
        }
        if state.version != SNAPSHOT_VERSION {
            return Err(DeviceError::NeedsReset(
                "unsupported virtio-console snapshot version",
            ));
        }
        if state.payload.len() > MAX_SNAPSHOT_PAYLOAD_LEN {
            return Err(DeviceError::NeedsReset(
                "oversized virtio-console snapshot payload",
            ));
        }
        let (snap, trailing) = postcard::take_from_bytes::<ConsoleSnapshot>(&state.payload)
            .map_err(|_| DeviceError::NeedsReset("invalid virtio-console snapshot payload"))?;
        if !trailing.is_empty() {
            return Err(DeviceError::NeedsReset(
                "trailing bytes in virtio-console snapshot",
            ));
        }
        if !snap.queues[TX].ready {
            return Err(DeviceError::NeedsReset(
                "virtio-console snapshot TX queue is not ready",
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
            SnapshotError::Memory => DeviceError::NeedsReset("virtio-console queue memory"),
            SnapshotError::InvalidState(reason) => DeviceError::NeedsReset(reason),
            SnapshotError::Device(device_err) => device_err,
            SnapshotError::Unsupported | SnapshotError::DeferredChains { .. } => {
                DeviceError::NeedsReset("virtio-console queue restore")
            }
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            SnapshotError::Refused(_) => DeviceError::NeedsReset("virtio-console queue restore"),
        })?;
        self.activation = Some(ctx.into_activation(queues));
        self.broken = false;
        self.stopped = false;
        Ok(())
    }

    fn resume(&mut self) -> Result<(), DeviceError> {
        self.stopped = false;
        Ok(())
    }
}

/// Capture metadata once: a second guest descriptor traversal could differ from
/// the one validated. Both metadata and the copy buffer have host-fixed sizes.
fn copy_tx(
    mut chain: DescriptorChain<&GuestMemoryMmap>,
    memory: &GuestMemoryMmap,
    writer: &mut ConsoleWriter,
    descriptors: &mut [Descriptor; QUEUE_SIZE],
    buffer: &mut [u8; CHUNK_BYTES],
) -> Result<(), DeviceError> {
    let mut count = 0;
    for descriptor in chain.by_ref() {
        let Some(slot) = descriptors.get_mut(count) else {
            return Err(DeviceError::NeedsReset("virtio-console TX chain"));
        };
        let len = descriptor.len() as usize;
        if descriptor.is_write_only()
            || (len != 0
                && (descriptor.addr().checked_add(len as u64).is_none()
                    || !memory.check_range(descriptor.addr(), len)))
        {
            return Err(DeviceError::NeedsReset("virtio-console TX chain"));
        }
        *slot = descriptor;
        count += 1;
    }
    // The upstream iterator silently ends on malformed traversal or aggregate
    // length overflow; a valid direct chain must end on a terminal descriptor.
    if count == 0 || descriptors[count - 1].has_next() {
        return Err(DeviceError::NeedsReset("virtio-console TX chain"));
    }
    for descriptor in &descriptors[..count] {
        let mut address = descriptor.addr();
        let mut remaining = descriptor.len() as usize;
        while remaining != 0 {
            let len = remaining.min(buffer.len());
            memory
                .read_slice(&mut buffer[..len], address)
                .map_err(|_| DeviceError::NeedsReset("virtio-console TX memory"))?;
            writer
                .write_all(&buffer[..len])
                .map_err(|_| DeviceError::Fatal("virtio-console output queue"))?;
            address = address
                .checked_add(len as u64)
                .ok_or(DeviceError::NeedsReset("virtio-console TX memory"))?;
            remaining -= len;
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../tests/virtio_console/mod.rs"]
mod tests;
