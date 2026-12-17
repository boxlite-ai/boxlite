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
    Detached { _vcpu: Detached<H> },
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

    fn join(self, id: u8) -> Result<WorkerOutput<H>> {
        self.thread
            .join()
            .map_err(|_| Error::VcpuPanicked { vcpu: id.into() })
    }
}

struct Transfer<'scope, H: X86Vm> {
    id: u8,
    worker: Worker<'scope, H>,
    kick_pending: bool,
    started: Instant,
    // After an unsettled reply the worker stays here solely for cleanup.
    resizing: bool,
}

/// Owns the workers and CPU transfers on the VM run thread.
pub(crate) struct VcpuRun<'scope, 'env: 'scope, H: X86Vm> {
    vcpus: &'env Workers<'env, H>,
    slots: Vec<Slot<'scope, H>>,
    // After startup the settled grants are exactly the IDs below current.
    current: u8,
    transfer: Option<Transfer<'scope, H>>,
    pending_pause_kicks: u64,
}

impl<'scope, 'env: 'scope, H: X86Vm> VcpuRun<'scope, 'env, H> {
    pub(crate) fn new(vcpus: &'env Workers<'env, H>) -> Self {
        Self {
            vcpus,
            slots: (0..vcpus.boot_count).map(|_| Slot::Unavailable).collect(),
            current: vcpus.boot_count,
            transfer: None,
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
            || self
                .transfer
                .as_ref()
                .is_some_and(|transfer| transfer.resizing || transfer.kick_pending)
            || self.pending_pause_kicks != 0
        {
            KICK_RETRY
        } else {
            RECHECK
        }
    }

    pub(crate) fn drive(&mut self, before_entry: impl FnOnce() -> Result<()>) -> DriveAction {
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
            self.drive_resize();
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

    fn drive_resize(&mut self) {
        let Some(target) = self.vcpus.lifecycle.resize_target() else {
            if let Some(Err(error)) = self.poll_transfer() {
                tracing::warn!(%error, "vCPU transfer cleanup failed");
            }
            return;
        };

        if self.transfer.is_some() {
            match self.poll_transfer() {
                None => return,
                Some(Err(error)) => return self.finish(Err(error)),
                Some(Ok(())) => {}
            }
        }
        if self.vcpus.sender.is_stopping() {
            return;
        }

        debug_assert_eq!(self.attached_mask(), cpu_mask(self.current));
        if target > self.current {
            return self.finish(Err(Error::InvalidVcpuCount(target)));
        }
        if target == self.current {
            return self.finish(Ok(target));
        }
        self.revoke();
    }

    fn revoke(&mut self) {
        let id = self.current - 1;
        let slot = &mut self.slots[usize::from(id)];
        let Slot::Attached(worker) = mem::replace(slot, Slot::Unavailable) else {
            unreachable!("the worker is attached");
        };
        worker.retire.store(true, Ordering::SeqCst);
        self.transfer = Some(Transfer {
            id,
            worker,
            kick_pending: true,
            resizing: true,
            started: Instant::now(),
        });
        self.vcpus.sender.wake();
    }

    fn poll_transfer(&mut self) -> Option<Result<()>> {
        let transfer = self.transfer.as_mut()?;
        let id = transfer.id;
        if transfer.worker.thread.is_finished() {
            let transfer = self.transfer.take().expect("finished transfer");
            let slot = &mut self.slots[usize::from(id)];
            let result = match transfer.worker.join(id) {
                Ok(WorkerOutput::Detached(detached, result)) => {
                    *slot = Slot::Detached { _vcpu: detached };
                    result
                }
                Ok(WorkerOutput::Stopped) => Err(Error::VcpuNotRunning { vcpu: id.into() }),
                Ok(WorkerOutput::Failed(error)) | Err(error) => Err(error),
            };
            self.current = id;
            return Some(result.map_err(unsettled));
        }
        if transfer.resizing && transfer.started.elapsed() >= WORKER_DEADLINE {
            return Some(Err(unsettled(Error::ParkTimedOut { vcpu: id.into() })));
        }
        if transfer.kick_pending {
            let kick = transfer.worker.kick.as_ref().expect("attached worker kick");
            match kick.kick() {
                Ok(()) => transfer.kick_pending = false,
                Err(error) if retryable_kick(&error) => {}
                Err(error) => {
                    transfer.kick_pending = false;
                    return Some(Err(unsettled(error.into())));
                }
            }
        }
        None
    }

    fn finish(&mut self, result: Result<u8>) {
        if self.vcpus.sender.is_stopping()
            || (result.is_ok() && !self.vcpus.sender.try_commit_control())
        {
            return;
        }
        if let Some(transfer) = &mut self.transfer {
            transfer.resizing = false;
        }
        self.vcpus
            .lifecycle
            .finish_resize(result, self.transfer.is_some());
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
        if let Some(transfer) = &mut self.transfer {
            pending.extend(transfer.worker.kick.take());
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
