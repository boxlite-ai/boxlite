//! Disk-only archive manifest, versioning, and extraction.

use super::container::build_zstd_tar_archive;
#[cfg(test)]
use super::container::{extract_with_manifest_precheck, sha256_file};
use super::format::{ManifestKind, inspect_manifest_kind};
use crate::disk::constants::filenames as disk_filenames;
use crate::runtime::options::BoxOptions;
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use serde::{Deserialize, Serialize};
use std::path::Path;

pub(crate) const ARCHIVE_VERSION: u32 = 3;
pub(crate) const CAPABILITY_POLICY_ARCHIVE_VERSION: u32 = 4;
pub(crate) const PUBLISHED_PORTS_ARCHIVE_VERSION: u32 = 5;
pub(crate) const FRACTIONAL_CPUS_ARCHIVE_VERSION: u32 = 6;
pub(crate) const MANAGED_MOUNTS_ARCHIVE_VERSION: u32 = 7;
const CPU_CAPACITY_VERSION: u32 = 8;
// The legacy, untagged disk range ends before the draft checkpoint version.
pub(crate) const MAX_SUPPORTED_VERSION: u32 = MANAGED_MOUNTS_ARCHIVE_VERSION;

pub(crate) fn archive_version_for_options(options: &BoxOptions) -> u32 {
    if options.max_cpus.is_some() {
        CPU_CAPACITY_VERSION
    } else if !options.mounts.is_empty()
        || options.volumes.iter().any(|m| m.managed_volume.is_some())
    {
        MANAGED_MOUNTS_ARCHIVE_VERSION
    } else if options
        .cpu_count()
        .is_ok_and(|c| c.is_some_and(|c| c.is_fractional()))
    {
        FRACTIONAL_CPUS_ARCHIVE_VERSION
    } else if !options.ports.is_empty() {
        PUBLISHED_PORTS_ARCHIVE_VERSION
    } else if options.advanced.capabilities().is_none() {
        ARCHIVE_VERSION
    } else {
        CAPABILITY_POLICY_ARCHIVE_VERSION
    }
}

/// Disk-only archive manifest stored as `manifest.json` inside `.boxlite` archives (v1–v8).
#[derive(Debug)]
pub struct ArchiveManifest {
    pub version: u32,
    pub box_name: Option<String>,
    pub image: String,
    pub box_options: Option<BoxOptions>,
    pub guest_disk_checksum: String,
    pub container_disk_checksum: String,
    pub exported_at: String,
}

#[derive(Serialize)]
struct ArchiveManifestWireRef<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    format: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    format_version: Option<u32>,
    box_name: &'a Option<String>,
    image: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    box_options: &'a Option<BoxOptions>,
    guest_disk_checksum: &'a str,
    container_disk_checksum: &'a str,
    exported_at: &'a str,
}

impl Serialize for ArchiveManifest {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let reserved = self
            .box_options
            .as_ref()
            .is_some_and(|o| o.max_cpus.is_some());
        if (reserved && self.version != CPU_CAPACITY_VERSION)
            || (!reserved && !(1..=MAX_SUPPORTED_VERSION).contains(&self.version))
        {
            return Err(serde::ser::Error::custom(format!(
                "Unsupported disk archive version {} (supported: 1..={MAX_SUPPORTED_VERSION})",
                self.version
            )));
        }
        ArchiveManifestWireRef {
            version: (!reserved).then_some(self.version),
            format: reserved.then_some("disk"),
            format_version: reserved.then_some(self.version),
            box_name: &self.box_name,
            image: &self.image,
            box_options: &self.box_options,
            guest_disk_checksum: &self.guest_disk_checksum,
            container_disk_checksum: &self.container_disk_checksum,
            exported_at: &self.exported_at,
        }
        .serialize(serializer)
    }
}

fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

#[derive(Deserialize)]
struct ArchiveManifestRaw {
    #[serde(default, deserialize_with = "present")]
    version: Option<u32>,
    #[serde(default, deserialize_with = "present")]
    format: Option<String>,
    #[serde(default, deserialize_with = "present")]
    format_version: Option<u32>,
    #[serde(default)]
    memory_checkpoint: Option<serde::de::IgnoredAny>,
    box_name: Option<String>,
    image: String,
    #[serde(
        default,
        deserialize_with = "crate::runtime::cpu_count::deserialize_options"
    )]
    box_options: Option<BoxOptions>,
    guest_disk_checksum: Option<String>,
    container_disk_checksum: String,
    exported_at: String,
}

impl<'de> Deserialize<'de> for ArchiveManifest {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = ArchiveManifestRaw::deserialize(deserializer)?;
        if raw.format.as_deref() == Some("full") {
            return Err(serde::de::Error::custom(
                "full checkpoint is not a disk archive",
            ));
        }
        let capacity = raw.box_options.as_ref().and_then(|o| o.max_cpus);
        let version = match (
            raw.version,
            raw.format.as_deref(),
            raw.format_version,
            capacity,
        ) {
            (Some(v @ 1..=MAX_SUPPORTED_VERSION), None, None, None) => v,
            (None, Some("disk"), Some(CPU_CAPACITY_VERSION), Some(max)) => {
                let options = raw
                    .box_options
                    .as_ref()
                    .ok_or_else(|| serde::de::Error::missing_field("box_options"))?;
                if options.advanced.vmm != Some(crate::vmm::VmmKind::Native)
                    || !(options
                        .allocation()
                        .map_err(serde::de::Error::custom)?
                        .vcpus()..=64)
                        .contains(&max)
                {
                    return Err(serde::de::Error::custom("invalid max_cpus"));
                }
                CPU_CAPACITY_VERSION
            }
            (None, Some("disk"), Some(CPU_CAPACITY_VERSION), None) => {
                return Err(serde::de::Error::custom(
                    "Unsupported disk archive version 8 without max_cpus",
                ));
            }
            _ => {
                return Err(serde::de::Error::custom(
                    "invalid disk archive version or format",
                ));
            }
        };
        if raw.memory_checkpoint.is_some() {
            return Err(serde::de::Error::custom(
                "disk-only ArchiveManifest must not contain a non-null 'memory_checkpoint'",
            ));
        }
        Ok(Self {
            version,
            box_name: raw.box_name,
            image: raw.image,
            box_options: raw.box_options,
            guest_disk_checksum: raw
                .guest_disk_checksum
                .ok_or_else(|| serde::de::Error::missing_field("guest_disk_checksum"))?,
            container_disk_checksum: raw.container_disk_checksum,
            exported_at: raw.exported_at,
        })
    }
}

/// Parse and validate a disk-only archive manifest from raw JSON bytes.
pub(crate) fn parse_manifest(bytes: &[u8]) -> BoxliteResult<ArchiveManifest> {
    match inspect_manifest_kind(bytes)? {
        ManifestKind::TaggedDisk(CPU_CAPACITY_VERSION) => {
            serde_json::from_slice(bytes).map_err(|e| {
                BoxliteError::Storage(format!(
                    "Invalid disk archive version {CPU_CAPACITY_VERSION}: {e}"
                ))
            })
        }
        ManifestKind::LegacyDisk(1..=MAX_SUPPORTED_VERSION) => serde_json::from_slice(bytes)
            .map_err(|e| BoxliteError::Storage(format!("Invalid manifest: {e}"))),
        ManifestKind::LegacyDisk(v) => Err(BoxliteError::Storage(format!(
            "Unsupported archive version {v} (max supported: {MAX_SUPPORTED_VERSION}). Upgrade boxlite."
        ))),
        ManifestKind::TaggedDisk(v) if v > CPU_CAPACITY_VERSION => {
            Err(BoxliteError::Storage(format!(
                "Unsupported disk archive version {v} (max supported: {CPU_CAPACITY_VERSION}). Upgrade boxlite."
            )))
        }
        ManifestKind::TaggedDisk(v) => Err(BoxliteError::Storage(format!(
            "Invalid tagged disk archive version {v}: versions 1..={MAX_SUPPORTED_VERSION} must use legacy format"
        ))),
        ManifestKind::FullCheckpoint(_) | ManifestKind::LegacyFullDraft => {
            Err(BoxliteError::Unsupported(
                "importing full memory checkpoint archives is not supported by this VMM backend"
                    .into(),
            ))
        }
    }
}

/// Build a zstd-compressed disk-only `.boxlite` archive.
pub(crate) fn build_archive(
    output_path: &Path,
    manifest: &ArchiveManifest,
    container_disk: &Path,
    compression_level: i32,
) -> BoxliteResult<()> {
    let manifest_bytes = serde_json::to_vec_pretty(manifest)
        .map_err(|e| BoxliteError::Storage(format!("Failed to serialize manifest: {e}")))?;
    build_zstd_tar_archive(
        output_path,
        &manifest_bytes,
        &[(container_disk, disk_filenames::CONTAINER_DISK)],
        compression_level,
    )
}

#[cfg(test)]
pub(crate) fn extract_and_verify(
    archive_path: &Path,
    temp_root: &Path,
) -> BoxliteResult<(ArchiveManifest, tempfile::TempDir)> {
    let (manifest, temp_dir) =
        extract_with_manifest_precheck(archive_path, temp_root, parse_manifest)?;
    let extracted_container = temp_dir.path().join(disk_filenames::CONTAINER_DISK);
    if !extracted_container.exists() {
        return Err(BoxliteError::Storage(format!(
            "Invalid archive: {} not found",
            disk_filenames::CONTAINER_DISK
        )));
    }
    if !manifest.container_disk_checksum.is_empty() {
        let actual = sha256_file(&extracted_container)?;
        if actual != manifest.container_disk_checksum {
            return Err(BoxliteError::Storage(format!(
                "Container disk checksum mismatch: expected {}, got {actual}",
                manifest.container_disk_checksum
            )));
        }
    }
    Ok((manifest, temp_dir))
}
