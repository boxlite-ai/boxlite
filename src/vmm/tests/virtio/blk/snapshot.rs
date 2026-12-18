// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! Snapshot and restore tests for `VirtioBlk`: unit validation of `quiesce`,
//! `save_state`, `restore_state`, registration rollback, and full runtime
//! `MmioTransport` + `VirtioWorkers` E2E tests over raw and qcow2 images.

use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use virtio_queue::{QueueState, desc::split::Descriptor};
use vm_memory::{Bytes, GuestAddress};

use super::*;
use crate::{
    bus::BusDevice,
    irq::{IrqChip, IrqLine},
    mock_vm::MockVm,
    virtio::{
        DeviceSnapshot, RestoreContext, SnapshotError,
        interrupt::MmioInterrupt,
        mmio::{MmioResources, MmioTransport, MmioTransportState, TransportQueues},
        queue::{QueueSnapshot, VirtQueues},
    },
};

const ACKNOWLEDGE: u8 = 0x1;
const DRIVER: u8 = 0x2;
const DRIVER_OK: u8 = 0x4;
const FEATURES_OK: u8 = 0x8;
const NEEDS_RESET: u8 = 0x40;

const LINE: u32 = 5;

const REG_DEVICE_FEATURES: u64 = 0x010;
const REG_DEVICE_FEATURES_SEL: u64 = 0x014;
const REG_DRIVER_FEATURES: u64 = 0x020;
const REG_DRIVER_FEATURES_SEL: u64 = 0x024;
const REG_QUEUE_SEL: u64 = 0x030;
const REG_QUEUE_NUM: u64 = 0x038;
const REG_QUEUE_READY: u64 = 0x044;
const REG_QUEUE_NOTIFY: u64 = 0x050;
const REG_INTERRUPT_STATUS: u64 = 0x060;
const REG_INTERRUPT_ACK: u64 = 0x064;
const REG_STATUS: u64 = 0x070;
const REG_QUEUE_DESC_LOW: u64 = 0x080;
const REG_QUEUE_DESC_HIGH: u64 = 0x084;
const REG_QUEUE_AVAIL_LOW: u64 = 0x090;
const REG_QUEUE_AVAIL_HIGH: u64 = 0x094;
const REG_QUEUE_USED_LOW: u64 = 0x0a0;
const REG_QUEUE_USED_HIGH: u64 = 0x0a4;
const REG_CONFIG_GENERATION: u64 = 0x0fc;
const REG_CONFIG_BASE: u64 = 0x100;

const E2E_DESC: u64 = 0x1000;
const E2E_AVAIL: u64 = 0x2000;
const E2E_USED: u64 = 0x3000;
const E2E_HEADER: u64 = 0x1_0000;
const E2E_DATA: u64 = 0x1_1000;
const E2E_STATUS: u64 = 0x1_4000;
const E2E_INDIRECT: u64 = 0x1_5000;
const INDIRECT_FLAG: u16 = 4;

const BLK_SNAPSHOT_FORMAT: u32 = u32::from_le_bytes(*b"VBLK");
const BLK_SNAPSHOT_VERSION: u32 = 1;
const MAX_BLK_SNAPSHOT_PAYLOAD_LEN: usize = 512;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct TestBlkSnapshot {
    block_id: String,
    negotiated_features: u64,
    capacity_sectors: u64,
    read_only: bool,
    discard_sector_alignment: u32,
}

fn decode_blk_snap(snap: &DeviceSnapshot) -> TestBlkSnapshot {
    postcard::from_bytes(&snap.payload).unwrap()
}

fn encode_blk_snap(snap: &TestBlkSnapshot) -> DeviceSnapshot {
    DeviceSnapshot {
        format: BLK_SNAPSHOT_FORMAT,
        version: BLK_SNAPSHOT_VERSION,
        payload: postcard::to_allocvec(snap).unwrap(),
    }
}

fn restore_ctx_with(
    memory: &Arc<GuestMemoryMmap>,
    interrupt: &Arc<TestInterrupt>,
    registrar: &Arc<dyn EventRegistrar>,
    queues: &[QueueSnapshot],
    event_idx: bool,
    indirect: bool,
) -> RestoreContext {
    let states: Vec<QueueState> = queues
        .iter()
        .copied()
        .map(|q| {
            let mut state = QueueState::from(q);
            state.event_idx_enabled = event_idx;
            state
        })
        .collect();
    let max_sizes: Vec<u16> = states.iter().map(|s| s.max_size).collect();
    let restored_queues = VirtQueues::restore(
        &states,
        &max_sizes,
        event_idx,
        indirect,
        Arc::clone(memory).into(),
    )
    .unwrap();
    RestoreContext {
        memory: Arc::clone(memory).into(),
        queues: restored_queues,
        interrupt: Arc::clone(interrupt) as Arc<dyn VirtioInterrupt>,
        events: Arc::clone(registrar),
        waker: Arc::new(|| {}),
        sender: EventLoop::new().unwrap().sender(),
    }
}

fn cold_raw_blk(path: &Path, read_only: bool, features: u64) -> VirtioBlk {
    let backend = ImagoBackend::open(path, DiskFormat::Raw, read_only).unwrap();
    let (_handle, controls) = control::channel(false, read_only).unwrap();
    let mut blk = VirtioBlk::new("test-disk".into(), Box::new(backend), controls);
    blk.set_features(features).unwrap();
    blk
}

struct FailingSecondRegistrar {
    registered: AtomicUsize,
    deregistered: std::sync::Mutex<Vec<SourceId>>,
}

impl FailingSecondRegistrar {
    fn new() -> Self {
        Self {
            registered: AtomicUsize::new(0),
            deregistered: std::sync::Mutex::new(Vec::new()),
        }
    }
}

impl EventRegistrar for FailingSecondRegistrar {
    fn register(&self, mut source: Box<dyn EventSource>) -> Result<SourceId, EventError> {
        let _ = source.as_source();
        let idx = self.registered.fetch_add(1, Ordering::SeqCst);
        if idx == 1 {
            return Err(EventError::Register(io::ErrorKind::Other));
        }
        Ok(SourceId(idx as u32))
    }

    fn deregister(&self, id: SourceId) {
        self.deregistered.lock().unwrap().push(id);
    }
}

struct E2eBlkHarness {
    _events: EventLoop,
    workers: Arc<VirtioWorkers>,
    vm: Arc<MockVm>,
    transport: MmioTransport,
    handle: DiskSender,
    memory: Arc<GuestMemoryMmap>,
    next_avail: u16,
    next_used: u16,
}

impl E2eBlkHarness {
    fn new(path: &Path, format: DiskFormat, read_only: bool, memory: Arc<GuestMemoryMmap>) -> Self {
        Self::with_id("test-disk", path, format, read_only, memory)
    }

    fn with_backend(
        block_id: &str,
        backend: Box<dyn DiskBackend>,
        memory: Arc<GuestMemoryMmap>,
    ) -> Self {
        let events = EventLoop::new().unwrap();
        let workers = Arc::new(VirtioWorkers::new(events.sender()).unwrap());
        let vm = Arc::new(MockVm::new());
        let irq = Arc::new(MmioInterrupt::new(IrqLine::new(
            Arc::clone(&vm) as Arc<dyn IrqChip>,
            LINE,
        )));
        let (handle, controls) =
            control::channel(backend.is_unbound(), backend.disk_info().read_only).unwrap();
        let dev = Arc::new(Mutex::new(VirtioBlk::new(
            block_id.into(),
            backend,
            controls,
        )));
        let worker = workers.add(
            Arc::clone(&dev) as Arc<Mutex<dyn VirtioDevice>>,
            Arc::clone(&irq) as Arc<dyn VirtioInterrupt>,
        );
        let transport = MmioTransport::new(
            Arc::clone(&dev) as Arc<Mutex<dyn VirtioDevice>>,
            irq,
            MmioResources {
                memory: Arc::clone(&memory).into(),
                sender: events.sender(),
                worker,
            },
        )
        .unwrap();
        Self {
            _events: events,
            workers,
            vm,
            transport,
            handle,
            memory,
            next_avail: 0,
            next_used: 0,
        }
    }

    fn with_id(
        block_id: &str,
        path: &Path,
        format: DiskFormat,
        read_only: bool,
        memory: Arc<GuestMemoryMmap>,
    ) -> Self {
        let backend = ImagoBackend::open(path, format, read_only).unwrap();
        Self::with_backend(block_id, Box::new(backend), memory)
    }

    fn deferred(block_id: &str, read_only: bool, memory: Arc<GuestMemoryMmap>) -> Self {
        Self::with_backend(block_id, Box::new(DeferredBackend::new(read_only)), memory)
    }

    fn write_reg(&mut self, offset: u64, value: u32) {
        self.transport.write(offset, &value.to_le_bytes());
    }

    fn read_reg(&mut self, offset: u64) -> u32 {
        let mut buf = [0u8; 4];
        self.transport.read(offset, &mut buf);
        u32::from_le_bytes(buf)
    }

    fn set_status(&mut self, bits: u8) {
        self.write_reg(REG_STATUS, u32::from(bits));
    }

    fn status(&mut self) -> u8 {
        self.read_reg(REG_STATUS) as u8
    }

    fn offered_features(&mut self) -> u64 {
        self.write_reg(REG_DEVICE_FEATURES_SEL, 0);
        let lo = u64::from(self.read_reg(REG_DEVICE_FEATURES));
        self.write_reg(REG_DEVICE_FEATURES_SEL, 1);
        let hi = u64::from(self.read_reg(REG_DEVICE_FEATURES));
        lo | (hi << 32)
    }

    fn negotiate_features(&mut self, features: u64) {
        self.set_status(ACKNOWLEDGE);
        self.set_status(ACKNOWLEDGE | DRIVER);
        self.write_reg(REG_DRIVER_FEATURES_SEL, 0);
        self.write_reg(REG_DRIVER_FEATURES, features as u32);
        self.write_reg(REG_DRIVER_FEATURES_SEL, 1);
        self.write_reg(REG_DRIVER_FEATURES, (features >> 32) as u32);
        self.set_status(ACKNOWLEDGE | DRIVER | FEATURES_OK);
        assert_ne!(self.status() & FEATURES_OK, 0);
    }

    fn setup_queue_and_activate(&mut self) {
        self.write_reg(REG_QUEUE_SEL, 0);
        self.write_reg(REG_QUEUE_NUM, u32::from(QUEUE_MAX));
        self.write_reg(REG_QUEUE_DESC_LOW, E2E_DESC as u32);
        self.write_reg(REG_QUEUE_DESC_HIGH, (E2E_DESC >> 32) as u32);
        self.write_reg(REG_QUEUE_AVAIL_LOW, E2E_AVAIL as u32);
        self.write_reg(REG_QUEUE_AVAIL_HIGH, (E2E_AVAIL >> 32) as u32);
        self.write_reg(REG_QUEUE_USED_LOW, E2E_USED as u32);
        self.write_reg(REG_QUEUE_USED_HIGH, (E2E_USED >> 32) as u32);
        self.write_reg(REG_QUEUE_READY, 1);
        self.set_status(ACKNOWLEDGE | DRIVER | FEATURES_OK | DRIVER_OK);
    }

    fn bring_up(&mut self, features: u64) {
        self.negotiate_features(features);
        self.setup_queue_and_activate();
    }

    fn push_chain(&mut self, descs: &[(u64, u32, u16)]) {
        let base = u64::from(self.next_avail % QUEUE_MAX) * 3;
        for (i, &(addr, len, flags)) in descs.iter().enumerate() {
            let idx = base + i as u64;
            let is_last = i + 1 == descs.len();
            let (f, next) = if is_last {
                (flags, 0)
            } else {
                (flags | NEXT, (idx + 1) as u16)
            };
            self.memory
                .write_obj(
                    Descriptor::new(addr, len, f, next),
                    GuestAddress(E2E_DESC + idx * 16),
                )
                .unwrap();
        }
        let avail_slot = u64::from(self.next_avail % QUEUE_MAX);
        self.memory
            .write_obj(base as u16, GuestAddress(E2E_AVAIL + 4 + avail_slot * 2))
            .unwrap();
        self.next_avail = self.next_avail.wrapping_add(1);
        self.memory
            .store(
                self.next_avail,
                GuestAddress(E2E_AVAIL + 2),
                Ordering::Release,
            )
            .unwrap();
        self.write_reg(REG_QUEUE_NOTIFY, 0);
    }

    fn push_indirect_chain(&mut self, descs: &[(u64, u32, u16)]) {
        for (i, &(addr, len, flags)) in descs.iter().enumerate() {
            let is_last = i + 1 == descs.len();
            let (f, next) = if is_last {
                (flags, 0)
            } else {
                (flags | NEXT, (i + 1) as u16)
            };
            self.memory
                .write_obj(
                    Descriptor::new(addr, len, f, next),
                    GuestAddress(E2E_INDIRECT + (i as u64) * 16),
                )
                .unwrap();
        }
        self.push_chain(&[(E2E_INDIRECT, (descs.len() * 16) as u32, INDIRECT_FLAG)]);
    }

    fn wait_used(&mut self, expected_used: u16) -> u32 {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let used_idx: u16 = self
                .memory
                .load(GuestAddress(E2E_USED + 2), Ordering::Acquire)
                .unwrap();
            if used_idx == expected_used {
                let slot = u64::from((expected_used - 1) % QUEUE_MAX);
                let len: u32 = self
                    .memory
                    .read_obj(GuestAddress(E2E_USED + 4 + slot * 8 + 4))
                    .unwrap();
                self.next_used = expected_used;
                return len;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for used_idx={expected_used}, got {used_idx}"
            );
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn write_sectors(&mut self, sector: u64, data: &[u8]) -> u8 {
        self.memory
            .write_slice(data, GuestAddress(E2E_DATA))
            .unwrap();
        self.write_header(VIRTIO_BLK_T_OUT, sector);
        self.memory
            .write_obj(0xffu8, GuestAddress(E2E_STATUS))
            .unwrap();
        let target = self.next_used.wrapping_add(1);
        self.push_chain(&[
            (E2E_HEADER, 16, 0),
            (E2E_DATA, data.len() as u32, 0),
            (E2E_STATUS, 1, WRITE),
        ]);
        self.wait_used(target);
        self.memory.read_obj(GuestAddress(E2E_STATUS)).unwrap()
    }

    fn read_sectors(&mut self, sector: u64, len: usize) -> (u8, Vec<u8>) {
        // Poison the guest buffer before issuing a read so a successful read_back
        // proves bytes actually arrived from the disk backend rather than stale RAM.
        self.memory
            .write_slice(&vec![0xEEu8; len], GuestAddress(E2E_DATA))
            .unwrap();
        self.write_header(VIRTIO_BLK_T_IN, sector);
        self.memory
            .write_obj(0xffu8, GuestAddress(E2E_STATUS))
            .unwrap();
        let target = self.next_used.wrapping_add(1);
        self.push_chain(&[
            (E2E_HEADER, 16, 0),
            (E2E_DATA, len as u32, WRITE),
            (E2E_STATUS, 1, WRITE),
        ]);
        self.wait_used(target);
        let status: u8 = self.memory.read_obj(GuestAddress(E2E_STATUS)).unwrap();
        let mut buf = vec![0u8; len];
        self.memory
            .read_slice(&mut buf, GuestAddress(E2E_DATA))
            .unwrap();
        (status, buf)
    }

    fn write_sectors_indirect(&mut self, sector: u64, data: &[u8]) -> u8 {
        self.memory
            .write_slice(data, GuestAddress(E2E_DATA))
            .unwrap();
        self.write_header(VIRTIO_BLK_T_OUT, sector);
        self.memory
            .write_obj(0xffu8, GuestAddress(E2E_STATUS))
            .unwrap();
        let target = self.next_used.wrapping_add(1);
        self.push_indirect_chain(&[
            (E2E_HEADER, 16, 0),
            (E2E_DATA, data.len() as u32, 0),
            (E2E_STATUS, 1, WRITE),
        ]);
        self.wait_used(target);
        self.memory.read_obj(GuestAddress(E2E_STATUS)).unwrap()
    }

    fn read_sectors_indirect(&mut self, sector: u64, len: usize) -> (u8, Vec<u8>) {
        self.memory
            .write_slice(&vec![0xEEu8; len], GuestAddress(E2E_DATA))
            .unwrap();
        self.write_header(VIRTIO_BLK_T_IN, sector);
        self.memory
            .write_obj(0xffu8, GuestAddress(E2E_STATUS))
            .unwrap();
        let target = self.next_used.wrapping_add(1);
        self.push_indirect_chain(&[
            (E2E_HEADER, 16, 0),
            (E2E_DATA, len as u32, WRITE),
            (E2E_STATUS, 1, WRITE),
        ]);
        self.wait_used(target);
        let status: u8 = self.memory.read_obj(GuestAddress(E2E_STATUS)).unwrap();
        let mut buf = vec![0u8; len];
        self.memory
            .read_slice(&mut buf, GuestAddress(E2E_DATA))
            .unwrap();
        (status, buf)
    }

    fn bare_request(&mut self, request_type: u32) -> u8 {
        self.write_header(request_type, 0);
        self.memory
            .write_obj(0xffu8, GuestAddress(E2E_STATUS))
            .unwrap();
        let target = self.next_used.wrapping_add(1);
        self.push_chain(&[(E2E_HEADER, 16, 0), (E2E_STATUS, 1, WRITE)]);
        self.wait_used(target);
        self.memory.read_obj(GuestAddress(E2E_STATUS)).unwrap()
    }

    fn write_header(&self, request_type: u32, sector: u64) {
        let mut bytes = [0u8; 16];
        bytes[..4].copy_from_slice(&request_type.to_le_bytes());
        bytes[8..].copy_from_slice(&sector.to_le_bytes());
        self.memory
            .write_slice(&bytes, GuestAddress(E2E_HEADER))
            .unwrap();
    }

    fn config_capacity_sectors(&mut self) -> u64 {
        let mut buf = [0u8; 8];
        self.transport.read(REG_CONFIG_BASE, &mut buf[..4]);
        self.transport.read(REG_CONFIG_BASE + 4, &mut buf[4..]);
        u64::from_le_bytes(buf)
    }

    fn config_generation(&mut self) -> u32 {
        self.read_reg(REG_CONFIG_GENERATION)
    }

    fn ack_interrupts(&mut self) -> u32 {
        let status = self.read_reg(REG_INTERRUPT_STATUS);
        if status != 0 {
            self.write_reg(REG_INTERRUPT_ACK, status);
        }
        status
    }
}

fn postcard_transport_roundtrip(state: &MmioTransportState) -> MmioTransportState {
    let bytes = postcard::to_allocvec(state).unwrap();
    postcard::from_bytes(&bytes).unwrap()
}

// 1. save_state rejects inactive and deferred/inflight chains; quiesce rejects inflight without flushing.
#[test]
fn save_state_and_quiesce_reject_inactive_or_inflight_then_succeed() {
    let dir = tempdir().unwrap();
    let path = raw_image(dir.path());
    let cold = cold_raw_blk(&path, false, VIRTIO_BLK_F_FLUSH);
    assert_eq!(
        cold.save_state(),
        Err(SnapshotError::InvalidState("block device is not active"))
    );

    let mut fixture = Fixture::pending();
    fixture.read(0, 512).unwrap();
    assert_eq!(
        fixture.blk.quiesce(),
        Err(DeviceError::Fatal("block requests in flight at quiesce"))
    );
    assert_eq!(fixture.fake().flushes, 0);
    assert_eq!(
        fixture.blk.save_state(),
        Err(SnapshotError::DeferredChains { queue: 0, count: 1 })
    );

    fixture.fake().complete(0, VIRTIO_BLK_S_OK, 0x33);
    fixture
        .blk
        .on_event(DeviceEvent::BackendReady(SourceId(0)))
        .unwrap();
    fixture.blk.quiesce().unwrap();
    assert_eq!(fixture.fake().flushes, 1);

    let saved = fixture.blk.save_state().unwrap();
    assert_eq!(saved.queues.len(), 1);
    assert_eq!(saved.device.format, BLK_SNAPSHOT_FORMAT);
    assert_eq!(saved.device.version, BLK_SNAPSHOT_VERSION);
}

// 2. restore_state rejects invalid envelope and payload with zero registrar calls, then valid restore succeeds.
#[test]
fn restore_state_rejects_invalid_envelope_and_payload_without_side_effects() {
    let mut fixture = Fixture::raw(false);
    fixture.blk.quiesce().unwrap();
    let valid = fixture.blk.save_state().unwrap();

    let features = fixture.blk.spec().features;
    let mut target = cold_raw_blk(&fixture.path, false, features);

    let bad_format = DeviceSnapshot {
        format: u32::from_le_bytes(*b"BAD!"),
        ..valid.device.clone()
    };
    let bad_version = DeviceSnapshot {
        version: BLK_SNAPSHOT_VERSION + 1,
        ..valid.device.clone()
    };
    let oversized = DeviceSnapshot {
        payload: vec![0u8; MAX_BLK_SNAPSHOT_PAYLOAD_LEN + 1],
        ..valid.device.clone()
    };
    let truncated = DeviceSnapshot {
        payload: valid.device.payload[..valid.device.payload.len() - 1].to_vec(),
        ..valid.device.clone()
    };
    let mut trailing_payload = valid.device.payload.clone();
    trailing_payload.push(0x99);
    let trailing = DeviceSnapshot {
        payload: trailing_payload,
        ..valid.device.clone()
    };

    for (bad, expected_reason) in [
        (bad_format, "invalid block snapshot format"),
        (bad_version, "unsupported block snapshot version"),
        (oversized, "oversized block snapshot payload"),
        (truncated, "invalid block snapshot payload"),
        (trailing, "trailing bytes in block snapshot"),
    ] {
        let reg = Arc::new(TestRegistrar::default());
        let reg_trait: Arc<dyn EventRegistrar> = reg.clone();
        let ctx = restore_ctx_with(
            &fixture.memory,
            &fixture.interrupt,
            &reg_trait,
            &valid.queues,
            false,
            true,
        );
        assert_eq!(
            target.restore_state(bad, ctx),
            Err(DeviceError::NeedsReset(expected_reason))
        );
        assert_eq!(reg.registered.load(Ordering::SeqCst), 0);
    }

    let reg = Arc::new(TestRegistrar::default());
    let reg_trait: Arc<dyn EventRegistrar> = reg.clone();
    let ctx = restore_ctx_with(
        &fixture.memory,
        &fixture.interrupt,
        &reg_trait,
        &valid.queues,
        false,
        true,
    );
    target.restore_state(valid.device, ctx).unwrap();
    assert_eq!(reg.registered.load(Ordering::SeqCst), 1);
}

// 3. restore_state rejects feature and host DiskInfo mismatches with zero side effects.
#[test]
fn restore_state_rejects_feature_and_disk_info_mismatches() {
    let mut fixture = Fixture::raw(false);
    fixture.blk.quiesce().unwrap();
    let valid = fixture.blk.save_state().unwrap();
    let base_snap = decode_blk_snap(&valid.device);
    let features = fixture.blk.spec().features;

    // block_id mismatches
    let mut wrong_id = base_snap.clone();
    wrong_id.block_id = "other-disk".into();
    let mut empty_id = base_snap.clone();
    empty_id.block_id.clear();

    // Negotiated mismatch & unsupported feature bit
    let mut mismatch_feat = base_snap.clone();
    mismatch_feat.negotiated_features = features & !VIRTIO_BLK_F_DISCARD;
    let mut unsupported_feat = base_snap.clone();
    unsupported_feat.negotiated_features = features | (1u64 << 40);

    // DiskInfo mismatches
    let mut flipped_ro = base_snap.clone();
    flipped_ro.read_only = true;
    let mut smaller_cap = base_snap.clone();
    smaller_cap.capacity_sectors -= 1;
    let mut larger_cap = base_snap.clone();
    larger_cap.capacity_sectors += 1;
    let mut bad_discard = base_snap.clone();
    bad_discard.discard_sector_alignment += 1;

    for (bad_snap, expected_reason) in [
        (wrong_id, "block snapshot id mismatch"),
        (empty_id, "block snapshot id mismatch"),
        (mismatch_feat, "block snapshot feature mismatch"),
        (unsupported_feat, "block snapshot feature mismatch"),
        (flipped_ro, "block snapshot read-only mismatch"),
        (smaller_cap, "block snapshot capacity mismatch"),
        (larger_cap, "block snapshot capacity mismatch"),
        (bad_discard, "block snapshot discard alignment mismatch"),
    ] {
        let mut target = cold_raw_blk(&fixture.path, false, features);
        let reg = Arc::new(TestRegistrar::default());
        let reg_trait: Arc<dyn EventRegistrar> = reg.clone();
        let ctx = restore_ctx_with(
            &fixture.memory,
            &fixture.interrupt,
            &reg_trait,
            &valid.queues,
            false,
            true,
        );
        assert_eq!(
            target.restore_state(encode_blk_snap(&bad_snap), ctx),
            Err(DeviceError::NeedsReset(expected_reason))
        );
        assert_eq!(reg.registered.load(Ordering::SeqCst), 0);
    }

    // queue event_idx_enabled == true rejected
    {
        let mut target = cold_raw_blk(&fixture.path, false, features);
        let reg = Arc::new(TestRegistrar::default());
        let reg_trait: Arc<dyn EventRegistrar> = reg.clone();
        let ctx = restore_ctx_with(
            &fixture.memory,
            &fixture.interrupt,
            &reg_trait,
            &valid.queues,
            true,
            true,
        );
        assert_eq!(
            target.restore_state(valid.device.clone(), ctx),
            Err(DeviceError::NeedsReset(
                "block snapshot event_idx unsupported"
            ))
        );
        assert_eq!(reg.registered.load(Ordering::SeqCst), 0);
    }

    // ctx.queues.indirect() != (negotiated & VIRTIO_F_INDIRECT_DESC != 0) rejected
    {
        let mut target = cold_raw_blk(&fixture.path, false, features);
        let reg = Arc::new(TestRegistrar::default());
        let reg_trait: Arc<dyn EventRegistrar> = reg.clone();
        let ctx = restore_ctx_with(
            &fixture.memory,
            &fixture.interrupt,
            &reg_trait,
            &valid.queues,
            false,
            false,
        );
        assert_eq!(
            target.restore_state(valid.device.clone(), ctx),
            Err(DeviceError::NeedsReset(
                "block snapshot indirect feature mismatch"
            ))
        );
        assert_eq!(reg.registered.load(Ordering::SeqCst), 0);

        // Retry with matching indirect=true succeeds on the same cold device.
        let ctx_ok = restore_ctx_with(
            &fixture.memory,
            &fixture.interrupt,
            &reg_trait,
            &valid.queues,
            false,
            true,
        );
        target.restore_state(valid.device, ctx_ok).unwrap();
        assert_eq!(reg.registered.load(Ordering::SeqCst), 1);
    }

    // Symmetric check: indirect=true rejected when INDIRECT_DESC was not negotiated.
    {
        let no_indirect = features & !VIRTIO_F_INDIRECT_DESC;
        let mut no_indirect_snap = base_snap;
        no_indirect_snap.negotiated_features = no_indirect;
        let encoded = encode_blk_snap(&no_indirect_snap);

        let mut target = cold_raw_blk(&fixture.path, false, no_indirect);
        let reg = Arc::new(TestRegistrar::default());
        let reg_trait: Arc<dyn EventRegistrar> = reg.clone();
        let ctx = restore_ctx_with(
            &fixture.memory,
            &fixture.interrupt,
            &reg_trait,
            &valid.queues,
            false,
            true,
        );
        assert_eq!(
            target.restore_state(encoded.clone(), ctx),
            Err(DeviceError::NeedsReset(
                "block snapshot indirect feature mismatch"
            ))
        );
        assert_eq!(reg.registered.load(Ordering::SeqCst), 0);

        let ctx_ok = restore_ctx_with(
            &fixture.memory,
            &fixture.interrupt,
            &reg_trait,
            &valid.queues,
            false,
            false,
        );
        target.restore_state(encoded, ctx_ok).unwrap();
        assert_eq!(reg.registered.load(Ordering::SeqCst), 1);
    }
}

// 4. restore_state rejects invalid/unready queue and already-active device.
#[test]
fn restore_state_rejects_invalid_queue_and_active_device() {
    let mut fixture = Fixture::raw(false);
    fixture.blk.quiesce().unwrap();
    let valid = fixture.blk.save_state().unwrap();
    let features = fixture.blk.spec().features;

    // Already active
    {
        let reg: Arc<dyn EventRegistrar> = Arc::new(TestRegistrar::default());
        let ctx = restore_ctx_with(
            &fixture.memory,
            &fixture.interrupt,
            &reg,
            &valid.queues,
            false,
            true,
        );
        assert_eq!(
            fixture.blk.restore_state(valid.device.clone(), ctx),
            Err(DeviceError::NeedsReset("block device is already active"))
        );
    }

    // Diverged next_avail != next_used rejected with zero side effects.
    {
        let mut diverged = valid.queues.clone();
        diverged[0].next_avail = 3;
        diverged[0].next_used = 1;
        let mut target = cold_raw_blk(&fixture.path, false, features);
        let reg = Arc::new(TestRegistrar::default());
        let reg_trait: Arc<dyn EventRegistrar> = reg.clone();
        let ctx = restore_ctx_with(
            &fixture.memory,
            &fixture.interrupt,
            &reg_trait,
            &diverged,
            false,
            true,
        );
        assert_eq!(
            target.restore_state(valid.device.clone(), ctx),
            Err(DeviceError::NeedsReset(
                "block snapshot queue indices diverge"
            ))
        );
        assert_eq!(reg.registered.load(Ordering::SeqCst), 0);
    }

    // Unready queue rejected with zero side effects.
    {
        let mut unready = valid.queues.clone();
        unready[0].ready = false;
        unready[0].next_avail = 0;
        unready[0].next_used = 0;
        let mut target = cold_raw_blk(&fixture.path, false, features);
        let reg = Arc::new(TestRegistrar::default());
        let reg_trait: Arc<dyn EventRegistrar> = reg.clone();
        let ctx = restore_ctx_with(
            &fixture.memory,
            &fixture.interrupt,
            &reg_trait,
            &unready,
            false,
            true,
        );
        assert_eq!(
            target.restore_state(valid.device.clone(), ctx),
            Err(DeviceError::NeedsReset("block queue is not ready"))
        );
        assert_eq!(reg.registered.load(Ordering::SeqCst), 0);
    }

    // Queue count mismatch rejected with zero side effects.
    {
        let extra = vec![valid.queues[0], valid.queues[0]];
        let mut target = cold_raw_blk(&fixture.path, false, features);
        let reg = Arc::new(TestRegistrar::default());
        let reg_trait: Arc<dyn EventRegistrar> = reg.clone();
        let ctx = restore_ctx_with(
            &fixture.memory,
            &fixture.interrupt,
            &reg_trait,
            &extra,
            false,
            true,
        );
        assert_eq!(
            target.restore_state(valid.device.clone(), ctx),
            Err(DeviceError::NeedsReset("block queue count mismatch"))
        );
        assert_eq!(reg.registered.load(Ordering::SeqCst), 0);
    }

    // Transport-level queue corruption (max_size, event_idx, zero avail, OOB RAM) is rejected
    // before VirtioBlk::restore_state is invoked.
    let dir = tempdir().unwrap();
    let path = raw_image(dir.path());
    let mem = Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), MEMORY_BYTES)]).unwrap());
    let mut h1 = E2eBlkHarness::new(&path, DiskFormat::Raw, false, Arc::clone(&mem));
    let offered = h1.offered_features();
    h1.bring_up(offered);
    h1.workers.pause().unwrap();
    let base_transport = h1.transport.save_state().unwrap();
    drop(h1);

    let mutate_active_queue = |f: fn(&mut QueueSnapshot)| {
        let mut state = base_transport.clone();
        let TransportQueues::Active(ref mut queues) = state.queues else {
            panic!("expected active transport queues");
        };
        f(&mut queues[0]);
        state
    };

    for (bad_state, expected) in [
        (
            mutate_active_queue(|q| q.max_size = 128),
            SnapshotError::InvalidState("virtio queue max_size mismatch"),
        ),
        (
            mutate_active_queue(|q| q.event_idx_enabled = true),
            SnapshotError::InvalidState("virtio queue event_idx mismatch"),
        ),
        (
            mutate_active_queue(|q| q.avail_ring = 0),
            SnapshotError::InvalidState("virtio queue avail_ring is zero"),
        ),
        (
            mutate_active_queue(|q| q.desc_table = MEMORY_BYTES as u64 + 0x1000),
            SnapshotError::Memory,
        ),
    ] {
        let mut h2 = E2eBlkHarness::new(&path, DiskFormat::Raw, false, Arc::clone(&mem));
        h2.workers.pause().unwrap();
        assert_eq!(h2.transport.restore_state(bad_state), Err(expected));
        assert_eq!(h2.status(), 0);
    }
}

// 5. restore_state rolls back backend registration when control doorbell registration fails.
#[test]
fn restore_state_rolls_back_backend_source_when_control_registration_fails() {
    let mut fixture = Fixture::pending();
    fixture.blk.quiesce().unwrap();
    let valid = fixture.blk.save_state().unwrap();
    let features = fixture.blk.spec().features;

    let state = Arc::new(Mutex::new(FakeState::default()));
    let backend = FakeBackend {
        disk_info: DiskInfo {
            capacity_sectors: IMAGE_BYTES / SECTOR_SIZE,
            read_only: false,
            discard_sector_alignment: 1,
        },
        state,
    };
    let (_handle, controls) =
        control::channel(backend.is_unbound(), backend.disk_info().read_only).unwrap();
    let mut target = VirtioBlk::new("test-disk".into(), Box::new(backend), controls);
    target.set_features(features).unwrap();

    let failing_reg = Arc::new(FailingSecondRegistrar::new());
    let failing_trait: Arc<dyn EventRegistrar> = failing_reg.clone();
    let ctx = restore_ctx_with(
        &fixture.memory,
        &fixture.interrupt,
        &failing_trait,
        &valid.queues,
        false,
        true,
    );
    assert_eq!(
        target.restore_state(valid.device.clone(), ctx),
        Err(DeviceError::NeedsReset("block control source"))
    );
    assert_eq!(*failing_reg.deregistered.lock().unwrap(), vec![SourceId(0)]);

    // Device stays cold and succeeds on retry with a working registrar.
    let ok_reg = Arc::new(TestRegistrar::default());
    let ok_trait: Arc<dyn EventRegistrar> = ok_reg.clone();
    let ctx_ok = restore_ctx_with(
        &fixture.memory,
        &fixture.interrupt,
        &ok_trait,
        &valid.queues,
        false,
        true,
    );
    target.restore_state(valid.device, ctx_ok).unwrap();
    assert_eq!(ok_reg.registered.load(Ordering::SeqCst), 2);
}

// 6. Real runtime Raw E2E: write/read -> pause -> save -> postcard -> cold restore -> resume -> read/write/grow.
#[test]
fn e2e_raw_snapshot_restore_preserves_data_rings_and_grow() {
    let dir = tempdir().unwrap();
    let path = raw_image(dir.path());
    let mem = Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), MEMORY_BYTES)]).unwrap());

    let mut h1 = E2eBlkHarness::new(&path, DiskFormat::Raw, false, Arc::clone(&mem));
    let offered = h1.offered_features();
    h1.bring_up(offered);

    let pattern = vec![0x5Au8; 1024];
    assert_eq!(h1.write_sectors(4, &pattern), VIRTIO_BLK_S_OK);
    let (st, read_back) = h1.read_sectors(4, 1024);
    assert_eq!(st, VIRTIO_BLK_S_OK);
    assert_eq!(read_back, pattern);

    h1.workers.pause().unwrap();
    assert_eq!(file_at(&path, 4 * SECTOR_SIZE, 1024), pattern);

    let saved = postcard_transport_roundtrip(&h1.transport.save_state().unwrap());
    let saved_avail = h1.next_avail;
    let saved_used = h1.next_used;
    drop(h1);

    let mut h2 = E2eBlkHarness::new(&path, DiskFormat::Raw, false, Arc::clone(&mem));
    h2.next_avail = saved_avail;
    h2.next_used = saved_used;
    h2.workers.pause().unwrap();
    h2.transport.restore_state(saved).unwrap();
    assert!(h2.vm.calls().is_empty());
    h2.workers.resume().unwrap();

    // Pre-snapshot data readable, ring indices continue seamlessly.
    let (st2, after_restore) = h2.read_sectors(4, 1024);
    assert_eq!(st2, VIRTIO_BLK_S_OK);
    assert_eq!(after_restore, pattern);
    assert_eq!(h2.next_used, saved_used + 1);

    let pattern2 = vec![0x77u8; 512];
    assert_eq!(h2.write_sectors(8, &pattern2), VIRTIO_BLK_S_OK);
    assert_eq!(h2.bare_request(VIRTIO_BLK_T_FLUSH), VIRTIO_BLK_S_OK);
    assert_eq!(file_at(&path, 8 * SECTOR_SIZE, 512), pattern2);

    // Post-restore INDIRECT_DESC write/read chain works seamlessly.
    let indirect_pattern = vec![0x3Cu8; 512];
    assert_eq!(
        h2.write_sectors_indirect(10, &indirect_pattern),
        VIRTIO_BLK_S_OK
    );
    let (st_ind, read_ind) = h2.read_sectors_indirect(10, 512);
    assert_eq!(st_ind, VIRTIO_BLK_S_OK);
    assert_eq!(read_ind, indirect_pattern);

    // Post-restore grow raises config IRQ and new sectors are usable.
    h2.ack_interrupts();
    let gen_before = h2.config_generation();
    let irqs_before = h2.vm.calls().len();
    let grown = h2
        .handle
        .grow(2 * IMAGE_BYTES, Duration::from_secs(5))
        .unwrap();
    assert_eq!(grown, 2 * IMAGE_BYTES);
    assert_eq!(h2.config_capacity_sectors(), 2 * IMAGE_BYTES / SECTOR_SIZE);
    assert!(h2.config_generation() > gen_before);
    assert!(h2.vm.calls().len() > irqs_before);

    let grown_sector = IMAGE_BYTES / SECTOR_SIZE;
    let grown_data = vec![0x99u8; 512];
    assert_eq!(h2.write_sectors(grown_sector, &grown_data), VIRTIO_BLK_S_OK);
    let (st_g, read_g) = h2.read_sectors(grown_sector, 512);
    assert_eq!(st_g, VIRTIO_BLK_S_OK);
    assert_eq!(read_g, grown_data);
}

// 7. Real runtime Qcow2 E2E: overlay + pre-snapshot grow -> pause/save/restore -> backing/overlay/grown/zero/gen.
#[test]
fn e2e_qcow2_snapshot_restore_with_pre_snapshot_grow() {
    let dir = tempdir().unwrap();
    let backing = raw_image(dir.path());
    let qcow2 = qcow2_image(dir.path(), &backing);
    let mem = Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), MEMORY_BYTES)]).unwrap());

    let mut h1 = E2eBlkHarness::new(&qcow2, DiskFormat::Qcow2, false, Arc::clone(&mem));
    let offered = h1.offered_features();
    h1.bring_up(offered);

    let overlay_data = vec![0x42u8; 512];
    // Write to a separate 64 KiB cluster (sector 128) so sector 0 stays unallocated in the overlay.
    assert_eq!(h1.write_sectors(128, &overlay_data), VIRTIO_BLK_S_OK);
    assert_eq!(
        h1.handle
            .grow(2 * IMAGE_BYTES, Duration::from_secs(5))
            .unwrap(),
        2 * IMAGE_BYTES
    );
    let grown_sector = IMAGE_BYTES / SECTOR_SIZE;
    let grown_data = vec![0x88u8; 512];
    assert_eq!(h1.write_sectors(grown_sector, &grown_data), VIRTIO_BLK_S_OK);
    let gen1 = h1.config_generation();

    h1.workers.pause().unwrap();
    let saved = postcard_transport_roundtrip(&h1.transport.save_state().unwrap());
    let saved_avail = h1.next_avail;
    let saved_used = h1.next_used;
    drop(h1);

    let mut h2 = E2eBlkHarness::new(&qcow2, DiskFormat::Qcow2, false, Arc::clone(&mem));
    h2.next_avail = saved_avail;
    h2.next_used = saved_used;
    h2.workers.pause().unwrap();
    h2.transport.restore_state(saved).unwrap();
    h2.workers.resume().unwrap();

    assert_eq!(h2.config_generation(), gen1);
    assert_eq!(h2.config_capacity_sectors(), 2 * IMAGE_BYTES / SECTOR_SIZE);

    // Backing sector 0 (0xAA), overlay sector 2, grown sector, and unwritten grown sector (0x00).
    let (s0, d0) = h2.read_sectors(0, 512);
    assert_eq!(s0, VIRTIO_BLK_S_OK);
    assert_eq!(d0, vec![0xAAu8; 512]);

    let (s128, d128) = h2.read_sectors(128, 512);
    assert_eq!(s128, VIRTIO_BLK_S_OK);
    assert_eq!(d128, overlay_data);

    let (sg, dg) = h2.read_sectors(grown_sector, 512);
    assert_eq!(sg, VIRTIO_BLK_S_OK);
    assert_eq!(dg, grown_data);

    let (sz, dz) = h2.read_sectors(grown_sector + 4, 512);
    assert_eq!(sz, VIRTIO_BLK_S_OK);
    assert_eq!(dz, vec![0u8; 512]);
}

// 8. Same-process pause -> grow sent during pause -> resume completes resize and subsequent I/O.
#[test]
fn e2e_grow_sent_during_pause_takes_effect_on_resume() {
    let dir = tempdir().unwrap();
    let path = raw_image(dir.path());
    let mem = Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), MEMORY_BYTES)]).unwrap());

    let mut h = E2eBlkHarness::new(&path, DiskFormat::Raw, false, Arc::clone(&mem));
    let offered = h.offered_features();
    h.bring_up(offered);

    h.workers.pause().unwrap();
    let gen_before = h.config_generation();
    let err = h
        .handle
        .grow(2 * IMAGE_BYTES, Duration::from_millis(20))
        .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    assert_eq!(h.config_capacity_sectors(), IMAGE_BYTES / SECTOR_SIZE);
    assert_eq!(h.config_generation(), gen_before);

    h.workers.resume().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while h.config_capacity_sectors() != 2 * IMAGE_BYTES / SECTOR_SIZE {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for grow after resume"
        );
        thread::sleep(Duration::from_millis(1));
    }
    assert!(h.config_generation() > gen_before);

    let grown_sector = IMAGE_BYTES / SECTOR_SIZE;
    assert_eq!(
        h.write_sectors(grown_sector, &[0x55u8; 512]),
        VIRTIO_BLK_S_OK
    );
}

#[test]
fn e2e_attach_sent_during_pause_takes_effect_on_resume() {
    let dir = tempdir().unwrap();
    let path = raw_image(dir.path());
    let mem = Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), MEMORY_BYTES)]).unwrap());

    let mut h = E2eBlkHarness::deferred("deferred", false, Arc::clone(&mem));
    let offered = h.offered_features();
    h.bring_up(offered);
    assert_eq!(h.config_capacity_sectors(), 0);

    h.workers.pause().unwrap();
    let gen_before = h.config_generation();
    let backend = ImagoBackend::open(&path, DiskFormat::Raw, false).unwrap();
    let err = h
        .handle
        .attach(Box::new(backend), Duration::from_millis(20))
        .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    assert_eq!(h.config_capacity_sectors(), 0);
    assert_eq!(h.config_generation(), gen_before);

    h.workers.resume().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while h.config_capacity_sectors() != IMAGE_BYTES / SECTOR_SIZE {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for queued attach after resume"
        );
        thread::sleep(Duration::from_millis(1));
    }
    assert!(h.config_generation() > gen_before);

    let duplicate = ImagoBackend::open(&path, DiskFormat::Raw, false).unwrap();
    let err = h
        .handle
        .attach(Box::new(duplicate), Duration::from_secs(5))
        .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);

    let (st, data) = h.read_sectors(0, 512);
    assert_eq!(st, VIRTIO_BLK_S_OK);
    assert_eq!(data, vec![0xAAu8; 512]);
}

// 9. Read-only disk & without FLUSH/INDIRECT feature roundtrip.
#[test]
fn e2e_read_only_and_without_flush_or_indirect_roundtrip() {
    // Part A: Read-only raw disk roundtrip
    {
        let dir = tempdir().unwrap();
        let path = raw_image(dir.path());
        let mem =
            Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), MEMORY_BYTES)]).unwrap());

        let mut h1 = E2eBlkHarness::new(&path, DiskFormat::Raw, true, Arc::clone(&mem));
        let offered = h1.offered_features();
        h1.bring_up(offered);
        h1.workers.pause().unwrap();
        let saved = postcard_transport_roundtrip(&h1.transport.save_state().unwrap());
        drop(h1);

        let mut h2 = E2eBlkHarness::new(&path, DiskFormat::Raw, true, Arc::clone(&mem));
        h2.workers.pause().unwrap();
        h2.transport.restore_state(saved).unwrap();
        h2.workers.resume().unwrap();

        let (sr, dr) = h2.read_sectors(0, 512);
        assert_eq!(sr, VIRTIO_BLK_S_OK);
        assert_eq!(dr, vec![0xAAu8; 512]);
        assert_eq!(h2.write_sectors(0, &[0x11u8; 512]), VIRTIO_BLK_S_IOERR);
        let err = h2
            .handle
            .grow(2 * IMAGE_BYTES, Duration::from_secs(5))
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }

    // Part B: Writable raw disk without FLUSH or INDIRECT_DESC
    {
        let dir = tempdir().unwrap();
        let path = raw_image(dir.path());
        let mem =
            Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), MEMORY_BYTES)]).unwrap());

        let mut h1 = E2eBlkHarness::new(&path, DiskFormat::Raw, false, Arc::clone(&mem));
        let offered = h1.offered_features();
        let restricted = offered & !(VIRTIO_BLK_F_FLUSH | VIRTIO_F_INDIRECT_DESC);
        h1.bring_up(restricted);
        h1.workers.pause().unwrap();
        let saved = postcard_transport_roundtrip(&h1.transport.save_state().unwrap());
        drop(h1);

        let mut h2 = E2eBlkHarness::new(&path, DiskFormat::Raw, false, Arc::clone(&mem));
        h2.workers.pause().unwrap();
        h2.transport.restore_state(saved).unwrap();
        h2.workers.resume().unwrap();

        assert_eq!(h2.bare_request(VIRTIO_BLK_T_FLUSH), VIRTIO_BLK_S_UNSUPP);

        // Indirect descriptor chain with a valid header + data + writable status must
        // still trigger NeedsReset solely because INDIRECT_DESC was not negotiated.
        h2.write_header(VIRTIO_BLK_T_IN, 0);
        mem.write_obj(
            Descriptor::new(E2E_HEADER, 16, NEXT, 1),
            GuestAddress(E2E_INDIRECT),
        )
        .unwrap();
        mem.write_obj(
            Descriptor::new(E2E_DATA, 512, WRITE | NEXT, 2),
            GuestAddress(E2E_INDIRECT + 16),
        )
        .unwrap();
        mem.write_obj(
            Descriptor::new(E2E_STATUS, 1, WRITE, 0),
            GuestAddress(E2E_INDIRECT + 32),
        )
        .unwrap();
        h2.push_chain(&[(E2E_INDIRECT, 3 * 16, INDIRECT_FLAG)]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while h2.status() & NEEDS_RESET == 0 {
            assert!(
                Instant::now() < deadline,
                "expected NEEDS_RESET on indirect chain"
            );
            thread::sleep(Duration::from_millis(1));
        }
    }
}

// 10. Inactive (FEATURES_OK without DRIVER_OK) roundtrip & MmioTransport::restore_state rollback then retry.
#[test]
fn e2e_features_ok_inactive_roundtrip_and_transport_rollback_retry() {
    let dir = tempdir().unwrap();
    let path = raw_image(dir.path());
    let mem = Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), MEMORY_BYTES)]).unwrap());

    // FEATURES_OK without DRIVER_OK
    let mut h1 = E2eBlkHarness::new(&path, DiskFormat::Raw, false, Arc::clone(&mem));
    let offered = h1.offered_features();
    h1.negotiate_features(offered);
    h1.workers.pause().unwrap();
    let saved_inactive = postcard_transport_roundtrip(&h1.transport.save_state().unwrap());
    assert!(!saved_inactive.active);
    assert!(saved_inactive.features_ok);
    assert!(saved_inactive.device.is_none());
    drop(h1);

    let mut h2 = E2eBlkHarness::new(&path, DiskFormat::Raw, false, Arc::clone(&mem));
    h2.workers.pause().unwrap();
    h2.transport.restore_state(saved_inactive).unwrap();
    h2.workers.resume().unwrap();
    assert_eq!(h2.status(), ACKNOWLEDGE | DRIVER | FEATURES_OK);

    // Finish activation after restore and run I/O.
    h2.setup_queue_and_activate();
    let (st, data) = h2.read_sectors(0, 512);
    assert_eq!(st, VIRTIO_BLK_S_OK);
    assert_eq!(data, vec![0xAAu8; 512]);

    // Save active state for transport rollback + retry test.
    h2.workers.pause().unwrap();
    let saved_active = postcard_transport_roundtrip(&h2.transport.save_state().unwrap());
    drop(h2);

    // Create a mismatched-capacity snapshot (2x size) vs actual 1x disk, verify rollback, then retry valid.
    let mut bad_active = saved_active.clone();
    let mut bad_dev = bad_active.device.take().unwrap();
    let mut snap = decode_blk_snap(&bad_dev);
    snap.capacity_sectors *= 2;
    bad_dev.payload = postcard::to_allocvec(&snap).unwrap();
    bad_active.device = Some(bad_dev);

    let mut h3 = E2eBlkHarness::new(&path, DiskFormat::Raw, false, Arc::clone(&mem));
    h3.workers.pause().unwrap();
    assert_eq!(
        h3.transport.restore_state(bad_active),
        Err(SnapshotError::Device(DeviceError::NeedsReset(
            "block snapshot capacity mismatch"
        )))
    );
    assert_eq!(h3.status(), 0);

    h3.transport.restore_state(saved_active).unwrap();
    h3.workers.resume().unwrap();
    h3.next_avail = 1;
    h3.next_used = 1;
    let (st3, data3) = h3.read_sectors(16, 512);
    assert_eq!(st3, VIRTIO_BLK_S_OK);
    assert_eq!(data3, vec![0xCCu8; 512]);
}

// 11. Swapping two same-geometry disks with different block_ids is rejected on restore.
#[test]
fn e2e_swapped_same_geometry_disks_are_rejected_on_restore() {
    let dir = tempdir().unwrap();
    let root_path = dir.path().join("root.raw");
    let data_path = dir.path().join("data.raw");
    let mut root_bytes = vec![0u8; IMAGE_BYTES as usize];
    root_bytes[..512].fill(0x11);
    std::fs::write(&root_path, &root_bytes).unwrap();
    let mut data_bytes = vec![0u8; IMAGE_BYTES as usize];
    data_bytes[..512].fill(0x22);
    std::fs::write(&data_path, &data_bytes).unwrap();

    let mem = Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), MEMORY_BYTES)]).unwrap());

    let mut root_src =
        E2eBlkHarness::with_id("root", &root_path, DiskFormat::Raw, false, Arc::clone(&mem));
    let offered = root_src.offered_features();
    root_src.bring_up(offered);
    let (st, buf) = root_src.read_sectors(0, 512);
    assert_eq!(st, VIRTIO_BLK_S_OK);
    assert_eq!(buf, vec![0x11u8; 512]);
    root_src.workers.pause().unwrap();
    let saved_root = postcard_transport_roundtrip(&root_src.transport.save_state().unwrap());
    drop(root_src);

    // Same capacity/read_only/discard geometry, but swapped to block_id = "data" and data.raw.
    let mut swapped_dst =
        E2eBlkHarness::with_id("data", &data_path, DiskFormat::Raw, false, Arc::clone(&mem));
    swapped_dst.workers.pause().unwrap();
    assert_eq!(
        swapped_dst.transport.restore_state(saved_root.clone()),
        Err(SnapshotError::Device(DeviceError::NeedsReset(
            "block snapshot id mismatch"
        )))
    );
    assert_eq!(swapped_dst.status(), 0);
    drop(swapped_dst);

    // Matching block_id ("root") restores cleanly and reads root.raw data.
    let mut matching_dst =
        E2eBlkHarness::with_id("root", &root_path, DiskFormat::Raw, false, Arc::clone(&mem));
    matching_dst.workers.pause().unwrap();
    matching_dst.transport.restore_state(saved_root).unwrap();
    matching_dst.workers.resume().unwrap();
    matching_dst.next_avail = 1;
    matching_dst.next_used = 1;
    let (st2, buf2) = matching_dst.read_sectors(0, 512);
    assert_eq!(st2, VIRTIO_BLK_S_OK);
    assert_eq!(buf2, vec![0x11u8; 512]);
}

#[test]
fn save_state_rejects_oversized_block_id() {
    let dir = tempdir().unwrap();
    let path = raw_image(dir.path());
    let mem = Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), MEMORY_BYTES)]).unwrap());
    let oversized_id = "x".repeat(MAX_BLK_SNAPSHOT_PAYLOAD_LEN);
    let mut h = E2eBlkHarness::with_id(&oversized_id, &path, DiskFormat::Raw, false, mem);
    let offered = h.offered_features();
    h.bring_up(offered);
    h.workers.pause().unwrap();
    assert_eq!(
        h.transport.save_state(),
        Err(SnapshotError::InvalidState(
            "block snapshot payload exceeds limit"
        ))
    );
}

#[test]
fn deferred_zero_byte_snapshot_restores_and_attaches_cleanly() {
    // 1. Activate an unbound 0-byte DeferredBackend, advance the queue with a
    //    rejected request so queue indices are non-zero, quiesce, and save state.
    let mut src = Fixture::deferred(false);
    assert_eq!(src.capacity(), 0);
    src.read(0, 512).unwrap();
    assert_eq!(src.status(), VIRTIO_BLK_S_IOERR);
    src.blk.quiesce().unwrap();
    let saved = src.blk.save_state().unwrap();
    assert_eq!(saved.queues[0].next_avail, 1);
    assert_eq!(saved.queues[0].next_used, 1);
    let decoded = decode_blk_snap(&saved.device);
    assert_eq!(decoded.capacity_sectors, 0);
    assert!(!decoded.read_only);
    assert_eq!(decoded.discard_sector_alignment, 1);

    // 2. Restoring a 0-byte snapshot into a non-empty raw disk is rejected.
    let dir = tempdir().unwrap();
    let raw_path = raw_image(dir.path());
    let features = src.blk.spec().features;
    let mut wrong_dst = cold_raw_blk(&raw_path, false, features);
    let reg = Arc::new(TestRegistrar::default());
    let reg_trait: Arc<dyn EventRegistrar> = reg.clone();
    let ctx = restore_ctx_with(
        &src.memory,
        &src.interrupt,
        &reg_trait,
        &saved.queues,
        false,
        true,
    );
    assert_eq!(
        wrong_dst.restore_state(saved.device.clone(), ctx),
        Err(DeviceError::NeedsReset("block snapshot capacity mismatch"))
    );

    // 3. Restore into a fresh DeferredBackend, verify unbound I/O still fails,
    //    then attach a real backend and verify config IRQ + guest I/O.
    let (handle, controls) = control::channel(true, false).unwrap();
    let mut dst_blk = VirtioBlk::new(
        "test-disk".into(),
        Box::new(DeferredBackend::new(false)),
        controls,
    );
    dst_blk.set_features(features).unwrap();
    let dst_interrupt = Arc::new(TestInterrupt::default());
    let dst_registrar = Arc::new(TestRegistrar::default());
    let dst_reg_trait: Arc<dyn EventRegistrar> = dst_registrar.clone();
    let restore_ctx = restore_ctx_with(
        &src.memory,
        &dst_interrupt,
        &dst_reg_trait,
        &saved.queues,
        false,
        true,
    );
    dst_blk.restore_state(saved.device, restore_ctx).unwrap();

    // Reuse `src.mock` and `src.memory` so the driver's avail/used rings stay
    // aligned with the restored non-zero queue indices (1).
    let mut dst = Fixture {
        _dir: tempdir().unwrap(),
        path: raw_path.clone(),
        blk: dst_blk,
        memory: Arc::clone(&src.memory),
        guest: src.guest,
        mock: src.mock,
        interrupt: dst_interrupt,
        registrar: dst_registrar,
        fake: None,
        handle,
    };

    // Unbound after restore: 0 capacity and I/O fails with IOERR (verify status
    // sentinel is overwritten and used ring advances to index 2 with len 1).
    assert_eq!(dst.capacity(), 0);
    dst.memory.write_obj(0xFEu8, GuestAddress(STATUS)).unwrap();
    dst.read(0, 512).unwrap();
    assert_eq!(dst.status(), VIRTIO_BLK_S_IOERR);
    let (used_idx, entries) = dst.used();
    assert_eq!(used_idx, 2);
    assert_eq!(entries.last().unwrap().1, 1);

    // Attach a real backend over the restored deferred slot.
    let real_backend = ImagoBackend::open(&raw_path, DiskFormat::Raw, false).unwrap();
    let attached_bytes = dst.attach(Box::new(real_backend)).unwrap();
    assert_eq!(attached_bytes, IMAGE_BYTES);
    assert_eq!(dst.capacity(), IMAGE_BYTES / SECTOR_SIZE);
    assert_eq!(dst.config_raised(), 1);

    // Guest read now succeeds at non-zero queue index.
    dst.read(0, 512).unwrap();
    assert_eq!(dst.status(), VIRTIO_BLK_S_OK);
    assert_eq!(dst.data(512), vec![0xAA; 512]);
    assert_eq!(dst.used().0, 3);
}
