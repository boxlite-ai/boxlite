//! Disk image operations.
//!
//! This module provides disk image creation and management:
//! - `Disk` - RAII wrapper for disk image files
//! - `DiskFormat` - Disk format types (Ext4, Qcow2)
//! - `create_ext4_from_dir` - Create ext4 filesystem from directory
//! - `Qcow2Helper` - QCOW2 copy-on-write disk creation
//! - `fork_qcow2` - Atomic fork: durable base publish + COW child replacement

use std::path::{Path, PathBuf};

use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use serde::{Deserialize, Serialize};

/// Disk image format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum DiskFormat {
    /// Ext4 filesystem disk image.
    Ext4,
    /// QCOW2 (QEMU Copy-On-Write v2).
    Qcow2,
}

/// RAII-managed disk image.
///
/// Automatically deletes the disk file when dropped (unless persistent=true).
/// Optionally carries size metadata (virtual + on-disk) for fork operations.
pub struct Disk {
    path: PathBuf,
    #[allow(dead_code)]
    format: DiskFormat,
    /// If true, disk will NOT be deleted on drop (used for base disks)
    persistent: bool,
    /// Logical capacity in bytes (e.g., qcow2 virtual size).
    virtual_size: u64,
    /// Actual bytes on disk (sparse file size).
    on_disk_size: u64,
}

impl Disk {
    /// Create a new Disk from path and format.
    ///
    /// # Arguments
    /// * `path` - Path to the disk file
    /// * `format` - Disk image format
    /// * `persistent` - If true, disk won't be deleted on drop
    pub fn new(path: PathBuf, format: DiskFormat, persistent: bool) -> Self {
        Self {
            path,
            format,
            persistent,
            virtual_size: 0,
            on_disk_size: 0,
        }
    }

    /// Create a new Disk with size metadata.
    ///
    /// Used by fork operations that know the disk sizes at creation time.
    pub fn with_sizes(
        path: PathBuf,
        format: DiskFormat,
        persistent: bool,
        virtual_size: u64,
        on_disk_size: u64,
    ) -> Self {
        Self {
            path,
            format,
            persistent,
            virtual_size,
            on_disk_size,
        }
    }

    /// Get the disk path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Get the disk format.
    #[allow(dead_code)]
    pub fn format(&self) -> DiskFormat {
        self.format
    }

    /// Logical capacity in bytes (e.g., qcow2 virtual size).
    pub fn virtual_size(&self) -> u64 {
        self.virtual_size
    }

    /// Actual bytes on disk (sparse file size).
    pub fn on_disk_size(&self) -> u64 {
        self.on_disk_size
    }

    /// Consume and leak the disk (prevent cleanup).
    ///
    /// Use when transferring ownership elsewhere or when cleanup
    /// should be handled manually.
    pub fn leak(self) -> PathBuf {
        let path = self.path.clone();
        std::mem::forget(self);
        path
    }
}

impl Drop for Disk {
    fn drop(&mut self) {
        // Don't cleanup persistent disks (base disks)
        if self.persistent {
            tracing::debug!(
                "Skipping cleanup for persistent disk: {}",
                self.path.display()
            );
            return;
        }

        if self.path.exists() {
            if let Err(e) = std::fs::remove_file(&self.path) {
                tracing::warn!("Failed to cleanup disk {}: {}", self.path.display(), e);
            } else {
                tracing::debug!("Cleaned up disk: {}", self.path.display());
            }
        }
    }
}

pub(crate) mod base_disk;
pub mod constants;
pub(crate) mod ext4;
pub(crate) mod qcow2;

pub(crate) use base_disk::{BaseDisk, BaseDiskKind, BaseDiskManager};
pub use ext4::{create_ext4_from_dir, inject_file_into_ext4};
#[allow(unused_imports)]
pub use qcow2::{
    BackingFormat, Qcow2Helper, is_backing_dependency, read_backing_chain, read_backing_file_path,
};

// ============================================================================
// DiskInfo — serde DTO for disk path + size metadata
// ============================================================================

/// Serializable disk path + size metadata.
///
/// Field names match the existing JSON schema (`base_path`, `container_disk_bytes`,
/// `size_bytes`) so that `#[serde(flatten)]` produces backward-compatible JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskInfo {
    /// Path to the disk file on the host filesystem.
    pub base_path: String,
    /// Logical capacity in bytes (e.g., qcow2 virtual size).
    pub container_disk_bytes: u64,
    /// Actual bytes on disk.
    pub size_bytes: u64,
}

impl DiskInfo {
    /// Borrow the path as a `&Path`.
    pub fn as_path(&self) -> &Path {
        Path::new(&self.base_path)
    }

    /// Clone the path as a `PathBuf`.
    pub fn to_path_buf(&self) -> PathBuf {
        PathBuf::from(&self.base_path)
    }

    /// Check if the disk file exists on the filesystem.
    pub fn exists(&self) -> bool {
        self.as_path().exists()
    }

    /// Convert to an RAII `Disk` with the given format and persistence flag.
    pub fn to_disk(&self, format: DiskFormat, persistent: bool) -> Disk {
        Disk::with_sizes(
            self.to_path_buf(),
            format,
            persistent,
            self.container_disk_bytes,
            self.size_bytes,
        )
    }
}

impl From<&Disk> for DiskInfo {
    fn from(disk: &Disk) -> Self {
        Self {
            base_path: disk.path().to_string_lossy().to_string(),
            container_disk_bytes: disk.virtual_size(),
            size_bytes: disk.on_disk_size(),
        }
    }
}

/// Copy the writable QCOW2 layer to a destination reserved by the caller.
pub(crate) fn copy_qcow2(source: &Path, dest: &Path) -> BoxliteResult<DiskInfo> {
    fn backing(path: &Path) -> BoxliteResult<Option<PathBuf>> {
        let Some(backing) = read_backing_file_path(path)? else {
            return Ok(None);
        };
        let backing = PathBuf::from(backing);
        if !backing.is_absolute() {
            return Err(BoxliteError::Unsupported(
                "online disk copy requires an absolute QCOW2 backing path".into(),
            ));
        }
        Ok(Some(backing.canonicalize()?))
    }

    let container_disk_bytes = Qcow2Helper::qcow2_virtual_size(source)?;
    let source_backing = backing(source)?;
    let size_bytes = std::fs::copy(source, dest)?;
    if backing(dest)? != source_backing {
        return Err(BoxliteError::Storage(
            "disk copy has a different backing path".into(),
        ));
    }
    Ok(DiskInfo {
        base_path: dest.to_string_lossy().into_owned(),
        container_disk_bytes,
        size_bytes,
    })
}

/// Fork a qcow2 disk while keeping the original path available across crashes.
///
/// First publish a durable copy or hard link at `dest`, then create a COW child
/// beside `source` and atomically replace `source` with it. A crash before the
/// final rename leaves the original source disk intact.
pub(crate) enum DiskMutationError {
    /// The staged operation failed before its destination rename.
    Failed(BoxliteError),
    /// Rename succeeded, but its parent directory could not be durably synced.
    PersistenceUncertain(BoxliteError),
}

impl From<BoxliteError> for DiskMutationError {
    fn from(error: BoxliteError) -> Self {
        Self::Failed(error)
    }
}

impl From<std::io::Error> for DiskMutationError {
    fn from(error: std::io::Error) -> Self {
        Self::Failed(BoxliteError::from(error))
    }
}

pub(crate) fn fork_qcow2(source: &Path, dest: &Path) -> Result<Disk, DiskMutationError> {
    let virtual_size = Qcow2Helper::qcow2_virtual_size(source)?;
    let dest_parent = dest.parent().ok_or_else(|| {
        BoxliteError::Storage(format!("Base disk path has no parent: {}", dest.display()))
    })?;
    let source_parent = source.parent().ok_or_else(|| {
        BoxliteError::Storage(format!(
            "Source disk path has no parent: {}",
            source.display()
        ))
    })?;

    // Keep the final destination absent until its complete contents are ready,
    // so startup intent recovery never publishes an incomplete copied header.
    let base_staging = reserve_temp_path(dest_parent, ".boxlite-fork-base-")?;
    match std::fs::hard_link(source, &base_staging) {
        Ok(()) => {}
        Err(error) if error.raw_os_error() == Some(libc::EXDEV) => {
            std::fs::copy(source, &base_staging).map_err(|copy_error| {
                BoxliteError::Storage(format!(
                    "Failed to copy disk {} to {}: {}",
                    source.display(),
                    base_staging.display(),
                    copy_error
                ))
            })?;
        }
        Err(error) => {
            return Err(DiskMutationError::Failed(BoxliteError::Storage(format!(
                "Failed to stage disk {} at {}: {}",
                source.display(),
                base_staging.display(),
                error
            ))));
        }
    }
    std::fs::File::open(&base_staging)?.sync_all()?;
    std::fs::rename(&base_staging, dest).map_err(|error| {
        BoxliteError::Storage(format!(
            "Failed to publish base disk {}: {}",
            dest.display(),
            error
        ))
    })?;
    if let Err(sync_error) = std::fs::File::open(dest_parent).and_then(|dir| dir.sync_all()) {
        return Err(cleanup_unpublished_base(
            dest,
            dest_parent,
            BoxliteError::Storage(format!(
                "Failed to sync published base disk {}: {}",
                dest.display(),
                sync_error
            )),
        ));
    }

    // Build the replacement next to source so the final rename is atomic and
    // works even when the base store is on another filesystem.
    let child_staging = match reserve_temp_path(source_parent, ".boxlite-fork-child-") {
        Ok(staging) => staging,
        Err(error) => {
            return Err(cleanup_unpublished_base(dest, dest_parent, error));
        }
    };
    let staged_child = match Qcow2Helper::create_cow_child_disk(
        dest,
        BackingFormat::Qcow2,
        &child_staging,
        virtual_size,
    ) {
        Ok(disk) => disk.leak(),
        Err(error) => return Err(cleanup_unpublished_base(dest, dest_parent, error)),
    };
    if let Err(error) = sync_staged_disk(&staged_child) {
        return Err(cleanup_unpublished_base(dest, dest_parent, error));
    }
    if let Err(error) = rename_staged_disk(
        &staged_child,
        source,
        &format!(
            "Failed to atomically replace source disk {}",
            source.display()
        ),
    ) {
        return Err(cleanup_unpublished_base(dest, dest_parent, error));
    }
    if let Err(error) = std::fs::File::open(source_parent).and_then(|dir| dir.sync_all()) {
        return Err(DiskMutationError::PersistenceUncertain(
            BoxliteError::Storage(format!(
                "Source disk {} was replaced, but its parent directory could not be synced: {}",
                source.display(),
                error
            )),
        ));
    }

    let on_disk_size = std::fs::metadata(dest).map(|m| m.len()).unwrap_or(0);

    Ok(Disk::with_sizes(
        dest.to_path_buf(),
        DiskFormat::Qcow2,
        true,
        virtual_size,
        on_disk_size,
    ))
}

fn cleanup_unpublished_base(
    dest: &Path,
    dest_parent: &Path,
    operation_error: BoxliteError,
) -> DiskMutationError {
    let cleanup = match std::fs::remove_file(dest) {
        Ok(()) => std::fs::File::open(dest_parent).and_then(|dir| dir.sync_all()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::fs::File::open(dest_parent).and_then(|dir| dir.sync_all())
        }
        Err(error) => Err(error),
    };
    match cleanup {
        Ok(()) => DiskMutationError::Failed(operation_error),
        Err(cleanup_error) => {
            DiskMutationError::PersistenceUncertain(BoxliteError::Storage(format!(
                "QCOW2 fork failed ({operation_error}); cleanup of unpublished base {} could not be made durable ({cleanup_error})",
                dest.display()
            )))
        }
    }
}

/// Reserve a unique path while leaving it absent for APIs that create files.
fn reserve_temp_path(parent: &Path, prefix: &str) -> BoxliteResult<tempfile::TempPath> {
    let file = tempfile::Builder::new()
        .prefix(prefix)
        .suffix(".tmp")
        .tempfile_in(parent)
        .map_err(|error| {
            BoxliteError::Storage(format!(
                "Failed to reserve temporary disk path in {}: {}",
                parent.display(),
                error
            ))
        })?;
    let path = file.into_temp_path();
    std::fs::remove_file(&path).map_err(|error| {
        BoxliteError::Storage(format!(
            "Failed to prepare temporary disk path {}: {}",
            path.display(),
            error
        ))
    })?;
    Ok(path)
}

fn sync_staged_disk(path: &Path) -> BoxliteResult<()> {
    if let Err(error) = std::fs::File::open(path).and_then(|file| file.sync_all()) {
        remove_failed_staging_file(path);
        return Err(BoxliteError::Storage(format!(
            "Failed to sync staged disk {}: {}",
            path.display(),
            error
        )));
    }
    Ok(())
}

fn rename_staged_disk(staged: &Path, destination: &Path, operation: &str) -> BoxliteResult<()> {
    if let Err(error) = std::fs::rename(staged, destination) {
        remove_failed_staging_file(staged);
        return Err(BoxliteError::Storage(format!("{}: {}", operation, error)));
    }
    Ok(())
}

fn remove_failed_staging_file(path: &Path) {
    if let Err(error) = std::fs::remove_file(path)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(path = %path.display(), %error, "Could not remove failed staged QCOW2 file");
    }
}

/// Replace a QCOW2 child atomically with a new child of `base`.
pub(crate) fn replace_qcow2_with_cow_child(
    base: &Path,
    destination: &Path,
    virtual_size: u64,
) -> Result<(), DiskMutationError> {
    let parent = destination.parent().ok_or_else(|| {
        BoxliteError::Storage(format!(
            "Destination disk path has no parent: {}",
            destination.display()
        ))
    })?;
    let staging = reserve_temp_path(parent, ".boxlite-restore-child-")?;
    let staged_child =
        Qcow2Helper::create_cow_child_disk(base, BackingFormat::Qcow2, &staging, virtual_size)?
            .leak();
    sync_staged_disk(&staged_child)?;
    rename_staged_disk(
        &staged_child,
        destination,
        &format!(
            "Failed to atomically replace disk {}",
            destination.display()
        ),
    )?;
    if let Err(error) = std::fs::File::open(parent).and_then(|dir| dir.sync_all()) {
        return Err(DiskMutationError::PersistenceUncertain(
            BoxliteError::Storage(format!(
                "Disk {} was replaced, but its parent directory could not be synced: {}",
                destination.display(),
                error
            )),
        ));
    }
    Ok(())
}

/// Fork a disk while durably recording both resulting backing edges.
pub(crate) fn fork_qcow2_tracked(
    dependencies: &crate::db::BackingDependencyStore,
    source: &Path,
    dest: &Path,
) -> BoxliteResult<Disk> {
    let moved_edge = dependencies.begin_from_disk(dest, source)?;
    let child_edge = match dependencies.begin(source, dest) {
        Ok(intent) => intent,
        Err(error) => {
            if let Some(intent) = moved_edge
                && let Err(cancel_error) = dependencies.cancel(intent)
            {
                tracing::warn!(%cancel_error, "Could not cancel moved backing intent after fork setup failed");
            }
            return Err(error);
        }
    };
    let disk = match fork_qcow2(source, dest) {
        Ok(disk) => disk,
        Err(DiskMutationError::PersistenceUncertain(error)) => {
            if let Err(invalidate_error) = dependencies.invalidate() {
                return Err(BoxliteError::Storage(format!(
                    "QCOW2 fork persistence is uncertain ({error}); could not invalidate backing index: {invalidate_error}"
                )));
            }
            return Err(error);
        }
        Err(DiskMutationError::Failed(error)) => {
            for intent in [moved_edge, Some(child_edge)].into_iter().flatten() {
                if let Err(reconcile_error) = dependencies.reconcile_intent(intent) {
                    tracing::warn!(%reconcile_error, "Keeping unresolved backing intent after failed QCOW2 fork");
                }
            }
            return Err(error);
        }
    };
    if let Some(intent) = moved_edge {
        dependencies.commit(intent)?;
    }
    dependencies.commit(child_edge)?;
    Ok(disk)
}

/// Copy a disk while recording the source's direct backing edge on the copy.
pub(crate) fn copy_qcow2_tracked(
    dependencies: &crate::db::BackingDependencyStore,
    source: &Path,
    staging_dest: &Path,
    dest: &Path,
) -> BoxliteResult<DiskInfo> {
    let intent = dependencies.begin_from_disk(dest, source)?;
    let mut info = match copy_qcow2(source, staging_dest) {
        Ok(info) => info,
        Err(error) => {
            let _ = std::fs::remove_file(staging_dest);
            cancel_copy_intent(dependencies, intent, staging_dest);
            return Err(error);
        }
    };
    if let Err(error) = std::fs::File::open(staging_dest).and_then(|file| file.sync_all()) {
        let _ = std::fs::remove_file(staging_dest);
        cancel_copy_intent(dependencies, intent, staging_dest);
        return Err(error.into());
    }
    // `rename` replaces an existing path on macOS and Unix. Linking within
    // the same directory publishes atomically but fails if the minted ID
    // already belongs to an existing base disk.
    if let Err(error) = std::fs::hard_link(staging_dest, dest) {
        let _ = std::fs::remove_file(staging_dest);
        cancel_copy_intent(dependencies, intent, staging_dest);
        return Err(error.into());
    }
    if let Err(error) = std::fs::remove_file(staging_dest) {
        tracing::warn!(path = %staging_dest.display(), %error, "Could not remove staging link after QCOW2 copy publication");
    }
    if let Some(parent) = dest.parent()
        && let Err(error) = std::fs::File::open(parent).and_then(|directory| directory.sync_all())
    {
        remove_copied_disk_and_edge(dependencies, dest);
        return Err(error.into());
    }
    info.base_path = dest.to_string_lossy().into_owned();
    if let Some(intent) = intent
        && let Err(error) = dependencies.commit(intent)
    {
        remove_copied_disk_and_edge(dependencies, dest);
        return Err(error);
    }
    Ok(info)
}

fn cancel_copy_intent(
    dependencies: &crate::db::BackingDependencyStore,
    intent: Option<crate::db::BackingIntent>,
    staging_path: &Path,
) {
    if let Some(intent) = intent
        && let Err(error) = dependencies.cancel(intent)
    {
        tracing::warn!(path = %staging_path.display(), %error, "Could not cancel backing intent after unpublished QCOW2 copy");
    }
}

fn remove_copied_disk_and_edge(
    dependencies: &crate::db::BackingDependencyStore,
    destination: &Path,
) {
    match std::fs::remove_file(destination) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            tracing::warn!(path = %destination.display(), %error, "Keeping backing dependency after failed QCOW2 copy publication cleanup");
            return;
        }
    }
    if let Err(error) = dependencies.remove_child(destination) {
        tracing::warn!(path = %destination.display(), %error, "Could not clear backing dependency after QCOW2 copy cleanup");
    }
}

#[cfg(test)]
mod staged_disk_tests {
    use super::*;
    use crate::db::{BackingDependencyStore, Database};

    fn backed_source(directory: &tempfile::TempDir) -> (BackingDependencyStore, PathBuf, PathBuf) {
        let boxes = directory.path().join("boxes");
        let bases = directory.path().join("bases");
        let source_dir = boxes.join("box-1/disks");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::create_dir_all(&bases).unwrap();

        let backing = bases.join("backing.qcow2");
        let disk = Qcow2Helper::create_disk(&backing, true).unwrap();
        let virtual_size = disk.virtual_size();
        disk.leak();
        let source = source_dir.join(crate::disk::constants::filenames::CONTAINER_DISK);
        Qcow2Helper::create_cow_child_disk(&backing, BackingFormat::Qcow2, &source, virtual_size)
            .unwrap()
            .leak();

        let db = Database::open(&directory.path().join("boxlite.db")).unwrap();
        let dependencies = BackingDependencyStore::new(db);
        dependencies
            .initialize_from_filesystem(&boxes, &bases)
            .unwrap();
        (dependencies, source, backing)
    }

    #[test]
    fn failed_fork_cleanup_removes_unpublished_base() {
        let directory = tempfile::tempdir().unwrap();
        let base = directory.path().join("unpublished-base.qcow2");
        std::fs::write(&base, b"staged base").unwrap();

        let error = cleanup_unpublished_base(
            &base,
            directory.path(),
            BoxliteError::Storage("simulated child publication failure".into()),
        );

        assert!(matches!(error, DiskMutationError::Failed(_)));
        assert!(!base.exists());
    }

    #[test]
    fn failed_restore_rename_removes_staged_child_disk() {
        let directory = tempfile::tempdir().unwrap();
        let base_path = directory.path().join("base.qcow2");
        let base = Qcow2Helper::create_disk(&base_path, true).unwrap();
        let virtual_size = base.virtual_size();
        base.leak();

        let destination = directory.path().join("destination-dir");
        std::fs::create_dir(&destination).unwrap();

        assert!(replace_qcow2_with_cow_child(&base_path, &destination, virtual_size).is_err());
        assert!(destination.is_dir());
        assert!(std::fs::read_dir(directory.path()).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".boxlite-restore-child-")
        }));
    }

    #[test]
    fn failed_fork_setup_cancels_the_first_backing_intent() {
        let directory = tempfile::tempdir().unwrap();
        let (dependencies, source, _) = backed_source(&directory);
        let dest = directory.path().join("bases/fork.qcow2");
        let source_key = source
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .replace('\'', "''");
        let db = Database::open(&directory.path().join("boxlite.db")).unwrap();
        let conn = db.conn();
        conn.execute_batch(&format!(
            "CREATE TRIGGER reject_source_intent BEFORE INSERT ON backing_dependency
             WHEN NEW.child_path = '{source_key}'
             BEGIN SELECT RAISE(ABORT, 'injected child intent failure'); END;"
        ))
        .unwrap();
        drop(conn);

        assert!(fork_qcow2_tracked(&dependencies, &source, &dest).is_err());
        assert!(source.is_file());
        assert!(!dest.exists());
        assert_eq!(dependencies.backing_for_child(&dest).unwrap(), None);
    }

    #[test]
    fn failed_copy_commit_removes_the_copy_and_its_backing_edge() {
        let directory = tempfile::tempdir().unwrap();
        let (dependencies, source, _) = backed_source(&directory);
        let dest = directory.path().join("bases/copy.qcow2");
        let staging_dest = directory.path().join("bases/.boxlite-fork-base-copy.tmp");
        let db = Database::open(&directory.path().join("boxlite.db")).unwrap();
        let conn = db.conn();
        conn.execute_batch(
            "CREATE TRIGGER reject_dependency_commit BEFORE UPDATE OF state ON backing_dependency
             WHEN NEW.state = 'committed'
             BEGIN SELECT RAISE(ABORT, 'injected dependency commit failure'); END;",
        )
        .unwrap();
        drop(conn);

        assert!(copy_qcow2_tracked(&dependencies, &source, &staging_dest, &dest).is_err());
        assert!(!dest.exists());
        assert!(!staging_dest.exists());
        assert_eq!(dependencies.backing_for_child(&dest).unwrap(), None);
    }

    #[test]
    fn copy_publication_does_not_replace_an_existing_base_path() {
        let directory = tempfile::tempdir().unwrap();
        let (dependencies, source, backing) = backed_source(&directory);
        let dest = directory.path().join("bases/copy.qcow2");
        let staging_dest = directory.path().join("bases/.boxlite-fork-base-copy.tmp");
        let existing_contents = b"existing base must survive an ID collision";
        std::fs::write(&dest, existing_contents).unwrap();
        let existing_intent = dependencies.begin(&dest, &backing).unwrap();
        dependencies.commit(existing_intent).unwrap();

        assert!(copy_qcow2_tracked(&dependencies, &source, &staging_dest, &dest).is_err());

        assert_eq!(std::fs::read(&dest).unwrap(), existing_contents);
        assert!(!staging_dest.exists());
        let recorded_backing = dependencies
            .backing_for_child(&dest)
            .unwrap()
            .map(PathBuf::from)
            .unwrap()
            .canonicalize()
            .unwrap();
        assert_eq!(recorded_backing, backing.canonicalize().unwrap());
    }
}
