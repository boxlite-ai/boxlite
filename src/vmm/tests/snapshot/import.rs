// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

use std::{
    cell::Cell,
    fs::{self, File},
    io::{self, Read},
};

use boxlite_hypervisor::{
    NESTED_STATE_FLAG_GUEST_MODE, NESTED_STATE_FORMAT_SVM, NESTED_STATE_FORMAT_VMX,
    NESTED_STATE_HEADER_BYTES, NESTED_STATE_VMCS_BYTES, X86IrqchipState, X86NestedState,
    X86VcpuState, X86VmState, kvm_cpuid_entry2,
};
use vm_memory::{Bytes, GuestAddress};

use super::{image, state};
use crate::{
    Error, Vm, VmStatus,
    lifecycle::Nesting,
    memory::{GuestRam, MMIO_HOLE_START, RestoreBackingMode, X86_LAYOUT},
    mock_vm::{Call, MockVm},
    snapshot::{
        restore::{check_gpa_limit, from_paths_with_mode, from_readers},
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
                    nested_state: None,
                    ssp: None,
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
        granted: count,
    }
}

fn snapshot(count: u32, payload: &[u8]) -> (Vec<u8>, Vec<u8>) {
    framed_snapshot(count, image::VERSION_V2, payload)
}

fn framed_snapshot(count: u32, version: u32, payload: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let ram = GuestRam::new(&[(GuestAddress(0), PAGE)]).unwrap();
    let mut state = Vec::new();
    let mut memory = Vec::new();
    image::write_to(&mut state, &mut memory, count, version, payload, &ram, None).unwrap();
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
        (8, 6),   // unknown future version
        (8, 7),   // future version after V6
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
fn v4_keeps_each_cpu_record_and_a_strictly_partial_grant() {
    for (count, granted) in [(2, 1), (64, 1), (64, 63)] {
        let mut source = machine(count);
        source.granted = granted;
        let payload = source.encode().unwrap();
        let (state, _) = framed_snapshot(count.into(), source.version(), &payload);
        let mut reader = state.as_slice();
        let header = image::Header::read(&mut reader).unwrap();
        assert_eq!(header.version, image::VERSION_V4);
        let restored = header.read_machine(&mut reader).unwrap();
        assert_eq!(restored.granted, granted);
        assert_eq!(restored.vcpus.len(), usize::from(count));
        for record in restored.vcpus {
            assert_eq!(record.state.regs.rax, u64::from(record.id) + 10);
        }
    }
}

#[test]
fn v4_rejects_invalid_grants_and_records_before_host_preparation() {
    let mut source = machine(4);
    source.granted = 2;
    let payload = source.encode().unwrap();
    let reject = |bytes: &[u8]| {
        let (state, _) = framed_snapshot(4, image::VERSION_V4, bytes);
        let error = reject_before_host_prepare(state.as_slice());
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        error.to_string()
    };
    for invalid in [0, 4, 5, u8::MAX] {
        let mut corrupt = payload.clone();
        *corrupt.last_mut().unwrap() = invalid;
        assert!(reject(&corrupt).contains("vCPU grant"));
    }
    reject(&payload[..payload.len() - 1]);
    let mut trailing = payload;
    trailing.push(0);
    assert!(reject(&trailing).contains("trailing bytes"));
    source.vcpus[3].id = 2;
    assert!(reject(&source.encode().unwrap()).contains("contiguous and ordered"));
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

/// A device record with a zeroed payload of `payload_len` bytes.
fn dev(name: &str, payload_len: usize) -> crate::bus::NamedDeviceSnapshot {
    crate::bus::NamedDeviceSnapshot {
        name: name.to_owned(),
        state: crate::bus::DeviceSnapshot {
            format: 1,
            version: 1,
            payload: vec![0; payload_len],
        },
    }
}

#[test]
fn machine_import_rejects_invalid_device_snapshots() {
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

    // A virtio-fs record between the old 64 KiB cap and the shared per-record
    // bound decodes; the reader no longer rejects what the device accepts.
    let mut large = machine(1);
    large.devices = vec![dev("virtio-fs", 64 * 1024 + 1)];
    let bytes = large.encode().unwrap();
    let decoded = state::MachineState::decode(&bytes, 1, image::VERSION_V2).unwrap();
    assert_eq!(decoded.devices[0].state.payload.len(), 64 * 1024 + 1);

    // A record above the shared bound is refused before any device restores.
    let mut oversized = machine(1);
    oversized.devices = vec![dev("virtio-fs", state::MAX_DEVICE_PAYLOAD_BYTES + 1)];
    let bytes = postcard::to_allocvec(&(&oversized.vcpus, &oversized.platform, &oversized.devices))
        .unwrap();
    let error = state::MachineState::decode(&bytes, 1, image::VERSION_V2).unwrap_err();
    assert!(
        matches!(&error, Error::Snapshot(io_err) if io_err.kind() == io::ErrorKind::InvalidData),
        "{error}"
    );
}

#[test]
fn machine_state_above_the_file_bound_fails_to_encode() {
    let mut oversized = machine(1);
    let bound = crate::snapshot::image::MAX_MACHINE_STATE_LEN as usize;
    oversized.devices = vec![dev("virtio-fs", bound)];
    let error = oversized.encode().unwrap_err();
    assert!(
        matches!(&error, Error::Snapshot(io_err) if io_err.kind() == io::ErrorKind::InvalidData),
        "{error}"
    );

    // The device record adds 16 bytes around its payload: the name, the
    // format and version, and the devices-sequence prefix.
    let base = machine(1).encode().unwrap().len();
    let mut fitting = machine(1);
    fitting.devices = vec![dev("virtio-fs", bound - base - 16)];
    assert!(fitting.encode().is_ok());
    fitting.devices[0].state.payload.push(0);
    assert!(fitting.encode().is_err());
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
fn nested_virtualization_rejects_saved_extensions() {
    for (function, bit) in [(1, 32), (0x8000_0001, 4)] {
        let mut m = machine(2);
        let entries = &mut m.vcpus[1].state.cpuid;
        entries.resize_with(2, Default::default);
        entries[0].function = function;
        entries[1].function = function;
        entries[1].ecx = bit;
        let (state, _) = snapshot(2, &m.encode().unwrap());
        let err = reject_before_host_prepare(&state[..]);
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
        assert!(err.to_string().contains("cold boot"));
    }
}

#[test]
fn file_import_rejects_non_regular_memory_file_before_host_creation() {
    let dir = tempfile::tempdir().unwrap();
    let state_path = dir.path().join("state");
    let (state, _) = snapshot(1, &machine(1).encode().unwrap());
    fs::write(&state_path, &state).unwrap();

    for non_regular in [dir.path(), std::path::Path::new("/dev/null")] {
        assert!(matches!(
            Vm::from_state_device_less(&state_path, non_regular),
            Err(Error::Snapshot(error)) if error.kind() == io::ErrorKind::InvalidInput
        ));
    }
}

#[test]
fn file_import_maps_memory_with_private_file_backing() {
    use vm_memory::GuestMemoryBackend as _;

    let dir = tempfile::tempdir().unwrap();
    let state_path = dir.path().join("state");
    let memory_path = dir.path().join("memory");
    let (state, mut memory) = snapshot(1, &machine(1).encode().unwrap());
    memory[0] = 0x5a;
    memory[PAGE - 1] = 0xa5;
    fs::write(&state_path, &state).unwrap();
    fs::write(&memory_path, &memory).unwrap();

    let vm = from_paths_with_mode(
        &state_path,
        &memory_path,
        RestoreBackingMode::FilePrivate,
        |_| Ok(|| Ok(MockVm::new())),
    )
    .unwrap();
    let regions: Vec<_> = vm.ram().boot_memory().iter().collect();
    assert_eq!(regions.len(), 1);
    let region = regions[0];
    assert!(region.file_offset().is_some());
    assert_ne!(region.flags() & libc::MAP_PRIVATE, 0);
    assert_eq!(region.flags() & libc::MAP_ANONYMOUS, 0);
    assert_eq!(region.flags() & libc::MAP_SHARED, 0);
    assert_eq!(
        vm.ram()
            .boot_memory()
            .read_obj::<u8>(GuestAddress(0))
            .unwrap(),
        0x5a
    );
    assert_eq!(
        vm.ram()
            .boot_memory()
            .read_obj::<u8>(GuestAddress((PAGE - 1) as u64))
            .unwrap(),
        0xa5
    );
}

#[test]
fn file_import_supports_anon_thp_backing() {
    use vm_memory::GuestMemoryBackend as _;

    let dir = tempfile::tempdir().unwrap();
    let state_path = dir.path().join("state");
    let memory_path = dir.path().join("memory");
    let (state, mut memory) = snapshot(1, &machine(1).encode().unwrap());
    memory[0] = 0x5a;
    memory[PAGE - 1] = 0xa5;
    fs::write(&state_path, &state).unwrap();
    fs::write(&memory_path, &memory).unwrap();

    let vm = from_paths_with_mode(
        &state_path,
        &memory_path,
        RestoreBackingMode::AnonThp,
        |_| Ok(|| Ok(MockVm::new())),
    )
    .unwrap();
    let regions: Vec<_> = vm.ram().boot_memory().iter().collect();
    assert_eq!(regions.len(), 1);
    let region = regions[0];
    assert!(region.file_offset().is_none());
    assert_ne!(region.flags() & libc::MAP_PRIVATE, 0);
    assert_ne!(region.flags() & libc::MAP_ANONYMOUS, 0);
    assert_eq!(region.flags() & libc::MAP_SHARED, 0);
    assert_eq!(
        vm.ram()
            .boot_memory()
            .read_obj::<u8>(GuestAddress(0))
            .unwrap(),
        0x5a
    );
    assert_eq!(
        vm.ram()
            .boot_memory()
            .read_obj::<u8>(GuestAddress((PAGE - 1) as u64))
            .unwrap(),
        0xa5
    );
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

    // v3 without hotplug is rejected directly by v3 metadata validation.
    let v3_bytes = |m: &MachineState| {
        postcard::to_allocvec(&(&m.vcpus, &m.platform, &m.devices, &m.hotplug)).unwrap()
    };
    let (s_v3, _) = framed_snapshot(1, image::VERSION_V3, &v3_bytes(&machine(1)));
    let err = reject_before_host_prepare(s_v3.as_slice());
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert!(
        err.to_string()
            .contains("v3 snapshot missing hotplug state")
    );

    // v2 with virtio-mem device (missing hotplug metadata) is rejected.
    let mut m_v2_mem = machine(1);
    m_v2_mem.devices.push(dummy_mem_dev.clone());
    let (s_v2_mem, _) = snapshot(1, &m_v2_mem.encode().unwrap());
    let err = reject_before_host_prepare(s_v2_mem.as_slice());
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert!(
        err.to_string()
            .contains("hotplug snapshot does not match virtio-mem device presence")
    );

    // v3 with hotplug but without virtio-mem device is rejected by Header::read_machine.
    let mut m_orphan_hp = machine(1);
    m_orphan_hp.hotplug = Some(valid_hp.clone());
    let (s_orphan, _) = framed_snapshot(1, m_orphan_hp.version(), &m_orphan_hp.encode().unwrap());
    let orphan_header = image::Header::read(&mut s_orphan.as_slice()).unwrap();
    let err = orphan_header
        .read_machine(&mut &s_orphan[image::HEADER_LEN..])
        .unwrap_err();
    assert!(matches!(
        err,
        Error::Snapshot(e)
            if e.kind() == io::ErrorKind::InvalidData
                && e.to_string()
                    .contains("hotplug snapshot does not match virtio-mem device presence")
    ));

    // v2 with trailing hotplug bytes in memory is rejected before host_vm creation.
    let (s_v2, m_v2) = snapshot(1, &machine(1).encode().unwrap());
    let mut m_trailing = m_v2.clone();
    m_trailing.extend_from_slice(&[0u8; 64]);
    let err = from_readers::<MockVm, _>(&mut s_v2.as_slice(), &mut m_trailing.as_slice(), |_| {
        Ok(|| Ok(MockVm::new()))
    })
    .unwrap_err();
    assert!(matches!(err, Error::Snapshot(e) if e.kind() == io::ErrorKind::InvalidData));

    // Full grants retain the V2 and V3 bytes, including the V3 option tag.
    let mut m = machine(2);
    let v2 = m.encode().unwrap();
    assert_eq!(m.version(), image::VERSION_V2);
    assert_eq!(
        v2,
        postcard::to_allocvec(&(&m.vcpus, &m.platform, &m.devices)).unwrap()
    );
    assert_eq!(
        MachineState::decode(&v2, 2, m.version()).unwrap().granted,
        2
    );
    m.devices.push(dummy_mem_dev);
    m.hotplug = Some(valid_hp);
    let v3 = m.encode().unwrap();
    assert_eq!(m.version(), image::VERSION_V3);
    assert_eq!(v3, v3_bytes(&m));
    assert_eq!(
        MachineState::decode(&v3, 2, m.version()).unwrap().granted,
        2
    );
    let err = MachineState::decode(&v3, 2, 5).unwrap_err();
    assert!(matches!(err, Error::Snapshot(e) if e.kind() == io::ErrorKind::InvalidData));

    m.granted = 1;
    let v4 = m.encode().unwrap();
    assert_eq!(m.version(), image::VERSION_V4);
    let restored = MachineState::decode(&v4, 2, m.version()).unwrap();
    assert_eq!(restored.granted, 1);
    assert_eq!(restored.hotplug.unwrap().slot_bitmaps, [1]);
    m.hotplug = None;
    let (invalid, _) = framed_snapshot(2, m.version(), &m.encode().unwrap());
    assert!(
        reject_before_host_prepare(invalid.as_slice())
            .to_string()
            .contains("virtio-mem device presence")
    );
}

#[test]
fn from_file_with_len_maps_boot_prefix_private_and_enforces_exact_length() {
    use vm_memory::{GuestMemoryBackend as _, GuestMemoryRegion as _};

    let dir = tempfile::tempdir().unwrap();
    let tail_len = 2 * MIB;
    let total_len = (PAGE + tail_len) as u64;
    let path = dir.path().join("memory_v3");
    let mut content = vec![0u8; total_len as usize];
    content[0] = 0x3c;
    content[PAGE - 1] = 0xc3;
    content[PAGE] = 0x77;
    fs::write(&path, &content).unwrap();

    // Expected length smaller than boot RAM is rejected even when the file matches expected_len.
    let short_path = dir.path().join("memory_short");
    fs::write(&short_path, &content[..PAGE - 1]).unwrap();
    let file = fs::File::open(&short_path).unwrap();
    assert!(matches!(
        GuestRam::from_file_with_len(&[(GuestAddress(0), PAGE)], file, (PAGE - 1) as u64),
        Err(Error::AllocateMemory { source, .. })
            if source.kind() == io::ErrorKind::InvalidData
                && source.to_string().contains("is smaller than RAM size")
    ));

    // Mismatched expected length (shorter or longer than the file) is rejected.
    for expected in [total_len - 1, total_len + 1] {
        let file = fs::File::open(&path).unwrap();
        assert!(matches!(
            GuestRam::from_file_with_len(&[(GuestAddress(0), PAGE)], file, expected),
            Err(Error::AllocateMemory { source, .. })
                if source.kind() == io::ErrorKind::InvalidData
                    && source.to_string().contains("does not match expected size")
        ));
    }

    // Exact expected length maps only the boot prefix [0..PAGE) with MAP_PRIVATE.
    let file = fs::File::open(&path).unwrap();
    let ram = GuestRam::from_file_with_len_in_mode(
        &[(GuestAddress(0), PAGE)],
        file,
        total_len,
        RestoreBackingMode::FilePrivate,
    )
    .unwrap();
    let regions: Vec<_> = ram.boot_memory().iter().collect();
    assert_eq!(regions.len(), 1);
    let region = regions[0];
    assert_eq!(region.len(), PAGE as u64);
    assert!(region.file_offset().is_some());
    assert_ne!(region.flags() & libc::MAP_PRIVATE, 0);
    assert_eq!(region.flags() & libc::MAP_ANONYMOUS, 0);
    assert_eq!(region.flags() & libc::MAP_SHARED, 0);
    assert_eq!(
        ram.boot_memory().read_obj::<u8>(GuestAddress(0)).unwrap(),
        0x3c
    );
    assert_eq!(
        ram.boot_memory()
            .read_obj::<u8>(GuestAddress((PAGE - 1) as u64))
            .unwrap(),
        0xc3
    );

    // AnonThp mode copies only the boot prefix [0..PAGE) into private anonymous RAM.
    let file = fs::File::open(&path).unwrap();
    let anon_ram = GuestRam::from_file_with_len_in_mode(
        &[(GuestAddress(0), PAGE)],
        file,
        total_len,
        RestoreBackingMode::AnonThp,
    )
    .unwrap();
    let anon_regions: Vec<_> = anon_ram.boot_memory().iter().collect();
    assert_eq!(anon_regions.len(), 1);
    let anon_region = anon_regions[0];
    assert_eq!(anon_region.len(), PAGE as u64);
    assert!(anon_region.file_offset().is_none());
    assert_ne!(anon_region.flags() & libc::MAP_PRIVATE, 0);
    assert_ne!(anon_region.flags() & libc::MAP_ANONYMOUS, 0);
    assert_eq!(anon_region.flags() & libc::MAP_SHARED, 0);
    assert_eq!(
        anon_ram
            .boot_memory()
            .read_obj::<u8>(GuestAddress(0))
            .unwrap(),
        0x3c
    );
    assert_eq!(
        anon_ram
            .boot_memory()
            .read_obj::<u8>(GuestAddress((PAGE - 1) as u64))
            .unwrap(),
        0xc3
    );
}

fn make_nested_state(format: u16, len: usize, guest_mode: bool) -> X86NestedState {
    let mut bytes = vec![0u8; len];
    let flags = if guest_mode {
        NESTED_STATE_FLAG_GUEST_MODE
    } else {
        0
    };
    bytes[0..2].copy_from_slice(&flags.to_le_bytes());
    bytes[2..4].copy_from_slice(&format.to_le_bytes());
    bytes[4..8].copy_from_slice(&(len as u32).to_le_bytes());
    if format == NESTED_STATE_FORMAT_VMX {
        // Non-INVALID_GPA vmxon_pa represents an active L1 VMXON region.
        bytes[8..16].copy_from_slice(&0x1000u64.to_le_bytes());
    }
    X86NestedState::from_bytes(bytes).unwrap()
}

fn nested_cpuid(function: u32, ecx: u32) -> Vec<kvm_cpuid_entry2> {
    vec![kvm_cpuid_entry2 {
        function,
        ecx,
        ..Default::default()
    }]
}

fn nested_machine(
    count: u8,
    granted: u8,
    format: u16,
    len: usize,
    guest_mode: bool,
) -> MachineState {
    let (function, ecx) = if format == NESTED_STATE_FORMAT_SVM {
        (0x8000_0001, 1 << 2)
    } else {
        (1, 1 << 5)
    };
    let mut m = machine(count);
    m.granted = granted;
    for cpu in &mut m.vcpus {
        cpu.state.cpuid = nested_cpuid(function, ecx);
        cpu.state.nested_state = Some(make_nested_state(format, len, guest_mode));
    }
    m
}

#[test]
fn v5_round_trips_vmx_and_svm_with_full_partial_grant_and_hotplug() {
    use crate::{
        bus::{DeviceSnapshot, NamedDeviceSnapshot},
        hotplug::HotplugSnapshot,
    };

    let guest_len = NESTED_STATE_HEADER_BYTES + NESTED_STATE_VMCS_BYTES;
    let cases = [
        (
            1,
            1,
            NESTED_STATE_FORMAT_VMX,
            NESTED_STATE_HEADER_BYTES,
            false,
            false,
        ),
        (2, 2, NESTED_STATE_FORMAT_VMX, guest_len, true, false),
        (
            4,
            2,
            NESTED_STATE_FORMAT_VMX,
            NESTED_STATE_HEADER_BYTES,
            false,
            false,
        ),
        (
            2,
            1,
            NESTED_STATE_FORMAT_SVM,
            NESTED_STATE_HEADER_BYTES,
            false,
            true,
        ),
    ];

    for (count, granted, format, len, guest_mode, with_hotplug) in cases {
        let mut source = nested_machine(count, granted, format, len, guest_mode);
        if with_hotplug {
            source.devices.push(NamedDeviceSnapshot {
                name: "virtio-mem".into(),
                state: DeviceSnapshot {
                    format: 1,
                    version: 1,
                    payload: vec![],
                },
            });
            source.hotplug = Some(HotplugSnapshot {
                base: 1 << 32,
                requested: 0,
                slot_bitmaps: vec![0b1],
            });
        }
        assert_eq!(source.version(), image::VERSION_V5);
        let expected_nesting = if format == NESTED_STATE_FORMAT_SVM {
            Nesting::Svm
        } else {
            Nesting::Vmx
        };
        assert_eq!(source.nesting(), expected_nesting);
        let payload = source.encode().unwrap();
        let (state, _) = framed_snapshot(u32::from(count), image::VERSION_V5, &payload);
        let mut reader = state.as_slice();
        let header = image::Header::read(&mut reader).unwrap();
        assert_eq!(header.version, image::VERSION_V5);
        let restored = header.read_machine(&mut reader).unwrap();
        assert_eq!(restored.granted, granted);
        assert_eq!(restored.nesting(), expected_nesting);
        assert_eq!(restored.hotplug.is_some(), with_hotplug);
        assert_eq!(restored.vcpus.len(), usize::from(count));
        for (idx, record) in restored.vcpus.iter().enumerate() {
            assert_eq!(record.state.regs.rax, idx as u64 + 10);
            let nested = record.state.nested_state.as_ref().unwrap();
            assert_eq!(nested.format(), format);
            assert_eq!(nested.as_bytes().len(), len);
        }
    }
}

#[test]
fn v2_v3_v4_keep_12_field_prefix_and_reject_nested_cpuid() {
    use crate::{
        bus::{DeviceSnapshot, NamedDeviceSnapshot},
        hotplug::HotplugSnapshot,
    };

    let mut m = machine(2);
    let v2 = m.encode().unwrap();
    assert_eq!(m.version(), image::VERSION_V2);
    // 12-field core prefix must match `VcpuRecord` serialization directly.
    let v2_direct = postcard::to_allocvec(&(&m.vcpus, &m.platform, &m.devices)).unwrap();
    assert_eq!(v2, v2_direct);
    let decoded_v2 = MachineState::decode(&v2, 2, image::VERSION_V2).unwrap();
    assert_eq!(decoded_v2.nesting(), Nesting::Disabled);
    assert!(
        decoded_v2
            .vcpus
            .iter()
            .all(|r| r.state.nested_state.is_none())
    );

    m.devices.push(NamedDeviceSnapshot {
        name: "virtio-mem".into(),
        state: DeviceSnapshot {
            format: 1,
            version: 1,
            payload: vec![],
        },
    });
    m.hotplug = Some(HotplugSnapshot {
        base: 1 << 32,
        requested: 0,
        slot_bitmaps: vec![0b1],
    });
    let v3 = m.encode().unwrap();
    assert_eq!(m.version(), image::VERSION_V3);
    assert_eq!(
        v3,
        postcard::to_allocvec(&(&m.vcpus, &m.platform, &m.devices, &m.hotplug)).unwrap()
    );
    assert_eq!(
        MachineState::decode(&v3, 2, image::VERSION_V3)
            .unwrap()
            .nesting(),
        Nesting::Disabled
    );

    m.granted = 1;
    let v4 = m.encode().unwrap();
    assert_eq!(m.version(), image::VERSION_V4);
    assert_eq!(
        v4,
        postcard::to_allocvec(&(&m.vcpus, &m.platform, &m.devices, &m.hotplug, m.granted)).unwrap()
    );
    assert_eq!(
        MachineState::decode(&v4, 2, image::VERSION_V4)
            .unwrap()
            .nesting(),
        Nesting::Disabled
    );

    // V3 (full grant + hotplug) and V4 (partial grant + hotplug) without
    // nested_state reject CPUID advertising VMX or SVM.
    for (version, granted) in [(image::VERSION_V3, 2u8), (image::VERSION_V4, 1u8)] {
        for (function, ecx) in [(1, 1 << 5), (0x8000_0001, 1 << 2)] {
            let mut src = machine(2);
            src.devices = m.devices.clone();
            src.hotplug = m.hotplug.clone();
            src.granted = granted;
            src.vcpus[1].state.cpuid = nested_cpuid(function, ecx);
            assert_eq!(src.version(), version);
            let encoded = src.encode().unwrap();
            let (framed, _) = framed_snapshot(2, version, &encoded);
            let err = reject_before_host_prepare(framed.as_slice());
            assert_eq!(err.kind(), io::ErrorKind::Unsupported);
            assert_eq!(
                err.to_string(),
                "snapshot lacks nested CPU state; cold boot from disk instead"
            );
        }
    }
}

#[test]
fn v5_encode_rejects_mixed_nested_state_presence() {
    let mut mixed = nested_machine(
        2,
        2,
        NESTED_STATE_FORMAT_VMX,
        NESTED_STATE_HEADER_BYTES,
        false,
    );
    mixed.vcpus[1].state.nested_state = None;
    let err = mixed.encode().unwrap_err();
    assert!(matches!(
        err,
        Error::Snapshot(e)
            if e.kind() == io::ErrorKind::InvalidData
                && e.to_string().contains("mixed nested_state")
    ));
}

#[test]
fn v5_decode_rejects_malformed_nested_state_matrix() {
    let reject = |payload: &[u8]| {
        let (state, _) = framed_snapshot(2, image::VERSION_V5, payload);
        let err = reject_before_host_prepare(state.as_slice());
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
        err.to_string()
    };

    let base_vmx = nested_machine(
        2,
        2,
        NESTED_STATE_FORMAT_VMX,
        NESTED_STATE_HEADER_BYTES,
        false,
    );
    let base = (&base_vmx.vcpus, &base_vmx.platform, &base_vmx.devices);
    let vmx_state = make_nested_state(NESTED_STATE_FORMAT_VMX, NESTED_STATE_HEADER_BYTES, false);
    let svm_state = make_nested_state(NESTED_STATE_FORMAT_SVM, NESTED_STATE_HEADER_BYTES, false);

    // Missing nested_states tail after granted.
    let missing_nested = postcard::to_allocvec(&(base, &base_vmx.hotplug, 2u8)).unwrap();
    reject(&missing_nested);

    // Wrong nested_states count (1 != 2) and excessive length prefix (usize::MAX).
    let short_nested =
        postcard::to_allocvec(&(base, &base_vmx.hotplug, 2u8, vec![&vmx_state])).unwrap();
    assert!(reject(&short_nested).contains("nested state count"));

    let mut huge_len = postcard::to_allocvec(&(base, &base_vmx.hotplug, 2u8)).unwrap();
    huge_len.extend_from_slice(&postcard::to_allocvec(&usize::MAX).unwrap());
    assert!(reject(&huge_len).contains("nested state count"));

    // Trailing bytes after nested_states.
    let mut trailing = base_vmx.encode().unwrap();
    trailing.push(0);
    assert!(reject(&trailing).contains("trailing bytes"));

    // Invalid grant (0 and > count).
    for bad_grant in [0u8, 3u8] {
        let bad = postcard::to_allocvec(&(
            base,
            &base_vmx.hotplug,
            bad_grant,
            vec![&vmx_state, &vmx_state],
        ))
        .unwrap();
        assert!(reject(&bad).contains("vCPU grant"));
    }

    // Non-nested CPUID carrying nested_state.
    let mut non_nested = machine(2);
    for cpu in &mut non_nested.vcpus {
        cpu.state.nested_state = Some(vmx_state.clone());
    }
    assert!(reject(&non_nested.encode().unwrap()).contains("without VMX/SVM CPUID"));

    // CPUID advertising both VMX and SVM.
    let mut both = base_vmx.clone_without_panic();
    both.vcpus[0].state.cpuid.push(kvm_cpuid_entry2 {
        function: 0x8000_0001,
        ecx: 1 << 2,
        ..Default::default()
    });
    assert!(reject(&both.encode().unwrap()).contains("both VMX and SVM"));

    // Format mismatch: VMX CPUID with SVM nested_state, and SVM CPUID with VMX nested_state.
    let mut vmx_with_svm = nested_machine(
        2,
        2,
        NESTED_STATE_FORMAT_VMX,
        NESTED_STATE_HEADER_BYTES,
        false,
    );
    for cpu in &mut vmx_with_svm.vcpus {
        cpu.state.nested_state = Some(svm_state.clone());
    }
    assert!(reject(&vmx_with_svm.encode().unwrap()).contains("does not match VMX CPUID"));

    let mut svm_with_vmx = nested_machine(
        2,
        2,
        NESTED_STATE_FORMAT_SVM,
        NESTED_STATE_HEADER_BYTES,
        false,
    );
    for cpu in &mut svm_with_vmx.vcpus {
        cpu.state.nested_state = Some(vmx_state.clone());
    }
    assert!(reject(&svm_with_vmx.encode().unwrap()).contains("does not match SVM CPUID"));

    // Cross-vCPU nesting mismatch (vCPU 0 VMX, vCPU 1 SVM).
    let mut mismatch = nested_machine(
        2,
        2,
        NESTED_STATE_FORMAT_VMX,
        NESTED_STATE_HEADER_BYTES,
        false,
    );
    mismatch.vcpus[1].state.cpuid = nested_cpuid(0x8000_0001, 1 << 2);
    mismatch.vcpus[1].state.nested_state = Some(svm_state);
    assert!(reject(&mismatch.encode().unwrap()).contains("modes do not match"));
}

fn shstk_cpuid() -> Vec<kvm_cpuid_entry2> {
    vec![kvm_cpuid_entry2 {
        function: 7,
        index: 0,
        ecx: 1 << 7,
        ..Default::default()
    }]
}

#[test]
fn v6_round_trips_ssp_with_full_partial_grant_nested_state_and_hotplug() {
    use crate::{
        bus::{DeviceSnapshot, NamedDeviceSnapshot},
        hotplug::HotplugSnapshot,
    };

    let guest_len = NESTED_STATE_HEADER_BYTES + NESTED_STATE_VMCS_BYTES;
    let cases = [
        (1, 1, true, None, false),
        (2, 1, true, None, true),
        (
            2,
            2,
            true,
            Some((NESTED_STATE_FORMAT_VMX, guest_len)),
            false,
        ),
    ];

    for (count, granted, with_ssp, nested, with_hotplug) in cases {
        let mut source = if let Some((format, len)) = nested {
            nested_machine(count, granted, format, len, true)
        } else {
            let mut m = machine(count);
            m.granted = granted;
            m
        };
        if with_ssp {
            for (idx, cpu) in source.vcpus.iter_mut().enumerate() {
                cpu.state.cpuid.extend(shstk_cpuid());
                cpu.state.ssp = Some(0x0000_7fff_ffff_0000 + idx as u64 * 0x1000);
            }
        }
        if with_hotplug {
            source.devices.push(NamedDeviceSnapshot {
                name: "virtio-mem".into(),
                state: DeviceSnapshot {
                    format: 1,
                    version: 1,
                    payload: vec![],
                },
            });
            source.hotplug = Some(HotplugSnapshot {
                base: 1 << 32,
                requested: 0,
                slot_bitmaps: vec![0b1],
            });
        }
        assert_eq!(source.version(), image::VERSION_V6);
        let payload = source.encode().unwrap();
        let (state, _) = framed_snapshot(u32::from(count), image::VERSION_V6, &payload);
        let mut reader = state.as_slice();
        let header = image::Header::read(&mut reader).unwrap();
        assert_eq!(header.version, image::VERSION_V6);
        let restored = header.read_machine(&mut reader).unwrap();
        assert_eq!(restored.granted, granted);
        assert_eq!(restored.hotplug, source.hotplug);
        assert_eq!(restored.vcpus.len(), usize::from(count));
        for (idx, (record, source_record)) in restored.vcpus.iter().zip(&source.vcpus).enumerate() {
            assert_eq!(record.state.regs.rax, idx as u64 + 10);
            if with_ssp {
                assert_eq!(
                    record.state.ssp,
                    Some(0x0000_7fff_ffff_0000 + idx as u64 * 0x1000)
                );
            } else {
                assert_eq!(record.state.ssp, None);
            }
            assert_eq!(record.state.nested_state, source_record.state.nested_state);
        }
    }

    // Any SSP selects V6; individual absent SSP entries stay absent.
    let mut mixed = machine(2);
    mixed.vcpus[1].state.cpuid = shstk_cpuid();
    mixed.vcpus[1].state.ssp = Some(0x1234_5678);
    assert_eq!(mixed.version(), image::VERSION_V6);
    let restored = MachineState::decode(&mixed.encode().unwrap(), 2, image::VERSION_V6).unwrap();
    assert_eq!(restored.vcpus[0].state.ssp, None);
    assert_eq!(restored.vcpus[1].state.ssp, Some(0x1234_5678));

    // Nested state without SSP stays V5; earlier versions decode SSP as absent.
    let nested_only = nested_machine(
        2,
        2,
        NESTED_STATE_FORMAT_VMX,
        NESTED_STATE_HEADER_BYTES,
        false,
    );
    assert_eq!(nested_only.version(), image::VERSION_V5);
    let nested_bytes = nested_only.encode().unwrap();
    let decoded = MachineState::decode(&nested_bytes, 2, image::VERSION_V5).unwrap();
    assert!(
        decoded
            .vcpus
            .iter()
            .all(|record| record.state.ssp.is_none())
    );
}

#[test]
fn v6_decode_rejects_malformed_ssp_vectors() {
    let reject = |payload: &[u8]| {
        let (state, _) = framed_snapshot(2, image::VERSION_V6, payload);
        let err = reject_before_host_prepare(state.as_slice());
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
        err.to_string()
    };

    let mut source = machine(2);
    for cpu in &mut source.vcpus {
        cpu.state.cpuid = shstk_cpuid();
        cpu.state.ssp = Some(0x1000);
    }
    let base = (&source.vcpus, &source.platform, &source.devices);
    let nested: Vec<&X86NestedState> = vec![];
    let ssps = vec![Some(0x1000u64), Some(0x2000u64)];

    // Valid control payload decodes.
    let valid =
        postcard::to_allocvec(&(base, &source.hotplug, source.granted, &nested, &ssps)).unwrap();
    assert_eq!(
        MachineState::decode(&valid, 2, image::VERSION_V6)
            .unwrap()
            .vcpus[1]
            .state
            .ssp,
        Some(0x2000)
    );

    // Wrong SSP count (1 != 2).
    let short_ssps = vec![Some(0x1000u64)];
    let short =
        postcard::to_allocvec(&(base, &source.hotplug, source.granted, &nested, &short_ssps))
            .unwrap();
    assert!(reject(&short).contains("SSP count"));

    // Excessive SSP length prefix must be rejected before allocation.
    let mut huge =
        postcard::to_allocvec(&(base, &source.hotplug, source.granted, &nested)).unwrap();
    huge.extend_from_slice(&postcard::to_allocvec(&usize::MAX).unwrap());
    assert!(reject(&huge).contains("SSP count"));

    // Trailing bytes after the SSP vector.
    let mut trailing = valid.clone();
    trailing.push(0);
    assert!(reject(&trailing).contains("trailing bytes"));

    // Nested-state vector with partial presence is invalid even in V6.
    let mut nested_source = nested_machine(
        2,
        2,
        NESTED_STATE_FORMAT_VMX,
        NESTED_STATE_HEADER_BYTES,
        false,
    );
    for cpu in &mut nested_source.vcpus {
        cpu.state.cpuid.extend(shstk_cpuid());
        cpu.state.ssp = Some(0x1000);
    }
    let nested_base = (
        &nested_source.vcpus,
        &nested_source.platform,
        &nested_source.devices,
    );
    let nested_states = vec![nested_source.vcpus[0].state.nested_state.as_ref().unwrap()];
    let malformed_nested = postcard::to_allocvec(&(
        nested_base,
        &nested_source.hotplug,
        nested_source.granted,
        &nested_states,
        &ssps,
    ))
    .unwrap();
    assert!(reject(&malformed_nested).contains("nested state count"));

    // A V5 payload (no SSP vector) is rejected when decoded as V6.
    let v5_source = nested_machine(
        2,
        2,
        NESTED_STATE_FORMAT_VMX,
        NESTED_STATE_HEADER_BYTES,
        false,
    );
    let v5_payload = v5_source.encode().unwrap();
    let (v6_state, _) = framed_snapshot(2, image::VERSION_V6, &v5_payload);
    let error = reject_before_host_prepare(v6_state.as_slice());
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
}

trait CloneMachine {
    fn clone_without_panic(&self) -> MachineState;
}

impl CloneMachine for MachineState {
    fn clone_without_panic(&self) -> MachineState {
        let bytes = self.encode().unwrap();
        MachineState::decode(&bytes, self.vcpus.len() as u32, self.version()).unwrap()
    }
}
