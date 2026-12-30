// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::HashMap,
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    path::Path,
};

use boxlite_hypervisor::{KvmVm, NESTED_STATE_HEADER_BYTES, X86CpuidEntry, X86Vm};
use vm_memory::GuestAddress;

use super::{
    image::{Header, expect_eof},
    state::VcpuRecord,
};
use crate::{
    Error, OpenedDisk, RestoreConfig, Result, Vm,
    cpu_features::{X86MemoryCaps, check_nested_virtualization, check_snapshot_cpu_compat},
    devices::{
        Filesystem, add_hotplug_device, add_restorable_devices, add_slot_device,
        console::{ConsoleWorker, DEFAULT_QUEUE_BYTES},
        virtio_console,
    },
    hotplug::{HotplugSnapshot, HotplugWindow, RestoredHotplug},
    lifecycle::Nesting,
    memory::{GuestRam, RestoreBackingMode, X86_LAYOUT},
};

fn open_snapshot(state_path: &Path, memory_path: &Path) -> Result<(Header, File, File, u64)> {
    let mut state = File::open(state_path).map_err(Error::Snapshot)?;
    let memory = File::open(memory_path).map_err(Error::Snapshot)?;
    let header = Header::read(&mut state)?;
    let meta = memory.metadata().map_err(Error::Snapshot)?;
    if !meta.is_file() {
        return Err(Error::Snapshot(io::Error::new(
            io::ErrorKind::InvalidInput,
            "snapshot memory path must be a regular file",
        )));
    }
    Ok((header, state, memory, meta.len()))
}

pub(crate) fn from_paths(
    state_path: &Path,
    memory_path: &Path,
    config: RestoreConfig,
    console: Box<dyn Write + Send>,
) -> Result<Vm<KvmVm>> {
    from_paths_with_opened_disks(state_path, memory_path, config, console, HashMap::new())
}

pub(crate) fn from_paths_with_opened_disks(
    state_path: &Path,
    memory_path: &Path,
    config: RestoreConfig,
    console: Box<dyn Write + Send>,
    opened_disks: HashMap<String, OpenedDisk>,
) -> Result<Vm<KvmVm>> {
    from_paths_with_devices(
        state_path,
        memory_path,
        prepare_kvm,
        Some((&config, console, opened_disks)),
    )
}

#[cfg(test)]
pub(crate) fn from_paths_device_less(state_path: &Path, memory_path: &Path) -> Result<Vm<KvmVm>> {
    from_paths_with_devices(state_path, memory_path, prepare_kvm, None)
}

#[cfg(test)]
pub(crate) fn from_paths_device_less_in_mode(
    state_path: &Path,
    memory_path: &Path,
    backing_mode: RestoreBackingMode,
) -> Result<Vm<KvmVm>> {
    from_paths_with_devices_in_mode(
        state_path,
        memory_path,
        prepare_kvm,
        None,
        Some(backing_mode),
    )
}

#[cfg(test)]
pub(super) fn from_paths_with_mode<H, C>(
    state_path: &Path,
    memory_path: &Path,
    backing_mode: RestoreBackingMode,
    prepare: impl FnOnce(&[(GuestAddress, usize)]) -> Result<C>,
) -> Result<Vm<H>>
where
    H: X86Vm + 'static,
    C: FnOnce() -> boxlite_hypervisor::Result<H>,
{
    from_paths_with_devices_in_mode(
        state_path,
        memory_path,
        |ranges, _, _, _| prepare(ranges),
        None,
        Some(backing_mode),
    )
}

type RestoreDevices<'a> = (
    &'a RestoreConfig,
    Box<dyn Write + Send>,
    HashMap<String, OpenedDisk>,
);

fn from_paths_with_devices<H, C>(
    state_path: &Path,
    memory_path: &Path,
    prepare: impl FnOnce(
        &[(GuestAddress, usize)],
        Option<&HotplugSnapshot>,
        &[VcpuRecord],
        Nesting,
    ) -> Result<C>,
    devices: Option<RestoreDevices<'_>>,
) -> Result<Vm<H>>
where
    H: X86Vm + 'static,
    C: FnOnce() -> boxlite_hypervisor::Result<H>,
{
    from_paths_with_devices_in_mode(state_path, memory_path, prepare, devices, None)
}

fn from_paths_with_devices_in_mode<H, C>(
    state_path: &Path,
    memory_path: &Path,
    prepare: impl FnOnce(
        &[(GuestAddress, usize)],
        Option<&HotplugSnapshot>,
        &[VcpuRecord],
        Nesting,
    ) -> Result<C>,
    devices: Option<RestoreDevices<'_>>,
    backing_mode: Option<RestoreBackingMode>,
) -> Result<Vm<H>>
where
    H: X86Vm + 'static,
    C: FnOnce() -> boxlite_hypervisor::Result<H>,
{
    let (header, mut state, memory, memory_len) = open_snapshot(state_path, memory_path)?;
    from_header_with_devices(
        header,
        &mut state,
        Some(memory_len),
        move |ranges, ram_len, expected_file_len, hotplug| {
            let mut hotplug_file = hotplug
                .as_ref()
                .map(|_| memory.try_clone())
                .transpose()
                .map_err(Error::Snapshot)?;
            let ram = match backing_mode {
                #[cfg(test)]
                Some(mode) => {
                    GuestRam::from_file_with_len_in_mode(ranges, memory, expected_file_len, mode)?
                }
                #[cfg(not(test))]
                Some(_) => unreachable!("production restore never overrides backing mode"),
                None => GuestRam::from_file_with_len(ranges, memory, expected_file_len)?,
            };
            let restored_hotplug = match (hotplug, hotplug_file.as_mut()) {
                (Some(hp), Some(file)) => {
                    file.seek(SeekFrom::Start(ram_len))
                        .map_err(Error::Snapshot)?;
                    let restored =
                        RestoredHotplug::read_image(hp, file).map_err(Error::Snapshot)?;
                    expect_eof(file, "trailing bytes in snapshot memory file")?;
                    Some(restored)
                }
                (None, None) => None,
                _ => unreachable!("hotplug file cloned iff hotplug is present"),
            };
            Ok((ram, restored_hotplug))
        },
        prepare,
        devices,
    )
}

pub(super) struct HostRestoreCaps<'a> {
    pub(super) supported_cpuid: &'a [X86CpuidEntry],
    pub(super) nested_state_size: io::Result<usize>,
    pub(super) available_slots: usize,
}

fn prepare_kvm(
    ranges: &[(GuestAddress, usize)],
    hotplug: Option<&HotplugSnapshot>,
    vcpus: &[VcpuRecord],
    nesting: Nesting,
) -> Result<impl FnOnce() -> boxlite_hypervisor::Result<KvmVm> + use<>> {
    let prepared = KvmVm::prepare()?;
    let available_slots = prepared.memory_slots_after(ranges.iter().map(|&(_, size)| size));
    validate_kvm_restore_caps(
        ranges,
        hotplug,
        vcpus,
        nesting,
        HostRestoreCaps {
            supported_cpuid: prepared.supported_cpuid(),
            nested_state_size: prepared.nested_state_size(),
            available_slots,
        },
    )?;
    Ok(move || KvmVm::from_prepared(prepared))
}

fn as_unsupported(error: io::Error) -> Error {
    if error.kind() == io::ErrorKind::Unsupported {
        Error::Snapshot(error)
    } else {
        Error::Snapshot(io::Error::new(io::ErrorKind::Unsupported, error))
    }
}

pub(super) fn validate_kvm_restore_caps(
    ranges: &[(GuestAddress, usize)],
    hotplug: Option<&HotplugSnapshot>,
    vcpus: &[VcpuRecord],
    nesting: Nesting,
    host: HostRestoreCaps<'_>,
) -> Result<()> {
    validate_kvm_restore_caps_with(
        ranges,
        hotplug,
        vcpus,
        nesting,
        host,
        check_nested_virtualization,
    )
}

pub(super) fn validate_kvm_restore_caps_with(
    ranges: &[(GuestAddress, usize)],
    hotplug: Option<&HotplugSnapshot>,
    vcpus: &[VcpuRecord],
    nesting: Nesting,
    host: HostRestoreCaps<'_>,
    check_host_nested: impl FnOnce(&[X86CpuidEntry]) -> io::Result<Nesting>,
) -> Result<()> {
    let caps =
        X86MemoryCaps::from_cpuid(host.supported_cpuid).map_err(Error::HostMemoryCapability)?;
    check_gpa_limit(ranges, caps.physical_end)?;
    check_snapshot_cpu_compat(vcpus, host.supported_cpuid).map_err(Error::Snapshot)?;
    if nesting != Nesting::Disabled {
        let host_nested_max = host.nested_state_size.map_err(as_unsupported)?;
        let max_snapshot_nested = vcpus
            .iter()
            .filter_map(|v| v.state.nested_state.as_ref().map(|ns| ns.as_bytes().len()))
            .max()
            .unwrap_or(0);
        let required = NESTED_STATE_HEADER_BYTES.max(max_snapshot_nested);
        if host_nested_max < required {
            return Err(Error::Snapshot(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "host KVM nested state size {host_nested_max} is insufficient for snapshot (need >= {required})"
                ),
            )));
        }
        let host_nesting = check_host_nested(host.supported_cpuid).map_err(as_unsupported)?;
        if host_nesting != nesting {
            return Err(Error::Snapshot(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "host nested virtualization mode {host_nesting:?} does not match snapshot {nesting:?}"
                ),
            )));
        }
    }
    if let Some(snapshot) = hotplug {
        HotplugWindow::validate_restored(snapshot, ranges, caps.physical_end, host.available_slots)
            .map_err(Error::Snapshot)?;
    }
    Ok(())
}

pub(super) fn check_gpa_limit(ranges: &[(GuestAddress, usize)], physical_end: u64) -> Result<()> {
    // X86_LAYOUT returns ordered ranges with checked end addresses.
    let &(start, size) = ranges.last().expect("validated nonempty RAM");
    let end = start.0 + size as u64;
    if end > physical_end {
        return Err(Error::Snapshot(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "snapshot RAM ends at GPA {end:#x}, beyond KVM exclusive limit {physical_end:#x}"
            ),
        )));
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn from_readers<H, C>(
    state_reader: &mut impl Read,
    memory_reader: &mut impl Read,
    prepare: impl FnOnce(&[(GuestAddress, usize)]) -> Result<C>,
) -> Result<Vm<H>>
where
    H: X86Vm + 'static,
    C: FnOnce() -> boxlite_hypervisor::Result<H>,
{
    let header = Header::read(state_reader)?;
    from_header_with_devices(
        header,
        state_reader,
        None,
        |ranges, _, _, hotplug| read_ram_and_hotplug(ranges, hotplug, memory_reader),
        |ranges, _, _, _| prepare(ranges),
        None,
    )
}

#[cfg(test)]
pub(super) fn from_readers_with_devices<H, C>(
    state_reader: &mut impl Read,
    memory_reader: &mut impl Read,
    memory_len: Option<u64>,
    config: &RestoreConfig,
    console: Box<dyn Write + Send>,
    prepare: impl FnOnce(&[(GuestAddress, usize)], Option<&HotplugSnapshot>) -> Result<C>,
) -> Result<Vm<H>>
where
    H: X86Vm + 'static,
    C: FnOnce() -> boxlite_hypervisor::Result<H>,
{
    from_readers_with_opened_disks(
        state_reader,
        memory_reader,
        memory_len,
        config,
        console,
        HashMap::new(),
        prepare,
    )
}

#[cfg(test)]
pub(super) fn from_readers_with_opened_disks<H, C>(
    state_reader: &mut impl Read,
    memory_reader: &mut impl Read,
    memory_len: Option<u64>,
    config: &RestoreConfig,
    console: Box<dyn Write + Send>,
    opened_disks: HashMap<String, OpenedDisk>,
    prepare: impl FnOnce(&[(GuestAddress, usize)], Option<&HotplugSnapshot>) -> Result<C>,
) -> Result<Vm<H>>
where
    H: X86Vm + 'static,
    C: FnOnce() -> boxlite_hypervisor::Result<H>,
{
    let header = Header::read(state_reader)?;
    from_header_with_devices(
        header,
        state_reader,
        memory_len,
        |ranges, _, _, hotplug| read_ram_and_hotplug(ranges, hotplug, memory_reader),
        |ranges, hotplug, _, _| prepare(ranges, hotplug),
        Some((config, console, opened_disks)),
    )
}

#[cfg(test)]
fn read_ram_and_hotplug(
    ranges: &[(GuestAddress, usize)],
    hotplug: Option<HotplugSnapshot>,
    memory_reader: &mut impl Read,
) -> Result<(GuestRam, Option<RestoredHotplug>)> {
    let ram = GuestRam::new(ranges)?;
    ram.read_image(memory_reader)?;
    let restored_hotplug = hotplug
        .map(|hp| RestoredHotplug::read_image(hp, memory_reader))
        .transpose()
        .map_err(Error::Snapshot)?;
    expect_eof(memory_reader, "trailing bytes in snapshot memory file")?;
    Ok((ram, restored_hotplug))
}

pub(super) fn from_header_with_devices<H, C>(
    header: Header,
    state_reader: &mut impl Read,
    memory_file_len: Option<u64>,
    load_ram: impl FnOnce(
        &[(GuestAddress, usize)],
        u64,
        u64,
        Option<HotplugSnapshot>,
    ) -> Result<(GuestRam, Option<RestoredHotplug>)>,
    prepare: impl FnOnce(
        &[(GuestAddress, usize)],
        Option<&HotplugSnapshot>,
        &[VcpuRecord],
        Nesting,
    ) -> Result<C>,
    devices: Option<RestoreDevices<'_>>,
) -> Result<Vm<H>>
where
    H: X86Vm + 'static,
    C: FnOnce() -> boxlite_hypervisor::Result<H>,
{
    let ranges = X86_LAYOUT
        .ranges(header.ram_len)
        .map_err(|error| Error::Snapshot(io::Error::new(io::ErrorKind::InvalidData, error)))?;
    let mut machine = header.read_machine(state_reader)?;
    if devices.is_none() && machine.hotplug.is_some() {
        return Err(Error::Snapshot(io::Error::new(
            io::ErrorKind::InvalidData,
            "device-less restore does not support hotplug snapshots",
        )));
    }
    let hotplug_bytes = machine
        .hotplug
        .as_ref()
        .map_or(0, HotplugSnapshot::plugged_bytes);
    let expected_memory_len = header.ram_len.checked_add(hotplug_bytes).ok_or_else(|| {
        Error::Snapshot(io::Error::new(
            io::ErrorKind::InvalidData,
            "snapshot RAM length overflow",
        ))
    })?;
    if let Some(len) = memory_file_len
        && len != expected_memory_len
    {
        return Err(Error::Snapshot(io::Error::new(
            io::ErrorKind::InvalidData,
            "snapshot memory file length does not match the header",
        )));
    }
    let nesting = machine.nesting();
    if let Some((config, _, _)) = &devices {
        config.validate()?;
        if nesting != Nesting::Disabled && !config.nested_virtualization {
            return Err(Error::Snapshot(io::Error::new(
                io::ErrorKind::Unsupported,
                "nested virtualization snapshot requires RestoreConfig::nested_virtualization",
            )));
        }
        if nesting == Nesting::Disabled && config.nested_virtualization {
            return Err(Error::Snapshot(io::Error::new(
                io::ErrorKind::InvalidInput,
                "RestoreConfig::nested_virtualization is enabled for a non-nested snapshot",
            )));
        }
    }
    let create = prepare(&ranges, machine.hotplug.as_ref(), &machine.vcpus, nesting)?;
    let (ram, restored_hotplug) = load_ram(
        &ranges,
        header.ram_len,
        expected_memory_len,
        machine.hotplug.take(),
    )?;
    if let Some((config, console, mut opened_disks)) = devices {
        let (writer, worker) =
            ConsoleWorker::spawn(console, DEFAULT_QUEUE_BYTES).map_err(Error::SpawnConsole)?;
        // The chipset matches device snapshots by name, so the saved device list
        // decides which optional devices the restored chipset gets.
        let snapshot_has_console = machine
            .devices
            .iter()
            .any(|device| device.name == virtio_console::NAME);
        Vm::with_restored_ram_with_devices(
            ram,
            machine,
            restored_hotplug,
            create,
            Some(worker),
            |chipset, mut ctx, host_vm, hotplug_window| {
                let (mut slots, mut used) = add_restorable_devices(
                    chipset,
                    &mut ctx,
                    &config.disks,
                    config.filesystem.as_ref().map(|fs| Filesystem::Restored {
                        config: fs,
                        rebind_root: config.rebind_fs_roots,
                    }),
                    writer.clone(),
                    config.vsock.as_ref(),
                    config.network.as_ref(),
                    &mut opened_disks,
                )?;
                if let Some((block_id, _)) = opened_disks.drain().next() {
                    return Err(Error::Snapshot(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("unexpected pre-opened disk {block_id:?}"),
                    )));
                }
                if snapshot_has_console {
                    add_slot_device(&mut slots, &mut used, |slot| {
                        virtio_console::add(chipset, &ctx, slot, writer)
                    })?;
                }
                let virtio_mem = hotplug_window
                    .map(|window| {
                        add_hotplug_device(
                            chipset, &mut ctx, &mut slots, &mut used, host_vm, window,
                        )
                    })
                    .transpose()?;
                Ok(virtio_mem)
            },
        )
    } else {
        Vm::with_restored_ram(ram, machine, create)
    }
}
