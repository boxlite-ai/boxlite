//! Rootfs binding seam between Stage 1 (VM boot) and Stage 2 (container start).
//!
//! [`RootfsBinder`] isolates how container rootfs disks and OCI image metadata
//! are prepared in Stage 1 and validated/bound in Stage 2. The current
//! [`FixedImageRootfsBinder`] attaches `boxes/{box_id}/disks/disk.qcow2` during
//! VM spawn and strictly verifies in Stage 2 that any requested `rootfs`
//! resolves to the exact same image/bundle rather than silently downgrading.

use crate::disk::{BackingFormat, Disk, DiskFormat, Qcow2Helper};
use crate::images::{ContainerImageConfig, ImageDiskManager, ImageManager, ResolvedImage};
use crate::litebox::init::types::{ContainerRootfsPrepResult, USE_DISK_ROOTFS, USE_OVERLAYFS};
use crate::portal::interfaces::ContainerRootfsInitConfig;
use crate::runtime::layout::BoxFilesystemLayout;
use crate::runtime::options::{BoxOptions, RootfsSpec};
use crate::runtime::rt_impl::SharedRuntimeImpl;
use async_trait::async_trait;
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use std::path::PathBuf;

/// Per-container launch overrides applied during Stage 2 (`start_container`).
///
/// Fields left `None` (or empty `env`) inherit from `BoxOptions` and then the
/// base OCI image configuration.
#[derive(Debug, Clone, Default)]
pub struct ContainerStartOptions {
    /// Target rootfs override; `None` reuses `BoxOptions.rootfs`.
    ///
    /// Under the fixed-image VMM backend, supplying a rootfs that resolves to a
    /// different image or local bundle than Stage 1 returns
    /// [`BoxliteError::Unsupported`].
    #[allow(dead_code, reason = "wired to LiteBox/BoxImpl in PR4")]
    pub rootfs: Option<RootfsSpec>,
    /// Extra container environment variables overlaid on top of `BoxOptions.env`.
    /// Passed only via Stage 2 `Container.Init` RPC (never guest kernel cmdline).
    pub env: Vec<(String, String)>,
    pub entrypoint: Option<Vec<String>>,
    pub cmd: Option<Vec<String>>,
    pub working_dir: Option<String>,
    pub user: Option<String>,
}

/// Cryptographic identity of the rootfs bound during Stage 1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BoundRootfsIdentity {
    Image {
        reference: String,
        manifest_digest: String,
        layer_digest: String,
    },
    LocalPath {
        canonical_path: PathBuf,
        manifest_digest: String,
        layer_digest: String,
    },
}

/// Stage 1 rootfs output carried inside `PreparedVm`.
pub(crate) struct PreparedRootfs {
    /// Fixed-image backend yields the COW disk in Stage 1; future hotplug
    /// backends may leave this `None` and attach a disk in Stage 2.
    pub(crate) disk: Option<Disk>,
    /// Unmodified OCI image configuration (before `BoxOptions` /
    /// `ContainerStartOptions` overrides).
    pub(crate) base_image_config: Option<ContainerImageConfig>,
    pub(crate) resolved_image: Option<ResolvedImage>,
    /// Stage 1 rootfs provenance used by Stage 2 `bind_rootfs` to validate
    /// explicit `ContainerStartOptions::rootfs` overrides. `None` when reusing
    /// a legacy image disk whose `built_from` metadata is absent.
    #[allow(dead_code, reason = "wired to LiteBox/BoxImpl in PR4")]
    pub(crate) bound_identity: Option<BoundRootfsIdentity>,
}

/// Stage 2 bound rootfs output consumed by `GuestInitTask` and `BuiltBox`.
#[allow(dead_code, reason = "wired to LiteBox/BoxImpl in PR4")]
pub(crate) struct BoundRootfs {
    pub(crate) container_image_config: ContainerImageConfig,
    pub(crate) rootfs_init: ContainerRootfsInitConfig,
    pub(crate) newly_attached_disk: Option<Disk>,
    pub(crate) resolved_image: Option<ResolvedImage>,
}

impl std::fmt::Debug for BoundRootfs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BoundRootfs")
            .field("container_image_config", &self.container_image_config)
            .field("rootfs_init", &self.rootfs_init)
            .field(
                "newly_attached_disk",
                &self.newly_attached_disk.as_ref().map(|d| d.path()),
            )
            .field("resolved_image", &self.resolved_image)
            .finish()
    }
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

/// Inputs to [`RootfsBinder::bind_rootfs`].
#[allow(dead_code, reason = "wired to LiteBox/BoxImpl in PR4")]
pub(crate) struct BindRootfsRequest<'a> {
    pub(crate) runtime: &'a SharedRuntimeImpl,
    pub(crate) box_options: &'a BoxOptions,
    pub(crate) start_options: Option<&'a ContainerStartOptions>,
    pub(crate) prepared: &'a PreparedRootfs,
    pub(crate) rootfs_init: Option<&'a ContainerRootfsInitConfig>,
}

/// Single replacement seam for container rootfs preparation and Stage 2 binding.
#[allow(
    clippy::double_must_use,
    reason = "async_trait generates a must-use boxed future"
)]
#[async_trait]
pub(crate) trait RootfsBinder: Send + Sync {
    async fn prepare_vm_rootfs(&self, req: &VmRootfsRequest<'_>) -> BoxliteResult<PreparedRootfs>;
    #[allow(dead_code, reason = "wired to LiteBox/BoxImpl in PR4")]
    async fn bind_rootfs(&self, req: &BindRootfsRequest<'_>) -> BoxliteResult<BoundRootfs>;
}

/// Rootfs binder for VMM backends whose container block device is fixed at VM spawn.
pub(crate) struct FixedImageRootfsBinder;

#[async_trait]
impl RootfsBinder for FixedImageRootfsBinder {
    async fn prepare_vm_rootfs(&self, req: &VmRootfsRequest<'_>) -> BoxliteResult<PreparedRootfs> {
        let disk_path = req.layout.disk_path();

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
            let (image, bound_identity) = match req.rootfs_spec {
                RootfsSpec::Image(r) => {
                    let image =
                        image_for_restart(&req.runtime.image_manager, r, req.built_from).await?;
                    // Anchor bound_identity to the build the on-disk rootfs was created from
                    // when known; if built_from is missing (legacy disks), leave
                    // bound_identity as None rather than guessing from the current tag.
                    let identity = req.built_from.map(|build| BoundRootfsIdentity::Image {
                        reference: r.clone(),
                        manifest_digest: build.manifest_digest.clone(),
                        layer_digest: image.compute_image_digest(),
                    });
                    (image, identity)
                }
                RootfsSpec::RootfsPath(path) => {
                    let (image, canonical_path) =
                        load_local_rootfs_bundle(&req.runtime.image_manager, path).await?;
                    let identity = Some(BoundRootfsIdentity::LocalPath {
                        canonical_path,
                        manifest_digest: image.manifest_digest().to_string(),
                        layer_digest: image.compute_image_digest(),
                    });
                    (image, identity)
                }
                RootfsSpec::Checkpoint(_) => return Err(checkpoint_unsupported()),
            };

            let image_config = image.load_config_shared().await?;
            let base_image_config = ContainerImageConfig::from_oci_config(&image_config)?;
            let resolved_image = resolved_image_of(req.rootfs_spec, true, &image);

            return Ok(PreparedRootfs {
                disk: Some(disk),
                base_image_config: Some(base_image_config),
                resolved_image,
                bound_identity,
            });
        }

        // Fresh start: pull or load image
        let (image, bound_identity) = match req.rootfs_spec {
            RootfsSpec::Image(r) => {
                let image = image_for_new_disk(&req.runtime.image_manager, r).await?;
                let identity = BoundRootfsIdentity::Image {
                    reference: r.clone(),
                    manifest_digest: image.manifest_digest().to_string(),
                    layer_digest: image.compute_image_digest(),
                };
                (image, identity)
            }
            RootfsSpec::RootfsPath(path) => {
                let (image, canonical_path) =
                    load_local_rootfs_bundle(&req.runtime.image_manager, path).await?;
                let identity = BoundRootfsIdentity::LocalPath {
                    canonical_path,
                    manifest_digest: image.manifest_digest().to_string(),
                    layer_digest: image.compute_image_digest(),
                };
                (image, identity)
            }
            RootfsSpec::Checkpoint(_) => return Err(checkpoint_unsupported()),
        };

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
            bound_identity: Some(bound_identity),
        })
    }

    async fn bind_rootfs(&self, req: &BindRootfsRequest<'_>) -> BoxliteResult<BoundRootfs> {
        let rootfs_init = req.rootfs_init.cloned().ok_or_else(|| {
            BoxliteError::Internal("vmm_spawn task must run before bind_rootfs".into())
        })?;
        let mut container_image_config =
            req.prepared.base_image_config.clone().ok_or_else(|| {
                BoxliteError::Internal("prepared rootfs missing base image config".into())
            })?;

        if let Some(requested_rootfs) = req.start_options.and_then(|o| o.rootfs.as_ref()) {
            let expected = req.prepared.bound_identity.as_ref().ok_or_else(|| {
                BoxliteError::Unsupported(
                    "cannot validate or override container rootfs when reusing an existing disk without recorded image provenance (built_from)".into(),
                )
            })?;

            match requested_rootfs {
                RootfsSpec::Checkpoint(_) => return Err(checkpoint_unsupported()),
                RootfsSpec::Image(req_ref) => {
                    let actual = image_for_new_disk(&req.runtime.image_manager, req_ref).await?;
                    let actual_digest = actual.manifest_digest();
                    match expected {
                        BoundRootfsIdentity::Image {
                            reference: exp_ref,
                            manifest_digest: exp_digest,
                            ..
                        } => {
                            if actual_digest != exp_digest {
                                return Err(BoxliteError::Unsupported(format!(
                                    "cannot switch container image after VM boot with fixed-image VMM backend: expected image '{exp_ref}' ({exp_digest}), got '{req_ref}' ({actual_digest})"
                                )));
                            }
                        }
                        BoundRootfsIdentity::LocalPath {
                            canonical_path: exp_path,
                            manifest_digest: exp_digest,
                            ..
                        } => {
                            return Err(BoxliteError::Unsupported(format!(
                                "cannot switch container image after VM boot with fixed-image VMM backend: expected local rootfs '{}' ({exp_digest}), got image '{req_ref}' ({actual_digest})",
                                exp_path.display()
                            )));
                        }
                    }
                }
                RootfsSpec::RootfsPath(req_path) => {
                    let (actual, actual_canonical) =
                        load_local_rootfs_bundle(&req.runtime.image_manager, req_path).await?;
                    let actual_digest = actual.manifest_digest();
                    match expected {
                        BoundRootfsIdentity::LocalPath {
                            canonical_path: exp_path,
                            manifest_digest: exp_digest,
                            ..
                        } => {
                            if actual_canonical != *exp_path || actual_digest != exp_digest {
                                return Err(BoxliteError::Unsupported(format!(
                                    "cannot switch container rootfs after VM boot with fixed-image VMM backend: expected local rootfs '{}' ({exp_digest}), got '{}' ({actual_digest})",
                                    exp_path.display(),
                                    actual_canonical.display()
                                )));
                            }
                        }
                        BoundRootfsIdentity::Image {
                            reference: exp_ref,
                            manifest_digest: exp_digest,
                            ..
                        } => {
                            return Err(BoxliteError::Unsupported(format!(
                                "cannot switch container rootfs after VM boot with fixed-image VMM backend: expected image '{exp_ref}' ({exp_digest}), got local rootfs '{}' ({actual_digest})",
                                actual_canonical.display()
                            )));
                        }
                    }
                }
            }
        }

        apply_box_and_start_overrides(
            &mut container_image_config,
            req.box_options,
            req.start_options,
        );

        Ok(BoundRootfs {
            container_image_config,
            rootfs_init,
            newly_attached_disk: None,
            resolved_image: req.prepared.resolved_image.clone(),
        })
    }
}

/// Load a local OCI layout directory, verifying existence and canonicalizing its path.
pub(in crate::litebox::init) async fn load_local_rootfs_bundle(
    images: &ImageManager,
    path: &str,
) -> BoxliteResult<(crate::images::ImageObject, PathBuf)> {
    let bundle_dir = std::path::Path::new(path);
    if !bundle_dir.exists() {
        return Err(BoxliteError::Storage(format!(
            "Rootfs path does not exist: {}",
            path
        )));
    }
    let canonical_path = std::fs::canonicalize(bundle_dir).map_err(|e| {
        BoxliteError::Storage(format!(
            "Failed to canonicalize rootfs path '{}': {}",
            path, e
        ))
    })?;
    let image = images
        .load_from_local(canonical_path.clone(), format!("local:{}", path))
        .await?;
    Ok((image, canonical_path))
}

/// Apply `BoxOptions`, optional `ContainerStartOptions`, and secret placeholders
/// in strict priority order: OCI base < `BoxOptions` < `ContainerStartOptions`,
/// with secret placeholder env vars always injected.
pub(in crate::litebox::init) fn apply_box_and_start_overrides(
    config: &mut ContainerImageConfig,
    box_options: &BoxOptions,
    start_options: Option<&ContainerStartOptions>,
) {
    let mut env = box_options.env.clone();
    if let Some(opts) = start_options {
        env.extend(opts.env.iter().cloned());
    }
    // Inject secret placeholder env vars (e.g., BOXLITE_SECRET_OPENAI=<BOXLITE_SECRET:openai>).
    // The MITM proxy injects real values into request headers on the host.
    env.extend(box_options.secrets.iter().map(|s| s.env_pair()));
    if !env.is_empty() {
        config.merge_env(env);
    }

    let effective_entrypoint = start_options
        .and_then(|opts| opts.entrypoint.as_deref())
        .or(box_options.entrypoint.as_deref());
    let effective_cmd = start_options
        .and_then(|opts| opts.cmd.as_deref())
        .or(box_options.cmd.as_deref());
    let effective_user = start_options
        .and_then(|opts| opts.user.as_deref())
        .or(box_options.user.as_deref());
    let effective_working_dir = start_options
        .and_then(|opts| opts.working_dir.as_deref())
        .or(box_options.working_dir.as_deref());

    apply_user_overrides(
        config,
        effective_entrypoint,
        effective_cmd,
        effective_user,
        effective_working_dir,
    );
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

/// Create COW disk from base rootfs.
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

/// The image a new disk is built from.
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
/// digest it carried replaced.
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
    use crate::images::test_support::{registry_answering, registry_serving, seed_cached_build};
    use crate::runtime::options::{BoxliteOptions, ImageRegistry, Secret};
    use crate::runtime::rt_impl::RuntimeImpl;
    use sha2::{Digest, Sha256};

    const DIGEST_A: &str =
        "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const DIGEST_B: &str =
        "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn sample_rootfs_init() -> ContainerRootfsInitConfig {
        ContainerRootfsInitConfig::DiskImage {
            device: "/dev/vda".to_string(),
            need_format: false,
            need_resize: false,
        }
    }

    fn base_image_config() -> ContainerImageConfig {
        ContainerImageConfig {
            entrypoint: vec!["/oci-ep".to_string()],
            cmd: vec!["oci-cmd".to_string()],
            env: vec![
                "BASE_ONLY=1".to_string(),
                "SHARED=from_oci".to_string(),
                "STAGE2_OVERRIDE=from_oci".to_string(),
            ],
            working_dir: "/oci-work".to_string(),
            user: "0:0".to_string(),
            exposed_ports: vec![],
        }
    }

    fn prepared_with_identity(identity: BoundRootfsIdentity) -> PreparedRootfs {
        PreparedRootfs {
            disk: None,
            base_image_config: Some(base_image_config()),
            resolved_image: None,
            bound_identity: Some(identity),
        }
    }

    fn make_runtime(home: &std::path::Path, registries: Vec<ImageRegistry>) -> SharedRuntimeImpl {
        RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: home.to_path_buf(),
            image_registries: registries,
            ..Default::default()
        })
        .unwrap()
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
    async fn bind_rootfs_none_is_zero_network_fast_path() {
        let host = registry_answering(404).await;
        let tmp = tempfile::tempdir().unwrap();
        let runtime = make_runtime(tmp.path(), vec![ImageRegistry::http(&host)]);
        let prepared = prepared_with_identity(BoundRootfsIdentity::Image {
            reference: format!("{host}/acme/app:v1"),
            manifest_digest: DIGEST_A.to_string(),
            layer_digest: "sha256:layer".to_string(),
        });
        let rootfs_init = sample_rootfs_init();
        let box_options = BoxOptions::default();

        let bound = FixedImageRootfsBinder
            .bind_rootfs(&BindRootfsRequest {
                runtime: &runtime,
                box_options: &box_options,
                start_options: None,
                prepared: &prepared,
                rootfs_init: Some(&rootfs_init),
            })
            .await
            .expect("None rootfs must reuse Stage 1 without hitting registry");

        assert_eq!(bound.container_image_config.working_dir, "/oci-work");
    }

    #[tokio::test]
    async fn bind_rootfs_digest_match_succeeds_and_mismatch_returns_unsupported() {
        let host = registry_answering(404).await;
        let tmp = tempfile::tempdir().unwrap();
        let runtime = make_runtime(tmp.path(), vec![ImageRegistry::http(&host)]);

        let ref_a = format!("{host}/acme/app@{DIGEST_A}");
        let ref_b = format!("{host}/acme/app@{DIGEST_B}");
        seed_cached_build(&runtime.image_manager, &ref_a, DIGEST_A).await;
        seed_cached_build(&runtime.image_manager, &ref_b, DIGEST_B).await;

        let prepared = prepared_with_identity(BoundRootfsIdentity::Image {
            reference: format!("{host}/acme/app:v1"),
            manifest_digest: DIGEST_A.to_string(),
            layer_digest: "sha256:layer".to_string(),
        });
        let rootfs_init = sample_rootfs_init();
        let box_options = BoxOptions::default();

        // Matching digest passes even when Stage 1 was referenced by tag.
        let ok_opts = ContainerStartOptions {
            rootfs: Some(RootfsSpec::Image(ref_a)),
            ..Default::default()
        };
        FixedImageRootfsBinder
            .bind_rootfs(&BindRootfsRequest {
                runtime: &runtime,
                box_options: &box_options,
                start_options: Some(&ok_opts),
                prepared: &prepared,
                rootfs_init: Some(&rootfs_init),
            })
            .await
            .expect("matching manifest digest must succeed");

        // Mismatched digest fails with Unsupported naming both expected and actual.
        let bad_opts = ContainerStartOptions {
            rootfs: Some(RootfsSpec::Image(ref_b.clone())),
            ..Default::default()
        };
        let err = FixedImageRootfsBinder
            .bind_rootfs(&BindRootfsRequest {
                runtime: &runtime,
                box_options: &box_options,
                start_options: Some(&bad_opts),
                prepared: &prepared,
                rootfs_init: Some(&rootfs_init),
            })
            .await
            .expect_err("mismatched manifest digest must be rejected");

        assert!(
            matches!(err, BoxliteError::Unsupported(_)),
            "expected Unsupported, got {err:?}"
        );
        let msg = err.to_string();
        assert!(msg.contains(DIGEST_A), "missing expected digest: {msg}");
        assert!(msg.contains(DIGEST_B), "missing actual digest: {msg}");
        assert!(msg.contains(&ref_b), "missing actual reference: {msg}");
    }

    #[tokio::test]
    async fn bind_rootfs_tag_refresh_detects_upstream_drift_and_falls_back_offline() {
        const MANIFEST_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";
        let config = br#"{"architecture":"amd64","os":"linux","config":{"Cmd":["new-build"]},"rootfs":{"type":"layers","diff_ids":[]}}"#;
        let digest_of = |bytes: &[u8]| format!("sha256:{}", hex::encode(Sha256::digest(bytes)));
        let config_digest = digest_of(config);
        let manifest = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": MANIFEST_TYPE,
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": config_digest,
                "size": config.len(),
            },
            "layers": [],
        })
        .to_string()
        .into_bytes();
        let moved_digest = digest_of(&manifest);

        // 1. Upstream registry moved the tag to a different digest -> refresh detects drift.
        let host = registry_serving(vec![
            (
                "/v2/acme/app/manifests/v1".to_string(),
                200,
                MANIFEST_TYPE,
                manifest.clone(),
            ),
            (
                format!("/v2/acme/app/blobs/{config_digest}"),
                200,
                "application/json",
                config.to_vec(),
            ),
        ])
        .await;
        let tmp = tempfile::tempdir().unwrap();
        let runtime = make_runtime(tmp.path(), vec![ImageRegistry::http(&host)]);
        let tag_ref = format!("{host}/acme/app:v1");
        seed_cached_build(&runtime.image_manager, &tag_ref, DIGEST_A).await;

        let prepared = prepared_with_identity(BoundRootfsIdentity::Image {
            reference: tag_ref.clone(),
            manifest_digest: DIGEST_A.to_string(),
            layer_digest: "sha256:layer".to_string(),
        });
        let rootfs_init = sample_rootfs_init();
        let box_options = BoxOptions::default();
        let opts = ContainerStartOptions {
            rootfs: Some(RootfsSpec::Image(tag_ref.clone())),
            ..Default::default()
        };

        let err = FixedImageRootfsBinder
            .bind_rootfs(&BindRootfsRequest {
                runtime: &runtime,
                box_options: &box_options,
                start_options: Some(&opts),
                prepared: &prepared,
                rootfs_init: Some(&rootfs_init),
            })
            .await
            .expect_err("drifted tag must fail verification");
        assert!(matches!(err, BoxliteError::Unsupported(_)));
        assert!(err.to_string().contains(&moved_digest));

        // 2. Offline registry (connection refused) falls back to local cached tag and succeeds.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let offline_host = listener.local_addr().unwrap().to_string();
        drop(listener);
        let offline_tmp = tempfile::tempdir().unwrap();
        let offline_runtime =
            make_runtime(offline_tmp.path(), vec![ImageRegistry::http(&offline_host)]);
        let offline_tag = format!("{offline_host}/acme/app:v1");
        seed_cached_build(&offline_runtime.image_manager, &offline_tag, DIGEST_A).await;

        let offline_prepared = prepared_with_identity(BoundRootfsIdentity::Image {
            reference: offline_tag.clone(),
            manifest_digest: DIGEST_A.to_string(),
            layer_digest: "sha256:layer".to_string(),
        });
        let offline_opts = ContainerStartOptions {
            rootfs: Some(RootfsSpec::Image(offline_tag)),
            ..Default::default()
        };

        FixedImageRootfsBinder
            .bind_rootfs(&BindRootfsRequest {
                runtime: &offline_runtime,
                box_options: &box_options,
                start_options: Some(&offline_opts),
                prepared: &offline_prepared,
                rootfs_init: Some(&rootfs_init),
            })
            .await
            .expect("offline tag refresh should fall back to cached matching digest");
    }

    #[tokio::test]
    async fn bind_rootfs_local_path_canonicalizes_and_detects_tampering() {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = make_runtime(&tmp.path().join("rt"), vec![]);
        let bundle_dir = tmp.path().join("bundle");
        create_local_oci_bundle(&bundle_dir, "v1");

        let symlink_path = tmp.path().join("bundle-link");
        std::os::unix::fs::symlink(&bundle_dir, &symlink_path).unwrap();

        let (loaded, canonical_path) =
            load_local_rootfs_bundle(&runtime.image_manager, bundle_dir.to_str().unwrap())
                .await
                .unwrap();

        let prepared = prepared_with_identity(BoundRootfsIdentity::LocalPath {
            canonical_path,
            manifest_digest: loaded.manifest_digest().to_string(),
            layer_digest: loaded.compute_image_digest(),
        });
        let rootfs_init = sample_rootfs_init();
        let box_options = BoxOptions::default();

        // Symlink resolving to the same canonical directory and digest succeeds.
        let symlink_opts = ContainerStartOptions {
            rootfs: Some(RootfsSpec::RootfsPath(
                symlink_path.to_str().unwrap().to_string(),
            )),
            ..Default::default()
        };
        FixedImageRootfsBinder
            .bind_rootfs(&BindRootfsRequest {
                runtime: &runtime,
                box_options: &box_options,
                start_options: Some(&symlink_opts),
                prepared: &prepared,
                rootfs_init: Some(&rootfs_init),
            })
            .await
            .expect("symlink to identical bundle must succeed");

        // Non-existent path returns Storage error.
        let missing_opts = ContainerStartOptions {
            rootfs: Some(RootfsSpec::RootfsPath(
                tmp.path()
                    .join("does-not-exist")
                    .to_str()
                    .unwrap()
                    .to_string(),
            )),
            ..Default::default()
        };
        let err = FixedImageRootfsBinder
            .bind_rootfs(&BindRootfsRequest {
                runtime: &runtime,
                box_options: &box_options,
                start_options: Some(&missing_opts),
                prepared: &prepared,
                rootfs_init: Some(&rootfs_init),
            })
            .await
            .expect_err("missing local path must error");
        assert!(
            matches!(err, BoxliteError::Storage(_)),
            "expected Storage, got {err:?}"
        );

        // In-place tampering of bundle contents changes manifest_digest -> Unsupported.
        create_local_oci_bundle(&bundle_dir, "tampered-v2");
        let tampered_opts = ContainerStartOptions {
            rootfs: Some(RootfsSpec::RootfsPath(
                bundle_dir.to_str().unwrap().to_string(),
            )),
            ..Default::default()
        };
        let err = FixedImageRootfsBinder
            .bind_rootfs(&BindRootfsRequest {
                runtime: &runtime,
                box_options: &box_options,
                start_options: Some(&tampered_opts),
                prepared: &prepared,
                rootfs_init: Some(&rootfs_init),
            })
            .await
            .expect_err("tampered local bundle must be rejected");
        assert!(
            matches!(err, BoxliteError::Unsupported(_)),
            "expected Unsupported, got {err:?}"
        );
    }

    #[tokio::test]
    async fn bind_rootfs_rejects_checkpoint_spec() {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = make_runtime(tmp.path(), vec![]);
        let prepared = prepared_with_identity(BoundRootfsIdentity::Image {
            reference: "alpine:latest".to_string(),
            manifest_digest: DIGEST_A.to_string(),
            layer_digest: "sha256:layer".to_string(),
        });
        let rootfs_init = sample_rootfs_init();
        let box_options = BoxOptions::default();
        let opts = ContainerStartOptions {
            rootfs: Some(RootfsSpec::Checkpoint("ckpt-1".to_string())),
            ..Default::default()
        };

        let err = FixedImageRootfsBinder
            .bind_rootfs(&BindRootfsRequest {
                runtime: &runtime,
                box_options: &box_options,
                start_options: Some(&opts),
                prepared: &prepared,
                rootfs_init: Some(&rootfs_init),
            })
            .await
            .expect_err("checkpoint rootfs must be rejected");
        assert!(matches!(err, BoxliteError::Unsupported(_)));
    }

    #[tokio::test]
    async fn bind_rootfs_merges_overrides_in_priority_order_with_secrets() {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = make_runtime(tmp.path(), vec![]);
        let prepared = prepared_with_identity(BoundRootfsIdentity::Image {
            reference: "alpine:latest".to_string(),
            manifest_digest: DIGEST_A.to_string(),
            layer_digest: "sha256:layer".to_string(),
        });
        let rootfs_init = sample_rootfs_init();
        let box_options = BoxOptions {
            env: vec![
                ("SHARED".to_string(), "from_box".to_string()),
                ("STAGE2_OVERRIDE".to_string(), "from_box".to_string()),
                ("BOX_ONLY".to_string(), "yes".to_string()),
            ],
            working_dir: Some("/box-work".to_string()),
            user: Some("1000:1000".to_string()),
            entrypoint: Some(vec!["/box-ep".to_string()]),
            cmd: Some(vec!["box-arg".to_string()]),
            secrets: vec![Secret {
                name: "openai".to_string(),
                hosts: vec!["api.openai.com".to_string()],
                placeholder: "<BOXLITE_SECRET:openai>".to_string(),
                value: "real-secret".to_string(),
                headers: Some(std::collections::BTreeMap::from([(
                    "Authorization".to_string(),
                    "Bearer {value}".to_string(),
                )])),
            }],
            ..Default::default()
        };
        let start_options = ContainerStartOptions {
            rootfs: None,
            env: vec![
                ("STAGE2_OVERRIDE".to_string(), "from_stage2".to_string()),
                ("STAGE2_ONLY".to_string(), "ok".to_string()),
            ],
            entrypoint: None,
            cmd: Some(vec!["stage2-arg".to_string()]),
            working_dir: Some("/stage2-work".to_string()),
            user: None,
        };

        let bound = FixedImageRootfsBinder
            .bind_rootfs(&BindRootfsRequest {
                runtime: &runtime,
                box_options: &box_options,
                start_options: Some(&start_options),
                prepared: &prepared,
                rootfs_init: Some(&rootfs_init),
            })
            .await
            .unwrap();

        let cfg = bound.container_image_config;
        assert_eq!(cfg.entrypoint, vec!["/box-ep"]);
        assert_eq!(cfg.cmd, vec!["stage2-arg"]);
        assert_eq!(cfg.working_dir, "/stage2-work");
        assert_eq!(cfg.user, "1000:1000");

        let env_map: std::collections::HashMap<_, _> = cfg
            .env
            .iter()
            .filter_map(|e| e.split_once('='))
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        assert_eq!(env_map.get("BASE_ONLY").map(String::as_str), Some("1"));
        assert_eq!(env_map.get("SHARED").map(String::as_str), Some("from_box"));
        assert_eq!(env_map.get("BOX_ONLY").map(String::as_str), Some("yes"));
        assert_eq!(
            env_map.get("STAGE2_OVERRIDE").map(String::as_str),
            Some("from_stage2")
        );
        assert_eq!(env_map.get("STAGE2_ONLY").map(String::as_str), Some("ok"));
        assert_eq!(
            env_map.get("BOXLITE_SECRET_OPENAI").map(String::as_str),
            Some("<BOXLITE_SECRET:openai>")
        );
    }

    #[test]
    fn apply_overrides_preserves_explicit_box_cmd_when_stage2_sets_entrypoint() {
        // Explicit BoxOptions.cmd must survive when Stage 2 overrides only entrypoint.
        let mut cfg = base_image_config();
        let box_options = BoxOptions {
            cmd: Some(vec!["box-arg".to_string()]),
            ..Default::default()
        };
        let start_options = ContainerStartOptions {
            entrypoint: Some(vec!["/stage2-ep".to_string()]),
            cmd: None,
            ..Default::default()
        };
        apply_box_and_start_overrides(&mut cfg, &box_options, Some(&start_options));
        assert_eq!(cfg.entrypoint, vec!["/stage2-ep"]);
        assert_eq!(cfg.cmd, vec!["box-arg"]);

        // Without BoxOptions.cmd, a non-empty Stage 2 entrypoint clears the OCI default cmd.
        let mut cfg_default = base_image_config();
        apply_box_and_start_overrides(
            &mut cfg_default,
            &BoxOptions::default(),
            Some(&start_options),
        );
        assert_eq!(cfg_default.entrypoint, vec!["/stage2-ep"]);
        assert!(cfg_default.cmd.is_empty());
    }

    #[tokio::test]
    async fn reuse_rootfs_anchors_bound_identity_to_built_from_on_fallback() {
        use crate::runtime::layout::FsLayoutConfig;

        const MANIFEST_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";
        let config = br#"{"architecture":"amd64","os":"linux","config":{"Cmd":["fallback-build"]},"rootfs":{"type":"layers","diff_ids":[]}}"#;
        let digest_of = |bytes: &[u8]| format!("sha256:{}", hex::encode(Sha256::digest(bytes)));
        let config_digest = digest_of(config);
        let manifest = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": MANIFEST_TYPE,
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": config_digest,
                "size": config.len(),
            },
            "layers": [],
        })
        .to_string()
        .into_bytes();
        let fallback_digest = digest_of(&manifest);

        // Registry serves only the tag (`fallback_digest`), NOT `DIGEST_B`.
        let host = registry_serving(vec![
            (
                "/v2/acme/app/manifests/v1".to_string(),
                200,
                MANIFEST_TYPE,
                manifest.clone(),
            ),
            (
                format!("/v2/acme/app/manifests/{fallback_digest}"),
                200,
                MANIFEST_TYPE,
                manifest.clone(),
            ),
            (
                format!("/v2/acme/app/blobs/{config_digest}"),
                200,
                "application/json",
                config.to_vec(),
            ),
        ])
        .await;

        let tmp = tempfile::tempdir().unwrap();
        let runtime = make_runtime(&tmp.path().join("rt"), vec![ImageRegistry::http(&host)]);
        let tag_ref = format!("{host}/acme/app:v1");
        let fallback_digest_ref = format!("{host}/acme/app@{fallback_digest}");

        let layout = BoxFilesystemLayout::new(
            tmp.path().join("box"),
            FsLayoutConfig::without_bind_mount(),
            false,
        );
        let disk_path = layout.disk_path();
        std::fs::create_dir_all(disk_path.parent().unwrap()).unwrap();
        std::fs::write(&disk_path, b"existing qcow2 built from DIGEST_B").unwrap();

        let built_from = ResolvedImage {
            manifest_digest: DIGEST_B.to_string(),
            total_layer_size: 0,
        };
        let rootfs_spec = RootfsSpec::Image(tag_ref);
        let prepared = runtime
            .rootfs_binder
            .prepare_vm_rootfs(&VmRootfsRequest {
                rootfs_spec: &rootfs_spec,
                runtime: &runtime,
                layout: &layout,
                reuse_rootfs: true,
                disk_size_gb: None,
                built_from: Some(&built_from),
            })
            .await
            .expect("restart fallback should succeed");

        assert!(
            matches!(
                &prepared.bound_identity,
                Some(BoundRootfsIdentity::Image { manifest_digest, .. }) if manifest_digest == DIGEST_B
            ),
            "bound_identity must anchor to built_from digest ({DIGEST_B}), got: {:?}",
            prepared.bound_identity
        );

        // Stage 2 requesting fallback_digest must be rejected because the disk was built from DIGEST_B.
        let rootfs_init = sample_rootfs_init();
        let err = runtime
            .rootfs_binder
            .bind_rootfs(&BindRootfsRequest {
                runtime: &runtime,
                box_options: &BoxOptions::default(),
                start_options: Some(&ContainerStartOptions {
                    rootfs: Some(RootfsSpec::Image(fallback_digest_ref)),
                    ..Default::default()
                }),
                prepared: &prepared,
                rootfs_init: Some(&rootfs_init),
            })
            .await
            .expect_err("Stage 2 requesting fallback digest must be rejected");
        assert!(matches!(err, BoxliteError::Unsupported(_)));
    }

    #[tokio::test]
    async fn reuse_rootfs_without_built_from_leaves_bound_identity_none() {
        use crate::runtime::layout::FsLayoutConfig;

        const MANIFEST_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";
        let config = br#"{"architecture":"amd64","os":"linux","config":{"Cmd":["legacy"]},"rootfs":{"type":"layers","diff_ids":[]}}"#;
        let digest_of = |bytes: &[u8]| format!("sha256:{}", hex::encode(Sha256::digest(bytes)));
        let config_digest = digest_of(config);
        let manifest = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": MANIFEST_TYPE,
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": config_digest,
                "size": config.len(),
            },
            "layers": [],
        })
        .to_string()
        .into_bytes();
        let manifest_digest = digest_of(&manifest);

        let host = registry_serving(vec![
            (
                "/v2/acme/app/manifests/v1".to_string(),
                200,
                MANIFEST_TYPE,
                manifest.clone(),
            ),
            (
                format!("/v2/acme/app/manifests/{manifest_digest}"),
                200,
                MANIFEST_TYPE,
                manifest,
            ),
            (
                format!("/v2/acme/app/blobs/{config_digest}"),
                200,
                "application/json",
                config.to_vec(),
            ),
        ])
        .await;

        let tmp = tempfile::tempdir().unwrap();
        let runtime = make_runtime(&tmp.path().join("rt"), vec![ImageRegistry::http(&host)]);
        let image_ref = format!("{host}/acme/app:v1");

        let layout = BoxFilesystemLayout::new(
            tmp.path().join("box"),
            FsLayoutConfig::without_bind_mount(),
            false,
        );
        let disk_path = layout.disk_path();
        std::fs::create_dir_all(disk_path.parent().unwrap()).unwrap();
        std::fs::write(&disk_path, b"legacy qcow2 without built_from").unwrap();

        let rootfs_spec = RootfsSpec::Image(image_ref.clone());
        let prepared = runtime
            .rootfs_binder
            .prepare_vm_rootfs(&VmRootfsRequest {
                rootfs_spec: &rootfs_spec,
                runtime: &runtime,
                layout: &layout,
                reuse_rootfs: true,
                disk_size_gb: None,
                built_from: None,
            })
            .await
            .expect("restart without built_from should succeed");

        assert!(
            prepared.bound_identity.is_none(),
            "legacy restart without built_from must leave bound_identity as None, got: {:?}",
            prepared.bound_identity
        );

        let rootfs_init = sample_rootfs_init();

        // Normal restart (start_options.rootfs = None) must succeed even when bound_identity is None.
        let bound = runtime
            .rootfs_binder
            .bind_rootfs(&BindRootfsRequest {
                runtime: &runtime,
                box_options: &BoxOptions {
                    rootfs: rootfs_spec.clone(),
                    ..Default::default()
                },
                start_options: None,
                prepared: &prepared,
                rootfs_init: Some(&rootfs_init),
            })
            .await
            .expect("restart with start_options.rootfs=None must succeed");
        assert!(bound.newly_attached_disk.is_none());

        // Explicit start_options.rootfs = Some(...) must be rejected with Unsupported.
        let err = runtime
            .rootfs_binder
            .bind_rootfs(&BindRootfsRequest {
                runtime: &runtime,
                box_options: &BoxOptions {
                    rootfs: rootfs_spec,
                    ..Default::default()
                },
                start_options: Some(&ContainerStartOptions {
                    rootfs: Some(RootfsSpec::Image(image_ref)),
                    ..Default::default()
                }),
                prepared: &prepared,
                rootfs_init: Some(&rootfs_init),
            })
            .await
            .expect_err(
                "explicit start_options.rootfs must be rejected when bound_identity is None",
            );
        assert!(
            matches!(err, BoxliteError::Unsupported(_)),
            "expected Unsupported, got: {err:?}"
        );
    }
}
