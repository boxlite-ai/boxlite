// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! KVM restore checks that depend on the host clock capabilities.
//!
//! These live under `tests/` because they cannot run everywhere: the result
//! depends on whether KVM advertises `KVM_CLOCK_REALTIME`. The `vm` nextest
//! profile still runs them wherever the capability is present.

use std::{
    io,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use kvm_ioctls::Cap;

use super::super::features::{MSR_IA32_TSC, snapshot_msrs};
use super::KvmVm;
use super::tests::{snapshot_cpuid, snapshot_with_realtime};
use crate::{Error, X86RestoreOptions};

#[test]
#[ignore = "requires Linux x86_64 with access to /dev/kvm"]
fn restore_with_clock_realtime_advances_the_clock_by_downtime() {
    const DOWNTIME: u64 = 60 * 1_000_000_000;
    // The fixture stamps realtime before the destination exists, so the
    // upper bound must include fixture and capability-check time too.
    let started = Instant::now();
    let state = snapshot_with_realtime(DOWNTIME);
    let destination = KvmVm::new().unwrap();
    let host_mask = destination.fd.check_extension_int(Cap::AdjustClock);
    assert!(
        host_mask >= 0,
        "KVM_CHECK_EXTENSION(KVM_CAP_ADJUST_CLOCK) failed: {host_mask}"
    );
    // The snapshot always carries the flag, so only host support is in question.
    if host_mask & kvm_bindings::KVM_CLOCK_REALTIME as i32 == 0 {
        let error = destination
            .restore_before_vcpus_with_options(
                &state,
                X86RestoreOptions {
                    clock_realtime: true,
                },
            )
            .unwrap_err();
        let Error::VmState { source, .. } = error else {
            panic!("unexpected error: {error:?}");
        };
        assert_eq!(source.kind(), io::ErrorKind::Unsupported);
        eprintln!("skipping clock realtime restore: host KVM lacks KVM_CLOCK_REALTIME");
        return;
    }
    destination
        .restore_before_vcpus_with_options(
            &state,
            X86RestoreOptions {
                clock_realtime: true,
            },
        )
        .unwrap();
    let advanced = destination
        .fd
        .get_clock()
        .unwrap()
        .clock
        .saturating_sub(state.clock.clock);
    assert!(
        advanced >= DOWNTIME,
        "clock advanced {advanced} ns, expected at least {DOWNTIME}"
    );
    assert!(
        advanced < DOWNTIME + started.elapsed().as_nanos() as u64 + 1_000_000_000,
        "clock advanced {advanced} ns, expected close to {DOWNTIME}"
    );
}

#[test]
#[ignore = "requires Linux x86_64 with access to /dev/kvm"]
fn restore_with_clock_realtime_advances_the_vcpu_tsc_with_kvmclock() {
    const DOWNTIME: u64 = 60 * 1_000_000_000;
    const TOLERANCE_NS: u128 = 15_000_000;

    let source = KvmVm::new().unwrap();
    let mut cpu = source.create_vcpu(0).unwrap();
    cpu.set_cpu_features(&snapshot_cpuid(&source), &[]).unwrap();
    if !cpu.fd.has_tsc_offset().unwrap() {
        eprintln!("skipping clock realtime TSC test: KVM does not expose TSC offset controls");
        return;
    }

    // Save the platform clock before the vCPU: the TSC restore anchor is
    // `state.clock.clock`. The two captures are not simultaneous, so the
    // measured capture window is added to the comparison tolerance.
    let capture_started = Instant::now();
    let mut state = source.save_state().unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64;
    state.clock.flags |= kvm_bindings::KVM_CLOCK_REALTIME;
    state.clock.realtime = now - DOWNTIME;
    let saved_clock = state.clock.clock;
    let vcpu_state = cpu.save_state().unwrap();
    let capture_window_ns = capture_started.elapsed().as_nanos();
    let saved_tsc = vcpu_state
        .msrs
        .iter()
        .find(|entry| entry.index == MSR_IA32_TSC)
        .unwrap()
        .data;
    assert!(vcpu_state.tsc_khz > 0, "expected a non-zero TSC frequency");
    // Release the source worker's kick signal before creating the destination vCPU.
    drop(cpu);
    drop(source);

    let destination = KvmVm::new().unwrap();
    let host_mask = destination.fd.check_extension_int(Cap::AdjustClock);
    assert!(
        host_mask >= 0,
        "KVM_CHECK_EXTENSION(KVM_CAP_ADJUST_CLOCK) failed: {host_mask}"
    );
    if host_mask & kvm_bindings::KVM_CLOCK_REALTIME as i32 == 0 {
        eprintln!("skipping clock realtime TSC test: host KVM lacks KVM_CLOCK_REALTIME");
        return;
    }
    destination
        .restore_before_vcpus_with_options(
            &state,
            X86RestoreOptions {
                clock_realtime: true,
            },
        )
        .unwrap();
    let restored_clock = destination.fd.get_clock().unwrap().clock;
    let mut restored = destination.create_vcpu(0).unwrap();
    restored.restore_state(&vcpu_state).unwrap();
    let restored_tsc = snapshot_msrs(&restored.fd, &[MSR_IA32_TSC]).unwrap()[0].data;

    // The restore anchors the TSC to `state.clock.clock`, the saved clock
    // captured before the vCPU save. Anchoring to the restored clock instead
    // would leave the TSC at `saved_tsc` and fail this comparison.
    let clock_advanced_ns = restored_clock.saturating_sub(saved_clock) as u128;
    assert!(
        clock_advanced_ns >= u128::from(DOWNTIME),
        "clock advanced {clock_advanced_ns} ns, expected at least {DOWNTIME}"
    );
    let tsc_advanced_ns = u128::from(restored_tsc.wrapping_sub(saved_tsc)) * 1_000_000
        / u128::from(vcpu_state.tsc_khz);
    assert!(
        tsc_advanced_ns >= u128::from(DOWNTIME),
        "guest TSC advanced {tsc_advanced_ns} ns, expected at least {DOWNTIME}"
    );
    let tolerance_ns = TOLERANCE_NS + capture_window_ns;
    assert!(
        tsc_advanced_ns.abs_diff(clock_advanced_ns) <= tolerance_ns,
        "guest TSC advanced {tsc_advanced_ns} ns, kvmclock advanced {clock_advanced_ns} ns"
    );
}
