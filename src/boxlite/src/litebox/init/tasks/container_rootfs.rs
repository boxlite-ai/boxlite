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
use crate::litebox::init::types::{ContainerRootfsPrepResult, USE_DISK_ROOTFS, USE_OVERLAYFS};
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
            )
        };

        let (container_image_config, disk, resolved_image) = run_container_rootfs(
            box_id.as_str(),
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
        )
        .await
        .inspect_err(|e| log_task_error(&box_id, task_name, e))?;

        let mut ctx = ctx.lock().await;
        ctx.container_image_config = Some(container_image_config);
        ctx.container_disk = Some(disk);
        ctx.resolved_image = resolved_image;

        Ok(())
    }

    fn name(&self) -> &str {
        "container_rootfs_prep"
    }
}

/// Pull image and prepare rootfs, then create or reuse COW disk.
#[allow(clippy::too_many_arguments)]
async fn run_container_rootfs(
    box_id: &str,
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
) -> BoxliteResult<(ContainerImageConfig, Disk, Option<ResolvedImage>)> {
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

        // Resolve and verify the recorded parent before the private disk is opened.
        let parent = runtime.immutable_cache.acquire_parent(box_id).await?;
        let disk = Disk::new(disk_path.clone(), DiskFormat::Qcow2, true).with_parent(parent);

        let (mut container_image_config, resolved) =
            if let Some(saved) = runtime.immutable_cache.bound_image(box_id)? {
                (saved.config, saved.resolved)
            } else {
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
                let image_config = image.load_config().await?;
                (
                    ContainerImageConfig::from_oci_config(&image_config)?,
                    resolved_image_of(rootfs_spec, true, &image),
                )
            };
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

        return Ok((container_image_config, disk, resolved));
    }

    // Fresh start: pull or load image
    let image = match rootfs_spec {
        RootfsSpec::Image(r) => match runtime.immutable_cache.take_prepared_image(box_id) {
            Some(image) => image,
            None => image_for_new_disk(&runtime.image_manager, r).await?,
        },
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
        prepare_disk_rootfs(&runtime.image_disk_mgr, &runtime.immutable_cache, &image).await?
    } else if USE_OVERLAYFS {
        prepare_overlayfs_layers(&image).await?
    } else {
        return Err(BoxliteError::Storage(
            "Merged rootfs not supported. Use overlayfs or disk rootfs.".into(),
        ));
    };

    let image_config = image.load_config().await?;
    let saved = crate::immutable_cache::BoundImageConfig {
        config: ContainerImageConfig::from_oci_config(&image_config)?,
        resolved: resolved_image_of(rootfs_spec, false, &image),
    };
    let mut container_image_config = saved.config.clone();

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

    let disk = create_cow_disk(&rootfs_result, layout, disk_size_gb, |key| {
        runtime.immutable_cache.bind_image(box_id, key, &saved)
    })?;
    let parent = match rootfs_result {
        ContainerRootfsPrepResult::DiskImage { lease, .. } => Some(lease),
        _ => None,
    };
    let disk = disk.with_parent(parent);

    Ok((container_image_config, disk, saved.resolved))
}

/// Resolve a managed first boot once, so changing a tag during a GCS fetch
/// cannot substitute a different image between preparation and startup.
pub(crate) async fn prepare_runner_parent(
    runtime: &crate::runtime::rt_impl::RuntimeImpl,
    id: &str,
    access: crate::CacheAccess,
) -> BoxliteResult<Option<crate::immutable_cache::ArtifactVersion>> {
    let cache = &runtime.immutable_cache;
    let bound = cache.parent(id)?;
    if access == crate::CacheAccess::Bound || !USE_DISK_ROOTFS {
        return Ok(bound);
    }
    let Some((config, state)) = runtime.box_manager.lookup_box(id)? else {
        return Err(BoxliteError::NotFound(id.to_owned()));
    };
    if access == crate::CacheAccess::Guest
        && (!state.status.can_exec() || state.status.is_active() || config.has_user_main_command())
    {
        return Ok(None);
    }
    if bound.is_some() {
        return Ok(bound);
    }
    let disk = config
        .box_home
        .join(crate::runtime::layout::dirs::DISKS_DIR)
        .join(crate::disk::constants::filenames::CONTAINER_DISK);
    if disk.try_exists()? {
        return Ok(None);
    }
    let RootfsSpec::Image(reference) = config.options.rootfs else {
        return Ok(None);
    };
    let image = image_for_new_disk(&runtime.image_manager, &reference).await?;
    let version = runtime.image_disk_mgr.cache_version(&image);
    cache.prepare_image(id, image);
    Ok(Some(version))
}

/// Create COW disk from base rootfs.
///
/// # Arguments
/// * `rootfs_result` - Result of rootfs preparation (disk image or layers)
/// * `layout` - Box filesystem layout for disk paths
/// * `disk_size_gb` - Optional user-specified disk size in GB. If set, the COW disk
///   will have this virtual size (or the base disk size, whichever is larger).
fn create_cow_disk(
    rootfs_result: &ContainerRootfsPrepResult,
    layout: &crate::runtime::layout::BoxFilesystemLayout,
    disk_size_gb: Option<u64>,
    bind: impl FnOnce(&crate::immutable_cache::ArtifactVersion) -> BoxliteResult<()>,
) -> BoxliteResult<Disk> {
    match rootfs_result {
        ContainerRootfsPrepResult::DiskImage {
            lease,
            disk_size: base_disk_size,
        } => {
            let base_disk_path = lease.path("disk")?;
            // Calculate target disk size: use max of user-specified size and base disk size
            let target_disk_size = if let Some(size_gb) = disk_size_gb {
                let user_size_bytes = size_gb * 1024 * 1024 * 1024;
                std::cmp::max(user_size_bytes, *base_disk_size)
            } else {
                *base_disk_size
            };

            let cow_disk_path = layout.disk_path();
            // Create and sync the complete header off-path. Never replace a Box's existing writes.
            std::fs::create_dir_all(layout.disks_dir())?;
            let staging = tempfile::tempdir_in(layout.disks_dir())?;
            let child = Qcow2Helper::create_cow_child_disk_unsynced(
                base_disk_path,
                BackingFormat::Raw,
                &staging.path().join("disk.qcow2"),
                target_disk_size,
            )?;
            // The staged inode remains discoverable if the process exits after SQLite commits.
            let pending = pending_child(&cow_disk_path);
            if cow_disk_path.try_exists()? {
                return Err(BoxliteError::Storage(
                    "A private disk already exists".into(),
                ));
            }
            std::fs::File::open(child.path())?.sync_all()?;
            std::fs::rename(child.path(), &pending)?;
            let staged = Disk::new(pending, DiskFormat::Qcow2, false);
            std::fs::File::open(layout.disks_dir())?.sync_all()?;
            bind(&lease.version)?;
            let _pending = staged.leak();
            finish_private_disk(&cow_disk_path, lease)?;
            let disk = Disk::new(cow_disk_path.clone(), DiskFormat::Qcow2, true);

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

pub(crate) async fn recover_pending_image(
    cache: &crate::immutable_cache::ImmutableCache,
    box_id: &str,
    disk: &std::path::Path,
) -> BoxliteResult<()> {
    let pending = pending_child(disk);
    if !pending.try_exists()? {
        return Ok(());
    }
    if let Some(lease) = cache.acquire_parent(box_id).await? {
        finish_private_disk(disk, &lease)
    } else if disk.try_exists()? {
        Err(BoxliteError::Storage(
            "Private image disk has an incomplete parent binding".into(),
        ))
    } else {
        std::fs::remove_file(pending)?;
        Ok(())
    }
}

fn pending_child(disk: &std::path::Path) -> std::path::PathBuf {
    disk.with_file_name(".immutable-child.qcow2")
}

/// Finish a committed parent binding without replacing an existing private disk.
pub(super) fn finish_private_disk(
    disk: &std::path::Path,
    lease: &crate::immutable_cache::ReadLease,
) -> BoxliteResult<()> {
    use std::os::unix::fs::MetadataExt;
    let pending = pending_child(disk);
    let expected = lease.path("disk")?.canonicalize()?;
    let backing = crate::disk::read_backing_file_path(&pending)?;
    if backing.as_deref().map(std::path::Path::new) != Some(expected.as_path()) {
        return Err(BoxliteError::Storage(
            "Pending disk has the wrong immutable parent".into(),
        ));
    }
    match std::fs::hard_link(&pending, disk) {
        Ok(()) => (),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let a = std::fs::symlink_metadata(&pending)?;
            let b = std::fs::symlink_metadata(disk)?;
            if (a.dev(), a.ino()) != (b.dev(), b.ino()) {
                return Err(BoxliteError::Storage(
                    "Another private disk already exists".into(),
                ));
            }
        }
        Err(e) => return Err(e.into()),
    }
    let dir = std::fs::File::open(disk.parent().expect("box disk directory"))?;
    dir.sync_all()?;
    std::fs::remove_file(pending)?;
    dir.sync_all()?;
    Ok(())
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
async fn image_for_new_disk(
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
fn pinned_ref(image_ref: &str, digest: &str) -> String {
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
    cache: &crate::immutable_cache::ImmutableCache,
    image: &crate::images::ImageObject,
) -> BoxliteResult<ContainerRootfsPrepResult> {
    let lease = image_disk_mgr.acquire(cache, image).await?;
    let disk_size = std::fs::metadata(lease.path("disk")?)?.len();
    Ok(ContainerRootfsPrepResult::DiskImage { lease, disk_size })
}

#[cfg(test)]
mod tests {
    #[test]
    fn immutable_cache_binds_only_after_creating_a_private_disk() {
        use crate::immutable_cache::{ArtifactVersion, ImmutableCache, StagedMember};
        use crate::litebox::init::types::ContainerRootfsPrepResult;
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("base");
        std::fs::write(&source, [0; 4096]).unwrap();
        let cache = ImmutableCache::new(
            temp.path().join("cache"),
            crate::db::Database::open(&temp.path().join("db")).unwrap(),
        );
        let version = ArtifactVersion {
            scope: "image:example".into(),
            version: "one".into(),
        };
        let lease = cache
            .publish(
                &version,
                &[StagedMember {
                    role: "disk",
                    format: "raw",
                    path: &source,
                }],
            )
            .unwrap();
        let image = ContainerRootfsPrepResult::DiskImage {
            lease,
            disk_size: 4096,
        };
        let layout = BoxFilesystemLayout::new(
            temp.path().join("box"),
            FsLayoutConfig::without_bind_mount(),
            false,
        );
        std::fs::create_dir_all(layout.disks_dir().parent().unwrap()).unwrap();
        std::fs::write(layout.disks_dir(), b"obstacle").unwrap();
        assert!(
            super::create_cow_disk(&image, &layout, None, |_| panic!(
                "parent bound before child creation"
            ))
            .is_err()
        );
        std::fs::remove_file(layout.disks_dir()).unwrap();
        assert!(
            super::create_cow_disk(&image, &layout, None, |_| Err(
                boxlite_shared::errors::BoxliteError::Storage("failed binding".into())
            ))
            .is_err()
        );
        assert!(!layout.disk_path().exists());
        let disk = super::create_cow_disk(&image, &layout, None, |key| {
            assert_eq!(key, &version);
            Ok(())
        })
        .unwrap();
        assert!(disk.path().is_file());
    }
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

    #[tokio::test]
    async fn immutable_cache_failed_boot_recovers_committed_child_and_its_image_config() {
        use crate::disk::{BackingFormat, Qcow2Helper};
        use crate::immutable_cache::{ArtifactVersion, BoundImageConfig, StagedMember};
        use crate::litebox::state::BoxStatus;
        let host = registry_answering(404).await;
        let home = tempfile::tempdir().unwrap();
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: home.path().join("runtime"),
            image_registries: vec![ImageRegistry::http(&host)],
            ..Default::default()
        })
        .unwrap();
        let tag = format!("{host}/acme/app:v1");
        seed_cached_build(&runtime.image_manager, &tag, FIRST).await;
        assert_eq!(
            image_for_restart(&runtime.image_manager, &tag, None)
                .await
                .unwrap()
                .manifest_digest(),
            FIRST
        );
        let bx = runtime
            .create(crate::BoxOptions::default(), None)
            .await
            .unwrap();
        let id = bx.id().as_str();
        let layout = runtime.layout.box_layout(id, false).unwrap();
        std::fs::create_dir_all(layout.disks_dir()).unwrap();
        let source = home.path().join("parent");
        std::fs::write(&source, [0; 4096]).unwrap();
        let key = ArtifactVersion {
            scope: "image:registry/app".into(),
            version: "disk-v2".into(),
        };
        let lease = runtime
            .immutable_cache
            .publish(
                &key,
                &[StagedMember {
                    role: "disk",
                    format: "ext4",
                    path: &source,
                }],
            )
            .unwrap();
        let path = layout.disk_path();
        let pending = super::pending_child(&path);
        let staged = Qcow2Helper::create_cow_child_disk(
            lease.path("disk").unwrap(),
            BackingFormat::Raw,
            &pending,
            4096,
        )
        .unwrap();
        let image_config = ContainerImageConfig {
            entrypoint: vec!["/bin/app-b".into()],
            cmd: vec!["second-build".into()],
            ..Default::default()
        };
        runtime
            .immutable_cache
            .bind_image(
                id,
                &key,
                &BoundImageConfig {
                    config: image_config,
                    resolved: Some(recorded(NEWER)),
                },
            )
            .unwrap();
        staged.leak();
        drop(lease);
        // Process stopped after SQLite committed, before the private file became visible.
        assert!(!path.exists());
        super::recover_pending_image(&runtime.immutable_cache, id, &path)
            .await
            .unwrap();
        assert!(!pending.exists());
        let reuse = crate::litebox::init::reuse_private_rootfs(BoxStatus::Failed, &path);
        assert!(reuse);
        let (config, disk, resolved) = run_container_rootfs(
            id,
            &RootfsSpec::Image(tag),
            &[],
            &runtime,
            &layout,
            reuse,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(disk.path(), path);
        assert_eq!(config.final_cmd(), ["/bin/app-b", "second-build"]);
        assert_eq!(resolved.unwrap().manifest_digest, NEWER);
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

            let (image_config, _disk, build) = run_container_rootfs(
                "box",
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
            )
            .await
            .unwrap_or_else(|err| panic!("{repository} did not recover: {err}"));

            assert_eq!(image_config.final_cmd(), ["saved-build"]);
            assert_eq!(std::fs::read(&disk_path).unwrap(), b"existing disk");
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
}
