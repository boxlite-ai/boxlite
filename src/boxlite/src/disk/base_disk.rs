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
use std::time::{Duration, SystemTime};

use boxlite_shared::errors::{BoxliteError, BoxliteResult};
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
    disk_backing: crate::db::DiskBackingStore,
}

impl BaseDiskManager {
    /// How long a base file must sit untouched before the orphan sweep may
    /// consider it. Covers the window between `install`'s rename and its insert.
    const ORPHAN_GRACE: Duration = Duration::from_secs(300);

    pub(crate) fn new(bases_dir: PathBuf, store: BaseDiskStore) -> Self {
        // Canonicalize once at construction so all path comparisons are consistent
        // with the canonical backing paths written by write_cow_child_header().
        let bases_dir = bases_dir
            .canonicalize()
            .unwrap_or_else(|_| bases_dir.clone());
        let disk_backing = crate::db::DiskBackingStore::new(store.db().clone());
        Self {
            bases_dir,
            store,
            disk_backing,
        }
    }

    /// The raw-header backing index (DB dependency store).
    pub(crate) fn disk_backing(&self) -> &crate::db::DiskBackingStore {
        &self.disk_backing
    }

    /// Expose the underlying store for direct queries (list, find, etc.).
    pub(crate) fn store(&self) -> &BaseDiskStore {
        &self.store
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
        let file = tempfile::Builder::new()
            .prefix(id.as_str())
            .suffix(".qcow2")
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
        file.as_file().sync_all()?;
        fs::File::open(&self.bases_dir)?.sync_all()?;
        let (_, path) = file.keep().map_err(|error| error.error)?;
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
                let _ = fs::remove_file(path);
            }
            return Err(error);
        }
        Ok(base)
    }

    /// Caller holds disk admission for the boxes whose backing relationships can change.
    /// A scan error leaves the candidate in place; an empty result must cover every root.
    pub(crate) fn has_backing_dependency(
        &self,
        boxes_dir: &Path,
        candidate: &Path,
    ) -> BoxliteResult<bool> {
        let candidate = candidate.canonicalize()?;
        let boxes = walkdir::WalkDir::new(boxes_dir)
            .min_depth(1)
            .into_iter()
            .filter_entry(|entry| {
                entry.depth() != 2
                    || entry.file_name() == "disks"
                    || entry.file_name() == super::constants::dirs::SNAPSHOTS_DIR
            });
        let bases = walkdir::WalkDir::new(&self.bases_dir)
            .min_depth(1)
            .max_depth(1);
        for entry in boxes.chain(bases) {
            let entry = entry.map_err(std::io::Error::from)?;
            let path = entry.path();
            if entry.file_type().is_symlink() && fs::metadata(path)?.is_dir() {
                return Err(boxlite_shared::errors::BoxliteError::Storage(format!(
                    "Cannot verify disk dependencies beneath symlink {}",
                    path.display()
                )));
            }
            if path != candidate
                && path.extension().is_some_and(|ext| ext == "qcow2")
                && !entry.file_type().is_dir()
                && super::qcow2::chain_references(path, &candidate)?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Header-scan guard: true when any QCOW2 outside `excluded_box_home`
    /// references `candidate` directly or transitively. Fail-closed.
    pub(crate) fn external_backing_dependency(
        &self,
        boxes_dir: &Path,
        excluded_box_home: &Path,
        candidate: &Path,
    ) -> bool {
        external_backing_dependency(&self.bases_dir, boxes_dir, excluded_box_home, candidate)
    }

    /// True when the database records an external owner outside `dir` that
    /// backs onto a path inside `dir`.
    pub(crate) fn dir_has_backing_dependents(&self, dir: &Path) -> BoxliteResult<bool> {
        let canonical = crate::db::canonical_path_string(dir);
        self.disk_backing.has_external_backing_under(&canonical)
    }

    /// Header-chain fallback for retained snapshots in an orphaned directory.
    pub(crate) fn orphan_dir_has_external_dependency(
        &self,
        boxes_dir: &Path,
        orphan_dir: &Path,
    ) -> bool {
        for entry in walkdir::WalkDir::new(orphan_dir).into_iter().flatten() {
            let path = entry.path();
            if !entry.file_type().is_file() || !path.extension().is_some_and(|ext| ext == "qcow2") {
                continue;
            }
            if self.external_backing_dependency(boxes_dir, orphan_dir, path) {
                return true;
            }
        }
        false
    }

    /// Every base file something still depends on, following chains to the end.
    ///
    /// Three dimensions have to be covered or live data becomes reachable:
    /// - **Both** overlays a box owns — `disk.qcow2`, backed by a clone base or
    ///   snapshot, and `guest-rootfs.qcow2`, backed by a rootfs base. Reading one
    ///   makes live bases of the other kind look unclaimed.
    /// - The **full** chain, not just the immediate backing file, since clone
    ///   bases nest (see `find_parent_base` and `try_gc_base`'s parent cascade).
    /// - Chains rooted at the **bases themselves**, not only at box overlays. A
    ///   clone base points at its parent (`test_create_base_disk_tracks_ancestry`
    ///   builds exactly that), so a parent whose row went missing would otherwise
    ///   be deleted out from under a child that still has one.
    ///
    /// Over-reporting is the safe direction: if a whole chain is orphaned, the
    /// leaf is collected on this pass and its parent on the next, so the sweep
    /// still converges.
    ///
    /// Returns `Err` if a directory or backing chain cannot be inspected, so GC
    /// aborts rather than under-reporting references and deleting a live base.
    /// Chains deeper than `MAX_BACKING_CHAIN_DEPTH` are capped at that depth;
    /// this remains one of two independent guards in [`Self::gc_orphans`].
    pub(crate) fn referenced_backing_paths(
        &self,
        boxes_dir: &Path,
    ) -> BoxliteResult<HashSet<PathBuf>> {
        let mut referenced = HashSet::new();

        match fs::read_dir(boxes_dir) {
            Ok(entries) => {
                for entry in entries {
                    let entry = entry.map_err(|e| {
                        BoxliteError::Storage(format!(
                            "GC: failed to read entry in boxes dir {}: {}",
                            boxes_dir.display(),
                            e
                        ))
                    })?;
                    let entry_path = entry.path();
                    let ft = entry.file_type().map_err(|e| {
                        BoxliteError::Storage(format!(
                            "GC: failed to inspect {}: {}",
                            entry_path.display(),
                            e
                        ))
                    })?;
                    let is_dir = if ft.is_dir() {
                        true
                    } else if ft.is_symlink() {
                        match fs::metadata(&entry_path) {
                            Ok(meta) => meta.is_dir(),
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                            Err(e) => {
                                return Err(BoxliteError::Storage(format!(
                                    "GC: failed to inspect symlink {}: {}",
                                    entry_path.display(),
                                    e
                                )));
                            }
                        }
                    } else {
                        false
                    };
                    if !is_dir {
                        continue;
                    }
                    let disks_dir = entry_path.join("disks");
                    for overlay in [
                        disk_filenames::CONTAINER_DISK,
                        disk_filenames::GUEST_ROOTFS_DISK,
                    ] {
                        let overlay_path = disks_dir.join(overlay);
                        let exists = overlay_path.try_exists().map_err(|e| {
                            BoxliteError::Storage(format!(
                                "GC: failed to inspect overlay {}: {}",
                                overlay_path.display(),
                                e
                            ))
                        })?;
                        if exists {
                            referenced.extend(super::read_backing_chain(&overlay_path)?);
                        }
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(BoxliteError::Storage(format!(
                    "GC: failed to read boxes dir {}: {}",
                    boxes_dir.display(),
                    e
                )));
            }
        }

        // Ancestry between bases themselves.
        match fs::read_dir(&self.bases_dir) {
            Ok(entries) => {
                for entry in entries {
                    let entry = entry.map_err(|e| {
                        BoxliteError::Storage(format!(
                            "GC: failed to read entry in bases dir {}: {}",
                            self.bases_dir.display(),
                            e
                        ))
                    })?;
                    let path = entry.path();
                    let ft = entry.file_type().map_err(|e| {
                        BoxliteError::Storage(format!(
                            "GC: failed to inspect {}: {}",
                            path.display(),
                            e
                        ))
                    })?;
                    if ft.is_dir() {
                        continue;
                    }
                    if ft.is_symlink() {
                        match fs::metadata(&path) {
                            Ok(meta) if meta.is_dir() => continue,
                            Ok(meta) if meta.is_file() => {}
                            Ok(_) => {
                                return Err(BoxliteError::Storage(format!(
                                    "GC: symlink {} in bases dir points to non-regular file",
                                    path.display()
                                )));
                            }
                            Err(e) => {
                                return Err(BoxliteError::Storage(format!(
                                    "GC: failed to inspect symlink {}: {}",
                                    path.display(),
                                    e
                                )));
                            }
                        }
                    } else if !ft.is_file() {
                        continue;
                    }
                    referenced.extend(super::read_backing_chain(&path)?);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(BoxliteError::Storage(format!(
                    "GC: failed to read bases dir {}: {}",
                    self.bases_dir.display(),
                    e
                )));
            }
        }

        Ok(referenced)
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
    /// The two guards are independent on purpose: each can miss (a lost row, a
    /// chain deeper than the walk), so a file has to look unclaimed to *both*
    /// before it is removed. Unreadable overlays abort the sweep fail-closed.
    ///
    /// Files younger than [`Self::ORPHAN_GRACE`] are skipped: `install` renames a
    /// file into place before inserting its row, so a fresh entry looks unclaimed
    /// for a moment. `RuntimeLock` already excludes a concurrent installer; the
    /// grace period costs nothing and removes the reliance on that.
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
        let mut referenced = self.referenced_backing_paths(boxes_dir)?;
        referenced.extend(
            self.disk_backing
                .live_backing_paths()?
                .into_iter()
                .map(PathBuf::from),
        );
        let now = SystemTime::now();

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

            let settled = metadata
                .modified()
                .ok()
                .and_then(|mtime| now.duration_since(mtime).ok())
                .is_some_and(|age| age >= Self::ORPHAN_GRACE);
            if !settled {
                continue;
            }

            if referenced.contains(&path) {
                continue;
            }
            // Fail closed, as `try_gc_base` does: a DB error must never read as
            // "unclaimed". One SQLITE_BUSY during `recover_boxes` would otherwise
            // sweep every settled file here, snapshots included.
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
            let canonical = crate::db::canonical_path_string(&path);
            let pending = match self
                .disk_backing
                .begin_relation_op(std::slice::from_ref(&canonical), &[])
            {
                Ok(op) => op,
                Err(error) => {
                    tracing::warn!(path = %path.display(), %error, "GC: could not mark base rows pending");
                    continue;
                }
            };
            match fs::remove_file(&path) {
                Ok(()) => {
                    if let Err(error) = pending.commit() {
                        tracing::warn!(path = %path.display(), %error, "GC: could not clean base backing rows");
                    }
                    removed += 1;
                    reclaimed_bytes += metadata.len();
                }
                Err(e) => {
                    let _ = pending.abort_before_fs();
                    tracing::warn!("GC: failed to remove {}: {}", path.display(), e);
                }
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
    /// 1. Move container disk → `bases/{base_disk_id}.qcow2` (makes it immutable)
    /// 2. Create COW child at original path (so the source box keeps running)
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
        let container_canonical = crate::db::canonical_path_string(&container);
        let base_canonical = crate::db::canonical_path_string(&base_file);
        let old_backing = super::read_backing_file_path(&container)?
            .map(|path| crate::db::canonical_path_string(Path::new(&path)));
        let mut new_relations = vec![crate::db::NewBackingRelation {
            backing_path: base_canonical.clone(),
            owner_kind: crate::db::BackingOwnerKind::Box,
            owner_id: source_box_id.to_string(),
            owner_disk_path: container_canonical.clone(),
        }];
        if let Some(backing) = old_backing {
            new_relations.push(crate::db::NewBackingRelation {
                backing_path: backing,
                owner_kind: crate::db::BackingOwnerKind::Base,
                owner_id: base_disk_id.as_str().to_string(),
                owner_disk_path: base_canonical,
            });
        }
        let pending = self
            .disk_backing
            .begin_relation_op(&[container_canonical], &new_relations)?;
        let forked = super::fork_qcow2(&container, &base_file)?;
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
        self.disk_backing.commit_relation_op(pending)?;

        Ok(disk)
    }

    /// Attempt to garbage-collect a clone base by ID and cascade to parent.
    ///
    /// Queries the `base_disk_ref` table for dependents. If none exist,
    /// checks on-disk dependencies before deleting. The caller holds disk admissions
    /// for the registered boxes throughout collection, including the parent cascade.
    pub(crate) fn try_gc_base(&self, base_disk_id: &BaseDiskID, boxes_dir: &Path) {
        let record = match self.store.find_by_id(base_disk_id) {
            Ok(Some(r)) => r,
            _ => return,
        };

        // Only auto-cleanup clone bases (snapshots/rootfs require explicit removal)
        if record.kind() != BaseDiskKind::CloneBase {
            return;
        }

        // DB query for dependents — if any exist, keep the base
        if self.store.has_dependents(base_disk_id).unwrap_or(true) {
            return;
        }

        // Read parent BEFORE deleting file (we need the qcow2 header)
        let base_file = record.disk_info().to_path_buf();
        let base_canonical = crate::db::canonical_path_string(&base_file);
        let owners = match self.disk_backing.live_owners_depending_on(&base_canonical) {
            Ok(owners) => owners,
            Err(_) => return,
        };
        if !owners.is_empty() {
            return;
        }
        match self.has_backing_dependency(boxes_dir, &base_file) {
            Ok(false) => {}
            Ok(true) => return,
            Err(error) => {
                tracing::debug!(%base_disk_id, %error, "Keeping base after incomplete disk inspection");
                return;
            }
        }
        let parent = match self.find_parent_base(&base_file) {
            Ok(parent) => parent.or_else(|| {
                self.disk_backing
                    .backing_of_owner_disk(&base_canonical)
                    .ok()
                    .flatten()
                    .map(PathBuf::from)
            }),
            Err(error) => {
                tracing::warn!(%base_disk_id, %error, "Could not inspect backing chain before deleting base");
                return;
            }
        };

        // Mark the base's own outgoing edge pending before deleting files.
        let pending = match self
            .disk_backing
            .begin_relation_op(std::slice::from_ref(&base_canonical), &[])
        {
            Ok(op) => op,
            Err(error) => {
                tracing::warn!(%base_disk_id, %error, "Could not mark base backing row pending");
                return;
            }
        };
        if let Err(error) = self.store.delete(record.id()) {
            let _ = self.disk_backing.abort_relation_before_fs(pending);
            tracing::warn!(%base_disk_id, %error, "Could not remove base record");
            return;
        }
        if let Err(error) = fs::remove_file(&base_file) {
            tracing::warn!(%base_disk_id, %error, "Could not remove base file");
            return;
        }
        if let Err(error) = self.disk_backing.commit_relation_op(pending) {
            tracing::warn!(%base_disk_id, %error, "Could not finalize base backing rows");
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
    }

    /// Walk the qcow2 backing chain hop-by-hop to find the first parent that lives in bases_dir.
    ///
    /// Stops immediately on the first hit in `bases_dir` without reading deeper ancestors.
    /// Returns `Err` if reading the chain fails before a parent base is found.
    pub(crate) fn find_parent_base(&self, qcow2_path: &Path) -> BoxliteResult<Option<PathBuf>> {
        let mut current = qcow2_path.to_path_buf();

        for _ in 0..super::qcow2::MAX_BACKING_CHAIN_DEPTH {
            match super::qcow2::read_next_backing_path(&current)? {
                Some(backing) => {
                    if backing.starts_with(&self.bases_dir) {
                        return Ok(Some(backing));
                    }
                    current = backing;
                }
                None => break,
            }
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

/// Header-scan guard: true when any QCOW2 outside `excluded_box_home`
/// references `candidate` directly or transitively. Fail-closed.
pub(crate) fn external_backing_dependency(
    bases_dir: &Path,
    boxes_dir: &Path,
    excluded_box_home: &Path,
    candidate: &Path,
) -> bool {
    let Ok(candidate) = candidate.canonicalize() else {
        return false;
    };
    let excluded = excluded_box_home
        .canonicalize()
        .unwrap_or_else(|_| excluded_box_home.to_path_buf());

    let boxes = walkdir::WalkDir::new(boxes_dir)
        .min_depth(1)
        .into_iter()
        .filter_entry(|entry| {
            if entry.depth() == 1 {
                let path = entry.path();
                let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
                return canonical != excluded;
            }
            entry.depth() != 2
                || entry.file_name() == "disks"
                || entry.file_name() == super::constants::dirs::SNAPSHOTS_DIR
        });
    let bases = walkdir::WalkDir::new(bases_dir).min_depth(1).max_depth(1);
    for entry in boxes.chain(bases) {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                tracing::warn!(%error, "Keeping dependency after incomplete disk walk");
                return true;
            }
        };
        let path = entry.path();
        if entry.file_type().is_symlink() && fs::metadata(path).is_ok_and(|m| m.is_dir()) {
            tracing::warn!(path = %path.display(), "Keeping dependency beneath symlink");
            return true;
        }
        if path == candidate
            || entry.file_type().is_dir()
            || !path.extension().is_some_and(|ext| ext == "qcow2")
        {
            continue;
        }
        match super::qcow2::chain_references(path, &candidate) {
            Ok(true) => return true,
            Ok(false) => {}
            Err(error) => {
                tracing::debug!(
                    %error,
                    path = %path.display(),
                    "Keeping dependency after incomplete disk inspection"
                );
                return true;
            }
        }
    }
    false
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
        (dir, mgr)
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

    /// Backdate past `ORPHAN_GRACE` so the sweep will consider the file.
    fn age(path: &Path) {
        let old = filetime::FileTime::from_system_time(
            SystemTime::now() - BaseDiskManager::ORPHAN_GRACE * 2,
        );
        filetime::set_file_mtime(path, old).unwrap();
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
        age(&orphan);

        // 2. Claimed by a DB row, and a Snapshot at that — user data.
        let snapshot = mgr.bases_dir.join("snapshot.qcow2");
        std::fs::write(&snapshot, b"user snapshot").unwrap();
        age(&snapshot);
        insert_row(&mgr, "snapshot", BaseDiskKind::Snapshot, &snapshot);

        // 3. No DB row, but a live box's guest-rootfs overlay backs onto it.
        let backed = mgr.bases_dir.join("backed001.ext4");
        std::fs::write(&backed, b"still in use").unwrap();
        age(&backed);
        let box_disks = boxes_dir.join("box-1").join("disks");
        std::fs::create_dir_all(&box_disks).unwrap();
        write_qcow2_with_backing(
            &box_disks.join(disk_filenames::GUEST_ROOTFS_DISK),
            Some(&backed.to_string_lossy()),
        );

        // 4. No DB row, but a container overlay backs onto it. Scanning only
        //    guest-rootfs.qcow2 would delete this one.
        let clone_base = mgr.bases_dir.join("clonebas.qcow2");
        std::fs::write(&clone_base, b"clone base").unwrap();
        age(&clone_base);
        let box2_disks = boxes_dir.join("box-2").join("disks");
        std::fs::create_dir_all(&box2_disks).unwrap();
        write_qcow2_with_backing(
            &box2_disks.join(disk_filenames::CONTAINER_DISK),
            Some(&clone_base.to_string_lossy()),
        );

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
        age(&bd1);
        let bd2 = mgr.bases_dir.join("chain002.qcow2");
        write_qcow2_with_backing(&bd2, Some(&bd1.to_string_lossy()));
        age(&bd2);

        let box_disks = boxes_dir.join("box-1").join("disks");
        std::fs::create_dir_all(&box_disks).unwrap();
        write_qcow2_with_backing(
            &box_disks.join(disk_filenames::CONTAINER_DISK),
            Some(&bd2.to_string_lossy()),
        );

        let removed = mgr.gc_orphans(&boxes_dir).unwrap();

        assert_eq!(removed, 0, "every link in a live chain is in use");
        assert!(bd2.exists(), "immediate backing file");
        assert!(
            bd1.exists(),
            "grandparent — reachable only by walking the chain"
        );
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
        age(&bd1);
        let bd2 = mgr.bases_dir.join("child001.qcow2");
        write_qcow2_with_backing(&bd2, Some(&bd1.to_string_lossy()));
        age(&bd2);
        insert_row(&mgr, "child001", BaseDiskKind::CloneBase, &bd2);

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
        let mgr = BaseDiskManager::new(bases_dir, BaseDiskStore::new(db.clone()));

        let base = mgr.bases_dir.join("atrisk01.ext4");
        std::fs::write(&base, b"unclaimed as far as a broken DB can tell").unwrap();
        age(&base);

        // Make every `find_by_base_path` return Err rather than Ok(None).
        // Dropping the table is what a query error looks like from the caller's
        // side, without depending on page-cache behaviour.
        db.conn().execute("DROP TABLE base_disk", []).unwrap();

        let removed = mgr.gc_orphans(&dir.path().join("boxes")).unwrap();

        assert_eq!(removed, 0, "an unreadable DB must not authorise deletion");
        assert!(base.exists(), "files must survive a DB error");
    }

    /// A file installed moments ago has not had its DB row written yet.
    #[test]
    fn gc_orphans_spares_freshly_written_files() {
        let (dir, mgr) = setup();

        let fresh = mgr.bases_dir.join("fresh001.ext4");
        std::fs::write(&fresh, b"just renamed into place").unwrap();

        let removed = mgr.gc_orphans(&dir.path().join("boxes")).unwrap();

        assert_eq!(removed, 0);
        assert!(
            fresh.exists(),
            "a file inside the grace window must survive"
        );
    }

    /// The sweep owns two filename shapes; anything else in the directory is
    /// not its to delete.
    #[test]
    fn gc_orphans_ignores_unrecognized_files() {
        let (dir, mgr) = setup();

        let stray = mgr.bases_dir.join("notes.txt");
        std::fs::write(&stray, b"not ours").unwrap();
        age(&stray);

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
        age(&backed);

        let box_disks = boxes_dir.join("box-1").join("disks");
        std::fs::create_dir_all(&box_disks).unwrap();
        let overlay = box_disks.join(disk_filenames::CONTAINER_DISK);
        std::fs::write(&overlay, b"QFI\xfb").unwrap();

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
        age(&backed);

        let box_disks = boxes_dir.join("box-1").join("disks");
        std::fs::create_dir_all(&box_disks).unwrap();
        let overlay = box_disks.join(disk_filenames::CONTAINER_DISK);
        write_qcow2_with_backing(&overlay, Some(&backed.to_string_lossy()));

        std::fs::set_permissions(&overlay, std::fs::Permissions::from_mode(0o000)).unwrap();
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
        std::os::unix::fs::symlink(
            dir.path().join("missing-box"),
            boxes_dir.join("dangling-symlink"),
        )
        .unwrap();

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

        let result = mgr.referenced_backing_paths(&boxes_dir);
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
    }

    #[cfg(unix)]
    #[test]
    fn referenced_backing_paths_skips_dir_symlink_in_bases_dir() {
        let (dir, mgr) = setup();
        let boxes_dir = dir.path().join("boxes");

        let external_dir = dir.path().join("external-dir");
        std::fs::create_dir_all(&external_dir).unwrap();
        std::os::unix::fs::symlink(&external_dir, mgr.bases_dir.join("dir-link")).unwrap();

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

        let result = mgr.referenced_backing_paths(&boxes_dir);
        assert!(
            matches!(result, Err(BoxliteError::Storage(_))),
            "dangling symlink in bases_dir must fail closed with Storage error, got: {result:?}"
        );
    }
}
