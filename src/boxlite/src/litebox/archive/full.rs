//! Full memory checkpoint archive manifest and metadata.

use std::path::Path;

use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use serde::{Deserialize, Serialize};

use super::container::build_zstd_tar_archive;
use super::format::{ManifestKind, inspect_manifest_kind};
use crate::disk::constants::filenames as disk_filenames;
use crate::runtime::options::BoxOptions;

pub(crate) const MAX_SUPPORTED_FULL_VERSION: u32 = FullCheckpointManifest::FORMAT_VERSION;

/// VM state metadata filename inside full checkpoint archives and `box_home/checkpoint/`.
pub(crate) const STATE_FILENAME: &str = "state";

/// Raw guest RAM filename inside full checkpoint archives and `box_home/checkpoint/`.
pub(crate) const MEMORY_FILENAME: &str = "memory";

/// Guest rootfs disk filename inside full checkpoint archives and `box_home/checkpoint/`.
pub(crate) const GUEST_ROOTFS_FILENAME: &str = "guest-rootfs.ext4";

/// Full VM memory and device checkpoint metadata stored in `format: "full"` manifests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryCheckpointMetadata {
    /// Logical size of `memory` (raw guest RAM) in bytes (Runner #3106 contract).
    pub memory_size_bytes: u64,
    /// Lowercase VMM engine identifier that captured the checkpoint (`"native"`).
    pub engine: String,
    /// Host checkpoint platform identifier (e.g. `"linux-x86_64-kvm"`).
    pub platform: String,
    /// Container ID associated with the saved guest state.
    pub container_id: String,
    /// SHA-256 checksum of `state` (`sha256:<hex>`).
    pub state_checksum: String,
    /// Logical size of `state` in bytes.
    pub state_size_bytes: u64,
    /// Canonical sparse SHA-256 checksum of `memory` (`sparse-sha256:<hex>`).
    pub memory_checksum: String,
    /// SHA-256 checksum of `guest-rootfs.ext4` (`sha256:<hex>`), when the
    /// checkpoint carries a disk-backed guest rootfs. Omitted for initramfs
    /// native checkpoints whose rootfs resides in guest memory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guest_rootfs_checksum: Option<String>,
    /// Preserve a runtime egress block without removing the saved NIC. An empty
    /// `box_options.network` allowlist alone would allow all outbound traffic.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub outbound_disabled: bool,
    /// Normalized host CPU model string captured when the checkpoint was exported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_model: Option<String>,
    /// Canonical `v1` host CPU fingerprint for pre-extraction compatibility checks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_fingerprint: Option<String>,
}

/// Manifest for a full memory checkpoint archive (`format: "full"`).
#[derive(Debug, Clone)]
pub struct FullCheckpointManifest {
    pub format_version: u32,
    pub box_name: Option<String>,
    pub image: String,
    pub box_options: BoxOptions,
    pub memory_checkpoint: MemoryCheckpointMetadata,
    pub container_disk_checksum: String,
    pub exported_at: String,
}

#[derive(Serialize)]
struct FullCheckpointWireRef<'a> {
    format: &'static str,
    format_version: u32,
    box_name: &'a Option<String>,
    image: &'a str,
    box_options: &'a BoxOptions,
    memory_checkpoint: &'a MemoryCheckpointMetadata,
    container_disk_checksum: &'a str,
    exported_at: &'a str,
}

fn deserialize_present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<()>, D::Error> {
    let _ = Option::<serde::de::IgnoredAny>::deserialize(d)?;
    Ok(Some(()))
}

#[derive(Deserialize)]
struct FullCheckpointRaw {
    format: String,
    format_version: u32,
    #[serde(default, deserialize_with = "deserialize_present")]
    version: Option<()>,
    box_name: Option<String>,
    image: String,
    #[serde(deserialize_with = "crate::runtime::cpu_count::deserialize_options")]
    box_options: BoxOptions,
    memory_checkpoint: MemoryCheckpointMetadata,
    container_disk_checksum: String,
    exported_at: String,
}

impl Serialize for FullCheckpointManifest {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        if self.box_options.deny_net.is_some() {
            return Err(serde::ser::Error::custom(
                "full checkpoints cannot represent extended outbound rules",
            ));
        }
        if self.format_version == 0 || self.format_version > MAX_SUPPORTED_FULL_VERSION {
            return Err(serde::ser::Error::custom(format!(
                "Unsupported full checkpoint version {} (supported: 1..={MAX_SUPPORTED_FULL_VERSION})",
                self.format_version
            )));
        }
        FullCheckpointWireRef {
            format: "full",
            format_version: self.format_version,
            box_name: &self.box_name,
            image: &self.image,
            box_options: &self.box_options,
            memory_checkpoint: &self.memory_checkpoint,
            container_disk_checksum: &self.container_disk_checksum,
            exported_at: &self.exported_at,
        }
        .serialize(s)
    }
}

impl<'de> Deserialize<'de> for FullCheckpointManifest {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let r = FullCheckpointRaw::deserialize(d)?;
        if r.box_options.deny_net.is_some() {
            return Err(serde::de::Error::custom(
                "full checkpoints cannot represent extended outbound rules",
            ));
        }
        if r.format != "full"
            || !(1..=MAX_SUPPORTED_FULL_VERSION).contains(&r.format_version)
            || r.version.is_some()
        {
            return Err(serde::de::Error::custom(format!(
                "expected format \"full\", format_version in 1..={MAX_SUPPORTED_FULL_VERSION}, and no version"
            )));
        }
        Ok(Self {
            format_version: r.format_version,
            box_name: r.box_name,
            image: r.image,
            box_options: r.box_options,
            memory_checkpoint: r.memory_checkpoint,
            container_disk_checksum: r.container_disk_checksum,
            exported_at: r.exported_at,
        })
    }
}

impl FullCheckpointManifest {
    pub const FORMAT_VERSION: u32 = 1;

    /// Parse and validate a full checkpoint manifest from raw JSON bytes.
    pub fn from_json_slice(bytes: &[u8]) -> BoxliteResult<Self> {
        match inspect_manifest_kind(bytes)? {
            ManifestKind::FullCheckpoint(v) if (1..=MAX_SUPPORTED_FULL_VERSION).contains(&v) => {
                serde_json::from_slice(bytes).map_err(|e| {
                    BoxliteError::Storage(format!("Invalid full checkpoint manifest: {e}"))
                })
            }
            ManifestKind::FullCheckpoint(v) => Err(BoxliteError::Storage(format!(
                "Unsupported full checkpoint version {v} (max supported: {MAX_SUPPORTED_FULL_VERSION}). Upgrade boxlite."
            ))),
            _ => Err(BoxliteError::Storage(
                "Invalid manifest: expected full checkpoint format".into(),
            )),
        }
    }

    /// Serialize this manifest to pretty JSON bytes.
    pub fn to_json_bytes(&self) -> BoxliteResult<Vec<u8>> {
        serde_json::to_vec_pretty(self).map_err(|e| {
            BoxliteError::Storage(format!("Failed to serialize full checkpoint manifest: {e}"))
        })
    }
}

/// Build a zstd-compressed `.boxlite` archive carrying a full memory/device checkpoint (`format: "full"`).
pub(crate) fn build_full_archive(
    output_path: &Path,
    manifest: &FullCheckpointManifest,
    container_disk: &Path,
    state_path: &Path,
    memory_path: &Path,
    guest_rootfs_path: Option<&Path>,
    compression_level: i32,
) -> BoxliteResult<()> {
    let manifest_bytes = manifest.to_json_bytes()?;
    let mut members = vec![
        (container_disk, disk_filenames::CONTAINER_DISK),
        (state_path, STATE_FILENAME),
        (memory_path, MEMORY_FILENAME),
    ];
    if let Some(guest_rootfs_path) = guest_rootfs_path {
        members.push((guest_rootfs_path, GUEST_ROOTFS_FILENAME));
    }
    build_zstd_tar_archive(output_path, &manifest_bytes, &members, compression_level)
}
