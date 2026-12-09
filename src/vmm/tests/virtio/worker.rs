// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! The virtio workers: delivery on the shared thread, kick coalescing, worker
//! generations, backend sources, device and runtime failures, stop and
//! shutdown timeouts, and the runtime seam the transport drives.

#![cfg(unix)]

use std::{
    collections::VecDeque,
    io::{self, Read as _, Write as _},
    os::fd::AsRawFd as _,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU8, Ordering},
        mpsc,
    },
    thread::{self, ThreadId},
    time::{Duration, Instant},
};

use mio::{
    Interest, Registry, Token,
    event::Source,
    unix::{SourceFd, pipe},
};
use virtio_queue::{Queue, QueueT as _};
use vm_memory::GuestAddress;

use super::{
    PauseError, SharedRuntime, ShutdownError, SlotId, Timeouts, VirtioWorkers, WorkerRuntime,
};
use crate::{
    bus::BusDevice,
    error::Error,
    events::{Event, EventLoop, EventSender},
    irq::IrqLine,
    memory::GuestMemoryMmap,
    mock_vm::MockVm,
    virtio::{
        ActivationContext, DeviceError, DeviceEvent, DeviceSpec, EventError, EventRegistrar,
        EventSource, FeatureError, NEEDS_RESET, SnapshotSupport, SourceId, VirtioDevice,
        VirtioInterrupt, WorkerContext, WorkerControl,
        interrupt::MmioInterrupt,
        mmio::{MmioResources, MmioTransport},
        queue::VirtQueues,
    },
};

/// How long a test waits for something that must happen.
const WAIT: Duration = Duration::from_secs(10);
/// How long a test waits to show that something blocked does not finish.
const BLOCKED: Duration = Duration::from_millis(50);
/// Short runtime timeouts, so the timeout paths run quickly.
const SHORT: Timeouts = Timeouts {
    stop: Duration::from_millis(200),
    shutdown: Duration::from_millis(400),
};

const QUEUES: &[u16] = &[8, 8, 8];

/// What a probe does with one event.
type Hook = Box<dyn FnMut(&ActivationContext, DeviceEvent) -> Result<(), DeviceError> + Send>;
type QuiesceHook = Box<dyn FnMut() -> Result<(), DeviceError> + Send>;

fn ok() -> Hook {
    Box::new(|_, _| Ok(()))
}

fn wait_until(predicate: impl Fn() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !predicate() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for worker phase"
        );
        thread::sleep(Duration::from_millis(1));
    }
}

/// The events a probe saw, in order, with the thread that delivered each.
#[derive(Default)]
struct Seen {
    events: Mutex<Vec<(DeviceEvent, ThreadId, Option<String>)>>,
    changed: Condvar,
}

impl Seen {
    fn push(&self, event: DeviceEvent) {
        let current = thread::current();
        let name = current.name().map(str::to_owned);
        self.events
            .lock()
            .unwrap()
            .push((event, current.id(), name));
        self.changed.notify_all();
    }

    /// Waits until `count` events arrived and returns every event so far.
    fn wait_for(&self, count: usize) -> Vec<DeviceEvent> {
        let events = self.events.lock().unwrap();
        let (events, wait) = self
            .changed
            .wait_timeout_while(events, WAIT, |events| events.len() < count)
            .unwrap();
        assert!(
            !wait.timed_out(),
            "{} of {count} events arrived: {:?}",
            events.len(),
            *events
        );
        events.iter().map(|(event, _, _)| *event).collect()
    }

    fn events(&self) -> Vec<DeviceEvent> {
        let events = self.events.lock().unwrap();
        events.iter().map(|(event, _, _)| *event).collect()
    }

    fn threads(&self) -> Vec<(ThreadId, Option<String>)> {
        let events = self.events.lock().unwrap();
        events
            .iter()
            .map(|(_, id, name)| (*id, name.clone()))
            .collect()
    }
}

/// Holds `on_event` until the test opens it.
#[derive(Default)]
struct Gate {
    state: Mutex<(usize, bool)>,
    changed: Condvar,
}

impl Gate {
    /// The device side: counts the entry, then waits for the gate to open.
    fn pass(&self) {
        let mut state = self.state.lock().unwrap();
        state.0 += 1;
        self.changed.notify_all();
        let (_state, _) = self
            .changed
            .wait_timeout_while(state, WAIT, |state| !state.1)
            .unwrap();
    }

    fn wait_entered(&self, count: usize) {
        let state = self.state.lock().unwrap();
        let (_state, wait) = self
            .changed
            .wait_timeout_while(state, WAIT, |state| state.0 < count)
            .unwrap();
        assert!(!wait.timed_out(), "the device never reached the gate");
    }

    fn open(&self) {
        self.state.lock().unwrap().1 = true;
        self.changed.notify_all();
    }
}

/// A device that records its events and runs a hook on each.
struct Probe {
    spec: DeviceSpec,
    seen: Arc<Seen>,
    hook: Hook,
    ctx: Option<ActivationContext>,
    /// Results of the next activations, in order; `Ok` once empty.
    activations: VecDeque<Result<(), DeviceError>>,
    resets: usize,
    quiesces: usize,
    resumes: usize,
    supports_pause: Option<bool>,
    shutdown_hook: Option<QuiesceHook>,
    resume_hook: Option<QuiesceHook>,
    lifecycle_log: Option<Arc<Mutex<Vec<&'static str>>>>,
}

impl VirtioDevice for Probe {
    fn spec(&self) -> &DeviceSpec {
        &self.spec
    }

    fn supports_pause(&self) -> bool {
        self.supports_pause
            .unwrap_or(self.spec.snapshot == SnapshotSupport::Stopped)
    }

    fn set_features(&mut self, _negotiated: u64) -> Result<(), FeatureError> {
        Ok(())
    }

    fn read_config(&mut self, _offset: u64, _data: &mut [u8]) -> Result<(), DeviceError> {
        Ok(())
    }

    fn write_config(&mut self, _offset: u64, _data: &[u8]) -> Result<(), DeviceError> {
        Ok(())
    }

    fn activate(&mut self, ctx: ActivationContext) -> Result<(), DeviceError> {
        self.ctx = Some(ctx);
        self.activations.pop_front().unwrap_or(Ok(()))
    }

    fn reset(&mut self) -> Result<(), DeviceError> {
        self.ctx = None;
        self.resets += 1;
        Ok(())
    }

    /// Runs the hook, then records the event, so a test that sees the event
    /// also sees what the hook did.
    fn on_event(&mut self, event: DeviceEvent) -> Result<(), DeviceError> {
        if let Some(log) = &self.lifecycle_log {
            log.lock().unwrap().push("on_event");
        }
        let ctx = self
            .ctx
            .as_ref()
            .expect("events reach only an activated device");
        let result = (self.hook)(ctx, event);
        self.seen.push(event);
        result
    }

    fn quiesce(&mut self) -> Result<(), DeviceError> {
        self.quiesces += 1;
        if let Some(log) = &self.lifecycle_log {
            log.lock().unwrap().push("quiesce");
        }
        self.shutdown_hook.as_mut().map_or(Ok(()), |hook| hook())
    }

    fn resume(&mut self) -> Result<(), DeviceError> {
        self.resumes += 1;
        if let Some(log) = &self.lifecycle_log {
            log.lock().unwrap().push("resume");
        }
        self.resume_hook.as_mut().map_or(Ok(()), |hook| hook())
    }
}

/// One probe in a runtime, driven the way the transport drives it.
struct Dev {
    device: Arc<Mutex<Probe>>,
    seen: Arc<Seen>,
    interrupt: Arc<MmioInterrupt>,
    worker: Arc<dyn WorkerControl>,
    sender: EventSender,
}

impl Dev {
    /// Prepares a generation, activates the probe with it and starts it, as
    /// the transport does at DRIVER_OK, and returns the generation's
    /// registrar.
    fn start(&self) -> Arc<dyn EventRegistrar> {
        let ctx = self.worker.prepare().expect("prepare a generation");
        let events = Arc::clone(&ctx.events);
        self.activate(ctx);
        self.worker.start().expect("start the generation");
        events
    }

    fn activate(&self, ctx: WorkerContext) {
        let interrupt: Arc<dyn VirtioInterrupt> = self.interrupt.clone();
        let activation = activation(ctx, interrupt, self.sender.clone());
        self.device.lock().unwrap().activate(activation).unwrap();
    }
}

/// A status handle whose `device_status` call simulates a driver write that
/// lands after the worker's read, which the old read-modify-write dropped.
#[derive(Default)]
struct RaceInterrupt {
    status: AtomicU8,
}

const DRIVER_BIT: u8 = 0x1;

impl RaceInterrupt {
    fn raw(&self) -> u8 {
        self.status.load(Ordering::SeqCst)
    }
}

impl VirtioInterrupt for RaceInterrupt {
    fn raise(&self) {}

    fn interrupt_status(&self) -> u8 {
        0
    }

    fn ack_interrupt(&self, _bits: u8) {}

    fn config_generation(&self) -> u8 {
        0
    }

    fn raise_config(&self) {}

    fn device_status(&self) -> u8 {
        let seen = self.status.load(Ordering::SeqCst);
        self.status.fetch_or(DRIVER_BIT, Ordering::SeqCst);
        seen
    }

    fn set_device_status(&self, status: u8) {
        self.status.store(status, Ordering::SeqCst);
    }

    fn set_needs_reset(&self) {
        self.status
            .fetch_or(DRIVER_BIT | NEEDS_RESET, Ordering::SeqCst);
    }
}

/// A runtime with short timeouts and the event loop its failures reach.
struct Rig {
    runtime: Arc<SharedRuntime>,
    workers: VirtioWorkers,
    events: EventLoop,
}

impl Rig {
    fn new() -> Self {
        Self::with_timeouts(SHORT)
    }

    fn with_timeouts(timeouts: Timeouts) -> Self {
        let events = EventLoop::new().unwrap();
        let runtime = Arc::new(SharedRuntime::new(events.sender(), timeouts).unwrap());
        let workers = VirtioWorkers::with_runtime(runtime.clone());
        Self {
            runtime,
            workers,
            events,
        }
    }

    fn device(&self, name: &'static str, hook: Hook) -> Dev {
        self.device_with_shutdown(name, hook, None)
    }

    fn device_with_shutdown(
        &self,
        name: &'static str,
        hook: Hook,
        shutdown_hook: Option<QuiesceHook>,
    ) -> Dev {
        self.device_with_spec(spec(name), hook, shutdown_hook)
    }

    fn device_with_spec(
        &self,
        device_spec: DeviceSpec,
        hook: Hook,
        shutdown_hook: Option<QuiesceHook>,
    ) -> Dev {
        self.device_with_pause(device_spec, None, hook, shutdown_hook)
    }

    fn device_with_pause(
        &self,
        device_spec: DeviceSpec,
        supports_pause: Option<bool>,
        hook: Hook,
        shutdown_hook: Option<QuiesceHook>,
    ) -> Dev {
        let seen = Arc::new(Seen::default());
        let device = Arc::new(Mutex::new(Probe {
            spec: device_spec,
            seen: Arc::clone(&seen),
            hook,
            ctx: None,
            activations: VecDeque::new(),
            resets: 0,
            quiesces: 0,
            resumes: 0,
            supports_pause,
            shutdown_hook,
            resume_hook: None,
            lifecycle_log: None,
        }));
        let interrupt = Arc::new(MmioInterrupt::new(IrqLine::new(Arc::new(MockVm::new()), 5)));
        let shared: Arc<Mutex<dyn VirtioDevice>> = device.clone();
        let worker = self
            .workers
            .add(shared, Arc::clone(&interrupt) as Arc<dyn VirtioInterrupt>);
        Dev {
            device,
            seen,
            interrupt,
            worker,
            sender: self.events.sender(),
        }
    }

    /// The next event that ends the VM; fails the test if none arrives.
    fn failure(&mut self) -> Event {
        self.events
            .wait(Some(WAIT))
            .unwrap()
            .expect("a failure ends the VM")
    }

    /// Asserts that no further event has ended the VM.
    fn no_failure(&mut self) {
        let event = self.events.wait(Some(Duration::ZERO)).unwrap();
        assert!(event.is_none(), "unexpected event: {event:?}");
    }
}

fn spec(name: &'static str) -> DeviceSpec {
    DeviceSpec {
        device_id: 1,
        name,
        features: 0,
        config_len: 0,
        queue_max: QUEUES,
        snapshot: SnapshotSupport::Stopped,
    }
}

fn activation(
    worker: WorkerContext,
    interrupt: Arc<dyn VirtioInterrupt>,
    sender: EventSender,
) -> ActivationContext {
    let memory = Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x10000)]).unwrap());
    let queues = QUEUES.iter().map(|&max| Queue::new(max).unwrap()).collect();
    let queues =
        VirtQueues::prepare(queues, QUEUES, false, false, Arc::clone(&memory).into()).unwrap();
    ActivationContext {
        memory: memory.into(),
        queues,
        interrupt,
        events: worker.events,
        waker: worker.waker,
        sender,
    }
}

fn kick(index: u16) -> DeviceEvent {
    DeviceEvent::QueueKick(index)
}

/// Runs `f` on another thread and returns the receiver of its result.
fn spawn<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> mpsc::Receiver<T> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx
}

/// A pipe's read end as a backend source. It records registration,
/// deregistration and drop, and refuses registration when asked to.
struct PipeSource {
    receiver: Arc<pipe::Receiver>,
    log: Arc<Mutex<Vec<&'static str>>>,
    refuse: bool,
}

impl EventSource for PipeSource {
    fn as_source(&mut self) -> &mut dyn Source {
        self
    }
}

impl Source for PipeSource {
    fn register(
        &mut self,
        registry: &Registry,
        token: Token,
        interests: Interest,
    ) -> io::Result<()> {
        if self.refuse {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
        }
        self.log.lock().unwrap().push("register");
        SourceFd(&self.receiver.as_raw_fd()).register(registry, token, interests)
    }

    fn reregister(
        &mut self,
        registry: &Registry,
        token: Token,
        interests: Interest,
    ) -> io::Result<()> {
        SourceFd(&self.receiver.as_raw_fd()).reregister(registry, token, interests)
    }

    fn deregister(&mut self, registry: &Registry) -> io::Result<()> {
        self.log.lock().unwrap().push("deregister");
        SourceFd(&self.receiver.as_raw_fd()).deregister(registry)
    }
}

impl Drop for PipeSource {
    fn drop(&mut self) {
        self.log.lock().unwrap().push("drop");
    }
}

/// A pipe whose read end a test registers and whose write end makes it ready.
struct Pipe {
    sender: pipe::Sender,
    receiver: Arc<pipe::Receiver>,
    log: Arc<Mutex<Vec<&'static str>>>,
}

impl Pipe {
    fn new() -> Self {
        let (sender, receiver) = pipe::new().unwrap();
        Self {
            sender,
            receiver: Arc::new(receiver),
            log: Arc::default(),
        }
    }

    fn source(&self) -> Box<dyn EventSource> {
        Box::new(PipeSource {
            receiver: Arc::clone(&self.receiver),
            log: Arc::clone(&self.log),
            refuse: false,
        })
    }

    fn write(&self) {
        (&self.sender).write_all(b"x").unwrap();
    }

    fn log(&self) -> Vec<&'static str> {
        self.log.lock().unwrap().clone()
    }
}

/// Reads `receiver` until it would block, as a device must on an edge.
fn drain(receiver: &pipe::Receiver) {
    let mut buf = [0u8; 64];
    loop {
        match (&*receiver).read(&mut buf) {
            Ok(0) => return,
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return,
            Err(error) => panic!("reading the pipe failed: {error}"),
        }
    }
}

#[test]
fn a_kick_runs_on_event_on_the_worker_thread() {
    let rig = Rig::new();
    let dev = rig.device("probe", ok());
    dev.start();

    dev.worker.kick(1);

    assert_eq!(dev.seen.wait_for(1), [kick(1)]);
    let threads = dev.seen.threads();
    assert_eq!(threads[0].1.as_deref(), Some("virtio-worker"));
    assert_ne!(threads[0].0, thread::current().id());
}

#[test]
fn queue_notify_reaches_on_event_through_the_transport() {
    let rig = Rig::new();
    let dev = rig.device("probe", ok());
    let mut transport = transport(&dev);

    bring_up(&mut transport);
    write(&mut transport, 0x050, 2);

    assert_eq!(dev.seen.wait_for(1), [kick(2)]);
    assert_eq!(dev.seen.threads()[0].1.as_deref(), Some("virtio-worker"));
}

#[test]
fn kicks_during_an_event_run_once_in_the_next_pass() {
    let rig = Rig::new();
    let gate = Arc::new(Gate::default());
    let first = Arc::new(AtomicBool::new(true));
    let device_gate = Arc::clone(&gate);
    let dev = rig.device(
        "probe",
        Box::new(move |_, _| {
            if first.swap(false, Ordering::SeqCst) {
                device_gate.pass();
            }
            Ok(())
        }),
    );
    dev.start();
    dev.worker.kick(0);
    gate.wait_entered(1);

    for index in [0, 0, 0, 1, 1] {
        dev.worker.kick(index);
    }
    gate.open();

    assert_eq!(dev.seen.wait_for(3), [kick(0), kick(0), kick(1)]);
    // Two marker rounds on queue 2: a duplicate of the coalesced kicks would
    // arrive before the second marker.
    dev.worker.kick(2);
    dev.seen.wait_for(4);
    dev.worker.kick(2);
    assert_eq!(
        dev.seen.wait_for(5),
        [kick(0), kick(0), kick(1), kick(2), kick(2)]
    );
}

#[test]
fn cancel_prepare_closes_the_generation_and_drops_its_kicks() {
    let rig = Rig::new();
    let dev = rig.device("probe", ok());
    let pipe = Pipe::new();
    let ctx = dev.worker.prepare().unwrap();
    let events = Arc::clone(&ctx.events);
    events.register(pipe.source()).unwrap();
    dev.worker.kick(0);
    pipe.write();

    dev.worker.cancel_prepare();

    assert_eq!(pipe.log(), ["register", "deregister", "drop"]);
    assert_eq!(
        events.register(Pipe::new().source()),
        Err(EventError::Closed)
    );
    dev.start();
    dev.worker.kick(1);
    assert_eq!(dev.seen.wait_for(1), [kick(1)]);
    dev.worker.kick(1);
    assert_eq!(dev.seen.wait_for(2), [kick(1), kick(1)]);
}

#[test]
fn a_failed_activation_retries_on_a_fresh_generation() {
    let rig = Rig::new();
    let dev = rig.device("probe", ok());
    dev.device
        .lock()
        .unwrap()
        .activations
        .push_back(Err(DeviceError::NeedsReset("test")));
    let mut transport = transport(&dev);

    bring_up(&mut transport);
    assert_ne!(status(&mut transport) & NEEDS_RESET, 0);
    write(&mut transport, 0x050, 0);
    write(&mut transport, 0x070, 0);
    bring_up(&mut transport);
    write(&mut transport, 0x050, 0);

    assert_eq!(dev.seen.wait_for(1), [kick(0)]);
}

#[test]
fn status_zero_waits_for_the_event_then_restarts_on_the_same_thread() {
    let rig = Rig::new();
    let gate = Arc::new(Gate::default());
    let device_gate = Arc::clone(&gate);
    let dev = rig.device(
        "probe",
        Box::new(move |_, event| {
            if event == kick(0) {
                device_gate.pass();
            }
            Ok(())
        }),
    );
    dev.start();
    dev.worker.kick(0);
    gate.wait_entered(1);

    let worker = Arc::clone(&dev.worker);
    let stopped = spawn(move || worker.stop());
    assert!(
        stopped.recv_timeout(BLOCKED).is_err(),
        "stop returned while an event was in flight"
    );
    gate.open();
    assert_eq!(stopped.recv_timeout(WAIT).unwrap(), Ok(()));

    dev.worker.kick(1);
    dev.start();
    dev.worker.kick(2);
    assert_eq!(dev.seen.wait_for(2), [kick(0), kick(2)]);
    let threads = dev.seen.threads();
    assert_eq!(threads[0].0, threads[1].0);
}

#[test]
fn every_device_shares_the_one_thread() {
    let rig = Rig::new();
    let first = rig.device("first", ok());
    let second = rig.device("second", ok());
    first.start();
    second.start();

    first.worker.kick(0);
    second.worker.kick(0);

    first.seen.wait_for(1);
    second.seen.wait_for(1);
    assert_eq!(first.seen.threads()[0].0, second.seen.threads()[0].0);
}

#[test]
fn slots_are_isolated() {
    let mut rig = Rig::new();
    let first = rig.device("first", ok());
    let second = rig.device(
        "second",
        Box::new(|_, event| match event {
            DeviceEvent::QueueKick(2) => Err(DeviceError::Fatal("second failed")),
            _ => Ok(()),
        }),
    );
    first.start();
    second.start();

    first.worker.kick(0);
    second.worker.kick(1);
    assert_eq!(first.seen.wait_for(1), [kick(0)]);
    assert_eq!(second.seen.wait_for(1), [kick(1)]);

    assert_eq!(first.worker.stop(), Ok(()));
    second.worker.kick(0);
    assert_eq!(second.seen.wait_for(2), [kick(1), kick(0)]);

    second.worker.kick(2);
    match rig.failure() {
        Event::DeviceFailed(Error::VirtioDevice { device, reason }) => {
            assert_eq!(device, "second");
            assert_eq!(reason, "second failed");
        }
        other => panic!("unexpected event: {other:?}"),
    }
    first.start();
    first.worker.kick(1);
    assert_eq!(first.seen.wait_for(2), [kick(0), kick(1)]);
    assert_eq!(first.seen.events().len(), 2);
    rig.no_failure();
}

#[test]
fn a_source_ready_before_start_is_reported_once() {
    let rig = Rig::new();
    // Another running device keeps the thread polling while the probe is only
    // prepared, so the readiness edge arrives before the probe starts.
    let other = rig.device("other", ok());
    other.start();
    let pipe = Pipe::new();
    let receiver = Arc::clone(&pipe.receiver);
    let dev = rig.device(
        "probe",
        Box::new(move |_, event| {
            if matches!(event, DeviceEvent::BackendReady(_)) {
                drain(&receiver);
            }
            Ok(())
        }),
    );
    let ctx = dev.worker.prepare().unwrap();
    let id = ctx.events.register(pipe.source()).unwrap();
    pipe.write();
    other.worker.kick(0);
    other.seen.wait_for(1);
    other.worker.kick(0);
    other.seen.wait_for(2);

    dev.activate(ctx);
    dev.worker.start().unwrap();

    assert_eq!(dev.seen.wait_for(1), [DeviceEvent::BackendReady(id)]);
    dev.worker.kick(0);
    assert_eq!(
        dev.seen.wait_for(2),
        [DeviceEvent::BackendReady(id), kick(0)]
    );
}

#[test]
fn sources_registered_in_on_event_report_until_deregistered() {
    let rig = Rig::new();
    let pipe = Arc::new(Pipe::new());
    let registered = Arc::new(Mutex::new(None));
    let device_pipe = Arc::clone(&pipe);
    let device_registered = Arc::clone(&registered);
    let dev = rig.device(
        "probe",
        Box::new(move |ctx, event| {
            match event {
                DeviceEvent::QueueKick(0) => {
                    let id = ctx.events.register(device_pipe.source()).unwrap();
                    *device_registered.lock().unwrap() = Some(id);
                }
                DeviceEvent::QueueKick(1) => {
                    let id = device_registered.lock().unwrap().expect("registered");
                    ctx.events.deregister(id);
                }
                DeviceEvent::BackendReady(_) => drain(&device_pipe.receiver),
                DeviceEvent::QueueKick(_) => {}
            }
            Ok(())
        }),
    );
    dev.start();
    dev.worker.kick(0);
    dev.seen.wait_for(1);
    let id = registered.lock().unwrap().expect("registered");

    pipe.write();
    assert_eq!(
        dev.seen.wait_for(2),
        [kick(0), DeviceEvent::BackendReady(id)]
    );
    dev.worker.kick(1);
    dev.seen.wait_for(3);
    assert_eq!(pipe.log(), ["register", "deregister", "drop"]);
    pipe.write();
    dev.worker.kick(2);
    dev.seen.wait_for(4);
    dev.worker.kick(2);
    assert_eq!(
        dev.seen.wait_for(5),
        [
            kick(0),
            DeviceEvent::BackendReady(id),
            kick(1),
            kick(2),
            kick(2)
        ]
    );
}

#[test]
fn a_stale_registrar_is_closed() {
    let rig = Rig::new();
    let dev = rig.device("probe", ok());
    let stale = dev.start();
    let pipe = Pipe::new();
    stale.register(pipe.source()).unwrap();

    assert_eq!(dev.worker.stop(), Ok(()));

    assert_eq!(pipe.log(), ["register", "deregister", "drop"]);
    assert_eq!(
        stale.register(Pipe::new().source()),
        Err(EventError::Closed)
    );
    let fresh = dev.start();
    assert_eq!(
        stale.register(Pipe::new().source()),
        Err(EventError::Closed)
    );
    assert!(fresh.register(Pipe::new().source()).is_ok());
    rig.runtime.shutdown().unwrap();
    assert_eq!(
        fresh.register(Pipe::new().source()),
        Err(EventError::Closed)
    );
}

#[test]
fn a_refused_source_leaves_nothing_behind() {
    let rig = Rig::new();
    let pipe = Arc::new(Pipe::new());
    let device_pipe = Arc::clone(&pipe);
    let dev = rig.device(
        "probe",
        Box::new(move |_, event| {
            if matches!(event, DeviceEvent::BackendReady(_)) {
                drain(&device_pipe.receiver);
            }
            Ok(())
        }),
    );
    let events = dev.start();
    let refused = Pipe::new();

    let result = events.register(Box::new(PipeSource {
        receiver: Arc::clone(&refused.receiver),
        log: Arc::clone(&refused.log),
        refuse: true,
    }));

    assert_eq!(
        result,
        Err(EventError::Register(io::ErrorKind::PermissionDenied))
    );
    assert_eq!(refused.log(), ["drop"]);
    let id = events.register(pipe.source()).unwrap();
    pipe.write();
    assert_eq!(dev.seen.wait_for(1), [DeviceEvent::BackendReady(id)]);
}

#[test]
fn a_registration_while_stop_waits_is_closed_by_stop() {
    let rig = Rig::new();
    let gate = Arc::new(Gate::default());
    let pipe = Arc::new(Pipe::new());
    let result = Arc::new(Mutex::new(None));
    let (device_gate, device_pipe, device_result) =
        (Arc::clone(&gate), Arc::clone(&pipe), Arc::clone(&result));
    let dev = rig.device(
        "probe",
        Box::new(move |ctx, _| {
            device_gate.pass();
            *device_result.lock().unwrap() = Some(ctx.events.register(device_pipe.source()));
            Ok(())
        }),
    );
    dev.start();
    dev.worker.kick(0);
    gate.wait_entered(1);

    let worker = Arc::clone(&dev.worker);
    let stopped = spawn(move || worker.stop());
    assert!(stopped.recv_timeout(BLOCKED).is_err());
    gate.open();

    assert_eq!(stopped.recv_timeout(WAIT).unwrap(), Ok(()));
    assert!(matches!(*result.lock().unwrap(), Some(Ok(_))));
    assert_eq!(pipe.log(), ["register", "deregister", "drop"]);
}

#[test]
fn needs_reset_halts_the_slot_until_status_zero() {
    let rig = Rig::new();
    let dev = rig.device(
        "probe",
        Box::new(|_, event| match event {
            DeviceEvent::QueueKick(0) => Err(DeviceError::NeedsReset("test")),
            _ => Ok(()),
        }),
    );
    let marker = rig.device("marker", ok());
    marker.start();
    dev.start();

    dev.worker.kick(0);
    dev.seen.wait_for(1);
    dev.worker.kick(1);
    marker.worker.kick(0);
    marker.seen.wait_for(1);
    marker.worker.kick(0);
    marker.seen.wait_for(2);

    assert_eq!(dev.seen.events(), [kick(0)]);
    assert_ne!(dev.interrupt.device_status() & NEEDS_RESET, 0);
    assert_ne!(dev.interrupt.interrupt_status() & 0x2, 0);
    assert_eq!(dev.interrupt.config_generation(), 1);
    assert_eq!(dev.worker.stop(), Ok(()));
    dev.start();
    dev.worker.kick(1);
    assert_eq!(dev.seen.wait_for(2), [kick(0), kick(1)]);
}

#[test]
fn a_driver_status_write_cannot_clear_needs_reset() {
    let events = EventLoop::new().unwrap();
    let workers = VirtioWorkers::new(events.sender()).unwrap();
    let seen = Arc::new(Seen::default());
    let interrupt = Arc::new(RaceInterrupt::default());
    let device = Arc::new(Mutex::new(Probe {
        spec: spec("race"),
        seen: Arc::clone(&seen),
        hook: Box::new(|_, _| Err(DeviceError::NeedsReset("race"))),
        ctx: None,
        activations: VecDeque::new(),
        resets: 0,
        quiesces: 0,
        resumes: 0,
        supports_pause: None,
        shutdown_hook: None,
        resume_hook: None,
        lifecycle_log: None,
    }));
    let shared: Arc<Mutex<dyn VirtioDevice>> = device.clone();
    let worker = workers.add(shared, Arc::clone(&interrupt) as Arc<dyn VirtioInterrupt>);
    let context = worker.prepare().expect("prepare a generation");
    let activation = activation(
        context,
        Arc::clone(&interrupt) as Arc<dyn VirtioInterrupt>,
        events.sender(),
    );
    device.lock().unwrap().activate(activation).unwrap();
    worker.start().expect("start the generation");
    worker.kick(0);
    seen.wait_for(1);
    worker.stop().expect("stop the generation");

    assert_eq!(
        interrupt.raw() & DRIVER_BIT,
        DRIVER_BIT,
        "the worker overwrote the driver's status bit"
    );
    assert_eq!(interrupt.raw() & NEEDS_RESET, NEEDS_RESET);
    workers.shutdown().unwrap();
}

#[test]
fn a_fatal_error_a_panic_or_a_poisoned_lock_fails_the_device_once() {
    let mut rig = Rig::new();
    let fatal = rig.device("fatal", Box::new(|_, _| Err(DeviceError::Fatal("broken"))));
    let panics = rig.device("panics", Box::new(|_, _| panic!("device bug")));
    let poisoned = rig.device("poisoned", ok());
    for dev in [&fatal, &panics, &poisoned] {
        dev.start();
    }
    let device = Arc::clone(&poisoned.device);
    let _ = thread::spawn(move || {
        let _guard = device.lock().unwrap();
        panic!("poison the device lock");
    })
    .join();

    let mut reasons = Vec::new();
    for dev in [&fatal, &panics, &poisoned] {
        dev.worker.kick(0);
        match rig.failure() {
            Event::DeviceFailed(Error::VirtioDevice { device, reason }) => {
                reasons.push((device, reason));
            }
            other => panic!("unexpected event: {other:?}"),
        }
        dev.worker.kick(1);
    }

    assert_eq!(
        reasons,
        [
            ("fatal", "broken"),
            ("panics", "on_event panicked"),
            ("poisoned", "device lock is poisoned")
        ]
    );
    assert!(panics.device.is_poisoned());
    assert_eq!(fatal.seen.events(), [kick(0)]);
    // The panicking hook never returns, and a poisoned device is not called.
    assert!(panics.seen.events().is_empty());
    assert!(poisoned.seen.events().is_empty());
    for dev in [&fatal, &panics, &poisoned] {
        assert!(matches!(dev.worker.stop(), Err(DeviceError::Fatal(_))));
        assert!(matches!(dev.worker.prepare(), Err(DeviceError::Fatal(_))));
    }
    let quiesces = |dev: &Dev| match dev.device.lock() {
        Ok(device) => device.quiesces,
        Err(poisoned) => poisoned.into_inner().quiesces,
    };
    assert_eq!(
        quiesces(&fatal) + quiesces(&panics) + quiesces(&poisoned),
        0
    );
    rig.no_failure();
}

#[test]
fn a_stop_that_outlives_its_timeout_fails_without_reset() {
    let mut rig = Rig::new();
    let gate = Arc::new(Gate::default());
    let device_gate = Arc::clone(&gate);
    let dev = rig.device(
        "probe",
        Box::new(move |_, _| {
            device_gate.pass();
            Ok(())
        }),
    );
    let mut transport = transport(&dev);
    bring_up(&mut transport);
    write(&mut transport, 0x050, 0);
    gate.wait_entered(1);

    write(&mut transport, 0x070, 0);

    match rig.failure() {
        Event::DeviceFailed(Error::VirtioDevice { device, reason }) => {
            assert_eq!(device, "probe");
            assert_eq!(reason, "virtio worker stop timed out");
        }
        other => panic!("unexpected event: {other:?}"),
    }
    gate.open();
    assert_eq!(dev.device.lock().unwrap().resets, 0);
    assert!(matches!(dev.worker.stop(), Err(DeviceError::Fatal(_))));
    assert!(matches!(dev.worker.prepare(), Err(DeviceError::Fatal(_))));
}

#[test]
fn a_shutdown_that_outlives_its_timeout_reports_it_and_retries() {
    let rig = Rig::new();
    let gate = Arc::new(Gate::default());
    let device_gate = Arc::clone(&gate);
    let quiesced = Arc::new(AtomicBool::new(false));
    let hook_quiesced = Arc::clone(&quiesced);
    let dev = rig.device_with_shutdown(
        "probe",
        Box::new(move |_, _| {
            device_gate.pass();
            Ok(())
        }),
        Some(Box::new(move || {
            hook_quiesced.store(true, Ordering::SeqCst);
            Ok(())
        })),
    );
    dev.start();
    dev.worker.kick(0);
    gate.wait_entered(1);

    let error = rig.workers.shutdown().map_err(Error::from).unwrap_err();
    match &error {
        Error::VirtioWorker(source) => assert_eq!(source.kind(), io::ErrorKind::TimedOut),
        other => panic!("unexpected error: {other:?}"),
    }
    assert!(!quiesced.load(Ordering::SeqCst), "no hook before join");
    gate.open();
    rig.workers.shutdown().unwrap();
    assert!(quiesced.load(Ordering::SeqCst));
    rig.workers.shutdown().unwrap();
    assert_eq!(dev.device.lock().unwrap().quiesces, 1);
}

#[test]
fn shutdown_joins_the_thread_once_and_closes_everything() {
    thread_local! {
        static HELD: std::cell::RefCell<Option<Arc<()>>> = const { std::cell::RefCell::new(None) };
    }
    let rig = Rig::new();
    let token = Arc::new(());
    let thread_token = Arc::clone(&token);
    let quiesce_token = Arc::clone(&token);
    let dev = rig.device_with_shutdown(
        "probe",
        Box::new(move |_, _| {
            HELD.with(|held| *held.borrow_mut() = Some(Arc::clone(&thread_token)));
            Ok(())
        }),
        Some(Box::new(move || {
            // The thread-local token must be gone before the hook runs.
            assert_eq!(Arc::strong_count(&quiesce_token), 3);
            Ok(())
        })),
    );
    let events = dev.start();
    let pipe = Pipe::new();
    events.register(pipe.source()).unwrap();
    dev.worker.kick(0);
    dev.seen.wait_for(1);

    rig.workers.shutdown().unwrap();

    // The thread-local copy dies with the thread, so the join completed.
    assert_eq!(Arc::strong_count(&token), 3);
    assert_eq!(pipe.log(), ["register", "deregister", "drop"]);
    rig.workers.shutdown().unwrap();
    assert_eq!(dev.device.lock().unwrap().quiesces, 1);
    assert!(matches!(dev.worker.prepare(), Err(DeviceError::Fatal(_))));
    assert_eq!(
        events.register(Pipe::new().source()),
        Err(EventError::Closed)
    );
}

#[test]
fn shutdown_quiesces_every_device_even_without_a_started_thread() {
    let rig = Rig::new();
    let first = rig.device("first", ok());
    let second = rig.device_with_shutdown("second", ok(), Some(Box::new(|| Ok(()))));

    rig.workers.shutdown().unwrap();
    rig.workers.shutdown().unwrap();

    assert_eq!(first.device.lock().unwrap().quiesces, 1);
    assert_eq!(second.device.lock().unwrap().quiesces, 1);
}

#[test]
fn shutdown_continues_after_hook_error_and_caches_it() {
    check_shutdown_failure("error");
}

#[test]
fn shutdown_continues_after_hook_panic_and_caches_it() {
    check_shutdown_failure("panic");
}

#[test]
fn shutdown_quiesce_continues_after_poisoned_device_and_caches_it() {
    check_shutdown_failure("poison");
}

fn check_shutdown_failure(failure: &'static str) {
    let rig = Rig::new();
    let hook: Option<QuiesceHook> = if failure == "poison" {
        None
    } else {
        Some(Box::new(move || match failure {
            "error" => Err(DeviceError::Fatal("quiesce failed")),
            "panic" => panic!("quiesce panicked"),
            _ => unreachable!(),
        }))
    };
    let first = rig.device_with_shutdown("first", ok(), hook);
    let second = rig.device_with_shutdown(
        "second",
        ok(),
        Some(Box::new(|| Err(DeviceError::Fatal("second failure")))),
    );
    let last = rig.device_with_shutdown("last", ok(), Some(Box::new(|| Ok(()))));
    if failure == "poison" {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = first.device.lock().unwrap();
            panic!("poison before shutdown");
        }));
    }

    for _ in 0..2 {
        let error = rig.workers.shutdown().map_err(Error::from).unwrap_err();
        let expected = match failure {
            "error" => "quiesce failed",
            "panic" => "quiesce panicked",
            _ => "device lock is poisoned",
        };
        assert!(
            matches!(error, Error::VirtioDevice { device: "first", reason }
                if reason == expected),
            "{error:?}"
        );
    }
    assert_eq!(
        first
            .device
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .quiesces,
        usize::from(failure != "poison")
    );
    assert_eq!(second.device.lock().unwrap().quiesces, 1);
    assert_eq!(last.device.lock().unwrap().quiesces, 1);
}

#[test]
fn the_workers_keep_no_device_alive() {
    let rig = Rig::new();
    let dev = rig.device("probe", ok());
    // The probe keeps its activation context, and with it the registrar.
    dev.start();
    dev.worker.kick(0);
    dev.seen.wait_for(1);
    let device = Arc::downgrade(&dev.device);

    drop(dev);
    drop(rig);

    assert!(device.upgrade().is_none());
}

/// A runtime that records what its handles ask of it.
#[derive(Default)]
struct FakeRuntime {
    calls: Mutex<Vec<String>>,
    shutdown_error: Mutex<Option<io::ErrorKind>>,
}

impl FakeRuntime {
    fn record(&self, call: String) {
        self.calls.lock().unwrap().push(call);
    }
}

impl WorkerRuntime for FakeRuntime {
    fn add(
        &self,
        name: &'static str,
        _device: Arc<Mutex<dyn VirtioDevice>>,
        _interrupt: Arc<dyn VirtioInterrupt>,
    ) -> SlotId {
        self.record(format!("add {name}"));
        SlotId(7)
    }

    fn prepare(&self, slot: SlotId) -> Result<WorkerContext, DeviceError> {
        self.record(format!("prepare {}", slot.0));
        Ok(WorkerContext {
            events: Arc::new(NoRegistrar),
            waker: Arc::new(|| {}),
        })
    }

    fn start(&self, slot: SlotId) -> Result<(), DeviceError> {
        self.record(format!("start {}", slot.0));
        Ok(())
    }

    fn kick(&self, slot: SlotId, index: u16) {
        self.record(format!("kick {} {index}", slot.0));
    }

    fn stop(&self, slot: SlotId) -> Result<(), DeviceError> {
        self.record(format!("stop {}", slot.0));
        Ok(())
    }

    fn cancel_prepare(&self, slot: SlotId) {
        self.record(format!("cancel {}", slot.0));
    }

    fn pending_kicks(&self, _slot: SlotId) -> Result<u32, crate::virtio::SnapshotError> {
        Err(crate::virtio::SnapshotError::Unsupported)
    }

    fn shutdown(&self) -> Result<(), ShutdownError> {
        self.record("shutdown".to_owned());
        match *self.shutdown_error.lock().unwrap() {
            Some(kind) => Err(ShutdownError::Join(io::Error::from(kind))),
            None => Ok(()),
        }
    }

    fn pause(&self) -> Result<(), PauseError> {
        self.record("pause".to_owned());
        Ok(())
    }

    fn resume(&self) -> Result<(), PauseError> {
        self.record("resume".to_owned());
        Ok(())
    }
}

struct NoRegistrar;

impl EventRegistrar for NoRegistrar {
    fn register(&self, _source: Box<dyn EventSource>) -> Result<SourceId, EventError> {
        Err(EventError::Closed)
    }

    fn deregister(&self, _id: SourceId) {}
}

#[test]
fn a_fake_runtime_drives_the_transport() {
    let fake = Arc::new(FakeRuntime::default());
    let workers = VirtioWorkers::with_runtime(fake.clone());
    let events = EventLoop::new().unwrap();
    let seen = Arc::new(Seen::default());
    let device = Arc::new(Mutex::new(Probe {
        spec: spec("probe"),
        seen,
        hook: ok(),
        ctx: None,
        activations: VecDeque::new(),
        resets: 0,
        quiesces: 0,
        resumes: 0,
        supports_pause: None,
        shutdown_hook: None,
        resume_hook: None,
        lifecycle_log: None,
    }));
    let interrupt = Arc::new(MmioInterrupt::new(IrqLine::new(Arc::new(MockVm::new()), 5)));
    let shared: Arc<Mutex<dyn VirtioDevice>> = device.clone();
    let worker = workers.add(
        Arc::clone(&shared),
        Arc::clone(&interrupt) as Arc<dyn VirtioInterrupt>,
    );
    let mut transport = MmioTransport::new(
        shared,
        interrupt,
        MmioResources {
            memory: Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x10000)]).unwrap())
                .into(),
            sender: events.sender(),
            worker,
        },
    )
    .unwrap();

    bring_up(&mut transport);
    write(&mut transport, 0x050, 1);
    write(&mut transport, 0x070, 0);
    workers.shutdown().unwrap();
    *fake.shutdown_error.lock().unwrap() = Some(io::ErrorKind::TimedOut);
    let error = workers.shutdown().map_err(Error::from).unwrap_err();

    assert_eq!(
        *fake.calls.lock().unwrap(),
        [
            "add probe",
            "prepare 7",
            "start 7",
            "kick 7 1",
            "stop 7",
            "shutdown",
            "shutdown"
        ]
    );
    assert_eq!(device.lock().unwrap().resets, 1);
    assert!(
        matches!(error, Error::VirtioWorker(source) if source.kind() == io::ErrorKind::TimedOut)
    );
}

/// A transport for `dev` on the real workers slot `dev.worker` holds.
fn transport(dev: &Dev) -> MmioTransport {
    let device: Arc<Mutex<dyn VirtioDevice>> = dev.device.clone();
    MmioTransport::new(
        device,
        Arc::clone(&dev.interrupt),
        MmioResources {
            memory: Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x10000)]).unwrap())
                .into(),
            sender: dev.sender.clone(),
            worker: Arc::clone(&dev.worker),
        },
    )
    .unwrap()
}

fn write(transport: &mut MmioTransport, offset: u64, value: u32) {
    transport.write(offset, &value.to_le_bytes());
}

fn status(transport: &mut MmioTransport) -> u8 {
    let mut data = [0u8; 4];
    transport.read(0x070, &mut data);
    data[0]
}

/// Negotiates VERSION_1 and writes DRIVER_OK, leaving every queue unready.
fn bring_up(transport: &mut MmioTransport) {
    for (offset, value) in [
        (0x070, 1),
        (0x070, 3),
        (0x024, 1),
        (0x020, 1),
        (0x070, 0xb),
        (0x070, 0xf),
    ] {
        write(transport, offset, value);
    }
}

struct BellTrackedSource {
    inner: Box<dyn EventSource>,
    started: Arc<AtomicU8>,
    stopped: Arc<AtomicU8>,
}

impl EventSource for BellTrackedSource {
    fn as_source(&mut self) -> &mut dyn Source {
        self.inner.as_source()
    }

    fn worker_started(&mut self) {
        self.started.fetch_add(1, Ordering::SeqCst);
        self.inner.worker_started();
    }

    fn worker_stopped(&mut self) {
        self.stopped.fetch_add(1, Ordering::SeqCst);
        self.inner.worker_stopped();
    }
}

#[test]
fn pause_waits_for_in_flight_event_quiesces_and_resume_delivers_held_events() {
    let rig = Rig::with_timeouts(Timeouts {
        stop: Duration::from_secs(2),
        shutdown: Duration::from_secs(2),
    });
    let gate = Arc::new(Gate::default());
    let gate_hook = Arc::clone(&gate);
    let log = Arc::new(Mutex::new(Vec::new()));
    let dev = rig.device(
        "blk",
        Box::new(move |_, event| {
            if event == kick(0) {
                gate_hook.pass();
            }
            Ok(())
        }),
    );
    dev.device.lock().unwrap().lifecycle_log = Some(Arc::clone(&log));

    let events = dev.start();
    let pipe = Pipe::new();
    let started = Arc::new(AtomicU8::new(0));
    let stopped = Arc::new(AtomicU8::new(0));
    let source_id = events
        .register(Box::new(BellTrackedSource {
            inner: pipe.source(),
            started: Arc::clone(&started),
            stopped: Arc::clone(&stopped),
        }))
        .unwrap();

    dev.worker.kick(0);
    gate.wait_entered(1);

    let workers = Arc::clone(&rig.runtime);
    let pause_rx = spawn(move || workers.pause());
    wait_until(|| rig.workers.is_pausing("blk"));
    assert!(
        pause_rx.try_recv().is_err(),
        "pause must wait for in-flight"
    );

    gate.open();
    assert_eq!(pause_rx.recv_timeout(WAIT).unwrap(), Ok(()));
    assert_eq!(dev.device.lock().unwrap().quiesces, 1);
    assert_eq!(stopped.load(Ordering::SeqCst), 0);
    assert_eq!(pipe.log(), ["register"]);

    // Kicks and pipe edge events while paused must not run before resume.
    dev.worker.kick(1);
    pipe.write();
    thread::sleep(BLOCKED);
    assert_eq!(dev.seen.events(), [kick(0)]);

    rig.workers.resume().unwrap();
    let delivered = dev.seen.wait_for(3);
    assert_eq!(
        delivered,
        [kick(0), kick(1), DeviceEvent::BackendReady(source_id)]
    );

    let threads = dev.seen.threads();
    assert_eq!(threads[0].0, threads[1].0);
    assert_eq!(threads[0].0, threads[2].0);
    assert_eq!(stopped.load(Ordering::SeqCst), 0);

    let recorded = log.lock().unwrap().clone();
    let resume_pos = recorded.iter().position(|&x| x == "resume").unwrap();
    let quiesce_pos = recorded.iter().position(|&x| x == "quiesce").unwrap();
    assert!(quiesce_pos < resume_pos);
    assert_eq!(recorded[resume_pos + 1], "on_event");

    rig.workers.shutdown().unwrap();
    assert_eq!(stopped.load(Ordering::SeqCst), 1);
}

#[test]
fn pause_preserves_concurrent_kicks_from_same_round() {
    let rig = Rig::with_timeouts(Timeouts {
        stop: Duration::from_secs(2),
        shutdown: Duration::from_secs(2),
    });
    let gate = Arc::new(Gate::default());
    let gate_hook = Arc::clone(&gate);
    let dev = rig.device(
        "net",
        Box::new(move |_, event| {
            if event == kick(0) {
                gate_hook.pass();
            }
            Ok(())
        }),
    );

    // Prepare, kick both queues before start so both bits are set in the same round.
    let ctx = dev.worker.prepare().unwrap();
    dev.activate(ctx);
    dev.worker.kick(0);
    dev.worker.kick(1);
    dev.worker.start().unwrap();

    gate.wait_entered(1);
    let runtime = Arc::clone(&rig.runtime);
    let pause_rx = spawn(move || runtime.pause());
    wait_until(|| rig.workers.is_pausing("net"));
    gate.open();
    assert_eq!(pause_rx.recv_timeout(WAIT).unwrap(), Ok(()));
    assert_eq!(dev.seen.events(), [kick(0)]);

    rig.workers.resume().unwrap();
    assert_eq!(dev.seen.wait_for(2), [kick(0), kick(1)]);
    thread::sleep(BLOCKED);
    assert_eq!(dev.seen.events(), [kick(0), kick(1)]);

    rig.workers.shutdown().unwrap();
}

#[test]
fn pause_and_resume_handle_mixed_slots_and_empty_or_unstarted_runtime() {
    // Empty runtime.
    let empty = Rig::new();
    empty.workers.pause().unwrap();
    empty.workers.resume().unwrap();
    empty.workers.shutdown().unwrap();

    // Unstarted runtime (prepared only).
    let unstarted = Rig::new();
    let udev = unstarted.device("u", ok());
    let ctx = udev.worker.prepare().unwrap();
    udev.activate(ctx);
    unstarted.workers.pause().unwrap();
    unstarted.workers.resume().unwrap();
    unstarted.workers.shutdown().unwrap();

    // Mixed slots: Running, Halted, Stopped.
    let rig = Rig::new();
    let running = rig.device("running", ok());
    let halted = rig.device(
        "halted",
        Box::new(|_, _| Err(DeviceError::NeedsReset("halt"))),
    );
    let stopped = rig.device("stopped", ok());

    running.start();
    halted.start();
    halted.worker.kick(0);
    halted.seen.wait_for(1);

    rig.workers.pause().unwrap();
    assert_eq!(running.device.lock().unwrap().quiesces, 1);
    assert_eq!(halted.device.lock().unwrap().quiesces, 1);
    assert_eq!(stopped.device.lock().unwrap().quiesces, 1);

    rig.workers.resume().unwrap();
    assert_eq!(running.device.lock().unwrap().resumes, 1);
    assert_eq!(
        halted.device.lock().unwrap().resumes,
        0,
        "halted device must not be resumed"
    );
    assert_eq!(stopped.device.lock().unwrap().resumes, 1);

    running.worker.kick(0);
    assert_eq!(running.seen.wait_for(1), [kick(0)]);

    // Halted slot remains halted.
    halted.worker.kick(1);
    thread::sleep(BLOCKED);
    assert_eq!(halted.seen.events(), [kick(0)]);

    rig.workers.shutdown().unwrap();
}

#[test]
fn cold_restore_into_paused_runtime_waits_for_resume_before_dispatch() {
    let rig = Rig::new();
    let log = Arc::new(Mutex::new(Vec::new()));
    let dev = rig.device("blk", ok());
    dev.device.lock().unwrap().lifecycle_log = Some(Arc::clone(&log));

    rig.workers.pause().unwrap();

    let ctx = dev.worker.prepare().unwrap();
    let events = Arc::clone(&ctx.events);
    dev.activate(ctx);
    let pipe = Pipe::new();
    let source_id = events.register(pipe.source()).unwrap();
    dev.worker.start().unwrap();

    dev.worker.kick(0);
    pipe.write();
    thread::sleep(BLOCKED);
    assert!(
        dev.seen.events().is_empty(),
        "events must not dispatch while runtime is paused"
    );

    rig.workers.resume().unwrap();
    assert_eq!(
        dev.seen.wait_for(2),
        [kick(0), DeviceEvent::BackendReady(source_id)]
    );

    let recorded = log.lock().unwrap().clone();
    assert_eq!(recorded, ["quiesce", "resume", "on_event", "on_event"]);

    rig.workers.shutdown().unwrap();
}

#[test]
fn stop_and_shutdown_from_paused_state() {
    let rig = Rig::new();
    let dev1 = rig.device("d1", ok());
    let dev2 = rig.device("d2", ok());
    dev1.start();
    dev2.start();

    rig.workers.pause().unwrap();
    dev1.worker.stop().unwrap();
    rig.workers.shutdown().unwrap();
}

#[test]
fn pause_and_resume_negative_paths() {
    let rig = Rig::new();
    assert_eq!(
        rig.workers.resume(),
        Err(PauseError::InvalidState("virtio workers are not paused"))
    );

    rig.workers.pause().unwrap();
    assert_eq!(
        rig.workers.pause(),
        Err(PauseError::InvalidState(
            "virtio workers are already paused"
        ))
    );
    rig.workers.resume().unwrap();

    rig.workers.shutdown().unwrap();
    assert_eq!(rig.workers.pause(), Err(PauseError::ShutDown));
    assert_eq!(rig.workers.resume(), Err(PauseError::ShutDown));
}

#[test]
fn pause_timeout_rolls_back_without_losing_new_kicks() {
    let rig = Rig::new();
    let gate = Arc::new(Gate::default());
    let gate_hook = Arc::clone(&gate);
    let dev = rig.device(
        "slow",
        Box::new(move |_, event| {
            if event == kick(0) {
                gate_hook.pass();
            }
            Ok(())
        }),
    );
    dev.start();
    dev.worker.kick(0);
    gate.wait_entered(1);

    assert_eq!(
        rig.workers.pause(),
        Err(PauseError::Timeout { device: "slow" })
    );

    gate.open();
    assert_eq!(dev.seen.wait_for(1), [kick(0)]);

    // Runtime rolled back to Running, so new kicks still work.
    dev.worker.kick(1);
    assert_eq!(dev.seen.wait_for(2), [kick(0), kick(1)]);

    rig.workers.shutdown().unwrap();
}

#[test]
fn pause_quiesce_failure_and_panic_roll_back_earlier_slots() {
    // Fatal quiesce error on second device.
    let mut rig = Rig::new();
    let dev_a = rig.device("a", ok());
    let dev_b = rig.device_with_shutdown(
        "b",
        ok(),
        Some(Box::new(|| Err(DeviceError::Fatal("quiesce failed")))),
    );
    dev_a.start();
    dev_b.start();

    assert_eq!(
        rig.workers.pause(),
        Err(PauseError::Device {
            device: "b",
            reason: "quiesce failed",
        })
    );
    assert_eq!(dev_a.device.lock().unwrap().resumes, 1);
    assert!(matches!(
        rig.failure(),
        Event::DeviceFailed(Error::VirtioDevice {
            device: "b",
            reason: "quiesce failed"
        })
    ));

    // dev_a rolled back to Running and continues handling kicks.
    dev_a.worker.kick(0);
    assert_eq!(dev_a.seen.wait_for(1), [kick(0)]);
    assert!(matches!(
        rig.workers.shutdown(),
        Err(ShutdownError::Quiesce {
            device: "b",
            reason: "quiesce failed"
        })
    ));

    // Panic in quiesce on second device.
    let mut rig = Rig::new();
    let dev_a = rig.device("a", ok());
    let dev_b = rig.device_with_shutdown("b", ok(), Some(Box::new(|| panic!("boom"))));
    dev_a.start();
    dev_b.start();

    assert_eq!(
        rig.workers.pause(),
        Err(PauseError::Device {
            device: "b",
            reason: "quiesce panicked",
        })
    );
    assert_eq!(dev_a.device.lock().unwrap().resumes, 1);
    assert!(matches!(
        rig.failure(),
        Event::DeviceFailed(Error::VirtioDevice {
            device: "b",
            reason: "quiesce panicked"
        })
    ));
    assert!(matches!(
        rig.workers.shutdown(),
        Err(ShutdownError::Quiesce {
            device: "b",
            reason: "device lock is poisoned"
        })
    ));

    // NeedsReset in quiesce on second device.
    let rig = Rig::new();
    let dev_a = rig.device("a", ok());
    let dev_b = rig.device_with_shutdown(
        "b",
        ok(),
        Some(Box::new(|| Err(DeviceError::NeedsReset("reset me")))),
    );
    dev_a.start();
    dev_b.start();

    assert_eq!(
        rig.workers.pause(),
        Err(PauseError::Device {
            device: "b",
            reason: "reset me",
        })
    );
    assert_eq!(dev_a.device.lock().unwrap().resumes, 1);
    assert_ne!(dev_b.interrupt.device_status() & NEEDS_RESET, 0);
    dev_a.worker.kick(0);
    assert_eq!(dev_a.seen.wait_for(1), [kick(0)]);
    assert!(matches!(
        rig.workers.shutdown(),
        Err(ShutdownError::Quiesce {
            device: "b",
            reason: "reset me"
        })
    ));
}

#[test]
fn needs_reset_during_pausing_halts_slot_and_resume_does_not_revive_it() {
    let rig = Rig::with_timeouts(Timeouts {
        stop: Duration::from_secs(2),
        shutdown: Duration::from_secs(2),
    });
    let gate = Arc::new(Gate::default());
    let gate_hook = Arc::clone(&gate);
    let dev = rig.device(
        "blk",
        Box::new(move |_, event| {
            if event == kick(0) {
                gate_hook.pass();
                return Err(DeviceError::NeedsReset("corrupt"));
            }
            Ok(())
        }),
    );
    dev.start();
    dev.worker.kick(0);
    gate.wait_entered(1);

    let runtime = Arc::clone(&rig.runtime);
    let pause_rx = spawn(move || runtime.pause());
    wait_until(|| rig.workers.is_pausing("blk"));
    gate.open();
    assert_eq!(pause_rx.recv_timeout(WAIT).unwrap(), Ok(()));
    assert_ne!(dev.interrupt.device_status() & NEEDS_RESET, 0);

    rig.workers.resume().unwrap();
    assert_eq!(
        dev.device.lock().unwrap().resumes,
        0,
        "halted device must not be resumed"
    );

    dev.worker.kick(1);
    thread::sleep(BLOCKED);
    assert_eq!(dev.seen.events(), [kick(0)]);

    rig.workers.shutdown().unwrap();
}

#[test]
fn pause_rejects_unsupported_device_without_quiescing_any_slot() {
    let rig = Rig::new();
    let ok_dev = rig.device("blk", ok());
    let fs_dev = rig.device_with_spec(
        DeviceSpec {
            snapshot: SnapshotSupport::Unsupported,
            ..spec("fs")
        },
        ok(),
        None,
    );
    ok_dev.start();
    fs_dev.start();

    let err = rig.workers.pause().unwrap_err();
    assert_eq!(err, PauseError::Unsupported { device: "fs" });
    assert_eq!(err.to_string(), "pausing fs is not supported");
    assert_eq!(ok_dev.device.lock().unwrap().quiesces, 0);
    assert_eq!(fs_dev.device.lock().unwrap().quiesces, 0);

    // Runtime remains active and unpaused.
    ok_dev.worker.kick(0);
    assert_eq!(ok_dev.seen.wait_for(1), [kick(0)]);
    rig.workers.shutdown().unwrap();
}

#[test]
fn resume_hook_failures_keep_healthy_slots_running_and_clear_paused() {
    // 1. NeedsReset on resume: failing slot halts, healthy slot resumes and paused clears.
    {
        let rig = Rig::new();
        let healthy = rig.device("healthy", ok());
        let bad = rig.device("bad", ok());
        bad.device.lock().unwrap().resume_hook =
            Some(Box::new(|| Err(DeviceError::NeedsReset("resume reset"))));
        healthy.start();
        bad.start();

        rig.workers.pause().unwrap();
        let err = rig.workers.resume().unwrap_err();
        assert_eq!(
            err,
            PauseError::Device {
                device: "bad",
                reason: "resume reset",
            }
        );
        assert_eq!(err.to_string(), "virtio device bad failed: resume reset");
        assert_ne!(bad.interrupt.device_status() & NEEDS_RESET, 0);

        // Healthy slot runs again and runtime is no longer paused.
        healthy.worker.kick(0);
        assert_eq!(healthy.seen.wait_for(1), [kick(0)]);
        bad.worker.kick(0);
        thread::sleep(BLOCKED);
        assert!(bad.seen.events().is_empty());

        // Subsequent pause succeeds because paused was cleared and bad is Halted (not Failed).
        rig.workers.pause().unwrap();
        rig.workers.resume().unwrap();
        rig.workers.shutdown().unwrap();
    }

    // 2. Fatal on resume: failing slot fails and emits DeviceFailed, healthy slot runs.
    {
        let mut rig = Rig::new();
        let healthy = rig.device("healthy", ok());
        let bad = rig.device("bad", ok());
        bad.device.lock().unwrap().resume_hook =
            Some(Box::new(|| Err(DeviceError::Fatal("resume fatal"))));
        healthy.start();
        bad.start();

        rig.workers.pause().unwrap();
        assert_eq!(
            rig.workers.resume(),
            Err(PauseError::Device {
                device: "bad",
                reason: "resume fatal",
            })
        );
        assert!(matches!(
            rig.failure(),
            Event::DeviceFailed(Error::VirtioDevice {
                device: "bad",
                reason: "resume fatal"
            })
        ));
        healthy.worker.kick(1);
        assert_eq!(healthy.seen.wait_for(1), [kick(1)]);
        rig.workers.shutdown().unwrap();
    }

    // 3. Panic in resume: failing slot poisons and emits DeviceFailed, healthy slot runs.
    {
        let mut rig = Rig::new();
        let healthy = rig.device("healthy", ok());
        let bad = rig.device("bad", ok());
        bad.device.lock().unwrap().resume_hook = Some(Box::new(|| panic!("resume boom")));
        healthy.start();
        bad.start();

        rig.workers.pause().unwrap();
        assert_eq!(
            rig.workers.resume(),
            Err(PauseError::Device {
                device: "bad",
                reason: "resume panicked",
            })
        );
        assert!(matches!(
            rig.failure(),
            Event::DeviceFailed(Error::VirtioDevice {
                device: "bad",
                reason: "resume panicked"
            })
        ));
        healthy.worker.kick(2);
        assert_eq!(healthy.seen.wait_for(1), [kick(2)]);
        assert!(matches!(
            rig.workers.shutdown(),
            Err(ShutdownError::Quiesce {
                device: "bad",
                reason: "device lock is poisoned"
            })
        ));
    }
}

#[test]
fn pause_quiesce_rollback_handles_resume_hook_failure_without_reviving_slot() {
    // dev_a succeeds quiesce then fails resume with NeedsReset during rollback when dev_b fails quiesce.
    {
        let mut rig = Rig::new();
        let dev_a = rig.device("a", ok());
        dev_a.device.lock().unwrap().resume_hook =
            Some(Box::new(|| Err(DeviceError::NeedsReset("rollback reset"))));
        let dev_b = rig.device_with_shutdown(
            "b",
            ok(),
            Some(Box::new(|| Err(DeviceError::Fatal("quiesce b failed")))),
        );
        dev_a.start();
        dev_b.start();

        assert_eq!(
            rig.workers.pause(),
            Err(PauseError::Device {
                device: "b",
                reason: "quiesce b failed",
            })
        );
        assert_ne!(dev_a.interrupt.device_status() & NEEDS_RESET, 0);
        assert!(matches!(
            rig.failure(),
            Event::DeviceFailed(Error::VirtioDevice {
                device: "b",
                reason: "quiesce b failed"
            })
        ));

        // dev_a is Halted, not revived to Running.
        dev_a.worker.kick(0);
        thread::sleep(BLOCKED);
        assert!(dev_a.seen.events().is_empty());
        let _ = rig.workers.shutdown();
    }

    // dev_a fails resume with Fatal during rollback -> emits DeviceFailed and stays Failed.
    {
        let mut rig = Rig::new();
        let dev_a = rig.device("a", ok());
        dev_a.device.lock().unwrap().resume_hook =
            Some(Box::new(|| Err(DeviceError::Fatal("rollback fatal"))));
        let dev_b = rig.device_with_shutdown(
            "b",
            ok(),
            Some(Box::new(|| Err(DeviceError::NeedsReset("quiesce b reset")))),
        );
        dev_a.start();
        dev_b.start();

        assert_eq!(
            rig.workers.pause(),
            Err(PauseError::Device {
                device: "b",
                reason: "quiesce b reset",
            })
        );
        assert!(matches!(
            rig.failure(),
            Event::DeviceFailed(Error::VirtioDevice {
                device: "a",
                reason: "rollback fatal"
            })
        ));
        dev_a.worker.kick(0);
        thread::sleep(BLOCKED);
        assert!(dev_a.seen.events().is_empty());
        let _ = rig.workers.shutdown();
    }
}

#[test]
fn pause_rejects_existing_failed_slot_and_fatal_during_pausing() {
    // 1. Existing Failed slot in Pass 1 rolls back earlier Pausing slot.
    {
        let mut rig = Rig::new();
        let dev_a = rig.device("a", ok());
        let dev_b = rig.device("b", Box::new(|_, _| Err(DeviceError::Fatal("b failed"))));
        dev_a.start();
        dev_b.start();

        dev_b.worker.kick(0);
        dev_b.seen.wait_for(1);
        assert!(matches!(
            rig.failure(),
            Event::DeviceFailed(Error::VirtioDevice {
                device: "b",
                reason: "b failed"
            })
        ));

        assert_eq!(
            rig.workers.pause(),
            Err(PauseError::Device {
                device: "b",
                reason: "virtio worker failed",
            })
        );
        // dev_a was rolled back from Pausing to Running.
        dev_a.worker.kick(0);
        assert_eq!(dev_a.seen.wait_for(1), [kick(0)]);
        rig.workers.shutdown().unwrap();
    }

    // 2. Fatal in-flight event during Pausing fails pause and rolls back healthy slot.
    {
        let mut rig = Rig::with_timeouts(Timeouts {
            stop: Duration::from_secs(2),
            shutdown: Duration::from_secs(2),
        });
        let gate = Arc::new(Gate::default());
        let gate_hook = Arc::clone(&gate);
        let dev_a = rig.device("a", ok());
        let dev_b = rig.device(
            "b",
            Box::new(move |_, event| {
                if event == kick(0) {
                    gate_hook.pass();
                    return Err(DeviceError::Fatal("in-flight boom"));
                }
                Ok(())
            }),
        );
        dev_a.start();
        dev_b.start();

        dev_b.worker.kick(0);
        gate.wait_entered(1);

        let runtime = Arc::clone(&rig.runtime);
        let pause_rx = spawn(move || runtime.pause());
        wait_until(|| rig.workers.is_pausing("b"));
        gate.open();

        assert_eq!(
            pause_rx.recv_timeout(WAIT).unwrap(),
            Err(PauseError::Device {
                device: "b",
                reason: "virtio worker failed",
            })
        );
        assert!(matches!(
            rig.failure(),
            Event::DeviceFailed(Error::VirtioDevice {
                device: "b",
                reason: "in-flight boom"
            })
        ));
        dev_a.worker.kick(1);
        assert_eq!(dev_a.seen.wait_for(1), [kick(1)]);
        rig.workers.shutdown().unwrap();
    }
}

#[test]
fn pause_waits_for_in_flight_stopping_slot_within_deadline() {
    // Stuck in-flight callback in Phase::Stopping must hit PauseError::Timeout
    // rather than deadlocking Pass 3 on slot.device.lock().
    let rig = Rig::with_timeouts(Timeouts {
        stop: Duration::from_millis(500),
        shutdown: Duration::from_secs(2),
    });
    let gate = Arc::new(Gate::default());
    let gate_hook = Arc::clone(&gate);
    let dev = rig.device(
        "stopping",
        Box::new(move |_, event| {
            if event == kick(0) {
                gate_hook.pass();
            }
            Ok(())
        }),
    );
    dev.start();
    dev.worker.kick(0);
    gate.wait_entered(1);

    let worker = Arc::clone(&dev.worker);
    let stop_rx = spawn(move || worker.stop());
    wait_until(|| rig.workers.is_stopping("stopping"));

    let runtime = Arc::clone(&rig.runtime);
    let pause_rx = spawn(move || runtime.pause());
    assert_eq!(
        pause_rx.recv_timeout(WAIT).unwrap(),
        Err(PauseError::Timeout { device: "stopping" })
    );

    gate.open();
    let _ = stop_rx.recv_timeout(WAIT).unwrap();
    rig.workers.shutdown().unwrap();
}

#[test]
fn pause_and_resume_allow_pause_only_device_without_snapshot_support() {
    let rig = Rig::new();
    let snap_dev = rig.device("blk", ok());
    let pause_only = rig.device_with_pause(
        DeviceSpec {
            snapshot: SnapshotSupport::Unsupported,
            ..spec("console")
        },
        Some(true),
        ok(),
        None,
    );
    snap_dev.start();
    pause_only.start();

    rig.workers.pause().unwrap();
    assert_eq!(snap_dev.device.lock().unwrap().quiesces, 1);
    assert_eq!(pause_only.device.lock().unwrap().quiesces, 1);

    // Pause-only device still rejects MMIO snapshot persistence.
    let pause_only_transport = transport(&pause_only);
    assert_eq!(
        pause_only_transport.save_state().err(),
        Some(crate::virtio::SnapshotError::Unsupported)
    );

    pause_only.worker.kick(0);
    thread::sleep(BLOCKED);
    assert!(pause_only.seen.events().is_empty());

    rig.workers.resume().unwrap();
    assert_eq!(pause_only.device.lock().unwrap().resumes, 1);
    assert_eq!(pause_only.seen.wait_for(1), [kick(0)]);

    rig.workers.shutdown().unwrap();
}

#[test]
fn pause_quiesce_unsupported_is_non_fatal_and_rolls_back_all_slots() {
    let mut rig = Rig::new();
    let dev_a = rig.device("a", ok());
    let dev_b = rig.device_with_shutdown(
        "b",
        ok(),
        Some(Box::new(|| Err(DeviceError::Unsupported("dynamic mode")))),
    );
    dev_a.start();
    dev_b.start();

    assert_eq!(
        rig.workers.pause(),
        Err(PauseError::Unsupported { device: "b" })
    );
    assert_eq!(dev_a.device.lock().unwrap().resumes, 1);
    rig.no_failure();

    // Both slots returned to Running and continue processing kicks.
    dev_a.worker.kick(0);
    dev_b.worker.kick(1);
    assert_eq!(dev_a.seen.wait_for(1), [kick(0)]);
    assert_eq!(dev_b.seen.wait_for(1), [kick(1)]);

    let _ = rig.workers.shutdown();
}

#[test]
fn pause_quiesce_unsupported_surfaces_rollback_resume_failure() {
    // 1. A quiesces, B returns Unsupported, A fails rollback resume with Fatal ->
    //    pause() surfaces A's PauseError::Device and emits DeviceFailed for A.
    {
        let mut rig = Rig::new();
        let dev_a = rig.device("a", ok());
        dev_a.device.lock().unwrap().resume_hook =
            Some(Box::new(|| Err(DeviceError::Fatal("rollback fatal"))));
        let dev_b = rig.device_with_shutdown(
            "b",
            ok(),
            Some(Box::new(|| Err(DeviceError::Unsupported("dynamic mode")))),
        );
        dev_a.start();
        dev_b.start();

        assert_eq!(
            rig.workers.pause(),
            Err(PauseError::Device {
                device: "a",
                reason: "rollback fatal",
            })
        );
        assert!(matches!(
            rig.failure(),
            Event::DeviceFailed(Error::VirtioDevice {
                device: "a",
                reason: "rollback fatal",
            })
        ));

        // A is Failed (does not accept kicks), while B rolled back to Running.
        dev_a.worker.kick(0);
        thread::sleep(BLOCKED);
        assert!(dev_a.seen.events().is_empty());
        dev_b.worker.kick(1);
        assert_eq!(dev_b.seen.wait_for(1), [kick(1)]);

        let _ = rig.workers.shutdown();
    }

    // 2. A quiesces, B returns Unsupported, A fails rollback resume with NeedsReset ->
    //    pause() surfaces A's PauseError::Device, halts A with NEEDS_RESET, keeps B Running.
    {
        let rig = Rig::new();
        let dev_a = rig.device("a", ok());
        dev_a.device.lock().unwrap().resume_hook =
            Some(Box::new(|| Err(DeviceError::NeedsReset("rollback reset"))));
        let dev_b = rig.device_with_shutdown(
            "b",
            ok(),
            Some(Box::new(|| Err(DeviceError::Unsupported("dynamic mode")))),
        );
        dev_a.start();
        dev_b.start();

        assert_eq!(
            rig.workers.pause(),
            Err(PauseError::Device {
                device: "a",
                reason: "rollback reset",
            })
        );
        assert_ne!(dev_a.interrupt.device_status() & NEEDS_RESET, 0);
        dev_a.worker.kick(0);
        thread::sleep(BLOCKED);
        assert!(dev_a.seen.events().is_empty());
        dev_b.worker.kick(1);
        assert_eq!(dev_b.seen.wait_for(1), [kick(1)]);

        let _ = rig.workers.shutdown();
    }
}

#[test]
fn resume_unsupported_is_fatal_for_quiesced_slot_and_keeps_healthy_slots_running() {
    let mut rig = Rig::new();
    let healthy = rig.device("healthy", ok());
    let bad = rig.device("bad", ok());
    bad.device.lock().unwrap().resume_hook =
        Some(Box::new(|| Err(DeviceError::Unsupported("cannot rearm"))));
    healthy.start();
    bad.start();

    rig.workers.pause().unwrap();
    assert_eq!(
        rig.workers.resume(),
        Err(PauseError::Device {
            device: "bad",
            reason: "cannot rearm",
        })
    );
    assert!(matches!(
        rig.failure(),
        Event::DeviceFailed(Error::VirtioDevice {
            device: "bad",
            reason: "cannot rearm",
        })
    ));

    healthy.worker.kick(0);
    assert_eq!(healthy.seen.wait_for(1), [kick(0)]);
    bad.worker.kick(0);
    thread::sleep(BLOCKED);
    assert!(bad.seen.events().is_empty());

    rig.workers.shutdown().unwrap();
}
