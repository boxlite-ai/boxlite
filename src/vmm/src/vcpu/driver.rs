// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

use std::{
    io::ErrorKind,
    panic::{self, AssertUnwindSafe},
    sync::mpsc::{self, Receiver},
    thread::{self, Builder, Scope, ScopedJoinHandle},
    time::Duration,
};

use boxlite_hypervisor::{VcpuHandle, X86Vm};

use super::{Kick, Workers};
use crate::{
    Error, Result,
    config::cpu_mask,
    events::{Event, RECHECK},
    lifecycle::{DriveAction, VmStatus},
};

const KICK_RETRY: Duration = Duration::from_millis(10);

enum Slot<'scope, H: X86Vm> {
    Attached(Worker<'scope, H>),
    Unavailable,
}

struct Worker<'scope, H: X86Vm> {
    _thread: ScopedJoinHandle<'scope, ()>,
    ready: Option<Receiver<Kick<H>>>,
    kick: Option<Kick<H>>,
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
}

/// Owns the workers on the VM run thread.
pub(crate) struct VcpuRun<'scope, 'env: 'scope, H: X86Vm> {
    vcpus: &'env Workers<'env, H>,
    slots: Vec<Slot<'scope, H>>,
    pending_pause_kicks: u64,
}

impl<'scope, 'env: 'scope, H: X86Vm> VcpuRun<'scope, 'env, H> {
    pub(crate) fn new(vcpus: &'env Workers<'env, H>) -> Self {
        Self {
            vcpus,
            slots: (0..vcpus.boot_count).map(|_| Slot::Unavailable).collect(),
            pending_pause_kicks: 0,
        }
    }

    pub(crate) fn spawn_boot(&mut self, scope: &'scope Scope<'scope, 'env>) -> Result<()> {
        for id in 0..self.vcpus.boot_count {
            let vcpus = self.vcpus;
            let (ready, notification) = mpsc::sync_channel(1);
            let thread = spawn(scope, id, move || vcpus.boot(id, ready))?;
            self.slots[usize::from(id)] = Slot::Attached(Worker {
                _thread: thread,
                ready: Some(notification),
                kick: None,
            });
        }
        Ok(())
    }

    pub(crate) fn interval(&self) -> Duration {
        if !self.vcpus.lifecycle.startup_complete() || self.pending_pause_kicks != 0 {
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
