//! Clone and export operations for BoxImpl.

use std::sync::Arc;
use std::time::Instant;

use boxlite_shared::errors::{BoxliteError, BoxliteResult};

use super::archive::{ManagedCheckpointExport, PortableOutboundPolicy, checkpoint_image_pin};
use super::box_impl::BoxImpl;
use super::box_impl::outbound::CompleteOutboundControl;
use super::state::BoxState;
use crate::disk::BaseDiskKind;
use crate::disk::constants::filenames as disk_filenames;
use crate::disk::{BackingFormat, Qcow2Helper};
use crate::runtime::backend::CopyPolicy;
use crate::runtime::options::{NetworkSpec, RootfsSpec};
use crate::runtime::rt_impl::ProvisionedResources;
use crate::runtime::types::BoxStatus;

// ============================================================================
// CLONE / EXPORT OPERATIONS
// ============================================================================

impl BoxImpl {
    fn copy_source_state(
        &self,
        policy: CopyPolicy<'_>,
    ) -> BoxliteResult<(BoxState, Option<PortableOutboundPolicy>)> {
        let (state, legacy, complete) = self.runtime.box_manager.outbound_state(self.id())?;
        let protected = complete.is_some();
        if protected && matches!(policy, CopyPolicy::LegacyOnly) {
            return Err(BoxliteError::Unsupported(
                "copy does not support complete outbound policy".into(),
            ));
        }
        if legacy.is_some_and(|control| control.pending.is_some())
            || complete
                .as_ref()
                .is_some_and(|control| control.pending.is_some())
        {
            return Err(BoxliteError::InvalidState(
                "cannot copy a Box with an unresolved outbound policy change".into(),
            ));
        }
        if let CopyPolicy::Managed(capture) = policy {
            if complete.as_ref().map(|control| &control.committed) != Some(&capture.snapshot)
                || self.has_hosted_outbound_owner(false)?
                || state.status != BoxStatus::Stopped
                || crate::net::gvproxy::CloudScope::from_host()?.is_none()
            {
                return Err(BoxliteError::InvalidState(
                    "managed capture requires the finalized stopped source snapshot".into(),
                ));
            }
            self.verify_checkpoint_image(&state, capture)?;
        } else if self.has_hosted_outbound_owner(protected)?
            || (protected && crate::net::gvproxy::CloudScope::from_host()?.is_some())
        {
            return Err(BoxliteError::Unsupported(
                "hosted outbound policy copies require managed checkpoint admission".into(),
            ));
        }
        Ok((state, complete.map(|control| control.committed.into())))
    }

    fn verify_checkpoint_image(
        &self,
        state: &BoxState,
        capture: &ManagedCheckpointExport,
    ) -> BoxliteResult<()> {
        let RootfsSpec::Image(image) = &self.config.options.rootfs else {
            return Err(BoxliteError::InvalidArgument(
                "managed capture requires an OCI image".into(),
            ));
        };
        let source: oci_client::Reference = image
            .parse()
            .map_err(|_| BoxliteError::InvalidArgument("invalid source image reference".into()))?;
        let pinned = checkpoint_image_pin(&capture.pinned_image)?;
        let digest = state
            .resolved_image
            .as_ref()
            .map(|image| image.manifest_digest.as_str())
            .or_else(|| source.digest());
        if source.registry() != pinned.registry()
            || source.repository() != pinned.repository()
            || digest != pinned.digest()
        {
            return Err(BoxliteError::InvalidState(
                "checkpoint image pin differs from the source disk image".into(),
            ));
        }
        Ok(())
    }

    /// Read committed boot options, disk size, and mounts.
    async fn options_for_copy(
        &self,
        protected: bool,
    ) -> BoxliteResult<crate::runtime::options::BoxOptions> {
        let runtime = Arc::clone(&self.runtime);
        let id = self.id().clone();
        let mut options = self.config.options.clone();
        let native = self.config.engine_kind == crate::vmm::VmmKind::Native;
        tokio::task::spawn_blocking(move || {
            let (state, _, _) = runtime.box_manager.outbound_state(&id)?;
            options.disk_size_gb = state.disk_size_gb.or(options.disk_size_gb);
            if protected {
                options.network = NetworkSpec::Enabled {
                    allow_net: Vec::new(),
                };
            } else if let Some(policy) = state.outbound_policy {
                options.network = policy.try_into()?;
            }
            if native {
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

    /// Refuse a copy that cannot boot before the caller changes any disk.
    async fn check_copy_options(&self, protected: bool) -> BoxliteResult<()> {
        self.options_for_copy(protected).await.map(drop)
    }

    pub(crate) async fn clone_box(
        &self,
        options: crate::runtime::options::CloneOptions,
        name: Option<String>,
        policy: CopyPolicy<'_>,
    ) -> BoxliteResult<crate::LiteBox> {
        // Single clone delegates to batch clone with count=1.
        let names = match name {
            Some(n) => vec![n],
            None => Vec::new(),
        };
        let mut clones = self.clone_boxes(options, 1, names, policy).await?;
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
        policy: CopyPolicy<'_>,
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
        let source_admission = Arc::new(self.acquire_disk_admission().await?);
        (async {
            let (_, portable) = self.copy_source_state(policy)?;
            let snapshot = match portable {
                Some(policy) => Some(policy.prepare_local().await?),
                None => None,
            };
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
            self.check_copy_options(snapshot.is_some()).await?;

            let layer = self
                .with_operation(async {
                    // Legacy writers take only the lifecycle lock. A write may have
                    // become uncertain while the clone was waiting for that lock.
                    self.copy_source_state(policy)?;
                    let status = self.state.read().status;
                    let base_manager = &rt.base_disk_mgr;
                    match status {
                        BoxStatus::Running => {
                            let (id, file) = base_manager.reserve_clone_base()?;
                            let disk_info = self
                                .copy_with_quiesce(|| {
                                    crate::disk::copy_qcow2(&src_container, file.path())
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
            let copy_options = self.options_for_copy(snapshot.is_some()).await?;

            // Phase B: Create N container overlay headers (VM is resumed, fast).
            // Guest rootfs is NOT cloned — each clone creates its own on first start.
            let mut staging_dirs = Vec::with_capacity(count);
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
                Qcow2Helper::create_cow_child_disk(
                    &shared_container,
                    BackingFormat::Qcow2,
                    &staging_disks.join(disk_filenames::CONTAINER_DISK),
                    container_vsize,
                )?
                .leak();

                staging_dirs.push(temp);
            }

            // Phase C: Provision each clone and record base disk refs.
            // Each clone's disk is a copy of this one, so it runs the same build.
            // Read before the loop: the state lock must not be held across an await.
            let resolved_image = self.state.read().resolved_image.clone();
            let mut clones = Vec::with_capacity(count);
            for (i, staging) in staging_dirs.into_iter().enumerate() {
                // Keep the TempDir alive until provisioning moves it to the final box home.
                // On failure, it and all remaining staging dirs are cleaned up on drop.
                let outbound = snapshot.clone().map(|mut committed| {
                    committed.revision = crate::net::OutboundRevision::fresh();
                    CompleteOutboundControl {
                        committed,
                        pending: None,
                    }
                });
                let litebox = rt
                    .provision_box(
                        staging.path().to_path_buf(),
                        names.get(i).cloned(),
                        copy_options.clone(),
                        BoxStatus::Stopped,
                        resolved_image.clone(),
                        ProvisionedResources {
                            outbound,
                            clone_dependency: Some(crate::runtime::rt_impl::CloneDependency {
                                base_disk_id: layer.id.clone(),
                                source_admission: Arc::clone(&source_admission),
                            }),
                        },
                    )
                    .await?;

                clones.push(litebox);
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
        policy: CopyPolicy<'_>,
    ) -> BoxliteResult<crate::runtime::options::BoxArchive> {
        if options.include_memory {
            return self
                .with_disk_admission(self.with_operation(async {
                    if self.shutdown_token.is_cancelled() {
                        return Err(BoxliteError::Stopped(
                            "Handle invalidated after stop(). Use runtime.get() to get a new handle."
                                .into(),
                        ));
                    }
                    if self.state.read().status != BoxStatus::Running {
                        return Err(BoxliteError::InvalidState(
                            "full checkpoint export requires a running box".into(),
                        ));
                    }
                    self.copy_source_state(CopyPolicy::LegacyOnly)?;
                    let temp_dir = tempfile::tempdir_in(self.runtime.layout.temp_dir())
                        .map_err(|e| {
                            BoxliteError::Storage(format!("Failed to create temp directory: {}", e))
                        })?;
                    self.capture_memory_checkpoint(temp_dir.path()).await?;
                    // A successful capture still cannot be packaged by this placeholder.
                    Err(BoxliteError::Unsupported(
                        "full memory checkpoint archive creation is not supported".into(),
                    ))
                }))
                .await;
        }

        let t0 = Instant::now();
        let admission = Arc::new(self.acquire_disk_admission().await?);
        let box_home = self.config.box_home.clone();
        let runtime_layout = self.runtime.layout.clone();

        // Each blocking worker keeps disk admission if the caller cancels.
        let flatten_admission = Arc::clone(&admission);
        let (outbound, flatten_result) = self
            .with_operation(async {
                let (_, outbound) = self.copy_source_state(policy)?;
                let flattened = self
                    .quiesce_inner(async {
                        tokio::task::spawn_blocking(move || {
                            let _admission = flatten_admission;
                            do_export_flatten(&box_home, &runtime_layout)
                        })
                        .await
                        .map_err(|error| {
                            BoxliteError::Internal(format!("Export flatten task panicked: {error}"))
                        })?
                    })
                    .await?;
                Ok((outbound, flattened))
            })
            .await?;

        // Checksum, manifest, and archive run with the VM resumed.
        let config_name = self.config.name.clone();
        let mut config_options = self.options_for_copy(outbound.is_some()).await?;
        if let CopyPolicy::Managed(capture) = policy {
            config_options.rootfs = RootfsSpec::Image(capture.pinned_image.clone());
        }
        let box_id_str = self.id().to_string();
        let dest = dest.to_path_buf();

        let result = tokio::task::spawn_blocking(move || {
            let _admission = admission;
            do_export_finalize(
                flatten_result,
                config_name.as_deref(),
                &config_options,
                outbound,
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
    }
}

/// Intermediate result from flatten phase, passed to finalize phase.
struct FlattenResult {
    temp_dir: tempfile::TempDir,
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
        temp_dir,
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
    outbound_policy: Option<PortableOutboundPolicy>,
    box_id_str: &str,
    dest: &std::path::Path,
) -> BoxliteResult<crate::runtime::options::BoxArchive> {
    use super::archive::{
        ArchiveManifest, ArchiveManifestWithPolicy, MANIFEST_FILENAME,
        OUTBOUND_POLICY_ARCHIVE_VERSION, archive_version_for_options, build_zstd_tar_archive,
        sha256_file,
    };

    let output_path = if dest.is_dir() {
        let name = config_name.unwrap_or("box");
        dest.join(format!("{}.boxlite", name))
    } else {
        dest.to_path_buf()
    };

    let t_checksum = Instant::now();
    let container_disk_checksum = sha256_file(&flatten.flat_container)?;
    let checksum_ms = t_checksum.elapsed().as_millis() as u64;

    let image = match &config_options.rootfs {
        crate::runtime::options::RootfsSpec::Image(img) => img.clone(),
        crate::runtime::options::RootfsSpec::RootfsPath(path) => path.clone(),
        crate::runtime::options::RootfsSpec::Checkpoint(_) => {
            return Err(BoxliteError::Unsupported(
                crate::runtime::checkpoints::UNSUPPORTED_ON_LOCAL.into(),
            ));
        }
    };

    let manifest = ArchiveManifest {
        version: if outbound_policy.is_some() {
            OUTBOUND_POLICY_ARCHIVE_VERSION
        } else {
            archive_version_for_options(config_options)
        },
        box_name: config_name.map(|s| s.to_string()),
        image,
        box_options: Some(config_options.clone()),
        memory_checkpoint: None,
        guest_disk_checksum: String::new(),
        container_disk_checksum,
        exported_at: chrono::Utc::now().to_rfc3339(),
    };

    let manifest_json = serde_json::to_string_pretty(&ArchiveManifestWithPolicy {
        manifest: &manifest,
        outbound_policy: outbound_policy.as_ref(),
    })
    .map_err(|e| BoxliteError::Internal(format!("Failed to serialize manifest: {}", e)))?;
    let manifest_path = flatten.temp_dir.path().join(MANIFEST_FILENAME);
    std::fs::write(&manifest_path, manifest_json)?;

    let t_archive = Instant::now();
    build_zstd_tar_archive(&output_path, &manifest_path, &flatten.flat_container, 3)?;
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

        let copied = bx.options_for_copy(false).await.unwrap();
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
