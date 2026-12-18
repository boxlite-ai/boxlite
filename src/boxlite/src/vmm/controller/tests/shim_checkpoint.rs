use super::*;
use crate::vmm::VmmError;

fn make_test_spec(checkpoint_restore: Option<PathBuf>, rootfs_path: PathBuf) -> InstanceSpec {
    use crate::jailer::SecurityOptions;
    use crate::rootfs::guest::{GuestRootfs, Strategy};
    use crate::vmm::{BlockDevice, BlockDevices, DiskFormat, Entrypoint};

    let mut block_devices = BlockDevices::new();
    block_devices.add(BlockDevice {
        block_id: "vda".to_string(),
        disk_path: PathBuf::from("/tmp/disks/disk.qcow2"),
        read_only: false,
        format: DiskFormat::Qcow2,
        deferred: false,
    });
    block_devices.add(BlockDevice {
        block_id: "vdb".to_string(),
        disk_path: rootfs_path.clone(),
        read_only: true,
        format: DiskFormat::Raw,
        deferred: false,
    });

    InstanceSpec {
        engine: VmmKind::Libkrun,
        box_id: "01TESTBOXID000000000000000".to_string(),
        security: SecurityOptions::default(),
        nested_virtualization: false,
        cpus: Some(2),
        memory_mib: Some(512),
        hotplug_mib: 0,
        kernel: None,
        fs_shares: Default::default(),
        volume_access: Vec::new(),
        block_devices,
        guest_entrypoint: Entrypoint {
            executable: "/bin/sh".to_string(),
            args: Vec::new(),
            env: Vec::new(),
        },
        transport: boxlite_shared::BoxTransport::unix(PathBuf::from("/tmp/box.sock")),
        ready_transport: boxlite_shared::BoxTransport::unix(PathBuf::from("/tmp/ready.sock")),
        guest_rootfs: GuestRootfs {
            path: PathBuf::new(),
            strategy: Strategy::Disk {
                disk_path: rootfs_path,
                device_path: Some("/dev/vdb".to_string()),
            },
            kernel: None,
            initrd: None,
            env: Vec::new(),
        },
        network_backend_spec: None,
        network_backend_endpoint: None,
        disable_network: true,
        home_dir: PathBuf::from("/tmp/home"),
        console_output: None,
        exit_file: PathBuf::from("/tmp/exit"),
        detach: false,
        checkpoint_restore,
    }
}

#[test]
fn shim_config_serialization_forwards_checkpoint_restore() {
    use crate::jailer::SecurityOptions;

    let box_id = BoxID::parse("01TESTBOXID000000000000000").unwrap();
    let checkpoint_path = PathBuf::from("/tmp/box/checkpoint/vmstate.krun");
    let rootfs_path = PathBuf::from("/tmp/box/checkpoint/guest-rootfs.ext4");
    let spec = make_test_spec(Some(checkpoint_path.clone()), rootfs_path.clone());

    let serialized_spec = build_serializable_config(
        VmmKind::Libkrun,
        &box_id,
        &SecurityOptions::default(),
        &spec,
        spec.guest_entrypoint.clone(),
    );
    let json = serde_json::to_string(&serialized_spec).unwrap();
    let decoded: InstanceSpec = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded.checkpoint_restore, Some(checkpoint_path.clone()));

    let extra_ro = collect_extra_ro_paths(&spec);
    assert_eq!(extra_ro, vec![checkpoint_path, rootfs_path]);
}

#[test]
fn collect_extra_ro_paths_skips_cold_boot_and_deduplicates() {
    let rootfs_path = PathBuf::from("/tmp/box/checkpoint/guest-rootfs.ext4");
    let cold_spec = make_test_spec(None, rootfs_path.clone());
    assert!(collect_extra_ro_paths(&cold_spec).is_empty());

    // When checkpoint_restore matches an RO device path, it is not duplicated.
    let dup_spec = make_test_spec(Some(rootfs_path.clone()), rootfs_path.clone());
    assert_eq!(collect_extra_ro_paths(&dup_spec), vec![rootfs_path]);
}

#[test]
fn collect_extra_ro_paths_skips_deferred_disks() {
    use crate::vmm::{BlockDevice, DiskFormat};

    let checkpoint_path = PathBuf::from("/tmp/box/checkpoint/vmstate.krun");
    let rootfs_path = PathBuf::from("/tmp/box/checkpoint/guest-rootfs.ext4");
    let mut spec = make_test_spec(Some(checkpoint_path.clone()), rootfs_path.clone());
    spec.block_devices.add(BlockDevice {
        block_id: "vdc".to_string(),
        disk_path: PathBuf::new(),
        read_only: true,
        format: DiskFormat::Raw,
        deferred: true,
    });
    assert_eq!(
        collect_extra_ro_paths(&spec),
        vec![checkpoint_path, rootfs_path]
    );
}

#[tokio::test]
async fn shim_controller_start_rejects_checkpoint_restore_fail_closed() {
    use crate::runtime::layout::{BoxFilesystemLayout, FsLayoutConfig};
    use crate::runtime::options::BoxOptions;

    let dir = tempfile::tempdir().unwrap();
    let box_id = BoxID::parse("01TESTBOXID000000000000000").unwrap();
    let layout = BoxFilesystemLayout::new(
        dir.path().to_path_buf(),
        FsLayoutConfig::without_bind_mount(),
        false,
    );
    let binary_path = std::env::current_exe().unwrap();
    let spec = make_test_spec(
        Some(dir.path().join("checkpoint/vmstate.krun")),
        dir.path().join("checkpoint/guest-rootfs.ext4"),
    );

    for engine in [VmmKind::Libkrun, VmmKind::Firecracker, VmmKind::Native] {
        let mut controller = ShimController::new(
            binary_path.clone(),
            engine,
            box_id.clone(),
            BoxOptions::default(),
            layout.clone(),
        )
        .unwrap();
        let err = controller
            .start(&spec)
            .await
            .err()
            .expect("checkpoint_restore must fail closed before spawning shim");
        assert!(
            matches!(err, BoxliteError::Unsupported(_)),
            "expected Unsupported for {engine:?}, got {err:?}"
        );
    }
}

#[tokio::test]
async fn shim_controller_start_rejects_invalid_deferred_disks() {
    use crate::runtime::layout::{BoxFilesystemLayout, FsLayoutConfig};
    use crate::runtime::options::BoxOptions;
    use crate::vmm::{BlockDevice, DiskFormat};

    let dir = tempfile::tempdir().unwrap();
    let box_id = BoxID::parse("01TESTBOXID000000000000000").unwrap();
    let layout = BoxFilesystemLayout::new(
        dir.path().to_path_buf(),
        FsLayoutConfig::without_bind_mount(),
        false,
    );
    let binary_path = std::env::current_exe().unwrap();

    // Non-native engine rejects deferred disks before spawn.
    let mut non_native_spec = make_test_spec(None, dir.path().join("guest-rootfs.ext4"));
    non_native_spec.block_devices.add(BlockDevice {
        block_id: "vdc".into(),
        disk_path: PathBuf::new(),
        read_only: false,
        format: DiskFormat::Raw,
        deferred: true,
    });
    let mut controller = ShimController::new(
        binary_path.clone(),
        VmmKind::Libkrun,
        box_id.clone(),
        BoxOptions::default(),
        layout.clone(),
    )
    .unwrap();
    let err = controller
        .start(&non_native_spec)
        .await
        .err()
        .expect("Libkrun must reject deferred disk before spawn");
    assert!(matches!(err, BoxliteError::Unsupported(_)), "{err:?}");

    // Native engine rejects read-only deferred disks before spawn.
    let mut ro_spec = make_test_spec(None, dir.path().join("guest-rootfs.ext4"));
    ro_spec.engine = VmmKind::Native;
    ro_spec.block_devices.add(BlockDevice {
        block_id: "vdc".into(),
        disk_path: PathBuf::new(),
        read_only: true,
        format: DiskFormat::Raw,
        deferred: true,
    });
    let mut controller = ShimController::new(
        binary_path.clone(),
        VmmKind::Native,
        box_id.clone(),
        BoxOptions::default(),
        layout.clone(),
    )
    .unwrap();
    let err = controller
        .start(&ro_spec)
        .await
        .err()
        .expect("Native must reject read-only deferred disk before spawn");
    assert!(matches!(err, BoxliteError::InvalidArgument(_)), "{err:?}");

    // Native engine rejects deferred disks with non-empty disk_path before spawn.
    let mut path_spec = make_test_spec(None, dir.path().join("guest-rootfs.ext4"));
    path_spec.engine = VmmKind::Native;
    path_spec.block_devices.add(BlockDevice {
        block_id: "vdc".into(),
        disk_path: PathBuf::from("/tmp/not-empty.raw"),
        read_only: false,
        format: DiskFormat::Raw,
        deferred: true,
    });
    let mut controller = ShimController::new(
        binary_path,
        VmmKind::Native,
        box_id,
        BoxOptions::default(),
        layout,
    )
    .unwrap();
    let err = controller
        .start(&path_spec)
        .await
        .err()
        .expect("Native must reject non-empty path deferred disk before spawn");
    assert!(matches!(err, BoxliteError::InvalidArgument(_)), "{err:?}");
}

#[test]
fn vm_contract_stop_distinguishes_reused_pid_from_exit_before_signal() {
    let mut child = std::process::Command::new("cat")
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let start = crate::util::process_start_time(child.id()).unwrap();
    let mut handler = ShimHandler::from_pid(child.id(), crate::BoxIDMint::mint());
    assert!(matches!(
        handler.graceful_stop(Some(start.wrapping_add(1)), Duration::from_secs(2)),
        Err(BoxliteError::InvalidState(_))
    ));
    assert!(child.wait().unwrap().success());
    handler
        .graceful_stop(Some(start), Duration::from_secs(2))
        .unwrap();
}

#[test]
fn vm_contract_boot_inputs_survive_the_shim_boundary() {
    use crate::vmm::NetworkIntent;
    let mut spec = make_test_spec(None, "rootfs".into());
    assert!(matches!(spec.network(), NetworkIntent::Disabled));
    spec.disable_network = false;
    assert!(matches!(spec.network(), NetworkIntent::Default));
    spec.network_backend_spec =
        Some(serde_json::from_str(r#"{"socket_path":"net.sock"}"#).unwrap());
    assert!(
        matches!(spec.network(), NetworkIntent::Enabled(backend) if backend.socket_path == std::path::Path::new("net.sock"))
    );
    spec.hotplug_mib = 512;
    spec.volume_access.push(crate::jailer::PathAccess {
        path: "private".into(),
        writable: true,
    });
    spec.network_backend_endpoint = Some(crate::net::NetworkBackendEndpoint::UnixSocket {
        path: "runtime".into(),
        connection_type: crate::net::ConnectionType::UnixStream,
        mac_address: [0; 6],
    });
    let config = build_serializable_config(
        spec.engine,
        &BoxID::parse(&spec.box_id).unwrap(),
        &spec.security,
        &spec,
        spec.guest_entrypoint.clone(),
    );
    let mut json = serde_json::to_value(config).unwrap();
    assert!(json.get("volume_access").is_none());
    assert!(json.get("network_backend_endpoint").is_none());
    let decoded: InstanceSpec = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(decoded.hotplug_mib, 512);
    assert!(matches!(decoded.network(), NetworkIntent::Enabled(_)));
    json.as_object_mut().unwrap().remove("hotplug_mib");
    assert_eq!(
        serde_json::from_value::<InstanceSpec>(json)
            .unwrap()
            .hotplug_mib,
        0
    );
}

#[test]
fn vm_contract_capabilities_describe_wired_operations() {
    use crate::vmm::EngineCapabilities;
    let krun = VmHandle::engine_capabilities(VmmKind::Libkrun);
    let native = VmHandle::engine_capabilities(VmmKind::Native);
    assert!(
        krun.builtin_kernel && krun.shared_rootfs && krun.disk_rootfs && krun.online_disk_snapshot
    );
    assert!(!krun.clock_sync && !krun.disk_resize && !krun.hot_mounts);
    assert!(!native.builtin_kernel && !native.shared_rootfs && !native.online_disk_snapshot);
    let supported = cfg!(all(target_os = "linux", target_arch = "x86_64"));
    assert_eq!(native.nested_virtualization, supported);
    assert_eq!(native.disk_rootfs, supported);
    assert_eq!(native.clock_sync, supported);
    assert_eq!(native.disk_resize, supported);
    assert_eq!(
        krun.nested_virtualization,
        supported || cfg!(all(target_os = "macos", target_arch = "aarch64"))
    );
    assert_eq!(native.hot_mounts, supported && cfg!(feature = "native"));
    for caps in [native, krun] {
        assert!(
            !caps.dynamic_memory
                && !caps.dynamic_vcpus
                && !caps.checkpoint_export
                && !caps.checkpoint_restore
        );
    }
    assert_eq!(
        VmHandle::engine_capabilities(VmmKind::Firecracker),
        EngineCapabilities::default()
    );
}

#[test]
fn vm_contract_validate_boot_resources_and_reservations() {
    let mut spec = make_test_spec(None, "rootfs".into());
    for (cpus, memory) in [(Some(0), None), (None, Some(0))] {
        spec.cpus = cpus;
        spec.memory_mib = memory;
        assert!(matches!(
            spec.validate_capabilities(),
            Err(VmmError::Runtime(BoxliteError::InvalidArgument(_)))
        ));
    }
    spec.cpus = None;
    spec.memory_mib = None;
    spec.validate_capabilities().unwrap();
    spec.hotplug_mib = 512;
    assert!(matches!(
        spec.validate_capabilities(),
        Err(VmmError::Unsupported(_))
    ));
    spec.hotplug_mib = 0;
    spec.checkpoint_restore = Some("saved".into());
    assert!(matches!(
        spec.validate_capabilities(),
        Err(VmmError::Unsupported(_))
    ));
}

#[test]
fn vm_contract_boot_layout_and_nested_cold_start() {
    let mut spec = make_test_spec(None, "rootfs".into());
    let supported = cfg!(all(target_os = "linux", target_arch = "x86_64"));
    let native = VmHandle::engine_capabilities(VmmKind::Native);
    let krun = VmHandle::engine_capabilities(VmmKind::Libkrun);
    assert_eq!(native.aggregate_mounts, supported);
    assert_eq!(native.persisted_mounts, supported);
    assert!(!krun.aggregate_mounts && !krun.persisted_mounts);
    spec.engine = VmmKind::Native;
    spec.nested_virtualization = true;
    if supported {
        spec.validate_capabilities().unwrap();
    } else {
        assert!(matches!(
            spec.validate_capabilities(),
            Err(VmmError::Unsupported(_))
        ));
    }
    spec.checkpoint_restore = Some("saved".into());
    assert!(matches!(
        spec.validate_capabilities(),
        Err(VmmError::Unsupported(_))
    ));
    spec.checkpoint_restore = None;
    spec.nested_virtualization = false;
    spec.guest_rootfs.strategy = crate::rootfs::guest::Strategy::Direct;
    spec.kernel = None;
    assert!(matches!(
        spec.validate_capabilities(),
        Err(VmmError::Unsupported(message))
            if message.contains("advanced.kernel") && message.contains("virtio-fs root")
    ));
    spec.engine = VmmKind::Libkrun;
    spec.validate_capabilities().unwrap();
}
