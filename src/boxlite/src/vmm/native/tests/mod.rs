//! Native engine tests: the spec translation and error mapping without a
//! hypervisor, and two ignored real-kernel boots through `boxlite-shim`.

use std::{fs, io, path::PathBuf, time::Duration};

use boxlite_shared::{BoxTransport, errors::BoxliteError};

use super::engine::{
    ResolvedInitramfs, build_cmdline, build_config, build_config_with, map_vmm_error,
    needs_vsock_bridge, resolve_initramfs_with, unsupported_requests,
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
            guest_rootfs: Some(GuestRootfs {
                path: PathBuf::new(),
                strategy: Strategy::Disk {
                    disk_path: PathBuf::new(),
                    device_path: None,
                },
                kernel: None,
                initrd: None,
                env: Vec::new(),
            }),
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
    spec.guest_rootfs.as_mut().unwrap().strategy = Strategy::Disk {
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
    spec.guest_rootfs.as_mut().unwrap().strategy = Strategy::Direct;

    let requests = unsupported_requests(&spec);

    assert_eq!(
        requests,
        ["booting without advanced.kernel", "a virtio-fs root"]
    );
    let error = Native.create(spec).err().expect("create fails");
    assert!(
        matches!(&error, BoxliteError::Unsupported(message) if message.contains("advanced.kernel")),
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
fn resolve_initramfs_precedence_and_error() {
    let dir = tempfile::tempdir().unwrap();
    let exe_dir = dir.path().join("exe");
    let fallback_dir = dir.path().join("fallback");
    fs::create_dir_all(&exe_dir).unwrap();
    fs::create_dir_all(&fallback_dir).unwrap();

    let exe_archive = exe_dir.join(crate::GUEST_INITRAMFS_FILENAME);
    let fallback_archive = fallback_dir.join(crate::GUEST_INITRAMFS_FILENAME);
    let explicit_archive = dir.path().join("custom.cpio");
    fs::write(&exe_archive, b"070701").unwrap();
    fs::write(&fallback_archive, b"070701").unwrap();
    fs::write(&explicit_archive, b"070701").unwrap();

    // 1. Explicit kernel.initramfs wins and marks builtin = false.
    let explicit = resolve_initramfs_with(Some(&explicit_archive), Some(&exe_dir), |_| {
        panic!("fallback must not be called when explicit initramfs is set")
    })
    .unwrap();
    assert_eq!(
        explicit,
        ResolvedInitramfs {
            path: explicit_archive,
            builtin: false,
        }
    );

    // 2. exe_dir match wins over fallback and marks builtin = true.
    let from_exe = resolve_initramfs_with(None, Some(&exe_dir), |_| {
        panic!("fallback must not be called when exe_dir contains guest-initramfs.cpio")
    })
    .unwrap();
    assert_eq!(
        from_exe,
        ResolvedInitramfs {
            path: exe_archive,
            builtin: true,
        }
    );

    // 3. Fallback lookup is used when exe_dir has no guest-initramfs.cpio.
    let empty_exe_dir = dir.path().join("empty-exe");
    fs::create_dir_all(&empty_exe_dir).unwrap();
    let from_fallback = resolve_initramfs_with(None, Some(&empty_exe_dir), |name| {
        assert_eq!(name, crate::GUEST_INITRAMFS_FILENAME);
        Ok(fallback_archive.clone())
    })
    .unwrap();
    assert_eq!(
        from_fallback,
        ResolvedInitramfs {
            path: fallback_archive,
            builtin: true,
        }
    );

    // 4. Missing everywhere returns a clear Engine error naming guest-initramfs.cpio.
    let err = resolve_initramfs_with(None, Some(&empty_exe_dir), |_| {
        Err(BoxliteError::Internal("not found".into()))
    })
    .unwrap_err();
    assert!(
        matches!(
            &err,
            BoxliteError::Engine(msg)
                if msg.contains(crate::GUEST_INITRAMFS_FILENAME)
                    && msg.contains("BOXLITE_RUNTIME_DIR")
        ),
        "unexpected error: {err:?}"
    );
}

#[test]
fn diskless_builtin_initramfs_builds_config_and_rdinit_cmdline() {
    let test_box = TestBox::new();
    let kernel = test_box.stage_kernel(&fake_kernel(), None);
    let builtin_archive = test_box.home.path().join(crate::GUEST_INITRAMFS_FILENAME);
    fs::write(&builtin_archive, b"070701").unwrap();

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

    // Without custom kernel.initramfs, build_config_with resolves the built-in archive and attaches only vda.
    let config = build_config_with(&spec, |explicit| {
        resolve_initramfs_with(explicit, Some(test_box.home.path()), |_| {
            Err(BoxliteError::Internal("unused".into()))
        })
    })
    .unwrap();
    assert_eq!(config.initramfs, Some(builtin_archive));
    assert_eq!(config.disks.len(), 1);
    assert_eq!(config.disks[0].block_id, "vda");

    // Default cmdline omits root= and uses rdinit= for built-in initramfs.
    let cmdline = build_cmdline(&spec, None);
    assert!(!cmdline.contains("root="), "{cmdline}");
    assert_eq!(
        cmdline,
        "console=hvc0 panic=-1 reboot=k rdinit=/boxlite/bin/boxlite-guest \
         \"RUST_LOG=info\" -- --listen vsock://2695 --notify vsock://2696"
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
    let expected_custom = kernel_with_custom_initramfs.initramfs.clone();
    spec.kernel = Some(kernel_with_custom_initramfs);
    let config_with_override = build_config_with(&spec, |explicit| {
        resolve_initramfs_with(explicit, Some(test_box.home.path()), |_| {
            Err(BoxliteError::Internal("unused".into()))
        })
    })
    .unwrap();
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
        "console=hvc0 panic=-1 reboot=k rdinit=/boxlite/bin/boxlite-guest \
         \"RUST_LOG=info\" -- --listen vsock://2695 --notify vsock://2696"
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
        "console=hvc0 panic=-1 reboot=k rdinit=/boxlite/bin/boxlite-guest \
         \"RUST_LOG=info\" -- --listen vsock://2695 --notify vsock://2696"
    );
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
