// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

use std::{
    io::ErrorKind,
    mem,
    panic::{self, AssertUnwindSafe},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver},
    },
    thread::{self, Builder, Scope, ScopedJoinHandle},
    time::Duration,
};

use boxlite_hypervisor::{VcpuHandle, X86Vm};

use super::{Detached, Kick, WorkerOutput, Workers};
#[cfg(target_os = "linux")]
use crate::snapshot::state::VcpuRecord;
use crate::{
    Error, Result,
    config::cpu_mask,
    control::CpuOperation,
    events::{Event, RECHECK},
    lifecycle::{DriveAction, StartupPhase, VmStatus},
};

const KICK_RETRY: Duration = Duration::from_millis(10);

enum Slot<'scope, H: X86Vm> {
    Detached(Detached<H>),
    Attached(Worker<'scope, H>),
    Unavailable,
}

struct Worker<'scope, H: X86Vm> {
    thread: ScopedJoinHandle<'scope, WorkerOutput<H>>,
    ready: Option<Receiver<Kick<H>>>,
    kick: Option<Kick<H>>,
    retire: Arc<AtomicBool>,
    detached_done: Option<Arc<AtomicBool>>,
}

impl<H: X86Vm> Worker<'_, H> {
    fn register_kick(&mut self) {
        if let Some(ready) = &self.ready
            && let Ok(kick) = ready.try_recv()
        {
            self.kick = Some(kick);
            self.ready = None;
        }
    }

    fn is_detached_ready(&self) -> bool {
        self.thread.is_finished()
            || self
                .detached_done
                .as_ref()
                .is_some_and(|done| done.load(Ordering::Acquire))
    }

    fn join(self, id: u8) -> Result<WorkerOutput<H>> {
        self.thread
            .join()
            .map_err(|_| Error::VcpuPanicked { vcpu: id.into() })
    }
}

/// Owns the vCPU workers on the VM run thread.
pub(crate) struct VcpuRun<'scope, 'env: 'scope, H: X86Vm> {
    vcpus: &'env Workers<'env, H>,
    slots: Vec<Slot<'scope, H>>,
    // After startup the settled grants are exactly the IDs below current.
    current: u8,
    pending_pause_kicks: u64,
}

impl<'scope, 'env: 'scope, H: X86Vm> VcpuRun<'scope, 'env, H> {
    pub(crate) fn new(vcpus: &'env Workers<'env, H>) -> Self {
        Self {
            vcpus,
            slots: (0..vcpus.max_vcpus).map(|_| Slot::Unavailable).collect(),
            current: vcpus.boot_count,
            pending_pause_kicks: 0,
        }
    }

    pub(crate) fn spawn_boot(&mut self, scope: &'scope Scope<'scope, 'env>) -> Result<()> {
        for id in 0..self.vcpus.max_vcpus {
            let vcpus = self.vcpus;
            let retire = Arc::new(AtomicBool::new(false));
            let worker_retire = Arc::clone(&retire);
            let detached_done =
                (id >= self.vcpus.boot_count).then(|| Arc::new(AtomicBool::new(false)));
            let worker_detached_done = detached_done.clone();
            let (ready, notification) = mpsc::sync_channel(1);
            let thread = spawn(scope, id, move || {
                vcpus.boot(id, ready, &worker_retire, worker_detached_done.as_deref())
            })?;
            self.slots[usize::from(id)] = Slot::Attached(Worker {
                thread,
                ready: Some(notification),
                kick: None,
                retire,
                detached_done,
            });
        }
        Ok(())
    }

    pub(crate) fn interval(&self) -> Duration {
        if self.vcpus.lifecycle.startup_phase() != StartupPhase::Checkpoint
            || self.pending_pause_kicks != 0
        {
            KICK_RETRY
        } else {
            RECHECK
        }
    }

    pub(crate) fn drive(
        &mut self,
        scope: &'scope Scope<'scope, 'env>,
        before_entry: impl FnOnce() -> Result<()>,
    ) -> DriveAction {
        if self.vcpus.sender.is_stopping() {
            return DriveAction::Idle;
        }
        let starting = self.vcpus.lifecycle.startup_phase() != StartupPhase::Checkpoint;
        let participants = if starting {
            for slot in &mut self.slots {
                if let Slot::Attached(worker) = slot {
                    worker.register_kick();
                }
            }
            // A pause during setup waits for every boot worker, including
            // those that have yet to register their kick handle.
            cpu_mask(self.vcpus.boot_count)
        } else {
            self.drive_cpu(scope);
            self.attached_mask()
        };
        let action = self.vcpus.lifecycle.poll_drive(participants);
        if action == DriveAction::KickVcpus {
            self.pending_pause_kicks = self.attached_mask() & participants;
        }
        if self.pending_pause_kicks != 0 {
            if self.vcpus.lifecycle.status() == VmStatus::Pausing
                && !self.vcpus.sender.is_stopping()
            {
                self.pending_pause_kicks = self.kick_mask(self.pending_pause_kicks);
            } else {
                self.pending_pause_kicks = 0;
            }
        }
        if starting
            && !self.vcpus.sender.is_stopping()
            && let Err(error) = self.drive_startup(before_entry)
        {
            self.vcpus.sender.send(Event::VcpuFailed(error));
        }
        action
    }

    fn drive_startup(&mut self, before_entry: impl FnOnce() -> Result<()>) -> Result<()> {
        if self.vcpus.lifecycle.startup_phase() == StartupPhase::Configuring {
            if self.attached_mask() != cpu_mask(self.vcpus.max_vcpus) {
                return Ok(());
            }
            self.vcpus.lifecycle.release_surplus();
        }

        for id in self.vcpus.boot_count..self.vcpus.max_vcpus {
            let slot = &mut self.slots[usize::from(id)];
            if matches!(slot, Slot::Attached(worker) if worker.is_detached_ready()) {
                let Slot::Attached(worker) = mem::replace(slot, Slot::Unavailable) else {
                    unreachable!("the finished worker is attached");
                };
                match worker.join(id)? {
                    WorkerOutput::Detached(detached, result) => {
                        *slot = Slot::Detached(detached);
                        result?;
                    }
                    WorkerOutput::Failed(error) => return Err(error),
                    WorkerOutput::Stopped if self.vcpus.sender.is_stopping() => return Ok(()),
                    WorkerOutput::Stopped => return Err(Error::VcpuNotParked { vcpu: id.into() }),
                }
            }
        }

        if self.all_parked_from(self.vcpus.boot_count) {
            before_entry()?;
            self.vcpus.lifecycle.finish_startup();
        }
        Ok(())
    }

    fn drive_cpu(&mut self, scope: &'scope Scope<'scope, 'env>) {
        let result = match self.vcpus.lifecycle.cpu_operation() {
            Some(CpuOperation::Query) => Ok(self.current),
            Some(CpuOperation::Resize(target)) => self.resize(scope, target),
            None => return,
        };
        if self.vcpus.sender.is_stopping()
            || (result.is_ok() && !self.vcpus.sender.try_commit_control())
        {
            return;
        }
        self.vcpus.lifecycle.finish_cpu(result);
    }

    fn resize(&mut self, scope: &'scope Scope<'scope, 'env>, target: u8) -> Result<u8> {
        debug_assert_eq!(self.attached_mask(), cpu_mask(self.current));
        let original = self.current;
        while self.current < target {
            if self.vcpus.sender.is_stopping() {
                return Err(Error::VmNotRunning);
            }
            if let Err(error) = self.grant(scope) {
                self.shrink_to(original)?;
                return Err(error);
            }
        }
        self.shrink_to(target)?;
        Ok(target)
    }

    fn grant(&mut self, scope: &'scope Scope<'scope, 'env>) -> Result<()> {
        let id = self.current;
        let slot = &mut self.slots[usize::from(id)];
        if !matches!(slot, Slot::Detached(_)) {
            return Err(Error::VcpuNotParked { vcpu: id.into() });
        }
        let (handoff, receive_vcpu) = mpsc::sync_channel(1);
        // A successful send means the driver has accepted the kick handle.
        let (ready, notification) = mpsc::sync_channel(0);
        let retire = Arc::new(AtomicBool::new(false));
        let worker_retire = Arc::clone(&retire);
        let vcpus = self.vcpus;
        let thread = spawn(scope, id, move || {
            vcpus.grant(id, receive_vcpu, ready, &worker_retire)
        })?;

        let Slot::Detached(detached) = mem::replace(slot, Slot::Unavailable) else {
            unreachable!("the vCPU is detached");
        };
        let mut worker = Worker {
            thread,
            ready: None,
            kick: None,
            retire,
            detached_done: None,
        };
        if let Err(mpsc::SendError(detached)) = handoff.send(detached) {
            *slot = Slot::Detached(detached);
        }

        let vcpu = u32::from(id);
        loop {
            if self.vcpus.sender.is_stopping() {
                return Err(Error::VmNotRunning);
            }
            match notification.recv_timeout(KICK_RETRY) {
                Ok(kick) => {
                    worker.kick = Some(kick);
                    break;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    self.collect(id, worker)?;
                    return Err(Error::VcpuNotRunning { vcpu });
                }
            }
        }
        self.slots[usize::from(id)] = Slot::Attached(worker);
        self.current += 1;
        Ok(())
    }

    fn shrink_to(&mut self, target: u8) -> Result<()> {
        while self.current > target {
            if self.vcpus.sender.is_stopping() {
                return Err(Error::VmNotRunning);
            }
            let id = self.current - 1;
            let Slot::Attached(worker) = &self.slots[usize::from(id)] else {
                unreachable!("the worker is attached");
            };
            worker.retire.store(true, Ordering::SeqCst);
            self.wait_for_exit(id, worker)?;
            let Slot::Attached(worker) =
                mem::replace(&mut self.slots[usize::from(id)], Slot::Unavailable)
            else {
                unreachable!("the worker is attached");
            };
            self.collect(id, worker)
                .map_err(|error| Error::VcpuResizeUnsettled(Box::new(error)))?;
        }
        Ok(())
    }

    fn wait_for_exit(&self, id: u8, worker: &Worker<'scope, H>) -> Result<()> {
        let mut pending = 1u64 << id;
        let mut delay = Duration::from_micros(50);
        while !worker.thread.is_finished() {
            if pending != 0 {
                pending = self.kick_mask(pending);
            }
            // A terminal event leaves the worker in its slot for shutdown.
            if self.vcpus.sender.is_stopping() {
                return Err(Error::VmNotRunning);
            }
            thread::sleep(delay);
            delay = (delay * 2).min(KICK_RETRY);
        }
        Ok(())
    }

    fn collect(&mut self, id: u8, worker: Worker<'scope, H>) -> Result<()> {
        let output = worker.join(id);
        // A failed grant is at current, a retiring worker is at current - 1.
        self.current = id;
        match output? {
            WorkerOutput::Detached(detached, result) => {
                self.slots[usize::from(id)] = Slot::Detached(detached);
                result
            }
            WorkerOutput::Stopped => Err(Error::VcpuNotRunning { vcpu: id.into() }),
            WorkerOutput::Failed(error) => Err(error),
        }
    }

    fn all_parked_from(&self, first: u8) -> bool {
        self.slots[usize::from(first)..]
            .iter()
            .all(|slot| matches!(slot, Slot::Detached(_)))
    }

    /// A count can represent the grant only if the workers cover exactly the
    /// lowest IDs. The export command keeps this partition fixed across replies.
    #[cfg(target_os = "linux")]
    pub(crate) fn can_capture(&self, paused: u64) -> bool {
        paused == cpu_mask(self.current)
            && paused == self.attached_mask()
            && self.all_parked_from(self.current)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn capture_parked(&mut self, records: &mut Vec<VcpuRecord>) -> Result<()> {
        for id in self.current..self.vcpus.max_vcpus {
            if self.vcpus.sender.is_stopping() {
                return Err(crate::lifecycle::export_terminated());
            }
            let Slot::Detached(cpu) = &mut self.slots[usize::from(id)] else {
                return Err(Error::VcpuNotParked { vcpu: id.into() });
            };
            records.push(VcpuRecord {
                id,
                state: cpu.save_state()?,
            });
        }
        Ok(())
    }

    fn attached_mask(&self) -> u64 {
        self.slots.iter().enumerate().fold(0, |mask, (id, slot)| {
            if matches!(slot, Slot::Attached(Worker { kick: Some(_), .. })) {
                mask | (1 << id)
            } else {
                mask
            }
        })
    }

    /// Return the CPUs that need another kick. A hard failure stops the VM.
    fn kick_mask(&self, mask: u64) -> u64 {
        let mut pending = 0;
        for (id, slot) in self.slots.iter().enumerate() {
            if mask & (1 << id) == 0 {
                continue;
            }
            if let Slot::Attached(Worker {
                kick: Some(kick), ..
            }) = slot
            {
                match kick.kick() {
                    Ok(()) => {}
                    Err(error) if retryable_kick(&error) => pending |= 1 << id,
                    Err(error) => {
                        self.vcpus.sender.send(Event::VcpuFailed(error.into()));
                        break;
                    }
                }
            }
        }
        pending
    }
}

impl<'scope, 'env: 'scope, H: X86Vm> Drop for VcpuRun<'scope, 'env, H> {
    fn drop(&mut self) {
        self.vcpus.lifecycle.mark_stopping();
        let mut pending: Vec<_> = self
            .slots
            .iter_mut()
            .filter_map(|slot| match slot {
                Slot::Attached(worker) => worker.kick.take(),
                _ => None,
            })
            .collect();
        // Scope joins run after this guard, even when the poller fails or a kick panics.
        while !pending.is_empty() {
            pending.retain(
                |kick| match panic::catch_unwind(AssertUnwindSafe(|| kick.kick())) {
                    Ok(Ok(())) => false,
                    Ok(Err(error)) if retryable_kick(&error) => true,
                    Ok(Err(error)) => {
                        tracing::warn!(%error, "failed to kick a vCPU");
                        false
                    }
                    Err(_) => {
                        tracing::warn!("vCPU kick panicked during shutdown");
                        false
                    }
                },
            );
            if !pending.is_empty() {
                thread::sleep(KICK_RETRY);
            }
        }
    }
}

fn spawn<'scope, 'env, T: Send + 'scope>(
    scope: &'scope Scope<'scope, 'env>,
    id: u8,
    worker: impl FnOnce() -> T + Send + 'scope,
) -> Result<ScopedJoinHandle<'scope, T>> {
    Builder::new()
        .name(format!("vcpu{id}"))
        .spawn_scoped(scope, worker)
        .map_err(|source| Error::SpawnVcpu {
            vcpu: id.into(),
            source,
        })
}

fn retryable_kick(error: &boxlite_hypervisor::Error) -> bool {
    matches!(error, boxlite_hypervisor::Error::KickVcpu { source, .. }
        if matches!(source.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted))
}

#[cfg(test)]
#[path = "../../tests/vcpu/driver.rs"]
mod tests;
