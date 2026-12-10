//! Full memory checkpoint archive manifest and metadata.

use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use serde::{Deserialize, Serialize};

use super::format::{ManifestKind, inspect_manifest_kind};
use crate::runtime::options::BoxOptions;

pub(crate) const MAX_SUPPORTED_FULL_VERSION: u32 = FullCheckpointManifest::FORMAT_VERSION;

/// VMM-independent metadata for a full memory checkpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryCheckpointMetadata {
    pub memory_size_bytes: u64,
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
        if !(1..=MAX_SUPPORTED_FULL_VERSION).contains(&self.format_version) {
            return Err(BoxliteError::Storage(format!(
                "Unsupported full checkpoint version {} (supported: 1..={MAX_SUPPORTED_FULL_VERSION})",
                self.format_version
            )));
        }
        serde_json::to_vec_pretty(self).map_err(|e| {
            BoxliteError::Storage(format!("Failed to serialize full checkpoint manifest: {e}"))
        })
    }
}
