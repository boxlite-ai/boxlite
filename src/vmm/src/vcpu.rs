// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! vCPU workers and their guest-entry checkpoints.

#[cfg(target_arch = "x86_64")]
use std::{
    panic::{self, AssertUnwindSafe},
    sync::mpsc::SyncSender,
};

use boxlite_hypervisor::{IoCompletion, Vcpu, VcpuExit};
#[cfg(target_arch = "x86_64")]
use boxlite_hypervisor::{X86BootRegisters, X86Vcpu, X86Vm};

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use crate::snapshot::state::{MachineState, VcpuRecord};
use crate::{
    chipset::Chipset,
    error::{Error, Result},
    events::Event,
};
#[cfg(target_arch = "x86_64")]
use crate::{
    cpu_features::{BOOT_MSRS, vcpu_cpuid},
    events::EventSender,
    lifecycle::Lifecycle,
};

#[cfg(target_arch = "x86_64")]
mod driver;
#[cfg(target_arch = "x86_64")]
pub(crate) use driver::VcpuRun;

#[cfg(target_arch = "x86_64")]
type Kick<H> = <<H as boxlite_hypervisor::Vm>::Vcpu as Vcpu>::Handle;

#[cfg(target_arch = "x86_64")]
pub(crate) enum Startup<'a> {
    Boot(&'a X86BootRegisters, crate::lifecycle::Nesting),
    #[cfg(target_os = "linux")]
    Restore(&'a MachineState),
}

/// Resources borrowed by boot workers.
#[cfg(target_arch = "x86_64")]
pub(crate) struct Workers<'a, H: X86Vm> {
    pub(crate) host_vm: &'a H,
    pub(crate) boot_count: u8,
    pub(crate) startup: Startup<'a>,
    pub(crate) chipset: &'a Chipset,
    pub(crate) sender: &'a EventSender,
    pub(crate) lifecycle: &'a Lifecycle,
}

#[cfg(target_arch = "x86_64")]
impl<H: X86Vm> Workers<'_, H> {
    fn boot(&self, id: u8, ready: SyncSender<Kick<H>>) {
        let vcpu = match catch_panic(id, || self.configure(id)) {
            Ok(vcpu) => vcpu,
            Err(error) => return self.terminal(Event::VcpuFailed(error)),
        };
        let registered = match self.publish_ready(id, &vcpu, ready) {
            Ok(registered) => registered,
            Err(error) => return self.terminal(Event::VcpuFailed(error)),
        };
        if !registered || !self.lifecycle.wait_for_startup() || self.sender.is_stopping() {
            return;
        }
        self.execute(vcpu, id)
    }

    fn publish_ready(&self, id: u8, vcpu: &H::Vcpu, ready: SyncSender<Kick<H>>) -> Result<bool> {
        catch_panic(id, || {
            let registered = ready.try_send(vcpu.handle()).is_ok();
            self.sender.wake();
            Ok(registered)
        })
    }

    fn configure(&self, id: u8) -> Result<H::Vcpu> {
        let mut vcpu = self.host_vm.create_vcpu(id.into())?;
        match self.startup {
            Startup::Boot(regs, nesting) => {
                let cpuid =
                    vcpu_cpuid(self.host_vm.supported_cpuid(), id, self.boot_count, nesting);
                vcpu.set_cpu_features(&cpuid, &BOOT_MSRS)?;
                // The other vCPUs wait in their reset state for INIT and SIPI.
                if id == 0 {
                    vcpu.set_boot_registers(regs)?;
                }
            }
            #[cfg(target_os = "linux")]
            Startup::Restore(machine) => {
                let record = &machine.vcpus[usize::from(id)];
                vcpu.restore_state(&record.state)?;
                match vcpu.notify_guest_stopped() {
                    Err(boxlite_hypervisor::Error::ConfigureVcpu { source, .. })
                        if source.kind() == std::io::ErrorKind::Unsupported => {}
                    result => result?,
                }
            }
        }
        Ok(vcpu)
    }

    fn execute(&self, mut vcpu: H::Vcpu, id: u8) {
        let outcome = catch_panic(id, || {
            loop {
                #[cfg(target_os = "linux")]
                let checkpoint = self
                    .lifecycle
                    .checkpoint_with_capture(id, &mut vcpu, |vcpu| {
                        pause_vcpu(self.chipset, vcpu, id)
                    });
                #[cfg(not(target_os = "linux"))]
                let checkpoint = self
                    .lifecycle
                    .checkpoint(id, || pause_vcpu(self.chipset, &mut vcpu, id));
                if let Some(event) = checkpoint? {
                    return Ok(Some(event));
                }
                if self.sender.is_stopping() {
                    complete_pending_io(self.chipset, &mut vcpu, id)?;
                    return Ok(None);
                }
                if let Some(event) = handle_exit(self.chipset, id, vcpu.run()?)? {
                    return Ok(Some(event));
                }
            }
        });
        match outcome {
            Ok(Some(event)) => self.terminal(event),
            Ok(None) => {}
            Err(error) => self.terminal(Event::VcpuFailed(error)),
        }
    }

    fn terminal(&self, event: Event) {
        self.sender.send(event);
    }
}

#[cfg(target_arch = "x86_64")]
fn catch_panic<T>(id: u8, f: impl FnOnce() -> Result<T>) -> Result<T> {
    panic::catch_unwind(AssertUnwindSafe(f))
        .unwrap_or_else(|_| Err(Error::VcpuPanicked { vcpu: id.into() }))
}

pub(crate) fn handle_exit(chipset: &Chipset, id: u8, exit: VcpuExit<'_>) -> Result<Option<Event>> {
    match chipset.dispatch(exit) {
        None | Some(VcpuExit::Interrupted) => Ok(None),
        Some(VcpuExit::Shutdown) => Ok(Some(Event::GuestShutdown)),
        Some(VcpuExit::Reset) => Ok(Some(Event::GuestReset)),
        Some(exit) => Err(Error::UnexpectedExit {
            vcpu: id.into(),
            exit: format!("{exit:?}"),
        }),
    }
}

pub(crate) fn complete_pending_io(
    chipset: &Chipset,
    vcpu: &mut impl Vcpu,
    id: u8,
) -> Result<Option<Event>> {
    while let IoCompletion::Exit(exit) = vcpu.complete_pending_io()? {
        if let Some(event) = handle_exit(chipset, id, exit)? {
            return Ok(Some(event));
        }
    }
    Ok(None)
}

pub(crate) fn pause_vcpu(chipset: &Chipset, vcpu: &mut impl Vcpu, id: u8) -> Result<Option<Event>> {
    if let Some(event) = complete_pending_io(chipset, vcpu, id)? {
        return Ok(Some(event));
    }
    match vcpu.notify_guest_stopped() {
        Err(boxlite_hypervisor::Error::ConfigureVcpu { source, .. })
            if source.kind() == std::io::ErrorKind::Unsupported => {}
        result => result?,
    }
    Ok(None)
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(crate) fn capture(vcpu: &mut impl X86Vcpu, id: u8) -> Result<VcpuRecord> {
    let state = vcpu.save_state()?;
    Ok(VcpuRecord { id, state })
}
