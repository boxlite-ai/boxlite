// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! Guest boot loading. The VMM is the boot loader: it writes the boot data into
//! guest RAM itself and starts the boot vCPU at the kernel entry. [`prepare`]
//! loads the kernel with `elf` and the initramfs with `initramfs`, writes the
//! zero page and command line with `params`, describes the vCPUs and the IOAPIC
//! with `mptable`, and sets up the x86_64 64-bit entry state with `entry`.

use std::{fs::File, io, path::Path};

use boxlite_hypervisor::X86BootRegisters;
use vm_memory::GuestAddress;

use crate::{
    config::{KernelFormat, VmConfig},
    error::{Error, Result},
    memory::{GuestMemoryMmap, GuestRam},
    x86_boot_layout::{self, CheckedBootLeaf, PageSize},
};
#[cfg(target_os = "linux")]
use crate::{cpu_features::X86MemoryCaps, hotplug::HotplugWindow, memory::ram_ranges};

pub(crate) mod compressed;
pub(crate) mod elf;
pub(crate) mod entry;
pub(crate) mod initramfs;
pub(crate) mod mptable;
pub(crate) mod params;
pub(crate) mod raw;

/// Kernel image validated (and, if compressed, decompressed once) during preflight.
pub(crate) enum PreflightedKernel {
    Elf(File),
    DecompressedElf(Vec<u8>),
    Raw(raw::PreflightedRaw),
}

/// Initramfs file opened and placed during preflight.
pub(crate) struct PreflightedInitramfs {
    pub(crate) file: File,
    pub(crate) start: GuestAddress,
    pub(crate) size: usize,
}

/// Validated kernel, optional initramfs, and boot page-table plan carried from
/// [`preflight`] into [`prepare_with`].
pub(crate) struct PreflightedBoot {
    pub(crate) kernel: PreflightedKernel,
    pub(crate) initramfs: Option<PreflightedInitramfs>,
    pub(crate) plan: x86_boot_layout::TablePlan,
}

pub(crate) fn preflight_kernel(
    config: &VmConfig,
    ranges: &[(GuestAddress, usize)],
) -> Result<(PreflightedKernel, (u64, u64))> {
    let err = |source| Error::LoadKernel {
        path: config.kernel.clone(),
        source,
    };
    let mut file = File::open(&config.kernel).map_err(err)?;
    match config.kernel_format {
        KernelFormat::Elf => {
            let bounds = elf::validate_elf(&mut file, ranges).map_err(err)?;
            Ok((PreflightedKernel::Elf(file), bounds))
        }
        KernelFormat::ImageGz | KernelFormat::ImageBz2 | KernelFormat::ImageZstd => {
            let kind = match config.kernel_format {
                KernelFormat::ImageGz => compressed::Compression::Gzip,
                KernelFormat::ImageBz2 => compressed::Compression::Bzip2,
                _ => compressed::Compression::Zstd,
            };
            let bytes = compressed::decompress_elf(&mut file, kind).map_err(err)?;
            let bounds = elf::validate_elf(&mut io::Cursor::new(&bytes), ranges).map_err(err)?;
            Ok((PreflightedKernel::DecompressedElf(bytes), bounds))
        }
        KernelFormat::Raw {
            load_address,
            entry_address,
            memory_size,
        } => {
            let raw = raw::preflight_raw(file, ranges, load_address, entry_address, memory_size)
                .map_err(err)?;
            let end = load_address + memory_size;
            Ok((PreflightedKernel::Raw(raw), (load_address, end)))
        }
    }
}

fn preflight_initramfs(
    ranges: &[(GuestAddress, usize)],
    kernel: (u64, u64),
    path: &Path,
) -> Result<PreflightedInitramfs> {
    let err = |source| Error::LoadInitramfs {
        path: path.to_path_buf(),
        source,
    };
    let file = File::open(path).map_err(err)?;
    let size = usize::try_from(file.metadata().map_err(err)?.len())
        .map_err(|e| err(io::Error::other(e)))?;
    let start = x86_boot_layout::checked_initramfs_slot(ranges, kernel, size).map_err(err)?;
    Ok(PreflightedInitramfs { file, start, size })
}

pub(crate) fn preflight_boot(
    config: &VmConfig,
    ranges: &[(GuestAddress, usize)],
    leaf: CheckedBootLeaf,
) -> Result<PreflightedBoot> {
    let (kernel, kernel_bounds) = preflight_kernel(config, ranges)?;
    let initramfs = config
        .initramfs
        .as_ref()
        .map(|path| preflight_initramfs(ranges, kernel_bounds, path))
        .transpose()?;
    let initramfs_meta = initramfs.as_ref().map(|i| (i.start, i.size));
    let plan =
        x86_boot_layout::plan_boot_tables(ranges, kernel_bounds, initramfs_meta, leaf.page_size())
            .map_err(|source| Error::WriteBootData {
                what: "boot GDT and page tables",
                source,
            })?;
    Ok(PreflightedBoot {
        kernel,
        initramfs,
        plan,
    })
}

/// Internal leaf-size switch; any selected size must pass host preflight before use.
pub(crate) const BOOT_LEAF: PageSize = PageSize::Mib;

/// Checks boot RAM, kernel image, initramfs, boot tables, and optional hotplug window
/// before VM construction.
#[cfg(target_os = "linux")]
pub(crate) fn preflight(
    config: &VmConfig,
    kvm: &boxlite_hypervisor::PreparedKvm,
) -> Result<(PreflightedBoot, Option<HotplugWindow>)> {
    let caps =
        X86MemoryCaps::from_cpuid(kvm.supported_cpuid()).map_err(Error::HostMemoryCapability)?;
    let ranges = ram_ranges(config.memory_mib);
    let leaf = caps.check_boot_leaf(config.memory_mib, &ranges, BOOT_LEAF)?;
    let boot = preflight_boot(config, &ranges, leaf)?;
    if config.hotplug_mib == 0 {
        return Ok((boot, None));
    }

    let available_slots = kvm.memory_slots_after(ranges.iter().map(|&(_, size)| size));
    let window = HotplugWindow::plan(
        &ranges,
        config.hotplug_mib,
        caps.physical_end,
        available_slots,
    )
    .map_err(|source| Error::PlanHotplugMemory {
        capacity_mib: config.hotplug_mib,
        source,
    })?;
    Ok((boot, Some(window)))
}

/// The boot data the vCPU workers apply once [`prepare`] has filled guest RAM.
#[derive(Debug)]
pub(crate) struct BootSetup {
    /// The boot vCPU registers that enter the kernel in 64-bit mode.
    pub(crate) boot_regs: X86BootRegisters,
}

/// Loads `config.kernel` and, when set, `config.initramfs` into `ram`, writes
/// the zero page, its E820 map, the command line and the MP table for
/// `config.vcpu_count` vCPUs, then sets up the long-mode entry.
///
/// `ram` must be fresh and zero-filled. Its backed ranges determine the E820
/// map, initramfs placement and identity mappings. A failure may have written
/// RAM; discard it.
#[cfg(test)]
pub(crate) fn prepare(
    ram: &GuestRam,
    config: &VmConfig,
    leaf: CheckedBootLeaf,
) -> Result<BootSetup> {
    let ranges: Vec<(GuestAddress, usize)> = ram.ranges().collect();
    let boot = preflight_boot(config, &ranges, leaf)?;
    prepare_with(ram, config, boot)
}

/// Loads a preflighted kernel and optional initramfs into fresh zero-filled
/// `ram`, writes boot data, and returns the 64-bit entry registers.
pub(crate) fn prepare_with(
    ram: &GuestRam,
    config: &VmConfig,
    boot: PreflightedBoot,
) -> Result<BootSetup> {
    let memory = ram.boot_memory().as_ref();
    let ranges: Vec<(GuestAddress, usize)> = ram.ranges().collect();
    let kernel = load_kernel(memory, boot.kernel).map_err(|source| Error::LoadKernel {
        path: config.kernel.clone(),
        source,
    })?;
    let initramfs = boot
        .initramfs
        .map(|mut init| {
            let path = config.initramfs.clone().unwrap_or_default();
            initramfs::load_initramfs_at(memory, init.start, &mut init.file, init.size)
                .map_err(|source| Error::LoadInitramfs { path, source })?;
            Ok::<_, Error>((init.start, init.size))
        })
        .transpose()?;
    let table_error = |source| Error::WriteBootData {
        what: "boot GDT and page tables",
        source,
    };
    let fast = boot.plan.tables().0 == x86_boot_layout::TABLES_BASE;
    let reserved = boot.plan.reserved(fast);
    let zero_page =
        params::write_boot_params(memory, &config.cmdline, &ranges, initramfs, &reserved).map_err(
            |source| Error::WriteBootData {
                what: "boot parameters",
                source,
            },
        )?;
    mptable::write_mptable(memory, config.vcpu_count).map_err(|source| Error::WriteBootData {
        what: "MP table",
        source,
    })?;
    let boot_regs =
        entry::long_mode_entry(memory, kernel.entry, zero_page, &boot.plan).map_err(table_error)?;
    Ok(BootSetup { boot_regs })
}

fn load_kernel(
    memory: &GuestMemoryMmap,
    kernel: PreflightedKernel,
) -> io::Result<elf::LoadedKernel> {
    match kernel {
        PreflightedKernel::Elf(mut file) => elf::load_elf(memory, &mut file),
        PreflightedKernel::DecompressedElf(bytes) => {
            elf::load_elf(memory, &mut io::Cursor::new(bytes))
        }
        PreflightedKernel::Raw(mut r) => raw::load_raw(
            memory,
            &mut r.file,
            r.load_address,
            r.entry_address,
            r.memory_size,
            r.file_size,
        ),
    }
}

#[cfg(test)]
#[path = "../../tests/boot/mod.rs"]
mod tests;
