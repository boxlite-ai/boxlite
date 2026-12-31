use super::*;
use crate::rootfs::guest::{GuestRootfs, Strategy};
use crate::runtime::app_snapshot::AppSnapshotProfile;
use crate::runtime::options::{
    MountSpec, NetworkSpec, OutboundNetworkConfig, PortSpec, Secret, VolumeSpec,
};
use crate::vmm::{BlockDevice, CheckpointFiles, PreparedKernel};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

fn write_qcow2_with_backing(path: &Path, backing_path: Option<&str>) {
    let mut buf = vec![0u8; 1024];
    // Magic: QFI\xfb, Version: 3
    buf[0..4].copy_from_slice(&0x514649fbu32.to_be_bytes());
    buf[4..8].copy_from_slice(&3u32.to_be_bytes());
    if let Some(backing) = backing_path {
        let backing_bytes = backing.as_bytes();
        let backing_offset: u64 = 512;
        let backing_size = backing_bytes.len() as u32;
        buf[8..16].copy_from_slice(&backing_offset.to_be_bytes());
        buf[16..20].copy_from_slice(&backing_size.to_be_bytes());
        buf[backing_offset as usize..backing_offset as usize + backing_bytes.len()]
            .copy_from_slice(backing_bytes);
    }
    fs::write(path, &buf).unwrap();
}

fn enabled_config(image: &str) -> AppSnapshotConfig {
    AppSnapshotConfig {
        enabled: true,
        dir: None,
        profiles: vec![AppSnapshotProfile {
            image: image.to_string(),
            cpus: f64::from(crate::runtime::constants::vm_defaults::DEFAULT_CPUS),
            memory_mib: crate::runtime::constants::vm_defaults::DEFAULT_MEMORY_MIB,
            disk_size_gb: None,
            max_cpus: None,
            boot_memory_limit_mib: None,
            network_enabled: false,
            nested_virtualization: false,
            warmup_cmd: None,
            warmup_timeout_secs: None,
        }],
        ..Default::default()
    }
}

fn eligible_options() -> BoxOptions {
    BoxOptions {
        rootfs: RootfsSpec::Image("alpine:latest".into()),
        network: NetworkSpec::Disabled,
        inbound_network: NetworkSpec::Disabled,
        ..Default::default()
    }
}

fn eligible_spec() -> InstanceSpec {
    let mut spec = crate::vmm::tests::instance_spec();
    spec.engine = VmmKind::Native;
    spec.nested_virtualization = false;
    spec.checkpoint_restore = None;
    spec.kernel = Some(PreparedKernel {
        path: PathBuf::from("/tmp/vmlinux"),
        format: KernelFormat::Elf,
        initramfs: None,
        command_line: None,
    });
    spec.guest_rootfs = None;
    spec.block_devices.add(BlockDevice {
        block_id: "vda".into(),
        disk_path: PathBuf::from("/tmp/container.qcow2"),
        format: DiskFormat::Qcow2,
        read_only: false,
    });
    spec
}

fn disk_rootfs_init() -> ContainerRootfsInitConfig {
    ContainerRootfsInitConfig::DiskImage {
        device: "/dev/vda".into(),
        need_format: false,
        need_resize: false,
    }
}

fn sample_key_input() -> AppTemplateKeyInput {
    AppTemplateKeyInput {
        schema_version: APP_TEMPLATE_SCHEMA_VERSION,
        template_kind: APP_TEMPLATE_KIND.into(),
        arch: "x86_64".into(),
        engine: VmmKind::Native.as_checkpoint_engine_id().into(),
        cpus: 2,
        max_cpus: 2,
        memory_mib: 512,
        hotplug_mib: 0,
        network_enabled: false,
        nested_virtualization: false,
        isolate_mounts: false,
        kernel_fingerprint: Some("kernel-sha".into()),
        initramfs_fingerprint: None,
        kernel_command_line: None,
        guest_rootfs_fingerprint: Some("guest-sha".into()),
        shim_fingerprint: "shim-sha".into(),
        guest_env: vec![("PATH".into(), "/bin".into())],
        image_manifest_digest: "sha256:abc".into(),
        base_disk_canonical_path: "/var/lib/base.ext4".into(),
        base_disk_len: 4096,
        base_disk_mtime_nanos: 123,
        disk_virtual_size: 1 << 24,
        container_entrypoint: vec!["/bin/sh".into()],
        container_cmd: vec!["-c".into(), "true".into()],
        container_user: None,
        container_working_dir: Some("/".into()),
        container_env: vec![("FOO".into(), "bar".into())],
        container_tty: false,
        container_resources: (0, 0, 0),
        container_security_json: "{}".into(),
        auto_start: true,
        warmup_cmd: None,
    }
}

struct PublishFixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    box_tmp_dir: PathBuf,
    capture_dir: PathBuf,
    base_disk: PathBuf,
    root_qcow2_staging: PathBuf,
    guest_rootfs: PathBuf,
}

const TEST_CONTAINER_ID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

impl PublishFixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("app-snapshots");
        let box_tmp_dir = dir.path().join("box-tmp");
        let capture_dir = checkpoint_capture_dir(&box_tmp_dir);
        fs::create_dir_all(&capture_dir).unwrap();
        fs::write(capture_dir.join(STATE_FILENAME), b"state-payload").unwrap();
        fs::write(capture_dir.join(MEMORY_FILENAME), b"memory-payload").unwrap();

        let base_disk = dir.path().join("base.ext4");
        fs::write(&base_disk, b"base-ext4-image").unwrap();

        let root_qcow2_staging = dir.path().join("staging-root.qcow2");
        write_qcow2_with_backing(&root_qcow2_staging, Some(&base_disk.to_string_lossy()));

        let guest_rootfs = dir.path().join("guest-rootfs.ext4");
        fs::write(&guest_rootfs, b"guest-rootfs-image").unwrap();

        Self {
            _dir: dir,
            root,
            box_tmp_dir,
            capture_dir,
            base_disk,
            root_qcow2_staging,
            guest_rootfs,
        }
    }

    fn publish(&self, key: &str) -> BoxliteResult<AppTemplateMeta> {
        publish_app_template(
            &self.root,
            key,
            &self.box_tmp_dir,
            &self.root_qcow2_staging,
            TEST_CONTAINER_ID,
            Some(&self.guest_rootfs),
            &self.base_disk,
        )
    }
}

#[test]
fn eligibility_core_accepts_valid_image_backed_native_box() {
    let cfg = enabled_config("alpine:latest");
    let spec = eligible_spec();
    let options = eligible_options();
    let rootfs = disk_rootfs_init();

    assert_eq!(
        match_eligible_app_snapshot_profile_core(
            &cfg,
            &[],
            &spec,
            &options,
            None,
            &rootfs,
            false,
            true,
            true,
        ),
        Some(&cfg.profiles[0])
    );

    let mut with_max_cpus = options.clone();
    with_max_cpus.max_cpus = Some(4);
    assert!(
        match_eligible_app_snapshot_profile_core(
            &cfg,
            &[],
            &spec,
            &with_max_cpus,
            None,
            &rootfs,
            false,
            true,
            true,
        )
        .is_none()
    );

    let mut with_boot_mem_limit = options.clone();
    with_boot_mem_limit.advanced.boot_memory_limit_mib = Some(2048);
    assert!(
        match_eligible_app_snapshot_profile_core(
            &cfg,
            &[],
            &spec,
            &with_boot_mem_limit,
            None,
            &rootfs,
            false,
            true,
            true,
        )
        .is_none()
    );

    // Profile with matching BootLimits is eligible; mismatched limits are rejected.
    let mut limited_cfg = enabled_config("alpine:latest");
    limited_cfg.profiles[0].max_cpus = Some(4);
    limited_cfg.profiles[0].boot_memory_limit_mib = Some(2048);
    assert!(
        match_eligible_app_snapshot_profile_core(
            &limited_cfg,
            &[],
            &spec,
            &options,
            None,
            &rootfs,
            false,
            true,
            true,
        )
        .is_none()
    );
    let mut matching_limits = options.clone();
    matching_limits.max_cpus = Some(4);
    matching_limits.advanced.boot_memory_limit_mib = Some(2048);
    assert_eq!(
        match_eligible_app_snapshot_profile_core(
            &limited_cfg,
            &[],
            &spec,
            &matching_limits,
            None,
            &rootfs,
            false,
            true,
            true,
        ),
        Some(&limited_cfg.profiles[0])
    );

    // `@sha256:` pinned request returns same-repo candidates in exact-first order.
    const DIGEST: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let mut multi_cfg = enabled_config("alpine:latest");
    let mut exact_digest_profile = multi_cfg.profiles[0].clone();
    exact_digest_profile.image = format!("docker.io/library/alpine@{DIGEST}");
    multi_cfg.profiles.push(exact_digest_profile.clone());
    let mut pinned_opts = options;
    pinned_opts.rootfs = RootfsSpec::Image(format!("docker.io/library/alpine@{DIGEST}"));
    let candidates = match_eligible_app_snapshot_profiles_core(
        &multi_cfg,
        &[],
        &spec,
        &pinned_opts,
        None,
        &rootfs,
        false,
        true,
        true,
    );
    assert_eq!(candidates.len(), 2);
    assert_eq!(candidates[0], &exact_digest_profile);
    assert_eq!(candidates[1], &multi_cfg.profiles[0]);
}

#[test]
fn eligibility_core_rejects_all_disallowed_conditions() {
    let cfg = enabled_config("alpine:latest");
    let spec = eligible_spec();
    let options = eligible_options();
    let rootfs = disk_rootfs_init();

    // Config disabled / non-matching image / search registry mismatch
    let mut disabled = cfg.clone();
    disabled.enabled = false;
    assert!(
        match_eligible_app_snapshot_profile_core(
            &disabled,
            &[],
            &spec,
            &options,
            None,
            &rootfs,
            false,
            true,
            true,
        )
        .is_none()
    );
    let other_cfg = enabled_config("python:3.12");
    assert!(
        match_eligible_app_snapshot_profile_core(
            &other_cfg,
            &[],
            &spec,
            &options,
            None,
            &rootfs,
            false,
            true,
            true,
        )
        .is_none()
    );
    let qualified_cfg = enabled_config("docker.io/library/alpine:latest");
    let custom_reg = vec!["ghcr.io".to_string()];
    assert!(
        match_eligible_app_snapshot_profile_core(
            &qualified_cfg,
            &custom_reg,
            &spec,
            &options,
            None,
            &rootfs,
            false,
            true,
            true,
        )
        .is_none()
    );

    // Engine / flags / nested / checkpoint_restore
    let mut non_native = eligible_spec();
    non_native.engine = VmmKind::Libkrun;
    assert!(
        match_eligible_app_snapshot_profile_core(
            &cfg,
            &[],
            &non_native,
            &options,
            None,
            &rootfs,
            false,
            true,
            true,
        )
        .is_none()
    );
    assert!(
        match_eligible_app_snapshot_profile_core(
            &cfg,
            &[],
            &spec,
            &options,
            None,
            &rootfs,
            true,
            true,
            true,
        )
        .is_none()
    );
    assert!(
        match_eligible_app_snapshot_profile_core(
            &cfg,
            &[],
            &spec,
            &options,
            None,
            &rootfs,
            false,
            false,
            true,
        )
        .is_none()
    );
    assert!(
        match_eligible_app_snapshot_profile_core(
            &cfg,
            &[],
            &spec,
            &options,
            None,
            &rootfs,
            false,
            true,
            false,
        )
        .is_none()
    );
    let mut restore_spec = eligible_spec();
    restore_spec.checkpoint_restore = Some(CheckpointFiles::in_dir("/tmp/restore"));
    assert!(
        match_eligible_app_snapshot_profile_core(
            &cfg,
            &[],
            &restore_spec,
            &options,
            None,
            &rootfs,
            false,
            true,
            true,
        )
        .is_none()
    );
    // Nested virtualization must match the configured profile strictly.
    let mut nested_spec = eligible_spec();
    nested_spec.nested_virtualization = true;
    let mut nested_options = eligible_options();
    nested_options.advanced.nested_virtualization = true;
    assert!(
        match_eligible_app_snapshot_profile_core(
            &cfg,
            &[],
            &nested_spec,
            &options,
            None,
            &rootfs,
            false,
            true,
            true,
        )
        .is_none(),
        "nested spec with non-nested options must not match non-nested profile"
    );
    assert!(
        match_eligible_app_snapshot_profile_core(
            &cfg,
            &[],
            &nested_spec,
            &nested_options,
            None,
            &rootfs,
            false,
            true,
            true,
        )
        .is_none(),
        "nested options must not match non-nested profile"
    );
    let mut nested_cfg = enabled_config("alpine:latest");
    nested_cfg.profiles[0].nested_virtualization = true;
    assert!(
        match_eligible_app_snapshot_profile_core(
            &nested_cfg,
            &[],
            &spec,
            &nested_options,
            None,
            &rootfs,
            false,
            true,
            true,
        )
        .is_none(),
        "non-nested spec must not match nested profile"
    );
    assert!(
        match_eligible_app_snapshot_profile_core(
            &nested_cfg,
            &[],
            &nested_spec,
            &nested_options,
            None,
            &rootfs,
            false,
            true,
            true,
        )
        .is_some(),
        "nested spec and options must match nested profile"
    );
    assert!(
        match_eligible_app_snapshot_profile_core(
            &nested_cfg,
            &[],
            &spec,
            &options,
            None,
            &rootfs,
            false,
            true,
            true,
        )
        .is_none(),
        "non-nested box must not match nested profile"
    );

    // RootfsSpec::RootfsPath
    let mut path_opts = eligible_options();
    path_opts.rootfs = RootfsSpec::RootfsPath("/tmp/rootfs".into());
    assert!(
        match_eligible_app_snapshot_profile_core(
            &cfg,
            &[],
            &spec,
            &path_opts,
            None,
            &rootfs,
            false,
            true,
            true,
        )
        .is_none()
    );

    // Built-in kernel (`None`) is eligible; non-ELF custom kernels are rejected.
    let mut no_kernel = eligible_spec();
    no_kernel.kernel = None;
    assert!(
        match_eligible_app_snapshot_profile_core(
            &cfg,
            &[],
            &no_kernel,
            &options,
            None,
            &rootfs,
            false,
            true,
            true,
        )
        .is_some()
    );
    for bad_format in [
        KernelFormat::Auto,
        KernelFormat::Raw,
        KernelFormat::PeGz,
        KernelFormat::ImageBz2,
        KernelFormat::ImageGz,
        KernelFormat::ImageZstd,
    ] {
        let mut bad_kernel = eligible_spec();
        bad_kernel.kernel.as_mut().unwrap().format = bad_format;
        assert!(
            match_eligible_app_snapshot_profile_core(
                &cfg,
                &[],
                &bad_kernel,
                &options,
                None,
                &rootfs,
                false,
                true,
                true,
            )
            .is_none(),
            "expected rejection for kernel format {bad_format:?}"
        );
    }

    // rootfs_init variants
    let overlay_init = ContainerRootfsInitConfig::Overlay {
        layer_names: vec![],
        copy_layers: false,
    };
    assert!(
        match_eligible_app_snapshot_profile_core(
            &cfg,
            &[],
            &spec,
            &options,
            None,
            &overlay_init,
            false,
            true,
            true,
        )
        .is_none()
    );
    let wrong_dev_init = ContainerRootfsInitConfig::DiskImage {
        device: "/dev/vdb".into(),
        need_format: false,
        need_resize: false,
    };
    assert!(
        match_eligible_app_snapshot_profile_core(
            &cfg,
            &[],
            &spec,
            &options,
            None,
            &wrong_dev_init,
            false,
            true,
            true,
        )
        .is_none()
    );

    // Any attached guest_rootfs is rejected for diskless native app snapshots.
    for strategy in [
        Strategy::Direct,
        Strategy::Disk {
            disk_path: PathBuf::from("/tmp/guest.ext4"),
            device_path: None,
        },
        Strategy::Disk {
            disk_path: PathBuf::from("/tmp/guest.ext4"),
            device_path: Some("/dev/vdb".into()),
        },
    ] {
        let mut with_guest = eligible_spec();
        with_guest.guest_rootfs = Some(GuestRootfs {
            path: PathBuf::from("/tmp/guest.ext4"),
            strategy,
            kernel: None,
            initrd: None,
            env: vec![],
        });
        assert!(
            match_eligible_app_snapshot_profile_core(
                &cfg,
                &[],
                &with_guest,
                &options,
                None,
                &rootfs,
                false,
                true,
                true,
            )
            .is_none()
        );
    }

    // block_devices layout variants: must be exactly one rw qcow2 `vda` disk.
    let mut no_disks = eligible_spec();
    no_disks.block_devices = crate::vmm::BlockDevices::new();
    assert!(
        match_eligible_app_snapshot_profile_core(
            &cfg,
            &[],
            &no_disks,
            &options,
            None,
            &rootfs,
            false,
            true,
            true,
        )
        .is_none()
    );

    let mut two_disks = eligible_spec();
    two_disks.block_devices.add(BlockDevice {
        block_id: "vdb".into(),
        disk_path: PathBuf::from("/tmp/guest.ext4"),
        format: DiskFormat::Raw,
        read_only: true,
    });
    assert!(
        match_eligible_app_snapshot_profile_core(
            &cfg,
            &[],
            &two_disks,
            &options,
            None,
            &rootfs,
            false,
            true,
            true,
        )
        .is_none()
    );

    let mut wrong_id = eligible_spec();
    wrong_id.block_devices = crate::vmm::BlockDevices::new();
    wrong_id.block_devices.add(BlockDevice {
        block_id: "vdb".into(),
        disk_path: PathBuf::from("/tmp/container.qcow2"),
        format: DiskFormat::Qcow2,
        read_only: false,
    });
    assert!(
        match_eligible_app_snapshot_profile_core(
            &cfg,
            &[],
            &wrong_id,
            &options,
            None,
            &rootfs,
            false,
            true,
            true,
        )
        .is_none()
    );

    let bad_device_cases = [(0, DiskFormat::Raw, false), (0, DiskFormat::Qcow2, true)];
    for (idx, format, read_only) in bad_device_cases {
        let mut mutated = eligible_spec();
        let mut devices = mutated.block_devices.devices().to_vec();
        devices[idx].format = format;
        devices[idx].read_only = read_only;
        mutated.block_devices = crate::vmm::BlockDevices::new();
        for d in devices {
            mutated.block_devices.add(d);
        }
        assert!(
            match_eligible_app_snapshot_profile_core(
                &cfg,
                &[],
                &mutated,
                &options,
                None,
                &rootfs,
                false,
                true,
                true,
            )
            .is_none(),
            "expected rejection for device[{idx}] format={format:?} ro={read_only}"
        );
    }

    // volumes / outbound_policy / inbound_network / env are allowed (injected post-restore).
    let mut with_volume = eligible_options();
    with_volume.volumes.push(VolumeSpec {
        host_path: "/tmp/h".into(),
        guest_path: "/g".into(),
        read_only: false,
        ..Default::default()
    });
    assert!(
        match_eligible_app_snapshot_profile_core(
            &cfg,
            &[],
            &spec,
            &with_volume,
            None,
            &rootfs,
            false,
            true,
            true,
        )
        .is_some()
    );

    let outbound = OutboundNetworkConfig::default();
    assert!(
        match_eligible_app_snapshot_profile_core(
            &cfg,
            &[],
            &spec,
            &options,
            Some(&outbound),
            &rootfs,
            false,
            true,
            true,
        )
        .is_some()
    );

    let mut with_inbound = eligible_options();
    with_inbound.inbound_network = NetworkSpec::Enabled { allow_net: vec![] };
    assert!(
        match_eligible_app_snapshot_profile_core(
            &cfg,
            &[],
            &spec,
            &with_inbound,
            None,
            &rootfs,
            false,
            true,
            true,
        )
        .is_some()
    );

    let mut with_env = eligible_options();
    with_env.env = vec![("FOO".into(), "BAR".into())];
    assert!(
        match_eligible_app_snapshot_profile_core(
            &cfg,
            &[],
            &spec,
            &with_env,
            None,
            &rootfs,
            false,
            true,
            true,
        )
        .is_some()
    );

    // volumes with managed_volume or sub_path / mounts / ports / secrets remain rejected.
    let mut with_managed_vol = eligible_options();
    with_managed_vol.volumes.push(VolumeSpec {
        managed_volume: Some("vol-1".into()),
        guest_path: "/g".into(),
        ..Default::default()
    });
    assert!(
        match_eligible_app_snapshot_profile_core(
            &cfg,
            &[],
            &spec,
            &with_managed_vol,
            None,
            &rootfs,
            false,
            true,
            true,
        )
        .is_none()
    );

    let mut with_sub_path_vol = eligible_options();
    with_sub_path_vol.volumes.push(VolumeSpec {
        host_path: "/tmp/h".into(),
        guest_path: "/g".into(),
        sub_path: Some("sub".into()),
        ..Default::default()
    });
    assert!(
        match_eligible_app_snapshot_profile_core(
            &cfg,
            &[],
            &spec,
            &with_sub_path_vol,
            None,
            &rootfs,
            false,
            true,
            true,
        )
        .is_none()
    );

    let mut with_mount = eligible_options();
    with_mount.mounts.push(MountSpec::volume_mount("vol", "/m"));
    assert!(
        match_eligible_app_snapshot_profile_core(
            &cfg,
            &[],
            &spec,
            &with_mount,
            None,
            &rootfs,
            false,
            true,
            true,
        )
        .is_none()
    );

    let mut with_port = eligible_options();
    with_port.ports.push(PortSpec {
        host_port: Some(8080),
        guest_port: 80,
        protocol: crate::runtime::options::PortProtocol::Tcp,
        host_ip: None,
    });
    assert!(
        match_eligible_app_snapshot_profile_core(
            &cfg,
            &[],
            &spec,
            &with_port,
            None,
            &rootfs,
            false,
            true,
            true,
        )
        .is_none()
    );

    let mut with_secret = eligible_options();
    with_secret.secrets.push(Secret {
        name: "TOKEN".into(),
        hosts: vec!["example.com".into()],
        placeholder: "<BOXLITE_SECRET:TOKEN>".into(),
        value: "secret".into(),
        headers: None,
    });
    assert!(
        match_eligible_app_snapshot_profile_core(
            &cfg,
            &[],
            &spec,
            &with_secret,
            None,
            &rootfs,
            false,
            true,
            true,
        )
        .is_none()
    );

    // All 7 remaining container override categories must be rejected.
    let override_cases: Vec<(&str, BoxOptions)> = vec![
        ("cmd non-empty", {
            let mut o = eligible_options();
            o.cmd = Some(vec!["echo".into()]);
            o
        }),
        ("cmd empty vec", {
            let mut o = eligible_options();
            o.cmd = Some(vec![]);
            o
        }),
        ("entrypoint non-empty", {
            let mut o = eligible_options();
            o.entrypoint = Some(vec!["/bin/sh".into()]);
            o
        }),
        ("entrypoint empty vec", {
            let mut o = eligible_options();
            o.entrypoint = Some(vec![]);
            o
        }),
        ("working_dir", {
            let mut o = eligible_options();
            o.working_dir = Some("/work".into());
            o
        }),
        ("user", {
            let mut o = eligible_options();
            o.user = Some("1000:1000".into());
            o
        }),
        ("tty", {
            let mut o = eligible_options();
            o.tty = true;
            o
        }),
        ("privileged", {
            let mut o = eligible_options();
            o.advanced.privileged = true;
            o
        }),
        ("capabilities", {
            let mut o = eligible_options();
            o.advanced
                .set_capabilities(Some(crate::ContainerCapabilities {
                    add: vec!["NET_ADMIN".into()],
                    ..Default::default()
                }))
                .unwrap();
            o
        }),
    ];
    for (label, override_opts) in override_cases {
        assert!(
            match_eligible_app_snapshot_profile_core(
                &cfg,
                &[],
                &spec,
                &override_opts,
                None,
                &rootfs,
                false,
                true,
                true,
            )
            .is_none(),
            "expected eligibility rejection for container override {label}"
        );
    }
}

#[cfg(not(all(feature = "native", target_os = "linux", target_arch = "x86_64")))]
#[test]
fn eligibility_returns_false_on_unsupported_platform() {
    let cfg = enabled_config("alpine:latest");
    let box_id = crate::BoxIDMint::mint();
    let spec = eligible_spec();
    let options = eligible_options();
    let rootfs = disk_rootfs_init();

    assert!(
        find_eligible_app_snapshot_profile(
            &cfg,
            &[],
            &box_id,
            &spec,
            &options,
            None,
            &rootfs,
            false,
            true,
            true,
        )
        .is_none()
    );
}

#[test]
fn app_template_key_is_deterministic_env_order_insensitive_and_dimension_sensitive() {
    let base = sample_key_input();
    let base_key = compute_app_template_key(&base);
    assert!(base_key.starts_with("app-v1-"));
    assert_eq!(base_key.len(), "app-v1-".len() + 32);
    assert_eq!(base_key, compute_app_template_key(&base));

    let mut reordered = base.clone();
    reordered.guest_env = vec![("Z".into(), "2".into()), ("A".into(), "1".into())];
    reordered.container_env = vec![("Y".into(), "2".into()), ("X".into(), "1".into())];
    let mut reordered_same = base.clone();
    reordered_same.guest_env = vec![("A".into(), "1".into()), ("Z".into(), "2".into())];
    reordered_same.container_env = vec![("X".into(), "1".into()), ("Y".into(), "2".into())];
    assert_eq!(
        compute_app_template_key(&reordered),
        compute_app_template_key(&reordered_same)
    );

    type KeyMutation = (&'static str, Box<dyn FnOnce(&mut AppTemplateKeyInput)>);
    let mutations: Vec<KeyMutation> = vec![
        ("schema_version", Box::new(|i| i.schema_version += 1)),
        (
            "template_kind",
            Box::new(|i| i.template_kind = "other".into()),
        ),
        ("arch", Box::new(|i| i.arch = "aarch64".into())),
        ("engine", Box::new(|i| i.engine = "libkrun".into())),
        ("cpus", Box::new(|i| i.cpus = 4)),
        ("max_cpus", Box::new(|i| i.max_cpus = 8)),
        ("memory_mib", Box::new(|i| i.memory_mib = 1024)),
        ("hotplug_mib", Box::new(|i| i.hotplug_mib = 256)),
        ("network_enabled", Box::new(|i| i.network_enabled = true)),
        (
            "nested_virtualization",
            Box::new(|i| i.nested_virtualization = true),
        ),
        ("isolate_mounts", Box::new(|i| i.isolate_mounts = true)),
        (
            "kernel_fingerprint",
            Box::new(|i| i.kernel_fingerprint = Some("k2".into())),
        ),
        (
            "kernel_fingerprint_none",
            Box::new(|i| i.kernel_fingerprint = None),
        ),
        (
            "initramfs_fingerprint",
            Box::new(|i| i.initramfs_fingerprint = Some("i1".into())),
        ),
        (
            "kernel_command_line",
            Box::new(|i| i.kernel_command_line = Some("quiet".into())),
        ),
        (
            "guest_rootfs_fingerprint",
            Box::new(|i| i.guest_rootfs_fingerprint = Some("g2".into())),
        ),
        (
            "guest_rootfs_fingerprint_none",
            Box::new(|i| i.guest_rootfs_fingerprint = None),
        ),
        (
            "shim_fingerprint",
            Box::new(|i| i.shim_fingerprint = "s2".into()),
        ),
        (
            "guest_env",
            Box::new(|i| i.guest_env.push(("K".into(), "V".into()))),
        ),
        (
            "image_manifest_digest",
            Box::new(|i| i.image_manifest_digest = "sha256:def".into()),
        ),
        (
            "base_disk_canonical_path",
            Box::new(|i| i.base_disk_canonical_path = "/other.ext4".into()),
        ),
        ("base_disk_len", Box::new(|i| i.base_disk_len += 1)),
        (
            "base_disk_mtime_nanos",
            Box::new(|i| i.base_disk_mtime_nanos += 1),
        ),
        ("disk_virtual_size", Box::new(|i| i.disk_virtual_size *= 2)),
        (
            "container_entrypoint",
            Box::new(|i| i.container_entrypoint = vec!["/bin/ash".into()]),
        ),
        (
            "container_cmd",
            Box::new(|i| i.container_cmd = vec!["id".into()]),
        ),
        (
            "container_user",
            Box::new(|i| i.container_user = Some("1000:1000".into())),
        ),
        (
            "container_working_dir",
            Box::new(|i| i.container_working_dir = Some("/app".into())),
        ),
        (
            "container_env",
            Box::new(|i| i.container_env.push(("A".into(), "B".into()))),
        ),
        ("container_tty", Box::new(|i| i.container_tty = true)),
        (
            "container_resources",
            Box::new(|i| i.container_resources = (1000, 10000, 1024)),
        ),
        (
            "container_security_json",
            Box::new(|i| i.container_security_json = "{\"ro\":true}".into()),
        ),
        ("auto_start", Box::new(|i| i.auto_start = false)),
        (
            "warmup_cmd",
            Box::new(|i| i.warmup_cmd = Some(vec!["sh".into(), "-c".into(), "true".into()])),
        ),
    ];

    for (label, mutate) in mutations {
        let mut mutated = base.clone();
        mutate(&mut mutated);
        assert_ne!(
            compute_app_template_key(&mutated),
            base_key,
            "key must change when {label} changes"
        );
    }
}

#[test]
fn publish_and_validate_roundtrip_enforces_layout_and_permissions() {
    let fx = PublishFixture::new();
    let key = compute_app_template_key(&sample_key_input());

    let meta = fx.publish(&key).unwrap();
    let target_dir = fx.root.join(&key);

    assert_eq!(meta.schema_version, APP_TEMPLATE_SCHEMA_VERSION);
    assert_eq!(meta.template_kind, APP_TEMPLATE_KIND);
    assert_eq!(meta.key, key);
    assert_eq!(meta.container_id, TEST_CONTAINER_ID);
    assert_eq!(meta.state_bytes, b"state-payload".len() as u64);
    assert_eq!(meta.memory_bytes, b"memory-payload".len() as u64);
    assert_eq!(meta.guest_rootfs_path, Some(fx.guest_rootfs.clone()));
    assert_eq!(
        meta.guest_rootfs_bytes,
        Some(b"guest-rootfs-image".len() as u64)
    );
    assert!(validate_generation_dir_name(&key, &meta.generation_dir));
    let gen_dir = meta.generation_path(&fx.root);
    let root_qcow2_path = meta.root_qcow2_path(&fx.root);
    let checkpoint_files = meta.checkpoint_files(&fx.root);
    assert!(gen_dir.starts_with(fx.root.join(TEMPLATE_ROOTS_DIR)));
    assert_eq!(root_qcow2_path.parent(), Some(gen_dir.as_path()));
    assert_eq!(
        checkpoint_files.state_path.parent(),
        Some(gen_dir.as_path())
    );
    assert_eq!(
        checkpoint_files.memory_path.parent(),
        Some(gen_dir.as_path())
    );
    assert!(root_qcow2_path.is_file());
    assert!(checkpoint_files.state_path.is_file());
    assert!(checkpoint_files.memory_path.is_file());

    assert!(!fx.capture_dir.exists());
    assert!(!target_dir.join(STATE_FILENAME).exists());
    assert!(!target_dir.join(MEMORY_FILENAME).exists());
    assert!(!target_dir.join("root.qcow2").exists());
    assert!(!target_dir.join("nonzero_chunks.bin").exists());
    assert!(!target_dir.join("state.bin").exists());
    assert!(!target_dir.join("memory.bin").exists());

    let meta_json: serde_json::Value =
        serde_json::from_slice(&fs::read(target_dir.join(TEMPLATE_META_FILE)).unwrap()).unwrap();
    assert!(meta_json.get("nonzero_chunks").is_none());
    assert!(meta_json.get("total_chunks").is_none());

    #[cfg(unix)]
    {
        for dir in [&fx.root, &fx.root.join(TEMPLATE_ROOTS_DIR), &gen_dir] {
            assert_eq!(
                fs::metadata(dir).unwrap().permissions().mode() & 0o777,
                0o700,
                "expected 0700 for {}",
                dir.display()
            );
        }
        let meta_mode = fs::metadata(target_dir.join(TEMPLATE_META_FILE))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(meta_mode, 0o400, "expected 0400 for {TEMPLATE_META_FILE}");
        for artifact in [
            &checkpoint_files.state_path,
            &checkpoint_files.memory_path,
            &root_qcow2_path,
        ] {
            let mode = fs::metadata(artifact).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o400, "expected 0400 for {}", artifact.display());
        }
    }

    assert_eq!(
        validate_app_template_dir(&fx.root, &target_dir, &key, &fx.base_disk),
        Some(ValidatedAppTemplate {
            meta,
            checkpoint_files,
        })
    );
    assert_eq!(
        validate_app_template_dir(&fx.root, &target_dir, "app-v1-wrong", &fx.base_disk),
        None
    );
}

#[test]
fn validate_rejects_tampering_symlinks_bad_magic_missing_backing_and_guest_rootfs() {
    let key = compute_app_template_key(&sample_key_input());

    // Wrong meta schema / unknown legacy field
    {
        let fx = PublishFixture::new();
        fx.publish(&key).unwrap();
        let target = fx.root.join(&key);
        let meta_path = target.join(TEMPLATE_META_FILE);
        set_mode(&meta_path, 0o600).unwrap();
        let mut json: serde_json::Value =
            serde_json::from_slice(&fs::read(&meta_path).unwrap()).unwrap();
        json["nonzero_chunks"] = serde_json::json!(1);
        fs::write(&meta_path, serde_json::to_vec(&json).unwrap()).unwrap();
        set_mode(&meta_path, 0o400).unwrap();
        assert_eq!(
            validate_app_template_dir(&fx.root, &target, &key, &fx.base_disk),
            None
        );
    }

    // Path traversal or wrong key prefix in generation_dir
    for bad_value in [
        format!("../{key}-deadbeef"),
        format!("{key}/nested"),
        "app-v1-other-deadbeef".to_string(),
        format!("{key}-"),
        format!("{key}-nothex!"),
    ] {
        let fx = PublishFixture::new();
        fx.publish(&key).unwrap();
        let target = fx.root.join(&key);
        let meta_path = target.join(TEMPLATE_META_FILE);
        set_mode(&meta_path, 0o600).unwrap();
        let mut json: serde_json::Value =
            serde_json::from_slice(&fs::read(&meta_path).unwrap()).unwrap();
        json["generation_dir"] = serde_json::json!(bad_value);
        fs::write(&meta_path, serde_json::to_vec(&json).unwrap()).unwrap();
        set_mode(&meta_path, 0o400).unwrap();
        assert_eq!(
            validate_app_template_dir(&fx.root, &target, &key, &fx.base_disk),
            None,
            "expected validation failure for generation_dir={bad_value}"
        );
    }

    // Non-private mode on generation_dir
    #[cfg(unix)]
    {
        let fx = PublishFixture::new();
        let meta = fx.publish(&key).unwrap();
        let target = fx.root.join(&key);
        let gen_dir = meta.generation_path(&fx.root);
        for bad_mode in [0o755, 0o770] {
            set_mode(&gen_dir, bad_mode).unwrap();
            assert_eq!(
                validate_app_template_dir(&fx.root, &target, &key, &fx.base_disk),
                None,
                "generation_dir mode {bad_mode:04o} must fail validation"
            );
            set_mode(&gen_dir, 0o700).unwrap();
        }
    }

    // Symlink replacing generation_dir itself
    #[cfg(unix)]
    {
        let fx = PublishFixture::new();
        let meta = fx.publish(&key).unwrap();
        let target = fx.root.join(&key);
        let gen_dir = meta.generation_path(&fx.root);
        let real_gen = fx.root.join("real-gen-dir");
        fs::rename(&gen_dir, &real_gen).unwrap();
        std::os::unix::fs::symlink(&real_gen, &gen_dir).unwrap();
        assert_eq!(
            validate_app_template_dir(&fx.root, &target, &key, &fx.base_disk),
            None,
            "symlink generation_dir must fail validation"
        );
    }

    // Truncated immutable state file
    {
        let fx = PublishFixture::new();
        let meta = fx.publish(&key).unwrap();
        let target = fx.root.join(&key);
        let state_path = meta.state_path(&fx.root);
        set_mode(&state_path, 0o600).unwrap();
        fs::write(&state_path, b"short").unwrap();
        set_mode(&state_path, 0o400).unwrap();
        assert_eq!(
            validate_app_template_dir(&fx.root, &target, &key, &fx.base_disk),
            None
        );
    }

    // Non-0400 mode on meta.json or immutable roots/ files
    #[cfg(unix)]
    {
        let fx = PublishFixture::new();
        let meta = fx.publish(&key).unwrap();
        let target = fx.root.join(&key);
        for path in [
            target.join(TEMPLATE_META_FILE),
            meta.state_path(&fx.root),
            meta.memory_path(&fx.root),
            meta.root_qcow2_path(&fx.root),
        ] {
            set_mode(&path, 0o600).unwrap();
            assert_eq!(
                validate_app_template_dir(&fx.root, &target, &key, &fx.base_disk),
                None,
                "mode 0600 on {} must fail validation",
                path.display()
            );
            set_mode(&path, 0o400).unwrap();
        }
    }

    // Symlink replacing meta.json / immutable state / memory / root qcow2 / template dir / guest_rootfs_path
    #[cfg(unix)]
    {
        {
            let fx = PublishFixture::new();
            fx.publish(&key).unwrap();
            let target = fx.root.join(&key);
            let file_path = target.join(TEMPLATE_META_FILE);
            let backup = fx.root.join(format!("backup-{TEMPLATE_META_FILE}"));
            fs::rename(&file_path, &backup).unwrap();
            std::os::unix::fs::symlink(&backup, &file_path).unwrap();
            assert_eq!(
                validate_app_template_dir(&fx.root, &target, &key, &fx.base_disk),
                None,
                "symlink for {TEMPLATE_META_FILE} must fail validation"
            );
        }

        for ext in ["state", "memory", "qcow2"] {
            let fx = PublishFixture::new();
            let meta = fx.publish(&key).unwrap();
            let target = fx.root.join(&key);
            let artifact_path = match ext {
                "state" => meta.state_path(&fx.root),
                "memory" => meta.memory_path(&fx.root),
                _ => meta.root_qcow2_path(&fx.root),
            };
            let backup = fx.root.join(format!("backup-artifact.{ext}"));
            fs::rename(&artifact_path, &backup).unwrap();
            std::os::unix::fs::symlink(&backup, &artifact_path).unwrap();
            assert_eq!(
                validate_app_template_dir(&fx.root, &target, &key, &fx.base_disk),
                None,
                "symlink for immutable {ext} artifact must fail validation"
            );
        }

        // Symlink replacing template directory itself
        {
            let fx = PublishFixture::new();
            fx.publish(&key).unwrap();
            let target = fx.root.join(&key);
            let real_dir = fx.root.join("real-template-dir");
            fs::rename(&target, &real_dir).unwrap();
            std::os::unix::fs::symlink(&real_dir, &target).unwrap();
            assert_eq!(
                validate_app_template_dir(&fx.root, &target, &key, &fx.base_disk),
                None,
                "symlink template dir must fail validation"
            );
        }

        // Symlink replacing guest_rootfs_path
        {
            let fx = PublishFixture::new();
            fx.publish(&key).unwrap();
            let target = fx.root.join(&key);
            let real_guest = fx.root.join("real-guest-rootfs.ext4");
            fs::rename(&fx.guest_rootfs, &real_guest).unwrap();
            std::os::unix::fs::symlink(&real_guest, &fx.guest_rootfs).unwrap();
            assert_eq!(
                validate_app_template_dir(&fx.root, &target, &key, &fx.base_disk),
                None,
                "symlink guest_rootfs_path must fail validation"
            );
        }
    }

    // Invalid QCOW2 magic
    {
        let fx = PublishFixture::new();
        let meta = fx.publish(&key).unwrap();
        let target = fx.root.join(&key);
        let qcow2_path = meta.root_qcow2_path(&fx.root);
        set_mode(&qcow2_path, 0o600).unwrap();
        let mut bytes = fs::read(&qcow2_path).unwrap();
        bytes[0..4].copy_from_slice(b"NOPE");
        fs::write(&qcow2_path, &bytes).unwrap();
        set_mode(&qcow2_path, 0o400).unwrap();
        assert_eq!(
            validate_app_template_dir(&fx.root, &target, &key, &fx.base_disk),
            None
        );
    }

    // Missing backing file
    {
        let fx = PublishFixture::new();
        fx.publish(&key).unwrap();
        let target = fx.root.join(&key);
        fs::remove_file(&fx.base_disk).unwrap();
        assert_eq!(
            validate_app_template_dir(&fx.root, &target, &key, &fx.base_disk),
            None
        );
    }

    // Backing file replaced with a different existing valid base disk (S3-B2)
    {
        let fx = PublishFixture::new();
        let other_base = fx._dir.path().join("other-base.ext4");
        fs::write(&other_base, b"other-base-ext4-image").unwrap();
        let meta = fx.publish(&key).unwrap();
        let target = fx.root.join(&key);
        // Validate rejects when expected_base_disk differs from recorded backing
        assert_eq!(
            validate_app_template_dir(&fx.root, &target, &key, &other_base),
            None
        );
        // Also when root qcow2 header itself points to other_base
        let qcow2_path = meta.root_qcow2_path(&fx.root);
        set_mode(&qcow2_path, 0o600).unwrap();
        write_qcow2_with_backing(&qcow2_path, Some(&other_base.to_string_lossy()));
        set_mode(&qcow2_path, 0o400).unwrap();
        let mut meta_bytes: serde_json::Value =
            serde_json::from_slice(&fs::read(target.join(TEMPLATE_META_FILE)).unwrap()).unwrap();
        meta_bytes["root_qcow2_bytes"] =
            serde_json::json!(fs::metadata(&qcow2_path).unwrap().len());
        let meta_path = target.join(TEMPLATE_META_FILE);
        set_mode(&meta_path, 0o600).unwrap();
        fs::write(&meta_path, serde_json::to_vec(&meta_bytes).unwrap()).unwrap();
        set_mode(&meta_path, 0o400).unwrap();
        assert_eq!(
            validate_app_template_dir(&fx.root, &target, &key, &fx.base_disk),
            None
        );
    }

    // Missing or resized guest_rootfs_path
    {
        let fx = PublishFixture::new();
        fx.publish(&key).unwrap();
        let target = fx.root.join(&key);
        fs::write(&fx.guest_rootfs, b"resized-guest-rootfs-image").unwrap();
        assert_eq!(
            validate_app_template_dir(&fx.root, &target, &key, &fx.base_disk),
            None
        );
        fs::remove_file(&fx.guest_rootfs).unwrap();
        assert_eq!(
            validate_app_template_dir(&fx.root, &target, &key, &fx.base_disk),
            None
        );
    }
}

#[test]
fn publish_rejects_symlink_inputs_without_modifying_target_mode() {
    #[cfg(unix)]
    {
        let key = compute_app_template_key(&sample_key_input());
        let fx = PublishFixture::new();
        let outside = fx._dir.path().join("outside-secret");
        fs::write(&outside, b"do-not-chmod-me").unwrap();
        set_mode(&outside, 0o644).unwrap();

        // Replace state input with symlink pointing outside
        let state_src = fx.capture_dir.join(STATE_FILENAME);
        fs::remove_file(&state_src).unwrap();
        std::os::unix::fs::symlink(&outside, &state_src).unwrap();

        assert!(fx.publish(&key).is_err());
        assert_eq!(
            fs::metadata(&outside).unwrap().permissions().mode() & 0o777,
            0o644,
            "symlink target mode must remain unchanged on rejected publish"
        );
        assert!(!fx.root.join(&key).exists());
        assert!(!fx.capture_dir.exists());

        // Also reject symlink root_qcow2_staging
        let fx2 = PublishFixture::new();
        let outside_qcow2 = fx2._dir.path().join("outside.qcow2");
        write_qcow2_with_backing(&outside_qcow2, Some(&fx2.base_disk.to_string_lossy()));
        set_mode(&outside_qcow2, 0o644).unwrap();
        fs::remove_file(&fx2.root_qcow2_staging).unwrap();
        std::os::unix::fs::symlink(&outside_qcow2, &fx2.root_qcow2_staging).unwrap();
        assert!(fx2.publish(&key).is_err());
        assert_eq!(
            fs::metadata(&outside_qcow2).unwrap().permissions().mode() & 0o777,
            0o644
        );
        assert!(!fx2.root.join(&key).exists());
        assert!(!fx2.capture_dir.exists());
    }
}

#[test]
fn publish_rejects_mismatched_backing_disk_and_preserves_old_generation_root() {
    let key = compute_app_template_key(&sample_key_input());

    // Publishing with backing pointing to another existing base disk must fail
    {
        let fx = PublishFixture::new();
        let other_base = fx._dir.path().join("other-base.ext4");
        fs::write(&other_base, b"other-base-ext4-image").unwrap();
        write_qcow2_with_backing(&fx.root_qcow2_staging, Some(&other_base.to_string_lossy()));
        assert!(fx.publish(&key).is_err());
        assert!(!fx.root.join(&key).exists());
        assert!(!fx.capture_dir.exists());
        let roots_dir = fx.root.join(TEMPLATE_ROOTS_DIR);
        if roots_dir.exists() {
            assert_eq!(fs::read_dir(&roots_dir).unwrap().count(), 0);
        }
    }

    // Replacing a corrupt template dir creates new immutable root/state/memory files
    // and leaves the previous generation's files completely untouched (S4-B1 + Major A).
    {
        let fx = PublishFixture::new();
        let first = fx.publish(&key).unwrap();
        let target = fx.root.join(&key);
        let validated1 = validate_app_template_dir(&fx.root, &target, &key, &fx.base_disk).unwrap();
        let first_root = validated1.meta.root_qcow2_path(&fx.root);
        let first_state_path = validated1.checkpoint_files.state_path.clone();
        let first_memory_path = validated1.checkpoint_files.memory_path.clone();
        let first_root_bytes = fs::read(&first_root).unwrap();
        let first_state_bytes = fs::read(&first_state_path).unwrap();
        let first_memory_bytes = fs::read(&first_memory_path).unwrap();

        // Corrupt meta.json in template dir so next publish replaces {root}/{key}
        let meta_path = target.join(TEMPLATE_META_FILE);
        set_mode(&meta_path, 0o600).unwrap();
        fs::write(&meta_path, b"corrupt").unwrap();

        fs::create_dir_all(&fx.capture_dir).unwrap();
        fs::write(fx.capture_dir.join(STATE_FILENAME), b"state-payload-gen2").unwrap();
        fs::write(fx.capture_dir.join(MEMORY_FILENAME), b"memory-payload-gen2").unwrap();
        let new_staging = fx._dir.path().join("staging-root-gen2.qcow2");
        write_qcow2_with_backing(&new_staging, Some(&fx.base_disk.to_string_lossy()));

        let gen2_cid = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcde2";
        let second = publish_app_template(
            &fx.root,
            &key,
            &fx.box_tmp_dir,
            &new_staging,
            gen2_cid,
            Some(&fx.guest_rootfs),
            &fx.base_disk,
        )
        .unwrap();
        let second_root = second.root_qcow2_path(&fx.root);
        let second_state_path = second.state_path(&fx.root);
        let second_memory_path = second.memory_path(&fx.root);
        assert_ne!(first.generation_dir, second.generation_dir);

        // Generation 1 immutable files resolved before repair must remain readable and unchanged.
        assert_eq!(fs::read(&first_root).unwrap(), first_root_bytes);
        assert_eq!(fs::read(&first_state_path).unwrap(), first_state_bytes);
        assert_eq!(fs::read(&first_memory_path).unwrap(), first_memory_bytes);

        // New validation returns complete, consistent generation 2.
        let validated2 = validate_app_template_dir(&fx.root, &target, &key, &fx.base_disk).unwrap();
        assert_eq!(validated2.meta, second);
        assert_eq!(validated2.meta.container_id, gen2_cid);
        assert_eq!(validated2.checkpoint_files.state_path, second_state_path);
        assert_eq!(validated2.checkpoint_files.memory_path, second_memory_path);
        assert!(second_root.is_file());
        assert_eq!(fs::read(&second_state_path).unwrap(), b"state-payload-gen2");
        assert_eq!(
            fs::read(&second_memory_path).unwrap(),
            b"memory-payload-gen2"
        );
    }
}

#[test]
fn publish_replaces_corrupt_target_and_rejects_invalid_inputs_cleanly() {
    let key = compute_app_template_key(&sample_key_input());

    // Corrupt directory replaced atomically; no leftover .tmp / .old
    {
        let fx = PublishFixture::new();
        let target = fx.root.join(&key);
        fs::create_dir_all(&target).unwrap();
        set_mode(&fx.root, 0o700).unwrap();
        fs::write(target.join("stale"), b"garbage").unwrap();

        let meta = fx.publish(&key).unwrap();
        let checkpoint_files = meta.checkpoint_files(&fx.root);
        assert_eq!(
            validate_app_template_dir(&fx.root, &target, &key, &fx.base_disk),
            Some(ValidatedAppTemplate {
                meta,
                checkpoint_files,
            })
        );
        assert!(!target.join("stale").exists());
        let mut entries: Vec<_> = fs::read_dir(&fx.root)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        entries.sort();
        let mut expected = vec![key.clone(), TEMPLATE_ROOTS_DIR.to_string()];
        expected.sort();
        assert_eq!(entries, expected);
    }

    // Valid target preserved; unreferenced new roots/ files cleaned up
    {
        let fx = PublishFixture::new();
        let first = fx.publish(&key).unwrap();
        let fx2 = PublishFixture::new();
        fs::write(fx2.capture_dir.join(STATE_FILENAME), b"different-state").unwrap();
        let second = publish_app_template(
            &fx.root,
            &key,
            &fx2.box_tmp_dir,
            &fx2.root_qcow2_staging,
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcde3",
            Some(&fx2.guest_rootfs),
            &fx.base_disk,
        )
        .unwrap();
        assert_eq!(second, first);
        assert!(!fx2.capture_dir.exists());
        let root_entries: Vec<_> = fs::read_dir(fx.root.join(TEMPLATE_ROOTS_DIR))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(root_entries, vec![first.generation_dir]);
    }

    // Empty container_id / missing guest_rootfs / non-qcow2 root disk clean up capture dir
    {
        let fx = PublishFixture::new();
        assert!(
            publish_app_template(
                &fx.root,
                &key,
                &fx.box_tmp_dir,
                &fx.root_qcow2_staging,
                "",
                Some(&fx.guest_rootfs),
                &fx.base_disk,
            )
            .is_err()
        );
        assert!(!fx.capture_dir.exists());
    }
    {
        let fx = PublishFixture::new();
        fs::remove_file(&fx.guest_rootfs).unwrap();
        assert!(fx.publish(&key).is_err());
        assert!(!fx.capture_dir.exists());
    }
    // Diskless native publish (`guest_rootfs_path = None`) succeeds and omits fields in JSON.
    {
        let fx = PublishFixture::new();
        let meta = publish_app_template(
            &fx.root,
            &key,
            &fx.box_tmp_dir,
            &fx.root_qcow2_staging,
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcde4",
            None,
            &fx.base_disk,
        )
        .unwrap();
        assert!(meta.guest_rootfs_path.is_none());
        assert!(meta.guest_rootfs_bytes.is_none());
        let raw = fs::read_to_string(fx.root.join(&key).join(TEMPLATE_META_FILE)).unwrap();
        assert!(!raw.contains("guest_rootfs_path"));
        assert!(!raw.contains("guest_rootfs_bytes"));
        let checkpoint_files = meta.checkpoint_files(&fx.root);
        assert_eq!(
            validate_app_template_dir(&fx.root, &fx.root.join(&key), &key, &fx.base_disk),
            Some(ValidatedAppTemplate {
                meta,
                checkpoint_files,
            })
        );
    }
    {
        let fx = PublishFixture::new();
        fs::write(&fx.root_qcow2_staging, b"not-a-qcow2").unwrap();
        assert!(fx.publish(&key).is_err());
        assert!(!fx.capture_dir.exists());
        assert!(!fx.root.join(&key).exists());
    }
}

#[test]
fn cached_file_fingerprint_tracks_content_len_and_mtime() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kernel");
    fs::write(&path, b"alpha").unwrap();
    let first = cached_file_fingerprint(&path).unwrap();
    assert_eq!(first, sha256_file(&path).unwrap());
    assert_eq!(cached_file_fingerprint(&path).unwrap(), first);

    fs::write(&path, b"alpha-extended").unwrap();
    let second = cached_file_fingerprint(&path).unwrap();
    assert_ne!(second, first);
    assert_eq!(second, sha256_file(&path).unwrap());
}

#[cfg(unix)]
#[test]
fn cached_file_fingerprint_detects_same_length_same_mtime_atomic_replace() {
    use std::io::Write;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kernel");
    fs::write(&path, b"kernel-aaaa").unwrap();
    let mtime = fs::metadata(&path).unwrap().modified().unwrap();

    let first = cached_file_fingerprint(&path).unwrap();
    assert_eq!(first, sha256_file(&path).unwrap());

    let replacement = dir.path().join("kernel.new");
    let mut file = File::create(&replacement).unwrap();
    file.write_all(b"kernel-bbbb").unwrap();
    file.set_modified(mtime).unwrap();
    drop(file);
    fs::rename(&replacement, &path).unwrap();

    let replaced_meta = fs::metadata(&path).unwrap();
    assert_eq!(replaced_meta.len(), b"kernel-aaaa".len() as u64);
    assert_eq!(replaced_meta.modified().unwrap(), mtime);

    let second = cached_file_fingerprint(&path).unwrap();
    let expected = sha256_file(&path).unwrap();
    assert_ne!(second, first);
    assert_eq!(second, expected);
}

#[tokio::test]
async fn lock_template_key_serializes_same_key_and_allows_distinct_keys() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("templates");
    let key_a = "app-v1-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let key_b = "app-v1-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    // Same key: mutual exclusion
    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    let mut handles = Vec::new();
    for _ in 0..4 {
        let root = root.clone();
        let active = active.clone();
        let max_active = max_active.clone();
        handles.push(tokio::spawn(async move {
            let _guard = lock_template_key(&root, key_a).await.unwrap();
            let now = active.fetch_add(1, Ordering::SeqCst) + 1;
            max_active.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(20)).await;
            active.fetch_sub(1, Ordering::SeqCst);
        }));
    }
    for handle in handles {
        handle.await.unwrap();
    }
    assert_eq!(max_active.load(Ordering::SeqCst), 1);

    // Distinct keys: can be held concurrently
    let _guard_a = lock_template_key(&root, key_a).await.unwrap();
    let _guard_b =
        tokio::time::timeout(Duration::from_millis(200), lock_template_key(&root, key_b))
            .await
            .expect("distinct key must not block")
            .unwrap();
}

#[test]
fn retryable_snapshot_save_error_matches_transient_messages() {
    assert!(is_retryable_snapshot_save_error(&BoxliteError::Engine(
        "operation PENDING".into()
    )));
    assert!(is_retryable_snapshot_save_error(&BoxliteError::Engine(
        "net TX frame is in flight".into()
    )));
    assert!(is_retryable_snapshot_save_error(&BoxliteError::Engine(
        "vsock guest TX conflicts with a snapshot reset".into()
    )));
    assert!(!is_retryable_snapshot_save_error(&BoxliteError::Engine(
        "disk full".into()
    )));
    assert!(!is_retryable_snapshot_save_error(&BoxliteError::Engine(
        "permission denied".into()
    )));
}

#[test]
fn validate_template_key_rejects_reserved_roots_name() {
    assert!(matches!(
        validate_template_key(TEMPLATE_ROOTS_DIR),
        Err(BoxliteError::InvalidArgument(_))
    ));
}

#[cfg(unix)]
#[test]
fn ensure_private_dir_rejects_shared_existing_dir_without_modifying_mode() {
    let dir = tempfile::tempdir().unwrap();

    for shared_mode in [0o755, 0o770] {
        let shared = dir.path().join(format!("shared-{shared_mode:o}"));
        fs::create_dir(&shared).unwrap();
        set_mode(&shared, shared_mode).unwrap();

        let err = ensure_private_dir(&shared, "snapshot template dir")
            .expect_err("existing shared dir must be rejected");
        assert!(
            matches!(err, BoxliteError::Config(_)),
            "expected Config error for shared dir mode {shared_mode:04o}, got {err:?}"
        );
        let actual_mode = fs::metadata(&shared).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            actual_mode, shared_mode,
            "existing directory mode must remain unchanged"
        );
    }

    let private = dir.path().join("existing-private");
    fs::create_dir(&private).unwrap();
    set_mode(&private, 0o700).unwrap();
    ensure_private_dir(&private, "snapshot template dir")
        .expect("existing 0700 dir must be accepted");
    assert_eq!(
        fs::metadata(&private).unwrap().permissions().mode() & 0o777,
        0o700
    );

    let created = dir.path().join("nested").join("new-private");
    ensure_private_dir(&created, "snapshot template dir").expect("new dir must be created");
    assert_eq!(
        fs::metadata(&created).unwrap().permissions().mode() & 0o777,
        0o700
    );
}

#[tokio::test]
async fn read_boot_assets_digests_accepts_real_store_manifest_and_matches_template_key() {
    use crate::experimental::custom_kernel::{KernelFormat, KernelOptions};
    use crate::litebox::config::{BoxConfig, ContainerRuntimeConfig};
    use crate::litebox::init::tasks::boot_assets::BootAssetsTask;
    use crate::litebox::init::types::InitPipelineContext;
    use crate::pipeline::PipelineTask;
    use crate::runtime::layout::{BoxFilesystemLayout, FsLayoutConfig};
    use crate::runtime::options::BoxliteOptions;
    use crate::runtime::rt_impl::RuntimeImpl;
    use crate::runtime::types::ContainerID;

    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let shim_override = fake_shim_override_for_test(temp.path());

    let format = {
        #[cfg(target_arch = "x86_64")]
        {
            KernelFormat::Elf
        }
        #[cfg(target_arch = "aarch64")]
        {
            KernelFormat::PeGz
        }
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        {
            KernelFormat::Raw
        }
    };

    let source_kernel = temp.path().join("vmlinux");
    fs::write(&source_kernel, b"\x7fELF-real-boot-assets-test-kernel").unwrap();
    let guest_rootfs = temp.path().join("guest.ext4");
    fs::write(&guest_rootfs, b"guest-rootfs").unwrap();
    let base_disk = temp.path().join("base.ext4");
    fs::write(&base_disk, b"base-disk").unwrap();

    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: temp.path().join("home"),
        ..Default::default()
    })
    .unwrap();
    let layout = BoxFilesystemLayout::new(
        temp.path().join("box"),
        FsLayoutConfig::without_bind_mount(),
        false,
    );
    let mut options = eligible_options();
    options.advanced.kernel = Some(KernelOptions::new(&source_kernel).with_format(format));
    let mut init_ctx = InitPipelineContext::new(
        BoxConfig {
            id: crate::BoxIDMint::mint(),
            name: None,
            created_at: chrono::Utc::now(),
            container: ContainerRuntimeConfig {
                id: ContainerID::new(),
            },
            options: options.clone(),
            network_policy: None,
            engine_kind: VmmKind::Native,
            box_home: layout.root().to_path_buf(),
        },
        runtime,
        false,
        false,
        None,
    );
    init_ctx.layout = Some(layout.clone());
    init_ctx.guard.disarm();
    let ctx = Arc::new(tokio::sync::Mutex::new(init_ctx));

    Box::new(BootAssetsTask)
        .run(Arc::clone(&ctx))
        .await
        .unwrap();
    let staged_kernel = ctx
        .lock()
        .await
        .boot_assets
        .as_ref()
        .unwrap()
        .kernel
        .clone()
        .unwrap();

    let expected_fp = cached_file_fingerprint(&source_kernel).unwrap();
    assert_eq!(
        read_boot_assets_digests(&layout.boot_dir(), &staged_kernel),
        Some((expected_fp.clone(), None)),
        "real BootAssetStore manifest digest (with sha256: prefix) must be accepted"
    );

    let key_with_boot_dir = compute_app_template_key_from_parts_with_shim(
        AppTemplateKeyParts {
            cpus: 2,
            max_cpus: 2,
            memory_mib: 512,
            hotplug_mib: 0,
            network_enabled: false,
            nested_virtualization: false,
            isolate_mounts: false,
            kernel: Some(staged_kernel),
            boot_dir: Some(layout.boot_dir()),
            guest_rootfs_path: Some(guest_rootfs.clone()),
            guest_env: vec![],
            image_manifest_digest: "sha256:abc".into(),
            base_disk_path: base_disk.clone(),
            disk_virtual_size: 4096,
            image_config: ContainerImageConfig::default(),
            options: options.clone(),
            auto_start: true,
            warmup_cmd: None,
        },
        shim_override.clone(),
    )
    .await
    .unwrap();

    let key_without_boot_dir = compute_app_template_key_from_parts_with_shim(
        AppTemplateKeyParts {
            cpus: 2,
            max_cpus: 2,
            memory_mib: 512,
            hotplug_mib: 0,
            network_enabled: false,
            nested_virtualization: false,
            isolate_mounts: false,
            kernel: Some(PreparedKernel {
                path: source_kernel,
                format,
                initramfs: None,
                command_line: None,
            }),
            boot_dir: None,
            guest_rootfs_path: Some(guest_rootfs),
            guest_env: vec![],
            image_manifest_digest: "sha256:abc".into(),
            base_disk_path: base_disk,
            disk_virtual_size: 4096,
            image_config: ContainerImageConfig::default(),
            options,
            auto_start: true,
            warmup_cmd: None,
        },
        shim_override,
    )
    .await
    .unwrap();

    assert_eq!(key_with_boot_dir, key_without_boot_dir);
}

#[cfg(unix)]
#[test]
fn validate_app_template_dir_rejects_non_private_dirs_and_invalid_container_id() {
    let fx = PublishFixture::new();
    let key = compute_app_template_key(&sample_key_input());
    fx.publish(&key).unwrap();
    let roots_dir = fx.root.join(TEMPLATE_ROOTS_DIR);
    let target_dir = fx.root.join(&key);

    let missing = fx.root.join("does-not-exist");
    assert!(check_existing_private_dir_if_exists(&missing, "snapshot template dir").is_ok());

    for bad_dir in [&fx.root, &roots_dir, &target_dir] {
        for bad_mode in [0o755, 0o770] {
            set_mode(bad_dir, bad_mode).unwrap();
            assert!(
                validate_app_template_dir(&fx.root, &target_dir, &key, &fx.base_disk).is_none(),
                "validate_app_template_dir must reject {} with mode {bad_mode:04o}",
                bad_dir.display()
            );
            assert_eq!(
                fs::metadata(bad_dir).unwrap().permissions().mode() & 0o777,
                bad_mode,
                "validate_app_template_dir must not chmod {}",
                bad_dir.display()
            );

            let err = check_existing_private_dir_if_exists(bad_dir, "snapshot template dir")
                .expect_err("non-private existing dir must return Config error");
            assert!(matches!(err, BoxliteError::Config(_)), "{err:?}");
            assert_eq!(
                fs::metadata(bad_dir).unwrap().permissions().mode() & 0o777,
                bad_mode,
                "check_existing_private_dir_if_exists must not chmod {}",
                bad_dir.display()
            );

            set_mode(bad_dir, 0o700).unwrap();
        }
    }

    assert!(validate_app_template_dir(&fx.root, &target_dir, &key, &fx.base_disk).is_some());

    let meta_path = target_dir.join(TEMPLATE_META_FILE);
    for bad_cid in [
        "",
        "cid-123",
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdeg",
        "0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF",
    ] {
        set_mode(&meta_path, 0o600).unwrap();
        let mut meta: serde_json::Value =
            serde_json::from_slice(&fs::read(&meta_path).unwrap()).unwrap();
        meta["container_id"] = serde_json::json!(bad_cid);
        fs::write(&meta_path, serde_json::to_vec(&meta).unwrap()).unwrap();
        set_mode(&meta_path, 0o400).unwrap();

        assert!(
            validate_app_template_dir(&fx.root, &target_dir, &key, &fx.base_disk).is_none(),
            "validate_app_template_dir must reject invalid container_id {bad_cid:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn copy_file_create_new_refuses_existing_symlink() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let src = dir.path().join("src");
    let target = dir.path().join("target");
    let dst = dir.path().join("dst");

    fs::write(&src, b"new-payload").unwrap();
    fs::write(&target, b"original-target").unwrap();
    std::os::unix::fs::symlink(&target, &dst).unwrap();

    let err = copy_file_create_new(&src, &dst).expect_err("must refuse overwriting symlink");
    assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(&target).unwrap(), b"original-target");
    assert!(fs::symlink_metadata(&dst).unwrap().file_type().is_symlink());
}

#[cfg(unix)]
#[test]
fn private_owner_and_mode_helpers_reject_wrong_uid_and_shared_modes() {
    let dir = Path::new("/tmp/template-owner-check");
    assert!(
        validate_private_dir_owner_and_mode(dir, "snapshot template dir", 1000, 1000, 0o700)
            .is_ok()
    );
    assert!(is_private_owner_and_mode(1000, 1000, 0o700));
    assert!(is_private_file_owner_and_mode(1000, 1000, 0o400));

    let wrong_owner_err =
        validate_private_dir_owner_and_mode(dir, "snapshot template dir", 1001, 1000, 0o700)
            .expect_err("wrong uid must be rejected");
    assert!(
        matches!(wrong_owner_err, BoxliteError::Config(_)),
        "wrong owner must fail with Config error"
    );
    assert!(!is_private_owner_and_mode(1001, 1000, 0o700));
    assert!(!is_private_file_owner_and_mode(1001, 1000, 0o400));

    let err_mode =
        validate_private_dir_owner_and_mode(dir, "snapshot template dir", 1000, 1000, 0o755)
            .expect_err("0755 must be rejected");
    assert!(matches!(err_mode, BoxliteError::Config(_)), "{err_mode:?}");
    assert!(!is_private_owner_and_mode(1000, 1000, 0o755));
    assert!(!is_private_file_owner_and_mode(1000, 1000, 0o444));
    assert!(!is_private_file_owner_and_mode(1000, 1000, 0o600));
}

#[test]
fn concurrent_repair_preserves_gen1_immutable_artifacts_while_exposing_gen2() {
    let fx = PublishFixture::new();
    let key = compute_app_template_key(&sample_key_input());
    let target = fx.root.join(&key);

    let gen1 = fx.publish(&key).unwrap();
    let resolved_gen1 =
        validate_app_template_dir(&fx.root, &target, &key, &fx.base_disk).expect("gen1 valid");
    let gen1_root = resolved_gen1.meta.root_qcow2_path(&fx.root);
    let gen1_state = resolved_gen1.checkpoint_files.state_path.clone();
    let gen1_memory = resolved_gen1.checkpoint_files.memory_path.clone();
    let gen1_cid = resolved_gen1.meta.container_id.clone();

    let gen1_root_bytes = fs::read(&gen1_root).unwrap();
    let gen1_state_bytes = fs::read(&gen1_state).unwrap();
    let gen1_memory_bytes = fs::read(&gen1_memory).unwrap();

    // Simulate a repair replacing {key}/ after reader already resolved gen1 paths.
    let meta_path = target.join(TEMPLATE_META_FILE);
    set_mode(&meta_path, 0o600).unwrap();
    fs::write(&meta_path, b"corrupt-trigger-repair").unwrap();

    fs::create_dir_all(&fx.capture_dir).unwrap();
    fs::write(
        fx.capture_dir.join(STATE_FILENAME),
        b"state-gen2-payload-bytes",
    )
    .unwrap();
    fs::write(
        fx.capture_dir.join(MEMORY_FILENAME),
        b"memory-gen2-payload-bytes",
    )
    .unwrap();
    let gen2_staging = fx._dir.path().join("gen2-root.qcow2");
    write_qcow2_with_backing(&gen2_staging, Some(&fx.base_disk.to_string_lossy()));
    let gen2_cid = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

    let gen2 = publish_app_template(
        &fx.root,
        &key,
        &fx.box_tmp_dir,
        &gen2_staging,
        gen2_cid,
        Some(&fx.guest_rootfs),
        &fx.base_disk,
    )
    .unwrap();

    assert_ne!(gen1.container_id, gen2.container_id);
    assert_ne!(gen1.generation_dir, gen2.generation_dir);

    // Reader holding gen1's resolved immutable paths sees intact gen1 payloads.
    assert_eq!(gen1_cid, TEST_CONTAINER_ID);
    assert_eq!(fs::read(&gen1_root).unwrap(), gen1_root_bytes);
    assert_eq!(fs::read(&gen1_state).unwrap(), gen1_state_bytes);
    assert_eq!(fs::read(&gen1_memory).unwrap(), gen1_memory_bytes);

    // New readers see a complete, self-consistent gen2.
    let resolved_gen2 =
        validate_app_template_dir(&fx.root, &target, &key, &fx.base_disk).expect("gen2 valid");
    assert_eq!(resolved_gen2.meta.container_id, gen2_cid);
    assert_eq!(
        resolved_gen2.checkpoint_files.state_path,
        gen2.state_path(&fx.root)
    );
    assert_eq!(
        resolved_gen2.checkpoint_files.memory_path,
        gen2.memory_path(&fx.root)
    );
    assert_eq!(
        fs::read(&resolved_gen2.checkpoint_files.state_path).unwrap(),
        b"state-gen2-payload-bytes"
    );
    assert_eq!(
        fs::read(&resolved_gen2.checkpoint_files.memory_path).unwrap(),
        b"memory-gen2-payload-bytes"
    );
}

#[test]
fn copy_file_create_new_preserves_sparse_holes_and_trailing_zeros_exact_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.bin");
    let dst = dir.path().join("dst.bin");

    // Layout: 64 KiB data, 128 KiB all-zero hole, 64 KiB partial data, 64 KiB trailing zeros,
    // plus a trailing unaligned 17-byte all-zero chunk.
    let mut payload = vec![0u8; 64 * 1024 * 5 + 17];
    payload[0..8].copy_from_slice(b"HEAD-BLK");
    payload[64 * 1024 - 4..64 * 1024].copy_from_slice(b"TAIL");
    let mid = 64 * 1024 * 3;
    payload[mid..mid + 8].copy_from_slice(b"MID-DATA");
    payload[mid + 4096] = 0xAB;
    fs::write(&src, &payload).unwrap();

    let copied = copy_file_create_new(&src, &dst).unwrap();
    let dst_meta = fs::metadata(&dst).unwrap();
    assert_eq!(copied, payload.len() as u64);
    assert_eq!(dst_meta.len(), payload.len() as u64);
    assert_eq!(fs::read(&dst).unwrap(), payload);
    // APFS on macOS reports full physical blocks after writing bytes followed by
    // `seek`/`set_len`, so check `MetadataExt::blocks()` on Linux (matching
    // `shared::tar::tests::sparse_files_land_with_their_holes`).
    #[cfg(target_os = "linux")]
    assert!(
        dst_meta.blocks() * 512 < dst_meta.len(),
        "expected sparse destination with fewer allocated blocks ({} * 512) than logical size ({})",
        dst_meta.blocks(),
        dst_meta.len()
    );

    // Must reject overwriting an existing destination (`create_new(true)`).
    let err = copy_file_create_new(&src, &dst).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);

    // Missing source must not leave a partial destination file behind.
    let missing_src = dir.path().join("missing.bin");
    let clean_dst = dir.path().join("clean-dst.bin");
    assert!(copy_file_create_new(&missing_src, &clean_dst).is_err());
    assert!(!clean_dst.exists());

    // A source read failure after `dst` is created (opening a directory succeeds on
    // Unix, then `read()` fails with EISDIR) must remove the partially created target.
    #[cfg(unix)]
    {
        let src_dir = dir.path().join("src-dir");
        let cleanup_dst = dir.path().join("cleanup-dst.bin");
        fs::create_dir(&src_dir).unwrap();
        let err = copy_file_create_new(&src_dir, &cleanup_dst).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EISDIR));
        assert!(!cleanup_dst.exists());
    }
}
