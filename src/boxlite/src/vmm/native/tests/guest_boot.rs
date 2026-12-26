//! The real guest owns PID 1 on an initramfs root promoted and remounted
//! read-only by `boxlite-guest`. A test-only child observes its mounts and
//! serves as the Unix RPC client inside the VM.

use super::*;

const DEFAULT_MEMORY_MIB: u32 = 512;
const SIX_GIB_MIB: u32 = 6144;

fn newc_entry(archive: &mut Vec<u8>, ino: u32, mode: u32, nlink: u32, name: &str, data: &[u8]) {
    let fields = [
        ino,
        mode,
        0,
        0,
        nlink,
        0,
        data.len() as u32,
        0,
        0,
        0,
        0,
        name.len() as u32 + 1,
        0,
    ];
    archive.extend_from_slice(b"070701");
    for field in fields {
        archive.extend_from_slice(format!("{field:08X}").as_bytes());
    }
    archive.extend_from_slice(name.as_bytes());
    archive.push(0);
    archive.resize(archive.len().next_multiple_of(4), 0);
    archive.extend_from_slice(data);
    archive.resize(archive.len().next_multiple_of(4), 0);
}

fn guest_root_initramfs(include_probe: bool) -> Vec<u8> {
    let mut archive = Vec::new();
    let mut ino = 1u32;
    for (dir, mode) in [
        ("dev", 0o040_755),
        ("proc", 0o040_755),
        ("sys", 0o040_755),
        ("tmp", 0o041_777),
        ("var", 0o040_755),
        ("var/tmp", 0o041_777),
        ("run", 0o040_755),
    ] {
        newc_entry(&mut archive, ino, mode, 2, dir, &[]);
        ino += 1;
    }
    let guest_bin = fs::read(std::env::var_os("VMM_GUEST").expect("set VMM_GUEST")).unwrap();
    newc_entry(&mut archive, ino, 0o100_755, 1, "boxlite-guest", &guest_bin);
    ino += 1;
    if include_probe {
        let probe_bin =
            fs::read(std::env::var_os("VMM_GUEST_PROBE").expect("set VMM_GUEST_PROBE")).unwrap();
        newc_entry(&mut archive, ino, 0o100_755, 1, "init", &probe_bin);
    }
    newc_entry(&mut archive, 0, 0, 1, "TRAILER!!!", &[]);
    archive
}

async fn boot(scenario: &str, memory_mib: u32) -> String {
    let test_box = TestBox::new();
    let initramfs = guest_root_initramfs(true);
    let kernel = fs::read(std::env::var_os("VMM_KERNEL").expect("set VMM_KERNEL")).unwrap();
    let prepared = test_box.stage_kernel(&kernel, Some(&initramfs));
    let mut spec = test_box.spec(Some(prepared));

    // vda preserves the runtime's container disk slot; the probe does not write to it.
    let container_disk = test_box.layout.disk_path();
    fs::File::create(&container_disk)
        .unwrap()
        .set_len(1024 * 1024)
        .unwrap();
    spec.block_devices.add(BlockDevice {
        block_id: "vda".to_string(),
        disk_path: container_disk,
        format: DiskFormat::Raw,
        read_only: true,
    });
    spec.memory_mib = Some(memory_mib);
    spec.guest_entrypoint
        .env
        .push(("BOXLITE_GUEST_BOOT_TIMING".into(), "1".into()));
    spec.guest_entrypoint.args.push(scenario.to_string());

    let exit = test_box.run_shim(&spec).await;
    let console = test_box.console();
    assert_eq!(exit, ProcessExit::Code(0), "{console}");
    assert!(
        !console.contains("Mounted root (ext4 filesystem)"),
        "{console}"
    );
    assert!(!console.contains("Kernel panic"), "{console}");
    assert!(!console.contains("BOOT_PROBE_FAILED"), "{console}");
    console
}

#[tokio::test]
#[ignore = "requires KVM, VMM_KERNEL and the real guest binaries"]
async fn a_rust_caller_resizes_vcpus_with_the_real_guest_agent() {
    use crate::portal::connection::Connection;
    use boxlite_shared::{GuestClient, SetOnlineCpusRequest};

    let test_box = TestBox::new();
    let initramfs = guest_root_initramfs(false);
    let kernel = fs::read(std::env::var_os("VMM_KERNEL").expect("set VMM_KERNEL")).unwrap();
    let mut prepared = test_box.stage_kernel(&kernel, Some(&initramfs));
    prepared.command_line = Some(format!("{CONSOLE_CMDLINE} rdinit=/boxlite-guest"));
    let mut spec = test_box.spec(Some(prepared));
    spec.guest_entrypoint.executable = "/boxlite-guest".into();
    spec.guest_entrypoint.args = vec![
        "--listen".into(),
        format!("unix://{}", test_box.layout.socket_path().display()),
    ];

    spec.max_cpus = Some(4);
    let config = build_config(&spec).unwrap();
    let console = fs::File::create(test_box.layout.console_output_path()).unwrap();
    let mut vm = boxlite_vmm::Vm::new(config, Box::new(console)).unwrap();
    let control = vm.control();
    let worker = std::thread::spawn(move || vm.run());
    let result = tokio::time::timeout(SHIM_TIMEOUT, async {
        let mut guest = loop {
            let endpoint = Connection::new(spec.transport.clone()).channel().await?;
            let mut guest = GuestClient::new(endpoint);
            if let Ok(response) = guest
                .set_online_cpus(SetOnlineCpusRequest { count: 1 })
                .await
            {
                break (guest, response.into_inner().online);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        let (client, boot) = (&mut guest.0, guest.1);
        let grow = control.clone();
        let granted = tokio::task::spawn_blocking(move || grow.set_online_vcpus(4)).await??;
        let expanded = client
            .set_online_cpus(SetOnlineCpusRequest { count: 4 })
            .await?
            .into_inner()
            .online;
        let shrunk = client
            .set_online_cpus(SetOnlineCpusRequest { count: 2 })
            .await?
            .into_inner()
            .online;
        let shrink = control.clone();
        let revoked = tokio::task::spawn_blocking(move || shrink.set_online_vcpus(2)).await??;
        Ok::<_, Box<dyn std::error::Error>>((boot, expanded, shrunk, [granted, revoked]))
    })
    .await;
    control.stop();
    let ended = worker.join().unwrap();
    let console = test_box.console();
    assert_eq!(
        ended.unwrap(),
        boxlite_vmm::VmExit::StopRequested,
        "{console}"
    );
    let (boot, expanded, shrunk, grants) = result
        .expect("guest resize timed out")
        .unwrap_or_else(|error| panic!("guest resize failed: {error}\n{console}"));
    assert_eq!(boot, [0]);
    assert_eq!(expanded, [0, 1, 2, 3]);
    assert_eq!(shrunk, [0, 1]);
    assert_eq!(grants, [4, 2]);
}

#[tokio::test]
#[ignore = "requires native shim, KVM, VMM_KERNEL, VMM_GUEST and VMM_GUEST_PROBE"]
async fn init_bootstraps_the_real_guest_and_serves_unix_rpc() {
    let console = boot("fresh", DEFAULT_MEMORY_MIB).await;
    assert!(console.contains("BOXLITE_GUEST_BOOT_OK"), "{console}");
}

#[tokio::test]
#[ignore = "requires native shim, KVM, VMM_KERNEL, VMM_GUEST and VMM_GUEST_PROBE"]
async fn a_six_gib_guest_boots_and_prints_the_boot_ok_marker() {
    let console = boot("fresh", SIX_GIB_MIB).await;
    assert!(console.contains("BOXLITE_GUEST_BOOT_OK"), "{console}");
}

#[tokio::test]
#[ignore = "requires native shim, KVM, VMM_KERNEL, VMM_GUEST and VMM_GUEST_PROBE"]
async fn init_reuses_existing_mounts_and_applies_hostname() {
    let console = boot("premounted", DEFAULT_MEMORY_MIB).await;
    assert!(console.contains("BOXLITE_GUEST_BOOT_OK"), "{console}");
}

#[tokio::test]
#[ignore = "requires native shim, KVM, VMM_KERNEL, VMM_GUEST and VMM_GUEST_PROBE"]
async fn init_restarts_on_argument_and_startup_errors() {
    for (scenario, diagnostic, status) in [
        ("bad-args", "unknown argument: --unknown-option", 2),
        ("help", "Usage: boxlite-guest -l|--listen URI", 0),
        ("bad-uri", "Invalid listen URI", 1),
    ] {
        let console = boot(scenario, DEFAULT_MEMORY_MIB).await;
        assert!(console.contains(diagnostic), "{console}");
        assert!(
            console.contains(&format!("PID 1 restarting (status {status})")),
            "{console}"
        );
    }
}

#[tokio::test]
#[ignore = "requires native shim, KVM, VMM_KERNEL, VMM_GUEST and VMM_GUEST_PROBE"]
async fn init_rejects_incorrect_mount_types_without_overmounting() {
    for (scenario, diagnostic) in [
        ("wrong-proc", "/proc has an unexpected filesystem"),
        ("wrong-proc-bind", "/proc has an unexpected filesystem"),
        ("wrong-dev", "/dev is mounted as tmpfs, expected devtmpfs"),
        ("wrong-run", "/run is mounted as proc, expected tmpfs"),
        (
            "wrong-run-stacked",
            "/run is mounted as proc, expected tmpfs",
        ),
    ] {
        let console = boot(scenario, DEFAULT_MEMORY_MIB).await;
        assert!(console.contains(diagnostic), "{console}");
        assert!(console.contains("PID 1 restarting (status 1)"), "{console}");
        assert!(
            console.contains("[guest] T+0ms: agent starting"),
            "{console}"
        );
        assert!(!console.contains("zygote started"), "{console}");
    }
}
