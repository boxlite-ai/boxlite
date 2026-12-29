use super::*;
use crate::vmm::{CheckpointFiles, VmmError};

fn make_test_spec(
    checkpoint_restore: Option<CheckpointFiles>,
    rootfs_path: PathBuf,
) -> InstanceSpec {
    use crate::jailer::SecurityOptions;
    use crate::rootfs::guest::{GuestRootfs, Strategy};
    use crate::vmm::{BlockDevice, BlockDevices, DiskFormat, Entrypoint};

    let mut block_devices = BlockDevices::new();
    block_devices.add(BlockDevice {
        block_id: "vda".to_string(),
        disk_path: PathBuf::from("/tmp/disks/disk.qcow2"),
        read_only: false,
        format: DiskFormat::Qcow2,
    });
    block_devices.add(BlockDevice {
        block_id: "vdb".to_string(),
        disk_path: rootfs_path.clone(),
        read_only: true,
        format: DiskFormat::Raw,
    });

    InstanceSpec {
        engine: VmmKind::Libkrun,
        box_id: "01TESTBOXID000000000000000".to_string(),
        security: SecurityOptions::default(),
        nested_virtualization: false,
        cpus: Some(2),
        memory_mib: Some(512),
        max_cpus: None,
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
        guest_rootfs: Some(GuestRootfs {
            path: PathBuf::new(),
            strategy: Strategy::Disk {
                disk_path: rootfs_path,
                device_path: Some("/dev/vdb".to_string()),
            },
            kernel: None,
            initrd: None,
            env: Vec::new(),
        }),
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
    let checkpoint_files = CheckpointFiles::in_dir("/tmp/box/checkpoint");
    let rootfs_path = PathBuf::from("/tmp/box/checkpoint/guest-rootfs.ext4");
    let spec = make_test_spec(Some(checkpoint_files.clone()), rootfs_path.clone());

    let serialized_spec = build_serializable_config(
        VmmKind::Native,
        &box_id,
        &SecurityOptions::default(),
        &spec,
        spec.guest_entrypoint.clone(),
    );
    let json = serde_json::to_string(&serialized_spec).unwrap();
    let decoded: InstanceSpec = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded.checkpoint_restore, Some(checkpoint_files.clone()));

    let extra_ro = collect_extra_ro_paths(&spec);
    assert_eq!(
        extra_ro,
        vec![
            checkpoint_files.state_path,
            checkpoint_files.memory_path,
            rootfs_path,
        ]
    );
}

#[test]
fn collect_extra_ro_paths_skips_cold_boot_and_deduplicates() {
    let rootfs_path = PathBuf::from("/tmp/box/checkpoint/guest-rootfs.ext4");
    let cold_spec = make_test_spec(None, rootfs_path.clone());
    assert!(collect_extra_ro_paths(&cold_spec).is_empty());

    // Duplicate checkpoint and RO device paths are only granted once.
    let dup_spec = make_test_spec(
        Some(CheckpointFiles {
            state_path: rootfs_path.clone(),
            memory_path: rootfs_path.clone(),
        }),
        rootfs_path.clone(),
    );
    assert_eq!(collect_extra_ro_paths(&dup_spec), vec![rootfs_path]);
}

#[cfg(target_os = "linux")]
fn shared_spec(home: &Path) -> InstanceSpec {
    let mut spec = make_test_spec(None, "rootfs".into());
    spec.disable_network = false;
    spec.home_dir = home.to_owned();
    spec.network_backend_endpoint = Some(crate::net::NetworkBackendEndpoint::UnixSocket {
        path: home
            .join("gvproxy")
            .join(&spec.box_id)
            .join("data/net.sock"),
        connection_type: crate::net::ConnectionType::UnixStream,
        mac_address: crate::net::constants::GUEST_MAC,
    });
    spec
}

#[cfg(target_os = "linux")]
#[test]
fn shared_shim_preserves_only_data_endpoint_on_boot_and_restore() {
    let mut spec = shared_spec(Path::new("/tmp/home"));
    let data = spec
        .home_dir
        .join("gvproxy")
        .join(&spec.box_id)
        .join("data");
    let id = BoxID::parse(&spec.box_id).unwrap();
    for files in [None, Some(CheckpointFiles::in_dir("/tmp/checkpoint"))] {
        spec.checkpoint_restore = files.clone();
        let config = build_serializable_config(
            VmmKind::Native,
            &id,
            &spec.security,
            &spec,
            spec.guest_entrypoint.clone(),
        );
        let decoded: InstanceSpec =
            serde_json::from_slice(&serde_json::to_vec(&config).unwrap()).unwrap();
        decoded.validate_shim_network(true).unwrap();
        assert!(decoded.validate_shim_network(false).is_err());
        assert!(decoded.network_backend_spec.is_none());
        assert_eq!(decoded.checkpoint_restore, files);
        let mut expected = vec![data.clone()];
        if let Some(files) = files {
            expected.extend([files.state_path, files.memory_path, "rootfs".into()]);
        }
        assert_eq!(collect_extra_ro_paths(&decoded), expected);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn shared_shim_rejects_missing_conflicting_and_foreign_endpoints() {
    let mut spec = shared_spec(Path::new("/tmp/home"));
    spec.disable_network = true;
    assert!(spec.validate_shim_network(true).is_err());
    spec.disable_network = false;
    spec.network_backend_spec =
        Some(serde_json::from_str(r#"{"socket_path":"net.sock"}"#).unwrap());
    assert!(spec.validate_shim_network(true).is_err());
    spec.network_backend_spec = None;
    spec.home_dir = "/tmp/other".into();
    assert!(spec.validate_shim_network(true).is_err());
    spec.home_dir = "/tmp/home".into();
    let Some(crate::net::NetworkBackendEndpoint::UnixSocket {
        connection_type, ..
    }) = &mut spec.network_backend_endpoint
    else {
        unreachable!()
    };
    *connection_type = crate::net::ConnectionType::UnixDgram;
    assert!(spec.validate_shim_network(true).is_err());
    spec.network_backend_endpoint = None;
    assert!(spec.validate_shim_network(true).is_err());
    spec.validate_shim_network(false).unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires BOXLITE_RUNTIME_DIR pointing to both Linux shims from make shim"]
async fn packaged_shims_reject_each_others_network_inputs() {
    async fn launch(name: &str, spec: &InstanceSpec) -> String {
        use tokio::io::AsyncWriteExt;
        let mut child = tokio::process::Command::new(crate::util::find_binary(name).unwrap())
            .stdin(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(&serde_json::to_vec(spec).unwrap())
            .await
            .unwrap();
        let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status.code(), Some(1));
        let exit = crate::vmm::ExitInfo::from_file(&spec.exit_file).unwrap();
        std::fs::remove_file(&spec.exit_file).unwrap();
        exit.error_message().unwrap().to_owned()
    }

    let dir = tempfile::tempdir().unwrap();
    let mut spec = shared_spec(dir.path());
    spec.exit_file = dir.path().join("exit");
    // This unregistered engine stops after network validation, before any VM or device access.
    spec.engine = VmmKind::Firecracker;
    spec.security.jailer_enabled = false;
    for (expected, wrong) in [
        ("boxlite-shim-shared", "boxlite-shim"),
        ("boxlite-shim", "boxlite-shim-shared"),
    ] {
        assert!(launch(expected, &spec).await.contains("engine Firecracker"));
        assert!(launch(wrong, &spec).await.contains("network endpoint"));
        spec.network_backend_endpoint = None;
        spec.disable_network = true;
    }
}

#[cfg(target_os = "linux")]
#[test]
fn shared_shim_requires_matching_binary_and_private_network_mounts() {
    use crate::runtime::layout::FsLayoutConfig;
    use crate::runtime::options::{BoxOptions, MountSpec, VolumeSpec};

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let mut spec = shared_spec(&home);
    let embedded = home.join("boxlite-shim");
    let shared = home.join("boxlite-shim-shared");
    std::fs::write(&embedded, "embedded").unwrap();
    let mut controller = ShimController::new(
        embedded.clone(),
        spec.engine,
        BoxID::parse(&spec.box_id).unwrap(),
        BoxOptions::default(),
        BoxFilesystemLayout::new(home.clone(), FsLayoutConfig::without_bind_mount(), false),
    )
    .unwrap();
    assert!(controller.launch_binary(&spec).is_err());
    std::fs::write(&shared, "shared").unwrap();
    assert_eq!(controller.launch_binary(&spec).unwrap(), shared);
    let alias = home.join("alias");
    std::os::unix::fs::symlink(&home, &alias).unwrap();
    controller
        .options
        .volumes
        .push(VolumeSpec::bind_mount(alias.to_str().unwrap(), "/volume"));
    assert!(controller.launch_binary(&spec).is_err());
    controller.options.volumes.clear();
    let control = home.join("gvproxy/control");
    std::fs::create_dir_all(&control).unwrap();
    controller
        .options
        .mounts
        .push(MountSpec::bind_mount(control.to_str().unwrap(), "/control"));
    assert!(controller.launch_binary(&spec).is_err());
    spec.network_backend_endpoint = None;
    spec.disable_network = true;
    assert_eq!(controller.launch_binary(&spec).unwrap(), embedded);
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
        Some(CheckpointFiles::in_dir(dir.path().join("checkpoint"))),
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

#[test]
fn jailed_restore_ready_check_requires_linux_cgroup_v2() {
    let box_id = BoxID::parse("01TESTJA1LEDRESTORE0000000").unwrap();
    let result = crate::jailer::verify_jailed_restore_ready(&box_id);
    #[cfg(not(target_os = "linux"))]
    assert!(matches!(
        result,
        Err(BoxliteError::Unsupported(msg)) if msg.contains("cgroup v2")
    ));
    #[cfg(target_os = "linux")]
    if crate::jailer::cgroup::is_cgroup_v2_available() {
        result.expect("absent per-box cgroup should allow jailed restore on cgroup v2");
    } else {
        assert!(matches!(
            result,
            Err(BoxliteError::Unsupported(msg)) if msg.contains("cgroup v2")
        ));
    }
}

#[tokio::test]
async fn shim_controller_jailed_restore_keeps_permit_requirement_and_platform_gate() {
    use crate::runtime::layout::{BoxFilesystemLayout, FsLayoutConfig};
    use crate::runtime::options::BoxOptions;

    let dir = tempfile::tempdir().unwrap();
    let box_id = BoxID::parse("01TESTJA1LEDRESTORE0000001").unwrap();
    let layout = BoxFilesystemLayout::new(
        dir.path().to_path_buf(),
        FsLayoutConfig::without_bind_mount(),
        false,
    );
    let binary_path = std::env::current_exe().unwrap();
    let spec = make_test_spec(
        Some(CheckpointFiles::in_dir(dir.path().join("checkpoint"))),
        dir.path().join("checkpoint/guest-rootfs.ext4"),
    );
    let mut options = BoxOptions::default();
    options.advanced.security.jailer_enabled = true;

    let controller =
        ShimController::new(binary_path, VmmKind::Native, box_id, options, layout).unwrap();
    let err = controller
        .spawn_inner(&spec, None)
        .await
        .err()
        .expect("jailed restore without permit must fail closed");
    assert!(matches!(err, BoxliteError::Unsupported(_)));

    #[cfg(not(target_os = "linux"))]
    {
        let err = controller
            .spawn_inner(&spec, Some(Box::new(|_| Ok(()))))
            .await
            .err()
            .expect("jailed restore must fail closed on non-Linux");
        assert!(matches!(err, BoxliteError::Unsupported(_)));
    }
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
    assert!(
        !krun.control_stop
            && !krun.builtin_initramfs
            && !krun.clock_sync
            && !krun.disk_resize
            && !krun.hot_mounts
    );
    assert!(
        native.control_stop
            && !native.disk_rootfs
            && !native.shared_rootfs
            && !native.online_disk_snapshot
    );
    let supported = cfg!(all(target_os = "linux", target_arch = "x86_64"));
    assert_eq!(native.builtin_kernel, supported);
    assert_eq!(native.nested_virtualization, supported);
    assert_eq!(native.builtin_initramfs, supported);
    assert_eq!(native.clock_sync, supported);
    assert_eq!(native.disk_resize, supported);
    assert_eq!(
        krun.nested_virtualization,
        supported || cfg!(all(target_os = "macos", target_arch = "aarch64"))
    );
    assert_eq!(native.hot_mounts, supported && cfg!(feature = "native"));
    assert_eq!(native.dynamic_memory, supported);
    assert!(!krun.dynamic_memory);
    assert_eq!(native.dynamic_vcpus, supported);
    assert!(!krun.dynamic_vcpus);
    assert_eq!(
        native.checkpoint_export,
        supported && cfg!(feature = "native")
    );
    assert_eq!(
        native.checkpoint_restore,
        supported && cfg!(feature = "native")
    );
    assert!(!krun.checkpoint_export && !krun.checkpoint_restore);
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
    spec.checkpoint_restore = Some(CheckpointFiles::in_dir("saved"));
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
    spec.guest_rootfs = None;
    spec.nested_virtualization = true;
    if supported {
        spec.validate_capabilities().unwrap();
    } else {
        assert!(matches!(
            spec.validate_capabilities(),
            Err(VmmError::Unsupported(_))
        ));
    }
    spec.checkpoint_restore = Some(CheckpointFiles::in_dir("saved"));
    if supported && cfg!(feature = "native") {
        spec.validate_capabilities().unwrap();
    } else {
        assert!(matches!(
            spec.validate_capabilities(),
            Err(VmmError::Unsupported(_))
        ));
    }
    spec.checkpoint_restore = None;
    spec.nested_virtualization = false;
    spec.kernel = None;
    if supported {
        spec.validate_capabilities().unwrap();
    } else {
        assert!(matches!(
            spec.validate_capabilities(),
            Err(VmmError::Unsupported("builtin initramfs"))
        ));
    }
    spec.guest_rootfs = make_test_spec(None, "rootfs".into()).guest_rootfs;
    assert!(matches!(
        spec.validate_capabilities(),
        Err(VmmError::Unsupported("disk rootfs"))
    ));
    spec.guest_rootfs.as_mut().unwrap().strategy = crate::rootfs::guest::Strategy::Direct;
    if supported {
        assert!(matches!(
            spec.validate_capabilities(),
            Err(VmmError::Unsupported("shared rootfs"))
        ));
    } else {
        assert!(matches!(
            spec.validate_capabilities(),
            Err(VmmError::Unsupported(message))
                if message.contains("advanced.kernel") && message.contains("virtio-fs root")
        ));
    }
    spec.engine = VmmKind::Firecracker;
    assert!(matches!(
        spec.validate_capabilities(),
        Err(VmmError::Unsupported(message))
            if message.contains("advanced.kernel") && message.contains("virtio-fs root")
    ));
    spec.engine = VmmKind::Libkrun;
    spec.validate_capabilities().unwrap();
}
