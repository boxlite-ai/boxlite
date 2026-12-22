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
#[allow(unused_imports, reason = "used by checkpoint import/export PRs")]
pub(crate) use container::{move_file, sha256_file, sparse_sha256_file};
pub use disk::ArchiveManifest;
pub use full::{FullCheckpointManifest, MemoryCheckpointMetadata};
#[allow(unused_imports, reason = "used by checkpoint import/export PRs")]
pub(crate) use full::{GUEST_ROOTFS_FILENAME, MEMORY_FILENAME, STATE_FILENAME, build_full_archive};
