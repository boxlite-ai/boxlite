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
    time::{Duration, Instant},
};

use boxlite_hypervisor::{VcpuHandle, X86Vm};

use super::{Detached, Kick, WorkerOutput, Workers};
use crate::{
    Error, Result,
    config::cpu_mask,
    events::{Event, RECHECK},
    lifecycle::{DriveAction, VmStatus},
};

const WORKER_DEADLINE: Duration = Duration::from_secs(5);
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

    fn poll_exit(&self, retry_kick: &mut bool) -> Result<bool> {
        if self.thread.is_finished() {
            return Ok(true);
        }
        if mem::take(retry_kick) {
            let kick = self.kick.as_ref().expect("attached worker kick");
            match kick.kick() {
                Ok(()) => {}
                Err(error) if retryable_kick(&error) => *retry_kick = true,
                Err(error) => return Err(error.into()),
            }
        }
        Ok(false)
    }

    fn join(self, id: u8) -> Result<WorkerOutput<H>> {
        self.thread
            .join()
            .map_err(|_| Error::VcpuPanicked { vcpu: id.into() })
    }
}

// Only an unsettled resize can leave a worker for a later drive to collect.
struct Cleanup<'scope, H: X86Vm> {
    id: u8,
    worker: Worker<'scope, H>,
    retry_kick: bool,
}

/// Owns the vCPU workers on the VM run thread.
pub(crate) struct VcpuRun<'scope, 'env: 'scope, H: X86Vm> {
    vcpus: &'env Workers<'env, H>,
    slots: Vec<Slot<'scope, H>>,
    // After startup the settled grants are exactly the IDs below current.
    current: u8,
    cleanup: Option<Cleanup<'scope, H>>,
    pending_pause_kicks: u64,
}

impl<'scope, 'env: 'scope, H: X86Vm> VcpuRun<'scope, 'env, H> {
    pub(crate) fn new(vcpus: &'env Workers<'env, H>) -> Self {
        Self {
            vcpus,
            slots: (0..vcpus.boot_count).map(|_| Slot::Unavailable).collect(),
            current: vcpus.boot_count,
            cleanup: None,
            pending_pause_kicks: 0,
        }
    }

    pub(crate) fn spawn_boot(&mut self, scope: &'scope Scope<'scope, 'env>) -> Result<()> {
        for id in 0..self.vcpus.boot_count {
            let vcpus = self.vcpus;
            let retire = Arc::new(AtomicBool::new(false));
            let worker_retire = Arc::clone(&retire);
            let (ready, notification) = mpsc::sync_channel(1);
            let thread = spawn(scope, id, move || vcpus.boot(id, ready, &worker_retire))?;
            self.slots[usize::from(id)] = Slot::Attached(Worker {
                thread,
                ready: Some(notification),
                kick: None,
                retire,
            });
        }
        Ok(())
    }

    pub(crate) fn interval(&self) -> Duration {
        if !self.vcpus.lifecycle.startup_complete()
            || self.cleanup.as_ref().is_some_and(|c| c.retry_kick)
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
        let starting = !self.vcpus.lifecycle.startup_complete();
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
            self.drive_resize(scope);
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
        if self.attached_mask() == cpu_mask(self.vcpus.boot_count) {
            before_entry()?;
            self.vcpus.lifecycle.finish_startup();
        }
        Ok(())
    }

    fn drive_resize(&mut self, scope: &'scope Scope<'scope, 'env>) {
        let Some(target) = self.vcpus.lifecycle.resize_target() else {
            if let Err(error) = self.collect_late_worker() {
                tracing::warn!(%error, "vCPU cleanup failed");
            }
            return;
        };

        let result = self.resize(scope, target);
        if self.vcpus.sender.is_stopping()
            || (result.is_ok() && !self.vcpus.sender.try_commit_control())
        {
            return;
        }
        self.vcpus
            .lifecycle
            .finish_resize(result, self.cleanup.is_some());
    }

    fn resize(&mut self, scope: &'scope Scope<'scope, 'env>, target: u8) -> Result<u8> {
        debug_assert_eq!(self.attached_mask(), cpu_mask(self.current));
        let original = self.current;
        while self.current < target {
            if self.vcpus.sender.is_stopping() {
                return Err(Error::VmNotRunning);
            }
            if let Err(error) = self.grant(scope) {
                // A failed grant must be settled before we retire earlier grants.
                if self.cleanup.is_none() {
                    self.shrink_to(original)?;
                }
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
        let (ready, notification) = mpsc::sync_channel(1);
        let (authorize, permit) = mpsc::sync_channel(1);
        let retire = Arc::new(AtomicBool::new(false));
        let worker_retire = Arc::clone(&retire);
        let vcpus = self.vcpus;
        let thread = spawn(scope, id, move || {
            vcpus.grant(id, receive_vcpu, ready, permit, &worker_retire)
        })?;

        let Slot::Detached(detached) = mem::replace(slot, Slot::Unavailable) else {
            unreachable!("the vCPU is detached");
        };
        let mut worker = Worker {
            thread,
            ready: Some(notification),
            kick: None,
            retire,
        };
        if let Err(mpsc::SendError(detached)) = handoff.send(detached) {
            *slot = Slot::Detached(detached);
        }

        // Returning without authorization closes the channel, even for a late bind.
        let vcpu = u32::from(id);
        if let Err(error) = self.wait_for_worker(Error::GrantTimedOut { vcpu }, || {
            worker.register_kick();
            Ok(worker.kick.is_some() || worker.thread.is_finished())
        }) {
            return Err(self.defer_cleanup(id, worker, false, error));
        }
        if worker.thread.is_finished() {
            self.collect(id, worker)?;
            return Err(Error::VcpuNotRunning { vcpu });
        }
        if !self.vcpus.sender.try_commit_control() {
            return Err(Error::VmNotRunning);
        }
        if authorize.try_send(()).is_err() {
            return Err(self.defer_cleanup(id, worker, false, Error::VcpuNotRunning { vcpu }));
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
            let mut retry_kick = true;
            let result = self.wait_for_worker(Error::ParkTimedOut { vcpu: id.into() }, || {
                worker.poll_exit(&mut retry_kick)
            });
            let Slot::Attached(worker) =
                mem::replace(&mut self.slots[usize::from(id)], Slot::Unavailable)
            else {
                unreachable!("the worker is attached");
            };
            if let Err(error) = result {
                return Err(self.defer_cleanup(id, worker, retry_kick, error));
            }
            self.collect(id, worker).map_err(unsettled)?;
        }
        Ok(())
    }

    fn wait_for_worker(
        &self,
        timeout: Error,
        mut ready: impl FnMut() -> Result<bool>,
    ) -> Result<()> {
        let start = Instant::now();
        // Keep fast handoffs cheap and recheck terminal events even on a stuck worker.
        let mut delay = Duration::from_micros(50);
        loop {
            if self.vcpus.sender.is_stopping() {
                return Err(Error::VmNotRunning);
            }
            let remaining = WORKER_DEADLINE.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                return Err(timeout);
            }
            if ready()? {
                return Ok(());
            }
            thread::sleep(delay.min(remaining));
            delay = (delay * 2).min(KICK_RETRY);
        }
    }

    fn defer_cleanup(
        &mut self,
        id: u8,
        worker: Worker<'scope, H>,
        retry_kick: bool,
        error: Error,
    ) -> Error {
        self.cleanup = Some(Cleanup {
            id,
            worker,
            retry_kick,
        });
        unsettled(error)
    }

    fn collect_late_worker(&mut self) -> Result<()> {
        if let Some(cleanup) = &mut self.cleanup
            && cleanup.worker.poll_exit(&mut cleanup.retry_kick)?
        {
            let cleanup = self.cleanup.take().expect("finished worker");
            self.collect(cleanup.id, cleanup.worker)?;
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

    fn attached_mask(&self) -> u64 {
        self.slots.iter().enumerate().fold(0, |mask, (id, slot)| {
            if matches!(slot, Slot::Attached(Worker { kick: Some(_), .. })) {
                mask | (1 << id)
            } else {
                mask
            }
        })
    }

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
        if let Some(cleanup) = &mut self.cleanup {
            pending.extend(cleanup.worker.kick.take());
        }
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

fn unsettled(error: Error) -> Error {
    Error::VcpuResizeUnsettled(Box::new(error))
}

#[cfg(test)]
#[path = "../../tests/vcpu/driver.rs"]
mod tests;
