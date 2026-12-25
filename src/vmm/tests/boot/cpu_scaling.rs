// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! A real Linux guest with spare vCPUs: the host grants and revokes them
//! through `VmControl` while the guest onlines and offlines CPUs through
//! sysfs, and guest root cannot online a vCPU the host has not granted.

use std::{
    fs,
    io::Write as _,
    os::unix::net::{UnixListener, UnixStream},
    path::Path,
    thread,
    time::{Duration, Instant},
};

use super::{CONSOLE_CMDLINE, SerialLog, linux_config, newc_archive, run_with_watchdog};
use crate::{RestoreConfig, Vm, VmConfig, VmControl, VmExit, VsockConfig};

/// Enough for two 10-second refused onlines plus the boot.
const TIMEOUT: Duration = Duration::from_secs(90);
const ACK_PORT: u32 = 2700;
const ACK: u8 = b'R';

/// What the host saw at each step of the guest's script.
#[derive(Debug, Default)]
struct HostSteps {
    threads_after_boot: usize,
    threads_after_bypass: usize,
    grant: Option<(crate::Result<u8>, Duration)>,
    threads_after_grant: usize,
    revoke: Option<(crate::Result<u8>, Duration)>,
    threads_after_revoke: usize,
}

/// Threads in this process that run, or ran, a vCPU: the VMM names them
/// `vcpu<id>`, and the tests run one at a time.
fn vcpu_threads() -> usize {
    fs::read_dir("/proc/self/task")
        .unwrap()
        .filter_map(|task| fs::read_to_string(task.ok()?.path().join("comm")).ok())
        .filter(|name| name.starts_with("vcpu"))
        .count()
}

/// Waits until the guest has printed `marker`; false once `deadline` passes
/// or the guest reported a failure.
fn wait_for(log: &SerialLog, marker: &str, deadline: Instant) -> bool {
    while Instant::now() < deadline {
        let text = log.text();
        if text
            .rsplit_once('\n')
            .is_some_and(|(done, _)| done.contains(marker))
        {
            return true;
        }
        if text.contains("CPU_SCALING_FAIL") {
            return false;
        }
        thread::sleep(Duration::from_millis(10));
    }
    false
}

// The guest connects before it prints each marker that requires an ACK.
fn accept(listener: &UnixListener) -> UnixStream {
    let (peer, _) = listener.accept().expect("accept guest ACK socket");
    peer.set_write_timeout(Some(Duration::from_secs(2)))
        .expect("set ACK write timeout");
    peer
}

/// Answers the guest's markers: grant every vCPU when it waits, revoke two
/// once it has offlined them, and count vCPU threads after each step.
fn drive(log: &SerialLog, control: &VmControl, ack_listener: UnixListener) -> HostSteps {
    let deadline = Instant::now() + TIMEOUT;
    let mut steps = HostSteps::default();
    if !wait_for(log, "CPU_BOOT", deadline) {
        return steps;
    }
    steps.threads_after_boot = vcpu_threads();
    if !wait_for(log, "CPU_BYPASS ", deadline) {
        return steps;
    }
    steps.threads_after_bypass = vcpu_threads();
    if !wait_for(log, "CPU_WAIT_GRANT", deadline) {
        return steps;
    }
    let started = Instant::now();
    steps.grant = Some((control.set_online_vcpus(4), started.elapsed()));
    steps.threads_after_grant = vcpu_threads();
    if matches!(steps.grant, Some((Ok(4), _))) {
        accept(&ack_listener)
            .write_all(&[ACK])
            .expect("send grant ACK");
    }
    if !wait_for(log, "CPU_OFFLINED", deadline) {
        return steps;
    }
    // Model a host that needs several seconds to start processing the revoke.
    assert!(
        !wait_for(
            log,
            "CPU_BYPASS_REVOKED ",
            Instant::now() + Duration::from_secs(3),
        ),
        "guest tried to online CPU 3 before the host started revoke:\n{}",
        log.text()
    );
    let mut peer = accept(&ack_listener);
    let started = Instant::now();
    steps.revoke = Some((control.set_online_vcpus(2), started.elapsed()));
    steps.threads_after_revoke = vcpu_threads();
    if matches!(steps.revoke, Some((Ok(2), _))) {
        peer.write_all(&[ACK]).expect("send revoke ACK");
    }
    steps
}

/// The value after `marker ` on its line.
fn after<'a>(log: &'a str, marker: &str) -> &'a str {
    let prefix = format!("{marker} ");
    log.lines()
        .find_map(|line| line.strip_prefix(prefix.as_str()))
        .unwrap_or_else(|| panic!("no {marker:?} in:\n{log}"))
        .trim()
}

/// The errno and milliseconds a refused online reported.
fn refusal(log: &str, marker: &str) -> (i64, u64) {
    let mut fields = after(log, marker).split(' ');
    let errno = fields.next().unwrap().parse().unwrap();
    let millis = fields.next().unwrap().parse().unwrap();
    (errno, millis)
}

fn cpu_guest(dir: &Path, cmdline: &str) -> (VmConfig, UnixListener) {
    let init = fs::read(
        std::env::var_os("VMM_CPU_SCALING_INIT")
            .expect("use make test:integration:vmm:linux for the guest init"),
    )
    .unwrap();
    let initramfs = dir.join("cpu-scaling.cpio");
    fs::write(&initramfs, newc_archive("init", &init)).unwrap();
    let ack_path = dir.join("ack.sock");
    let ack_listener = UnixListener::bind(&ack_path).unwrap();
    ack_listener.set_nonblocking(true).unwrap();
    let config = VmConfig {
        max_vcpus: 4,
        vsock: Some(VsockConfig {
            cid: 3,
            listen: Vec::new(),
            connect: vec![(ACK_PORT, ack_path)],
        }),
        ..linux_config(1, cmdline, Some(initramfs))
    };
    (config, ack_listener)
}

#[test]
#[ignore = "requires Linux x86_64 KVM, VMM_KERNEL and VMM_CPU_SCALING_INIT"]
fn grants_and_revokes_vcpus_while_a_real_guest_onlines_and_offlines_them() {
    let dir = tempfile::tempdir().unwrap();
    let (config, ack_listener) = cpu_guest(dir.path(), CONSOLE_CMDLINE);
    let log = SerialLog::default();
    let mut vm = Vm::new(config, Box::new(log.clone())).unwrap();
    let host = {
        let (log, control) = (log.clone(), vm.control());
        thread::spawn(move || drive(&log, &control, ack_listener))
    };

    let (exit, elapsed) = run_with_watchdog(&mut vm, TIMEOUT);
    let steps = host.join().unwrap();
    drop(vm);
    let log = log.text();
    eprintln!("CPU scaling on KVM, elapsed={elapsed:?}, host={steps:?}\n{log}");

    assert_eq!(exit.unwrap(), VmExit::GuestReset, "{log}");
    assert!(log.contains("CPU_SCALING_OK"), "{log}");
    assert_eq!(after(&log, "CPU_BOOT"), "0", "maxcpus=1 brings up one CPU");
    assert_eq!(steps.threads_after_boot, 1, "parked vCPUs have no thread");

    let (errno, millis) = refusal(&log, "CPU_BYPASS");
    assert_eq!(
        errno, -5,
        "guest root cannot online an ungranted vCPU: {log}"
    );
    assert!(
        millis >= 9_000,
        "Linux waits about 10 s for the vCPU: {millis} ms"
    );
    assert_eq!(
        steps.threads_after_bypass, 1,
        "the refused online starts no thread"
    );

    let (granted, took) = steps.grant.expect("the guest waited for the grant");
    assert_eq!(granted.unwrap(), 4);
    assert!(took < Duration::from_secs(1), "grant took {took:?}");
    assert_eq!(steps.threads_after_grant, 4);
    // The guest can retry CPU 3 after the host grants it a worker.
    assert_eq!(after(&log, "CPU_GROWN"), "0-3");

    assert_eq!(after(&log, "CPU_OFFLINED"), "0-1");
    let (revoked, took) = steps.revoke.expect("the guest offlined two CPUs");
    assert_eq!(revoked.unwrap(), 2);
    assert!(took < Duration::from_secs(1), "revoke took {took:?}");
    assert_eq!(steps.threads_after_revoke, 2, "revoked vCPUs' threads exit");

    let (errno, _) = refusal(&log, "CPU_BYPASS_REVOKED");
    assert_eq!(errno, -5, "a revoked vCPU cannot be onlined again: {log}");
}

fn assert_workers(control: &VmControl, count: u8) {
    assert_eq!(control.granted_vcpus().unwrap(), count);
    assert_eq!(vcpu_threads(), usize::from(count));
}

fn resize(control: &VmControl, count: u8) {
    assert_eq!(control.set_online_vcpus(count).unwrap(), count);
    assert_workers(control, count);
}

#[test]
#[ignore = "requires Linux x86_64 KVM, VMM_KERNEL and VMM_CPU_SCALING_INIT"]
fn restores_parked_cpus_before_and_after_linux_hotplug() {
    let dir = tempfile::tempdir().unwrap();
    let cmdline = format!("{CONSOLE_CMDLINE} -- --cpu-snapshot-test");
    let (config, listener) = cpu_guest(dir.path(), &cmdline);
    let state = |name: &str| dir.path().join(format!("{name}.state"));
    let ram = |name: &str| dir.path().join(format!("{name}.ram"));
    let restore = RestoreConfig {
        vsock: config.vsock.clone(),
        ..Default::default()
    };

    // Stop the runner even if a host assertion fails.
    struct Stop(VmControl);
    impl Drop for Stop {
        fn drop(&mut self) {
            self.0.stop();
        }
    }
    let run = |from: Option<&str>, step: &dyn Fn(&VmControl, &SerialLog) -> UnixStream| {
        let log = SerialLog::default();
        let sink = Box::new(log.clone());
        let mut vm = match from {
            None => Vm::new(config.clone(), sink),
            Some(name) => Vm::from_state(state(name), ram(name), restore.clone(), sink),
        }
        .unwrap();
        thread::scope(|scope| {
            let control = vm.control();
            let runner = scope.spawn(|| run_with_watchdog(&mut vm, TIMEOUT));
            let stop = Stop(control);
            // Keep the socket open until exit so this VM cannot reconnect to the next run.
            let _peer = step(&stop.0, &log);
            drop(stop);
            assert_eq!(runner.join().unwrap().0.unwrap(), VmExit::StopRequested);
        });
    };
    let wait = |log: &SerialLog, marker: &str, online: &str| {
        assert!(
            wait_for(log, marker, Instant::now() + TIMEOUT),
            "{}",
            log.text()
        );
        assert_eq!(after(&log.text(), marker), online);
        accept(&listener)
    };
    let save = |control: &VmControl, names: &[&str]| {
        let count = control.granted_vcpus().unwrap();
        control.pause(Duration::from_secs(5)).unwrap();
        for name in names {
            control.export(state(name), ram(name)).unwrap();
            assert_eq!(vcpu_threads(), usize::from(count));
        }
    };

    // Withhold the ACK across export. Linux reconnects on restore and reports sysfs again.
    run(None, &|control, log| {
        let peer = wait(log, "CPU_BOOT", "0");
        assert_workers(control, 1);
        save(control, &["boot"]);
        peer
    });
    run(Some("boot"), &|control, log| {
        let mut peer = wait(log, "CPU_BOOT", "0");
        assert_workers(control, 1);
        resize(control, 4);
        peer.write_all(&[ACK]).unwrap();
        let peer = wait(log, "CPU_OFFLINED", "0-1");
        assert_eq!(after(&log.text(), "CPU_GROWN"), "0-3");
        resize(control, 2);
        save(control, &["first", "second"]);
        peer
    });
    run(Some("first"), &|control, log| {
        let peer = wait(log, "CPU_OFFLINED", "0-1");
        assert_workers(control, 2);
        resize(control, 3);
        save(control, &["spare"]);
        peer
    });
    run(Some("spare"), &|control, log| {
        let peer = wait(log, "CPU_OFFLINED", "0-1");
        assert_workers(control, 3);
        resize(control, 4);
        peer
    });
    run(Some("second"), &|control, log| {
        let mut peer = wait(log, "CPU_OFFLINED", "0-1");
        assert_workers(control, 2);
        peer.write_all(&[ACK]).unwrap();
        let mut peer = wait(log, "CPU_STILL_TWO", "0-1");
        assert_eq!(refusal(&log.text(), "CPU_BYPASS_REVOKED").0, -5);
        assert_workers(control, 2);
        resize(control, 4);
        peer.write_all(&[ACK]).unwrap();
        let peer = wait(log, "CPU_SHRUNK", "0");
        assert_eq!(after(&log.text(), "CPU_GROWN"), "0-3");
        resize(control, 1);
        peer
    });
}
