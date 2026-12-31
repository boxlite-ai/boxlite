//! Task: Boot assets - prepare box-scoped custom kernel files.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use serde::{Deserialize, Serialize};

use super::{InitCtx, log_task_error, task_start};
use crate::experimental::custom_kernel::{KernelFormat, KernelOptions};
use crate::litebox::archive::sha256_file;
use crate::litebox::init::types::PreparedBootAssets;
use crate::pipeline::PipelineTask;
use crate::runtime::layout::BoxFilesystemLayout;
use crate::vmm::PreparedKernel;

const MANIFEST_VERSION: u32 = 1;
const MANIFEST_FILE: &str = "current.json";
const GENERATIONS_DIR: &str = "generations";
const LEGACY_KERNEL_FILE: &str = "kernel";
const LEGACY_INITRAMFS_FILE: &str = "initramfs";

pub struct BootAssetsTask;

#[async_trait]
impl PipelineTask<InitCtx> for BootAssetsTask {
    async fn run(self: Box<Self>, ctx: InitCtx) -> BoxliteResult<()> {
        let task_name = self.name();
        let box_id = task_start(&ctx, task_name).await;
        let (layout, configured, can_defer_boot_assets) = {
            let ctx = ctx.lock().await;
            let layout = ctx
                .layout
                .clone()
                .ok_or_else(|| BoxliteError::Internal("filesystem task must run first".into()))?;
            let can_defer_boot_assets =
                super::snapshot_template::app_snapshot_preflight_eligible(&ctx);
            (
                layout,
                ctx.config.options.advanced.kernel.clone(),
                can_defer_boot_assets,
            )
        };

        let (kernel, deferred_stage) = match configured {
            None => (None, false),
            Some(configured) => {
                // Hold `InitCtx` across the blocking work so direct cancellation
                // cannot drop `CleanupGuard` and release `op_lock` while boot
                // assets are still being written or pruned.
                let ctx_guard = std::sync::Arc::clone(&ctx);
                let span = boot_span!("box.boot_assets");
                let (prepared, deferred) = tokio::task::spawn_blocking(move || {
                    let _entered = span.enter();
                    let result = (|| {
                        if can_defer_boot_assets
                            && let Some(prepared) = try_defer_boot_assets(&configured, &layout)?
                        {
                            return Ok((prepared, true));
                        }
                        let store = BootAssetStore::new(layout);
                        store.prepare(&configured).map(|prepared| (prepared, false))
                    })();
                    drop(ctx_guard);
                    result
                })
                .await
                .map_err(|error| {
                    BoxliteError::Internal(format!("boot assets task panicked: {error}"))
                })?
                .inspect_err(|error| log_task_error(&box_id, task_name, error))?;
                (Some(prepared), deferred)
            }
        };

        ctx.lock().await.boot_assets = Some(PreparedBootAssets {
            kernel,
            deferred_stage,
        });
        Ok(())
    }

    fn name(&self) -> &str {
        "boot_assets_prepare"
    }
}

/// Stage custom boot assets in a blocking worker while holding `InitCtx` so
/// direct cancellation cannot drop `CleanupGuard` and release `op_lock` before
/// the write finishes.
pub(super) async fn stage_boot_assets_blocking(
    ctx: &InitCtx,
    layout: BoxFilesystemLayout,
    configured: KernelOptions,
) -> BoxliteResult<PreparedKernel> {
    let ctx_guard = std::sync::Arc::clone(ctx);
    tokio::task::spawn_blocking(move || {
        let store = BootAssetStore::new(layout);
        let result = store.prepare(&configured);
        drop(ctx_guard);
        result
    })
    .await
    .map_err(|error| BoxliteError::Internal(format!("boot assets task panicked: {error}")))?
}

fn has_existing_boot_entry(path: &Path) -> bool {
    !matches!(
        std::fs::symlink_metadata(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    )
}

/// Validate an app-snapshot-eligible ELF kernel without copying or hashing it
/// into the box directory. Returns `Ok(None)` when staging must run eagerly.
fn try_defer_boot_assets(
    configured: &KernelOptions,
    layout: &BoxFilesystemLayout,
) -> BoxliteResult<Option<PreparedKernel>> {
    if configured.initramfs.is_some() {
        return Ok(None);
    }
    let boot_dir = layout.boot_dir();
    if has_existing_boot_entry(&boot_dir.join(MANIFEST_FILE))
        || has_existing_boot_entry(&boot_dir.join(LEGACY_KERNEL_FILE))
    {
        return Ok(None);
    }
    configured.sanitize()?;
    let format = configured.resolve_format()?;
    if format != KernelFormat::Elf {
        return Ok(None);
    }
    let kernel_source = canonical_source(&configured.path, "kernel")?;
    Ok(Some(PreparedKernel::new(
        kernel_source,
        KernelFormat::Elf,
        None,
        configured.command_line.clone(),
    )?))
}

#[derive(Debug, Serialize, Deserialize)]
struct BootAssetsManifest {
    version: u32,
    generation: String,
    format: KernelFormat,
    kernel_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    initramfs_sha256: Option<String>,
}

/// Verified SHA-256 digests recorded in `boot/current.json` for a staged
/// custom kernel generation.
#[cfg_attr(
    not(any(
        test,
        all(feature = "native", target_os = "linux", target_arch = "x86_64")
    )),
    allow(dead_code)
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StagedBootAssetsDigests {
    pub(crate) kernel_sha256: String,
    pub(crate) initramfs_sha256: Option<String>,
}

/// Read the verified SHA-256 digests recorded in `boot/current.json`.
#[cfg_attr(
    not(any(
        test,
        all(feature = "native", target_os = "linux", target_arch = "x86_64")
    )),
    allow(dead_code)
)]
pub(crate) fn read_staged_boot_assets_digests(
    boot_dir: &Path,
) -> BoxliteResult<StagedBootAssetsDigests> {
    let manifest_path = boot_dir.join(MANIFEST_FILE);
    let bytes = std::fs::read(&manifest_path).map_err(|error| {
        BoxliteError::Engine(format!(
            "failed to read staged boot assets manifest {}: {error}",
            manifest_path.display()
        ))
    })?;
    let manifest: BootAssetsManifest = serde_json::from_slice(&bytes).map_err(|error| {
        BoxliteError::Engine(format!(
            "invalid staged boot assets manifest {}: {error}",
            manifest_path.display()
        ))
    })?;
    if manifest.version != MANIFEST_VERSION {
        return Err(BoxliteError::Engine(format!(
            "unsupported staged boot assets manifest version {} at {}",
            manifest.version,
            manifest_path.display()
        )));
    }
    validate_generation_name(&manifest.generation)?;
    Ok(StagedBootAssetsDigests {
        kernel_sha256: manifest.kernel_sha256,
        initramfs_sha256: manifest.initramfs_sha256,
    })
}

struct BootAssetStore {
    layout: BoxFilesystemLayout,
}

impl BootAssetStore {
    fn new(layout: BoxFilesystemLayout) -> Self {
        Self { layout }
    }

    fn stage(&self, configured: &KernelOptions) -> BoxliteResult<PreparedKernel> {
        boot_span!("kernel.validate").in_scope(|| configured.sanitize())?;
        self.publish_generation(configured)
    }

    fn prepare(&self, configured: &KernelOptions) -> BoxliteResult<PreparedKernel> {
        if let Some(prepared) =
            boot_span!("kernel.load").in_scope(|| self.load_current(configured))?
        {
            return Ok(prepared);
        }

        if let Some(legacy) =
            boot_span!("kernel.lookup_legacy").in_scope(|| self.legacy_configuration(configured))
        {
            tracing::info!(
                boot_dir = %self.layout.boot_dir().display(),
                "Migrating legacy custom boot assets"
            );
            return self.stage(&legacy);
        }

        self.stage(configured)
    }

    fn load_current(&self, configured: &KernelOptions) -> BoxliteResult<Option<PreparedKernel>> {
        let manifest_path = self.layout.boot_dir().join(MANIFEST_FILE);
        let manifest_bytes = match std::fs::read(&manifest_path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(BoxliteError::Storage(format!(
                    "failed to read boot assets manifest {}: {error}",
                    manifest_path.display()
                )));
            }
        };
        let manifest: BootAssetsManifest =
            serde_json::from_slice(&manifest_bytes).map_err(|error| {
                BoxliteError::Storage(format!(
                    "invalid boot assets manifest {}: {error}",
                    manifest_path.display()
                ))
            })?;

        if manifest.version != MANIFEST_VERSION {
            return Err(BoxliteError::Storage(format!(
                "unsupported boot assets manifest version {} at {}",
                manifest.version,
                manifest_path.display()
            )));
        }
        validate_generation_name(&manifest.generation)?;
        if manifest.format == KernelFormat::Auto {
            return Err(BoxliteError::Storage(format!(
                "boot assets manifest has unresolved kernel format at {}",
                manifest_path.display()
            )));
        }
        if configured.format != KernelFormat::Auto && configured.format != manifest.format {
            return Err(BoxliteError::InvalidState(format!(
                "staged kernel format '{}' does not match configured format '{}'",
                manifest.format.as_str(),
                configured.format.as_str()
            )));
        }

        let expects_initramfs = configured.initramfs.is_some();
        if expects_initramfs != manifest.initramfs_sha256.is_some() {
            return Err(BoxliteError::InvalidState(
                "staged initramfs does not match the persisted kernel configuration".to_string(),
            ));
        }

        let generation_dir = self
            .layout
            .boot_dir()
            .join(GENERATIONS_DIR)
            .join(&manifest.generation);
        let kernel_path = generation_dir.join(LEGACY_KERNEL_FILE);
        verify_checksum("kernel", &kernel_path, &manifest.kernel_sha256)?;
        let initramfs_path = manifest
            .initramfs_sha256
            .as_deref()
            .map(|expected| {
                let path = generation_dir.join(LEGACY_INITRAMFS_FILE);
                verify_checksum("initramfs", &path, expected)?;
                Ok::<PathBuf, BoxliteError>(path)
            })
            .transpose()?;

        PreparedKernel::new(
            kernel_path,
            manifest.format,
            initramfs_path,
            configured.command_line.clone(),
        )
        .map(Some)
    }

    fn legacy_configuration(&self, configured: &KernelOptions) -> Option<KernelOptions> {
        let boot_dir = self.layout.boot_dir();
        let kernel = boot_dir.join(LEGACY_KERNEL_FILE);
        if !kernel.is_file() {
            return None;
        }

        let initramfs = match configured.initramfs {
            Some(_) => {
                let path = boot_dir.join(LEGACY_INITRAMFS_FILE);
                if !path.is_file() {
                    return None;
                }
                Some(path)
            }
            None => None,
        };
        Some(KernelOptions {
            path: kernel,
            format: configured.format,
            initramfs,
            command_line: configured.command_line.clone(),
        })
    }

    fn publish_generation(&self, configured: &KernelOptions) -> BoxliteResult<PreparedKernel> {
        let _publish = boot_span!("kernel.publish").entered();
        let kernel_source = canonical_source(&configured.path, "kernel")?;
        let initramfs_source = configured
            .initramfs
            .as_deref()
            .map(|path| canonical_source(path, "initramfs"))
            .transpose()?;
        let format = configured.resolve_format()?;
        let boot_dir = self.layout.boot_dir();
        let generations_dir = boot_dir.join(GENERATIONS_DIR);
        std::fs::create_dir_all(&generations_dir).map_err(|error| {
            BoxliteError::Storage(format!(
                "failed to create boot assets directory {}: {error}",
                generations_dir.display()
            ))
        })?;

        let generation = nanoid::nanoid!(12);
        let staging_dir = boot_dir.join(format!(".staging-{generation}"));
        let generation_dir = generations_dir.join(&generation);
        let manifest_staging = boot_dir.join(format!(".{MANIFEST_FILE}-{generation}.staging"));

        let mut generation_was_published = false;
        let result = (|| {
            std::fs::create_dir(&staging_dir).map_err(|error| {
                BoxliteError::Storage(format!(
                    "failed to create boot assets staging directory {}: {error}",
                    staging_dir.display()
                ))
            })?;

            let staged_kernel = staging_dir.join(LEGACY_KERNEL_FILE);
            boot_span!("kernel.copy")
                .in_scope(|| copy_asset(&kernel_source, &staged_kernel, "kernel"))?;
            let kernel_sha256 =
                boot_span!("kernel.checksum").in_scope(|| sha256_file(&staged_kernel))?;
            let initramfs_sha256 = initramfs_source
                .as_deref()
                .map(|source| {
                    let destination = staging_dir.join(LEGACY_INITRAMFS_FILE);
                    boot_span!("initramfs.copy")
                        .in_scope(|| copy_asset(source, &destination, "initramfs"))?;
                    boot_span!("initramfs.checksum").in_scope(|| sha256_file(&destination))
                })
                .transpose()?;

            std::fs::rename(&staging_dir, &generation_dir).map_err(|error| {
                BoxliteError::Storage(format!(
                    "failed to publish boot assets generation {}: {error}",
                    generation_dir.display()
                ))
            })?;
            generation_was_published = true;

            let prepared = PreparedKernel::new(
                generation_dir.join(LEGACY_KERNEL_FILE),
                format,
                initramfs_source
                    .as_ref()
                    .map(|_| generation_dir.join(LEGACY_INITRAMFS_FILE)),
                configured.command_line.clone(),
            )?;
            let manifest = BootAssetsManifest {
                version: MANIFEST_VERSION,
                generation: generation.clone(),
                format,
                kernel_sha256,
                initramfs_sha256,
            };
            boot_span!("kernel.write_manifest")
                .in_scope(|| write_manifest(&manifest_staging, &manifest))?;
            std::fs::rename(&manifest_staging, boot_dir.join(MANIFEST_FILE)).map_err(|error| {
                BoxliteError::Storage(format!(
                    "failed to publish boot assets manifest in {}: {error}",
                    boot_dir.display()
                ))
            })?;

            self.cleanup_after_publish(&generation);

            tracing::info!(
                kernel_source = %kernel_source.display(),
                initramfs_source = ?initramfs_source,
                generation,
                "Prepared custom boot assets"
            );
            Ok(prepared)
        })();

        if result.is_err() {
            let _ = std::fs::remove_dir_all(&staging_dir);
            if generation_was_published {
                let _ = std::fs::remove_dir_all(&generation_dir);
            }
            let _ = std::fs::remove_file(&manifest_staging);
        }
        result
    }

    fn cleanup_after_publish(&self, current_generation: &str) {
        let _cleanup = boot_span!("kernel.cleanup").entered();
        let boot_dir = self.layout.boot_dir();
        let generations_dir = boot_dir.join(GENERATIONS_DIR);
        self.prune_superseded_generations(&generations_dir, current_generation);
        self.remove_legacy_assets(&boot_dir);
    }

    fn prune_superseded_generations(&self, generations_dir: &Path, current_generation: &str) {
        let entries = match std::fs::read_dir(generations_dir) {
            Ok(entries) => entries,
            Err(error) => {
                tracing::warn!(
                    path = %generations_dir.display(),
                    %error,
                    "Failed to inspect superseded boot asset generations"
                );
                return;
            }
        };

        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    tracing::warn!(
                        path = %generations_dir.display(),
                        %error,
                        "Failed to inspect a boot asset generation"
                    );
                    continue;
                }
            };
            if entry.file_name() == std::ffi::OsStr::new(current_generation) {
                continue;
            }
            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                Err(error) => {
                    tracing::warn!(
                        path = %entry.path().display(),
                        %error,
                        "Failed to inspect a superseded boot asset generation"
                    );
                    continue;
                }
            };
            if file_type.is_dir()
                && let Err(error) = std::fs::remove_dir_all(entry.path())
            {
                tracing::warn!(
                    path = %entry.path().display(),
                    %error,
                    "Failed to remove a superseded boot asset generation"
                );
            }
        }
    }

    fn remove_legacy_assets(&self, boot_dir: &Path) {
        for name in [LEGACY_KERNEL_FILE, LEGACY_INITRAMFS_FILE] {
            let path = boot_dir.join(name);
            match std::fs::remove_file(&path) {
                Ok(()) => tracing::debug!(path = %path.display(), "Removed legacy boot asset"),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => tracing::warn!(
                    path = %path.display(),
                    %error,
                    "Failed to remove legacy boot asset"
                ),
            }
        }
    }
}

fn canonical_source(source: &Path, label: &str) -> BoxliteResult<PathBuf> {
    source.canonicalize().map_err(|error| {
        BoxliteError::Config(format!(
            "failed to resolve custom {label} {}: {error}",
            source.display()
        ))
    })
}

fn copy_asset(source: &Path, destination: &Path, label: &str) -> BoxliteResult<()> {
    std::fs::copy(source, destination).map_err(|error| {
        BoxliteError::Storage(format!(
            "failed to stage custom {label} {} at {}: {error}",
            source.display(),
            destination.display()
        ))
    })?;
    Ok(())
}

fn write_manifest(path: &Path, manifest: &BootAssetsManifest) -> BoxliteResult<()> {
    use std::io::Write;

    let bytes = serde_json::to_vec_pretty(manifest).map_err(|error| {
        BoxliteError::Internal(format!("failed to serialize boot assets manifest: {error}"))
    })?;
    let mut file = std::fs::File::create(path).map_err(|error| {
        BoxliteError::Storage(format!(
            "failed to create boot assets manifest {}: {error}",
            path.display()
        ))
    })?;
    file.write_all(&bytes).map_err(|error| {
        BoxliteError::Storage(format!(
            "failed to write boot assets manifest {}: {error}",
            path.display()
        ))
    })?;
    file.sync_all().map_err(|error| {
        BoxliteError::Storage(format!(
            "failed to sync boot assets manifest {}: {error}",
            path.display()
        ))
    })
}

fn verify_checksum(label: &str, path: &Path, expected: &str) -> BoxliteResult<()> {
    let actual = sha256_file(path)?;
    if actual != expected {
        return Err(BoxliteError::Storage(format!(
            "staged custom {label} checksum mismatch at {}: expected {expected}, got {actual}",
            path.display()
        )));
    }
    Ok(())
}

fn validate_generation_name(generation: &str) -> BoxliteResult<()> {
    if generation.is_empty()
        || generation.len() > 64
        || !generation
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(BoxliteError::Storage(format!(
            "invalid boot assets generation name: {generation:?}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::layout::FsLayoutConfig;

    fn valid_format() -> KernelFormat {
        #[cfg(target_arch = "x86_64")]
        return KernelFormat::Elf;
        #[cfg(target_arch = "aarch64")]
        return KernelFormat::PeGz;
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        return KernelFormat::Raw;
    }

    fn fixture() -> (
        tempfile::TempDir,
        BoxFilesystemLayout,
        KernelOptions,
        PathBuf,
        PathBuf,
    ) {
        let temp = tempfile::tempdir().unwrap();
        let layout = BoxFilesystemLayout::new(
            temp.path().join("box"),
            FsLayoutConfig::without_bind_mount(),
            false,
        );
        let kernel = temp.path().join("vmlinux");
        let initramfs = temp.path().join("initramfs.img");
        std::fs::write(&kernel, b"kernel bytes").unwrap();
        std::fs::write(&initramfs, b"initramfs bytes").unwrap();
        let configured = KernelOptions::new(&kernel)
            .with_format(valid_format())
            .with_initramfs(&initramfs)
            .with_command_line("console=ttyS0");
        (temp, layout, configured, kernel, initramfs)
    }

    #[test]
    fn stage_publishes_complete_generation() {
        let (_temp, layout, configured, kernel, initramfs) = fixture();
        let prepared = BootAssetStore::new(layout.clone())
            .stage(&configured)
            .unwrap();

        assert!(layout.boot_dir().join(MANIFEST_FILE).is_file());
        assert!(
            prepared
                .path
                .starts_with(layout.boot_dir().join(GENERATIONS_DIR))
        );
        assert_eq!(
            std::fs::read(&prepared.path).unwrap(),
            std::fs::read(kernel).unwrap()
        );
        assert_eq!(
            std::fs::read(prepared.initramfs.as_ref().unwrap()).unwrap(),
            std::fs::read(initramfs).unwrap()
        );
        assert_eq!(prepared.format, valid_format());
        assert_eq!(prepared.command_line.as_deref(), Some("console=ttyS0"));
    }

    #[test]
    fn stage_prunes_superseded_generations_after_publishing_manifest() {
        let (_temp, layout, configured, _kernel, _initramfs) = fixture();
        let store = BootAssetStore::new(layout.clone());
        let first = store.stage(&configured).unwrap();

        let second = store.stage(&configured).unwrap();

        assert_ne!(first.path, second.path);
        assert!(!first.path.exists());
        assert!(second.path.is_file());
        let generations = std::fs::read_dir(layout.boot_dir().join(GENERATIONS_DIR))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(generations.len(), 1);
    }

    #[test]
    fn restart_reuses_generation_after_sources_are_removed() {
        let (_temp, layout, configured, kernel, initramfs) = fixture();
        let store = BootAssetStore::new(layout);
        let staged = store.stage(&configured).unwrap();
        std::fs::remove_file(kernel).unwrap();
        std::fs::remove_file(initramfs).unwrap();

        let reused = store.prepare(&configured).unwrap();

        assert_eq!(reused, staged);
    }

    #[test]
    fn restart_rejects_corrupt_staged_kernel_without_falling_back() {
        let (_temp, layout, configured, _kernel, _initramfs) = fixture();
        let store = BootAssetStore::new(layout);
        let staged = store.stage(&configured).unwrap();
        std::fs::write(staged.path, b"tampered").unwrap();

        let error = store.prepare(&configured).unwrap_err();

        assert!(error.to_string().contains("checksum mismatch"), "{error}");
    }

    #[test]
    fn restart_migrates_legacy_assets_without_original_sources() {
        let (temp, layout, configured, kernel, initramfs) = fixture();
        std::fs::create_dir_all(layout.boot_dir()).unwrap();
        std::fs::copy(&kernel, layout.boot_dir().join(LEGACY_KERNEL_FILE)).unwrap();
        std::fs::copy(&initramfs, layout.boot_dir().join(LEGACY_INITRAMFS_FILE)).unwrap();
        std::fs::remove_file(kernel).unwrap();
        std::fs::remove_file(initramfs).unwrap();
        assert!(temp.path().exists());

        let prepared = BootAssetStore::new(layout.clone())
            .prepare(&configured)
            .unwrap();

        assert!(layout.boot_dir().join(MANIFEST_FILE).is_file());
        assert!(
            prepared
                .path
                .starts_with(layout.boot_dir().join(GENERATIONS_DIR))
        );
        assert!(!layout.boot_dir().join(LEGACY_KERNEL_FILE).exists());
        assert!(!layout.boot_dir().join(LEGACY_INITRAMFS_FILE).exists());
    }

    #[test]
    fn generation_name_rejects_path_traversal() {
        assert!(validate_generation_name("../outside").is_err());
        assert!(validate_generation_name("valid_123-name").is_ok());
    }

    #[test]
    fn cancelled_boot_assets_task_retains_init_ctx_and_op_lock_until_blocking_write_finishes() {
        use std::future::Future;
        use std::sync::Arc;
        use std::task::{Context, Poll, Waker};
        use std::time::Duration;

        let rt = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();

        rt.block_on(async {
            let (_temp, layout, configured, _kernel, _initramfs) = fixture();
            let home = tempfile::tempdir().unwrap();
            let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(
                crate::runtime::options::BoxliteOptions {
                    home_dir: home.path().into(),
                    ..Default::default()
                },
            )
            .unwrap();

            let id = crate::runtime::id::BoxIDMint::mint();
            let mut options = crate::runtime::options::BoxOptions::default();
            options.advanced.kernel = Some(configured);
            let config = crate::litebox::config::BoxConfig {
                id: id.clone(),
                name: None,
                created_at: chrono::Utc::now(),
                container: crate::litebox::config::ContainerRuntimeConfig {
                    id: crate::runtime::types::ContainerID::new(),
                },
                options,
                engine_kind: crate::vmm::VmmKind::Libkrun,
                box_home: layout.root().to_path_buf(),
            };
            let mut state = crate::runtime::types::BoxState::new();
            let lock_id = runtime.lock_manager.allocate().unwrap();
            state.set_lock_id(lock_id);
            runtime.box_manager.add_box(&config, &state).unwrap();

            let locker = runtime.lock_manager.retrieve(lock_id).unwrap();
            let op_lock = crate::lock::OwnedLockGuard::new_async(Arc::clone(&locker)).await;

            let mut ctx = crate::litebox::init::types::InitPipelineContext::new(
                config,
                runtime.clone(),
                false,
                false,
                None,
            );
            ctx.layout = Some(layout.clone());
            ctx.guard.set_operation_lock(op_lock);
            let ctx = Arc::new(tokio::sync::Mutex::new(ctx));
            let ctx_weak = Arc::downgrade(&ctx);

            // Occupy the single blocking worker so BootAssetsTask's write is
            // queued in-flight when we cancel its future.
            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let blocker = tokio::task::spawn_blocking(move || {
                let _ = started_tx.send(());
                let _ = release_rx.recv();
            });
            started_rx.await.unwrap();

            let mut task_fut = Box::pin(Box::new(BootAssetsTask).run(Arc::clone(&ctx)));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(
                matches!(task_fut.as_mut().poll(&mut cx), Poll::Pending),
                "BootAssetsTask should park waiting for spawn_blocking"
            );

            // Cancel the task and drop the caller's ctx handle while the
            // blocking boot-assets write is still pending.
            drop(task_fut);
            drop(ctx);

            assert_eq!(
                ctx_weak.strong_count(),
                1,
                "in-flight boot_assets spawn_blocking must retain InitCtx (and CleanupGuard/op_lock) until write completes"
            );
            assert!(
                crate::lock::LockGuard::try_new(locker.as_ref()).is_none(),
                "op_lock must remain held while boot_assets write is in-flight"
            );
            assert!(
                !layout.boot_dir().join(MANIFEST_FILE).exists(),
                "boot assets manifest should not exist before blocker releases"
            );

            // Release the blocking worker and confirm the write completes
            // before CleanupGuard drops and releases op_lock.
            release_tx.send(()).unwrap();
            blocker.await.unwrap();

            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            loop {
                let unlocked = crate::lock::LockGuard::try_new(locker.as_ref()).is_some();
                let failed = runtime
                    .box_manager
                    .update_box(&id)
                    .is_ok_and(|s| s.status == crate::litebox::BoxStatus::Failed);
                if unlocked && failed {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "timed out waiting for rollback after boot_assets write finished"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }

            assert!(
                layout.boot_dir().join(MANIFEST_FILE).is_file(),
                "boot_assets write should have finished before op_lock released"
            );
            assert_eq!(ctx_weak.strong_count(), 0);
            assert_eq!(
                runtime.box_manager.update_box(&id).unwrap().status,
                crate::litebox::BoxStatus::Failed
            );
        });
    }

    #[test]
    fn try_defer_boot_assets_canonicalizes_elf_and_skips_writes() {
        let temp = tempfile::tempdir().unwrap();
        let layout = BoxFilesystemLayout::new(
            temp.path().join("box"),
            FsLayoutConfig::without_bind_mount(),
            false,
        );
        let real_kernel = temp.path().join("vmlinux");
        std::fs::write(&real_kernel, b"\x7fELF-deferred").unwrap();
        #[cfg(unix)]
        let kernel_arg = {
            let link = temp.path().join("vmlinux-link");
            std::os::unix::fs::symlink(&real_kernel, &link).unwrap();
            link
        };
        #[cfg(not(unix))]
        let kernel_arg = real_kernel.clone();

        #[cfg(target_arch = "x86_64")]
        {
            let configured = KernelOptions::new(&kernel_arg)
                .with_format(KernelFormat::Elf)
                .with_command_line("console=hvc0");
            let prepared = try_defer_boot_assets(&configured, &layout)
                .unwrap()
                .expect("ELF kernel without initramfs or staged assets must defer");
            assert_eq!(prepared.path, real_kernel.canonicalize().unwrap());
            assert_eq!(prepared.format, KernelFormat::Elf);
            assert!(prepared.initramfs.is_none());
            assert_eq!(prepared.command_line.as_deref(), Some("console=hvc0"));
            assert!(!layout.boot_dir().exists());

            // Non-ELF format must not defer.
            let raw = KernelOptions::new(&kernel_arg).with_format(KernelFormat::Raw);
            assert!(try_defer_boot_assets(&raw, &layout).unwrap().is_none());
        }

        // Presence of initramfs must not defer.
        let initramfs = temp.path().join("initramfs.img");
        std::fs::write(&initramfs, b"initramfs").unwrap();
        let with_initramfs = KernelOptions::new(&kernel_arg)
            .with_format(valid_format())
            .with_initramfs(&initramfs);
        assert!(
            try_defer_boot_assets(&with_initramfs, &layout)
                .unwrap()
                .is_none()
        );

        // Existing manifest or legacy kernel (including dangling symlink) must not defer.
        let configured = KernelOptions::new(&kernel_arg).with_format(valid_format());
        std::fs::create_dir_all(layout.boot_dir()).unwrap();
        std::fs::write(layout.boot_dir().join(MANIFEST_FILE), b"{}").unwrap();
        assert!(
            try_defer_boot_assets(&configured, &layout)
                .unwrap()
                .is_none()
        );
        std::fs::remove_file(layout.boot_dir().join(MANIFEST_FILE)).unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                temp.path().join("missing-target"),
                layout.boot_dir().join(MANIFEST_FILE),
            )
            .unwrap();
            assert!(
                try_defer_boot_assets(&configured, &layout)
                    .unwrap()
                    .is_none()
            );
            std::fs::remove_file(layout.boot_dir().join(MANIFEST_FILE)).unwrap();
        }

        std::fs::write(layout.boot_dir().join(LEGACY_KERNEL_FILE), b"legacy").unwrap();
        assert!(
            try_defer_boot_assets(&configured, &layout)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn stage_boot_assets_blocking_retains_init_ctx_and_op_lock_when_cancelled() {
        use std::future::Future;
        use std::sync::Arc;
        use std::task::{Context, Poll, Waker};
        use std::time::Duration;

        let rt = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();

        rt.block_on(async {
            let (_temp, layout, configured, _kernel, _initramfs) = fixture();
            let home = tempfile::tempdir().unwrap();
            let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(
                crate::runtime::options::BoxliteOptions {
                    home_dir: home.path().into(),
                    ..Default::default()
                },
            )
            .unwrap();

            let id = crate::runtime::id::BoxIDMint::mint();
            let mut options = crate::runtime::options::BoxOptions::default();
            options.advanced.kernel = Some(configured.clone());
            let config = crate::litebox::config::BoxConfig {
                id: id.clone(),
                name: None,
                created_at: chrono::Utc::now(),
                container: crate::litebox::config::ContainerRuntimeConfig {
                    id: crate::runtime::types::ContainerID::new(),
                },
                options,
                engine_kind: crate::vmm::VmmKind::Libkrun,
                box_home: layout.root().to_path_buf(),
            };
            let mut state = crate::runtime::types::BoxState::new();
            let lock_id = runtime.lock_manager.allocate().unwrap();
            state.set_lock_id(lock_id);
            runtime.box_manager.add_box(&config, &state).unwrap();

            let locker = runtime.lock_manager.retrieve(lock_id).unwrap();
            let op_lock = crate::lock::OwnedLockGuard::new_async(Arc::clone(&locker)).await;

            let mut ctx = crate::litebox::init::types::InitPipelineContext::new(
                config,
                runtime.clone(),
                false,
                false,
                None,
            );
            ctx.layout = Some(layout.clone());
            ctx.guard.set_operation_lock(op_lock);
            let ctx = Arc::new(tokio::sync::Mutex::new(ctx));
            let ctx_weak = Arc::downgrade(&ctx);

            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let blocker = tokio::task::spawn_blocking(move || {
                let _ = started_tx.send(());
                let _ = release_rx.recv();
            });
            started_rx.await.unwrap();

            let mut fut = Box::pin(stage_boot_assets_blocking(&ctx, layout.clone(), configured));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Pending));

            drop(fut);
            drop(ctx);

            assert_eq!(ctx_weak.strong_count(), 1);
            assert!(crate::lock::LockGuard::try_new(locker.as_ref()).is_none());
            assert!(!layout.boot_dir().join(MANIFEST_FILE).exists());

            release_tx.send(()).unwrap();
            blocker.await.unwrap();

            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            loop {
                if crate::lock::LockGuard::try_new(locker.as_ref()).is_some()
                    && runtime
                        .box_manager
                        .update_box(&id)
                        .is_ok_and(|s| s.status == crate::litebox::BoxStatus::Failed)
                {
                    break;
                }
                assert!(tokio::time::Instant::now() < deadline);
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(layout.boot_dir().join(MANIFEST_FILE).is_file());
            assert_eq!(ctx_weak.strong_count(), 0);
        });
    }
}
