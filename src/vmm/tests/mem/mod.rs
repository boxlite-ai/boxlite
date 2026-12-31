// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! virtio-mem device tests: request responses, the configuration layout, the
//! host target, activation and one request through a real queue.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use virtio_queue::{Queue, QueueT, desc::split::Descriptor};
use vm_memory::{GuestAddress, GuestAddressSpace, GuestMemoryBackend};

use super::*;
use crate::{
    events::EventLoop,
    hotplug::{BLOCK_SIZE, HotplugWindow},
    memory::{GuestMemoryMmap, GuestMemoryView},
    mock_vm::MockVm,
    virtio::{
        EventError, EventRegistrar, EventSource, SourceId, VirtioInterrupt, queue::VirtQueues,
    },
};

const DESC: u64 = 0x1000;
const AVAIL: u64 = 0x2000;
const USED: u64 = 0x3000;
const REQUEST: u64 = 0x4000;
const RESPONSE: u64 = 0x5000;
const HOTPLUG_START: u64 = 1 << 32;
const WRITE: u16 = 2;
const NEXT: u16 = 1;

fn view() -> GuestMemoryView {
    GuestMemoryView::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x1_0000)]).unwrap())
}

fn device(capacity_mib: u32) -> (GuestMemoryView, VirtioMem<MockVm>) {
    let view = view();
    let window =
        HotplugWindow::plan(&[(GuestAddress(0), 0x1_0000)], capacity_mib, 1 << 36, 16).unwrap();
    let memory = HotplugMemory::new(Arc::new(MockVm::new()), view.clone(), window);
    let mut registry = crate::control::ControlRegistry::default();
    (
        view,
        VirtioMem::new(memory, registry.register_memory().unwrap()),
    )
}

fn block(index: u64) -> u64 {
    HOTPLUG_START + index * BLOCK_SIZE
}

#[test]
fn a_plug_above_the_target_is_nacked_not_an_error() {
    let (_, mut mem) = device(256);
    assert_eq!(mem.handle(PLUG, block(0), 1), (NACK, 0));
    mem.requested = 128 * MIB;
    assert_eq!(mem.handle(PLUG, block(0), 64), (ACK, 0));
    assert_eq!(mem.handle(PLUG, block(64), 1), (NACK, 0));
    assert_eq!(mem.memory.plugged_bytes(), 128 * MIB);
}

#[test]
fn requests_on_the_wrong_state_or_range_are_errors() {
    let (_, mut mem) = device(128);
    mem.requested = 128 * MIB;
    assert_eq!(mem.handle(UNPLUG, block(0), 1), (ERROR, 0));
    assert_eq!(mem.handle(PLUG, block(0) + 4096, 1), (ERROR, 0));
    assert_eq!(mem.handle(PLUG, block(64), 1), (ERROR, 0));
    assert_eq!(mem.handle(PLUG, block(0), 0), (ERROR, 0));
    assert_eq!(mem.handle(7, block(0), 1), (ERROR, 0));
    assert_eq!(mem.handle(PLUG, block(0), 2), (ACK, 0));
    assert_eq!(mem.handle(PLUG, block(1), 1), (ERROR, 0));
}

#[test]
fn state_unplug_and_unplug_all_follow_the_blocks() {
    let (_, mut mem) = device(128);
    mem.requested = 128 * MIB;
    mem.handle(PLUG, block(0), 2);
    assert_eq!(mem.handle(STATE, block(0), 2), (ACK, 0));
    assert_eq!(mem.handle(STATE, block(1), 2), (ACK, 2));
    assert_eq!(mem.handle(STATE, block(2), 2), (ACK, 1));
    assert_eq!(mem.handle(UNPLUG, block(1), 1), (ACK, 0));
    assert_eq!(mem.memory.plugged_bytes(), BLOCK_SIZE);
    assert_eq!(mem.handle(UNPLUG_ALL, 0, 0), (ACK, 0));
    assert_eq!(
        (mem.memory.plugged_bytes(), mem.memory.mapped_bytes()),
        (0, 0)
    );
    assert_eq!(mem.requested, 128 * MIB, "unplug-all keeps the host target");
}

#[test]
fn the_configuration_follows_the_virtio_layout() {
    let (_, mut mem) = device(256);
    mem.requested = 128 * MIB;
    mem.handle(PLUG, block(0), 1);
    let mut config = [0u8; 56];
    mem.read_config(0, &mut config).unwrap();
    let field = |offset: usize| u64::from_le_bytes(config[offset..offset + 8].try_into().unwrap());
    assert_eq!(field(0), BLOCK_SIZE);
    assert_eq!(field(16), HOTPLUG_START);
    assert_eq!((field(24), field(32)), (256 * MIB, 256 * MIB));
    assert_eq!((field(40), field(48)), (BLOCK_SIZE, 128 * MIB));
    let mut tail = [0xffu8; 4];
    mem.read_config(54, &mut tail).unwrap();
    assert_eq!(tail, [0, 0, 0, 0]);
}

#[test]
fn the_device_accepts_slot_multiples_within_capacity_in_both_directions() {
    let (view, mut mem) = device(256);
    mem.set_features(UNPLUGGED_INACCESSIBLE).unwrap();
    mem.activate(context(&view, Arc::default())).unwrap();
    for bad in [64, 384] {
        assert_eq!(
            mem.set_target(bad).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }
    mem.set_target(256).unwrap();
    mem.set_target(128).unwrap();
    assert_eq!(
        mem.status(),
        MemoryStatus {
            capacity_mib: 256,
            requested_mib: 128,
            plugged_mib: 0,
            mapped_mib: 0,
        }
    );
}

#[test]
fn features_other_than_unplugged_inaccessible_are_refused() {
    let (_, mut mem) = device(128);
    assert_eq!(mem.set_features(1).unwrap_err().unsupported, 1);
    mem.set_features(UNPLUGGED_INACCESSIBLE).unwrap();
}

#[derive(Default)]
struct Interrupt {
    raised: AtomicUsize,
    config: AtomicUsize,
}

impl VirtioInterrupt for Interrupt {
    fn raise(&self) {
        self.raised.fetch_add(1, Ordering::SeqCst);
    }
    fn interrupt_status(&self) -> u8 {
        0
    }
    fn ack_interrupt(&self, _: u8) {}
    fn config_generation(&self) -> u8 {
        0
    }
    fn raise_config(&self) {
        self.config.fetch_add(1, Ordering::SeqCst);
    }
    fn device_status(&self) -> u8 {
        0
    }
    fn set_device_status(&self, _: u8) {}
    fn set_needs_reset(&self) {}
}

#[derive(Default)]
struct Sources(Mutex<Option<Box<dyn EventSource>>>);
impl EventRegistrar for Sources {
    fn register(&self, source: Box<dyn EventSource>) -> std::result::Result<SourceId, EventError> {
        assert!(self.0.lock().unwrap().replace(source).is_none());
        Ok(SourceId(1))
    }
    fn deregister(&self, _: SourceId) {
        self.0.lock().unwrap().take();
    }
}

fn context(view: &GuestMemoryView, interrupt: Arc<Interrupt>) -> ActivationContext {
    let mut queue = Queue::new(128).unwrap();
    queue.try_set_size(8).unwrap();
    queue
        .try_set_desc_table_address(GuestAddress(DESC))
        .unwrap();
    queue
        .try_set_avail_ring_address(GuestAddress(AVAIL))
        .unwrap();
    queue.try_set_used_ring_address(GuestAddress(USED)).unwrap();
    queue.set_ready(true);
    ActivationContext {
        memory: view.clone(),
        queues: VirtQueues::prepare(vec![queue], SPEC.queue_max, false, false, view.clone())
            .unwrap(),
        interrupt,
        events: Arc::new(Sources::default()),
        waker: Arc::new(|| {}),
        sender: EventLoop::new().unwrap().sender(),
    }
}

#[test]
fn activation_requires_unplugged_inaccessible() {
    let (view, mut mem) = device(128);
    mem.set_features(0).unwrap();
    assert!(mem.activate(context(&view, Arc::default())).is_err());
    mem.set_features(UNPLUGGED_INACCESSIBLE).unwrap();
    mem.activate(context(&view, Arc::default())).unwrap();
}

#[test]
fn a_timed_out_control_command_can_still_publish_its_target() {
    let view = view();
    let window = HotplugWindow::plan(&[(GuestAddress(0), 0x1_0000)], 256, 1 << 36, 16).unwrap();
    let memory = HotplugMemory::new(Arc::new(MockVm::new()), view.clone(), window);
    let mut registry = crate::control::ControlRegistry::default();
    let mut mem = VirtioMem::new(memory, registry.register_memory().unwrap());
    let control = registry.finish(Arc::new(crate::lifecycle::Lifecycle::new(
        crate::events::EventLoop::new().unwrap().sender(),
        false,
    )));
    let sources = Arc::new(Sources::default());
    let interrupt = Arc::new(Interrupt::default());
    let mut context = context(&view, interrupt.clone());
    context.events = sources.clone();
    mem.set_features(UNPLUGGED_INACCESSIBLE).unwrap();
    mem.activate(context).unwrap();
    sources.0.lock().unwrap().as_mut().unwrap().worker_started();
    let timeout = Duration::ZERO;
    assert_eq!(
        control
            .set_memory_target_mib(128, timeout)
            .unwrap_err()
            .kind(),
        io::ErrorKind::TimedOut
    );
    assert_eq!(mem.status().requested_mib, 0);
    assert_eq!(interrupt.config.load(Ordering::SeqCst), 0);
    mem.on_event(DeviceEvent::BackendReady(SourceId(1)))
        .unwrap();
    assert_eq!(mem.status().requested_mib, 128);
    assert_eq!(interrupt.config.load(Ordering::SeqCst), 1);
}

#[test]
fn a_plug_request_through_the_queue_maps_the_slot_and_answers_ack() {
    let (view, mut mem) = device(128);
    let interrupt = Arc::new(Interrupt::default());
    mem.set_features(UNPLUGGED_INACCESSIBLE).unwrap();
    mem.activate(context(&view, Arc::clone(&interrupt)))
        .unwrap();
    mem.set_target(128).unwrap();
    assert_eq!(interrupt.config.load(Ordering::SeqCst), 1);

    let ram = view.memory();
    let mut request = [0u8; 24];
    request[8..16].copy_from_slice(&block(0).to_le_bytes());
    request[16..18].copy_from_slice(&1u16.to_le_bytes());
    ram.write_slice(&request, GuestAddress(REQUEST)).unwrap();
    ram.write_obj(Descriptor::new(REQUEST, 24, NEXT, 1), GuestAddress(DESC))
        .unwrap();
    ram.write_obj(
        Descriptor::new(RESPONSE, 10, WRITE, 0),
        GuestAddress(DESC + 16),
    )
    .unwrap();
    ram.write_obj(0u16, GuestAddress(AVAIL + 4)).unwrap();
    ram.write_obj(1u16, GuestAddress(AVAIL + 2)).unwrap();
    ram.write_obj(0xffffu16, GuestAddress(RESPONSE)).unwrap();
    drop(ram);

    mem.on_event(DeviceEvent::QueueKick(0)).unwrap();

    let ram = view.memory();
    assert_eq!(ram.read_obj::<u16>(GuestAddress(RESPONSE)).unwrap(), ACK);
    assert_eq!(ram.read_obj::<u16>(GuestAddress(USED + 2)).unwrap(), 1);
    assert_eq!(ram.read_obj::<u32>(GuestAddress(USED + 8)).unwrap(), 10);
    assert_eq!(interrupt.raised.load(Ordering::SeqCst), 1);
    assert_eq!(mem.status().plugged_mib, 2);
    assert!(view.memory().address_in_range(GuestAddress(block(0))));
}

#[test]
fn set_target_reclaims_retained_empty_slots_after_failed_unplug() {
    let view = view();
    let window = HotplugWindow::plan(&[(GuestAddress(0), 0x1_0000)], 256, 1 << 36, 16).unwrap();
    let memory = HotplugMemory::new(Arc::new(MockVm::failing_at(&[1])), view.clone(), window);
    let mut registry = crate::control::ControlRegistry::default();
    let mut mem = VirtioMem::new(memory, registry.register_memory().unwrap());
    mem.set_features(UNPLUGGED_INACCESSIBLE).unwrap();
    mem.activate(context(&view, Arc::default())).unwrap();

    mem.set_target(128).unwrap();
    assert_eq!(mem.handle(PLUG, block(0), 1), (ACK, 0));
    assert_eq!(mem.handle(UNPLUG, block(0), 1), (ACK, 0));
    assert_eq!(mem.memory.retained_empty_mapped_bytes(), SLOT_SIZE);
    assert_eq!(mem.status().mapped_mib, 128);
    assert_eq!(mem.status().plugged_mib, 0);

    mem.set_target(0).unwrap();
    assert_eq!(mem.memory.retained_empty_mapped_bytes(), 0);
    assert_eq!(mem.status().mapped_mib, 0);
}

fn restore_ctx(view: &GuestMemoryView, event_idx: bool, indirect: bool) -> RestoreContext {
    use crate::virtio::queue::{QueueSnapshot, VirtQueues};
    use virtio_queue::QueueState;

    const DESC: u64 = 0x1000;
    const AVAIL: u64 = 0x2000;
    const USED: u64 = 0x3000;
    let act = context(view, Arc::default());
    let q_state = QueueState::from(QueueSnapshot {
        max_size: 128,
        size: 8,
        ready: true,
        desc_table: DESC,
        avail_ring: AVAIL,
        used_ring: USED,
        next_avail: 0,
        next_used: 0,
        event_idx_enabled: event_idx,
    });
    let queues = VirtQueues::restore(
        &[q_state],
        SPEC.queue_max,
        event_idx,
        indirect,
        view.clone(),
    )
    .unwrap();
    RestoreContext {
        memory: act.memory,
        queues,
        interrupt: act.interrupt,
        events: act.events,
        waker: act.waker,
        sender: act.sender,
    }
}

fn restore_ctx_diverged(view: &GuestMemoryView) -> RestoreContext {
    use crate::virtio::queue::{QueueSnapshot, VirtQueues};
    use virtio_queue::QueueState;

    const DESC: u64 = 0x1000;
    const AVAIL: u64 = 0x2000;
    const USED: u64 = 0x3000;
    let act = context(view, Arc::default());
    let q_state = QueueState::from(QueueSnapshot {
        max_size: 128,
        size: 8,
        ready: true,
        desc_table: DESC,
        avail_ring: AVAIL,
        used_ring: USED,
        next_avail: 1,
        next_used: 0,
        event_idx_enabled: false,
    });
    let queues =
        VirtQueues::restore(&[q_state], SPEC.queue_max, false, false, view.clone()).unwrap();
    RestoreContext {
        memory: act.memory,
        queues,
        interrupt: act.interrupt,
        events: act.events,
        waker: act.waker,
        sender: act.sender,
    }
}

#[test]
fn snapshot_round_trip_preserves_requested_and_shrink_state() {
    let (view, mut mem) = device(256);
    assert!(matches!(
        mem.save_state(),
        Err(SnapshotError::InvalidState(_))
    ));

    mem.set_features(UNPLUGGED_INACCESSIBLE).unwrap();
    mem.activate(context(&view, Arc::default())).unwrap();
    mem.set_target(256).unwrap();
    // Simulate a shrink where plugged_bytes > requested is valid.
    mem.memory
        .plug(mem.memory.blocks(block(0), 65).unwrap())
        .unwrap();
    mem.set_target(128).unwrap();
    let hp = mem.hotplug_state().unwrap();
    assert_eq!(hp.requested, 128 * MIB);
    assert_eq!(hp.slot_bitmaps, [u64::MAX, 1]);
    let saved = mem.save_state().unwrap();
    assert_eq!(saved.queues.len(), 1);
    assert_eq!(saved.device.format, SNAPSHOT_FORMAT);
    assert_eq!(saved.device.version, SNAPSHOT_VERSION);

    let (view2, mut mem2) = device(256);
    let block_bytes = vec![0u8; 65 * BLOCK_SIZE as usize];
    let restored_hp = RestoredHotplug::read_image(hp, &mut &block_bytes[..]).unwrap();
    mem2.install_restored_memory(restored_hp).unwrap();
    mem2.set_features(UNPLUGGED_INACCESSIBLE).unwrap();
    mem2.quiesce().unwrap();
    let act = context(&view2, Arc::default());
    let queue_states: Vec<virtio_queue::QueueState> = saved
        .queues
        .into_iter()
        .map(virtio_queue::QueueState::from)
        .collect();
    let queues =
        VirtQueues::restore(&queue_states, SPEC.queue_max, false, false, view2.clone()).unwrap();
    let restore_context = RestoreContext {
        memory: act.memory,
        queues,
        interrupt: act.interrupt,
        events: act.events,
        waker: act.waker,
        sender: act.sender,
    };
    mem2.restore_state(saved.device, restore_context).unwrap();
    let status = mem2.status();
    assert_eq!(
        (status.requested_mib, status.plugged_mib, status.mapped_mib),
        (128, 130, 256)
    );
    assert_eq!(mem2.hotplug_state().unwrap().slot_bitmaps, [u64::MAX, 1]);
    assert!(mem2.active.is_some());
    mem2.resume().unwrap();
}

#[test]
fn restore_state_rejects_corrupt_snapshots_without_mutating_requested() {
    let (view, mut mem) = device(128);
    mem.set_features(UNPLUGGED_INACCESSIBLE).unwrap();
    mem.activate(context(&view, Arc::default())).unwrap();
    mem.set_target(128).unwrap();
    let valid = mem.save_state().unwrap().device;

    // Already active.
    assert!(
        mem.restore_state(valid.clone(), restore_ctx(&view, false, false))
            .is_err()
    );

    let mut bad_fmt = valid.clone();
    bad_fmt.format = 0;
    let mut bad_ver = valid.clone();
    bad_ver.version = 2;
    let mut oversized = valid.clone();
    oversized.payload.resize(MAX_SNAPSHOT_PAYLOAD_LEN + 1, 0);
    let mut trailing = valid.clone();
    trailing.payload.push(0);
    let bad_features = DeviceSnapshot {
        format: SNAPSHOT_FORMAT,
        version: SNAPSHOT_VERSION,
        payload: postcard::to_allocvec(&MemSnapshot {
            negotiated_features: 0,
        })
        .unwrap(),
    };
    let bad_postcard = DeviceSnapshot {
        format: SNAPSHOT_FORMAT,
        version: SNAPSHOT_VERSION,
        payload: vec![0xff, 0xff],
    };

    let device_with_target = || {
        let (v, mut m) = device(128);
        let hp = RestoredHotplug::read_image(
            HotplugSnapshot {
                base: HOTPLUG_START,
                requested: 128 * MIB,
                slot_bitmaps: vec![0],
            },
            &mut std::io::empty(),
        )
        .unwrap();
        m.install_restored_memory(hp).unwrap();
        assert_eq!(m.status().requested_mib, 128);
        (v, m)
    };

    for bad in [
        bad_fmt,
        bad_ver,
        oversized,
        trailing,
        bad_features,
        bad_postcard,
    ] {
        let (v, mut m) = device_with_target();
        m.set_features(UNPLUGGED_INACCESSIBLE).unwrap();
        assert!(m.restore_state(bad, restore_ctx(&v, false, false)).is_err());
        assert_eq!(m.status().requested_mib, 128);
        assert!(m.active.is_none());
    }

    // Diverged queue indices rejected.
    let (v, mut m) = device_with_target();
    m.set_features(UNPLUGGED_INACCESSIBLE).unwrap();
    assert!(
        m.restore_state(valid.clone(), restore_ctx_diverged(&v))
            .is_err()
    );
    assert_eq!(m.status().requested_mib, 128);
    assert!(m.active.is_none());

    // install_restored_memory rejects capacity mismatch without mutating requested.
    let (_, mut m) = device_with_target();
    let oversized_hp = RestoredHotplug::read_image(
        HotplugSnapshot {
            base: HOTPLUG_START,
            requested: 256 * MIB,
            slot_bitmaps: vec![0, 0],
        },
        &mut std::io::empty(),
    )
    .unwrap();
    assert_eq!(
        m.install_restored_memory(oversized_hp).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(m.status().requested_mib, 128);

    // Missing UNPLUGGED_INACCESSIBLE on the target device itself.
    let (v, mut m) = device(128);
    m.set_features(0).unwrap();
    assert!(
        m.restore_state(valid.clone(), restore_ctx(&v, false, false))
            .is_err()
    );

    let (v, mut m) = device(128);
    m.set_features(UNPLUGGED_INACCESSIBLE).unwrap();
    assert!(
        m.restore_state(valid.clone(), restore_ctx(&v, true, false))
            .is_err()
    );
    assert!(
        m.restore_state(valid, restore_ctx(&v, false, true))
            .is_err()
    );
}

#[test]
fn halted_device_reactivation_after_pause_reopens_control_endpoint() {
    let view = view();
    let window = HotplugWindow::plan(&[(GuestAddress(0), 0x1_0000)], 128, 1 << 36, 16).unwrap();
    let memory = HotplugMemory::new(Arc::new(MockVm::new()), view.clone(), window);
    let mut registry = crate::control::ControlRegistry::default();
    let mut mem = VirtioMem::new(memory, registry.register_memory().unwrap());
    let control = registry.finish(Arc::new(crate::lifecycle::Lifecycle::new(
        EventLoop::new().unwrap().sender(),
        false,
    )));
    let sources = Arc::new(Sources::default());
    let mut ctx = context(&view, Arc::default());
    ctx.events = sources.clone();
    mem.set_features(UNPLUGGED_INACCESSIBLE).unwrap();
    mem.activate(ctx).unwrap();
    sources.0.lock().unwrap().as_mut().unwrap().worker_started();

    // Pause marks endpoint paused; reset simulates halted/re-probe without resume().
    mem.quiesce().unwrap();
    assert_eq!(
        control.memory_status(Duration::ZERO).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    mem.reset().unwrap();
    let mut ctx2 = context(&view, Arc::default());
    ctx2.events = sources.clone();
    mem.set_features(UNPLUGGED_INACCESSIBLE).unwrap();
    mem.activate(ctx2).unwrap();
    sources.0.lock().unwrap().as_mut().unwrap().worker_started();

    // Control request must be admitted (TimedOut waiting for worker, not WouldBlock).
    assert_eq!(
        control.memory_status(Duration::ZERO).unwrap_err().kind(),
        io::ErrorKind::TimedOut
    );
}

#[test]
fn chipset_hotplug_state_collects_single_and_rejects_multiple() {
    use crate::{bus::BusDevice, chipset::ChipsetBuilder};

    struct DummyHotplug(HotplugSnapshot);
    impl BusDevice for DummyHotplug {
        fn read(&mut self, _: u64, _: &mut [u8]) {}
        fn write(&mut self, _: u64, _: &[u8]) {}
        fn hotplug_state(&self) -> crate::Result<Option<HotplugSnapshot>> {
            Ok(Some(self.0.clone()))
        }
    }

    let snap = HotplugSnapshot {
        base: 1 << 32,
        requested: 0,
        slot_bitmaps: vec![0b1],
    };
    let events = EventLoop::new().unwrap();
    let host = Arc::new(MockVm::new());

    let mut single = ChipsetBuilder::new(host.clone(), events.sender());
    single
        .add("hp0", |_| Ok(DummyHotplug(snap.clone())))
        .unwrap();
    assert_eq!(
        single.build().unwrap().hotplug_state().unwrap(),
        Some(snap.clone())
    );

    let mut double = ChipsetBuilder::new(host, events.sender());
    double
        .add("hp0", |_| Ok(DummyHotplug(snap.clone())))
        .unwrap();
    double.add("hp1", |_| Ok(DummyHotplug(snap))).unwrap();
    let err = double.build().unwrap().hotplug_state().unwrap_err();
    assert!(matches!(err, crate::Error::Snapshot(e) if e.kind() == io::ErrorKind::InvalidData));
}

#[test]
fn reset_before_snapshot_preserves_requested_size_on_cold_restore() {
    use crate::{
        bus::BusDevice,
        irq::IrqLine,
        lifecycle::Lifecycle,
        virtio::{
            interrupt::MmioInterrupt,
            mmio::{MmioResources, MmioTransport},
            worker::VirtioWorkers,
        },
    };

    const ACKNOWLEDGE: u32 = 1;
    const DRIVER: u32 = 2;
    const DRIVER_OK: u32 = 4;
    const FEATURES_OK: u32 = 8;
    const VIRTIO_F_VERSION_1_HIGH: u32 = 1;
    const DESC: u64 = 0x1000;
    const AVAIL: u64 = 0x2000;
    const USED: u64 = 0x3000;

    let build_transport = |view: &GuestMemoryView| {
        let events = EventLoop::new().unwrap();
        let workers = VirtioWorkers::new(events.sender()).unwrap();
        let vm = Arc::new(MockVm::new());
        let irq = Arc::new(MmioInterrupt::new(IrqLine::new(vm.clone(), 5)));
        let window = HotplugWindow::plan(&[(GuestAddress(0), 0x1_0000)], 256, 1 << 36, 16).unwrap();
        let memory = HotplugMemory::new(vm, view.clone(), window);
        let mut registry = crate::control::ControlRegistry::default();
        let mem = Arc::new(Mutex::new(VirtioMem::new(
            memory,
            registry.register_memory().unwrap(),
        )));
        let control = registry.finish(Arc::new(Lifecycle::new(events.sender(), false)));
        let worker = workers.add(
            Arc::clone(&mem) as Arc<Mutex<dyn VirtioDevice>>,
            Arc::clone(&irq) as Arc<dyn VirtioInterrupt>,
        );
        let transport = MmioTransport::new(
            Arc::clone(&mem) as Arc<Mutex<dyn VirtioDevice>>,
            irq,
            MmioResources {
                memory: view.clone(),
                sender: events.sender(),
                worker,
            },
        )
        .unwrap();
        (events, workers, mem, control, transport)
    };

    let activate_transport = |transport: &mut MmioTransport| {
        let set_status = |t: &mut MmioTransport, bits: u32| {
            t.write(0x070, &bits.to_le_bytes());
        };
        set_status(transport, ACKNOWLEDGE);
        set_status(transport, ACKNOWLEDGE | DRIVER);
        // Word 0: UNPLUGGED_INACCESSIBLE (bit 1); Word 1: VIRTIO_F_VERSION_1.
        transport.write(0x024, &0u32.to_le_bytes());
        transport.write(0x020, &(UNPLUGGED_INACCESSIBLE as u32).to_le_bytes());
        transport.write(0x024, &1u32.to_le_bytes());
        transport.write(0x020, &VIRTIO_F_VERSION_1_HIGH.to_le_bytes());
        set_status(transport, ACKNOWLEDGE | DRIVER | FEATURES_OK);
        transport.write(0x030, &0u32.to_le_bytes());
        transport.write(0x038, &8u32.to_le_bytes());
        transport.write(0x080, &(DESC as u32).to_le_bytes());
        transport.write(0x084, &((DESC >> 32) as u32).to_le_bytes());
        transport.write(0x090, &(AVAIL as u32).to_le_bytes());
        transport.write(0x094, &((AVAIL >> 32) as u32).to_le_bytes());
        transport.write(0x0a0, &(USED as u32).to_le_bytes());
        transport.write(0x0a4, &((USED >> 32) as u32).to_le_bytes());
        transport.write(0x044, &1u32.to_le_bytes());
        set_status(transport, ACKNOWLEDGE | DRIVER | FEATURES_OK | DRIVER_OK);
    };

    let read_config_u64 = |transport: &mut MmioTransport, offset: u64| {
        let mut lo = [0u8; 4];
        let mut hi = [0u8; 4];
        transport.read(0x100 + offset, &mut lo);
        transport.read(0x100 + offset + 4, &mut hi);
        u64::from(u32::from_le_bytes(lo)) | (u64::from(u32::from_le_bytes(hi)) << 32)
    };

    let view1 = view();
    let (_events1, workers1, mem1, control1, mut transport1) = build_transport(&view1);
    activate_transport(&mut transport1);
    control1
        .set_memory_target_mib(128, Duration::from_secs(1))
        .unwrap();
    {
        let mut guard = mem1.lock().unwrap();
        let blocks = guard.memory.blocks(block(0), 1).unwrap();
        guard.memory.plug(blocks).unwrap();
    }

    // Guest resets the device (Status = 0) before snapshot export.
    transport1.write(0x070, &0u32.to_le_bytes());
    workers1.pause().unwrap();
    let saved_transport = transport1.save_state().unwrap();
    let saved_hotplug = BusDevice::hotplug_state(&transport1).unwrap().unwrap();
    assert!(!saved_transport.active);
    assert_eq!(read_config_u64(&mut transport1, 40), BLOCK_SIZE);
    assert_eq!(read_config_u64(&mut transport1, 48), 128 * MIB);

    // Cold restore into a fresh device/transport.
    let view2 = view();
    let (_events2, workers2, mem2, control2, mut transport2) = build_transport(&view2);
    let block_bytes = vec![0u8; BLOCK_SIZE as usize];
    let restored_hp = RestoredHotplug::read_image(saved_hotplug, &mut &block_bytes[..]).unwrap();
    mem2.lock()
        .unwrap()
        .install_restored_memory(restored_hp)
        .unwrap();
    workers2.pause().unwrap();
    transport2.restore_state(saved_transport).unwrap();
    workers2.resume().unwrap();

    // Config space offsets 40 (plugged_size) and 48 (requested_size) must match source.
    assert_eq!(read_config_u64(&mut transport2, 40), BLOCK_SIZE);
    assert_eq!(read_config_u64(&mut transport2, 48), 128 * MIB);

    // Re-activating the restored device preserves the target in memory_status().
    activate_transport(&mut transport2);
    assert_eq!(
        control2
            .memory_status(Duration::from_secs(1))
            .unwrap()
            .requested_mib,
        128
    );
}

#[test]
fn memory_status_if_active_tracks_reset_plugged_and_retained_empty_slots() {
    let view = view();
    let window = HotplugWindow::plan(&[(GuestAddress(0), 0x1_0000)], 256, 1 << 36, 16).unwrap();
    let memory = HotplugMemory::new(Arc::new(MockVm::failing_at(&[1])), view.clone(), window);
    let mut registry = crate::control::ControlRegistry::default();
    let mut mem = VirtioMem::new(memory, registry.register_memory().unwrap());
    let control = registry.finish(Arc::new(crate::lifecycle::Lifecycle::new(
        EventLoop::new().unwrap().sender(),
        false,
    )));

    // 1. Fresh inactive device with zero hotplug state -> Ok(None); strict status -> WouldBlock.
    assert_eq!(
        control.memory_status_if_active(Duration::ZERO).unwrap(),
        None
    );
    let strict = control.memory_status(Duration::ZERO).unwrap_err();
    assert_eq!(strict.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(strict.to_string(), "virtio-mem is inactive");

    // 2. Paused empty inactive device -> WouldBlock("virtio-mem is paused").
    mem.quiesce().unwrap();
    let paused = control.memory_status_if_active(Duration::ZERO).unwrap_err();
    assert_eq!(paused.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(paused.to_string(), "virtio-mem is paused");
    mem.resume().unwrap();

    // 3. Plug a block, lower target to 0, then reset: surviving plugged block alone
    //    keeps inactive_empty false.
    let sources = Arc::new(Sources::default());
    let mut ctx = context(&view, Arc::default());
    ctx.events = sources.clone();
    mem.set_features(UNPLUGGED_INACCESSIBLE).unwrap();
    mem.activate(ctx).unwrap();
    sources.0.lock().unwrap().as_mut().unwrap().worker_started();
    mem.set_target(128).unwrap();
    assert_eq!(mem.handle(PLUG, block(0), 1), (ACK, 0));
    mem.set_target(0).unwrap();
    assert_eq!(mem.requested, 0);
    assert_eq!(mem.memory.plugged_bytes(), BLOCK_SIZE);
    mem.reset().unwrap();
    let after_plug_reset = control.memory_status_if_active(Duration::ZERO).unwrap_err();
    assert_eq!(after_plug_reset.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(after_plug_reset.to_string(), "virtio-mem is inactive");

    // 4. Unplug leaves a retained empty slot; setting requested back to 0 still keeps
    //    inactive_empty false after reset.
    let mut ctx2 = context(&view, Arc::default());
    ctx2.events = sources.clone();
    mem.set_features(UNPLUGGED_INACCESSIBLE).unwrap();
    mem.activate(ctx2).unwrap();
    sources.0.lock().unwrap().as_mut().unwrap().worker_started();
    assert_eq!(mem.handle(UNPLUG, block(0), 1), (ACK, 0));
    assert_eq!(mem.memory.retained_empty_mapped_bytes(), SLOT_SIZE);
    mem.set_target(0).unwrap();
    // MockVm failed only unmap #1 (during unplug); set_target reclaims it cleanly.
    assert_eq!(mem.memory.retained_empty_mapped_bytes(), 0);
    mem.reset().unwrap();
    assert_eq!(
        control.memory_status_if_active(Duration::ZERO).unwrap(),
        None
    );

    // 5. Repeat with unmap failing on both unplug and set_target reclaim so a retained
    //    empty slot survives reset with requested == 0 && plugged == 0.
    let view2 = view;
    let window2 = HotplugWindow::plan(&[(GuestAddress(0), 0x1_0000)], 256, 1 << 36, 16).unwrap();
    let memory2 = HotplugMemory::new(
        Arc::new(MockVm::failing_at(&[1, 2])),
        view2.clone(),
        window2,
    );
    let mut registry2 = crate::control::ControlRegistry::default();
    let mut mem2 = VirtioMem::new(memory2, registry2.register_memory().unwrap());
    let control2 = registry2.finish(Arc::new(crate::lifecycle::Lifecycle::new(
        EventLoop::new().unwrap().sender(),
        false,
    )));
    let sources2 = Arc::new(Sources::default());
    let mut ctx3 = context(&view2, Arc::default());
    ctx3.events = sources2.clone();
    mem2.set_features(UNPLUGGED_INACCESSIBLE).unwrap();
    mem2.activate(ctx3).unwrap();
    sources2
        .0
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .worker_started();
    mem2.set_target(128).unwrap();
    assert_eq!(mem2.handle(PLUG, block(0), 1), (ACK, 0));
    assert_eq!(mem2.handle(UNPLUG, block(0), 1), (ACK, 0));
    mem2.set_target(0).unwrap();
    assert_eq!(mem2.requested, 0);
    assert_eq!(mem2.memory.plugged_bytes(), 0);
    assert_eq!(mem2.memory.retained_empty_mapped_bytes(), SLOT_SIZE);
    mem2.reset().unwrap();
    let retained_err = control2
        .memory_status_if_active(Duration::ZERO)
        .unwrap_err();
    assert_eq!(retained_err.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(retained_err.to_string(), "virtio-mem is inactive");
}

#[test]
fn invalid_set_target_restores_inactive_empty() {
    let view = view();
    let window = HotplugWindow::plan(&[(GuestAddress(0), 0x1_0000)], 256, 1 << 36, 16).unwrap();
    let memory = HotplugMemory::new(Arc::new(MockVm::new()), view.clone(), window);
    let mut registry = crate::control::ControlRegistry::default();
    let mut mem = VirtioMem::new(memory, registry.register_memory().unwrap());
    let control = registry.finish(Arc::new(crate::lifecycle::Lifecycle::new(
        EventLoop::new().unwrap().sender(),
        false,
    )));

    let sources = Arc::new(Sources::default());
    let mut ctx = context(&view, Arc::default());
    ctx.events = sources.clone();
    mem.set_features(UNPLUGGED_INACCESSIBLE).unwrap();
    mem.activate(ctx).unwrap();
    sources.0.lock().unwrap().as_mut().unwrap().worker_started();

    let control_thread = control.clone();
    let request = std::thread::spawn(move || {
        control_thread.set_memory_target_mib(512, Duration::from_secs(1))
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while mem.controls.batch_len().unwrap() == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for SetTarget request"
        );
        std::thread::yield_now();
    }
    mem.apply_controls();
    assert_eq!(
        request.join().unwrap().unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );

    mem.reset().unwrap();
    assert_eq!(
        control.memory_status_if_active(Duration::ZERO).unwrap(),
        None
    );
}
