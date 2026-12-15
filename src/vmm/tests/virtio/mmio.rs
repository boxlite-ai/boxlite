// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! The virtio-mmio transport: registers, feature negotiation, queue setup,
//! activation, reset, interrupt and error paths.

use std::{
    io::{self, Read, Write},
    os::fd::AsRawFd,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU32, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use boxlite_hypervisor::VcpuExit;
use mio::{Interest, Registry, Token, event::Source, unix::SourceFd, unix::pipe};
use virtio_queue::desc::split::Descriptor;
use vm_memory::{Bytes, GuestAddress};

use super::{
    DeviceContext, MMIO_WINDOW_LEN, MmioResources, MmioTransport, MmioTransportState, QueueConfig,
    Slot, Slots, TransportQueues, add_device, announce,
};
use crate::virtio::worker::VirtioWorkers;
use crate::{
    bus::BusDevice,
    chipset::ChipsetBuilder,
    config::MAX_CMDLINE_BYTES,
    error::Error,
    events::{Event, EventLoop},
    irq::IrqLine,
    memory::GuestMemoryMmap,
    mock_vm::{Call, MockVm},
    virtio::{
        ActivationContext, DeviceError, DeviceEvent, DeviceSnapshot, DeviceSpec, EventError,
        EventRegistrar, EventSource, FeatureError, RestoreContext, SnapshotError, SnapshotSupport,
        SourceId, VirtioDevice, VirtioDeviceSnapshot, VirtioInterrupt, WorkerContext,
        WorkerControl,
        interrupt::{MmioInterrupt, MmioInterruptState},
        queue::{Completion, QueueSnapshot, VirtQueues},
    },
};

const ACKNOWLEDGE: u8 = 0x1;
const DRIVER: u8 = 0x2;
const DRIVER_OK: u8 = 0x4;
const FEATURES_OK: u8 = 0x8;
const NEEDS_RESET: u8 = 0x40;

const LINE: u32 = 5;
const VERSION_1: u64 = 1 << 32;

const QUEUES: &[u16] = &[8, 4];

fn spec(features: u64) -> DeviceSpec {
    DeviceSpec {
        device_id: 1,
        name: "test",
        features,
        config_len: 0x10,
        queue_max: QUEUES,
        snapshot: SnapshotSupport::Stopped,
    }
}

#[derive(Default)]
struct DeviceState {
    features: u64,
    reads: Vec<(u64, usize)>,
    writes: Vec<(u64, Vec<u8>)>,
    set_features_calls: usize,
    requires_activation: bool,
    log_set_features: bool,
    activation: Option<ActivationContext>,
    events: Vec<DeviceEvent>,
    resets: usize,
    activate_error: Option<DeviceError>,
    config_error: Option<DeviceError>,
    reset_error: Option<DeviceError>,
    restore_error: Option<DeviceError>,
    restore_panic: bool,
    save_queues_override: Option<Vec<QueueSnapshot>>,
    restored_snapshot: Option<DeviceSnapshot>,
}

struct TransportDevice {
    spec: DeviceSpec,
    state: Arc<Mutex<DeviceState>>,
    log: Arc<Mutex<Vec<&'static str>>>,
}

fn device(
    spec: DeviceSpec,
    log: Arc<Mutex<Vec<&'static str>>>,
) -> (Arc<Mutex<dyn VirtioDevice>>, Arc<Mutex<DeviceState>>) {
    let state = Arc::new(Mutex::new(DeviceState::default()));
    let device = TransportDevice {
        spec,
        state: Arc::clone(&state),
        log,
    };
    (Arc::new(Mutex::new(device)), state)
}

impl VirtioDevice for TransportDevice {
    fn spec(&self) -> &DeviceSpec {
        &self.spec
    }

    fn set_features(&mut self, negotiated: u64) -> Result<(), FeatureError> {
        let unsupported = negotiated & !self.spec.features;
        if unsupported != 0 {
            return Err(FeatureError { unsupported });
        }
        let mut state = self.state.lock().unwrap();
        if state.log_set_features {
            self.log.lock().unwrap().push("set_features");
        }
        state.features = negotiated;
        state.set_features_calls += 1;
        Ok(())
    }

    fn read_config(&mut self, offset: u64, data: &mut [u8]) -> Result<(), DeviceError> {
        let mut state = self.state.lock().unwrap();
        state.reads.push((offset, data.len()));
        if let Some(error) = state.config_error {
            return Err(error);
        }
        for (index, byte) in data.iter_mut().enumerate() {
            *byte = (offset as u8).wrapping_add(index as u8);
        }
        Ok(())
    }

    fn write_config(&mut self, offset: u64, data: &[u8]) -> Result<(), DeviceError> {
        let mut state = self.state.lock().unwrap();
        state.writes.push((offset, data.to_vec()));
        if let Some(error) = state.config_error {
            return Err(error);
        }
        Ok(())
    }

    fn activate(&mut self, ctx: ActivationContext) -> Result<(), DeviceError> {
        let mut state = self.state.lock().unwrap();
        self.log.lock().unwrap().push("activate");
        state.activation = Some(ctx);
        if let Some(error) = state.activate_error {
            return Err(error);
        }
        Ok(())
    }

    fn reset(&mut self) -> Result<(), DeviceError> {
        let mut state = self.state.lock().unwrap();
        self.log.lock().unwrap().push("reset");
        state.resets += 1;
        state.features = 0;
        state.activation = None;
        state.restored_snapshot = None;
        if let Some(error) = state.reset_error {
            return Err(error);
        }
        Ok(())
    }

    fn on_event(&mut self, event: DeviceEvent) -> Result<(), DeviceError> {
        self.state.lock().unwrap().events.push(event);
        Ok(())
    }

    fn save_state(&self) -> Result<VirtioDeviceSnapshot, SnapshotError> {
        if self.spec.snapshot == SnapshotSupport::Unsupported {
            return Err(SnapshotError::Unsupported);
        }
        let state = self.state.lock().unwrap();
        let queues = match &state.save_queues_override {
            Some(override_queues) => override_queues.clone(),
            None => state
                .activation
                .as_ref()
                .ok_or(SnapshotError::InvalidState("device is not active"))?
                .queues
                .save()?
                .into_iter()
                .map(QueueSnapshot::from)
                .collect(),
        };
        Ok(VirtioDeviceSnapshot {
            queues,
            device: DeviceSnapshot {
                format: 1,
                version: 1,
                payload: state.features.to_le_bytes().to_vec(),
            },
        })
    }

    fn restore_state(
        &mut self,
        snapshot: DeviceSnapshot,
        ctx: RestoreContext,
    ) -> Result<(), DeviceError> {
        let mut state = self.state.lock().unwrap();
        self.log.lock().unwrap().push("restore_state");
        if state.restore_panic {
            drop(state);
            panic!("device restore_state boom");
        }
        if let Some(error) = state.restore_error {
            return Err(error);
        }
        state.restored_snapshot = Some(snapshot);
        state.activation = Some(ctx.into_activation());
        Ok(())
    }

    fn snapshot_requires_activation(&self) -> bool {
        self.state.lock().unwrap().requires_activation
    }
}

struct Registrar;

impl EventRegistrar for Registrar {
    fn register(&self, _source: Box<dyn EventSource>) -> Result<SourceId, EventError> {
        Ok(SourceId(1))
    }

    fn deregister(&self, _id: SourceId) {}
}

struct RecordingWorker {
    log: Arc<Mutex<Vec<&'static str>>>,
    prepare_error: Mutex<Option<DeviceError>>,
    start_error: Mutex<Option<DeviceError>>,
    stop_error: Mutex<Option<DeviceError>>,
    starts: AtomicUsize,
    stops: AtomicUsize,
    kicks: Mutex<Vec<u16>>,
    pending: AtomicU32,
    pending_kicks_error: Mutex<Option<SnapshotError>>,
}

impl RecordingWorker {
    fn new(log: Arc<Mutex<Vec<&'static str>>>) -> Self {
        Self {
            log,
            prepare_error: Mutex::new(None),
            start_error: Mutex::new(None),
            stop_error: Mutex::new(None),
            starts: AtomicUsize::new(0),
            stops: AtomicUsize::new(0),
            kicks: Mutex::new(Vec::new()),
            pending: AtomicU32::new(0),
            pending_kicks_error: Mutex::new(None),
        }
    }
}

impl WorkerControl for RecordingWorker {
    fn prepare(&self) -> Result<WorkerContext, DeviceError> {
        self.log.lock().unwrap().push("prepare");
        match *self.prepare_error.lock().unwrap() {
            Some(error) => Err(error),
            None => Ok(WorkerContext {
                events: Arc::new(Registrar),
                waker: Arc::new(|| {}),
            }),
        }
    }

    fn kick(&self, index: u16) {
        self.kicks.lock().unwrap().push(index);
    }

    fn cancel_prepare(&self) {
        self.log.lock().unwrap().push("cancel");
    }

    fn start(&self) -> Result<(), DeviceError> {
        self.starts.fetch_add(1, Ordering::SeqCst);
        self.log.lock().unwrap().push("start");
        match *self.start_error.lock().unwrap() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn stop(&self) -> Result<(), DeviceError> {
        self.stops.fetch_add(1, Ordering::SeqCst);
        self.log.lock().unwrap().push("stop");
        match *self.stop_error.lock().unwrap() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn pending_kicks(&self) -> Result<u32, SnapshotError> {
        if let Some(error) = self.pending_kicks_error.lock().unwrap().clone() {
            return Err(error);
        }
        Ok(self.pending.load(Ordering::SeqCst))
    }
}

struct Fixture {
    transport: MmioTransport,
    state: Arc<Mutex<DeviceState>>,
    interrupt: Arc<MmioInterrupt>,
    vm: Arc<MockVm>,
    worker: Arc<RecordingWorker>,
    events: EventLoop,
    log: Arc<Mutex<Vec<&'static str>>>,
}

#[derive(Debug, PartialEq, Eq)]
struct QueueSummary {
    ready: bool,
    size: u16,
    desc: u64,
    avail: u64,
    used: u64,
    event_idx: bool,
}

fn make(spec: DeviceSpec) -> Fixture {
    let memory = Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x10000)]).unwrap());
    let vm = Arc::new(MockVm::new());
    let interrupt = Arc::new(MmioInterrupt::new(IrqLine::new(vm.clone(), LINE)));
    let log = Arc::new(Mutex::new(Vec::new()));
    let worker = Arc::new(RecordingWorker::new(Arc::clone(&log)));
    let events = EventLoop::new().unwrap();
    let (device, state) = device(spec, Arc::clone(&log));
    let transport = MmioTransport::new(
        device,
        Arc::clone(&interrupt),
        MmioResources {
            memory: memory.into(),
            sender: events.sender(),
            worker: Arc::clone(&worker) as Arc<dyn WorkerControl>,
        },
    )
    .unwrap();
    Fixture {
        transport,
        state,
        interrupt,
        vm,
        worker,
        events,
        log,
    }
}

fn try_make(spec: DeviceSpec) -> crate::error::Result<MmioTransport> {
    let memory = Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x10000)]).unwrap());
    let vm = Arc::new(MockVm::new());
    let interrupt = Arc::new(MmioInterrupt::new(IrqLine::new(vm, LINE)));
    let log = Arc::new(Mutex::new(Vec::new()));
    let worker = Arc::new(RecordingWorker::new(log));
    let events = EventLoop::new().unwrap();
    let (device, _) = device(spec, Arc::new(Mutex::new(Vec::new())));
    MmioTransport::new(
        device,
        interrupt,
        MmioResources {
            memory: memory.into(),
            sender: events.sender(),
            worker,
        },
    )
}

impl Fixture {
    fn read(&mut self, offset: u64) -> u32 {
        let mut data = [0u8; 4];
        self.transport.read(offset, &mut data);
        u32::from_le_bytes(data)
    }

    fn write(&mut self, offset: u64, value: u32) {
        self.transport.write(offset, &value.to_le_bytes());
    }

    fn status(&mut self) -> u8 {
        self.read(0x070) as u8
    }

    fn set_status(&mut self, bits: u8) {
        self.write(0x070, u32::from(bits));
    }

    fn negotiate_with(&mut self, features: u64) {
        self.set_status(ACKNOWLEDGE);
        self.set_status(ACKNOWLEDGE | DRIVER);
        self.write(0x014, 0);
        self.write(0x024, 0);
        self.write(0x020, features as u32);
        self.write(0x014, 1);
        self.write(0x024, 1);
        self.write(0x020, (features >> 32) as u32);
        self.set_status(ACKNOWLEDGE | DRIVER | FEATURES_OK);
    }

    fn negotiate(&mut self) {
        self.negotiate_with(VERSION_1 | 0b111);
    }

    fn configure_queue(
        &mut self,
        index: u32,
        size: u32,
        desc: u64,
        avail: u64,
        used: u64,
        ready: u32,
    ) {
        self.write(0x030, index);
        self.write(0x038, size);
        self.write(0x080, desc as u32);
        self.write(0x084, (desc >> 32) as u32);
        self.write(0x090, avail as u32);
        self.write(0x094, (avail >> 32) as u32);
        self.write(0x0a0, used as u32);
        self.write(0x0a4, (used >> 32) as u32);
        self.write(0x044, ready);
    }

    fn activate(&mut self) {
        self.configure_queue(1, 4, 0x2000, 0x8100, 0x9100, 0);
        self.configure_queue(0, 8, 0x1000, 0x8000, 0x9000, 1);
        self.set_status(ACKNOWLEDGE | DRIVER | FEATURES_OK | DRIVER_OK);
    }

    fn activation_queues(&self) -> Vec<QueueSummary> {
        let state = self.state.lock().unwrap();
        let queues = &state
            .activation
            .as_ref()
            .expect("the device is activated")
            .queues;
        (0..queues.len())
            .map(|index| {
                let queue = queues.state(index).expect("the queue slot exists");
                QueueSummary {
                    ready: queue.ready,
                    size: queue.size,
                    desc: queue.desc_table,
                    avail: queue.avail_ring,
                    used: queue.used_ring,
                    event_idx: queue.event_idx_enabled,
                }
            })
            .collect()
    }
}

#[test]
fn identity_registers_and_unknown_offsets() {
    let mut fixture = make(spec(0b111));
    assert_eq!(fixture.read(0x000), 0x7472_6976);
    assert_eq!(fixture.read(0x004), 2);
    assert_eq!(fixture.read(0x008), 1);
    assert_eq!(fixture.read(0x00c), 0);
    for offset in [0x028, 0x03c, 0x040, 0x0c0, 0x1000] {
        assert_eq!(fixture.read(offset), 0, "offset {offset:#x}");
    }
    fixture.write(0x028, 1);
    assert_eq!(fixture.read(0x028), 0);
}

#[test]
fn shared_memory_registers_report_no_region() {
    let mut fixture = make(spec(0b111));
    for offset in [0x0b0, 0x0b4, 0x0b8, 0x0bc] {
        assert_eq!(fixture.read(offset), u32::MAX, "offset {offset:#x}");
    }
}

#[test]
fn control_accesses_must_be_aligned_four_byte_accesses() {
    let mut fixture = make(spec(0b111));
    let mut one = [0u8; 1];
    fixture.transport.read(0x000, &mut one);
    assert_eq!(one, [0]);
    let mut two = [0u8; 2];
    fixture.transport.read(0x000, &mut two);
    assert_eq!(two, [0, 0]);
    let mut eight = [0u8; 8];
    fixture.transport.read(0x000, &mut eight);
    assert_eq!(eight, [0; 8]);
    let mut unaligned = [0u8; 4];
    fixture.transport.read(0x002, &mut unaligned);
    assert_eq!(unaligned, [0; 4]);

    fixture.transport.write(0x070, &[ACKNOWLEDGE]);
    assert_eq!(fixture.status(), 0);
    fixture.transport.write(0x002, &[1, 0, 0, 0]);
    assert_eq!(fixture.status(), 0);
}

#[test]
fn feature_pages_include_version_1() {
    let mut fixture = make(spec(0b111));
    assert_eq!(fixture.read(0x010), 0b111);
    fixture.write(0x014, 1);
    assert_eq!(fixture.read(0x010), 1);
    fixture.write(0x014, 2);
    assert_eq!(fixture.read(0x010), 0);
}

#[test]
fn features_reach_the_device_once_without_transport_bits() {
    let mut fixture = make(spec(0b111));
    fixture.negotiate();
    {
        let state = fixture.state.lock().unwrap();
        assert_eq!(state.features, 0b111);
        assert_eq!(state.set_features_calls, 1);
    }
    assert_eq!(fixture.status(), ACKNOWLEDGE | DRIVER | FEATURES_OK);
}

#[test]
fn features_ok_fails_without_version_1() {
    let mut fixture = make(spec(0b111));
    fixture.negotiate_with(0b111);
    assert_eq!(fixture.status() & FEATURES_OK, 0);
    assert_eq!(fixture.state.lock().unwrap().set_features_calls, 0);
}

#[test]
fn features_ok_rejects_unoffered_features() {
    let mut fixture = make(spec(0b111));
    fixture.negotiate_with(VERSION_1 | 0b111 | 0b1000);
    assert_eq!(fixture.status() & FEATURES_OK, 0);
    assert_eq!(fixture.state.lock().unwrap().set_features_calls, 0);
}

#[test]
fn config_reads_work_before_features_ok_and_split_eight_bytes() {
    let mut fixture = make(spec(0b111));
    let mut four = [0u8; 4];
    fixture.transport.read(0x100, &mut four);
    assert_eq!(four, [0, 1, 2, 3]);
    assert_eq!(fixture.state.lock().unwrap().reads, [(0, 4)]);

    let mut eight = [0u8; 8];
    fixture.transport.read(0x100, &mut eight);
    assert_eq!(eight, [0, 1, 2, 3, 4, 5, 6, 7]);
    assert_eq!(
        fixture.state.lock().unwrap().reads,
        [(0, 4), (0, 4), (4, 4)]
    );
    assert_eq!(fixture.state.lock().unwrap().set_features_calls, 0);
}

#[test]
fn config_writes_are_forwarded() {
    let mut fixture = make(spec(0b111));
    fixture.transport.write(0x100, &[7, 8, 9, 10]);
    assert_eq!(
        fixture.state.lock().unwrap().writes,
        [(0, vec![7, 8, 9, 10])]
    );
}

#[test]
fn queue_registers_are_gated_on_features_ok() {
    let mut fixture = make(spec(0b111));
    fixture.write(0x030, 1);
    fixture.write(0x038, 4);
    fixture.write(0x044, 1);
    assert_eq!(fixture.read(0x034), 8);
    assert_eq!(fixture.read(0x044), 0);

    fixture.negotiate();
    assert_eq!(fixture.read(0x034), 8);
    fixture.write(0x030, 1);
    assert_eq!(fixture.read(0x034), 4);
    fixture.write(0x030, 2);
    assert_eq!(fixture.read(0x034), 0);
}

#[test]
fn activation_builds_a_dense_queue_vector() {
    let mut fixture = make(spec(0b111));
    fixture.negotiate();
    fixture.activate();

    let queues = fixture.activation_queues();
    assert_eq!(queues.len(), 2);
    assert!(queues[0].ready);
    assert_eq!(queues[0].size, 8);
    assert_eq!(queues[0].desc, 0x1000);
    assert_eq!(queues[0].avail, 0x8000);
    assert_eq!(queues[0].used, 0x9000);
    assert!(!queues[1].ready);
    assert_eq!(fixture.worker.starts.load(Ordering::SeqCst), 1);
    assert_eq!(
        *fixture.log.lock().unwrap(),
        ["prepare", "activate", "start"]
    );
    assert_eq!(
        fixture.status(),
        ACKNOWLEDGE | DRIVER | FEATURES_OK | DRIVER_OK
    );
}

#[test]
fn activation_failure_rolls_back_and_needs_reset() {
    let mut fixture = make(spec(0b111));
    fixture.negotiate();
    fixture.configure_queue(0, 0, 0x1000, 0x8000, 0x9000, 1);
    fixture.configure_queue(1, 4, 0x2000, 0x8100, 0x9100, 0);
    fixture.set_status(ACKNOWLEDGE | DRIVER | FEATURES_OK | DRIVER_OK);

    let state = fixture.state.lock().unwrap();
    assert!(state.activation.is_none());
    assert_eq!(state.resets, 1);
    drop(state);
    assert_eq!(fixture.status() & DRIVER_OK, 0);
    assert_ne!(fixture.status() & NEEDS_RESET, 0);
    assert_eq!(fixture.worker.starts.load(Ordering::SeqCst), 0);
    assert_eq!(*fixture.log.lock().unwrap(), ["prepare", "cancel", "reset"]);
    assert_ne!(fixture.read(0x060) & 0x2, 0);
}

#[test]
fn a_prepare_failure_needs_reset_without_activating() {
    let mut fixture = make(spec(0b111));
    *fixture.worker.prepare_error.lock().unwrap() = Some(DeviceError::Fatal("worker"));
    fixture.negotiate();
    fixture.activate();

    assert!(fixture.state.lock().unwrap().activation.is_none());
    assert_eq!(*fixture.log.lock().unwrap(), ["prepare"]);
    assert_eq!(fixture.status() & DRIVER_OK, 0);
    assert_ne!(fixture.status() & NEEDS_RESET, 0);
    assert_ne!(fixture.read(0x060) & 0x2, 0);
    assert!(matches!(
        fixture.events.wait(Some(Duration::ZERO)).unwrap(),
        Some(Event::DeviceFailed(Error::VirtioDevice { .. }))
    ));
    fixture.write(0x050, 0);
    assert!(fixture.worker.kicks.lock().unwrap().is_empty());
}

#[test]
fn driver_ok_without_features_ok_needs_reset() {
    let mut fixture = make(spec(0b111));
    fixture.set_status(ACKNOWLEDGE);
    fixture.set_status(ACKNOWLEDGE | DRIVER);
    fixture.set_status(ACKNOWLEDGE | DRIVER | DRIVER_OK);

    assert_eq!(fixture.status() & DRIVER_OK, 0);
    assert_ne!(fixture.status() & NEEDS_RESET, 0);
    assert_eq!(fixture.worker.starts.load(Ordering::SeqCst), 0);
}

#[test]
fn status_writes_are_cumulative() {
    let mut fixture = make(spec(0b111));
    fixture.set_status(ACKNOWLEDGE);
    assert_eq!(fixture.status(), ACKNOWLEDGE);
    fixture.set_status(DRIVER);
    assert_eq!(fixture.status(), ACKNOWLEDGE | DRIVER);
}

#[test]
fn a_status_write_with_reserved_high_bits_does_not_reset() {
    let mut fixture = make(spec(0b111));
    fixture.negotiate();
    fixture.activate();

    fixture.write(0x070, 0x100);

    assert_eq!(
        fixture.status(),
        ACKNOWLEDGE | DRIVER | FEATURES_OK | DRIVER_OK,
        "a nonzero write whose low byte is zero is not Status=0"
    );
    assert_eq!(fixture.state.lock().unwrap().resets, 0);
    assert_eq!(fixture.worker.stops.load(Ordering::SeqCst), 0);
}

#[test]
fn queue_ready_zero_keeps_the_configuration() {
    let mut fixture = make(spec(0b111));
    fixture.negotiate();
    fixture.configure_queue(0, 8, 0x1000, 0x8000, 0x9000, 1);
    fixture.write(0x044, 0);
    assert_eq!(fixture.read(0x044), 0);
    fixture.write(0x044, 1);
    fixture.configure_queue(1, 4, 0x2000, 0x8100, 0x9100, 0);
    fixture.set_status(ACKNOWLEDGE | DRIVER | FEATURES_OK | DRIVER_OK);

    let queues = fixture.activation_queues();
    assert!(queues[0].ready);
    assert_eq!(queues[0].desc, 0x1000);
}

#[test]
fn post_driver_ok_queue_writes_are_rejected() {
    let mut fixture = make(spec(0b111));
    fixture.negotiate();
    fixture.activate();

    assert_eq!(fixture.read(0x044), 1);
    fixture.write(0x044, 0);
    assert_eq!(fixture.read(0x044), 1);
    fixture.write(0x030, 1);
    assert_eq!(fixture.read(0x034), 8);
    fixture.write(0x038, 4);
    fixture.write(0x080, 0);
    fixture.write(0x084, 0);

    let queues = fixture.activation_queues();
    assert_eq!(queues[0].size, 8);
    assert_eq!(queues[0].desc, 0x1000);
}

#[test]
fn status_zero_stops_the_worker_then_resets() {
    let mut fixture = make(spec(0b111));
    fixture.negotiate();
    fixture.activate();
    fixture.interrupt.raise_config();
    assert_eq!(fixture.read(0x0fc), 1);

    fixture.set_status(0);

    assert_eq!(fixture.status(), 0);
    assert_eq!(fixture.read(0x060), 0);
    assert_eq!(fixture.worker.stops.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.state.lock().unwrap().resets, 1);
    assert_eq!(
        *fixture.log.lock().unwrap(),
        ["prepare", "activate", "start", "stop", "reset"]
    );
    assert_eq!(fixture.read(0x0fc), 1);
    assert_eq!(fixture.read(0x034), 8);
    assert_eq!(fixture.read(0x044), 0);

    fixture.negotiate();
    fixture.activate();
    assert_eq!(fixture.worker.starts.load(Ordering::SeqCst), 2);
    assert_eq!(fixture.state.lock().unwrap().resets, 1);
}

#[test]
fn queue_notify_kicks_in_range_queues_once_active() {
    let mut fixture = make(spec(0b111));
    fixture.write(0x050, 0);
    assert!(fixture.worker.kicks.lock().unwrap().is_empty());

    fixture.negotiate();
    fixture.activate();
    fixture.write(0x050, 0);
    fixture.write(0x050, 0x1_0001);
    fixture.write(0x050, 9);
    assert_eq!(*fixture.worker.kicks.lock().unwrap(), [0, 1]);
}

#[test]
fn a_fatal_config_error_ends_the_vm_without_stopping_the_worker() {
    let mut fixture = make(spec(0b111));
    fixture.negotiate();
    fixture.activate();
    fixture.state.lock().unwrap().config_error = Some(DeviceError::Fatal("test"));

    let mut data = [0u8; 4];
    fixture.transport.read(0x100, &mut data);

    assert_eq!(fixture.worker.stops.load(Ordering::SeqCst), 0);
    assert!(!fixture.log.lock().unwrap().contains(&"stop"));
    match fixture.events.wait(Some(Duration::ZERO)).unwrap() {
        Some(Event::DeviceFailed(Error::VirtioDevice { device, reason })) => {
            assert_eq!(device, "test");
            assert_eq!(reason, "test");
        }
        other => panic!("unexpected event: {other:?}"),
    }
}

#[test]
fn a_needs_reset_config_error_sets_the_status_and_config_interrupt() {
    let mut fixture = make(spec(0b111));
    fixture.negotiate();
    fixture.state.lock().unwrap().config_error = Some(DeviceError::NeedsReset("test"));

    let mut data = [0u8; 4];
    fixture.transport.read(0x100, &mut data);

    assert_ne!(fixture.status() & NEEDS_RESET, 0);
    assert_ne!(fixture.read(0x060) & 0x2, 0);
}

#[test]
fn worker_start_failure_needs_reset_and_ends_the_vm() {
    let mut fixture = make(spec(0b111));
    *fixture.worker.start_error.lock().unwrap() = Some(DeviceError::Fatal("worker"));
    fixture.negotiate();
    fixture.activate();

    assert_eq!(fixture.worker.starts.load(Ordering::SeqCst), 1);
    assert_eq!(
        *fixture.log.lock().unwrap(),
        ["prepare", "activate", "start", "cancel"]
    );
    assert_eq!(fixture.state.lock().unwrap().resets, 0);
    assert_ne!(fixture.status() & NEEDS_RESET, 0);
    assert!(matches!(
        fixture.events.wait(Some(Duration::ZERO)).unwrap(),
        Some(Event::DeviceFailed(Error::VirtioDevice { .. }))
    ));
    fixture.write(0x050, 0);
    assert!(fixture.worker.kicks.lock().unwrap().is_empty());
}

#[test]
fn worker_stop_failure_skips_the_device_reset() {
    let mut fixture = make(spec(0b111));
    fixture.negotiate();
    fixture.activate();
    *fixture.worker.stop_error.lock().unwrap() = Some(DeviceError::Fatal("worker"));

    fixture.set_status(0);

    assert_eq!(fixture.worker.stops.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.state.lock().unwrap().resets, 0);
    assert!(matches!(
        fixture.events.wait(Some(Duration::ZERO)).unwrap(),
        Some(Event::DeviceFailed(Error::VirtioDevice { .. }))
    ));
}

#[test]
fn the_constructor_rejects_an_unusable_specification() {
    let cases = [
        DeviceSpec {
            device_id: 0,
            ..spec(0b111)
        },
        DeviceSpec {
            config_len: super::super::MAX_CONFIG_LEN + 1,
            ..spec(0b111)
        },
        DeviceSpec {
            queue_max: &[8; 17],
            ..spec(0b111)
        },
        DeviceSpec {
            queue_max: &[3],
            ..spec(0b111)
        },
    ];
    for case in cases {
        assert!(matches!(try_make(case), Err(Error::VirtioDevice { .. })));
    }
}

#[test]
fn event_idx_is_applied_when_negotiated() {
    let mut fixture = make(spec(1 << 29));
    fixture.negotiate_with(VERSION_1 | (1 << 29));
    fixture.activate();

    let queues = fixture.activation_queues();
    assert!(queues[0].event_idx);
    assert!(queues[1].event_idx);
}

#[test]
fn failed_stops_the_worker_without_resetting_the_device() {
    let mut fixture = make(spec(0b111));
    fixture.negotiate();
    fixture.activate();

    fixture.set_status(0x80);
    assert_eq!(fixture.worker.stops.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.state.lock().unwrap().resets, 0);
    assert_ne!(fixture.status() & 0x80, 0);

    fixture.set_status(0);
    assert_eq!(fixture.state.lock().unwrap().resets, 1);
    assert_eq!(fixture.status(), 0);
}

#[test]
fn a_chipset_dispatches_mmio_to_the_transport() {
    const BASE: u64 = 0xd000_0000;

    let vm = Arc::new(MockVm::new());
    let events = EventLoop::new().unwrap();
    let memory = Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x10000)]).unwrap());
    let log = Arc::new(Mutex::new(Vec::new()));
    let worker = Arc::new(RecordingWorker::new(Arc::clone(&log)));
    let (device, _state) = device(spec(0b111), log);
    let interrupt_slot = Arc::new(Mutex::new(None));
    let slot = Arc::clone(&interrupt_slot);

    let mut builder = ChipsetBuilder::new(vm.clone(), events.sender());
    builder
        .add("virtio-test", move |resources| {
            resources.mmio(BASE, MMIO_WINDOW_LEN);
            let interrupt = Arc::new(MmioInterrupt::new(resources.line(LINE)));
            *slot.lock().unwrap() = Some(Arc::clone(&interrupt));
            MmioTransport::new(
                device,
                interrupt,
                MmioResources {
                    memory: memory.into(),
                    sender: resources.event_sender(),
                    worker,
                },
            )
        })
        .unwrap();
    let chipset = builder.build().unwrap();

    let mut magic = [0u8; 4];
    assert!(
        chipset
            .dispatch(VcpuExit::MmioRead {
                guest_addr: BASE,
                bytes: &mut magic,
            })
            .is_none()
    );
    assert_eq!(u32::from_le_bytes(magic), 0x7472_6976);

    chipset.dispatch(VcpuExit::MmioWrite {
        guest_addr: BASE + 0x070,
        bytes: &1u32.to_le_bytes(),
    });
    let mut status = [0u8; 4];
    chipset.dispatch(VcpuExit::MmioRead {
        guest_addr: BASE + 0x070,
        bytes: &mut status,
    });
    assert_eq!(u32::from_le_bytes(status), 1);

    let interrupt = interrupt_slot
        .lock()
        .unwrap()
        .as_ref()
        .expect("the transport stored its interrupt")
        .clone();
    interrupt.raise();
    assert!(vm.calls().contains(&Call::SetIrqLine {
        line: LINE,
        level: true,
    }));
    assert_eq!(chipset.buses().mmio.unclaimed(), (0, 0));
}

#[test]
fn the_transport_claims_a_four_kib_window() {
    assert_eq!(MMIO_WINDOW_LEN, 0x1000);
}

#[test]
fn slots_hand_out_consecutive_windows_and_skip_the_rtc_line_until_exhausted() {
    let mut slots = Slots::new();
    for index in 0..Slots::CAPACITY {
        let slot = slots.take().unwrap();
        assert_eq!(slot.base, 0xd000_0000 + u64::from(index) * MMIO_WINDOW_LEN);
        assert_eq!(slot.gsi, if index < 3 { 5 + index } else { 6 + index });
    }
    assert_eq!(Slots::CAPACITY, 18);
    assert!(matches!(slots.take(), Err(Error::VirtioSlotsExhausted)));
    assert_eq!(
        Error::VirtioSlotsExhausted.to_string(),
        "no virtio-mmio slot is free"
    );
}

#[test]
fn a_slot_names_itself_the_way_the_kernel_parses_it() {
    let slot = Slots::new().take().unwrap();
    assert_eq!(slot.cmdline_arg(), "virtio_mmio.device=4K@0xd0000000:5");
    let second = Slot {
        base: 0xd000_1000,
        gsi: 6,
    };
    assert_eq!(second.cmdline_arg(), "virtio_mmio.device=4K@0xd0001000:6");
}

#[test]
fn announcing_puts_each_slot_first_within_the_command_line_budget() {
    let mut slots = Slots::new();
    let taken = [slots.take().unwrap(), slots.take().unwrap()];
    let mut cmdline = String::from("console=ttyS0");
    announce(&mut cmdline, &taken).unwrap();
    assert_eq!(
        cmdline,
        "virtio_mmio.device=4K@0xd0000000:5 virtio_mmio.device=4K@0xd0001000:6 console=ttyS0"
    );
    let mut empty = String::new();
    announce(&mut empty, &taken[..1]).unwrap();
    assert_eq!(empty, "virtio_mmio.device=4K@0xd0000000:5");

    let argument = taken[0].cmdline_arg();
    let mut full = "a".repeat(MAX_CMDLINE_BYTES - argument.len() - 1);
    assert!(matches!(
        announce(&mut full, &taken[..1]),
        Err(Error::InvalidCommandLine(
            "leaves no room for the virtio device arguments"
        ))
    ));
    let mut fits = "a".repeat(MAX_CMDLINE_BYTES - argument.len() - 2);
    announce(&mut fits, &taken[..1]).unwrap();
    assert_eq!(fits.len(), MAX_CMDLINE_BYTES - 1);
}

#[test]
fn announce_puts_the_device_arguments_before_any_init_arguments() {
    let mut slots = Slots::new();
    let taken = [slots.take().unwrap()];
    // A quoted value may hold ` -- `; the kernel reads it as one parameter,
    // so the device argument must not land inside the quotes.
    let mut quoted = String::from("console=ttyS0 label=\"a -- b\" -- x");
    announce(&mut quoted, &taken).unwrap();
    assert!(
        quoted.contains("label=\"a -- b\""),
        "the quoted value changed: {quoted}"
    );
    assert_eq!(
        quoted,
        "virtio_mmio.device=4K@0xd0000000:5 console=ttyS0 label=\"a -- b\" -- x"
    );

    let mut cmdline = String::from("console=ttyS0 init=/init -- --listen vsock://2695");
    announce(&mut cmdline, &taken).unwrap();
    assert_eq!(
        cmdline,
        "virtio_mmio.device=4K@0xd0000000:5 console=ttyS0 init=/init -- --listen vsock://2695"
    );
}

#[test]
fn add_device_puts_each_device_in_its_own_slot() {
    let vm = Arc::new(MockVm::new());
    let events = EventLoop::new().unwrap();
    let memory = Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x10000)]).unwrap());
    let workers = VirtioWorkers::new(events.sender()).unwrap();
    let mut controls = crate::control::ControlRegistry::default();
    let ctx = DeviceContext {
        memory: &memory.clone().into(),
        workers: &workers,
        controls: &mut controls,
    };

    let mut slots = Slots::new();
    let taken = [slots.take().unwrap(), slots.take().unwrap()];
    let mut builder = ChipsetBuilder::new(vm, events.sender());
    for (name, slot) in [("virtio-a", taken[0]), ("virtio-b", taken[1])] {
        let (device, _state) = device(spec(0b111), Arc::new(Mutex::new(Vec::new())));
        add_device(&mut builder, &ctx, name, slot, device).unwrap();
    }
    let chipset = builder.build().unwrap();

    for slot in taken {
        let mut magic = [0u8; 4];
        assert!(
            chipset
                .dispatch(VcpuExit::MmioRead {
                    guest_addr: slot.base,
                    bytes: &mut magic,
                })
                .is_none()
        );
        assert_eq!(u32::from_le_bytes(magic), 0x7472_6976);
    }
    workers.shutdown().unwrap();
}

fn postcard_roundtrip(state: &MmioTransportState) -> MmioTransportState {
    let bytes = postcard::to_allocvec(state).unwrap();
    postcard::from_bytes(&bytes).unwrap()
}

fn active_state_with_features(features: u64) -> MmioTransportState {
    let mut source = make(spec(features));
    source.negotiate_with(VERSION_1 | features);
    source.activate();
    source.interrupt.raise();
    source.interrupt.raise_config();
    source.write(0x014, 1);
    source.write(0x024, 1);
    let saved = source.transport.save_state().unwrap();
    postcard_roundtrip(&saved)
}

#[test]
fn inactive_transport_snapshot_roundtrips_negotiating_features_ok_and_failed_states() {
    // 1. Negotiating (before FEATURES_OK): set_features is NOT replayed, worker is untouched.
    {
        let mut src = make(spec(0b111));
        src.set_status(ACKNOWLEDGE | DRIVER);
        src.write(0x014, 1);
        src.write(0x024, 0);
        src.write(0x020, 0b101);
        src.write(0x024, 1);

        let saved = postcard_roundtrip(&src.transport.save_state().unwrap());
        assert!(!saved.active);
        assert!(!saved.features_ok);
        assert!(saved.device.is_none());

        let mut dst = make(spec(0b111));
        dst.state.lock().unwrap().log_set_features = true;
        dst.transport.restore_state(saved.clone()).unwrap();

        assert_eq!(dst.state.lock().unwrap().set_features_calls, 0);
        assert!(dst.log.lock().unwrap().is_empty());
        assert_eq!(dst.read(0x070) as u8, ACKNOWLEDGE | DRIVER);
        assert_eq!(dst.transport.save_state().unwrap(), saved);
    }

    // 2. FEATURES_OK-only with queue configuration: set_features IS replayed, zero worker calls.
    {
        let mut src = make(spec(0b111));
        src.negotiate_with(VERSION_1 | 0b101);
        src.configure_queue(0, 8, 0x1000, 0x8000, 0x9000, 1);
        src.configure_queue(1, 4, 0x2000, 0x8100, 0x9100, 0);
        src.write(0x030, 1);

        let saved = postcard_roundtrip(&src.transport.save_state().unwrap());
        assert!(!saved.active);
        assert!(saved.features_ok);
        assert!(saved.device.is_none());
        assert_eq!(
            saved.queues,
            TransportQueues::Config(vec![
                QueueConfig {
                    size: 8,
                    desc: 0x1000,
                    avail: 0x8000,
                    used: 0x9000,
                    ready: 1,
                },
                QueueConfig {
                    size: 4,
                    desc: 0x2000,
                    avail: 0x8100,
                    used: 0x9100,
                    ready: 0,
                },
            ])
        );

        let mut dst = make(spec(0b111));
        dst.state.lock().unwrap().log_set_features = true;
        dst.transport.restore_state(saved.clone()).unwrap();

        assert_eq!(dst.state.lock().unwrap().set_features_calls, 1);
        assert_eq!(dst.state.lock().unwrap().features, 0b101);
        assert_eq!(*dst.log.lock().unwrap(), ["set_features"]);
        assert_eq!(dst.transport.save_state().unwrap(), saved);
        assert_eq!(dst.read(0x044), 0); // queue_sel == 1
        dst.write(0x030, 0);
        assert_eq!(dst.read(0x044), 1);
        assert_eq!(dst.read(0x034), 8);
    }

    // 3. FAILED inactive transport: allowed to save and restore without device snapshot.
    {
        let mut src = make(spec(0b111));
        src.negotiate();
        src.set_status(0x80);

        let saved = postcard_roundtrip(&src.transport.save_state().unwrap());
        assert!(!saved.active);
        assert!(saved.device.is_none());
        assert_ne!(saved.interrupt.device_status & 0x80, 0);

        let mut dst = make(spec(0b111));
        dst.transport.restore_state(saved.clone()).unwrap();
        assert_eq!(dst.read(0x070) as u8, saved.interrupt.device_status);
        assert_eq!(dst.transport.save_state().unwrap(), saved);
    }
}

#[test]
fn transport_refuses_to_save_or_restore_an_inactive_device_that_requires_activation() {
    // A filesystem holds open handles only once active; an inactive record
    // could not carry them, so the transport refuses instead of writing a
    // snapshot that silently drops the session.
    let mut src = make(spec(0b111));
    src.state.lock().unwrap().requires_activation = true;
    src.negotiate_with(VERSION_1 | 0b101);
    assert!(matches!(
        src.transport.save_state(),
        Err(SnapshotError::InvalidState(
            "inactive device requires activation to snapshot"
        ))
    ));

    // The same device refuses an inactive record saved by another build.
    let mut other = make(spec(0b111));
    other.negotiate_with(VERSION_1 | 0b101);
    let saved = postcard_roundtrip(&other.transport.save_state().unwrap());
    assert!(!saved.active);
    let mut dst = make(spec(0b111));
    dst.state.lock().unwrap().requires_activation = true;
    dst.state.lock().unwrap().log_set_features = true;
    assert!(matches!(
        dst.transport.restore_state(saved),
        Err(SnapshotError::InvalidState(
            "inactive snapshot of a device that requires activation"
        ))
    ));
    assert_eq!(dst.status(), 0);
    assert!(dst.log.lock().unwrap().is_empty());
}

#[test]
fn active_transport_snapshot_roundtrips_and_enforces_lifecycle_order() {
    let saved = active_state_with_features(0b111);
    assert!(saved.active);
    assert!(saved.features_ok);
    assert!(saved.device.is_some());

    let mut dst = make(spec(0b111));
    dst.state.lock().unwrap().log_set_features = true;
    dst.transport.restore_state(saved.clone()).unwrap();

    // Restoring interrupt registers must not pulse the edge-triggered IRQ line.
    assert!(dst.vm.calls().is_empty());
    assert_eq!(
        *dst.log.lock().unwrap(),
        ["set_features", "prepare", "restore_state", "start"]
    );
    assert_eq!(dst.state.lock().unwrap().features, 0b111);
    assert_eq!(dst.read(0x060), 0x3);
    assert_eq!(dst.read(0x0fc), 1);
    assert_eq!(
        dst.read(0x070) as u8,
        ACKNOWLEDGE | DRIVER | FEATURES_OK | DRIVER_OK
    );

    // QueueNotify kicks the restored worker.
    dst.write(0x050, 0);
    assert_eq!(*dst.worker.kicks.lock().unwrap(), [0]);

    // Config space reads work.
    let mut cfg = [0u8; 4];
    dst.transport.read(0x100, &mut cfg);
    assert_eq!(cfg, [0, 1, 2, 3]);

    // Queue writes are ignored while active (not in reset); queue_sel stays 0.
    dst.write(0x030, 1);
    dst.write(0x044, 0);
    assert_eq!(dst.read(0x044), 1);

    assert_eq!(dst.transport.save_state().unwrap(), saved);
}

#[test]
fn unsupported_and_needs_reset_states_are_rejected() {
    // SnapshotSupport::Unsupported rejects save & restore in both inactive and active states.
    let unsupported_inactive = make(DeviceSpec {
        snapshot: SnapshotSupport::Unsupported,
        ..spec(0b111)
    });
    assert_eq!(
        unsupported_inactive.transport.save_state().err(),
        Some(SnapshotError::Unsupported)
    );

    let mut unsupported_active = make(DeviceSpec {
        snapshot: SnapshotSupport::Unsupported,
        ..spec(0b111)
    });
    unsupported_active.negotiate();
    unsupported_active.activate();
    assert_eq!(
        unsupported_active.transport.save_state().err(),
        Some(SnapshotError::Unsupported)
    );

    let mut unsupported_restore = make(DeviceSpec {
        snapshot: SnapshotSupport::Unsupported,
        ..spec(0b111)
    });
    assert_eq!(
        unsupported_restore
            .transport
            .restore_state(active_state_with_features(0b111))
            .err(),
        Some(SnapshotError::Unsupported)
    );

    // Active transport with NEEDS_RESET is rejected by save_state.
    let mut active_needs_reset = make(spec(0b111));
    active_needs_reset.negotiate();
    active_needs_reset.activate();
    active_needs_reset.interrupt.set_needs_reset();
    assert!(matches!(
        active_needs_reset.transport.save_state(),
        Err(SnapshotError::InvalidState(_))
    ));
}

#[test]
fn restore_state_rejects_invalid_states_without_side_effects() {
    let valid_active = active_state_with_features(0b111);

    // Non-cold transport rejected.
    let mut non_cold = make(spec(0b111));
    non_cold.set_status(ACKNOWLEDGE);
    assert!(matches!(
        non_cold.transport.restore_state(valid_active.clone()),
        Err(SnapshotError::InvalidState(
            "transport is not in reset state"
        ))
    ));
    assert_eq!(non_cold.status(), ACKNOWLEDGE);

    // Device ID mismatch.
    let mut bad_id = valid_active.clone();
    bad_id.device_id = 99;
    let mut dst = make(spec(0b111));
    assert!(matches!(
        dst.transport.restore_state(bad_id),
        Err(SnapshotError::InvalidState("device ID mismatch"))
    ));
    assert_eq!(dst.status(), 0);

    // Unsupported features.
    let mut bad_features = valid_active.clone();
    bad_features.driver_features |= 1 << 20;
    assert!(matches!(
        dst.transport.restore_state(bad_features),
        Err(SnapshotError::InvalidState("unsupported driver features"))
    ));

    // Missing VIRTIO_F_VERSION_1.
    let mut no_v1 = valid_active.clone();
    no_v1.driver_features &= !VERSION_1;
    assert!(matches!(
        dst.transport.restore_state(no_v1),
        Err(SnapshotError::InvalidState("missing VIRTIO_F_VERSION_1"))
    ));

    // Invalid interrupt status bits & device status bits.
    let mut bad_irq = valid_active.clone();
    bad_irq.interrupt.status = 0x4;
    assert!(matches!(
        dst.transport.restore_state(bad_irq),
        Err(SnapshotError::InvalidState("invalid interrupt status bits"))
    ));

    let mut bad_dev_status = valid_active.clone();
    bad_dev_status.interrupt.device_status |= 0x20;
    assert!(matches!(
        dst.transport.restore_state(bad_dev_status),
        Err(SnapshotError::InvalidState("invalid device status bits"))
    ));

    // Queue count mismatch, invalid size, avail == 0, out-of-bounds memory on active snapshots.
    let mut bad_q_count = valid_active.clone();
    let TransportQueues::Active(ref mut qs) = bad_q_count.queues else {
        panic!("expected active queues");
    };
    qs.pop();
    assert!(matches!(
        dst.transport.restore_state(bad_q_count),
        Err(SnapshotError::InvalidState("virtio queue count mismatch"))
    ));

    let mut bad_q_size = valid_active.clone();
    let TransportQueues::Active(ref mut qs) = bad_q_size.queues else {
        panic!("expected active queues");
    };
    qs[0].size = 6; // not a power of two
    assert!(matches!(
        dst.transport.restore_state(bad_q_size),
        Err(SnapshotError::InvalidState("invalid virtio queue state"))
    ));

    let mut zero_q_size = valid_active.clone();
    let TransportQueues::Active(ref mut qs) = zero_q_size.queues else {
        panic!("expected active queues");
    };
    qs[0].size = 0;
    assert!(matches!(
        dst.transport.restore_state(zero_q_size),
        Err(SnapshotError::InvalidState("invalid virtio queue state"))
    ));

    let mut oversized_q_size = valid_active.clone();
    let TransportQueues::Active(ref mut qs) = oversized_q_size.queues else {
        panic!("expected active queues");
    };
    qs[0].size = 16; // exceeds max_size 8
    assert!(matches!(
        dst.transport.restore_state(oversized_q_size),
        Err(SnapshotError::InvalidState("invalid virtio queue state"))
    ));

    let mut bad_q_avail = valid_active.clone();
    let TransportQueues::Active(ref mut qs) = bad_q_avail.queues else {
        panic!("expected active queues");
    };
    qs[0].avail_ring = 0;
    assert!(matches!(
        dst.transport.restore_state(bad_q_avail),
        Err(SnapshotError::InvalidState(
            "virtio queue avail_ring is zero"
        ))
    ));

    let mut bad_q_mem = valid_active.clone();
    let TransportQueues::Active(ref mut qs) = bad_q_mem.queues else {
        panic!("expected active queues");
    };
    qs[0].used_ring = 0x2_0000; // beyond 0x10000 guest RAM
    assert_eq!(
        dst.transport.restore_state(bad_q_mem).err(),
        Some(SnapshotError::Memory)
    );

    // Invalid ready value on inactive queue configs.
    let mut bad_q_ready = valid_active.clone();
    bad_q_ready.active = false;
    bad_q_ready.device = None;
    bad_q_ready.interrupt.device_status = ACKNOWLEDGE | DRIVER | FEATURES_OK;
    bad_q_ready.queues = TransportQueues::Config(vec![
        QueueConfig {
            ready: 2,
            ..QueueConfig::default()
        },
        QueueConfig::default(),
    ]);
    assert!(matches!(
        dst.transport.restore_state(bad_q_ready),
        Err(SnapshotError::InvalidState("invalid queue ready value"))
    ));

    // Invalid pending_kicks: out-of-range queue index or inactive transport.
    let mut oob_kicks = valid_active.clone();
    oob_kicks.pending_kicks = 1 << 2;
    assert!(matches!(
        dst.transport.restore_state(oob_kicks),
        Err(SnapshotError::InvalidState("invalid pending queue kicks"))
    ));

    let mut inactive_kicks = valid_active.clone();
    inactive_kicks.active = false;
    inactive_kicks.device = None;
    inactive_kicks.interrupt.device_status = ACKNOWLEDGE | DRIVER | FEATURES_OK;
    inactive_kicks.queues = TransportQueues::Config(vec![QueueConfig::default(); 2]);
    inactive_kicks.pending_kicks = 1;
    assert!(matches!(
        dst.transport.restore_state(inactive_kicks),
        Err(SnapshotError::InvalidState("invalid pending queue kicks"))
    ));

    // FEATURES_OK status bit without features_ok flag (and without FAILED/NEEDS_RESET).
    let mut bad_features_ok_status = valid_active.clone();
    bad_features_ok_status.active = false;
    bad_features_ok_status.device = None;
    bad_features_ok_status.features_ok = false;
    bad_features_ok_status.interrupt.device_status = ACKNOWLEDGE | DRIVER | FEATURES_OK;
    bad_features_ok_status.queues = TransportQueues::Config(vec![QueueConfig::default(); 2]);
    assert!(matches!(
        dst.transport.restore_state(bad_features_ok_status),
        Err(SnapshotError::InvalidState(
            "FEATURES_OK status bit requires features_ok"
        ))
    ));

    // active vs device: Option mismatch and inactive with DRIVER_OK.
    let mut active_no_dev = valid_active.clone();
    active_no_dev.device = None;
    assert!(matches!(
        dst.transport.restore_state(active_no_dev),
        Err(SnapshotError::InvalidState(_))
    ));

    let mut inactive_with_dev = valid_active.clone();
    inactive_with_dev.active = false;
    inactive_with_dev.queues = TransportQueues::Config(vec![QueueConfig::default(); 2]);
    assert!(matches!(
        dst.transport.restore_state(inactive_with_dev),
        Err(SnapshotError::InvalidState(_))
    ));

    let mut inactive_driver_ok = valid_active;
    inactive_driver_ok.active = false;
    inactive_driver_ok.device = None;
    inactive_driver_ok.queues = TransportQueues::Config(vec![QueueConfig::default(); 2]);
    assert!(matches!(
        dst.transport.restore_state(inactive_driver_ok),
        Err(SnapshotError::InvalidState(_))
    ));
    assert_eq!(dst.status(), 0);
}

#[test]
fn active_restore_rolls_back_on_prepare_device_and_start_failures() {
    let saved = active_state_with_features(0b111);

    // 1. worker.prepare() fails.
    {
        let mut dst = make(spec(0b111));
        *dst.worker.prepare_error.lock().unwrap() = Some(DeviceError::Fatal("prepare boom"));
        assert_eq!(
            dst.transport.restore_state(saved.clone()).err(),
            Some(SnapshotError::Device(DeviceError::Fatal("prepare boom")))
        );
        assert_eq!(*dst.log.lock().unwrap(), ["prepare", "reset"]);
        assert_eq!(dst.interrupt.save_state(), MmioInterruptState::default());
        assert_eq!(dst.status(), 0);
        assert!(!dst.transport.save_state().unwrap().active);
        assert!(!dst.transport.save_state().unwrap().features_ok);
    }

    // 2. device.restore_state() fails.
    {
        let mut dst = make(spec(0b111));
        dst.state.lock().unwrap().restore_error = Some(DeviceError::NeedsReset("bad payload"));
        assert_eq!(
            dst.transport.restore_state(saved.clone()).err(),
            Some(SnapshotError::Device(DeviceError::NeedsReset(
                "bad payload"
            )))
        );
        assert_eq!(
            *dst.log.lock().unwrap(),
            ["prepare", "restore_state", "cancel", "reset"]
        );
        assert_eq!(dst.interrupt.save_state(), MmioInterruptState::default());
        assert_eq!(dst.status(), 0);
        assert!(!dst.transport.save_state().unwrap().active);
        assert!(!dst.transport.save_state().unwrap().features_ok);
    }

    // 3. worker.start() fails.
    {
        let mut dst = make(spec(0b111));
        *dst.worker.start_error.lock().unwrap() = Some(DeviceError::Fatal("start boom"));
        assert_eq!(
            dst.transport.restore_state(saved).err(),
            Some(SnapshotError::Device(DeviceError::Fatal("start boom")))
        );
        assert_eq!(
            *dst.log.lock().unwrap(),
            ["prepare", "restore_state", "start", "cancel", "reset"]
        );
        assert_eq!(dst.interrupt.save_state(), MmioInterruptState::default());
        assert_eq!(dst.status(), 0);
        assert!(!dst.transport.save_state().unwrap().active);
        assert!(!dst.transport.save_state().unwrap().features_ok);
    }
}

#[test]
fn active_restore_panic_rolls_back_worker_and_interrupts() {
    let saved = active_state_with_features(0b111);
    assert!(saved.interrupt.config_generation > 0);

    let mut dst = make(spec(0b111));
    dst.state.lock().unwrap().restore_panic = true;

    let result = dst.transport.restore_state(saved);
    assert_eq!(
        result,
        Err(SnapshotError::Device(DeviceError::Fatal(
            "restore_state panicked"
        )))
    );
    assert_eq!(
        *dst.log.lock().unwrap(),
        ["prepare", "restore_state", "cancel"]
    );
    assert_eq!(dst.interrupt.save_state(), MmioInterruptState::default());
    assert!(dst.interrupt.is_pristine());
    assert_eq!(dst.status(), 0);
    assert!(!dst.transport.active);
    assert!(!dst.transport.features_ok);
    assert!(dst.transport.pristine);
    assert_eq!(
        dst.transport.save_state(),
        Err(SnapshotError::InvalidState(
            "virtio device lock is poisoned"
        ))
    );
}

#[test]
fn save_state_rejects_mismatched_device_queue_snapshot() {
    let mut src = make(spec(0b111));
    src.negotiate_with(VERSION_1 | 0b111);
    src.activate();

    let canonical = match src.transport.save_state().unwrap().queues {
        TransportQueues::Active(queues) => queues,
        TransportQueues::Config(_) => panic!("expected active queues"),
    };

    // Wrong descriptor table address disagrees with transport's ready queue.
    let mut bad_addr = canonical.clone();
    bad_addr[0].desc_table = 0x4000;
    src.state.lock().unwrap().save_queues_override = Some(bad_addr);
    assert_eq!(
        src.transport.save_state().err(),
        Some(SnapshotError::InvalidState(
            "device queue snapshot mismatches transport state"
        ))
    );

    // Wrong ready flag disagrees with transport's QueueReady shadow.
    let mut bad_ready = canonical.clone();
    bad_ready[0].ready = false;
    src.state.lock().unwrap().save_queues_override = Some(bad_ready);
    assert_eq!(
        src.transport.save_state().err(),
        Some(SnapshotError::InvalidState(
            "device queue snapshot ready mismatch"
        ))
    );

    // Wrong queue count is rejected.
    let mut bad_count = canonical;
    bad_count.pop();
    src.state.lock().unwrap().save_queues_override = Some(bad_count);
    assert_eq!(
        src.transport.save_state().err(),
        Some(SnapshotError::InvalidState(
            "device queue snapshot count mismatch"
        ))
    );
}

#[test]
fn restore_state_rejects_mismatched_queue_variant_and_passes_canonical_queues() {
    let saved = active_state_with_features(0b111);
    let mut dst = make(spec(0b111));

    // Active snapshot with Config variant is rejected.
    let mut active_with_config = saved.clone();
    active_with_config.queues = TransportQueues::Config(vec![QueueConfig::default(); 2]);
    assert_eq!(
        dst.transport.restore_state(active_with_config).err(),
        Some(SnapshotError::InvalidState(
            "active transport requires active queue snapshots"
        ))
    );

    // Inactive snapshot with Active variant is rejected.
    let mut inactive_with_active = saved.clone();
    inactive_with_active.active = false;
    inactive_with_active.device = None;
    inactive_with_active.interrupt.device_status = ACKNOWLEDGE | DRIVER | FEATURES_OK;
    assert_eq!(
        dst.transport.restore_state(inactive_with_active).err(),
        Some(SnapshotError::InvalidState(
            "inactive transport requires queue configs"
        ))
    );

    // Active restore passes the canonical queues with preserved ring cursors to the device.
    let mut advanced = saved;
    let TransportQueues::Active(ref mut qs) = advanced.queues else {
        panic!("expected active queues");
    };
    qs[0].next_avail = 5;
    qs[0].next_used = 5;

    dst.transport.restore_state(advanced.clone()).unwrap();
    let device_q0 = dst
        .state
        .lock()
        .unwrap()
        .activation
        .as_ref()
        .unwrap()
        .queues
        .state(0)
        .unwrap();
    assert_eq!(device_q0.next_avail, 5);
    assert_eq!(device_q0.next_used, 5);
    assert!(device_q0.ready);
    assert_eq!(dst.read(0x044), 1);
    assert_eq!(dst.transport.save_state().unwrap(), advanced);
}

#[test]
fn save_state_propagates_worker_pending_kicks_unsupported() {
    let mut src = make(spec(0b111));
    src.negotiate_with(VERSION_1 | 0b111);
    src.activate();
    *src.worker.pending_kicks_error.lock().unwrap() = Some(SnapshotError::Unsupported);

    assert_eq!(
        src.transport.save_state().err(),
        Some(SnapshotError::Unsupported)
    );
}

#[test]
fn restore_state_rejects_reset_but_used_transport_with_nonzero_config_generation() {
    let saved = active_state_with_features(0b111);
    assert_eq!(saved.interrupt.config_generation, 1);

    let mut dst = make(spec(0b111));
    dst.negotiate();
    dst.activate();
    dst.interrupt.raise_config();
    dst.interrupt.raise_config();
    assert_eq!(dst.read(0x0fc), 2);
    // Reset via Status=0 leaves active=false, status=0, features_ok=false, but config_generation=2.
    dst.set_status(0);
    assert_eq!(dst.status(), 0);
    assert_eq!(dst.read(0x0fc), 2);

    dst.state.lock().unwrap().log_set_features = true;
    dst.log.lock().unwrap().clear();
    assert_eq!(
        dst.transport.restore_state(saved).err(),
        Some(SnapshotError::InvalidState(
            "transport is not in reset state"
        ))
    );
    assert!(dst.log.lock().unwrap().is_empty());
    assert_eq!(dst.read(0x0fc), 2);
}

#[test]
fn restore_state_rejects_used_transport_after_256_config_interrupts_wrap_to_zero() {
    let saved = active_state_with_features(0b111);
    assert_eq!(saved.interrupt.config_generation, 1);

    let mut dst = make(spec(0b111));
    dst.negotiate();
    dst.activate();
    for _ in 0..256 {
        dst.interrupt.raise_config();
    }
    assert_eq!(
        dst.read(0x0fc),
        0,
        "u8 config_generation wraps back to 0 after 256 raises"
    );
    // Reset via Status=0 leaves active=false, status=0, features_ok=false, and config_generation=0.
    dst.set_status(0);
    assert_eq!(dst.status(), 0);
    assert_eq!(dst.read(0x0fc), 0);

    dst.state.lock().unwrap().log_set_features = true;
    dst.log.lock().unwrap().clear();
    assert_eq!(
        dst.transport.restore_state(saved).err(),
        Some(SnapshotError::InvalidState(
            "transport is not in reset state"
        ))
    );
    assert!(dst.log.lock().unwrap().is_empty());
    assert_eq!(dst.status(), 0);
}

struct E2ePipeSource {
    receiver: Arc<pipe::Receiver>,
}

impl EventSource for E2ePipeSource {
    fn as_source(&mut self) -> &mut dyn Source {
        self
    }
}

impl Source for E2ePipeSource {
    fn register(
        &mut self,
        registry: &Registry,
        token: Token,
        interests: Interest,
    ) -> io::Result<()> {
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
        SourceFd(&self.receiver.as_raw_fd()).deregister(registry)
    }
}

#[derive(Default)]
struct E2eGate {
    state: Mutex<(usize, bool)>,
    changed: Condvar,
}

impl E2eGate {
    fn pass(&self) {
        let mut state = self.state.lock().unwrap();
        state.0 += 1;
        self.changed.notify_all();
        let (_state, wait) = self
            .changed
            .wait_timeout_while(state, Duration::from_secs(5), |s| !s.1)
            .unwrap();
        assert!(!wait.timed_out(), "e2e gate never opened");
    }

    fn wait_entered(&self, count: usize) {
        let state = self.state.lock().unwrap();
        let (_state, wait) = self
            .changed
            .wait_timeout_while(state, Duration::from_secs(5), |s| s.0 < count)
            .unwrap();
        assert!(!wait.timed_out(), "worker never reached e2e gate");
    }

    fn open(&self) {
        self.state.lock().unwrap().1 = true;
        self.changed.notify_all();
    }
}

struct E2ePipeDevice {
    spec: DeviceSpec,
    queues: Option<VirtQueues>,
    interrupt: Option<Arc<dyn VirtioInterrupt>>,
    events: Option<Arc<dyn EventRegistrar>>,
    pipe_rx: Arc<pipe::Receiver>,
    pipe_events: Arc<AtomicUsize>,
    after_drain_gate: Option<Arc<E2eGate>>,
}

impl E2ePipeDevice {
    fn new(
        pipe_rx: Arc<pipe::Receiver>,
        pipe_events: Arc<AtomicUsize>,
        after_drain_gate: Option<Arc<E2eGate>>,
    ) -> Self {
        Self {
            spec: DeviceSpec {
                device_id: 1,
                name: "pipe-e2e",
                features: 0,
                config_len: 4,
                queue_max: &[8],
                snapshot: SnapshotSupport::Stopped,
            },
            queues: None,
            interrupt: None,
            events: None,
            pipe_rx,
            pipe_events,
            after_drain_gate,
        }
    }

    fn drain_pipe(&self) {
        let mut buf = [0u8; 64];
        loop {
            match (&*self.pipe_rx).read(&mut buf) {
                Ok(0) => return,
                Ok(_) => {
                    self.pipe_events.fetch_add(1, Ordering::SeqCst);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return,
                Err(error) => panic!("pipe read failed: {error}"),
            }
        }
    }

    fn drain_queue(&mut self) -> Result<(), DeviceError> {
        let Some(queues) = self.queues.as_mut() else {
            return Ok(());
        };
        let raise = queues.drain(0, |mut chain| {
            let len = chain.next().map_or(0, |desc| desc.len());
            Ok(Completion::Used(len))
        })?;
        if raise && let Some(interrupt) = &self.interrupt {
            interrupt.raise();
        }
        Ok(())
    }
}

impl VirtioDevice for E2ePipeDevice {
    fn spec(&self) -> &DeviceSpec {
        &self.spec
    }

    fn set_features(&mut self, negotiated: u64) -> Result<(), FeatureError> {
        if negotiated != 0 {
            return Err(FeatureError {
                unsupported: negotiated,
            });
        }
        Ok(())
    }

    fn read_config(&mut self, _offset: u64, data: &mut [u8]) -> Result<(), DeviceError> {
        data.fill(0);
        Ok(())
    }

    fn write_config(&mut self, _offset: u64, _data: &[u8]) -> Result<(), DeviceError> {
        Ok(())
    }

    fn activate(&mut self, ctx: ActivationContext) -> Result<(), DeviceError> {
        ctx.events
            .register(Box::new(E2ePipeSource {
                receiver: Arc::clone(&self.pipe_rx),
            }))
            .map_err(|_| DeviceError::Fatal("register pipe"))?;
        self.queues = Some(ctx.queues);
        self.interrupt = Some(ctx.interrupt);
        self.events = Some(ctx.events);
        Ok(())
    }

    fn reset(&mut self) -> Result<(), DeviceError> {
        self.queues = None;
        self.interrupt = None;
        self.events = None;
        Ok(())
    }

    fn on_event(&mut self, event: DeviceEvent) -> Result<(), DeviceError> {
        match event {
            DeviceEvent::QueueKick(0) => {
                self.drain_queue()?;
                if let Some(gate) = self.after_drain_gate.take() {
                    gate.pass();
                }
                Ok(())
            }
            DeviceEvent::QueueKick(_) => Ok(()),
            DeviceEvent::BackendReady(_) => {
                self.drain_pipe();
                Ok(())
            }
        }
    }

    fn save_state(&self) -> Result<VirtioDeviceSnapshot, SnapshotError> {
        let queues = self
            .queues
            .as_ref()
            .ok_or(SnapshotError::InvalidState("device not active"))?
            .save()?
            .into_iter()
            .map(QueueSnapshot::from)
            .collect();
        Ok(VirtioDeviceSnapshot {
            queues,
            device: DeviceSnapshot {
                format: 1,
                version: 1,
                payload: Vec::new(),
            },
        })
    }

    fn restore_state(
        &mut self,
        _snapshot: DeviceSnapshot,
        ctx: RestoreContext,
    ) -> Result<(), DeviceError> {
        ctx.events
            .register(Box::new(E2ePipeSource {
                receiver: Arc::clone(&self.pipe_rx),
            }))
            .map_err(|_| DeviceError::Fatal("register pipe on restore"))?;
        self.queues = Some(ctx.queues);
        self.interrupt = Some(ctx.interrupt);
        self.events = Some(ctx.events);
        Ok(())
    }
}

fn wait_until(predicate: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while !predicate() {
        assert!(Instant::now() < deadline, "timed out waiting for worker");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn e2e_pause_save_restore_resume_preserves_queue_and_pipe_continuity() {
    const DESC: u64 = 0x1000;
    const AVAIL: u64 = 0x2000;
    const USED: u64 = 0x3000;
    const DATA: u64 = 0x4000;

    let memory = Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x10000)]).unwrap());

    let events1 = EventLoop::new().unwrap();
    let workers1 = Arc::new(VirtioWorkers::new(events1.sender()).unwrap());
    let vm1 = Arc::new(MockVm::new());
    let irq1 = Arc::new(MmioInterrupt::new(IrqLine::new(vm1, LINE)));
    let (pipe_tx1, pipe_rx1) = pipe::new().unwrap();
    let pipe_events1 = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(E2eGate::default());
    let dev1 = Arc::new(Mutex::new(E2ePipeDevice::new(
        Arc::new(pipe_rx1),
        Arc::clone(&pipe_events1),
        Some(Arc::clone(&gate)),
    )));
    let worker1 = workers1.add(
        Arc::clone(&dev1) as Arc<Mutex<dyn VirtioDevice>>,
        Arc::clone(&irq1) as Arc<dyn VirtioInterrupt>,
    );
    let mut transport1 = MmioTransport::new(
        Arc::clone(&dev1) as Arc<Mutex<dyn VirtioDevice>>,
        irq1,
        MmioResources {
            memory: Arc::clone(&memory).into(),
            sender: events1.sender(),
            worker: worker1,
        },
    )
    .unwrap();

    // Negotiate VERSION_1 and activate queue 0.
    let set_status = |t: &mut MmioTransport, bits: u8| {
        t.write(0x070, &u32::from(bits).to_le_bytes());
    };
    set_status(&mut transport1, ACKNOWLEDGE);
    set_status(&mut transport1, ACKNOWLEDGE | DRIVER);
    transport1.write(0x024, &1u32.to_le_bytes());
    transport1.write(0x020, &1u32.to_le_bytes());
    set_status(&mut transport1, ACKNOWLEDGE | DRIVER | FEATURES_OK);
    transport1.write(0x030, &0u32.to_le_bytes());
    transport1.write(0x038, &8u32.to_le_bytes());
    transport1.write(0x080, &(DESC as u32).to_le_bytes());
    transport1.write(0x084, &((DESC >> 32) as u32).to_le_bytes());
    transport1.write(0x090, &(AVAIL as u32).to_le_bytes());
    transport1.write(0x094, &((AVAIL >> 32) as u32).to_le_bytes());
    transport1.write(0x0a0, &(USED as u32).to_le_bytes());
    transport1.write(0x0a4, &((USED >> 32) as u32).to_le_bytes());
    transport1.write(0x044, &1u32.to_le_bytes());
    set_status(
        &mut transport1,
        ACKNOWLEDGE | DRIVER | FEATURES_OK | DRIVER_OK,
    );

    // Submit chain #0 (desc 0, len 12) and kick queue 0; worker drains chain #0 then pauses at gate.
    memory
        .write_obj(Descriptor::new(DATA, 12, 0, 0), GuestAddress(DESC))
        .unwrap();
    memory.write_obj(0u16, GuestAddress(AVAIL + 4)).unwrap();
    memory.write_obj(1u16, GuestAddress(AVAIL + 2)).unwrap();
    transport1.write(0x050, &0u32.to_le_bytes());
    gate.wait_entered(1);
    assert_eq!(memory.read_obj::<u16>(GuestAddress(USED + 2)).unwrap(), 1);
    assert_eq!(memory.read_obj::<u32>(GuestAddress(USED + 4)).unwrap(), 0);
    assert_eq!(memory.read_obj::<u32>(GuestAddress(USED + 8)).unwrap(), 12);

    // Submit chain #1 (desc 1, len 24) and issue QueueNotify while in-flight, then pause so the
    // kick remains unconsumed in pending_kicks across save/restore.
    memory
        .write_obj(
            Descriptor::new(DATA + 64, 24, 0, 0),
            GuestAddress(DESC + 16),
        )
        .unwrap();
    memory.write_obj(1u16, GuestAddress(AVAIL + 6)).unwrap();
    memory.write_obj(2u16, GuestAddress(AVAIL + 2)).unwrap();
    transport1.write(0x050, &0u32.to_le_bytes());
    drop(pipe_tx1);

    let pause_workers = Arc::clone(&workers1);
    let pause_handle = std::thread::spawn(move || pause_workers.pause());
    wait_until(|| workers1.is_pausing("pipe-e2e"));
    gate.open();
    pause_handle.join().unwrap().unwrap();
    assert_eq!(memory.read_obj::<u16>(GuestAddress(USED + 2)).unwrap(), 1);

    // Save and roundtrip through postcard; pending_kicks preserves the unconsumed queue 0 kick.
    let saved = postcard_roundtrip(&transport1.save_state().unwrap());
    assert_eq!(saved.pending_kicks, 1);

    // Build a fresh cold transport + paused SharedRuntime sharing the same guest memory.
    let events2 = EventLoop::new().unwrap();
    let workers2 = VirtioWorkers::new(events2.sender()).unwrap();
    let vm2 = Arc::new(MockVm::new());
    let irq2 = Arc::new(MmioInterrupt::new(IrqLine::new(vm2.clone(), LINE)));
    let (pipe_tx2, pipe_rx2) = pipe::new().unwrap();
    let pipe_events2 = Arc::new(AtomicUsize::new(0));
    let dev2 = Arc::new(Mutex::new(E2ePipeDevice::new(
        Arc::new(pipe_rx2),
        Arc::clone(&pipe_events2),
        None,
    )));
    let worker2 = workers2.add(
        Arc::clone(&dev2) as Arc<Mutex<dyn VirtioDevice>>,
        Arc::clone(&irq2) as Arc<dyn VirtioInterrupt>,
    );
    let mut transport2 = MmioTransport::new(
        Arc::clone(&dev2) as Arc<Mutex<dyn VirtioDevice>>,
        irq2,
        MmioResources {
            memory: Arc::clone(&memory).into(),
            sender: events2.sender(),
            worker: worker2,
        },
    )
    .unwrap();

    workers2.pause().unwrap();
    transport2.restore_state(saved).unwrap();
    assert!(vm2.calls().is_empty());
    workers2.resume().unwrap();

    // Without issuing any new QueueNotify or pipe write, chain #1 completes solely from pending_kicks.
    wait_until(|| {
        memory
            .load::<u16>(GuestAddress(USED + 2), Ordering::Acquire)
            .unwrap()
            == 2
    });
    assert_eq!(memory.read_obj::<u32>(GuestAddress(USED + 12)).unwrap(), 1);
    assert_eq!(memory.read_obj::<u32>(GuestAddress(USED + 16)).unwrap(), 24);
    assert_eq!(pipe_events2.load(Ordering::SeqCst), 0);

    // Separately verify backend pipe readiness and a fresh post-restore kick both work.
    (&pipe_tx2).write_all(b"go").unwrap();
    wait_until(|| pipe_events2.load(Ordering::SeqCst) >= 1);

    memory
        .write_obj(
            Descriptor::new(DATA + 128, 36, 0, 0),
            GuestAddress(DESC + 32),
        )
        .unwrap();
    memory.write_obj(2u16, GuestAddress(AVAIL + 8)).unwrap();
    memory.write_obj(3u16, GuestAddress(AVAIL + 2)).unwrap();
    transport2.write(0x050, &0u32.to_le_bytes());
    wait_until(|| {
        memory
            .load::<u16>(GuestAddress(USED + 2), Ordering::Acquire)
            .unwrap()
            == 3
    });
    assert_eq!(memory.read_obj::<u32>(GuestAddress(USED + 20)).unwrap(), 2);
    assert_eq!(memory.read_obj::<u32>(GuestAddress(USED + 24)).unwrap(), 36);

    // Verify next_avail / next_used continuity via saved queue state.
    workers2.pause().unwrap();
    let state_after = dev2
        .lock()
        .unwrap()
        .queues
        .as_ref()
        .unwrap()
        .state(0)
        .unwrap();
    assert_eq!(state_after.next_avail, 3);
    assert_eq!(state_after.next_used, 3);

    workers1.shutdown().unwrap();
    workers2.shutdown().unwrap();
}

#[test]
fn unready_queue_pending_kick_roundtrips_across_pause_save_restore_resume() {
    struct MultiQueueDevice {
        spec: DeviceSpec,
        queues: Option<VirtQueues>,
        gate: Option<Arc<E2eGate>>,
        kicks_seen: Arc<Mutex<Vec<u16>>>,
    }

    impl VirtioDevice for MultiQueueDevice {
        fn spec(&self) -> &DeviceSpec {
            &self.spec
        }

        fn set_features(&mut self, negotiated: u64) -> Result<(), FeatureError> {
            if negotiated != 0 {
                return Err(FeatureError {
                    unsupported: negotiated,
                });
            }
            Ok(())
        }

        fn read_config(&mut self, _offset: u64, data: &mut [u8]) -> Result<(), DeviceError> {
            data.fill(0);
            Ok(())
        }

        fn write_config(&mut self, _offset: u64, _data: &[u8]) -> Result<(), DeviceError> {
            Ok(())
        }

        fn activate(&mut self, ctx: ActivationContext) -> Result<(), DeviceError> {
            self.queues = Some(ctx.queues);
            Ok(())
        }

        fn reset(&mut self) -> Result<(), DeviceError> {
            self.queues = None;
            Ok(())
        }

        fn on_event(&mut self, event: DeviceEvent) -> Result<(), DeviceError> {
            if let DeviceEvent::QueueKick(index) = event {
                self.kicks_seen.lock().unwrap().push(index);
                if index == 0
                    && let Some(gate) = self.gate.take()
                {
                    gate.pass();
                }
            }
            Ok(())
        }

        fn save_state(&self) -> Result<VirtioDeviceSnapshot, SnapshotError> {
            let queues = self
                .queues
                .as_ref()
                .ok_or(SnapshotError::InvalidState("device not active"))?
                .save()?
                .into_iter()
                .map(QueueSnapshot::from)
                .collect();
            Ok(VirtioDeviceSnapshot {
                queues,
                device: DeviceSnapshot {
                    format: 1,
                    version: 1,
                    payload: Vec::new(),
                },
            })
        }

        fn restore_state(
            &mut self,
            _snapshot: DeviceSnapshot,
            ctx: RestoreContext,
        ) -> Result<(), DeviceError> {
            self.queues = Some(ctx.queues);
            Ok(())
        }
    }

    let memory = Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x10000)]).unwrap());
    let dev_spec = DeviceSpec {
        device_id: 1,
        name: "multi-q",
        features: 0,
        config_len: 4,
        queue_max: QUEUES,
        snapshot: SnapshotSupport::Stopped,
    };

    let events1 = EventLoop::new().unwrap();
    let workers1 = Arc::new(VirtioWorkers::new(events1.sender()).unwrap());
    let irq1 = Arc::new(MmioInterrupt::new(IrqLine::new(
        Arc::new(MockVm::new()),
        LINE,
    )));
    let gate = Arc::new(E2eGate::default());
    let seen1 = Arc::new(Mutex::new(Vec::new()));
    let dev1: Arc<Mutex<dyn VirtioDevice>> = Arc::new(Mutex::new(MultiQueueDevice {
        spec: dev_spec,
        queues: None,
        gate: Some(Arc::clone(&gate)),
        kicks_seen: Arc::clone(&seen1),
    }));
    let worker1 = workers1.add(
        Arc::clone(&dev1),
        Arc::clone(&irq1) as Arc<dyn VirtioInterrupt>,
    );
    let mut transport1 = MmioTransport::new(
        dev1,
        irq1,
        MmioResources {
            memory: Arc::clone(&memory).into(),
            sender: events1.sender(),
            worker: worker1,
        },
    )
    .unwrap();

    // Negotiate VERSION_1, configure queue 0 ready=1 and queue 1 ready=0, then activate.
    let set_status = |t: &mut MmioTransport, bits: u8| {
        t.write(0x070, &u32::from(bits).to_le_bytes());
    };
    set_status(&mut transport1, ACKNOWLEDGE);
    set_status(&mut transport1, ACKNOWLEDGE | DRIVER);
    transport1.write(0x024, &1u32.to_le_bytes());
    transport1.write(0x020, &1u32.to_le_bytes());
    set_status(&mut transport1, ACKNOWLEDGE | DRIVER | FEATURES_OK);
    // Queue 1: ready = 0
    transport1.write(0x030, &1u32.to_le_bytes());
    transport1.write(0x038, &4u32.to_le_bytes());
    transport1.write(0x080, &0x2000u32.to_le_bytes());
    transport1.write(0x090, &0x8100u32.to_le_bytes());
    transport1.write(0x0a0, &0x9100u32.to_le_bytes());
    transport1.write(0x044, &0u32.to_le_bytes());
    // Queue 0: ready = 1
    transport1.write(0x030, &0u32.to_le_bytes());
    transport1.write(0x038, &8u32.to_le_bytes());
    transport1.write(0x080, &0x1000u32.to_le_bytes());
    transport1.write(0x090, &0x8000u32.to_le_bytes());
    transport1.write(0x0a0, &0x9000u32.to_le_bytes());
    transport1.write(0x044, &1u32.to_le_bytes());
    set_status(
        &mut transport1,
        ACKNOWLEDGE | DRIVER | FEATURES_OK | DRIVER_OK,
    );

    // Hold worker in-flight on queue 0 kick, notify unready queue 1, then pause.
    transport1.write(0x050, &0u32.to_le_bytes());
    gate.wait_entered(1);
    transport1.write(0x050, &1u32.to_le_bytes());

    let pause_workers = Arc::clone(&workers1);
    let pause_handle = std::thread::spawn(move || pause_workers.pause());
    wait_until(|| workers1.is_pausing("multi-q"));
    gate.open();
    pause_handle.join().unwrap().unwrap();
    assert_eq!(*seen1.lock().unwrap(), [0]);

    let saved = postcard_roundtrip(&transport1.save_state().unwrap());
    let TransportQueues::Active(ref saved_queues) = saved.queues else {
        panic!("expected active queues");
    };
    assert!(saved_queues[0].ready);
    assert!(!saved_queues[1].ready);
    assert_eq!(saved.pending_kicks, 1 << 1);

    // Cold restore into paused runtime and resume: unready queue 1 kick is accepted and replayed.
    let events2 = EventLoop::new().unwrap();
    let workers2 = VirtioWorkers::new(events2.sender()).unwrap();
    let irq2 = Arc::new(MmioInterrupt::new(IrqLine::new(
        Arc::new(MockVm::new()),
        LINE,
    )));
    let seen2 = Arc::new(Mutex::new(Vec::new()));
    let dev2: Arc<Mutex<dyn VirtioDevice>> = Arc::new(Mutex::new(MultiQueueDevice {
        spec: dev_spec,
        queues: None,
        gate: None,
        kicks_seen: Arc::clone(&seen2),
    }));
    let worker2 = workers2.add(
        Arc::clone(&dev2),
        Arc::clone(&irq2) as Arc<dyn VirtioInterrupt>,
    );
    let mut transport2 = MmioTransport::new(
        dev2,
        irq2,
        MmioResources {
            memory: Arc::clone(&memory).into(),
            sender: events2.sender(),
            worker: worker2,
        },
    )
    .unwrap();

    workers2.pause().unwrap();
    transport2.restore_state(saved).unwrap();
    workers2.resume().unwrap();

    wait_until(|| seen2.lock().unwrap().as_slice() == [1]);
    workers1.shutdown().unwrap();
    workers2.shutdown().unwrap();
}

#[test]
fn bus_device_snapshot_contract_roundtrips_vmmi_and_rejects_bad_envelopes() {
    let memory = Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x10000)]).unwrap());
    let events = EventLoop::new().unwrap();
    let workers = Arc::new(VirtioWorkers::new(events.sender()).unwrap());

    let mut unsupported_spec = spec(0);
    unsupported_spec.snapshot = SnapshotSupport::Unsupported;
    let (unsupported_dev, _) = device(unsupported_spec, Arc::default());
    let unsupported_irq = Arc::new(MmioInterrupt::new(IrqLine::new(
        Arc::new(MockVm::new()),
        LINE,
    )));
    let unsupported_worker = workers.add(
        Arc::clone(&unsupported_dev),
        Arc::clone(&unsupported_irq) as Arc<dyn VirtioInterrupt>,
    );
    let unsupported_transport = MmioTransport::new(
        unsupported_dev,
        unsupported_irq,
        MmioResources {
            memory: Arc::clone(&memory).into(),
            sender: events.sender(),
            worker: unsupported_worker,
        },
    )
    .unwrap();
    assert_eq!(
        BusDevice::snapshot_support(&unsupported_transport),
        SnapshotSupport::Unsupported
    );
    let err = BusDevice::save_state(&unsupported_transport).unwrap_err();
    assert!(matches!(
        err,
        crate::error::Error::Snapshot(ref io_err) if io_err.kind() == std::io::ErrorKind::Unsupported
    ));

    let (supported_dev, _) = device(spec(0), Arc::default());
    let supported_irq = Arc::new(MmioInterrupt::new(IrqLine::new(
        Arc::new(MockVm::new()),
        LINE,
    )));
    let supported_worker = workers.add(
        Arc::clone(&supported_dev),
        Arc::clone(&supported_irq) as Arc<dyn VirtioInterrupt>,
    );
    let mut transport1 = MmioTransport::new(
        supported_dev,
        supported_irq,
        MmioResources {
            memory: Arc::clone(&memory).into(),
            sender: events.sender(),
            worker: supported_worker,
        },
    )
    .unwrap();
    assert_eq!(
        BusDevice::snapshot_support(&transport1),
        SnapshotSupport::Stopped
    );
    transport1.write(0x070, &u32::from(ACKNOWLEDGE).to_le_bytes());
    let snap = BusDevice::save_state(&transport1).unwrap();
    assert_eq!(snap.format, u32::from_le_bytes(*b"VMMI"));
    assert_eq!(snap.version, 1);

    let (target_dev, _) = device(spec(0), Arc::default());
    let target_irq = Arc::new(MmioInterrupt::new(IrqLine::new(
        Arc::new(MockVm::new()),
        LINE,
    )));
    let target_worker = workers.add(
        Arc::clone(&target_dev),
        Arc::clone(&target_irq) as Arc<dyn VirtioInterrupt>,
    );
    let mut transport2 = MmioTransport::new(
        target_dev,
        target_irq,
        MmioResources {
            memory: Arc::clone(&memory).into(),
            sender: events.sender(),
            worker: target_worker,
        },
    )
    .unwrap();

    for bad in [
        DeviceSnapshot {
            format: u32::from_le_bytes(*b"BAD!"),
            ..snap.clone()
        },
        DeviceSnapshot {
            version: 2,
            ..snap.clone()
        },
        DeviceSnapshot {
            payload: vec![0; 4097],
            ..snap.clone()
        },
        DeviceSnapshot {
            payload: [snap.payload.clone(), vec![0xAA]].concat(),
            ..snap.clone()
        },
    ] {
        assert!(matches!(
            BusDevice::restore_state(&mut transport2, bad),
            Err(crate::error::Error::Snapshot(_))
        ));
    }

    BusDevice::restore_state(&mut transport2, snap).unwrap();
    assert_eq!(transport2.read_control(0x070), u32::from(ACKNOWLEDGE));
    workers.shutdown().unwrap();
}
