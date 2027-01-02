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

pub(crate) struct SnapshotCopy {
    source: PathBuf,
    directory: Option<tempfile::TempDir>,
    info: SnapshotInfo,
    backing_intent: Option<crate::db::BackingIntent>,
    dependencies: crate::db::BackingDependencyStore,
}

impl Drop for SnapshotCopy {
    fn drop(&mut self) {
        let Some(directory) = self.directory.take() else {
            return;
        };
        let path = directory.path().to_path_buf();
        drop(directory);
        match path.try_exists() {
            Ok(false) => {
                if let Err(error) = self.dependencies.cancel_intents_under(&path) {
                    tracing::warn!(path = %path.display(), %error, "Could not cancel snapshot copy backing intent after staging cleanup");
                }
            }
            Ok(true) => {
                tracing::warn!(path = %path.display(), "Keeping snapshot copy backing intent because staging cleanup failed")
            }
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "Keeping snapshot copy backing intent after uncertain staging cleanup")
            }
        }
    }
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
    dependencies: crate::db::BackingDependencyStore,
}

pub(crate) struct RemoveAllSnapshotsResult {
    pub(crate) retain_box_home: bool,
    pub(crate) made_progress: bool,
}

impl SnapshotManager {
    pub(crate) fn new(store: SnapshotStore) -> Self {
        let dependencies = store.backing_dependencies();
        Self {
            store,
            dependencies,
        }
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
        // Persist the snapshots/ directory entry in box_home before a fork
        // can publish a container child that depends on a snapshot file.
        File::open(box_home)?.sync_all()?;
        // Use the exact snapshot name and clean up until the directory is retained.
        let directory = tempfile::Builder::new()
            .prefix(name)
            .rand_bytes(0)
            .tempdir_in(&parent)
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::AlreadyExists => BoxliteError::AlreadyExists(format!(
                    "snapshot directory '{}' already exists",
                    parent.join(name).display()
                )),
                _ => error.into(),
            })?;
        // The snapshot directory entry must survive before an offline fork
        // can publish a source disk that backs to the snapshot file.
        File::open(&parent)?.sync_all()?;
        Ok(directory)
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
        let info = SnapshotInfo {
            id: nanoid::nanoid!(8),
            box_id: box_id.to_owned(),
            name: name.to_owned(),
            created_at: chrono::Utc::now().timestamp(),
            disk_info: crate::disk::DiskInfo {
                base_path: path.to_string_lossy().into_owned(),
                container_disk_bytes: 0,
                size_bytes: 0,
            },
        };
        let backing_intent = self.dependencies.begin_from_disk(&path, &source)?;
        Ok(SnapshotCopy {
            source,
            directory: Some(directory),
            info,
            backing_intent,
            dependencies: self.dependencies.clone(),
        })
    }

    /// Recreate metadata when a fork reached its final disk state but crashed
    /// before publishing the snapshot row.
    pub(crate) fn recover_pending_metadata(
        &self,
        box_id: &str,
        box_home: &Path,
        snapshot_dir: &Path,
    ) -> BoxliteResult<bool> {
        let Some(name) = snapshot_dir.file_name().and_then(|name| name.to_str()) else {
            return Ok(false);
        };
        let snapshot_disk = snapshot_dir.join(disk_filenames::CONTAINER_DISK);
        let container_disk = box_home.join("disks").join(disk_filenames::CONTAINER_DISK);
        if !snapshot_disk.exists() {
            if let Some(info) = self.store.find(box_id, name)? {
                if self.dependencies.has_dependents(&snapshot_disk)? {
                    return Err(BoxliteError::Storage(format!(
                        "Snapshot '{}' is missing while another disk still depends on it",
                        name
                    )));
                }
                self.store.delete(&info.id)?;
            }
            return Ok(false);
        }
        if self.store.find(box_id, name)?.is_some() {
            return Ok(true);
        }
        let container_exists = container_disk.exists();
        let backs_to_snapshot = if container_exists {
            crate::disk::read_backing_file_path(&container_disk)?
                .and_then(|backing| {
                    let backing = PathBuf::from(backing);
                    Some((
                        backing.canonicalize().ok()?,
                        snapshot_disk.canonicalize().ok()?,
                    ))
                })
                .is_some_and(|(backing, snapshot)| backing == snapshot)
        } else {
            false
        };
        // An indexed child proves this snapshot was published even if the
        // source box has since restored to a different snapshot.
        let has_dependents =
            backs_to_snapshot || self.dependencies.has_dependents(&snapshot_disk)?;
        if !has_dependents {
            return Ok(false);
        }

        self.save_recovered_metadata(box_id, name, &snapshot_disk)?;
        Ok(true)
    }

    /// Clean or recover snapshot directories left without a DB row by an
    /// interrupted online snapshot publication.
    pub(crate) fn recover_orphan_snapshot_dirs(
        &self,
        box_id: &str,
        box_home: &Path,
    ) -> BoxliteResult<()> {
        if box_home.join(".snapshot_pending").exists() {
            return Ok(());
        }
        let snapshots_dir = box_home.join("snapshots");
        let known = self.store.list(box_id)?;
        let entries = match fs::read_dir(&snapshots_dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };

        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let directory = entry.path();
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if known.iter().any(|snapshot| snapshot.name == name) {
                continue;
            }

            let snapshot_disk = directory.join(disk_filenames::CONTAINER_DISK);
            if snapshot_disk.exists() && self.dependencies.has_dependents(&snapshot_disk)? {
                self.save_recovered_metadata(box_id, &name, &snapshot_disk)?;
                continue;
            }

            match fs::remove_dir_all(&directory) {
                Ok(()) => {
                    self.dependencies.remove_children_under(&directory)?;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    self.dependencies.remove_children_under(&directory)?;
                }
                Err(error) => {
                    return Err(BoxliteError::Storage(format!(
                        "Failed to remove orphan snapshot directory {}: {}",
                        directory.display(),
                        error
                    )));
                }
            };
        }
        Ok(())
    }

    fn save_recovered_metadata(
        &self,
        box_id: &str,
        name: &str,
        snapshot_disk: &Path,
    ) -> BoxliteResult<()> {
        let metadata = std::fs::metadata(&snapshot_disk)?;
        let info = SnapshotInfo {
            id: nanoid::nanoid!(8),
            box_id: box_id.to_owned(),
            name: name.to_owned(),
            created_at: chrono::Utc::now().timestamp(),
            disk_info: crate::disk::DiskInfo {
                base_path: snapshot_disk.to_string_lossy().into_owned(),
                container_disk_bytes: crate::disk::Qcow2Helper::qcow2_virtual_size(&snapshot_disk)?,
                size_bytes: metadata.len(),
            },
        };
        self.store.save(&info)
    }

    pub(crate) fn copy_disk(mut copy: SnapshotCopy) -> BoxliteResult<SnapshotCopy> {
        let destination = copy.info.disk_info.as_path().to_path_buf();
        let file_name = destination.file_name().ok_or_else(|| {
            BoxliteError::Storage(format!(
                "Snapshot disk path has no filename: {}",
                destination.display()
            ))
        })?;
        let staging =
            destination.with_file_name(format!(".{}.copying", file_name.to_string_lossy()));

        // Keep incomplete copies out of the final `.qcow2` path. Startup can
        // cancel the final-path intent and remove this unpublished directory
        // after a crash without parsing a truncated QCOW2 header.
        let mut disk_info = crate::disk::copy_qcow2(&copy.source, &staging)?;
        File::open(&staging)?.sync_all()?;
        fs::rename(&staging, &destination)?;
        if let Some(parent) = destination.parent() {
            File::open(parent)?.sync_all()?;
        }
        disk_info.base_path = destination.to_string_lossy().into_owned();
        copy.info.disk_info = disk_info;
        Ok(copy)
    }

    pub(crate) fn publish_copy(&self, mut copy: SnapshotCopy) -> BoxliteResult<SnapshotInfo> {
        File::open(copy.info.disk_info.as_path())?.sync_all()?;
        // Persist the entry at each level up to the already-created box directory.
        for dir in copy
            .directory
            .as_ref()
            .expect("snapshot staging directory is present before publish")
            .path()
            .ancestors()
            .take(3)
        {
            File::open(dir)?.sync_all()?;
        }

        let backing_intent = copy.backing_intent;
        let info = copy.info.clone();
        if let Err(error) = self.store.save(&info) {
            if !matches!(self.get(&info.box_id, &info.name), Ok(None)) {
                let _ = copy
                    .directory
                    .take()
                    .expect("snapshot staging directory is present before publish")
                    .keep();
            } else if let Some(directory) = copy.directory.take() {
                let directory_path = directory.path().to_path_buf();
                match directory.close() {
                    Ok(()) => {
                        if let Err(intent_error) =
                            self.dependencies.cancel_intents_under(&directory_path)
                        {
                            tracing::warn!(path = %directory_path.display(), %intent_error, "Could not cancel backing intent after cleaning failed snapshot publication");
                        }
                    }
                    Err(cleanup_error) => {
                        tracing::warn!(path = %directory_path.display(), %cleanup_error, "Could not clean failed snapshot publication; preserving its backing intent");
                    }
                }
            }
            return Err(error);
        }
        let _ = copy
            .directory
            .take()
            .expect("snapshot staging directory is present before publish")
            .keep();
        if let Some(intent) = backing_intent {
            self.dependencies.commit(intent)?;
        }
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
        let forked =
            crate::disk::fork_qcow2_tracked(&self.dependencies, &container_disk, &snap_disk)?;
        let disk_info = crate::disk::DiskInfo::from(&forked);
        // forked is persistent (won't be deleted on drop)

        // Register the new snapshot.
        let snapshot_id = nanoid::nanoid!(8);
        let now = chrono::Utc::now().timestamp();
        let info = SnapshotInfo {
            id: snapshot_id,
            box_id: box_id.to_string(),
            name: name.to_string(),
            created_at: now,
            disk_info,
        };
        self.store.save(&info)?;

        Ok(info)
    }

    /// Remove a snapshot after checking the persisted backing dependency index.
    pub(crate) fn remove(&self, box_id: &str, name: &str) -> BoxliteResult<()> {
        let info = self.store.find(box_id, name)?.ok_or_else(|| {
            BoxliteError::NotFound(format!(
                "snapshot '{}' not found for box '{}'",
                name, box_id
            ))
        })?;

        let snap_disk = info.disk_info.to_path_buf();
        let snap_exists = snap_disk.try_exists().map_err(|e| {
            BoxliteError::Storage(format!(
                "Cannot remove snapshot '{}': failed to inspect snapshot disk {}: {}",
                name,
                snap_disk.display(),
                e
            ))
        })?;
        if self.dependencies.has_dependents(&snap_disk)? {
            return Err(BoxliteError::InvalidState(format!(
                "Cannot remove snapshot '{}': another disk depends on it",
                name
            )));
        }
        if !snap_exists {
            let snap_dir = snap_disk.parent().unwrap_or(Path::new(""));
            match std::fs::remove_dir_all(snap_dir) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(BoxliteError::Storage(format!(
                        "Failed to finish removing snapshot '{}' directory {}: {}",
                        name,
                        snap_dir.display(),
                        error
                    )));
                }
            }
            self.dependencies.remove_children_under(snap_dir)?;
            self.store.delete(&info.id)?;
            return Ok(());
        }

        // Remove the disk tree first, leaving the DB record available for a
        // retry if filesystem cleanup fails.
        let snap_dir = snap_disk.parent().unwrap_or(Path::new(""));
        match std::fs::remove_dir_all(snap_dir) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(BoxliteError::Storage(format!(
                    "Failed to remove snapshot '{}' directory {}: {}",
                    name,
                    snap_dir.display(),
                    error
                )));
            }
        }
        self.dependencies.remove_children_under(snap_dir)?;
        self.store.delete(&info.id)?;

        Ok(())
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
        let backing_intent = self.dependencies.begin(&container_disk, &snap_disk)?;
        if let Err(error) = crate::disk::replace_qcow2_with_cow_child(
            &snap_disk,
            &container_disk,
            info.disk_info.container_disk_bytes,
        ) {
            match error {
                crate::disk::DiskMutationError::Failed(error) => {
                    if let Err(reconcile_error) = self.dependencies.reconcile_intent(backing_intent)
                    {
                        tracing::warn!(%reconcile_error, "Keeping unresolved snapshot restore backing intent");
                    }
                    return Err(error);
                }
                crate::disk::DiskMutationError::PersistenceUncertain(error) => {
                    if let Err(invalidate_error) = self.dependencies.invalidate() {
                        return Err(BoxliteError::Storage(format!(
                            "Snapshot restore persistence is uncertain ({error}); could not invalidate backing index: {invalidate_error}"
                        )));
                    }
                    return Err(error);
                }
            }
        }
        self.dependencies.commit(backing_intent)?;

        // Delete guest-rootfs.qcow2 so next start recreates it fresh from cache.
        let guest_disk = disks_dir.join(disk_filenames::GUEST_ROOTFS_DISK);
        if guest_disk.exists() {
            if std::fs::remove_file(&guest_disk).is_ok() {
                self.dependencies.remove_child(&guest_disk)?;
            }
        }

        Ok(())
    }

    /// Remove all snapshots for a box (files + DB records).
    ///
    /// Keep the directory and its records while another disk uses any file in
    /// it. Report whether the box home must be retained and whether this call
    /// removed any snapshot files or records.
    pub(crate) fn remove_all_for_box(
        &self,
        box_id: &str,
        box_home: &Path,
        referenced: &std::collections::HashSet<PathBuf>,
    ) -> RemoveAllSnapshotsResult {
        let home = match box_home.canonicalize() {
            Ok(home) => home,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => box_home.to_owned(),
            Err(error) => {
                tracing::warn!(%box_id, %error, "Cannot inspect box directory");
                return RemoveAllSnapshotsResult {
                    retain_box_home: true,
                    made_progress: false,
                };
            }
        };
        if referenced.iter().any(|path| path.starts_with(&home)) {
            // Unreferenced snapshots can themselves hold clone bases alive.
            // Remove them individually while keeping every referenced ancestor.
            let snapshots = match self.store.list(box_id) {
                Ok(snapshots) => snapshots,
                Err(error) => {
                    tracing::warn!(%box_id, %error, "Cannot list retained snapshots");
                    return RemoveAllSnapshotsResult {
                        retain_box_home: true,
                        made_progress: false,
                    };
                }
            };
            let snapshot_dir = home.join("snapshots");
            let mut made_progress = false;
            if let Ok(entries) = std::fs::read_dir(&snapshot_dir) {
                for entry in entries.flatten() {
                    if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                        continue;
                    }
                    let dir = entry.path();
                    if referenced.iter().any(|path| path.starts_with(&dir)) {
                        continue;
                    }
                    match std::fs::remove_dir_all(&dir) {
                        Ok(()) => {
                            made_progress = true;
                            if let Err(error) = self.dependencies.remove_children_under(&dir) {
                                tracing::warn!(%box_id, %error, "Failed to clear unused snapshot backing edges");
                            }
                        }
                        Err(error) => {
                            tracing::warn!(%box_id, %error, "Failed to remove unused snapshot");
                        }
                    }
                }
            }
            for snapshot in snapshots {
                let dir = snapshot_dir.join(&snapshot.name);
                if dir.parent() == Some(snapshot_dir.as_path())
                    && dir.try_exists().is_ok_and(|exists| !exists)
                {
                    match self.store.delete(&snapshot.id) {
                        Ok(()) => made_progress = true,
                        Err(error) => {
                            tracing::warn!(%box_id, %error, "Failed to remove snapshot record");
                        }
                    }
                }
            }
            tracing::info!(%box_id, "Keeping box directory used by a backing chain");
            return RemoveAllSnapshotsResult {
                retain_box_home: true,
                made_progress,
            };
        }
        // Delete snapshot directory tree.
        let snapshots_dir = box_home.join("snapshots");
        let mut made_progress = false;
        if snapshots_dir.exists() {
            if let Err(error) = std::fs::remove_dir_all(&snapshots_dir) {
                tracing::warn!(box_id = %box_id, %error, "Failed to remove snapshots directory");
                return RemoveAllSnapshotsResult {
                    retain_box_home: true,
                    made_progress: false,
                };
            }
            made_progress = true;
            if let Err(error) = self.dependencies.remove_children_under(&snapshots_dir) {
                tracing::warn!(box_id = %box_id, %error, "Failed to clear snapshot backing edges");
                return RemoveAllSnapshotsResult {
                    retain_box_home: true,
                    made_progress,
                };
            }
        }

        // Delete all DB records for this box.
        match self.store.delete_all_for_box(box_id) {
            Ok(deleted) => made_progress |= deleted > 0,
            Err(error) => {
                tracing::warn!(
                    box_id = %box_id,
                    %error,
                    "Failed to delete snapshot DB records"
                );
                return RemoveAllSnapshotsResult {
                    retain_box_home: true,
                    made_progress,
                };
            }
        }
        RemoveAllSnapshotsResult {
            retain_box_home: false,
            made_progress,
        }
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::{BackingFormat, Qcow2Helper};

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
        let mut interrupted = SnapshotManager::copy_disk(interrupted).unwrap();
        let interrupted_path = interrupted
            .directory
            .take()
            .unwrap()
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

    #[test]
    fn failed_snapshot_publication_cancels_intent_after_staging_cleanup() {
        let home = tempfile::tempdir().unwrap();
        let db = crate::db::Database::open(&home.path().join("boxlite.db")).unwrap();
        let manager = SnapshotManager::new(SnapshotStore::new(db.clone()));
        let boxes = home.path().join("boxes");
        let box_home = boxes.join("box");
        let source = box_home.join("disks").join(disk_filenames::CONTAINER_DISK);
        let base = home.path().join("bases/base.qcow2");
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::create_dir_all(base.parent().unwrap()).unwrap();
        Qcow2Helper::create_disk(&base, true).unwrap().leak();
        Qcow2Helper::create_cow_child_disk(&base, BackingFormat::Qcow2, &source, 16 * 1024 * 1024)
            .unwrap()
            .leak();

        manager
            .dependencies
            .initialize_from_filesystem(&boxes, &home.path().join("bases"))
            .unwrap();
        let conn = db.conn();
        conn.execute_batch(
            "CREATE TRIGGER reject_snapshot_insert BEFORE INSERT ON snapshot
             BEGIN SELECT RAISE(ABORT, 'injected snapshot publication failure'); END;",
        )
        .unwrap();
        drop(conn);

        let copy = manager.prepare_copy(&box_home, "failed", "box").unwrap();
        let copy = SnapshotManager::copy_disk(copy).unwrap();
        let staged_disk = copy.info.disk_info.to_path_buf();
        let stage_dir = staged_disk.parent().unwrap().to_path_buf();
        assert!(manager.publish_copy(copy).is_err());
        assert!(!stage_dir.exists());

        manager.dependencies.remove_child(&source).unwrap();
        assert!(
            !manager.dependencies.has_dependents(&base).unwrap(),
            "failed snapshot publication left an intent protecting its backing"
        );
    }

    #[test]
    fn interrupted_online_snapshot_copy_recovers_from_unpublished_staging_file() {
        let home = tempfile::tempdir().unwrap();
        let boxes = home.path().join("boxes");
        let bases = home.path().join("bases");
        let box_home = boxes.join("box");
        let source = box_home.join("disks").join(disk_filenames::CONTAINER_DISK);
        let backing = bases.join("base.qcow2");
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::create_dir_all(&bases).unwrap();
        let base = Qcow2Helper::create_disk(&backing, true).unwrap();
        let virtual_size = base.virtual_size();
        base.leak();
        Qcow2Helper::create_cow_child_disk(&backing, BackingFormat::Qcow2, &source, virtual_size)
            .unwrap()
            .leak();

        let db = crate::db::Database::open(&home.path().join("boxlite.db")).unwrap();
        let manager = SnapshotManager::new(SnapshotStore::new(db));
        manager
            .dependencies
            .initialize_from_filesystem(&boxes, &bases)
            .unwrap();
        let mut copy = manager
            .prepare_copy(&box_home, "interrupted", "box")
            .unwrap();
        let final_disk = copy.info.disk_info.to_path_buf();
        let staging_disk = final_disk.with_file_name(".disk.qcow2.copying");
        fs::write(&staging_disk, b"QFI\xfb").unwrap();
        let snapshot_dir = copy.directory.take().unwrap().keep();
        drop(copy);

        // Startup sees no final QCOW2 child, so it can cancel the intent
        // without parsing the truncated staging file.
        manager
            .dependencies
            .initialize_from_filesystem(&boxes, &bases)
            .unwrap();
        assert_eq!(
            manager.dependencies.backing_for_child(&final_disk).unwrap(),
            None
        );
        manager
            .recover_orphan_snapshot_dirs("box", &box_home)
            .unwrap();
        assert!(!snapshot_dir.exists());
    }

    #[test]
    fn orphan_snapshot_recovery_cleans_unreferenced_dirs_and_registers_referenced_dirs() {
        let home = tempfile::tempdir().unwrap();
        let boxes = home.path().join("boxes");
        let bases = home.path().join("bases");
        let box_home = boxes.join("box");
        let snapshots = box_home.join("snapshots");
        fs::create_dir_all(&snapshots).unwrap();
        fs::create_dir_all(&bases).unwrap();

        let referenced_dir = snapshots.join("referenced");
        fs::create_dir_all(&referenced_dir).unwrap();
        let referenced_disk = referenced_dir.join(disk_filenames::CONTAINER_DISK);
        let source = Qcow2Helper::create_disk(&referenced_disk, true).unwrap();
        let virtual_size = source.virtual_size();
        source.leak();
        let clone = bases.join("external-clone.qcow2");
        Qcow2Helper::create_cow_child_disk(
            &referenced_disk,
            BackingFormat::Qcow2,
            &clone,
            virtual_size,
        )
        .unwrap()
        .leak();

        let unreferenced_dir = snapshots.join("unreferenced");
        fs::create_dir_all(&unreferenced_dir).unwrap();
        Qcow2Helper::create_disk(&unreferenced_dir.join(disk_filenames::CONTAINER_DISK), true)
            .unwrap()
            .leak();

        let manager = SnapshotManager::new(SnapshotStore::new(
            crate::db::Database::open(&home.path().join("boxlite.db")).unwrap(),
        ));
        manager
            .dependencies
            .initialize_from_filesystem(&boxes, &bases)
            .unwrap();

        manager
            .recover_orphan_snapshot_dirs("box", &box_home)
            .unwrap();

        assert!(referenced_disk.exists());
        assert!(!unreferenced_dir.exists());
        assert!(manager.get("box", "referenced").unwrap().is_some());
    }

    #[test]
    fn restore_replaces_the_current_disk_atomically_with_a_snapshot_child() {
        let home = tempfile::tempdir().unwrap();
        let boxes = home.path().join("boxes");
        let bases = home.path().join("bases");
        let box_home = boxes.join("box");
        let disks = box_home.join("disks");
        let snapshot_dir = box_home.join("snapshots/snap-1");
        std::fs::create_dir_all(&disks).unwrap();
        std::fs::create_dir_all(&snapshot_dir).unwrap();
        std::fs::create_dir_all(&bases).unwrap();

        let base = bases.join("base.qcow2");
        let base_disk = Qcow2Helper::create_disk(&base, true).unwrap();
        let virtual_size = base_disk.virtual_size();
        base_disk.leak();
        let snap_disk = snapshot_dir.join(disk_filenames::CONTAINER_DISK);
        Qcow2Helper::create_cow_child_disk(&base, BackingFormat::Qcow2, &snap_disk, virtual_size)
            .unwrap()
            .leak();
        let container_disk = disks.join(disk_filenames::CONTAINER_DISK);
        Qcow2Helper::create_disk(&container_disk, true).unwrap();

        let manager = SnapshotManager::new(SnapshotStore::new(
            crate::db::Database::open(&home.path().join("boxlite.db")).unwrap(),
        ));
        manager
            .dependencies
            .initialize_from_filesystem(&boxes, &bases)
            .unwrap();
        manager
            .store
            .save(&SnapshotInfo {
                id: "snapshot-id".into(),
                box_id: "box".into(),
                name: "snap-1".into(),
                created_at: 1,
                disk_info: crate::disk::DiskInfo {
                    base_path: snap_disk.to_string_lossy().into_owned(),
                    container_disk_bytes: virtual_size,
                    size_bytes: std::fs::metadata(&snap_disk).unwrap().len(),
                },
            })
            .unwrap();

        manager.restore_disks("box", "snap-1", &disks).unwrap();

        assert!(container_disk.is_file());
        assert_eq!(
            manager
                .dependencies
                .backing_for_child(&container_disk)
                .unwrap(),
            Some(snap_disk.canonicalize().unwrap())
        );
    }

    #[test]
    fn pending_snapshot_recovery_recreates_missing_metadata() {
        let home = tempfile::tempdir().unwrap();
        let box_home = home.path().join("box");
        let disks = box_home.join("disks");
        let snapshot_dir = box_home.join("snapshots/snap-1");
        std::fs::create_dir_all(&disks).unwrap();
        std::fs::create_dir_all(&snapshot_dir).unwrap();
        let backing = home.path().join("backing.qcow2");
        let base = Qcow2Helper::create_disk(&backing, true).unwrap();
        let virtual_size = base.virtual_size();
        base.leak();

        let snapshot_disk = snapshot_dir.join(disk_filenames::CONTAINER_DISK);
        Qcow2Helper::create_cow_child_disk(
            &backing,
            BackingFormat::Qcow2,
            &snapshot_disk,
            virtual_size,
        )
        .unwrap()
        .leak();
        let container_disk = disks.join(disk_filenames::CONTAINER_DISK);
        Qcow2Helper::create_cow_child_disk(
            &snapshot_disk,
            BackingFormat::Qcow2,
            &container_disk,
            virtual_size,
        )
        .unwrap()
        .leak();

        let manager = SnapshotManager::new(SnapshotStore::new(
            crate::db::Database::open(&home.path().join("boxlite.db")).unwrap(),
        ));
        manager
            .recover_pending_metadata("box", &box_home, &snapshot_dir)
            .unwrap();

        let recovered = manager.get("box", "snap-1").unwrap().unwrap();
        assert_eq!(recovered.disk_info.as_path(), snapshot_disk);
        assert_eq!(recovered.disk_info.container_disk_bytes, virtual_size);
    }

    #[test]
    fn pending_snapshot_recovery_recreates_metadata_after_source_restore() {
        let home = tempfile::tempdir().unwrap();
        let boxes = home.path().join("boxes");
        let bases = home.path().join("bases");
        let box_home = boxes.join("box");
        let snapshot_dir = box_home.join("snapshots/pending");
        let disks = box_home.join("disks");
        fs::create_dir_all(&snapshot_dir).unwrap();
        fs::create_dir_all(&disks).unwrap();
        fs::create_dir_all(&bases).unwrap();

        let snapshot_disk = snapshot_dir.join(disk_filenames::CONTAINER_DISK);
        let snapshot = Qcow2Helper::create_disk(&snapshot_disk, true).unwrap();
        let virtual_size = snapshot.virtual_size();
        snapshot.leak();
        let other_base = bases.join("other-base.qcow2");
        Qcow2Helper::create_disk(&other_base, true).unwrap().leak();
        let container_disk = disks.join(disk_filenames::CONTAINER_DISK);
        Qcow2Helper::create_cow_child_disk(
            &other_base,
            BackingFormat::Qcow2,
            &container_disk,
            virtual_size,
        )
        .unwrap()
        .leak();
        let external_clone = bases.join("external-clone.qcow2");
        Qcow2Helper::create_cow_child_disk(
            &snapshot_disk,
            BackingFormat::Qcow2,
            &external_clone,
            virtual_size,
        )
        .unwrap()
        .leak();

        let manager = SnapshotManager::new(SnapshotStore::new(
            crate::db::Database::open(&home.path().join("boxlite.db")).unwrap(),
        ));
        manager
            .dependencies
            .initialize_from_filesystem(&boxes, &bases)
            .unwrap();
        manager
            .recover_pending_metadata("box", &box_home, &snapshot_dir)
            .unwrap();

        assert!(manager.get("box", "pending").unwrap().is_some());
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
        let boxes_dir = home.path().join("boxes");
        fs::create_dir_all(&boxes_dir).unwrap();
        manager
            .dependencies
            .initialize_from_filesystem(&boxes_dir, &bases_dir)
            .unwrap();

        manager
            .remove("box", "snap-1")
            .expect("subdirectories in bases_dir must be skipped");
        assert!(manager.get("box", "snap-1").unwrap().is_none());
        assert!(!published.disk_info.as_path().exists());
    }

    #[test]
    fn test_remove_missing_snapshot_disk_still_blocks_indexed_dependents() {
        let home = tempfile::tempdir().unwrap();
        let boxes = home.path().join("boxes");
        let bases = home.path().join("bases");
        let box_home = boxes.join("box");
        let snapshot_dir = box_home.join("snapshots/snap-1");
        fs::create_dir_all(&snapshot_dir).unwrap();
        fs::create_dir_all(&bases).unwrap();
        let snapshot_disk = snapshot_dir.join(disk_filenames::CONTAINER_DISK);
        let snapshot = Qcow2Helper::create_disk(&snapshot_disk, true).unwrap();
        let virtual_size = snapshot.virtual_size();
        let size_bytes = snapshot.on_disk_size();
        snapshot.leak();
        let external_clone = bases.join("external-clone.qcow2");
        Qcow2Helper::create_cow_child_disk(
            &snapshot_disk,
            BackingFormat::Qcow2,
            &external_clone,
            virtual_size,
        )
        .unwrap()
        .leak();

        let manager = SnapshotManager::new(SnapshotStore::new(
            crate::db::Database::open(&home.path().join("boxlite.db")).unwrap(),
        ));
        manager
            .dependencies
            .initialize_from_filesystem(&boxes, &bases)
            .unwrap();
        let info = SnapshotInfo {
            id: "snapshot-id".to_owned(),
            box_id: "box".to_owned(),
            name: "snap-1".to_owned(),
            created_at: 1,
            disk_info: crate::disk::DiskInfo {
                base_path: snapshot_disk.to_string_lossy().into_owned(),
                container_disk_bytes: virtual_size,
                size_bytes,
            },
        };
        manager.store.save(&info).unwrap();
        fs::remove_file(&snapshot_disk).unwrap();

        assert!(manager.remove("box", "snap-1").is_err());
        assert!(manager.get("box", "snap-1").unwrap().is_some());
        assert!(manager.dependencies.has_dependents(&snapshot_disk).unwrap());
        assert!(external_clone.exists());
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
        let base = bases_dir.join("dependent.qcow2");
        let _base_disk = Qcow2Helper::create_cow_child_disk(
            published.disk_info.as_path(),
            crate::disk::BackingFormat::Qcow2,
            &base,
            10 * 1024 * 1024 * 1024,
        )
        .unwrap();
        let boxes_dir = home.path().join("boxes");
        fs::create_dir_all(&boxes_dir).unwrap();
        manager
            .dependencies
            .initialize_from_filesystem(&boxes_dir, &bases_dir)
            .unwrap();
        assert!(
            manager
                .dependencies
                .has_dependents(published.disk_info.as_path())
                .unwrap(),
            "legacy backfill must index the base's snapshot dependency"
        );
        fs::write(base, b"QFI\xfb").unwrap();

        let result = manager.remove("box", "snap-1");

        assert!(
            result.is_err(),
            "an indexed dependency must continue protecting a snapshot if its child header is later corrupted"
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
        let boxes_dir = home.path().join("boxes");
        fs::create_dir_all(&boxes_dir).unwrap();
        manager
            .dependencies
            .initialize_from_filesystem(&boxes_dir, &bases_dir)
            .unwrap();

        let result = manager.remove("box", "snap-1");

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
        let boxes_dir = home.path().join("boxes");
        fs::create_dir_all(&boxes_dir).unwrap();
        assert!(
            manager
                .dependencies
                .initialize_from_filesystem(&boxes_dir, &bases_dir)
                .is_err(),
            "legacy backfill must refuse to mark an unresolved symlink graph ready"
        );

        let result = manager.remove("box", "snap-1");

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
        let boxes_dir = home.path().join("boxes");
        fs::create_dir_all(&boxes_dir).unwrap();
        manager
            .dependencies
            .initialize_from_filesystem(&boxes_dir, &bases_dir)
            .unwrap();

        manager
            .remove("box", "snap-1")
            .expect("directory symlink named .qcow2 in bases_dir must be skipped");
        assert!(manager.get("box", "snap-1").unwrap().is_none());
        assert!(!published.disk_info.as_path().exists());
    }

    #[test]
    fn test_validate_snapshot_name_rejects_dot_and_dotdot() {
        assert!(validate_snapshot_name(".").is_err());
        assert!(validate_snapshot_name("..").is_err());
    }
}
