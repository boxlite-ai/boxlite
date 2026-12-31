// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! vCPU workers and their guest-entry checkpoints.

#[cfg(target_arch = "x86_64")]
use std::{
    panic::{self, AssertUnwindSafe},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, SyncSender},
    },
};

use boxlite_hypervisor::{IoCompletion, Vcpu, VcpuExit};
#[cfg(target_arch = "x86_64")]
use boxlite_hypervisor::{X86BootRegisters, X86DetachedVcpu, X86Vcpu, X86Vm};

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
type Detached<H> = Box<dyn X86DetachedVcpu<Vcpu = <H as boxlite_hypervisor::Vm>::Vcpu>>;
#[cfg(target_arch = "x86_64")]
type Kick<H> = <<H as boxlite_hypervisor::Vm>::Vcpu as Vcpu>::Handle;

#[cfg(target_arch = "x86_64")]
enum WorkerOutput<H: X86Vm> {
    Stopped,
    Detached(Detached<H>, Result<()>),
    Failed(Error),
}

#[cfg(target_arch = "x86_64")]
pub(crate) enum Startup<'a> {
    Boot(&'a X86BootRegisters, crate::lifecycle::Nesting),
    #[cfg(target_os = "linux")]
    Restore(&'a MachineState),
}

/// Resources borrowed by boot workers and later grants.
#[cfg(target_arch = "x86_64")]
pub(crate) struct Workers<'a, H: X86Vm> {
    pub(crate) host_vm: &'a H,
    pub(crate) boot_count: u8,
    pub(crate) max_vcpus: u8,
    pub(crate) startup: Startup<'a>,
    pub(crate) chipset: &'a Chipset,
    pub(crate) sender: &'a EventSender,
    pub(crate) lifecycle: &'a Lifecycle,
}

#[cfg(target_arch = "x86_64")]
impl<H: X86Vm> Workers<'_, H> {
    fn boot(
        &self,
        id: u8,
        ready: SyncSender<Kick<H>>,
        retire: &AtomicBool,
        detached_done: Option<&AtomicBool>,
    ) -> WorkerOutput<H> {
        let vcpu = match catch_panic(id, || self.configure(id)) {
            Ok(vcpu) => vcpu,
            Err(error) => return self.terminal(Event::VcpuFailed(error)),
        };
        let surplus = id >= self.boot_count;
        let registered = match catch_panic(id, || Ok(ready.try_send(vcpu.handle()).is_ok())) {
            Ok(registered) => registered,
            Err(error) => return self.terminal(Event::VcpuFailed(error)),
        };
        self.sender.wake();
        if !registered || !self.lifecycle.wait_for_startup(surplus) || self.sender.is_stopping() {
            return WorkerOutput::Stopped;
        }
        if surplus {
            let output = match catch_panic(id, || self.detach(vcpu, id, false)) {
                Ok(output) => output,
                Err(error) => self.terminal(Event::VcpuFailed(error)),
            };
            if let Some(done) = detached_done {
                done.store(true, Ordering::Release);
            }
            self.sender.wake();
            output
        } else {
            self.execute(vcpu, id, retire)
        }
    }

    fn grant(
        &self,
        id: u8,
        handoff: Receiver<Detached<H>>,
        ready: SyncSender<Kick<H>>,
        retire: &AtomicBool,
    ) -> WorkerOutput<H> {
        let Ok(vcpu) = handoff.recv() else {
            return WorkerOutput::Stopped;
        };
        if self.sender.is_stopping() {
            return WorkerOutput::Detached(vcpu, Ok(()));
        }
        let vcpu = match catch_panic(id, || Ok(vcpu.bind()?)) {
            Ok(vcpu) => vcpu,
            Err(error) => return WorkerOutput::Failed(error),
        };
        let registered = match catch_panic(id, || Ok(ready.send(vcpu.handle()).is_ok())) {
            Ok(registered) => registered,
            Err(error) => return WorkerOutput::Failed(error),
        };
        if !registered || !self.sender.try_commit_control() {
            return catch_panic(id, || self.detach(vcpu, id, false))
                .unwrap_or_else(WorkerOutput::Failed);
        }
        self.execute(vcpu, id, retire)
    }

    fn configure(&self, id: u8) -> Result<H::Vcpu> {
        let mut vcpu = self.host_vm.create_vcpu(id.into())?;
        match self.startup {
            Startup::Boot(regs, nesting) => {
                let cpuid = vcpu_cpuid(
                    self.host_vm.supported_cpuid(),
                    id,
                    self.max_vcpus,
                    nesting,
                    self.host_vm.supports_shstk_snapshot(),
                );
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

    fn execute(&self, mut vcpu: H::Vcpu, id: u8, retire: &AtomicBool) -> WorkerOutput<H> {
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
                    return Ok(self.terminal(event));
                }
                let stopping = self.sender.is_stopping();
                if stopping || retire.load(Ordering::SeqCst) {
                    let event = complete_pending_io(self.chipset, &mut vcpu, id)?;
                    if stopping || self.sender.is_stopping() {
                        return Ok(WorkerOutput::Stopped);
                    }
                    if let Some(event) = event {
                        return Ok(self.terminal(event));
                    }
                    return Ok(self
                        .detach(vcpu, id, true)
                        .unwrap_or_else(WorkerOutput::Failed));
                }
                if let Some(event) = handle_exit(self.chipset, id, vcpu.run()?)? {
                    return Ok(self.terminal(event));
                }
            }
        });
        match outcome {
            Ok(output) => output,
            Err(error) => self.terminal(Event::VcpuFailed(error)),
        }
    }

    fn detach(&self, vcpu: H::Vcpu, id: u8, check_quiescent: bool) -> Result<WorkerOutput<H>> {
        let detached = vcpu.detach().map_err(|(_vcpu, error)| Error::from(error))?;
        let result = if check_quiescent {
            detached
                .is_quiescent()
                .map(|quiescent| {
                    if !quiescent {
                        tracing::warn!(
                            vcpu = id,
                            "retired a vCPU with an unexpected execution state"
                        );
                    }
                })
                .map_err(Error::from)
        } else {
            Ok(())
        };
        Ok(WorkerOutput::Detached(detached, result))
    }

    fn terminal(&self, event: Event) -> WorkerOutput<H> {
        self.sender.send(event);
        WorkerOutput::Stopped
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
