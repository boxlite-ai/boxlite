//! Archive operations for box export and import.

mod container;
pub(crate) mod disk;
pub(crate) mod format;
pub(crate) mod full;
#[cfg(test)]
mod tests;

pub(crate) const MANIFEST_FILENAME: &str = "manifest.json";
pub(crate) const MAX_MANIFEST_BYTES: usize = 1024 * 1024;

#[cfg(test)]
pub(crate) use container::{build_zstd_tar_archive, extract_archive};
pub(crate) use container::{
    extract_with_manifest_precheck, move_file, sha256_file, sparse_sha256_file,
};
pub use disk::ArchiveManifest;
#[allow(unused_imports, reason = "used by checkpoint export PR")]
pub(crate) use full::build_full_archive;
pub use full::{FullCheckpointManifest, MemoryCheckpointMetadata};
pub(crate) use full::{GUEST_ROOTFS_FILENAME, MEMORY_FILENAME, STATE_FILENAME};
