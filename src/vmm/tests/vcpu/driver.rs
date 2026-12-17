// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

use std::sync::Mutex;

use boxlite_hypervisor::{Vm as _, X86BootRegisters};

use crate::{
    ControlReason, VmControl,
    chipset::ChipsetBuilder,
    control::ControlRegistry,
    events::EventLoop,
    lifecycle::Lifecycle,
    mock_vm::{Call, CpuOperation, CpuPause, MockMpState, MockVm, capture_warnings},
};

use super::*;

const WAIT: Duration = Duration::from_secs(5);

struct TestVm<'scope, 'env: 'scope> {
    driver: VcpuRun<'scope, 'env, MockVm>,
    scope: &'scope Scope<'scope, 'env>,
    events: EventLoop,
    control: VmControl,
}

impl TestVm<'_, '_> {
    fn drive(&mut self) {
        self.driver.drive(self.scope, || Ok(()));
    }

    fn drive_until(&mut self, message: &str, mut ready: impl FnMut(&Self) -> bool) {
        let start = Instant::now();
        while !ready(self) {
            assert!(start.elapsed() < WAIT, "{message}");
            assert!(
                self.events
                    .wait(Some(self.driver.interval()))
                    .unwrap()
                    .is_none()
            );
            self.drive();
        }
    }

    fn expire_transfer(&mut self) {
        self.driver.transfer.as_mut().unwrap().started -= WORKER_DEADLINE;
        self.drive();
    }

    fn assert_resize_and_pause_closed(&self) {
        assert_eq!(self.control.status(), VmStatus::Running);
        assert!(matches!(
            self.control.enqueue_vcpu_resize(2),
            Err(Error::Control {
                reason: ControlReason::InvalidState,
                ..
            })
        ));
        assert!(matches!(
            self.control.request_pause(),
            Err(Error::Control {
                reason: ControlReason::InvalidState,
                ..
            })
        ));
    }
}

fn with_test_vm(host_vm: MockVm, boot_count: u8, run: impl FnOnce(&mut TestVm<'_, '_>)) {
    let host_vm = Arc::new(host_vm);
    let entries = host_vm.entries();
    let events = EventLoop::new().unwrap();
    let sender = events.sender();
    let lifecycle = Arc::new(Lifecycle::new(sender.clone(), true));
    let mut control = ControlRegistry::default().finish(Arc::clone(&lifecycle));
    control.max_vcpus = 4;
    let chipset = ChipsetBuilder::new(host_vm.clone(), sender.clone())
        .build()
        .unwrap();
    let workers = Workers {
        host_vm: host_vm.as_ref(),
        boot_count: 4,
        startup: crate::vcpu::Startup::Boot(&X86BootRegisters::default(), lifecycle.nesting),
        chipset: &chipset,
        sender: &sender,
        lifecycle: &lifecycle,
    };
    assert!(lifecycle.begin_run().unwrap());

    thread::scope(|scope| {
        let mut driver = VcpuRun::new(&workers);
        driver.spawn_boot(scope).unwrap();
        let mut vm = TestVm {
            driver,
            scope,
            events,
            control,
        };
        vm.drive_until("boot vCPU never entered the guest", |_| {
            workers.lifecycle.startup_complete() && entries.lock().unwrap().contains(&3)
        });
        if boot_count < 4 {
            let reply = vm.control.enqueue_vcpu_resize(boot_count).unwrap();
            vm.drive_until("initial shrink did not complete", |vm| {
                vm.driver.attached_mask() == cpu_mask(boot_count) && vm.driver.transfer.is_none()
            });
            assert_eq!(reply.try_recv().unwrap().unwrap(), boot_count);
            entries.lock().unwrap().clear();
        }
        run(&mut vm);
    });
}

fn assert_deadline(reply: Receiver<Result<u8>>, expected: &str) -> Box<Error> {
    let result = reply.try_recv().expect("resize reply");
    let Err(Error::VcpuResizeUnsettled(reason)) = result else {
        panic!("expected unsettled resize, got {result:?}");
    };
    assert_eq!(reason.to_string(), expected);
    reason
}

#[test]
fn revoke_diagnostic_distinguishes_startup_and_runnable_states() {
    for (state, warning_count) in [
        (MockMpState::AwaitingStartup, 0),
        (MockMpState::Runnable, 1),
    ] {
        with_test_vm(MockVm::new().with_mp_state(state), 4, |vm| {
            let workers = vm.driver.vcpus;
            let vcpu = workers.host_vm.create_vcpu(3).unwrap();
            let (output, warnings) = capture_warnings(|| workers.detach(vcpu, 3, true).unwrap());
            assert!(matches!(output, WorkerOutput::Detached(_, Ok(()))));
            assert_eq!(warnings.len(), warning_count, "{state:?}: {warnings:?}");

            let reply = vm.control.enqueue_vcpu_resize(3).unwrap();
            vm.drive_until("CPU 3 did not retire", |vm| {
                matches!(vm.driver.slots[3], Slot::Detached(_))
            });
            assert_eq!(reply.try_recv().unwrap().unwrap(), 3);
        });
    }
    with_test_vm(
        MockVm::new().with_mp_state(MockMpState::ReadFailed),
        4,
        |vm| {
            let reply = vm.control.enqueue_vcpu_resize(3).unwrap();
            vm.drive_until("CPU 3 did not detach", |vm| {
                matches!(vm.driver.slots[3], Slot::Detached(_))
            });
            let result = reply.try_recv().unwrap();
            assert!(matches!(
                result,
                Err(Error::VcpuResizeUnsettled(reason))
                    if matches!(*reason, Error::Hypervisor(boxlite_hypervisor::Error::ConfigureVcpu {
                        id: 3, operation: "read MP state", ..
                    }))
            ));
        },
    );
}

#[test]
fn timed_out_revoke_retries_kick_and_joins_without_advancing_resize() {
    let kick_error = Arc::new(Mutex::new(None));
    let host_vm = MockVm::new().with_kick_error(3, Arc::clone(&kick_error));

    with_test_vm(host_vm, 4, |vm| {
        let reply = vm.control.enqueue_vcpu_resize(2).unwrap();
        vm.drive();
        assert_eq!(
            vm.driver.transfer.as_ref().map(|transfer| transfer.id),
            Some(3)
        );
        *kick_error.lock().unwrap() = Some(ErrorKind::WouldBlock);
        vm.drive();
        vm.expire_transfer();
        *kick_error.lock().unwrap() = None;
        let reason = assert_deadline(reply, "vCPU 3 revoke did not complete before the deadline");
        assert!(matches!(*reason, Error::ParkTimedOut { vcpu: 3 }));

        vm.drive_until("timed-out revoke did not join CPU 3", |vm| {
            matches!(vm.driver.slots[3], Slot::Detached(_))
        });
        assert_eq!(vm.driver.attached_mask(), 0b0111);
        vm.assert_resize_and_pause_closed();
    });
}

#[test]
fn timed_out_grant_joins_without_authorizing_the_worker() {
    let (bind, entered, release) = CpuPause::new(2, CpuOperation::Bind);
    let host_vm = MockVm::new().with_cpu_pause(bind);
    let entries = host_vm.entries();
    let calls = host_vm.log();

    with_test_vm(host_vm, 1, move |vm| {
        let reply = vm.control.enqueue_vcpu_resize(4).unwrap();
        assert!(matches!(
            vm.control.enqueue_vcpu_resize(1),
            Err(Error::VcpuResizeBusy)
        ));
        vm.drive_until("CPU 2 was never granted a transfer", |vm| {
            vm.driver
                .transfer
                .as_ref()
                .is_some_and(|transfer| transfer.id == 2)
        });
        entered.recv_timeout(WAIT).unwrap();
        vm.expire_transfer();
        release.send(()).unwrap();
        let reason = assert_deadline(reply, "vCPU 2 grant did not complete before the deadline");
        assert!(matches!(*reason, Error::GrantTimedOut { vcpu: 2 }));

        vm.drive_until("timed-out grant did not join CPU 2", |vm| {
            matches!(vm.driver.slots[2], Slot::Detached(_))
        });
        assert_eq!(vm.driver.attached_mask(), 0b0011);
        assert!(!entries.lock().unwrap().contains(&2));
        assert!(!calls.lock().unwrap().contains(&Call::ResumeVcpu { id: 3 }));
        vm.assert_resize_and_pause_closed();
    });
}

#[test]
fn hard_revoke_kick_failure_keeps_the_worker_for_stop() {
    let kick_error = Arc::new(Mutex::new(None));
    let host_vm = MockVm::new().with_kick_error(3, Arc::clone(&kick_error));
    let calls = host_vm.log();

    with_test_vm(host_vm, 4, |vm| {
        let reply = vm.control.enqueue_vcpu_resize(2).unwrap();
        vm.drive();
        *kick_error.lock().unwrap() = Some(ErrorKind::BrokenPipe);
        vm.drive();
        *kick_error.lock().unwrap() = None;
        assert!(matches!(
            reply.try_recv(),
            Ok(Err(Error::VcpuResizeUnsettled(_)))
        ));
        vm.drive();
        assert!(
            matches!(
                vm.driver.transfer.as_ref(),
                Some(Transfer {
                    id: 3,
                    progress: None,
                    kind: TransferKind::Revoke {
                        kick_pending: false
                    },
                    ..
                })
            ),
            "hard revoke kick was left scheduled for retry"
        );
        vm.assert_resize_and_pause_closed();
        vm.control.stop();
    });
    assert!(calls.lock().unwrap().contains(&Call::DropVcpu { id: 3 }));
}
