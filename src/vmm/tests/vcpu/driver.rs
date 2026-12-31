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
        boot_count,
        max_vcpus: 4,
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
            workers.lifecycle.startup_phase() == StartupPhase::Checkpoint
                && entries.lock().unwrap().contains(&u32::from(boot_count - 1))
        });
        run(&mut vm);
    });
}

#[test]
#[cfg(target_os = "linux")]
fn capture_requires_the_granted_prefix_to_be_attached_and_paused() {
    with_test_vm(MockVm::new(), 2, |vm| {
        assert!(vm.driver.can_capture(0b0011));
        assert!(!vm.driver.can_capture(0b0101));
        vm.driver.slots.swap(1, 2);
        assert!(!vm.driver.can_capture(0b0101));
        assert!(!vm.driver.can_capture(0b0011));
        vm.driver.slots.swap(1, 2);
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

#[test]
fn startup_wakes_event_loop_without_kick_retry_timeout() {
    for (boot_count, max_vcpus) in [(1u8, 1u8), (2u8, 4u8)] {
        let host_vm = Arc::new(MockVm::new());
        let entries = host_vm.entries();
        let events = EventLoop::new().unwrap();
        let sender = events.sender();
        let lifecycle = Arc::new(Lifecycle::new(sender.clone(), true));
        let chipset = ChipsetBuilder::new(host_vm.clone(), sender.clone())
            .build()
            .unwrap();
        let workers = Workers {
            host_vm: host_vm.as_ref(),
            boot_count,
            max_vcpus,
            startup: crate::vcpu::Startup::Boot(&X86BootRegisters::default(), lifecycle.nesting),
            chipset: &chipset,
            sender: &sender,
            lifecycle: &lifecycle,
        };
        assert!(lifecycle.begin_run().unwrap());

        thread::scope(|scope| {
            let mut driver = VcpuRun::new(&workers);
            driver.spawn_boot(scope).unwrap();
            let mut events = events;
            let start = Instant::now();
            // Use a timeout far larger than KICK_RETRY so any missing wake
            // (kick registration or surplus detach) blocks and fails loudly.
            while workers.lifecycle.startup_phase() != StartupPhase::Checkpoint {
                assert!(
                    start.elapsed() < Duration::from_millis(500),
                    "startup stalled waiting for wake (boot={boot_count}, max={max_vcpus})"
                );
                assert!(events.wait(Some(WAIT)).unwrap().is_none());
                driver.drive(scope, || Ok(()));
            }
            assert!(
                start.elapsed() < Duration::from_millis(500),
                "startup took too long (boot={boot_count}, max={max_vcpus}): {:?}",
                start.elapsed()
            );
            let wait_entry = Instant::now();
            while !entries.lock().unwrap().contains(&u32::from(boot_count - 1)) {
                assert!(wait_entry.elapsed() < WAIT, "boot vCPU never entered guest");
                thread::yield_now();
            }
        });
    }
}
