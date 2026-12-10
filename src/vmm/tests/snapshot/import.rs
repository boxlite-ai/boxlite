// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

use std::{
    cell::Cell,
    fs::{self, File},
    io::{self, Read},
};

use boxlite_hypervisor::{X86IrqchipState, X86VcpuState, X86VmState};
use vm_memory::{Bytes, GuestAddress};

use super::{image, state};
use crate::{
    Error, Vm, VmStatus,
    memory::{GuestRam, MMIO_HOLE_START, X86_LAYOUT},
    mock_vm::{Call, MockVm},
    snapshot::{
        restore::{check_gpa_limit, from_readers},
        state::{MachineState, VcpuRecord},
    },
};

#[path = "execution.rs"]
mod execution;
#[path = "restore.rs"]
mod restore;

const PAGE: usize = 4096;
const MIB: usize = 1 << 20;

fn machine(count: u8) -> MachineState {
    MachineState {
        vcpus: (0..count)
            .map(|id| {
                let state = X86VcpuState {
                    regs: Default::default(),
                    sregs: Default::default(),
                    fpu: Default::default(),
                    xsave: vec![],
                    cpuid: vec![],
                    msrs: vec![],
                    xcrs: Default::default(),
                    debug_regs: Default::default(),
                    events: Default::default(),
                    mp_state: Default::default(),
                    lapic: Default::default(),
                    tsc_khz: 1000,
                };
                let mut record = VcpuRecord { id, state };
                record.state.regs.rax = u64::from(id) + 10;
                record
            })
            .collect(),
        platform: X86VmState {
            irqchips: [
                X86IrqchipState::pic(0, Default::default()),
                X86IrqchipState::pic(1, Default::default()),
                X86IrqchipState::ioapic(Default::default()),
            ],
            pit: Some(Default::default()),
            clock: Default::default(),
        },
        devices: vec![],
        hotplug: None,
    }
}

fn snapshot(count: u32, payload: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let ram = GuestRam::new(&[(GuestAddress(0), PAGE)]).unwrap();
    let mut state = Vec::new();
    let mut memory = Vec::new();
    image::write_to(&mut state, &mut memory, count, payload, &ram, None).unwrap();
    (state, memory)
}

struct ShortReads<'a> {
    bytes: &'a [u8],
    largest: &'a Cell<usize>,
}

impl Read for ShortReads<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        assert!(bytes.len() <= MIB);
        self.largest.set(self.largest.get().max(bytes.len()));
        let len = bytes.len().min(self.bytes.len()).min(65537);
        bytes[..len].copy_from_slice(&self.bytes[..len]);
        self.bytes = &self.bytes[len..];
        Ok(len)
    }
}

#[test]
fn ram_import_streams_short_reads_across_the_mmio_hole() {
    let low_len = 2 * MIB + PAGE;
    let low = GuestAddress(MMIO_HOLE_START - low_len as u64);
    let high = GuestAddress(1 << 32);
    let mut bytes: Vec<_> = (0..low_len).map(|index| (index % 251) as u8).collect();
    bytes.extend([0xd6; PAGE]);
    let largest = Cell::new(0);
    let mut reader = ShortReads {
        bytes: &bytes,
        largest: &largest,
    };
    let ram = GuestRam::new(&[(low, low_len), (high, PAGE)]).unwrap();

    ram.read_image(&mut reader).unwrap();

    assert!(reader.bytes.is_empty());
    assert_eq!(largest.get(), MIB);
    for (address, expected) in [(low, &bytes[..low_len]), (high, &bytes[low_len..])] {
        let mut actual = vec![0; expected.len()];
        ram.boot_memory().read_slice(&mut actual, address).unwrap();
        assert_eq!(actual, expected);
    }
}

#[test]
fn import_consumes_both_readers_with_short_reads() {
    for count in [1, 64] {
        let (state, memory) = snapshot(u32::from(count), &machine(count).encode().unwrap());
        let largest = Cell::new(0);
        let mut state_reader = ShortReads {
            bytes: &state,
            largest: &largest,
        };
        let mut memory_reader = ShortReads {
            bytes: &memory,
            largest: &largest,
        };
        let vm = from_readers(&mut state_reader, &mut memory_reader, |_| {
            Ok(|| Ok(MockVm::new()))
        })
        .unwrap();

        assert_eq!(vm.control().status(), VmStatus::Created);
        assert!(state_reader.bytes.is_empty());
        assert!(memory_reader.bytes.is_empty());
    }
}

fn reject_before_host_prepare(mut reader: impl Read) -> io::Error {
    let error = from_readers::<MockVm, fn() -> boxlite_hypervisor::Result<MockVm>>(
        &mut reader,
        &mut io::empty(),
        |_| panic!("malformed snapshot reached host preparation"),
    )
    .unwrap_err();
    let Error::Snapshot(error) = error else {
        panic!("expected snapshot error, got {error:?}");
    };
    error
}

#[test]
fn kvm_gpa_limit_accounts_for_high_ram_above_the_mmio_hole() {
    let physical_end = (1 << 32) + PAGE as u64;
    let ram_len = MMIO_HOLE_START + PAGE as u64;
    let ranges = X86_LAYOUT.ranges(ram_len).unwrap();
    check_gpa_limit(&ranges, physical_end).unwrap();

    let ranges = X86_LAYOUT.ranges(ram_len + PAGE as u64).unwrap();
    assert!(matches!(
        check_gpa_limit(&ranges, physical_end),
        Err(Error::Snapshot(error)) if error.kind() == io::ErrorKind::InvalidData
    ));
}

#[test]
fn import_rejects_aligned_ram_length_whose_end_gpa_overflows() {
    let (mut state, _) = snapshot(1, &machine(1).encode().unwrap());
    state[16..24].copy_from_slice(&(u64::MAX - 4095).to_le_bytes());

    let error = reject_before_host_prepare(state.as_slice());
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(error.to_string(), "guest RAM end GPA overflows");
}

#[test]
fn malformed_headers_and_machine_records_fail_before_host_preparation() {
    let payload = machine(2).encode().unwrap();
    let (valid, _) = snapshot(2, &payload);
    for (offset, value) in [
        (0, 0),   // magic
        (8, 1),   // legacy v1 version rejected
        (8, 4),   // unknown future version
        (12, 0),  // zero vCPUs
        (12, 65), // too many vCPUs
        (12, 1),  // count disagrees with Postcard
    ] {
        let mut invalid = valid.clone();
        invalid[offset] = value;
        assert_eq!(
            reject_before_host_prepare(invalid.as_slice()).kind(),
            io::ErrorKind::InvalidData
        );
    }
    let mut unaligned = valid.clone();
    unaligned[16] = 1;
    assert_eq!(
        reject_before_host_prepare(unaligned.as_slice()).kind(),
        io::ErrorKind::InvalidData
    );
    for (offset, value) in [
        (16, 0),
        (16, u64::MAX),
        (24, 0),
        (24, image::MAX_MACHINE_STATE_LEN + 1),
    ] {
        let mut invalid = valid.clone();
        invalid[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
        assert_eq!(
            reject_before_host_prepare(invalid.as_slice()).kind(),
            io::ErrorKind::InvalidData
        );
    }
    for ids in [[0, 0], [1, 0], [0, 2]] {
        let mut state = machine(2);
        for (record, id) in state.vcpus.iter_mut().zip(ids) {
            record.id = id;
        }
        let (invalid, _) = snapshot(2, &state.encode().unwrap());
        let error = reject_before_host_prepare(invalid.as_slice());
        assert!(error.to_string().contains("contiguous and ordered"));
    }
    let mut trailing = payload.clone();
    trailing.push(0);
    let excessive_count = postcard::to_allocvec(&usize::MAX).unwrap();
    for invalid in [&payload[..1], &trailing, &excessive_count] {
        let (invalid, _) = snapshot(2, invalid);
        assert_eq!(
            reject_before_host_prepare(invalid.as_slice()).kind(),
            io::ErrorKind::InvalidData
        );
    }
}

#[test]
fn v1_snapshot_is_rejected_with_version_mismatch_before_machine_decode() {
    #[derive(serde::Serialize)]
    struct V1MachineState<'a> {
        vcpus: &'a [VcpuRecord],
        platform: &'a X86VmState,
    }

    let state = machine(1);
    let v1_payload = postcard::to_allocvec(&V1MachineState {
        vcpus: &state.vcpus,
        platform: &state.platform,
    })
    .unwrap();
    let mut v1_file = Vec::with_capacity(image::HEADER_LEN + v1_payload.len());
    v1_file.extend_from_slice(image::MAGIC);
    v1_file.extend_from_slice(&1u32.to_le_bytes());
    v1_file.extend_from_slice(&1u32.to_le_bytes());
    v1_file.extend_from_slice(&(PAGE as u64).to_le_bytes());
    v1_file.extend_from_slice(&(v1_payload.len() as u64).to_le_bytes());
    v1_file.extend_from_slice(&v1_payload);

    let error = reject_before_host_prepare(v1_file.as_slice());
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(error.to_string(), "unknown snapshot magic or version");
}

#[test]
fn machine_import_rejects_missing_pit() {
    let mut state = machine(1);
    state.platform.pit = None;
    let (bytes, _) = snapshot(1, &state.encode().unwrap());

    let error = reject_before_host_prepare(bytes.as_slice());
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("PIT"));
}

#[test]
fn machine_import_rejects_32_bit_paged_pae() {
    let mut state = machine(2);
    let sregs = &mut state.vcpus[1].state.sregs;
    sregs.cr0 = 1 << 31;
    sregs.cr4 = 1 << 5;
    let (bytes, _) = snapshot(2, &state.encode().unwrap());

    let error = reject_before_host_prepare(bytes.as_slice());
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("32-bit paged PAE"));
}

#[test]
fn machine_import_rejects_out_of_order_irqchip_ids() {
    let mut state = machine(1);
    state.platform.irqchips.swap(0, 1);
    let (bytes, _) = snapshot(1, &state.encode().unwrap());

    let error = reject_before_host_prepare(bytes.as_slice());
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("IRQ chip IDs"));
}

#[test]
fn machine_import_rejects_duplicate_irqchip_ids() {
    let mut state = machine(1);
    state.platform.irqchips[1] = X86IrqchipState::pic(0, Default::default());
    let (bytes, _) = snapshot(1, &state.encode().unwrap());
    let mut reader = bytes.as_slice();
    let header = image::Header::read(&mut reader).unwrap();

    let error = header
        .read_machine(&mut reader)
        .expect_err("machine import accepted duplicate IRQ chip IDs");
    assert!(matches!(
        error,
        Error::Snapshot(error) if error.kind() == io::ErrorKind::InvalidData
    ));
}

#[test]
fn machine_import_rejects_invalid_device_snapshots() {
    use crate::bus::{DeviceSnapshot, NamedDeviceSnapshot};

    let dev = |name: &str, payload_len: usize| NamedDeviceSnapshot {
        name: name.to_owned(),
        state: DeviceSnapshot {
            format: 1,
            version: 1,
            payload: vec![0; payload_len],
        },
    };

    // > 32 devices
    let mut too_many = machine(1);
    too_many.devices = (0..33).map(|i| dev(&format!("dev-{i}"), 0)).collect();
    let (bytes, _) = snapshot(1, &too_many.encode().unwrap());
    assert_eq!(
        reject_before_host_prepare(bytes.as_slice()).kind(),
        io::ErrorKind::InvalidData
    );

    // empty name
    let mut empty_name = machine(1);
    empty_name.devices = vec![dev("", 4)];
    let (bytes, _) = snapshot(1, &empty_name.encode().unwrap());
    assert_eq!(
        reject_before_host_prepare(bytes.as_slice()).kind(),
        io::ErrorKind::InvalidData
    );

    // duplicate name
    let mut dup_name = machine(1);
    dup_name.devices = vec![dev("serial0", 4), dev("serial0", 4)];
    let (bytes, _) = snapshot(1, &dup_name.encode().unwrap());
    assert_eq!(
        reject_before_host_prepare(bytes.as_slice()).kind(),
        io::ErrorKind::InvalidData
    );

    // payload > 64 KiB
    let mut oversized = machine(1);
    oversized.devices = vec![dev("blk0", 64 * 1024 + 1)];
    let (bytes, _) = snapshot(1, &oversized.encode().unwrap());
    assert_eq!(
        reject_before_host_prepare(bytes.as_slice()).kind(),
        io::ErrorKind::InvalidData
    );
}

#[test]
fn file_import_rejects_truncated_or_trailing_state_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let state_path = dir.path().join("state");
    let memory_path = dir.path().join("memory");
    let (mut state, memory) = snapshot(1, &machine(1).encode().unwrap());
    fs::write(&memory_path, memory).unwrap();
    state.push(0);
    fs::write(&state_path, &state).unwrap();
    assert!(matches!(
        Vm::from_state_device_less(&state_path, &memory_path),
        Err(Error::Snapshot(error)) if error.kind() == io::ErrorKind::InvalidData
    ));

    fs::write(&state_path, &state[..state.len() - 2]).unwrap();
    assert!(matches!(
        Vm::from_state_device_less(&state_path, &memory_path),
        Err(Error::Snapshot(error)) if error.kind() == io::ErrorKind::UnexpectedEof
    ));
}

#[test]
fn file_import_rejects_either_missing_file() {
    let dir = tempfile::tempdir().unwrap();
    let state_path = dir.path().join("state");
    let memory_path = dir.path().join("memory");
    let missing_path = dir.path().join("missing");
    let (state, memory) = snapshot(1, &machine(1).encode().unwrap());
    fs::write(&state_path, state).unwrap();
    fs::write(&memory_path, memory).unwrap();
    for (state_path, memory_path) in [(&state_path, &missing_path), (&missing_path, &memory_path)] {
        assert!(matches!(
            Vm::from_state_device_less(state_path, memory_path),
            Err(Error::Snapshot(error)) if error.kind() == io::ErrorKind::NotFound
        ));
    }
}

#[test]
fn file_import_rejects_short_or_long_memory_before_host_creation() {
    let dir = tempfile::tempdir().unwrap();
    let state_path = dir.path().join("state");
    let path = dir.path().join("memory");
    let (state, mut memory) = snapshot(1, &machine(1).encode().unwrap());
    fs::write(&state_path, &state).unwrap();
    memory.push(0);
    for (length, kind) in [
        (PAGE - 1, io::ErrorKind::UnexpectedEof),
        (PAGE + 1, io::ErrorKind::InvalidData),
    ] {
        fs::write(&path, &memory[..length]).unwrap();
        assert!(matches!(
            Vm::from_state_device_less(&state_path, &path),
            Err(Error::Snapshot(error)) if error.kind() == io::ErrorKind::InvalidData
        ));

        let result = from_readers::<MockVm, _>(
            &mut state.as_slice(),
            &mut File::open(&path).unwrap(),
            |_| Ok(|| panic!("incorrect RAM length reached host creation")),
        );
        assert!(matches!(result, Err(Error::Snapshot(error)) if error.kind() == kind));
    }
}

#[test]
fn payload_read_errors_do_not_create_a_vm() {
    let payload = machine(1).encode().unwrap();
    let (state, memory) = snapshot(1, &payload);

    struct Fail;
    impl Read for Fail {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("RAM read failed"))
        }
    }

    let never_create =
        |_: &[(GuestAddress, usize)]| -> crate::Result<fn() -> boxlite_hypervisor::Result<MockVm>> {
            Ok(|| panic!("incomplete RAM reached host creation"))
        };
    let result = from_readers(
        &mut state.as_slice(),
        &mut memory[..memory.len() - 1].chain(Fail),
        never_create,
    );
    assert!(matches!(result, Err(Error::Snapshot(e)) if e.to_string() == "RAM read failed"));
}

#[test]
fn host_creation_and_failed_registration_are_constructor_errors() {
    let (state, memory) = snapshot(1, &machine(1).encode().unwrap());
    let result = from_readers::<MockVm, _>(&mut state.as_slice(), &mut memory.as_slice(), |_| {
        Ok(|| {
            Err(boxlite_hypervisor::Error::CreateVm(io::Error::other(
                "create failure",
            )))
        })
    });
    assert!(matches!(
        result,
        Err(Error::Hypervisor(boxlite_hypervisor::Error::CreateVm(error)))
            if error.to_string() == "create failure"
    ));

    let host = MockVm::failing_at(&[0]);
    let calls = host.log();
    let result = from_readers(&mut state.as_slice(), &mut memory.as_slice(), |_| {
        Ok(move || Ok(host))
    });
    assert!(matches!(
        result,
        Err(Error::Hypervisor(
            boxlite_hypervisor::Error::MapMemory { .. }
        ))
    ));
    assert!(matches!(
        calls.lock().unwrap().as_slice(),
        [Call::Map { .. }, Call::Unmap { .. }]
    ));
}

#[test]
fn hotplug_cross_validation_and_v3_header_rules_fail_before_prepare() {
    use crate::{
        bus::{DeviceSnapshot, NamedDeviceSnapshot},
        hotplug::HotplugSnapshot,
    };

    let valid_hp = HotplugSnapshot {
        base: 1 << 32,
        requested: 0,
        slot_bitmaps: vec![0b1],
    };
    let dummy_mem_dev = NamedDeviceSnapshot {
        name: "virtio-mem".into(),
        state: DeviceSnapshot {
            format: 1,
            version: 1,
            payload: vec![],
        },
    };

    // v3 without hotplug is rejected.
    let mut m_no_hp = machine(1);
    m_no_hp.devices.push(dummy_mem_dev.clone());
    let (mut s_v3, _) = snapshot(1, &postcard::to_allocvec(&m_no_hp).unwrap());
    s_v3[8..12].copy_from_slice(&3u32.to_le_bytes());
    assert_eq!(
        reject_before_host_prepare(s_v3.as_slice()).kind(),
        io::ErrorKind::InvalidData
    );

    // v2 with virtio-mem device (missing hotplug metadata) is rejected.
    let (s_v2_mem, _) = snapshot(1, &m_no_hp.encode().unwrap());
    assert_eq!(
        reject_before_host_prepare(s_v2_mem.as_slice()).kind(),
        io::ErrorKind::InvalidData
    );

    // v3 with hotplug but without virtio-mem device is rejected.
    let mut m_orphan_hp = machine(1);
    m_orphan_hp.hotplug = Some(valid_hp.clone());
    let (mut s_orphan, _) = snapshot(1, &m_orphan_hp.encode().unwrap());
    s_orphan[8..12].copy_from_slice(&3u32.to_le_bytes());
    assert_eq!(
        reject_before_host_prepare(s_orphan.as_slice()).kind(),
        io::ErrorKind::InvalidData
    );

    // v2 with trailing hotplug bytes in memory is rejected before host_vm creation.
    let (s_v2, m_v2) = snapshot(1, &machine(1).encode().unwrap());
    let mut m_trailing = m_v2.clone();
    m_trailing.extend_from_slice(&[0u8; 64]);
    let err = from_readers::<MockVm, _>(&mut s_v2.as_slice(), &mut m_trailing.as_slice(), |_| {
        Ok(|| Ok(MockVm::new()))
    })
    .unwrap_err();
    assert!(matches!(err, Error::Snapshot(e) if e.kind() == io::ErrorKind::InvalidData));

    // MachineState::decode accepts v3 and rejects unknown snapshot versions explicitly.
    let mut m_valid_v3 = machine(1);
    m_valid_v3.devices.push(dummy_mem_dev);
    m_valid_v3.hotplug = Some(valid_hp);
    let encoded_v3 = m_valid_v3.encode().unwrap();
    assert!(MachineState::decode(&encoded_v3, 1, 3).is_ok());
    let err = MachineState::decode(&encoded_v3, 1, 4).unwrap_err();
    assert!(matches!(err, Error::Snapshot(e) if e.kind() == io::ErrorKind::InvalidData));
}
