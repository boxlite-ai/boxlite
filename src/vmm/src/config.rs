// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! Machine configuration and boundary validation.

use std::{
    fmt,
    path::{Path, PathBuf},
};

use crate::error::{Error, Result};

/// Largest vCPU count a guest can use. The M1 guest kernel configuration sets
/// `CONFIG_NR_CPUS=64`, so further vCPUs would never run guest code; the
/// count also stays well under the 254 xAPIC ids an x86 MP table can list.
pub(crate) const MAX_VCPUS: u8 = 64;

#[cfg(any(test, target_arch = "x86_64"))]
pub(crate) fn cpu_mask(count: u8) -> u64 {
    u64::MAX >> (u64::BITS - u32::from(count))
}

/// Bytes of the command line the kernel copies, NUL included
/// (`COMMAND_LINE_SIZE` in `arch/x86/include/asm/setup.h`).
pub(crate) const MAX_CMDLINE_BYTES: usize = 2048;

/// How many disks a VM may have.
pub(crate) const MAX_DISKS: usize = 8;

/// The format of a disk image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiskFormat {
    /// A flat image: byte `n` of the file is byte `n` of the disk.
    Raw,
    /// A qcow2 image; the backing file its header names is read through.
    Qcow2,
}

/// A disk image the guest sees as a virtio-blk device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiskConfig {
    /// Nonempty, unique host control ID; independent of guest enumeration.
    pub block_id: String,
    /// The image file.
    pub path: PathBuf,
    /// The image format, stated rather than probed: the runtime always knows
    /// what it created.
    pub format: DiskFormat,
    /// Whether the guest may write to it.
    pub read_only: bool,
}

/// Source for a guest boot artifact (kernel ELF64 or initramfs archive).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BootBlob {
    /// Load from a filesystem path.
    Path(PathBuf),
    /// Load directly from an embedded static byte slice.
    Bytes(&'static [u8]),
}

impl BootBlob {
    /// Returns the filesystem path when backed by [`BootBlob::Path`].
    pub fn as_path(&self) -> Option<&Path> {
        match self {
            Self::Path(path) => Some(path.as_path()),
            Self::Bytes(_) => None,
        }
    }

    /// Returns the embedded bytes when backed by [`BootBlob::Bytes`].
    pub fn as_bytes(&self) -> Option<&'static [u8]> {
        match self {
            Self::Path(_) => None,
            Self::Bytes(bytes) => Some(bytes),
        }
    }
}

impl From<PathBuf> for BootBlob {
    fn from(path: PathBuf) -> Self {
        Self::Path(path)
    }
}

impl From<&'static [u8]> for BootBlob {
    fn from(bytes: &'static [u8]) -> Self {
        Self::Bytes(bytes)
    }
}

impl fmt::Display for BootBlob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Path(path) => write!(f, "{}", path.display()),
            Self::Bytes(_) => f.write_str("<builtin>"),
        }
    }
}

/// The machine the VMM builds. The M2 engine adapter fills it from the
/// runtime's `InstanceSpec`, whose `memory_mib` field shares the name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VmConfig {
    /// Number of vCPUs online at boot, `1..=max_vcpus`.
    pub vcpu_count: u8,
    /// Number of vCPUs the guest's topology lists, `vcpu_count..=MAX_VCPUS`.
    /// The rest stay parked, with no thread, until the host grants them.
    pub max_vcpus: u8,
    /// Require nested KVM on cold boot. Set to false for ordinary guests.
    pub nested_virtualization: bool,
    /// Guest RAM in MiB; must be nonzero and fit the host and boot layout.
    pub memory_mib: u32,
    /// The ELF kernel image to load.
    pub kernel: BootBlob,
    /// The kernel command line: printable ASCII, under `MAX_CMDLINE_BYTES`.
    pub cmdline: String,
    /// The uncompressed newc archive to load as the initramfs, if any.
    pub initramfs: Option<BootBlob>,
    /// The disks, in order: disk 0 is `vda`, disk 1 is `vdb`, and so on;
    /// `Vm::new` names each one on the command line so the kernel probes it.
    pub disks: Vec<DiskConfig>,
    /// Aggregate filesystem device, fixed for the lifetime of this VM.
    pub filesystem: Option<FsConfig>,
    /// Explicit Unix bridges for guest RPC and readiness.
    pub vsock: Option<VsockConfig>,
    /// Linux gvproxy stream endpoint and its configured guest MAC.
    pub network: Option<NetConfig>,
    /// Send hvc0 output to the supplied console sink.
    pub virtio_console: bool,
    /// Hotplug capacity in MiB above `memory_mib`. Zero disables virtio-mem.
    /// A positive capacity must fit the guest's memory block alignment,
    /// physical address limits and available KVM memory slots.
    pub hotplug_mib: u32,
}

/// One virtio-fs device exposing the configured host directories.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FsConfig {
    /// The tag the guest uses when mounting this device.
    pub tag: String,
    /// Export keys, authorized host paths and independent read-only policies.
    pub shares: Vec<FsShareConfig>,
}

/// One directory beneath the aggregate filesystem root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FsShareConfig {
    pub name: String,
    pub path: PathBuf,
    pub read_only: bool,
}

/// Unix socket mappings exposed by the stream-only vsock device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VsockConfig {
    pub cid: u64,
    /// Host listeners forwarding connections to guest ports.
    pub listen: Vec<(u32, PathBuf)>,
    /// Guest connections to host ports forwarding to existing host sockets.
    pub connect: Vec<(u32, PathBuf)>,
}

/// A virtio-net interface connected to a Linux gvproxy stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetConfig {
    pub path: PathBuf,
    pub mac: [u8; 6],
}

/// Machine configuration supplied when cold-restoring a snapshot via
/// [`Vm::from_state`](crate::Vm::from_state).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RestoreConfig {
    /// The disks to attach on cold restore, in slot order (`vda`, `vdb`, ...).
    /// Each active slot must match the saved `block_id` and disk geometry
    /// (`capacity_sectors`, `read_only`, `discard_sector_alignment`).
    /// `boxlite-vmm` does not hash disk image contents; callers must verify
    /// that each supplied disk copy (or qcow2 overlay) belongs to the same
    /// checkpoint.
    pub disks: Vec<DiskConfig>,
    /// The virtio-fs device to rebuild on cold restore, with the boot tag,
    /// export names and read-only policy. Its share paths reopen the saved
    /// session's export roots.
    pub filesystem: Option<FsConfig>,
    /// Whether cold restore rebinds virtio-fs export roots and live children to
    /// the supplied directories' current host `(dev, ino)` identities instead
    /// of verifying saved identities and file handles. Defaults to `false`.
    pub rebind_fs_roots: bool,
    /// The vsock mappings to bind on cold restore, when the snapshot held a
    /// vsock device. Its CID and connect mappings must repeat the source's;
    /// listen paths must be free while the source still holds its own.
    pub vsock: Option<VsockConfig>,
    /// The virtio-net endpoint to connect on cold restore, when the snapshot
    /// held a network device. Its MAC must equal the source's; its gvproxy
    /// path must be a fresh instance, because gvproxy serves one VM.
    pub network: Option<NetConfig>,
    /// Whether the snapshot being restored uses nested virtualization.
    ///
    /// Must match the snapshot's recorded nesting state: restoring a nested
    /// snapshot with `false` or a non-nested snapshot with `true` fails closed.
    pub nested_virtualization: bool,
}

fn validate_disks(disks: &[DiskConfig]) -> Result<()> {
    if disks.len() > MAX_DISKS {
        return Err(Error::InvalidDiskCount(disks.len()));
    }
    for (index, disk) in disks.iter().enumerate() {
        if disk.block_id.is_empty()
            || disks[..index]
                .iter()
                .any(|other| other.block_id == disk.block_id)
        {
            return Err(Error::InvalidDiskId(disk.block_id.clone()));
        }
    }
    Ok(())
}

impl RestoreConfig {
    /// Checks static restore configuration without calling the host.
    #[cfg_attr(
        not(all(target_os = "linux", target_arch = "x86_64")),
        expect(dead_code, reason = "Only Linux x86_64 restores snapshots yet.")
    )]
    pub(crate) fn validate(&self) -> Result<()> {
        validate_disks(&self.disks)
    }
}

impl VmConfig {
    #[cfg(test)]
    pub(crate) fn validate_device_less(&self) -> Result<()> {
        if !self.disks.is_empty()
            || self.filesystem.is_some()
            || self.vsock.is_some()
            || self.network.is_some()
            || self.virtio_console
            || self.hotplug_mib > 0
        {
            return Err(Error::Control {
                operation: "new_device_less",
                reason: crate::ControlReason::UnsupportedDevice,
            });
        }
        self.validate()
    }

    /// Prepend the boot limit before any caller-supplied kernel or init arguments.
    #[cfg(any(test, all(target_os = "linux", target_arch = "x86_64")))]
    pub(crate) fn kernel_cmdline(&self) -> Result<std::borrow::Cow<'_, str>> {
        if self.max_vcpus == self.vcpu_count {
            return Ok(self.cmdline.as_str().into());
        }
        let cmdline = match self.cmdline.as_str() {
            "" => format!("maxcpus={}", self.vcpu_count),
            args => format!("maxcpus={} {args}", self.vcpu_count),
        };
        if cmdline.len() >= MAX_CMDLINE_BYTES {
            return Err(Error::InvalidCommandLine("2048 bytes or longer"));
        }
        Ok(cmdline.into())
    }

    /// Checks static configuration without calling the host. VM creation
    /// checks host and boot address limits before allocating RAM. The budget
    /// for the `virtio_mmio.device=` arguments that `devices::add_all` prepends is
    /// checked in `add_all`, after the host VM and the disk images exist.
    pub(crate) fn validate(&self) -> Result<()> {
        if !(1..=MAX_VCPUS).contains(&self.vcpu_count) {
            return Err(Error::InvalidVcpuCount(self.vcpu_count));
        }
        if !(self.vcpu_count..=MAX_VCPUS).contains(&self.max_vcpus) {
            return Err(Error::InvalidMaxVcpus {
                max: self.max_vcpus,
                online: self.vcpu_count,
            });
        }
        if self.memory_mib == 0 {
            return Err(Error::InvalidMemorySize(self.memory_mib));
        }
        validate_disks(&self.disks)?;
        if self.cmdline.len() >= MAX_CMDLINE_BYTES {
            return Err(Error::InvalidCommandLine("2048 bytes or longer"));
        }
        // linux-loader's `Cmdline` refuses anything else once it has trimmed
        // surrounding whitespace.
        if !self
            .cmdline
            .bytes()
            .all(|byte| (b' '..=b'~').contains(&byte))
        {
            return Err(Error::InvalidCommandLine("not printable ASCII"));
        }
        if !(u64::from(self.hotplug_mib) << 20).is_multiple_of(crate::hotplug::SLOT_SIZE) {
            return Err(Error::InvalidHotplugSize(self.hotplug_mib));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        error::Error as _,
        path::{Path, PathBuf},
    };

    use super::{
        BootBlob, DiskConfig, DiskFormat, MAX_CMDLINE_BYTES, MAX_DISKS, MAX_VCPUS, RestoreConfig,
        VmConfig,
    };
    use crate::error::Error;

    fn config(vcpu_count: u8, memory_mib: u32) -> VmConfig {
        VmConfig {
            vcpu_count,
            max_vcpus: vcpu_count,
            memory_mib,
            kernel: PathBuf::from("vmlinux").into(),
            cmdline: "console=ttyS0".into(),
            initramfs: None,
            disks: Vec::new(),
            filesystem: None,
            vsock: None,
            network: None,
            virtio_console: false,
            nested_virtualization: false,
            hotplug_mib: 0,
        }
    }

    #[test]
    fn rejects_more_disks_than_the_slots_and_names_can_take() {
        let disk = DiskConfig {
            block_id: "container".into(),
            path: "disk.raw".into(),
            format: DiskFormat::Raw,
            read_only: false,
        };
        VmConfig {
            disks: (0..MAX_DISKS)
                .map(|index| DiskConfig {
                    block_id: format!("disk-{index}"),
                    ..disk.clone()
                })
                .collect(),
            ..config(1, 1)
        }
        .validate()
        .unwrap();
        let error = VmConfig {
            disks: vec![disk; MAX_DISKS + 1],
            ..config(1, 1)
        }
        .validate()
        .unwrap_err();
        assert!(matches!(error, Error::InvalidDiskCount(n) if n == MAX_DISKS + 1));
        assert_eq!(error.to_string(), "too many disks: 9");
        assert!(error.source().is_none());
    }

    #[test]
    fn rejects_command_lines_the_kernel_cannot_take() {
        let with = |cmdline: String| VmConfig {
            cmdline,
            ..config(1, 1)
        };
        with("a".repeat(MAX_CMDLINE_BYTES - 1)).validate().unwrap();
        for (cmdline, reason) in [
            ("a".repeat(MAX_CMDLINE_BYTES), "2048 bytes or longer"),
            ("console=ttyS0\0".into(), "not printable ASCII"),
            ("console=ttyS0\n".into(), "not printable ASCII"),
        ] {
            let error = with(cmdline).validate().unwrap_err();
            assert!(matches!(error, Error::InvalidCommandLine(_)));
            assert_eq!(
                error.to_string(),
                format!("invalid kernel command line: {reason}")
            );
        }
    }

    #[test]
    fn static_validation_accepts_nonzero_memory_above_the_x86_low_ram_band() {
        assert!(config(MAX_VCPUS, u32::MAX).validate().is_ok());
        assert!(config(1, 3073).validate().is_ok());
    }

    #[test]
    fn rejects_invalid_counts_and_zero_memory_with_typed_errors() {
        for (config, message) in [
            (config(0, 1), "invalid vCPU count: 0"),
            (config(65, 1), "invalid vCPU count: 65"),
            (config(1, 0), "invalid memory size: 0 MiB"),
        ] {
            let error = config.validate().unwrap_err();
            assert_eq!(error.to_string(), message);
            assert!(matches!(
                error,
                Error::InvalidVcpuCount(_) | Error::InvalidMemorySize(0)
            ));
            assert!(error.source().is_none(), "{config:?}");
        }
        config(1, 1).validate().unwrap();
    }

    #[test]
    fn the_maximum_spans_the_online_count_to_max_vcpus() {
        let with = |online, max_vcpus| VmConfig {
            max_vcpus,
            ..config(online, 1)
        };
        with(2, 2).validate().unwrap();
        with(1, MAX_VCPUS).validate().unwrap();
        for (online, max) in [(2, 1), (1, MAX_VCPUS + 1)] {
            let error = with(online, max).validate().unwrap_err();
            assert!(
                matches!(error, Error::InvalidMaxVcpus { max: m, online: o } if m == max && o == online),
                "{error:?}"
            );
            assert!(error.source().is_none());
        }
    }

    #[test]
    fn only_parked_vcpus_prepend_a_boot_limit() {
        let mut vm = config(2, 1);
        vm.cmdline = "console=ttyS0 maxcpus=4 -- init".into();
        assert_eq!(vm.kernel_cmdline().unwrap(), vm.cmdline);
        vm.max_vcpus = 4;
        assert_eq!(
            vm.kernel_cmdline().unwrap(),
            "maxcpus=2 console=ttyS0 maxcpus=4 -- init"
        );

        vm.cmdline.clear();
        assert_eq!(vm.kernel_cmdline().unwrap(), "maxcpus=2");
        vm.cmdline = "a".repeat(MAX_CMDLINE_BYTES - "maxcpus=2 ".len() - 1);
        assert_eq!(vm.kernel_cmdline().unwrap().len(), MAX_CMDLINE_BYTES - 1);
        vm.cmdline.push('a');
        assert!(matches!(
            vm.kernel_cmdline(),
            Err(Error::InvalidCommandLine(_))
        ));
    }

    #[test]
    fn restore_config_defaults_rebind_fs_roots_to_false() {
        let cfg = RestoreConfig::default();
        assert!(!cfg.rebind_fs_roots);
        assert!(!cfg.nested_virtualization);
    }

    #[test]
    fn boot_blob_accessors_conversions_and_display() {
        let path_blob = BootBlob::from(PathBuf::from("/boot/vmlinux"));
        assert_eq!(path_blob.as_path(), Some(Path::new("/boot/vmlinux")));
        assert_eq!(path_blob.as_bytes(), None);
        assert_eq!(path_blob.to_string(), "/boot/vmlinux");

        const DATA: &[u8] = b"\x7fELF";
        let bytes_blob = BootBlob::from(DATA);
        assert_eq!(bytes_blob.as_path(), None);
        assert_eq!(bytes_blob.as_bytes(), Some(DATA));
        assert_eq!(bytes_blob.to_string(), "<builtin>");
        assert_ne!(path_blob, bytes_blob);
    }
}
