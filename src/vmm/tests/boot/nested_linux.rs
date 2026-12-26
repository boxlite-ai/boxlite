// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! A KVM-only child launched by the Native workload.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[path = "initramfs.rs"]
#[allow(dead_code)]
mod initramfs;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() {
    use boxlite_vmm::{Vm, VmConfig, VmExit};
    let archive = initramfs::newc_archive("init", &std::fs::read("/probe").unwrap());
    std::fs::write("/tmp/init.cpio", archive).unwrap();
    let config = VmConfig {
        kernel: std::path::PathBuf::from("/vmlinux").into(),
        vcpu_count: 2,
        max_vcpus: 2,
        memory_mib: 192,
        cmdline: "console=ttyS0 quiet reboot=k panic=-1".into(),
        initramfs: Some(std::path::PathBuf::from("/tmp/init.cpio").into()),
        disks: vec![],
        filesystem: None,
        vsock: None,
        network: None,
        virtio_console: false,
        nested_virtualization: false,
        hotplug_mib: 0,
    };
    let mut vm = Vm::new(config, Box::new(std::io::stdout())).unwrap();
    let stop = vm.stop_handle();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(30));
        stop.stop();
    });
    assert!(matches!(vm.run().unwrap(), VmExit::GuestReset));
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    panic!("requires Linux on x86_64")
}
