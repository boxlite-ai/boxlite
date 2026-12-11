use super::*;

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
