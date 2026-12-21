// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

use std::{sync::Mutex, time::Instant};

use boxlite_hypervisor::{Vm as _, X86BootRegisters};

use crate::{
    ControlReason, VmControl,
    chipset::ChipsetBuilder,
    control::ControlRegistry,
    events::EventLoop,
    lifecycle::Lifecycle,
    mock_vm::{Call, MockMpState, MockVm, capture_warnings},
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
            vm.drive();
            assert_eq!(reply.try_recv().unwrap().unwrap(), boot_count);
            assert_eq!(vm.driver.attached_mask(), cpu_mask(boot_count));
            entries.lock().unwrap().clear();
        }
        run(&mut vm);
    });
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
            vm.drive();
            assert!(matches!(vm.driver.slots[3], Slot::Detached(_)));
            assert_eq!(reply.try_recv().unwrap().unwrap(), 3);
        });
    }
    with_test_vm(
        MockVm::new().with_mp_state(MockMpState::ReadFailed),
        4,
        |vm| {
            let reply = vm.control.enqueue_vcpu_resize(3).unwrap();
            vm.drive();
            assert!(matches!(vm.driver.slots[3], Slot::Detached(_)));
            let result = reply.try_recv().unwrap();
            assert!(matches!(
                result,
                Err(Error::VcpuResizeUnsettled(reason))
                    if matches!(*reason, Error::Hypervisor(boxlite_hypervisor::Error::ConfigureVcpu {
                        id: 3, operation: "read MP state", ..
                    }))
            ));
            assert!(matches!(
                vm.control.enqueue_vcpu_resize(2),
                Err(Error::Control {
                    reason: ControlReason::InvalidState,
                    ..
                })
            ));
            vm.control.request_pause().unwrap();
        },
    );
}

#[test]
fn hard_revoke_kick_failure_stops_the_vm_and_resolves_resize() {
    let kick_error = Arc::new(Mutex::new(None));
    let host_vm = MockVm::new().with_kick_error(3, Arc::clone(&kick_error));
    let calls = host_vm.log();
    let mut answer = None;

    with_test_vm(host_vm, 4, |vm| {
        answer = Some(vm.control.enqueue_vcpu_resize(2).unwrap());
        *kick_error.lock().unwrap() = Some(ErrorKind::BrokenPipe);
        vm.drive();
        // Allow the shutdown guard to wake the worker still in the guest.
        *kick_error.lock().unwrap() = None;
        let event = vm.events.wait(Some(Duration::ZERO)).unwrap();
        assert!(
            matches!(
                event,
                Some(Event::VcpuFailed(Error::Hypervisor(
                    boxlite_hypervisor::Error::KickVcpu { id: 3, .. }
                )))
            ),
            "{event:?}"
        );
        assert!(matches!(vm.driver.slots[3], Slot::Attached(_)));
    });
    assert!(matches!(
        answer.unwrap().try_recv(),
        Ok(Err(Error::VmNotRunning))
    ));
    assert!(calls.lock().unwrap().contains(&Call::DropVcpu { id: 3 }));
}
