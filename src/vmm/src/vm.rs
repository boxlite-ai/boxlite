// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! The VM facade: configuration, host VM creation, RAM registration, boot
//! loading, and running the vCPUs until the VM ends.

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use boxlite_hypervisor::Vm as HostVm;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use crate::config::RestoreConfig;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use crate::snapshot::{export, restore, state::MachineState};
use crate::{
    chipset::{Chipset, ChipsetBuilder},
    config::VmConfig,
    control::{ControlRegistry, VmControl},
    devices::console::ConsoleWorker,
    error::{Error, Result},
    events::{EventLoop, EventSender},
    lifecycle::{Lifecycle, Nesting},
    memory::{GuestRam, ram_ranges},
    virtio::{
        DeviceContext,
        worker::{ShutdownError, VirtioWorkers},
    },
};

/// The registers the boot vCPU starts with.
#[cfg(target_arch = "x86_64")]
pub(crate) type BootRegisters = boxlite_hypervisor::X86BootRegisters;
/// arm64 boot registers arrive with the arm64 boot path.
#[cfg(not(target_arch = "x86_64"))]
pub(crate) type BootRegisters = ();

/// How a VM ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum VmExit {
    /// A control handle stopped it.
    StopRequested,
    /// The guest powered off.
    GuestShutdown,
    /// The guest reset; the VMM never restarts it.
    GuestReset,
}

/// Requests a stop from any thread. [`Vm::run`] returns
/// [`VmExit::StopRequested`] if the stop request is the first terminal event.
#[derive(Clone, Debug)]
pub struct StopHandle(Arc<Lifecycle>);

impl StopHandle {
    /// Asks the VM to stop and returns without waiting.
    pub fn stop(&self) {
        self.0.stop();
    }
}

/// The guest machine on host backend `H`.
pub struct Vm<H: HostVm> {
    // Devices drop before the host VM, and the host VM drops before the RAM.
    // `Drop` can take these fields to close a fresh VM before releasing RAM.
    chipset: Option<Chipset>,
    /// Runs every virtio device's events on one thread; `run` and `Drop` shut
    /// them down before the RAM is released.
    workers: Option<VirtioWorkers>,
    /// The worker writing the guest console to the caller's sink; `run`
    /// finishes it once every vCPU has stopped. The lock only makes `Vm`
    /// `Sync`; `run` reaches it through `&mut self`.
    console: Mutex<Option<ConsoleWorker>>,
    control: VmControl,
    events: Mutex<EventLoop>,
    sender: EventSender,
    boot_regs: BootRegisters,
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    restore: Option<Box<MachineState>>,
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    post_gate_release_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    vcpu_count: u8,
    lifecycle: Arc<Lifecycle>,
    devices_paused: bool,
    fresh_vm: bool,
    host_vm: Option<Arc<H>>,
    ram: GuestRam,
}

impl<H: HostVm> std::fmt::Debug for Vm<H> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (vcpus, state) = (self.vcpu_count, self.lifecycle.status());
        f.debug_struct("Vm")
            .field("vcpus", &vcpus)
            .field("state", &state)
            .finish_non_exhaustive()
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
impl Vm<boxlite_hypervisor::KvmVm> {
    /// Imports the state and RAM files of a snapshot into a VM in `Created`.
    ///
    /// `state_path` and `memory_path` must come from the same successful export and
    /// remain unchanged during import. `config.disks` must match the snapshot's
    /// disk slot order, using copies of the disk images (or qcow2 overlays)
    /// captured while the source VM was paused. Restore verifies each active
    /// block slot's `block_id` and disk geometry, while verifying that the
    /// underlying image bytes belong to the same checkpoint is the caller's
    /// responsibility (to avoid hashing multi-GiB images and to allow CoW
    /// overlays). A snapshot that holds a virtio-console port restores it, and
    /// the port writes hvc0 output to
    /// `console`, the same sink as COM1.
    /// `config.network` must repeat the source's MAC over a fresh gvproxy
    /// instance: gvproxy serves one VM, so the source's path refuses a second
    /// connection.
    /// `config.vsock` must repeat the source's CID and connect
    /// mappings; its listen paths must be free, so a restore beside the running
    /// source needs different ones.
    /// By default (or when host THP is inactive/unavailable), import opens
    /// `memory_path` read-only and maps its boot RAM prefix with `MAP_PRIVATE`
    /// (`PROT_READ | PROT_WRITE`, demand-paged, sharing clean file pages across
    /// VMs and isolating guest writes via copy-on-write without modifying the
    /// snapshot file). On Linux, when `BOXLITE_VMM_USE_THP=1` and
    /// `/sys/kernel/mm/transparent_hugepage/enabled` is readable with active
    /// mode `[always]` or `[madvise]`, import instead allocates private
    /// anonymous memory, applies `MADV_HUGEPAGE`, and sparsely copies non-hole
    /// data extents in 2 MiB chunks eagerly during construction. (When `bwrap`
    /// forwards `BOXLITE_VMM_USE_THP=1`, it also read-only bind-mounts that
    /// status file into the sandbox; the VMM fails closed to `MAP_PRIVATE` when
    /// the file is unreadable or `[never]`.) `memory_path` must be a regular file
    /// whose length matches the snapshot header's `ram_len` plus any plugged
    /// virtio-mem blocks in V3, V4, V5, or V6 snapshots. Any virtio-mem device in
    /// the snapshot is restored automatically with its original hotplug window
    /// and plugged blocks (loaded into private anonymous slots). V5 snapshots,
    /// and V6 snapshots with nested state, also carry per-vCPU nested KVM state;
    /// `config.nested_virtualization` must match the snapshot's nesting mode.
    /// V6 snapshots carry each x86 vCPU's optional guest shadow stack pointer
    /// (SSP) when its CPUID advertises CET SHSTK. In `MAP_PRIVATE` file-backed
    /// mode, because boot RAM pages are faulted on demand rather than pre-read,
    /// underlying I/O errors during later page faults occur at access time
    /// instead of being returned by `Vm::from_state`, and the backing inode
    /// must not be modified in place or truncated while any restored VM or any
    /// retained guest memory mapping remains live in the process address space
    /// (for example, if `unmap` fails or virtio worker shutdown times out and
    /// `Vm::drop` returns early); remove with `unlink` and replace with
    /// `rename`, otherwise unfaulted reads may observe corrupted data or raise
    /// `SIGBUS`.
    ///
    /// Call [`Self::run`] to install saved CPU and platform state, resume devices,
    /// and execute the guest. Reserve a pause through [`Self::control`] before
    /// running to hold guest entry and keep devices paused.
    pub fn from_state(
        state_path: impl AsRef<Path>,
        memory_path: impl AsRef<Path>,
        config: RestoreConfig,
        console: Box<dyn std::io::Write + Send>,
    ) -> Result<Self> {
        restore::from_paths(state_path.as_ref(), memory_path.as_ref(), config, console)
    }

    /// Imports a snapshot into a VM in `Created`, injecting pre-opened disk
    /// backends keyed by `DiskConfig::block_id` instead of opening paths.
    pub fn from_state_with_opened_disks(
        state_path: impl AsRef<Path>,
        memory_path: impl AsRef<Path>,
        config: RestoreConfig,
        console: Box<dyn std::io::Write + Send>,
        opened_disks: std::collections::HashMap<String, crate::OpenedDisk>,
    ) -> Result<Self> {
        restore::from_paths_with_opened_disks(
            state_path.as_ref(),
            memory_path.as_ref(),
            config,
            console,
            opened_disks,
        )
    }

    /// Test-only counterpart to [`Self::new_device_less`] for device-less
    /// snapshots.
    #[cfg(test)]
    pub(crate) fn from_state_device_less(
        state_path: impl AsRef<Path>,
        memory_path: impl AsRef<Path>,
    ) -> Result<Self> {
        restore::from_paths_device_less(state_path.as_ref(), memory_path.as_ref())
    }

    /// Test-only counterpart to [`Self::from_state_device_less`] pinning the
    /// restore backing mode so tests stay deterministic regardless of
    /// `BOXLITE_VMM_USE_THP`.
    #[cfg(test)]
    pub(crate) fn from_state_device_less_in_mode(
        state_path: impl AsRef<Path>,
        memory_path: impl AsRef<Path>,
        backing_mode: crate::memory::RestoreBackingMode,
    ) -> Result<Self> {
        restore::from_paths_device_less_in_mode(
            state_path.as_ref(),
            memory_path.as_ref(),
            backing_mode,
        )
    }

    /// Builds a KVM VM with an empty chipset and no console worker.
    /// Rejects userspace device configuration before opening KVM.
    #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
    pub(crate) fn new_device_less(config: VmConfig) -> Result<Self> {
        use crate::boot;

        config.validate_device_less()?;
        let prepared = boxlite_hypervisor::KvmVm::prepare()?;
        let (leaf, _) = boot::preflight(&config, &prepared)?;
        let vm = Self::build(
            config,
            move || boxlite_hypervisor::KvmVm::from_prepared(prepared),
            true,
            Nesting::Disabled,
            VirtioWorkers::new,
            move |ram, config| boot::prepare(ram, config, leaf).map(|setup| setup.boot_regs),
            |_, _, _, _| Ok(()),
        )?;
        debug_assert!(vm.chipset.as_ref().is_some_and(Chipset::is_empty));
        Ok(vm)
    }

    /// Validates `config` and preflights the boot layout and any hotplug window
    /// against KVM before spawning the console worker and building the VM.
    /// `devices::add_all` adds the legacy devices and one virtio-blk device
    /// per disk, taking each disk's virtio-mmio slot and naming it on the
    /// command line; `config.cmdline` must leave room for those arguments,
    /// about 35 bytes each, under `config::MAX_CMDLINE_BYTES`. The guest's
    /// COM1 output goes to `console` through a queue, so a slow sink never
    /// stalls the guest.
    pub fn new(config: VmConfig, console: Box<dyn std::io::Write + Send>) -> Result<Self> {
        use crate::{boot, devices::console::DEFAULT_QUEUE_BYTES};

        config.validate()?;
        let prepared = boxlite_hypervisor::KvmVm::prepare()?;
        let nesting = if config.nested_virtualization {
            crate::cpu_features::check_nested_virtualization(prepared.supported_cpuid())
                .map_err(Error::NestedVirtualization)?
        } else {
            Nesting::Disabled
        };
        let (leaf, hotplug_window) = boot::preflight(&config, &prepared)?;
        let (writer, worker) =
            ConsoleWorker::spawn(console, DEFAULT_QUEUE_BYTES).map_err(Error::SpawnConsole)?;
        let mut vm = Self::build(
            config,
            move || boxlite_hypervisor::KvmVm::from_prepared(prepared),
            true,
            nesting,
            VirtioWorkers::new,
            move |ram, config| boot::prepare(ram, config, leaf).map(|setup| setup.boot_regs),
            |chipset, ctx, config, host_vm| {
                crate::devices::add_all(chipset, ctx, config, writer, host_vm, hotplug_window)
            },
        )?;
        vm.console = Mutex::new(Some(worker));
        Ok(vm)
    }
}

impl<H: HostVm> Vm<H> {
    /// The low-level constructor tests use: like [`Self::with_devices`],
    /// without the mutable configuration.
    #[cfg(test)]
    pub(crate) fn with_backend(
        config: VmConfig,
        host_vm: impl FnOnce() -> boxlite_hypervisor::Result<H>,
        boot: impl FnOnce(&GuestRam, &VmConfig) -> Result<BootRegisters>,
        devices: impl FnOnce(&mut ChipsetBuilder, DeviceContext<'_>) -> Result<()>,
    ) -> Result<Self>
    where
        H: 'static,
    {
        Self::with_devices(config, host_vm, boot, |chipset, ctx, _, _| {
            devices(chipset, ctx)
        })
    }

    #[cfg(test)]
    pub(crate) fn with_devices(
        config: VmConfig,
        host_vm: impl FnOnce() -> boxlite_hypervisor::Result<H>,
        boot: impl FnOnce(&GuestRam, &VmConfig) -> Result<BootRegisters>,
        devices: impl FnOnce(
            &mut ChipsetBuilder,
            DeviceContext<'_>,
            &mut VmConfig,
            &Arc<H>,
        ) -> Result<()>,
    ) -> Result<Self>
    where
        H: 'static,
    {
        Self::build(
            config,
            host_vm,
            false,
            Nesting::Disabled,
            VirtioWorkers::new,
            boot,
            devices,
        )
    }

    /// Validates `config`, allocates the RAM layout, creates the host VM with
    /// `host_vm`, builds the chipset from the devices `devices` adds,
    /// registers every RAM range and writes the boot data with `boot`.
    /// `devices` also gets the guest memory, the virtio workers, the mutable
    /// configuration and the host VM. Invalid configuration fails before `host_vm`
    /// runs, and a chipset conflict before any RAM is registered.
    /// `fresh_vm` requires a newly created VM with no independent vCPUs.
    #[cfg_attr(
        not(any(test, all(target_os = "linux", target_arch = "x86_64"))),
        expect(
            dead_code,
            reason = "Only the Linux x86_64 Vm::new composes devices yet."
        )
    )]
    fn build(
        config: VmConfig,
        host_vm: impl FnOnce() -> boxlite_hypervisor::Result<H>,
        fresh_vm: bool,
        nesting: Nesting,
        create_workers: impl FnOnce(EventSender) -> std::io::Result<VirtioWorkers>,
        boot: impl FnOnce(&GuestRam, &VmConfig) -> Result<BootRegisters>,
        devices: impl FnOnce(
            &mut ChipsetBuilder,
            DeviceContext<'_>,
            &mut VmConfig,
            &Arc<H>,
        ) -> Result<()>,
    ) -> Result<Self>
    where
        H: 'static,
    {
        let mut config = config;
        config.validate()?;
        let ram = GuestRam::new(&ram_ranges(config.memory_mib))?;
        let mut vm = Self::with_ram(
            ram,
            config.vcpu_count,
            host_vm,
            fresh_vm,
            nesting,
            create_workers,
            |chipset, ctx, host_vm| devices(chipset, ctx, &mut config, host_vm),
        )?;
        // Device setup can adjust a fixed CPU count before the topology is built.
        if config.vcpu_count != vm.vcpu_count {
            if config.max_vcpus == vm.vcpu_count {
                config.max_vcpus = config.vcpu_count;
            }
            config.validate()?;
        }
        vm.vcpu_count = config.vcpu_count;
        #[cfg(target_arch = "x86_64")]
        {
            vm.control.max_vcpus = config.max_vcpus;
        }
        vm.boot_regs = boot(&vm.ram, &config)?;
        Ok(vm)
    }

    /// Builds a device-less VM around a validated image and a fresh host VM.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(crate) fn with_restored_ram(
        ram: GuestRam,
        machine: MachineState,
        create: impl FnOnce() -> boxlite_hypervisor::Result<H>,
    ) -> Result<Self>
    where
        H: 'static,
    {
        Self::with_restored_ram_with_devices(ram, machine, None, create, None, |_, _, _, _| {
            Ok(None)
        })
    }

    /// Builds a VM around a validated snapshot image, optional hotplug RAM,
    /// optional console worker, and device builder, restoring any saved device
    /// states in paused state.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(crate) fn with_restored_ram_with_devices(
        ram: GuestRam,
        mut machine: MachineState,
        restored_hotplug: Option<crate::hotplug::RestoredHotplug>,
        create: impl FnOnce() -> boxlite_hypervisor::Result<H>,
        console: Option<ConsoleWorker>,
        devices: impl FnOnce(
            &mut ChipsetBuilder,
            DeviceContext<'_>,
            &Arc<H>,
            Option<crate::hotplug::HotplugWindow>,
        ) -> Result<Option<crate::devices::mem::VirtioMemHandle<H>>>,
    ) -> Result<Self>
    where
        H: 'static,
    {
        let device_states = std::mem::take(&mut machine.devices);
        let hotplug_window = restored_hotplug
            .as_ref()
            .map(crate::hotplug::RestoredHotplug::window);
        let mut virtio_mem = None;
        let nesting = machine.nesting();
        let mut vm = Self::with_ram(
            ram,
            machine.granted,
            create,
            true,
            nesting,
            VirtioWorkers::new,
            |chipset, ctx, host_vm| {
                virtio_mem = devices(chipset, ctx, host_vm, hotplug_window)?;
                Ok(())
            },
        )?;
        vm.console = Mutex::new(console);
        if let Some(restored) = restored_hotplug {
            let mem = virtio_mem
                .as_ref()
                .and_then(std::sync::Weak::upgrade)
                .ok_or_else(|| {
                    Error::Snapshot(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "missing virtio-mem device for restored hotplug memory",
                    ))
                })?;
            mem.lock()
                .map_err(|_| {
                    Error::Snapshot(std::io::Error::other("virtio-mem device lock is poisoned"))
                })?
                .install_restored_memory(restored)
                .map_err(Error::Snapshot)?;
        }
        let chipset = vm.chipset.as_ref().expect("live VM has a chipset");
        if !chipset.is_empty() || !device_states.is_empty() {
            if !chipset.is_empty() {
                vm.workers
                    .as_ref()
                    .expect("live VM has virtio workers")
                    .pause()
                    .map_err(Error::from)?;
            }
            chipset.restore_state(device_states)?;
            if !chipset.is_empty() {
                vm.devices_paused = true;
            }
        }
        vm.control.max_vcpus = machine.vcpus.len() as u8;
        vm.restore = Some(Box::new(machine));
        Ok(vm)
    }

    /// Builds the chipset and registers the supplied RAM before the first run.
    fn with_ram(
        mut ram: GuestRam,
        vcpu_count: u8,
        host_vm: impl FnOnce() -> boxlite_hypervisor::Result<H>,
        fresh_vm: bool,
        nesting: Nesting,
        create_workers: impl FnOnce(EventSender) -> std::io::Result<VirtioWorkers>,
        devices: impl FnOnce(&mut ChipsetBuilder, DeviceContext<'_>, &Arc<H>) -> Result<()>,
    ) -> Result<Self>
    where
        H: 'static,
    {
        let events = EventLoop::new().map_err(Error::EventLoop)?;
        let sender = events.sender();
        let host_vm = Arc::new(host_vm()?);
        // No worker thread starts before a virtio device activates, so an
        // early return leaves nothing running.
        let workers = create_workers(sender.clone()).map_err(Error::VirtioWorker)?;
        let mut chipset = ChipsetBuilder::new(host_vm.clone(), sender.clone());
        let mut controls = ControlRegistry::default();
        devices(
            &mut chipset,
            DeviceContext {
                memory: ram.memory(),
                workers: &workers,
                controls: &mut controls,
            },
            &host_vm,
        )?;
        let chipset = chipset.build()?;
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let can_snapshot = chipset.supports_snapshot();
        // Public VM constructors and chipset inspection are Linux x86_64-only.
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        let can_snapshot = false;
        if let Err(error) = ram.map(&*host_vm) {
            drop(chipset);
            drop(workers);
            if fresh_vm && let Some(host_vm) = Arc::into_inner(host_vm) {
                drop(host_vm);
                // SAFETY: The fresh host VM has closed and no vCPUs or virtio
                // workers have started.
                unsafe { ram.release_after_vm_close() };
            }
            return Err(error);
        }

        let lifecycle = Arc::new(Lifecycle::with_nesting(
            sender.clone(),
            can_snapshot,
            nesting,
        ));
        Ok(Self {
            chipset: Some(chipset),
            workers: Some(workers),
            console: Mutex::new(None),
            events: Mutex::new(events),
            control: controls.finish(Arc::clone(&lifecycle)),
            lifecycle,
            devices_paused: false,
            sender,
            boot_regs: BootRegisters::default(),
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            restore: None,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            post_gate_release_hook: Mutex::new(None),
            vcpu_count,
            fresh_vm,
            host_vm: Some(host_vm),
            ram,
        })
    }

    /// Registers a one-shot hook executed immediately after snapshot restore
    /// completes startup and releases the vCPU entry gate.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub fn set_post_gate_release_hook(&mut self, hook: Box<dyn FnOnce() + Send>) {
        *self
            .post_gate_release_hook
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner) = Some(hook);
    }

    /// A handle that stops this VM from another thread, even before
    /// [`run`](Self::run) starts.
    pub fn stop_handle(&self) -> StopHandle {
        StopHandle(Arc::clone(&self.lifecycle))
    }

    /// Controls the VM from another thread.
    pub fn control(&self) -> VmControl {
        self.control.clone()
    }

    #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
    pub(crate) fn lifecycle(&self) -> &Arc<Lifecycle> {
        &self.lifecycle
    }

    #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
    pub(crate) fn ram(&self) -> &GuestRam {
        &self.ram
    }
}

#[cfg(target_arch = "x86_64")]
impl<H: boxlite_hypervisor::X86Vm> Vm<H> {
    fn run_vcpus(&mut self) -> Result<VmExit> {
        use std::thread;

        use crate::{
            events::Event,
            lifecycle::DriveAction,
            vcpu::{Startup, VcpuRun, Workers},
        };

        let host_vm = self.host_vm.as_deref().expect("live VM has a host VM");
        let exit_from_event = |event| match event {
            Event::StopRequested => Ok(VmExit::StopRequested),
            Event::GuestShutdown => Ok(VmExit::GuestShutdown),
            Event::GuestReset => Ok(VmExit::GuestReset),
            Event::VcpuFailed(error) | Event::DeviceFailed(error) => Err(error),
        };
        let events = self
            .events
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        let startup = Startup::Boot(&self.boot_regs, self.lifecycle.nesting);
        #[cfg(target_os = "linux")]
        let startup = self.restore.as_deref().map_or(startup, Startup::Restore);
        #[cfg(target_os = "linux")]
        if let Startup::Restore(machine) = startup
            && let Err(error) = install_platform(|| host_vm.restore_before_vcpus(&machine.platform))
        {
            self.sender.send(Event::VcpuFailed(error));
            let event = events
                .wait(Some(std::time::Duration::ZERO))
                .map_err(Error::EventLoop)?
                .expect("platform restore failure queued a terminal event");
            return exit_from_event(event);
        }

        self.fresh_vm = false;
        let vcpus = Workers {
            host_vm,
            boot_count: self.vcpu_count,
            max_vcpus: self.control.max_vcpus,
            startup,
            chipset: self.chipset.as_ref().expect("live VM has a chipset"),
            sender: &self.sender,
            lifecycle: &self.lifecycle,
        };
        let event = thread::scope(|scope| {
            let mut workers = VcpuRun::new(&vcpus);
            if let Err(error) = workers.spawn_boot(scope) {
                vcpus.sender.send(Event::VcpuFailed(error));
            }
            let mut devices_paused = self.devices_paused;
            loop {
                if let Some(event) = events
                    .wait(Some(workers.interval()))
                    .map_err(Error::EventLoop)?
                {
                    break Ok::<_, Error>(event);
                }
                let action = workers.drive(scope, || {
                    #[cfg(target_os = "linux")]
                    if let Startup::Restore(machine) = vcpus.startup {
                        install_platform(|| host_vm.restore_after_vcpus(&machine.platform))?;
                        if self.lifecycle.can_resume_at_startup() {
                            let workers =
                                self.workers.as_ref().expect("live VM has virtio workers");
                            resume_devices_if_needed(&mut devices_paused, workers, vcpus.chipset)?;
                        }
                    }
                    Ok(())
                });
                #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
                if matches!(vcpus.startup, Startup::Restore(_))
                    && self.lifecycle.startup_phase() == crate::lifecycle::StartupPhase::Checkpoint
                    && let Some(hook) = self
                        .post_gate_release_hook
                        .get_mut()
                        .unwrap_or_else(PoisonError::into_inner)
                        .take()
                {
                    hook();
                }
                match action {
                    DriveAction::Idle | DriveAction::KickVcpus => {}
                    DriveAction::PauseDevices(epoch) => {
                        let workers = self.workers.as_ref().expect("live VM has virtio workers");
                        match pause_devices_if_needed(&mut devices_paused, workers, vcpus.chipset) {
                            Ok(()) => self.lifecycle.complete_pause(epoch),
                            Err(error) => {
                                if !vcpus.sender.is_stopping() {
                                    vcpus.sender.send(Event::DeviceFailed(error));
                                }
                            }
                        }
                    }
                    DriveAction::ResumeDevices(epoch) => {
                        let workers = self.workers.as_ref().expect("live VM has virtio workers");
                        match resume_devices_if_needed(&mut devices_paused, workers, vcpus.chipset)
                        {
                            Ok(()) => self.lifecycle.complete_resume(epoch),
                            Err(error) => {
                                if !vcpus.sender.is_stopping() {
                                    vcpus.sender.send(Event::DeviceFailed(error));
                                }
                            }
                        }
                    }
                }
                #[cfg(target_os = "linux")]
                export::drive(&vcpus, &mut workers, &self.ram);
            }
        })?;
        exit_from_event(event)
    }

    /// Runs every granted vCPU on its own thread until the first event ends the VM,
    /// stops and joins them all, shuts the virtio workers down, and returns
    /// how the VM ended. Workers that do not shut down fail a run that
    /// otherwise ended cleanly. A VM runs once; a second call fails with
    /// [`Error::AlreadyRan`].
    pub fn run(&mut self) -> Result<VmExit> {
        let ended = if self.lifecycle.begin_run()? {
            self.run_vcpus()
        } else {
            Ok(VmExit::StopRequested)
        };

        // No vCPU notifies a queue any more. Stop the virtio devices before the
        // console finishes, so a device's last output still reaches the sink.
        self.control.close_memory();
        let workers = self.workers.as_ref().expect("live VM has virtio workers");
        let shutdown = workers.shutdown();
        let console = self
            .console
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(console) = console {
            console.finish();
            let dropped = console.dropped_bytes();
            if dropped > 0 {
                tracing::warn!(dropped, "dropped guest console output");
            }
        }
        if !matches!(&shutdown, Err(ShutdownError::Join(_))) {
            self.lifecycle.mark_exited();
        }
        // The error that ended the VM stays the one the caller sees.
        match (ended, shutdown.map_err(Error::from)) {
            (ended, Ok(())) => ended,
            (Ok(exit), Err(error)) => {
                tracing::warn!(?exit, "the VM ended, but virtio shutdown failed");
                Err(error)
            }
            (Err(ended), Err(error)) => {
                tracing::warn!(%error, "virtio shutdown failed");
                Err(ended)
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
fn pause_devices_if_needed(
    devices_paused: &mut bool,
    workers: &VirtioWorkers,
    chipset: &Chipset,
) -> Result<()> {
    if *devices_paused {
        return Ok(());
    }
    workers.pause().map_err(Error::from)?;
    if let Err(error) = chipset.pause_devices() {
        let _ = workers.resume();
        return Err(error);
    }
    *devices_paused = true;
    Ok(())
}

#[cfg(target_arch = "x86_64")]
fn resume_devices_if_needed(
    devices_paused: &mut bool,
    workers: &VirtioWorkers,
    chipset: &Chipset,
) -> Result<()> {
    if !*devices_paused {
        return Ok(());
    }
    chipset.resume_devices()?;
    workers.resume().map_err(Error::from)?;
    *devices_paused = false;
    Ok(())
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn install_platform(restore: impl FnOnce() -> boxlite_hypervisor::Result<()>) -> Result<()> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(restore))
        .map_err(|_| Error::Snapshot(std::io::Error::other("platform restore panicked")))??;
    Ok(())
}

impl<H: HostVm> Drop for Vm<H> {
    fn drop(&mut self) {
        self.control.close_memory();
        // A device event that outlived the shutdown may still touch guest
        // RAM, so the registrations stay and `GuestRam` leaks the backing.
        let workers = self.workers.as_ref().expect("live VM has virtio workers");
        let shutdown = workers.shutdown();
        drop(
            self.console
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner)
                .take(),
        );
        if let Err(ShutdownError::Join(error)) = shutdown {
            tracing::warn!(%error, "the virtio workers did not stop; leaking guest RAM");
            self.lifecycle.mark_exited();
            return;
        }
        // Quiesce failure after joining cannot leave a live callback.
        let host_vm = self.host_vm.as_deref().expect("live VM has a host VM");
        if let Err(error) = self.ram.unmap(host_vm) {
            tracing::warn!(
                %error,
                cause = ?std::error::Error::source(&error),
                "failed to unmap guest RAM"
            );
        }
        if self.fresh_vm {
            drop(self.chipset.take());
            drop(self.workers.take());
            let host_vm = self.host_vm.take().expect("live VM has a host VM");
            if let Some(host_vm) = Arc::into_inner(host_vm) {
                drop(host_vm);
                // SAFETY: The fresh host VM has closed, no vCPUs started,
                // and the virtio workers have stopped.
                unsafe { self.ram.release_after_vm_close() };
            }
        }
        self.lifecycle.mark_exited();
    }
}

// The file lives under `tests/` so the suite stays out of the crate's counted
// source; it is still a unit-test module with access to crate-private items.
#[cfg(test)]
#[path = "../tests/vm/mod.rs"]
mod tests;

#[cfg(all(test, target_arch = "x86_64"))]
#[path = "../tests/control/mod.rs"]
mod control_tests;
