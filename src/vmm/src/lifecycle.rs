// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

use std::{
    sync::{Condvar, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use boxlite_hypervisor::{X86Vm, X86VmState};
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use std::{path::Path, sync::mpsc};

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use crate::{
    bus::NamedDeviceSnapshot,
    chipset::Chipset,
    hotplug::HotplugSnapshot,
    snapshot::{
        export::Request,
        state::{MachineState, VcpuRecord},
    },
};
use crate::{
    config::MAX_VCPUS,
    error::{ControlReason, Error, Result},
    events::{Event, EventSender},
};

const _: () = assert!(MAX_VCPUS as u32 <= u64::BITS);

/// The execution state observed through [`VmControl`](crate::VmControl).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum VmStatus {
    /// The VM is ready to run, possibly with an initial pause reserved.
    Created,
    /// The run has started and vCPUs may enter the guest.
    Running,
    /// Guest entry is closing while the driver collects vCPU acknowledgements.
    Pausing,
    /// Every attached worker has reached its pause checkpoint.
    Paused,
    /// Termination has been requested or the run is tearing down.
    Stopping,
    /// Execution has finished or the VM has been dropped.
    Exited,
}

#[derive(Debug)]
enum Command {
    #[cfg(target_arch = "x86_64")]
    Resize(crate::control::CpuRequest),
    Park(u64),
    #[cfg_attr(not(any(test, target_arch = "x86_64")), expect(dead_code))]
    Resume(u64),
    #[cfg_attr(not(any(test, target_arch = "x86_64")), expect(dead_code))]
    Resuming,
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    Export(Request),
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    Capture {
        pending: u64,
        request: Request,
        platform: Box<X86VmState>,
        devices: Vec<NamedDeviceSnapshot>,
        hotplug: Option<HotplugSnapshot>,
        replies: Vec<Result<VcpuRecord>>,
    },
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    Exporting,
}

#[cfg(any(test, target_arch = "x86_64"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DriveAction {
    Idle,
    KickVcpus,
    PauseDevices(u64),
    ResumeDevices(u64),
}

#[cfg(target_arch = "x86_64")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StartupPhase {
    Configuring,
    Detaching,
    Checkpoint,
}

#[derive(Debug)]
struct LifecycleState {
    status: VmStatus,
    #[cfg(any(test, target_arch = "x86_64"))]
    run_claimed: bool,
    sender: Option<EventSender>,
    /// Exclusive slot, retained through the final export terminal check.
    command: Option<Command>,
    epoch: u64,
    completed_epoch: u64,
    #[cfg(target_arch = "x86_64")]
    startup: StartupPhase,
    #[cfg(target_arch = "x86_64")]
    cpu_resize_closed: bool,
    #[cfg(target_arch = "x86_64")]
    granted: u8,
    #[cfg(any(test, target_arch = "x86_64"))]
    acknowledgements: u64,
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    paused_participants: u64,
    pause_waiters: Vec<(u64, usize, bool)>,
}

impl LifecycleState {
    fn is_terminal(&self) -> bool {
        matches!(self.status, VmStatus::Stopping | VmStatus::Exited)
            || self.sender.as_ref().is_some_and(EventSender::is_stopping)
    }

    fn sender(&self) -> &EventSender {
        self.sender.as_ref().expect("live lifecycle has a sender")
    }

    #[cfg(any(test, target_arch = "x86_64"))]
    fn take_pause(&mut self) -> Option<u64> {
        match self
            .command
            .take_if(|command| matches!(command, Command::Park(_)))
        {
            Some(Command::Park(epoch)) => Some(epoch),
            _ => None,
        }
    }

    #[cfg(any(test, target_arch = "x86_64"))]
    fn start_pause(&mut self, epoch: u64) {
        self.epoch = epoch;
        self.status = VmStatus::Pausing;
        self.acknowledgements = 0;
    }

    #[cfg(any(test, target_arch = "x86_64"))]
    fn acknowledge(&mut self, epoch: u64, id: u8) {
        if self.status == VmStatus::Pausing && self.epoch == epoch && u32::from(id) < u64::BITS {
            self.acknowledgements |= 1u64 << id;
        }
    }

    fn register_pause_waiter(&mut self, epoch: u64) {
        if let Some((_, waiters, _)) = self
            .pause_waiters
            .iter_mut()
            .find(|(entry_epoch, _, _)| *entry_epoch == epoch)
        {
            *waiters += 1;
        } else {
            self.pause_waiters.push((epoch, 1, false));
        }
    }

    fn is_pause_waiter_cancelled(&self, epoch: u64) -> bool {
        self.pause_waiters
            .iter()
            .any(|(entry_epoch, _, cancelled)| *entry_epoch == epoch && *cancelled)
    }

    fn mark_pause_waiters_cancelled(&mut self, epoch: u64) {
        if let Some((_, _, cancelled)) = self
            .pause_waiters
            .iter_mut()
            .find(|(entry_epoch, _, _)| *entry_epoch == epoch)
        {
            *cancelled = true;
        }
    }

    fn unregister_pause_waiter(&mut self, epoch: u64) -> bool {
        let Some(index) = self
            .pause_waiters
            .iter()
            .position(|(entry_epoch, _, _)| *entry_epoch == epoch)
        else {
            return false;
        };
        let cancelled = self.pause_waiters[index].2;
        self.pause_waiters[index].1 -= 1;
        if self.pause_waiters[index].1 == 0 {
            self.pause_waiters.swap_remove(index);
        }
        cancelled
    }
}

#[derive(Debug)]
pub(crate) struct Lifecycle {
    #[cfg(target_arch = "x86_64")]
    pub(crate) nesting: Nesting,
    can_snapshot: bool,
    state: Mutex<LifecycleState>,
    changed: Condvar,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Nesting {
    #[default]
    Disabled,
    #[cfg(target_arch = "x86_64")]
    Vmx,
    #[cfg(target_arch = "x86_64")]
    Svm,
}

impl Lifecycle {
    #[cfg(test)]
    pub(crate) fn new(sender: EventSender, can_snapshot: bool) -> Self {
        Self::with_nesting(sender, can_snapshot, Nesting::Disabled)
    }

    pub(crate) fn with_nesting(sender: EventSender, can_snapshot: bool, nesting: Nesting) -> Self {
        #[cfg(not(target_arch = "x86_64"))]
        let Nesting::Disabled = nesting;
        Self {
            #[cfg(target_arch = "x86_64")]
            nesting,
            can_snapshot,
            state: Mutex::new(LifecycleState {
                status: VmStatus::Created,
                #[cfg(any(test, target_arch = "x86_64"))]
                run_claimed: false,
                sender: Some(sender),
                command: None,
                epoch: 0,
                completed_epoch: 0,
                #[cfg(target_arch = "x86_64")]
                startup: StartupPhase::Configuring,
                #[cfg(target_arch = "x86_64")]
                cpu_resize_closed: false,
                #[cfg(target_arch = "x86_64")]
                granted: 0,
                #[cfg(any(test, target_arch = "x86_64"))]
                acknowledgements: 0,
                #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
                paused_participants: 0,
                pause_waiters: Vec::new(),
            }),
            changed: Condvar::new(),
        }
    }

    fn state(&self) -> MutexGuard<'_, LifecycleState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn status(&self) -> VmStatus {
        self.state().status
    }

    pub(crate) fn stop(&self) {
        let mut state = self.state();
        if matches!(state.status, VmStatus::Stopping | VmStatus::Exited) {
            return;
        }
        // Serialize setting the vCPU stop latch with admitting the first run.
        state.sender().send(Event::StopRequested);
        state.status = VmStatus::Stopping;
        self.changed.notify_all();
    }

    fn enqueue_pause(&self, state: &mut LifecycleState, operation: &'static str) -> Result<u64> {
        let invalid = || control_error(operation, ControlReason::InvalidState);
        if state.is_terminal() {
            return Err(invalid());
        }
        if !self.can_snapshot {
            return Err(control_error(operation, ControlReason::UnsupportedDevice));
        }
        if state.command.is_some() || !matches!(state.status, VmStatus::Created | VmStatus::Running)
        {
            return Err(invalid());
        }
        let epoch = state.epoch.checked_add(1).ok_or_else(invalid)?;
        state.command = Some(Command::Park(epoch));
        if state.status == VmStatus::Running {
            state.sender().wake();
        }
        Ok(epoch)
    }

    pub(crate) fn request_pause(&self) -> Result<()> {
        let mut state = self.state();
        self.enqueue_pause(&mut state, "request_pause")?;
        Ok(())
    }

    pub(crate) fn pause(&self, timeout: Duration) -> Result<()> {
        let mut state = self.state();
        let epoch = self.enqueue_pause(&mut state, "pause")?;
        self.await_pause(state, epoch, timeout, true)
            .map_err(|reason| control_error("pause", reason))
    }

    pub(crate) fn resume(&self) -> Result<()> {
        let mut state = self.state();
        if state.is_terminal() || state.status != VmStatus::Paused || state.command.is_some() {
            return Err(control_error("resume", ControlReason::InvalidState));
        }
        let epoch = state.epoch;
        state.command = Some(Command::Resume(epoch));
        state.sender().wake();
        let state = self
            .changed
            .wait_while(state, |state| {
                !state.is_terminal() && state.status == VmStatus::Paused && state.epoch == epoch
            })
            .unwrap_or_else(PoisonError::into_inner);
        if state.is_terminal() {
            return Err(control_error("resume", ControlReason::TerminalOutcome));
        }
        Ok(())
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(crate) fn submit_export(
        &self,
        state_path: &Path,
        memory_path: &Path,
    ) -> Result<mpsc::Receiver<Result<()>>> {
        let mut state = self.state();
        if state.is_terminal() {
            return Err(control_error("export", ControlReason::InvalidState));
        }
        if self.nesting != Nesting::Disabled {
            return Err(control_error("export", ControlReason::NestedVirtualization));
        }
        if !self.can_snapshot {
            return Err(control_error("export", ControlReason::UnsupportedDevice));
        }
        if state.status != VmStatus::Paused || state.command.is_some() {
            return Err(control_error("export", ControlReason::InvalidState));
        }
        let (state_path, memory_path) = if state_path.is_relative() || memory_path.is_relative() {
            let cwd = std::env::current_dir().map_err(Error::Snapshot)?;
            (cwd.join(state_path), cwd.join(memory_path))
        } else {
            (state_path.into(), memory_path.into())
        };
        let (reply, result) = mpsc::channel();
        state.command = Some(Command::Export(Request {
            state_path,
            memory_path,
            reply,
        }));
        state.sender().wake();
        Ok(result)
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(crate) fn advance_export(
        &self,
        chipset: &Chipset,
        host: &impl X86Vm,
        max_vcpus: u8,
    ) -> Option<(Request, Result<MachineState>)> {
        let mut state = self.state();
        if state.is_terminal() {
            return None;
        }
        let participants = state.paused_participants;
        let count = participants.count_ones() as usize;
        match state.command.take() {
            Some(Command::Export(request)) => {
                state.command = Some(Command::Exporting);
                if participants != crate::config::cpu_mask(max_vcpus) {
                    return Some((
                        request,
                        Err(control_error("export", ControlReason::InvalidState)),
                    ));
                }
                drop(state);
                let devices = match chipset.save_state() {
                    Ok(devices) => devices,
                    Err(error) => return Some((request, Err(error))),
                };
                let hotplug = match chipset.hotplug_state() {
                    Ok(hotplug) => hotplug,
                    Err(error) => return Some((request, Err(error))),
                };
                let platform = match host.save_state() {
                    Ok(platform) => platform,
                    Err(error) => return Some((request, Err(error.into()))),
                };
                let mut state = self.state();
                if state.is_terminal() {
                    return Some((request, Err(export_terminated())));
                }
                state.command = Some(Command::Capture {
                    pending: participants,
                    request,
                    platform: Box::new(platform),
                    devices,
                    hotplug,
                    replies: Vec::with_capacity(count),
                });
                self.changed.notify_all();
            }
            Some(Command::Capture {
                request,
                platform,
                devices,
                hotplug,
                replies,
                ..
            }) if replies.len() == count => {
                state.command = Some(Command::Exporting);
                drop(state);
                let platform = *platform;
                let machine =
                    replies
                        .into_iter()
                        .collect::<Result<_>>()
                        .map(|vcpus| MachineState {
                            vcpus,
                            platform,
                            devices,
                            hotplug,
                        });
                return Some((request, machine));
            }
            command => state.command = command,
        }
        None
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(crate) fn finish_export(&self, result: Result<()>) -> Result<()> {
        let mut state = self.state();
        let terminal = state.is_terminal();
        state.command = None;
        drop(state);
        if terminal {
            return Err(export_terminated());
        }
        result
    }

    pub(crate) fn wait_paused(&self, timeout: Duration) -> Result<()> {
        let state = self.state();
        if state.is_terminal() {
            return Err(control_error("wait_paused", ControlReason::TerminalOutcome));
        }
        let epoch = match (state.status, &state.command) {
            (VmStatus::Created | VmStatus::Running, Some(Command::Park(epoch))) => *epoch,
            (VmStatus::Pausing | VmStatus::Paused, _) => state.epoch,
            _ => return Err(control_error("wait_paused", ControlReason::InvalidState)),
        };
        self.await_pause(state, epoch, timeout, false)
            .map_err(|reason| control_error("wait_paused", reason))
    }

    fn await_pause(
        &self,
        mut state: MutexGuard<'_, LifecycleState>,
        epoch: u64,
        timeout: Duration,
        cancel_unconsumed_on_timeout: bool,
    ) -> std::result::Result<(), ControlReason> {
        let cancelled = if !timeout.is_zero() {
            state.register_pause_waiter(epoch);
            state = self
                .changed
                .wait_timeout_while(state, timeout, |state| {
                    !state.is_terminal()
                        && !state.is_pause_waiter_cancelled(epoch)
                        && state.completed_epoch < epoch
                })
                .unwrap_or_else(PoisonError::into_inner)
                .0;
            state.unregister_pause_waiter(epoch)
        } else {
            false
        };
        if state.is_terminal() {
            Err(ControlReason::TerminalOutcome)
        } else if cancelled {
            Err(ControlReason::InvalidState)
        } else if state.completed_epoch >= epoch {
            Ok(())
        } else {
            // Only the owning `pause()` call cancels its `Park` if it is still
            // unconsumed once the lock is reacquired; advancing `epoch` prevents
            // later requests from reusing the cancelled epoch.
            if cancel_unconsumed_on_timeout
                && matches!(state.command, Some(Command::Park(pending)) if pending == epoch)
            {
                state.command = None;
                state.epoch = epoch;
                state.mark_pause_waiters_cancelled(epoch);
                self.changed.notify_all();
                return Err(ControlReason::PauseCancelled);
            }
            Err(ControlReason::DeadlineTimeout)
        }
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) fn submit_cpu(&self, request: crate::control::CpuRequest) -> Result<()> {
        let mut state = self.state();
        if state.is_terminal() || matches!(state.status, VmStatus::Created | VmStatus::Paused) {
            return Err(Error::VmNotRunning);
        }
        if state.cpu_resize_closed {
            return Err(control_error(
                crate::control::CPU_RESIZE,
                ControlReason::InvalidState,
            ));
        }
        if state.startup != StartupPhase::Checkpoint
            || state.status == VmStatus::Pausing
            || state.command.is_some()
        {
            return Err(Error::VcpuResizeBusy);
        }
        state.command = Some(Command::Resize(request));
        state.sender().wake();
        Ok(())
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) fn resize_target(&self) -> Option<u8> {
        match &self.state().command {
            Some(Command::Resize(request)) => Some(request.target),
            _ => None,
        }
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) fn granted_vcpus(&self) -> Result<u8> {
        let state = self.state();
        if state.is_terminal() || state.cpu_resize_closed {
            return Err(Error::VmNotRunning);
        }
        if state.startup != StartupPhase::Checkpoint
            || state.status != VmStatus::Running
            || state.command.is_some()
        {
            return Err(Error::VcpuResizeBusy);
        }
        Ok(state.granted)
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) fn finish_resize(&self, result: Result<u8>, current: u8) {
        let mut state = self.state();
        let Some(Command::Resize(request)) = state.command.take() else {
            unreachable!("active resize");
        };
        state.granted = current;
        if matches!(result, Err(Error::VcpuResizeUnsettled(_))) {
            state.cpu_resize_closed = true;
        }
        let _ = request.reply.try_send(result);
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(crate) fn can_resume_at_startup(&self) -> bool {
        let state = self.state();
        !state.is_terminal() && state.status == VmStatus::Running && state.command.is_none()
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) fn startup_phase(&self) -> StartupPhase {
        self.state().startup
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) fn release_surplus(&self) {
        let mut state = self.state();
        if !state.is_terminal() {
            state.startup = StartupPhase::Detaching;
            self.changed.notify_all();
        }
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) fn wait_for_startup(&self, surplus: bool) -> bool {
        let state = self
            .changed
            .wait_while(self.state(), |state| {
                !state.is_terminal()
                    && match state.startup {
                        StartupPhase::Configuring => true,
                        StartupPhase::Detaching => !surplus,
                        StartupPhase::Checkpoint => false,
                    }
            })
            .unwrap_or_else(PoisonError::into_inner);
        !state.is_terminal()
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) fn finish_startup(&self, current: u8) {
        let mut state = self.state();
        if state.is_terminal() {
            return;
        }
        if let Some(epoch) = state.take_pause() {
            state.start_pause(epoch);
        }
        state.granted = current;
        state.startup = StartupPhase::Checkpoint;
        self.changed.notify_all();
    }

    /// Claims the run and closes guest entry if the first pause was reserved.
    #[cfg(any(test, target_arch = "x86_64"))]
    pub(crate) fn begin_run(&self) -> Result<bool> {
        let mut state = self.state();
        if state.run_claimed || state.status == VmStatus::Exited {
            return Err(Error::AlreadyRan);
        }
        state.run_claimed = true;
        if state.status == VmStatus::Stopping {
            return Ok(false);
        }
        if let Some(epoch) = state.take_pause() {
            state.start_pause(epoch);
        } else {
            state.status = VmStatus::Running;
        }
        Ok(true)
    }

    /// Handles commands and acknowledgements on the run thread without holding
    /// the lifecycle lock across device pause/resume.
    #[cfg(any(test, target_arch = "x86_64"))]
    pub(crate) fn poll_drive(&self, participants: u64) -> DriveAction {
        let mut state = self.state();
        if state.is_terminal() {
            return DriveAction::Idle;
        }
        let pause_or_resume =
            |command: &mut Command| matches!(command, Command::Park(_) | Command::Resume(_));
        match state.command.take_if(pause_or_resume) {
            Some(Command::Park(epoch)) => {
                state.start_pause(epoch);
                return DriveAction::KickVcpus;
            }
            Some(Command::Resume(epoch)) if state.epoch == epoch => {
                state.command = Some(Command::Resuming);
                return DriveAction::ResumeDevices(epoch);
            }
            _ => {}
        }
        if state.status == VmStatus::Pausing
            && state.acknowledgements & participants == participants
            && state.command.is_none()
        {
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            {
                state.paused_participants = participants;
            }
            return DriveAction::PauseDevices(state.epoch);
        }
        DriveAction::Idle
    }

    #[cfg(any(test, target_arch = "x86_64"))]
    pub(crate) fn complete_pause(&self, epoch: u64) {
        let mut state = self.state();
        if !state.is_terminal() && state.status == VmStatus::Pausing && state.epoch == epoch {
            state.completed_epoch = epoch;
            state.status = VmStatus::Paused;
            self.changed.notify_all();
        }
    }

    #[cfg(any(test, target_arch = "x86_64"))]
    pub(crate) fn complete_resume(&self, epoch: u64) {
        let mut state = self.state();
        if matches!(state.command, Some(Command::Resuming)) {
            state.command = None;
        }
        if !state.is_terminal() && state.status == VmStatus::Paused && state.epoch == epoch {
            state.status = VmStatus::Running;
        }
        self.changed.notify_all();
    }

    #[cfg(test)]
    pub(crate) fn drive(&self, count: u8) -> bool {
        match self.poll_drive(crate::config::cpu_mask(count)) {
            DriveAction::Idle => false,
            DriveAction::KickVcpus => true,
            DriveAction::PauseDevices(epoch) => {
                self.complete_pause(epoch);
                false
            }
            DriveAction::ResumeDevices(epoch) => {
                self.complete_resume(epoch);
                false
            }
        }
    }

    #[cfg(any(test, all(not(target_os = "linux"), target_arch = "x86_64")))]
    pub(crate) fn checkpoint(
        &self,
        id: u8,
        mut park: impl FnMut() -> Result<Option<Event>>,
    ) -> Result<Option<Event>> {
        self.checkpoint_inner(
            id,
            &mut (),
            |_| park(),
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            None,
        )
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(crate) fn checkpoint_with_capture<V: boxlite_hypervisor::X86Vcpu>(
        &self,
        id: u8,
        vcpu: &mut V,
        park: impl FnMut(&mut V) -> Result<Option<Event>>,
    ) -> Result<Option<Event>> {
        self.checkpoint_inner(id, vcpu, park, Some(crate::vcpu::capture))
    }

    #[cfg(any(test, target_arch = "x86_64"))]
    fn checkpoint_inner<V>(
        &self,
        id: u8,
        vcpu: &mut V,
        mut park: impl FnMut(&mut V) -> Result<Option<Event>>,
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))] capture: Option<
            fn(&mut V, u8) -> Result<VcpuRecord>,
        >,
    ) -> Result<Option<Event>> {
        if !self.can_snapshot {
            return Ok(None);
        }
        let mut state = self.state();
        while matches!(state.status, VmStatus::Pausing | VmStatus::Paused) && !state.is_terminal() {
            let epoch = state.epoch;
            drop(state);
            if let Some(event) = park(vcpu)? {
                return Ok(Some(event));
            }
            state = self.state();
            if !state.is_terminal() {
                state.acknowledge(epoch, id);
                state.sender().wake();
            }
            while state.epoch == epoch
                && matches!(state.status, VmStatus::Pausing | VmStatus::Paused)
                && !state.is_terminal()
            {
                #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
                if let Some(capture) = capture
                    && let Some(Command::Capture { pending, .. }) = &mut state.command
                    && *pending & (1 << id) != 0
                {
                    *pending &= !(1 << id);
                    drop(state);
                    let reply = capture(vcpu, id);
                    state = self.state();
                    if let Some(Command::Capture { replies, .. }) = &mut state.command {
                        replies.push(reply);
                        state.sender().wake();
                    }
                    continue;
                }
                state = self
                    .changed
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        }
        Ok(None)
    }

    #[cfg(any(test, target_arch = "x86_64"))]
    pub(crate) fn mark_stopping(&self) {
        let mut state = self.state();
        if !state.is_terminal() {
            state.sender().send(Event::StopRequested);
        }
        state.status = VmStatus::Stopping;
        #[cfg(target_arch = "x86_64")]
        if let Some(Command::Resize(request)) = &state.command {
            let _ = request.reply.try_send(Err(Error::VmNotRunning));
        }
        let _command = state.command.take();
        self.changed.notify_all();
        drop(state);
    }

    pub(crate) fn mark_exited(&self) {
        let mut state = self.state();
        state.status = VmStatus::Exited;
        state.command = None;
        drop(state.sender.take());
        self.changed.notify_all();
    }
}

fn control_error(operation: &'static str, reason: ControlReason) -> Error {
    Error::Control { operation, reason }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(crate) fn export_terminated() -> Error {
    control_error("export", ControlReason::TerminalOutcome)
}

#[cfg(test)]
#[path = "../tests/lifecycle/mod.rs"]
mod tests;
