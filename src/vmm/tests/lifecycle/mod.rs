// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

use std::{
    fmt::Debug,
    io,
    sync::{Arc, Barrier, mpsc},
    thread,
    time::{Duration, Instant},
};

use boxlite_hypervisor::{IoCompletion, Vcpu, VcpuExit};

use super::{Command, Lifecycle, VmStatus};
use crate::{
    ControlReason, DiskConfig, DiskFormat, Error, FsConfig, NetConfig, VmConfig, VmControl,
    VsockConfig,
    chipset::{Chipset, ChipsetBuilder},
    control::ControlRegistry,
    events::{Event, EventLoop},
    mock_vm::{MockHandle, MockVm},
    vcpu::{handle_exit, pause_vcpu},
};

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod execution;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod kvm;

const WAIT: Duration = Duration::from_secs(10);

fn fixture(device_less: bool) -> (EventLoop, Arc<Lifecycle>, VmControl) {
    let events = EventLoop::new().unwrap();
    let lifecycle = Arc::new(Lifecycle::new(events.sender(), device_less));
    let control = ControlRegistry::default().finish(Arc::clone(&lifecycle));
    (events, lifecycle, control)
}

fn assert_error(result: crate::Result<()>, operation: &str, reason: ControlReason) {
    assert!(
        matches!(&result, Err(Error::Control { operation: op, reason: why })
            if *op == operation && *why == reason),
        "{result:?}"
    );
}

struct StopOnDrop<'a>(&'a VmControl);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.stop();
    }
}

#[derive(Clone, Copy)]
enum CompletionEnd {
    Done,
    Shutdown,
    Reset,
    Halted,
    Error,
}

struct FragmentCpu {
    responses: [[u8; 2]; 2],
    completions: usize,
    notifications: usize,
    end: CompletionEnd,
    before_fragment: Option<Box<dyn FnOnce() + Send>>,
}

impl FragmentCpu {
    fn new(end: CompletionEnd) -> Self {
        Self {
            responses: [[0; 2]; 2],
            completions: 0,
            notifications: 0,
            end,
            before_fragment: None,
        }
    }
}

impl Vcpu for FragmentCpu {
    type Handle = MockHandle;

    fn run(&mut self) -> boxlite_hypervisor::Result<VcpuExit<'_>> {
        Ok(VcpuExit::MmioRead {
            guest_addr: 0xd000_0ffe,
            bytes: &mut self.responses[0],
        })
    }

    fn complete_pending_io(&mut self) -> boxlite_hypervisor::Result<IoCompletion<'_>> {
        self.completions += 1;
        match self.completions {
            1 => {
                assert_eq!(self.responses[0], [0xff; 2]);
                if let Some(before_fragment) = self.before_fragment.take() {
                    before_fragment();
                }
                Ok(IoCompletion::Exit(VcpuExit::MmioRead {
                    guest_addr: 0xd000_1000,
                    bytes: &mut self.responses[1],
                }))
            }
            2 => {
                assert_eq!(self.responses[1], [0xff; 2]);
                match self.end {
                    CompletionEnd::Done => Ok(IoCompletion::Done),
                    CompletionEnd::Shutdown => Ok(IoCompletion::Exit(VcpuExit::Shutdown)),
                    CompletionEnd::Reset => Ok(IoCompletion::Exit(VcpuExit::Reset)),
                    CompletionEnd::Halted => Ok(IoCompletion::Exit(VcpuExit::Halted)),
                    CompletionEnd::Error => Err(boxlite_hypervisor::Error::CompletePendingIo {
                        id: 0,
                        source: io::ErrorKind::PermissionDenied.into(),
                    }),
                }
            }
            _ => Ok(IoCompletion::Done),
        }
    }

    fn notify_guest_stopped(&mut self) -> boxlite_hypervisor::Result<()> {
        self.notifications += 1;
        Ok(())
    }

    fn handle(&self) -> Self::Handle {
        unreachable!("the checkpoint does not kick the vCPU")
    }
}

fn start_checkpoint(
    end: CompletionEnd,
) -> (EventLoop, Arc<Lifecycle>, VmControl, Chipset, FragmentCpu) {
    let (events, lifecycle, control) = fixture(true);
    let chipset = ChipsetBuilder::new(Arc::new(MockVm::default()), events.sender())
        .build()
        .unwrap();
    let mut cpu = FragmentCpu::new(end);
    assert!(
        handle_exit(&chipset, 0, cpu.run().unwrap())
            .unwrap()
            .is_none()
    );
    control.request_pause().unwrap();
    assert!(lifecycle.begin_run().unwrap());
    (events, lifecycle, control, chipset, cpu)
}

#[test]
fn checkpoint_dispatches_both_split_mmio_fragments_before_pausing() {
    let (mut events, lifecycle, control, chipset, mut cpu) = start_checkpoint(CompletionEnd::Done);
    thread::scope(|scope| {
        let _stop = StopOnDrop(&control);
        let worker = scope.spawn(|| lifecycle.checkpoint(0, || pause_vcpu(&chipset, &mut cpu, 0)));

        assert!(events.wait(Some(WAIT)).unwrap().is_none());
        assert_eq!(lifecycle.state().acknowledgements, 1);
        assert!(!lifecycle.drive(1));
        control.wait_paused(Duration::ZERO).unwrap();

        let resume = scope.spawn(|| control.resume());
        assert!(events.wait(Some(WAIT)).unwrap().is_none());
        assert!(!lifecycle.drive(1));
        resume.join().unwrap().unwrap();
        assert_eq!(control.status(), VmStatus::Running);
        assert!(worker.join().unwrap().unwrap().is_none());
    });
    assert_eq!(cpu.completions, 2);
    assert_eq!(cpu.notifications, 1);
}

#[test]
fn checkpoint_reparks_when_it_wakes_in_a_new_pause_epoch() {
    let (mut events, lifecycle, control) = fixture(true);
    control.request_pause().unwrap();
    assert!(lifecycle.begin_run().unwrap());

    thread::scope(|scope| {
        let _stop = StopOnDrop(&control);
        let worker = scope.spawn(|| {
            let mut parks = 0;
            let outcome = lifecycle.checkpoint(0, || {
                parks += 1;
                Ok(None)
            });
            assert!(outcome.unwrap().is_none());
            parks
        });

        assert!(events.wait(Some(WAIT)).unwrap().is_none());
        assert!(!lifecycle.drive(1));
        control.wait_paused(Duration::ZERO).unwrap();

        let resume = scope.spawn(|| control.resume());
        assert!(events.wait(Some(WAIT)).unwrap().is_none());
        {
            let mut state = lifecycle.state();
            assert_eq!((state.status, state.epoch), (VmStatus::Paused, 1));
            assert!(matches!(state.command.take(), Some(Command::Resume(1))));
            // Apply both driver transitions under one lock: separate drive calls
            // would let the parked worker observe Running before Pausing(2).
            state.status = VmStatus::Running;
            lifecycle.changed.notify_all();
            state.start_pause(2);
        }
        resume.join().unwrap().unwrap();

        assert!(events.wait(Some(WAIT)).unwrap().is_none());
        {
            let state = lifecycle.state();
            assert_eq!((state.status, state.epoch), (VmStatus::Pausing, 2));
            assert_eq!(
                state.acknowledgements, 1,
                "worker did not acknowledge epoch 2"
            );
        }
        assert!(!lifecycle.drive(1));
        control.wait_paused(Duration::ZERO).unwrap();
        assert_eq!(lifecycle.state().completed_epoch, 2);

        let resume = scope.spawn(|| control.resume());
        assert!(events.wait(Some(WAIT)).unwrap().is_none());
        assert!(!lifecycle.drive(1));
        resume.join().unwrap().unwrap();
        assert_eq!(control.status(), VmStatus::Running);
        assert_eq!(worker.join().unwrap(), 2);
    });
}

#[test]
fn checkpoint_propagates_terminal_exit_or_error_without_acknowledging() {
    for end in [
        CompletionEnd::Shutdown,
        CompletionEnd::Reset,
        CompletionEnd::Halted,
        CompletionEnd::Error,
    ] {
        let (_, lifecycle, control, chipset, mut cpu) = start_checkpoint(end);
        let (finished, result) = mpsc::channel();
        let outcome = thread::scope(|scope| {
            let _stop = StopOnDrop(&control);
            let worker = scope.spawn(|| {
                let outcome = lifecycle.checkpoint(0, || pause_vcpu(&chipset, &mut cpu, 0));
                finished.send(outcome).unwrap();
            });
            let outcome = result
                .recv_timeout(WAIT)
                .expect("checkpoint did not return");
            worker.join().unwrap();
            assert_eq!(lifecycle.status(), VmStatus::Pausing);
            outcome
        });
        match end {
            CompletionEnd::Shutdown => assert!(matches!(outcome, Ok(Some(Event::GuestShutdown)))),
            CompletionEnd::Reset => assert!(matches!(outcome, Ok(Some(Event::GuestReset)))),
            CompletionEnd::Halted => assert!(matches!(
                outcome,
                Err(Error::UnexpectedExit { vcpu: 0, exit }) if exit == "Halted"
            )),
            CompletionEnd::Error => assert!(matches!(
                outcome,
                Err(Error::Hypervisor(boxlite_hypervisor::Error::CompletePendingIo { id: 0, source }))
                    if source.kind() == io::ErrorKind::PermissionDenied
            )),
            CompletionEnd::Done => unreachable!(),
        }
        assert_eq!(cpu.completions, 2);
        assert_eq!(cpu.notifications, 0);
        assert_eq!(lifecycle.state().acknowledgements, 0);
    }
}

#[test]
fn stop_during_fragment_completion_skips_the_pause_acknowledgement() {
    let (mut events, lifecycle, control, chipset, mut cpu) = start_checkpoint(CompletionEnd::Done);
    let (completing, fragment) = mpsc::channel();
    let (stopped, stop) = mpsc::channel();
    let operator = thread::spawn(move || {
        fragment.recv_timeout(WAIT).unwrap();
        control.stop();
        stopped.send(()).unwrap();
    });
    cpu.before_fragment = Some(Box::new(move || {
        completing.send(()).unwrap();
        stop.recv_timeout(WAIT).unwrap();
    }));
    let outcome = lifecycle.checkpoint(0, || pause_vcpu(&chipset, &mut cpu, 0));
    operator.join().unwrap();
    assert!(outcome.unwrap().is_none());
    assert_eq!(cpu.completions, 2);
    assert_eq!(lifecycle.state().acknowledgements, 0);
    assert_eq!(lifecycle.status(), VmStatus::Stopping);
    assert!(matches!(
        events.wait(Some(Duration::ZERO)).unwrap(),
        Some(Event::StopRequested)
    ));
}

#[test]
fn control_is_clone_send_sync_and_debug() {
    fn assert_traits<T: Clone + Send + Sync + Debug>() {}
    assert_traits::<VmControl>();
}

#[test]
fn stop_latches_one_event_and_is_idempotent_after_exit() {
    let (mut events, lifecycle, control) = fixture(true);
    let sender = events.sender();

    assert_eq!(control.status(), VmStatus::Created);
    control.stop();
    control.clone().stop();
    assert_eq!(control.status(), VmStatus::Stopping);
    assert!(!lifecycle.state().run_claimed);
    assert!(sender.is_stopping());
    assert!(matches!(
        events.wait(Some(Duration::ZERO)).unwrap(),
        Some(Event::StopRequested)
    ));
    assert!(events.wait(Some(Duration::ZERO)).unwrap().is_none());

    assert!(matches!(lifecycle.begin_run(), Ok(false)));
    assert!(matches!(lifecycle.begin_run(), Err(Error::AlreadyRan)));

    lifecycle.mark_exited();
    control.stop();
    assert_eq!(control.status(), VmStatus::Exited);
    assert!(lifecycle.state().sender.is_none());
    assert!(events.wait(Some(Duration::ZERO)).unwrap().is_none());
}

#[test]
fn created_pause_reservation_survives_wait_timeouts_and_disallows_resume() {
    let (_, _, control) = fixture(false);
    assert_error(
        control.request_pause(),
        "request_pause",
        ControlReason::UnsupportedDevice,
    );

    let (_, lifecycle, control) = fixture(true);
    assert_error(control.resume(), "resume", ControlReason::InvalidState);
    assert_error(
        control.wait_paused(Duration::ZERO),
        "wait_paused",
        ControlReason::InvalidState,
    );
    control.request_pause().unwrap();
    assert_eq!(control.status(), VmStatus::Created);
    assert_error(
        control.request_pause(),
        "request_pause",
        ControlReason::InvalidState,
    );
    assert_error(control.resume(), "resume", ControlReason::InvalidState);
    for timeout in [Duration::ZERO, Duration::from_millis(10), Duration::ZERO] {
        assert_error(
            control.wait_paused(timeout),
            "wait_paused",
            ControlReason::DeadlineTimeout,
        );
    }
    assert!(matches!(lifecycle.state().command, Some(Command::Park(1))));
}

#[test]
fn created_pause_has_one_winner_and_stop_or_exit_releases_waiters() {
    for stop in [true, false] {
        let (_, lifecycle, control) = fixture(true);
        let other = control.clone();
        let contender = thread::spawn(move || other.request_pause());
        let first = control.request_pause();
        let second = contender.join().unwrap();
        match (first, second) {
            (Ok(()), rejected) | (rejected, Ok(())) => {
                assert_error(rejected, "request_pause", ControlReason::InvalidState);
            }
            results => panic!("expected one initial pause reservation: {results:?}"),
        }
        thread::scope(|scope| {
            let (ready, waiting) = mpsc::channel();
            let waiters = [&lifecycle; 2].map(|lifecycle| {
                let ready = ready.clone();
                scope.spawn(move || {
                    let state = lifecycle.state();
                    let Some(Command::Park(epoch)) = state.command else {
                        panic!("initial pause was never reserved");
                    };
                    // Signal while holding the lock so teardown cannot run
                    // before this waiter releases it in the condition wait.
                    ready.send(()).unwrap();
                    lifecycle.await_pause(state, epoch, WAIT, false)
                })
            });
            for _ in 0..waiters.len() {
                waiting.recv_timeout(WAIT).unwrap();
            }
            let terminating = Instant::now();
            if stop {
                control.stop();
            } else {
                lifecycle.mark_exited();
            }
            for waiter in waiters {
                assert_eq!(waiter.join().unwrap(), Err(ControlReason::TerminalOutcome));
            }
            assert!(terminating.elapsed() < WAIT / 2);
        });
        assert_error(
            control.request_pause(),
            "request_pause",
            ControlReason::InvalidState,
        );
        assert_error(control.resume(), "resume", ControlReason::InvalidState);
    }
}

#[test]
fn driver_requires_a_distinct_ack_from_every_vcpu_in_the_current_epoch() {
    for count in [1, 64] {
        let (mut events, lifecycle, control) = fixture(true);
        control.request_pause().unwrap();
        assert!(lifecycle.begin_run().unwrap());
        assert!(matches!(lifecycle.begin_run(), Err(Error::AlreadyRan)));
        assert_eq!(control.status(), VmStatus::Pausing);
        assert_error(
            control.request_pause(),
            "request_pause",
            ControlReason::InvalidState,
        );
        assert_error(control.resume(), "resume", ControlReason::InvalidState);
        let epoch = lifecycle.state().epoch;
        for id in 0..count - 1 {
            lifecycle.state().acknowledge(epoch, id);
        }
        if count > 1 {
            lifecycle.state().acknowledge(epoch, 0);
        }
        lifecycle.state().acknowledge(epoch, count);
        lifecycle.state().acknowledge(epoch - 1, count - 1);
        lifecycle.drive(count);
        assert_error(
            control.wait_paused(Duration::ZERO),
            "wait_paused",
            ControlReason::DeadlineTimeout,
        );
        for _ in 0..2 {
            lifecycle.state().acknowledge(epoch, count - 1);
        }
        assert!(!lifecycle.drive(count));
        assert_eq!(control.status(), VmStatus::Paused);
        control.wait_paused(Duration::ZERO).unwrap();

        let other = control.clone();
        let resume = thread::spawn(move || other.resume());
        assert!(events.wait(Some(WAIT)).unwrap().is_none());
        assert!(!lifecycle.drive(count));
        resume.join().unwrap().unwrap();
        assert_eq!(control.status(), VmStatus::Running);
        assert_error(
            control.wait_paused(Duration::ZERO),
            "wait_paused",
            ControlReason::InvalidState,
        );
    }
}

#[test]
fn epoch_overflow_rejects_pause_without_claiming_the_slot() {
    let (_, lifecycle, control) = fixture(true);
    lifecycle.begin_run().unwrap();
    lifecycle.state().epoch = u64::MAX;
    assert_error(
        control.request_pause(),
        "request_pause",
        ControlReason::InvalidState,
    );
    assert_eq!(control.status(), VmStatus::Running);
    assert!(lifecycle.state().command.is_none());
}

#[test]
fn running_pause_posts_without_blocking_and_survives_wait_timeouts() {
    let (mut events, lifecycle, control) = fixture(true);
    lifecycle.begin_run().unwrap();
    control.request_pause().unwrap();
    assert_eq!(control.status(), VmStatus::Running);
    assert_error(
        control.request_pause(),
        "request_pause",
        ControlReason::InvalidState,
    );
    for timeout in [Duration::ZERO, Duration::from_millis(10)] {
        assert_error(
            control.wait_paused(timeout),
            "wait_paused",
            ControlReason::DeadlineTimeout,
        );
    }
    let wake_wait = Instant::now();
    assert!(events.wait(Some(WAIT)).unwrap().is_none());
    assert!(wake_wait.elapsed() < WAIT / 2);
    assert!(matches!(lifecycle.state().command, Some(Command::Park(1))));

    assert!(lifecycle.drive(1));
    assert_eq!(control.status(), VmStatus::Pausing);
    assert_error(
        control.request_pause(),
        "request_pause",
        ControlReason::InvalidState,
    );
    assert_error(
        control.wait_paused(Duration::ZERO),
        "wait_paused",
        ControlReason::DeadlineTimeout,
    );
    lifecycle.state().acknowledge(1, 0);
    assert!(!lifecycle.drive(1));
    control.wait_paused(Duration::ZERO).unwrap();
}

#[test]
fn pause_timeout_cancels_own_unconsumed_park_and_advances_epoch() {
    let (mut events, lifecycle, control) = fixture(true);
    lifecycle.begin_run().unwrap();

    assert_error(
        control.pause(Duration::from_millis(10)),
        "pause",
        ControlReason::PauseCancelled,
    );
    assert_eq!(control.status(), VmStatus::Running);
    assert!(events.wait(Some(WAIT)).unwrap().is_none());
    assert!(lifecycle.state().command.is_none());
    assert_eq!(lifecycle.state().epoch, 1);
    assert_eq!(lifecycle.state().completed_epoch, 0);

    #[cfg(target_arch = "x86_64")]
    {
        lifecycle.finish_startup();
        let (reply, result) = mpsc::sync_channel(1);
        lifecycle
            .submit_cpu(crate::control::CpuRequest {
                operation: crate::control::CpuOperation::Resize(2),
                reply,
            })
            .unwrap();
        lifecycle.finish_cpu(Ok(2));
        assert_eq!(result.recv_timeout(WAIT).unwrap().unwrap(), 2);
    }

    // A later pause uses epoch 2 instead of reusing the cancelled epoch 1.
    control.request_pause().unwrap();
    assert!(matches!(lifecycle.state().command, Some(Command::Park(2))));
    assert!(lifecycle.drive(1));
    assert_eq!(control.status(), VmStatus::Pausing);
    assert_eq!(lifecycle.state().epoch, 2);
    // An already-accepted Pausing transition is not disturbed by pause() timing out,
    // and owning await_pause still reports DeadlineTimeout (distinct from PauseCancelled).
    assert_error(
        control.pause(Duration::from_millis(10)),
        "pause",
        ControlReason::InvalidState,
    );
    let consumed_state = lifecycle.state();
    assert_error(
        lifecycle
            .await_pause(consumed_state, 2, Duration::ZERO, true)
            .map_err(|reason| super::control_error("pause", reason)),
        "pause",
        ControlReason::DeadlineTimeout,
    );
    assert_error(
        control.wait_paused(Duration::ZERO),
        "wait_paused",
        ControlReason::DeadlineTimeout,
    );
    assert_eq!(control.status(), VmStatus::Pausing);
    lifecycle.state().acknowledge(2, 0);
    assert!(!lifecycle.drive(1));
    control.wait_paused(Duration::ZERO).unwrap();
}

#[test]
fn concurrent_wait_paused_sees_invalid_state_when_pause_cancels_epoch() {
    let (_, lifecycle, control) = fixture(true);
    lifecycle.begin_run().unwrap();

    thread::scope(|scope| {
        let (ready, waiting) = mpsc::channel();
        let (cancelled_tx, cancelled_rx) = mpsc::channel();
        let owner = {
            let lifecycle = Arc::clone(&lifecycle);
            scope.spawn(move || {
                let mut state = lifecycle.state();
                let epoch = lifecycle.enqueue_pause(&mut state, "pause").unwrap();
                assert_eq!(epoch, 1);
                ready.send(epoch).unwrap();
                drop(state);
                let deadline = Instant::now() + WAIT;
                while !lifecycle
                    .state()
                    .pause_waiters
                    .iter()
                    .any(|(entry_epoch, waiters, _)| *entry_epoch == epoch && *waiters == 1)
                {
                    assert!(Instant::now() < deadline, "waiter never registered");
                    thread::yield_now();
                }
                let state = lifecycle.state();
                let result = lifecycle
                    .await_pause(state, epoch, Duration::ZERO, true)
                    .map_err(|reason| super::control_error("pause", reason));
                cancelled_tx.send(()).unwrap();
                result
            })
        };
        let waiter = {
            let lifecycle = Arc::clone(&lifecycle);
            scope.spawn(move || {
                let epoch = waiting.recv_timeout(WAIT).unwrap();
                let state = lifecycle.state();
                lifecycle
                    .await_pause(state, epoch, WAIT, false)
                    .map_err(|reason| super::control_error("wait_paused", reason))
            })
        };

        assert_error(
            owner.join().unwrap(),
            "pause",
            ControlReason::PauseCancelled,
        );
        cancelled_rx.recv_timeout(WAIT).unwrap();
        assert_error(
            waiter.join().unwrap(),
            "wait_paused",
            ControlReason::InvalidState,
        );
        assert_eq!(lifecycle.state().epoch, 1);
        assert!(lifecycle.state().command.is_none());

        // A subsequent pause advances to epoch 2 and completes cleanly without
        // disturbing the already-rejected epoch-1 waiter.
        control.request_pause().unwrap();
        assert!(matches!(lifecycle.state().command, Some(Command::Park(2))));
        assert!(lifecycle.drive(1));
        lifecycle.state().acknowledge(2, 0);
        assert!(!lifecycle.drive(1));
        control.wait_paused(Duration::ZERO).unwrap();
        assert!(lifecycle.state().pause_waiters.is_empty());
    });
}

#[test]
fn cancelled_waiter_returns_invalid_state_even_after_later_epoch_completes() {
    let (_, lifecycle, control) = fixture(true);
    lifecycle.begin_run().unwrap();

    thread::scope(|scope| {
        let (registered, ready) = mpsc::channel();
        let waiter = {
            let lifecycle = Arc::clone(&lifecycle);
            scope.spawn(move || {
                let state = lifecycle.state();
                registered.send(()).unwrap();
                lifecycle
                    .await_pause(state, 1, WAIT, false)
                    .map_err(|reason| super::control_error("wait_paused", reason))
            })
        };

        // Queue epoch 1 while the waiter enters wait_timeout_while for epoch 1.
        control.request_pause().unwrap();
        ready.recv_timeout(WAIT).unwrap();
        let deadline = Instant::now() + WAIT;
        while !lifecycle
            .state()
            .pause_waiters
            .iter()
            .any(|(epoch, waiters, _)| *epoch == 1 && *waiters == 1)
        {
            assert!(Instant::now() < deadline, "waiter never registered");
            thread::yield_now();
        }

        // Hold the lifecycle lock across cancellation AND full completion of
        // epoch 2 so the epoch-1 waiter only wakes after `completed_epoch == 2`.
        {
            let mut state = lifecycle.state();
            assert!(matches!(state.command, Some(Command::Park(1))));
            state.command = None;
            state.epoch = 1;
            state.mark_pause_waiters_cancelled(1);
            state.start_pause(2);
            state.acknowledge(2, 0);
            state.completed_epoch = 2;
            state.status = VmStatus::Paused;
            lifecycle.changed.notify_all();
        }

        assert_error(
            waiter.join().unwrap(),
            "wait_paused",
            ControlReason::InvalidState,
        );
        assert!(lifecycle.state().pause_waiters.is_empty());
    });
}

#[test]
fn competing_clones_claim_only_one_command_slot() {
    let (mut events, lifecycle, control) = fixture(true);
    lifecycle.begin_run().unwrap();

    for (operation, request) in [
        (
            "request_pause",
            VmControl::request_pause as fn(&VmControl) -> crate::Result<()>,
        ),
        ("resume", VmControl::resume),
        ("request_pause", VmControl::request_pause),
    ] {
        let start = Arc::new(Barrier::new(2));
        let (done, result) = mpsc::channel();
        let callers = [control.clone(), control.clone()].map(|control| {
            let (start, done) = (start.clone(), done.clone());
            thread::spawn(move || {
                start.wait();
                done.send(request(&control)).unwrap();
            })
        });
        if operation == "request_pause" {
            let outcomes = [
                result.recv_timeout(WAIT).unwrap(),
                result.recv_timeout(WAIT).unwrap(),
            ];
            match outcomes {
                [Ok(()), rejected] | [rejected, Ok(())] => {
                    assert_error(rejected, operation, ControlReason::InvalidState);
                }
                results => panic!("expected one pause winner: {results:?}"),
            }
            assert!(events.wait(Some(WAIT)).unwrap().is_none());
            assert!(lifecycle.drive(1));
            let epoch = lifecycle.state().epoch;
            if epoch > 1 {
                lifecycle.state().acknowledge(epoch - 1, 0);
                lifecycle.drive(1);
                assert_error(
                    control.wait_paused(Duration::ZERO),
                    "wait_paused",
                    ControlReason::DeadlineTimeout,
                );
            }
            lifecycle.state().acknowledge(epoch, 0);
            lifecycle.drive(1);
            control.wait_paused(Duration::ZERO).unwrap();
        } else {
            let rejected = result.recv_timeout(WAIT).unwrap();
            assert!(events.wait(Some(WAIT)).unwrap().is_none());
            assert!(!lifecycle.drive(1));
            assert_error(rejected, operation, ControlReason::InvalidState);
            result.recv_timeout(WAIT).unwrap().unwrap();
        }
        for caller in callers {
            caller.join().unwrap();
        }
    }
}

#[test]
fn terminal_stop_rejects_queued_and_accepted_operations() {
    for (operation, accepted) in [
        ("request_pause", false),
        ("request_pause", true),
        ("resume", false),
    ] {
        let (mut events, lifecycle, control) = fixture(true);
        if operation == "resume" {
            control.request_pause().unwrap();
        }
        lifecycle.begin_run().unwrap();
        if operation == "resume" {
            lifecycle.state().acknowledge(1, 0);
            lifecycle.drive(1);
        }

        let other = control.clone();
        let (ready, waiting) = mpsc::channel();
        let (wait_op, request) = if operation == "request_pause" {
            control.request_pause().unwrap();
            let lifecycle = Arc::clone(&lifecycle);
            (
                "wait_paused",
                thread::spawn(move || {
                    let state = lifecycle.state();
                    let Some(Command::Park(epoch)) = state.command else {
                        panic!("pause was never queued");
                    };
                    // Signal while holding the lock so teardown cannot run
                    // before this waiter releases it in the condition wait.
                    ready.send(()).unwrap();
                    lifecycle
                        .await_pause(state, epoch, WAIT, false)
                        .map_err(|reason| super::control_error("wait_paused", reason))
                }),
            )
        } else {
            ("resume", thread::spawn(move || other.resume()))
        };
        if operation == "request_pause" {
            waiting.recv_timeout(WAIT).unwrap();
        }
        assert!(events.wait(Some(WAIT)).unwrap().is_none());
        if accepted {
            assert!(lifecycle.drive(1));
            events.sender().send(Event::GuestShutdown);
            lifecycle.state().acknowledge(1, 0);
            assert!(!lifecycle.drive(1));
            assert_ne!(control.status(), VmStatus::Paused);
            lifecycle.mark_stopping();
        } else {
            control.stop();
        }
        assert_error(
            request.join().unwrap(),
            wait_op,
            ControlReason::TerminalOutcome,
        );
        assert_error(
            control.wait_paused(Duration::ZERO),
            "wait_paused",
            ControlReason::TerminalOutcome,
        );
    }
}

#[test]
fn device_less_validation_rejects_each_userspace_device() {
    let empty = VmConfig {
        vcpu_count: 1,
        max_vcpus: 1,
        memory_mib: 16,
        kernel: std::path::PathBuf::from("vmlinux").into(),
        cmdline: String::new(),
        initramfs: None,
        disks: Vec::new(),
        filesystem: None,
        vsock: None,
        network: None,
        virtio_console: false,
        nested_virtualization: false,
        hotplug_mib: 0,
    };
    empty.validate_device_less().unwrap();
    assert!(matches!(
        VmConfig {
            vcpu_count: 0,
            ..empty.clone()
        }
        .validate_device_less(),
        Err(Error::InvalidVcpuCount(0))
    ));

    for config in [
        VmConfig {
            disks: vec![DiskConfig {
                block_id: "data".into(),
                path: "disk.raw".into(),
                format: DiskFormat::Raw,
                read_only: true,
            }],
            ..empty.clone()
        },
        VmConfig {
            filesystem: Some(FsConfig {
                tag: "shared".into(),
                shares: Vec::new(),
            }),
            ..empty.clone()
        },
        VmConfig {
            vsock: Some(VsockConfig {
                cid: 3,
                listen: Vec::new(),
                connect: Vec::new(),
            }),
            ..empty.clone()
        },
        VmConfig {
            network: Some(NetConfig {
                path: "network.sock".into(),
                mac: [2, 0, 0, 0, 0, 1],
            }),
            ..empty.clone()
        },
        VmConfig {
            virtio_console: true,
            ..empty.clone()
        },
        VmConfig {
            hotplug_mib: 128,
            ..empty
        },
    ] {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let error = crate::Vm::new_device_less(config).unwrap_err();
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        let error = config.validate_device_less().unwrap_err();

        assert!(matches!(
            error,
            Error::Control {
                operation: "new_device_less",
                reason: ControlReason::UnsupportedDevice,
            }
        ));
    }
}

#[test]
fn paused_state_rejects_request_pause() {
    let (_, lifecycle, control) = fixture(true);
    control.request_pause().unwrap();
    lifecycle.begin_run().unwrap();
    lifecycle.state().acknowledge(1, 0);
    assert!(!lifecycle.drive(1));
    assert_eq!(control.status(), VmStatus::Paused);

    assert_error(
        control.request_pause(),
        "request_pause",
        ControlReason::InvalidState,
    );
    assert_eq!(control.status(), VmStatus::Paused);
    assert!(lifecycle.state().command.is_none());
}

#[test]
fn wait_paused_succeeds_for_epoch_1_after_resume_and_epoch_2_request() {
    let (_, lifecycle, control) = fixture(true);
    lifecycle.begin_run().unwrap();
    control.request_pause().unwrap();

    thread::scope(|scope| {
        let (ready, waiting) = mpsc::channel();
        let waiter = {
            let lifecycle = Arc::clone(&lifecycle);
            scope.spawn(move || {
                let state = lifecycle.state();
                let Some(Command::Park(epoch)) = state.command else {
                    panic!("pause was never queued");
                };
                assert_eq!(epoch, 1);
                // Signal while holding the lock so the state transitions below
                // happen while this waiter is blocked in `await_pause`.
                ready.send(()).unwrap();
                lifecycle
                    .await_pause(state, epoch, WAIT, false)
                    .map_err(|reason| super::control_error("wait_paused", reason))
            })
        };

        waiting.recv_timeout(WAIT).unwrap();
        {
            let mut state = lifecycle.state();
            state.command = None;
            state.start_pause(1);
            state.acknowledge(1, 0);
            state.completed_epoch = 1;
            state.status = VmStatus::Paused;
            // Advance through resume and a second pause request before waking
            // the epoch-1 waiter, so it observes epoch 2 in `Pausing`.
            state.status = VmStatus::Running;
            state.start_pause(2);
            lifecycle.changed.notify_all();
        }

        waiter.join().unwrap().unwrap();
        assert_eq!(control.status(), VmStatus::Pausing);
        assert_error(
            control.wait_paused(Duration::ZERO),
            "wait_paused",
            ControlReason::DeadlineTimeout,
        );
    });
}
