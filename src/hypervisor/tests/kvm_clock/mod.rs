// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! KVM restore checks that depend on the host clock capabilities.
//!
//! These live under `tests/` because they cannot run everywhere: the result
//! depends on whether KVM advertises `KVM_CLOCK_REALTIME`. The `vm` nextest
//! profile still runs them wherever the capability is present.

use std::{io, time::Instant};

use kvm_ioctls::Cap;

use super::KvmVm;
use super::tests::snapshot_with_realtime;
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
