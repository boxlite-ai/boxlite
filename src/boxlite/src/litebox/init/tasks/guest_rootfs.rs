//! Task: Guest rootfs preparation.
//!
//! Lazily initializes the bootstrap guest rootfs as a shared, read-only disk image.

use super::{InitCtx, log_task_error, task_start};
use crate::disk::Disk;
use crate::images::ImageDiskManager;
use crate::pipeline::PipelineTask;
use crate::rootfs::guest::{GuestRootfs, GuestRootfsManager};
use crate::runtime::constants::images;
use crate::runtime::layout::BoxFilesystemLayout;
use crate::runtime::rt_impl::SharedRuntimeImpl;
use crate::vmm::VmmKind;
use async_trait::async_trait;
use boxlite_shared::errors::{BoxliteError, BoxliteResult};

pub struct GuestRootfsTask;

#[async_trait]
impl PipelineTask<InitCtx> for GuestRootfsTask {
    #[tracing::instrument(
        target = "boxlite.boot",
        level = "debug",
        name = "box.guest_rootfs",
        skip_all
    )]
    async fn run(self: Box<Self>, ctx: InitCtx) -> BoxliteResult<()> {
        let task_name = self.name();
        let box_id = task_start(&ctx, task_name).await;

        let (runtime, layout, engine_kind, reuse_rootfs) = {
            let ctx = ctx.lock().await;
            let layout = ctx
                .layout
                .clone()
                .ok_or_else(|| BoxliteError::Internal("filesystem task must run first".into()))?;
            (
                ctx.runtime.clone(),
                layout,
                ctx.config.engine_kind,
                ctx.reuse_rootfs,
            )
        };

        let disk = run_guest_rootfs(&runtime, &layout, engine_kind, reuse_rootfs)
            .await
            .inspect_err(|e| log_task_error(&box_id, task_name, e))?;

        let mut ctx = ctx.lock().await;
        ctx.guest_disk = disk;

        Ok(())
    }

    fn name(&self) -> &str {
        "guest_rootfs_init"
    }
}

/// Lazily initialize and return the shared minimal guest rootfs.
async fn ensure_minimal_guest_rootfs(runtime: &SharedRuntimeImpl) -> BoxliteResult<GuestRootfs> {
    runtime
        .guest_rootfs
        .get_or_try_init(|| async {
            tracing::info!("Initializing minimal guest rootfs (first time only)");

            let runtime = runtime.clone();
            let span = boot_span!("guest_disk.prepare").or_current();
            let guest_rootfs = tokio::task::spawn_blocking(move || {
                span.in_scope(|| runtime.guest_rootfs_mgr.get_or_create_minimal())
            })
            .await
            .map_err(|e| {
                BoxliteError::Storage(format!("minimal rootfs init task failed: {e}"))
            })??;

            tracing::info!("Minimal guest rootfs ready: {:?}", guest_rootfs.strategy);

            Ok::<_, BoxliteError>(guest_rootfs)
        })
        .await
        .cloned()
}

/// Get or initialize bootstrap guest rootfs (ext4 for libkrun; native boots from
/// its built-in initramfs and only cleans up legacy per-box overlays).
async fn run_guest_rootfs(
    runtime: &SharedRuntimeImpl,
    layout: &BoxFilesystemLayout,
    engine_kind: VmmKind,
    _reuse_rootfs: bool,
) -> BoxliteResult<Option<Disk>> {
    match engine_kind {
        VmmKind::Native => {
            tracing::debug!(
                "Skipping guest rootfs preparation for native engine (uses built-in initramfs)"
            );
        }
        _ => {
            // Initialize the shared minimal guest rootfs (the default boot rootfs).
            let _ = ensure_minimal_guest_rootfs(runtime).await?;
        }
    }

    // The guest rootfs is now read-only (attached directly, no per-box COW
    // overlay). Remove any overlay left over from an older release.
    boot_span!("guest_disk.remove_overlay")
        .in_scope(|| remove_legacy_guest_rootfs_overlay(layout))?;

    // No per-box COW disk anymore.
    Ok(None)
}

/// Remove a per-box guest-rootfs overlay left over from a release that still
/// created one. The minimal rootfs is shared and read-only, so the overlay is
/// obsolete; a re-created box boots from the shared base regardless.
fn remove_legacy_guest_rootfs_overlay(layout: &BoxFilesystemLayout) -> BoxliteResult<()> {
    let legacy_overlay = layout.guest_rootfs_disk_path();
    if !legacy_overlay.exists() {
        return Ok(());
    }

    tracing::info!(
        disk_path = %legacy_overlay.display(),
        "Removing legacy guest rootfs overlay (guest rootfs is now read-only)"
    );
    std::fs::remove_file(&legacy_overlay).map_err(|e| {
        BoxliteError::Storage(format!(
            "Failed to remove legacy guest rootfs overlay {}: {}",
            legacy_overlay.display(),
            e
        ))
    })
}

/// Prepare guest rootfs as a versioned disk image.
///
/// Uses the two-stage pipeline:
/// 1. `ImageDiskManager`: pure image layers → ext4 disk (cached by image digest)
/// 2. `GuestRootfsManager`: image disk + boxlite-guest → versioned rootfs (cached by digest+guest hash)
#[allow(dead_code)] // OCI boot path, kept for a possible future switch back
async fn prepare_guest_rootfs(
    guest_rootfs_mgr: &GuestRootfsManager,
    image_disk_mgr: &ImageDiskManager,
    base_image: &crate::images::ImageObject,
    env: Vec<(String, String)>,
) -> BoxliteResult<GuestRootfs> {
    guest_rootfs_mgr
        .get_or_create(base_image, image_disk_mgr, env)
        .await
}

#[allow(dead_code)] // OCI boot path, kept for a possible future switch back
async fn pull_guest_rootfs_image(
    runtime: &SharedRuntimeImpl,
) -> BoxliteResult<crate::images::ImageObject> {
    // ImageManager has internal locking - direct access
    runtime.image_manager.pull(images::INIT_ROOTFS).await
}

#[allow(dead_code)] // OCI boot path, kept for a possible future switch back
async fn extract_env_from_image(
    image: &crate::images::ImageObject,
) -> BoxliteResult<Vec<(String, String)>> {
    let image_config = image.load_config_shared().await?;

    let env: Vec<(String, String)> = if let Some(config) = image_config.config() {
        if let Some(envs) = config.env() {
            envs.iter()
                .filter_map(|e| {
                    let parts: Vec<&str> = e.splitn(2, '=').collect();
                    if parts.len() == 2 {
                        Some((parts[0].to_string(), parts[1].to_string()))
                    } else {
                        None
                    }
                })
                .collect()
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    Ok(env)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::layout::FsLayoutConfig;

    fn test_layout(box_dir: &std::path::Path) -> BoxFilesystemLayout {
        BoxFilesystemLayout::new(
            box_dir.to_path_buf(),
            FsLayoutConfig::without_bind_mount(),
            false,
        )
    }

    #[test]
    fn removes_existing_legacy_overlay() {
        let dir = tempfile::tempdir().unwrap();
        let layout = test_layout(dir.path());
        let overlay = layout.guest_rootfs_disk_path();
        std::fs::create_dir_all(overlay.parent().unwrap()).unwrap();
        std::fs::write(&overlay, b"legacy overlay").unwrap();
        assert!(overlay.exists());

        remove_legacy_guest_rootfs_overlay(&layout).unwrap();

        assert!(!overlay.exists());
    }

    #[test]
    fn noop_when_no_legacy_overlay() {
        let dir = tempfile::tempdir().unwrap();
        let layout = test_layout(dir.path());

        remove_legacy_guest_rootfs_overlay(&layout).unwrap();
    }

    #[tokio::test]
    async fn native_engine_skips_runtime_guest_rootfs_and_cleans_legacy_overlay() {
        use crate::runtime::{options::BoxliteOptions, rt_impl::RuntimeImpl};

        let dir = tempfile::tempdir().unwrap();
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: dir.path().join("rt"),
            ..Default::default()
        })
        .unwrap();
        let layout = test_layout(&dir.path().join("box"));
        let overlay = layout.guest_rootfs_disk_path();
        std::fs::create_dir_all(overlay.parent().unwrap()).unwrap();
        std::fs::write(&overlay, b"legacy overlay").unwrap();

        let disk = run_guest_rootfs(&runtime, &layout, VmmKind::Native, false)
            .await
            .unwrap();

        assert!(disk.is_none());
        assert!(!overlay.exists());
        assert!(runtime.guest_rootfs.get().is_none());
    }
}
