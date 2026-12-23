//! Snapshot domain type and manager.
//!
//! `SnapshotInfo` is the public-facing snapshot metadata type (like `BoxConfig`
//! for boxes). `SnapshotManager` orchestrates snapshot creation, removal, and
//! restore operations using per-box snapshot directories.
//!
//! # Storage Layout
//!
//! ```text
//! ~/.boxlite/boxes/{box_id}/
//! ├── disks/
//! │   ├── disk.qcow2              # Live container disk (COW child)
//! │   └── guest-rootfs.qcow2
//! └── snapshots/
//!     ├── snap-1/
//!     │   └── disk.qcow2          # Snapshot container disk (immutable)
//!     └── snap-2/
//!         └── disk.qcow2
//! ```
//!
//! # Relationship to `BaseDiskManager`
//!
//! Clone bases remain in flat `bases/` dir, managed by `BaseDiskManager`.
//! Snapshots have their own per-box directories and dedicated `snapshot` table.
//! The only interaction is that snapshot files may reference clone bases in
//! `bases/` via qcow2 backing chains, which index-find GC accounts for.

use std::fs::{self, File};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use boxlite_shared::errors::{BoxliteError, BoxliteResult};

use crate::db::snapshot::SnapshotStore;
use crate::disk::constants::filenames as disk_filenames;
use crate::disk::{BackingFormat, Qcow2Helper};

pub(crate) struct SnapshotCopy {
    source: PathBuf,
    directory: tempfile::TempDir,
    info: SnapshotInfo,
    pending: crate::db::PendingRelationOp,
}

// ============================================================================
// Domain Type
// ============================================================================

/// Public-facing snapshot metadata.
///
/// Serialized to JSON blob in the `snapshot` table. Follows the same pattern
/// as `BoxConfig` — domain type in `litebox/`, stored via `db/` layer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotInfo {
    /// Unique snapshot ID (nanoid).
    pub id: String,
    /// ID of the box this snapshot belongs to.
    pub box_id: String,
    /// User-provided snapshot name (unique per box).
    pub name: String,
    /// Unix timestamp (seconds since epoch) when the snapshot was created.
    pub created_at: i64,
    /// Disk path and size metadata.
    #[serde(flatten)]
    pub disk_info: crate::disk::DiskInfo,
}

// ============================================================================
// Name Validation
// ============================================================================

/// Validate that a snapshot name is safe (no path traversal, no special chars).
pub(crate) fn validate_snapshot_name(name: &str) -> BoxliteResult<()> {
    if name.is_empty() {
        return Err(BoxliteError::InvalidArgument(
            "Snapshot name cannot be empty".into(),
        ));
    }
    if name.len() > 255 {
        return Err(BoxliteError::InvalidArgument(format!(
            "Snapshot name too long ({} chars, max 255)",
            name.len()
        )));
    }
    if name == "." || name == ".." {
        return Err(BoxliteError::InvalidArgument(format!(
            "Snapshot name '{}' is not allowed",
            name
        )));
    }
    if name.starts_with('.') {
        return Err(BoxliteError::InvalidArgument(
            "Snapshot name cannot start with '.'".into(),
        ));
    }
    if name.contains('/') || name.contains('\\') || name.contains('\0') {
        return Err(BoxliteError::InvalidArgument(
            "Snapshot name contains invalid characters (/, \\, or null byte)".into(),
        ));
    }
    Ok(())
}

// ============================================================================
// Manager
// ============================================================================

/// Snapshot business logic: creation, lookup, removal, restore, cleanup.
///
/// VM-agnostic — no quiescing, no locking. `LocalSnapshotBackend` orchestrates
/// those concerns and delegates the disk + DB operations here.
///
/// Snapshots are stored in per-box directories:
///   `boxes/{box_id}/snapshots/{name}/disk.qcow2`
#[derive(Clone)]
pub(crate) struct SnapshotManager {
    store: SnapshotStore,
    /// Raw qcow2-header dependency index (shared DB). Records every COW-child
    /// backing relation so snapshot-delete checks can query the DB instead of
    /// scanning every qcow2 header.
    disk_backing: crate::db::DiskBackingStore,
}

impl SnapshotManager {
    pub(crate) fn new(store: SnapshotStore) -> Self {
        let disk_backing = crate::db::DiskBackingStore::new(store.db().clone());
        Self {
            store,
            disk_backing,
        }
    }

    /// The raw-header backing index (DB-only dependency store).
    pub(crate) fn disk_backing(&self) -> &crate::db::DiskBackingStore {
        &self.disk_backing
    }

    /// Expose the underlying store for direct queries.
    #[allow(dead_code)] // reserved for future use
    pub(crate) fn store(&self) -> &SnapshotStore {
        &self.store
    }

    /// Check if a snapshot with the given name exists for a box.
    pub(crate) fn exists(&self, box_id: &str, name: &str) -> BoxliteResult<bool> {
        Ok(self.store.find(box_id, name)?.is_some())
    }

    /// List all snapshots for a box. Newest first.
    pub(crate) fn list(&self, box_id: &str) -> BoxliteResult<Vec<SnapshotInfo>> {
        self.store.list(box_id)
    }

    /// Get a single snapshot by box ID and name.
    pub(crate) fn get(&self, box_id: &str, name: &str) -> BoxliteResult<Option<SnapshotInfo>> {
        self.store.find(box_id, name)
    }

    pub(super) fn reserve_directory(
        box_home: &Path,
        name: &str,
    ) -> BoxliteResult<tempfile::TempDir> {
        let parent = box_home.join("snapshots");
        fs::create_dir_all(&parent)?;
        // Use the exact snapshot name and clean up until the directory is retained.
        tempfile::Builder::new()
            .prefix(name)
            .rand_bytes(0)
            .tempdir_in(&parent)
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::AlreadyExists => BoxliteError::AlreadyExists(format!(
                    "snapshot directory '{}' already exists",
                    parent.join(name).display()
                )),
                _ => error.into(),
            })
    }

    pub(crate) fn prepare_copy(
        &self,
        box_home: &Path,
        name: &str,
        box_id: &str,
    ) -> BoxliteResult<SnapshotCopy> {
        let source = box_home.join("disks").join(disk_filenames::CONTAINER_DISK);
        let directory = Self::reserve_directory(box_home, name)?;
        let path = directory.path().join(disk_filenames::CONTAINER_DISK);
        let snapshot_id = nanoid::nanoid!(8);
        let info = SnapshotInfo {
            id: snapshot_id.clone(),
            box_id: box_id.to_owned(),
            name: name.to_owned(),
            created_at: chrono::Utc::now().timestamp(),
            disk_info: crate::disk::DiskInfo {
                base_path: path.to_string_lossy().into_owned(),
                container_disk_bytes: 0,
                size_bytes: 0,
            },
        };
        // The copy inherits the source disk's current backing. Record that
        // pending relation before the copy touches files.
        let old_backing = crate::disk::read_backing_file_path(&source)?
            .map(|backing| crate::db::canonical_path_string(Path::new(&backing)));
        let snap_canonical = crate::db::canonical_path_string(&path);
        let new_relations: Vec<crate::db::NewBackingRelation> = old_backing
            .into_iter()
            .map(|backing| crate::db::NewBackingRelation {
                backing_path: backing,
                owner_kind: crate::db::BackingOwnerKind::Snapshot,
                owner_id: snapshot_id.clone(),
                owner_disk_path: snap_canonical.clone(),
            })
            .collect();
        let pending = self
            .disk_backing
            .begin_relation_op(std::slice::from_ref(&snap_canonical), &new_relations)?
            .arm_auto_abort();
        Ok(SnapshotCopy {
            source,
            directory,
            info,
            pending,
        })
    }

    pub(crate) fn copy_disk(mut copy: SnapshotCopy) -> BoxliteResult<SnapshotCopy> {
        match crate::disk::copy_qcow2(&copy.source, copy.info.disk_info.as_path()) {
            Ok(info) => {
                copy.info.disk_info = info;
                Ok(copy)
            }
            Err(error) => {
                let _ = copy.pending.abort_before_fs();
                Err(error)
            }
        }
    }

    pub(crate) fn publish_copy(&self, copy: SnapshotCopy) -> BoxliteResult<SnapshotInfo> {
        let SnapshotCopy {
            source: _,
            directory: temp_dir,
            info,
            mut pending,
        } = copy;
        File::open(info.disk_info.as_path())?.sync_all()?;
        // Persist the entry at each level up to the already-created box directory.
        for dir in temp_dir.path().ancestors().take(3) {
            File::open(dir)?.sync_all()?;
        }

        let directory = temp_dir.keep();
        // The snapshot directory is now durable; a later error must not
        // auto-abort the relation rows.
        pending.disarm_auto_abort();
        if let Err(error) = self.store.save(&info) {
            if matches!(self.get(&info.box_id, &info.name), Ok(None)) {
                match fs::remove_dir_all(&directory) {
                    Ok(()) => {
                        let _ = pending.abort_before_fs();
                    }
                    Err(remove_error) => {
                        tracing::warn!(
                            dir = %directory.display(),
                            error = %remove_error,
                            "Could not remove unpublished snapshot directory; keeping pending relation"
                        );
                    }
                }
            }
            return Err(error);
        }
        pending.commit()?;
        Ok(info)
    }

    /// Move a stopped box's disk into its reserved snapshot directory and register it.
    pub(super) fn create(
        &self,
        box_home: &Path,
        snapshot_dir: &Path,
        name: &str,
        box_id: &str,
    ) -> BoxliteResult<SnapshotInfo> {
        let disks_dir = box_home.join("disks");
        let container_disk = disks_dir.join(disk_filenames::CONTAINER_DISK);

        if !container_disk.exists() {
            return Err(BoxliteError::Storage(format!(
                "Container disk not found at {}",
                container_disk.display()
            )));
        }

        // Move the disk into the snapshot and create a COW child at the original path.
        let snap_disk = snapshot_dir.join(disk_filenames::CONTAINER_DISK);
        let snap_canonical = crate::db::canonical_path_string(&snap_disk);
        let container_canonical = crate::db::canonical_path_string(&container_disk);
        let snapshot_id = nanoid::nanoid!(8);
        let old_backing = crate::disk::read_backing_file_path(&container_disk)?
            .map(|backing| crate::db::canonical_path_string(Path::new(&backing)));
        let mut new_relations = vec![crate::db::NewBackingRelation {
            backing_path: snap_canonical,
            owner_kind: crate::db::BackingOwnerKind::Box,
            owner_id: box_id.to_string(),
            owner_disk_path: container_canonical.clone(),
        }];
        if let Some(backing) = old_backing {
            new_relations.push(crate::db::NewBackingRelation {
                backing_path: backing,
                owner_kind: crate::db::BackingOwnerKind::Snapshot,
                owner_id: snapshot_id.clone(),
                owner_disk_path: crate::db::canonical_path_string(&snap_disk),
            });
        }
        // Pending intent must be durable before the fork moves any disk file.
        let pending = self
            .disk_backing
            .begin_relation_op(&[container_canonical], &new_relations)?;
        let forked = crate::disk::fork_qcow2(&container_disk, &snap_disk)?;
        let disk_info = crate::disk::DiskInfo::from(&forked);
        // forked is persistent (won't be deleted on drop)

        // Register the new snapshot. The moved disk keeps whatever it backed
        // onto before the fork (a previous snapshot, clone base, or cached
        // image), and the box's disk.qcow2 becomes a COW child of the snapshot.
        let now = chrono::Utc::now().timestamp();
        let info = SnapshotInfo {
            id: snapshot_id,
            box_id: box_id.to_string(),
            name: name.to_string(),
            created_at: now,
            disk_info,
        };
        self.store.save(&info)?;
        pending.commit()?;

        Ok(info)
    }

    /// Remove a snapshot. Refuses if any disk in the system depends on it.
    ///
    /// Walks full qcow2 backing chains to detect dependencies:
    /// 1. Box's current container disk
    /// 2. Other snapshot disks for this box
    /// 3. Clone base disks in `bases/`
    pub(crate) fn remove(
        &self,
        box_id: &str,
        name: &str,
        container_disk: &Path,
        bases_dir: &Path,
    ) -> BoxliteResult<()> {
        let info = self.store.find(box_id, name)?.ok_or_else(|| {
            BoxliteError::NotFound(format!(
                "snapshot '{}' not found for box '{}'",
                name, box_id
            ))
        })?;

        let snap_disk = info.disk_info.to_path_buf();
        let snap_canonical = crate::db::canonical_path_string(&snap_disk);
        let snap_exists = snap_disk.try_exists().map_err(|e| {
            BoxliteError::Storage(format!(
                "Cannot remove snapshot '{}': failed to inspect snapshot disk {}: {}",
                name,
                snap_disk.display(),
                e
            ))
        })?;
        if !snap_exists {
            // Snapshot disk already gone — drop its stale row and DB record.
            let pending = self
                .disk_backing
                .begin_relation_op(std::slice::from_ref(&snap_canonical), &[])?;
            match self.store.delete(&info.id) {
                Ok(()) => {
                    let _ = pending.commit();
                    return Ok(());
                }
                Err(error) => {
                    let _ = pending.abort_before_fs();
                    return Err(error);
                }
            }
        }

        // Check 1: Box's current container disk depends on this snapshot.
        let container_exists = container_disk.try_exists().map_err(|e| {
            BoxliteError::Storage(format!(
                "Cannot remove snapshot '{}': failed to inspect container disk {}: {}",
                name,
                container_disk.display(),
                e
            ))
        })?;
        if container_exists && crate::disk::is_backing_dependency(&snap_disk, container_disk)? {
            return Err(BoxliteError::InvalidState(
                "Cannot remove snapshot: current disk depends on this snapshot. \
                 Restore a different snapshot first."
                    .to_string(),
            ));
        }

        // Check 2: Other snapshot disks for this box depend on this snapshot.
        let all_snapshots = self.store.list(box_id)?;
        for other in &all_snapshots {
            if other.id == info.id {
                continue; // Skip self.
            }
            let other_disk = other.disk_info.to_path_buf();
            let other_exists = other_disk.try_exists().map_err(|e| {
                BoxliteError::Storage(format!(
                    "Cannot remove snapshot '{}': failed to inspect snapshot disk {}: {}",
                    name,
                    other_disk.display(),
                    e
                ))
            })?;
            if other_exists && crate::disk::is_backing_dependency(&snap_disk, &other_disk)? {
                return Err(BoxliteError::InvalidState(format!(
                    "Cannot remove snapshot '{}': snapshot '{}' depends on it via backing chain",
                    name, other.name
                )));
            }
        }

        // Check 3: Clone base disks in bases/ depend on this snapshot.
        match std::fs::read_dir(bases_dir) {
            Ok(entries) => {
                for entry in entries {
                    let entry = entry.map_err(|e| {
                        BoxliteError::Storage(format!(
                            "Cannot remove snapshot '{}': failed to read entry in bases dir {}: {}",
                            name,
                            bases_dir.display(),
                            e
                        ))
                    })?;
                    let path = entry.path();
                    let file_type = entry.file_type().map_err(|e| {
                        BoxliteError::Storage(format!(
                            "Cannot remove snapshot '{}': failed to inspect {}: {}",
                            name,
                            path.display(),
                            e
                        ))
                    })?;
                    if file_type.is_dir() {
                        continue;
                    }
                    if !path.extension().is_some_and(|ext| ext == "qcow2") {
                        continue;
                    }
                    if file_type.is_symlink() {
                        match std::fs::metadata(&path) {
                            Ok(meta) if meta.is_dir() => continue,
                            Ok(meta) if meta.is_file() => {}
                            Ok(_) => {
                                return Err(BoxliteError::Storage(format!(
                                    "Cannot remove snapshot '{}': symlink {} does not point to a regular file",
                                    name,
                                    path.display()
                                )));
                            }
                            Err(e) => {
                                return Err(BoxliteError::Storage(format!(
                                    "Cannot remove snapshot '{}': failed to inspect symlink {}: {}",
                                    name,
                                    path.display(),
                                    e
                                )));
                            }
                        }
                    } else if !file_type.is_file() {
                        continue;
                    }
                    if crate::disk::is_backing_dependency(&snap_disk, &path)? {
                        return Err(BoxliteError::InvalidState(format!(
                            "Cannot remove snapshot '{}': a clone base disk ({}) depends on it",
                            name,
                            path.file_name().unwrap_or_default().to_string_lossy()
                        )));
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(BoxliteError::Storage(format!(
                    "Cannot remove snapshot '{}': failed to read bases dir {}: {}",
                    name,
                    bases_dir.display(),
                    e
                )));
            }
        }

        // Database dependency check is an additional veto alongside the
        // fail-closed header checks above.
        let dependents = self
            .disk_backing
            .live_owners_depending_on(&snap_canonical)?;
        if !dependents.is_empty() {
            return Err(Self::dependency_error(
                name,
                box_id,
                &info.id,
                &all_snapshots,
                &dependents,
            ));
        }

        // All checks passed — delete two-phase: mark the outgoing row pending
        // before unlinking, finalize after the directory is gone.
        let pending = self
            .disk_backing
            .begin_relation_op(std::slice::from_ref(&snap_canonical), &[])?;
        if let Err(error) = self.store.delete(&info.id) {
            let _ = pending.abort_before_fs();
            return Err(error);
        }

        let snap_dir = snap_disk.parent().unwrap_or(Path::new(""));
        let mut dir_removed = true;
        if snap_dir.exists()
            && let Err(e) = std::fs::remove_dir_all(snap_dir)
        {
            dir_removed = false;
            tracing::warn!(
                snapshot = %name,
                dir = %snap_dir.display(),
                error = %e,
                "Failed to remove snapshot directory (DB record already deleted)"
            );
        }
        if dir_removed {
            pending.commit()?;
        }

        Ok(())
    }


    fn dependency_error(
        name: &str,
        box_id: &str,
        info_id: &str,
        all_snapshots: &[SnapshotInfo],
        dependents: &[crate::db::disk_backing::BackingOwner],
    ) -> BoxliteError {
        if dependents
            .iter()
            .any(|owner| owner.owner_kind == "box" && owner.owner_id == box_id)
        {
            return BoxliteError::InvalidState(
                "Cannot remove snapshot: current disk depends on this snapshot. \
                 Restore a different snapshot first."
                    .to_string(),
            );
        }
        for other in all_snapshots {
            if other.id == info_id {
                continue;
            }
            if dependents
                .iter()
                .any(|owner| owner.owner_kind == "snapshot" && owner.owner_id == other.id)
            {
                return BoxliteError::InvalidState(format!(
                    "Cannot remove snapshot '{}': snapshot '{}' depends on it via backing chain",
                    name, other.name
                ));
            }
        }
        if let Some(owner) = dependents.iter().find(|owner| owner.owner_kind == "base") {
            return BoxliteError::InvalidState(format!(
                "Cannot remove snapshot '{}': a clone base disk ({}) depends on it",
                name, owner.owner_id
            ));
        }
        let names: Vec<String> = dependents
            .iter()
            .map(|owner| format!("{}:{}", owner.owner_kind, owner.owner_id))
            .collect();
        BoxliteError::InvalidState(format!(
            "Cannot remove snapshot '{}': disks depend on it via backing chain ({})",
            name,
            names.join(", ")
        ))
    }

    /// Restore disks from a snapshot (COW child of snapshot file).
    pub(crate) fn restore_disks(
        &self,
        box_id: &str,
        name: &str,
        disks_dir: &Path,
    ) -> BoxliteResult<()> {
        let info = self.store.find(box_id, name)?.ok_or_else(|| {
            BoxliteError::NotFound(format!(
                "snapshot '{}' not found for box '{}'",
                name, box_id
            ))
        })?;

        let snap_disk = info.disk_info.to_path_buf();
        if !snap_disk.exists() {
            return Err(BoxliteError::Storage(format!(
                "Snapshot container disk not found at {}",
                snap_disk.display()
            )));
        }

        // Replace current container disk with a COW child of the snapshot.
        let container_disk = disks_dir.join(disk_filenames::CONTAINER_DISK);
        let container_canonical = crate::db::canonical_path_string(&container_disk);
        let guest_disk = disks_dir.join(disk_filenames::GUEST_ROOTFS_DISK);
        let guest_canonical = crate::db::canonical_path_string(&guest_disk);
        let snap_canonical = crate::db::canonical_path_string(&snap_disk);
        let pending = self.disk_backing.begin_relation_op(
            &[container_canonical, guest_canonical],
            &[crate::db::NewBackingRelation {
                backing_path: snap_canonical,
                owner_kind: crate::db::BackingOwnerKind::Box,
                owner_id: box_id.to_string(),
                owner_disk_path: crate::db::canonical_path_string(&container_disk),
            }],
        )?;
        if container_disk.exists() {
            std::fs::remove_file(&container_disk).map_err(|e| {
                BoxliteError::Storage(format!("Failed to remove current container disk: {}", e))
            })?;
        }
        Qcow2Helper::create_cow_child_disk(
            &snap_disk,
            BackingFormat::Qcow2,
            &container_disk,
            info.disk_info.container_disk_bytes,
        )?
        .leak();

        // Delete guest-rootfs.qcow2 so next start recreates it fresh from cache.
        if guest_disk.exists() {
            match std::fs::remove_file(&guest_disk) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(BoxliteError::Storage(format!(
                        "Failed to remove guest rootfs disk {}: {error}",
                        guest_disk.display()
                    )));
                }
            }
        }
        pending.commit()?;

        Ok(())
    }

    /// Disk-backing owners, *outside this box*, that depend on any of this
    /// box's snapshot disks. Queried from the `disk_backing` index (no header
    /// scan) — catches relations the DB never registered via `base_disk_ref`,
    /// e.g. another box restored from one of these snapshots.
    ///
    /// Returns `(snapshot_name, owner_kind, owner_id)` for every dependency.
    pub(crate) fn external_snapshot_dependents(
        &self,
        box_id: &str,
    ) -> BoxliteResult<Vec<(String, String, String)>> {
        let snaps = self.store.list(box_id)?;
        // Ids of this box's snapshots: an owner matching one of these is not
        // "external" — only other boxes / other snapshots / bases are.
        let own_snapshot_ids: std::collections::HashSet<&str> =
            snaps.iter().map(|s| s.id.as_str()).collect();

        let mut deps = Vec::new();
        for info in &snaps {
            let snap_canonical = crate::db::canonical_path_string(&info.disk_info.to_path_buf());
            for owner in self
                .disk_backing
                .live_owners_depending_on(&snap_canonical)?
            {
                let is_self_box = owner.owner_kind == "box" && owner.owner_id == box_id;
                let is_own_snapshot = owner.owner_kind == "snapshot"
                    && own_snapshot_ids.contains(owner.owner_id.as_str());
                if is_self_box || is_own_snapshot {
                    continue;
                }
                deps.push((
                    info.name.clone(),
                    owner.owner_kind.clone(),
                    owner.owner_id.clone(),
                ));
            }
        }
        Ok(deps)
    }

    /// Remove a box's snapshots and files, retaining any snapshot disk that
    /// surviving disks or bases still back onto (for example a clone base
    /// that points into the deleted source box's snapshot directory).
    ///
    /// Returns `true` when at least one snapshot disk was retained, so the
    /// caller keeps its directory in place for the surviving backing chains.
    /// Best-effort: errors are logged and fail closed (retain).
    pub(crate) fn remove_all_for_box(
        &self,
        box_id: &str,
        box_home: &Path,
        boxes_dir: &Path,
        bases_dir: &Path,
    ) -> bool {
        let snaps = match self.store.list(box_id) {
            Ok(snaps) => snaps,
            Err(e) => {
                tracing::warn!(
                    box_id = %box_id,
                    error = %e,
                    "Cannot list snapshots during box removal; retaining snapshot directory"
                );
                return true;
            }
        };
        let own_snapshot_ids: std::collections::HashSet<&str> =
            snaps.iter().map(|s| s.id.as_str()).collect();
        let snapshot_by_path: std::collections::HashMap<String, &SnapshotInfo> = snaps
            .iter()
            .map(|info| {
                (
                    crate::db::canonical_path_string(&info.disk_info.to_path_buf()),
                    info,
                )
            })
            .collect();
        let global_pending = self.disk_backing.has_pending().unwrap_or(true);

        let mut retained_canonical: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        let mut retain_all = false;
        for info in &snaps {
            let snap_disk = info.disk_info.to_path_buf();
            if !snap_disk.exists() {
                continue;
            }
            let snap_canonical = crate::db::canonical_path_string(&snap_disk);
            let owners = match self.disk_backing.live_owners_depending_on(&snap_canonical) {
                Ok(owners) => owners,
                Err(error) => {
                    tracing::warn!(
                        box_id = %box_id,
                        snapshot = %info.name,
                        %error,
                        "Cannot query backing dependents; retaining all snapshots"
                    );
                    retain_all = true;
                    break;
                }
            };
            let external_dependents: Vec<_> = owners
                .iter()
                .filter(|owner| {
                    let is_self_box = owner.owner_kind == "box" && owner.owner_id == box_id;
                    let is_own_snapshot = owner.owner_kind == "snapshot"
                        && own_snapshot_ids.contains(owner.owner_id.as_str());
                    !is_self_box && !is_own_snapshot
                })
                .collect();
            let committed = external_dependents
                .iter()
                .any(|owner| owner.state == "committed");
            let pending = external_dependents
                .iter()
                .any(|owner| owner.state == "pending")
                || global_pending;
            let header_dependent = if committed {
                true
            } else if pending {
                crate::disk::external_backing_dependency(bases_dir, boxes_dir, box_home, &snap_disk)
            } else {
                false
            };
            if committed || header_dependent {
                retained_canonical.insert(snap_canonical);
            }
        }

        // Include unregistered snapshot layers that are directly referenced by
        // a surviving external base/box (e.g. an interrupted create whose first
        // layer has a clone base pointing at it). Registered-snapshot closure
        // below would otherwise start from an empty set for this chain.
        let snapshots_dir_pre = box_home.join("snapshots");
        let box_home_canonical_pre = crate::db::canonical_path_string(box_home);
        if !retain_all && snapshots_dir_pre.exists() {
            match std::fs::read_dir(&snapshots_dir_pre) {
                Ok(entries) => {
                    for entry in entries {
                        let entry = match entry {
                            Ok(entry) => entry,
                            Err(_) => {
                                retain_all = true;
                                break;
                            }
                        };
                        let path = entry.path();
                        let file_type = match entry.file_type() {
                            Ok(ft) => ft,
                            Err(_) => {
                                retain_all = true;
                                break;
                            }
                        };
                        let mut candidates = Vec::new();
                        if file_type.is_dir() {
                            for next in walkdir::WalkDir::new(&path) {
                                match next {
                                    Ok(e)
                                        if e.file_type().is_file()
                                            && e.path().extension().is_some_and(|ext| {
                                                ext == "qcow2"
                                            }) =>
                                    {
                                        candidates.push(e.path().to_path_buf());
                                    }
                                    Ok(_) => {}
                                    Err(_) => {
                                        retain_all = true;
                                        break;
                                    }
                                }
                            }
                        } else if path.extension().is_some_and(|ext| ext == "qcow2") {
                            candidates.push(path);
                        }
                        if retain_all {
                            break;
                        }
                        for candidate in candidates {
                            let candidate_canonical =
                                crate::db::canonical_path_string(&candidate);
                            if retained_canonical.contains(&candidate_canonical) {
                                continue;
                            }
                            let owners = match self
                                .disk_backing
                                .live_owners_depending_on(&candidate_canonical)
                            {
                                Ok(owners) => owners,
                                Err(_) => {
                                    retain_all = true;
                                    break;
                                }
                            };
                            let external_committed = owners.iter().any(|owner| {
                                owner.state == "committed"
                                    && !std::path::Path::new(&owner.owner_disk_path)
                                        .starts_with(&box_home_canonical_pre)
                            });
                            if !external_committed {
                                continue;
                            }
                            retained_canonical.insert(candidate_canonical);
                        }
                    }
                }
                Err(_) => retain_all = true,
            }
        }

        // Close the retained set over same-box ancestor snapshots: retaining a
        // snapshot must also retain every snapshot in its backing chain.
        if !retain_all {
            let snapshots_root_canonical =
                crate::db::canonical_path_string(&box_home.join("snapshots"));
            let mut queue: Vec<PathBuf> = retained_canonical
                .iter()
                .map(PathBuf::from)
                .collect();
            while let Some(disk) = queue.pop() {
                let parent = match crate::disk::read_backing_file_path(&disk) {
                    Ok(Some(backing)) => PathBuf::from(backing),
                    Ok(None) => continue,
                    Err(error) => {
                        tracing::warn!(
                            box_id = %box_id,
                            path = %disk.display(),
                            %error,
                            "Cannot inspect retained snapshot backing chain; retaining all snapshots"
                        );
                        retain_all = true;
                        break;
                    }
                };
                let parent_canonical = crate::db::canonical_path_string(&parent);
                // Include unregistered snapshot disks left by an interrupted
                // create: any backing layer under this box's snapshots/ dir is
                // part of the retained chain even without a snapshot row.
                let is_internal_snapshot = parent_canonical
                    .starts_with(&snapshots_root_canonical)
                    && parent_canonical.len() > snapshots_root_canonical.len();
                if (snapshot_by_path.contains_key(&parent_canonical) || is_internal_snapshot)
                    && retained_canonical.insert(parent_canonical.clone())
                {
                    queue.push(PathBuf::from(parent_canonical));
                }
            }
        }
        if retain_all {
            for info in &snaps {
                let snap_disk = info.disk_info.to_path_buf();
                if snap_disk.exists() {
                    retained_canonical
                        .insert(crate::db::canonical_path_string(&snap_disk));
                }
            }
        }

        let mut retained_paths: Vec<std::path::PathBuf> = Vec::new();
        for info in &snaps {
            let snap_disk = info.disk_info.to_path_buf();
            let snap_canonical = crate::db::canonical_path_string(&snap_disk);
            if !snap_disk.exists() {
                let _ = self.disk_backing.remove_for_owner_disk(&snap_canonical);
                continue;
            }
            if retained_canonical.contains(&snap_canonical) {
                tracing::info!(
                    box_id = %box_id,
                    snapshot = %info.name,
                    path = %snap_disk.display(),
                    "Retaining snapshot disk still referenced by a surviving backing chain"
                );
                retained_paths.push(snap_disk);
                continue;
            }

            // Mark the snapshot's own outgoing row pending before removing its
            // directory, then finalize the row deletion.
            let pending_op = match self
                .disk_backing
                .begin_relation_op(std::slice::from_ref(&snap_canonical), &[])
            {
                Ok(op) => op,
                Err(error) => {
                    tracing::warn!(
                        box_id = %box_id,
                        snapshot = %info.name,
                        %error,
                        "Could not mark snapshot backing row pending; retaining"
                    );
                    retained_paths.push(snap_disk);
                    continue;
                }
            };
            let snap_dir = snap_disk.parent().unwrap_or(Path::new(""));
            let mut dir_removed = true;
            if snap_dir.exists()
                && let Err(e) = std::fs::remove_dir_all(snap_dir)
            {
                dir_removed = false;
                tracing::warn!(
                    box_id = %box_id,
                    snapshot = %info.name,
                    dir = %snap_dir.display(),
                    error = %e,
                    "Failed to remove snapshot directory"
                );
            }
            if dir_removed
                && let Err(error) = pending_op.commit()
            {
                tracing::warn!(box_id = %box_id, %error, "Could not finalize snapshot backing rows");
            }
        }

        // Delete all snapshot DB records for this box (the box itself is gone).
        if let Err(e) = self.store.delete_all_for_box(box_id) {
            tracing::warn!(
                box_id = %box_id,
                error = %e,
                "Failed to delete snapshot DB records"
            );
        }

        // Sweep remaining entries under snapshots/ that are not retained.
        let snapshots_dir = box_home.join("snapshots");
        if snapshots_dir.exists() {
            let box_home_canonical =
                std::path::PathBuf::from(crate::db::canonical_path_string(box_home));
            let retained: Vec<std::path::PathBuf> = retained_canonical
                .iter()
                .map(std::path::PathBuf::from)
                .collect();
            match std::fs::read_dir(&snapshots_dir) {
                Ok(entries) => {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        let canonical =
                            std::path::PathBuf::from(crate::db::canonical_path_string(&path));
                        let needed = retained.iter().any(|kept| kept.starts_with(&canonical));
                        if needed {
                            continue;
                        }
                        if retain_all {
                            retained_paths.push(path);
                            continue;
                        }
                        let file_type = match entry.file_type() {
                            Ok(file_type) => file_type,
                            Err(error) => {
                                tracing::warn!(
                                    box_id = %box_id,
                                    path = %path.display(),
                                    %error,
                                    "Retaining snapshot entry whose type cannot be inspected"
                                );
                                retained_paths.push(path);
                                continue;
                            }
                        };
                        // Unregistered snapshot disks may still be referenced by a
                        // surviving clone base; check the same dependency guards used
                        // for registered rows before deleting the entry.
                        let mut candidates = Vec::new();
                        let mut referenced = false;
                        if file_type.is_dir() {
                            for next in walkdir::WalkDir::new(&path) {
                                match next {
                                    Ok(entry)
                                        if entry.file_type().is_file()
                                            && entry.path().extension().is_some_and(|ext| {
                                                ext == "qcow2"
                                            }) =>
                                    {
                                        candidates.push(entry.path().to_path_buf());
                                    }
                                    Ok(_) => {}
                                    Err(error) => {
                                        tracing::warn!(
                                            box_id = %box_id,
                                            path = %path.display(),
                                            %error,
                                            "Retaining snapshot entry whose contents cannot be inspected"
                                        );
                                        referenced = true;
                                        break;
                                    }
                                }
                            }
                        } else if path.extension().is_some_and(|ext| ext == "qcow2") {
                            candidates.push(path.clone());
                        }
                        let candidates_for_retain = candidates.clone();
                        for candidate in candidates {
                            let candidate_canonical =
                                crate::db::canonical_path_string(&candidate);
                            let owners = match self
                                .disk_backing
                                .live_owners_depending_on(&candidate_canonical)
                            {
                                Ok(owners) => owners,
                                Err(error) => {
                                    tracing::warn!(
                                        box_id = %box_id,
                                        path = %candidate.display(),
                                        %error,
                                        "Retaining snapshot entry: dependency query failed"
                                    );
                                    referenced = true;
                                    break;
                                }
                            };
                            let external_committed = owners.iter().any(|owner| {
                                if owner.state != "committed" {
                                    return false;
                                }
                                let owner_path = std::path::Path::new(&owner.owner_disk_path);
                                let owner_is_retained = retained_canonical.contains(
                                    &crate::db::canonical_path_string(owner_path),
                                );
                                !owner_path.starts_with(&box_home_canonical)
                                    || owner_is_retained
                            });
                            if external_committed {
                                referenced = true;
                                break;
                            }
                            let pending = owners.iter().any(|owner| owner.state == "pending")
                                || self.disk_backing.has_pending().unwrap_or(true);
                            if pending
                                && crate::disk::external_backing_dependency(
                                    bases_dir, boxes_dir, box_home, &candidate,
                                )
                            {
                                referenced = true;
                                break;
                            }
                        }
                        if referenced {
                            for candidate in candidates_for_retain {
                                retained_canonical.insert(crate::db::canonical_path_string(
                                    &candidate,
                                ));
                            }
                            tracing::info!(
                                box_id = %box_id,
                                path = %path.display(),
                                "Retaining unregistered snapshot entry still referenced by a surviving backing chain"
                            );
                            retained_paths.push(path);
                            continue;
                        }
                        let result = if file_type.is_dir() {
                            std::fs::remove_dir_all(&path)
                        } else {
                            std::fs::remove_file(&path)
                        };
                        if let Err(e) = result {
                            tracing::warn!(
                                box_id = %box_id,
                                path = %path.display(),
                                error = %e,
                                "Failed to remove unreferenced snapshot entry"
                            );
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        box_id = %box_id,
                        dir = %snapshots_dir.display(),
                        error = %e,
                        "Failed to read snapshots directory"
                    );
                }
            }
            if retained_paths.is_empty() && retained_canonical.is_empty() {
                let _ = std::fs::remove_dir(&snapshots_dir);
            }
        }

        !retained_paths.is_empty() || !retained_canonical.is_empty()
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_snapshot_copy_publication_and_cleanup() {
        let home = tempfile::tempdir().unwrap();
        let manager = SnapshotManager::new(SnapshotStore::new(
            crate::db::Database::open(&home.path().join("boxlite.db")).unwrap(),
        ));
        let source = home
            .path()
            .join("disks")
            .join(disk_filenames::CONTAINER_DISK);
        Qcow2Helper::create_disk(&source, true).unwrap();

        let copy = manager
            .prepare_copy(home.path(), "published", "box")
            .unwrap();
        let copy = SnapshotManager::copy_disk(copy).unwrap();
        assert!(manager.get("box", "published").unwrap().is_none());
        let published = manager.publish_copy(copy).unwrap();
        assert_eq!(
            published.disk_info.as_path(),
            home.path().join("snapshots/published/disk.qcow2")
        );
        assert_eq!(
            manager.get("box", "published").unwrap().unwrap().id,
            published.id
        );

        let interrupted = manager
            .prepare_copy(home.path(), "interrupted", "box")
            .unwrap();
        let interrupted = SnapshotManager::copy_disk(interrupted).unwrap();
        let interrupted_path = interrupted
            .directory
            .keep()
            .join(disk_filenames::CONTAINER_DISK);
        assert!(manager.get("box", "interrupted").unwrap().is_none());
        assert!(matches!(
            manager.prepare_copy(home.path(), "interrupted", "box"),
            Err(BoxliteError::AlreadyExists(_))
        ));
        assert!(interrupted_path.is_file());
        assert!(published.disk_info.as_path().is_file());

        let copy = manager
            .prepare_copy(home.path(), "copy-error", "box")
            .unwrap();
        let obstructed_path = copy.info.disk_info.to_path_buf();
        fs::create_dir(&obstructed_path).unwrap();
        assert!(SnapshotManager::copy_disk(copy).is_err());
        assert!(!obstructed_path.exists());
        assert!(manager.get("box", "copy-error").unwrap().is_none());

        let copy = manager
            .prepare_copy(home.path(), "cancelled", "box")
            .unwrap();
        let copy = SnapshotManager::copy_disk(copy).unwrap();
        let cancelled_path = copy.info.disk_info.to_path_buf();
        drop(copy);
        assert!(manager.get("box", "cancelled").unwrap().is_none());
        assert!(!cancelled_path.exists());
        assert!(source.exists());
    }

    // ── validate_snapshot_name tests ──────────────────────────────────

    #[test]
    fn test_validate_snapshot_name_rejects_path_traversal() {
        assert!(validate_snapshot_name("../etc").is_err());
        assert!(validate_snapshot_name("../../root").is_err());
    }

    #[test]
    fn test_validate_snapshot_name_rejects_absolute() {
        assert!(validate_snapshot_name("/etc/shadow").is_err());
    }

    #[test]
    fn test_validate_snapshot_name_rejects_backslash() {
        assert!(validate_snapshot_name("foo\\bar").is_err());
    }

    #[test]
    fn test_validate_snapshot_name_rejects_null_byte() {
        assert!(validate_snapshot_name("foo\0bar").is_err());
    }

    #[test]
    fn test_validate_snapshot_name_rejects_dot_prefix() {
        assert!(validate_snapshot_name(".hidden").is_err());
    }

    #[test]
    fn test_validate_snapshot_name_rejects_empty() {
        assert!(validate_snapshot_name("").is_err());
    }

    #[test]
    fn test_validate_snapshot_name_rejects_long() {
        let long_name = "a".repeat(256);
        assert!(validate_snapshot_name(&long_name).is_err());
    }

    #[test]
    fn test_validate_snapshot_name_accepts_valid() {
        assert!(validate_snapshot_name("my-snap_v2.1").is_ok());
        assert!(validate_snapshot_name("UPPER").is_ok());
        assert!(validate_snapshot_name("123").is_ok());
        assert!(validate_snapshot_name(&"a".repeat(255)).is_ok());
    }

    #[test]
    fn test_remove_skips_subdirectory_in_bases_dir() {
        let home = tempfile::tempdir().unwrap();
        let manager = SnapshotManager::new(SnapshotStore::new(
            crate::db::Database::open(&home.path().join("boxlite.db")).unwrap(),
        ));
        let source = home
            .path()
            .join("disks")
            .join(disk_filenames::CONTAINER_DISK);
        Qcow2Helper::create_disk(&source, true).unwrap();

        let copy = manager.prepare_copy(home.path(), "snap-1", "box").unwrap();
        let copy = SnapshotManager::copy_disk(copy).unwrap();
        let published = manager.publish_copy(copy).unwrap();

        let bases_dir = home.path().join("bases");
        fs::create_dir_all(bases_dir.join("ignored.qcow2")).unwrap();

        manager
            .remove(
                "box",
                "snap-1",
                &home.path().join("disks/missing.qcow2"),
                &bases_dir,
            )
            .expect("subdirectories in bases_dir must be skipped");
        assert!(manager.get("box", "snap-1").unwrap().is_none());
        assert!(!published.disk_info.as_path().exists());
    }

    #[test]
    fn test_remove_fails_closed_when_base_qcow2_is_corrupted() {
        let home = tempfile::tempdir().unwrap();
        let manager = SnapshotManager::new(SnapshotStore::new(
            crate::db::Database::open(&home.path().join("boxlite.db")).unwrap(),
        ));
        let source = home
            .path()
            .join("disks")
            .join(disk_filenames::CONTAINER_DISK);
        Qcow2Helper::create_disk(&source, true).unwrap();

        let copy = manager.prepare_copy(home.path(), "snap-1", "box").unwrap();
        let copy = SnapshotManager::copy_disk(copy).unwrap();
        let published = manager.publish_copy(copy).unwrap();

        let bases_dir = home.path().join("bases");
        fs::create_dir_all(&bases_dir).unwrap();
        fs::write(bases_dir.join("corrupted.qcow2"), b"QFI\xfb").unwrap();

        let result = manager.remove(
            "box",
            "snap-1",
            &home.path().join("disks/missing.qcow2"),
            &bases_dir,
        );

        assert!(
            result.is_err(),
            "corrupted qcow2 in bases_dir must block snapshot removal fail-closed"
        );
        assert!(
            manager.get("box", "snap-1").unwrap().is_some(),
            "snapshot DB record must remain intact on Check 3 error"
        );
        assert!(
            published.disk_info.as_path().is_file(),
            "snapshot disk file must remain intact on Check 3 error"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_remove_blocks_when_base_qcow2_symlink_depends_on_snapshot() {
        let home = tempfile::tempdir().unwrap();
        let manager = SnapshotManager::new(SnapshotStore::new(
            crate::db::Database::open(&home.path().join("boxlite.db")).unwrap(),
        ));
        let source = home
            .path()
            .join("disks")
            .join(disk_filenames::CONTAINER_DISK);
        Qcow2Helper::create_disk(&source, true).unwrap();

        let copy = manager.prepare_copy(home.path(), "snap-1", "box").unwrap();
        let copy = SnapshotManager::copy_disk(copy).unwrap();
        let published = manager.publish_copy(copy).unwrap();

        let target_base = home.path().join("external-clone-base.qcow2");
        let _target_disk = Qcow2Helper::create_cow_child_disk(
            published.disk_info.as_path(),
            crate::disk::BackingFormat::Qcow2,
            &target_base,
            10 * 1024 * 1024 * 1024,
        )
        .unwrap();

        let bases_dir = home.path().join("bases");
        fs::create_dir_all(&bases_dir).unwrap();
        std::os::unix::fs::symlink(&target_base, bases_dir.join("linked-base.qcow2")).unwrap();

        let result = manager.remove(
            "box",
            "snap-1",
            &home.path().join("disks/missing.qcow2"),
            &bases_dir,
        );

        assert!(
            matches!(result, Err(BoxliteError::InvalidState(_))),
            "valid qcow2 symlink depending on snapshot must block removal, got: {result:?}"
        );
        assert!(manager.get("box", "snap-1").unwrap().is_some());
        assert!(published.disk_info.as_path().is_file());
    }

    #[cfg(unix)]
    #[test]
    fn test_remove_fails_closed_when_base_qcow2_symlink_is_dangling() {
        let home = tempfile::tempdir().unwrap();
        let manager = SnapshotManager::new(SnapshotStore::new(
            crate::db::Database::open(&home.path().join("boxlite.db")).unwrap(),
        ));
        let source = home
            .path()
            .join("disks")
            .join(disk_filenames::CONTAINER_DISK);
        Qcow2Helper::create_disk(&source, true).unwrap();

        let copy = manager.prepare_copy(home.path(), "snap-1", "box").unwrap();
        let copy = SnapshotManager::copy_disk(copy).unwrap();
        let published = manager.publish_copy(copy).unwrap();

        let bases_dir = home.path().join("bases");
        fs::create_dir_all(&bases_dir).unwrap();
        std::os::unix::fs::symlink(
            home.path().join("does-not-exist.qcow2"),
            bases_dir.join("dangling.qcow2"),
        )
        .unwrap();

        let result = manager.remove(
            "box",
            "snap-1",
            &home.path().join("disks/missing.qcow2"),
            &bases_dir,
        );

        assert!(
            matches!(result, Err(BoxliteError::Storage(_))),
            "dangling qcow2 symlink in bases_dir must fail closed, got: {result:?}"
        );
        assert!(manager.get("box", "snap-1").unwrap().is_some());
        assert!(published.disk_info.as_path().is_file());
    }

    #[cfg(unix)]
    #[test]
    fn test_remove_skips_dir_symlink_named_qcow2_in_bases_dir() {
        let home = tempfile::tempdir().unwrap();
        let manager = SnapshotManager::new(SnapshotStore::new(
            crate::db::Database::open(&home.path().join("boxlite.db")).unwrap(),
        ));
        let source = home
            .path()
            .join("disks")
            .join(disk_filenames::CONTAINER_DISK);
        Qcow2Helper::create_disk(&source, true).unwrap();

        let copy = manager.prepare_copy(home.path(), "snap-1", "box").unwrap();
        let copy = SnapshotManager::copy_disk(copy).unwrap();
        let published = manager.publish_copy(copy).unwrap();

        let target_dir = home.path().join("some-dir");
        fs::create_dir_all(&target_dir).unwrap();
        let bases_dir = home.path().join("bases");
        fs::create_dir_all(&bases_dir).unwrap();
        std::os::unix::fs::symlink(&target_dir, bases_dir.join("dir-link.qcow2")).unwrap();

        manager
            .remove(
                "box",
                "snap-1",
                &home.path().join("disks/missing.qcow2"),
                &bases_dir,
            )
            .expect("directory symlink named .qcow2 in bases_dir must be skipped");
        assert!(manager.get("box", "snap-1").unwrap().is_none());
        assert!(!published.disk_info.as_path().exists());
    }

    #[test]
    fn test_validate_snapshot_name_rejects_dot_and_dotdot() {
        assert!(validate_snapshot_name(".").is_err());
        assert!(validate_snapshot_name("..").is_err());
    }

    fn save_snapshot_for_test(
        manager: &SnapshotManager,
        home: &Path,
        box_id: &str,
        name: &str,
    ) -> PathBuf {
        let snap_disk = home
            .join("boxes")
            .join(box_id)
            .join("snapshots")
            .join(name)
            .join(disk_filenames::CONTAINER_DISK);
        std::fs::create_dir_all(snap_disk.parent().unwrap()).unwrap();
        Qcow2Helper::create_disk(&snap_disk, true).unwrap();
        let info = SnapshotInfo {
            id: format!("id-{name}"),
            box_id: box_id.to_string(),
            name: name.to_string(),
            created_at: 1,
            disk_info: crate::disk::DiskInfo {
                base_path: snap_disk.to_string_lossy().into_owned(),
                container_disk_bytes: 1024 * 1024,
                size_bytes: 0,
            },
        };
        manager.store().save(&info).unwrap();
        snap_disk
    }

    fn snapshot_manager(home: &Path) -> SnapshotManager {
        SnapshotManager::new(SnapshotStore::new(
            crate::db::Database::open(&home.join("boxlite.db")).unwrap(),
        ))
    }

    #[test]
    fn remove_snapshot_uses_db_dependency_only() {
        let home = tempfile::tempdir().unwrap();
        let manager = snapshot_manager(home.path());
        let snap_disk = save_snapshot_for_test(&manager, home.path(), "box-1", "S1");
        let snap_canonical = crate::db::canonical_path_string(&snap_disk);
        let other_disk = home.path().join("other-box-disk.qcow2");
        std::fs::write(&other_disk, b"owner disk").unwrap();
        let owner_disk = crate::db::canonical_path_string(&other_disk);
        manager
            .disk_backing()
            .record(
                &snap_canonical,
                crate::db::BackingOwnerKind::Box,
                "other-box",
                &owner_disk,
            )
            .unwrap();

        let error = manager
            .remove(
                "box-1",
                "S1",
                Path::new("/nonexistent/container.qcow2"),
                Path::new("/nonexistent/bases"),
            )
            .unwrap_err();
        assert!(
            matches!(&error, BoxliteError::InvalidState(message) if message.contains("other-box")),
            "unexpected error: {error}"
        );

        manager
            .disk_backing()
            .remove_for_owner_disk(&owner_disk)
            .unwrap();
        manager
            .remove(
                "box-1",
                "S1",
                Path::new("/nonexistent/container.qcow2"),
                Path::new("/nonexistent/bases"),
            )
            .unwrap();
        assert!(!snap_disk.exists());
        assert!(manager.get("box-1", "S1").unwrap().is_none());
    }

    #[test]
    fn remove_snapshot_reports_current_disk_dependency_from_db() {
        let home = tempfile::tempdir().unwrap();
        let manager = snapshot_manager(home.path());
        let snap_disk = save_snapshot_for_test(&manager, home.path(), "box-1", "S1");
        let snap_canonical = crate::db::canonical_path_string(&snap_disk);
        let container = home
            .path()
            .join("boxes")
            .join("box-1")
            .join("disks")
            .join(disk_filenames::CONTAINER_DISK);
        std::fs::create_dir_all(container.parent().unwrap()).unwrap();
        Qcow2Helper::create_disk(&container, true).unwrap();
        manager
            .disk_backing()
            .record(
                &snap_canonical,
                crate::db::BackingOwnerKind::Box,
                "box-1",
                &crate::db::canonical_path_string(&container),
            )
            .unwrap();

        let error = manager
            .remove("box-1", "S1", &container, Path::new("/nonexistent/bases"))
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("current disk depends on this snapshot"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn remove_all_for_box_retains_db_referenced_snapshot() {
        let home = tempfile::tempdir().unwrap();
        let manager = snapshot_manager(home.path());
        let box_home = home.path().join("boxes").join("box-1");
        let snap_disk = save_snapshot_for_test(&manager, home.path(), "box-1", "S1");
        let snap_canonical = crate::db::canonical_path_string(&snap_disk);
        let bases_dir = home.path().join("bases");
        std::fs::create_dir_all(&bases_dir).unwrap();
        let owner_path = bases_dir.join("base0001.qcow2");
        std::fs::write(&owner_path, b"base owner disk").unwrap();
        let owner_disk = crate::db::canonical_path_string(&owner_path);
        manager
            .disk_backing()
            .record(
                &snap_canonical,
                crate::db::BackingOwnerKind::Base,
                "base0001",
                &owner_disk,
            )
            .unwrap();

        let retained = manager.remove_all_for_box(
            "box-1",
            &box_home,
            &home.path().join("boxes"),
            &home.path().join("bases"),
        );
        assert!(retained);
        assert!(snap_disk.exists(), "referenced snapshot disk must be kept");
        assert!(
            manager
                .disk_backing()
                .has_dependents(&snap_canonical)
                .unwrap(),
            "the surviving base dependency row must remain"
        );
        assert!(manager.get("box-1", "S1").unwrap().is_none());

        // Once the last dependency row is gone, the retained directory is swept.
        manager
            .disk_backing()
            .remove_for_owner_disk(&owner_disk)
            .unwrap();
        let retained = manager.remove_all_for_box(
            "box-1",
            &box_home,
            &home.path().join("boxes"),
            &home.path().join("bases"),
        );
        assert!(!retained);
        assert!(
            !snap_disk.exists(),
            "unreferenced snapshot disk must be removed"
        );
    }

    #[test]
    fn remove_snapshot_pending_state_falls_back_to_header_scan() {
        use crate::disk::BackingFormat;

        let home = tempfile::tempdir().unwrap();
        let manager = snapshot_manager(home.path());
        let snap_disk = save_snapshot_for_test(&manager, home.path(), "box-1", "S1");
        let snap_canonical = crate::db::canonical_path_string(&snap_disk);
        let container = home
            .path()
            .join("boxes")
            .join("box-1")
            .join("disks")
            .join(disk_filenames::CONTAINER_DISK);
        Qcow2Helper::create_cow_child_disk(
            &snap_disk,
            BackingFormat::Qcow2,
            &container,
            1024 * 1024,
        )
        .unwrap()
        .leak();
        // Simulate an in-flight mutation: a pending row references the
        // snapshot, but no committed row exists yet. The check must scan
        // headers and reject instead of trusting the empty committed set.
        let unrelated = "/nonexistent/in-flight.qcow2";
        let op = manager
            .disk_backing()
            .begin_relation_op(
                &[unrelated.to_string()],
                &[crate::db::NewBackingRelation {
                    backing_path: snap_canonical,
                    owner_kind: crate::db::BackingOwnerKind::Box,
                    owner_id: "other-box".into(),
                    owner_disk_path: unrelated.to_string(),
                }],
            )
            .unwrap();
        let error = manager
            .remove("box-1", "S1", &container, Path::new("/nonexistent/bases"))
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("current disk depends on this snapshot"),
            "unexpected error: {error}"
        );
        op.abort_before_fs().unwrap();
    }

    #[test]
    fn remove_all_for_box_pending_state_falls_back_to_header_scan() {
        use crate::disk::BackingFormat;

        let home = tempfile::tempdir().unwrap();
        let manager = snapshot_manager(home.path());
        let box_home = home.path().join("boxes").join("box-1");
        let snap_disk = save_snapshot_for_test(&manager, home.path(), "box-1", "S1");
        let bases_dir = home.path().join("bases");
        std::fs::create_dir_all(&bases_dir).unwrap();
        let base_ref = bases_dir.join("clone0001.qcow2");
        Qcow2Helper::create_cow_child_disk(
            &snap_disk,
            BackingFormat::Qcow2,
            &base_ref,
            1024 * 1024,
        )
        .unwrap()
        .leak();

        // No committed row for base_ref; global pending forces the header scan
        // which notices the external base references the snapshot.
        let unrelated = "/nonexistent/in-flight.qcow2";
        let op = manager
            .disk_backing()
            .begin_relation_op(
                &[unrelated.to_string()],
                &[crate::db::NewBackingRelation {
                    backing_path: "/somewhere/else.qcow2".into(),
                    owner_kind: crate::db::BackingOwnerKind::Box,
                    owner_id: "other-box".into(),
                    owner_disk_path: unrelated.to_string(),
                }],
            )
            .unwrap();

        let retained =
            manager.remove_all_for_box("box-1", &box_home, &home.path().join("boxes"), &bases_dir);
        assert!(
            retained,
            "pending state must trigger the external header scan"
        );
        assert!(snap_disk.exists());
        op.abort_before_fs().unwrap();
    }

    #[test]
    fn prepare_copy_propagates_backing_header_read_error() {
        let home = tempfile::tempdir().unwrap();
        let manager = snapshot_manager(home.path());
        let source_dir = home.path().join("disks");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::write(
            source_dir.join(disk_filenames::CONTAINER_DISK),
            b"not qcow2",
        )
        .unwrap();
        let error = match manager.prepare_copy(home.path(), "bad", "box-1") {
            Ok(_) => panic!("unreadable header must not be recorded as no backing"),
            Err(error) => error,
        };
        assert!(matches!(error, BoxliteError::Storage(_)), "{error:?}");
    }

    #[test]
    fn remove_snapshot_pending_fallback_fails_closed_on_unreadable_base() {
        let home = tempfile::tempdir().unwrap();
        let manager = snapshot_manager(home.path());
        let _snap_disk = save_snapshot_for_test(&manager, home.path(), "box-1", "S1");
        let bases_dir = home.path().join("bases");
        std::fs::create_dir_all(&bases_dir).unwrap();
        std::fs::write(bases_dir.join("corrupt01.qcow2"), b"QFI\xfb").unwrap();
        let unrelated = "/nonexistent/in-flight.qcow2";
        let op = manager
            .disk_backing()
            .begin_relation_op(
                &[unrelated.to_string()],
                &[crate::db::NewBackingRelation {
                    backing_path: "/somewhere/else.qcow2".into(),
                    owner_kind: crate::db::BackingOwnerKind::Box,
                    owner_id: "other-box".into(),
                    owner_disk_path: unrelated.to_string(),
                }],
            )
            .unwrap();
        let error = manager
            .remove(
                "box-1",
                "S1",
                Path::new("/nonexistent/container.qcow2"),
                &bases_dir,
            )
            .expect_err("unreadable base header must fail closed");
        assert!(matches!(error, BoxliteError::Storage(_)), "{error:?}");
        op.abort_before_fs().unwrap();
    }

    #[test]
    fn remove_all_for_box_retains_unregistered_snapshot_referenced_by_base() {
        use crate::disk::BackingFormat;

        let home = tempfile::tempdir().unwrap();
        let manager = snapshot_manager(home.path());
        let box_home = home.path().join("boxes").join("box-1");
        let snap_dir = box_home.join("snapshots").join("Unregistered");
        let snap_disk = snap_dir.join(disk_filenames::CONTAINER_DISK);
        std::fs::create_dir_all(&snap_dir).unwrap();
        Qcow2Helper::create_disk(&snap_disk, true).unwrap();
        // No snapshot DB record for the directory, but a clone base references it.
        let bases_dir = home.path().join("bases");
        std::fs::create_dir_all(&bases_dir).unwrap();
        let base_file = bases_dir.join("clone0001.qcow2");
        Qcow2Helper::create_cow_child_disk(
            &snap_disk,
            BackingFormat::Qcow2,
            &base_file,
            1024 * 1024,
        )
        .unwrap()
        .leak();
        manager
            .disk_backing()
            .sync_from_disk(crate::db::BackingOwnerKind::Base, "clone0001", &base_file)
            .unwrap();

        let retained =
            manager.remove_all_for_box("box-1", &box_home, &home.path().join("boxes"), &bases_dir);
        assert!(retained, "unregistered snapshot disk must be retained");
        assert!(snap_disk.exists());
        assert!(base_file.exists());

        // Once the external clone base is gone, the sweep may delete it.
        std::fs::remove_file(&base_file).unwrap();
        manager
            .disk_backing()
            .remove_for_owner_disk(&crate::db::canonical_path_string(&base_file))
            .unwrap();
        let retained =
            manager.remove_all_for_box("box-1", &box_home, &home.path().join("boxes"), &bases_dir);
        assert!(!retained);
        assert!(!snap_disk.exists());
    }

    #[test]
    fn dropped_snapshot_copy_aborts_pending_relation() {
        use crate::disk::BackingFormat;

        let home = tempfile::tempdir().unwrap();
        let manager = snapshot_manager(home.path());
        let base = home.path().join("base.qcow2");
        Qcow2Helper::create_disk(&base, true).unwrap();
        let source = home
            .path()
            .join("disks")
            .join(disk_filenames::CONTAINER_DISK);
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        Qcow2Helper::create_cow_child_disk(&base, BackingFormat::Qcow2, &source, 1024 * 1024)
            .unwrap()
            .leak();
        let base_canonical = crate::db::canonical_path_string(&base);

        let copy = manager
            .prepare_copy(home.path(), "cancelled", "box-1")
            .unwrap();
        assert!(manager.disk_backing().has_pending().unwrap());
        // Simulate future cancellation while waiting for quiesce/thaw.
        drop(copy);
        assert!(!manager.disk_backing().has_pending().unwrap());
        assert!(
            manager
                .disk_backing()
                .owners_depending_on(&base_canonical)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn remove_all_retains_ancestor_snapshot_of_retained_snapshot() {
        use crate::disk::BackingFormat;

        let home = tempfile::tempdir().unwrap();
        let manager = snapshot_manager(home.path());
        let box_home = home.path().join("boxes").join("box-1");
        // S1 <- S2 chain inside the box snapshot directory.
        let s1_disk = box_home
            .join("snapshots")
            .join("S1")
            .join(disk_filenames::CONTAINER_DISK);
        std::fs::create_dir_all(s1_disk.parent().unwrap()).unwrap();
        Qcow2Helper::create_disk(&s1_disk, true).unwrap();
        let s2_disk = box_home
            .join("snapshots")
            .join("S2")
            .join(disk_filenames::CONTAINER_DISK);
        std::fs::create_dir_all(s2_disk.parent().unwrap()).unwrap();
        Qcow2Helper::create_cow_child_disk(&s1_disk, BackingFormat::Qcow2, &s2_disk, 1024 * 1024)
            .unwrap()
            .leak();
        for (id, name, disk) in [
            ("snap-s1", "S1", &s1_disk),
            ("snap-s2", "S2", &s2_disk),
        ] {
            manager
                .store()
                .save(&SnapshotInfo {
                    id: id.into(),
                    box_id: "box-1".into(),
                    name: name.into(),
                    created_at: 1,
                    disk_info: crate::disk::DiskInfo {
                        base_path: disk.to_string_lossy().into_owned(),
                        container_disk_bytes: 1024 * 1024,
                        size_bytes: 0,
                    },
                })
                .unwrap();
        }
        // External clone base points at S2.
        let bases_dir = home.path().join("bases");
        std::fs::create_dir_all(&bases_dir).unwrap();
        let base_file = bases_dir.join("clone0001.qcow2");
        Qcow2Helper::create_cow_child_disk(&s2_disk, BackingFormat::Qcow2, &base_file, 1024 * 1024)
            .unwrap()
            .leak();
        manager
            .disk_backing()
            .sync_from_disk(
                crate::db::BackingOwnerKind::Base,
                "clone0001",
                &base_file,
            )
            .unwrap();

        let retained = manager.remove_all_for_box(
            "box-1",
            &box_home,
            &home.path().join("boxes"),
            &bases_dir,
        );
        assert!(retained);
        assert!(s2_disk.exists(), "directly referenced snapshot retained");
        assert!(s1_disk.exists(), "ancestor snapshot must also be retained");
        let chain = crate::disk::read_backing_chain(&base_file).unwrap();
        assert!(chain.iter().all(|path| path.exists()), "clone chain intact: {chain:?}");
    }

    #[test]
    fn remove_all_retains_unregistered_ancestor_of_retained_snapshot() {
        use crate::disk::BackingFormat;

        let home = tempfile::tempdir().unwrap();
        let manager = snapshot_manager(home.path());
        let box_home = home.path().join("boxes").join("box-1");
        let current = box_home.join("disks").join(disk_filenames::CONTAINER_DISK);
        std::fs::create_dir_all(current.parent().unwrap()).unwrap();
        Qcow2Helper::create_disk(&current, true).unwrap();

        // Interrupted snapshot create leaves S2 unregistered; current -> S2.
        let s2_disk = box_home
            .join("snapshots")
            .join("S2")
            .join(disk_filenames::CONTAINER_DISK);
        std::fs::create_dir_all(s2_disk.parent().unwrap()).unwrap();
        crate::disk::fork_qcow2(&current, &s2_disk).unwrap().leak();

        // Retrying under S3 succeeds; current -> S3 -> S2.
        let s3_disk = box_home
            .join("snapshots")
            .join("S3")
            .join(disk_filenames::CONTAINER_DISK);
        std::fs::create_dir_all(s3_disk.parent().unwrap()).unwrap();
        crate::disk::fork_qcow2(&current, &s3_disk).unwrap().leak();
        manager
            .store()
            .save(&SnapshotInfo {
                id: "snap-s3".into(),
                box_id: "box-1".into(),
                name: "S3".into(),
                created_at: 1,
                disk_info: crate::disk::DiskInfo {
                    base_path: s3_disk.to_string_lossy().into_owned(),
                    container_disk_bytes: 1024 * 1024,
                    size_bytes: 0,
                },
            })
            .unwrap();

        // Clone base references S3, so retained S3 must keep its unregistered
        // ancestor S2 alive too.
        let bases_dir = home.path().join("bases");
        std::fs::create_dir_all(&bases_dir).unwrap();
        let base_file = bases_dir.join("clone0001.qcow2");
        Qcow2Helper::create_cow_child_disk(&s3_disk, BackingFormat::Qcow2, &base_file, 1024 * 1024)
            .unwrap()
            .leak();
        manager
            .disk_backing()
            .sync_from_disk(
                crate::db::BackingOwnerKind::Base,
                "clone0001",
                &base_file,
            )
            .unwrap();

        let retained = manager.remove_all_for_box(
            "box-1",
            &box_home,
            &home.path().join("boxes"),
            &bases_dir,
        );
        assert!(retained);
        assert!(s3_disk.exists(), "registered S3 retained");
        assert!(s2_disk.exists(), "unregistered ancestor S2 must be retained");
        let chain = crate::disk::read_backing_chain(&base_file).unwrap();
        assert!(chain.iter().all(|path| path.exists()), "chain intact: {chain:?}");
    }

    #[test]
    fn remove_all_retains_unregistered_snapshot_and_unregistered_ancestor() {
        use crate::disk::BackingFormat;

        let home = tempfile::tempdir().unwrap();
        let manager = snapshot_manager(home.path());
        let box_home = home.path().join("boxes").join("box-1");
        let current = box_home.join("disks").join(disk_filenames::CONTAINER_DISK);
        std::fs::create_dir_all(current.parent().unwrap()).unwrap();
        Qcow2Helper::create_disk(&current, true).unwrap();

        // Two interrupted snapshot creates: S1 <- S2, both unregistered.
        let s1_disk = box_home
            .join("snapshots")
            .join("S1")
            .join(disk_filenames::CONTAINER_DISK);
        std::fs::create_dir_all(s1_disk.parent().unwrap()).unwrap();
        crate::disk::fork_qcow2(&current, &s1_disk).unwrap().leak();
        let s2_disk = box_home
            .join("snapshots")
            .join("S2")
            .join(disk_filenames::CONTAINER_DISK);
        std::fs::create_dir_all(s2_disk.parent().unwrap()).unwrap();
        crate::disk::fork_qcow2(&current, &s2_disk).unwrap().leak();

        let bases_dir = home.path().join("bases");
        std::fs::create_dir_all(&bases_dir).unwrap();
        let base_file = bases_dir.join("clone0001.qcow2");
        Qcow2Helper::create_cow_child_disk(&s2_disk, BackingFormat::Qcow2, &base_file, 1024 * 1024)
            .unwrap()
            .leak();
        manager
            .disk_backing()
            .sync_from_disk(
                crate::db::BackingOwnerKind::Base,
                "clone0001",
                &base_file,
            )
            .unwrap();

        let retained = manager.remove_all_for_box(
            "box-1",
            &box_home,
            &home.path().join("boxes"),
            &bases_dir,
        );
        assert!(retained);
        assert!(s2_disk.exists(), "directly referenced unregistered S2 retained");
        assert!(s1_disk.exists(), "unregistered ancestor S1 retained too");
        let chain = crate::disk::read_backing_chain(&base_file).unwrap();
        assert!(chain.iter().all(|path| path.exists()), "chain intact: {chain:?}");
    }

    #[test]
    fn publish_copy_save_failure_keeps_pending_after_directory_persisted() {
        use crate::disk::BackingFormat;

        let home = tempfile::tempdir().unwrap();
        let manager = snapshot_manager(home.path());
        let base = home.path().join("base.qcow2");
        Qcow2Helper::create_disk(&base, true).unwrap();
        let source = home
            .path()
            .join("disks")
            .join(disk_filenames::CONTAINER_DISK);
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        Qcow2Helper::create_cow_child_disk(&base, BackingFormat::Qcow2, &source, 1024 * 1024)
            .unwrap()
            .leak();
        let base_canonical = crate::db::canonical_path_string(&base);

        // Existing record with the same name makes publish's save() fail with
        // UNIQUE; reserve_directory still succeeds because no dir exists yet.
        manager
            .store()
            .save(&SnapshotInfo {
                id: "existing".into(),
                box_id: "box-1".into(),
                name: "dup".into(),
                created_at: 1,
                disk_info: crate::disk::DiskInfo {
                    base_path: home
                        .path()
                        .join("snapshots/dup/disk.qcow2")
                        .to_string_lossy()
                        .into_owned(),
                    container_disk_bytes: 1024 * 1024,
                    size_bytes: 0,
                },
            })
            .unwrap();
        let copy = manager.prepare_copy(home.path(), "dup", "box-1").unwrap();
        let copy = SnapshotManager::copy_disk(copy).unwrap();
        let unpublished_dir = copy.directory.path().to_path_buf();
        let error = manager.publish_copy(copy).unwrap_err();
        assert!(matches!(error, BoxliteError::Database(_)), "{error:?}");
        assert!(unpublished_dir.exists(), "published directory stays on disk");
        assert!(
            manager.disk_backing().has_pending().unwrap(),
            "pending relation must not auto-abort after directory was kept"
        );
        let owners = manager
            .disk_backing()
            .owners_depending_on(&base_canonical)
            .unwrap();
        assert!(
            owners
                .iter()
                .any(|owner| owner.owner_kind == "snapshot"
                    && owner.owner_id != "existing"
                    && owner.state == "pending"),
            "unpublished snapshot relation must stay pending: {owners:?}"
        );
    }
}
