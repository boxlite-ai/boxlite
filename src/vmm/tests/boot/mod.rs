// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! `prepare` on a kernel file: the ELF fixture from the loader tests, loaded
//! into fresh guest RAM together with the boot data, and the real kernel,
//! booted on KVM, on one or four vCPUs, and the legacy devices up to its
//! root-mount panic, up to the panic when a generated init exits, or, with
//! its console on ttyS0, until a generated init restarts the machine.

use std::{
    error::Error as _,
    fs,
    io::{self, Write},
    path::PathBuf,
    process,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use vm_memory::GuestAddressSpace as _;

use linux_loader::loader::bootparam::boot_params;
use vm_memory::{Bytes, GuestAddress};

use super::{BOOT_LEAF, prepare};
use crate::{
    VmExit,
    boot::elf::tests::{ENTRY, fixture},
    config::VmConfig,
    cpu_features::preflight_x86,
    devices::{
        console::{ConsoleWorker, DEFAULT_QUEUE_BYTES},
        x86_64::{COM1, COM1_GSI, add_legacy_devices},
    },
    error::Error,
    memory::{GuestRam, ram_ranges},
    x86_boot_layout::{CheckedBootLeaf, PageSize},
};

mod balloon;
mod hotplug;
mod initramfs;

use initramfs::{PROGRAM_BASE, PROGRAM_HEADERS, newc_archive, static_program};
#[cfg(target_os = "linux")]
#[path = "virtio_blk.rs"]
mod virtio_blk;

#[cfg(target_os = "linux")]
#[path = "guest_mounts.rs"]
mod guest_mounts;

const MEMORY_MIB: u32 = 2;
const CMDLINE: &str = "console=ttyS0 panic=-1";

/// `bytes` in a temporary file named after `name`, removed on drop.
struct TempFile(PathBuf);

impl TempFile {
    fn new(name: &str, bytes: &[u8]) -> Self {
        let path = std::env::temp_dir().join(format!("boxlite-vmm-{}-{name}", process::id()));
        fs::write(&path, bytes).expect("write the temporary file");
        Self(path)
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn config(kernel: PathBuf, cmdline: &str) -> VmConfig {
    VmConfig {
        vcpu_count: 1,
        memory_mib: MEMORY_MIB,
        kernel,
        kernel_format: crate::KernelFormat::Elf,
        cmdline: cmdline.into(),
        initramfs: None,
        disks: Vec::new(),
        filesystem: None,
        vsock: None,
        network: None,
        virtio_console: false,
        hotplug_mib: 0,
    }
}

fn ram() -> GuestRam {
    GuestRam::new(&ram_ranges(MEMORY_MIB)).expect("fresh guest RAM")
}

#[test]
fn enters_the_loaded_kernel_with_rsi_at_the_zero_page() {
    let kernel = TempFile::new("prepare.elf", &fixture());
    let ram = ram();

    let leaf = PageSize::Mib.checked(false).unwrap();
    let regs = prepare(&ram, &config(kernel.0.clone(), CMDLINE), leaf)
        .unwrap()
        .boot_regs;

    assert_eq!((regs.rip, regs.rsi), (ENTRY, 0x7000));
    let memory = ram.memory().memory();
    let mut code = [0; 8];
    memory.read_slice(&mut code, GuestAddress(ENTRY)).unwrap();
    assert_eq!(&code, b"CODE1234", "the kernel is loaded at its entry");
    let params: boot_params = memory.read_obj(GuestAddress(regs.rsi)).unwrap();
    let mut line = vec![0; CMDLINE.len()];
    memory
        .read_slice(&mut line, GuestAddress(params.hdr.cmd_line_ptr.into()))
        .unwrap();
    assert_eq!(line, CMDLINE.as_bytes());
    let top = params.e820_table[usize::from(params.e820_entries) - 1];
    assert_eq!(
        { top.addr + top.size },
        u64::from(MEMORY_MIB) << 20,
        "E820 ends where RAM ends"
    );
}

#[test]
fn loads_the_initramfs_at_the_top_of_ram_and_records_it() {
    let kernel = TempFile::new("initramfs.elf", &fixture());
    let archive: Vec<u8> = (0..3000).map(|index| index as u8).collect();
    let initramfs = TempFile::new("initramfs.cpio", &archive);
    let ram = ram();
    let config = VmConfig {
        initramfs: Some(initramfs.0.clone()),
        ..config(kernel.0.clone(), CMDLINE)
    };

    let leaf = PageSize::Mib.checked(false).unwrap();
    let regs = prepare(&ram, &config, leaf).unwrap().boot_regs;

    let memory = ram.memory().memory();
    let params: boot_params = memory.read_obj(GuestAddress(regs.rsi)).unwrap();
    // 2 MiB of RAM minus 3000 bytes, rounded down to a page.
    let hdr = params.hdr;
    assert_eq!((hdr.ramdisk_image, hdr.ramdisk_size), (0x1f_f000, 3000));
    let mut loaded = vec![0; archive.len()];
    memory
        .read_slice(&mut loaded, GuestAddress(0x1f_f000))
        .unwrap();
    assert_eq!(loaded, archive);
}

#[test]
fn a_failure_names_its_step_and_keeps_the_io_cause() {
    let kernel = TempFile::new("failure.elf", &fixture());
    let missing = std::env::temp_dir()
        .join(format!("boxlite-vmm-{}-missing", process::id()))
        .join("vmlinux");
    let missing_initramfs = missing.with_file_name("initramfs.cpio");

    for (config, message, kind) in [
        (
            config(missing.clone(), CMDLINE),
            format!("failed to load the kernel {}", missing.display()),
            io::ErrorKind::NotFound,
        ),
        (
            VmConfig {
                initramfs: Some(missing_initramfs.clone()),
                ..config(kernel.0.clone(), CMDLINE)
            },
            format!(
                "failed to load the initramfs {}",
                missing_initramfs.display()
            ),
            io::ErrorKind::NotFound,
        ),
        // `Vm::new` validates first; this bypasses it.
        (
            config(kernel.0.clone(), "console=ttyS0\nquiet"),
            "failed to write the boot parameters into guest RAM".into(),
            io::ErrorKind::InvalidInput,
        ),
    ] {
        let leaf = PageSize::Mib.checked(false).unwrap();
        let error = prepare(&ram(), &config, leaf).unwrap_err();
        assert!(
            matches!(
                error,
                Error::LoadKernel { .. }
                    | Error::LoadInitramfs { .. }
                    | Error::WriteBootData { .. }
            ),
            "{error:?}"
        );
        assert_eq!(error.to_string(), message);
        let cause = error
            .source()
            .and_then(|cause| cause.downcast_ref::<io::Error>())
            .expect("I/O cause");
        assert_eq!(cause.kind(), kind);
    }
}

#[test]
fn prepare_loads_compressed_elf_and_raw_kernels() {
    let elf = fixture();
    let gz = {
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        enc.write_all(&elf).unwrap();
        enc.finish().unwrap()
    };
    let bz2 = {
        let mut enc = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
        enc.write_all(&elf).unwrap();
        enc.finish().unwrap()
    };
    let zst = zstd::stream::encode_all(elf.as_slice(), 1).unwrap();

    for (name, bytes, format) in [
        ("vmlinux.gz", gz, crate::KernelFormat::ImageGz),
        ("vmlinux.bz2", bz2, crate::KernelFormat::ImageBz2),
        ("vmlinux.zst", zst, crate::KernelFormat::ImageZstd),
    ] {
        let file = TempFile::new(name, &bytes);
        let mut cfg = config(file.0.clone(), CMDLINE);
        cfg.kernel_format = format;
        let ram = ram();
        let leaf = PageSize::Mib.checked(false).unwrap();
        let regs = prepare(&ram, &cfg, leaf).unwrap().boot_regs;
        assert_eq!(regs.rip, ENTRY, "{name}");
    }

    let raw_file = TempFile::new("kernel.raw", b"RAW_CODE_1234567");
    let mut raw_cfg = config(raw_file.0.clone(), CMDLINE);
    raw_cfg.kernel_format = crate::KernelFormat::Raw {
        load_address: 0x10_0000,
        entry_address: 0x10_0000,
        memory_size: 0x4000,
    };
    let ram = ram();
    let leaf = PageSize::Mib.checked(false).unwrap();
    let regs = prepare(&ram, &raw_cfg, leaf).unwrap().boot_regs;
    assert_eq!(regs.rip, 0x10_0000);
}

#[test]
fn prepare_rejects_elf_bss_exceeding_ram_or_entering_mmio_hole() {
    // Fixture segment 2 is pure BSS at header offset 64 + 2 * 56 = 176.
    // p_paddr is at +24, p_memsz is at +40.
    let mut bss_over_ram = fixture();
    bss_over_ram[176 + 40..176 + 48].copy_from_slice(&(4u64 << 20).to_le_bytes());
    let file = TempFile::new("bss-over-ram.elf", &bss_over_ram);
    let err = prepare(
        &ram(),
        &config(file.0.clone(), CMDLINE),
        PageSize::Mib.checked(false).unwrap(),
    )
    .unwrap_err();
    assert!(matches!(err, Error::LoadKernel { .. }), "{err:?}");
    let cause = err
        .source()
        .and_then(|s| s.downcast_ref::<io::Error>())
        .unwrap();
    assert_eq!(cause.kind(), io::ErrorKind::InvalidInput);

    // Pure BSS straddling [0xC000_0000, 0x1_0000_0000) in 6 GiB layout.
    let mut bss_mmio = fixture();
    bss_mmio[176 + 24..176 + 32].copy_from_slice(&0xbfff_f000u64.to_le_bytes());
    bss_mmio[176 + 40..176 + 48].copy_from_slice(&0x2000u64.to_le_bytes());
    let ranges_6g = crate::memory::X86_LAYOUT.ranges(6144 << 20).unwrap();
    let err =
        crate::boot::elf::validate_elf(&mut io::Cursor::new(&bss_mmio), &ranges_6g).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
}

#[test]
fn prepare_rejects_initramfs_overlapping_kernel() {
    let kernel = TempFile::new("overlap.elf", &fixture());
    // 2 MiB RAM, fixture ends at 0x10_3080; an archive of 0x10_0000 bytes lands at 0x10_0000.
    let archive = vec![0x5au8; 0x10_0000];
    let initramfs = TempFile::new("overlap.cpio", &archive);
    let mut cfg = config(kernel.0.clone(), CMDLINE);
    cfg.initramfs = Some(initramfs.0.clone());
    let err = prepare(&ram(), &cfg, PageSize::Mib.checked(false).unwrap()).unwrap_err();
    assert!(matches!(err, Error::LoadInitramfs { .. }), "{err:?}");
    let cause = err
        .source()
        .and_then(|s| s.downcast_ref::<io::Error>())
        .unwrap();
    assert_eq!(cause.kind(), io::ErrorKind::InvalidInput);
}

#[test]
fn preflight_rejects_low_ram_and_truncated_elf_segments() {
    let ranges = ram_ranges(MEMORY_MIB);

    // Segment placed in low RAM below 0x10_0000 (overlaps boot data).
    let mut low_ram = fixture();
    low_ram[64 + 24..64 + 32].copy_from_slice(&0x7000u64.to_le_bytes());
    let err = crate::boot::elf::validate_elf(&mut io::Cursor::new(&low_ram), &ranges).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

    // Truncated ELF payload (segment p_offset + p_filesz > file_len).
    let full = fixture();
    let truncated = &full[..full.len() - 1];
    let err = crate::boot::elf::validate_elf(&mut io::Cursor::new(truncated), &ranges).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
}

/// Flattens an ELF64 kernel's `PT_LOAD` segments into a contiguous raw image.
fn flatten_elf_to_raw(elf: &[u8]) -> (Vec<u8>, u64, u64, u64) {
    let entry = u64::from_le_bytes(elf[0x18..0x20].try_into().unwrap());
    let phoff = u64::from_le_bytes(elf[0x20..0x28].try_into().unwrap()) as usize;
    let phentsize = u16::from_le_bytes(elf[0x36..0x38].try_into().unwrap()) as usize;
    let phnum = u16::from_le_bytes(elf[0x38..0x3a].try_into().unwrap()) as usize;

    let mut segs = Vec::new();
    for i in 0..phnum {
        let ph = &elf[phoff + i * phentsize..phoff + (i + 1) * phentsize];
        if u32::from_le_bytes(ph[..4].try_into().unwrap()) != 1 {
            continue;
        }
        let offset = u64::from_le_bytes(ph[8..16].try_into().unwrap()) as usize;
        let paddr = u64::from_le_bytes(ph[24..32].try_into().unwrap());
        let filesz = u64::from_le_bytes(ph[32..40].try_into().unwrap()) as usize;
        let memsz = u64::from_le_bytes(ph[40..48].try_into().unwrap());
        if memsz > 0 {
            segs.push((paddr, offset, filesz, memsz));
        }
    }
    let min_paddr = segs.iter().map(|s| s.0).min().unwrap();
    let max_file_end = segs.iter().map(|s| s.0 + s.2 as u64).max().unwrap();
    let max_mem_end = segs.iter().map(|s| s.0 + s.3).max().unwrap();
    let mut flat = vec![0u8; (max_file_end - min_paddr) as usize];
    for (paddr, offset, filesz, _) in segs {
        if filesz > 0 {
            let dst = (paddr - min_paddr) as usize;
            flat[dst..dst + filesz].copy_from_slice(&elf[offset..offset + filesz]);
        }
    }
    (flat, min_paddr, entry, max_mem_end - min_paddr)
}

#[test]
#[ignore = "requires Linux x86_64 with access to /dev/kvm and VMM_KERNEL naming an x86_64 vmlinux"]
fn boots_compressed_elf_and_raw_kernels_on_512_mib_kvm() {
    let kernel_path = std::env::var_os("VMM_KERNEL")
        .expect("set VMM_KERNEL or run make test:integration:vmm:linux");
    let elf = fs::read(&kernel_path).expect("read VMM_KERNEL");

    let gz = {
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        enc.write_all(&elf).unwrap();
        enc.finish().unwrap()
    };
    let bz2 = {
        let mut enc = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
        enc.write_all(&elf).unwrap();
        enc.finish().unwrap()
    };
    let zst = zstd::stream::encode_all(elf.as_slice(), 1).unwrap();
    let (raw, load_address, entry_address, memory_size) = flatten_elf_to_raw(&elf);

    let cases = [
        ("vmlinux-512m.gz", gz, crate::KernelFormat::ImageGz),
        ("vmlinux-512m.bz2", bz2, crate::KernelFormat::ImageBz2),
        ("vmlinux-512m.zst", zst, crate::KernelFormat::ImageZstd),
        (
            "vmlinux-512m.raw",
            raw,
            crate::KernelFormat::Raw {
                load_address,
                entry_address,
                memory_size,
            },
        ),
    ];

    for (name, bytes, format) in cases {
        let file = TempFile::new(name, &bytes);
        let mut cfg = linux_config(1, LINUX_CMDLINE, None);
        cfg.memory_mib = 512;
        cfg.kernel = file.0.clone();
        cfg.kernel_format = format;
        let log = SerialLog::default();
        let mut run = run_linux(&cfg, true, BOOT_TIMEOUT, Console::to(&log));
        run.console.finish();
        let text = log.text();
        assert_reset(&run, &text);
        assert!(text.contains("Linux version "), "{name}:\n{text}");
        assert!(
            text.contains("VFS: Unable to mount root fs"),
            "{name}:\n{text}"
        );
    }
}

/// The real-kernel tests boot `VMM_KERNEL` with one of these command lines:
/// the early console, which polls the UART, or the 8250 driver's console.
const LINUX_CMDLINE: &str = "earlycon=uart8250,io,0x3f8 keep_bootcon panic=-1 reboot=k";
const CONSOLE_CMDLINE: &str = "console=ttyS0 panic=-1 reboot=k";
/// How long a real-kernel boot may take before the watchdog ends it.
const BOOT_TIMEOUT: Duration = Duration::from_secs(30);
/// The time the CMOS RTC starts at, 2026-01-02T03:04:05Z, in nanoseconds. It
/// then runs, so an alarm Linux sets for an update interrupt comes due.
const CMOS_TIME: i64 = 1_767_323_045_000_000_000;

/// `vcpu_count` vCPUs and 256 MiB of RAM for `kernel` and `initramfs`,
/// booted with `cmdline`.
fn linux_config(vcpu_count: u8, cmdline: &str, initramfs: Option<PathBuf>) -> VmConfig {
    let kernel = std::env::var_os("VMM_KERNEL")
        .expect("set VMM_KERNEL or run make test:integration:vmm:linux");
    let config = VmConfig {
        vcpu_count,
        memory_mib: 256,
        kernel: kernel.into(),
        kernel_format: crate::KernelFormat::Elf,
        cmdline: cmdline.into(),
        initramfs,
        disks: Vec::new(),
        filesystem: None,
        vsock: None,
        network: None,
        virtio_console: false,
        hotplug_mib: 0,
    };
    config.validate().unwrap();
    config
}

/// Guest serial output, shared with the test.
#[derive(Clone, Default)]
struct SerialLog(Arc<Mutex<Vec<u8>>>);

impl SerialLog {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

impl Write for SerialLog {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A console sink that blocks every write until the test opens its gate,
/// like a log reader that stopped reading.
#[derive(Clone, Default)]
struct StalledLog {
    open: Arc<(Mutex<bool>, std::sync::Condvar)>,
    log: SerialLog,
}

impl StalledLog {
    fn open(&self) {
        let (open, changed) = &*self.open;
        *open.lock().unwrap() = true;
        changed.notify_all();
    }
}

impl Write for StalledLog {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let (open, changed) = &*self.open;
        let mut open = open.lock().unwrap();
        while !*open {
            open = changed.wait(open).unwrap();
        }
        self.log.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// How the console behind the serial port is wired for a run.
struct Console {
    sink: Box<dyn Write + Send>,
    capacity: usize,
}

impl Console {
    fn to(log: &SerialLog) -> Self {
        Self {
            sink: Box::new(log.clone()),
            capacity: DEFAULT_QUEUE_BYTES,
        }
    }
}

/// Counts serial IRQ requests and RTC assertions accepted by KVM.
struct KvmIrqCounter {
    kvm: boxlite_hypervisor::KvmVm,
    deliver: bool,
    edges: Arc<AtomicUsize>,
    gsi_8_assertions: Arc<AtomicUsize>,
}

impl boxlite_hypervisor::Vm for KvmIrqCounter {
    type Vcpu = boxlite_hypervisor::KvmVcpu;

    unsafe fn map_memory(
        &self,
        region: &boxlite_hypervisor::MemoryRegion,
    ) -> boxlite_hypervisor::Result<()> {
        // SAFETY: the caller's contract passes through to KVM unchanged.
        unsafe { self.kvm.map_memory(region) }
    }

    fn unmap_memory(
        &self,
        region: &boxlite_hypervisor::MemoryRegion,
    ) -> boxlite_hypervisor::Result<()> {
        boxlite_hypervisor::Vm::unmap_memory(&self.kvm, region)
    }

    fn create_vcpu(&self, id: u32) -> boxlite_hypervisor::Result<Self::Vcpu> {
        boxlite_hypervisor::Vm::create_vcpu(&self.kvm, id)
    }

    fn set_irq_line(&self, line: u32, level: bool) -> boxlite_hypervisor::Result<()> {
        if line == 4 && level {
            self.edges.fetch_add(1, Ordering::Relaxed);
        }
        if self.deliver {
            self.kvm.set_irq_line(line, level)?;
            if line == 8 && level {
                self.gsi_8_assertions.fetch_add(1, Ordering::Relaxed);
            }
        }
        Ok(())
    }
}

impl boxlite_hypervisor::X86Vm for KvmIrqCounter {
    fn supported_cpuid(&self) -> &[boxlite_hypervisor::X86CpuidEntry] {
        boxlite_hypervisor::X86Vm::supported_cpuid(&self.kvm)
    }
}

/// A KVM VM booting `config` on the legacy devices, before it runs.
struct LinuxVm {
    vm: crate::Vm<KvmIrqCounter>,
    /// The zero page as `prepare` wrote it.
    zero_page: boot_params,
    /// The console worker behind COM1: a test finishes it once its sink can
    /// take the rest.
    console: ConsoleWorker,
    /// The edges the serial port raised on GSI 4.
    gsi_4_edges: Arc<AtomicUsize>,
    gsi_8_assertions: Arc<AtomicUsize>,
}

fn probe_boot(config: &VmConfig) -> (boxlite_hypervisor::PreparedKvm, CheckedBootLeaf) {
    probe_boot_with_leaf(config, BOOT_LEAF)
}

fn probe_boot_with_leaf(
    config: &VmConfig,
    leaf: PageSize,
) -> (boxlite_hypervisor::PreparedKvm, CheckedBootLeaf) {
    config.validate().unwrap();
    let prepared = boxlite_hypervisor::KvmVm::prepare().unwrap();
    let leaf = preflight_x86(config.memory_mib, prepared.supported_cpuid(), leaf).unwrap();
    (prepared, leaf)
}

/// Builds a KVM VM for `config` with the legacy devices, COM1 writing to
/// `console` and the CMOS RTC running from `CMOS_TIME`. With `deliver_irqs`
/// off, every device interrupt is dropped.
fn linux_vm(config: &VmConfig, deliver_irqs: bool, console: Console) -> LinuxVm {
    linux_vm_with_leaf(config, deliver_irqs, console, BOOT_LEAF)
}

fn linux_vm_with_leaf(
    config: &VmConfig,
    deliver_irqs: bool,
    console: Console,
    leaf: PageSize,
) -> LinuxVm {
    let (prepared, leaf) = probe_boot_with_leaf(config, leaf);
    let (writer, console) = ConsoleWorker::spawn(console.sink, console.capacity).unwrap();
    let gsi_4_edges = Arc::new(AtomicUsize::new(0));
    let gsi_8_assertions = Arc::new(AtomicUsize::new(0));
    let edges = Arc::clone(&gsi_4_edges);
    let rtc_assertions = Arc::clone(&gsi_8_assertions);
    let mut zero_page = None;
    let vm = crate::Vm::with_backend(
        config.clone(),
        move || {
            Ok(KvmIrqCounter {
                kvm: boxlite_hypervisor::KvmVm::from_prepared(prepared)?,
                deliver: deliver_irqs,
                edges,
                gsi_8_assertions: rtc_assertions,
            })
        },
        |ram, config| {
            let setup = prepare(ram, config, leaf)?;
            let address = GuestAddress(setup.boot_regs.rsi);
            zero_page = Some(ram.memory().memory().read_obj(address).unwrap());
            Ok(setup.boot_regs)
        },
        |chipset, _| {
            let started = Instant::now();
            let clock = move || {
                let elapsed = i64::try_from(started.elapsed().as_nanos()).unwrap_or(i64::MAX);
                CMOS_TIME.saturating_add(elapsed)
            };
            add_legacy_devices(chipset, writer, Box::new(clock))
        },
    )
    .expect("create the KVM VM");
    LinuxVm {
        vm,
        zero_page: zero_page.unwrap(),
        console,
        gsi_4_edges,
        gsi_8_assertions,
    }
}

/// How a real-kernel boot ended.
struct LinuxRun {
    /// The zero page as `prepare` wrote it.
    zero_page: boot_params,
    /// How `Vm::run` ended; `StopRequested` means the watchdog stopped it.
    exit: crate::Result<VmExit>,
    /// The edges the serial port raised on GSI 4.
    gsi_4_edges: usize,
    /// RTC IRQ assertions accepted by KVM.
    gsi_8_assertions: usize,
    /// The console worker, still running: a test finishes it once its sink
    /// can take the rest.
    console: ConsoleWorker,
    /// How long the guest ran.
    elapsed: Duration,
}

/// Boots `config` through `Vm::run` on the legacy devices, with the serial
/// port on `console`, until the VM ends or a watchdog stops it at `timeout`.
fn run_linux(
    config: &VmConfig,
    deliver_irqs: bool,
    timeout: Duration,
    console: Console,
) -> LinuxRun {
    run_linux_vm(linux_vm(config, deliver_irqs, console), timeout)
}

fn run_linux_vm(vm: LinuxVm, timeout: Duration) -> LinuxRun {
    let LinuxVm {
        mut vm,
        zero_page,
        console,
        gsi_4_edges,
        gsi_8_assertions,
    } = vm;
    let (exit, elapsed) = run_with_watchdog(&mut vm, timeout);
    LinuxRun {
        zero_page,
        exit,
        gsi_4_edges: gsi_4_edges.load(Ordering::Relaxed),
        gsi_8_assertions: gsi_8_assertions.load(Ordering::Relaxed),
        console,
        elapsed,
    }
}

/// Runs `vm` until it ends or a watchdog stops it at `timeout`, and returns
/// how it ended and how long it ran.
fn run_with_watchdog<H: boxlite_hypervisor::X86Vm>(
    vm: &mut crate::Vm<H>,
    timeout: Duration,
) -> (crate::Result<VmExit>, Duration) {
    use std::sync::mpsc::{self, RecvTimeoutError};

    let stop = vm.stop_handle();
    let (finished, done) = mpsc::channel::<()>();
    let watchdog = thread::spawn(move || {
        if let Err(RecvTimeoutError::Timeout) = done.recv_timeout(timeout) {
            stop.stop();
        }
    });
    let started = Instant::now();

    let exit = vm.run();
    let elapsed = started.elapsed();
    drop(finished);
    watchdog.join().unwrap();
    (exit, elapsed)
}

/// Asserts that the guest asked for the reset that ended `run`, and prints
/// the run's counters for the record.
fn assert_reset(run: &LinuxRun, log: &str) {
    assert!(
        matches!(run.exit, Ok(VmExit::GuestReset)),
        "{:?} after {:?}; log:\n{log}",
        run.exit,
        run.elapsed
    );
    eprintln!(
        "boot: {:?}, {} GSI 4 edges, {} console bytes dropped",
        run.elapsed,
        run.gsi_4_edges,
        run.console.dropped_bytes()
    );
}

/// Boots the kernel named by `VMM_KERNEL` without an initramfs. The earlycon
/// log must show the boot data as Linux read it, up to the root-mount panic
/// and its reset.
#[test]
#[ignore = "requires Linux x86_64 with access to /dev/kvm and VMM_KERNEL naming an x86_64 vmlinux"]
fn boots_linux_to_the_root_mount_panic() {
    let log = SerialLog::default();
    // Assert E820 from the RAM layout; x86_boot_layout planning tests cover leaf sizes.
    let vm = linux_vm_with_leaf(
        &linux_config(1, LINUX_CMDLINE, None),
        true,
        Console::to(&log),
        PageSize::Mib,
    );
    let mut run = run_linux_vm(vm, BOOT_TIMEOUT);

    run.console.finish();
    let log = log.text();
    assert_reset(&run, &log);
    let lines: Vec<&str> = log.lines().collect();
    let has_prefix = |prefix: &str| lines.iter().any(|line| line.starts_with(prefix));
    assert!(has_prefix("Linux version "), "{log}");
    assert!(
        lines.contains(&format!("Command line: {LINUX_CMDLINE}").as_str()),
        "{log}"
    );
    // E820 as Linux read it: the RAM of `ram_ranges` without [0x9_FC00, 1 MiB).
    let e820: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|line| line.starts_with("BIOS-e820:"))
        .collect();
    let high = format!(
        "BIOS-e820: [mem 0x0000000000100000-{:#018x}] usable",
        (256u64 << 20) - 1
    );
    assert_eq!(
        e820,
        [
            "BIOS-e820: [mem 0x0000000000000000-0x000000000009fbff] usable",
            high.as_str(),
        ],
        "{log}"
    );
    assert!(has_prefix("Memory: "), "{log}");
    assert!(log.contains("VFS: Unable to mount root fs"), "{log}");
}

/// Boots Linux with RAM on both sides of the MMIO hole and checks the memory
/// map and the amount of memory Linux took over.
#[test]
#[ignore = "requires Linux x86_64 with access to /dev/kvm and VMM_KERNEL naming an x86_64 vmlinux"]
fn boots_linux_with_six_gib_of_ram() {
    const SIX_GIB_MIB: u32 = 6144;
    let log = SerialLog::default();
    let mut config = linux_config(1, LINUX_CMDLINE, None);
    config.memory_mib = SIX_GIB_MIB;
    let vm = linux_vm_with_leaf(&config, true, Console::to(&log), PageSize::Mib);
    let mut run = run_linux_vm(vm, BOOT_TIMEOUT);

    run.console.finish();
    let log = log.text();
    assert_reset(&run, &log);
    let lines: Vec<&str> = log.lines().collect();
    let has_prefix = |prefix: &str| lines.iter().any(|line| line.starts_with(prefix));
    assert!(has_prefix("Linux version "), "{log}");
    assert!(
        lines.contains(&format!("Command line: {LINUX_CMDLINE}").as_str()),
        "{log}"
    );

    let e820: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|line| line.starts_with("BIOS-e820:"))
        .collect();
    // 6144 MiB occupies [0, 3 GiB) and [4 GiB, 7 GiB), with
    // [0x9_fc00, 0x10_0000) excluded from usable RAM in E820.
    let usable_ranges: [(u64, u64); 3] = [
        (0, 0x9_fc00),
        (0x10_0000, 0xc000_0000),
        (0x1_0000_0000, 0x1_c000_0000),
    ];
    let expected_e820 = usable_ranges
        .map(|(start, end)| format!("BIOS-e820: [mem {start:#018x}-{:#018x}] usable", end - 1));
    assert_eq!(e820, expected_e820, "{log}");

    let memory = lines
        .iter()
        .find_map(|line| line.strip_prefix("Memory: "))
        .unwrap_or_else(|| panic!("missing Memory: line; log:\n{log}"));
    let (first, second) = memory
        .split_once(" available ")
        .and_then(|(counts, _)| counts.split_once('/'))
        .unwrap_or_else(|| panic!("invalid Memory: line; log:\n{log}"));
    let [first, second] = [first, second].map(|count| {
        count
            .strip_suffix('K')
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or_else(|| panic!("invalid Memory: count {count:?}; log:\n{log}"))
    });
    let available = first.min(second);
    let total = first.max(second);
    assert!(
        available > (5 << 20),
        "only {available}K available; log:\n{log}"
    );
    // Present pages exclude the page-aligned gap below 1 MiB and page 0.
    assert!(
        total >= (u64::from(SIX_GIB_MIB) << 10) - 512,
        "only {total}K total; log:\n{log}"
    );
    assert!(log.contains("VFS: Unable to mount root fs"), "{log}");
}

/// A static executable that calls `exit_group(code)`.
fn exit_program(code: u8) -> Vec<u8> {
    // mov edi, code; mov eax, 231 (exit_group); syscall
    static_program(&[0xbf, code, 0, 0, 0, 0xb8, 231, 0, 0, 0, 0x0f, 0x05])
}

/// The bytes [`restart_code`] emits, and the offset of its `exit_group(1)`.
const RESTART_LEN: usize = 81;
const RESTART_EXIT: usize = 69;

/// The end of every restarting `/init`: writes the `len` bytes at `message`
/// to stdout, waits until the tty has sent them, and restarts the machine;
/// `exit_group(1)` follows in case the restart returns.
fn restart_code(message: u32, len: u32) -> Vec<u8> {
    let mut text = Vec::new();
    // mov eax, 1 (write); mov edi, 1; mov esi, message; mov edx, length; syscall
    text.extend_from_slice(&[0xb8, 1, 0, 0, 0, 0xbf, 1, 0, 0, 0, 0xbe]);
    text.extend_from_slice(&message.to_le_bytes());
    text.push(0xba);
    text.extend_from_slice(&len.to_le_bytes());
    text.extend_from_slice(&[0x0f, 0x05]);
    // mov eax, 16 (ioctl); mov edi, 1; mov esi, 0x5409 (TCSBRK); mov edx, 1
    // (drain, no break); syscall
    text.extend_from_slice(&[
        0xb8, 16, 0, 0, 0, 0xbf, 1, 0, 0, 0, 0xbe, 0x09, 0x54, 0, 0, 0xba, 1, 0, 0, 0, 0x0f, 0x05,
    ]);
    // mov eax, 169 (reboot); mov edi, 0xfee1dead; mov esi, 0x28121969;
    // mov edx, 0x01234567 (LINUX_REBOOT_CMD_RESTART); xor r10d, r10d; syscall
    text.extend_from_slice(&[
        0xb8, 169, 0, 0, 0, 0xbf, 0xad, 0xde, 0xe1, 0xfe, 0xbe, 0x69, 0x19, 0x12, 0x28, 0xba, 0x67,
        0x45, 0x23, 0x01, 0x45, 0x31, 0xd2, 0x0f, 0x05,
    ]);
    assert_eq!(text.len(), RESTART_EXIT);
    // mov edi, 1; mov eax, 231 (exit_group); syscall
    text.extend_from_slice(&[0xbf, 1, 0, 0, 0, 0xb8, 231, 0, 0, 0, 0x0f, 0x05]);
    assert_eq!(text.len(), RESTART_LEN);
    text
}

/// A static executable that writes `line` and a newline to its stdout, waits
/// until the tty has sent them, and restarts the machine; `exit_group(1)`
/// follows in case the restart returns.
fn print_and_restart(line: &str) -> Vec<u8> {
    let message = format!("{line}\n");
    let message_addr = u32::try_from(PROGRAM_BASE + PROGRAM_HEADERS + RESTART_LEN as u64).unwrap();
    let mut text = restart_code(message_addr, u32::try_from(message.len()).unwrap());
    text.extend_from_slice(message.as_bytes());
    static_program(&text)
}

/// A static executable that mounts devtmpfs on `/dev`, turns on update
/// interrupts on `/dev/rtc0`, and waits up to 2 s for one. When one arrives
/// it prints `line` and restarts like [`print_and_restart`]; otherwise it
/// exits, so the kernel panics without printing `line`.
fn read_rtc_update_and_restart(line: &str) -> Vec<u8> {
    const SETUP_LEN: usize = 119;
    const STRINGS: &[u8] = b"devtmpfs\0/dev\0/dev/rtc0\0";
    let data = PROGRAM_BASE + PROGRAM_HEADERS + (SETUP_LEN + RESTART_LEN) as u64;
    let at = |offset: u64| u32::try_from(data + offset).unwrap().to_le_bytes();
    let (devtmpfs, dev, rtc0) = (at(0), at(9), at(14));
    // A `jne` ending at `end` that lands on the restart code's exit_group(1).
    let to_exit = |end: usize| u8::try_from(SETUP_LEN + RESTART_EXIT - end).unwrap();
    let mut text = Vec::new();
    // mount("devtmpfs", "/dev", "devtmpfs", 0, NULL): mov eax, 165; mov edi,
    // source; mov esi, target; mov edx, type; xor r10d, r10d; xor r8d, r8d;
    // syscall
    text.extend_from_slice(&[0xb8, 165, 0, 0, 0, 0xbf]);
    text.extend_from_slice(&devtmpfs);
    text.push(0xbe);
    text.extend_from_slice(&dev);
    text.push(0xba);
    text.extend_from_slice(&devtmpfs);
    text.extend_from_slice(&[0x45, 0x31, 0xd2, 0x45, 0x31, 0xc0, 0x0f, 0x05]);
    // ebx = open("/dev/rtc0", O_RDONLY): mov eax, 2; mov edi, path; xor esi,
    // esi; syscall; mov ebx, eax
    text.extend_from_slice(&[0xb8, 2, 0, 0, 0, 0xbf]);
    text.extend_from_slice(&rtc0);
    text.extend_from_slice(&[0x31, 0xf6, 0x0f, 0x05, 0x89, 0xc3]);
    // ioctl(ebx, RTC_UIE_ON, 0): mov eax, 16; mov edi, ebx; mov esi, 0x7003;
    // xor edx, edx; syscall
    text.extend_from_slice(&[
        0xb8, 16, 0, 0, 0, 0x89, 0xdf, 0xbe, 0x03, 0x70, 0, 0, 0x31, 0xd2, 0x0f, 0x05,
    ]);
    // A pollfd {ebx, POLLIN} on the stack, then poll(rsp, 1, 2000) and exit
    // unless the fd is ready: sub rsp, 8; mov [rsp], ebx; mov dword
    // [rsp+4], 1; mov eax, 7; mov rdi, rsp; mov esi, 1; mov edx, 2000;
    // syscall; cmp eax, 1; jne exit
    text.extend_from_slice(&[
        0x48, 0x83, 0xec, 0x08, 0x89, 0x1c, 0x24, 0xc7, 0x44, 0x24, 0x04, 1, 0, 0, 0, 0xb8, 7, 0,
        0, 0, 0x48, 0x89, 0xe7, 0xbe, 1, 0, 0, 0, 0xba, 0xd0, 0x07, 0, 0, 0x0f, 0x05, 0x83, 0xf8,
        1, 0x75,
    ]);
    text.push(to_exit(text.len() + 1));
    // read(ebx, rsp, 8), and exit unless it returned 8 bytes: xor eax, eax;
    // mov edi, ebx; mov rsi, rsp; mov edx, 8; syscall; cmp eax, 8; jne exit
    text.extend_from_slice(&[
        0x31, 0xc0, 0x89, 0xdf, 0x48, 0x89, 0xe6, 0xba, 8, 0, 0, 0, 0x0f, 0x05, 0x83, 0xf8, 8, 0x75,
    ]);
    text.push(to_exit(text.len() + 1));
    assert_eq!(text.len(), SETUP_LEN);
    let message = format!("{line}\n");
    let message_addr = u32::try_from(data + STRINGS.len() as u64).unwrap();
    text.extend(restart_code(
        message_addr,
        u32::try_from(message.len()).unwrap(),
    ));
    text.extend_from_slice(STRINGS);
    text.extend_from_slice(message.as_bytes());
    static_program(&text)
}

/// A static executable that pins itself to each of the first `count` CPUs in
/// turn and exits with bit i set when `getcpu` then reports CPU i.
fn affinity_program(count: u8) -> Vec<u8> {
    #[rustfmt::skip]
    let mut text = [
        0x45, 0x31, 0xe4,                   // xor r12d, r12d       (the mask)
        0x31, 0xdb,                         // xor ebx, ebx         (CPU i)
        0x41, 0xbd, 0, 0, 0, 0,             // mov r13d, count
        0x44, 0x39, 0xeb,                   // next: cmp ebx, r13d
        0x73, 0x42,                         // jae done
        0xb8, 1, 0, 0, 0,                   // mov eax, 1
        0x89, 0xd9,                         // mov ecx, ebx
        0x48, 0xd3, 0xe0,                   // shl rax, cl
        0x50,                               // push rax             (cpu_set_t)
        0xb8, 203, 0, 0, 0,                 // mov eax, 203         (sched_setaffinity)
        0x31, 0xff,                         // xor edi, edi         (this task)
        0xbe, 8, 0, 0, 0,                   // mov esi, 8
        0x48, 0x89, 0xe2,                   // mov rdx, rsp
        0x0f, 0x05,                         // syscall
        0x58,                               // pop rax
        0x48, 0x83, 0xec, 8,                // sub rsp, 8
        0xb8, 0x35, 1, 0, 0,                // mov eax, 309         (getcpu)
        0x48, 0x89, 0xe7,                   // mov rdi, rsp
        0x31, 0xf6,                         // xor esi, esi
        0x31, 0xd2,                         // xor edx, edx
        0x0f, 0x05,                         // syscall
        0x8b, 0x04, 0x24,                   // mov eax, [rsp]
        0x48, 0x83, 0xc4, 8,                // add rsp, 8
        0x39, 0xd8,                         // cmp eax, ebx
        0x75, 0x04,                         // jne skip
        0x41, 0x0f, 0xab, 0xdc,             // bts r12d, ebx
        0xff, 0xc3,                         // skip: inc ebx
        0xeb, 0xb9,                         // jmp next
        0x44, 0x89, 0xe7,                   // done: mov edi, r12d
        0xb8, 231, 0, 0, 0,                 // mov eax, 231         (exit_group)
        0x0f, 0x05,                         // syscall
    ];
    text[7] = count;
    static_program(&text)
}

/// Asserts that each of `steps` is a line of `log`, in that order.
fn assert_in_order(log: &str, steps: &[&str]) {
    let lines: Vec<&str> = log.lines().collect();
    let positions: Vec<usize> = steps
        .iter()
        .map(|step| {
            lines
                .iter()
                .position(|line| line == step)
                .unwrap_or_else(|| panic!("no {step:?} in:\n{log}"))
        })
        .collect();
    assert!(positions.is_sorted(), "out of order {positions:?}:\n{log}");
}

/// Boots the kernel named by `VMM_KERNEL` with a generated initramfs whose
/// `/init` exits with 42. Linux must find the archive where the zero page
/// says, run its init, and report the exit code when init dies.
#[test]
#[ignore = "requires Linux x86_64 with access to /dev/kvm and VMM_KERNEL naming an x86_64 vmlinux"]
fn runs_the_initramfs_init_until_it_exits() {
    let archive = newc_archive("init", &exit_program(42));
    let initramfs = TempFile::new("init.cpio", &archive);

    let log = SerialLog::default();
    let mut run = run_linux(
        &linux_config(1, LINUX_CMDLINE, Some(initramfs.0.clone())),
        true,
        BOOT_TIMEOUT,
        Console::to(&log),
    );

    run.console.finish();
    let log = log.text();
    assert_reset(&run, &log);
    let (start, size) = (
        u64::from(run.zero_page.hdr.ramdisk_image),
        u64::from(run.zero_page.hdr.ramdisk_size),
    );
    assert_eq!(size, archive.len() as u64);
    let end = (start + size).next_multiple_of(0x1000) - 1;
    assert_in_order(
        &log,
        &[
            &format!("RAMDISK: [mem {start:#010x}-{end:#010x}]"),
            "Unpacking initramfs...",
            "Run /init as init process",
            "Kernel panic - not syncing: Attempted to kill init! exitcode=0x00002a00",
        ],
    );
    assert!(!log.contains("VFS: Unable to mount root fs"), "{log}");
}

/// The line `/init` prints in the console tests.
const INIT_MARKER: &str = "INIT-MARKER-0123456789ABCDEF";

/// Boots the kernel named by `VMM_KERNEL` with its console on the 8250 driver
/// and an `/init` that prints `INIT_MARKER` and restarts the machine. Linux
/// must find a 16550A on IRQ 4 and register the CMOS RTC as rtc0 without
/// setting its clock from it, `/init`'s line must leave through the tty, and
/// the restart must end the run with the i8042 reset.
#[test]
#[ignore = "requires Linux x86_64 with access to /dev/kvm and VMM_KERNEL naming an x86_64 vmlinux"]
fn boots_linux_on_the_legacy_devices_until_init_restarts() {
    let archive = newc_archive("init", &print_and_restart(INIT_MARKER));
    let initramfs = TempFile::new("restart.cpio", &archive);

    let log = SerialLog::default();
    let mut run = run_linux(
        &linux_config(1, CONSOLE_CMDLINE, Some(initramfs.0.clone())),
        true,
        BOOT_TIMEOUT,
        Console::to(&log),
    );

    run.console.finish();
    let log = log.text();
    assert_reset(&run, &log);
    assert_in_order(
        &log,
        &[
            &serial_probe_line(),
            "rtc_cmos rtc_cmos: registered as rtc0",
            INIT_MARKER,
            "reboot: Restarting system",
        ],
    );
    // The boot time comes from kvm-clock; the CMOS must not override it.
    assert!(!log.contains("setting system clock"), "{log}");
    assert!(!log.contains("Kernel panic"), "{log}");
    assert!(run.gsi_4_edges > 0);
    assert_eq!(run.console.dropped_bytes(), 0);
}

/// The line the UIE test's `/init` prints once an update interrupt arrived.
const RTC_UPDATE_MARKER: &str = "RTC-UPDATE-IRQ-0123456789ABCDEF";

/// Boots the kernel named by `VMM_KERNEL` with an `/init` that turns on
/// update interrupts on `/dev/rtc0`, as `hwclock` does, and waits up to 2 s
/// for one. Linux can finish the read in software if alarm setup crosses a
/// second boundary. The harness also checks that KVM accepted IRQ 8.
#[test]
#[ignore = "requires Linux x86_64 with access to /dev/kvm and VMM_KERNEL naming an x86_64 vmlinux"]
fn an_rtc_update_interrupt_reaches_init_through_the_cmos_alarm() {
    let archive = newc_archive("init", &read_rtc_update_and_restart(RTC_UPDATE_MARKER));
    let initramfs = TempFile::new("rtc-update.cpio", &archive);

    let log = SerialLog::default();
    let mut run = run_linux(
        &linux_config(1, CONSOLE_CMDLINE, Some(initramfs.0.clone())),
        true,
        BOOT_TIMEOUT,
        Console::to(&log),
    );

    run.console.finish();
    let log = log.text();
    assert_reset(&run, &log);
    assert_in_order(
        &log,
        &[
            "rtc_cmos rtc_cmos: registered as rtc0",
            RTC_UPDATE_MARKER,
            "reboot: Restarting system",
        ],
    );
    assert!(run.gsi_8_assertions > 0, "missing RTC IRQ 8 assertion");
    assert!(!log.contains("Kernel panic"), "{log}");
}

/// The line the M1 smoke test's `/init` prints.
const M1_MARKER: &str = "BOXLITE_M1_OK";

/// The M1 smoke test: boots the kernel named by `VMM_KERNEL` through the
/// public API alone, with an `/init` that prints `M1_MARKER` and restarts.
/// `run` must return the reset only after the marker reached the caller's
/// console.
#[test]
#[ignore = "requires Linux x86_64 with access to /dev/kvm and VMM_KERNEL naming an x86_64 vmlinux"]
fn boots_the_m1_initramfs_through_the_public_api() {
    let archive = newc_archive("init", &print_and_restart(M1_MARKER));
    let initramfs = TempFile::new("m1.cpio", &archive);
    let log = SerialLog::default();
    let config = linux_config(1, CONSOLE_CMDLINE, Some(initramfs.0.clone()));
    let mut vm = crate::Vm::new(config, Box::new(log.clone())).expect("create the VM");

    let (exit, elapsed) = run_with_watchdog(&mut vm, BOOT_TIMEOUT);

    let log = log.text();
    assert!(
        matches!(exit, Ok(VmExit::GuestReset)),
        "{exit:?} after {elapsed:?}; log:\n{log}"
    );
    assert!(
        log.lines().any(|line| line.trim_end() == M1_MARKER),
        "no {M1_MARKER} line in:\n{log}"
    );
}

/// The line Linux prints when it finds COM1 at its port and GSI.
fn serial_probe_line() -> String {
    format!("serial8250: ttyS0 at I/O {COM1:#x} (irq = {COM1_GSI}, base_baud = 115200) is a 16550A")
}

/// The same boot with a console sink that takes nothing until the run has
/// ended, and a queue of 4 KiB. The guest must still reach its restart on
/// time: output is lost and counted, never waited for. The sink then gets
/// the batch the worker held when the sink stalled, whose size depends on
/// when the worker woke, and the newest 4 KiB, which hold the restart line.
#[test]
#[ignore = "requires Linux x86_64 with access to /dev/kvm and VMM_KERNEL naming an x86_64 vmlinux"]
fn a_stalled_console_sink_never_stalls_the_guest() {
    let archive = newc_archive("init", &print_and_restart(INIT_MARKER));
    let initramfs = TempFile::new("stalled.cpio", &archive);
    let stalled = StalledLog::default();
    let capacity = 4096;

    let mut run = run_linux(
        &linux_config(1, CONSOLE_CMDLINE, Some(initramfs.0.clone())),
        true,
        BOOT_TIMEOUT,
        Console {
            sink: Box::new(stalled.clone()),
            capacity,
        },
    );
    let dropped = run.console.dropped_bytes();
    // Only now may the sink take anything: the worker writes the batch it
    // held, then the newest 4 KiB, and ends.
    stalled.open();
    run.console.finish();
    let log = stalled.log.text();

    assert_reset(&run, &log);
    assert!(dropped > 0, "the boot log outgrew the queue");
    assert!(log.len() <= 2 * capacity, "{}", log.len());
    assert!(log.contains("reboot: Restarting system"), "{log}");
}

/// The same boot with every device interrupt dropped. Kernel messages still
/// appear, since the console polls the UART, but tty output waits for THRE
/// on IRQ 4: the start of `/init`'s line must not leave, so the run ends at
/// the timeout. vm-superio 0.8.1 lets its first 16 bytes through.
#[test]
#[ignore = "requires Linux x86_64 with access to /dev/kvm and VMM_KERNEL naming an x86_64 vmlinux"]
fn tty_output_waits_for_irq_4() {
    let archive = newc_archive("init", &print_and_restart(INIT_MARKER));
    let initramfs = TempFile::new("no-irq.cpio", &archive);

    let log = SerialLog::default();
    let mut run = run_linux(
        &linux_config(1, CONSOLE_CMDLINE, Some(initramfs.0.clone())),
        false,
        Duration::from_secs(3),
        Console::to(&log),
    );

    run.console.finish();
    let log = log.text();
    assert!(
        matches!(run.exit, Ok(VmExit::StopRequested)),
        "{:?}; log:\n{log}",
        run.exit
    );
    assert!(log.contains("Run /init as init process"), "{log}");
    assert!(!log.contains("INIT-MARKER"), "{log}");
    assert!(run.gsi_4_edges > 0, "the UART asked for IRQ 4");
}

/// Boots the kernel named by `VMM_KERNEL` on four vCPUs. Linux must read the
/// MP table, list each vCPU and the IOAPIC, and bring every vCPU up with a
/// synchronized TSC.
#[test]
#[ignore = "requires Linux x86_64 with access to /dev/kvm and VMM_KERNEL naming an x86_64 vmlinux"]
fn brings_up_every_vcpu() {
    let log = SerialLog::default();
    let mut run = run_linux(
        &linux_config(4, LINUX_CMDLINE, None),
        true,
        BOOT_TIMEOUT,
        Console::to(&log),
    );

    run.console.finish();
    let log = log.text();
    assert_reset(&run, &log);
    let lines: Vec<&str> = log.lines().collect();
    for line in [
        "found SMP MP-table at [mem 0x0009fc00-0x0009fc0f]",
        "Processor #0 (Bootup-CPU)",
        "Processor #1",
        "Processor #2",
        "Processor #3",
        "IOAPIC[0]: apic_id 5, version 17, address 0xfec00000, GSI 0-23",
        "smp: Brought up 1 node, 4 CPUs",
    ] {
        assert!(lines.contains(&line), "no {line:?} in:\n{log}");
    }
    assert!(
        !lines
            .iter()
            .any(|line| line.contains("TSC") && line.contains("unstable")),
        "{log}"
    );
    assert!(log.contains("VFS: Unable to mount root fs"), "{log}");
}

/// Boots the kernel named by `VMM_KERNEL` on four vCPUs with an `/init` that
/// moves itself to each CPU in turn; it exits with a bit set for every CPU it
/// ran on, so Linux reports 0x0f.
#[test]
#[ignore = "requires Linux x86_64 with access to /dev/kvm and VMM_KERNEL naming an x86_64 vmlinux"]
fn runs_user_code_on_every_vcpu() {
    let archive = newc_archive("init", &affinity_program(4));
    let initramfs = TempFile::new("affinity.cpio", &archive);

    let log = SerialLog::default();
    let mut run = run_linux(
        &linux_config(4, LINUX_CMDLINE, Some(initramfs.0.clone())),
        true,
        BOOT_TIMEOUT,
        Console::to(&log),
    );

    run.console.finish();
    let log = log.text();
    assert_reset(&run, &log);
    let panic = "Kernel panic - not syncing: Attempted to kill init! exitcode=0x00000f00";
    assert!(log.lines().any(|line| line == panic), "{log}");
}

/// Boots the kernel named by `VMM_KERNEL` with an `/init` that sleeps forever.
/// Once it runs, a stop from another thread must end `Vm::run` within two
/// seconds, every vCPU thread joined.
#[test]
#[ignore = "requires Linux x86_64 with access to /dev/kvm and VMM_KERNEL naming an x86_64 vmlinux"]
fn stops_a_guest_that_sleeps_forever() {
    // pause: mov eax, 34 (pause); syscall; jmp pause
    let init = static_program(&[0xb8, 34, 0, 0, 0, 0x0f, 0x05, 0xeb, 0xf7]);
    let archive = newc_archive("init", &init);
    let initramfs = TempFile::new("pause.cpio", &archive);
    let log = SerialLog::default();
    let LinuxVm {
        mut vm,
        mut console,
        ..
    } = linux_vm(
        &linux_config(1, LINUX_CMDLINE, Some(initramfs.0.clone())),
        true,
        Console::to(&log),
    );
    let stop = vm.stop_handle();
    let watched = log.clone();
    let stopper = thread::spawn(move || {
        let deadline = Instant::now() + BOOT_TIMEOUT;
        while !watched.text().contains("Run /init as init process") && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        // Let init reach its pause before the stop.
        thread::sleep(Duration::from_millis(200));
        let stopped = Instant::now();
        stop.stop();
        stopped
    });

    let exit = vm.run();
    let returned = Instant::now();

    let stopped = stopper.join().unwrap();
    console.finish();
    let log = log.text();
    assert!(log.contains("Run /init as init process"), "{log}");
    assert_eq!(exit.unwrap(), VmExit::StopRequested, "{log}");
    let took = returned.duration_since(stopped);
    assert!(took < Duration::from_secs(2), "{took:?}");
}

/// A tiny syscall-only init keeps the mount test independent of a guest libc.
fn filesystem_init(
    source_export: &str,
    destination_export: &str,
    await_host_byte: Option<u8>,
) -> Vec<u8> {
    let created = format!("/aggregate/{destination_export}/created");
    let input = format!("/aggregate/{source_export}/input");
    let output = format!("/aggregate/{destination_export}/output");
    let mut code = Vec::new();
    let mut strings = Vec::new();
    let mut patches = Vec::new();
    let mut failures = Vec::new();
    fn immediate(code: &mut Vec<u8>, opcode: u8, value: u32) {
        code.push(opcode);
        code.extend_from_slice(&value.to_le_bytes());
    }
    // Reserve a writable read buffer on the process stack.
    code.extend_from_slice(&[0x48, 0x81, 0xec, 0x00, 0x10, 0, 0]);
    // syscall(number, rdi, rsi, rdx, r10, r8). String pointers are patched
    // once the code length and therefore the data addresses are known.
    for (number, args) in [
        (83u32, [Some("/aggregate"), None, None]),
        (165, [Some("boxlite"), Some("/aggregate"), Some("virtiofs")]),
        (83, [Some(created.as_str()), None, None]),
        (2, [Some(input.as_str()), None, None]),
    ] {
        immediate(&mut code, 0xb8, number);
        for (opcode, arg) in [0xbf, 0xbe, 0xba].into_iter().zip(args) {
            if let Some(value) = arg {
                code.push(opcode);
                patches.push((code.len(), strings.len()));
                code.extend_from_slice(&[0; 4]);
                strings.extend_from_slice(value.as_bytes());
                strings.push(0);
            } else {
                immediate(&mut code, opcode, if number == 83 { 0o755 } else { 0 });
            }
        }
        code.extend_from_slice(&[0x45, 0x31, 0xd2, 0x45, 0x31, 0xc0, 0x0f, 0x05]);
        code.extend_from_slice(&[0x48, 0x85, 0xc0, 0x0f, 0x88]);
        failures.push(code.len());
        code.extend_from_slice(&[0; 4]);
    }
    // A cross-export copy uses a read-only source. Check the Linux driver's
    // actual errno before reading it again through its original open descriptor.
    if source_export != destination_export {
        code.extend_from_slice(&[0x49, 0x89, 0xc5]); // save input fd in r13
        immediate(&mut code, 0xb8, 2);
        code.push(0xbf);
        patches.push((code.len(), strings.len()));
        code.extend_from_slice(&[0; 4]);
        strings.extend_from_slice(input.as_bytes());
        strings.push(0);
        immediate(&mut code, 0xbe, 1); // O_WRONLY
        code.extend_from_slice(&[0x0f, 0x05, 0x48, 0x83, 0xf8, 0xe2, 0x0f, 0x85]); // -EROFS
        failures.push(code.len());
        code.extend_from_slice(&[0; 4]);
        code.extend_from_slice(&[0x4c, 0x89, 0xe8]); // restore input fd
    }
    // Both a shared and a private read-only mapping of a direct-I/O file work.
    // Map the input, fault its first byte into r14 or r15, then unmap it.
    code.extend_from_slice(&[0x49, 0x89, 0xc5]); // input fd in r13
    let mut compares = Vec::new();
    for (flag, load, compare) in [(1u32, 0x30u8, 0x34u8), (2, 0x38, 0x3c)] {
        immediate(&mut code, 0xb8, 9); // mmap(NULL, 4096, PROT_READ, flag, fd, 0)
        immediate(&mut code, 0xbf, 0);
        immediate(&mut code, 0xbe, 4096);
        immediate(&mut code, 0xba, 1);
        code.extend_from_slice(&[0x41, 0xba]);
        code.extend_from_slice(&flag.to_le_bytes());
        code.extend_from_slice(&[0x4d, 0x89, 0xe8, 0x45, 0x31, 0xc9, 0x0f, 0x05]);
        // mmap answers an error in [-4095, -1]; a mapping never lies that low.
        code.extend_from_slice(&[
            0x48, 0x89, 0xc7, 0x48, 0xc1, 0xff, 0x08, 0x48, 0x85, 0xff, 0x0f, 0x88,
        ]);
        failures.push(code.len());
        code.extend_from_slice(&[0; 4]);
        code.extend_from_slice(&[0x44, 0x0f, 0xb6, load, 0x48, 0x89, 0xc7]);
        immediate(&mut code, 0xb8, 11); // munmap(address, 4096)
        code.extend_from_slice(&[0x0f, 0x05, 0x48, 0x85, 0xc0, 0x0f, 0x88]);
        failures.push(code.len());
        code.extend_from_slice(&[0; 4]);
        compares.push(compare);
    }
    // Read the host input into the stack; retain the actual byte count in r12.
    code.extend_from_slice(&[0x4c, 0x89, 0xe8]); // restore input fd
    code.extend_from_slice(&[0x89, 0xc7, 0x31, 0xc0, 0x48, 0x89, 0xe6]);
    immediate(&mut code, 0xba, 4096);
    code.extend_from_slice(&[0x0f, 0x05, 0x49, 0x89, 0xc4]);
    code.extend_from_slice(&[0x48, 0x85, 0xc0, 0x0f, 0x8e]);
    failures.push(code.len());
    code.extend_from_slice(&[0; 4]);
    for compare in compares {
        code.extend_from_slice(&[0x44, 0x38, compare, 0x24, 0x0f, 0x85]); // mapped byte == read byte
        failures.push(code.len());
        code.extend_from_slice(&[0; 4]);
    }
    if let Some(expected) = await_host_byte {
        // Publishing ready after the first read lets the host update the source
        // without racing that read. Keep using the same fd and positioned reads.
        immediate(&mut code, 0xb8, 83);
        code.push(0xbf);
        patches.push((code.len(), strings.len()));
        code.extend_from_slice(&[0; 4]);
        strings.extend_from_slice(format!("/aggregate/{destination_export}/ready\0").as_bytes());
        immediate(&mut code, 0xbe, 0o755);
        code.extend_from_slice(&[0x0f, 0x05]);
        let retry = code.len();
        immediate(&mut code, 0xb8, 17); // pread64
        code.extend_from_slice(&[0x4c, 0x89, 0xef, 0x48, 0x89, 0xe6]);
        immediate(&mut code, 0xba, 4096);
        code.extend_from_slice(&[0x45, 0x31, 0xd2, 0x0f, 0x05]); // offset=0
        code.extend_from_slice(&[0x49, 0x89, 0xc4]);
        code.extend_from_slice(&[0x80, 0x3c, 0x24, expected, 0x0f, 0x85]);
        let branch = code.len();
        let displacement = retry as i32 - (branch as i32 + 4);
        code.extend_from_slice(&displacement.to_le_bytes());
    }
    immediate(&mut code, 0xb8, 2); // open output with O_CREAT|O_WRONLY|O_TRUNC
    code.push(0xbf);
    patches.push((code.len(), strings.len()));
    code.extend_from_slice(&[0; 4]);
    strings.extend_from_slice(output.as_bytes());
    strings.push(0);
    immediate(&mut code, 0xbe, 0x241);
    immediate(&mut code, 0xba, 0o644);
    code.extend_from_slice(&[0x0f, 0x05, 0x89, 0xc7]);
    immediate(&mut code, 0xb8, 1);
    code.extend_from_slice(&[0x48, 0x89, 0xe6, 0x4c, 0x89, 0xe2, 0x0f, 0x05]);
    code.extend_from_slice(&[0x4c, 0x39, 0xe0, 0x0f, 0x85]);
    failures.push(code.len());
    code.extend_from_slice(&[0; 4]);
    immediate(&mut code, 0xb8, 74); // fsync output
    code.extend_from_slice(&[0x0f, 0x05, 0x48, 0x85, 0xc0, 0x0f, 0x88]);
    failures.push(code.len());
    code.extend_from_slice(&[0; 4]);
    // Rename and unlink the output while its fd remains open, then read its
    // attributes and synchronize through that retained object.
    code.extend_from_slice(&[0x49, 0x89, 0xfd]); // retain output fd in r13
    let renamed = format!("/aggregate/{destination_export}/renamed");
    for (number, arguments) in [
        (82, vec![output.as_str(), renamed.as_str()]),
        (87, vec![renamed.as_str()]),
    ] {
        immediate(&mut code, 0xb8, number);
        for (register, argument) in [0xbf, 0xbe].into_iter().zip(arguments) {
            code.push(register);
            patches.push((code.len(), strings.len()));
            code.extend_from_slice(&[0; 4]);
            strings.extend_from_slice(argument.as_bytes());
            strings.push(0);
        }
        code.extend_from_slice(&[0x0f, 0x05, 0x48, 0x85, 0xc0, 0x0f, 0x88]);
        failures.push(code.len());
        code.extend_from_slice(&[0; 4]);
    }
    code.extend_from_slice(&[0x4c, 0x89, 0xef, 0x48, 0x89, 0xe6]); // fd, stat buffer
    immediate(&mut code, 0xb8, 5); // fstat after unlink
    code.extend_from_slice(&[0x0f, 0x05, 0x48, 0x85, 0xc0, 0x0f, 0x88]);
    failures.push(code.len());
    code.extend_from_slice(&[0; 4]);
    immediate(&mut code, 0xb8, 74); // fsync after unlink
    code.extend_from_slice(&[0x0f, 0x05, 0x48, 0x85, 0xc0, 0x0f, 0x88]);
    failures.push(code.len());
    code.extend_from_slice(&[0; 4]);
    immediate(&mut code, 0xb8, 3); // close output before unmount
    code.extend_from_slice(&[0x0f, 0x05]);
    // umount2(aggregate, MNT_DETACH): the input descriptor remains open until
    // reboot, so detach also exercises shutdown with a live open object.
    immediate(&mut code, 0xb8, 166);
    code.push(0xbf);
    patches.push((code.len(), strings.len()));
    code.extend_from_slice(&[0; 4]);
    strings.extend_from_slice(b"/aggregate\0");
    immediate(&mut code, 0xbe, 2);
    code.extend_from_slice(&[0x0f, 0x05, 0x48, 0x85, 0xc0, 0x0f, 0x88]);
    failures.push(code.len());
    code.extend_from_slice(&[0; 4]);
    // Finish using the existing console marker and restart program.
    let restart = print_and_restart("VIRTIOFS-MOUNT-OK");
    let mut finish = restart[PROGRAM_HEADERS as usize..].to_vec();
    // Its absolute message pointer moves by the preceding code length.
    let pointer = u32::from_le_bytes(finish[11..15].try_into().unwrap());
    finish[11..15].copy_from_slice(&(pointer + code.len() as u32).to_le_bytes());
    code.extend_from_slice(&finish);
    let failure = code.len();
    code.extend_from_slice(&[0xbf, 1, 0, 0, 0, 0xb8, 231, 0, 0, 0, 0x0f, 0x05]);
    for offset in failures {
        let displacement = failure as i32 - (offset as i32 + 4);
        code[offset..offset + 4].copy_from_slice(&displacement.to_le_bytes());
    }
    let base = (PROGRAM_BASE + PROGRAM_HEADERS + code.len() as u64) as u32;
    for (offset, string) in patches {
        code[offset..offset + 4].copy_from_slice(&(base + string as u32).to_le_bytes());
    }
    code.extend_from_slice(&strings);
    static_program(&code)
}

#[test]
#[ignore = "requires KVM and VMM_KERNEL with built-in virtio-mmio and virtio-fs"]
fn mounts_virtiofs_and_copies_host_bytes_through_the_linux_driver() {
    let directory = std::env::temp_dir().join(format!("boxlite-guest-fs-{}", process::id()));
    fs::create_dir(&directory).unwrap();
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(directory.clone());
    let input = b"host bytes copied by the real Linux virtio-fs driver\n";
    fs::write(directory.join("input"), input).unwrap();
    fs::write(directory.join("retained-output"), b"").unwrap();
    fs::hard_link(directory.join("retained-output"), directory.join("output")).unwrap();
    let archive = newc_archive(
        "init",
        &filesystem_init("BoxLiteShared", "BoxLiteShared", None),
    );
    let initramfs = TempFile::new("virtiofs.cpio", &archive);
    let mut config = linux_config(1, CONSOLE_CMDLINE, Some(initramfs.0.clone()));
    config.filesystem = Some(crate::FsConfig {
        tag: "boxlite".into(),
        shares: vec![crate::FsShareConfig {
            name: "BoxLiteShared".into(),
            path: directory.clone(),
            read_only: false,
        }],
    });
    let log = SerialLog::default();
    let mut vm = crate::Vm::new(config, Box::new(log.clone())).unwrap();
    let (exit, elapsed) = run_with_watchdog(&mut vm, BOOT_TIMEOUT);
    assert!(
        matches!(exit, Ok(VmExit::GuestReset)),
        "{exit:?} {elapsed:?}\n{}",
        log.text()
    );
    assert!(log.text().contains("VIRTIOFS-MOUNT-OK"), "{}", log.text());
    assert_eq!(fs::read(directory.join("retained-output")).unwrap(), input);
    assert!(!directory.join("output").exists());
    assert!(!directory.join("renamed").exists());
    assert!(directory.join("created").is_dir());
    drop(vm);
    let retained: Vec<_> = fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|entry| fs::read_link(entry.ok()?.path()).ok())
        .filter(|target| target.starts_with(&directory))
        .collect();
    assert!(
        retained.is_empty(),
        "export descriptors retained: {retained:?}"
    );
}

#[test]
#[ignore = "requires KVM and VMM_KERNEL with built-in virtio-mmio and virtio-fs"]
fn an_open_guest_file_observes_coordinated_host_rewrites() {
    let directory = std::env::temp_dir().join(format!("boxlite-cache-fs-{}", process::id()));
    fs::create_dir(&directory).unwrap();
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(directory.clone());
    fs::write(directory.join("input"), b"old bytes").unwrap();
    fs::write(directory.join("retained-output"), b"").unwrap();
    fs::hard_link(directory.join("retained-output"), directory.join("output")).unwrap();
    let archive = newc_archive("init", &filesystem_init("shared", "shared", Some(b'n')));
    let initramfs = TempFile::new("cache-fs.cpio", &archive);
    let mut config = linux_config(1, CONSOLE_CMDLINE, Some(initramfs.0.clone()));
    config.filesystem = Some(crate::FsConfig {
        tag: "boxlite".into(),
        shares: vec![crate::FsShareConfig {
            name: "shared".into(),
            path: directory.clone(),
            read_only: false,
        }],
    });
    let log = SerialLog::default();
    let mut vm = crate::Vm::new(config, Box::new(log.clone())).unwrap();
    let host_directory = directory.clone();
    let update = thread::spawn(move || {
        let deadline = Instant::now() + BOOT_TIMEOUT;
        while !host_directory.join("ready").exists() {
            assert!(
                Instant::now() < deadline,
                "guest never completed its first read"
            );
            thread::sleep(Duration::from_millis(5));
        }
        fs::write(host_directory.join("input"), b"new bytes").unwrap();
    });
    let (exit, elapsed) = run_with_watchdog(&mut vm, BOOT_TIMEOUT);
    update.join().unwrap();
    assert!(
        matches!(exit, Ok(VmExit::GuestReset)),
        "{exit:?} {elapsed:?}\n{}",
        log.text()
    );
    assert!(log.text().contains("VIRTIOFS-MOUNT-OK"), "{}", log.text());
    assert_eq!(
        fs::read(directory.join("retained-output")).unwrap(),
        b"new bytes"
    );
}

#[test]
#[ignore = "requires KVM and VMM_KERNEL with built-in virtio-mmio and virtio-fs"]
fn copies_between_readonly_snapshot_and_writable_file_exports() {
    let directory = std::env::temp_dir().join(format!("boxlite-mixed-fs-{}", process::id()));
    fs::create_dir(&directory).unwrap();
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(directory.clone());
    let shared = directory.join("shared");
    let snapshot = directory.join("snapshot");
    let writable = directory.join("writable");
    for export in [&shared, &snapshot, &writable] {
        fs::create_dir(export).unwrap();
        fs::write(
            export.join("input"),
            export.file_name().unwrap().as_encoded_bytes(),
        )
        .unwrap();
    }
    let original = directory.join("original");
    fs::write(&original, b"before guest write").unwrap();
    fs::hard_link(&original, writable.join("output")).unwrap();
    let archive = newc_archive("init", &filesystem_init("snapshot", "writable", None));
    let initramfs = TempFile::new("mixed-fs.cpio", &archive);
    let mut config = linux_config(1, CONSOLE_CMDLINE, Some(initramfs.0.clone()));
    config.filesystem = Some(crate::FsConfig {
        tag: "boxlite".into(),
        shares: vec![
            crate::FsShareConfig {
                name: "shared".into(),
                path: shared.clone(),
                read_only: false,
            },
            crate::FsShareConfig {
                name: "snapshot".into(),
                path: snapshot.clone(),
                read_only: true,
            },
            crate::FsShareConfig {
                name: "writable".into(),
                path: writable.clone(),
                read_only: false,
            },
        ],
    });
    let log = SerialLog::default();
    let mut vm = crate::Vm::new(config, Box::new(log.clone())).unwrap();
    let (exit, elapsed) = run_with_watchdog(&mut vm, BOOT_TIMEOUT);
    assert!(
        matches!(exit, Ok(VmExit::GuestReset)),
        "{exit:?} {elapsed:?}\n{}",
        log.text()
    );
    assert!(log.text().contains("VIRTIOFS-MOUNT-OK"), "{}", log.text());
    assert_eq!(fs::read(&original).unwrap(), b"snapshot");
    assert_eq!(fs::read(shared.join("input")).unwrap(), b"shared");
    assert_eq!(fs::read(snapshot.join("input")).unwrap(), b"snapshot");
    assert!(!snapshot.join("output").exists());
    assert!(writable.join("created").is_dir());
    drop(vm);
    let retained: Vec<_> = fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|entry| fs::read_link(entry.ok()?.path()).ok())
        .filter(|target| target.starts_with(&directory))
        .collect();
    assert!(retained.is_empty(), "mixed exports retained: {retained:?}");
}
