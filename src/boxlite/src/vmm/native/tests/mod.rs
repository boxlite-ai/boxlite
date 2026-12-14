//! Native engine tests: the spec translation and error mapping without a
//! hypervisor, and two ignored real-kernel boots through `boxlite-shim`.

use std::{fs, io, path::PathBuf, time::Duration};

use boxlite_shared::{BoxTransport, errors::BoxliteError};

use super::engine::{
    build_cmdline, build_config, map_vmm_error, needs_vsock_bridge, unsupported_requests,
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
    BlockDevice, BlockDevices, DiskFormat, Entrypoint, FsShares, InstanceSpec, PreparedKernel, Vmm,
    VmmKind, native::Native,
};

mod guest_boot;
mod m1_initramfs;

#[test]
fn the_public_engine_type_implements_debug() {
    assert_eq!(format!("{:?}", Native), "Native");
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
            guest_rootfs: GuestRootfs {
                path: PathBuf::new(),
                strategy: Strategy::Disk {
                    disk_path: PathBuf::new(),
                    device_path: None,
                },
                kernel: None,
                initrd: None,
                env: Vec::new(),
            },
            network_backend_spec: None,
            network_backend_endpoint: None,
            disable_network: true,
            home_dir: self.home.path().to_path_buf(),
            console_output: Some(self.layout.console_output_path()),
            exit_file: self.layout.exit_file_path(),
            detach: false,
            checkpoint_restore: None,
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
/// bridge and the two disks, and no network.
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
    spec.block_devices.add(BlockDevice {
        block_id: "vdb".to_string(),
        disk_path: PathBuf::from("/bases/guest.ext4"),
        read_only: true,
        format: DiskFormat::Raw,
    });
    spec.guest_rootfs.strategy = Strategy::Disk {
        disk_path: PathBuf::from("/bases/guest.ext4"),
        device_path: Some("/dev/vdb".to_string()),
    };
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

#[test]
fn a_missing_kernel_and_a_virtiofs_root_are_unsupported() {
    let test_box = TestBox::new();
    let mut spec = test_box.spec(None);
    spec.guest_rootfs.strategy = Strategy::Direct;
    spec.nested_virtualization = true;

    let requests = unsupported_requests(&spec);

    assert_eq!(
        requests,
        [
            "booting without advanced.kernel",
            "a virtio-fs root",
            "nested virtualization"
        ]
    );
    let error = Native.create(spec).err().expect("create fails");
    assert!(
        matches!(&error, BoxliteError::Unsupported(message) if message.contains("advanced.kernel")),
        "{error:?}"
    );
}

#[test]
fn pe_gz_kernel_is_unsupported_on_x86_64() {
    let test_box = TestBox::new();
    let generation = test_box.layout.boot_dir();
    fs::create_dir_all(&generation).unwrap();
    let path = generation.join("vmlinuz.pe.gz");
    fs::write(&path, b"MZ").unwrap();
    let kernel = PreparedKernel {
        path,
        format: KernelFormat::PeGz,
        initramfs: None,
        command_line: None,
        load_address: None,
        entry_address: None,
        memory_size: None,
    };

    let spec = test_box.spec(Some(kernel));
    assert_eq!(unsupported_requests(&spec), ["pe-gz kernels"]);
    let error = Native.create(spec).err().expect("create fails");
    assert!(
        matches!(&error, BoxliteError::Unsupported(msg) if msg.contains("pe-gz")),
        "{error:?}"
    );
}

#[test]
fn compressed_elf_and_raw_kernels_map_to_vmm_kernel_format() {
    let test_box = TestBox::new();
    let generation = test_box.layout.boot_dir();
    fs::create_dir_all(&generation).unwrap();
    let initramfs = generation.join("initramfs.cpio");
    fs::write(&initramfs, b"070701").unwrap();

    for (name, format, expected) in [
        (
            "vmlinux.gz",
            KernelFormat::ImageGz,
            boxlite_vmm::KernelFormat::ImageGz,
        ),
        (
            "vmlinux.bz2",
            KernelFormat::ImageBz2,
            boxlite_vmm::KernelFormat::ImageBz2,
        ),
        (
            "vmlinux.zst",
            KernelFormat::ImageZstd,
            boxlite_vmm::KernelFormat::ImageZstd,
        ),
    ] {
        let path = generation.join(name);
        fs::write(&path, b"compressed-stand-in").unwrap();
        let kernel = PreparedKernel::new(path, format, None, None).unwrap();
        let spec = test_box.spec(Some(kernel));
        assert!(unsupported_requests(&spec).is_empty(), "{name}");
        let cfg = build_config(&spec).unwrap();
        assert_eq!(cfg.kernel_format, expected, "{name}");
    }

    let raw_path = generation.join("kernel.raw");
    fs::write(&raw_path, b"flat-binary").unwrap();
    let raw_kernel = PreparedKernel::new(
        raw_path,
        KernelFormat::Raw,
        Some(initramfs),
        Some(CONSOLE_CMDLINE.to_string()),
    )
    .unwrap()
    .with_raw_layout(Some(0x10_0000), Some(0x10_0200), Some(0x80_0000))
    .unwrap();
    let spec = test_box.spec(Some(raw_kernel));
    assert!(unsupported_requests(&spec).is_empty());
    let cfg = build_config(&spec).unwrap();
    assert_eq!(
        cfg.kernel_format,
        boxlite_vmm::KernelFormat::Raw {
            load_address: 0x10_0000,
            entry_address: 0x10_0200,
            memory_size: 0x80_0000,
        }
    );
}

#[test]
fn raw_kernel_missing_layout_subsets_list_exact_missing_fields() {
    use crate::experimental::custom_kernel::KernelOptions;

    let test_box = TestBox::new();
    let generation = test_box.layout.boot_dir();
    fs::create_dir_all(&generation).unwrap();
    let raw_path = generation.join("flat.bin");
    fs::write(&raw_path, b"not-elf-or-compressed").unwrap();

    // Auto resolves this file to Raw as well.
    assert_eq!(
        KernelOptions::new(&raw_path).resolve_format().unwrap(),
        KernelFormat::Raw
    );

    // All 7 non-empty subsets of missing {load_address, entry_address, memory_size}.
    for mask in 1u8..8 {
        let load = (mask & 1 == 0).then_some(0x10_0000);
        let entry = (mask & 2 == 0).then_some(0x10_0000);
        let mem = (mask & 4 == 0).then_some(0x40_0000);
        let kernel = PreparedKernel::new(raw_path.clone(), KernelFormat::Raw, None, None)
            .unwrap()
            .with_raw_layout(load, entry, mem)
            .unwrap();
        let err = build_config(&test_box.spec(Some(kernel))).unwrap_err();
        let BoxliteError::Config(msg) = err else {
            panic!("expected Config error for mask {mask:#b}, got {err:?}");
        };
        for (missing, field) in [
            (load.is_none(), "load_address"),
            (entry.is_none(), "entry_address"),
            (mem.is_none(), "memory_size"),
        ] {
            assert_eq!(
                msg.contains(field),
                missing,
                "mask={mask:#b} field={field} msg={msg}"
            );
        }
    }

    // Raw layout fields are rejected for non-Raw formats.
    let err = KernelOptions::new(&raw_path)
        .with_format(KernelFormat::Elf)
        .with_load_address(0x10_0000)
        .sanitize()
        .unwrap_err();
    assert!(matches!(err, BoxliteError::Config(_)), "{err:?}");
}

#[test]
fn box_options_json_roundtrip_preserves_raw_kernel_layout() {
    use crate::experimental::custom_kernel::{self, KernelOptions};

    let mut options = BoxOptions::default();
    custom_kernel::configure(
        &mut options,
        KernelOptions::new("/opt/kernel.raw")
            .with_format(KernelFormat::Raw)
            .with_load_address(0x10_0000)
            .with_entry_address(0x10_0200)
            .with_memory_size(0x80_0000),
    );
    let json = serde_json::to_string(&options).unwrap();
    let decoded: BoxOptions = serde_json::from_str(&json).unwrap();
    let kernel = decoded.advanced.kernel.unwrap();
    assert_eq!(kernel.load_address, Some(0x10_0000));
    assert_eq!(kernel.entry_address, Some(0x10_0200));
    assert_eq!(kernel.memory_size, Some(0x80_0000));

    // Legacy JSON without raw layout fields still deserializes cleanly.
    let legacy = r#"{"path":"/opt/vmlinux","format":"elf"}"#;
    let decoded_legacy: KernelOptions = serde_json::from_str(legacy).unwrap();
    assert_eq!(decoded_legacy.load_address, None);
    assert_eq!(decoded_legacy.entry_address, None);
    assert_eq!(decoded_legacy.memory_size, None);
}

#[test]
fn box_options_sanitize_enforces_engine_specific_kernel_rules() {
    use crate::experimental::custom_kernel::{self, KernelOptions};

    let dir = tempfile::tempdir().unwrap();
    let raw = dir.path().join("kernel.raw");
    let initramfs = dir.path().join("initramfs.cpio");
    fs::write(&raw, b"flat-raw-kernel").unwrap();
    fs::write(&initramfs, b"070701").unwrap();

    // Default (Libkrun): Raw + cmdline/initramfs fails at sanitize() with Config.
    let mut krun_raw_cmdline = BoxOptions::default();
    custom_kernel::configure(
        &mut krun_raw_cmdline,
        KernelOptions::new(&raw)
            .with_format(KernelFormat::Raw)
            .with_command_line("console=ttyS0"),
    );
    assert!(matches!(
        krun_raw_cmdline.sanitize(),
        Err(BoxliteError::Config(_))
    ));

    // Default (Libkrun): Raw layout fields fail at sanitize() with Unsupported.
    let mut krun_raw_layout = BoxOptions::default();
    custom_kernel::configure(
        &mut krun_raw_layout,
        KernelOptions::new(&raw)
            .with_format(KernelFormat::Raw)
            .with_load_address(0x10_0000)
            .with_entry_address(0x10_0000)
            .with_memory_size(0x40_0000),
    );
    assert!(matches!(
        krun_raw_layout.sanitize(),
        Err(BoxliteError::Unsupported(_))
    ));

    // Native: PeGz fails at sanitize() with Unsupported.
    let mut native_pegz = BoxOptions::default();
    native_pegz.advanced.engine = Some(VmmKind::Native);
    custom_kernel::configure(
        &mut native_pegz,
        KernelOptions::new(&raw).with_format(KernelFormat::PeGz),
    );
    assert!(matches!(
        native_pegz.sanitize(),
        Err(BoxliteError::Unsupported(_))
    ));

    // Native: Raw missing layout fields fails at sanitize() with Config listing missing names.
    let mut native_raw_missing = BoxOptions::default();
    native_raw_missing.advanced.engine = Some(VmmKind::Native);
    custom_kernel::configure(
        &mut native_raw_missing,
        KernelOptions::new(&raw).with_format(KernelFormat::Raw),
    );
    let err = native_raw_missing.sanitize().unwrap_err();
    assert!(
        matches!(&err, BoxliteError::Config(m) if m.contains("load_address") && m.contains("entry_address") && m.contains("memory_size")),
        "{err:?}"
    );

    // Native: Raw with all 3 layout fields + initramfs + cmdline succeeds at sanitize().
    let mut native_raw_ok = BoxOptions::default();
    native_raw_ok.advanced.engine = Some(VmmKind::Native);
    custom_kernel::configure(
        &mut native_raw_ok,
        KernelOptions::new(&raw)
            .with_format(KernelFormat::Raw)
            .with_initramfs(&initramfs)
            .with_command_line("console=hvc0")
            .with_load_address(0x10_0000)
            .with_entry_address(0x10_0000)
            .with_memory_size(0x40_0000),
    );
    native_raw_ok.sanitize().unwrap();
}

#[test]
fn checkpoint_restore_is_unsupported() {
    let test_box = TestBox::new();
    let kernel = test_box.stage_kernel(&fake_kernel(), None);
    let mut spec = test_box.spec(Some(kernel));
    spec.checkpoint_restore = Some(PathBuf::from("/tmp/vmstate.krun"));

    assert_eq!(unsupported_requests(&spec), ["checkpoint restore"]);
    let error = Native.create(spec).err().expect("create fails");
    assert!(
        matches!(&error, BoxliteError::Unsupported(message) if message.contains("checkpoint restore")),
        "{error:?}"
    );
}

#[test]
fn shares_network_and_the_agent_bridge_reach_the_vm_config() {
    let test_box = TestBox::new();
    let kernel = test_box.stage_kernel(&fake_kernel(), None);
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
    assert_eq!(vsock.connect, [(2696, test_box.layout.ready_socket_path())]);
    let network = config.network.unwrap();
    assert_eq!(network.mac, [0x02, 0, 0, 0, 0, 1]);
    assert_eq!(network.path, PathBuf::from("/sockets/net.sock"));
    assert!(config.virtio_console);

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
    let kernel = test_box.stage_kernel(&fake_kernel(), None);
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
fn the_command_line_names_the_root_disk_the_agent_and_its_vsock_ports() {
    let test_box = TestBox::new();
    let spec = runtime_like_spec(&test_box, None);

    assert_eq!(
        build_cmdline(&spec, None),
        "console=hvc0 panic=-1 reboot=k root=/dev/vdb rootfstype=ext4 ro \
         init=/boxlite/bin/boxlite-guest \"RUST_LOG=info\" \
         -- --listen vsock://2695 --notify vsock://2696"
    );
    assert_eq!(
        build_cmdline(&test_box.spec(None), Some("earlycon panic=-1")),
        "earlycon panic=-1 init=/init"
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
    // parameter of its own and mount the wrong root disk.
    assert!(
        !cmdline.contains(" root=/dev/vda "),
        "a value leaked a kernel parameter: {cmdline}"
    );
    // The kernel cannot quote a `"`, so that entry is dropped.
    assert!(!cmdline.contains("BAD="), "{cmdline}");
    assert_eq!(
        cmdline,
        "console=hvc0 panic=-1 reboot=k root=/dev/vdb rootfstype=ext4 ro \
         init=/boxlite/bin/boxlite-guest \"FOO=hello root=/dev/vda\" \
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
    let spec = runtime_like_spec(&test_box, Some(kernel.clone()));

    let config = build_config(&spec).unwrap();

    assert_eq!(config.vcpu_count, 1);
    assert_eq!(config.memory_mib, 256);
    assert_eq!(config.kernel, kernel.path);
    assert_eq!(config.initramfs, kernel.initramfs);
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
                PathBuf::from("/bases/guest.ext4"),
                boxlite_vmm::DiskFormat::Raw,
                true
            ),
        ]
    );
    assert!(config.cmdline.starts_with(CONSOLE_CMDLINE));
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
#[ignore = "requires Linux x86_64 with /dev/kvm, VMM_KERNEL and a boxlite-shim built with native"]
async fn reports_a_missing_kernel_through_the_exit_file() {
    let test_box = TestBox::new();
    let spec = runtime_like_spec(&test_box, None);

    let exit = test_box.run_shim(&spec).await;

    assert_ne!(exit, ProcessExit::Code(0));
    match ExitInfo::from_file(&test_box.layout.exit_file_path()) {
        Some(ExitInfo::Error {
            message,
            error_kind,
            ..
        }) => {
            assert_eq!(error_kind, ExitErrorKind::Unsupported);
            assert!(message.contains("advanced.kernel"), "{message}");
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
