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

impl Drop for TestBox {
    fn drop(&mut self) {
        self.layout.sockets().remove();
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
        deferred: false,
    });
    spec.block_devices.add(BlockDevice {
        block_id: "vdb".to_string(),
        disk_path: PathBuf::from("/bases/guest.ext4"),
        read_only: true,
        format: DiskFormat::Raw,
        deferred: false,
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

    let requests = unsupported_requests(&spec);

    assert_eq!(
        requests,
        ["booting without advanced.kernel", "a virtio-fs root"]
    );
    let error = Native.create(spec).err().expect("create fails");
    assert!(
        matches!(&error, BoxliteError::Unsupported(message)
            if message.contains("advanced.kernel") && message.contains("virtio-fs root")),
        "both causes are reported: {error:?}"
    );
}

#[test]
fn another_engines_spec_is_rejected_before_preparation() {
    let test_box = TestBox::new();
    let kernel = test_box.stage_kernel(&fake_kernel(), None);
    let mut spec = runtime_like_spec(&test_box, Some(kernel));
    spec.engine = VmmKind::Libkrun;

    let error = Native.create(spec).err().expect("create fails");

    assert!(
        matches!(&error, BoxliteError::InvalidArgument(message) if message == "native received a Libkrun spec"),
        "{error:?}"
    );
}

#[test]
fn nested_virtualization_reaches_native_boot() {
    let test_box = TestBox::new();
    let mut spec = runtime_like_spec(&test_box, Some(test_box.stage_kernel(&fake_kernel(), None)));
    assert!(!build_config(&spec).unwrap().nested_virtualization);
    spec.nested_virtualization = true;
    assert!(build_config(&spec).unwrap().nested_virtualization);
    assert!(Native.create(spec).is_ok());
}

#[test]
fn native_create_validates_deferred_disks() {
    let test_box = TestBox::new();
    let kernel = test_box.stage_kernel(&fake_kernel(), None);

    // Read-only deferred disk must be rejected at Native::create.
    let mut ro_spec = runtime_like_spec(&test_box, Some(kernel.clone()));
    ro_spec.block_devices.add(BlockDevice {
        block_id: "vdc".into(),
        disk_path: PathBuf::new(),
        read_only: true,
        format: DiskFormat::Raw,
        deferred: true,
    });
    let err = Native
        .create(ro_spec)
        .err()
        .expect("read-only deferred disk must fail");
    assert!(matches!(err, BoxliteError::InvalidArgument(_)), "{err:?}");

    // Deferred disk with non-empty path must be rejected at Native::create.
    let mut path_spec = runtime_like_spec(&test_box, Some(kernel.clone()));
    path_spec.block_devices.add(BlockDevice {
        block_id: "vdc".into(),
        disk_path: PathBuf::from("/tmp/not-empty.raw"),
        read_only: false,
        format: DiskFormat::Raw,
        deferred: true,
    });
    let err = Native
        .create(path_spec)
        .err()
        .expect("deferred disk with path must fail");
    assert!(matches!(err, BoxliteError::InvalidArgument(_)), "{err:?}");

    // Writable deferred disk with empty path must succeed.
    let mut ok_spec = runtime_like_spec(&test_box, Some(kernel));
    ok_spec.block_devices.add(BlockDevice {
        block_id: "vdc".into(),
        disk_path: PathBuf::new(),
        read_only: false,
        format: DiskFormat::Raw,
        deferred: true,
    });
    let cfg = build_config(&ok_spec).unwrap();
    assert!(cfg.disks.iter().any(|d| d.block_id == "vdc" && d.deferred));
    assert!(Native.create(ok_spec).is_ok());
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
        deferred: false,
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
                &[],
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
async fn attaches_a_deferred_disk_through_the_shim_control_socket() {
    use std::os::unix::fs::symlink;

    use crate::disk::{BackingFormat, Qcow2Helper};
    use crate::vmm::vmm_socket::{ControlError, ControlOp, exchange};
    use crate::vmm::{VmHandle, VmmError};

    const DISK_BYTES: u64 = 1 << 20;

    assert!(
        crate::jailer::is_bwrap_available(),
        "bwrap must be available so jailer FD-passthrough isolation is genuinely exercised"
    );

    let test_box = TestBox::new();
    let kernel = fs::read(std::env::var_os("VMM_KERNEL").expect("set VMM_KERNEL")).unwrap();
    let init =
        fs::read(std::env::var_os("VMM_DISK_GROW_INIT").expect("set VMM_DISK_GROW_INIT")).unwrap();
    let archive = m1_initramfs::newc_archive("init", &init);
    let prepared = test_box.stage_kernel(&kernel, Some(&archive));

    let mut spec = test_box.spec(Some(prepared));
    spec.block_devices.add(BlockDevice {
        block_id: "vda".to_string(),
        disk_path: PathBuf::new(),
        read_only: false,
        format: DiskFormat::Raw,
        deferred: true,
    });

    let controller = ShimController::new(
        find_binary("boxlite-shim").unwrap(),
        VmmKind::Native,
        test_box.box_id.clone(),
        BoxOptions::default(),
        test_box.layout.clone(),
    )
    .unwrap();
    let vm = VmHandle::start(&controller, spec).await.unwrap();
    let pid = vm.pid();

    let outcome: Result<(u64, ProcessExit), String> = async {
        let started = std::time::Instant::now();
        while !test_box.console().contains("GROW_BEFORE 0") {
            if started.elapsed() >= SHIM_TIMEOUT || !vm.is_running() {
                return Err(format!(
                    "guest did not reach GROW_BEFORE 0\nconsole:\n{}\nexit: {:?}",
                    test_box.console(),
                    fs::read_to_string(test_box.layout.exit_file_path())
                ));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // Place all candidate disk images completely outside the jailer's authorized directory.
        let outside = tempfile::TempDir::new_in("/tmp").map_err(|e| e.to_string())?;
        let backing_path = outside.path().join("backing.raw");
        fs::File::create(&backing_path)
            .and_then(|f| f.set_len(DISK_BYTES))
            .map_err(|e| e.to_string())?;
        let overlay_path = outside.path().join("overlay.qcow2");
        Qcow2Helper::create_cow_child_disk(
            &backing_path,
            BackingFormat::Raw,
            &overlay_path,
            DISK_BYTES,
        )
        .map_err(|e| e.to_string())?
        .leak();

        // Negative 1: missing path -> Io(NotFound).
        let missing_err = vm
            .attach_disk(
                "vda",
                &outside.path().join("missing.raw"),
                DiskFormat::Raw,
                Duration::from_secs(5),
            )
            .await
            .err()
            .ok_or_else(|| "expected Io(NotFound), got Ok".to_string())?;
        if !matches!(&missing_err, VmmError::Io(e) if e.kind() == io::ErrorKind::NotFound) {
            return Err(format!("expected Io(NotFound), got {missing_err:?}"));
        }

        // Negative 2: symlink target rejected by O_NOFOLLOW (ELOOP).
        let symlink_path = outside.path().join("link.raw");
        symlink(&backing_path, &symlink_path).map_err(|e| e.to_string())?;
        let symlink_err = vm
            .attach_disk(
                "vda",
                &symlink_path,
                DiskFormat::Raw,
                Duration::from_secs(5),
            )
            .await
            .err()
            .ok_or_else(|| "expected O_NOFOLLOW ELOOP, got Ok".to_string())?;
        if !matches!(&symlink_err, VmmError::Io(e) if e.raw_os_error() == Some(libc::ELOOP)) {
            return Err(format!("expected O_NOFOLLOW ELOOP, got {symlink_err:?}"));
        }

        // Negative 3: 9-layer qcow2 chain exceeds MAX_ANCILLARY_FDS (8) -> Runtime(InvalidArgument).
        let mut prev_path = outside.path().join("deep-0.raw");
        fs::File::create(&prev_path)
            .and_then(|f| f.set_len(DISK_BYTES))
            .map_err(|e| e.to_string())?;
        for depth in 1..=8 {
            let next_path = outside.path().join(format!("deep-{depth}.qcow2"));
            let backing_fmt = if depth == 1 {
                BackingFormat::Raw
            } else {
                BackingFormat::Qcow2
            };
            Qcow2Helper::create_cow_child_disk(&prev_path, backing_fmt, &next_path, DISK_BYTES)
                .map_err(|e| e.to_string())?
                .leak();
            prev_path = next_path;
        }
        let deep_err = vm
            .attach_disk("vda", &prev_path, DiskFormat::Qcow2, Duration::from_secs(5))
            .await
            .err()
            .ok_or_else(|| "expected Runtime(InvalidArgument) for 9-layer chain".to_string())?;
        if !matches!(
            &deep_err,
            VmmError::Runtime(BoxliteError::InvalidArgument(_))
        ) {
            return Err(format!(
                "expected Runtime(InvalidArgument) for 9-layer chain, got {deep_err:?}"
            ));
        }

        // Negative 4: malformed qcow2 chain -> Runtime(InvalidArgument).
        let corrupt_path = outside.path().join("corrupt.qcow2");
        fs::write(&corrupt_path, b"not-a-valid-qcow2-header").map_err(|e| e.to_string())?;
        let corrupt_err = vm
            .attach_disk(
                "vda",
                &corrupt_path,
                DiskFormat::Qcow2,
                Duration::from_secs(5),
            )
            .await
            .err()
            .ok_or_else(|| "expected Runtime(InvalidArgument) for corrupt qcow2".to_string())?;
        if !matches!(
            &corrupt_err,
            VmmError::Runtime(BoxliteError::InvalidArgument(_))
        ) {
            return Err(format!(
                "expected Runtime(InvalidArgument) for corrupt qcow2, got {corrupt_err:?}"
            ));
        }

        // Negative 5: qcow2 without backing FD sent directly over vmm.sock -> DenyImplicitOpenGate.
        let vmm_sock = test_box.layout.sockets().vmm_sock();
        let overlay_only = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&overlay_path)
            .map_err(|e| e.to_string())?;
        let missing_backing_reply = tokio::task::spawn_blocking(move || {
            exchange(
                &vmm_sock,
                ControlOp::AttachDisk {
                    block_id: "vda".into(),
                    formats: vec![DiskFormat::Qcow2],
                },
                &[overlay_only],
                Duration::from_secs(10),
            )
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
        if !matches!(missing_backing_reply, Err(ControlError::InvalidInput(_))) {
            return Err(format!(
                "expected DenyImplicitOpenGate InvalidInput, got {missing_backing_reply:?}"
            ));
        }

        // Positive: attach qcow2->raw outside jailer dir and wait for guest reboot.
        let attached = vm
            .attach_disk(
                "vda",
                &overlay_path,
                DiskFormat::Qcow2,
                Duration::from_secs(15),
            )
            .await
            .map_err(|e| format!("attach_disk failed: {e:?}"))?;
        let exit = tokio::time::timeout(SHIM_TIMEOUT, ProcessMonitor::new(pid).wait_for_exit())
            .await
            .map_err(|_| {
                format!(
                    "shim did not exit cleanly\nconsole:\n{}",
                    test_box.console()
                )
            })?;
        Ok((attached, exit))
    }
    .await;

    if outcome.is_err() {
        let _ = vm.stop().await;
        let _ = tokio::time::timeout(SHIM_TIMEOUT, ProcessMonitor::new(pid).wait_for_exit()).await;
    }

    let console = test_box.console();
    let (attached, exit) = outcome.unwrap_or_else(|e| panic!("{e}\nconsole:\n{console}"));
    assert_eq!(attached, DISK_BYTES, "console:\n{console}");
    assert_eq!(exit, ProcessExit::Code(0), "console:\n{console}");
    assert!(console.contains("GROW_BEFORE 0"), "console:\n{console}");
    assert!(console.contains("GROW_AFTER 2048"), "console:\n{console}");
    assert!(console.contains("GROW_OK"), "console:\n{console}");
}

#[tokio::test]
#[ignore = "requires Linux x86_64 with /dev/kvm, VMM_KERNEL, VMM_GUEST and a boxlite-shim built with native"]
async fn guest_container_init_waits_for_deferred_disk_and_mounts_ext4() {
    use std::os::unix::fs::PermissionsExt;

    use boxlite_shared::{ContainerResources, GuestInitRequest};

    use crate::images::ContainerImageConfig;
    use crate::portal::GuestSession;
    use crate::portal::interfaces::container::ContainerAdvancedConfig;
    use crate::portal::interfaces::{ContainerInitConfig, ContainerRootfsInitConfig};
    use crate::runtime::advanced_options::AdvancedBoxOptions;
    use crate::vmm::{VmHandle, VmmError};

    const INIT_RPC_TIMEOUT: Duration = Duration::from_secs(30);

    async fn stop_and_reap(vm: &VmHandle) {
        let pid = vm.pid();
        let _ = vm.stop().await;
        let _ = tokio::time::timeout(SHIM_TIMEOUT, ProcessMonitor::new(pid).wait_for_exit()).await;
    }

    fn build_guest_ext4(test_box: &TestBox) -> PathBuf {
        let root = test_box.home.path().join("guest-root");
        for dir in ["dev", "proc", "sys", "tmp", "var/tmp", "run"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        let guest_bin = std::env::var_os("VMM_GUEST").expect("set VMM_GUEST");
        let dst = root.join("boxlite-guest");
        fs::copy(guest_bin, &dst).unwrap();
        fs::set_permissions(&dst, fs::Permissions::from_mode(0o755)).unwrap();
        let bases = test_box.home.path().join("bases");
        fs::create_dir_all(&bases).unwrap();
        let disk = crate::disk::create_ext4_from_dir(&root, &bases.join("guest.ext4"), 0).unwrap();
        let path = disk.path().to_path_buf();
        disk.leak();
        path
    }

    fn build_container_ext4(dir: &std::path::Path) -> (PathBuf, u64) {
        let root = dir.join("container-root");
        for sub in ["bin", "dev", "proc", "sys", "etc", "tmp", "var/tmp", "run"] {
            fs::create_dir_all(root.join(sub)).unwrap();
        }
        let guest_bin = std::env::var_os("VMM_GUEST").expect("set VMM_GUEST");
        let dst = root.join("bin/boxlite-guest");
        fs::copy(guest_bin, &dst).unwrap();
        fs::set_permissions(&dst, fs::Permissions::from_mode(0o755)).unwrap();
        let disk =
            crate::disk::create_ext4_from_dir(&root, &dir.join("container.ext4"), 0).unwrap();
        let path = disk.path().to_path_buf();
        let size = fs::metadata(&path).unwrap().len();
        disk.leak();
        (path, size)
    }

    async fn start_guest_with_deferred_vdb(test_box: &TestBox) -> (VmHandle, GuestSession) {
        let guest_ext4 = build_guest_ext4(test_box);
        let kernel = fs::read(std::env::var_os("VMM_KERNEL").expect("set VMM_KERNEL")).unwrap();
        let prepared = test_box.stage_kernel(&kernel, None);
        let mut spec = test_box.spec(Some(prepared));
        spec.memory_mib = Some(512);
        spec.block_devices.add(BlockDevice {
            block_id: "vda".to_string(),
            disk_path: guest_ext4.clone(),
            read_only: true,
            format: DiskFormat::Raw,
            deferred: false,
        });
        spec.block_devices.add(BlockDevice {
            block_id: "vdb".to_string(),
            disk_path: PathBuf::new(),
            read_only: false,
            format: DiskFormat::Raw,
            deferred: true,
        });
        spec.guest_rootfs.path = test_box.home.path().join("guest-root");
        spec.guest_rootfs.strategy = Strategy::Disk {
            disk_path: guest_ext4,
            device_path: Some("/dev/vda".to_string()),
        };
        spec.guest_entrypoint = Entrypoint {
            executable: "/boxlite-guest".to_string(),
            args: vec![
                "--listen".to_string(),
                "unix:///tmp/bl/box.sock".to_string(),
                "--notify".to_string(),
                "unix:///tmp/bl/ready.sock".to_string(),
            ],
            env: vec![("RUST_LOG".to_string(), "info".to_string())],
        };

        let ready_path = test_box.layout.ready_socket_path();
        let _ = fs::remove_file(&ready_path);
        let ready_listener = tokio::net::UnixListener::bind(&ready_path).unwrap();

        let controller = ShimController::new(
            find_binary("boxlite-shim").unwrap(),
            VmmKind::Native,
            test_box.box_id.clone(),
            BoxOptions::default(),
            test_box.layout.clone(),
        )
        .unwrap();
        let vm = VmHandle::start(&controller, spec).await.unwrap();

        let ready_res: Result<GuestSession, String> = async {
            match tokio::time::timeout(SHIM_TIMEOUT, ready_listener.accept()).await {
                Ok(Ok(_)) => {}
                Ok(Err(err)) => return Err(format!("ready socket accept failed: {err}")),
                Err(_) => return Err("guest ready notification timed out".to_string()),
            }

            let session = GuestSession::new(BoxTransport::unix(test_box.layout.socket_path()));
            let mut guest = tokio::time::timeout(INIT_RPC_TIMEOUT, session.guest())
                .await
                .map_err(|_| "connect guest interface timed out".to_string())?
                .map_err(|err| format!("connect guest interface failed: {err}"))?;
            tokio::time::timeout(
                INIT_RPC_TIMEOUT,
                guest.init(GuestInitRequest {
                    volumes: Vec::new(),
                    network: None,
                }),
            )
            .await
            .map_err(|_| "Guest.Init timed out".to_string())?
            .map_err(|err| format!("Guest.Init failed: {err}"))?;
            Ok(session)
        }
        .await;

        match ready_res {
            Ok(session) => (vm, session),
            Err(err) => {
                stop_and_reap(&vm).await;
                panic!("{err}\nconsole:\n{}", test_box.console());
            }
        }
    }

    fn container_init_config(cid: &str, minimum_bytes: u64) -> ContainerInitConfig {
        let resolved = AdvancedBoxOptions::default()
            .resolve_container_security()
            .expect("default container security resolves");
        ContainerInitConfig {
            container_id: cid.to_string(),
            image: ContainerImageConfig {
                entrypoint: vec!["/bin/boxlite-guest".to_string(), "--help".to_string()],
                working_dir: "/".to_string(),
                ..Default::default()
            },
            rootfs: ContainerRootfsInitConfig::DiskImage {
                device: "/dev/vdb".to_string(),
                need_format: false,
                need_resize: false,
                minimum_bytes,
            },
            mounts: Vec::new(),
            ca_certs: Vec::new(),
            tty: false,
            devices: Vec::new(),
            resources: ContainerResources::default(),
            advanced: ContainerAdvancedConfig::from(resolved),
        }
    }

    // 1. Positive path: poll Container.Init until confirmed pending inside guest wait,
    //    then hot-attach ext4, measure mount latency, and strictly assert AlreadyExists on
    //    a duplicate attach while the guest stays alive.
    let outside = tempfile::TempDir::new_in("/tmp").unwrap();
    let (ext4_path, ext4_size) = build_container_ext4(outside.path());

    let ok_box = TestBox::new();
    let (ok_vm, ok_session) = start_guest_with_deferred_vdb(&ok_box).await;

    let ok_outcome: Result<(), String> = async {
        let mut container = tokio::time::timeout(INIT_RPC_TIMEOUT, ok_session.container())
            .await
            .map_err(|_| "connect container interface timed out".to_string())?
            .map_err(|err| format!("connect container interface failed: {err}"))?;

        let init_fut = container.init(container_init_config("lazy-attach-ok", ext4_size));
        tokio::pin!(init_fut);
        if let Ok(early) = tokio::time::timeout(Duration::from_millis(200), &mut init_fut).await {
            return Err(format!(
                "Container.Init completed before attach_disk: {early:?}"
            ));
        }

        let attach_started = std::time::Instant::now();
        let attached = ok_vm
            .attach_disk("vdb", &ext4_path, DiskFormat::Raw, Duration::from_secs(15))
            .await
            .map_err(|err| format!("attach_disk failed: {err:?}"))?;
        if attached != ext4_size {
            return Err(format!(
                "attached size mismatch: expected {ext4_size}, got {attached}"
            ));
        }

        let init_inner = tokio::time::timeout(INIT_RPC_TIMEOUT, &mut init_fut)
            .await
            .map_err(|_| "Container.Init timed out after attach_disk".to_string())?;
        let attach_to_mount = attach_started.elapsed();
        eprintln!("guest deferred ext4 attach-to-mount: {attach_to_mount:?}");
        init_inner.map_err(|err| format!("Container.Init failed: {err:?}"))?;

        // Strict duplicate attach check while the guest VM is still running.
        let duplicate_err = ok_vm
            .attach_disk("vdb", &ext4_path, DiskFormat::Raw, Duration::from_secs(10))
            .await;
        if !matches!(&duplicate_err, Err(VmmError::Io(e)) if e.kind() == io::ErrorKind::AlreadyExists)
        {
            return Err(format!(
                "expected strict AlreadyExists on duplicate attach while guest runs, got {duplicate_err:?}"
            ));
        }
        Ok(())
    }
    .await;

    stop_and_reap(&ok_vm).await;
    ok_outcome.unwrap_or_else(|err| panic!("{err}\nconsole:\n{}", ok_box.console()));

    // 2. Control group: without attach_disk, Container.Init returns DeadlineExceeded and shim stops cleanly.
    let timeout_box = TestBox::new();
    let (timeout_vm, timeout_session) = start_guest_with_deferred_vdb(&timeout_box).await;

    let timeout_outcome: Result<BoxliteError, String> = async {
        let mut timeout_container =
            tokio::time::timeout(INIT_RPC_TIMEOUT, timeout_session.container())
                .await
                .map_err(|_| "connect timeout container interface timed out".to_string())?
                .map_err(|err| format!("connect timeout container interface failed: {err}"))?;

        tokio::time::timeout(
            INIT_RPC_TIMEOUT,
            timeout_container.init(container_init_config("lazy-attach-timeout", 1 << 20)),
        )
        .await
        .map_err(|_| "guest DeadlineExceeded did not return within host timeout".to_string())?
        .err()
        .ok_or_else(|| "Container.Init without attach unexpectedly succeeded".to_string())
    }
    .await;

    stop_and_reap(&timeout_vm).await;

    let timeout_err =
        timeout_outcome.unwrap_or_else(|err| panic!("{err}\nconsole:\n{}", timeout_box.console()));
    assert!(
        matches!(&timeout_err, BoxliteError::Rpc(msg) if msg.contains("DeadlineExceeded")),
        "expected DeadlineExceeded RPC error, got {timeout_err:?}\nconsole:\n{}",
        timeout_box.console()
    );
}
