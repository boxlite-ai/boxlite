// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

use std::{
    fs::File,
    io::{self, Read, Write},
    path::Path,
};

use boxlite_hypervisor::{KvmVm, X86Vm};
use vm_memory::GuestAddress;

use super::image::{Header, expect_eof};
use crate::{
    Error, RestoreConfig, Result, Vm,
    cpu_features::X86MemoryCaps,
    devices::{
        add_restorable_devices,
        console::{ConsoleWorker, DEFAULT_QUEUE_BYTES},
    },
    hotplug::{HotplugSnapshot, HotplugWindow, RestoredHotplug},
    memory::{GuestRam, X86_LAYOUT},
};

fn open_snapshot(
    state_path: &Path,
    memory_path: &Path,
) -> Result<(Header, File, File, Option<u64>)> {
    let mut state = File::open(state_path).map_err(Error::Snapshot)?;
    let memory = File::open(memory_path).map_err(Error::Snapshot)?;
    let header = Header::read(&mut state)?;
    let meta = memory.metadata().map_err(Error::Snapshot)?;
    Ok((header, state, memory, meta.is_file().then_some(meta.len())))
}

pub(crate) fn from_paths(
    state_path: &Path,
    memory_path: &Path,
    config: RestoreConfig,
    console: Box<dyn Write + Send>,
) -> Result<Vm<KvmVm>> {
    let (header, mut state, mut memory, memory_len) = open_snapshot(state_path, memory_path)?;
    from_header_with_devices(
        header,
        &mut state,
        &mut memory,
        memory_len,
        prepare_kvm,
        Some((&config, console)),
    )
}

#[cfg(test)]
pub(crate) fn from_paths_device_less(state_path: &Path, memory_path: &Path) -> Result<Vm<KvmVm>> {
    let (header, mut state, mut memory, memory_len) = open_snapshot(state_path, memory_path)?;
    from_header_with_devices(
        header,
        &mut state,
        &mut memory,
        memory_len,
        prepare_kvm,
        None,
    )
}

fn prepare_kvm(
    ranges: &[(GuestAddress, usize)],
    hotplug: Option<&HotplugSnapshot>,
) -> Result<impl FnOnce() -> boxlite_hypervisor::Result<KvmVm> + use<>> {
    let prepared = KvmVm::prepare()?;
    let caps = X86MemoryCaps::from_cpuid(prepared.supported_cpuid())
        .map_err(Error::HostMemoryCapability)?;
    check_gpa_limit(ranges, caps.physical_end)?;
    if let Some(snapshot) = hotplug {
        let available_slots = prepared.memory_slots_after(ranges.iter().map(|&(_, size)| size));
        HotplugWindow::validate_restored(snapshot, ranges, caps.physical_end, available_slots)
            .map_err(Error::Snapshot)?;
    }
    Ok(move || KvmVm::from_prepared(prepared))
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
        memory_reader,
        None,
        |ranges, _| prepare(ranges),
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
    let header = Header::read(state_reader)?;
    from_header_with_devices(
        header,
        state_reader,
        memory_reader,
        memory_len,
        prepare,
        Some((config, console)),
    )
}

fn from_header_with_devices<H, C>(
    header: Header,
    state_reader: &mut impl Read,
    memory_reader: &mut impl Read,
    memory_file_len: Option<u64>,
    prepare: impl FnOnce(&[(GuestAddress, usize)], Option<&HotplugSnapshot>) -> Result<C>,
    devices: Option<(&RestoreConfig, Box<dyn Write + Send>)>,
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
    if let Some((config, _)) = &devices {
        config.validate()?;
    }
    let create = prepare(&ranges, machine.hotplug.as_ref())?;
    let ram = GuestRam::new(&ranges)?;
    ram.read_image(memory_reader)?;
    let restored_hotplug = machine
        .hotplug
        .take()
        .map(|hp| RestoredHotplug::read_image(hp, memory_reader))
        .transpose()
        .map_err(Error::Snapshot)?;
    expect_eof(memory_reader, "trailing bytes in snapshot memory file")?;
    if let Some((config, console)) = devices {
        let (writer, worker) =
            ConsoleWorker::spawn(console, DEFAULT_QUEUE_BYTES).map_err(Error::SpawnConsole)?;
        Vm::with_restored_ram_with_devices(
            ram,
            machine,
            restored_hotplug,
            create,
            Some(worker),
            |chipset, mut ctx, host_vm, hotplug_window| {
                let (_, _, mem) = add_restorable_devices(
                    chipset,
                    &mut ctx,
                    &config.disks,
                    writer,
                    host_vm,
                    hotplug_window,
                )?;
                Ok(mem)
            },
        )
    } else {
        Vm::with_restored_ram(ram, machine, create)
    }
}
