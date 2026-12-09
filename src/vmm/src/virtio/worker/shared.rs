// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! The shared virtio runtime: one poller and one thread for every device.
//!
//! Each device has a [`Slot`]: a phase, a generation, a kick bitmap and the
//! background sources its open generation registered. The transport opens a
//! generation before DRIVER_OK and Status=0 closes it; kicks and sources never
//! cross generations.
//!
//! The `virtio-worker` thread starts with the first device. Each pass marks the
//! sources the poller reported, then, for each running slot, delivers one
//! `QueueKick` per kicked queue and one `BackendReady` per ready source. It
//! calls `on_event` under the device lock inside `catch_unwind`, so a panic
//! poisons that lock, as a panicking bus access does. Readiness is
//! edge-triggered, so a ready mark stays until its event is delivered or the
//! source closes: an edge that arrives before the device starts is not lost.
//!
//! `stop` takes only the slot's lock and waits on its condition variable for
//! the event in flight; it never waits for the thread, which only
//! [`SharedRuntime::shutdown`] joins. Registrars hold weak references, so a
//! device that keeps its registrar does not keep its slot, and with it the
//! device and the guest memory, alive.

use std::{
    collections::HashMap,
    io,
    panic::{self, AssertUnwindSafe},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak,
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc::{self, RecvTimeoutError},
    },
    thread::{self, JoinHandle},
    time::Instant,
};

use mio::{Events, Interest, Poll, Registry, Token};

use super::{PauseError, ShutdownError, SlotId, Timeouts, WorkerRuntime};
use crate::{
    error::Error,
    events::{Event, EventSender, RECHECK},
    virtio::{
        DeviceError, DeviceEvent, EventError, EventRegistrar, EventSource, MAX_QUEUES,
        SnapshotError, SourceId, VirtioDevice, VirtioInterrupt, WorkerContext,
    },
};

/// The waker's poller token; source tokens never reach it.
const WAKE: Token = Token(usize::MAX);
/// How many readiness events one poll returns; the rest wait for the next.
const EVENT_CAPACITY: usize = 64;

// A source token packs the slot and the source id into one `usize`.
const _: () = assert!(usize::BITS >= 64);
// Each queue has one kick bit.
const _: () = assert!(MAX_QUEUES <= 32);

/// Every operation fails once the runtime is shut down.
const SHUT_DOWN: DeviceError = DeviceError::Fatal("virtio workers are shut down");
/// A failed slot refuses every operation; the VM is ending.
const FAILED: DeviceError = DeviceError::Fatal("virtio worker failed");

/// Where one device's worker generation is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// No generation is open.
    Stopped,
    /// A generation is open for activation; nothing is delivered yet.
    Prepared,
    /// Events are delivered.
    Running,
    /// `pause` waits for the event in flight.
    Pausing,
    /// Events are paused; sources remain registered.
    Paused,
    /// The device asked for a reset; nothing is delivered until Status=0.
    Halted,
    /// `stop` waits for the event in flight.
    Stopping,
    /// The device or the runtime failed; the VM is ending.
    Failed,
}

/// A background source of the open generation.
struct Registered {
    source: Box<dyn EventSource>,
    /// The poller reported readiness that has not been delivered yet.
    ready: bool,
}

/// A slot's state, behind its lock.
struct SlotState {
    phase: Phase,
    generation: u64,
    /// `on_event` runs for this slot.
    in_flight: bool,
    next_source: u32,
    sources: HashMap<SourceId, Registered>,
}

impl SlotState {
    /// Whether `generation` is open for registrations.
    fn is_open(&self, generation: u64) -> bool {
        self.generation == generation
            && matches!(
                self.phase,
                Phase::Prepared
                    | Phase::Running
                    | Phase::Pausing
                    | Phase::Paused
                    | Phase::Halted
                    | Phase::Stopping
            )
    }
}

/// What triggered one dispatched event.
#[derive(Clone, Copy)]
enum EventTrigger {
    Kick(u16),
    Source(SourceId),
}

impl EventTrigger {
    fn into_event(self) -> DeviceEvent {
        match self {
            Self::Kick(index) => DeviceEvent::QueueKick(index),
            Self::Source(id) => DeviceEvent::BackendReady(id),
        }
    }
}

/// Whether an event may run.
enum Begin {
    /// Deliver it.
    Deliver,
    /// The generation no longer runs; skip the rest of the pass.
    Stopped,
    /// The source closed or has nothing to report; skip only this event.
    SourceGone,
}

/// What became of one event.
enum Delivery {
    /// `on_event` ran and returned this.
    Ran(Result<(), DeviceError>),
    /// The event was not delivered; `more` says whether the slot still runs.
    Skipped { more: bool },
}

/// One device in the runtime.
struct Slot {
    id: u32,
    name: &'static str,
    can_pause: bool,
    device: Arc<Mutex<dyn VirtioDevice>>,
    interrupt: Arc<dyn VirtioInterrupt>,
    /// One bit per kicked queue, taken by the next pass.
    kicks: AtomicU32,
    state: Mutex<SlotState>,
    /// Signalled when the event in flight returns.
    idle: Condvar,
}

impl Slot {
    fn lock(&self) -> MutexGuard<'_, SlotState> {
        lock(&self.state)
    }

    /// Called only without holding the slot state.
    fn quiesce(&self) -> Result<(), DeviceError> {
        // Keep the guard inside catch_unwind so a panic poisons this device,
        // but cannot stop cleanup of the other slots or poison the lifecycle lock.
        panic::catch_unwind(AssertUnwindSafe(|| {
            self.device
                .lock()
                .map_err(|_| DeviceError::Fatal("device lock is poisoned"))?
                .quiesce()
        }))
        .unwrap_or(Err(DeviceError::Fatal("quiesce panicked")))
    }

    /// Called only without holding the slot state.
    fn resume_device(&self) -> Result<(), DeviceError> {
        panic::catch_unwind(AssertUnwindSafe(|| {
            self.device
                .lock()
                .map_err(|_| DeviceError::Fatal("device lock is poisoned"))?
                .resume()
        }))
        .unwrap_or(Err(DeviceError::Fatal("resume panicked")))
    }

    fn stop_sources(state: &mut SlotState) {
        for registered in state.sources.values_mut() {
            registered.source.worker_stopped();
        }
    }

    /// Ends the open generation: drops its kicks, deregisters and drops its
    /// sources, and moves to `phase`.
    fn close(&self, state: &mut SlotState, registry: &Registry, phase: Phase) {
        state.phase = phase;
        Self::stop_sources(state);
        self.kicks.store(0, Ordering::SeqCst);
        for (_, mut registered) in state.sources.drain() {
            if let Err(error) = registry.deregister(registered.source.as_source()) {
                tracing::debug!(device = self.name, %error, "deregistering a virtio source failed");
            }
        }
    }

    /// Claims the slot for one event of `generation` from `trigger`.
    fn begin(&self, generation: u64, trigger: EventTrigger) -> Begin {
        let mut state = self.lock();
        if state.phase != Phase::Running || state.generation != generation {
            return Begin::Stopped;
        }
        match trigger {
            EventTrigger::Kick(index) => {
                let bit = 1_u32 << index;
                if self.kicks.fetch_and(!bit, Ordering::SeqCst) & bit == 0 {
                    return Begin::SourceGone;
                }
            }
            EventTrigger::Source(id) => match state.sources.get_mut(&id) {
                Some(registered) if registered.ready => registered.ready = false,
                _ => return Begin::SourceGone,
            },
        }
        state.in_flight = true;
        Begin::Deliver
    }

    /// Releases the slot after one event of `generation` and applies the
    /// device's result. Returns whether the slot takes more events this pass.
    fn end(&self, shared: &Shared, generation: u64, result: Result<(), DeviceError>) -> bool {
        // The status bit is set while the event still counts as in flight, so
        // a `stop` waiting for it, and the device reset after that, come later.
        if let Err(DeviceError::NeedsReset(reason)) = result {
            tracing::warn!(device = self.name, reason, "virtio device needs a reset");
            self.interrupt.set_needs_reset();
            self.interrupt.raise_config();
        }
        let mut state = self.lock();
        state.in_flight = false;
        let current = state.generation == generation;
        let mut failed = None;
        match result {
            Ok(()) => {}
            Err(DeviceError::Unsupported(reason)) => {
                tracing::warn!(
                    device = self.name,
                    reason,
                    "unsupported virtio device event"
                );
            }
            Err(DeviceError::NeedsReset(_)) => {
                if current && matches!(state.phase, Phase::Running | Phase::Pausing) {
                    state.phase = Phase::Halted;
                    Self::stop_sources(&mut state);
                }
            }
            Err(DeviceError::Fatal(reason)) => {
                if current && state.phase != Phase::Failed {
                    self.close(&mut state, &shared.registry, Phase::Failed);
                    failed = Some(reason);
                }
            }
        }
        let more = state.phase == Phase::Running;
        drop(state);
        self.idle.notify_all();
        if let Some(reason) = failed {
            tracing::warn!(device = self.name, reason, "virtio device failed");
            shared.sender.send(Event::DeviceFailed(Error::VirtioDevice {
                device: self.name,
                reason,
            }));
        }
        more
    }
}

/// What the runtime, its thread and its registrars share.
struct Shared {
    registry: Registry,
    waker: Arc<mio::Waker>,
    sender: EventSender,
    timeouts: Timeouts,
    /// Set by `shutdown` or a runtime failure; no generation opens afterwards.
    closed: AtomicBool,
    slots: Mutex<Vec<Arc<Slot>>>,
    /// The poller, until the thread takes it.
    poll: Mutex<Option<Poll>>,
}

impl Shared {
    fn slots(&self) -> Vec<Arc<Slot>> {
        lock(&self.slots).clone()
    }
}

/// The worker thread's life.
enum Thread {
    /// No device has started yet.
    Idle,
    /// The thread runs; `exited` disconnects once it returns or unwinds.
    Running {
        handle: JoinHandle<()>,
        exited: mpsc::Receiver<()>,
    },
    /// Joined and quiesced; caches the first failed device and reason.
    Joined(Option<(&'static str, &'static str)>),
}

/// Serializes runtime-wide lifecycle transitions (`start`, `pause`, `resume`, `shutdown`).
struct Lifecycle {
    thread: Thread,
    paused: bool,
}

/// One poller and one thread for every device.
pub(crate) struct SharedRuntime {
    shared: Arc<Shared>,
    lifecycle: Mutex<Lifecycle>,
}

impl SharedRuntime {
    /// Creates the poller and its waker; the thread starts with the first
    /// device. A device or runtime failure ends the VM through `sender`.
    pub(crate) fn new(sender: EventSender, timeouts: Timeouts) -> io::Result<Self> {
        let poll = Poll::new()?;
        let registry = poll.registry().try_clone()?;
        let waker = Arc::new(mio::Waker::new(poll.registry(), WAKE)?);
        Ok(Self {
            shared: Arc::new(Shared {
                registry,
                waker,
                sender,
                timeouts,
                closed: AtomicBool::new(false),
                slots: Mutex::new(Vec::new()),
                poll: Mutex::new(Some(poll)),
            }),
            lifecycle: Mutex::new(Lifecycle {
                thread: Thread::Idle,
                paused: false,
            }),
        })
    }

    fn slot(&self, slot: SlotId) -> Arc<Slot> {
        let slots = lock(&self.shared.slots);
        Arc::clone(
            slots
                .get(slot.0 as usize)
                .expect("a slot id from this runtime"),
        )
    }

    /// Starts the worker thread unless it runs already. Caller must hold `self.lifecycle`.
    fn ensure_thread_locked(&self, lifecycle: &mut Lifecycle) -> Result<(), DeviceError> {
        match lifecycle.thread {
            Thread::Running { .. } => return Ok(()),
            Thread::Joined(_) => return Err(SHUT_DOWN),
            Thread::Idle => {}
        }
        let shared = Arc::clone(&self.shared);
        let (exit, exited) = mpsc::channel::<()>();
        let spawned = thread::Builder::new()
            .name("virtio-worker".into())
            .spawn(move || {
                // Dropped when the thread returns or unwinds, which tells
                // `shutdown` that it exited.
                let _exit = exit;
                run(&shared);
            });
        match spawned {
            Ok(handle) => {
                lifecycle.thread = Thread::Running { handle, exited };
                Ok(())
            }
            Err(error) => {
                tracing::warn!(%error, "starting the virtio worker thread failed");
                // The device error carries no cause, so send the OS error first.
                self.shared
                    .sender
                    .send(Event::DeviceFailed(Error::VirtioWorker(error)));
                Err(DeviceError::Fatal("virtio workers start"))
            }
        }
    }

    /// Attempts every device once; failures do not prevent later cleanup.
    fn quiesce_devices(&self) -> Option<(&'static str, &'static str)> {
        let mut first_failure = None;
        for slot in self.shared.slots() {
            if let Err(error) = slot.quiesce() {
                tracing::warn!(device = slot.name, %error, "virtio shutdown quiesce failed");
                let (DeviceError::Unsupported(reason)
                | DeviceError::NeedsReset(reason)
                | DeviceError::Fatal(reason)) = error;
                first_failure.get_or_insert((slot.name, reason));
            }
        }
        first_failure
    }
}

impl WorkerRuntime for SharedRuntime {
    fn add(
        &self,
        name: &'static str,
        device: Arc<Mutex<dyn VirtioDevice>>,
        interrupt: Arc<dyn VirtioInterrupt>,
    ) -> SlotId {
        let can_pause = device
            .lock()
            .expect("a virtio device lock is poisoned")
            .supports_pause();
        let mut slots = lock(&self.shared.slots);
        let id = u32::try_from(slots.len()).expect("fewer than 2^32 virtio devices");
        slots.push(Arc::new(Slot {
            id,
            name,
            can_pause,
            device,
            interrupt,
            kicks: AtomicU32::new(0),
            state: Mutex::new(SlotState {
                phase: Phase::Stopped,
                generation: 0,
                in_flight: false,
                next_source: 0,
                sources: HashMap::new(),
            }),
            idle: Condvar::new(),
        }));
        SlotId(id)
    }

    fn prepare(&self, slot: SlotId) -> Result<WorkerContext, DeviceError> {
        let slot = self.slot(slot);
        let mut state = slot.lock();
        // `shutdown` sets the flag before it sweeps the slots under their locks.
        if self.shared.closed.load(Ordering::SeqCst) {
            return Err(SHUT_DOWN);
        }
        match state.phase {
            Phase::Stopped => {}
            Phase::Failed => return Err(FAILED),
            _ => return Err(DeviceError::Fatal("virtio worker is already open")),
        }
        state.phase = Phase::Prepared;
        state.generation += 1;
        slot.kicks.store(0, Ordering::SeqCst);
        let events = Arc::new(Registrar {
            shared: Arc::downgrade(&self.shared),
            slot: Arc::downgrade(&slot),
            generation: state.generation,
        });
        let waker = Arc::clone(&self.shared.waker);
        Ok(WorkerContext {
            events,
            waker: Arc::new(move || wake(&waker)),
        })
    }

    fn start(&self, slot: SlotId) -> Result<(), DeviceError> {
        let slot = self.slot(slot);
        let mut lifecycle = lock(&self.lifecycle);
        if self.shared.closed.load(Ordering::SeqCst) {
            return Err(SHUT_DOWN);
        }
        self.ensure_thread_locked(&mut lifecycle)?;
        let mut state = slot.lock();
        if self.shared.closed.load(Ordering::SeqCst) {
            return Err(SHUT_DOWN);
        }
        if state.phase != Phase::Prepared {
            return Err(DeviceError::Fatal("virtio worker is not prepared"));
        }
        state.phase = if lifecycle.paused {
            Phase::Paused
        } else {
            Phase::Running
        };
        for registered in state.sources.values_mut() {
            registered.source.worker_started();
        }
        let wake_worker = !lifecycle.paused;
        drop(state);
        drop(lifecycle);
        if wake_worker {
            // Readiness marked while the slot was prepared runs in the next pass.
            wake(&self.shared.waker);
        }
        Ok(())
    }

    fn kick(&self, slot: SlotId, index: u16) {
        if usize::from(index) >= MAX_QUEUES {
            tracing::debug!(index, "ignoring a kick past the last queue");
            return;
        }
        let bit = 1_u32 << index;
        if self.slot(slot).kicks.fetch_or(bit, Ordering::SeqCst) & bit == 0 {
            wake(&self.shared.waker);
        }
    }

    fn stop(&self, slot: SlotId) -> Result<(), DeviceError> {
        let slot = self.slot(slot);
        let mut state = slot.lock();
        match state.phase {
            Phase::Stopped => return Ok(()),
            Phase::Failed => return Err(FAILED),
            Phase::Prepared | Phase::Paused | Phase::Halted => {
                slot.close(&mut state, &self.shared.registry, Phase::Stopped);
                return Ok(());
            }
            Phase::Running | Phase::Pausing | Phase::Stopping => state.phase = Phase::Stopping,
        }
        Slot::stop_sources(&mut state);
        let (mut state, wait) = slot
            .idle
            .wait_timeout_while(state, self.shared.timeouts.stop, |state| state.in_flight)
            .unwrap_or_else(PoisonError::into_inner);
        if wait.timed_out() {
            tracing::warn!(
                device = slot.name,
                "a virtio device event outlived the stop timeout"
            );
            slot.close(&mut state, &self.shared.registry, Phase::Failed);
            return Err(DeviceError::Fatal("virtio worker stop timed out"));
        }
        if state.phase == Phase::Failed {
            return Err(FAILED);
        }
        slot.close(&mut state, &self.shared.registry, Phase::Stopped);
        Ok(())
    }

    fn cancel_prepare(&self, slot: SlotId) {
        let slot = self.slot(slot);
        let mut state = slot.lock();
        if state.phase == Phase::Prepared {
            slot.close(&mut state, &self.shared.registry, Phase::Stopped);
        }
    }

    fn pending_kicks(&self, slot: SlotId) -> Result<u32, SnapshotError> {
        Ok(self.slot(slot).kicks.load(Ordering::SeqCst))
    }

    #[cfg(test)]
    fn is_pausing(&self, device: &str) -> bool {
        self.shared
            .slots()
            .iter()
            .any(|slot| slot.name == device && slot.lock().phase == Phase::Pausing)
    }

    #[cfg(test)]
    fn is_stopping(&self, device: &str) -> bool {
        self.shared
            .slots()
            .iter()
            .any(|slot| slot.name == device && slot.lock().phase == Phase::Stopping)
    }

    fn shutdown(&self) -> Result<(), ShutdownError> {
        let mut lifecycle = lock(&self.lifecycle);
        self.shared.closed.store(true, Ordering::SeqCst);
        for slot in self.shared.slots() {
            let mut state = slot.lock();
            if state.phase != Phase::Failed {
                slot.close(&mut state, &self.shared.registry, Phase::Stopped);
            }
        }
        let failure = match std::mem::replace(&mut lifecycle.thread, Thread::Joined(None)) {
            Thread::Joined(failure) => failure,
            pending => {
                if let Thread::Running { handle, exited } = pending {
                    wake(&self.shared.waker);
                    match exited.recv_timeout(self.shared.timeouts.shutdown) {
                        Err(RecvTimeoutError::Timeout) => {
                            lifecycle.thread = Thread::Running { handle, exited };
                            return Err(ShutdownError::Join(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "the virtio worker thread did not stop in time",
                            )));
                        }
                        Ok(()) | Err(RecvTimeoutError::Disconnected) => {
                            // A thread that panicked reported it before it ended.
                            let _ = handle.join();
                        }
                    }
                }
                self.quiesce_devices()
            }
        };
        lifecycle.thread = Thread::Joined(failure);
        match failure {
            Some((device, reason)) => Err(ShutdownError::Quiesce { device, reason }),
            None => Ok(()),
        }
    }

    fn pause(&self) -> Result<(), PauseError> {
        let mut lifecycle = lock(&self.lifecycle);
        if self.shared.closed.load(Ordering::SeqCst)
            || matches!(lifecycle.thread, Thread::Joined(_))
        {
            return Err(PauseError::ShutDown);
        }
        if lifecycle.paused {
            return Err(PauseError::InvalidState(
                "virtio workers are already paused",
            ));
        }
        let slots = self.shared.slots();
        for slot in &slots {
            if !slot.can_pause {
                return Err(PauseError::Unsupported { device: slot.name });
            }
        }

        // Pass 1: reject failed slots, move Running slots to Pausing, and track
        // Stopping slots with an in-flight callback so Pass 2 waits within the
        // shared stop deadline instead of blocking Pass 3 on slot.device.lock().
        let mut pausing = Vec::new();
        for slot in &slots {
            let mut state = slot.lock();
            match state.phase {
                Phase::Failed => {
                    drop(state);
                    rollback_paused_slots(&slots, &self.shared.waker);
                    return Err(PauseError::Device {
                        device: slot.name,
                        reason: "virtio worker failed",
                    });
                }
                Phase::Running => {
                    state.phase = Phase::Pausing;
                    pausing.push(Arc::clone(slot));
                }
                Phase::Stopping if state.in_flight => {
                    pausing.push(Arc::clone(slot));
                }
                _ => {}
            }
        }

        // Pass 2: wait for any in-flight event up to the shared stop deadline.
        let deadline = Instant::now() + self.shared.timeouts.stop;
        for slot in &pausing {
            let mut state = slot.lock();
            if state.in_flight
                && let Some(remaining) = deadline.checked_duration_since(Instant::now())
            {
                let (next_state, _) = slot
                    .idle
                    .wait_timeout_while(state, remaining, |s| s.in_flight)
                    .unwrap_or_else(PoisonError::into_inner);
                state = next_state;
            }
            if state.in_flight {
                drop(state);
                rollback_paused_slots(&slots, &self.shared.waker);
                return Err(PauseError::Timeout { device: slot.name });
            }
            match state.phase {
                Phase::Pausing => state.phase = Phase::Paused,
                Phase::Failed => {
                    drop(state);
                    rollback_paused_slots(&slots, &self.shared.waker);
                    return Err(PauseError::Device {
                        device: slot.name,
                        reason: "virtio worker failed",
                    });
                }
                Phase::Stopped
                | Phase::Prepared
                | Phase::Running
                | Phase::Paused
                | Phase::Halted
                | Phase::Stopping => {}
            }
        }

        // Pass 3: quiesce every device without holding any slot.state lock.
        for (idx, slot) in slots.iter().enumerate() {
            if let Err(error) = slot.quiesce() {
                let pause_error = match error {
                    DeviceError::Unsupported(reason) => {
                        tracing::warn!(
                            device = slot.name,
                            reason,
                            "virtio device quiesce is unsupported"
                        );
                        PauseError::Unsupported { device: slot.name }
                    }
                    other => {
                        let reason = handle_device_hook_failure(&self.shared, slot, other);
                        PauseError::Device {
                            device: slot.name,
                            reason,
                        }
                    }
                };
                let mut rollback_error = None;
                for prev in &slots[..idx] {
                    let skip = matches!(prev.lock().phase, Phase::Failed | Phase::Halted);
                    if !skip && let Err(resume_error) = prev.resume_device() {
                        let reason = handle_device_hook_failure(&self.shared, prev, resume_error);
                        rollback_error.get_or_insert(PauseError::Device {
                            device: prev.name,
                            reason,
                        });
                    }
                }
                rollback_paused_slots(&slots, &self.shared.waker);
                return Err(match (pause_error, rollback_error) {
                    (PauseError::Unsupported { .. }, Some(rollback_err)) => rollback_err,
                    (primary, _) => primary,
                });
            }
        }

        lifecycle.paused = true;
        Ok(())
    }

    fn resume(&self) -> Result<(), PauseError> {
        let mut lifecycle = lock(&self.lifecycle);
        if self.shared.closed.load(Ordering::SeqCst)
            || matches!(lifecycle.thread, Thread::Joined(_))
        {
            return Err(PauseError::ShutDown);
        }
        if !lifecycle.paused {
            return Err(PauseError::InvalidState("virtio workers are not paused"));
        }
        let slots = self.shared.slots();
        let mut first_error = None;
        for slot in &slots {
            let skip = matches!(slot.lock().phase, Phase::Failed | Phase::Halted);
            if skip {
                continue;
            }
            if let Err(error) = slot.resume_device() {
                let reason = handle_device_hook_failure(&self.shared, slot, error);
                first_error.get_or_insert(PauseError::Device {
                    device: slot.name,
                    reason,
                });
            }
        }
        for slot in &slots {
            let mut state = slot.lock();
            if state.phase == Phase::Paused {
                state.phase = Phase::Running;
            }
        }
        lifecycle.paused = false;
        wake(&self.shared.waker);
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

impl Drop for SharedRuntime {
    fn drop(&mut self) {
        // `Vm` shuts its workers down itself; this stops the thread of a
        // runtime dropped without that.
        if let Err(error) = self.shutdown() {
            tracing::warn!(%error, "the virtio workers did not shut down");
        }
    }
}

/// One generation's registrar. It holds weak references, so a device that
/// keeps it keeps neither its slot nor the runtime alive.
struct Registrar {
    shared: Weak<Shared>,
    slot: Weak<Slot>,
    generation: u64,
}

impl EventRegistrar for Registrar {
    fn register(&self, mut source: Box<dyn EventSource>) -> Result<SourceId, EventError> {
        let (Some(shared), Some(slot)) = (self.shared.upgrade(), self.slot.upgrade()) else {
            return Err(EventError::Closed);
        };
        let mut state = slot.lock();
        if !state.is_open(self.generation) {
            return Err(EventError::Closed);
        }
        let id = SourceId(state.next_source);
        state.next_source =
            id.0.checked_add(1)
                .ok_or(EventError::Register(io::ErrorKind::OutOfMemory))?;
        // The slot lock is held across both steps, so the thread marks the
        // readiness only once the entry exists, and a refused source leaves
        // nothing behind.
        shared
            .registry
            .register(source.as_source(), token(slot.id, id), Interest::READABLE)
            .map_err(|error| EventError::Register(error.kind()))?;
        state.sources.insert(
            id,
            Registered {
                source,
                ready: false,
            },
        );
        Ok(id)
    }

    fn deregister(&self, id: SourceId) {
        let (Some(shared), Some(slot)) = (self.shared.upgrade(), self.slot.upgrade()) else {
            return;
        };
        let mut state = slot.lock();
        if !state.is_open(self.generation) {
            return;
        }
        if let Some(mut registered) = state.sources.remove(&id)
            && let Err(error) = shared.registry.deregister(registered.source.as_source())
        {
            tracing::debug!(device = slot.name, %error, "deregistering a virtio source failed");
        }
    }
}

/// Locks one of the runtime's own mutexes. Like the crate's other
/// coordination locks, it stays usable after a panic poisoned it.
fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The poller token of source `id` in slot `slot`.
fn token(slot: u32, id: SourceId) -> Token {
    Token(((slot as usize) << 32) | id.0 as usize)
}

/// The slot index and source id a source token packs.
fn source_of(token: Token) -> (usize, SourceId) {
    (token.0 >> 32, SourceId(token.0 as u32))
}

/// Wakes the worker thread. A failed wake-up is logged; the thread's recheck
/// still finds the work.
fn wake(waker: &mio::Waker) {
    if let Err(error) = waker.wake() {
        tracing::warn!(%error, "waking the virtio workers failed; the work waits for the recheck");
    }
}

/// Restores `Pausing`/`Paused` slots to `Running` and wakes the worker thread.
fn rollback_paused_slots(slots: &[Arc<Slot>], waker: &mio::Waker) {
    for slot in slots {
        let mut state = slot.lock();
        if matches!(state.phase, Phase::Pausing | Phase::Paused) {
            state.phase = Phase::Running;
        }
    }
    wake(waker);
}

/// Classifies a `quiesce` or `resume` hook failure, updates slot phase, and
/// emits `Event::DeviceFailed` on fatal errors. Caller must not hold `slot.state`.
///
/// `DeviceError::Unsupported` from `quiesce` is handled as non-fatal
/// `PauseError::Unsupported` by [`SharedRuntime::pause`] before reaching this
/// helper; `DeviceError::Unsupported` from `resume` (including rollback
/// `resume`) is fatal here because the device was already quiesced and could
/// not re-arm, so returning its slot to `Running` would violate device state.
fn handle_device_hook_failure(shared: &Shared, slot: &Slot, error: DeviceError) -> &'static str {
    match error {
        DeviceError::NeedsReset(reason) => {
            tracing::warn!(device = slot.name, reason, "virtio device needs a reset");
            slot.interrupt.set_needs_reset();
            slot.interrupt.raise_config();
            let mut state = slot.lock();
            if matches!(
                state.phase,
                Phase::Prepared | Phase::Running | Phase::Pausing | Phase::Paused
            ) {
                state.phase = Phase::Halted;
                Slot::stop_sources(&mut state);
            }
            reason
        }
        DeviceError::Fatal(reason) | DeviceError::Unsupported(reason) => {
            let mut state = slot.lock();
            let should_send = state.phase != Phase::Failed;
            if should_send {
                slot.close(&mut state, &shared.registry, Phase::Failed);
            }
            drop(state);
            if should_send {
                tracing::warn!(device = slot.name, reason, "virtio device failed");
                shared.sender.send(Event::DeviceFailed(Error::VirtioDevice {
                    device: slot.name,
                    reason,
                }));
            }
            reason
        }
    }
}

/// The worker thread: serves until shutdown and turns a failure of its own
/// into one `DeviceFailed` event.
fn run(shared: &Shared) {
    let error = match panic::catch_unwind(AssertUnwindSafe(|| serve(shared))) {
        Ok(Ok(())) => return,
        Ok(Err(error)) => error,
        Err(_) => io::Error::other("the virtio worker thread panicked"),
    };
    tracing::warn!(%error, "the virtio workers failed");
    shared.closed.store(true, Ordering::SeqCst);
    for slot in shared.slots() {
        let mut state = slot.lock();
        state.in_flight = false;
        if state.phase != Phase::Failed {
            slot.close(&mut state, &shared.registry, Phase::Failed);
        }
        drop(state);
        slot.idle.notify_all();
    }
    shared
        .sender
        .send(Event::DeviceFailed(Error::VirtioWorker(error)));
}

/// Polls and delivers events until shutdown.
fn serve(shared: &Shared) -> io::Result<()> {
    let mut poll = lock(&shared.poll)
        .take()
        .ok_or_else(|| io::Error::other("the virtio workers poller is gone"))?;
    let mut events = Events::with_capacity(EVENT_CAPACITY);
    loop {
        // The recheck finds kicks whose wake-up failed.
        match poll.poll(&mut events, Some(RECHECK)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
        if shared.closed.load(Ordering::SeqCst) {
            return Ok(());
        }
        let slots = shared.slots();
        for event in &events {
            if event.token() == WAKE {
                continue;
            }
            let (index, id) = source_of(event.token());
            if let Some(slot) = slots.get(index)
                && let Some(registered) = slot.lock().sources.get_mut(&id)
            {
                registered.ready = true;
            }
        }
        for slot in &slots {
            if shared.closed.load(Ordering::SeqCst) {
                return Ok(());
            }
            serve_slot(shared, slot);
        }
    }
}

/// Delivers one slot's kicks, then its ready sources, while it keeps running.
fn serve_slot(shared: &Shared, slot: &Slot) {
    let (generation, kicks, ready) = {
        let state = slot.lock();
        if state.phase != Phase::Running {
            return;
        }
        let mut ready: Vec<SourceId> = state
            .sources
            .iter()
            .filter(|(_, registered)| registered.ready)
            .map(|(&id, _)| id)
            .collect();
        ready.sort_unstable_by_key(|id| id.0);
        // Read under the lock; each bit is cleared individually in `Slot::begin`
        // so a mid-pass pause does not drop remaining kicks.
        (state.generation, slot.kicks.load(Ordering::SeqCst), ready)
    };
    let queues = (0..MAX_QUEUES as u16).filter(|&index| kicks & (1_u32 << index) != 0);
    for index in queues {
        if !dispatch(shared, slot, generation, EventTrigger::Kick(index)) {
            return;
        }
    }
    for id in ready {
        if !dispatch(shared, slot, generation, EventTrigger::Source(id)) {
            return;
        }
    }
}

/// Delivers `trigger` of `generation`. Returns whether the slot takes more
/// events this pass.
fn dispatch(shared: &Shared, slot: &Slot, generation: u64, trigger: EventTrigger) -> bool {
    let event = trigger.into_event();
    // The device lock is taken inside `catch_unwind`, so a panic in `on_event`
    // unwinds through the guard and poisons it.
    let caught = panic::catch_unwind(AssertUnwindSafe(|| {
        let (mut device, poisoned) = match slot.device.lock() {
            Ok(device) => (device, false),
            Err(error) => (error.into_inner(), true),
        };
        match slot.begin(generation, trigger) {
            Begin::Deliver if poisoned => {
                Delivery::Ran(Err(DeviceError::Fatal("device lock is poisoned")))
            }
            Begin::Deliver => Delivery::Ran(device.on_event(event)),
            Begin::Stopped => Delivery::Skipped { more: false },
            Begin::SourceGone => Delivery::Skipped { more: true },
        }
    }));
    match caught {
        Ok(Delivery::Ran(result)) => slot.end(shared, generation, result),
        Ok(Delivery::Skipped { more }) => more,
        Err(_) => slot.end(
            shared,
            generation,
            Err(DeviceError::Fatal("on_event panicked")),
        ),
    }
}
