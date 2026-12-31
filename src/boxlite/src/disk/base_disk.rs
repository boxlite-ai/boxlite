//! Base disk management — fork-point tracking for clone bases and rootfs cache.
//!
//! `BaseDiskManager` creates, tracks, and cleans up immutable base disks
//! (fork points) for clone operations. Snapshots have their own manager
//! (`SnapshotManager` in `litebox/snapshot_mgr.rs`).
//!
//! # Flat File Layout
//!
//! All backing files live as flat files in `bases/` with Base62 8-char IDs:
//! - `bases/{base_disk_id}.qcow2` — clone base container disk
//!
//! # DB-Based Ref Tracking
//!
//! Box→base dependencies are tracked in the `base_disk_ref` table.
//! `try_gc_base()` queries the DB to determine if a clone base has any
//! dependents. If none exist, the base is deleted and GC cascades to the
//! parent base disk.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

#[cfg(test)]
use boxlite_shared::errors::BoxliteError;
use boxlite_shared::errors::BoxliteResult;
use serde::{Deserialize, Serialize};

use crate::db::base_disk::BaseDiskStore;
use crate::runtime::id::{BaseDiskID, BaseDiskIDMint};

// ============================================================================
// Domain Types
// ============================================================================

/// Kind of base disk — determines lifecycle rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BaseDiskKind {
    /// User-named snapshot. NOT auto-deleted by GC.
    Snapshot,
    /// Clone base. Auto-deleted via index-find GC when no dependents exist.
    CloneBase,
    /// Global guest rootfs cache (`source_box_id = "__global__"`).
    Rootfs,
}

impl BaseDiskKind {
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            Self::Snapshot => "snapshot",
            Self::CloneBase => "clone_base",
            Self::Rootfs => "rootfs",
        }
    }
}

/// Base disk data (serialized to JSON blob in the database).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BaseDisk {
    pub id: BaseDiskID,
    pub source_box_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub kind: BaseDiskKind,
    #[serde(flatten)]
    pub disk_info: super::DiskInfo,
    pub created_at: i64,
}
use crate::disk::constants::filenames as disk_filenames;

/// Manages the lifecycle of clone base disks.
///
/// All base disks are flat files under `bases_dir/` named by `BaseDiskID`.
/// Clone operations use `create_base_disk()` for the rename-and-COW operation.
///
/// Cleanup uses DB-based ref tracking: `try_gc_base()` queries the
/// `base_disk_ref` table to check for dependents before deleting.
#[derive(Clone)]
pub(crate) struct BaseDiskManager {
    bases_dir: PathBuf,
    store: BaseDiskStore,
    dependencies: crate::db::BackingDependencyStore,
}

impl BaseDiskManager {
    pub(crate) fn new(bases_dir: PathBuf, store: BaseDiskStore) -> Self {
        // Canonicalize once at construction so all path comparisons are consistent
        // with the canonical backing paths written by write_cow_child_header().
        let bases_dir = bases_dir
            .canonicalize()
            .unwrap_or_else(|_| bases_dir.clone());
        let dependencies = store.backing_dependencies();
        Self {
            bases_dir,
            store,
            dependencies,
        }
    }

    /// Expose the underlying store for direct queries (list, find, etc.).
    pub(crate) fn store(&self) -> &BaseDiskStore {
        &self.store
    }

    pub(crate) fn dependencies(&self) -> &crate::db::BackingDependencyStore {
        &self.dependencies
    }

    pub(crate) fn initialize_backing_dependencies(&self, boxes_dir: &Path) -> BoxliteResult<()> {
        self.dependencies
            .initialize_from_filesystem(boxes_dir, &self.bases_dir)
    }

    /// Remove temp paths left by an interrupted atomic disk replacement.
    pub(crate) fn cleanup_interrupted_fork_staging(&self, boxes_dir: &Path) -> usize {
        const PREFIXES: [&str; 3] = [
            ".boxlite-fork-base-",
            ".boxlite-fork-child-",
            ".boxlite-restore-child-",
        ];
        let mut removed = 0;
        for root in [&self.bases_dir, boxes_dir] {
            if !root.exists() {
                continue;
            }
            for entry in walkdir::WalkDir::new(root).into_iter() {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(error) => {
                        tracing::warn!(path = ?error.path(), %error, "Could not inspect disk staging path during startup cleanup");
                        continue;
                    }
                };
                if !entry.file_type().is_file()
                    || entry
                        .path()
                        .extension()
                        .is_none_or(|extension| extension != "tmp")
                    || !entry
                        .file_name()
                        .to_str()
                        .is_some_and(|name| PREFIXES.iter().any(|prefix| name.starts_with(prefix)))
                {
                    continue;
                }
                match fs::remove_file(entry.path()) {
                    Ok(()) => removed += 1,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        tracing::warn!(path = %entry.path().display(), %error, "Could not remove interrupted disk staging file")
                    }
                }
            }
        }
        removed
    }

    /// The bases root directory.
    #[allow(dead_code)] // used in tests
    pub(crate) fn bases_dir(&self) -> &Path {
        &self.bases_dir
    }

    pub(crate) fn reserve_clone_base(
        &self,
    ) -> BoxliteResult<(BaseDiskID, tempfile::NamedTempFile)> {
        let id = BaseDiskIDMint::mint();
        let prefix = format!(".boxlite-fork-base-{id}");
        let file = tempfile::Builder::new()
            .prefix(&prefix)
            .suffix(".tmp")
            .rand_bytes(0)
            .tempfile_in(&self.bases_dir)?;
        Ok((id, file))
    }

    pub(crate) fn publish_clone_base(
        &self,
        id: BaseDiskID,
        file: tempfile::NamedTempFile,
        disk_info: super::DiskInfo,
        source_box_id: &str,
    ) -> BoxliteResult<BaseDisk> {
        let path = disk_info.as_path().to_path_buf();
        if let Err(error) = file
            .as_file()
            .sync_all()
            .and_then(|()| fs::File::open(&self.bases_dir)?.sync_all())
        {
            drop(file);
            cleanup_unpublished_clone_base_path(
                &path,
                &self.dependencies,
                "clone base sync failed",
            );
            return Err(error.into());
        }
        // `copy_qcow2_tracked` atomically moved the synced staging file to
        // `path`; dropping the reservation only cleans its now-missing `.tmp` name.
        drop(file);
        let base = BaseDisk {
            id,
            source_box_id: source_box_id.to_owned(),
            name: None,
            kind: BaseDiskKind::CloneBase,
            disk_info,
            created_at: chrono::Utc::now().timestamp(),
        };
        if let Err(error) = self.store.insert(&base) {
            if matches!(self.store.find_by_id(&base.id), Ok(None)) {
                cleanup_unpublished_clone_base_path(
                    &path,
                    &self.dependencies,
                    "clone base database insert failed",
                );
            }
            return Err(error);
        }
        Ok(base)
    }

    /// Caller holds disk admission for the boxes whose backing relationships can change.
    /// An unavailable or failed dependency query leaves the candidate in place.
    pub(crate) fn has_backing_dependency(
        &self,
        _boxes_dir: &Path,
        candidate: &Path,
    ) -> BoxliteResult<bool> {
        self.dependencies.has_dependents(candidate)
    }

    /// Return all indexed backing paths, including edges still in intent state.
    /// Startup populates legacy rows before setting the persistent ready marker;
    /// callers then use this database query without reading QCOW2 headers.
    pub(crate) fn referenced_backing_paths(
        &self,
        _boxes_dir: &Path,
    ) -> BoxliteResult<HashSet<PathBuf>> {
        self.dependencies.referenced_paths()
    }

    /// Find indexed backing files referenced by children outside a box directory.
    /// The caller must hold disk admissions for the external dependent boxes
    /// while using the result.
    pub(crate) fn external_backing_paths(
        &self,
        _boxes_dir: &Path,
        excluded_home: &Path,
    ) -> BoxliteResult<HashSet<PathBuf>> {
        self.dependencies.external_backing_paths(excluded_home)
    }

    /// Delete base files that nothing claims.
    ///
    /// The per-kind collectors work from DB records, so a file whose row is gone
    /// — a crash between the rename and the insert, a hand-edited database, a
    /// schema reset — becomes permanently invisible to them and is never
    /// reclaimed. This sweep starts from the filesystem instead.
    ///
    /// A file is deleted only when **both** hold, because snapshots are user data
    /// that no collector may remove:
    /// - no `base_disk` row of *any* kind names it, and
    /// - nothing backs onto it — see [`Self::referenced_backing_paths`], which
    ///   covers box overlays and base-to-base ancestry alike.
    ///
    /// The two guards are independent on purpose: each can miss a lost row, so
    /// a file has to look unclaimed to *both* before it is removed. The backing
    /// index must be initialized; otherwise the sweep aborts fail-closed.
    ///
    /// Call only while the runtime lock is held during startup, before the
    /// runtime accepts operations. This makes an unclaimed file safe to remove
    /// immediately; no active install can be between publishing a file and
    /// inserting its row. An unavailable dependency index aborts the sweep.
    pub(crate) fn gc_orphans(&self, boxes_dir: &Path) -> BoxliteResult<usize> {
        let entries = match fs::read_dir(&self.bases_dir) {
            Ok(entries) => entries,
            Err(e) => {
                if self.bases_dir.exists() {
                    tracing::warn!(
                        "GC: failed to read bases dir {}: {}",
                        self.bases_dir.display(),
                        e
                    );
                }
                return Ok(0);
            }
        };
        let referenced = self.referenced_backing_paths(boxes_dir)?;

        let mut removed = 0;
        let mut reclaimed_bytes = 0u64;

        for entry in entries.flatten() {
            let path = entry.path();
            let Some(extension) = path.extension().and_then(|e| e.to_str()) else {
                continue;
            };
            // Only the two shapes this manager creates; never touch anything else
            // that happens to sit in the directory.
            if !matches!(extension, "ext4" | "qcow2") {
                continue;
            }

            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if !metadata.is_file() {
                continue;
            }

            if path
                .canonicalize()
                .is_ok_and(|path| referenced.contains(&path))
            {
                continue;
            }
            // Fail closed, as `try_gc_base` does: a DB error must never read as
            // "unclaimed". One SQLITE_BUSY during `recover_boxes` would otherwise
            // sweep every unclaimed file here, snapshots included.
            let claimed = match self.store.find_by_base_path(&path.to_string_lossy()) {
                Ok(record) => record.is_some(),
                Err(e) => {
                    tracing::warn!(
                        path = %path.display(),
                        "GC: cannot determine whether a base disk is claimed, keeping it: {}",
                        e
                    );
                    true
                }
            };
            if claimed {
                continue;
            }

            tracing::info!(
                path = %path.display(),
                size_mb = metadata.len() / (1024 * 1024),
                "GC: removing orphaned base disk (no DB record, no overlay reference)"
            );
            match fs::remove_file(&path) {
                Ok(()) => {
                    if let Err(error) = self.dependencies.remove_child(&path) {
                        tracing::warn!(path = %path.display(), %error, "Removed orphan but could not clear its backing edge");
                    }
                    removed += 1;
                    reclaimed_bytes += metadata.len();
                }
                Err(e) => tracing::warn!("GC: failed to remove {}: {}", path.display(), e),
            }
        }

        if removed > 0 {
            tracing::info!(
                removed,
                reclaimed_mb = reclaimed_bytes / (1024 * 1024),
                "GC: reclaimed orphaned base disks"
            );
        }
        Ok(removed)
    }

    /// Core operation: create a base disk from a box's live container disk.
    ///
    /// 1. Publish the source disk at `bases/{base_disk_id}.qcow2` (makes it immutable)
    /// 2. Atomically replace the source path with a COW child
    /// 3. Insert DB record (with JSON blob)
    ///
    /// Used by clone operations. Snapshots use `SnapshotManager` instead.
    pub(crate) fn create_base_disk(
        &self,
        source_disks_dir: &Path,
        kind: BaseDiskKind,
        name: Option<&str>,
        source_box_id: &str,
    ) -> BoxliteResult<BaseDisk> {
        let base_disk_id = BaseDiskIDMint::mint();

        let container = source_disks_dir.join(disk_filenames::CONTAINER_DISK);

        // Fork: move container → bases/{id}.qcow2, create COW child at original path
        let base_file = self.bases_dir.join(format!("{}.qcow2", base_disk_id));
        let forked = super::fork_qcow2_tracked(&self.dependencies, &container, &base_file)?;
        let disk_info = super::DiskInfo::from(&forked);
        // forked is persistent (won't be deleted on drop)

        // Insert DB record
        let now = chrono::Utc::now().timestamp();
        let disk = BaseDisk {
            id: base_disk_id,
            source_box_id: source_box_id.to_string(),
            name: name.map(|s| s.to_string()),
            kind,
            disk_info,
            created_at: now,
        };
        self.store.insert(&disk)?;

        // Track the source box's dependency on this base disk.
        self.store.add_ref(&disk.id, source_box_id)?;

        Ok(disk)
    }

    /// Attempt to garbage-collect a clone base by ID and cascade to parent.
    ///
    /// Queries the `base_disk_ref` table for dependents. If none exist,
    /// checks on-disk dependencies before deleting. The caller holds disk admissions
    /// for the affected dependent boxes throughout collection, including the parent
    /// cascade.
    pub(crate) fn try_gc_base(&self, base_disk_id: &BaseDiskID, boxes_dir: &Path) -> bool {
        let record = match self.store.find_by_id(base_disk_id) {
            Ok(Some(r)) => r,
            _ => return false,
        };

        // Only auto-cleanup clone bases (snapshots/rootfs require explicit removal)
        if record.kind() != BaseDiskKind::CloneBase {
            return false;
        }

        // DB query for dependents — if any exist, keep the base
        if self.store.has_dependents(base_disk_id).unwrap_or(true) {
            return false;
        }

        let base_file = record.disk_info().to_path_buf();
        if let Err(error) = super::qcow2::complete_backing_chain(&base_file) {
            tracing::warn!(%base_disk_id, %error, "Keeping base with an unverifiable backing chain");
            return false;
        }
        match self.has_backing_dependency(boxes_dir, &base_file) {
            Ok(false) => {}
            Ok(true) => return false,
            Err(error) => {
                tracing::debug!(%base_disk_id, %error, "Keeping base after incomplete disk inspection");
                return false;
            }
        }
        let parent = match self.dependencies.backing_for_child(&base_file) {
            Ok(parent) => parent,
            Err(error) => {
                tracing::warn!(%base_disk_id, %error, "Could not inspect recorded backing dependency before deleting base");
                return false;
            }
        };

        // Delete DB record and file
        if let Err(error) = self.store.delete(record.id()) {
            tracing::warn!(%base_disk_id, %error, "Could not remove base record");
            return false;
        }
        if let Err(error) = fs::remove_file(&base_file) {
            tracing::warn!(%base_disk_id, %error, "Could not remove base file");
            return false;
        }
        if let Err(error) = self.dependencies.remove_child(&base_file) {
            tracing::warn!(%base_disk_id, %error, "Could not clear backing edge for collected base");
            return true;
        }

        tracing::info!(
            base_disk_id = %record.id(),
            "Garbage-collected clone base (no dependents)"
        );

        // Cascade to parent base disk
        if let Some(parent_path) = parent
            && let Ok(Some(parent_record)) =
                self.store.find_by_base_path(&parent_path.to_string_lossy())
        {
            self.try_gc_base(parent_record.id(), boxes_dir);
        }
        true
    }

    /// Walk the qcow2 backing chain hop-by-hop to find the first parent that lives in bases_dir.
    ///
    /// Stops immediately on the first hit in `bases_dir` without reading deeper ancestors.
    /// Returns `Err` if reading the chain fails before a parent base is found.
    #[cfg(test)]
    pub(crate) fn find_parent_base(&self, qcow2_path: &Path) -> BoxliteResult<Option<PathBuf>> {
        let mut current = qcow2_path.to_path_buf();
        let bases_dir = self.bases_dir.canonicalize()?;
        let mut seen = HashSet::new();
        loop {
            if !seen.insert(current.canonicalize()?) {
                return Err(BoxliteError::Storage(format!(
                    "Cycle in backing chain at {}",
                    current.display()
                )));
            }
            if !super::qcow2::has_qcow2_magic(&current)? {
                break;
            }
            let Some(backing) = super::read_backing_file_path(&current)? else {
                break;
            };
            current.set_file_name(backing);
            let canonical = current.canonicalize()?;
            if canonical.parent() == Some(bases_dir.as_path()) {
                return Ok(Some(
                    self.bases_dir
                        .join(canonical.file_name().unwrap_or_default()),
                ));
            }
            current = canonical;
        }
        Ok(None)
    }

    /// Identify which layer a box's disks reference (if any).
    ///
    /// Reads the container disk's backing file path and checks if it's in bases/.
    /// Returns the base file path (not a directory).
    #[allow(dead_code)] // used in tests
    pub(crate) fn identify_layer(&self, box_disks_dir: &Path) -> Option<String> {
        let container = box_disks_dir.join(disk_filenames::CONTAINER_DISK);
        if !container.exists() {
            return None;
        }

        match super::read_backing_file_path(&container) {
            Ok(Some(backing_path)) => {
                let bases_dir_str = self.bases_dir.to_string_lossy();
                if backing_path.starts_with(bases_dir_str.as_ref()) {
                    Some(backing_path)
                } else {
                    None
                }
            }
            _ => None,
        }
    }
}

fn cleanup_unpublished_clone_base_path(
    path: &Path,
    dependencies: &crate::db::BackingDependencyStore,
    reason: &str,
) {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, reason, "Keeping clone backing edge because base file cleanup failed");
            return;
        }
    }
    if let Err(error) = dependencies.remove_child(path) {
        tracing::warn!(path = %path.display(), %error, reason, "Could not clear clone backing edge after base file cleanup");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;
    use crate::disk::DiskInfo;
    use tempfile::TempDir;

    fn base_id(id: &str) -> BaseDiskID {
        BaseDiskID::parse(id).expect("test ID must be valid Base62 length-8")
    }

    fn setup() -> (TempDir, BaseDiskManager) {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("db").join("test.db");
        let db = Database::open(&db_path).unwrap();
        let bases_dir = dir.path().join("bases");
        std::fs::create_dir_all(&bases_dir).unwrap();
        std::fs::create_dir(dir.path().join("boxes")).unwrap();
        let store = BaseDiskStore::new(db);
        let mgr = BaseDiskManager::new(bases_dir, store);
        mgr.initialize_backing_dependencies(&dir.path().join("boxes"))
            .unwrap();
        (dir, mgr)
    }

    #[test]
    fn startup_cleanup_removes_only_interrupted_disk_staging_files() {
        let (dir, manager) = setup();
        let boxes_dir = dir.path().join("boxes");
        let disks = boxes_dir.join("box-1/disks");
        let snapshots = boxes_dir.join("box-1/snapshots/snap-1");
        std::fs::create_dir_all(&disks).unwrap();
        std::fs::create_dir_all(&snapshots).unwrap();
        let base_stage = manager.bases_dir().join(".boxlite-fork-base-crash.tmp");
        let child_stage = disks.join(".boxlite-fork-child-crash.tmp");
        let restore_stage = disks.join(".boxlite-restore-child-crash.tmp");
        let unrelated = disks.join("user-data.tmp");
        for path in [&base_stage, &child_stage, &restore_stage, &unrelated] {
            std::fs::write(path, b"temporary data").unwrap();
        }

        assert_eq!(manager.cleanup_interrupted_fork_staging(&boxes_dir), 3);
        assert!(!base_stage.exists());
        assert!(!child_stage.exists());
        assert!(!restore_stage.exists());
        assert!(unrelated.exists());
    }

    #[test]
    fn failed_clone_base_publication_clears_edge_after_tempfile_cleanup() {
        let (_dir, manager) = setup();
        let backing = manager.bases_dir.join("parent.qcow2");
        write_qcow2_with_backing(&backing, None);
        let (_, file) = manager.reserve_clone_base().unwrap();
        let child = manager.bases_dir.join("clone.qcow2");
        std::fs::rename(file.path(), &child).unwrap();
        let backing_name = backing.to_string_lossy();
        write_qcow2_with_backing(&child, Some(&backing_name));

        let intent = manager.dependencies.begin(&child, &backing).unwrap();
        manager.dependencies.commit(intent).unwrap();
        assert!(manager.dependencies.has_dependents(&backing).unwrap());

        drop(file);
        cleanup_unpublished_clone_base_path(
            &child,
            &manager.dependencies,
            "injected clone base publication failure",
        );

        assert!(!child.exists());
        assert!(!manager.dependencies.has_dependents(&backing).unwrap());
    }

    #[test]
    fn interrupted_clone_copy_is_removed_before_intent_recovery() {
        let (dir, manager) = setup();
        let boxes_dir = dir.path().join("boxes");
        let backing = manager.bases_dir.join("parent.qcow2");
        write_qcow2_with_backing(&backing, None);
        let destination = manager.bases_dir.join("crash-copy.qcow2");
        let staging_path = manager.bases_dir.join(".boxlite-fork-base-crash.tmp");
        std::fs::write(&staging_path, b"partial qcow2 header").unwrap();
        let _intent = manager.dependencies.begin(&destination, &backing).unwrap();
        // Simulate startup after a crash during copy: the final path was never
        // published, while the staging file and durable intent both remain.
        assert_eq!(manager.cleanup_interrupted_fork_staging(&boxes_dir), 1);
        manager.initialize_backing_dependencies(&boxes_dir).unwrap();

        assert!(!staging_path.exists());
        assert!(
            manager
                .dependencies
                .backing_for_child(&destination)
                .unwrap()
                .is_none()
        );
        assert!(!destination.exists());
    }

    fn refresh_dependencies(dir: &TempDir, mgr: &BaseDiskManager) -> BoxliteResult<()> {
        mgr.dependencies
            .rebuild_for_test(&dir.path().join("boxes"), mgr.bases_dir())
    }

    /// Helper: create a minimal qcow2 file with an optional backing file path.
    fn write_qcow2_with_backing(path: &Path, backing: Option<&str>) {
        use std::io::Write;
        let mut buf = vec![0u8; 1024];
        // Magic: QFI\xfb
        buf[0..4].copy_from_slice(&0x514649fbu32.to_be_bytes());
        // Version: 3
        buf[4..8].copy_from_slice(&3u32.to_be_bytes());
        // Virtual size at offset 24: 1 GiB
        buf[24..32].copy_from_slice(&(1024u64 * 1024 * 1024).to_be_bytes());

        if let Some(backing_str) = backing {
            let backing_bytes = backing_str.as_bytes();
            // Backing offset: 512
            buf[8..16].copy_from_slice(&512u64.to_be_bytes());
            // Backing size
            buf[16..20].copy_from_slice(&(backing_bytes.len() as u32).to_be_bytes());
            // Backing path at offset 512
            buf[512..512 + backing_bytes.len()].copy_from_slice(backing_bytes);
        }

        let mut file = std::fs::File::create(path).unwrap();
        file.write_all(&buf).unwrap();
    }

    #[test]
    fn test_create_base_disk_moves_disk() {
        let (dir, mgr) = setup();

        let box_disks = dir.path().join("boxes").join("box-1").join("disks");
        std::fs::create_dir_all(&box_disks).unwrap();
        write_qcow2_with_backing(&box_disks.join(disk_filenames::CONTAINER_DISK), None);

        let disk = mgr
            .create_base_disk(&box_disks, BaseDiskKind::Snapshot, Some("snap-1"), "box-1")
            .unwrap();

        // Source disk should be replaced with a COW child
        assert!(box_disks.join(disk_filenames::CONTAINER_DISK).exists());

        // Base file should exist as flat file in bases/
        let base_file = disk.disk_info.to_path_buf();
        assert!(base_file.exists());
        assert!(base_file.extension().is_some_and(|ext| ext == "qcow2"));
        assert_eq!(base_file.parent().unwrap(), mgr.bases_dir());

        // base_path should end with {id}.qcow2
        assert!(
            disk.disk_info
                .base_path
                .ends_with(&format!("{}.qcow2", disk.id))
        );

        // Record should be in DB
        let found = mgr.store().find_by_id(&disk.id).unwrap().unwrap();
        assert_eq!(found.kind(), BaseDiskKind::Snapshot);
        assert_eq!(found.name(), Some("snap-1"));
    }

    #[test]
    fn test_create_base_disk_adds_ref() {
        let (dir, mgr) = setup();

        let box_disks = dir.path().join("boxes").join("box-1").join("disks");
        std::fs::create_dir_all(&box_disks).unwrap();
        write_qcow2_with_backing(&box_disks.join(disk_filenames::CONTAINER_DISK), None);

        let disk = mgr
            .create_base_disk(&box_disks, BaseDiskKind::CloneBase, None, "box-1")
            .unwrap();

        // create_base_disk should have added a ref for the source box
        assert!(mgr.store().has_dependents(&disk.id).unwrap());
        let deps = mgr.store().dependent_boxes(&disk.id).unwrap();
        assert_eq!(deps, vec!["box-1"]);
    }

    #[test]
    fn test_create_base_disk_uses_base_disk_id() {
        let (dir, mgr) = setup();

        let box_disks = dir.path().join("boxes").join("box-1").join("disks");
        std::fs::create_dir_all(&box_disks).unwrap();
        write_qcow2_with_backing(&box_disks.join(disk_filenames::CONTAINER_DISK), None);

        let disk = mgr
            .create_base_disk(&box_disks, BaseDiskKind::Snapshot, Some("snap-1"), "box-1")
            .unwrap();

        // ID should be 8 characters (BaseDiskID length)
        assert_eq!(disk.id.as_str().len(), BaseDiskID::FULL_LENGTH);

        // base_path should end with {id}.qcow2
        assert!(
            disk.disk_info
                .base_path
                .ends_with(&format!("{}.qcow2", disk.id))
        );
    }

    #[test]
    fn test_create_base_disk_tracks_ancestry() {
        let (dir, mgr) = setup();

        let box_disks = dir.path().join("boxes").join("box-1").join("disks");
        std::fs::create_dir_all(&box_disks).unwrap();
        write_qcow2_with_backing(&box_disks.join(disk_filenames::CONTAINER_DISK), None);

        let bd1 = mgr
            .create_base_disk(&box_disks, BaseDiskKind::CloneBase, None, "box-1")
            .unwrap();

        let bd2 = mgr
            .create_base_disk(&box_disks, BaseDiskKind::CloneBase, None, "box-1")
            .unwrap();

        // Verify ancestry via filesystem: bd2's backing chain includes bd1
        let bd2_file = bd2.disk_info.to_path_buf();
        let parent = mgr.find_parent_base(&bd2_file).unwrap();
        assert_eq!(
            parent.as_ref().map(|p| p.to_string_lossy().to_string()),
            Some(bd1.disk_info.base_path.clone()),
            "bd2 should have bd1 as parent in its backing chain"
        );

        // Both records should exist in DB
        assert!(mgr.store().find_by_id(&bd1.id).unwrap().is_some());
        assert!(mgr.store().find_by_id(&bd2.id).unwrap().is_some());
    }

    #[test]
    fn test_find_parent_base() {
        let (dir, mgr) = setup();

        let base_file = mgr.bases_dir.join("layer-1.qcow2");
        write_qcow2_with_backing(&base_file, None);

        let test_qcow2 = dir.path().join("test.qcow2");
        write_qcow2_with_backing(&test_qcow2, Some(&base_file.to_string_lossy()));

        let parent = mgr.find_parent_base(&test_qcow2).unwrap();
        assert_eq!(parent, Some(base_file));

        let standalone = dir.path().join("standalone.qcow2");
        write_qcow2_with_backing(&standalone, None);
        assert!(mgr.find_parent_base(&standalone).unwrap().is_none());
    }

    #[test]
    fn test_identify_layer() {
        let (dir, mgr) = setup();

        let base_file = mgr.bases_dir.join("layer-42.qcow2");
        write_qcow2_with_backing(&base_file, None);

        let box_disks = dir.path().join("boxes").join("box-1").join("disks");
        std::fs::create_dir_all(&box_disks).unwrap();
        write_qcow2_with_backing(
            &box_disks.join(disk_filenames::CONTAINER_DISK),
            Some(&base_file.to_string_lossy()),
        );

        let identified = mgr.identify_layer(&box_disks);
        assert_eq!(
            identified.as_deref(),
            Some(base_file.to_string_lossy().as_ref())
        );

        let box_disks2 = dir.path().join("boxes").join("box-2").join("disks");
        std::fs::create_dir_all(&box_disks2).unwrap();
        write_qcow2_with_backing(&box_disks2.join(disk_filenames::CONTAINER_DISK), None);
        assert!(mgr.identify_layer(&box_disks2).is_none());
    }

    #[test]
    fn test_try_gc_base_single_level() {
        let (dir, mgr) = setup();

        let base_file = mgr.bases_dir.join("base0001.qcow2");
        write_qcow2_with_backing(&base_file, None);

        let disk = BaseDisk {
            id: base_id("base0001"),
            source_box_id: "src".to_string(),
            name: None,
            kind: BaseDiskKind::CloneBase,
            disk_info: DiskInfo {
                base_path: base_file.to_string_lossy().to_string(),
                container_disk_bytes: 0,
                size_bytes: 0,
            },
            created_at: 0,
        };
        mgr.store().insert(&disk).unwrap();

        // Add a ref, then remove it (simulating box deletion)
        mgr.store()
            .add_ref(&base_id("base0001"), "clone-1")
            .unwrap();
        mgr.store().remove_all_refs_for_box("clone-1").unwrap();

        // GC should delete the base (no dependents)
        mgr.try_gc_base(&base_id("base0001"), &dir.path().join("boxes"));

        assert!(
            mgr.store()
                .find_by_id(&base_id("base0001"))
                .unwrap()
                .is_none()
        );
        assert!(!base_file.exists());
    }

    #[test]
    fn test_try_gc_base_cascade_nested() {
        let (dir, mgr) = setup();

        // Create base-1 (no parent)
        let base1_file = mgr.bases_dir.join("base0001.qcow2");
        write_qcow2_with_backing(&base1_file, None);
        let bd1 = BaseDisk {
            id: base_id("base0001"),
            source_box_id: "src".to_string(),
            name: None,
            kind: BaseDiskKind::CloneBase,
            disk_info: DiskInfo {
                base_path: base1_file.to_string_lossy().to_string(),
                container_disk_bytes: 0,
                size_bytes: 0,
            },
            created_at: 0,
        };
        mgr.store().insert(&bd1).unwrap();

        // Create base-2 with backing pointing to base-1
        let base2_file = mgr.bases_dir.join("base0002.qcow2");
        write_qcow2_with_backing(&base2_file, Some(&base1_file.to_string_lossy()));
        let bd2 = BaseDisk {
            id: base_id("base0002"),
            source_box_id: "clone-of-src".to_string(),
            name: None,
            kind: BaseDiskKind::CloneBase,
            disk_info: DiskInfo {
                base_path: base2_file.to_string_lossy().to_string(),
                container_disk_bytes: 0,
                size_bytes: 0,
            },
            created_at: 0,
        };
        mgr.store().insert(&bd2).unwrap();

        // No refs → GC base-2 → cascades to base-1
        refresh_dependencies(&dir, &mgr).unwrap();
        mgr.try_gc_base(&base_id("base0002"), &dir.path().join("boxes"));

        assert!(
            mgr.store()
                .find_by_id(&base_id("base0002"))
                .unwrap()
                .is_none(),
            "base-2 should be deleted"
        );
        assert!(!base2_file.exists(), "base-2 file should be removed");

        assert!(
            mgr.store()
                .find_by_id(&base_id("base0001"))
                .unwrap()
                .is_none(),
            "base-1 should cascade-delete"
        );
        assert!(!base1_file.exists(), "base-1 file should be removed");
    }

    #[test]
    fn test_try_gc_base_skips_snapshots() {
        let (dir, mgr) = setup();

        let base_file = mgr.bases_dir.join("snap0001.qcow2");
        write_qcow2_with_backing(&base_file, None);

        let disk = BaseDisk {
            id: base_id("snap0001"),
            source_box_id: "box-1".to_string(),
            name: Some("my-snapshot".to_string()),
            kind: BaseDiskKind::Snapshot,
            disk_info: DiskInfo {
                base_path: base_file.to_string_lossy().to_string(),
                container_disk_bytes: 0,
                size_bytes: 0,
            },
            created_at: 0,
        };
        mgr.store().insert(&disk).unwrap();

        // GC should NOT delete the snapshot (kind=Snapshot is excluded from GC)
        mgr.try_gc_base(&base_id("snap0001"), &dir.path().join("boxes"));

        assert!(
            mgr.store()
                .find_by_id(&base_id("snap0001"))
                .unwrap()
                .is_some(),
            "Snapshot should NOT be auto-deleted"
        );
        assert!(base_file.exists(), "Snapshot file should still exist");
    }

    #[test]
    fn test_try_gc_base_preserves_with_dependents() {
        let (dir, mgr) = setup();

        let base_file = mgr.bases_dir.join("shared01.qcow2");
        write_qcow2_with_backing(&base_file, None);

        let disk = BaseDisk {
            id: base_id("shared01"),
            source_box_id: "src".to_string(),
            name: None,
            kind: BaseDiskKind::CloneBase,
            disk_info: DiskInfo {
                base_path: base_file.to_string_lossy().to_string(),
                container_disk_bytes: 0,
                size_bytes: 0,
            },
            created_at: 0,
        };
        mgr.store().insert(&disk).unwrap();

        // Two boxes referencing the same base
        mgr.store()
            .add_ref(&base_id("shared01"), "clone-1")
            .unwrap();
        mgr.store()
            .add_ref(&base_id("shared01"), "clone-2")
            .unwrap();

        // Remove clone-1's ref: base should survive (clone-2 still depends)
        mgr.store().remove_all_refs_for_box("clone-1").unwrap();
        mgr.try_gc_base(&base_id("shared01"), &dir.path().join("boxes"));

        assert!(
            mgr.store()
                .find_by_id(&base_id("shared01"))
                .unwrap()
                .is_some(),
            "Base should survive (clone-2 still depends on it)"
        );
        assert!(base_file.exists());

        // Remove clone-2's ref: now base should be GC'd
        mgr.store().remove_all_refs_for_box("clone-2").unwrap();
        mgr.try_gc_base(&base_id("shared01"), &dir.path().join("boxes"));

        assert!(
            mgr.store()
                .find_by_id(&base_id("shared01"))
                .unwrap()
                .is_none(),
            "Base should be deleted (no more dependents)"
        );
        assert!(!base_file.exists());
    }

    fn insert_row(mgr: &BaseDiskManager, id: &str, kind: BaseDiskKind, path: &Path) {
        mgr.store()
            .insert(&BaseDisk {
                id: base_id(id),
                source_box_id: "__global__".to_string(),
                name: Some(id.to_string()),
                kind,
                disk_info: DiskInfo {
                    base_path: path.to_string_lossy().to_string(),
                    container_disk_bytes: 0,
                    size_bytes: 0,
                },
                created_at: 0,
            })
            .unwrap();
    }

    /// Only a file that *nothing* claims may be deleted.
    ///
    /// The per-kind collectors iterate DB records, so a file whose row is gone is
    /// invisible to them and accumulates forever. This sweep starts from the
    /// filesystem — which means it must not mistake a snapshot, a clone base, or
    /// an overlay's backing file for garbage.
    #[test]
    fn gc_orphans_removes_only_unclaimed_files() {
        let (dir, mgr) = setup();
        let boxes_dir = dir.path().join("boxes");

        // 1. Unclaimed — no DB row, no overlay. The only legitimate target.
        let orphan = mgr.bases_dir.join("orphan01.ext4");
        std::fs::write(&orphan, b"unclaimed").unwrap();

        // 2. Claimed by a DB row, and a Snapshot at that — user data.
        let snapshot = mgr.bases_dir.join("snapshot.qcow2");
        write_qcow2_with_backing(&snapshot, None);
        insert_row(&mgr, "snapshot", BaseDiskKind::Snapshot, &snapshot);

        // 3. No DB row, but a live box's guest-rootfs overlay backs onto it.
        let backed = mgr.bases_dir.join("backed001.ext4");
        std::fs::write(&backed, b"still in use").unwrap();
        let box_disks = boxes_dir.join("box-1").join("disks");
        std::fs::create_dir_all(&box_disks).unwrap();
        write_qcow2_with_backing(
            &box_disks.join(disk_filenames::GUEST_ROOTFS_DISK),
            Some(&backed.to_string_lossy()),
        );

        // 4. No DB row, but a container overlay backs onto it. Scanning only
        //    guest-rootfs.qcow2 would delete this one.
        let clone_base = mgr.bases_dir.join("clonebas.qcow2");
        write_qcow2_with_backing(&clone_base, None);
        let box2_disks = boxes_dir.join("box-2").join("disks");
        std::fs::create_dir_all(&box2_disks).unwrap();
        write_qcow2_with_backing(
            &box2_disks.join(disk_filenames::CONTAINER_DISK),
            Some(&clone_base.to_string_lossy()),
        );

        refresh_dependencies(&dir, &mgr).unwrap();
        let removed = mgr.gc_orphans(&boxes_dir).unwrap();

        assert_eq!(removed, 1, "exactly one file was unclaimed");
        assert!(!orphan.exists(), "unclaimed file should be reclaimed");
        assert!(snapshot.exists(), "a snapshot must never be auto-deleted");
        assert!(
            backed.exists(),
            "guest-rootfs overlay still backs onto this"
        );
        assert!(
            clone_base.exists(),
            "container overlay still backs onto this"
        );
    }

    /// Clone bases nest, and a mid-chain base with no DB row is precisely what
    /// this sweep exists to handle — so it must not be reachable by deleting it.
    #[test]
    fn gc_orphans_follows_the_whole_backing_chain() {
        let (dir, mgr) = setup();
        let boxes_dir = dir.path().join("boxes");

        // bd1 <- bd2 <- overlay. Neither base has a DB row.
        let bd1 = mgr.bases_dir.join("chain001.qcow2");
        write_qcow2_with_backing(&bd1, None);
        let bd2 = mgr.bases_dir.join("chain002.qcow2");
        write_qcow2_with_backing(&bd2, Some(&bd1.to_string_lossy()));

        let box_disks = boxes_dir.join("box-1").join("disks");
        std::fs::create_dir_all(&box_disks).unwrap();
        write_qcow2_with_backing(
            &box_disks.join(disk_filenames::CONTAINER_DISK),
            Some(&bd2.to_string_lossy()),
        );

        refresh_dependencies(&dir, &mgr).unwrap();
        let removed = mgr.gc_orphans(&boxes_dir).unwrap();

        assert_eq!(removed, 0, "every link in a live chain is in use");
        assert!(bd2.exists(), "immediate backing file");
        assert!(
            bd1.exists(),
            "grandparent — reachable only by walking the chain"
        );
    }

    #[test]
    fn gc_orphans_keeps_a_base_referenced_only_by_a_snapshot() {
        let (dir, mgr) = setup();
        let boxes_dir = dir.path().join("boxes");
        let base = mgr.bases_dir.join("snapbase1.qcow2");
        write_qcow2_with_backing(&base, None);

        let snapshot_dir = boxes_dir.join("box-1/snapshots/s1");
        std::fs::create_dir_all(&snapshot_dir).unwrap();
        write_qcow2_with_backing(
            &snapshot_dir.join(disk_filenames::CONTAINER_DISK),
            Some(&base.to_string_lossy()),
        );

        refresh_dependencies(&dir, &mgr).unwrap();
        assert_eq!(mgr.gc_orphans(&boxes_dir).unwrap(), 0);
        assert!(base.exists(), "snapshot is the only backing-chain root");
    }

    /// A base's parent may be reachable only through the child, never through a
    /// box overlay — `create_base_disk` chains bases directly.
    ///
    /// If the parent's row is the one that went missing, scanning only box
    /// overlays would delete it out from under a child that is still tracked.
    #[test]
    fn gc_orphans_follows_ancestry_between_bases() {
        let (dir, mgr) = setup();

        // bd1 <- bd2, no box overlay anywhere. Only bd2 keeps a DB row.
        let bd1 = mgr.bases_dir.join("parent01.qcow2");
        write_qcow2_with_backing(&bd1, None);
        let bd2 = mgr.bases_dir.join("child001.qcow2");
        write_qcow2_with_backing(&bd2, Some(&bd1.to_string_lossy()));
        insert_row(&mgr, "child001", BaseDiskKind::CloneBase, &bd2);

        refresh_dependencies(&dir, &mgr).unwrap();
        let removed = mgr.gc_orphans(&dir.path().join("boxes")).unwrap();

        assert_eq!(removed, 0, "a tracked child still needs its parent");
        assert!(bd2.exists(), "claimed by its DB row");
        assert!(bd1.exists(), "claimed only by its child's backing chain");
    }

    /// A database error must never read as "unclaimed".
    ///
    /// `try_gc_base` already fails closed (`has_dependents(..).unwrap_or(true)`).
    /// This sweep deletes, so failing open here would let one transient error
    /// during `recover_boxes` take out every settled file, snapshots included.
    #[test]
    fn gc_orphans_keeps_files_when_the_db_cannot_be_read() {
        let dir = TempDir::new().unwrap();
        let db = Database::open(&dir.path().join("db").join("test.db")).unwrap();
        let bases_dir = dir.path().join("bases");
        std::fs::create_dir_all(&bases_dir).unwrap();
        let boxes_dir = dir.path().join("boxes");
        std::fs::create_dir_all(&boxes_dir).unwrap();
        let mgr = BaseDiskManager::new(bases_dir, BaseDiskStore::new(db.clone()));
        mgr.initialize_backing_dependencies(&boxes_dir).unwrap();

        let base = mgr.bases_dir.join("atrisk01.ext4");
        std::fs::write(&base, b"unclaimed as far as a broken DB can tell").unwrap();

        // Make every `find_by_base_path` return Err rather than Ok(None).
        // Dropping the table is what a query error looks like from the caller's
        // side, without depending on page-cache behaviour.
        db.conn().execute("DROP TABLE base_disk", []).unwrap();

        let removed = mgr.gc_orphans(&dir.path().join("boxes")).unwrap();

        assert_eq!(removed, 0, "an unreadable DB must not authorise deletion");
        assert!(base.exists(), "files must survive a DB error");
    }

    /// A fresh file is safe to sweep during the startup-only orphan pass.
    #[test]
    fn gc_orphans_removes_freshly_written_unclaimed_files() {
        let (dir, mgr) = setup();

        let fresh = mgr.bases_dir.join("fresh001.ext4");
        std::fs::write(&fresh, b"just renamed into place").unwrap();

        let removed = mgr.gc_orphans(&dir.path().join("boxes")).unwrap();

        assert_eq!(removed, 1);
        assert!(!fresh.exists());
    }

    /// The sweep owns two filename shapes; anything else in the directory is
    /// not its to delete.
    #[test]
    fn gc_orphans_ignores_unrecognized_files() {
        let (dir, mgr) = setup();

        let stray = mgr.bases_dir.join("notes.txt");
        std::fs::write(&stray, b"not ours").unwrap();

        let removed = mgr.gc_orphans(&dir.path().join("boxes")).unwrap();

        assert_eq!(removed, 0);
        assert!(stray.exists());
    }

    #[test]
    fn referenced_backing_paths_skips_non_directory_entries_in_boxes_dir() {
        let (dir, mgr) = setup();
        let boxes_dir = dir.path().join("boxes");

        std::fs::write(boxes_dir.join(".DS_Store"), b"finder metadata").unwrap();

        let backed = mgr.bases_dir.join("livebase.ext4");
        std::fs::write(&backed, b"live base").unwrap();
        let box_disks = boxes_dir.join("box-1").join("disks");
        std::fs::create_dir_all(&box_disks).unwrap();
        write_qcow2_with_backing(
            &box_disks.join(disk_filenames::CONTAINER_DISK),
            Some(&backed.to_string_lossy()),
        );

        refresh_dependencies(&dir, &mgr).unwrap();
        let referenced = mgr
            .referenced_backing_paths(&boxes_dir)
            .expect("regular files in boxes_dir must be skipped instead of failing with ENOTDIR");
        assert!(referenced.contains(&backed));
    }

    #[test]
    fn gc_orphans_aborts_when_overlay_header_is_truncated() {
        let (dir, mgr) = setup();
        let boxes_dir = dir.path().join("boxes");

        let backed = mgr.bases_dir.join("livebase.ext4");
        std::fs::write(&backed, b"in use by truncated overlay").unwrap();

        let box_disks = boxes_dir.join("box-1").join("disks");
        std::fs::create_dir_all(&box_disks).unwrap();
        let overlay = box_disks.join(disk_filenames::CONTAINER_DISK);
        std::fs::write(&overlay, b"QFI\xfb").unwrap();

        assert!(refresh_dependencies(&dir, &mgr).is_err());
        let result = mgr.gc_orphans(&boxes_dir);

        assert!(
            result.is_err(),
            "truncated overlay header must abort GC rather than risk deleting a live base"
        );
        assert!(
            backed.exists(),
            "live base disk must survive when overlay header cannot be parsed"
        );
    }

    #[cfg(unix)]
    #[test]
    fn gc_orphans_aborts_when_overlay_is_unreadable() {
        use std::os::unix::fs::PermissionsExt;

        if unsafe { libc::geteuid() } == 0 {
            return;
        }

        let (dir, mgr) = setup();
        let boxes_dir = dir.path().join("boxes");

        let backed = mgr.bases_dir.join("livebase.ext4");
        std::fs::write(&backed, b"in use by unreadable overlay").unwrap();

        let box_disks = boxes_dir.join("box-1").join("disks");
        std::fs::create_dir_all(&box_disks).unwrap();
        let overlay = box_disks.join(disk_filenames::CONTAINER_DISK);
        write_qcow2_with_backing(&overlay, Some(&backed.to_string_lossy()));

        std::fs::set_permissions(&overlay, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert!(refresh_dependencies(&dir, &mgr).is_err());
        let result = mgr.gc_orphans(&boxes_dir);
        std::fs::set_permissions(&overlay, std::fs::Permissions::from_mode(0o644)).unwrap();

        assert!(
            result.is_err(),
            "unreadable overlay must abort GC rather than risk deleting a live base"
        );
        assert!(
            backed.exists(),
            "live base disk must survive when overlay cannot be read"
        );
    }

    #[cfg(unix)]
    #[test]
    fn referenced_backing_paths_follows_box_dir_symlink_and_skips_file_and_dangling() {
        let (dir, mgr) = setup();
        let boxes_dir = dir.path().join("boxes");

        let backed = mgr.bases_dir.join("linked-box-base.ext4");
        std::fs::write(&backed, b"live base via symlink").unwrap();

        let real_box_dir = dir.path().join("external-box");
        let real_disks_dir = real_box_dir.join("disks");
        std::fs::create_dir_all(&real_disks_dir).unwrap();
        write_qcow2_with_backing(
            &real_disks_dir.join(disk_filenames::CONTAINER_DISK),
            Some(&backed.to_string_lossy()),
        );

        let target_file = dir.path().join("not-a-dir.txt");
        std::fs::write(&target_file, b"regular").unwrap();

        std::os::unix::fs::symlink(&real_box_dir, boxes_dir.join("box-symlink")).unwrap();
        std::os::unix::fs::symlink(&target_file, boxes_dir.join("file-symlink")).unwrap();
        refresh_dependencies(&dir, &mgr).unwrap();
        let referenced = mgr
            .referenced_backing_paths(&boxes_dir)
            .expect("directory symlink must be followed and file/dangling symlinks skipped");
        assert!(referenced.contains(&backed));
    }

    #[cfg(unix)]
    #[test]
    fn referenced_backing_paths_fails_closed_on_symlink_loop() {
        let (dir, mgr) = setup();
        let boxes_dir = dir.path().join("boxes");

        let link_a = boxes_dir.join("loop-a");
        let link_b = boxes_dir.join("loop-b");
        std::os::unix::fs::symlink(&link_b, &link_a).unwrap();
        std::os::unix::fs::symlink(&link_a, &link_b).unwrap();

        let result = refresh_dependencies(&dir, &mgr);
        assert!(
            matches!(result, Err(BoxliteError::Storage(_))),
            "symlink loop in boxes_dir must fail closed with Storage error, got: {result:?}"
        );
    }

    #[test]
    fn find_parent_base_stops_at_first_hit_even_when_grandparent_is_corrupted() {
        let (dir, mgr) = setup();

        let grandparent = dir.path().join("grandparent.qcow2");
        std::fs::write(&grandparent, b"QFI\xfb").unwrap();

        let parent = mgr.bases_dir.join("parent01.qcow2");
        write_qcow2_with_backing(&parent, Some(&grandparent.to_string_lossy()));

        let child = mgr.bases_dir.join("child001.qcow2");
        write_qcow2_with_backing(&child, Some(&parent.to_string_lossy()));

        // find_parent_base(&child) must stop at `parent` without inspecting `grandparent`.
        let found = mgr.find_parent_base(&child).unwrap();
        assert_eq!(found.as_deref(), Some(parent.as_path()));
    }

    #[test]
    fn try_gc_base_fails_closed_when_child_header_is_unreadable_or_corrupted() {
        let (dir, mgr) = setup();
        let boxes_dir = dir.path().join("boxes");

        let child_id = base_id("corrupt1");
        let child = mgr.bases_dir.join("corrupt1.qcow2");
        std::fs::write(&child, b"QFI\xfb").unwrap();

        let child_record = BaseDisk {
            id: child_id.clone(),
            source_box_id: "box-1".to_string(),
            name: None,
            kind: BaseDiskKind::CloneBase,
            disk_info: DiskInfo {
                base_path: child.to_string_lossy().to_string(),
                container_disk_bytes: 0,
                size_bytes: 0,
            },
            created_at: 0,
        };
        mgr.store().insert(&child_record).unwrap();

        assert!(mgr.find_parent_base(&child).is_err());

        mgr.try_gc_base(&child_id, &boxes_dir);
        assert!(
            mgr.store().find_by_id(&child_id).unwrap().is_some(),
            "child DB record must remain intact when find_parent_base fails"
        );
        assert!(
            child.exists(),
            "child base file must remain intact when find_parent_base fails"
        );
        for contents in [b"".as_slice(), b"bad".as_slice()] {
            std::fs::write(&child, contents).unwrap();
            mgr.try_gc_base(&child_id, &boxes_dir);
            assert!(child.exists());
            assert!(mgr.store().find_by_id(&child_id).unwrap().is_some());
        }
    }

    #[cfg(unix)]
    #[test]
    fn base_gc_keeps_a_base_named_by_a_symlink() {
        let (dir, mgr) = setup();
        let base = mgr.bases_dir.join("base0001.qcow2");
        write_qcow2_with_backing(&base, None);
        let disks = dir.path().join("boxes/box-1/disks");
        std::fs::create_dir_all(&disks).unwrap();
        std::os::unix::fs::symlink(&base, disks.join(disk_filenames::CONTAINER_DISK)).unwrap();
        refresh_dependencies(&dir, &mgr).unwrap();
        assert!(
            mgr.has_backing_dependency(&dir.path().join("boxes"), &base)
                .unwrap()
        );
    }

    #[test]
    fn gc_orphans_reclaims_an_unpublished_empty_base() {
        let (dir, mgr) = setup();
        let base = mgr.bases_dir.join("empty001.qcow2");
        std::fs::write(&base, b"").unwrap();
        assert_eq!(mgr.gc_orphans(&dir.path().join("boxes")).unwrap(), 1);
        assert!(!base.exists());
    }

    #[test]
    fn gc_orphans_reclaims_an_interrupted_copy() {
        let (dir, mgr) = setup();
        let base = mgr.bases_dir.join("partial1.qcow2");
        std::fs::write(&base, b"QFI\xfb").unwrap();
        assert_eq!(mgr.gc_orphans(&dir.path().join("boxes")).unwrap(), 1);
        assert!(!base.exists());
    }

    #[test]
    fn gc_orphans_keeps_an_interrupted_copy_referenced_by_a_box() {
        let (dir, mgr) = setup();
        let base = mgr.bases_dir.join("partial1.qcow2");
        std::fs::write(&base, b"QFI\xfb").unwrap();
        let disks = dir.path().join("boxes/box-1/disks");
        std::fs::create_dir_all(&disks).unwrap();
        write_qcow2_with_backing(
            &disks.join(disk_filenames::CONTAINER_DISK),
            Some(&base.to_string_lossy()),
        );
        assert!(
            refresh_dependencies(&dir, &mgr).is_err(),
            "backfill must remain unavailable when an incomplete base is referenced"
        );
        assert!(mgr.gc_orphans(&dir.path().join("boxes")).is_err());
        assert!(base.exists());
    }

    #[cfg(unix)]
    #[test]
    fn referenced_backing_paths_skips_dir_symlink_in_bases_dir() {
        let (dir, mgr) = setup();
        let boxes_dir = dir.path().join("boxes");

        let external_dir = dir.path().join("external-dir");
        std::fs::create_dir_all(&external_dir).unwrap();
        std::os::unix::fs::symlink(&external_dir, mgr.bases_dir.join("dir-link")).unwrap();

        refresh_dependencies(&dir, &mgr).unwrap();
        let referenced = mgr
            .referenced_backing_paths(&boxes_dir)
            .expect("directory symlink in bases_dir must be skipped without aborting GC");
        assert!(referenced.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn referenced_backing_paths_follows_file_symlink_in_bases_dir() {
        let (dir, mgr) = setup();
        let boxes_dir = dir.path().join("boxes");

        let backed = mgr.bases_dir.join("target-base.ext4");
        std::fs::write(&backed, b"live base").unwrap();

        let external_clone = dir.path().join("external-clone.qcow2");
        write_qcow2_with_backing(&external_clone, Some(&backed.to_string_lossy()));
        std::os::unix::fs::symlink(&external_clone, mgr.bases_dir.join("clone-link.qcow2"))
            .unwrap();

        refresh_dependencies(&dir, &mgr).unwrap();
        let referenced = mgr
            .referenced_backing_paths(&boxes_dir)
            .expect("file symlink in bases_dir must be followed");
        assert!(
            referenced.contains(&backed),
            "backing path referenced through bases_dir symlink must be preserved"
        );
    }

    #[cfg(unix)]
    #[test]
    fn referenced_backing_paths_fails_closed_on_dangling_symlink_in_bases_dir() {
        let (dir, mgr) = setup();
        let boxes_dir = dir.path().join("boxes");

        std::os::unix::fs::symlink(
            dir.path().join("missing-base.qcow2"),
            mgr.bases_dir.join("dangling-link.qcow2"),
        )
        .unwrap();

        assert!(refresh_dependencies(&dir, &mgr).is_err());
        assert!(mgr.referenced_backing_paths(&boxes_dir).is_err());
    }
}
