//! Application-level post-bootstrap snapshot template lookup, locking,
//! validation, and atomic publication.
//!
//! Only image-backed Native boxes matching [`AppSnapshotConfig`] are eligible.
//! Published templates store `meta.json` in `<key>/`, with each immutable
//! generation isolated in its own `0700` directory
//! `roots/<key>-<gen_uuid>/{state,memory,root.qcow2}` (files `0400`).

#![cfg_attr(
    not(all(feature = "native", target_os = "linux", target_arch = "x86_64")),
    allow(dead_code)
)]

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::UNIX_EPOCH;

use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::experimental::custom_kernel::KernelFormat;
use crate::images::ContainerImageConfig;
use crate::litebox::archive::{MEMORY_FILENAME, STATE_FILENAME, sha256_file};
use crate::portal::interfaces::ContainerRootfsInitConfig;
use crate::runtime::app_snapshot::{AppSnapshotConfig, AppSnapshotProfile};
use crate::runtime::id::BoxID;
use crate::runtime::options::{BoxOptions, OutboundNetworkConfig, RootfsSpec};
use crate::util::find_binary;
use crate::vmm::checkpoint::{checkpoint_capture_dir, remove_capture_dir_ignore_not_found};
use crate::vmm::{CheckpointFiles, DiskFormat, InstanceSpec, PreparedKernel, VmmKind};

/// Bump when app-level template layout, snapshot metadata, or restore protocol changes.
pub(crate) const APP_TEMPLATE_SCHEMA_VERSION: u32 = 1;

/// Template kind tag written to `meta.json` for app-level post-bootstrap snapshots.
pub(crate) const APP_TEMPLATE_KIND: &str = "app_post_bootstrap";

/// Subdirectory under template root holding isolated per-generation directories.
pub(crate) const TEMPLATE_ROOTS_DIR: &str = "roots";

/// Backing qcow2 filename stored inside each `roots/<key>-<gen_uuid>/` directory.
pub(crate) const TEMPLATE_ROOT_QCOW2_FILE: &str = "root.qcow2";

/// Metadata filename stored inside each `<key>/` template directory.
pub(crate) const TEMPLATE_META_FILE: &str = "meta.json";

/// Returns `true` when every entry in `options.volumes` is a plain host
/// directory or single-file bind (no managed volume, `sub_path`, or cloud
/// compatibility marker).
fn plain_volumes_only(volumes: &[crate::runtime::options::VolumeSpec]) -> bool {
    volumes.iter().all(|vol| {
        vol.managed_volume.is_none() && vol.sub_path.is_none() && !vol.has_cloud_compat_marker()
    })
}

/// Returns all matching [`AppSnapshotProfile`] candidates when a box satisfies
/// platform-independent eligibility rules for an application-level snapshot template.
#[allow(clippy::too_many_arguments)]
pub(crate) fn match_eligible_app_snapshot_profiles_core<'a>(
    app_snapshots: &'a AppSnapshotConfig,
    search_registries: &[String],
    spec: &InstanceSpec,
    options: &BoxOptions,
    _outbound_policy: Option<&OutboundNetworkConfig>,
    rootfs_init: &ContainerRootfsInitConfig,
    reuse_rootfs: bool,
    auto_start: bool,
    declared_mounts_eligible: bool,
) -> Vec<&'a AppSnapshotProfile> {
    if AppSnapshotConfig::has_container_overrides(options) {
        return Vec::new();
    }
    if spec.engine != VmmKind::Native {
        return Vec::new();
    }
    if reuse_rootfs || !auto_start || !declared_mounts_eligible {
        return Vec::new();
    }
    if spec.checkpoint_restore.is_some() {
        return Vec::new();
    }
    if !matches!(options.rootfs, RootfsSpec::Image(_)) {
        return Vec::new();
    }
    if matches!(&spec.kernel, Some(kernel) if kernel.format != KernelFormat::Elf) {
        return Vec::new();
    }
    if !matches!(
        rootfs_init,
        ContainerRootfsInitConfig::DiskImage { device, .. } if device == "/dev/vda"
    ) {
        return Vec::new();
    }
    if spec.guest_rootfs.is_some() {
        return Vec::new();
    }
    let devices = spec.block_devices.devices();
    let valid_devices = devices.len() == 1
        && devices[0].block_id == "vda"
        && devices[0].format == DiskFormat::Qcow2
        && !devices[0].read_only;
    if !valid_devices {
        return Vec::new();
    }
    if !plain_volumes_only(&options.volumes)
        || !options.mounts.is_empty()
        || !options.ports.is_empty()
        || !options.secrets.is_empty()
    {
        return Vec::new();
    }
    app_snapshots
        .find_matching_profiles(options, search_registries)
        .into_iter()
        .filter(|profile| spec.nested_virtualization == profile.nested_virtualization)
        .collect()
}

/// Returns the first matching [`AppSnapshotProfile`] when a box satisfies all
/// platform-independent eligibility rules for an application-level snapshot template.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn match_eligible_app_snapshot_profile_core<'a>(
    app_snapshots: &'a AppSnapshotConfig,
    search_registries: &[String],
    spec: &InstanceSpec,
    options: &BoxOptions,
    outbound_policy: Option<&OutboundNetworkConfig>,
    rootfs_init: &ContainerRootfsInitConfig,
    reuse_rootfs: bool,
    auto_start: bool,
    declared_mounts_eligible: bool,
) -> Option<&'a AppSnapshotProfile> {
    match_eligible_app_snapshot_profiles_core(
        app_snapshots,
        search_registries,
        spec,
        options,
        outbound_policy,
        rootfs_init,
        reuse_rootfs,
        auto_start,
        declared_mounts_eligible,
    )
    .into_iter()
    .next()
}

/// Checks platform-independent preconditions shared by Stage 2 tasks
/// (`ContainerRootfsTask` and `BootAssetsTask`) before `VmmSpawnTask` builds
/// the full `InstanceSpec`.
pub(crate) fn app_snapshot_preflight_eligible_core(
    ctx: &crate::litebox::init::types::InitPipelineContext,
) -> bool {
    !ctx.skip_app_snapshot
        && ctx.runtime.app_snapshots().enabled
        && !ctx.reuse_rootfs
        && matches!(ctx.config.options.rootfs, RootfsSpec::Image(_))
        && ctx.runtime.app_snapshots().matches_box(
            &ctx.config.options,
            ctx.runtime.app_snapshot_search_registries(),
        )
        && ctx.config.engine_kind == VmmKind::Native
        && ctx.auto_start
        && !ctx.checkpoint_restore
        && ctx
            .declared
            .as_ref()
            .is_none_or(|mounts| mounts.has_only_plain_creation_volumes())
        && plain_volumes_only(&ctx.config.options.volumes)
        && ctx.config.options.mounts.is_empty()
        && ctx.config.options.ports.is_empty()
        && ctx.config.options.secrets.is_empty()
}

/// Checks host platform and shared preconditions for Stage 2 app-snapshot
/// fast paths (`ContainerRootfsTask` deferred COW disk creation and
/// `BootAssetsTask` deferred staging).
pub(crate) fn app_snapshot_preflight_eligible(
    ctx: &crate::litebox::init::types::InitPipelineContext,
) -> bool {
    cfg!(all(
        feature = "native",
        target_os = "linux",
        target_arch = "x86_64"
    )) && app_snapshot_preflight_eligible_core(ctx)
}

/// Checks platform, jailer readiness, and pure eligibility rules and returns
/// all matching [`AppSnapshotProfile`] candidates for application-level snapshot reuse.
#[allow(clippy::too_many_arguments)]
pub(crate) fn find_eligible_app_snapshot_profiles<'a>(
    app_snapshots: &'a AppSnapshotConfig,
    search_registries: &[String],
    box_id: &BoxID,
    spec: &InstanceSpec,
    options: &BoxOptions,
    outbound_policy: Option<&OutboundNetworkConfig>,
    rootfs_init: &ContainerRootfsInitConfig,
    reuse_rootfs: bool,
    auto_start: bool,
    declared_mounts_eligible: bool,
) -> Vec<&'a AppSnapshotProfile> {
    if !cfg!(all(
        feature = "native",
        target_os = "linux",
        target_arch = "x86_64"
    )) {
        return Vec::new();
    }
    if options.advanced.security.jailer_enabled
        && crate::jailer::verify_jailed_restore_ready(box_id).is_err()
    {
        return Vec::new();
    }
    match_eligible_app_snapshot_profiles_core(
        app_snapshots,
        search_registries,
        spec,
        options,
        outbound_policy,
        rootfs_init,
        reuse_rootfs,
        auto_start,
        declared_mounts_eligible,
    )
}

/// Checks platform, jailer readiness, and pure eligibility rules and returns
/// the first matching [`AppSnapshotProfile`] for application-level snapshot reuse.
#[cfg(all(
    test,
    not(all(feature = "native", target_os = "linux", target_arch = "x86_64"))
))]
#[allow(clippy::too_many_arguments)]
pub(crate) fn find_eligible_app_snapshot_profile<'a>(
    app_snapshots: &'a AppSnapshotConfig,
    search_registries: &[String],
    box_id: &BoxID,
    spec: &InstanceSpec,
    options: &BoxOptions,
    outbound_policy: Option<&OutboundNetworkConfig>,
    rootfs_init: &ContainerRootfsInitConfig,
    reuse_rootfs: bool,
    auto_start: bool,
    declared_mounts_eligible: bool,
) -> Option<&'a AppSnapshotProfile> {
    find_eligible_app_snapshot_profiles(
        app_snapshots,
        search_registries,
        box_id,
        spec,
        options,
        outbound_policy,
        rootfs_init,
        reuse_rootfs,
        auto_start,
        declared_mounts_eligible,
    )
    .into_iter()
    .next()
}

/// Canonical inputs hashed into an application-level template key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct AppTemplateKeyInput {
    pub(crate) schema_version: u32,
    pub(crate) template_kind: String,
    pub(crate) arch: String,
    pub(crate) engine: String,
    pub(crate) cpus: u8,
    pub(crate) max_cpus: u8,
    pub(crate) memory_mib: u32,
    pub(crate) hotplug_mib: u32,
    pub(crate) network_enabled: bool,
    pub(crate) nested_virtualization: bool,
    pub(crate) isolate_mounts: bool,
    pub(crate) kernel_fingerprint: Option<String>,
    pub(crate) initramfs_fingerprint: Option<String>,
    pub(crate) kernel_command_line: Option<String>,
    pub(crate) guest_rootfs_fingerprint: Option<String>,
    pub(crate) shim_fingerprint: String,
    pub(crate) guest_env: Vec<(String, String)>,
    pub(crate) image_manifest_digest: String,
    pub(crate) base_disk_canonical_path: String,
    pub(crate) base_disk_len: u64,
    pub(crate) base_disk_mtime_nanos: u128,
    pub(crate) disk_virtual_size: u64,
    pub(crate) container_entrypoint: Vec<String>,
    pub(crate) container_cmd: Vec<String>,
    pub(crate) container_user: Option<String>,
    pub(crate) container_working_dir: Option<String>,
    pub(crate) container_env: Vec<(String, String)>,
    pub(crate) container_tty: bool,
    pub(crate) container_resources: (i64, i64, i64),
    pub(crate) container_security_json: String,
    pub(crate) auto_start: bool,
    pub(crate) warmup_cmd: Option<Vec<String>>,
}

/// Shared inputs for computing a deterministic app-level template key across
/// both box restore (`vmm_spawn`) and explicit prepare (`app_snapshot_prepare`).
pub(crate) struct AppTemplateKeyParts {
    pub(crate) cpus: u8,
    pub(crate) max_cpus: u8,
    pub(crate) memory_mib: u32,
    pub(crate) hotplug_mib: u32,
    pub(crate) network_enabled: bool,
    pub(crate) nested_virtualization: bool,
    pub(crate) isolate_mounts: bool,
    pub(crate) kernel: Option<PreparedKernel>,
    pub(crate) boot_dir: Option<PathBuf>,
    pub(crate) guest_rootfs_path: Option<PathBuf>,
    pub(crate) guest_env: Vec<(String, String)>,
    pub(crate) image_manifest_digest: String,
    pub(crate) base_disk_path: PathBuf,
    pub(crate) disk_virtual_size: u64,
    pub(crate) image_config: ContainerImageConfig,
    pub(crate) options: BoxOptions,
    pub(crate) auto_start: bool,
    pub(crate) warmup_cmd: Option<Vec<String>>,
}

fn is_sha256_digest(value: &str) -> bool {
    value.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// Read the verified SHA-256 digests recorded by `BootAssetsTask` in `boot/current.json`
/// so callers avoid re-hashing the per-box copied kernel generation.
///
/// Returned digests preserve the `"sha256:<64 lowercase hex>"` format produced
/// by [`sha256_file`] and [`cached_file_fingerprint`].
pub(crate) fn read_boot_assets_digests(
    boot_dir: &Path,
    kernel: &PreparedKernel,
) -> Option<(String, Option<String>)> {
    #[derive(Deserialize)]
    struct BootAssetsManifestRef {
        version: u32,
        generation: String,
        kernel_sha256: String,
        #[serde(default)]
        initramfs_sha256: Option<String>,
    }

    let bytes = fs::read(boot_dir.join("current.json")).ok()?;
    let manifest: BootAssetsManifestRef = serde_json::from_slice(&bytes).ok()?;
    if manifest.version != 1 || manifest.generation.is_empty() {
        return None;
    }
    let expected_gen_dir = boot_dir.join("generations").join(&manifest.generation);
    if kernel.path.parent() != Some(expected_gen_dir.as_path()) {
        return None;
    }
    if !is_sha256_digest(&manifest.kernel_sha256) {
        return None;
    }
    match (kernel.initramfs.as_deref(), manifest.initramfs_sha256) {
        (None, None) => Some((manifest.kernel_sha256, None)),
        (Some(initramfs_path), Some(initramfs_sha256))
            if initramfs_path.parent() == Some(expected_gen_dir.as_path())
                && is_sha256_digest(&initramfs_sha256) =>
        {
            Some((manifest.kernel_sha256, Some(initramfs_sha256)))
        }
        _ => None,
    }
}

/// Compute the deterministic app-level template key from shared runtime inputs.
#[cfg(not(test))]
pub(crate) async fn compute_app_template_key_from_parts(
    parts: AppTemplateKeyParts,
) -> BoxliteResult<String> {
    compute_app_template_key_from_parts_inner(parts)
        .await
        .map(|(key, _)| key)
}

type BootAssetsDigests = (String, Option<String>);
type KeyWithKernelDigests = (String, Option<BootAssetsDigests>);

/// Compute the deterministic app-level template key and return the exact
/// `(kernel_sha256, initramfs_sha256)` digests hashed into the key when a
/// custom kernel is present.
#[cfg_attr(
    not(any(
        test,
        all(feature = "native", target_os = "linux", target_arch = "x86_64")
    )),
    allow(dead_code)
)]
pub(crate) async fn compute_app_template_key_and_kernel_digests(
    parts: AppTemplateKeyParts,
    #[cfg(test)] shim_path_override: Option<PathBuf>,
) -> BoxliteResult<KeyWithKernelDigests> {
    compute_app_template_key_from_parts_inner(
        parts,
        #[cfg(test)]
        shim_path_override,
    )
    .await
}

#[cfg(test)]
pub(crate) async fn compute_app_template_key_from_parts_with_shim(
    parts: AppTemplateKeyParts,
    shim_path_override: Option<PathBuf>,
) -> BoxliteResult<String> {
    compute_app_template_key_and_kernel_digests(parts, shim_path_override)
        .await
        .map(|(key, _)| key)
}

#[cfg(test)]
pub(crate) fn fake_shim_override_for_test(dir: &Path) -> Option<PathBuf> {
    if find_binary("boxlite-shim").is_ok() {
        return None;
    }
    let fake_shim = dir.join("boxlite-shim");
    fs::write(&fake_shim, b"fake-shim").expect("write fake shim");
    set_mode(&fake_shim, 0o755).expect("chmod fake shim");
    Some(fake_shim)
}

async fn compute_app_template_key_from_parts_inner(
    parts: AppTemplateKeyParts,
    #[cfg(test)] shim_path_override: Option<PathBuf>,
) -> BoxliteResult<KeyWithKernelDigests> {
    let resources = super::guest_init::container_resources(&parts.options)?;
    let cpu_period_us = i64::try_from(resources.cpu_period_us).map_err(|_| {
        BoxliteError::Internal(format!(
            "cpu_period_us overflows i64: {}",
            resources.cpu_period_us
        ))
    })?;
    let resolved_security = parts.options.advanced.resolve_container_security()?;
    #[derive(Serialize)]
    struct SecurityKeyPayload<'a> {
        capabilities: &'a crate::runtime::advanced_options::ContainerCapabilities,
        linux: LinuxSecurityKeyPayload<'a>,
        mount: MountSecurityKeyPayload<'a>,
    }
    #[derive(Serialize)]
    struct LinuxSecurityKeyPayload<'a> {
        readonly_paths: &'a [String],
        cgroup_namespace: bool,
    }
    #[derive(Serialize)]
    struct MountSecurityKeyPayload<'a> {
        options: &'a [String],
    }
    let security_json = serde_json::to_string(&SecurityKeyPayload {
        capabilities: &resolved_security.capabilities,
        linux: LinuxSecurityKeyPayload {
            readonly_paths: &resolved_security.linux.readonly_paths,
            cgroup_namespace: resolved_security.linux.cgroup_namespace,
        },
        mount: MountSecurityKeyPayload {
            options: &resolved_security.mount.options,
        },
    })
    .map_err(|error| {
        BoxliteError::Internal(format!(
            "failed to serialize container security config: {error}"
        ))
    })?;

    let AppTemplateKeyParts {
        cpus,
        max_cpus,
        memory_mib,
        hotplug_mib,
        network_enabled,
        nested_virtualization,
        isolate_mounts,
        kernel,
        boot_dir,
        guest_rootfs_path,
        guest_env,
        image_manifest_digest,
        base_disk_path,
        disk_virtual_size,
        image_config,
        options,
        auto_start,
        warmup_cmd,
    } = parts;
    let container_tty = options.tty;

    tokio::task::spawn_blocking(move || -> BoxliteResult<KeyWithKernelDigests> {
        let (kernel_fingerprint, initramfs_fingerprint, kernel_command_line) = match kernel {
            Some(kernel) => {
                let (kernel_fp, initramfs_fp) = if let Some(digests) = boot_dir
                    .as_deref()
                    .and_then(|dir| read_boot_assets_digests(dir, &kernel))
                {
                    digests
                } else {
                    // Always fingerprint the actual staged files when manifest digests
                    // are unavailable rather than trusting a same-length source path.
                    let kernel_fp = cached_file_fingerprint(&kernel.path)?;
                    let initramfs_fp = kernel
                        .initramfs
                        .as_deref()
                        .map(cached_file_fingerprint)
                        .transpose()?;
                    (kernel_fp, initramfs_fp)
                };
                (Some(kernel_fp), initramfs_fp, kernel.command_line)
            }
            None => (None, None, None),
        };
        let kernel_digests = kernel_fingerprint
            .clone()
            .map(|k| (k, initramfs_fingerprint.clone()));
        let guest_rootfs_fingerprint = guest_rootfs_path
            .as_deref()
            .map(cached_file_fingerprint)
            .transpose()?;
        #[cfg(test)]
        let shim_path = match shim_path_override {
            Some(path) => path,
            None => find_binary("boxlite-shim")?,
        };
        #[cfg(not(test))]
        let shim_path = find_binary("boxlite-shim")?;
        let shim_fingerprint = cached_file_fingerprint(&shim_path)?;

        let base_canonical = fs::canonicalize(&base_disk_path).map_err(|error| {
            BoxliteError::Engine(format!(
                "cannot canonicalize base disk {}: {error}",
                base_disk_path.display()
            ))
        })?;
        let base_meta = fs::metadata(&base_canonical).map_err(|error| {
            BoxliteError::Engine(format!(
                "cannot stat base disk {}: {error}",
                base_canonical.display()
            ))
        })?;
        let base_mtime_nanos = base_meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);

        let container_env = image_config
            .env
            .iter()
            .map(|entry| match entry.split_once('=') {
                Some((k, v)) => (k.to_string(), v.to_string()),
                None => (entry.clone(), String::new()),
            })
            .collect();

        let key_input = AppTemplateKeyInput {
            schema_version: APP_TEMPLATE_SCHEMA_VERSION,
            template_kind: APP_TEMPLATE_KIND.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            engine: "native".to_string(),
            cpus,
            max_cpus,
            memory_mib,
            hotplug_mib,
            network_enabled,
            nested_virtualization,
            isolate_mounts,
            kernel_fingerprint,
            initramfs_fingerprint,
            kernel_command_line,
            guest_rootfs_fingerprint,
            shim_fingerprint,
            guest_env,
            image_manifest_digest,
            base_disk_canonical_path: base_canonical.to_string_lossy().into_owned(),
            base_disk_len: base_meta.len(),
            base_disk_mtime_nanos: base_mtime_nanos,
            disk_virtual_size,
            container_entrypoint: image_config.entrypoint,
            container_cmd: image_config.cmd,
            container_user: (!image_config.user.is_empty()).then_some(image_config.user),
            container_working_dir: (!image_config.working_dir.is_empty())
                .then_some(image_config.working_dir),
            container_env,
            container_tty,
            container_resources: (
                resources.cpu_quota_us,
                cpu_period_us,
                resources.memory_limit_bytes,
            ),
            container_security_json: security_json,
            auto_start,
            warmup_cmd,
        };
        Ok((compute_app_template_key(&key_input), kernel_digests))
    })
    .await
    .map_err(|error| BoxliteError::Engine(format!("app template key task failed: {error}")))?
}

/// Compute the deterministic app-level template key (`app-v1-<sha256[..32]>`).
pub(crate) fn compute_app_template_key(input: &AppTemplateKeyInput) -> String {
    let mut normalized = input.clone();
    normalized.guest_env.sort();
    normalized.container_env.sort();
    let encoded = serde_json::to_vec(&normalized).expect("AppTemplateKeyInput is serializable");
    let digest = Sha256::digest(encoded);
    format!(
        "app-v{}-{}",
        APP_TEMPLATE_SCHEMA_VERSION,
        &hex::encode(digest)[..32]
    )
}

/// Metadata stored as `meta.json` inside each published app-level template directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AppTemplateMeta {
    pub(crate) schema_version: u32,
    pub(crate) template_kind: String,
    pub(crate) key: String,
    pub(crate) container_id: String,
    pub(crate) generation_dir: String,
    pub(crate) state_bytes: u64,
    pub(crate) memory_bytes: u64,
    pub(crate) root_qcow2_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) guest_rootfs_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) guest_rootfs_bytes: Option<u64>,
}

impl AppTemplateMeta {
    /// Returns the immutable per-generation directory under `template_root/roots/`.
    pub(crate) fn generation_path(&self, template_root: &Path) -> PathBuf {
        template_root
            .join(TEMPLATE_ROOTS_DIR)
            .join(&self.generation_dir)
    }

    /// Returns the immutable per-generation state path under `template_root/roots/<gen>/`.
    pub(crate) fn state_path(&self, template_root: &Path) -> PathBuf {
        self.generation_path(template_root).join(STATE_FILENAME)
    }

    /// Returns the immutable per-generation memory path under `template_root/roots/<gen>/`.
    pub(crate) fn memory_path(&self, template_root: &Path) -> PathBuf {
        self.generation_path(template_root).join(MEMORY_FILENAME)
    }

    /// Returns the immutable per-generation backing qcow2 path under `template_root/roots/<gen>/`.
    pub(crate) fn root_qcow2_path(&self, template_root: &Path) -> PathBuf {
        self.generation_path(template_root)
            .join(TEMPLATE_ROOT_QCOW2_FILE)
    }

    /// Returns the immutable per-generation dual-file checkpoint paths under `template_root/roots/<gen>/`.
    pub(crate) fn checkpoint_files(&self, template_root: &Path) -> CheckpointFiles {
        CheckpointFiles {
            state_path: self.state_path(template_root),
            memory_path: self.memory_path(template_root),
        }
    }
}

/// Validated template metadata paired with immutable per-generation checkpoint paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ValidatedAppTemplate {
    pub(crate) meta: AppTemplateMeta,
    pub(crate) checkpoint_files: CheckpointFiles,
}

/// Validates that `dir` holds a complete, matching app-level snapshot template
/// whose `meta.json` (`0400`) points at an isolated private generation directory
/// `template_root/roots/<key>-<gen_uuid>/` (`0700`, non-symlink, owned by the
/// current user on Unix) containing intact `0400` `state`, `memory`, and
/// `root.qcow2` artifacts bound to `expected_base_disk`.
pub(crate) fn validate_app_template_dir(
    template_root: &Path,
    dir: &Path,
    expected_key: &str,
    expected_base_disk: &Path,
) -> Option<ValidatedAppTemplate> {
    validate_template_key(expected_key).ok()?;
    if !is_private_real_dir(template_root) || !is_private_real_dir(dir) {
        return None;
    }
    let roots_dir = template_root.join(TEMPLATE_ROOTS_DIR);
    if !is_private_real_dir(&roots_dir) {
        return None;
    }
    let meta_path = dir.join(TEMPLATE_META_FILE);
    if !is_private_real_file(&meta_path) {
        return None;
    }
    let meta_bytes = fs::read(&meta_path).ok()?;
    let meta: AppTemplateMeta = serde_json::from_slice(&meta_bytes).ok()?;
    if meta.schema_version != APP_TEMPLATE_SCHEMA_VERSION
        || meta.template_kind != APP_TEMPLATE_KIND
        || meta.key != expected_key
        || crate::runtime::types::ContainerID::parse(&meta.container_id).is_none()
        || !validate_generation_dir_name(expected_key, &meta.generation_dir)
        || meta.state_bytes == 0
        || meta.memory_bytes == 0
        || meta.root_qcow2_bytes == 0
    {
        return None;
    }

    match (&meta.guest_rootfs_path, meta.guest_rootfs_bytes) {
        (None, None) => {}
        (Some(path), Some(bytes)) if !path.as_os_str().is_empty() && bytes > 0 => {}
        _ => return None,
    }

    let gen_dir = meta.generation_path(template_root);
    if !is_private_real_dir(&gen_dir) {
        return None;
    }

    let checkpoint_files = meta.checkpoint_files(template_root);
    let root_qcow2_path = meta.root_qcow2_path(template_root);

    if !private_regular_file_matches_size(&checkpoint_files.state_path, meta.state_bytes)
        || !private_regular_file_matches_size(&checkpoint_files.memory_path, meta.memory_bytes)
        || !private_regular_file_matches_size(&root_qcow2_path, meta.root_qcow2_bytes)
    {
        return None;
    }

    if crate::disk::qcow2::has_qcow2_magic(&root_qcow2_path).ok() != Some(true) {
        return None;
    }

    if validate_backing_chain_matches(&root_qcow2_path, expected_base_disk).is_err() {
        return None;
    }

    if let (Some(guest_rootfs_path), Some(guest_rootfs_bytes)) =
        (&meta.guest_rootfs_path, meta.guest_rootfs_bytes)
    {
        let guest_meta = fs::symlink_metadata(guest_rootfs_path).ok()?;
        if !guest_meta.file_type().is_file() || guest_meta.len() != guest_rootfs_bytes {
            return None;
        }
    }

    Some(ValidatedAppTemplate {
        meta,
        checkpoint_files,
    })
}

/// Returns `true` when a snapshot save failure is transient and worth retrying.
pub(crate) fn is_retryable_snapshot_save_error(err: &BoxliteError) -> bool {
    let msg = err.to_string().to_ascii_lowercase();
    msg.contains("pending")
        || msg.contains("in flight")
        || msg.contains("conflicts with a snapshot reset")
}

#[cfg(unix)]
fn is_private_owner_and_mode(uid: u32, expected_uid: u32, mode: u32) -> bool {
    uid == expected_uid && (mode & 0o077) == 0
}

#[cfg(unix)]
fn is_private_file_owner_and_mode(uid: u32, expected_uid: u32, mode: u32) -> bool {
    uid == expected_uid && (mode & 0o777) == 0o400
}

#[cfg(unix)]
fn validate_private_dir_owner_and_mode(
    dir: &Path,
    label: &str,
    uid: u32,
    expected_uid: u32,
    mode: u32,
) -> BoxliteResult<()> {
    if uid != expected_uid {
        return Err(BoxliteError::Config(format!(
            "{label} {} is not owned by current user (uid {uid}, expected {expected_uid})",
            dir.display()
        )));
    }
    let perms = mode & 0o777;
    if perms & 0o077 != 0 {
        return Err(BoxliteError::Config(format!(
            "{label} {} must have private permissions with no group or other access (e.g. 0700); found {perms:04o}",
            dir.display()
        )));
    }
    Ok(())
}

/// Returns `true` when `path` is a real directory (not a symlink) and, on
/// Unix, is owned by the current effective user and grants no group or other
/// permissions (`mode & 0o077 == 0`).
pub(crate) fn is_private_real_dir(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.file_type().is_dir() {
        return false;
    }
    #[cfg(unix)]
    {
        // SAFETY: geteuid has no preconditions.
        let euid = unsafe { libc::geteuid() };
        if !is_private_owner_and_mode(meta.uid(), euid, meta.permissions().mode()) {
            return false;
        }
    }
    true
}

/// Checks that `dir`, if it exists, is a private real directory without
/// modifying its permissions. Missing paths return `Ok(())`.
pub(crate) fn check_existing_private_dir_if_exists(dir: &Path, label: &str) -> BoxliteResult<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => check_existing_private_dir(dir, &meta, label),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(BoxliteError::Engine(format!(
            "cannot stat {label} {}: {error}",
            dir.display()
        ))),
    }
}

fn is_regular_non_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|meta| meta.file_type().is_file())
        .unwrap_or(false)
}

fn is_private_real_file(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.file_type().is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        // SAFETY: geteuid has no preconditions.
        let euid = unsafe { libc::geteuid() };
        if !is_private_file_owner_and_mode(meta.uid(), euid, meta.permissions().mode()) {
            return false;
        }
    }
    true
}

fn private_regular_file_matches_size(path: &Path, expected_len: u64) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.file_type().is_file() || meta.len() != expected_len {
        return false;
    }
    #[cfg(unix)]
    {
        // SAFETY: geteuid has no preconditions.
        let euid = unsafe { libc::geteuid() };
        if !is_private_file_owner_and_mode(meta.uid(), euid, meta.permissions().mode()) {
            return false;
        }
    }
    true
}

fn validate_generation_dir_name(key: &str, dir_name: &str) -> bool {
    let mut components = Path::new(dir_name).components();
    if !matches!(
        (components.next(), components.next()),
        (Some(Component::Normal(_)), None)
    ) {
        return false;
    }
    let prefix = format!("{key}-");
    let Some(gen_id) = dir_name.strip_prefix(&prefix) else {
        return false;
    };
    !gen_id.is_empty() && gen_id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

fn validate_backing_chain_matches(
    qcow2_path: &Path,
    expected_base_disk: &Path,
) -> BoxliteResult<()> {
    let expected_canonical = fs::canonicalize(expected_base_disk).map_err(|error| {
        BoxliteError::Engine(format!(
            "cannot canonicalize expected base disk {}: {error}",
            expected_base_disk.display()
        ))
    })?;
    if !fs::metadata(&expected_canonical)
        .map(|meta| meta.is_file())
        .unwrap_or(false)
    {
        return Err(BoxliteError::Engine(format!(
            "expected base disk {} is not a regular file",
            expected_canonical.display()
        )));
    }
    let backing_chain = crate::disk::read_backing_chain(qcow2_path).map_err(|error| {
        BoxliteError::Engine(format!(
            "app snapshot root disk {} has invalid backing chain: {error}",
            qcow2_path.display()
        ))
    })?;
    if backing_chain.len() != 1 {
        return Err(BoxliteError::Engine(format!(
            "app snapshot root disk {} backing chain must contain exactly one base disk, got {}",
            qcow2_path.display(),
            backing_chain.len()
        )));
    }
    let actual_canonical = fs::canonicalize(&backing_chain[0]).map_err(|error| {
        BoxliteError::Engine(format!(
            "cannot canonicalize app snapshot backing file {}: {error}",
            backing_chain[0].display()
        ))
    })?;
    if actual_canonical != expected_canonical {
        return Err(BoxliteError::Engine(format!(
            "app snapshot root disk backing {} does not match expected base disk {}",
            actual_canonical.display(),
            expected_canonical.display()
        )));
    }
    Ok(())
}

fn validate_template_key(key: &str) -> BoxliteResult<()> {
    let mut components = Path::new(key).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) if !key.is_empty() && key != TEMPLATE_ROOTS_DIR => {
            Ok(())
        }
        _ => Err(BoxliteError::InvalidArgument(format!(
            "invalid app snapshot template key: {key:?}"
        ))),
    }
}

#[derive(Hash, PartialEq, Eq)]
struct FingerprintCacheKey {
    path: PathBuf,
    len: u64,
    mtime_nanos: u128,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
}

/// Cached SHA-256 fingerprint keyed by file path, size, mtime, and (on Unix)
/// `(dev, ino, ctime, ctime_nsec)` so same-length, same-mtime atomic
/// replacements never hit a stale entry.
pub(crate) fn cached_file_fingerprint(path: &Path) -> BoxliteResult<String> {
    static CACHE: OnceLock<StdMutex<HashMap<FingerprintCacheKey, String>>> = OnceLock::new();

    let meta = fs::metadata(path).map_err(|error| {
        BoxliteError::Engine(format!(
            "cannot stat snapshot input {}: {error}",
            path.display()
        ))
    })?;
    let mtime_nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let cache_key = FingerprintCacheKey {
        path: path.to_path_buf(),
        len: meta.len(),
        mtime_nanos,
        #[cfg(unix)]
        dev: meta.dev(),
        #[cfg(unix)]
        ino: meta.ino(),
        #[cfg(unix)]
        ctime: meta.ctime(),
        #[cfg(unix)]
        ctime_nsec: meta.ctime_nsec(),
    };

    let cache = CACHE.get_or_init(|| StdMutex::new(HashMap::new()));
    if let Some(cached) = cache.lock().unwrap().get(&cache_key) {
        return Ok(cached.clone());
    }
    let digest = sha256_file(path)?;
    cache.lock().unwrap().insert(cache_key, digest.clone());
    Ok(digest)
}

/// Holds both an in-process async mutex and a cross-process `flock` for one key.
pub(crate) struct TemplateLockGuard {
    _file_lock: FileLockGuard,
    _async_guard: tokio::sync::OwnedMutexGuard<()>,
}

struct FileLockGuard(File);

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` is an open file descriptor owned by this guard.
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

fn flock_exclusive(path: PathBuf) -> BoxliteResult<FileLockGuard> {
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .map_err(|error| {
            BoxliteError::Engine(format!(
                "cannot open template lock {}: {error}",
                path.display()
            ))
        })?;
    // SAFETY: `file` is a valid open descriptor for the duration of `flock`.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
    if rc != 0 {
        let error = io::Error::last_os_error();
        return Err(BoxliteError::Engine(format!(
            "cannot lock template {}: {error}",
            path.display()
        )));
    }
    Ok(FileLockGuard(file))
}

/// Acquires the in-process mutex and cross-process `flock(LOCK_EX)` for `(root, key)`.
pub(crate) async fn lock_template_key(root: &Path, key: &str) -> BoxliteResult<TemplateLockGuard> {
    type KeyLockMap = HashMap<(PathBuf, String), Arc<tokio::sync::Mutex<()>>>;
    static KEY_LOCKS: OnceLock<StdMutex<KeyLockMap>> = OnceLock::new();

    validate_template_key(key)?;
    ensure_private_template_root(root)?;

    let lock_map = KEY_LOCKS.get_or_init(|| StdMutex::new(HashMap::new()));
    let key_mutex = lock_map
        .lock()
        .unwrap()
        .entry((root.to_path_buf(), key.to_string()))
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone();
    let async_guard = key_mutex.lock_owned().await;

    let lock_path = root.join(format!(".{key}.lock"));
    let file_lock = tokio::task::spawn_blocking(move || flock_exclusive(lock_path))
        .await
        .map_err(|error| BoxliteError::Engine(format!("template lock task failed: {error}")))??;

    Ok(TemplateLockGuard {
        _file_lock: file_lock,
        _async_guard: async_guard,
    })
}

struct StagingDirCleanup {
    path: PathBuf,
    committed: bool,
}

impl Drop for StagingDirCleanup {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

fn copy_file_create_new(src: &Path, dst: &Path) -> io::Result<u64> {
    use std::io::{Read, Seek, SeekFrom, Write};

    const CHUNK_SIZE: usize = 4096;
    let mut src_file = File::open(src)?;
    let mut dst_file = OpenOptions::new().write(true).create_new(true).open(dst)?;
    let result = (|| -> io::Result<u64> {
        let mut buf = vec![0u8; CHUNK_SIZE];
        let mut total_bytes = 0u64;
        loop {
            let n = match src_file.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            };
            let chunk = &buf[..n];
            if chunk.iter().all(|&b| b == 0) {
                dst_file.seek(SeekFrom::Current(n as i64))?;
            } else {
                dst_file.write_all(chunk)?;
            }
            total_bytes += n as u64;
        }
        dst_file.set_len(total_bytes)?;
        dst_file.sync_all()?;
        Ok(total_bytes)
    })();
    if result.is_err() {
        drop(dst_file);
        let _ = fs::remove_file(dst);
    }
    result
}

fn move_or_copy_file(src: &Path, dst: &Path) -> io::Result<u64> {
    if !is_regular_non_symlink(src) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "app snapshot source must be a regular non-symlink file: {}",
                src.display()
            ),
        ));
    }
    match fs::rename(src, dst) {
        Ok(()) => Ok(fs::symlink_metadata(dst)?.len()),
        Err(error) if error.raw_os_error() == Some(libc::EXDEV) => {
            let bytes = copy_file_create_new(src, dst)?;
            let _ = fs::remove_file(src);
            Ok(bytes)
        }
        Err(error) => Err(error),
    }
}

fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
    }
    Ok(())
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

fn check_existing_private_dir(dir: &Path, meta: &fs::Metadata, label: &str) -> BoxliteResult<()> {
    if !meta.file_type().is_dir() {
        return Err(BoxliteError::Engine(format!(
            "{label} {} must be a real directory, not a symlink or file",
            dir.display()
        )));
    }
    #[cfg(unix)]
    {
        // SAFETY: geteuid has no preconditions.
        let euid = unsafe { libc::geteuid() };
        validate_private_dir_owner_and_mode(
            dir,
            label,
            meta.uid(),
            euid,
            meta.permissions().mode(),
        )?;
    }
    Ok(())
}

fn ensure_private_dir(dir: &Path, label: &str) -> BoxliteResult<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => return check_existing_private_dir(dir, &meta, label),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(BoxliteError::Engine(format!(
                "cannot stat {label} {}: {error}",
                dir.display()
            )));
        }
    }

    // Create missing parent directories first, then create `dir` itself so we
    // only chmod a directory created by this call (never an existing directory
    // created concurrently by another process or user).
    if let Some(parent) = dir.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|error| {
            BoxliteError::Engine(format!(
                "cannot create parent directory for {label} {}: {error}",
                dir.display()
            ))
        })?;
    }

    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }

    match builder.create(dir) {
        Ok(()) => set_mode(dir, 0o700).map_err(|error| {
            BoxliteError::Engine(format!(
                "cannot set private mode on {label} {}: {error}",
                dir.display()
            ))
        }),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            let meta = fs::symlink_metadata(dir).map_err(|error| {
                BoxliteError::Engine(format!("cannot stat {label} {}: {error}", dir.display()))
            })?;
            check_existing_private_dir(dir, &meta, label)
        }
        Err(error) => Err(BoxliteError::Engine(format!(
            "cannot create {label} {}: {error}",
            dir.display()
        ))),
    }
}

fn ensure_private_template_root(root: &Path) -> BoxliteResult<()> {
    ensure_private_dir(root, "snapshot template dir")
}

fn create_staging_dir(root: &Path, key: &str) -> BoxliteResult<(PathBuf, StagingDirCleanup)> {
    let staging_name = format!(
        ".{key}.tmp.{}.{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    );
    let staging_dir = root.join(staging_name);
    fs::create_dir(&staging_dir).map_err(|error| {
        BoxliteError::Engine(format!(
            "cannot create snapshot staging dir {}: {error}",
            staging_dir.display()
        ))
    })?;
    set_mode(&staging_dir, 0o700).map_err(|error| {
        BoxliteError::Engine(format!(
            "cannot set private mode on snapshot staging dir {}: {error}",
            staging_dir.display()
        ))
    })?;
    let cleanup = StagingDirCleanup {
        path: staging_dir.clone(),
        committed: false,
    };
    Ok((staging_dir, cleanup))
}

fn remove_path_best_effort(path: &Path) {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_dir() => {
            let _ = fs::remove_dir_all(path);
        }
        Ok(_) => {
            let _ = fs::remove_file(path);
        }
        Err(_) => {}
    }
}

fn replace_dir_atomically(
    root: &Path,
    key: &str,
    staging_dir: &Path,
    target_dir: &Path,
) -> io::Result<()> {
    match fs::symlink_metadata(target_dir) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => fs::rename(staging_dir, target_dir),
        Err(err) => Err(err),
        Ok(_) => {
            let old_dir = root.join(format!(
                ".{key}.old.{}.{}",
                std::process::id(),
                uuid::Uuid::new_v4().simple()
            ));
            fs::rename(target_dir, &old_dir)?;
            if let Err(err) = fs::rename(staging_dir, target_dir) {
                let _ = fs::rename(&old_dir, target_dir);
                return Err(err);
            }
            remove_path_best_effort(&old_dir);
            Ok(())
        }
    }
}

/// Atomically publish an app-level post-bootstrap snapshot template containing
/// `meta.json` (`chmod 0400`) in `root/<key>`, and an isolated immutable
/// generation directory `root/roots/<key>-<uuid>/` (`chmod 0700`) containing
/// `state`, `memory`, and `root.qcow2` (all `chmod 0400`). Cleans up staging,
/// any unreferenced new generation directory, and the checkpoint capture
/// directory on every path; never deletes previous generation directories.
pub(crate) fn publish_app_template(
    root: &Path,
    key: &str,
    box_tmp_dir: &Path,
    root_qcow2_staging: &Path,
    container_id: &str,
    guest_rootfs_path: Option<&Path>,
    expected_base_disk: &Path,
) -> BoxliteResult<AppTemplateMeta> {
    let capture_dir = checkpoint_capture_dir(box_tmp_dir);
    let result = publish_app_template_inner(
        root,
        key,
        &capture_dir,
        root_qcow2_staging,
        container_id,
        guest_rootfs_path,
        expected_base_disk,
    );
    let _ = remove_capture_dir_ignore_not_found(&capture_dir);
    result
}

fn publish_app_template_inner(
    root: &Path,
    key: &str,
    capture_dir: &Path,
    root_qcow2_staging: &Path,
    container_id: &str,
    guest_rootfs_path: Option<&Path>,
    expected_base_disk: &Path,
) -> BoxliteResult<AppTemplateMeta> {
    validate_template_key(key)?;
    if container_id.is_empty() {
        return Err(BoxliteError::InvalidArgument(
            "app snapshot container_id must be non-empty".into(),
        ));
    }
    let (guest_rootfs_path, guest_rootfs_bytes) = match guest_rootfs_path {
        Some(path) => {
            if path.as_os_str().is_empty() {
                return Err(BoxliteError::InvalidArgument(
                    "app snapshot guest_rootfs_path must be non-empty".into(),
                ));
            }
            let guest_meta = fs::symlink_metadata(path).map_err(|error| {
                BoxliteError::Engine(format!(
                    "cannot stat app snapshot guest rootfs {}: {error}",
                    path.display()
                ))
            })?;
            if !guest_meta.file_type().is_file() || guest_meta.len() == 0 {
                return Err(BoxliteError::Engine(format!(
                    "app snapshot guest rootfs {} must be a non-empty regular non-symlink file",
                    path.display()
                )));
            }
            (Some(path.to_path_buf()), Some(guest_meta.len()))
        }
        None => (None, None),
    };

    ensure_private_template_root(root)?;
    let roots_dir = root.join(TEMPLATE_ROOTS_DIR);
    ensure_private_dir(&roots_dir, "snapshot template roots dir")?;

    let target_dir = root.join(key);
    if let Some(existing) = validate_app_template_dir(root, &target_dir, key, expected_base_disk) {
        return Ok(existing.meta);
    }

    let src_state = capture_dir.join(STATE_FILENAME);
    let src_memory = capture_dir.join(MEMORY_FILENAME);
    let (staging_dir, mut cleanup) = create_staging_dir(root, key)?;

    let generation_dir = format!("{key}-{}", uuid::Uuid::new_v4().simple());
    let tmp_gen_dir = roots_dir.join(format!(".{generation_dir}.tmp"));
    fs::create_dir(&tmp_gen_dir).map_err(|error| {
        BoxliteError::Engine(format!(
            "cannot create snapshot generation staging dir {}: {error}",
            tmp_gen_dir.display()
        ))
    })?;
    set_mode(&tmp_gen_dir, 0o700).map_err(|error| {
        BoxliteError::Engine(format!(
            "cannot set private mode on snapshot generation staging dir {}: {error}",
            tmp_gen_dir.display()
        ))
    })?;
    let mut tmp_gen_cleanup = StagingDirCleanup {
        path: tmp_gen_dir.clone(),
        committed: false,
    };

    let tmp_state = tmp_gen_dir.join(STATE_FILENAME);
    let tmp_memory = tmp_gen_dir.join(MEMORY_FILENAME);
    let tmp_root_qcow2 = tmp_gen_dir.join(TEMPLATE_ROOT_QCOW2_FILE);

    let state_bytes = move_or_copy_file(&src_state, &tmp_state).map_err(|error| {
        BoxliteError::Engine(format!(
            "cannot stage app snapshot state from {}: {error}",
            src_state.display()
        ))
    })?;
    let memory_bytes = move_or_copy_file(&src_memory, &tmp_memory).map_err(|error| {
        BoxliteError::Engine(format!(
            "cannot stage app snapshot memory from {}: {error}",
            src_memory.display()
        ))
    })?;
    let root_qcow2_bytes =
        move_or_copy_file(root_qcow2_staging, &tmp_root_qcow2).map_err(|error| {
            BoxliteError::Engine(format!(
                "cannot stage app snapshot root disk from {}: {error}",
                root_qcow2_staging.display()
            ))
        })?;
    if state_bytes == 0 || memory_bytes == 0 || root_qcow2_bytes == 0 {
        return Err(BoxliteError::Engine(
            "exported app snapshot files must be non-empty".into(),
        ));
    }

    if !crate::disk::qcow2::has_qcow2_magic(&tmp_root_qcow2)? {
        return Err(BoxliteError::Engine(format!(
            "app snapshot root disk {} does not have QCOW2 magic",
            tmp_root_qcow2.display()
        )));
    }
    validate_backing_chain_matches(&tmp_root_qcow2, expected_base_disk)?;

    for (path, label) in [
        (&tmp_state, "state"),
        (&tmp_memory, "memory"),
        (&tmp_root_qcow2, "root disk"),
    ] {
        set_mode(path, 0o400).map_err(|error| {
            BoxliteError::Engine(format!(
                "cannot set read-only mode on {}: {error}",
                path.display()
            ))
        })?;
        File::open(path)
            .and_then(|file| file.sync_all())
            .map_err(|error| {
                BoxliteError::Engine(format!(
                    "cannot fsync app snapshot {label} {}: {error}",
                    path.display()
                ))
            })?;
    }
    sync_dir(&tmp_gen_dir).map_err(|error| {
        BoxliteError::Engine(format!(
            "cannot fsync app snapshot generation staging dir {}: {error}",
            tmp_gen_dir.display()
        ))
    })?;

    let immutable_gen_dir = roots_dir.join(&generation_dir);
    fs::rename(&tmp_gen_dir, &immutable_gen_dir).map_err(|error| {
        BoxliteError::Engine(format!(
            "cannot publish immutable app snapshot generation dir {}: {error}",
            immutable_gen_dir.display()
        ))
    })?;
    tmp_gen_cleanup.committed = true;
    let mut gen_dir_cleanup = StagingDirCleanup {
        path: immutable_gen_dir.clone(),
        committed: false,
    };

    sync_dir(&roots_dir).map_err(|error| {
        BoxliteError::Engine(format!(
            "cannot fsync app template roots dir {}: {error}",
            roots_dir.display()
        ))
    })?;

    let meta = AppTemplateMeta {
        schema_version: APP_TEMPLATE_SCHEMA_VERSION,
        template_kind: APP_TEMPLATE_KIND.to_string(),
        key: key.to_string(),
        container_id: container_id.to_string(),
        generation_dir,
        state_bytes,
        memory_bytes,
        root_qcow2_bytes,
        guest_rootfs_path,
        guest_rootfs_bytes,
    };
    let meta_bytes = serde_json::to_vec_pretty(&meta).map_err(|error| {
        BoxliteError::Engine(format!("cannot serialize app template metadata: {error}"))
    })?;
    let meta_path = staging_dir.join(TEMPLATE_META_FILE);
    fs::write(&meta_path, meta_bytes).map_err(|error| {
        BoxliteError::Engine(format!(
            "cannot write app template metadata {}: {error}",
            meta_path.display()
        ))
    })?;
    File::open(&meta_path)
        .and_then(|file| file.sync_all())
        .map_err(|error| {
            BoxliteError::Engine(format!(
                "cannot fsync app template metadata {}: {error}",
                meta_path.display()
            ))
        })?;
    set_mode(&meta_path, 0o400).map_err(|error| {
        BoxliteError::Engine(format!(
            "cannot set read-only mode on {}: {error}",
            meta_path.display()
        ))
    })?;

    sync_dir(&staging_dir).map_err(|error| {
        BoxliteError::Engine(format!(
            "cannot fsync app template staging dir {}: {error}",
            staging_dir.display()
        ))
    })?;

    if let Some(existing) = validate_app_template_dir(root, &target_dir, key, expected_base_disk) {
        return Ok(existing.meta);
    }

    replace_dir_atomically(root, key, &staging_dir, &target_dir).map_err(|error| {
        BoxliteError::Engine(format!(
            "cannot publish app snapshot template {}: {error}",
            target_dir.display()
        ))
    })?;
    cleanup.committed = true;
    gen_dir_cleanup.committed = true;

    sync_dir(root).map_err(|error| {
        BoxliteError::Engine(format!(
            "cannot fsync app template root dir {}: {error}",
            root.display()
        ))
    })?;

    Ok(meta)
}

#[cfg(test)]
#[path = "tests/snapshot_template.rs"]
mod tests;
