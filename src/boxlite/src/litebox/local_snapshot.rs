//! Local `BoxImpl` implementation for snapshot operations.
//!
//! Thin VM-aware wrapper that handles quiescing, locking, and state checks,
//! then delegates disk + DB operations to `SnapshotManager`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use boxlite_shared::errors::{BoxliteError, BoxliteResult};

use crate::disk::constants::filenames as disk_filenames;
use crate::litebox::box_impl::BoxImpl;
use crate::litebox::snapshot_mgr::{SnapshotInfo, SnapshotManager, validate_snapshot_name};
use crate::litebox::state::BoxStatus;
use crate::runtime::options::SnapshotOptions;

pub(crate) struct LocalSnapshotBackend {
    inner: Arc<BoxImpl>,
}

impl LocalSnapshotBackend {
    pub(crate) fn new(inner: Arc<BoxImpl>) -> Self {
        Self { inner }
    }

    async fn snapshot_create(
        &self,
        name: &str,
        _opts: SnapshotOptions,
    ) -> BoxliteResult<SnapshotInfo> {
        validate_snapshot_name(name)?;
        let t0 = Instant::now();
        self.inner
            .with_disk_admission(self.inner.with_operation(async {
                let box_id = self.inner.id().as_str();
                let snap_mgr = &self.inner.runtime.snapshot_mgr;

                // Check if snapshot name already exists for this box.
                if snap_mgr.exists(box_id, name)? {
                    return Err(BoxliteError::AlreadyExists(format!(
                        "snapshot '{}' already exists for box '{}'",
                        name, box_id
                    )));
                }

                if self
                    .inner
                    .config
                    .box_home
                    .join(".snapshot_pending")
                    .exists()
                {
                    return Err(BoxliteError::InvalidState(format!(
                        "box '{}' has a pending snapshot recovery; restart the runtime before creating another snapshot",
                        box_id
                    )));
                }

                self.inner.ensure_disk_mutable()?;
                let status = self.inner.state.read().status;
                let info = match status {
                    BoxStatus::Running
                        if crate::vmm::VmHandle::engine_capabilities(
                            self.inner.config.engine_kind,
                        )
                        .online_disk_snapshot =>
                    {
                        self.create_online(name).await?
                    }
                    BoxStatus::Running
                    | BoxStatus::Paused
                    | BoxStatus::Stopping
                    | BoxStatus::Unknown => {
                        return Err(BoxliteError::InvalidState(format!(
                            "cannot snapshot a box in state {status}; stop the box first"
                        )));
                    }
                    _ => self.create_offline(name)?,
                };

                tracing::info!(
                    box_id = %self.inner.id(),
                    snapshot = %name,
                    snapshot_id = %info.id,
                    elapsed_ms = t0.elapsed().as_millis() as u64,
                    "Created snapshot"
                );
                Ok(info)
            }))
            .await
    }

    async fn create_online(&self, name: &str) -> BoxliteResult<SnapshotInfo> {
        let manager = &self.inner.runtime.snapshot_mgr;
        let copy =
            manager.prepare_copy(&self.inner.config.box_home, name, self.inner.id().as_str())?;
        let copy = self
            .inner
            .copy_with_quiesce(|| SnapshotManager::copy_disk(copy))
            .await?;
        manager.publish_copy(copy)
    }

    fn create_offline(&self, name: &str) -> BoxliteResult<SnapshotInfo> {
        let box_id = self.inner.id().as_str();
        let snap_mgr = &self.inner.runtime.snapshot_mgr;
        let box_home = &self.inner.config.box_home;
        if crate::util::PidFileReader::at(box_home.join("shim.pid")).process_identity()
            != crate::util::ProcessIdentity::Absent
        {
            return Err(BoxliteError::InvalidState(
                "disk snapshot requires a stopped shim".into(),
            ));
        }

        let snapshot_dir = SnapshotManager::reserve_directory(box_home, name)?;
        // Write the recovery marker before moving the disk into the reserved directory.
        let disks_dir = box_home.join("disks");
        let container_disk = disks_dir.join(disk_filenames::CONTAINER_DISK);
        let source_metadata = std::fs::metadata(&container_disk).map_err(|error| {
            BoxliteError::Storage(format!(
                "Failed to inspect container disk {} before snapshot: {}",
                container_disk.display(),
                error
            ))
        })?;
        #[cfg(unix)]
        let (source_dev, source_ino) = {
            use std::os::unix::fs::MetadataExt;
            (Some(source_metadata.dev()), Some(source_metadata.ino()))
        };
        #[cfg(not(unix))]
        let (source_dev, source_ino) = {
            let _ = source_metadata;
            (None::<u64>, None::<u64>)
        };
        let pending_marker = box_home.join(".snapshot_pending");
        let marker_data = serde_json::json!({
            "snapshot_dir": snapshot_dir.path().to_string_lossy(),
            "container_disk": container_disk.to_string_lossy(),
            "source_dev": source_dev,
            "source_ino": source_ino,
        });
        let marker_write = (|| -> std::io::Result<()> {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&pending_marker)?;
            file.write_all(marker_data.to_string().as_bytes())?;
            file.sync_all()?;
            std::fs::File::open(box_home)?.sync_all()
        })();
        if let Err(error) = marker_write {
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                return Err(BoxliteError::InvalidState(format!(
                    "box '{}' has a pending snapshot recovery; restart the runtime before creating another snapshot",
                    box_id
                )));
            }
            let _ = std::fs::remove_file(&pending_marker);
            return Err(BoxliteError::Storage(format!(
                "Failed to write snapshot marker: {}",
                error
            )));
        }

        // A partially completed fork can leave the original disk in this directory.
        let snapshot_dir = snapshot_dir.keep();
        let result = snap_mgr.create(box_home, &snapshot_dir, name, box_id);
        let mut keep_marker = false;
        if result.is_err() {
            let snap_disk = snapshot_dir.join(disk_filenames::CONTAINER_DISK);
            match container_backs_to(&container_disk, &snap_disk) {
                Ok(true) => {
                    // The source now depends on this disk even though snapshot
                    // metadata publication failed. Keep both the disk and marker
                    // so startup can reconcile the durable dependency.
                    keep_marker = true;
                }
                Ok(false) => match std::fs::remove_dir_all(&snapshot_dir) {
                    Ok(()) => {
                        if let Err(error) = self
                            .inner
                            .runtime
                            .base_disk_mgr
                            .dependencies()
                            .remove_children_under(&snapshot_dir)
                        {
                            tracing::warn!(path = %snapshot_dir.display(), %error, "Could not clear failed snapshot backing edges");
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        tracing::warn!(path = %snapshot_dir.display(), %error, "Could not clean failed snapshot staging directory");
                        keep_marker = true;
                    }
                },
                Err(error) => {
                    tracing::warn!(
                        path = %snapshot_dir.display(),
                        %error,
                        "Could not inspect source backing after failed snapshot publication; preserving snapshot and marker"
                    );
                    keep_marker = true;
                }
            }
        }

        // The stopped snapshot call has returned.
        if !keep_marker {
            let _ = std::fs::remove_file(&pending_marker);
        }

        result
    }

    async fn snapshot_list(&self) -> BoxliteResult<Vec<SnapshotInfo>> {
        let box_id = self.inner.id().as_str();
        self.inner.runtime.snapshot_mgr.list(box_id)
    }

    async fn snapshot_get(&self, name: &str) -> BoxliteResult<Option<SnapshotInfo>> {
        validate_snapshot_name(name)?;
        let box_id = self.inner.id().as_str();
        self.inner.runtime.snapshot_mgr.get(box_id, name)
    }

    async fn snapshot_remove(&self, name: &str) -> BoxliteResult<()> {
        validate_snapshot_name(name)?;
        self.inner
            .with_disk_admission(async {
                let box_id = self.inner.id().as_str();
                self.inner.runtime.snapshot_mgr.remove(box_id, name)?;
                if let Err(error) = self.clear_pending_marker_for_deleted_snapshot(name) {
                    tracing::warn!(box_id = %box_id, snapshot = %name, %error, "Could not clear a stale pending snapshot marker after removal");
                }

                tracing::info!(
                    box_id = %self.inner.id(),
                    snapshot = %name,
                    "Removed snapshot"
                );

                Ok(())
            })
            .await
    }

    fn clear_pending_marker_for_deleted_snapshot(&self, name: &str) -> std::io::Result<()> {
        let box_home = &self.inner.config.box_home;
        let marker_path = box_home.join(".snapshot_pending");
        let content = match std::fs::read_to_string(&marker_path) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        let Ok(marker) = serde_json::from_str::<serde_json::Value>(&content) else {
            return Ok(());
        };
        let matches_name = marker
            .get("snapshot_dir")
            .and_then(serde_json::Value::as_str)
            .and_then(|path| Path::new(path).file_name())
            .and_then(|name| name.to_str())
            == Some(name);
        if matches_name {
            match std::fs::remove_file(&marker_path) {
                Ok(()) => std::fs::File::open(box_home)?.sync_all()?,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    async fn snapshot_restore(&self, name: &str) -> BoxliteResult<()> {
        validate_snapshot_name(name)?;

        self.inner
            .with_disk_admission(async {
                self.inner
                    .with_operation(async {
                        self.inner.ensure_disk_mutable()?;
                        // Lifecycle admission refreshes state before this check and
                        // prevents a start until disk replacement finishes.
                        {
                            let state = self.inner.state.read();
                            if state.status.is_active() {
                                return Err(BoxliteError::InvalidState(
                                    "Cannot restore snapshot while box is running. Stop the box first.".into(),
                                ));
                            }
                        }

                        let box_id = self.inner.id().as_str();
                        let disks_dir = self.inner.config.box_home.join("disks");

                        self.inner
                            .runtime
                            .snapshot_mgr
                            .restore_disks(box_id, name, &disks_dir)?;

                        tracing::info!(
                            box_id = %self.inner.id(),
                            snapshot = %name,
                            "Restored snapshot"
                        );

                        Ok(())
                    })
                    .await
            })
            .await
    }
}

#[async_trait::async_trait]
impl crate::runtime::backend::SnapshotBackend for LocalSnapshotBackend {
    async fn create(&self, options: SnapshotOptions, name: &str) -> BoxliteResult<SnapshotInfo> {
        self.snapshot_create(name, options).await
    }

    async fn list(&self) -> BoxliteResult<Vec<SnapshotInfo>> {
        self.snapshot_list().await
    }

    async fn get(&self, name: &str) -> BoxliteResult<Option<SnapshotInfo>> {
        self.snapshot_get(name).await
    }

    async fn remove(&self, name: &str) -> BoxliteResult<()> {
        self.snapshot_remove(name).await
    }

    async fn restore(&self, name: &str) -> BoxliteResult<()> {
        self.snapshot_restore(name).await
    }
}

/// Recover from a mid-snapshot crash by restoring disks if a pending marker exists.
///
/// If `.snapshot_pending` exists in `box_home`, reads the marker JSON and
/// attempts to move snapshot disks back to their original locations.
pub(crate) fn recover_pending_snapshot(box_home: &Path) {
    let mut disk_paths_may_have_changed = false;
    if let Err(error) =
        recover_pending_snapshot_inner(box_home, None, false, &mut disk_paths_may_have_changed)
    {
        tracing::error!(box_home = %box_home.display(), %error, "Pending snapshot recovery failed; leaving its marker for retry");
    }
}

#[derive(Debug)]
pub(crate) struct PendingSnapshotRecoveryError {
    pub(crate) error: BoxliteError,
    pub(crate) disk_paths_may_have_changed: bool,
}

impl std::fmt::Display for PendingSnapshotRecoveryError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.error, formatter)
    }
}

pub(crate) fn recover_pending_snapshot_with_dependencies(
    box_home: &Path,
    dependencies: &crate::db::BackingDependencyStore,
    snapshot_published: bool,
) -> Result<(), PendingSnapshotRecoveryError> {
    let mut disk_paths_may_have_changed = false;
    recover_pending_snapshot_inner(
        box_home,
        Some(dependencies),
        snapshot_published,
        &mut disk_paths_may_have_changed,
    )
    .map_err(|error| PendingSnapshotRecoveryError {
        error,
        disk_paths_may_have_changed,
    })
}

fn recover_pending_snapshot_inner(
    box_home: &Path,
    dependencies: Option<&crate::db::BackingDependencyStore>,
    snapshot_published: bool,
    disk_paths_may_have_changed: &mut bool,
) -> BoxliteResult<()> {
    let marker_path = box_home.join(".snapshot_pending");
    if !marker_path.exists() {
        return Ok(());
    }

    tracing::warn!(
        box_home = %box_home.display(),
        "Found pending snapshot marker — attempting crash recovery"
    );

    let marker_content = match std::fs::read_to_string(&marker_path) {
        Ok(c) => c,
        Err(e) => {
            return Err(BoxliteError::Storage(format!(
                "Failed to read snapshot marker {}: {}",
                marker_path.display(),
                e
            )));
        }
    };

    let marker: serde_json::Value = match serde_json::from_str(&marker_content) {
        Ok(v) => v,
        Err(e) => {
            return Err(BoxliteError::Storage(format!(
                "Invalid JSON in snapshot marker {}: {}",
                marker_path.display(),
                e
            )));
        }
    };

    // Current-style marker: snapshot_dir + container_disk.
    // Legacy-style marker: bases_dir + container_disk (pre-per-box migration).
    let snapshot_dir = marker.get("snapshot_dir").and_then(|v| v.as_str());
    let bases_dir = marker.get("bases_dir").and_then(|v| v.as_str());
    let container_disk = marker.get("container_disk").and_then(|v| v.as_str());
    if container_disk.is_none() || (snapshot_dir.is_none() && bases_dir.is_none()) {
        return Err(BoxliteError::Storage(format!(
            "Snapshot marker {} has an unsupported schema; preserving it for recovery",
            marker_path.display()
        )));
    }
    let mut moved_from = None;

    if let Some(container_path) = container_disk {
        let container_path = PathBuf::from(container_path);

        if let Some(snap_dir_str) = snapshot_dir {
            // Current-style: snapshot_dir based recovery.
            let snap_dir = PathBuf::from(snap_dir_str);
            let snap_container = snap_dir.join(disk_filenames::CONTAINER_DISK);

            if !container_path.exists() && snap_container.exists() {
                // Crash happened after rename but before COW child creation.
                // The snapshot is incomplete — move the disk back to restore the box.
                if let Some(dependencies) = dependencies
                    && dependencies.has_dependents(&snap_container)?
                {
                    tracing::warn!(
                        snap_container = %snap_container.display(),
                        "Keeping pending snapshot disk because another disk depends on it"
                    );
                    return Ok(());
                }
                *disk_paths_may_have_changed = true;
                std::fs::rename(&snap_container, &container_path).map_err(|error| {
                    BoxliteError::Storage(format!(
                        "Failed to recover container disk {} to {}: {}",
                        snap_container.display(),
                        container_path.display(),
                        error
                    ))
                })?;
                sync_rename_parents(&snap_container, &container_path)?;
                moved_from = Some(snap_container.clone());
                tracing::info!(
                    "Recovered container disk from pending snapshot: {} → {}",
                    snap_container.display(),
                    container_path.display()
                );
                // Incomplete snapshot — clean up its directory.
                if snap_dir.exists() {
                    *disk_paths_may_have_changed = true;
                }
                if snap_dir.exists()
                    && let Err(error) = std::fs::remove_dir_all(&snap_dir)
                {
                    return Err(BoxliteError::Storage(format!(
                        "Failed to remove recovered snapshot directory {}: {}",
                        snap_dir.display(),
                        error
                    )));
                }
            } else if container_path.exists() && snap_container.exists() {
                // Both exist: crash happened after COW child was created but before
                // the marker was deleted. Validate that the COW child actually backs
                // to the expected snapshot disk before declaring success.
                if pending_source_matches_container(&container_path, &marker) {
                    // The source inode is unchanged, so fork crashed after
                    // publishing the snapshot copy but before the atomic
                    // source replacement. This disk was never published as a
                    // snapshot and its name should remain reusable.
                    *disk_paths_may_have_changed = true;
                    match std::fs::remove_dir_all(&snap_dir) {
                        Ok(()) => tracing::info!(
                            snap_dir = %snap_dir.display(),
                            "Removed unpublished snapshot staging directory"
                        ),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => {
                            tracing::error!(
                                snap_dir = %snap_dir.display(),
                                %error,
                                "Could not remove unpublished snapshot staging directory; leaving recovery marker"
                            );
                            return Err(BoxliteError::Storage(format!(
                                "Could not remove unpublished snapshot staging directory {}: {}",
                                snap_dir.display(),
                                error
                            )));
                        }
                    }
                } else if container_backs_to(&container_path, &snap_container)? {
                    tracing::info!(
                        "Snapshot completed successfully before crash. Keeping snapshot dir: {}",
                        snap_dir.display()
                    );
                } else {
                    let has_dependents = dependencies
                        .map(|dependencies| dependencies.has_dependents(&snap_container))
                        .transpose()?
                        .unwrap_or(false);
                    let has_source_identity = marker
                        .get("source_dev")
                        .and_then(serde_json::Value::as_u64)
                        .is_some()
                        && marker
                            .get("source_ino")
                            .and_then(serde_json::Value::as_u64)
                            .is_some();
                    if has_dependents {
                        tracing::info!(
                            snap_dir = %snap_dir.display(),
                            "Preserving pending snapshot because another disk depends on it"
                        );
                    } else if snapshot_published {
                        tracing::info!(
                            snap_dir = %snap_dir.display(),
                            "Keeping published snapshot after the source box restored elsewhere"
                        );
                    } else if has_source_identity {
                        tracing::warn!(
                            snap_dir = %snap_dir.display(),
                            "Removing unpublished snapshot after the source box moved to another backing"
                        );
                        *disk_paths_may_have_changed = true;
                        if let Err(error) = std::fs::remove_dir_all(&snap_dir) {
                            if error.kind() != std::io::ErrorKind::NotFound {
                                return Err(BoxliteError::Storage(format!(
                                    "Failed to remove unpublished snapshot directory {}: {}",
                                    snap_dir.display(),
                                    error
                                )));
                            }
                        }
                    }
                }
            } else if container_path.exists() && !snap_container.exists() {
                let has_dependents = dependencies
                    .map(|dependencies| dependencies.has_dependents(&snap_container))
                    .transpose()?
                    .unwrap_or(false);
                if has_dependents {
                    return Err(BoxliteError::Storage(format!(
                        "Snapshot disk {} is missing while another disk still depends on it",
                        snap_container.display()
                    )));
                }
                let has_source_identity = marker
                    .get("source_dev")
                    .and_then(serde_json::Value::as_u64)
                    .is_some()
                    && marker
                        .get("source_ino")
                        .and_then(serde_json::Value::as_u64)
                        .is_some();
                if pending_source_matches_container(&container_path, &marker)
                    || !has_source_identity
                {
                    if snap_dir.exists() {
                        *disk_paths_may_have_changed = true;
                    }
                    if snap_dir.exists()
                        && let Err(error) = std::fs::remove_dir_all(&snap_dir)
                    {
                        tracing::error!(
                            snap_dir = %snap_dir.display(),
                            %error,
                            "Could not remove empty unpublished snapshot directory; leaving recovery marker"
                        );
                        return Err(BoxliteError::Storage(format!(
                            "Could not remove empty unpublished snapshot directory {}: {}",
                            snap_dir.display(),
                            error
                        )));
                    }
                } else {
                    tracing::error!(
                        snap_dir = %snap_dir.display(),
                        "Snapshot disk is missing after source replacement; preserving recovery marker"
                    );
                    return Err(BoxliteError::Storage(format!(
                        "Snapshot disk is missing after source replacement in {}",
                        snap_dir.display()
                    )));
                }
            } else if !container_path.exists() && !snap_container.exists() {
                // Neither disk exists — unrecoverable state. Clean up snapshot dir.
                if snap_dir.exists() {
                    *disk_paths_may_have_changed = true;
                    let _ = std::fs::remove_dir_all(&snap_dir);
                }
            }
            // else: container_path exists but snap_container doesn't — snapshot
            // was never created (marker written but rename never happened). Just
            // clean up marker (done below).
        } else if let Some(bases_dir_str) = bases_dir {
            // Legacy-style: find the most recently created .qcow2 file in bases/
            if !container_path.exists() {
                let bases = PathBuf::from(bases_dir_str);
                if let Ok(entries) = std::fs::read_dir(&bases) {
                    let mut newest: Option<(PathBuf, std::time::SystemTime)> = None;
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if path.extension().is_some_and(|ext| ext == "qcow2")
                            && let Ok(meta) = path.metadata()
                            && let Ok(modified) = meta.modified()
                            && newest.as_ref().is_none_or(|(_, t)| modified > *t)
                        {
                            newest = Some((path, modified));
                        }
                    }
                    if let Some((newest_file, _)) = newest {
                        if let Some(dependencies) = dependencies
                            && dependencies.has_dependents(&newest_file)?
                        {
                            tracing::warn!(
                                path = %newest_file.display(),
                                "Keeping legacy snapshot disk because another disk depends on it"
                            );
                            return Ok(());
                        }
                        *disk_paths_may_have_changed = true;
                        std::fs::rename(&newest_file, &container_path).map_err(|error| {
                            BoxliteError::Storage(format!(
                                "Failed to recover legacy container disk {} to {}: {}",
                                newest_file.display(),
                                container_path.display(),
                                error
                            ))
                        })?;
                        sync_rename_parents(&newest_file, &container_path)?;
                        moved_from = Some(newest_file.clone());
                        tracing::info!(
                            "Recovered container disk from bases: {} → {}",
                            newest_file.display(),
                            container_path.display()
                        );
                    }
                }
            }
        }
    }

    if let Some(dependencies) = dependencies {
        if let Some(previous_path) = moved_from {
            dependencies.remove_child(&previous_path)?;
        }
        if let Some(container_path) = container_disk.map(PathBuf::from)
            && container_path.exists()
        {
            dependencies.reconcile_child_from_disk(&container_path)?;
        }
        if let Some(snapshot_dir) = snapshot_dir.map(PathBuf::from)
            && !snapshot_dir.exists()
        {
            dependencies.remove_children_under(&snapshot_dir)?;
        }
    }

    let _ = std::fs::remove_file(&marker_path);
    tracing::info!(
        box_home = %box_home.display(),
        "Pending snapshot recovery complete"
    );
    Ok(())
}

fn sync_rename_parents(source: &Path, destination: &Path) -> BoxliteResult<()> {
    let source_parent = source.parent().ok_or_else(|| {
        BoxliteError::Storage(format!(
            "Rename source has no parent directory: {}",
            source.display()
        ))
    })?;
    let destination_parent = destination.parent().ok_or_else(|| {
        BoxliteError::Storage(format!(
            "Rename destination has no parent directory: {}",
            destination.display()
        ))
    })?;
    let sync_parent = |parent: &Path| {
        std::fs::File::open(parent)
            .and_then(|directory| directory.sync_all())
            .map_err(|error| {
                BoxliteError::Storage(format!(
                    "Failed to sync rename directory {}: {}",
                    parent.display(),
                    error
                ))
            })?;
        Ok::<_, BoxliteError>(())
    };
    // Persist the new directory entry before the old one. A crash between
    // these fsyncs can then leave both names, but cannot lose both names.
    sync_parent(destination_parent)?;
    if source_parent != destination_parent {
        sync_parent(source_parent)?;
    }
    Ok(())
}

fn container_backs_to(container_disk: &Path, expected_backing: &Path) -> BoxliteResult<bool> {
    let Some(backing) = crate::disk::read_backing_file_path(container_disk)? else {
        return Ok(false);
    };
    let backing = PathBuf::from(backing);
    let backing = if backing.is_absolute() {
        backing
    } else {
        container_disk
            .parent()
            .unwrap_or(Path::new("."))
            .join(backing)
    };
    let actual = backing.canonicalize().map_err(|error| {
        BoxliteError::Storage(format!(
            "Failed to resolve QCOW2 backing file {} for {}: {}",
            backing.display(),
            container_disk.display(),
            error
        ))
    })?;
    let expected = expected_backing.canonicalize().map_err(|error| {
        BoxliteError::Storage(format!(
            "Failed to resolve expected QCOW2 backing file {}: {}",
            expected_backing.display(),
            error
        ))
    })?;
    Ok(actual == expected)
}

fn pending_source_matches_container(container_disk: &Path, marker: &serde_json::Value) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let Some(expected_dev) = marker.get("source_dev").and_then(serde_json::Value::as_u64)
        else {
            return false;
        };
        let Some(expected_ino) = marker.get("source_ino").and_then(serde_json::Value::as_u64)
        else {
            return false;
        };
        return std::fs::metadata(container_disk).is_ok_and(|metadata| {
            metadata.dev() == expected_dev && metadata.ino() == expected_ino
        });
    }
    #[cfg(not(unix))]
    {
        let _ = (container_disk, marker);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    mod marker;

    // ── recover_pending_snapshot tests ────────────────────────────────

    #[test]
    fn test_recover_pending_snapshot_restores_disk() {
        let dir = tempfile::TempDir::new().unwrap();
        let box_home = dir.path();

        // Simulate current-style marker with snapshot_dir
        let snap_dir = box_home.join("snapshots").join("test-snap");
        std::fs::create_dir_all(&snap_dir).unwrap();

        let disks_dir = box_home.join("disks");
        std::fs::create_dir_all(&disks_dir).unwrap();

        let container_disk = disks_dir.join(disk_filenames::CONTAINER_DISK);
        let snap_container = snap_dir.join(disk_filenames::CONTAINER_DISK);

        // Simulate crash: disk moved to snapshot dir, no COW child created.
        std::fs::write(&snap_container, b"disk-data").unwrap();
        assert!(!container_disk.exists());

        // Write marker.
        let marker = serde_json::json!({
            "snapshot_dir": snap_dir.to_string_lossy(),
            "container_disk": container_disk.to_string_lossy(),
        });
        std::fs::write(box_home.join(".snapshot_pending"), marker.to_string()).unwrap();

        recover_pending_snapshot(box_home);

        // Disk should be restored.
        assert!(container_disk.exists());
        assert_eq!(std::fs::read(&container_disk).unwrap(), b"disk-data");
        // Marker should be gone.
        assert!(!box_home.join(".snapshot_pending").exists());
        // Snapshot dir should be cleaned up.
        assert!(!snap_dir.exists());
    }

    #[test]
    fn test_recover_pending_snapshot_noop_when_no_marker() {
        let dir = tempfile::TempDir::new().unwrap();
        // No marker file — should be a no-op.
        recover_pending_snapshot(dir.path());
        // Just verify no crash.
    }

    #[test]
    fn test_recover_pending_snapshot_preserves_corrupt_marker_and_disk() {
        let dir = tempfile::TempDir::new().unwrap();
        let box_home = dir.path();
        let snapshot_disk = box_home.join("snapshots/pending/disk.qcow2");
        std::fs::create_dir_all(snapshot_disk.parent().unwrap()).unwrap();
        std::fs::write(&snapshot_disk, b"the only durable source disk").unwrap();

        // Write invalid JSON marker.
        let marker = box_home.join(".snapshot_pending");
        std::fs::write(&marker, "not-json{{{").unwrap();

        recover_pending_snapshot(box_home);

        assert!(marker.exists());
        assert_eq!(
            std::fs::read(snapshot_disk).unwrap(),
            b"the only durable source disk"
        );
    }

    #[test]
    fn corrupt_pending_marker_does_not_invalidate_backing_index() {
        let dir = tempfile::TempDir::new().unwrap();
        let boxes = dir.path().join("boxes");
        let bases = dir.path().join("bases");
        let box_home = boxes.join("box");
        std::fs::create_dir_all(&box_home).unwrap();
        std::fs::create_dir_all(&bases).unwrap();
        let base = bases.join("base.qcow2");
        crate::disk::Qcow2Helper::create_disk(&base, true)
            .unwrap()
            .leak();

        let dependencies = crate::db::BackingDependencyStore::new(
            crate::db::Database::open(&dir.path().join("boxlite.db")).unwrap(),
        );
        dependencies
            .initialize_from_filesystem(&boxes, &bases)
            .unwrap();
        let marker = box_home.join(".snapshot_pending");
        std::fs::write(&marker, "not-json{{{").unwrap();

        let error = recover_pending_snapshot_with_dependencies(&box_home, &dependencies, false)
            .unwrap_err();
        assert!(!error.disk_paths_may_have_changed);
        assert!(!dependencies.has_dependents(&base).unwrap());
        assert!(marker.exists());
    }

    #[test]
    fn test_recover_pending_snapshot_preserves_marker_with_missing_fields() {
        let dir = tempfile::TempDir::new().unwrap();
        let box_home = dir.path();
        let snapshot_disk = box_home.join("snapshots/pending/disk.qcow2");
        std::fs::create_dir_all(snapshot_disk.parent().unwrap()).unwrap();
        std::fs::write(&snapshot_disk, b"the only durable source disk").unwrap();
        let marker = box_home.join(".snapshot_pending");
        std::fs::write(
            &marker,
            serde_json::json!({"snapshot_dir": "snapshots/pending"}).to_string(),
        )
        .unwrap();

        recover_pending_snapshot(box_home);

        assert!(marker.exists());
        assert_eq!(
            std::fs::read(snapshot_disk).unwrap(),
            b"the only durable source disk"
        );
    }

    #[test]
    fn test_recover_pending_snapshot_cleans_unpublished_copy_after_source_restore() {
        let dir = tempfile::TempDir::new().unwrap();
        let boxes = dir.path().join("boxes");
        let bases = dir.path().join("bases");
        let box_home = boxes.join("box");
        let snapshot_dir = box_home.join("snapshots/pending");
        let disks_dir = box_home.join("disks");
        std::fs::create_dir_all(&snapshot_dir).unwrap();
        std::fs::create_dir_all(&disks_dir).unwrap();
        std::fs::create_dir_all(&bases).unwrap();

        let virtual_size = 10 * 1024 * 1024 * 1024;
        let other_base = bases.join("other.qcow2");
        crate::disk::Qcow2Helper::create_disk(&other_base, true)
            .unwrap()
            .leak();
        let container_disk = disks_dir.join(disk_filenames::CONTAINER_DISK);
        crate::disk::Qcow2Helper::create_cow_child_disk(
            &other_base,
            crate::disk::BackingFormat::Qcow2,
            &container_disk,
            virtual_size,
        )
        .unwrap()
        .leak();
        let snapshot_disk = snapshot_dir.join(disk_filenames::CONTAINER_DISK);
        crate::disk::Qcow2Helper::create_disk(&snapshot_disk, true)
            .unwrap()
            .leak();
        let marker = box_home.join(".snapshot_pending");
        std::fs::write(
            &marker,
            serde_json::json!({
                "snapshot_dir": snapshot_dir,
                "container_disk": container_disk,
                "source_dev": 0,
                "source_ino": 0,
            })
            .to_string(),
        )
        .unwrap();

        let dependencies = crate::db::BackingDependencyStore::new(
            crate::db::Database::open(&dir.path().join("boxlite.db")).unwrap(),
        );
        dependencies
            .initialize_from_filesystem(&boxes, &bases)
            .unwrap();

        recover_pending_snapshot_with_dependencies(&box_home, &dependencies, false).unwrap();

        assert!(container_disk.exists());
        assert!(!snapshot_dir.exists());
        assert!(!marker.exists());
        assert!(dependencies.has_dependents(&other_base).unwrap());
    }

    #[test]
    fn test_recover_pending_snapshot_preserves_legacy_marker_when_missing_disk_has_dependents() {
        let dir = tempfile::TempDir::new().unwrap();
        let boxes = dir.path().join("boxes");
        let bases = dir.path().join("bases");
        let box_home = boxes.join("box");
        let snapshot_dir = box_home.join("snapshots/pending");
        let disks_dir = box_home.join("disks");
        std::fs::create_dir_all(&snapshot_dir).unwrap();
        std::fs::create_dir_all(&disks_dir).unwrap();
        std::fs::create_dir_all(&bases).unwrap();

        let snap_disk = snapshot_dir.join(disk_filenames::CONTAINER_DISK);
        let snapshot = crate::disk::Qcow2Helper::create_disk(&snap_disk, true).unwrap();
        let virtual_size = snapshot.virtual_size();
        snapshot.leak();
        let container_disk = disks_dir.join(disk_filenames::CONTAINER_DISK);
        crate::disk::Qcow2Helper::create_disk(&container_disk, true)
            .unwrap()
            .leak();
        let external_clone = bases.join("external-clone.qcow2");
        crate::disk::Qcow2Helper::create_cow_child_disk(
            &snap_disk,
            crate::disk::BackingFormat::Qcow2,
            &external_clone,
            virtual_size,
        )
        .unwrap()
        .leak();
        let marker = box_home.join(".snapshot_pending");
        std::fs::write(
            &marker,
            serde_json::json!({
                "snapshot_dir": snapshot_dir,
                "container_disk": container_disk,
            })
            .to_string(),
        )
        .unwrap();

        let dependencies = crate::db::BackingDependencyStore::new(
            crate::db::Database::open(&dir.path().join("boxlite.db")).unwrap(),
        );
        dependencies
            .initialize_from_filesystem(&boxes, &bases)
            .unwrap();
        std::fs::remove_file(&snap_disk).unwrap();

        assert!(
            recover_pending_snapshot_with_dependencies(&box_home, &dependencies, false).is_err()
        );
        assert!(marker.exists());
        assert!(external_clone.exists());
        assert!(dependencies.has_dependents(&snap_disk).unwrap());
    }

    #[test]
    fn test_recover_pending_snapshot_preserves_completed_snapshot() {
        let dir = tempfile::TempDir::new().unwrap();
        let box_home = dir.path();

        // Simulate successful snapshot: both container disk AND snapshot disk exist.
        // This means the crash happened after COW child creation but before
        // the marker was deleted. The snapshot is valid.
        let snap_dir = box_home.join("snapshots").join("completed-snap");
        std::fs::create_dir_all(&snap_dir).unwrap();

        let disks_dir = box_home.join("disks");
        std::fs::create_dir_all(&disks_dir).unwrap();

        let container_disk = disks_dir.join(disk_filenames::CONTAINER_DISK);
        let snap_container = snap_dir.join(disk_filenames::CONTAINER_DISK);

        // The source is a valid COW child of the snapshot disk.
        crate::disk::Qcow2Helper::create_disk(&snap_container, true)
            .unwrap()
            .leak();
        crate::disk::Qcow2Helper::create_cow_child_disk(
            &snap_container,
            crate::disk::BackingFormat::Qcow2,
            &container_disk,
            16 * 1024 * 1024,
        )
        .unwrap()
        .leak();

        let marker = serde_json::json!({
            "snapshot_dir": snap_dir.to_string_lossy(),
            "container_disk": container_disk.to_string_lossy(),
        });
        std::fs::write(box_home.join(".snapshot_pending"), marker.to_string()).unwrap();

        recover_pending_snapshot(box_home);

        // Both disks should still exist.
        assert!(container_disk.exists(), "COW child should be preserved");
        assert!(snap_container.exists(), "Snapshot disk should be preserved");
        // Snapshot directory should NOT be deleted (BUG 3 fix).
        assert!(snap_dir.exists(), "Snapshot dir should be preserved");
        // Marker should be gone.
        assert!(!box_home.join(".snapshot_pending").exists());
    }

    #[cfg(unix)]
    #[test]
    fn test_recover_pending_snapshot_removes_unpublished_fork_copy() {
        use std::os::unix::fs::MetadataExt;

        let dir = tempfile::TempDir::new().unwrap();
        let box_home = dir.path();
        let snap_dir = box_home.join("snapshots").join("retryable-snap");
        let disks_dir = box_home.join("disks");
        std::fs::create_dir_all(&snap_dir).unwrap();
        std::fs::create_dir_all(&disks_dir).unwrap();

        let container_disk = disks_dir.join(disk_filenames::CONTAINER_DISK);
        let snap_container = snap_dir.join(disk_filenames::CONTAINER_DISK);
        std::fs::write(&container_disk, b"original-disk").unwrap();
        std::fs::hard_link(&container_disk, &snap_container).unwrap();
        let source_metadata = std::fs::metadata(&container_disk).unwrap();
        let marker = serde_json::json!({
            "snapshot_dir": snap_dir.to_string_lossy(),
            "container_disk": container_disk.to_string_lossy(),
            "source_dev": source_metadata.dev(),
            "source_ino": source_metadata.ino(),
        });
        std::fs::write(box_home.join(".snapshot_pending"), marker.to_string()).unwrap();

        recover_pending_snapshot(box_home);

        assert_eq!(std::fs::read(&container_disk).unwrap(), b"original-disk");
        assert!(
            !snap_dir.exists(),
            "unpublished snapshot staging dir is removed"
        );
        assert!(!box_home.join(".snapshot_pending").exists());
    }

    #[test]
    fn test_recover_pending_snapshot_keeps_disk_and_marker_when_restore_rename_fails() {
        let dir = tempfile::TempDir::new().unwrap();
        let boxes = dir.path().join("boxes");
        let bases = dir.path().join("bases");
        let box_home = boxes.join("box");
        let snap_dir = box_home.join("snapshots/pending");
        std::fs::create_dir_all(&snap_dir).unwrap();
        std::fs::create_dir_all(&bases).unwrap();
        let snap_disk = snap_dir.join(disk_filenames::CONTAINER_DISK);
        let base = crate::disk::Qcow2Helper::create_disk(&bases.join("base.qcow2"), true).unwrap();
        let virtual_size = base.virtual_size();
        base.leak();
        crate::disk::Qcow2Helper::create_cow_child_disk(
            &bases.join("base.qcow2"),
            crate::disk::BackingFormat::Qcow2,
            &snap_disk,
            virtual_size,
        )
        .unwrap()
        .leak();
        let container_disk = box_home
            .join("missing-disks-dir")
            .join(disk_filenames::CONTAINER_DISK);
        let marker = box_home.join(".snapshot_pending");
        std::fs::write(
            &marker,
            serde_json::json!({
                "snapshot_dir": snap_dir,
                "container_disk": container_disk,
            })
            .to_string(),
        )
        .unwrap();

        let dependencies = crate::db::BackingDependencyStore::new(
            crate::db::Database::open(&dir.path().join("boxlite.db")).unwrap(),
        );
        dependencies
            .initialize_from_filesystem(&boxes, &bases)
            .unwrap();

        assert!(
            recover_pending_snapshot_with_dependencies(&box_home, &dependencies, false).is_err()
        );
        assert!(marker.exists());
        assert!(snap_disk.exists());
        assert!(!container_disk.exists());
    }
}
