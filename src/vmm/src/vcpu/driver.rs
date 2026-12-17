// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

use std::{
    io::ErrorKind,
    mem,
    panic::{self, AssertUnwindSafe},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender},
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

    fn join(self, id: u8) -> Result<WorkerOutput<H>> {
        self.thread
            .join()
            .map_err(|_| Error::VcpuPanicked { vcpu: id.into() })
    }
}

struct ResizeProgress {
    original: u8,
    grant_failure: Option<Error>,
}

struct Transfer<'scope, H: X86Vm> {
    id: u8,
    worker: Worker<'scope, H>,
    kind: TransferKind,
    started: Instant,
    // After an unsettled reply the worker stays here solely for cleanup.
    progress: Option<ResizeProgress>,
}

enum TransferKind {
    Grant(Option<SyncSender<()>>),
    Revoke { kick_pending: bool },
}

impl<H: X86Vm> Transfer<'_, H> {
    fn cancel(&mut self) {
        self.progress = None;
        if let TransferKind::Grant(authorize) = &mut self.kind {
            authorize.take();
        }
    }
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
            || self.transfer.as_ref().is_some_and(|transfer| {
                transfer.progress.is_some()
                    || matches!(transfer.kind, TransferKind::Revoke { kick_pending: true })
            })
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
            if let Some(Err(error)) = self.poll_transfer() {
                tracing::warn!(%error, "vCPU transfer cleanup failed");
            }
            return;
        };

        let mut progress = if self.transfer.is_some() {
            match self.poll_transfer() {
                None => return,
                Some(Err(error)) => return self.finish(Err(error)),
                Some(Ok(progress)) => progress,
            }
        } else {
            ResizeProgress {
                original: self.current,
                grant_failure: None,
            }
        };
        if self.vcpus.sender.is_stopping() {
            return;
        }

        debug_assert_eq!(self.attached_mask(), cpu_mask(self.current));
        if progress.grant_failure.is_none() && self.current < target {
            match self.grant(scope, progress.original) {
                Ok(()) => return,
                Err(error) => progress.grant_failure = Some(error),
            }
        }
        match progress.grant_failure {
            Some(error) if self.current == progress.original => self.finish(Err(error)),
            None if self.current == target => self.finish(Ok(target)),
            _ => self.revoke(progress),
        }
    }

    fn grant(&mut self, scope: &'scope Scope<'scope, 'env>, original: u8) -> Result<()> {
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
        self.transfer = Some(Transfer {
            id,
            worker: Worker {
                thread,
                ready: Some(notification),
                kick: None,
                retire,
            },
            kind: TransferKind::Grant(Some(authorize)),
            progress: Some(ResizeProgress {
                original,
                grant_failure: None,
            }),
            started: Instant::now(),
        });
        if let Err(mpsc::SendError(detached)) = handoff.send(detached) {
            *slot = Slot::Detached(detached);
        }
        Ok(())
    }

    fn revoke(&mut self, progress: ResizeProgress) {
        let id = self.current - 1;
        let slot = &mut self.slots[usize::from(id)];
        let Slot::Attached(worker) = mem::replace(slot, Slot::Unavailable) else {
            unreachable!("the worker is attached");
        };
        worker.retire.store(true, Ordering::SeqCst);
        self.transfer = Some(Transfer {
            id,
            worker,
            kind: TransferKind::Revoke { kick_pending: true },
            progress: Some(progress),
            started: Instant::now(),
        });
        self.vcpus.sender.wake();
    }

    fn poll_transfer(&mut self) -> Option<Result<ResizeProgress>> {
        let transfer = self.transfer.as_mut()?;
        let id = transfer.id;
        let resizing = transfer.progress.is_some();
        if transfer.worker.thread.is_finished() {
            let transfer = self.transfer.take().expect("finished transfer");
            let slot = &mut self.slots[usize::from(id)];
            let result = match transfer.worker.join(id) {
                Ok(WorkerOutput::Detached(detached, result)) => {
                    *slot = Slot::Detached(detached);
                    result
                }
                Ok(WorkerOutput::Stopped) => Err(Error::VcpuNotRunning { vcpu: id.into() }),
                Ok(WorkerOutput::Failed(error)) | Err(error) => Err(error),
            };
            if matches!(transfer.kind, TransferKind::Revoke { .. }) {
                self.current = id;
            }
            let Some(mut progress) = transfer.progress else {
                return result.err().map(Err);
            };
            return Some(match transfer.kind {
                TransferKind::Grant(_) => {
                    progress.grant_failure = Some(
                        result
                            .err()
                            .unwrap_or(Error::VcpuNotRunning { vcpu: id.into() }),
                    );
                    Ok(progress)
                }
                TransferKind::Revoke { .. } => result.map(|()| progress).map_err(unsettled),
            });
        }
        if resizing && transfer.started.elapsed() >= WORKER_DEADLINE {
            let vcpu = u32::from(id);
            let reason = match transfer.kind {
                TransferKind::Grant(_) => Error::GrantTimedOut { vcpu },
                TransferKind::Revoke { .. } => Error::ParkTimedOut { vcpu },
            };
            return Some(Err(unsettled(reason)));
        }

        match &mut transfer.kind {
            TransferKind::Grant(authorize) if resizing => {
                let permit = authorize.as_ref()?;
                transfer.worker.register_kick();
                transfer.worker.kick.as_ref()?;
                if !self.vcpus.sender.try_commit_control() {
                    return None;
                }
                if permit.try_send(()).is_err() {
                    return Some(Err(unsettled(Error::VcpuNotRunning { vcpu: id.into() })));
                }
                let transfer = self.transfer.take().expect("authorized transfer");
                self.slots[usize::from(id)] = Slot::Attached(transfer.worker);
                self.current += 1;
                transfer.progress.map(Ok)
            }
            TransferKind::Grant(_) => None,
            TransferKind::Revoke { kick_pending } => {
                if *kick_pending {
                    let kick = transfer.worker.kick.as_ref().expect("attached worker kick");
                    match kick.kick() {
                        Ok(()) => *kick_pending = false,
                        Err(error) if retryable_kick(&error) => {}
                        Err(error) => {
                            *kick_pending = false;
                            return Some(Err(unsettled(error.into())));
                        }
                    }
                }
                None
            }
        }
    }

    fn finish(&mut self, result: Result<u8>) {
        if self.vcpus.sender.is_stopping()
            || (result.is_ok() && !self.vcpus.sender.try_commit_control())
        {
            return;
        }
        if let Some(transfer) = &mut self.transfer {
            transfer.cancel();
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
            transfer.cancel();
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
