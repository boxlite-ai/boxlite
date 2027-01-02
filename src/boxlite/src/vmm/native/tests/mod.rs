//! Native engine tests: the spec translation and error mapping without a
//! hypervisor, and two ignored real-kernel boots through `boxlite-shim`.

use std::{fs, io, path::PathBuf, time::Duration};

use boxlite_shared::{BoxTransport, constants::network, errors::BoxliteError};

use super::engine::{
    build_cmdline, build_config, build_config_with, build_restore_config, map_control_error,
    map_vm_status, map_vmm_error, needs_vsock_bridge, preopen_restore_disks,
    signal_ready_nonblocking, unsupported_requests,
};
use crate::experimental::custom_kernel::KernelFormat;
use crate::jailer::SecurityOptions;
use crate::rootfs::guest::{GuestRootfs, Strategy};
use crate::runtime::id::BoxIDMint;
use crate::runtime::layout::{BoxFilesystemLayout, FsLayoutConfig};
use crate::runtime::options::BoxOptions;
use crate::util::{ProcessExit, ProcessMonitor, find_binary};
use crate::vmm::controller::{ShimController, VmmController};
use crate::vmm::exit_info::{ExitErrorKind, ExitInfo};
use crate::vmm::{
    BlockDevice, BlockDevices, BuiltinBootAssets, DiskFormat, Entrypoint, FsShares, InstanceSpec,
    PreparedKernel, Vmm, VmmConfig, VmmKind, native::Native,
};
use boxlite_vmm::BootBlob;

mod guest_boot;
mod m1_initramfs;

#[test]
fn the_public_engine_type_implements_debug() {
    let engine = Native::new(VmmConfig::default()).unwrap();
    assert!(format!("{engine:?}").contains("Native"));
}

const CONSOLE_CMDLINE: &str = "console=ttyS0 panic=-1 reboot=k";
const SHIM_TIMEOUT: Duration = Duration::from_secs(90);

/// A box directory under `/tmp`, short enough for the Unix socket paths.
struct TestBox {
    home: tempfile::TempDir,
    layout: BoxFilesystemLayout,
    box_id: crate::runtime::id::BoxID,
}

impl TestBox {
    fn new() -> Self {
        let home = tempfile::TempDir::new_in("/tmp").unwrap();
        let box_id = BoxIDMint::mint();
        let box_dir = home.path().join("boxes").join(box_id.as_str());
        let layout = BoxFilesystemLayout::new(box_dir, FsLayoutConfig::without_bind_mount(), false);
        layout.prepare().unwrap();
        Self {
            home,
            layout,
            box_id,
        }
    }

    /// Stages `bytes` as a kernel file and the given initramfs, the way the
    /// boot-assets task does, and returns the prepared kernel.
    fn stage_kernel(&self, kernel: &[u8], initramfs: Option<&[u8]>) -> PreparedKernel {
        let generation = self.layout.boot_dir().join("generations").join("test");
        fs::create_dir_all(&generation).unwrap();
        let kernel_path = generation.join("vmlinux");
        fs::write(&kernel_path, kernel).unwrap();
        let initramfs_path = initramfs.map(|bytes| {
            let path = generation.join("initramfs.cpio");
            fs::write(&path, bytes).unwrap();
            path
        });
        PreparedKernel::new(
            kernel_path,
            KernelFormat::Elf,
            initramfs_path,
            Some(CONSOLE_CMDLINE.to_string()),
        )
        .unwrap()
    }

    /// The spec the shim-level tests send: a serial console, no shares, no
    /// network, and `/init` from the initramfs as the guest program.
    fn spec(&self, kernel: Option<PreparedKernel>) -> InstanceSpec {
        InstanceSpec {
            engine: VmmKind::Native,
            box_id: self.box_id.to_string(),
            security: SecurityOptions::default(),
            nested_virtualization: false,
            cpus: Some(1),
            memory_mib: Some(256),
            max_cpus: None,
            hotplug_mib: 0,
            kernel,
            fs_shares: FsShares::new(),
            volume_access: Vec::new(),
            block_devices: BlockDevices::new(),
            guest_entrypoint: Entrypoint {
                executable: "/init".to_string(),
                args: Vec::new(),
                env: Vec::new(),
            },
            transport: BoxTransport::unix(self.layout.socket_path()),
            ready_transport: BoxTransport::unix(self.layout.ready_socket_path()),
            guest_rootfs: None,
            network_backend_spec: None,
            network_backend_endpoint: None,
            disable_network: true,
            home_dir: self.home.path().to_path_buf(),
            console_output: Some(self.layout.console_output_path()),
            exit_file: self.layout.exit_file_path(),
            detach: false,
            checkpoint_restore: None,
            signal_ready_on_restore: false,
        }
    }

    /// Runs `spec` in a real `boxlite-shim` and returns how it exited.
    async fn run_shim(&self, spec: &InstanceSpec) -> ProcessExit {
        let mut controller = ShimController::new(
            find_binary("boxlite-shim").unwrap(),
            VmmKind::Native,
            self.box_id.clone(),
            BoxOptions::default(),
            self.layout.clone(),
        )
        .unwrap();
        let handler = controller.start(spec).await.unwrap();
        tokio::time::timeout(
            SHIM_TIMEOUT,
            ProcessMonitor::new(handler.pid()).wait_for_exit(),
        )
        .await
        .expect("the shim exits within the timeout")
    }

    fn console(&self) -> String {
        fs::read_to_string(self.layout.console_output_path()).unwrap_or_default()
    }
}

/// A spec like the runtime's: an alpine box with SHARED, the agent's socket
/// bridge and the container disk, and no network.
fn runtime_like_spec(test_box: &TestBox, kernel: Option<PreparedKernel>) -> InstanceSpec {
    let mut spec = test_box.spec(kernel);
    spec.fs_shares
        .add("BoxLiteShared", PathBuf::from("/shared"), false);
    spec.block_devices.add(BlockDevice {
        block_id: "vda".to_string(),
        disk_path: PathBuf::from("/disks/disk.qcow2"),
        read_only: false,
        format: DiskFormat::Qcow2,
    });
    spec.guest_entrypoint = Entrypoint {
        executable: "/boxlite/bin/boxlite-guest".to_string(),
        args: vec![
            "--listen".to_string(),
            "unix:///tmp/bl/box.sock".to_string(),
            "--notify".to_string(),
            "unix:///tmp/bl/ready.sock".to_string(),
        ],
        env: vec![("RUST_LOG".to_string(), "info".to_string())],
    };
    spec
}

/// A stand-in kernel file: the tests below never load it.
fn fake_kernel() -> Vec<u8> {
    b"\x7fELF-stand-in".to_vec()
}

/// Minimal x86_64 ELF64 image with one `PT_LOAD` segment holding `jmp .` (`eb fe`).
fn spin_elf_kernel() -> Vec<u8> {
    const ENTRY: u64 = 0x10_0000;
    let mut image = vec![0u8; 0x102];
    image[..7].copy_from_slice(&[0x7f, b'E', b'L', b'F', 2, 1, 1]);
    image[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    image[18..20].copy_from_slice(&62u16.to_le_bytes()); // EM_X86_64
    image[20..24].copy_from_slice(&1u32.to_le_bytes()); // EV_CURRENT
    image[24..32].copy_from_slice(&ENTRY.to_le_bytes());
    image[32..40].copy_from_slice(&64u64.to_le_bytes()); // e_phoff
    image[52..54].copy_from_slice(&64u16.to_le_bytes()); // e_ehsize
    image[54..56].copy_from_slice(&56u16.to_le_bytes()); // e_phentsize
    image[56..58].copy_from_slice(&1u16.to_le_bytes()); // e_phnum
    // Program header 0 at offset 64: PT_LOAD, RX, offset 0x100 -> paddr ENTRY.
    image[64..68].copy_from_slice(&1u32.to_le_bytes());
    image[68..72].copy_from_slice(&5u32.to_le_bytes());
    image[72..80].copy_from_slice(&0x100u64.to_le_bytes());
    image[80..88].copy_from_slice(&(ENTRY + 0xffff_8000_0000_0000).to_le_bytes());
    image[88..96].copy_from_slice(&ENTRY.to_le_bytes());
    image[96..104].copy_from_slice(&2u64.to_le_bytes());
    image[104..112].copy_from_slice(&2u64.to_le_bytes());
    image[112..120].copy_from_slice(&1u64.to_le_bytes());
    image[0x100..0x102].copy_from_slice(&[0xeb, 0xfe]);
    image
}

#[test]
#[ignore = "requires Linux x86_64 with /dev/kvm"]
fn native_control_pauses_resumes_and_reports_status_on_kvm() {
    use std::sync::{Arc, mpsc};

    use super::engine::NativeVmmInstance;
    use crate::vmm::{RunContext, VmControl, VmExitReason, VmInstance, VmStatus, VmmError};

    let test_box = TestBox::new();
    let kernel = test_box.stage_kernel(&spin_elf_kernel(), Some(&m1_initramfs::m1_archive()));
    let spec = test_box.spec(Some(kernel));
    let instance = Box::new(NativeVmmInstance::create(spec).unwrap());

    let (tx, rx) = mpsc::channel::<Arc<dyn VmControl>>();
    let runner = std::thread::spawn(move || {
        instance.run(RunContext::new(move |control| {
            tx.send(control).unwrap();
            Ok(())
        }))
    });

    let control = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while control.status().unwrap() != VmStatus::Running {
        assert!(
            std::time::Instant::now() < deadline,
            "VM did not reach Running: {:?}",
            control.status()
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    assert!(matches!(
        control.resume(),
        Err(VmmError::Runtime(BoxliteError::InvalidState(_)))
    ));
    control.pause(Duration::from_secs(5)).unwrap();
    assert_eq!(control.status().unwrap(), VmStatus::Paused);
    assert!(matches!(
        control.pause(Duration::from_secs(5)),
        Err(VmmError::Runtime(BoxliteError::InvalidState(_)))
    ));

    control.resume().unwrap();
    assert_eq!(control.status().unwrap(), VmStatus::Running);

    control.stop().unwrap();
    assert_eq!(runner.join().unwrap().unwrap(), VmExitReason::StopRequested);
    assert_eq!(control.status().unwrap(), VmStatus::Exited);
}

#[test]
fn builtin_initramfs_is_supported_but_disk_and_virtiofs_roots_are_not() {
    let test_box = TestBox::new();
    let diskless = test_box.spec(None);
    assert!(unsupported_requests(&diskless).is_empty());

    let mut disk_spec = test_box.spec(None);
    disk_spec.guest_rootfs = Some(GuestRootfs {
        path: PathBuf::new(),
        strategy: Strategy::Disk {
            disk_path: PathBuf::from("/bases/guest.ext4"),
            device_path: Some("/dev/vdb".to_string()),
        },
        kernel: None,
        initrd: None,
        env: Vec::new(),
    });
    assert_eq!(unsupported_requests(&disk_spec), ["disk rootfs"]);
    let disk_err = Native::new(VmmConfig::default())
        .unwrap()
        .create(disk_spec)
        .err()
        .expect("disk rootfs must fail");
    assert!(
        matches!(&disk_err, BoxliteError::Unsupported(message)
            if message.contains("disk rootfs")),
        "disk rootfs is rejected: {disk_err:?}"
    );

    let mut spec = test_box.spec(None);
    spec.guest_rootfs = Some(GuestRootfs {
        path: PathBuf::new(),
        strategy: Strategy::Direct,
        kernel: None,
        initrd: None,
        env: Vec::new(),
    });

    let requests = unsupported_requests(&spec);

    assert_eq!(requests, ["a virtio-fs root"]);
    let error = Native::new(VmmConfig::default())
        .unwrap()
        .create(spec)
        .err()
        .expect("create fails");
    assert!(
        matches!(&error, BoxliteError::Unsupported(message)
            if message.contains("virtio-fs root")),
        "virtio-fs root is rejected: {error:?}"
    );
}

#[test]
fn another_engines_spec_is_rejected_before_preparation() {
    let test_box = TestBox::new();
    let kernel = test_box.stage_kernel(&fake_kernel(), None);
    let mut spec = runtime_like_spec(&test_box, Some(kernel));
    spec.engine = VmmKind::Libkrun;

    let error = Native::new(VmmConfig::default())
        .unwrap()
        .create(spec)
        .err()
        .expect("create fails");

    assert!(
        matches!(&error, BoxliteError::InvalidArgument(message) if message == "native received a Libkrun spec"),
        "{error:?}"
    );
}

#[test]
fn nested_virtualization_reaches_native_boot() {
    let test_box = TestBox::new();
    let mut spec = runtime_like_spec(
        &test_box,
        Some(test_box.stage_kernel(&fake_kernel(), Some(b"070701"))),
    );
    assert!(!build_config(&spec).unwrap().nested_virtualization);
    spec.nested_virtualization = true;
    assert!(build_config(&spec).unwrap().nested_virtualization);
    assert!(
        Native::new(VmmConfig::default())
            .unwrap()
            .create(spec)
            .is_ok()
    );
}

#[test]
fn a_non_elf_kernel_is_unsupported() {
    let test_box = TestBox::new();
    let generation = test_box.layout.boot_dir();
    fs::create_dir_all(&generation).unwrap();
    let path = generation.join("bzImage");
    fs::write(&path, b"MZ").unwrap();
    let kernel = PreparedKernel::new(path, KernelFormat::ImageGz, None, None).unwrap();

    let requests = unsupported_requests(&test_box.spec(Some(kernel)));

    assert_eq!(requests, ["non-ELF kernels"]);
}

#[test]
fn checkpoint_restore_allows_missing_kernel_and_keeps_engine_guards() {
    let test_box = TestBox::new();
    let mut spec = test_box.spec(None);
    spec.checkpoint_restore = Some(crate::vmm::CheckpointFiles::in_dir("/tmp/checkpoint"));

    assert!(unsupported_requests(&spec).is_empty());
    assert!(
        Native::new(VmmConfig::default())
            .unwrap()
            .create(spec)
            .is_ok(),
        "Linux x86_64 native build enables checkpoint restore"
    );

    let mut nested_spec = test_box.spec(None);
    nested_spec.checkpoint_restore = Some(crate::vmm::CheckpointFiles::in_dir("/tmp/checkpoint"));
    nested_spec.nested_virtualization = true;
    assert!(unsupported_requests(&nested_spec).is_empty());
    assert!(
        Native::new(VmmConfig::default())
            .unwrap()
            .create(nested_spec)
            .is_ok(),
        "Linux x86_64 native build enables nested checkpoint restore"
    );

    let mut guarded = test_box.spec(None);
    guarded.checkpoint_restore = Some(crate::vmm::CheckpointFiles::in_dir("/tmp/checkpoint"));
    guarded.nested_virtualization = true;
    guarded.guest_rootfs = Some(GuestRootfs {
        path: PathBuf::new(),
        strategy: Strategy::Direct,
        kernel: None,
        initrd: None,
        env: Vec::new(),
    });
    guarded.network_backend_endpoint = Some(crate::net::NetworkBackendEndpoint::UnixSocket {
        path: PathBuf::from("/sockets/net.sock"),
        connection_type: crate::net::ConnectionType::UnixDgram,
        mac_address: [0x02, 0, 0, 0, 0, 1],
    });
    assert_eq!(
        unsupported_requests(&guarded),
        ["a virtio-fs root", "datagram network backends"]
    );
}

#[test]
fn build_restore_config_rebinds_non_empty_fs_shares_and_maps_devices() {
    let test_box = TestBox::new();
    let mut spec = runtime_like_spec(&test_box, None);
    spec.checkpoint_restore = Some(crate::vmm::CheckpointFiles::in_dir("/tmp/checkpoint"));
    spec.network_backend_endpoint = Some(crate::net::NetworkBackendEndpoint::UnixSocket {
        path: PathBuf::from("/sockets/net.sock"),
        connection_type: crate::net::ConnectionType::UnixStream,
        mac_address: [0x02, 0, 0, 0, 0, 1],
    });

    // (a) Pure private SHARED share enables rebinding and maps all devices.
    let restored = build_restore_config(&spec).unwrap();
    assert!(restored.rebind_fs_roots);
    assert!(!restored.nested_virtualization);
    spec.nested_virtualization = true;
    assert!(build_restore_config(&spec).unwrap().nested_virtualization);
    spec.nested_virtualization = false;
    assert_eq!(
        restored.disks,
        [boxlite_vmm::DiskConfig {
            block_id: "vda".into(),
            path: PathBuf::from("/disks/disk.qcow2"),
            format: boxlite_vmm::DiskFormat::Qcow2,
            read_only: false,
        }]
    );
    let filesystem = restored.filesystem.unwrap();
    assert_eq!(
        filesystem.tag,
        boxlite_shared::constants::mount_tags::AGGREGATE
    );
    assert_eq!(
        filesystem.shares,
        [boxlite_vmm::FsShareConfig {
            name: boxlite_shared::constants::mount_tags::SHARED.into(),
            path: "/shared".into(),
            read_only: false,
        }]
    );
    let vsock = restored.vsock.unwrap();
    assert_eq!(vsock.cid, 3);
    assert_eq!(vsock.listen, [(2695, test_box.layout.socket_path())]);
    assert_eq!(
        vsock.connect,
        [
            (
                network::GUEST_READY_PORT,
                test_box.layout.ready_socket_path()
            ),
            (
                network::MEMORY_GROWTH_PORT,
                crate::net::socket_path::BoxSockets::runner_memory_growth_sock(),
            ),
        ]
    );
    assert_eq!(
        restored.network,
        Some(boxlite_vmm::NetConfig {
            path: PathBuf::from("/sockets/net.sock"),
            mac: [0x02, 0, 0, 0, 0, 1],
        })
    );

    // (d) Restore config works without a kernel; cold boot still requires one.
    use super::engine::NativeVmmInstance;
    use crate::vmm::VmInstance;
    assert!(matches!(
        build_config(&spec),
        Err(BoxliteError::Engine(message)) if message.contains("missing built-in native guest kernel")
    ));
    let mut create_spec = runtime_like_spec(&test_box, None);
    create_spec.checkpoint_restore = Some(crate::vmm::CheckpointFiles::in_dir("/tmp/checkpoint"));
    create_spec.network_backend_endpoint = Some(crate::net::NetworkBackendEndpoint::UnixSocket {
        path: PathBuf::from("/sockets/net.sock"),
        connection_type: crate::net::ConnectionType::UnixStream,
        mac_address: [0x02, 0, 0, 0, 0, 1],
    });
    assert!(NativeVmmInstance::create(create_spec).is_ok());

    // (e) Legacy disk-backed [vda, vdb] native checkpoint restore passes
    //     validate_capabilities(), unsupported_requests(), and build_restore_config(),
    //     while cold boot with a disk rootfs stays rejected.
    let mut disk_restore_spec = runtime_like_spec(&test_box, None);
    disk_restore_spec.block_devices.add(BlockDevice {
        block_id: "vdb".to_string(),
        disk_path: PathBuf::from("/bases/guest.ext4"),
        read_only: true,
        format: DiskFormat::Raw,
    });
    disk_restore_spec.guest_rootfs = Some(GuestRootfs {
        path: PathBuf::new(),
        strategy: Strategy::Disk {
            disk_path: PathBuf::from("/bases/guest.ext4"),
            device_path: Some("/dev/vdb".to_string()),
        },
        kernel: None,
        initrd: None,
        env: Vec::new(),
    });
    assert_eq!(unsupported_requests(&disk_restore_spec), ["disk rootfs"]);
    assert!(matches!(
        disk_restore_spec.validate_capabilities(),
        Err(crate::vmm::VmmError::Unsupported("disk rootfs"))
    ));
    disk_restore_spec.checkpoint_restore =
        Some(crate::vmm::CheckpointFiles::in_dir("/tmp/checkpoint"));
    disk_restore_spec.validate_capabilities().unwrap();
    assert!(unsupported_requests(&disk_restore_spec).is_empty());
    let disk_restored = build_restore_config(&disk_restore_spec).unwrap();
    assert_eq!(disk_restored.disks.len(), 2);
    assert_eq!(disk_restored.disks[1].block_id, "vdb");

    // (b) Mixing SHARED with read-only or writable user volumes enables rebinding.
    for (tag, path, read_only) in [
        ("uservol-ro", "/user-volume-ro", true),
        ("uservol-rw", "/user-volume-rw", false),
    ] {
        let mut mixed_spec = runtime_like_spec(&test_box, None);
        mixed_spec.checkpoint_restore =
            Some(crate::vmm::CheckpointFiles::in_dir("/tmp/checkpoint"));
        mixed_spec
            .fs_shares
            .add(tag, PathBuf::from(path), read_only);
        let mixed = build_restore_config(&mixed_spec).unwrap();
        assert!(
            mixed.rebind_fs_roots,
            "expected rebind_fs_roots for {tag} (read_only={read_only})"
        );
    }

    // (c) Empty fs_shares keeps rebinding disabled.
    let mut empty_spec = test_box.spec(None);
    empty_spec.checkpoint_restore = Some(crate::vmm::CheckpointFiles::in_dir("/tmp/checkpoint"));
    let empty = build_restore_config(&empty_spec).unwrap();
    assert!(!empty.rebind_fs_roots);
    assert!(empty.filesystem.unwrap().shares.is_empty());
}

#[test]
fn build_restore_config_has_no_thp_field_and_sets_rebind_fs_roots() {
    use super::engine::NativeVmmInstance;
    use crate::vmm::VmInstance;

    let test_box = TestBox::new();

    // Pure SHARED enables rebinding and RestoreConfig destructures exhaustively
    // without any THP field.
    let mut shared_spec = runtime_like_spec(&test_box, None);
    shared_spec.checkpoint_restore = Some(crate::vmm::CheckpointFiles::in_dir("/tmp/checkpoint"));
    shared_spec.signal_ready_on_restore = true;
    let restored = build_restore_config(&shared_spec).unwrap();
    let boxlite_vmm::RestoreConfig {
        disks,
        filesystem,
        rebind_fs_roots,
        vsock,
        network,
        nested_virtualization,
    } = restored;
    assert_eq!(disks.len(), 1);
    assert!(filesystem.is_some());
    assert!(rebind_fs_roots);
    assert!(vsock.is_some());
    assert!(network.is_none());
    assert!(!nested_virtualization);
    assert!(NativeVmmInstance::create(shared_spec).is_ok());

    // Any non-empty fs_shares set enables rebinding (including a non-SHARED
    // share alone); an empty share list keeps rebinding disabled.
    let mut user_only_spec = test_box.spec(None);
    user_only_spec.checkpoint_restore =
        Some(crate::vmm::CheckpointFiles::in_dir("/tmp/checkpoint"));
    user_only_spec
        .fs_shares
        .add("uservol", PathBuf::from("/user-volume"), true);
    let user_only = build_restore_config(&user_only_spec).unwrap();
    assert!(user_only.rebind_fs_roots);

    let mut empty_spec = test_box.spec(None);
    empty_spec.checkpoint_restore = Some(crate::vmm::CheckpointFiles::in_dir("/tmp/checkpoint"));
    let empty = build_restore_config(&empty_spec).unwrap();
    assert!(!empty.rebind_fs_roots);
}

#[test]
fn preopen_restore_disks_opens_qcow2_and_raw_and_errors_on_missing_disk() {
    let dir = tempfile::TempDir::new_in("/tmp").unwrap();
    let raw_path = dir.path().join("guest.ext4");
    fs::File::create(&raw_path)
        .unwrap()
        .set_len(1 << 20)
        .unwrap();
    let qcow2_path = dir.path().join("disk.qcow2");
    let _qcow2_disk = crate::disk::Qcow2Helper::create_cow_child_disk(
        &raw_path,
        crate::disk::BackingFormat::Raw,
        &qcow2_path,
        1 << 20,
    )
    .unwrap();

    let config = boxlite_vmm::RestoreConfig {
        disks: vec![
            boxlite_vmm::DiskConfig {
                block_id: "vda".into(),
                path: qcow2_path,
                format: boxlite_vmm::DiskFormat::Qcow2,
                read_only: false,
            },
            boxlite_vmm::DiskConfig {
                block_id: "vdb".into(),
                path: raw_path,
                format: boxlite_vmm::DiskFormat::Raw,
                read_only: true,
            },
            boxlite_vmm::DiskConfig {
                block_id: "empty".into(),
                path: PathBuf::new(),
                format: boxlite_vmm::DiskFormat::Raw,
                read_only: true,
            },
        ],
        ..boxlite_vmm::RestoreConfig::default()
    };

    let opened = preopen_restore_disks(&config).unwrap();
    assert_eq!(opened.len(), 2);
    assert!(opened.contains_key("vda"));
    assert!(opened.contains_key("vdb"));
    assert!(!opened.contains_key("empty"));

    let missing_path = dir.path().join("missing.ext4");
    let missing_config = boxlite_vmm::RestoreConfig {
        disks: vec![boxlite_vmm::DiskConfig {
            block_id: "vdb".into(),
            path: missing_path.clone(),
            format: boxlite_vmm::DiskFormat::Raw,
            read_only: true,
        }],
        ..boxlite_vmm::RestoreConfig::default()
    };
    let error = preopen_restore_disks(&missing_config).expect_err("missing disk must fail");
    assert!(
        matches!(&error, BoxliteError::Engine(message)
            if message.contains("failed to open the disk image")
                && message.contains(&missing_path.display().to_string())),
        "unexpected error: {error:?}"
    );
}

#[test]
fn signal_ready_nonblocking_wakes_listener_and_does_not_block() {
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::net::UnixListener;
    use std::time::Instant;

    let dir = tempfile::TempDir::new_in("/tmp").unwrap();
    let missing_path = dir.path().join("missing.sock");
    let start = Instant::now();
    let missing_err = signal_ready_nonblocking(&missing_path).expect_err("no listener");
    assert_eq!(missing_err.kind(), io::ErrorKind::NotFound);
    assert!(start.elapsed() < Duration::from_secs(1));

    let sock_path = dir.path().join("ready.sock");
    let bytes = sock_path.as_os_str().as_bytes();
    // SAFETY: a zeroed sockaddr_un provides a NUL-terminated pathname buffer.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    assert!(bytes.len() < address.sun_path.len());
    address.sun_family = libc::AF_UNIX as _;
    for (destination, source) in address.sun_path.iter_mut().zip(bytes) {
        *destination = *source as libc::c_char;
    }
    let length =
        (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t;

    // SAFETY: socket/bind/listen operate on a freshly created Unix stream fd.
    let listener = unsafe {
        let fd = libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        );
        assert!(fd >= 0, "socket: {}", io::Error::last_os_error());
        let listener = UnixListener::from_raw_fd(fd);
        assert_eq!(
            libc::bind(fd, (&address as *const libc::sockaddr_un).cast(), length),
            0,
            "bind: {}",
            io::Error::last_os_error()
        );
        assert_eq!(
            libc::listen(fd, 1),
            0,
            "listen: {}",
            io::Error::last_os_error()
        );
        listener
    };

    // Active listener receives the ready signal immediately.
    signal_ready_nonblocking(&sock_path).expect("signal active listener");
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match listener.accept() {
            Ok((_peer, _addr)) => break,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(err) => panic!("expected accepted ready connection, got {err}"),
        }
    }

    // Saturate the accept queue without draining it and confirm the helper returns promptly.
    let mut queue_full = false;
    for _ in 0..64 {
        // SAFETY: socket/connect operate on a freshly created non-blocking fd.
        let fd = unsafe {
            libc::socket(
                libc::AF_UNIX,
                libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                0,
            )
        };
        assert!(fd >= 0);
        // SAFETY: `_stream` owns the fresh fd and closes it on drop.
        let _stream = unsafe { std::os::unix::net::UnixStream::from_raw_fd(fd) };
        // SAFETY: `address` covers `length` bytes including trailing NUL.
        let rc =
            unsafe { libc::connect(fd, (&address as *const libc::sockaddr_un).cast(), length) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::WouldBlock
                || err.raw_os_error() == Some(libc::EINPROGRESS)
            {
                queue_full = true;
                break;
            }
            panic!("unexpected connect error while filling backlog: {err}");
        }
    }
    assert!(queue_full, "expected listen(1) backlog to saturate");

    let start = Instant::now();
    signal_ready_nonblocking(&sock_path).expect("full backlog must not fail or block");
    assert!(start.elapsed() < Duration::from_secs(1));
}

#[test]
fn shares_network_and_the_agent_bridge_reach_the_vm_config() {
    let test_box = TestBox::new();
    let kernel = test_box.stage_kernel(&fake_kernel(), Some(b"070701"));
    let mut spec = runtime_like_spec(&test_box, Some(kernel));
    spec.fs_shares
        .add("readonly", PathBuf::from("/read-only"), true);
    spec.network_backend_endpoint = Some(crate::net::NetworkBackendEndpoint::UnixSocket {
        path: PathBuf::from("/sockets/net.sock"),
        connection_type: crate::net::ConnectionType::UnixStream,
        mac_address: [0x02, 0, 0, 0, 0, 1],
    });

    assert!(unsupported_requests(&spec).is_empty());
    let config = build_config(&spec).unwrap();
    let filesystem = config.filesystem.unwrap();
    assert_eq!(
        filesystem.tag,
        boxlite_shared::constants::mount_tags::AGGREGATE
    );
    assert_eq!(
        filesystem.shares,
        [
            boxlite_vmm::FsShareConfig {
                name: "BoxLiteShared".into(),
                path: "/shared".into(),
                read_only: false
            },
            boxlite_vmm::FsShareConfig {
                name: "readonly".into(),
                path: "/read-only".into(),
                read_only: true
            },
        ]
    );
    let vsock = config.vsock.unwrap();
    assert_eq!(vsock.cid, 3);
    assert_eq!(vsock.listen, [(2695, test_box.layout.socket_path())]);
    assert_eq!(
        vsock.connect,
        [
            (
                network::GUEST_READY_PORT,
                test_box.layout.ready_socket_path()
            ),
            (
                network::MEMORY_GROWTH_PORT,
                crate::net::socket_path::BoxSockets::runner_memory_growth_sock(),
            ),
        ]
    );
    let network = config.network.unwrap();
    assert_eq!(network.mac, [0x02, 0, 0, 0, 0, 1]);
    assert_eq!(network.path, PathBuf::from("/sockets/net.sock"));
    assert!(config.virtio_console);
    assert_eq!(config.hotplug_mib, 0);

    spec.hotplug_mib = 512;
    assert_eq!(build_config(&spec).unwrap().hotplug_mib, 512);

    spec.network_backend_endpoint = Some(crate::net::NetworkBackendEndpoint::UnixSocket {
        path: PathBuf::from("/sockets/net.sock"),
        connection_type: crate::net::ConnectionType::UnixDgram,
        mac_address: [0x02, 0, 0, 0, 0, 1],
    });
    assert_eq!(unsupported_requests(&spec), ["datagram network backends"]);
}

#[test]
fn empty_aggregate_accepts_later_delivery_and_non_unix_agent_bridges_are_rejected() {
    let test_box = TestBox::new();
    let kernel = test_box.stage_kernel(&fake_kernel(), Some(b"070701"));
    let config = build_config(&test_box.spec(Some(kernel.clone()))).unwrap();
    assert!(config.filesystem.unwrap().shares.is_empty());
    assert!(config.vsock.is_none());
    assert!(config.network.is_none());
    let mut spec = runtime_like_spec(&test_box, Some(kernel));
    spec.ready_transport = BoxTransport::Vsock { port: 2696 };
    assert!(
        matches!(build_config(&spec), Err(BoxliteError::Unsupported(message)) if message.contains("non-Unix host bridges"))
    );
}

#[test]
fn unix_socket_arguments_need_the_vsock_bridge() {
    let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert!(needs_vsock_bridge(&args(&["--notify", "unix:///r.sock"])));
    assert!(needs_vsock_bridge(&args(&[
        "-c",
        "x --listen unix:///l.sock"
    ])));
    assert!(!needs_vsock_bridge(&args(&["--listen", "vsock://2695"])));
    assert!(!needs_vsock_bridge(&args(&[])));
}

#[test]
fn the_command_line_names_rdinit_the_agent_and_its_vsock_ports() {
    let test_box = TestBox::new();
    let spec = runtime_like_spec(&test_box, None);

    assert_eq!(
        build_cmdline(&spec, None),
        "console=hvc0 panic=-1 reboot=k quiet no_timer_check 8250.nr_uarts=0 clocksource=kvm-clock \
         page_reporting.page_reporting_order=6 \
         rdinit=/boxlite/bin/boxlite-guest \"RUST_LOG=info\" \
         -- --listen vsock://2695 --notify vsock://2696"
    );
    assert_eq!(
        build_cmdline(&test_box.spec(None), Some("earlycon panic=-1")),
        "earlycon panic=-1 rdinit=/init"
    );
}

#[test]
fn each_environment_entry_stays_one_kernel_parameter() {
    let test_box = TestBox::new();
    let mut spec = runtime_like_spec(&test_box, None);
    spec.guest_entrypoint.env = vec![
        ("FOO".to_string(), "hello root=/dev/vda".to_string()),
        ("BAD".to_string(), "a\"b".to_string()),
    ];

    let cmdline = build_cmdline(&spec, None);

    // Unquoted, the space would split `root=/dev/vda` into a kernel
    // parameter of its own.
    assert!(
        !cmdline.contains(" root=/dev/vda "),
        "a value leaked a kernel parameter: {cmdline}"
    );
    // The kernel cannot quote a `"`, so that entry is dropped.
    assert!(!cmdline.contains("BAD="), "{cmdline}");
    assert_eq!(
        cmdline,
        "console=hvc0 panic=-1 reboot=k quiet no_timer_check 8250.nr_uarts=0 clocksource=kvm-clock \
         page_reporting.page_reporting_order=6 \
         rdinit=/boxlite/bin/boxlite-guest \"FOO=hello root=/dev/vda\" \
         -- --listen vsock://2695 --notify vsock://2696"
    );
}

#[test]
fn custom_cmdline_env_vars_override_entrypoint_env() {
    let test_box = TestBox::new();
    let mut spec = runtime_like_spec(&test_box, None);
    spec.guest_entrypoint.env = vec![
        ("RUST_LOG".to_string(), "info".to_string()),
        ("FOO".to_string(), "bar".to_string()),
        ("QUOTED".to_string(), "default".to_string()),
        ("AFTER_SEP".to_string(), "kept".to_string()),
    ];

    let cmdline = build_cmdline(
        &spec,
        Some(
            "console=hvc0 panic=-1 reboot=k \
             RUST_LOG=warn,boxlite_guest::storage::block_device=debug \
             \"QUOTED=hello world\" -- AFTER_SEP=ignored",
        ),
    );

    assert!(
        cmdline.contains("RUST_LOG=warn,boxlite_guest::storage::block_device=debug"),
        "{cmdline}"
    );
    assert!(
        !cmdline.contains("\"RUST_LOG=info\""),
        "custom RUST_LOG should suppress forwarded RUST_LOG=info: {cmdline}"
    );
    assert!(
        !cmdline.contains("\"QUOTED=default\""),
        "quoted custom env should suppress forwarded QUOTED=default: {cmdline}"
    );
    assert!(
        cmdline.contains("\"FOO=bar\""),
        "non-conflicting env should be kept: {cmdline}"
    );
    assert!(
        cmdline.contains("\"AFTER_SEP=kept\""),
        "tokens after `--` must not be treated as env overrides: {cmdline}"
    );

    let quoted_rust_log = build_cmdline(&spec, Some("console=hvc0 \"RUST_LOG=debug a b\""));
    assert!(
        quoted_rust_log.contains("\"RUST_LOG=debug a b\""),
        "{quoted_rust_log}"
    );
    assert!(
        !quoted_rust_log.contains("\"RUST_LOG=info\""),
        "{quoted_rust_log}"
    );
    assert!(quoted_rust_log.contains("\"FOO=bar\""), "{quoted_rust_log}");
}

#[test]
fn the_vm_config_keeps_disk_ids_and_attach_order() {
    let test_box = TestBox::new();
    let kernel = test_box.stage_kernel(&fake_kernel(), Some(b"070701"));
    let mut spec = runtime_like_spec(&test_box, Some(kernel.clone()));
    spec.block_devices.add(BlockDevice {
        block_id: "vdb".to_string(),
        disk_path: PathBuf::from("/disks/data.raw"),
        read_only: true,
        format: DiskFormat::Raw,
    });

    let config = build_config(&spec).unwrap();

    assert_eq!(config.vcpu_count, 1);
    assert_eq!(config.memory_mib, 256);
    assert_eq!(config.hotplug_mib, 0);
    assert_eq!(config.kernel, BootBlob::Path(kernel.path));
    assert_eq!(config.initramfs, kernel.initramfs.map(BootBlob::Path));
    let disks: Vec<_> = config
        .disks
        .iter()
        .map(|disk| {
            (
                disk.block_id.as_str(),
                disk.path.clone(),
                disk.format,
                disk.read_only,
            )
        })
        .collect();
    assert_eq!(
        disks,
        [
            (
                "vda",
                PathBuf::from("/disks/disk.qcow2"),
                boxlite_vmm::DiskFormat::Qcow2,
                false
            ),
            (
                "vdb",
                PathBuf::from("/disks/data.raw"),
                boxlite_vmm::DiskFormat::Raw,
                true
            ),
        ]
    );
    assert!(config.cmdline.starts_with(CONSOLE_CMDLINE));
}

#[test]
fn announced_cmdline_matches_build_config_slots_and_hotplug_prefix() {
    use crate::vmm::native_cmdline::{HOTPLUG_CMDLINE, announced_cmdline, announced_cmdline_len};

    let test_box = TestBox::new();
    let kernel = test_box.stage_kernel(&fake_kernel(), Some(b"070701"));
    let mut spec = runtime_like_spec(&test_box, Some(kernel));
    spec.network_backend_endpoint = Some(crate::net::NetworkBackendEndpoint::UnixSocket {
        path: PathBuf::from("/sockets/net.sock"),
        connection_type: crate::net::ConnectionType::UnixStream,
        mac_address: [0x02, 0, 0, 0, 0, 1],
    });

    for (hotplug_mib, include_hotplug) in [(0, false), (512, true)] {
        spec.hotplug_mib = hotplug_mib;
        let config = build_config(&spec).unwrap();
        let slot_count = config.disks.len()
            + 1 // balloon
            + usize::from(config.filesystem.is_some())
            + usize::from(config.vsock.is_some())
            + usize::from(config.network.is_some())
            + usize::from(config.virtio_console)
            + usize::from(config.hotplug_mib > 0);
        let mmio_prefix = (0..slot_count)
            .map(|index| {
                let index = index as u32;
                let base = 0xd000_0000_u64 + u64::from(index) * 0x1000;
                let gsi = 5 + index + u32::from(5 + index >= 8);
                format!("virtio_mmio.device=4K@{base:#x}:{gsi}")
            })
            .collect::<Vec<_>>()
            .join(" ");
        let body = if include_hotplug {
            format!("{HOTPLUG_CMDLINE} {}", config.cmdline)
        } else {
            config.cmdline
        };
        let expected = format!("{mmio_prefix} {body}");
        assert_eq!(announced_cmdline(&spec, include_hotplug), expected);
        assert_eq!(
            announced_cmdline_len(&spec, include_hotplug),
            expected.len()
        );
    }
}

#[test]
fn build_config_uses_builtin_slices_and_reports_missing_assets() {
    static BUILTIN_KERNEL: &[u8] = b"\x7fELF-builtin-kernel";
    static BUILTIN_INITRAMFS: &[u8] = b"070701-builtin-initramfs";

    let test_box = TestBox::new();
    let mut spec = test_box.spec(None);
    spec.guest_rootfs = None;
    assert!(unsupported_requests(&spec).is_empty());

    let config = build_config_with(
        &spec,
        BuiltinBootAssets::new(Some(BUILTIN_KERNEL), Some(BUILTIN_INITRAMFS)),
    )
    .unwrap();
    assert_eq!(config.kernel, BootBlob::Bytes(BUILTIN_KERNEL));
    assert_eq!(config.initramfs, Some(BootBlob::Bytes(BUILTIN_INITRAMFS)));
    assert_eq!(
        config.cmdline,
        "console=hvc0 panic=-1 reboot=k quiet no_timer_check 8250.nr_uarts=0 clocksource=kvm-clock \
         page_reporting.page_reporting_order=6 rdinit=/init"
    );

    let missing_kernel =
        build_config_with(&spec, BuiltinBootAssets::new(None, Some(BUILTIN_INITRAMFS)))
            .unwrap_err();
    assert!(
        matches!(
            &missing_kernel,
            BoxliteError::Engine(msg)
                if msg.contains("boxlite-shim")
                    && msg.contains("make vmm:boot:host")
                    && msg.contains("advanced.kernel")
        ),
        "unexpected missing kernel error: {missing_kernel:?}"
    );

    let missing_initramfs =
        build_config_with(&spec, BuiltinBootAssets::new(Some(BUILTIN_KERNEL), None)).unwrap_err();
    assert!(
        matches!(
            &missing_initramfs,
            BoxliteError::Engine(msg)
                if msg.contains("boxlite-shim") && msg.contains("advanced.kernel.initramfs")
        ),
        "unexpected missing initramfs error: {missing_initramfs:?}"
    );

    // Disk-backed guest rootfs specs are rejected directly by build_config_with.
    let mut disk_spec = test_box.spec(None);
    disk_spec.guest_rootfs = Some(GuestRootfs {
        path: PathBuf::new(),
        strategy: Strategy::Disk {
            disk_path: PathBuf::new(),
            device_path: None,
        },
        kernel: None,
        initrd: None,
        env: Vec::new(),
    });
    let disk_err = build_config_with(
        &disk_spec,
        BuiltinBootAssets::new(Some(BUILTIN_KERNEL), Some(BUILTIN_INITRAMFS)),
    )
    .unwrap_err();
    assert!(
        matches!(&disk_err, BoxliteError::Unsupported(msg) if msg.contains("disk rootfs")),
        "unexpected disk rootfs error: {disk_err:?}"
    );
}

#[test]
fn build_config_explicit_kernel_overrides_builtin_slices() {
    static BUILTIN_KERNEL: &[u8] = b"\x7fELF-builtin-kernel";
    static BUILTIN_INITRAMFS: &[u8] = b"070701-builtin-initramfs";

    let test_box = TestBox::new();
    let explicit_kernel = test_box.stage_kernel(&fake_kernel(), Some(b"070701-custom"));
    let mut spec = test_box.spec(Some(explicit_kernel.clone()));
    spec.guest_rootfs = None;

    let config = build_config_with(
        &spec,
        BuiltinBootAssets::new(Some(BUILTIN_KERNEL), Some(BUILTIN_INITRAMFS)),
    )
    .unwrap();
    assert_eq!(config.kernel, BootBlob::Path(explicit_kernel.path));
    assert_eq!(
        config.initramfs,
        explicit_kernel.initramfs.map(BootBlob::Path)
    );
    assert!(config.cmdline.starts_with(CONSOLE_CMDLINE));
    assert!(!config.cmdline.contains("rdinit="));
}

#[test]
fn native_engine_forwards_builtin_boot_assets_to_vm_instance() {
    static BUILTIN_KERNEL: &[u8] = b"\x7fELF-builtin-kernel";
    static BUILTIN_INITRAMFS: &[u8] = b"070701-builtin-initramfs";

    let test_box = TestBox::new();
    let mut spec = test_box.spec(None);
    spec.guest_rootfs = None;

    let missing = Native::new(VmmConfig::default())
        .unwrap()
        .create(test_box.spec(None))
        .err()
        .expect("missing built-in kernel must fail");
    assert!(matches!(missing, BoxliteError::Engine(_)), "{missing:?}");

    let options = VmmConfig::default().with_builtin_boot_assets(BuiltinBootAssets::new(
        Some(BUILTIN_KERNEL),
        Some(BUILTIN_INITRAMFS),
    ));
    assert!(Native::new(options).unwrap().create(spec).is_ok());
}

#[test]
fn diskless_builtin_initramfs_builds_config_and_rdinit_cmdline() {
    static BUILTIN_INITRAMFS: &[u8] = b"070701-builtin-initramfs";

    let test_box = TestBox::new();
    let kernel = test_box.stage_kernel(&fake_kernel(), None);

    let mut spec = test_box.spec(Some(kernel));
    spec.fs_shares
        .add("BoxLiteShared", PathBuf::from("/shared"), false);
    spec.block_devices.add(BlockDevice {
        block_id: "vda".to_string(),
        disk_path: PathBuf::from("/disks/disk.qcow2"),
        read_only: false,
        format: DiskFormat::Qcow2,
    });
    spec.guest_rootfs = None;
    spec.guest_entrypoint = Entrypoint {
        executable: "/boxlite/bin/boxlite-guest".to_string(),
        args: vec![
            "--listen".to_string(),
            "unix:///tmp/bl/box.sock".to_string(),
            "--notify".to_string(),
            "unix:///tmp/bl/ready.sock".to_string(),
        ],
        env: vec![("RUST_LOG".to_string(), "info".to_string())],
    };

    assert!(unsupported_requests(&spec).is_empty());

    // Without custom kernel.initramfs, build_config_with uses the embedded slice and attaches only vda.
    let config =
        build_config_with(&spec, BuiltinBootAssets::new(None, Some(BUILTIN_INITRAMFS))).unwrap();
    assert_eq!(config.initramfs, Some(BootBlob::Bytes(BUILTIN_INITRAMFS)));
    assert_eq!(config.disks.len(), 1);
    assert_eq!(config.disks[0].block_id, "vda");

    // Default cmdline omits root= and uses rdinit= for built-in initramfs.
    let cmdline = build_cmdline(&spec, None);
    assert!(!cmdline.contains("root="), "{cmdline}");
    assert_eq!(
        cmdline,
        "console=hvc0 panic=-1 reboot=k quiet no_timer_check 8250.nr_uarts=0 clocksource=kvm-clock \
         page_reporting.page_reporting_order=6 \
         rdinit=/boxlite/bin/boxlite-guest \"RUST_LOG=info\" \
         -- --listen vsock://2695 --notify vsock://2696"
    );

    // Custom cmdline rdinit= overrides the default rdinit parameter.
    let custom_rdinit = build_cmdline(&spec, Some("console=hvc0 rdinit=/custom/init"));
    assert!(!custom_rdinit.contains("root="), "{custom_rdinit}");
    assert!(
        !custom_rdinit.contains("rdinit=/boxlite/bin/boxlite-guest"),
        "{custom_rdinit}"
    );
    assert!(
        custom_rdinit.contains("rdinit=/custom/init"),
        "{custom_rdinit}"
    );

    // Explicit kernel.initramfs takes precedence over built-in initramfs and
    // does not force a default rdinit=, letting the archive's /init run unless
    // the custom cmdline explicitly declares rdinit=.
    let kernel_with_custom_initramfs = test_box.stage_kernel(&fake_kernel(), Some(b"070701"));
    let expected_custom = kernel_with_custom_initramfs
        .initramfs
        .clone()
        .map(BootBlob::Path);
    spec.kernel = Some(kernel_with_custom_initramfs);
    let config_with_override =
        build_config_with(&spec, BuiltinBootAssets::new(None, Some(BUILTIN_INITRAMFS))).unwrap();
    assert_eq!(config_with_override.initramfs, expected_custom);
    assert!(
        !config_with_override.cmdline.contains("root="),
        "{}",
        config_with_override.cmdline
    );
    assert!(
        !config_with_override.cmdline.contains("rdinit="),
        "custom kernel.initramfs should not force default rdinit=: {}",
        config_with_override.cmdline
    );
    let custom_initramfs_with_rdinit = build_cmdline(&spec, Some("console=hvc0 rdinit=/custom"));
    assert!(
        !custom_initramfs_with_rdinit.contains("root="),
        "{custom_initramfs_with_rdinit}"
    );
    assert!(
        custom_initramfs_with_rdinit.contains("rdinit=/custom"),
        "{custom_initramfs_with_rdinit}"
    );
    assert!(
        !custom_initramfs_with_rdinit.contains("rdinit=/boxlite/bin/boxlite-guest"),
        "{custom_initramfs_with_rdinit}"
    );
}

#[test]
fn diskless_initramfs_filters_rdinit_env_and_splits_custom_init_args() {
    let test_box = TestBox::new();
    let kernel = test_box.stage_kernel(&fake_kernel(), None);
    let mut spec = test_box.spec(Some(kernel));
    spec.guest_rootfs = None;
    spec.guest_entrypoint = Entrypoint {
        executable: "/boxlite/bin/boxlite-guest".to_string(),
        args: vec![
            "--listen".to_string(),
            "unix:///tmp/bl/box.sock".to_string(),
            "--notify".to_string(),
            "unix:///tmp/bl/ready.sock".to_string(),
        ],
        env: vec![
            ("rdinit".to_string(), "/evil".to_string()),
            ("RUST_LOG".to_string(), "info".to_string()),
        ],
    };

    // Env key `rdinit` is stripped so it cannot override PID 1 via rdinit_setup.
    let cmdline = build_cmdline(&spec, None);
    assert!(
        !cmdline.contains("rdinit=/evil"),
        "env rdinit must be filtered out: {cmdline}"
    );
    assert_eq!(
        cmdline,
        "console=hvc0 panic=-1 reboot=k quiet no_timer_check 8250.nr_uarts=0 clocksource=kvm-clock \
         page_reporting.page_reporting_order=6 \
         rdinit=/boxlite/bin/boxlite-guest \"RUST_LOG=info\" \
         -- --listen vsock://2695 --notify vsock://2696"
    );

    // Custom cmdline `-- --extra` keeps kernel params and env before `--`,
    // and places `--extra` and guest args together after a single `--`.
    let split = build_cmdline(&spec, Some("console=hvc0 panic=-1 -- --extra"));
    assert_eq!(
        split,
        "console=hvc0 panic=-1 rdinit=/boxlite/bin/boxlite-guest \
         \"RUST_LOG=info\" -- --extra --listen vsock://2695 --notify vsock://2696"
    );
}

#[test]
fn malformed_env_keys_are_skipped_from_cmdline() {
    let test_box = TestBox::new();
    let kernel = test_box.stage_kernel(&fake_kernel(), None);
    let mut spec = test_box.spec(Some(kernel));
    spec.guest_rootfs = None;
    spec.guest_entrypoint = Entrypoint {
        executable: "/boxlite/bin/boxlite-guest".to_string(),
        args: vec![
            "--listen".to_string(),
            "unix:///tmp/bl/box.sock".to_string(),
            "--notify".to_string(),
            "unix:///tmp/bl/ready.sock".to_string(),
        ],
        env: vec![
            ("rdinit=/missing".to_string(), "x".to_string()),
            ("".to_string(), "v".to_string()),
            ("RUST_LOG".to_string(), "info".to_string()),
        ],
    };

    let cmdline = build_cmdline(&spec, None);
    assert!(
        !cmdline.contains("rdinit=/missing"),
        "env key containing '=' must be skipped: {cmdline}"
    );
    assert!(
        !cmdline.contains("\"=v\""),
        "empty env key must be skipped: {cmdline}"
    );
    assert_eq!(
        cmdline,
        "console=hvc0 panic=-1 reboot=k quiet no_timer_check 8250.nr_uarts=0 clocksource=kvm-clock \
         page_reporting.page_reporting_order=6 \
         rdinit=/boxlite/bin/boxlite-guest \"RUST_LOG=info\" \
         -- --listen vsock://2695 --notify vsock://2696"
    );
}

#[test]
fn custom_cmdline_only_splits_on_ascii_kernel_whitespace() {
    let test_box = TestBox::new();
    let kernel = test_box.stage_kernel(&fake_kernel(), None);
    let mut spec = test_box.spec(Some(kernel));
    spec.guest_rootfs = None;
    spec.guest_entrypoint = Entrypoint {
        executable: "/boxlite/bin/boxlite-guest".to_string(),
        args: Vec::new(),
        env: vec![("FOO".to_string(), "env".to_string())],
    };

    // Unicode EM SPACE (U+2003) is not a Linux kernel separator: it must not
    // split `--` into init args or be trimmed away before VMM ASCII validation.
    let unicode = "\u{2003}FOO=a\u{2003}--\u{2003}b\u{2003}";
    let cmdline = build_cmdline(&spec, Some(unicode));
    assert_eq!(
        cmdline,
        "\u{2003}FOO=a\u{2003}--\u{2003}b\u{2003} rdinit=/boxlite/bin/boxlite-guest \"FOO=env\""
    );

    // ASCII whitespace still splits `--` and trims surrounding separators.
    let ascii = "\tFOO=a\t--\tb\r\n";
    let split = build_cmdline(&spec, Some(ascii));
    assert_eq!(split, "FOO=a rdinit=/boxlite/bin/boxlite-guest -- b");
}

#[test]
fn host_causes_and_configuration_bounds_map_to_typed_errors() {
    let unsupported_host = boxlite_vmm::Error::from(boxlite_hypervisor::Error::CreateVm(
        io::Error::from(io::ErrorKind::Unsupported),
    ));
    assert!(matches!(
        map_vmm_error(unsupported_host),
        BoxliteError::Unsupported(_)
    ));

    let denied_host = boxlite_vmm::Error::from(boxlite_hypervisor::Error::CreateVm(
        io::Error::from(io::ErrorKind::PermissionDenied),
    ));
    assert!(matches!(
        map_vmm_error(denied_host),
        BoxliteError::Unsupported(_)
    ));

    assert!(matches!(
        map_vmm_error(boxlite_vmm::Error::InvalidVcpuCount(0)),
        BoxliteError::InvalidArgument(_)
    ));
    assert!(matches!(
        map_vmm_error(boxlite_vmm::Error::GuestMemoryAddressLimit {
            memory_mib: 65_536,
            end: 1 << 40,
            limit_end: 1 << 39,
            limit: "guest physical address limit",
        }),
        BoxliteError::InvalidArgument(_)
    ));
    assert!(matches!(
        map_vmm_error(boxlite_vmm::Error::HostMemoryCapability(io::Error::from(
            io::ErrorKind::Unsupported,
        ))),
        BoxliteError::Unsupported(_)
    ));
    assert!(matches!(
        map_vmm_error(boxlite_vmm::Error::HostMemoryCapability(io::Error::other(
            "host capability query failed",
        ))),
        BoxliteError::Engine(_)
    ));

    let other_host = boxlite_vmm::Error::from(boxlite_hypervisor::Error::CreateVm(
        io::Error::from(io::ErrorKind::Other),
    ));
    let error = map_vmm_error(other_host);
    assert!(
        matches!(&error, BoxliteError::Engine(message) if message.contains(": ")),
        "the cause chain is kept: {error:?}"
    );
}

#[test]
fn native_control_maps_vm_status_and_control_errors() {
    use crate::vmm::{VmStatus, VmmError};
    use boxlite_vmm::{ControlReason, Error, VmStatus as NativeStatus};

    assert_eq!(map_vm_status(NativeStatus::Created), VmStatus::Created);
    assert_eq!(map_vm_status(NativeStatus::Running), VmStatus::Running);
    assert_eq!(map_vm_status(NativeStatus::Pausing), VmStatus::Pausing);
    assert_eq!(map_vm_status(NativeStatus::Paused), VmStatus::Paused);
    assert_eq!(map_vm_status(NativeStatus::Stopping), VmStatus::Stopping);
    assert_eq!(map_vm_status(NativeStatus::Exited), VmStatus::Exited);

    for reason in [ControlReason::Unsupported, ControlReason::UnsupportedDevice] {
        assert!(matches!(
            map_control_error(Error::Control {
                operation: "request_pause",
                reason,
            }),
            VmmError::Unsupported("request_pause")
        ));
    }
    assert!(matches!(
        map_control_error(Error::Control {
            operation: "wait_paused",
            reason: ControlReason::DeadlineTimeout,
        }),
        VmmError::Io(error) if error.kind() == io::ErrorKind::TimedOut
    ));
    assert!(matches!(
        map_control_error(Error::Control {
            operation: "pause",
            reason: ControlReason::PauseCancelled,
        }),
        VmmError::PauseCancelled(ref message)
            if message.contains("pause") && message.contains("cancelled")
    ));
    for reason in [ControlReason::InvalidState, ControlReason::TerminalOutcome] {
        assert!(matches!(
            map_control_error(Error::Control {
                operation: "resume",
                reason,
            }),
            VmmError::Runtime(BoxliteError::InvalidState(_))
        ));
    }
    assert!(matches!(
        map_control_error(Error::InvalidVcpuCount(0)),
        VmmError::Runtime(BoxliteError::InvalidArgument(_))
    ));
}

#[tokio::test]
#[ignore = "requires Linux x86_64 with /dev/kvm, VMM_KERNEL and a boxlite-shim built with native"]
async fn boots_the_m1_initramfs_through_the_shim() {
    let test_box = TestBox::new();
    let kernel = fs::read(std::env::var_os("VMM_KERNEL").expect("set VMM_KERNEL")).unwrap();
    let prepared = test_box.stage_kernel(&kernel, Some(&m1_initramfs::m1_archive()));
    let spec = test_box.spec(Some(prepared));

    let exit = test_box.run_shim(&spec).await;

    let console = test_box.console();
    assert_eq!(exit, ProcessExit::Code(0), "console:\n{console}");
    assert!(
        console
            .lines()
            .any(|line| line.trim() == m1_initramfs::M1_MARKER),
        "console:\n{console}"
    );
    assert!(
        ExitInfo::from_file(&test_box.layout.exit_file_path()).is_none(),
        "the shim wrote an exit record: {:?}",
        fs::read_to_string(test_box.layout.exit_file_path())
    );
}

#[tokio::test]
#[ignore = "requires Linux x86_64 with /dev/kvm and a boxlite-shim built with native"]
async fn reports_an_unsupported_request_through_the_exit_file() {
    let test_box = TestBox::new();
    let generation = test_box.layout.boot_dir();
    fs::create_dir_all(&generation).unwrap();
    let path = generation.join("bzImage");
    fs::write(&path, b"MZ").unwrap();
    let kernel = PreparedKernel::new(path, KernelFormat::ImageGz, None, None).unwrap();
    let spec = runtime_like_spec(&test_box, Some(kernel));

    let exit = test_box.run_shim(&spec).await;

    assert_ne!(exit, ProcessExit::Code(0));
    match ExitInfo::from_file(&test_box.layout.exit_file_path()) {
        Some(ExitInfo::Error {
            message,
            error_kind,
            ..
        }) => {
            assert_eq!(error_kind, ExitErrorKind::Unsupported);
            assert!(message.contains("non-ELF kernels"), "{message}");
        }
        other => panic!("expected an Unsupported exit record, got {other:?}"),
    }
}

#[tokio::test]
#[ignore = "requires Linux x86_64 with /dev/kvm, VMM_KERNEL, VMM_DISK_GROW_INIT and a boxlite-shim built with native"]
async fn grows_a_disk_through_the_shim_control_socket() {
    use crate::vmm::vmm_socket::{ControlError, ControlOp, ControlReply, exchange};

    let test_box = TestBox::new();
    let kernel = fs::read(std::env::var_os("VMM_KERNEL").expect("set VMM_KERNEL")).unwrap();
    let init =
        fs::read(std::env::var_os("VMM_DISK_GROW_INIT").expect("set VMM_DISK_GROW_INIT")).unwrap();
    let archive = m1_initramfs::newc_archive("init", &init);
    let prepared = test_box.stage_kernel(&kernel, Some(&archive));
    // The container disk path is one the jail grants read-write; the test
    // serves a raw image there.
    fs::create_dir_all(test_box.layout.disks_dir()).unwrap();
    let disk = test_box.layout.disk_path();
    fs::File::create(&disk).unwrap().set_len(1 << 20).unwrap();
    let mut spec = test_box.spec(Some(prepared));
    spec.block_devices.add(BlockDevice {
        block_id: "vda".to_string(),
        disk_path: disk.clone(),
        read_only: false,
        format: DiskFormat::Raw,
    });

    let mut options = BoxOptions::default();
    options.advanced.security.resource_limits.max_file_size = Some(32 << 20);
    let mut controller = ShimController::new(
        find_binary("boxlite-shim").unwrap(),
        VmmKind::Native,
        test_box.box_id.clone(),
        options,
        test_box.layout.clone(),
    )
    .unwrap();
    let handler = controller.start(&spec).await.unwrap();
    let started = std::time::Instant::now();
    while !test_box.console().contains("GROW_BEFORE") {
        assert!(
            started.elapsed() < SHIM_TIMEOUT && handler.is_running(),
            "console:\n{}\nexit: {:?}",
            test_box.console(),
            fs::read_to_string(test_box.layout.exit_file_path())
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let path = test_box.layout.sockets().vmm_sock();
    let request_growth = |bytes| {
        let path = path.clone();
        tokio::task::spawn_blocking(move || {
            exchange(
                &path,
                ControlOp::ResizeDisk {
                    block_id: "vda".into(),
                    bytes,
                },
                None,
                Duration::from_secs(15),
            )
            .unwrap()
        })
    };
    let oversized = request_growth(64 << 20).await.unwrap();
    assert!(
        matches!(&oversized, Err(ControlError::Failed(message)) if message.contains("RLIMIT_FSIZE")),
        "over-limit growth: {oversized:?}"
    );
    assert_eq!(fs::metadata(&disk).unwrap().len(), 1 << 20);
    let reply = request_growth(2 << 20).await.unwrap();
    let exit = tokio::time::timeout(
        SHIM_TIMEOUT,
        ProcessMonitor::new(handler.pid()).wait_for_exit(),
    )
    .await
    .expect("the shim exits within the timeout");

    let console = test_box.console();
    assert_eq!(
        reply,
        Ok(ControlReply::DiskSize(2 << 20)),
        "console:\n{console}"
    );
    assert_eq!(exit, ProcessExit::Code(0), "console:\n{console}");
    assert!(console.contains("GROW_AFTER 4096"), "console:\n{console}");
    assert_eq!(fs::metadata(&disk).unwrap().len(), 2 << 20);
}

#[tokio::test]
#[ignore = "requires Linux x86_64 with /dev/kvm, VMM_KERNEL, VMM_DISK_GROW_INIT and a boxlite-shim built with native"]
async fn pauses_and_resumes_through_the_shim_control_socket() {
    use crate::vmm::vmm_socket::{
        ControlError, ControlOp, ControlReply, VmCommand, VmReply, exchange,
    };

    let test_box = TestBox::new();
    let kernel = fs::read(std::env::var_os("VMM_KERNEL").expect("set VMM_KERNEL")).unwrap();
    let init =
        fs::read(std::env::var_os("VMM_DISK_GROW_INIT").expect("set VMM_DISK_GROW_INIT")).unwrap();
    let archive = m1_initramfs::newc_archive("init", &init);
    let prepared = test_box.stage_kernel(&kernel, Some(&archive));
    fs::create_dir_all(test_box.layout.disks_dir()).unwrap();
    let disk = test_box.layout.disk_path();
    fs::File::create(&disk).unwrap().set_len(1 << 20).unwrap();
    let mut spec = test_box.spec(Some(prepared));
    spec.block_devices.add(BlockDevice {
        block_id: "vda".to_string(),
        disk_path: disk,
        read_only: false,
        format: DiskFormat::Raw,
    });

    let mut controller = ShimController::new(
        find_binary("boxlite-shim").unwrap(),
        VmmKind::Native,
        test_box.box_id.clone(),
        BoxOptions::default(),
        test_box.layout.clone(),
    )
    .unwrap();
    let handler = controller.start(&spec).await.unwrap();
    let started = std::time::Instant::now();
    while !test_box.console().contains("GROW_BEFORE") {
        assert!(
            started.elapsed() < SHIM_TIMEOUT && handler.is_running(),
            "console:\n{}\nexit: {:?}",
            test_box.console(),
            fs::read_to_string(test_box.layout.exit_file_path())
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let path = test_box.layout.sockets().vmm_sock();
    let send = |op| {
        let path = path.clone();
        tokio::task::spawn_blocking(move || {
            exchange(&path, op, None, Duration::from_secs(15)).unwrap()
        })
    };
    assert_eq!(
        send(ControlOp::Vm {
            command: VmCommand::Pause,
        })
        .await
        .unwrap(),
        Ok(ControlReply::Vm(VmReply::Paused))
    );
    assert!(matches!(
        send(ControlOp::Vm {
            command: VmCommand::Pause,
        })
        .await
        .unwrap(),
        Err(ControlError::InvalidState(_))
    ));
    assert_eq!(
        send(ControlOp::Vm {
            command: VmCommand::Resume,
        })
        .await
        .unwrap(),
        Ok(ControlReply::Vm(VmReply::Resumed))
    );
    assert_eq!(
        send(ControlOp::Vm {
            command: VmCommand::Stop,
        })
        .await
        .unwrap(),
        Ok(ControlReply::Vm(VmReply::StopRequested))
    );
    let exit = tokio::time::timeout(
        SHIM_TIMEOUT,
        ProcessMonitor::new(handler.pid()).wait_for_exit(),
    )
    .await
    .expect("the shim exits within the timeout");
    assert_eq!(
        exit,
        ProcessExit::Code(0),
        "console:\n{}",
        test_box.console()
    );
}

#[tokio::test]
#[ignore = "requires Linux x86_64 KVM, VMM_KERNEL, VMM_HOTPLUG_INIT and the native shim"]
async fn changes_a_memory_target_through_the_shim_control_socket() {
    use futures::FutureExt;

    use crate::vmm::vmm_socket::{
        ControlError, ControlOp, ControlReply, MemoryObservation, exchange,
    };

    let test_box = TestBox::new();
    let kernel = fs::read(std::env::var_os("VMM_KERNEL").expect("set VMM_KERNEL")).unwrap();
    let init =
        fs::read(std::env::var_os("VMM_HOTPLUG_INIT").expect("set VMM_HOTPLUG_INIT")).unwrap();
    let archive = m1_initramfs::newc_archive("init", &init);
    let prepared = test_box.stage_kernel(&kernel, Some(&archive));
    let mut spec = test_box.spec(Some(prepared));
    spec.guest_entrypoint.args.push("--hotplug-test".into());
    spec.memory_mib = Some(512);
    spec.hotplug_mib = 1024;

    let mut controller = ShimController::new(
        find_binary("boxlite-shim").unwrap(),
        VmmKind::Native,
        test_box.box_id.clone(),
        BoxOptions::default(),
        test_box.layout.clone(),
    )
    .unwrap();
    let mut handler = controller.start(&spec).await.unwrap();
    let scenario = std::panic::AssertUnwindSafe(async {
        let wait_for_marker = async |marker: &str| {
            tokio::time::timeout(SHIM_TIMEOUT, async {
                while !test_box.console().contains(marker) {
                    assert!(handler.is_running(), "shim exited: {}", test_box.console());
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("missing {marker}: {}", test_box.console()));
        };
        let path = test_box.layout.sockets().vmm_sock();
        let request = async |target_mib| {
            let path = path.clone();
            tokio::task::spawn_blocking(move || {
                exchange(
                    &path,
                    ControlOp::Memory { target_mib },
                    None,
                    Duration::from_secs(15),
                )
                .unwrap()
            })
            .await
            .unwrap()
        };

        wait_for_marker("HOTPLUG_BASE").await;
        assert!(matches!(
            request(Some(1152)).await,
            Err(ControlError::InvalidInput(_))
        ));
        assert_eq!(
            request(None).await,
            Ok(ControlReply::Memory(MemoryObservation {
                requested_mib: 0,
                plugged_mib: 0,
                mapped_mib: 0,
                retained_empty_mib: 0,
            }))
        );
        assert_eq!(
            request(Some(1024)).await,
            Ok(ControlReply::MemoryTargetPublished)
        );
        wait_for_marker("HOTPLUG_USED").await;
        assert_eq!(
            request(None).await,
            Ok(ControlReply::Memory(MemoryObservation {
                requested_mib: 1024,
                plugged_mib: 1024,
                mapped_mib: 1024,
                retained_empty_mib: 0,
            }))
        );
        assert_eq!(
            request(Some(256)).await,
            Ok(ControlReply::MemoryTargetPublished)
        );
        wait_for_marker("HOTPLUG_GUEST_OK").await;
        let shrunk = tokio::time::timeout(SHIM_TIMEOUT, async {
            loop {
                let reply = request(None).await;
                let Ok(ControlReply::Memory(observed)) = reply else {
                    panic!("missing shrink status: {reply:?}");
                };
                if observed.plugged_mib == 256 {
                    break observed;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("guest unplugs memory to 256 MiB");
        assert_eq!(shrunk.requested_mib, 256);
        assert_eq!(shrunk.plugged_mib, 256);
        assert_eq!(shrunk.retained_empty_mib, 0);
        // The remaining blocks may occupy more than two slots.
        assert!((256..=1024).contains(&shrunk.mapped_mib));
        assert!(shrunk.mapped_mib.is_multiple_of(128));

        assert_eq!(
            request(Some(0)).await,
            Ok(ControlReply::MemoryTargetPublished)
        );
        let released = tokio::time::timeout(SHIM_TIMEOUT, async {
            loop {
                let reply = request(None).await;
                let Ok(ControlReply::Memory(observed)) = reply else {
                    panic!("missing hotplug status: {reply:?}");
                };
                if observed.plugged_mib == 0 {
                    break observed;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("guest unplugs the remaining memory");
        assert_eq!(
            released,
            MemoryObservation {
                requested_mib: 0,
                plugged_mib: 0,
                mapped_mib: 0,
                retained_empty_mib: 0,
            }
        );
    })
    .catch_unwind()
    .await;
    handler.stop().unwrap();
    if let Err(panic) = scenario {
        std::panic::resume_unwind(panic);
    }
}
