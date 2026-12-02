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

fn restore_ctx(view: &GuestMemoryView, event_idx: bool, indirect: bool) -> RestoreContext {
    let act = context(view, Arc::default());
    RestoreContext {
        memory: act.memory,
        interrupt: act.interrupt,
        events: act.events,
        waker: act.waker,
        sender: act.sender,
        event_idx,
        indirect,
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
    assert_eq!(hp.slot_bitmaps, [u64::MAX, 1]);
    let saved = mem.save_state().unwrap();
    assert_eq!(saved.format, SNAPSHOT_FORMAT);
    assert_eq!(saved.version, SNAPSHOT_VERSION);

    let (view2, mut mem2) = device(256);
    mem2.set_features(UNPLUGGED_INACCESSIBLE).unwrap();
    mem2.quiesce().unwrap();
    mem2.restore_state(saved, restore_ctx(&view2, false, false))
        .unwrap();
    assert_eq!(mem2.status().requested_mib, 128);
    assert!(mem2.active.is_some());
    mem2.resume().unwrap();
}

#[test]
fn restore_state_rejects_corrupt_snapshots_without_mutating_requested() {
    let (view, mut mem) = device(128);
    mem.set_features(UNPLUGGED_INACCESSIBLE).unwrap();
    mem.activate(context(&view, Arc::default())).unwrap();
    mem.set_target(128).unwrap();
    let valid = mem.save_state().unwrap();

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
    let bad_req = DeviceSnapshot {
        format: SNAPSHOT_FORMAT,
        version: SNAPSHOT_VERSION,
        payload: postcard::to_allocvec(&MemSnapshot {
            negotiated_features: UNPLUGGED_INACCESSIBLE,
            requested: 256 * MIB,
            queue: postcard::from_bytes::<MemSnapshot>(&valid.payload)
                .unwrap()
                .queue,
        })
        .unwrap(),
    };
    let mut bad_avail = postcard::from_bytes::<MemSnapshot>(&valid.payload).unwrap();
    bad_avail.queue.next_avail = 1;
    let bad_queue = DeviceSnapshot {
        format: SNAPSHOT_FORMAT,
        version: SNAPSHOT_VERSION,
        payload: postcard::to_allocvec(&bad_avail).unwrap(),
    };

    let base_snap = postcard::from_bytes::<MemSnapshot>(&valid.payload).unwrap();
    let bad_req_unaligned = DeviceSnapshot {
        format: SNAPSHOT_FORMAT,
        version: SNAPSHOT_VERSION,
        payload: postcard::to_allocvec(&MemSnapshot {
            negotiated_features: UNPLUGGED_INACCESSIBLE,
            requested: BLOCK_SIZE,
            queue: base_snap.queue,
        })
        .unwrap(),
    };
    let bad_features = DeviceSnapshot {
        format: SNAPSHOT_FORMAT,
        version: SNAPSHOT_VERSION,
        payload: postcard::to_allocvec(&MemSnapshot {
            negotiated_features: 0,
            requested: 0,
            queue: base_snap.queue,
        })
        .unwrap(),
    };
    let bad_postcard = DeviceSnapshot {
        format: SNAPSHOT_FORMAT,
        version: SNAPSHOT_VERSION,
        payload: vec![0xff, 0xff],
    };
    let mut oob_snap = base_snap;
    oob_snap.queue.desc_table = 0xdead_0000_0000;
    let bad_queue_mem = DeviceSnapshot {
        format: SNAPSHOT_FORMAT,
        version: SNAPSHOT_VERSION,
        payload: postcard::to_allocvec(&oob_snap).unwrap(),
    };

    for bad in [
        bad_fmt,
        bad_ver,
        oversized,
        trailing,
        bad_req,
        bad_req_unaligned,
        bad_features,
        bad_postcard,
        bad_queue,
        bad_queue_mem,
    ] {
        let (v, mut m) = device(128);
        m.set_features(UNPLUGGED_INACCESSIBLE).unwrap();
        assert!(m.restore_state(bad, restore_ctx(&v, false, false)).is_err());
        assert_eq!(m.status().requested_mib, 0);
        assert!(m.active.is_none());
    }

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
