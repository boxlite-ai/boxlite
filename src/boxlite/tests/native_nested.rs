//! End-to-end nested KVM through the native shim, guest and OCI workload.
#![cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]

use boxlite::experimental::custom_kernel::{self, KernelFormat, KernelOptions};
use boxlite::experimental::{ExperimentalFeature, RuntimeBuilder, native_vmm};
use boxlite::runtime::options::BoxliteOptions;
use boxlite_test_utils::home::PerTestBoxHome;
use futures::StreamExt;

#[tokio::test]
#[ignore = "requires nested KVM, run make test:integration:vmm:nested"]
async fn nested_virtualization_runs_a_child_vcpu() {
    use boxlite::experimental::nested_virtualization;
    use boxlite::runtime::options::{NetworkSpec, RootfsSpec};

    let home = PerTestBoxHome::isolated();
    let runtime = RuntimeBuilder::new(BoxliteOptions {
        home_dir: home.path.clone(),
        ..Default::default()
    })
    .enable(ExperimentalFeature::CustomKernel)
    .enable(ExperimentalFeature::NativeVmm)
    .enable(ExperimentalFeature::NestedVirtualization)
    .build()
    .unwrap();
    let mut boxes = vec![];
    for mode in ["off", "on"] {
        let mut options = boxlite::BoxOptions {
            rootfs: RootfsSpec::RootfsPath(std::env::var("NESTED_BUNDLE").unwrap()),
            network: NetworkSpec::Disabled,
            cpus: Some(2.0),
            memory_mib: Some(768),
            auto_delete: Some(0),
            ..Default::default()
        };
        custom_kernel::configure(
            &mut options,
            KernelOptions::new(std::env::var_os("VMM_KERNEL").unwrap())
                .with_format(KernelFormat::Elf),
        );
        native_vmm::configure(&mut options);
        if mode == "on" {
            nested_virtualization::configure(&mut options);
            let source = tempfile::tempdir().unwrap();
            for (path, expected) in [
                ("/dev", "unobstructed"),
                ("/dev/kvm", "unobstructed"),
                ("/device-alias", "cannot verify workload /dev/kvm"),
            ] {
                let mut obstructed = options.clone();
                obstructed
                    .volumes
                    .push(boxlite::runtime::options::VolumeSpec::bind_mount(
                        source.path().to_str().unwrap(),
                        path,
                    ));
                let rejected = runtime.create(obstructed, None).await.unwrap();
                let error = rejected.start().await.unwrap_err();
                assert!(
                    matches!(&error, boxlite::BoxliteError::Unsupported(message) if message.contains(expected)),
                    "{path}: {error:?}"
                );
                runtime.remove(rejected.id().as_str(), true).await.unwrap();
            }
        }
        let bx = runtime.create(options, None).await.unwrap();
        let log = home
            .path
            .join("boxes")
            .join(bx.id().as_str())
            .join("logs/console.log");
        if let Err(e) = bx.start().await {
            panic!(
                "mode={mode} {e:?}\n{}",
                std::fs::read_to_string(log).unwrap_or_default()
            );
        }
        boxes.push((mode, bx));
    }
    for round in 0..2 {
        for (mode, bx) in &mut boxes {
            let output = run(bx, boxlite::BoxCommand::new("/probe").args([*mode])).await;
            if *mode == "on" {
                assert!(output.contains("KVM_RUN exit=5"));
                let serial = run(bx, boxlite::BoxCommand::new("/child")).await;
                assert!(serial.contains("BOXLITE_L2_LINUX_READY cpus=2"), "{serial}");
                if round == 0 {
                    let id = bx.id().to_string();
                    bx.stop().await.unwrap();
                    *bx = runtime.get(&id).await.unwrap().unwrap();
                    bx.start().await.unwrap();
                }
            }
        }
    }
    for (_, bx) in boxes {
        bx.stop().await.unwrap();
        runtime.remove(bx.id().as_str(), true).await.unwrap();
    }
}

async fn run(bx: &boxlite::LiteBox, command: boxlite::BoxCommand) -> String {
    let mut exec = bx.exec(command).await.unwrap();
    let mut output = String::new();
    let mut stdout = exec.stdout().unwrap();
    while let Some(chunk) = stdout.next().await {
        output.push_str(&chunk);
    }
    println!("{output}");
    assert_eq!(exec.wait().await.unwrap().exit_code, 0, "{output}");
    output
}

#[test]
#[ignore = "requires nested KVM, run make test:integration:vmm:nested"]
fn nested_virtualization_rejects_incomplete_memory_export() {
    use boxlite_vmm::{ControlReason, Error, Vm, VmConfig};

    let config = VmConfig {
        vcpu_count: 1,
        memory_mib: 256,
        kernel: std::env::var_os("VMM_KERNEL").unwrap().into(),
        cmdline: String::new(),
        initramfs: None,
        disks: Vec::new(),
        filesystem: None,
        vsock: None,
        network: None,
        virtio_console: false,
        hotplug_mib: 0,
    };
    let mut vm = Vm::new_nested(config, Box::new(std::io::sink())).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let control = vm.control();
    let export = || control.export(dir.path().join("state"), dir.path().join("ram"));
    assert!(matches!(
        export(),
        Err(Error::Control {
            reason: ControlReason::NestedVirtualization,
            ..
        })
    ));
    control.request_pause().unwrap();
    let driver = std::thread::spawn(move || vm.run());
    control
        .wait_paused(std::time::Duration::from_secs(5))
        .unwrap();
    let result = export();
    assert!(matches!(
        result,
        Err(Error::Control {
            reason: ControlReason::NestedVirtualization,
            ..
        })
    ));
    assert_eq!(dir.path().read_dir().unwrap().count(), 0);
    control.resume().unwrap();
    control.stop();
    driver.join().unwrap().unwrap();
    assert!(matches!(
        export(),
        Err(Error::Control {
            reason: ControlReason::InvalidState,
            ..
        })
    ));
}
