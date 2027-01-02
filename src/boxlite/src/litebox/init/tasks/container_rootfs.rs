//! Task: Container rootfs preparation.
//!
//! Pulls container image and prepares container rootfs:
//! - Disk-based: Creates ext4 disk image from merged layers (fast boot)
//! - Overlayfs: Extracts layers for guest-side overlayfs (flexible)
//!
//! For restart (reuse_rootfs=true), opens existing COW disk instead of creating new.

use super::{InitCtx, log_task_error, task_start};
use crate::disk::{BackingFormat, Disk, DiskFormat, Qcow2Helper};
use crate::images::{ContainerImageConfig, ImageDiskManager, ImageManager, ResolvedImage};
use crate::litebox::init::types::{
    ContainerBaseDisk, ContainerRootfsPrepResult, USE_DISK_ROOTFS, USE_OVERLAYFS,
};
use crate::pipeline::PipelineTask;
use crate::runtime::layout::BoxFilesystemLayout;
use crate::runtime::options::RootfsSpec;
use crate::runtime::rt_impl::SharedRuntimeImpl;
use async_trait::async_trait;
use boxlite_shared::errors::{BoxliteError, BoxliteResult};

pub struct ContainerRootfsTask;

#[async_trait]
impl PipelineTask<InitCtx> for ContainerRootfsTask {
    async fn run(self: Box<Self>, ctx: InitCtx) -> BoxliteResult<()> {
        let task_name = self.name();
        let box_id = task_start(&ctx, task_name).await;

        let (
            rootfs_spec,
            env,
            runtime,
            layout,
            reuse_rootfs,
            disk_size_gb,
            entrypoint_override,
            cmd_override,
            user_override,
            working_dir_override,
            built_from,
            defer_cow_disk,
        ) = {
            let ctx = ctx.lock().await;
            let layout = ctx
                .layout
                .clone()
                .ok_or_else(|| BoxliteError::Internal("filesystem task must run first".into()))?;
            let mut env = ctx.config.options.env.clone();
            // Inject secret placeholder env vars (e.g., BOXLITE_SECRET_OPENAI=<BOXLITE_SECRET:openai>).
            // The MITM proxy injects real values into request headers on the host.
            env.extend(ctx.config.options.secrets.iter().map(|s| s.env_pair()));

            let defer_cow_disk = super::snapshot_template::app_snapshot_preflight_eligible(&ctx);

            (
                ctx.config.options.rootfs.clone(),
                env,
                ctx.runtime.clone(),
                layout,
                ctx.reuse_rootfs,
                ctx.config.options.disk_size_gb,
                ctx.config.options.entrypoint.clone(),
                ctx.config.options.cmd.clone(),
                ctx.config.options.user.clone(),
                ctx.config.options.working_dir.clone(),
                ctx.built_from.clone(),
                defer_cow_disk,
            )
        };

        let (container_image_config, disk, base_disk, resolved_image) = run_container_rootfs(
            &ctx,
            &rootfs_spec,
            &env,
            &runtime,
            &layout,
            reuse_rootfs,
            disk_size_gb,
            entrypoint_override.as_deref(),
            cmd_override.as_deref(),
            user_override.as_deref(),
            working_dir_override.as_deref(),
            built_from.as_ref(),
            defer_cow_disk,
        )
        .await
        .inspect_err(|e| log_task_error(&box_id, task_name, e))?;

        let disk_published = !reuse_rootfs && disk.is_some();
        let persisted_resolved_image = resolved_image.clone();
        {
            let mut ctx = ctx.lock().await;
            apply_container_rootfs_outputs(
                &mut ctx,
                container_image_config,
                disk,
                base_disk,
                resolved_image,
                disk_published,
                reuse_rootfs,
            );
        }

        // Persist rootfs_initialized (and resolved_image for registry images)
        // immediately after atomic disk publish so retries reuse the
        // initialized disk even after a SIGKILL or a local RootfsPath failure
        // before mark_started().
        if disk_published {
            persist_rootfs_initialized(&runtime, &box_id, persisted_resolved_image)
                .await
                .inspect_err(|e| log_task_error(&box_id, task_name, e))?;
        }

        Ok(())
    }

    fn name(&self) -> &str {
        "container_rootfs_prep"
    }
}

fn apply_container_rootfs_outputs(
    ctx: &mut crate::litebox::init::types::InitPipelineContext,
    container_image_config: ContainerImageConfig,
    disk: Option<Disk>,
    base_disk: Option<ContainerBaseDisk>,
    resolved_image: Option<ResolvedImage>,
    disk_published: bool,
    reuse_rootfs: bool,
) {
    ctx.container_image_config = Some(container_image_config);
    ctx.container_disk = disk;
    ctx.container_base_disk = base_disk;
    if disk_published {
        ctx.guard.mark_rootfs_initialized();
    }
    if disk_published || reuse_rootfs {
        ctx.guard.set_resolved_image(resolved_image.clone());
    }
    ctx.resolved_image = resolved_image;
}

/// Pull image and prepare rootfs, then create or reuse COW disk.
#[allow(clippy::too_many_arguments)]
async fn run_container_rootfs(
    ctx: &InitCtx,
    rootfs_spec: &RootfsSpec,
    env: &[(String, String)],
    runtime: &SharedRuntimeImpl,
    layout: &BoxFilesystemLayout,
    reuse_rootfs: bool,
    disk_size_gb: Option<u64>,
    entrypoint_override: Option<&[String]>,
    cmd_override: Option<&[String]>,
    user_override: Option<&str>,
    working_dir_override: Option<&str>,
    built_from: Option<&ResolvedImage>,
    defer_cow_disk: bool,
) -> BoxliteResult<(
    ContainerImageConfig,
    Option<Disk>,
    Option<ContainerBaseDisk>,
    Option<ResolvedImage>,
)> {
    let disk_path = layout.disk_path();

    // For restart, reuse existing COW disk
    if reuse_rootfs {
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

        let disk = Disk::new(disk_path.clone(), DiskFormat::Qcow2, true);

        // Load container config
        let image = match rootfs_spec {
            RootfsSpec::Image(r) => {
                image_for_restart(&runtime.image_manager, r, built_from).await?
            }
            RootfsSpec::RootfsPath(path) => {
                let bundle_dir = std::path::Path::new(path);

                if !bundle_dir.exists() {
                    return Err(BoxliteError::Storage(format!(
                        "Rootfs path does not exist: {}",
                        path
                    )));
                }

                runtime
                    .image_manager
                    .load_from_local(bundle_dir.to_path_buf(), format!("local:{}", path))
                    .await?
            }
            RootfsSpec::Checkpoint(_) => return Err(checkpoint_unsupported()),
        };
        let image_config = image.load_config_shared().await?;
        let mut container_image_config = ContainerImageConfig::from_oci_config(&image_config)?;
        if !env.is_empty() {
            container_image_config.merge_env(env.to_vec());
        }
        apply_user_overrides(
            &mut container_image_config,
            entrypoint_override,
            cmd_override,
            user_override,
            working_dir_override,
        );

        return Ok((
            container_image_config,
            Some(disk),
            None,
            resolved_image_of(rootfs_spec, reuse_rootfs, &image),
        ));
    }

    // Fresh start: pull or load image
    let image = match rootfs_spec {
        RootfsSpec::Image(r) => image_for_new_disk(&runtime.image_manager, r).await?,
        RootfsSpec::RootfsPath(path) => {
            let bundle_dir = std::path::Path::new(path);

            if !bundle_dir.exists() {
                return Err(BoxliteError::Storage(format!(
                    "Rootfs path does not exist: {}",
                    path
                )));
            }

            runtime
                .image_manager
                .load_from_local(bundle_dir.to_path_buf(), format!("local:{}", path))
                .await?
        }
        RootfsSpec::Checkpoint(_) => return Err(checkpoint_unsupported()),
    };

    // Prepare rootfs from image
    let rootfs_result = if USE_DISK_ROOTFS {
        prepare_disk_rootfs(&runtime.image_disk_mgr, &image).await?
    } else if USE_OVERLAYFS {
        prepare_overlayfs_layers(&image).await?
    } else {
        return Err(BoxliteError::Storage(
            "Merged rootfs not supported. Use overlayfs or disk rootfs.".into(),
        ));
    };

    let image_config = image.load_config_shared().await?;
    let template_image_config = ContainerImageConfig::from_oci_config(&image_config)?;
    let mut container_image_config = template_image_config.clone();

    if !env.is_empty() {
        container_image_config.merge_env(env.to_vec());
    }
    apply_user_overrides(
        &mut container_image_config,
        entrypoint_override,
        cmd_override,
        user_override,
        working_dir_override,
    );

    let resolved_image = resolved_image_of(rootfs_spec, reuse_rootfs, &image);
    if defer_cow_disk
        && let ContainerRootfsPrepResult::DiskImage {
            base_disk_path,
            disk_size,
        } = rootfs_result
    {
        let disk_virtual_size = target_disk_size(disk_size, disk_size_gb);
        return Ok((
            container_image_config,
            None,
            Some(ContainerBaseDisk {
                base_disk_path,
                disk_virtual_size,
                image_manifest_digest: image.manifest_digest().to_string(),
                resolved_image: resolved_image.clone(),
                template_image_config,
            }),
            resolved_image,
        ));
    }

    let layout_clone = layout.clone();
    let dependencies = runtime.base_disk_mgr.dependencies().clone();
    let span = tracing::Span::current();
    // Hold `InitCtx` across staged COW disk creation and atomic publish so
    // direct cancellation cannot release `op_lock` before the blocking write
    // finishes; dropping the temp disk on stage failure leaves the target path
    // untouched. Record `rootfs_initialized` and `resolved_image` on `guard`
    // immediately after publish.
    let ctx_guard = std::sync::Arc::clone(ctx);
    let resolved_for_guard = resolved_image.clone();
    let disk = tokio::task::spawn_blocking(move || {
        let staged = span.in_scope(|| {
            stage_cow_disk_tracked(&rootfs_result, &layout_clone, disk_size_gb, &dependencies)
        })?;
        let disk = staged.publish()?;
        {
            let mut guard_ctx = ctx_guard.blocking_lock();
            guard_ctx.guard.mark_rootfs_initialized();
            guard_ctx.guard.set_resolved_image(resolved_for_guard);
        }
        drop(ctx_guard);
        Ok::<_, BoxliteError>(disk)
    })
    .await
    .map_err(|e| BoxliteError::Internal(format!("COW disk creation task failed: {e}")))??;

    Ok((container_image_config, Some(disk), None, resolved_image))
}

pub(super) async fn persist_rootfs_initialized(
    runtime: &SharedRuntimeImpl,
    box_id: &crate::runtime::id::BoxID,
    resolved_image: Option<ResolvedImage>,
) -> BoxliteResult<()> {
    let runtime = runtime.clone();
    let box_id = box_id.clone();
    tokio::task::spawn_blocking(move || {
        runtime
            .box_manager
            .mark_rootfs_initialized(&box_id, resolved_image.as_ref())
    })
    .await
    .map_err(|e| BoxliteError::Database(format!("rootfs initialization persist failed: {e}")))?
}

struct StagedCowDisk {
    temp_disk: Disk,
    cow_disk_path: std::path::PathBuf,
    base_disk_path: std::path::PathBuf,
    target_disk_size: u64,
    dependencies: Option<crate::db::BackingDependencyStore>,
    backing_intent: Option<crate::db::BackingIntent>,
}

impl StagedCowDisk {
    fn cancel_intent_after_temp_cleanup(&self) {
        let (Some(dependencies), Some(intent)) = (&self.dependencies, self.backing_intent) else {
            return;
        };
        let temp_path = self.temp_disk.path();
        match std::fs::remove_file(temp_path) {
            Ok(()) => {
                let _ = dependencies.cancel(intent);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let _ = dependencies.cancel(intent);
            }
            Err(error) => tracing::warn!(
                path = %temp_path.display(),
                %error,
                "Keeping rootfs backing intent after failed disk cleanup"
            ),
        }
    }

    fn publish(self) -> BoxliteResult<Disk> {
        let temp_path = self.temp_disk.path().to_path_buf();
        if let Err(error) = std::fs::File::open(&temp_path).and_then(|file| file.sync_all()) {
            self.cancel_intent_after_temp_cleanup();
            return Err(BoxliteError::Storage(format!(
                "Failed to sync staged COW disk {}: {}",
                temp_path.display(),
                error
            )));
        }
        if let Err(error) = std::fs::rename(&temp_path, &self.cow_disk_path) {
            self.cancel_intent_after_temp_cleanup();
            return Err(BoxliteError::Storage(format!(
                "Failed to replace COW disk {} from {}: {}",
                self.cow_disk_path.display(),
                temp_path.display(),
                error
            )));
        }

        // Keep the COW disk across box restarts; delete it only when the box is removed.
        let _ = self.temp_disk.leak(); // Already moved to cow_disk_path
        if let Some(parent) = self.cow_disk_path.parent() {
            std::fs::File::open(parent)
                .and_then(|dir| dir.sync_all())
                .map_err(|e| {
                    BoxliteError::Storage(format!(
                        "Failed to sync COW disk directory {}: {}",
                        parent.display(),
                        e
                    ))
                })?;
        }
        if let (Some(dependencies), Some(intent)) = (&self.dependencies, self.backing_intent) {
            dependencies.commit(intent)?;
        }
        let disk = Disk::new(self.cow_disk_path.clone(), DiskFormat::Qcow2, true); // persistent=true

        tracing::info!(
            cow_disk = %self.cow_disk_path.display(),
            base_disk = %self.base_disk_path.display(),
            virtual_size_mb = self.target_disk_size / (1024 * 1024),
            "Created container rootfs COW overlay (persistent)"
        );

        Ok(disk)
    }
}

/// Stage a temporary COW disk from the base rootfs without replacing the target path.
///
/// # Arguments
/// * `rootfs_result` - Result of rootfs preparation (disk image or layers)
/// * `layout` - Box filesystem layout for disk paths
/// * `disk_size_gb` - Optional user-specified disk size in GB. If set, the COW disk
///   will have this virtual size (or the base disk size, whichever is larger).
pub(crate) fn target_disk_size(base_disk_size: u64, disk_size_gb: Option<u64>) -> u64 {
    if let Some(size_gb) = disk_size_gb {
        let user_size_bytes = size_gb * 1024 * 1024 * 1024;
        std::cmp::max(user_size_bytes, base_disk_size)
    } else {
        base_disk_size
    }
}

fn stage_cow_disk(
    rootfs_result: &ContainerRootfsPrepResult,
    layout: &crate::runtime::layout::BoxFilesystemLayout,
    disk_size_gb: Option<u64>,
) -> BoxliteResult<StagedCowDisk> {
    stage_cow_disk_impl(rootfs_result, layout, disk_size_gb, None)
}

fn stage_cow_disk_tracked(
    rootfs_result: &ContainerRootfsPrepResult,
    layout: &crate::runtime::layout::BoxFilesystemLayout,
    disk_size_gb: Option<u64>,
    dependencies: &crate::db::BackingDependencyStore,
) -> BoxliteResult<StagedCowDisk> {
    stage_cow_disk_impl(rootfs_result, layout, disk_size_gb, Some(dependencies))
}

fn stage_cow_disk_impl(
    rootfs_result: &ContainerRootfsPrepResult,
    layout: &crate::runtime::layout::BoxFilesystemLayout,
    disk_size_gb: Option<u64>,
    dependencies: Option<&crate::db::BackingDependencyStore>,
) -> BoxliteResult<StagedCowDisk> {
    match rootfs_result {
        ContainerRootfsPrepResult::DiskImage {
            base_disk_path,
            disk_size: base_disk_size,
        } => {
            // Calculate target disk size: use max of user-specified size and base disk size
            let target_disk_size = target_disk_size(*base_disk_size, disk_size_gb);

            let cow_disk_path = layout.disk_path();
            let temp_path = temp_cow_disk_path(&cow_disk_path)?;
            let backing_intent = dependencies
                .map(|dependencies| dependencies.begin_for_new_disk(&cow_disk_path, base_disk_path))
                .transpose()?;
            let temp_disk = match Qcow2Helper::create_cow_child_disk_unsynced(
                base_disk_path,
                BackingFormat::Raw,
                &temp_path,
                target_disk_size,
            ) {
                Ok(disk) => disk,
                Err(error) => {
                    let removed = match std::fs::remove_file(&temp_path) {
                        Ok(()) => true,
                        Err(cleanup_error)
                            if cleanup_error.kind() == std::io::ErrorKind::NotFound =>
                        {
                            true
                        }
                        Err(cleanup_error) => {
                            tracing::warn!(
                                path = %temp_path.display(),
                                %cleanup_error,
                                "Keeping rootfs backing intent after failed disk cleanup"
                            );
                            false
                        }
                    };
                    if removed
                        && let (Some(dependencies), Some(intent)) = (dependencies, backing_intent)
                    {
                        let _ = dependencies.cancel(intent);
                    }
                    return Err(error);
                }
            };

            Ok(StagedCowDisk {
                temp_disk,
                cow_disk_path,
                base_disk_path: base_disk_path.clone(),
                target_disk_size,
                dependencies: dependencies.cloned(),
                backing_intent,
            })
        }
        ContainerRootfsPrepResult::Layers { .. } => Err(BoxliteError::Internal(
            "Layers mode requires overlayfs - disk creation not applicable".into(),
        )),
        ContainerRootfsPrepResult::Merged(_) => {
            Err(BoxliteError::Internal("Merged mode not supported".into()))
        }
    }
}

#[cfg(test)]
fn create_cow_disk(
    rootfs_result: &ContainerRootfsPrepResult,
    layout: &crate::runtime::layout::BoxFilesystemLayout,
    disk_size_gb: Option<u64>,
) -> BoxliteResult<Disk> {
    stage_cow_disk(rootfs_result, layout, disk_size_gb)?.publish()
}

fn temp_cow_disk_path(cow_disk_path: &std::path::Path) -> BoxliteResult<std::path::PathBuf> {
    let parent = cow_disk_path.parent().ok_or_else(|| {
        BoxliteError::Storage(format!(
            "COW disk path has no parent directory: {}",
            cow_disk_path.display()
        ))
    })?;
    let file_name = cow_disk_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            BoxliteError::Storage(format!(
                "Invalid COW disk file name: {}",
                cow_disk_path.display()
            ))
        })?;
    Ok(parent.join(format!(
        ".{file_name}.rebuild-{}.tmp",
        uuid::Uuid::new_v4().simple()
    )))
}

/// Apply entrypoint, CMD, user, and working directory overrides to the
/// container's init process configuration.
fn apply_user_overrides(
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
pub(crate) async fn image_for_new_disk(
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
async fn image_for_restart(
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
pub(crate) fn pinned_ref(image_ref: &str, digest: &str) -> String {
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
fn names_one_build(image_ref: &str) -> bool {
    image_ref
        .parse::<oci_client::Reference>()
        .is_ok_and(|reference| reference.digest().is_some())
}

/// What to record about the image this start read, if anything.
fn resolved_image_of(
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
fn checkpoint_unsupported() -> BoxliteError {
    BoxliteError::Unsupported(crate::runtime::checkpoints::UNSUPPORTED_ON_LOCAL.into())
}

fn records_resolved_image(rootfs_spec: &RootfsSpec, reuse_rootfs: bool) -> bool {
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
async fn prepare_disk_rootfs(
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
    use super::super::snapshot_template::app_snapshot_preflight_eligible_core;
    use super::{
        apply_user_overrides, image_for_new_disk, image_for_restart, names_one_build, pinned_ref,
        records_resolved_image, run_container_rootfs,
    };
    use crate::db::Database;
    use crate::images::test_support::{registry_answering, registry_serving, seed_cached_build};
    use crate::images::{ContainerImageConfig, ImageManager, ResolvedImage};
    use crate::runtime::layout::{BoxFilesystemLayout, FsLayoutConfig};
    use crate::runtime::options::{BoxliteOptions, ImageRegistry, RootfsSpec};
    use crate::runtime::rt_impl::RuntimeImpl;
    use sha2::{Digest, Sha256};

    const DIGEST: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const FIRST: &str = "sha256:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee0";
    const NEWER: &str = "sha256:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee1";

    #[test]
    fn entrypoint_and_cmd_overrides_resolve_image_defaults() {
        let strings = |args: &[&str]| {
            args.iter()
                .map(|arg| (*arg).to_string())
                .collect::<Vec<_>>()
        };
        let cases = [
            (None, None, vec!["image-init", "sleep", "infinity"]),
            (None, Some(vec!["--help"]), vec!["image-init", "--help"]),
            (
                Some(vec!["python3", "-m", "http.server"]),
                None,
                vec!["python3", "-m", "http.server"],
            ),
            (
                Some(vec!["python3"]),
                Some(vec!["--version"]),
                vec!["python3", "--version"],
            ),
            (Some(vec!["python3"]), Some(vec![]), vec!["python3"]),
            (None, Some(vec![]), vec!["image-init", "sleep", "infinity"]),
            (Some(vec![]), None, vec!["sleep", "infinity"]),
            (
                Some(vec![]),
                Some(vec!["echo", "hello"]),
                vec!["echo", "hello"],
            ),
            (Some(vec![]), Some(vec![]), vec!["sleep", "infinity"]),
        ];

        for image_has_entrypoint in [false, true] {
            for (entrypoint, cmd, expected) in &cases {
                let mut config = ContainerImageConfig {
                    entrypoint: if image_has_entrypoint {
                        strings(&["image-init"])
                    } else {
                        vec![]
                    },
                    cmd: strings(&["sleep", "infinity"]),
                    ..Default::default()
                };
                let entrypoint = entrypoint.as_deref().map(strings);
                let cmd = cmd.as_deref().map(strings);
                let expected = if !image_has_entrypoint && entrypoint.is_none() {
                    &expected[1..]
                } else {
                    expected.as_slice()
                };

                apply_user_overrides(
                    &mut config,
                    entrypoint.as_deref(),
                    cmd.as_deref(),
                    None,
                    None,
                );

                assert_eq!(
                    config.final_cmd(),
                    expected,
                    "image_has_entrypoint={image_has_entrypoint}, entrypoint={entrypoint:?}, cmd={cmd:?}"
                );
            }
        }
    }

    /// An image manager whose one registry answers 404 to everything, so any
    /// pull that asks it fails and only the cache can answer.
    async fn images_behind_a_404() -> (tempfile::TempDir, ImageManager, String) {
        let host = registry_answering(404).await;
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("test.db")).unwrap();
        let images = ImageManager::new(
            dir.path().join("images"),
            db,
            vec![ImageRegistry::http(&host)],
            None,
        )
        .unwrap();
        (dir, images, host)
    }

    fn recorded(digest: &str) -> ResolvedImage {
        ResolvedImage {
            manifest_digest: digest.to_string(),
            total_layer_size: 0,
        }
    }

    /// The cache may hold the tag, but a new disk still asks the registry.
    #[tokio::test]
    async fn a_new_disk_from_a_tag_asks_the_registry() {
        let (_dir, images, host) = images_behind_a_404().await;
        let tag = format!("{host}/acme/app:v1");
        seed_cached_build(&images, &tag, FIRST).await;

        let answer = image_for_new_disk(&images, &tag).await;

        assert!(answer.is_err(), "the registry's 404 must reach the caller");
    }

    #[tokio::test]
    async fn new_disk_refreshes_mutable_tag_and_uses_cache_for_digest() {
        let (_dir, images, host) = images_behind_a_404().await;
        let tag = format!("{host}/acme/app:v1");
        seed_cached_build(&images, &tag, FIRST).await;

        let refreshed = image_for_new_disk(&images, &tag).await;
        assert!(
            refreshed.is_err(),
            "new disks must refresh mutable tags from the registry even when cached"
        );

        let pinned = format!("{host}/acme/app@{FIRST}");
        seed_cached_build(&images, &pinned, FIRST).await;
        let cached = image_for_new_disk(&images, &pinned).await.unwrap();
        assert_eq!(cached.manifest_digest(), FIRST);
    }

    #[tokio::test]
    async fn app_snapshot_cache_eligibility_requires_all_core_preconditions() {
        use crate::runtime::app_snapshot::{AppSnapshotConfig, AppSnapshotProfile};
        use crate::runtime::constants::vm_defaults;

        let home = tempfile::tempdir().unwrap();
        let runtime = RuntimeImpl::new_for_test_with_app_snapshots(
            BoxliteOptions {
                home_dir: home.path().join("runtime"),
                image_registries: vec![],
                ..Default::default()
            },
            Some(AppSnapshotConfig {
                enabled: true,
                dir: None,
                profiles: vec![AppSnapshotProfile {
                    image: "alpine:latest".into(),
                    cpus: f64::from(vm_defaults::DEFAULT_CPUS),
                    memory_mib: vm_defaults::DEFAULT_MEMORY_MIB,
                    disk_size_gb: None,
                    max_cpus: None,
                    boot_memory_limit_mib: None,
                    network_enabled: false,
                    nested_virtualization: false,
                    warmup_cmd: None,
                    warmup_timeout_secs: None,
                }],
                ..Default::default()
            }),
        )
        .unwrap();
        let layout = BoxFilesystemLayout::new(
            home.path().join("box"),
            FsLayoutConfig::without_bind_mount(),
            false,
        );
        let base_ctx = || {
            let mut ctx = crate::litebox::init::types::InitPipelineContext::new(
                crate::litebox::config::BoxConfig {
                    id: crate::runtime::id::BoxIDMint::mint(),
                    name: None,
                    created_at: chrono::Utc::now(),
                    container: crate::litebox::config::ContainerRuntimeConfig {
                        id: crate::runtime::types::ContainerID::new(),
                    },
                    options: crate::runtime::options::BoxOptions {
                        rootfs: RootfsSpec::Image("alpine:latest".into()),
                        network: crate::runtime::options::NetworkSpec::Disabled,
                        inbound_network: crate::runtime::options::NetworkSpec::Disabled,
                        ..Default::default()
                    },
                    engine_kind: crate::vmm::VmmKind::Native,
                    box_home: layout.root().to_path_buf(),
                },
                runtime.clone(),
                false,
                false,
                None,
            );
            ctx.auto_start = true;
            ctx.guard.disarm();
            ctx
        };

        let eligible = base_ctx();
        assert!(app_snapshot_preflight_eligible_core(&eligible));

        let mut skip_snap = base_ctx();
        skip_snap.skip_app_snapshot = true;
        assert!(!app_snapshot_preflight_eligible_core(&skip_snap));

        let mut reuse_rootfs = base_ctx();
        reuse_rootfs.reuse_rootfs = true;
        assert!(!app_snapshot_preflight_eligible_core(&reuse_rootfs));

        let mut libkrun = base_ctx();
        libkrun.config.engine_kind = crate::vmm::VmmKind::Libkrun;
        assert!(!app_snapshot_preflight_eligible_core(&libkrun));

        let mut no_auto_start = base_ctx();
        no_auto_start.auto_start = false;
        assert!(!app_snapshot_preflight_eligible_core(&no_auto_start));

        let mut with_max_cpus = base_ctx();
        with_max_cpus.config.options.max_cpus = Some(4);
        assert!(!app_snapshot_preflight_eligible_core(&with_max_cpus));

        let mut with_boot_mem_limit = base_ctx();
        with_boot_mem_limit
            .config
            .options
            .advanced
            .boot_memory_limit_mib = Some(2048);
        assert!(!app_snapshot_preflight_eligible_core(&with_boot_mem_limit));

        let mut with_checkpoint = base_ctx();
        with_checkpoint.checkpoint_restore = true;
        assert!(!app_snapshot_preflight_eligible_core(&with_checkpoint));

        let mut with_nested = base_ctx();
        with_nested.config.options.advanced.nested_virtualization = true;
        assert!(
            !app_snapshot_preflight_eligible_core(&with_nested),
            "nested box must not match non-nested profile"
        );
        let nested_home = tempfile::tempdir().unwrap();
        let nested_runtime = RuntimeImpl::new_for_test_with_app_snapshots(
            BoxliteOptions {
                home_dir: nested_home.path().join("runtime"),
                image_registries: vec![],
                ..Default::default()
            },
            Some(AppSnapshotConfig {
                enabled: true,
                dir: None,
                profiles: vec![AppSnapshotProfile {
                    image: "alpine:latest".into(),
                    cpus: f64::from(vm_defaults::DEFAULT_CPUS),
                    memory_mib: vm_defaults::DEFAULT_MEMORY_MIB,
                    disk_size_gb: None,
                    max_cpus: None,
                    boot_memory_limit_mib: None,
                    network_enabled: false,
                    nested_virtualization: true,
                    warmup_cmd: None,
                    warmup_timeout_secs: None,
                }],
                ..Default::default()
            }),
        )
        .unwrap();
        let mut nested_ctx = base_ctx();
        nested_ctx.runtime = std::sync::Arc::clone(&nested_runtime);
        assert!(
            !app_snapshot_preflight_eligible_core(&nested_ctx),
            "non-nested box must not match nested profile"
        );
        nested_ctx.config.options.advanced.nested_virtualization = true;
        assert!(
            app_snapshot_preflight_eligible_core(&nested_ctx),
            "nested box must pass preflight when matching nested profile"
        );

        // Same-repo `@sha256:` pinned request passes preflight for a tag profile.
        let mut pinned_same_repo = base_ctx();
        pinned_same_repo.config.options.rootfs = RootfsSpec::Image(
            "docker.io/library/alpine@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
        );
        assert!(app_snapshot_preflight_eligible_core(&pinned_same_repo));

        let mut pinned_other_repo = base_ctx();
        pinned_other_repo.config.options.rootfs = RootfsSpec::Image(
            "docker.io/library/busybox@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
        );
        assert!(!app_snapshot_preflight_eligible_core(&pinned_other_repo));

        // BootLimits must match strictly: profile with None/None rejects Some(_),
        // while profile with matching limits passes preflight.
        let limits_home = tempfile::tempdir().unwrap();
        let limits_runtime = RuntimeImpl::new_for_test_with_app_snapshots(
            BoxliteOptions {
                home_dir: limits_home.path().join("runtime"),
                image_registries: vec![],
                ..Default::default()
            },
            Some(AppSnapshotConfig {
                enabled: true,
                dir: None,
                profiles: vec![AppSnapshotProfile {
                    image: "alpine:latest".into(),
                    cpus: f64::from(vm_defaults::DEFAULT_CPUS),
                    memory_mib: vm_defaults::DEFAULT_MEMORY_MIB,
                    disk_size_gb: None,
                    max_cpus: Some(4),
                    boot_memory_limit_mib: Some(2048),
                    network_enabled: false,
                    nested_virtualization: false,
                    warmup_cmd: None,
                    warmup_timeout_secs: None,
                }],
                ..Default::default()
            }),
        )
        .unwrap();
        let mut limits_ctx = base_ctx();
        limits_ctx.runtime = limits_runtime;
        assert!(!app_snapshot_preflight_eligible_core(&limits_ctx));
        limits_ctx.config.options.max_cpus = Some(4);
        limits_ctx.config.options.advanced.boot_memory_limit_mib = Some(2048);
        assert!(app_snapshot_preflight_eligible_core(&limits_ctx));

        let mut with_outbound = base_ctx();
        with_outbound.outbound_policy =
            Some(crate::runtime::options::OutboundNetworkConfig::default());
        assert!(app_snapshot_preflight_eligible_core(&with_outbound));

        let mut with_inbound = base_ctx();
        with_inbound.config.options.inbound_network =
            crate::runtime::options::NetworkSpec::Enabled { allow_net: vec![] };
        assert!(app_snapshot_preflight_eligible_core(&with_inbound));

        let mut with_env = base_ctx();
        with_env.config.options.env = vec![("BOXLITE_BOX_ID".into(), "box-123".into())];
        assert!(app_snapshot_preflight_eligible_core(&with_env));

        let mut with_port = base_ctx();
        with_port
            .config
            .options
            .ports
            .push(crate::runtime::options::PortSpec {
                host_port: Some(8080),
                guest_port: 80,
                protocol: crate::runtime::options::PortProtocol::Tcp,
                host_ip: None,
            });
        assert!(!app_snapshot_preflight_eligible_core(&with_port));

        let mut with_secret = base_ctx();
        with_secret
            .config
            .options
            .secrets
            .push(crate::runtime::options::Secret {
                name: "TOKEN".into(),
                hosts: vec!["example.com".into()],
                placeholder: "<BOXLITE_SECRET:TOKEN>".into(),
                value: "secret".into(),
                headers: None,
            });
        assert!(!app_snapshot_preflight_eligible_core(&with_secret));

        let mut with_volume = base_ctx();
        with_volume
            .config
            .options
            .volumes
            .push(crate::runtime::options::VolumeSpec {
                host_path: "/tmp".into(),
                guest_path: "/data".into(),
                read_only: false,
                ..Default::default()
            });
        assert!(app_snapshot_preflight_eligible_core(&with_volume));

        let mut with_mount = base_ctx();
        with_mount
            .config
            .options
            .mounts
            .push(crate::runtime::options::MountSpec::bind_mount(
                "/tmp", "/work",
            ));
        assert!(!app_snapshot_preflight_eligible_core(&with_mount));

        // Managed volume declaration stays rejected.
        let mut with_declared = base_ctx();
        let mut declared_cfg = with_declared.config.clone();
        declared_cfg
            .options
            .volumes
            .push(crate::runtime::options::VolumeSpec {
                managed_volume: Some("vol-1".into()),
                host_path: String::new(),
                guest_path: "/data".into(),
                read_only: false,
                sub_path: None,
                cloud_volume: false,
            });
        let declared_state = crate::runtime::types::BoxState::new();
        runtime
            .box_manager
            .add_box(&declared_cfg, &declared_state)
            .unwrap();
        let declared = runtime
            .box_manager
            .store()
            .mounts(declared_cfg.id.as_str())
            .unwrap();
        assert!(!declared.declarations.is_empty());
        with_declared.declared = Some(declared);
        assert!(!app_snapshot_preflight_eligible_core(&with_declared));

        // Creation-time plain host directory volume declaration (written to
        // `declarations` by `db/boxes/mounts.rs`) IS eligible.
        let plain_host_dir = home.path().join("plain-host-vol");
        std::fs::create_dir_all(&plain_host_dir).unwrap();
        let mut with_plain_declared = base_ctx();
        let plain_vol = crate::runtime::options::VolumeSpec {
            host_path: plain_host_dir.to_string_lossy().into_owned(),
            guest_path: "/workspace".into(),
            read_only: false,
            ..Default::default()
        };
        with_plain_declared.config.options.volumes.push(plain_vol);
        let plain_state = crate::runtime::types::BoxState::new();
        runtime
            .box_manager
            .add_box(&with_plain_declared.config, &plain_state)
            .unwrap();
        let plain_declared = runtime
            .box_manager
            .store()
            .mounts(with_plain_declared.config.id.as_str())
            .unwrap();
        assert!(plain_declared.declarations.contains_key("/workspace"));
        assert!(plain_declared.has_only_plain_creation_volumes());
        with_plain_declared.declared = Some(plain_declared);
        assert!(app_snapshot_preflight_eligible_core(&with_plain_declared));

        // Runtime-added mount change on top of plain volume is rejected.
        let mut with_runtime_change = base_ctx();
        let mut runtime_declared = runtime
            .box_manager
            .store()
            .mounts(with_plain_declared.config.id.as_str())
            .unwrap();
        runtime_declared.declare(crate::MountOptions {
            source: plain_host_dir.clone(),
            target: std::path::PathBuf::from("/extra"),
            read_only: true,
            managed_volume: None,
            sub_path: None,
        });
        assert!(!runtime_declared.has_only_plain_creation_volumes());
        with_runtime_change.declared = Some(runtime_declared);
        assert!(!app_snapshot_preflight_eligible_core(&with_runtime_change));

        // `sub_path` volume is rejected.
        let mut with_sub_path = base_ctx();
        with_sub_path
            .config
            .options
            .volumes
            .push(crate::runtime::options::VolumeSpec {
                host_path: plain_host_dir.to_string_lossy().into_owned(),
                guest_path: "/sub".into(),
                read_only: false,
                sub_path: Some("child".into()),
                ..Default::default()
            });
        assert!(!app_snapshot_preflight_eligible_core(&with_sub_path));

        // Cloud compatibility marker volume is rejected via both `VolumeSpec`
        // and `Mounts::has_only_plain_creation_volumes()`.
        let mut with_cloud = base_ctx();
        with_cloud
            .config
            .options
            .volumes
            .push(crate::runtime::options::VolumeSpec {
                host_path: plain_host_dir.to_string_lossy().into_owned(),
                guest_path: "/cloud".into(),
                read_only: false,
                managed_volume: Some(String::new()),
                cloud_volume: true,
                ..Default::default()
            });
        let cloud_state = crate::runtime::types::BoxState::new();
        runtime
            .box_manager
            .add_box(&with_cloud.config, &cloud_state)
            .unwrap();
        let cloud_declared = runtime
            .box_manager
            .store()
            .mounts(with_cloud.config.id.as_str())
            .unwrap();
        assert!(!cloud_declared.has_only_plain_creation_volumes());
        with_cloud.declared = Some(cloud_declared);
        assert!(!app_snapshot_preflight_eligible_core(&with_cloud));
    }

    #[tokio::test]
    async fn a_new_disk_from_a_digest_is_answered_from_the_cache() {
        let (_dir, images, host) = images_behind_a_404().await;
        let pinned = format!("{host}/acme/app@{FIRST}");
        seed_cached_build(&images, &pinned, FIRST).await;

        let image = image_for_new_disk(&images, &pinned).await.unwrap();

        assert_eq!(image.manifest_digest(), FIRST);
    }

    /// The tag's entry names another build; the restart reads its own.
    #[tokio::test]
    async fn a_restart_reads_the_build_its_disk_was_made_from() {
        let (_dir, images, host) = images_behind_a_404().await;
        let tag = format!("{host}/acme/app:v1");
        seed_cached_build(&images, &tag, FIRST).await;
        seed_cached_build(&images, &format!("{host}/acme/app@{NEWER}"), NEWER).await;

        let image = image_for_restart(&images, &tag, Some(&recorded(NEWER)))
            .await
            .unwrap();

        assert_eq!(image.manifest_digest(), NEWER);
    }

    #[tokio::test]
    async fn an_old_box_with_a_cold_cache_repulls_its_digest_at_the_saved_endpoint() {
        const MANIFEST_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";
        let config = br#"{"architecture":"amd64","os":"linux","config":{"Cmd":["saved-build"]},"rootfs":{"type":"layers","diff_ids":[]}}"#;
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
        let digest = digest_of(&manifest);

        // The fixture serves only the recorded digest under the saved path.
        for repository in [
            "team/app",
            "0aaa0000-0000-4000-8000-000000000001/ghcr.io/team/app",
        ] {
            let host = registry_serving(vec![
                (
                    format!("/v2/{repository}/manifests/{digest}"),
                    200,
                    MANIFEST_TYPE,
                    manifest.clone(),
                ),
                (
                    format!("/v2/{repository}/blobs/{config_digest}"),
                    200,
                    "application/json",
                    config.to_vec(),
                ),
            ])
            .await;
            let home = tempfile::tempdir().unwrap();
            let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
                home_dir: home.path().join("runtime"),
                image_registries: vec![ImageRegistry::http(&host)],
                ..Default::default()
            })
            .unwrap();
            let layout = BoxFilesystemLayout::new(
                home.path().join("box"),
                FsLayoutConfig::without_bind_mount(),
                false,
            );
            let disk_path = layout.disk_path();
            std::fs::create_dir_all(disk_path.parent().unwrap()).unwrap();
            std::fs::write(&disk_path, b"existing disk").unwrap();

            let mut test_ctx = crate::litebox::init::types::InitPipelineContext::new(
                crate::litebox::config::BoxConfig {
                    id: crate::runtime::id::BoxIDMint::mint(),
                    name: None,
                    created_at: chrono::Utc::now(),
                    container: crate::litebox::config::ContainerRuntimeConfig {
                        id: crate::runtime::types::ContainerID::new(),
                    },
                    options: crate::runtime::options::BoxOptions::default(),
                    engine_kind: crate::vmm::VmmKind::Libkrun,
                    box_home: layout.root().to_path_buf(),
                },
                runtime.clone(),
                true,
                false,
                None,
            );
            test_ctx.guard.disarm();
            let test_ctx = std::sync::Arc::new(tokio::sync::Mutex::new(test_ctx));

            let (image_config, _disk, base_disk, build) = run_container_rootfs(
                &test_ctx,
                &RootfsSpec::Image(format!("{host}/{repository}:v1")),
                &[],
                &runtime,
                &layout,
                true,
                None,
                None,
                None,
                None,
                None,
                Some(&recorded(&digest)),
                false,
            )
            .await
            .unwrap_or_else(|err| panic!("{repository} did not recover: {err}"));

            assert_eq!(image_config.final_cmd(), ["saved-build"]);
            assert_eq!(std::fs::read(&disk_path).unwrap(), b"existing disk");
            assert!(base_disk.is_none());
            assert!(build.is_none());
        }
    }

    /// A recorded build this host can no longer read — gone from the cache,
    /// and the registry will not give it back — leaves the ref to answer.
    #[tokio::test]
    async fn a_restart_whose_build_cannot_be_read_reads_by_ref() {
        let (_dir, images, host) = images_behind_a_404().await;
        let tag = format!("{host}/acme/app:v1");
        seed_cached_build(&images, &tag, FIRST).await;

        let image = image_for_restart(&images, &tag, Some(&recorded(NEWER)))
            .await
            .unwrap();

        assert_eq!(image.manifest_digest(), FIRST);
    }

    /// An image named without a registry is found through the search
    /// registries, and its restart must read its own build there — not the
    /// build the repository's `latest` names in the same cache.
    #[tokio::test]
    async fn a_restart_through_a_search_registry_reads_its_own_build() {
        let host = registry_answering(404).await;
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("test.db")).unwrap();
        let images = ImageManager::new(
            dir.path().join("images"),
            db,
            vec![ImageRegistry::http(&host).with_search(true)],
            None,
        )
        .unwrap();
        let latest = "sha256:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee2";
        seed_cached_build(&images, &format!("{host}/library/app:v1"), FIRST).await;
        seed_cached_build(&images, &format!("{host}/library/app@{NEWER}"), NEWER).await;
        seed_cached_build(&images, &format!("{host}/library/app:latest"), latest).await;

        let image = image_for_restart(&images, "app:v1", Some(&recorded(NEWER)))
            .await
            .unwrap();

        assert_eq!(image.manifest_digest(), NEWER);
    }

    #[tokio::test]
    async fn a_restart_with_nothing_recorded_reads_by_ref() {
        let (_dir, images, host) = images_behind_a_404().await;
        let tag = format!("{host}/acme/app:v1");
        seed_cached_build(&images, &tag, FIRST).await;

        let image = image_for_restart(&images, &tag, None).await.unwrap();

        assert_eq!(image.manifest_digest(), FIRST);
    }

    /// A digest, with or without the tag it was read from, needs no registry.
    #[test]
    fn a_digest_names_one_build() {
        assert!(names_one_build(&format!("quay.io/acme/app@{DIGEST}")));
        assert!(names_one_build(&format!("quay.io/acme/app:v1@{DIGEST}")));
    }

    /// A tag, written or implied, may have moved since this host cached it.
    #[test]
    fn a_tag_does_not() {
        assert!(!names_one_build("quay.io/acme/app:v1"));
        assert!(!names_one_build("alpine"));
    }

    /// What a restart asks for: the same repository, at the recorded build.
    /// A registry port is not a tag, and an unqualified ref stays unqualified.
    #[test]
    fn a_restart_asks_for_the_recorded_build() {
        let already_pinned = format!("quay.io/acme/app:v1@sha256:{}", "f".repeat(64));
        for (image_ref, pinned) in [
            ("quay.io/acme/app:v1", format!("quay.io/acme/app@{DIGEST}")),
            ("quay.io/acme/app", format!("quay.io/acme/app@{DIGEST}")),
            (
                "127.0.0.1:25000/acme/app:v1",
                format!("127.0.0.1:25000/acme/app@{DIGEST}"),
            ),
            (
                "127.0.0.1:25000/acme/app",
                format!("127.0.0.1:25000/acme/app@{DIGEST}"),
            ),
            ("alpine:3.21", format!("alpine@{DIGEST}")),
            (
                already_pinned.as_str(),
                format!("quay.io/acme/app@{DIGEST}"),
            ),
        ] {
            assert_eq!(
                pinned_ref(image_ref, DIGEST),
                pinned,
                "image_ref={image_ref}"
            );
        }
    }

    #[test]
    fn the_start_that_builds_the_disk_records_what_it_pulled() {
        assert!(records_resolved_image(
            &RootfsSpec::Image("alpine:3.21".into()),
            false
        ));
    }

    /// A restart builds no disk, so what it reads says nothing about the build
    /// its disk was made from; that record stays the one the first start made.
    #[test]
    fn a_restart_records_nothing_because_it_built_nothing() {
        assert!(!records_resolved_image(
            &RootfsSpec::Image("alpine:3.21".into()),
            true
        ));
    }

    #[test]
    fn a_local_rootfs_names_nothing_a_registry_could_resolve() {
        assert!(!records_resolved_image(
            &RootfsSpec::RootfsPath("/tmp/bundle".into()),
            false
        ));
    }

    #[tokio::test]
    async fn deferred_rootfs_output_does_not_record_resolved_image_on_guard() {
        use super::apply_container_rootfs_outputs;
        use crate::litebox::config::{BoxConfig, ContainerRuntimeConfig};
        use crate::litebox::init::types::{ContainerBaseDisk, InitPipelineContext};
        use crate::litebox::state::BoxState;
        use crate::runtime::id::BoxIDMint;
        use crate::runtime::options::BoxOptions;
        use crate::runtime::types::ContainerID;
        use chrono::Utc;

        let home = tempfile::tempdir_in("/tmp").unwrap();
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: home.path().join("runtime"),
            image_registries: vec![],
            ..Default::default()
        })
        .unwrap();

        let box_id = BoxIDMint::mint();
        let config = BoxConfig {
            id: box_id.clone(),
            name: None,
            created_at: Utc::now(),
            container: ContainerRuntimeConfig {
                id: ContainerID::new(),
            },
            options: BoxOptions {
                rootfs: RootfsSpec::Image("alpine:latest".into()),
                ..Default::default()
            },
            engine_kind: crate::vmm::VmmKind::Native,
            box_home: home.path().join("box"),
        };
        let mut initial = BoxState::new();
        initial.resolved_image = Some(recorded(FIRST));
        runtime.box_manager.add_box(&config, &initial).unwrap();

        let mut ctx = InitPipelineContext::new(config, runtime.clone(), false, false, None);
        apply_container_rootfs_outputs(
            &mut ctx,
            ContainerImageConfig::default(),
            None,
            Some(ContainerBaseDisk {
                base_disk_path: home.path().join("base.ext4"),
                disk_virtual_size: 4096,
                image_manifest_digest: NEWER.to_string(),
                resolved_image: Some(recorded(NEWER)),
                template_image_config: ContainerImageConfig::default(),
            }),
            Some(recorded(NEWER)),
            false,
            false,
        );
        assert_eq!(ctx.resolved_image, Some(recorded(NEWER)));

        ctx.guard
            .set_last_error(&boxlite_shared::errors::BoxliteError::Engine(
                "parallel init failed".into(),
            ));
        let _ = ctx.guard.cleanup().await;

        let persisted = runtime.box_manager.update_box(&box_id).unwrap();
        assert_eq!(persisted.resolved_image, Some(recorded(FIRST)));
        assert_ne!(persisted.rootfs_initialized, Some(true));
    }
}

#[cfg(test)]
#[path = "tests/container_rootfs_cow.rs"]
mod cow_tests;
