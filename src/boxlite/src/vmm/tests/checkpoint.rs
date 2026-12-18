use super::*;
use crate::rootfs::guest::{GuestRootfs, Strategy};
use crate::runtime::layout::{BoxFilesystemLayout, FsLayoutConfig, dirs};
use crate::vmm::{BlockDevice, BlockDevices, DiskFormat, Entrypoint, VmmKind};

fn make_spec(
    box_dir: &std::path::Path,
    block_devices: BlockDevices,
    guest_rootfs: Option<GuestRootfs>,
) -> InstanceSpec {
    InstanceSpec {
        engine: VmmKind::Libkrun,
        box_id: "box-123".into(),
        security: Default::default(),
        nested_virtualization: false,
        cpus: None,
        memory_mib: None,
        hotplug_mib: 0,
        kernel: None,
        fs_shares: Default::default(),
        volume_access: Vec::new(),
        block_devices,
        guest_entrypoint: Entrypoint {
            executable: "/bin/sh".into(),
            args: Vec::new(),
            env: Vec::new(),
        },
        transport: boxlite_shared::BoxTransport::Unix {
            socket_path: box_dir.join("sockets/box.sock"),
        },
        ready_transport: boxlite_shared::BoxTransport::Unix {
            socket_path: box_dir.join("sockets/ready.sock"),
        },
        guest_rootfs,
        network_backend_spec: None,
        network_backend_endpoint: None,
        disable_network: false,
        home_dir: PathBuf::from("/tmp/boxlite"),
        console_output: None,
        exit_file: box_dir.join("exit"),
        detach: false,
        checkpoint_restore: None,
    }
}

#[test]
fn vmm_kind_memory_checkpoint_fail_closed_and_engine_id() {
    assert_eq!(VmmKind::Libkrun.as_checkpoint_engine_id(), "libkrun");
    assert_eq!(
        VmmKind::Firecracker.as_checkpoint_engine_id(),
        "firecracker"
    );
    assert_eq!(VmmKind::Native.as_checkpoint_engine_id(), "native");

    // Fail-closed: all engines including Libkrun must return None until enabled in a later PR.
    for kind in [VmmKind::Libkrun, VmmKind::Firecracker, VmmKind::Native] {
        assert_eq!(kind.memory_checkpoint_platform(), None);
        for action in ["export", "restore"] {
            for nested in [false, true] {
                assert!(
                    matches!(
                        kind.validate_memory_checkpoint(action, nested),
                        Err(BoxliteError::Unsupported(_))
                    ),
                    "expected Unsupported for {kind:?} action={action} nested={nested}"
                );
            }
        }
    }
}

#[test]
fn resolve_vmm_paths_derives_socket_tmp_and_disks() {
    let box_dir = PathBuf::from("/tmp/boxlite/boxes/box-123");
    let mut block_devices = BlockDevices::new();
    block_devices.add(BlockDevice {
        block_id: "vda".into(),
        disk_path: box_dir.join("disks/disk.qcow2"),
        read_only: false,
        format: DiskFormat::Qcow2,
    });
    let strategy_rootfs = box_dir.join("checkpoint/guest-rootfs.ext4");
    let guest_rootfs = GuestRootfs::new(
        strategy_rootfs.clone(),
        Strategy::Disk {
            disk_path: strategy_rootfs.clone(),
            device_path: Some("/dev/vdb".into()),
        },
        None,
        None,
        Vec::new(),
    )
    .unwrap();
    let spec = make_spec(&box_dir, block_devices, Some(guest_rootfs));

    let paths = resolve_vmm_paths(&spec).unwrap();
    assert_eq!(
        paths.vmm_socket_path,
        crate::net::socket_path::BoxSockets::new("box-123", box_dir.join(layout_dirs::SOCKETS_DIR))
            .vmm_sock()
    );
    assert_eq!(paths.box_tmp_dir, box_dir.join("tmp"));
    assert_eq!(
        paths.container_disk_path,
        Some(box_dir.join("disks/disk.qcow2"))
    );
    assert_eq!(paths.guest_rootfs_path, Some(strategy_rootfs));
}

#[test]
fn resolve_vmm_paths_prefers_vdb_and_errors_without_exit_parent() {
    let box_dir = PathBuf::from("/tmp/boxlite/boxes/box-456");
    let vdb_path = box_dir.join("disks/vdb-override.ext4");
    let strategy_rootfs = box_dir.join("checkpoint/guest-rootfs.ext4");
    let mut block_devices = BlockDevices::new();
    block_devices.add(BlockDevice {
        block_id: "vdb".into(),
        disk_path: vdb_path.clone(),
        read_only: true,
        format: DiskFormat::Raw,
    });
    let guest_rootfs = GuestRootfs::new(
        strategy_rootfs.clone(),
        Strategy::Disk {
            disk_path: strategy_rootfs,
            device_path: Some("/dev/vdb".into()),
        },
        None,
        None,
        Vec::new(),
    )
    .unwrap();
    let mut spec = make_spec(&box_dir, block_devices, Some(guest_rootfs));

    let paths = resolve_vmm_paths(&spec).unwrap();
    assert_eq!(paths.container_disk_path, None);
    assert_eq!(paths.guest_rootfs_path, Some(vdb_path));

    spec.exit_file = PathBuf::new();
    assert!(matches!(
        resolve_vmm_paths(&spec),
        Err(BoxliteError::Engine(_))
    ));
}

#[test]
fn layout_checkpoint_dir_matches_box_home() {
    let box_dir = PathBuf::from("/tmp/boxlite/boxes/box-789");
    let layout =
        BoxFilesystemLayout::new(box_dir.clone(), FsLayoutConfig::without_bind_mount(), false);
    assert_eq!(dirs::CHECKPOINT_DIR, "checkpoint");
    assert_eq!(layout.checkpoint_dir(), box_dir.join("checkpoint"));
    assert_eq!(
        BoxFilesystemLayout::checkpoint_dir_for(&box_dir),
        box_dir.join("checkpoint")
    );
}

#[test]
fn instance_spec_checkpoint_restore_defaults_to_none_on_deserialize() {
    let box_dir = PathBuf::from("/tmp/boxlite/boxes/box-serde");
    let guest_rootfs = GuestRootfs {
        path: box_dir.join("rootfs"),
        strategy: Strategy::Direct,
        kernel: None,
        initrd: None,
        env: Vec::new(),
    };
    let spec = make_spec(&box_dir, BlockDevices::new(), Some(guest_rootfs));
    let paths = resolve_vmm_paths(&spec).unwrap();
    assert_eq!(paths.guest_rootfs_path, None);

    let mut value = serde_json::to_value(&spec).unwrap();
    value.as_object_mut().unwrap().remove("checkpoint_restore");
    value.as_object_mut().unwrap().remove("guest_rootfs");
    let decoded: InstanceSpec = serde_json::from_value(value).unwrap();
    assert_eq!(decoded.checkpoint_restore, None);
    assert!(decoded.guest_rootfs.is_none());
    assert_eq!(resolve_vmm_paths(&decoded).unwrap().guest_rootfs_path, None);
}
