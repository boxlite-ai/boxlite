// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! The virtio device contract.
//!
//! One [`VirtioDevice`] owns a device's configuration, queues and backend.
//! The transport calls the configuration methods synchronously; the virtio
//! [`worker`] runtime calls [`VirtioDevice::on_event`]. The transport and the
//! workers share the device through `Arc<Mutex<dyn VirtioDevice>>`. Every
//! device's events run on the workers' single thread under the device lock, so
//! callbacks should return promptly: a blocking call stalls every other device.
//! The initial virtio-fs backend performs synchronous host filesystem calls;
//! those calls can delay every device and cause stop/shutdown to time out.
//! Its lifecycle tests qualify that limitation; the runtime cannot cancel a
//! host syscall already in progress.
//!
//! A device processes the descriptors available in its queues. A producer can
//! replenish a queue while it drains, so queue size alone does not bound a call. The [`VirtQueues`] facade prepares and validates
//! the queue set, tracks deferred chains and runs the notification drain;
//! `save` and `restore` snapshot and restore the split-virtqueue state via
//! [`queue::QueueSnapshot`]. Through
//! [`WorkerControl`] the transport prepares a worker generation before
//! DRIVER_OK, starts it after activation, kicks it on QueueNotify and stops it
//! before Status=0 resets the device, and it rejects queue-configuration writes
//! after DRIVER_OK. Every device needs the methods here first.

use std::{fmt, io, sync::Arc};

use serde::{Deserialize, Serialize};

use self::{queue::VirtQueues, worker::VirtioWorkers};
use crate::{events::EventSender, memory::GuestMemoryView};

pub(crate) mod blk;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(crate) mod fs;
pub(crate) mod interrupt;
pub(crate) mod mmio;
pub(crate) mod queue;
pub(crate) mod worker;

#[cfg(unix)]
pub(crate) mod vsock;

/// The largest number of queues a device may declare.
pub(crate) const MAX_QUEUES: usize = 16;
/// The largest configuration space a device may declare.
pub(crate) const MAX_CONFIG_LEN: usize = 0xF00;

/// `DEVICE_NEEDS_RESET`: the device status bit a device sets when it cannot
/// continue until the driver resets it.
pub(crate) const NEEDS_RESET: u8 = 0x40;

/// A callback that wakes the workers' poller. It carries no event: a device
/// that needs a later callback registers an [`EventSource`].
pub(crate) type Waker = Arc<dyn Fn() + Send + Sync>;

/// What a device offers, fixed when it is built.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DeviceSpec {
    /// The virtio device type reported to the guest.
    pub(crate) device_id: u32,
    /// A short name for logs and errors.
    pub(crate) name: &'static str,
    /// The feature bits the device supports.
    pub(crate) features: u64,
    /// The length of the device configuration space.
    pub(crate) config_len: usize,
    /// The maximum size of each queue, indexed by queue number.
    pub(crate) queue_max: &'static [u16],
    /// Whether the host can save the device.
    pub(crate) snapshot: SnapshotSupport,
}

/// Host snapshot capability, not a guest virtio feature.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SnapshotSupport {
    /// The device cannot be saved.
    Unsupported,
    /// The device can be saved after it is quiesced.
    Stopped,
}

/// What a device constructor gets besides the chipset: the guest memory its
/// queues address, and the workers that run its events.
#[cfg_attr(
    not(any(test, all(target_os = "linux", target_arch = "x86_64"))),
    expect(
        dead_code,
        reason = "Only the Linux x86_64 Vm::new adds a virtio device yet."
    )
)]
pub(crate) struct DeviceContext<'a> {
    /// The guest memory view every host-side user shares.
    pub(crate) memory: &'a GuestMemoryView,
    /// The VM's virtio workers.
    pub(crate) workers: &'a VirtioWorkers,
    /// Device control channels registered during VM construction.
    pub(crate) controls: &'a mut crate::control::ControlRegistry,
}

/// What the workers ask a device to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DeviceEvent {
    /// The guest notified queue `index`.
    QueueKick(u16),
    /// The source registered as this id became readable. Readiness is
    /// edge-triggered: the device reads the source until it would block.
    BackendReady(SourceId),
}

/// The id the workers give a registered background source.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct SourceId(pub(crate) u32);

/// A file descriptor or similar object the workers poll.
pub(crate) trait EventSource: Send {
    /// The source the workers register with their poller.
    fn as_source(&mut self) -> &mut dyn mio::event::Source;

    /// Opens admission for host commands once dispatch can run.
    fn worker_started(&mut self) {}

    /// Closes host admission before dispatch stops. Must not wait for the worker.
    fn worker_stopped(&mut self) {}
}

/// The interface a device uses to register background sources with the
/// workers.
///
/// A registrar belongs to one worker generation. Once Status=0 stops that
/// generation, or the workers shut down, their sources are closed and
/// `register` returns [`EventError::Closed`].
pub(crate) trait EventRegistrar: Send + Sync {
    /// Registers `source` for readability and returns its id; each readiness
    /// edge then reaches the device as [`DeviceEvent::BackendReady`] with that
    /// id.
    fn register(&self, source: Box<dyn EventSource>) -> Result<SourceId, EventError>;

    /// Stops reporting `id` and drops its source; an unknown id is ignored.
    fn deregister(&self, id: SourceId);
}

/// The handles one worker generation gives the device it activates.
pub(crate) struct WorkerContext {
    /// Registers background sources for this generation.
    pub(crate) events: Arc<dyn EventRegistrar>,
    /// Wakes the workers' poller.
    pub(crate) waker: Waker,
}

/// Drives one device's worker generation in the [`WorkerRuntime`]. The transport calls
/// it from a vCPU thread, never while it holds the device lock.
pub(crate) trait WorkerControl: Send + Sync {
    /// Opens a new generation for the next activation and returns its handles.
    /// Kicks and sources of an earlier generation never reach this one.
    fn prepare(&self) -> Result<WorkerContext, DeviceError>;

    /// Starts delivering the prepared generation's events. On error nothing is
    /// delivered and the generation stays prepared until
    /// [`cancel_prepare`](Self::cancel_prepare).
    fn start(&self) -> Result<(), DeviceError>;

    /// Records a notification of queue `index` and wakes the workers. It never
    /// blocks; kicks of one queue that arrive before its event runs coalesce.
    fn kick(&self, index: u16);

    /// Stops the generation: waits for an event in flight, then closes the
    /// generation's sources. It never joins the workers' thread. On error the
    /// device must not be reset.
    fn stop(&self) -> Result<(), DeviceError>;

    /// Closes a prepared generation that will not start.
    fn cancel_prepare(&self);

    /// Returns the bitmap of pending queue notifications not yet consumed by
    /// the worker, or [`SnapshotError::Unsupported`] if the runtime does not
    /// expose snapshot kick state.
    fn pending_kicks(&self) -> Result<u32, SnapshotError>;
}

/// The transport's interrupt and status handle, shared with the device and
/// the workers.
pub(crate) trait VirtioInterrupt: Send + Sync {
    /// Raises the queue interrupt.
    fn raise(&self);

    /// Reads the interrupt status.
    fn interrupt_status(&self) -> u8;

    /// Acknowledges the `bits` in the interrupt status.
    fn ack_interrupt(&self, bits: u8);

    /// The configuration generation.
    fn config_generation(&self) -> u8;

    /// Raises the configuration interrupt.
    fn raise_config(&self);

    /// Reads the device status register.
    fn device_status(&self) -> u8;

    /// Replaces the device status register.
    ///
    /// The transport uses this before the device starts and to roll back a
    /// failed activation; the worker uses [`Self::set_needs_reset`].
    fn set_device_status(&self, status: u8);

    /// Sets [`NEEDS_RESET`] without clearing a bit a driver wrote.
    ///
    /// The worker calls this while a driver may write the status register, so
    /// an implementation must not replace the register with a stale value.
    fn set_needs_reset(&self);
}

/// The resources a transport gives a device when the driver activates it.
pub(crate) struct ActivationContext {
    /// The guest memory view the queues address. Load one snapshot per unit
    /// of work, drop it before returning, and never keep one across events.
    pub(crate) memory: GuestMemoryView,
    /// The prepared queues, one slot per `DeviceSpec::queue_max` entry, in
    /// queue-number order.
    ///
    /// The transport passes every queue, including unready ones, and never
    /// filters or renumbers. The device checks [`VirtQueues::is_ready`] for the
    /// queues it needs and rejects a required-but-unready queue with
    /// [`DeviceError::NeedsReset`]. The device owns the facade after activation.
    pub(crate) queues: VirtQueues,
    /// The transport's interrupt and status handle.
    pub(crate) interrupt: Arc<dyn VirtioInterrupt>,
    /// The generation's registrar for backend sources; the device stores it.
    pub(crate) events: Arc<dyn EventRegistrar>,
    /// The workers' poller waker; the device stores it.
    pub(crate) waker: Waker,
    /// The run thread's sender for fatal device failures.
    pub(crate) sender: EventSender,
}

/// The negotiated features are not a subset of the device features.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FeatureError {
    /// The bits the device does not support.
    pub(crate) unsupported: u64,
}

impl fmt::Display for FeatureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unsupported feature bits {:#x}", self.unsupported)
    }
}

impl std::error::Error for FeatureError {}

/// A device failure, classified for the transport.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DeviceError {
    /// The operation is not implemented.
    Unsupported(&'static str),
    /// The device cannot continue; the guest must reset it.
    NeedsReset(&'static str),
    /// The device cannot continue and the VM must stop.
    Fatal(&'static str),
}

impl fmt::Display for DeviceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(what) => write!(f, "{what} is not supported"),
            Self::NeedsReset(what) => write!(f, "{what} requires a device reset"),
            Self::Fatal(what) => write!(f, "{what} failed"),
        }
    }
}

impl std::error::Error for DeviceError {}

/// A snapshot encoding failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SnapshotError {
    /// The device does not support snapshots.
    Unsupported,
    /// A queue still has deferred descriptor chains.
    DeferredChains { queue: usize, count: usize },
    /// The snapshot or device state is invalid.
    InvalidState(&'static str),
    /// Guest memory access failed during snapshot or restore.
    Memory,
    /// A device-level error occurred.
    Device(DeviceError),
}

impl fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => f.write_str("the device does not support snapshots"),
            Self::DeferredChains { queue, count } => {
                write!(f, "queue {queue} has {count} deferred descriptor chains")
            }
            Self::InvalidState(what) => write!(f, "invalid snapshot state: {what}"),
            Self::Memory => f.write_str("guest memory snapshot error"),
            Self::Device(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for SnapshotError {}

/// A device could not register a background source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EventError {
    /// The registrar's generation is stopped, or the workers are shutting down.
    Closed,
    /// The host poller refused the source.
    Register(io::ErrorKind),
}

impl fmt::Display for EventError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Closed => f.write_str("the worker generation is closed"),
            Self::Register(kind) => write!(f, "the poller refused the source: {kind}"),
        }
    }
}

impl std::error::Error for EventError {}

/// A self-owned, versioned device state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DeviceSnapshot {
    /// The state format identifier.
    pub(crate) format: u32,
    /// The state version within `format`.
    pub(crate) version: u32,
    /// The device-private payload.
    pub(crate) payload: Vec<u8>,
}

/// Canonical snapshot returned by an active [`VirtioDevice`].
///
/// The transport validates and persists `queues` as the single source of truth
/// for active queue state, so device payloads do not duplicate queue metadata.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct VirtioDeviceSnapshot {
    /// Canonical per-queue state, one entry per `DeviceSpec::queue_max` slot.
    pub(crate) queues: Vec<queue::QueueSnapshot>,
    /// The device-private state.
    pub(crate) device: DeviceSnapshot,
}

/// The resources a restored device receives from the transport.
pub(crate) struct RestoreContext {
    /// The guest memory view the queues address.
    pub(crate) memory: GuestMemoryView,
    /// The canonical queues already validated and restored by the transport.
    pub(crate) queues: VirtQueues,
    /// The transport's interrupt and status handle.
    pub(crate) interrupt: Arc<dyn VirtioInterrupt>,
    /// The generation's registrar for backend sources; the device stores it.
    pub(crate) events: Arc<dyn EventRegistrar>,
    /// The workers' poller waker; the device stores it.
    pub(crate) waker: Waker,
    /// The run thread's sender for fatal device failures.
    pub(crate) sender: EventSender,
    /// Whether `VIRTIO_RING_F_EVENT_IDX` was negotiated.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "Read by device restore implementations in later stages."
        )
    )]
    pub(crate) event_idx: bool,
    /// Whether `VIRTIO_RING_F_INDIRECT_DESC` was negotiated.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "Read by device restore implementations in later stages."
        )
    )]
    pub(crate) indirect: bool,
}

impl RestoreContext {
    /// Builds an [`ActivationContext`] from this restore context.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "Called by device restore implementations in later stages."
        )
    )]
    pub(crate) fn into_activation(self) -> ActivationContext {
        ActivationContext {
            memory: self.memory,
            queues: self.queues,
            interrupt: self.interrupt,
            events: self.events,
            waker: self.waker,
            sender: self.sender,
        }
    }
}

/// One virtio device.
pub(crate) trait VirtioDevice: Send {
    /// The device's fixed description.
    fn spec(&self) -> &DeviceSpec;

    /// Stores the features the driver accepted. The transport offers
    /// `VIRTIO_F_VERSION_1` itself and calls this once with the transport-owned
    /// bits removed, when the driver sets FEATURES_OK. A device may receive
    /// configuration reads before this call; feature-dependent fields return a
    /// default until then.
    fn set_features(&mut self, negotiated: u64) -> Result<(), FeatureError>;

    /// Reads the configuration space at `offset` into `data`.
    fn read_config(&mut self, offset: u64, data: &mut [u8]) -> Result<(), DeviceError>;

    /// Writes the configuration space at `offset`.
    fn write_config(&mut self, offset: u64, data: &[u8]) -> Result<(), DeviceError>;

    /// Takes the queues, guest memory, interrupt and event registrar once the
    /// driver writes DRIVER_OK.
    fn activate(&mut self, ctx: ActivationContext) -> Result<(), DeviceError>;

    /// Clears features, queues, backend and in-flight work for a driver reset.
    fn reset(&mut self) -> Result<(), DeviceError>;

    /// Handles one worker event. `Ok(())` means this call finished; it does
    /// not mean every submitted request completed. The device uses the event
    /// registrar and waker stored from [`ActivationContext`]. The call runs on
    /// the workers' shared thread. Keep callbacks bounded where possible;
    /// synchronous filesystem operations currently delay this thread and may
    /// exceed the worker's stop timeout.
    fn on_event(&mut self, event: DeviceEvent) -> Result<(), DeviceError>;

    /// Whether the device supports reversible worker pause and resume.
    ///
    /// Defaults to `true` when [`DeviceSpec::snapshot`] is
    /// [`SnapshotSupport::Stopped`]; devices that support pause/resume without
    /// snapshot persistence may override this to return `true`.
    fn supports_pause(&self) -> bool {
        self.spec().snapshot == SnapshotSupport::Stopped
    }

    /// Performs device-specific cleanup after vCPUs and event dispatch stop,
    /// while guest RAM is still registered. The default succeeds without
    /// draining queues or flushing backends. Repeated calls must be harmless;
    /// activation stays available for [`Self::resume`] until reset or drop.
    /// Success does not establish snapshot support.
    ///
    /// Returning [`DeviceError::Unsupported`] during worker pause is non-fatal
    /// and rolls back earlier slots to running; devices must only return
    /// `Unsupported` before mutating or partially tearing down state.
    fn quiesce(&mut self) -> Result<(), DeviceError> {
        Ok(())
    }

    /// Returns a stable state and canonical queue snapshot; only valid after
    /// [`Self::quiesce`].
    fn save_state(&self) -> Result<VirtioDeviceSnapshot, SnapshotError> {
        Err(SnapshotError::Unsupported)
    }

    /// Restores a device built for this state, using the canonical queues
    /// already validated and restored by the transport in `ctx.queues`.
    fn restore_state(
        &mut self,
        _state: DeviceSnapshot,
        _ctx: RestoreContext,
    ) -> Result<(), DeviceError> {
        Err(DeviceError::Unsupported("restore_state"))
    }

    /// Re-arms notification sources after a pause or restore.
    ///
    /// Returning [`DeviceError::Unsupported`] after a successful
    /// [`Self::quiesce`] is fatal because the quiesced device could not re-arm.
    fn resume(&mut self) -> Result<(), DeviceError> {
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../tests/virtio/mod.rs"]
mod tests;
