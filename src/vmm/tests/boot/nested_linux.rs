// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! A KVM-only child launched by the Native workload.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[path = "initramfs.rs"]
#[allow(dead_code)]
mod initramfs;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
struct TeeWriter {
    stdout: std::io::Stdout,
    capture: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
impl std::io::Write for TeeWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let written = self.stdout.write(buf)?;
        self.capture
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend_from_slice(&buf[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.stdout.flush()
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() {
    use boxlite_vmm::{Vm, VmConfig, VmExit};
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    const READY_BANNER: &str = "BOXLITE_L2_LINUX_READY cpus=2";

    let mut args = std::env::args().skip(1);
    let marker_path = args.next();
    let marker_value = args.next();
    assert!(
        args.next().is_none(),
        "usage: /child [marker_path [marker_value]]"
    );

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
    let capture = Arc::new(Mutex::new(Vec::new()));
    let console = TeeWriter {
        stdout: std::io::stdout(),
        capture: Arc::clone(&capture),
    };
    let mut vm = Vm::new(config, Box::new(console)).unwrap();
    let stop = vm.stop_handle();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(30));
        stop.stop();
    });
    assert!(matches!(vm.run().unwrap(), VmExit::GuestReset));
    let serial =
        String::from_utf8_lossy(&capture.lock().unwrap_or_else(|e| e.into_inner())).into_owned();
    assert!(
        serial.contains(READY_BANNER),
        "L2 guest exited without readiness banner: {serial}"
    );
    if let Some(marker_path) = marker_path {
        let tmp_path = format!("{marker_path}.tmp");
        let value = marker_value.unwrap_or_else(|| format!("{READY_BANNER}\n"));
        let mut file = std::fs::File::create(&tmp_path).unwrap();
        file.write_all(value.as_bytes()).unwrap();
        file.sync_all().unwrap();
        drop(file);
        std::fs::rename(&tmp_path, &marker_path).unwrap();
    }
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    panic!("requires Linux on x86_64")
}
