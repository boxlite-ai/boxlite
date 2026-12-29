//! Engine abstraction for Boxlite runtime.

use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::str::FromStr;

#[cfg_attr(
    not(any(
        test,
        feature = "krun",
        all(feature = "native", target_os = "linux", target_arch = "x86_64")
    )),
    allow(dead_code)
)]
pub(crate) mod checkpoint;
mod contracts;
pub use contracts::*;
pub mod controller;
pub mod engine;
pub mod exit_info;
pub mod factory;
#[cfg_attr(
    not(any(
        test,
        feature = "krun",
        all(target_os = "linux", target_arch = "x86_64")
    )),
    expect(
        dead_code,
        reason = "only the engines and native command-line budgeting rewrite the guest arguments"
    )
)]
pub(crate) mod guest_args;
pub(crate) mod guest_artifacts;
pub mod guest_binary;
pub mod guest_check;
#[cfg(feature = "krun")]
pub mod krun;
#[cfg(any(
    test,
    feature = "krun",
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
))]
pub(crate) mod lifecycle;
#[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
pub mod native;
#[cfg_attr(
    not(any(test, all(target_os = "linux", target_arch = "x86_64"))),
    allow(dead_code)
)]
pub(crate) mod native_cmdline;
pub mod registry;
#[cfg(unix)]
pub(crate) mod vmm_socket;

use crate::experimental::custom_kernel::{KernelFormat, KernelOptions};
use crate::jailer::SecurityOptions;
use crate::rootfs::guest::GuestRootfs;
pub use engine::{BuiltinBootAssets, Vmm, VmmConfig, VmmInstance};
pub use exit_info::ExitInfo;
pub use factory::VmmFactory;
pub use registry::create_engine;

/// Box-scoped direct-boot configuration prepared before VMM spawn.
///
/// Unlike `KernelOptions`, these paths never refer to caller-owned host files
/// and `format` is always resolved.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreparedKernel {
    pub(crate) path: PathBuf,
    pub(crate) format: KernelFormat,
    pub(crate) initramfs: Option<PathBuf>,
    pub(crate) command_line: Option<String>,
}

impl PreparedKernel {
    pub(crate) fn new(
        path: PathBuf,
        format: KernelFormat,
        initramfs: Option<PathBuf>,
        command_line: Option<String>,
    ) -> BoxliteResult<Self> {
        if format == KernelFormat::Auto {
            return Err(BoxliteError::Config(
                "prepared custom kernel format must be resolved".to_string(),
            ));
        }

        let staged = KernelOptions {
            path: path.clone(),
            format,
            initramfs: initramfs.clone(),
            command_line: command_line.clone(),
        };
        staged.sanitize()?;

        Ok(Self {
            path,
            format,
            initramfs,
            command_line,
        })
    }
}

/// Available sandbox engine implementations.
#[derive(
    Clone, Copy, Debug, Default, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum VmmKind {
    #[default]
    #[serde(alias = "Libkrun")]
    Libkrun,
    #[serde(alias = "Firecracker")]
    Firecracker,
    /// BoxLite's own VMM (`boxlite-vmm`), Linux x86_64.
    #[serde(alias = "Native")]
    Native,
}

impl VmmKind {
    /// Stable lowercase identifier for wire formats, metadata, and diagnostics.
    pub const fn as_str(self) -> &'static str {
        match self {
            VmmKind::Libkrun => "libkrun",
            VmmKind::Firecracker => "firecracker",
            VmmKind::Native => "native",
        }
    }

    /// Parse a user-selectable VMM name (`"libkrun"` or `"native"`).
    pub fn parse_selectable(value: &str) -> BoxliteResult<Self> {
        match value {
            "libkrun" => Ok(Self::Libkrun),
            "native" => Ok(Self::Native),
            _ => Err(BoxliteError::InvalidArgument(format!(
                "invalid vmm {value:?}; expected \"libkrun\" or \"native\""
            ))),
        }
    }

    /// Verify that this VMM kind is user-selectable for box creation.
    pub fn validate_selectable(self) -> BoxliteResult<()> {
        match self {
            Self::Libkrun | Self::Native => Ok(()),
            Self::Firecracker => Err(BoxliteError::Unsupported(
                "vmm \"firecracker\" is not supported; expected \"libkrun\" or \"native\"".into(),
            )),
        }
    }

    /// Stable lowercase identifier for checkpoint metadata and diagnostics.
    pub(crate) fn as_checkpoint_engine_id(self) -> &'static str {
        self.as_str()
    }

    /// Host checkpoint platform identifier when this engine supports full
    /// memory checkpoints on the current host, or `None` otherwise.
    pub(crate) fn memory_checkpoint_platform(self) -> Option<&'static str> {
        if self == Self::Native
            && cfg!(all(
                feature = "native",
                target_os = "linux",
                target_arch = "x86_64"
            ))
        {
            Some("linux-x86_64-kvm")
        } else {
            None
        }
    }

    /// Validate that full memory checkpoint (`action` = `"export"` or `"restore"`)
    /// is supported for this engine, host platform, and `nested_virtualization` flag.
    pub(crate) fn validate_memory_checkpoint(
        self,
        action: &str,
        nested_virtualization: bool,
    ) -> BoxliteResult<&'static str> {
        let caps = EngineCapabilities::for_engine(self);
        let supported = match action {
            "export" => caps.checkpoint_export,
            "restore" => caps.checkpoint_restore,
            _ => false,
        };
        if !supported {
            return Err(BoxliteError::Unsupported(format!(
                "full memory checkpoint {action} is not supported by the {} engine",
                self.as_checkpoint_engine_id()
            )));
        }
        let platform = self.memory_checkpoint_platform().ok_or_else(|| {
            BoxliteError::Unsupported(format!(
                "full memory checkpoint {action} is not enabled on this platform"
            ))
        })?;
        if nested_virtualization && !caps.nested_virtualization {
            return Err(BoxliteError::Unsupported(format!(
                "full memory checkpoint {action} does not support nested virtualization"
            )));
        }
        Ok(platform)
    }
}

impl std::fmt::Display for VmmKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for VmmKind {
    type Err = BoxliteError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "libkrun" => Ok(VmmKind::Libkrun),
            "firecracker" => Ok(VmmKind::Firecracker),
            "native" => Ok(VmmKind::Native),
            _ => Err(BoxliteError::Engine(format!(
                "Unknown engine type: '{}'. Supported: libkrun, firecracker, native",
                s
            ))),
        }
    }
}

/// A filesystem share from host to guest.
///
/// Represents a virtiofs share that exposes a host directory to the guest.
/// The guest mounts this using the tag as identifier.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FsShare {
    /// Virtiofs tag (guest uses this to identify the share)
    pub tag: String,
    /// Host directory to share
    pub host_path: PathBuf,
    /// Whether the share is read-only
    pub read_only: bool,
}

/// Collection of filesystem shares from host to guest.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FsShares {
    shares: Vec<FsShare>,
}

impl FsShares {
    pub fn new() -> Self {
        Self { shares: Vec::new() }
    }

    pub fn add(&mut self, tag: impl Into<String>, path: PathBuf, read_only: bool) {
        self.shares.push(FsShare {
            tag: tag.into(),
            host_path: path,
            read_only,
        });
    }

    pub fn shares(&self) -> &[FsShare] {
        &self.shares
    }
}

/// Disk image format.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum DiskFormat {
    /// Raw disk image (no format header).
    Raw,
    /// QCOW2 (QEMU Copy-On-Write v2).
    Qcow2,
}

impl DiskFormat {
    /// Convert to string for FFI.
    pub fn as_str(&self) -> &'static str {
        match self {
            DiskFormat::Raw => "raw",
            DiskFormat::Qcow2 => "qcow2",
        }
    }
}

/// A block device attachment from host to guest.
///
/// Represents a disk image attached via virtio-blk.
/// Guest sees this as /dev/{block_id}.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockDevice {
    /// Block device ID (e.g., "vda", "vdb").
    pub block_id: String,
    /// Path to disk image file on host.
    pub disk_path: PathBuf,
    /// Whether to attach read-only.
    pub read_only: bool,
    /// Disk image format.
    pub format: DiskFormat,
}

/// Collection of block device attachments from host to guest.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BlockDevices {
    devices: Vec<BlockDevice>,
}

impl BlockDevices {
    pub fn new() -> Self {
        Self {
            devices: Vec::new(),
        }
    }

    pub fn add(&mut self, device: BlockDevice) {
        self.devices.push(device);
    }

    pub fn devices(&self) -> &[BlockDevice] {
        &self.devices
    }
}

/// Complete configuration for a Box instance.
///
/// BoxConfig contains volume mounts, guest agent entrypoint,
/// communication channel, and additional environment variables.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct InstanceSpec {
    /// Engine type (e.g., Libkrun). Included in config to avoid CLI args.
    #[serde(default)]
    pub engine: VmmKind,
    /// Unique identifier for this box instance.
    /// Used for logging, cgroup naming, and isolation identification.
    pub box_id: String,
    /// Security options for jailer isolation (seccomp, etc.).
    /// On Linux, these control seccomp filtering applied in the shim.
    #[serde(default)]
    pub security: SecurityOptions,
    /// Whether the engine should expose nested virtualization to the guest.
    #[doc(hidden)]
    #[serde(default)]
    pub nested_virtualization: bool,
    pub cpus: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cpus: Option<u8>,
    pub memory_mib: Option<u32>,
    /// Additional memory capacity reserved at boot, in MiB.
    #[serde(default)]
    pub hotplug_mib: u32,
    /// Optional direct Linux boot configuration prepared inside the box before
    /// this specification is assembled.
    #[serde(default)]
    pub kernel: Option<PreparedKernel>,
    /// Filesystem shares from host to guest
    pub fs_shares: FsShares,
    /// Managed-volume paths granted to the host-side jailer before spawn.
    #[serde(skip)]
    pub volume_access: Vec<crate::jailer::PathAccess>,
    /// Block device attachments via virtio-blk
    pub block_devices: BlockDevices,
    /// Guest agent entrypoint (e.g., /boxlite/bin/boxlite-guest)
    pub guest_entrypoint: Entrypoint,
    /// Host-side transport for gRPC communication
    pub transport: boxlite_shared::BoxTransport,
    /// Host-side transport for ready notification (host listens, guest connects when ready)
    pub ready_transport: boxlite_shared::BoxTransport,
    /// Resolved guest rootfs path and assembly strategy (`None` when the engine boots from its built-in initramfs)
    #[serde(default)]
    pub guest_rootfs: Option<GuestRootfs>,
    /// Network provisioning spec passed to the shim subprocess. The shim stands
    /// up the network backend (gvproxy) from this spec, ensuring networking
    /// survives detach operations.
    pub network_backend_spec: Option<crate::net::NetworkBackendSpec>,
    /// Runtime supplies the data endpoint for shared networking. The standard
    /// shim derives its endpoint locally from `network_backend_spec`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_backend_endpoint: Option<crate::net::NetworkBackendEndpoint>,
    /// When true, disable libkrun's automatic TSI fallback.
    /// This ensures NetworkSpec::Disabled leaves the guest with no network interface at all.
    #[serde(default)]
    pub disable_network: bool,
    /// Home directory for boxlite runtime (~/.boxlite or BOXLITE_HOME)
    pub home_dir: PathBuf,
    /// Optional file path to redirect console output (kernel/init messages)
    pub console_output: Option<PathBuf>,
    /// Exit file for shim to write on panic (Podman pattern).
    pub exit_file: PathBuf,
    /// Whether the box should continue running when the parent process exits.
    /// When false, the shim detects parent death via watchdog pipe POLLHUP.
    pub detach: bool,
    /// Optional dual-file checkpoint paths to restore from instead of cold booting.
    #[serde(default)]
    pub checkpoint_restore: Option<CheckpointFiles>,
}

impl InstanceSpec {
    /// Validate the network inputs before staging the shim and again after
    /// decoding its stdin. A mismatched executable must fail before VM boot.
    #[doc(hidden)]
    pub fn validate_shim_network(&self, shared: bool) -> BoxliteResult<()> {
        match (&self.network_backend_endpoint, shared) {
            (None, false) => Ok(()),
            (Some(endpoint), true)
                if cfg!(target_os = "linux")
                    && !self.disable_network
                    && self.network_backend_spec.is_none()
                    && crate::net::gvproxy::is_shared_endpoint(
                        endpoint,
                        &self.home_dir,
                        &self.box_id,
                    ) =>
            {
                Ok(())
            }
            _ => Err(BoxliteError::Network(
                "missing, invalid or conflicting network endpoint for shim".into(),
            )),
        }
    }
}

/// Entrypoint configuration that the guest should run.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Entrypoint {
    pub executable: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn instance_spec() -> InstanceSpec {
        let box_id = crate::BoxIDMint::mint().to_string();
        let home_dir = std::env::temp_dir().join(&box_id);
        InstanceSpec {
            engine: VmmKind::Libkrun,
            box_id,
            security: Default::default(),
            nested_virtualization: false,
            cpus: None,
            memory_mib: None,
            max_cpus: None,
            hotplug_mib: 0,
            kernel: None,
            fs_shares: Default::default(),
            volume_access: Vec::new(),
            block_devices: BlockDevices::new(),
            guest_entrypoint: Entrypoint {
                executable: "/init".into(),
                args: Vec::new(),
                env: Vec::new(),
            },
            transport: boxlite_shared::BoxTransport::unix(home_dir.join("guest.sock")),
            ready_transport: boxlite_shared::BoxTransport::unix(home_dir.join("ready.sock")),
            guest_rootfs: Some(GuestRootfs {
                path: home_dir.join("rootfs"),
                strategy: crate::rootfs::guest::Strategy::Direct,
                kernel: None,
                initrd: None,
                env: Vec::new(),
            }),
            network_backend_spec: None,
            network_backend_endpoint: None,
            disable_network: true,
            console_output: None,
            exit_file: home_dir.join("exit.json"),
            home_dir,
            detach: true,
            checkpoint_restore: None,
        }
    }

    #[test]
    fn test_disk_format_as_str() {
        assert_eq!(DiskFormat::Raw.as_str(), "raw");
        assert_eq!(DiskFormat::Qcow2.as_str(), "qcow2");
    }

    #[test]
    fn test_block_device_creation() {
        let device = BlockDevice {
            block_id: "vda".to_string(),
            disk_path: PathBuf::from("/tmp/test.qcow2"),
            read_only: false,
            format: DiskFormat::Qcow2,
        };

        assert_eq!(device.block_id, "vda");
        assert_eq!(device.disk_path, PathBuf::from("/tmp/test.qcow2"));
        assert!(!device.read_only);
        assert_eq!(device.format, DiskFormat::Qcow2);
    }

    #[test]
    fn test_block_devices() {
        let mut devices = BlockDevices::new();
        assert_eq!(devices.devices().len(), 0);

        devices.add(BlockDevice {
            block_id: "vda".to_string(),
            disk_path: PathBuf::from("/tmp/test.qcow2"),
            read_only: false,
            format: DiskFormat::Qcow2,
        });
        assert_eq!(devices.devices().len(), 1);

        devices.add(BlockDevice {
            block_id: "vdb".to_string(),
            disk_path: PathBuf::from("/tmp/scratch.raw"),
            read_only: true,
            format: DiskFormat::Raw,
        });
        assert_eq!(devices.devices().len(), 2);

        assert_eq!(devices.devices()[0].block_id, "vda");
        assert_eq!(devices.devices()[0].format, DiskFormat::Qcow2);

        assert_eq!(devices.devices()[1].block_id, "vdb");
        assert_eq!(devices.devices()[1].format, DiskFormat::Raw);
        assert!(devices.devices()[1].read_only);
    }

    #[test]
    fn test_block_devices_default() {
        let devices = BlockDevices::default();
        assert_eq!(devices.devices().len(), 0);
    }

    #[test]
    fn test_disk_format_serialization() {
        let raw = DiskFormat::Raw;
        let json = serde_json::to_string(&raw).unwrap();
        let deserialized: DiskFormat = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized, DiskFormat::Raw);

        let qcow2 = DiskFormat::Qcow2;
        let json = serde_json::to_string(&qcow2).unwrap();
        let deserialized: DiskFormat = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized, DiskFormat::Qcow2);
    }

    #[test]
    fn test_vmm_kind_serde_lowercase_and_pascal_aliases() {
        assert_eq!(
            serde_json::to_string(&VmmKind::Libkrun).unwrap(),
            "\"libkrun\""
        );
        assert_eq!(
            serde_json::to_string(&VmmKind::Native).unwrap(),
            "\"native\""
        );
        assert_eq!(
            serde_json::to_string(&VmmKind::Firecracker).unwrap(),
            "\"firecracker\""
        );

        assert_eq!(
            serde_json::from_str::<VmmKind>("\"libkrun\"").unwrap(),
            VmmKind::Libkrun
        );
        assert_eq!(
            serde_json::from_str::<VmmKind>("\"native\"").unwrap(),
            VmmKind::Native
        );
        assert_eq!(
            serde_json::from_str::<VmmKind>("\"Libkrun\"").unwrap(),
            VmmKind::Libkrun
        );
        assert_eq!(
            serde_json::from_str::<VmmKind>("\"Native\"").unwrap(),
            VmmKind::Native
        );
        assert_eq!(
            serde_json::from_str::<VmmKind>("\"Firecracker\"").unwrap(),
            VmmKind::Firecracker
        );
        assert_eq!(VmmKind::Libkrun.to_string(), "libkrun");
        assert_eq!(VmmKind::Native.to_string(), "native");
        assert_eq!(
            VmmKind::parse_selectable("libkrun").unwrap(),
            VmmKind::Libkrun
        );
        assert_eq!(
            VmmKind::parse_selectable("native").unwrap(),
            VmmKind::Native
        );
        for invalid in ["", "Native", "firecracker", "qemu"] {
            let err = VmmKind::parse_selectable(invalid).unwrap_err();
            assert!(
                matches!(err, BoxliteError::InvalidArgument(_)),
                "{invalid}: {err:?}"
            );
            assert!(
                err.to_string()
                    .contains("expected \"libkrun\" or \"native\"")
            );
        }
        assert!(VmmKind::Libkrun.validate_selectable().is_ok());
        assert!(VmmKind::Native.validate_selectable().is_ok());
        assert!(matches!(
            VmmKind::Firecracker.validate_selectable(),
            Err(BoxliteError::Unsupported(_))
        ));
    }

    #[test]
    fn test_block_device_serialization() {
        let device = BlockDevice {
            block_id: "vda".to_string(),
            disk_path: PathBuf::from("/tmp/test.qcow2"),
            read_only: true,
            format: DiskFormat::Qcow2,
        };

        let json = serde_json::to_string(&device).unwrap();
        let deserialized: BlockDevice = serde_json::from_str(&json).unwrap();

        assert_eq!(deserialized.block_id, "vda");
        assert_eq!(deserialized.disk_path, PathBuf::from("/tmp/test.qcow2"));
        assert!(deserialized.read_only);
        assert_eq!(deserialized.format, DiskFormat::Qcow2);
    }
}
