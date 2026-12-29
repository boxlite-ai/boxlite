//! Clone and export operations for BoxImpl.

use std::sync::Arc;
use std::time::Instant;

struct CloneStagingGuard {
    entries: Vec<Option<(tempfile::TempDir, crate::db::BackingIntent)>>,
    dependencies: crate::db::BackingDependencyStore,
}

impl CloneStagingGuard {
    fn new(dependencies: crate::db::BackingDependencyStore, capacity: usize) -> Self {
        Self {
            entries: Vec::with_capacity(capacity),
            dependencies,
        }
    }

    fn push(&mut self, directory: tempfile::TempDir, intent: crate::db::BackingIntent) {
        self.entries.push(Some((directory, intent)));
    }
}

impl Drop for CloneStagingGuard {
    fn drop(&mut self) {
        for entry in &mut self.entries {
            if let Some((directory, intent)) = entry.take() {
                let path = directory.path().to_path_buf();
                drop(directory);
                match path.try_exists() {
                    Ok(false) => {
                        if let Err(error) = self.dependencies.cancel_intents_under(&path) {
                            tracing::warn!(path = %path.display(), %error, "Could not cancel backing intents after clone staging cleanup");
                        }
                        if let Err(error) = self.dependencies.reconcile_intent(intent) {
                            tracing::warn!(path = %path.display(), %error, "Could not reconcile backing intent after clone staging cleanup");
                        }
                    }
                    Ok(true) => {
                        tracing::warn!(path = %path.display(), "Keeping clone backing intents because staging cleanup failed")
                    }
                    Err(error) => {
                        tracing::warn!(path = %path.display(), %error, "Keeping clone backing intents after uncertain staging cleanup")
                    }
                }
            }
        }
    }
}

use boxlite_shared::errors::{BoxliteError, BoxliteResult};

use super::box_impl::BoxImpl;
use crate::disk::BaseDiskKind;
use crate::disk::constants::filenames as disk_filenames;
use crate::disk::{BackingFormat, Qcow2Helper};
use crate::runtime::types::BoxStatus;

// ============================================================================
// CLONE / EXPORT OPERATIONS
// ============================================================================

impl BoxImpl {
    /// The options a copy of this box boots with: the ones it was created
    /// with, the state's overrides, and its committed mount changes. The store
    /// reads SQLite and the host filesystem.
    pub(super) async fn options_for_copy(
        &self,
    ) -> BoxliteResult<crate::runtime::options::BoxOptions> {
        let runtime = Arc::clone(&self.runtime);
        let id = self.id().clone();
        let mut options = self.config.options.clone();
        let engine_kind = self.config.engine_kind;
        let caps = crate::vmm::VmHandle::engine_capabilities(engine_kind);
        tokio::task::spawn_blocking(move || {
            let state = runtime.box_manager.update_box(&id)?;
            options.disk_size_gb = state.disk_size_gb.or(options.disk_size_gb);
            state.apply_cpu_allocation(&mut options, engine_kind)?;
            state.apply_memory_override(&mut options);
            if let Some(policy) = state.outbound_policy {
                options.network = policy.try_into()?;
            }
            if caps.persisted_mounts {
                runtime
                    .box_manager
                    .store()
                    .mounts(id.as_str())?
                    .apply_to_boot(&mut options)?;
            }
            Ok(options)
        })
        .await
        .map_err(|error| BoxliteError::Internal(format!("copy options task: {error}")))?
    }

    /// Refuse offline disk mutations while a memory checkpoint restore is
    /// pending, the box is paused, or a non-`Running` box still has a live or
    /// unverified-live shim PID.
    pub(crate) fn ensure_disk_mutable(&self) -> BoxliteResult<()> {
        let state = self.state.read();
        if state.pending_memory_restore {
            return Err(BoxliteError::InvalidState(
                "cannot mutate disk while a memory checkpoint restore is pending".into(),
            ));
        }
        if state.status == BoxStatus::Paused {
            return Err(BoxliteError::InvalidState(
                "cannot mutate disk while box is paused; stop the box first".into(),
            ));
        }
        if state.status != BoxStatus::Running {
            match crate::util::PidFileReader::at(self.config.box_home.join("shim.pid"))
                .inspect_for_pid(state.pid)
            {
                crate::util::PausedShimState::Exited => {}
                crate::util::PausedShimState::Live(_) => {
                    return Err(BoxliteError::InvalidState(
                        "cannot mutate disk while shim process is alive; stop the box first".into(),
                    ));
                }
                crate::util::PausedShimState::UnverifiedLive => {
                    return Err(BoxliteError::InvalidState(
                        "cannot mutate disk while recorded shim PID is alive without verified \
                         identity; stop the box first"
                            .into(),
                    ));
                }
            }
        }
        Ok(())
    }

    /// Refuse a copy that cannot boot before the caller changes any disk.
    async fn check_copy_options(&self) -> BoxliteResult<()> {
        self.options_for_copy().await.map(drop)
    }

    pub(crate) async fn clone_box(
        &self,
        options: crate::runtime::options::CloneOptions,
        name: Option<String>,
    ) -> BoxliteResult<crate::LiteBox> {
        // Single clone delegates to batch clone with count=1.
        let names = match name {
            Some(n) => vec![n],
            None => Vec::new(),
        };
        let mut clones = self.clone_boxes(options, 1, names).await?;
        Ok(clones.remove(0))
    }

    /// Batch clone: create N clones sharing a single base disk layer.
    ///
    /// Copy the running box's top layer under quiesce, or fork the disk of a stopped box.
    /// Then create N thin overlays and provision each clone with its layer dependency.
    /// A copy that cannot boot is refused before any disk changes.
    pub(crate) async fn clone_boxes(
        &self,
        _options: crate::runtime::options::CloneOptions,
        count: usize,
        names: Vec<String>,
    ) -> BoxliteResult<Vec<crate::LiteBox>> {
        if count == 0 {
            return Ok(Vec::new());
        }

        if !names.is_empty() && names.len() != count {
            return Err(BoxliteError::Config(format!(
                "names length ({}) must match count ({})",
                names.len(),
                count
            )));
        }

        let t0 = Instant::now();
        let source_admission =
            Arc::new(crate::lock::OwnedLockGuard::new_async(self.disk_locker()?).await);
        self.ensure_box_exists()?;
        (async {
            let rt = Arc::clone(&self.runtime);
            let src_disks = self.config.box_home.join("disks");
            let src_container = src_disks.join(disk_filenames::CONTAINER_DISK);

            if !src_container.exists() {
                return Err(BoxliteError::Storage(format!(
                    "Container disk not found at {}",
                    src_container.display()
                )));
            }

            // A copy that cannot boot is refused here, before the fork: a
            // refused copy leaves no base layer behind.
            self.check_copy_options().await?;

            let layer = self
                .with_operation(async {
                    self.ensure_disk_mutable()?;
                    let status = self.state.read().status;
                    let base_manager = &rt.base_disk_mgr;
                    match status {
                        BoxStatus::Running => {
                            let (id, file) = base_manager.reserve_clone_base()?;
                            let dependencies = base_manager.dependencies().clone();
                            let disk_info = self
                                .copy_with_quiesce(|| {
                                    crate::disk::copy_qcow2_tracked(
                                        &dependencies,
                                        &src_container,
                                        file.path(),
                                    )
                                })
                                .await?;
                            base_manager.publish_clone_base(id, file, disk_info, self.id().as_str())
                        }
                        BoxStatus::Paused | BoxStatus::Stopping | BoxStatus::Unknown => {
                            Err(BoxliteError::InvalidState(format!(
                                "cannot clone a box in state {status}; stop the box first"
                            )))
                        }
                        _ => base_manager.create_base_disk(
                            &src_disks,
                            BaseDiskKind::CloneBase,
                            None,
                            self.id().as_str(),
                        ),
                    }
                })
                .await?;

            // base_path is a flat file (e.g., bases/{nanoid}.qcow2)
            let shared_container = layer.disk_info.to_path_buf();

            let container_vsize = layer.disk_info.container_disk_bytes;
            // Thaw commits state during a running box's capture, so a copy takes
            // the options read after it. Before any staging directory exists:
            // once one does, a caller that gives up must still get its clone, so
            // nothing may await between staging and provisioning.
            let copy_options = self.options_for_copy().await?;

            // Phase B: Create N container overlay headers (VM is resumed, fast).
            // Guest rootfs is NOT cloned — each clone creates its own on first start.
            let mut staging_dirs =
                CloneStagingGuard::new(rt.base_disk_mgr.dependencies().clone(), count);
            for _ in 0..count {
                let temp = tempfile::tempdir_in(rt.layout.boxes_dir()).map_err(|e| {
                    BoxliteError::Storage(format!("Failed to create temp box directory: {}", e))
                })?;
                let staging_disks = temp.path().join("disks");
                std::fs::create_dir_all(&staging_disks).map_err(|e| {
                    BoxliteError::Storage(format!("Failed to create staging disks dir: {}", e))
                })?;

                // Container overlay → shared base (qcow2 backing qcow2)
                // leak() prevents the Disk RAII guard from deleting the file on drop —
                // the child is the clone's persistent disk and must outlive this function.
                let child_path = staging_disks.join(disk_filenames::CONTAINER_DISK);
                let dependencies = rt.base_disk_mgr.dependencies();
                let backing_intent = dependencies.begin(&child_path, &shared_container)?;
                let child = match Qcow2Helper::create_cow_child_disk(
                    &shared_container,
                    BackingFormat::Qcow2,
                    &child_path,
                    container_vsize,
                ) {
                    Ok(child) => child,
                    Err(error) => {
                        match std::fs::remove_file(&child_path) {
                            Ok(()) => {
                                let _ = dependencies.cancel(backing_intent);
                            }
                            Err(cleanup_error)
                                if cleanup_error.kind() == std::io::ErrorKind::NotFound =>
                            {
                                let _ = dependencies.cancel(backing_intent);
                            }
                            Err(cleanup_error) => tracing::warn!(
                                path = %child_path.display(),
                                %cleanup_error,
                                "Keeping clone backing intent after failed disk cleanup"
                            ),
                        }
                        return Err(error);
                    }
                };
                child.leak();

                staging_dirs.push(temp, backing_intent);
            }

            // Phase C: Provision each clone and record base disk refs.
            // Each clone's disk is a copy of this one, so it runs the same build.
            // Read before the loop: the state lock must not be held across an await.
            let resolved_image = self.state.read().resolved_image.clone();
            let mut clones = Vec::with_capacity(count);
            for i in 0..staging_dirs.entries.len() {
                let (staging, backing_intent) = staging_dirs.entries[i]
                    .as_ref()
                    .expect("clone staging entry is present until provisioned");
                let staging_path = staging.path().to_path_buf();
                let backing_intent = *backing_intent;
                // Keep the TempDir alive until provisioning moves it to the final box home.
                // On failure, it and all remaining staging dirs are cleaned up on drop.
                let litebox = rt
                    .provision_box(
                        staging_path,
                        names.get(i).cloned(),
                        copy_options.clone(),
                        None,
                        resolved_image.clone(),
                        Some(crate::runtime::rt_impl::CloneDependency {
                            base_disk_id: layer.id.clone(),
                            source_admission: Arc::clone(&source_admission),
                            backing_intent,
                        }),
                    )
                    .await?;

                clones.push(litebox);
                // A successful provision moved the directory; discard the
                // staging guard without cancelling the now-committed edge.
                staging_dirs.entries[i].take();
            }

            tracing::info!(
                source_id = %self.id(),
                base_disk_id = %layer.id,
                count = clones.len(),
                elapsed_ms = t0.elapsed().as_millis() as u64,
                "Batch cloned boxes (shared base disk)"
            );

            Ok(clones)
        })
        .await
    }

    pub(crate) async fn export_box(
        &self,
        options: crate::runtime::options::ExportOptions,
        dest: &std::path::Path,
    ) -> BoxliteResult<crate::runtime::options::BoxArchive> {
        if options.include_memory {
            return self.export_full_checkpoint(dest).await;
        }

        let t0 = Instant::now();
        self.with_disk_admission(async {
            let box_home = self.config.box_home.clone();
            let runtime_layout = self.runtime.layout.clone();

            // Phase 1: Flatten disks inside quiesce bracket (VM paused only for this).
            // Flatten reads live qcow2 chains and must see consistent disk state.
            let flatten_result = self
                .with_quiesce_async(async {
                    let bh = box_home.clone();
                    let rl = runtime_layout.clone();
                    tokio::task::spawn_blocking(move || do_export_flatten(&bh, &rl))
                        .await
                        .map_err(|e| {
                            BoxliteError::Internal(format!("Export flatten task panicked: {}", e))
                        })?
                })
                .await?;

            // Phase 2: Checksum + manifest + archive run with VM resumed.
            // These only read static temp files, no disk consistency needed.
            let config_name = self.config.name.clone();
            let config_options = self.options_for_copy().await?;
            let box_id_str = self.id().to_string();
            let dest = dest.to_path_buf();

            let result = tokio::task::spawn_blocking(move || {
                do_export_finalize(
                    flatten_result,
                    config_name.as_deref(),
                    &config_options,
                    &box_id_str,
                    &dest,
                )
            })
            .await
            .map_err(|e| BoxliteError::Internal(format!("Export finalize task panicked: {}", e)))?;

            tracing::info!(
                box_id = %self.config.id,
                elapsed_ms = t0.elapsed().as_millis() as u64,
                ok = result.is_ok(),
                "export_box completed"
            );

            result
        })
        .await
    }

    async fn export_full_checkpoint(
        &self,
        dest: &std::path::Path,
    ) -> BoxliteResult<crate::runtime::options::BoxArchive> {
        use crate::runtime::options::NetworkMode;

        if !self.config.options.secrets.is_empty() {
            return Err(BoxliteError::Unsupported(
                "full memory checkpoint export is not supported for boxes with secrets".into(),
            ));
        }
        let t0 = Instant::now();
        let captured = self.capture_full_checkpoint_to_dir().await?;

        let config_name = self.config.name.clone();
        let mut config_options = captured.options.clone();
        // Runtime egress blocks belong in `outbound_disabled`, not `box_options.network`,
        // because removing the NIC breaks saved device state. Derive `config_options.network`
        // from the policy captured under admission (or creation network when unset).
        match &captured.outbound_policy {
            Some(policy) if policy.mode == NetworkMode::Enabled => {
                config_options.network = policy.clone().try_into()?;
            }
            Some(_) | None => {
                config_options.network = self.config.options.network.clone();
            }
        }
        let box_id_str = self.id().to_string();
        let dest = dest.to_path_buf();

        let runtime = self.runtime.clone();
        let result = tokio::task::spawn_blocking(move || {
            let _home = runtime;
            do_export_full_finalize(
                captured,
                config_name.as_deref(),
                &config_options,
                &box_id_str,
                &dest,
            )
        })
        .await
        .map_err(|e| BoxliteError::Internal(format!("Export finalize task panicked: {e}")))??;
        // Only the still-polling caller can publish, never the detached worker.
        let result = result.publish();
        tracing::info!(
            box_id = %self.config.id,
            elapsed_ms = t0.elapsed().as_millis() as u64,
            ok = result.is_ok(),
            "export_box (full checkpoint) completed"
        );
        result
    }
}

fn resolve_export_output_path(
    dest: &std::path::Path,
    config_name: Option<&str>,
) -> std::path::PathBuf {
    if dest.is_dir() {
        let name = config_name.unwrap_or("box");
        dest.join(format!("{}.boxlite", name))
    } else {
        dest.to_path_buf()
    }
}

fn image_name_for_export(
    config_options: &crate::runtime::options::BoxOptions,
) -> BoxliteResult<String> {
    match &config_options.rootfs {
        crate::runtime::options::RootfsSpec::Image(img) => Ok(img.clone()),
        crate::runtime::options::RootfsSpec::RootfsPath(path) => Ok(path.clone()),
        crate::runtime::options::RootfsSpec::Checkpoint(_) => Err(BoxliteError::Unsupported(
            crate::runtime::checkpoints::UNSUPPORTED_ON_LOCAL.into(),
        )),
    }
}

/// Intermediate result from flatten phase, passed to finalize phase.
struct FlattenResult {
    _temp_dir: tempfile::TempDir,
    flat_container: std::path::PathBuf,
    flatten_ms: u64,
}

/// Phase 1: Flatten qcow2 disk chains into standalone images.
/// Runs inside the quiesce bracket — this is the only part that needs disk consistency.
fn do_export_flatten(
    box_home: &std::path::Path,
    runtime_layout: &crate::runtime::layout::FilesystemLayout,
) -> BoxliteResult<FlattenResult> {
    use crate::disk::Qcow2Helper;
    use crate::disk::constants::filenames as disk_filenames;

    let disks_dir = box_home.join("disks");
    let container_disk = disks_dir.join(disk_filenames::CONTAINER_DISK);

    if !container_disk.exists() {
        return Err(BoxliteError::Storage(format!(
            "Container disk not found at {}",
            container_disk.display()
        )));
    }

    let temp_dir = tempfile::tempdir_in(runtime_layout.temp_dir())
        .map_err(|e| BoxliteError::Storage(format!("Failed to create temp directory: {}", e)))?;

    let t_flatten = Instant::now();
    let flat_container = temp_dir.path().join(disk_filenames::CONTAINER_DISK);
    Qcow2Helper::flatten(&container_disk, &flat_container)?;

    let flatten_ms = t_flatten.elapsed().as_millis() as u64;

    Ok(FlattenResult {
        _temp_dir: temp_dir,
        flat_container,
        flatten_ms,
    })
}

/// Phase 2: Checksum, manifest, and archive.
/// Runs after the VM resumes — only reads static temp files.
fn do_export_finalize(
    flatten: FlattenResult,
    config_name: Option<&str>,
    config_options: &crate::runtime::options::BoxOptions,
    box_id_str: &str,
    dest: &std::path::Path,
) -> BoxliteResult<crate::runtime::options::BoxArchive> {
    use super::archive::disk::{ArchiveManifest, archive_version_for_options, build_archive};
    use super::archive::sha256_file;

    let output_path = resolve_export_output_path(dest, config_name);

    let t_checksum = Instant::now();
    let container_disk_checksum = sha256_file(&flatten.flat_container)?;
    let checksum_ms = t_checksum.elapsed().as_millis() as u64;

    let image = image_name_for_export(config_options)?;

    let manifest = ArchiveManifest {
        version: archive_version_for_options(config_options),
        box_name: config_name.map(|s| s.to_string()),
        image,
        box_options: Some(config_options.clone()),
        guest_disk_checksum: String::new(),
        container_disk_checksum,
        exported_at: chrono::Utc::now().to_rfc3339(),
    };

    let t_archive = Instant::now();
    build_archive(&output_path, &manifest, &flatten.flat_container, 3)?;
    let archive_ms = t_archive.elapsed().as_millis() as u64;

    tracing::info!(
        box_id = %box_id_str,
        output = %output_path.display(),
        flatten_ms = flatten.flatten_ms,
        checksum_ms,
        archive_ms,
        "Exported box to archive"
    );

    Ok(crate::runtime::options::BoxArchive::new(output_path))
}

pub(super) struct PendingArchive {
    file: tempfile::NamedTempFile,
    path: std::path::PathBuf,
}

impl PendingArchive {
    pub(super) fn publish(self) -> BoxliteResult<crate::runtime::options::BoxArchive> {
        self.file.persist(&self.path).map_err(|e| e.error)?;
        Ok(crate::runtime::options::BoxArchive::new(self.path))
    }
}

/// Phase 2 for full checkpoint export: parallel 4-file checksums, `format: "full"` manifest, and archive.
pub(super) fn do_export_full_finalize(
    captured: super::box_impl::CapturedFullCheckpoint,
    config_name: Option<&str>,
    config_options: &crate::runtime::options::BoxOptions,
    box_id_str: &str,
    dest: &std::path::Path,
) -> BoxliteResult<PendingArchive> {
    use super::archive::{
        FullCheckpointManifest, MemoryCheckpointMetadata, build_full_archive, sha256_file,
        sparse_sha256_file,
    };

    let output_path = resolve_export_output_path(dest, config_name);

    let t_checksum = Instant::now();
    let state_size_bytes = std::fs::metadata(&captured.state_path)?.len();
    let memory_size_bytes = std::fs::metadata(&captured.memory_path)?.len();
    if state_size_bytes == 0 || state_size_bytes != captured.state_size_bytes {
        return Err(BoxliteError::Storage(
            "Captured checkpoint state size is empty or changed".into(),
        ));
    }
    if memory_size_bytes == 0 || memory_size_bytes != captured.memory_size_bytes {
        return Err(BoxliteError::Storage(
            "Captured checkpoint memory size is empty or changed".into(),
        ));
    }
    let (container_disk_checksum, state_checksum, memory_checksum, guest_rootfs_checksum) =
        std::thread::scope(|s| {
            let disk = s.spawn(|| sha256_file(&captured.disk_path));
            let state = s.spawn(|| sha256_file(&captured.state_path));
            let memory = s.spawn(|| sparse_sha256_file(&captured.memory_path));
            let rootfs = captured
                .guest_rootfs_path
                .as_deref()
                .map(sha256_file)
                .transpose();
            let (disk_join, state_join, memory_join) = (disk.join(), state.join(), memory.join());
            let disk_res = disk_join
                .map_err(|_| BoxliteError::Storage("Checksum thread panicked for disk".into()))?;
            let state_res = state_join
                .map_err(|_| BoxliteError::Storage("Checksum thread panicked for state".into()))?;
            let memory_res = memory_join
                .map_err(|_| BoxliteError::Storage("Checksum thread panicked for memory".into()))?;
            Ok::<_, BoxliteError>((disk_res?, state_res?, memory_res?, rootfs?))
        })?;
    let checksum_ms = t_checksum.elapsed().as_millis() as u64;

    let image = image_name_for_export(config_options)?;
    let (cpu_model, cpu_fingerprint) =
        match super::archive::cpu_identity::detect_host_cpu_identity() {
            Some(id) => (Some(id.model), Some(id.fingerprint)),
            None => (None, None),
        };

    let manifest = FullCheckpointManifest {
        format_version: FullCheckpointManifest::FORMAT_VERSION,
        box_name: config_name.map(|s| s.to_string()),
        image,
        box_options: config_options.clone(),
        memory_checkpoint: MemoryCheckpointMetadata {
            memory_size_bytes,
            engine: captured.engine.to_string(),
            platform: captured.platform.to_string(),
            container_id: captured.container_id,
            state_checksum,
            state_size_bytes,
            memory_checksum,
            guest_rootfs_checksum,
            outbound_disabled: captured.outbound_disabled,
            cpu_model,
            cpu_fingerprint,
        },
        container_disk_checksum,
        exported_at: chrono::Utc::now().to_rfc3339(),
    };

    let t_archive = Instant::now();
    let parent = output_path
        .parent()
        .ok_or_else(|| BoxliteError::InvalidArgument("invalid archive destination".into()))?;
    let file = tempfile::NamedTempFile::new_in(parent)?;
    build_full_archive(
        file.path(),
        &manifest,
        &captured.disk_path,
        &captured.state_path,
        &captured.memory_path,
        captured.guest_rootfs_path.as_deref(),
        3,
    )?;
    let archive_ms = t_archive.elapsed().as_millis() as u64;

    tracing::info!(
        box_id = %box_id_str,
        output = %output_path.display(),
        state_size_bytes,
        memory_size_bytes,
        checksum_ms,
        archive_ms,
        "Prepared full memory checkpoint archive"
    );
    file.as_file().sync_all()?;
    Ok(PendingArchive {
        file,
        path: output_path,
    })
}

#[cfg(all(test, feature = "native", target_os = "linux", target_arch = "x86_64"))]
mod tests {
    use std::path::PathBuf;

    use boxlite_shared::errors::BoxliteError;

    use crate::disk::Qcow2Helper;
    use crate::disk::constants::filenames as disk_filenames;
    use crate::litebox::mounts::MountOptions;
    use crate::litebox::mounts::tests::Fixture;
    use crate::litebox::state::BoxStatus;
    use crate::runtime::options::{CloneOptions, MountSpec, VolumeSpec};

    #[tokio::test]
    async fn a_copy_boots_with_the_mounts_the_box_boots_with() {
        let (orig, added) = (
            tempfile::tempdir_in("/tmp").unwrap(),
            tempfile::tempdir_in("/tmp").unwrap(),
        );
        let fx = Fixture::with_mounts(
            BoxStatus::Stopped,
            vec![MountSpec::bind_mount(
                orig.path().to_str().unwrap(),
                "/orig",
            )],
        );
        let bx = fx.handle();
        fx.runtime
            .box_manager
            .store()
            .update_mounts(fx.id.as_str(), |mounts| {
                mounts.forget("/orig");
                mounts.declare(MountOptions {
                    source: added.path().into(),
                    target: "/added".into(),
                    read_only: true,
                    managed_volume: None,
                    sub_path: None,
                });
                Ok(())
            })
            .unwrap();

        let copied = bx.options_for_copy().await.unwrap();
        assert_eq!(
            copied
                .mounts
                .iter()
                .map(|mount| mount.target.as_str())
                .collect::<Vec<_>>(),
            ["/added"]
        );
        assert_eq!(
            bx.config.options.mounts.len(),
            1,
            "the box's own configuration stays as created"
        );
    }

    #[tokio::test]
    async fn a_clone_refused_by_its_mounts_leaves_no_base_disk() {
        let cloud_root = tempfile::tempdir_in("/tmp").unwrap();
        let fx = Fixture::with_legacy_volumes(
            BoxStatus::Stopped,
            vec![VolumeSpec::cloud_bind_mount(
                cloud_root.path().to_str().unwrap(),
                "/cloud",
                "team",
                true,
            )],
        );
        let disks = fx.config.box_home.join("disks");
        let container = disks.join(disk_filenames::CONTAINER_DISK);
        Qcow2Helper::create_disk(&container, true).unwrap();
        fx.runtime
            .box_manager
            .store()
            .update_mounts(fx.id.as_str(), |mounts| {
                mounts.declare(MountOptions {
                    source: PathBuf::new(),
                    target: "/work".into(),
                    read_only: false,
                    managed_volume: Some("data".into()),
                    sub_path: Some("team/backend".into()),
                });
                Ok(())
            })
            .unwrap();

        let error = fx
            .handle()
            .clone_boxes(CloneOptions::default(), 1, Vec::new())
            .await
            .err()
            .expect("the clone is refused");
        assert!(matches!(error, BoxliteError::InvalidState(_)), "{error}");
        // The refusal came before the fork: no base layer was published for
        // the source box, and nothing references one.
        let published = std::fs::read_dir(fx.runtime.layout.bases_dir())
            .map(|entries| entries.count())
            .unwrap_or(0);
        assert_eq!(published, 0);
    }
}
