// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

use std::{
    fs::File,
    io::{self, Read, Write},
    path::Path,
};

use boxlite_hypervisor::{KvmVm, X86Vm};
use vm_memory::GuestAddress;

use super::image::Header;
#[cfg(test)]
use super::image::expect_eof;
use crate::{
    Error, RestoreConfig, Result, Vm,
    cpu_features::X86MemoryCaps,
    devices::{
        Filesystem, add_restorable_devices, add_slot_device,
        console::{ConsoleWorker, DEFAULT_QUEUE_BYTES},
        virtio_console,
    },
    memory::{GuestRam, X86_LAYOUT},
};

fn open_snapshot(state_path: &Path, memory_path: &Path) -> Result<(Header, File, File)> {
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
    if meta.len() != header.ram_len {
        return Err(Error::Snapshot(io::Error::new(
            io::ErrorKind::InvalidData,
            "snapshot memory file length does not match the header",
        )));
    }
    Ok((header, state, memory))
}

pub(crate) fn from_paths(
    state_path: &Path,
    memory_path: &Path,
    config: RestoreConfig,
    console: Box<dyn Write + Send>,
) -> Result<Vm<KvmVm>> {
    from_paths_with_devices(
        state_path,
        memory_path,
        prepare_kvm,
        Some((&config, console)),
    )
}

#[cfg(test)]
pub(crate) fn from_paths_device_less(state_path: &Path, memory_path: &Path) -> Result<Vm<KvmVm>> {
    from_paths_with(state_path, memory_path, prepare_kvm)
}

#[cfg(test)]
pub(super) fn from_paths_with<H, C>(
    state_path: &Path,
    memory_path: &Path,
    prepare: impl FnOnce(&[(GuestAddress, usize)]) -> Result<C>,
) -> Result<Vm<H>>
where
    H: X86Vm + 'static,
    C: FnOnce() -> boxlite_hypervisor::Result<H>,
{
    from_paths_with_devices(state_path, memory_path, prepare, None)
}

fn from_paths_with_devices<H, C>(
    state_path: &Path,
    memory_path: &Path,
    prepare: impl FnOnce(&[(GuestAddress, usize)]) -> Result<C>,
    devices: Option<(&RestoreConfig, Box<dyn Write + Send>)>,
) -> Result<Vm<H>>
where
    H: X86Vm + 'static,
    C: FnOnce() -> boxlite_hypervisor::Result<H>,
{
    let (header, mut state, memory) = open_snapshot(state_path, memory_path)?;
    from_header_with_devices(
        header,
        &mut state,
        move |ranges| GuestRam::from_file(ranges, memory),
        prepare,
        devices,
    )
}

fn prepare_kvm(
    ranges: &[(GuestAddress, usize)],
) -> Result<impl FnOnce() -> boxlite_hypervisor::Result<KvmVm> + use<>> {
    let prepared = KvmVm::prepare()?;
    let caps = X86MemoryCaps::from_cpuid(prepared.supported_cpuid())
        .map_err(Error::HostMemoryCapability)?;
    check_gpa_limit(ranges, caps.physical_end)?;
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
        |ranges| {
            let ram = GuestRam::new(ranges)?;
            ram.read_image(memory_reader)?;
            expect_eof(memory_reader, "trailing bytes in snapshot memory file")?;
            Ok(ram)
        },
        prepare,
        None,
    )
}

fn from_header_with_devices<H, C>(
    header: Header,
    state_reader: &mut impl Read,
    load_ram: impl FnOnce(&[(GuestAddress, usize)]) -> Result<GuestRam>,
    prepare: impl FnOnce(&[(GuestAddress, usize)]) -> Result<C>,
    devices: Option<(&RestoreConfig, Box<dyn Write + Send>)>,
) -> Result<Vm<H>>
where
    H: X86Vm + 'static,
    C: FnOnce() -> boxlite_hypervisor::Result<H>,
{
    let ranges = X86_LAYOUT
        .ranges(header.ram_len)
        .map_err(|error| Error::Snapshot(io::Error::new(io::ErrorKind::InvalidData, error)))?;
    let machine = header.read_machine(state_reader)?;
    if machine
        .vcpus
        .iter()
        .flat_map(|cpu| &cpu.state.cpuid)
        .any(|e| crate::cpu_features::advertises_nesting(e.function, e.ecx))
    {
        return Err(Error::Snapshot(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "snapshot lacks nested CPU state; cold boot from disk instead",
        )));
    }
    if let Some((config, _)) = &devices {
        config.validate()?;
    }
    let create = prepare(&ranges)?;
    let ram = load_ram(&ranges)?;
    if let Some((config, console)) = devices {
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
            create,
            Some(worker),
            |chipset, mut ctx, _| {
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
                )?;
                if snapshot_has_console {
                    add_slot_device(&mut slots, &mut used, |slot| {
                        virtio_console::add(chipset, &ctx, slot, writer)
                    })?;
                }
                Ok(())
            },
        )
    } else {
        Vm::with_restored_ram(ram, machine, create)
    }
}
