//! Rootfs preparation seam for box initialization.
//!
//! [`RootfsBinder`] isolates how container rootfs disks and OCI image metadata
//! are prepared before VM spawn. [`FixedImageRootfsBinder`] implements the
//! current fixed-image strategy: it pulls or loads the OCI image, creates or
//! reuses `boxes/{box_id}/disks/disk.qcow2`, and returns the unmodified base
//! [`ContainerImageConfig`] alongside any [`ResolvedImage`] provenance.

use crate::disk::{BackingFormat, Disk, DiskFormat, Qcow2Helper};
use crate::images::{ContainerImageConfig, ImageDiskManager, ImageManager, ResolvedImage};
use crate::litebox::init::types::{ContainerRootfsPrepResult, USE_DISK_ROOTFS, USE_OVERLAYFS};
use crate::runtime::layout::BoxFilesystemLayout;
use crate::runtime::options::RootfsSpec;
use crate::runtime::rt_impl::SharedRuntimeImpl;
use async_trait::async_trait;
use boxlite_shared::errors::{BoxliteError, BoxliteResult};

/// Container rootfs output prepared before VM spawn.
pub(crate) struct PreparedRootfs {
    pub(crate) disk: Option<Disk>,
    /// Unmodified OCI image configuration (before `BoxOptions` overrides).
    pub(crate) base_image_config: Option<ContainerImageConfig>,
    pub(crate) resolved_image: Option<ResolvedImage>,
}

/// Inputs to [`RootfsBinder::prepare_vm_rootfs`].
pub(crate) struct VmRootfsRequest<'a> {
    pub(crate) rootfs_spec: &'a RootfsSpec,
    pub(crate) runtime: &'a SharedRuntimeImpl,
    pub(crate) layout: &'a BoxFilesystemLayout,
    pub(crate) reuse_rootfs: bool,
    pub(crate) disk_size_gb: Option<u64>,
    pub(crate) built_from: Option<&'a ResolvedImage>,
}

/// Replacement seam for container rootfs preparation.
#[allow(
    clippy::double_must_use,
    reason = "async_trait generates a must-use boxed future"
)]
#[async_trait]
pub(crate) trait RootfsBinder: Send + Sync {
    async fn prepare_vm_rootfs(&self, req: &VmRootfsRequest<'_>) -> BoxliteResult<PreparedRootfs>;
}

/// Rootfs binder for VMM backends whose container block device is fixed at VM spawn.
pub(crate) struct FixedImageRootfsBinder;

#[async_trait]
impl RootfsBinder for FixedImageRootfsBinder {
    async fn prepare_vm_rootfs(&self, req: &VmRootfsRequest<'_>) -> BoxliteResult<PreparedRootfs> {
        let disk_path = req.layout.disk_path();

        // For restart, reuse existing COW disk
        if req.reuse_rootfs {
            tracing::info!(
                disk_path = %disk_path.display(),
                "Restart mode: reusing existing container rootfs disk"
            );

            if !disk_path.exists() {
                return Err(BoxliteError::Storage(format!(
                    "Cannot restart: container rootfs disk not found at {}",
                    disk_path.display()
                )));
            }

            let disk = Disk::new(disk_path, DiskFormat::Qcow2, true);
            let image = load_image_for_rootfs(
                &req.runtime.image_manager,
                req.rootfs_spec,
                true,
                req.built_from,
            )
            .await?;

            let image_config = image.load_config_shared().await?;
            let base_image_config = ContainerImageConfig::from_oci_config(&image_config)?;
            let resolved_image = resolved_image_of(req.rootfs_spec, true, &image);

            return Ok(PreparedRootfs {
                disk: Some(disk),
                base_image_config: Some(base_image_config),
                resolved_image,
            });
        }

        // Fresh start: pull or load image
        let image =
            load_image_for_rootfs(&req.runtime.image_manager, req.rootfs_spec, false, None).await?;

        let rootfs_result = if USE_DISK_ROOTFS {
            prepare_disk_rootfs(&req.runtime.image_disk_mgr, &image).await?
        } else if USE_OVERLAYFS {
            prepare_overlayfs_layers(&image).await?
        } else {
            return Err(BoxliteError::Storage(
                "Merged rootfs not supported. Use overlayfs or disk rootfs.".into(),
            ));
        };

        let image_config = image.load_config_shared().await?;
        let base_image_config = ContainerImageConfig::from_oci_config(&image_config)?;
        let resolved_image = resolved_image_of(req.rootfs_spec, false, &image);

        let layout_clone = req.layout.clone();
        let disk_size_gb = req.disk_size_gb;
        let span = tracing::Span::current();
        let disk = tokio::task::spawn_blocking(move || {
            span.in_scope(|| create_cow_disk(&rootfs_result, &layout_clone, disk_size_gb))
        })
        .await
        .map_err(|e| BoxliteError::Internal(format!("COW disk creation task failed: {e}")))??;

        Ok(PreparedRootfs {
            disk: Some(disk),
            base_image_config: Some(base_image_config),
            resolved_image,
        })
    }
}

async fn load_image_for_rootfs(
    images: &ImageManager,
    rootfs_spec: &RootfsSpec,
    reuse_rootfs: bool,
    built_from: Option<&ResolvedImage>,
) -> BoxliteResult<crate::images::ImageObject> {
    match rootfs_spec {
        RootfsSpec::Image(r) => {
            if reuse_rootfs {
                image_for_restart(images, r, built_from).await
            } else {
                image_for_new_disk(images, r).await
            }
        }
        RootfsSpec::RootfsPath(path) => {
            let bundle_dir = std::path::Path::new(path);
            if !bundle_dir.exists() {
                return Err(BoxliteError::Storage(format!(
                    "Rootfs path does not exist: {}",
                    path
                )));
            }
            images
                .load_from_local(bundle_dir.to_path_buf(), format!("local:{}", path))
                .await
        }
        RootfsSpec::Checkpoint(_) => Err(checkpoint_unsupported()),
    }
}

/// Create COW disk from base rootfs.
///
/// # Arguments
/// * `rootfs_result` - Result of rootfs preparation (disk image or layers)
/// * `layout` - Box filesystem layout for disk paths
/// * `disk_size_gb` - Optional user-specified disk size in GB. If set, the COW disk
///   will have this virtual size (or the base disk size, whichever is larger).
pub(in crate::litebox::init) fn create_cow_disk(
    rootfs_result: &ContainerRootfsPrepResult,
    layout: &BoxFilesystemLayout,
    disk_size_gb: Option<u64>,
) -> BoxliteResult<Disk> {
    match rootfs_result {
        ContainerRootfsPrepResult::DiskImage {
            base_disk_path,
            disk_size: base_disk_size,
        } => {
            // Calculate target disk size: use max of user-specified size and base disk size
            let target_disk_size = if let Some(size_gb) = disk_size_gb {
                let user_size_bytes = size_gb * 1024 * 1024 * 1024;
                std::cmp::max(user_size_bytes, *base_disk_size)
            } else {
                *base_disk_size
            };

            let cow_disk_path = layout.disk_path();
            let temp_disk = Qcow2Helper::create_cow_child_disk_unsynced(
                base_disk_path,
                BackingFormat::Raw,
                &cow_disk_path,
                target_disk_size,
            )?;

            // Keep the COW disk across box restarts; delete it only when the box is removed.
            let disk_path = temp_disk.leak(); // Prevent cleanup
            let disk = Disk::new(disk_path, DiskFormat::Qcow2, true); // persistent=true

            tracing::info!(
                cow_disk = %cow_disk_path.display(),
                base_disk = %base_disk_path.display(),
                virtual_size_mb = target_disk_size / (1024 * 1024),
                "Created container rootfs COW overlay (persistent)"
            );

            Ok(disk)
        }
        ContainerRootfsPrepResult::Layers { .. } => Err(BoxliteError::Internal(
            "Layers mode requires overlayfs - disk creation not applicable".into(),
        )),
        ContainerRootfsPrepResult::Merged(_) => {
            Err(BoxliteError::Internal("Merged mode not supported".into()))
        }
    }
}

/// Apply entrypoint, CMD, user, and working directory overrides to the
/// container's init process configuration.
pub(in crate::litebox::init) fn apply_user_overrides(
    config: &mut ContainerImageConfig,
    entrypoint_override: Option<&[String]>,
    cmd_override: Option<&[String]>,
    user_override: Option<&str>,
    working_dir_override: Option<&str>,
) {
    if let Some(ep) = entrypoint_override {
        config.entrypoint = ep.to_vec();
        if !ep.is_empty() {
            config.cmd.clear();
        }
    }
    if let Some(cmd) = cmd_override.filter(|cmd| !cmd.is_empty()) {
        config.cmd = cmd.to_vec();
    }
    if let Some(user) = user_override {
        config.user = user.to_string();
    }
    if let Some(wd) = working_dir_override {
        config.working_dir = wd.to_string();
    }
}

/// The image a new disk is built from.
///
/// The one pull that decides what a box runs, so the one that asks the
/// registry: the cache is keyed by the ref string, and a tag cached here may
/// have moved since, or have been cached by someone else's box. A digest names
/// one build, so the cache is already the answer. `refresh` still starts from
/// the cache when the registry gives no answer, so an offline host behaves as
/// it did before.
///
/// A restart never comes here: it reads the build its disk was made from, see
/// [`image_for_restart`].
pub(in crate::litebox::init) async fn image_for_new_disk(
    images: &ImageManager,
    image_ref: &str,
) -> BoxliteResult<crate::images::ImageObject> {
    if names_one_build(image_ref) {
        images.pull(image_ref).await
    } else {
        images.refresh(image_ref).await
    }
}

/// The image a restart reads its config from: the build its disk was made from.
///
/// A restart keeps its disk, so the entrypoint, env and user must come from
/// that same build. The ref alone does not say which one: a new box built from
/// a tag gets whatever the tag points to now, while the ref's cache entry keeps
/// the build this host first cached for it. The digest recorded when the disk
/// was built names the build, and the store indexes every pull under that
/// digest too, so this is still answered from the cache. A box with nothing
/// recorded — imported, or made by a release that recorded no build — reads by
/// ref, which for a box made here names the build this host first cached, the
/// one that release built its disk from. So does a box whose recorded build
/// cannot be read.
pub(in crate::litebox::init) async fn image_for_restart(
    images: &ImageManager,
    image_ref: &str,
    built_from: Option<&ResolvedImage>,
) -> BoxliteResult<crate::images::ImageObject> {
    if let Some(pinned) = built_from.map(|build| pinned_ref(image_ref, &build.manifest_digest)) {
        match images.pull(&pinned).await {
            Ok(image) => return Ok(image),
            Err(e) => tracing::warn!(
                image_ref,
                pinned = %pinned,
                error = %e,
                "cannot read the build this box's disk was made from; reading the image by reference"
            ),
        }
    }
    images.pull(image_ref).await
}

/// `image_ref` pinned to `digest`: its registry and repository, any tag or
/// digest it carried replaced. Kept as written rather than normalised, so an
/// unqualified ref still resolves through the configured search registries.
pub(in crate::litebox::init) fn pinned_ref(image_ref: &str, digest: &str) -> String {
    let name = image_ref
        .split_once('@')
        .map_or(image_ref, |(name, _)| name);
    // A colon after the last slash is a tag; one before it is a registry port.
    let name = match name.rsplit_once(':') {
        Some((repository, tag)) if !tag.contains('/') => repository,
        _ => name,
    };
    format!("{name}@{digest}")
}

/// Whether `image_ref` is pinned to a digest, and so names one build wherever
/// it is resolved. A ref that does not parse is left to the pull to reject.
pub(in crate::litebox::init) fn names_one_build(image_ref: &str) -> bool {
    image_ref
        .parse::<oci_client::Reference>()
        .is_ok_and(|reference| reference.digest().is_some())
}

/// What to record about the image this start read, if anything.
pub(in crate::litebox::init) fn resolved_image_of(
    rootfs_spec: &RootfsSpec,
    reuse_rootfs: bool,
    image: &crate::images::ImageObject,
) -> Option<ResolvedImage> {
    records_resolved_image(rootfs_spec, reuse_rootfs).then(|| ResolvedImage {
        manifest_digest: image.manifest_digest().to_string(),
        total_layer_size: image.total_layer_size(),
    })
}

/// Whether the image this start read is the one the box's disk was built from.
///
/// Only when this start built the disk. A restart keeps the disk an earlier
/// start made but reads the image again by reference, and a moving tag may by
/// then resolve to a different build — so what it read says nothing about what
/// the box runs, and recording it would overwrite the record that does.
///
/// And only for a registry pull. A local bundle's manifest digest is computed on
/// this host and names nothing a registry could resolve.
/// Local create refuses a checkpoint source, so no local box carries one.
pub(in crate::litebox::init) fn checkpoint_unsupported() -> BoxliteError {
    BoxliteError::Unsupported(crate::runtime::checkpoints::UNSUPPORTED_ON_LOCAL.into())
}

pub(in crate::litebox::init) fn records_resolved_image(
    rootfs_spec: &RootfsSpec,
    reuse_rootfs: bool,
) -> bool {
    matches!(rootfs_spec, RootfsSpec::Image(_)) && !reuse_rootfs
}

async fn prepare_overlayfs_layers(
    image: &crate::images::ImageObject,
) -> BoxliteResult<ContainerRootfsPrepResult> {
    let layer_paths = image.layer_extracted().await?;

    if layer_paths.is_empty() {
        return Err(BoxliteError::Storage(
            "No layers found for overlayfs".into(),
        ));
    }

    let layers_dir = layer_paths[0]
        .parent()
        .ok_or_else(|| BoxliteError::Storage("Layer path has no parent directory".into()))?
        .to_path_buf();

    let layer_names: Vec<String> = layer_paths
        .iter()
        .map(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("unknown")
                .to_string()
        })
        .collect();

    tracing::info!(
        "Prepared {} layers for guest-side overlayfs",
        layer_names.len()
    );

    Ok(ContainerRootfsPrepResult::Layers {
        layers_dir,
        layer_names,
    })
}

/// Prepare disk-based rootfs from image via ImageDiskManager.
///
/// Delegates to ImageDiskManager which handles caching, layer merging,
/// and ext4 creation with staged atomic install.
pub(in crate::litebox::init) async fn prepare_disk_rootfs(
    image_disk_mgr: &ImageDiskManager,
    image: &crate::images::ImageObject,
) -> BoxliteResult<ContainerRootfsPrepResult> {
    let (base_disk_path, disk_size) = image_disk_mgr.get_or_create_info(image).await?;
    Ok(ContainerRootfsPrepResult::DiskImage {
        base_disk_path,
        disk_size,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::layout::FsLayoutConfig;
    use crate::runtime::options::BoxliteOptions;
    use crate::runtime::rt_impl::RuntimeImpl;
    use sha2::{Digest, Sha256};

    fn make_runtime(home: &std::path::Path) -> SharedRuntimeImpl {
        RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: home.to_path_buf(),
            ..Default::default()
        })
        .unwrap()
    }

    fn make_layout(home: &std::path::Path) -> BoxFilesystemLayout {
        BoxFilesystemLayout::new(
            home.to_path_buf(),
            FsLayoutConfig::without_bind_mount(),
            false,
        )
    }

    fn create_local_oci_bundle(dir: &std::path::Path, cmd: &str) {
        let blobs_dir = dir.join("blobs").join("sha256");
        std::fs::create_dir_all(&blobs_dir).unwrap();

        let config_bytes = format!(
            r#"{{"architecture":"amd64","os":"linux","config":{{"Cmd":["{cmd}"]}},"rootfs":{{"type":"layers","diff_ids":[]}}}}"#
        )
        .into_bytes();
        let config_hex = hex::encode(Sha256::digest(&config_bytes));
        std::fs::write(blobs_dir.join(&config_hex), &config_bytes).unwrap();

        let manifest_bytes = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": format!("sha256:{config_hex}"),
                "size": config_bytes.len(),
            },
            "layers": [],
        })
        .to_string()
        .into_bytes();
        let manifest_hex = hex::encode(Sha256::digest(&manifest_bytes));
        std::fs::write(blobs_dir.join(&manifest_hex), &manifest_bytes).unwrap();

        let index_bytes = serde_json::json!({
            "schemaVersion": 2,
            "manifests": [{
                "mediaType": "application/vnd.oci.image.manifest.v1+json",
                "digest": format!("sha256:{manifest_hex}"),
                "size": manifest_bytes.len(),
            }],
        })
        .to_string()
        .into_bytes();
        std::fs::write(dir.join("index.json"), index_bytes).unwrap();
        std::fs::write(dir.join("oci-layout"), r#"{"imageLayoutVersion":"1.0.0"}"#).unwrap();
    }

    #[tokio::test]
    async fn prepare_vm_rootfs_rejects_missing_disk_on_reuse() {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = make_runtime(&tmp.path().join("rt"));
        let layout = make_layout(&tmp.path().join("box"));
        let spec = RootfsSpec::Image("alpine:latest".to_string());

        let err = runtime
            .rootfs_binder
            .prepare_vm_rootfs(&VmRootfsRequest {
                rootfs_spec: &spec,
                runtime: &runtime,
                layout: &layout,
                reuse_rootfs: true,
                disk_size_gb: None,
                built_from: None,
            })
            .await
            .err()
            .expect("missing disk on reuse must error");
        assert!(matches!(err, BoxliteError::Storage(_)));
    }

    #[tokio::test]
    async fn prepare_vm_rootfs_rejects_checkpoint_spec() {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = make_runtime(&tmp.path().join("rt"));
        let layout = make_layout(&tmp.path().join("box"));
        let spec = RootfsSpec::Checkpoint("ckpt-1".to_string());

        let err = runtime
            .rootfs_binder
            .prepare_vm_rootfs(&VmRootfsRequest {
                rootfs_spec: &spec,
                runtime: &runtime,
                layout: &layout,
                reuse_rootfs: false,
                disk_size_gb: None,
                built_from: None,
            })
            .await
            .err()
            .expect("checkpoint rootfs must be rejected");
        assert!(matches!(err, BoxliteError::Unsupported(_)));
    }

    #[tokio::test]
    async fn prepare_vm_rootfs_rejects_missing_local_path() {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = make_runtime(&tmp.path().join("rt"));
        let layout = make_layout(&tmp.path().join("box"));
        let spec = RootfsSpec::RootfsPath(tmp.path().join("missing-bundle").display().to_string());

        let err = runtime
            .rootfs_binder
            .prepare_vm_rootfs(&VmRootfsRequest {
                rootfs_spec: &spec,
                runtime: &runtime,
                layout: &layout,
                reuse_rootfs: false,
                disk_size_gb: None,
                built_from: None,
            })
            .await
            .err()
            .expect("missing local bundle must error");
        assert!(matches!(err, BoxliteError::Storage(_)));
    }

    #[tokio::test]
    async fn prepare_vm_rootfs_reuses_disk_with_local_bundle() {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = make_runtime(&tmp.path().join("rt"));
        let layout = make_layout(&tmp.path().join("box"));
        let disk_path = layout.disk_path();
        std::fs::create_dir_all(disk_path.parent().unwrap()).unwrap();
        std::fs::write(&disk_path, b"existing qcow2").unwrap();

        let bundle = tmp.path().join("bundle");
        create_local_oci_bundle(&bundle, "hello-world");
        let spec = RootfsSpec::RootfsPath(bundle.display().to_string());

        let prepared = runtime
            .rootfs_binder
            .prepare_vm_rootfs(&VmRootfsRequest {
                rootfs_spec: &spec,
                runtime: &runtime,
                layout: &layout,
                reuse_rootfs: true,
                disk_size_gb: None,
                built_from: None,
            })
            .await
            .expect("reuse with local bundle should succeed");

        assert_eq!(
            prepared.disk.as_ref().map(|d| d.path()),
            Some(disk_path.as_path())
        );
        assert_eq!(
            prepared
                .base_image_config
                .as_ref()
                .map(|c| c.final_cmd().to_vec()),
            Some(vec!["hello-world".to_string()])
        );
        assert!(prepared.resolved_image.is_none());
    }
}
