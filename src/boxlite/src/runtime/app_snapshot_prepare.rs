//! Explicit preparation of pre-configured application snapshot templates.
//!
//! Builds temporary cold-booted boxes matching each configured
//! [`AppSnapshotProfile`], optionally runs `warmup_cmd`, captures and
//! atomically publishes templates under the template key lock, and guarantees
//! teardown of builder boxes on success, error, cancellation, or panic.

#[cfg(any(
    test,
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
))]
use std::path::Path;
use std::sync::Arc;

use boxlite_shared::errors::{BoxliteError, BoxliteResult};

#[cfg(any(
    test,
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
))]
use crate::experimental::ExperimentalFeature;
#[cfg(any(
    test,
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
))]
use crate::experimental::custom_kernel::KernelFormat;
use crate::experimental::custom_kernel::KernelOptions;
use crate::images::ContainerImageConfig;
use crate::litebox::init::tasks::snapshot_template::{
    AppTemplateKeyParts, compute_app_template_key_and_kernel_digests,
};
#[cfg(test)]
use crate::litebox::init::tasks::snapshot_template::{
    compute_app_template_key_from_parts_with_shim, fake_shim_override_for_test,
};
use crate::litebox::init::tasks::{build_guest_env, resolve_native_hotplug_mib, target_disk_size};
use crate::rootfs::guest::Strategy;
use crate::runtime::advanced_options::AdvancedBoxOptions;
#[cfg(any(
    test,
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
))]
use crate::runtime::app_snapshot::PreparedAppSnapshot;
use crate::runtime::app_snapshot::{AppSnapshotProfile, PrepareAppSnapshotsOptions};
use crate::runtime::constants::vm_defaults;
use crate::runtime::id::BoxID;
use crate::runtime::options::{BoxOptions, NetworkSpec, RootfsSpec};
use crate::runtime::rt_impl::SharedRuntimeImpl;
use crate::vmm::{PreparedKernel, VmmKind};

/// Explicitly prepare all configured application snapshot templates.
#[cfg(test)]
pub(crate) async fn prepare_app_snapshots_with_options(
    runtime: &SharedRuntimeImpl,
    options: PrepareAppSnapshotsOptions,
) -> BoxliteResult<Vec<PreparedAppSnapshot>> {
    if runtime.shutdown_token.is_cancelled() {
        return Err(BoxliteError::Stopped(
            "Cannot prepare app snapshots: runtime has been shut down".into(),
        ));
    }

    if !runtime.app_snapshots.enabled {
        return Ok(Vec::new());
    }

    #[cfg(not(all(feature = "native", target_os = "linux", target_arch = "x86_64")))]
    {
        let _ = options;
        Err(BoxliteError::Unsupported(
            "application snapshot preparation requires Linux x86_64 with the native VMM feature"
                .into(),
        ))
    }

    #[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
    {
        let kernel = validate_and_resolve_kernel(runtime, options.kernel.as_deref())?;
        let template_root = runtime.app_snapshots.template_root(&runtime.layout);
        let mut prepared = Vec::with_capacity(runtime.app_snapshots.profiles.len());
        for profile in &runtime.app_snapshots.profiles {
            if runtime.shutdown_token.is_cancelled() {
                return Err(BoxliteError::Stopped(
                    "Cannot prepare app snapshots: runtime has been shut down".into(),
                ));
            }
            prepared.push(
                prepare_single_profile(runtime, profile, &options, kernel.as_ref(), &template_root)
                    .await?,
            );
        }
        Ok(prepared)
    }
}

/// Lazily prepare all configured application snapshot templates on the first
/// user-facing `create()` / `get_or_create()` call (serialized by `OnceCell`).
///
/// Fail-open: logs and continues on unsupported platforms, invalid kernels, or
/// individual profile failures, and drains pending builder cleanup rollbacks
/// before returning.
pub(crate) async fn prepare_configured_profiles_fail_open(runtime: &SharedRuntimeImpl) {
    if !runtime.app_snapshots.enabled || runtime.app_snapshots.profiles.is_empty() {
        return;
    }
    if runtime.shutdown_token.is_cancelled() {
        return;
    }

    #[cfg(not(all(feature = "native", target_os = "linux", target_arch = "x86_64")))]
    {
        let _ = runtime;
        tracing::info!(
            "Skipping app snapshot prewarm: requires Linux x86_64 with the native VMM feature"
        );
    }

    #[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
    {
        // Drain any rollbacks left by an earlier cancelled `OnceCell` attempt
        // before retrying or returning early on kernel validation failure.
        if runtime.wait_pending_rollbacks_async(None).await.is_err() {
            tracing::warn!("Timed out draining prior app snapshot builder rollbacks");
        }
        let options = runtime.app_snapshots.effective_prepare_options();
        let kernel = match validate_and_resolve_kernel(runtime, options.kernel.as_deref()) {
            Ok(kernel) => kernel,
            Err(err) => {
                tracing::warn!(
                    error = %truncate_error_for_log(&err),
                    "App snapshot prewarm kernel validation failed (fail-open)"
                );
                return;
            }
        };
        let template_root = runtime.app_snapshots.template_root(&runtime.layout);
        for profile in &runtime.app_snapshots.profiles {
            if runtime.shutdown_token.is_cancelled() {
                break;
            }
            match prepare_single_profile(
                runtime,
                profile,
                &options,
                kernel.as_ref(),
                &template_root,
            )
            .await
            {
                Ok(prepared) => {
                    tracing::info!(
                        image = %prepared.image,
                        key = %prepared.key,
                        reused = prepared.reused,
                        template_dir = %prepared.template_dir.display(),
                        "App snapshot template ready"
                    );
                }
                Err(err) => {
                    tracing::warn!(
                        image = %profile.image,
                        error = %truncate_error_for_log(&err),
                        "App snapshot prewarm failed for profile (fail-open)"
                    );
                }
            }
        }
        // Drain any cleanup tasks queued by failed builder guards before
        // returning from the `OnceCell` initializer.
        if runtime.wait_pending_rollbacks_async(None).await.is_err() {
            tracing::warn!("Timed out waiting for app snapshot builder cleanup rollbacks");
        }
    }
}

#[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
fn truncate_error_for_log(err: &BoxliteError) -> String {
    const MAX_LOG_CHARS: usize = 512;
    let raw = err.to_string();
    let mut chars = raw.chars();
    let truncated: String = chars.by_ref().take(MAX_LOG_CHARS).collect();
    if chars.next().is_some() {
        format!("{truncated}...")
    } else {
        truncated
    }
}

/// Validate the builder kernel against `CustomKernel`, `KernelOptions::sanitize()`,
/// and the ELF magic header.
#[cfg(any(
    test,
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
))]
fn validate_and_resolve_kernel(
    runtime: &SharedRuntimeImpl,
    kernel_path: Option<&Path>,
) -> BoxliteResult<Option<PreparedKernel>> {
    use std::io::Read;

    let Some(path) = kernel_path else {
        return Ok(None);
    };

    runtime
        .experimental_features
        .require(ExperimentalFeature::CustomKernel)?;

    let kernel_opts = KernelOptions::new(path).with_format(KernelFormat::Elf);
    kernel_opts.sanitize()?;

    let canonical_path = std::fs::canonicalize(path).map_err(|err| {
        BoxliteError::Config(format!(
            "failed to resolve app snapshot builder kernel {}: {err}",
            path.display()
        ))
    })?;

    let mut file = std::fs::File::open(&canonical_path).map_err(|err| {
        BoxliteError::Config(format!(
            "failed to open app snapshot builder kernel {}: {err}",
            canonical_path.display()
        ))
    })?;
    let mut magic = [0u8; 4];
    file.read_exact(&mut magic).map_err(|err| {
        BoxliteError::Config(format!(
            "failed to read ELF magic from app snapshot builder kernel {}: {err}",
            canonical_path.display()
        ))
    })?;
    if magic != *b"\x7fELF" {
        return Err(BoxliteError::Config(format!(
            "app snapshot builder kernel must be an ELF image: {}",
            canonical_path.display()
        )));
    }

    Ok(Some(PreparedKernel {
        path: canonical_path,
        format: KernelFormat::Elf,
        initramfs: None,
        command_line: None,
    }))
}

/// Build `BoxOptions` for a temporary builder box matching `profile` and
/// aligned byte-for-byte with eligible regular boxes.
#[cfg_attr(
    not(any(
        test,
        all(feature = "native", target_os = "linux", target_arch = "x86_64")
    )),
    allow(dead_code)
)]
pub(crate) fn build_builder_box_options(
    profile: &AppSnapshotProfile,
    opts: &PrepareAppSnapshotsOptions,
    resolved_kernel: Option<&PreparedKernel>,
    image_ref_override: Option<&str>,
) -> BoxOptions {
    let image_ref = image_ref_override.unwrap_or(&profile.image).to_string();
    let network = if profile.network_enabled {
        NetworkSpec::Enabled {
            allow_net: Vec::new(),
        }
    } else {
        NetworkSpec::Disabled
    };
    let mut advanced = AdvancedBoxOptions::default();
    advanced.engine = Some(VmmKind::Native);
    advanced.security = opts.security.clone();
    advanced.boot_memory_limit_mib = profile.boot_memory_limit_mib;
    advanced.nested_virtualization = profile.nested_virtualization;
    advanced.kernel =
        resolved_kernel.map(|kernel| KernelOptions::new(&kernel.path).with_format(kernel.format));

    BoxOptions {
        cpus: Some(profile.cpus),
        max_cpus: profile.max_cpus,
        memory_mib: Some(profile.memory_mib),
        disk_size_gb: profile.disk_size_gb,
        rootfs: RootfsSpec::Image(image_ref),
        network,
        inbound_network: NetworkSpec::Disabled,
        auto_delete: Some(0),
        detach: false,
        advanced,
        ..Default::default()
    }
}

#[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
#[allow(clippy::too_many_arguments)]
async fn compute_expected_template_key_with_kernel_digests(
    profile: &AppSnapshotProfile,
    options: &BoxOptions,
    kernel: Option<PreparedKernel>,
    guest_rootfs: Option<&crate::rootfs::guest::GuestRootfs>,
    image_manifest_digest: String,
    base_disk_path: std::path::PathBuf,
    base_disk_size: u64,
    image_config: ContainerImageConfig,
) -> BoxliteResult<(String, Option<(String, Option<String>)>)> {
    compute_expected_template_key_inner(
        profile,
        options,
        kernel,
        guest_rootfs,
        image_manifest_digest,
        base_disk_path,
        base_disk_size,
        image_config,
        #[cfg(test)]
        None,
    )
    .await
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn compute_expected_template_key_with_shim(
    profile: &AppSnapshotProfile,
    options: &BoxOptions,
    kernel: Option<PreparedKernel>,
    guest_rootfs: Option<&crate::rootfs::guest::GuestRootfs>,
    image_manifest_digest: String,
    base_disk_path: std::path::PathBuf,
    base_disk_size: u64,
    image_config: ContainerImageConfig,
    shim_path_override: Option<std::path::PathBuf>,
) -> BoxliteResult<String> {
    compute_expected_template_key_inner(
        profile,
        options,
        kernel,
        guest_rootfs,
        image_manifest_digest,
        base_disk_path,
        base_disk_size,
        image_config,
        shim_path_override,
    )
    .await
    .map(|(key, _)| key)
}

#[cfg_attr(
    not(any(
        test,
        all(feature = "native", target_os = "linux", target_arch = "x86_64")
    )),
    allow(dead_code)
)]
#[allow(clippy::too_many_arguments)]
async fn compute_expected_template_key_inner(
    profile: &AppSnapshotProfile,
    options: &BoxOptions,
    kernel: Option<PreparedKernel>,
    guest_rootfs: Option<&crate::rootfs::guest::GuestRootfs>,
    image_manifest_digest: String,
    base_disk_path: std::path::PathBuf,
    base_disk_size: u64,
    image_config: ContainerImageConfig,
    #[cfg(test)] shim_path_override: Option<std::path::PathBuf>,
) -> BoxliteResult<(String, Option<(String, Option<String>)>)> {
    let guest_rootfs_path = match guest_rootfs {
        Some(guest_rootfs) => match &guest_rootfs.strategy {
            Strategy::Disk { disk_path, .. } => Some(disk_path.clone()),
            _ => {
                return Err(BoxliteError::Internal(
                    "app snapshot requires disk-backed guest rootfs when present".into(),
                ));
            }
        },
        None => None,
    };

    let has_network = matches!(options.network, NetworkSpec::Enabled { .. });
    let guest_env = build_guest_env(guest_rootfs, options);
    let hotplug_mib = resolve_native_hotplug_mib(
        options,
        kernel.as_ref().and_then(|k| k.command_line.as_deref()),
        &guest_env,
        has_network,
    );
    let disk_virtual_size = target_disk_size(base_disk_size, options.disk_size_gb);
    let cpus = options
        .cpu_count()?
        .map(|cpu| cpu.vcpus())
        .unwrap_or(vm_defaults::DEFAULT_CPUS);
    let max_cpus = options.native_cpu_ceiling(VmmKind::Native)?;
    let memory_mib = options
        .memory_mib
        .unwrap_or(vm_defaults::DEFAULT_MEMORY_MIB);

    let parts = AppTemplateKeyParts {
        cpus,
        max_cpus,
        memory_mib,
        hotplug_mib,
        network_enabled: has_network,
        nested_virtualization: options.advanced.nested_virtualization,
        isolate_mounts: options.advanced.isolate_mounts,
        kernel,
        boot_dir: None,
        guest_rootfs_path,
        guest_env,
        image_manifest_digest,
        base_disk_path,
        disk_virtual_size,
        image_config,
        options: options.clone(),
        auto_start: true,
        warmup_cmd: profile.warmup_cmd.clone(),
    };
    compute_app_template_key_and_kernel_digests(
        parts,
        #[cfg(test)]
        shim_path_override,
    )
    .await
}

/// Bounded retry policy for removing a temporary builder box when a concurrent
/// GC or operation temporarily holds a disk or lifecycle lock. Sized above the
/// 2s VM stop window so fallback drop cleanup does not give up mid-stop.
#[cfg_attr(
    not(any(
        test,
        all(feature = "native", target_os = "linux", target_arch = "x86_64")
    )),
    allow(dead_code)
)]
const BUILDER_REMOVE_MAX_ATTEMPTS: usize = 60;
#[cfg_attr(
    not(any(
        test,
        all(feature = "native", target_os = "linux", target_arch = "x86_64")
    )),
    allow(dead_code)
)]
const BUILDER_REMOVE_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(50);

#[cfg_attr(
    not(any(
        test,
        all(feature = "native", target_os = "linux", target_arch = "x86_64")
    )),
    allow(dead_code)
)]
fn is_lock_busy_remove_error(err: &BoxliteError) -> bool {
    matches!(
        err,
        BoxliteError::InvalidState(msg)
            if msg.contains("has a disk operation in progress; retry removal")
                || msg.contains("has an operation in progress; retry removal")
    )
}

#[cfg_attr(
    not(any(
        test,
        all(feature = "native", target_os = "linux", target_arch = "x86_64")
    )),
    allow(dead_code)
)]
fn remove_builder_box_with_retry(runtime: &SharedRuntimeImpl, box_id: &BoxID) -> BoxliteResult<()> {
    for attempt in 1..=BUILDER_REMOVE_MAX_ATTEMPTS {
        match runtime.remove_box(box_id, true) {
            Ok(()) => return Ok(()),
            Err(err)
                if is_lock_busy_remove_error(&err) && attempt < BUILDER_REMOVE_MAX_ATTEMPTS =>
            {
                tracing::debug!(
                    box_id = %box_id,
                    attempt,
                    error = %err,
                    "app snapshot builder box lock busy during removal; retrying"
                );
                std::thread::sleep(BUILDER_REMOVE_RETRY_DELAY);
            }
            Err(err) => return Err(err),
        }
    }
    unreachable!("retry loop always returns on the final attempt")
}

/// Spawn builder-box creation in an independent task that installs
/// [`BuilderBoxCleanupGuard`] immediately upon creation so cancelling the
/// caller before receiving drops the guard and schedules background cleanup.
#[cfg_attr(
    not(any(
        test,
        all(feature = "native", target_os = "linux", target_arch = "x86_64")
    )),
    allow(dead_code)
)]
async fn spawn_guarded_builder_create<F>(
    runtime: &SharedRuntimeImpl,
    create_fut: F,
) -> BoxliteResult<(crate::litebox::SharedBoxImpl, BuilderBoxCleanupGuard)>
where
    F: std::future::Future<Output = BoxliteResult<crate::litebox::SharedBoxImpl>> + Send + 'static,
{
    let (tx, rx) = tokio::sync::oneshot::channel();
    let rt = Arc::clone(runtime);
    let rollback = rt.begin_rollback();
    tokio::spawn(async move {
        let result = create_fut.await.map(|bx| {
            let guard = BuilderBoxCleanupGuard::new(Arc::clone(&rt), bx.id().clone());
            (bx, guard)
        });
        // Transfer `(result, rollback)` together so dropping a cancelled receiver
        // drops `result` (`BuilderBoxCleanupGuard::drop` registers its follow-up
        // rollback) before releasing `rollback`, keeping the pending-rollback
        // count non-zero across the handoff window.
        if let Err((unsent, rollback)) = tx.send((result, rollback)) {
            drop(unsent);
            drop(rollback);
        }
    });
    let (result, rollback) = rx.await.map_err(|_| {
        BoxliteError::Internal("app snapshot builder box creation task exited unexpectedly".into())
    })?;
    drop(rollback);
    result
}

/// Run a builder lifecycle step inside an independent task that keeps ownership
/// of `builder_box` and [`BuilderBoxCleanupGuard`] until the step returns (and
/// any `op_guard` held inside it has been released).
///
/// If the caller is cancelled mid-step, the receiver is dropped; once the step
/// future completes and releases `op_guard`, the task sees `tx.send` fail,
/// performs a best-effort stop (unless fenced as `Paused`), drops the box
/// handle, and drops the cleanup guard so removal runs against an unlocked
/// lifecycle lock instead of exhausting bounded retries.
#[cfg_attr(
    not(any(
        test,
        all(feature = "native", target_os = "linux", target_arch = "x86_64")
    )),
    allow(dead_code)
)]
async fn run_guarded_builder_op<T, F, Fut>(
    step_name: &'static str,
    builder_box: crate::litebox::SharedBoxImpl,
    cleanup: BuilderBoxCleanupGuard,
    op: F,
) -> BoxliteResult<(
    BoxliteResult<T>,
    crate::litebox::SharedBoxImpl,
    BuilderBoxCleanupGuard,
)>
where
    T: Send + 'static,
    F: FnOnce(crate::litebox::SharedBoxImpl) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = BoxliteResult<T>> + Send + 'static,
{
    let (tx, rx) = tokio::sync::oneshot::channel();
    let rollback = cleanup.runtime.begin_rollback();
    tokio::spawn(async move {
        let op_result = op(Arc::clone(&builder_box)).await;
        if let Err((_result, builder_box, cleanup)) = tx.send((op_result, builder_box, cleanup)) {
            let _rollback = rollback;
            if builder_box.state.read().status != crate::runtime::types::BoxStatus::Paused {
                let _ = builder_box.stop().await;
            }
            drop(builder_box);
            drop(cleanup);
        } else {
            drop(rollback);
        }
    });
    rx.await.map_err(|_| {
        BoxliteError::Internal(format!(
            "app snapshot builder box {step_name} task exited unexpectedly"
        ))
    })
}

/// Run the cold-start step inside a guarded task so caller cancellation waits
/// for startup (or its rollback) to release the lifecycle lock before stopping
/// and removing the builder box.
#[cfg_attr(
    not(any(
        test,
        all(feature = "native", target_os = "linux", target_arch = "x86_64")
    )),
    allow(dead_code)
)]
async fn run_guarded_builder_start<F, Fut>(
    builder_box: crate::litebox::SharedBoxImpl,
    cleanup: BuilderBoxCleanupGuard,
    start: F,
) -> BoxliteResult<(
    BoxliteResult<()>,
    crate::litebox::SharedBoxImpl,
    BuilderBoxCleanupGuard,
)>
where
    F: FnOnce(crate::litebox::SharedBoxImpl) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = BoxliteResult<()>> + Send + 'static,
{
    run_guarded_builder_op("start", builder_box, cleanup, start).await
}

/// Run the capture step inside a guarded task so caller cancellation waits for
/// capture to release the lifecycle lock before stopping and removing the
/// builder box.
#[cfg_attr(
    not(any(
        test,
        all(feature = "native", target_os = "linux", target_arch = "x86_64")
    )),
    allow(dead_code)
)]
async fn run_guarded_builder_capture<T, F, Fut>(
    builder_box: crate::litebox::SharedBoxImpl,
    cleanup: BuilderBoxCleanupGuard,
    capture: F,
) -> BoxliteResult<(
    BoxliteResult<T>,
    crate::litebox::SharedBoxImpl,
    BuilderBoxCleanupGuard,
)>
where
    T: Send + 'static,
    F: FnOnce(crate::litebox::SharedBoxImpl) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = BoxliteResult<T>> + Send + 'static,
{
    run_guarded_builder_op("capture", builder_box, cleanup, capture).await
}

/// Stop and remove the builder box inside an independent task holding
/// `builder_box`, [`BuilderBoxCleanupGuard`], and a pending-rollback guard so
/// caller cancellation during `stop()` still completes teardown before removal.
#[cfg_attr(
    not(any(
        test,
        all(feature = "native", target_os = "linux", target_arch = "x86_64")
    )),
    allow(dead_code)
)]
async fn run_guarded_builder_stop<F, Fut>(
    builder_box: crate::litebox::SharedBoxImpl,
    mut cleanup: BuilderBoxCleanupGuard,
    stop: F,
) -> BoxliteResult<()>
where
    F: FnOnce(crate::litebox::SharedBoxImpl) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let (tx, rx) = tokio::sync::oneshot::channel();
    let rollback = cleanup.runtime.begin_rollback();
    tokio::spawn(async move {
        stop(Arc::clone(&builder_box)).await;
        drop(builder_box);
        let remove_rt = Arc::clone(&cleanup.runtime);
        let box_id = cleanup.box_id.clone();
        let remove_id = box_id.clone();
        cleanup.disarm();
        let remove_result = tokio::task::spawn_blocking(move || {
            let _rollback = rollback;
            remove_builder_box_with_retry(&remove_rt, &remove_id)
        })
        .await
        .map_err(|err| {
            BoxliteError::Internal(format!(
                "app snapshot builder box removal task failed for {box_id}: {err}"
            ))
        })
        .and_then(|res| res);
        let _ = tx.send(remove_result);
    });
    rx.await.map_err(|_| {
        BoxliteError::Internal("app snapshot builder box stop task exited unexpectedly".into())
    })?
}

#[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
async fn create_builder_box_guarded(
    runtime: &SharedRuntimeImpl,
    options: BoxOptions,
) -> BoxliteResult<(crate::litebox::SharedBoxImpl, BuilderBoxCleanupGuard)> {
    let rt = Arc::clone(runtime);
    spawn_guarded_builder_create(runtime, async move { rt.create_box_impl(options).await }).await
}

/// RAII cleanup guard ensuring a temporary builder box is force-removed if the
/// preparation future is cancelled or panics before explicit teardown runs.
#[cfg_attr(
    not(any(
        test,
        all(feature = "native", target_os = "linux", target_arch = "x86_64")
    )),
    allow(dead_code)
)]
struct BuilderBoxCleanupGuard {
    runtime: SharedRuntimeImpl,
    box_id: BoxID,
    armed: bool,
}

#[cfg_attr(
    not(any(
        test,
        all(feature = "native", target_os = "linux", target_arch = "x86_64")
    )),
    allow(dead_code)
)]
impl BuilderBoxCleanupGuard {
    fn new(runtime: SharedRuntimeImpl, box_id: BoxID) -> Self {
        Self {
            runtime,
            box_id,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for BuilderBoxCleanupGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let runtime = Arc::clone(&self.runtime);
        let box_id = self.box_id.clone();
        let rollback = runtime.begin_rollback();
        let cleanup = move || {
            let _rollback = rollback;
            if let Err(err) = remove_builder_box_with_retry(&runtime, &box_id)
                && !matches!(err, BoxliteError::NotFound(_))
            {
                tracing::warn!(
                    box_id = %box_id,
                    error = %err,
                    "failed to remove app snapshot builder box during drop cleanup"
                );
            }
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn_blocking(cleanup);
        } else {
            let _ = std::thread::Builder::new()
                .name(format!("app-snap-cleanup-{}", self.box_id))
                .spawn(cleanup);
        }
    }
}

#[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
async fn run_warmup_cmd(
    builder_box: &crate::litebox::box_impl::BoxImpl,
    cmd: &[String],
    timeout: std::time::Duration,
) -> BoxliteResult<()> {
    use std::time::Duration;

    use crate::litebox::{BoxCommand, DEFAULT_SYNC_EXEC_MAX_OUTPUT_BYTES, collect_sync_execution};

    let Some((program, args)) = cmd.split_first() else {
        return Err(BoxliteError::Config(
            "app snapshot warmup_cmd must not be empty".into(),
        ));
    };

    // Let the host deadline fire first while keeping a guest fallback timeout.
    let command = BoxCommand::new(program)
        .args(args)
        .timeout(timeout.saturating_add(Duration::from_secs(5)));
    let mut execution = None;
    let outcome = tokio::time::timeout(timeout, async {
        let exec = execution.insert(builder_box.exec(command).await?);
        collect_sync_execution(exec, DEFAULT_SYNC_EXEC_MAX_OUTPUT_BYTES).await
    })
    .await;

    let result = match outcome {
        Ok(res) => res?,
        Err(_) => {
            if let Some(exec) = execution {
                let _ = tokio::time::timeout(Duration::from_secs(1), exec.kill()).await;
            }
            return Err(BoxliteError::Engine(format!(
                "app snapshot warmup command timed out after {}s",
                timeout.as_secs()
            )));
        }
    };

    if result.exit_code != 0 || result.error_message.is_some() {
        return Err(BoxliteError::Engine(format!(
            "app snapshot warmup command failed (exit_code={}, error={:?}, stderr={})",
            result.exit_code,
            result.error_message,
            result.stderr.trim()
        )));
    }

    Ok(())
}

#[cfg(any(
    test,
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
))]
fn verify_staged_boot_assets_match_expected(
    boot_dir: &Path,
    expected_kernel_sha256: &str,
    expected_initramfs_sha256: Option<&str>,
) -> BoxliteResult<()> {
    let actual = crate::litebox::init::tasks::read_staged_boot_assets_digests(boot_dir)?;
    if actual.kernel_sha256 != expected_kernel_sha256 {
        return Err(BoxliteError::Engine(format!(
            "app snapshot builder staged kernel digest mismatch in {}: expected {expected_kernel_sha256}, got {}",
            boot_dir.display(),
            actual.kernel_sha256
        )));
    }
    if actual.initramfs_sha256.as_deref() != expected_initramfs_sha256 {
        return Err(BoxliteError::Engine(format!(
            "app snapshot builder staged initramfs digest mismatch in {}: expected {expected_initramfs_sha256:?}, got {:?}",
            boot_dir.display(),
            actual.initramfs_sha256
        )));
    }
    Ok(())
}

/// Build `BootLimits` preserving `max_cpus` and `boot_memory_limit_mib`
/// across database reload (since `boot_memory_limit_mib` is `#[serde(skip)]`).
#[cfg_attr(
    not(any(
        test,
        all(feature = "native", target_os = "linux", target_arch = "x86_64")
    )),
    allow(dead_code)
)]
pub(crate) fn builder_boot_limits(
    profile: &AppSnapshotProfile,
) -> Option<crate::litebox::state::BootLimits> {
    if profile.max_cpus.is_none() && profile.boot_memory_limit_mib.is_none() {
        return None;
    }
    Some(crate::litebox::state::BootLimits {
        cpus: profile.max_cpus.unwrap_or(0),
        memory_mib: profile.boot_memory_limit_mib.unwrap_or(0),
    })
}

#[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
async fn prepare_single_profile(
    runtime: &SharedRuntimeImpl,
    profile: &AppSnapshotProfile,
    opts: &PrepareAppSnapshotsOptions,
    kernel: Option<&PreparedKernel>,
    template_root: &Path,
) -> BoxliteResult<PreparedAppSnapshot> {
    use crate::litebox::app_snapshot_capture::AppSnapshotCaptureTarget;
    use crate::litebox::init::tasks::snapshot_template::{
        TEMPLATE_ROOTS_DIR, check_existing_private_dir_if_exists, lock_template_key,
        validate_app_template_dir,
    };
    use crate::litebox::init::tasks::{image_for_new_disk, pinned_ref};
    use crate::runtime::rt_impl::sanitize_local_options;

    let image = image_for_new_disk(&runtime.image_manager, &profile.image).await?;
    let expected_digest = image.manifest_digest().to_string();
    let (base_disk_path, base_disk_size) =
        runtime.image_disk_mgr.get_or_create_info(&image).await?;
    let oci_config = image.load_config_shared().await?;
    let image_config = ContainerImageConfig::from_oci_config(&oci_config)?;

    let pinned = pinned_ref(&profile.image, &expected_digest);
    let builder_options = sanitize_local_options(
        &runtime.experimental_features,
        build_builder_box_options(profile, opts, kernel, Some(&pinned)),
    )
    .await?;

    let (expected_key, expected_kernel_digests) =
        compute_expected_template_key_with_kernel_digests(
            profile,
            &builder_options,
            kernel.cloned(),
            None,
            expected_digest.clone(),
            base_disk_path.clone(),
            base_disk_size,
            image_config,
        )
        .await?;
    let template_dir = template_root.join(&expected_key);

    let lock = lock_template_key(template_root, &expected_key).await?;
    check_existing_private_dir_if_exists(
        &template_root.join(TEMPLATE_ROOTS_DIR),
        "snapshot template roots dir",
    )?;
    check_existing_private_dir_if_exists(&template_dir, "snapshot template dir")?;
    if validate_app_template_dir(template_root, &template_dir, &expected_key, &base_disk_path)
        .is_some()
    {
        drop(lock);
        return Ok(PreparedAppSnapshot {
            image: profile.image.clone(),
            key: expected_key,
            template_dir,
            reused: true,
        });
    }

    let (builder_box, cleanup) = create_builder_box_guarded(runtime, builder_options).await?;
    let box_id = builder_box.id().clone();

    let builder_limits = builder_boot_limits(profile);
    let (start_result, builder_box, cleanup) =
        run_guarded_builder_start(builder_box, cleanup, move |bx| async move {
            bx.start_cold_without_app_snapshot(builder_limits).await
        })
        .await?;

    let pre_capture_result: BoxliteResult<()> = async {
        start_result?;

        let actual_digest = builder_box
            .state
            .read()
            .resolved_image
            .as_ref()
            .map(|resolved| resolved.manifest_digest.clone());
        if actual_digest.as_deref() != Some(expected_digest.as_str()) {
            return Err(BoxliteError::Engine(format!(
                "app snapshot builder box resolved unexpected image digest for {}: expected {}, got {:?}",
                profile.image, expected_digest, actual_digest
            )));
        }

        if let Some((expected_kernel_sha256, expected_initramfs_sha256)) =
            expected_kernel_digests.as_ref()
        {
            verify_staged_boot_assets_match_expected(
                &builder_box.layout.boot_dir(),
                expected_kernel_sha256,
                expected_initramfs_sha256.as_deref(),
            )?;
        }

        if let Some(cmd) = profile.warmup_cmd.as_deref() {
            run_warmup_cmd(&builder_box, cmd, profile.effective_warmup_timeout()).await?;
        }

        Ok(())
    }
    .await;

    let (primary_result, builder_box, cleanup) = match pre_capture_result {
        Ok(()) => {
            let target = AppSnapshotCaptureTarget {
                key: expected_key.clone(),
                template_root: template_root.to_path_buf(),
                base_disk_path,
                guest_rootfs_path: None,
                lock,
            };
            run_guarded_builder_capture(builder_box, cleanup, move |bx| async move {
                bx.capture_app_snapshot_template(target).await
            })
            .await?
        }
        Err(err) => (Err(err), builder_box, cleanup),
    };

    // Explicit teardown runs inside a guarded task so cancellation during stop()
    // still finishes stop and removes the builder box without leaking records.
    let remove_result = run_guarded_builder_stop(builder_box, cleanup, |bx| async move {
        let _ = bx.stop().await;
    })
    .await;

    match (primary_result, remove_result) {
        (Ok(_meta), Ok(())) => Ok(PreparedAppSnapshot {
            image: profile.image.clone(),
            key: expected_key,
            template_dir,
            reused: false,
        }),
        (Ok(_meta), Err(remove_err)) => Err(remove_err),
        (Err(primary_err), Ok(())) => Err(primary_err),
        (Err(primary_err), Err(remove_err)) => {
            tracing::warn!(
                box_id = %box_id,
                error = %remove_err,
                "failed to remove app snapshot builder box after preparation error"
            );
            Err(primary_err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::experimental::ExperimentalFeatures;
    use crate::litebox::init::tasks::container_resources;
    use crate::runtime::app_snapshot::AppSnapshotConfig;
    use crate::runtime::options::BoxliteOptions;
    use crate::runtime::rt_impl::RuntimeImpl;
    use std::path::PathBuf;
    use tempfile::TempDir;

    fn make_runtime(
        app_snapshots: Option<AppSnapshotConfig>,
        features: ExperimentalFeatures,
    ) -> (SharedRuntimeImpl, TempDir) {
        let temp_dir = TempDir::new_in("/tmp").expect("temp dir");
        let rt = RuntimeImpl::initialize_with_app_snapshots_for_test(
            BoxliteOptions {
                home_dir: temp_dir.path().to_path_buf(),
                image_registries: vec![],
                ..Default::default()
            },
            features,
            app_snapshots,
        )
        .expect("runtime init");
        (rt, temp_dir)
    }

    fn base_profile(image: &str) -> AppSnapshotProfile {
        AppSnapshotProfile {
            image: image.to_string(),
            cpus: f64::from(vm_defaults::DEFAULT_CPUS),
            memory_mib: vm_defaults::DEFAULT_MEMORY_MIB,
            disk_size_gb: None,
            max_cpus: None,
            boot_memory_limit_mib: None,
            network_enabled: false,
            nested_virtualization: false,
            warmup_cmd: None,
            warmup_timeout_secs: None,
        }
    }

    fn write_fake_kernel(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, bytes).expect("write kernel");
        path
    }

    fn make_guest_rootfs(
        dir: &Path,
        env: Vec<(String, String)>,
    ) -> crate::rootfs::guest::GuestRootfs {
        let disk_path = dir.join("guest-rootfs.ext4");
        std::fs::write(&disk_path, b"guest-rootfs-content").expect("write guest rootfs");
        crate::rootfs::guest::GuestRootfs {
            path: dir.to_path_buf(),
            strategy: Strategy::Disk {
                disk_path,
                device_path: Some("/dev/vdb".to_string()),
            },
            kernel: None,
            initrd: None,
            env,
        }
    }

    fn make_base_disk(dir: &Path) -> (PathBuf, u64) {
        let path = dir.join("base.ext4");
        let data = vec![0u8; 4096];
        std::fs::write(&path, &data).expect("write base disk");
        (path, data.len() as u64)
    }

    fn make_image_config() -> ContainerImageConfig {
        ContainerImageConfig {
            entrypoint: vec!["/bin/sh".to_string()],
            cmd: vec!["-c".to_string(), "sleep infinity".to_string()],
            env: vec!["PATH=/usr/bin:/bin".to_string()],
            working_dir: "/".to_string(),
            user: String::new(),
            exposed_ports: vec![],
        }
    }

    /// Compute template key through the exact same `AppTemplateKeyParts` wiring
    /// used by `vmm_spawn::compute_app_template_key` for an eligible regular box.
    #[allow(clippy::too_many_arguments)]
    async fn box_key(
        box_options: &BoxOptions,
        kernel: Option<PreparedKernel>,
        guest_rootfs: Option<&crate::rootfs::guest::GuestRootfs>,
        image_manifest_digest: String,
        base_disk_path: PathBuf,
        base_disk_size: u64,
        image_config: ContainerImageConfig,
        matched_warmup_cmd: Option<Vec<String>>,
        shim_path_override: Option<PathBuf>,
    ) -> String {
        let guest_rootfs_path = match guest_rootfs {
            Some(guest_rootfs) => match &guest_rootfs.strategy {
                Strategy::Disk { disk_path, .. } => Some(disk_path.clone()),
                _ => panic!("expected disk-backed guest rootfs"),
            },
            None => None,
        };
        let has_network = matches!(box_options.network, NetworkSpec::Enabled { .. });
        let guest_env = build_guest_env(guest_rootfs, box_options);
        let hotplug_mib = resolve_native_hotplug_mib(
            box_options,
            kernel.as_ref().and_then(|k| k.command_line.as_deref()),
            &guest_env,
            has_network,
        );
        let disk_virtual_size = target_disk_size(base_disk_size, box_options.disk_size_gb);
        compute_app_template_key_from_parts_with_shim(
            AppTemplateKeyParts {
                cpus: box_options
                    .cpu_count()
                    .unwrap()
                    .map(|c| c.vcpus())
                    .unwrap_or(vm_defaults::DEFAULT_CPUS),
                max_cpus: box_options.native_cpu_ceiling(VmmKind::Native).unwrap(),
                memory_mib: box_options
                    .memory_mib
                    .unwrap_or(vm_defaults::DEFAULT_MEMORY_MIB),
                hotplug_mib,
                network_enabled: has_network,
                nested_virtualization: box_options.advanced.nested_virtualization,
                isolate_mounts: box_options.advanced.isolate_mounts,
                kernel,
                boot_dir: None,
                guest_rootfs_path,
                guest_env,
                image_manifest_digest,
                base_disk_path,
                disk_virtual_size,
                image_config,
                options: box_options.clone(),
                auto_start: true,
                warmup_cmd: matched_warmup_cmd,
            },
            shim_path_override,
        )
        .await
        .expect("box key")
    }

    #[tokio::test]
    async fn builder_and_box_template_keys_match_byte_for_byte() {
        let dir = TempDir::new_in("/tmp").expect("temp dir");
        // Provide a stub boxlite-shim path when the workspace binary has not
        // been built (e.g. fresh macOS stub test runs) without mutating global
        // BOXLITE_RUNTIME_DIR.
        let shim_override = fake_shim_override_for_test(dir.path());

        let kernel_path = write_fake_kernel(dir.path(), "vmlinux", b"\x7fELF-test-kernel");
        let kernel = PreparedKernel {
            path: kernel_path.clone(),
            format: KernelFormat::Elf,
            initramfs: None,
            command_line: None,
        };
        let (base_disk_path, base_disk_size) = make_base_disk(dir.path());
        let guest_rootfs = make_guest_rootfs(dir.path(), vec![("PATH".into(), "/bin".into())]);
        let digest =
            "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string();
        let prepare_opts = PrepareAppSnapshotsOptions::default().with_kernel(&kernel_path);
        let long_env_guest_rootfs = {
            #[cfg_attr(
                not(all(target_os = "linux", target_arch = "x86_64")),
                allow(unused_mut)
            )]
            let mut rootfs =
                make_guest_rootfs(dir.path(), vec![("RUST_LOG".into(), "x".repeat(1500))]);
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            {
                let probe_opts = build_builder_box_options(
                    &AppSnapshotProfile {
                        network_enabled: true,
                        ..base_profile("alpine:latest")
                    },
                    &prepare_opts,
                    Some(&kernel),
                    None,
                );
                let matching_len = (1000..2048)
                    .step_by(16)
                    .find(|&len| {
                        rootfs.env = vec![("RUST_LOG".into(), "x".repeat(len))];
                        let env = build_guest_env(Some(&rootfs), &probe_opts);
                        resolve_native_hotplug_mib(&probe_opts, None, &env, true) == 0
                    })
                    .expect("find RUST_LOG length that triggers hotplug cmdline downgrade");
                rootfs.env = vec![("RUST_LOG".into(), "x".repeat(matching_len))];
            }
            rootfs
        };

        struct Case {
            name: &'static str,
            profile: AppSnapshotProfile,
            box_options: BoxOptions,
            use_long_env: bool,
        }

        let make_box = |cpus, memory_mib, disk_size_gb, network| {
            let mut advanced = AdvancedBoxOptions::default();
            advanced.engine = Some(VmmKind::Native);
            advanced.kernel = Some(KernelOptions::new(&kernel_path).with_format(KernelFormat::Elf));
            BoxOptions {
                cpus,
                memory_mib,
                disk_size_gb,
                rootfs: RootfsSpec::Image("alpine:latest".into()),
                network,
                advanced,
                ..Default::default()
            }
        };

        let cases = vec![
            Case {
                name: "default_cpus_and_memory",
                profile: base_profile("alpine:latest"),
                box_options: make_box(None, None, None, NetworkSpec::Disabled),
                use_long_env: false,
            },
            Case {
                name: "explicit_int_cpus_and_memory_and_disk",
                profile: AppSnapshotProfile {
                    cpus: 2.0,
                    memory_mib: 1024,
                    disk_size_gb: Some(20),
                    ..base_profile("alpine:latest")
                },
                box_options: make_box(Some(2.0), Some(1024), Some(20), NetworkSpec::Disabled),
                use_long_env: false,
            },
            Case {
                name: "fractional_cpus",
                profile: AppSnapshotProfile {
                    cpus: 1.5,
                    memory_mib: 512,
                    ..base_profile("alpine:latest")
                },
                box_options: make_box(Some(1.5), Some(512), None, NetworkSpec::Disabled),
                use_long_env: false,
            },
            Case {
                name: "network_enabled_with_allow_net",
                profile: AppSnapshotProfile {
                    network_enabled: true,
                    ..base_profile("alpine:latest")
                },
                box_options: make_box(
                    None,
                    None,
                    None,
                    NetworkSpec::Enabled {
                        allow_net: vec!["example.com".into()],
                    },
                ),
                use_long_env: false,
            },
            Case {
                name: "with_warmup_cmd",
                profile: AppSnapshotProfile {
                    warmup_cmd: Some(vec!["echo".into(), "warmed".into()]),
                    warmup_timeout_secs: Some(30),
                    ..base_profile("alpine:latest")
                },
                box_options: make_box(None, None, None, NetworkSpec::Disabled),
                use_long_env: false,
            },
            Case {
                name: "nested_virtualization_enabled",
                profile: AppSnapshotProfile {
                    nested_virtualization: true,
                    ..base_profile("alpine:latest")
                },
                box_options: {
                    let mut opts = make_box(None, None, None, NetworkSpec::Disabled);
                    opts.advanced.nested_virtualization = true;
                    opts
                },
                use_long_env: false,
            },
            Case {
                name: "boot_limits_1c_256mib_10gib",
                profile: AppSnapshotProfile {
                    cpus: 1.0,
                    memory_mib: 256,
                    disk_size_gb: Some(10),
                    max_cpus: Some(4),
                    boot_memory_limit_mib: Some(8192),
                    network_enabled: true,
                    ..base_profile("alpine:latest")
                },
                box_options: {
                    let mut opts = make_box(
                        Some(1.0),
                        Some(256),
                        Some(10),
                        NetworkSpec::Enabled { allow_net: vec![] },
                    );
                    opts.max_cpus = Some(4);
                    opts.advanced.boot_memory_limit_mib = Some(8192);
                    opts
                },
                use_long_env: false,
            },
            Case {
                name: "long_rust_log_downgrades_hotplug",
                profile: AppSnapshotProfile {
                    network_enabled: true,
                    ..base_profile("alpine:latest")
                },
                box_options: make_box(None, None, None, NetworkSpec::Enabled { allow_net: vec![] }),
                use_long_env: true,
            },
        ];

        for case in cases {
            let rootfs = if case.use_long_env {
                &long_env_guest_rootfs
            } else {
                &guest_rootfs
            };
            let builder_opts = build_builder_box_options(
                &case.profile,
                &prepare_opts,
                Some(&kernel),
                Some(
                    "alpine@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                ),
            );
            assert_eq!(
                container_resources(&builder_opts).unwrap(),
                container_resources(&case.box_options).unwrap(),
                "container resources mismatch for {}",
                case.name
            );
            if case.use_long_env {
                let env = build_guest_env(Some(rootfs), &builder_opts);
                assert_eq!(
                    resolve_native_hotplug_mib(&builder_opts, None, &env, true),
                    0,
                    "expected hotplug downgrade for long RUST_LOG"
                );
            }

            let builder_key = compute_expected_template_key_with_shim(
                &case.profile,
                &builder_opts,
                Some(kernel.clone()),
                Some(rootfs),
                digest.clone(),
                base_disk_path.clone(),
                base_disk_size,
                make_image_config(),
                shim_override.clone(),
            )
            .await
            .expect("builder key");

            let regular_box_key = box_key(
                &case.box_options,
                Some(kernel.clone()),
                Some(rootfs),
                digest.clone(),
                base_disk_path.clone(),
                base_disk_size,
                make_image_config(),
                case.profile.warmup_cmd.clone(),
                shim_override.clone(),
            )
            .await;

            assert_eq!(
                builder_key, regular_box_key,
                "key mismatch for case {}",
                case.name
            );
            if case.name == "nested_virtualization_enabled" {
                assert!(
                    builder_opts.advanced.nested_virtualization,
                    "builder options must propagate nested_virtualization=true"
                );
                let non_nested_profile = base_profile("alpine:latest");
                let non_nested_opts = build_builder_box_options(
                    &non_nested_profile,
                    &prepare_opts,
                    Some(&kernel),
                    None,
                );
                let non_nested_key = compute_expected_template_key_with_shim(
                    &non_nested_profile,
                    &non_nested_opts,
                    Some(kernel.clone()),
                    Some(rootfs),
                    digest.clone(),
                    base_disk_path.clone(),
                    base_disk_size,
                    make_image_config(),
                    shim_override.clone(),
                )
                .await
                .expect("non-nested builder key");
                assert_ne!(
                    builder_key, non_nested_key,
                    "nested_virtualization=true and false must produce distinct template keys"
                );
            }
        }

        // Verify default diskless native path (`kernel: None`, `guest_rootfs: None`) matches byte-for-byte.
        let builtin_profile = base_profile("alpine:latest");
        let builtin_prepare_opts = PrepareAppSnapshotsOptions::default();
        let builtin_builder_opts = build_builder_box_options(
            &builtin_profile,
            &builtin_prepare_opts,
            None,
            Some("alpine@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"),
        );
        let mut builtin_adv = AdvancedBoxOptions::default();
        builtin_adv.engine = Some(VmmKind::Native);
        let builtin_box_opts = BoxOptions {
            cpus: None,
            memory_mib: None,
            disk_size_gb: None,
            rootfs: RootfsSpec::Image("alpine:latest".into()),
            network: NetworkSpec::Disabled,
            advanced: builtin_adv,
            ..Default::default()
        };
        let builtin_builder_key = compute_expected_template_key_with_shim(
            &builtin_profile,
            &builtin_builder_opts,
            None,
            None,
            digest.clone(),
            base_disk_path.clone(),
            base_disk_size,
            make_image_config(),
            shim_override.clone(),
        )
        .await
        .expect("builtin builder key");
        let builtin_box_key = box_key(
            &builtin_box_opts,
            None,
            None,
            digest.clone(),
            base_disk_path.clone(),
            base_disk_size,
            make_image_config(),
            None,
            shim_override.clone(),
        )
        .await;
        assert_eq!(builtin_builder_key, builtin_box_key);

        // Verify warmup_cmd changes key while warmup_timeout_secs does not.
        let p_none = base_profile("alpine:latest");
        let p_cmd = AppSnapshotProfile {
            warmup_cmd: Some(vec!["echo".into(), "hi".into()]),
            warmup_timeout_secs: Some(15),
            ..base_profile("alpine:latest")
        };
        let p_cmd_other_timeout = AppSnapshotProfile {
            warmup_timeout_secs: Some(90),
            ..p_cmd.clone()
        };
        let opts_none = build_builder_box_options(&p_none, &prepare_opts, Some(&kernel), None);
        let opts_cmd = build_builder_box_options(&p_cmd, &prepare_opts, Some(&kernel), None);
        let k_none = compute_expected_template_key_with_shim(
            &p_none,
            &opts_none,
            Some(kernel.clone()),
            Some(&guest_rootfs),
            digest.clone(),
            base_disk_path.clone(),
            base_disk_size,
            make_image_config(),
            shim_override.clone(),
        )
        .await
        .unwrap();
        let k_cmd = compute_expected_template_key_with_shim(
            &p_cmd,
            &opts_cmd,
            Some(kernel.clone()),
            Some(&guest_rootfs),
            digest.clone(),
            base_disk_path.clone(),
            base_disk_size,
            make_image_config(),
            shim_override.clone(),
        )
        .await
        .unwrap();
        let k_cmd_other_timeout = compute_expected_template_key_with_shim(
            &p_cmd_other_timeout,
            &opts_cmd,
            Some(kernel),
            Some(&guest_rootfs),
            digest,
            base_disk_path,
            base_disk_size,
            make_image_config(),
            shim_override,
        )
        .await
        .unwrap();
        assert_ne!(k_none, k_cmd);
        assert_eq!(k_cmd, k_cmd_other_timeout);
    }

    #[tokio::test]
    async fn disabled_config_returns_empty_vec() {
        let (rt, _dir) = make_runtime(None, ExperimentalFeatures::default());
        let result = prepare_app_snapshots_with_options(&rt, PrepareAppSnapshotsOptions::default())
            .await
            .expect("disabled should succeed");
        assert!(result.is_empty());
    }

    #[cfg(not(all(feature = "native", target_os = "linux", target_arch = "x86_64")))]
    #[tokio::test]
    async fn non_native_linux_platform_returns_unsupported() {
        let cfg = AppSnapshotConfig {
            enabled: true,
            dir: None,
            profiles: vec![base_profile("alpine:latest")],
            ..Default::default()
        };
        let (rt, _dir) = make_runtime(Some(cfg), ExperimentalFeatures::default());
        let err = prepare_app_snapshots_with_options(&rt, PrepareAppSnapshotsOptions::default())
            .await
            .expect_err("non-linux-native must fail with Unsupported");
        assert!(matches!(err, BoxliteError::Unsupported(_)), "{err:?}");
    }

    #[test]
    fn builder_boot_limits_survive_serde_round_trip() {
        let profile = AppSnapshotProfile {
            cpus: 1.0,
            memory_mib: 256,
            disk_size_gb: Some(10),
            max_cpus: Some(4),
            boot_memory_limit_mib: Some(8192),
            network_enabled: true,
            ..base_profile("alpine:latest")
        };
        let opts = PrepareAppSnapshotsOptions::default();
        let builder_opts = build_builder_box_options(&profile, &opts, None, None);

        // Simulate DB persistence where `#[serde(skip)] boot_memory_limit_mib` is dropped.
        let json = serde_json::to_string(&builder_opts).expect("serialize builder options");
        let mut reloaded: BoxOptions =
            serde_json::from_str(&json).expect("deserialize builder options");
        assert_eq!(reloaded.advanced.boot_memory_limit_mib, None);

        let limits = builder_boot_limits(&profile).expect("expected BootLimits");
        let current_mib = reloaded
            .memory_mib
            .unwrap_or(vm_defaults::DEFAULT_MEMORY_MIB);
        limits
            .apply(&mut reloaded, current_mib)
            .expect("apply BootLimits");
        assert_eq!(reloaded.max_cpus, Some(4));
        assert_eq!(reloaded.advanced.boot_memory_limit_mib, Some(8192));

        // Partial limit (memory-only) leaves max_cpus unset.
        let mem_only = AppSnapshotProfile {
            max_cpus: None,
            boot_memory_limit_mib: Some(4096),
            ..profile
        };
        let mut reloaded_mem_only = build_builder_box_options(&mem_only, &opts, None, None);
        reloaded_mem_only.advanced.boot_memory_limit_mib = None;
        builder_boot_limits(&mem_only)
            .expect("mem-only BootLimits")
            .apply(&mut reloaded_mem_only, 256)
            .expect("apply mem-only BootLimits");
        assert_eq!(reloaded_mem_only.max_cpus, None);
        assert_eq!(reloaded_mem_only.advanced.boot_memory_limit_mib, Some(4096));
    }

    #[tokio::test]
    async fn runner_reserved_create_prepares_once_and_keeps_the_journal_id() {
        let cfg = AppSnapshotConfig {
            enabled: true,
            profiles: vec![base_profile("alpine:latest")],
            ..Default::default()
        };
        let (rt, _dir) = make_runtime(Some(cfg), ExperimentalFeatures::default());
        let id = crate::BoxIDMint::mint();
        let options = BoxOptions {
            rootfs: RootfsSpec::Image("alpine:latest".into()),
            ..Default::default()
        };
        assert!(!rt.app_snapshot_prepared_initialized());
        let (first, created) = rt
            .create_reserved(options.clone(), "reserved".into(), id.clone())
            .await
            .unwrap();
        assert!(created);
        assert_eq!(first.id(), &id);
        assert!(rt.app_snapshot_prepared_initialized());
        let (again, created) = rt
            .create_reserved(options, "reserved".into(), id.clone())
            .await
            .unwrap();
        assert!(!created);
        assert_eq!(again.id(), &id);
    }

    #[tokio::test]
    async fn create_once_cell_prepares_lazily_and_fails_open() {
        let cfg = AppSnapshotConfig {
            enabled: true,
            dir: None,
            profiles: vec![base_profile("alpine:latest")],
            ..Default::default()
        };

        // Constructing a runtime does not run preparation.
        let (rt, _dir) = make_runtime(Some(cfg.clone()), ExperimentalFeatures::default());
        assert!(!rt.app_snapshot_prepared_initialized());

        // Concurrent `create()` callers coalesce onto a single OnceCell init
        // and fail-open without blocking box creation.
        let mut handles = Vec::new();
        for _ in 0..4 {
            let rt_clone = Arc::clone(&rt);
            handles.push(tokio::spawn(async move {
                rt_clone
                    .create(
                        BoxOptions {
                            rootfs: RootfsSpec::Image("alpine:latest".into()),
                            ..Default::default()
                        },
                        None,
                    )
                    .await
                    .expect("create must succeed fail-open")
            }));
        }
        for handle in handles {
            let _ = handle.await.expect("join create");
        }
        assert!(rt.app_snapshot_prepared_initialized());

        // Disabled config leaves OnceCell untouched even after `create()`.
        let (rt_disabled, _d2) = make_runtime(None, ExperimentalFeatures::default());
        let _ = rt_disabled
            .create(
                BoxOptions {
                    rootfs: RootfsSpec::Image("alpine:latest".into()),
                    ..Default::default()
                },
                None,
            )
            .await
            .expect("create disabled");
        assert!(!rt_disabled.app_snapshot_prepared_initialized());

        // Direct call on a cancelled runtime returns immediately (fail-open).
        let (rt_cancelled, _d3) = make_runtime(Some(cfg), ExperimentalFeatures::default());
        rt_cancelled.shutdown_token.cancel();
        prepare_configured_profiles_fail_open(&rt_cancelled).await;
    }

    #[test]
    fn validate_and_resolve_kernel_checks_presence_feature_and_elf_magic() {
        let dir = TempDir::new_in("/tmp").expect("temp dir");
        let non_elf = write_fake_kernel(dir.path(), "not-elf", b"not an elf kernel");
        let elf = write_fake_kernel(dir.path(), "vmlinux", b"\x7fELF-valid");

        let (rt_no_feat, _d1) = make_runtime(None, ExperimentalFeatures::default());
        assert!(
            validate_and_resolve_kernel(&rt_no_feat, None)
                .expect("omitted kernel uses built-in native assets")
                .is_none()
        );
        assert!(
            validate_and_resolve_kernel(&rt_no_feat, Some(&elf)).is_err(),
            "missing CustomKernel feature must be rejected"
        );

        let features = ExperimentalFeatures::parse("custom-kernel").expect("enable custom-kernel");
        let (rt_with_feat, _d2) = make_runtime(None, features);
        assert!(matches!(
            validate_and_resolve_kernel(&rt_with_feat, Some(&non_elf)),
            Err(BoxliteError::Config(_))
        ));
        #[cfg(target_arch = "x86_64")]
        {
            let ok = validate_and_resolve_kernel(&rt_with_feat, Some(&elf))
                .expect("valid ELF")
                .expect("explicit kernel path returns Some");
            assert_eq!(ok.format, KernelFormat::Elf);
            assert_eq!(ok.path, std::fs::canonicalize(&elf).unwrap());

            #[cfg(unix)]
            {
                let link = dir.path().join("vmlinux-link");
                std::os::unix::fs::symlink(&elf, &link).expect("symlink kernel");
                let resolved_link = validate_and_resolve_kernel(&rt_with_feat, Some(&link))
                    .expect("symlink ELF")
                    .expect("explicit kernel link returns Some");
                assert_eq!(resolved_link.path, std::fs::canonicalize(&elf).unwrap());
            }
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let err = validate_and_resolve_kernel(&rt_with_feat, Some(&elf))
                .expect_err("ELF format is unsupported outside x86_64");
            assert!(
                matches!(&err, BoxliteError::Config(msg) if msg.contains("not supported")),
                "{err:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn build_builder_box_options_uses_resolved_canonical_kernel_path() {
        let dir = TempDir::new_in("/tmp").expect("temp dir");
        let kernel_a = write_fake_kernel(dir.path(), "vmlinux-a", b"\x7fELF-kernel-a");
        let kernel_b = write_fake_kernel(dir.path(), "vmlinux-b", b"\x7fELF-kernel-b");
        let canonical_a = std::fs::canonicalize(&kernel_a).expect("canonical kernel-a");
        let link = dir.path().join("current");
        std::os::unix::fs::symlink(&kernel_a, &link).expect("symlink to kernel-a");

        #[cfg(target_arch = "x86_64")]
        let resolved_kernel = {
            let features =
                ExperimentalFeatures::parse("custom-kernel").expect("enable custom-kernel");
            let (rt, _rt_dir) = make_runtime(None, features);
            validate_and_resolve_kernel(&rt, Some(&link))
                .expect("resolve symlink kernel")
                .expect("explicit kernel returns Some")
        };
        #[cfg(not(target_arch = "x86_64"))]
        let resolved_kernel = PreparedKernel {
            path: canonical_a.clone(),
            format: KernelFormat::Elf,
            initramfs: None,
            command_line: None,
        };

        // Retarget the symlink after resolution to simulate concurrent swap.
        std::fs::remove_file(&link).expect("remove old symlink");
        std::os::unix::fs::symlink(&kernel_b, &link).expect("symlink to kernel-b");

        let opts_with_raw_link = PrepareAppSnapshotsOptions::default().with_kernel(&link);
        let builder_opts = build_builder_box_options(
            &base_profile("alpine:latest"),
            &opts_with_raw_link,
            Some(&resolved_kernel),
            None,
        );
        let builder_kernel = builder_opts
            .advanced
            .kernel
            .expect("builder kernel options must be set");
        assert_eq!(builder_kernel.path, canonical_a);
        assert_eq!(builder_kernel.format, KernelFormat::Elf);
    }

    #[test]
    fn initialize_rejects_duplicate_profiles() {
        let dir = TempDir::new_in("/tmp").expect("temp dir");
        let cfg = AppSnapshotConfig {
            enabled: true,
            dir: None,
            profiles: vec![
                base_profile("alpine"),
                base_profile("docker.io/library/alpine:latest"),
            ],
            ..Default::default()
        };
        let err = RuntimeImpl::initialize_with_app_snapshots_for_test(
            BoxliteOptions {
                home_dir: dir.path().to_path_buf(),
                image_registries: vec![],
                ..Default::default()
            },
            ExperimentalFeatures::default(),
            Some(cfg),
        )
        .expect_err("duplicate profiles must fail initialize");
        assert!(matches!(err, BoxliteError::Config(_)), "{err:?}");
    }

    #[tokio::test]
    async fn builder_cleanup_guard_removes_box_on_drop_and_explicit_teardown() {
        let (rt, _dir) = make_runtime(None, ExperimentalFeatures::default());

        // Path 1: Drop cancellation while armed removes DB record and box dir.
        let bx1 = rt
            .create_box_impl(BoxOptions {
                rootfs: RootfsSpec::Image("alpine:latest".into()),
                ..Default::default()
            })
            .await
            .expect("create box 1");
        let id1 = bx1.id().clone();
        let dir1 = bx1.layout.root().to_path_buf();
        std::fs::create_dir_all(&dir1).expect("create box dir 1");
        assert!(rt.box_manager.box_by_id(&id1).unwrap().is_some());
        {
            let _guard = BuilderBoxCleanupGuard::new(Arc::clone(&rt), id1.clone());
            drop(bx1);
            // `_guard` drops here, simulating Future cancellation.
        }
        crate::runtime::BoxliteRuntime::drain_pending_rollbacks(Some(5))
            .await
            .expect("drain rollbacks");
        assert!(rt.box_manager.box_by_id(&id1).unwrap().is_none());
        assert!(!dir1.exists());

        // Path 2: Explicit disarm + remove leaves no DB record or box dir.
        let bx2 = rt
            .create_box_impl(BoxOptions {
                rootfs: RootfsSpec::Image("alpine:latest".into()),
                ..Default::default()
            })
            .await
            .expect("create box 2");
        let id2 = bx2.id().clone();
        let dir2 = bx2.layout.root().to_path_buf();
        std::fs::create_dir_all(&dir2).expect("create box dir 2");
        let mut guard2 = BuilderBoxCleanupGuard::new(Arc::clone(&rt), id2.clone());
        drop(bx2);
        guard2.disarm();
        let rt_clone = Arc::clone(&rt);
        let id2_clone = id2.clone();
        tokio::task::spawn_blocking(move || rt_clone.remove_box(&id2_clone, true))
            .await
            .unwrap()
            .expect("explicit remove");
        assert!(rt.box_manager.box_by_id(&id2).unwrap().is_none());
        assert!(!dir2.exists());
    }

    #[tokio::test]
    async fn create_builder_box_guarded_cleans_up_when_caller_cancelled_before_completion() {
        let (rt, _dir) = make_runtime(None, ExperimentalFeatures::default());
        let started = Arc::new(tokio::sync::Notify::new());
        let allow_finish = Arc::new(tokio::sync::Notify::new());
        let created_info = Arc::new(std::sync::Mutex::new(None));

        let rt_for_create = Arc::clone(&rt);
        let started_for_create = Arc::clone(&started);
        let allow_for_create = Arc::clone(&allow_finish);
        let info_for_create = Arc::clone(&created_info);

        let mut create_fut = Box::pin(spawn_guarded_builder_create(&rt, async move {
            started_for_create.notify_one();
            allow_for_create.notified().await;
            let bx = rt_for_create
                .create_box_impl(BoxOptions {
                    rootfs: RootfsSpec::Image("alpine:latest".into()),
                    ..Default::default()
                })
                .await?;
            let box_dir = bx.layout.root().to_path_buf();
            std::fs::create_dir_all(&box_dir).expect("create box dir");
            let lock_id = bx.state.read().lock_id.expect("lock_id");
            *info_for_create.lock().unwrap() = Some((bx.id().clone(), box_dir, lock_id));
            Ok(bx)
        }));

        // Drive creation task start, then drop the caller future before creation completes.
        let waker = futures::task::noop_waker();
        let mut cx = std::task::Context::from_waker(&waker);
        assert!(matches!(
            create_fut.as_mut().poll(&mut cx),
            std::task::Poll::Pending
        ));
        started.notified().await;
        drop(create_fut);

        // Now allow the detached creation task to finish; sender failure must drop the guard.
        allow_finish.notify_one();
        let (box_id, box_dir, lock_id) =
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    if let Some(info) = created_info.lock().unwrap().clone() {
                        return info;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("detached creation completes");

        crate::runtime::BoxliteRuntime::drain_pending_rollbacks(Some(5))
            .await
            .expect("drain rollbacks");
        assert!(rt.box_manager.box_by_id(&box_id).unwrap().is_none());
        assert!(!box_dir.exists());
        assert!(matches!(
            rt.lock_manager.retrieve(lock_id),
            Err(BoxliteError::NotFound(_))
        ));
        assert!(matches!(
            rt.disk_lock_manager.retrieve(lock_id),
            Err(BoxliteError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn remove_builder_box_with_retry_waits_for_disk_read_lock_release() {
        assert!(!is_lock_busy_remove_error(&BoxliteError::InvalidState(
            "box abc disk lock 1 is missing; cannot confirm disk admission for removal; \
             restore the lock or restart the runtime for recovery, then retry removal"
                .into(),
        )));

        let (rt, _dir) = make_runtime(None, ExperimentalFeatures::default());

        // Path 1: Explicit retry helper waits for a transient disk read lock to drop.
        let bx1 = rt
            .create_box_impl(BoxOptions {
                rootfs: RootfsSpec::Image("alpine:latest".into()),
                ..Default::default()
            })
            .await
            .expect("create box 1");
        let id1 = bx1.id().clone();
        let dir1 = bx1.layout.root().to_path_buf();
        let lock_id1 = bx1.state.read().lock_id.expect("lock_id 1");
        std::fs::create_dir_all(&dir1).expect("create box dir 1");
        drop(bx1);

        let disk_locker1 = rt
            .disk_lock_manager
            .retrieve(lock_id1)
            .expect("disk lock 1");
        let locked1 = Arc::new(std::sync::Barrier::new(2));
        let locked1_bg = Arc::clone(&locked1);
        let holder1 = std::thread::spawn(move || {
            let _read_guard =
                crate::lock::ReadLockGuard::try_new(disk_locker1.as_ref()).expect("read lock 1");
            locked1_bg.wait();
            std::thread::sleep(std::time::Duration::from_millis(150));
        });
        locked1.wait();

        let rt1 = Arc::clone(&rt);
        let id1_rm = id1.clone();
        tokio::task::spawn_blocking(move || remove_builder_box_with_retry(&rt1, &id1_rm))
            .await
            .expect("join remove task")
            .expect("retry removal must succeed after disk read lock releases");
        holder1.join().expect("join lock holder 1");

        assert!(rt.box_manager.box_by_id(&id1).unwrap().is_none());
        assert!(!dir1.exists());
        assert!(matches!(
            rt.lock_manager.retrieve(lock_id1),
            Err(BoxliteError::NotFound(_))
        ));
        assert!(matches!(
            rt.disk_lock_manager.retrieve(lock_id1),
            Err(BoxliteError::NotFound(_))
        ));

        // Path 2: BuilderBoxCleanupGuard::drop also retries on transient disk read lock.
        let bx2 = rt
            .create_box_impl(BoxOptions {
                rootfs: RootfsSpec::Image("alpine:latest".into()),
                ..Default::default()
            })
            .await
            .expect("create box 2");
        let id2 = bx2.id().clone();
        let dir2 = bx2.layout.root().to_path_buf();
        let lock_id2 = bx2.state.read().lock_id.expect("lock_id 2");
        std::fs::create_dir_all(&dir2).expect("create box dir 2");
        drop(bx2);

        let disk_locker2 = rt
            .disk_lock_manager
            .retrieve(lock_id2)
            .expect("disk lock 2");
        let locked2 = Arc::new(std::sync::Barrier::new(2));
        let locked2_bg = Arc::clone(&locked2);
        let holder2 = std::thread::spawn(move || {
            let _read_guard =
                crate::lock::ReadLockGuard::try_new(disk_locker2.as_ref()).expect("read lock 2");
            locked2_bg.wait();
            std::thread::sleep(std::time::Duration::from_millis(150));
        });
        locked2.wait();

        drop(BuilderBoxCleanupGuard::new(Arc::clone(&rt), id2.clone()));
        holder2.join().expect("join lock holder 2");
        crate::runtime::BoxliteRuntime::drain_pending_rollbacks(Some(5))
            .await
            .expect("drain rollbacks");

        assert!(rt.box_manager.box_by_id(&id2).unwrap().is_none());
        assert!(!dir2.exists());
        assert!(matches!(
            rt.lock_manager.retrieve(lock_id2),
            Err(BoxliteError::NotFound(_))
        ));
        assert!(matches!(
            rt.disk_lock_manager.retrieve(lock_id2),
            Err(BoxliteError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn run_guarded_builder_capture_cleans_up_after_cancel_beyond_retry_window() {
        use std::time::Duration;

        let (rt, _dir) = make_runtime(None, ExperimentalFeatures::default());
        let bx = rt
            .create_box_impl(BoxOptions {
                rootfs: RootfsSpec::Image("alpine:latest".into()),
                ..Default::default()
            })
            .await
            .expect("create builder box");
        let box_id = bx.id().clone();
        let box_dir = bx.layout.root().to_path_buf();
        let lock_id = bx.state.read().lock_id.expect("lock_id");
        std::fs::create_dir_all(&box_dir).expect("create box dir");

        let locker = rt.lock_manager.retrieve(lock_id).expect("lifecycle lock");
        let op_guard = crate::lock::OwnedLockGuard::new_async(locker).await;
        let cleanup = BuilderBoxCleanupGuard::new(Arc::clone(&rt), box_id.clone());

        let started = Arc::new(tokio::sync::Notify::new());
        let released = Arc::new(tokio::sync::Notify::new());
        let started_bg = Arc::clone(&started);
        let released_bg = Arc::clone(&released);

        let retry_window =
            BUILDER_REMOVE_RETRY_DELAY * u32::try_from(BUILDER_REMOVE_MAX_ATTEMPTS - 1).unwrap();
        let hold_duration = retry_window + Duration::from_millis(150);
        assert!(
            hold_duration > retry_window,
            "hold_duration ({hold_duration:?}) must exceed retry window ({retry_window:?})"
        );

        let mut capture_fut = Box::pin(run_guarded_builder_capture(
            bx,
            cleanup,
            move |_bx| async move {
                let _op_guard = op_guard;
                started_bg.notify_one();
                tokio::time::sleep(hold_duration).await;
                drop(_op_guard);
                released_bg.notify_one();
                Ok::<(), BoxliteError>(())
            },
        ));

        // Ensure the background capture task has started and holds op_guard.
        let started_wait = started.notified();
        tokio::pin!(started_wait);
        let timeout_res = tokio::select! {
            _ = &mut started_wait => {
                // Verify the real lifecycle lock blocks removal while capture holds op_guard.
                let busy_err = rt
                    .remove_box(&box_id, true)
                    .expect_err("remove_box must fail while op_guard is held");
                assert!(is_lock_busy_remove_error(&busy_err), "unexpected error: {busy_err:?}");
                // Cancel the caller at 50ms while capture continues holding op_guard beyond retry_window.
                tokio::time::timeout(Duration::from_millis(50), &mut capture_fut).await
            }
            res = &mut capture_fut => Ok(res),
        };
        assert!(
            timeout_res.is_err(),
            "caller future must time out and be cancelled while op_guard is still held"
        );
        drop(capture_fut);

        tokio::time::timeout(hold_duration + Duration::from_secs(5), released.notified())
            .await
            .expect("capture task must release op_guard");

        // Wait for the spawned capture task to observe tx.send Err, drop the box and guard,
        // and finish background removal.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if rt.box_manager.box_by_id(&box_id).unwrap().is_none()
                    && !box_dir.exists()
                    && matches!(
                        rt.lock_manager.retrieve(lock_id),
                        Err(BoxliteError::NotFound(_))
                    )
                    && matches!(
                        rt.disk_lock_manager.retrieve(lock_id),
                        Err(BoxliteError::NotFound(_))
                    )
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect(
            "builder box DB record, directory, and locks must be cleared after op_guard release",
        );

        crate::runtime::BoxliteRuntime::drain_pending_rollbacks(Some(5))
            .await
            .expect("drain rollbacks");
        assert!(rt.box_manager.box_by_id(&box_id).unwrap().is_none());
        assert!(!box_dir.exists());
        assert!(matches!(
            rt.lock_manager.retrieve(lock_id),
            Err(BoxliteError::NotFound(_))
        ));
        assert!(matches!(
            rt.disk_lock_manager.retrieve(lock_id),
            Err(BoxliteError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn run_guarded_builder_start_cleans_up_after_cancel_beyond_retry_window() {
        use std::time::Duration;

        let (rt, _dir) = make_runtime(None, ExperimentalFeatures::default());
        let bx = rt
            .create_box_impl(BoxOptions {
                rootfs: RootfsSpec::Image("alpine:latest".into()),
                ..Default::default()
            })
            .await
            .expect("create builder box");
        let box_id = bx.id().clone();
        let box_dir = bx.layout.root().to_path_buf();
        let lock_id = bx.state.read().lock_id.expect("lock_id");
        std::fs::create_dir_all(&box_dir).expect("create box dir");

        let locker = rt.lock_manager.retrieve(lock_id).expect("lifecycle lock");
        let op_guard = crate::lock::OwnedLockGuard::new_async(locker).await;
        let cleanup = BuilderBoxCleanupGuard::new(Arc::clone(&rt), box_id.clone());

        let started = Arc::new(tokio::sync::Notify::new());
        let released = Arc::new(tokio::sync::Notify::new());
        let started_bg = Arc::clone(&started);
        let released_bg = Arc::clone(&released);

        let retry_window =
            BUILDER_REMOVE_RETRY_DELAY * u32::try_from(BUILDER_REMOVE_MAX_ATTEMPTS - 1).unwrap();
        let hold_duration = retry_window + Duration::from_millis(150);
        assert!(hold_duration > Duration::from_secs(1));

        let mut start_fut = Box::pin(run_guarded_builder_start(
            bx,
            cleanup,
            move |_bx| async move {
                let _op_guard = op_guard;
                started_bg.notify_one();
                tokio::time::sleep(hold_duration).await;
                drop(_op_guard);
                released_bg.notify_one();
                Err(BoxliteError::Engine("simulated start rollback".into()))
            },
        ));

        let started_wait = started.notified();
        tokio::pin!(started_wait);
        let timeout_res = tokio::select! {
            _ = &mut started_wait => {
                let busy_err = rt
                    .remove_box(&box_id, true)
                    .expect_err("remove_box must fail while start rollback holds op_guard");
                assert!(is_lock_busy_remove_error(&busy_err), "unexpected error: {busy_err:?}");
                tokio::time::timeout(Duration::from_millis(50), &mut start_fut).await
            }
            res = &mut start_fut => Ok(res),
        };
        assert!(
            timeout_res.is_err(),
            "caller future must time out while start rollback holds op_guard"
        );
        drop(start_fut);

        tokio::time::timeout(hold_duration + Duration::from_secs(5), released.notified())
            .await
            .expect("start task must finish rollback and release op_guard");

        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if rt.box_manager.box_by_id(&box_id).unwrap().is_none()
                    && !box_dir.exists()
                    && matches!(
                        rt.lock_manager.retrieve(lock_id),
                        Err(BoxliteError::NotFound(_))
                    )
                    && matches!(
                        rt.disk_lock_manager.retrieve(lock_id),
                        Err(BoxliteError::NotFound(_))
                    )
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect(
            "builder box DB record, directory, and locks must be cleared after cancelled start",
        );

        crate::runtime::BoxliteRuntime::drain_pending_rollbacks(Some(5))
            .await
            .expect("drain rollbacks");
        assert!(rt.box_manager.box_by_id(&box_id).unwrap().is_none());
        assert!(!box_dir.exists());
    }

    #[tokio::test]
    async fn run_guarded_builder_stop_cleans_up_after_cancel_beyond_retry_window() {
        use std::time::Duration;

        let (rt, _dir) = make_runtime(None, ExperimentalFeatures::default());
        let bx = rt
            .create_box_impl(BoxOptions {
                rootfs: RootfsSpec::Image("alpine:latest".into()),
                ..Default::default()
            })
            .await
            .expect("create builder box");
        let box_id = bx.id().clone();
        let box_dir = bx.layout.root().to_path_buf();
        let lock_id = bx.state.read().lock_id.expect("lock_id");
        std::fs::create_dir_all(&box_dir).expect("create box dir");

        let locker = rt.lock_manager.retrieve(lock_id).expect("lifecycle lock");
        let op_guard = crate::lock::OwnedLockGuard::new_async(locker).await;
        let cleanup = BuilderBoxCleanupGuard::new(Arc::clone(&rt), box_id.clone());

        let started = Arc::new(tokio::sync::Notify::new());
        let released = Arc::new(tokio::sync::Notify::new());
        let started_bg = Arc::clone(&started);
        let released_bg = Arc::clone(&released);

        let retry_window =
            BUILDER_REMOVE_RETRY_DELAY * u32::try_from(BUILDER_REMOVE_MAX_ATTEMPTS - 1).unwrap();
        let hold_duration = retry_window + Duration::from_millis(150);
        assert!(hold_duration > Duration::from_secs(1));

        let mut stop_fut = Box::pin(run_guarded_builder_stop(
            bx,
            cleanup,
            move |_bx| async move {
                let _op_guard = op_guard;
                started_bg.notify_one();
                tokio::time::sleep(hold_duration).await;
                drop(_op_guard);
                released_bg.notify_one();
            },
        ));

        let started_wait = started.notified();
        tokio::pin!(started_wait);
        let timeout_res = tokio::select! {
            _ = &mut started_wait => {
                let busy_err = rt
                    .remove_box(&box_id, true)
                    .expect_err("remove_box must fail while stop holds op_guard");
                assert!(is_lock_busy_remove_error(&busy_err), "unexpected error: {busy_err:?}");
                tokio::time::timeout(Duration::from_millis(50), &mut stop_fut).await
            }
            res = &mut stop_fut => Ok(res),
        };
        assert!(
            timeout_res.is_err(),
            "caller future must time out while stop holds op_guard"
        );
        drop(stop_fut);

        tokio::time::timeout(hold_duration + Duration::from_secs(5), released.notified())
            .await
            .expect("stop task must finish and release op_guard");

        crate::runtime::BoxliteRuntime::drain_pending_rollbacks(Some(10))
            .await
            .expect("drain rollbacks must wait for cancelled stop+remove");
        assert!(rt.box_manager.box_by_id(&box_id).unwrap().is_none());
        assert!(!box_dir.exists());
        assert!(matches!(
            rt.lock_manager.retrieve(lock_id),
            Err(BoxliteError::NotFound(_))
        ));
        assert!(matches!(
            rt.disk_lock_manager.retrieve(lock_id),
            Err(BoxliteError::NotFound(_))
        ));
    }

    #[test]
    fn verify_staged_boot_assets_match_expected_accepts_match_and_rejects_mismatch() {
        let dir = TempDir::new_in("/tmp").expect("temp dir");
        let boot_dir = dir.path().join("boot");
        std::fs::create_dir_all(&boot_dir).unwrap();

        let kernel_sha = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
        let initramfs_sha =
            "sha256:2222222222222222222222222222222222222222222222222222222222222222";
        let other_sha = "sha256:3333333333333333333333333333333333333333333333333333333333333333";

        // Missing manifest fails closed.
        let missing_err = verify_staged_boot_assets_match_expected(&boot_dir, kernel_sha, None)
            .expect_err("missing manifest must fail");
        assert!(matches!(missing_err, BoxliteError::Engine(_)));

        let write_manifest = |k: &str, i: Option<&str>| {
            let mut obj = serde_json::json!({
                "version": 1,
                "generation": "gen_123456",
                "format": "elf",
                "kernel_sha256": k,
            });
            if let Some(val) = i {
                obj["initramfs_sha256"] = serde_json::json!(val);
            }
            std::fs::write(boot_dir.join("current.json"), obj.to_string()).unwrap();
        };

        write_manifest(kernel_sha, None);
        assert!(verify_staged_boot_assets_match_expected(&boot_dir, kernel_sha, None).is_ok());

        let swapped_kernel = verify_staged_boot_assets_match_expected(&boot_dir, other_sha, None)
            .expect_err("swapped kernel digest must fail");
        assert!(matches!(swapped_kernel, BoxliteError::Engine(_)));

        write_manifest(kernel_sha, Some(initramfs_sha));
        assert!(
            verify_staged_boot_assets_match_expected(&boot_dir, kernel_sha, Some(initramfs_sha))
                .is_ok()
        );
        let swapped_initrd =
            verify_staged_boot_assets_match_expected(&boot_dir, kernel_sha, Some(other_sha))
                .expect_err("swapped initramfs digest must fail");
        assert!(matches!(swapped_initrd, BoxliteError::Engine(_)));
        let unexpected_initrd =
            verify_staged_boot_assets_match_expected(&boot_dir, kernel_sha, None)
                .expect_err("unexpected initramfs digest must fail");
        assert!(matches!(unexpected_initrd, BoxliteError::Engine(_)));
    }

    #[tokio::test]
    async fn drain_pending_rollbacks_waits_for_cancelled_builder_op_and_stop() {
        use std::time::Duration;

        let (rt, _dir) = make_runtime(None, ExperimentalFeatures::default());

        // 1. run_guarded_builder_op registers rollback before spawning its task.
        let op_bx = rt
            .create_box_impl(BoxOptions {
                rootfs: RootfsSpec::Image("alpine:latest".into()),
                ..Default::default()
            })
            .await
            .expect("create op builder box");
        let op_box_id = op_bx.id().clone();
        let op_cleanup = BuilderBoxCleanupGuard::new(Arc::clone(&rt), op_box_id.clone());
        let (op_release_tx, op_release_rx) = tokio::sync::oneshot::channel::<()>();
        let mut op_fut = Box::pin(run_guarded_builder_op(
            "test-op",
            op_bx,
            op_cleanup,
            move |_bx| async move {
                let _ = op_release_rx.await;
                Ok(())
            },
        ));
        tokio::select! {
            biased;
            _ = &mut op_fut => panic!("builder op must wait on gate"),
            _ = std::future::ready(()) => {}
        }
        drop(op_fut);

        assert!(
            tokio::time::timeout(
                Duration::from_millis(50),
                crate::runtime::BoxliteRuntime::drain_pending_rollbacks(Some(5)),
            )
            .await
            .is_err(),
            "drain_pending_rollbacks must not return before cancelled builder op releases its rollback guard"
        );
        let _ = op_release_tx.send(());
        crate::runtime::BoxliteRuntime::drain_pending_rollbacks(Some(5))
            .await
            .expect("drain completes after builder op gate opens");
        assert!(rt.box_manager.box_by_id(&op_box_id).unwrap().is_none());

        // 2. run_guarded_builder_stop registers rollback before spawning its task.
        let stop_bx = rt
            .create_box_impl(BoxOptions {
                rootfs: RootfsSpec::Image("alpine:latest".into()),
                ..Default::default()
            })
            .await
            .expect("create stop builder box");
        let stop_box_id = stop_bx.id().clone();
        let stop_cleanup = BuilderBoxCleanupGuard::new(Arc::clone(&rt), stop_box_id.clone());
        let (stop_release_tx, stop_release_rx) = tokio::sync::oneshot::channel::<()>();
        let mut stop_fut = Box::pin(run_guarded_builder_stop(
            stop_bx,
            stop_cleanup,
            move |_bx| async move {
                let _ = stop_release_rx.await;
            },
        ));
        tokio::select! {
            biased;
            _ = &mut stop_fut => panic!("builder stop must wait on gate"),
            _ = std::future::ready(()) => {}
        }
        drop(stop_fut);

        assert!(
            tokio::time::timeout(
                Duration::from_millis(50),
                crate::runtime::BoxliteRuntime::drain_pending_rollbacks(Some(5)),
            )
            .await
            .is_err(),
            "drain_pending_rollbacks must not return before cancelled builder stop releases its rollback guard"
        );
        let _ = stop_release_tx.send(());
        crate::runtime::BoxliteRuntime::drain_pending_rollbacks(Some(5))
            .await
            .expect("drain completes after builder stop gate opens");
        assert!(rt.box_manager.box_by_id(&stop_box_id).unwrap().is_none());
    }

    #[tokio::test]
    async fn drain_pending_rollbacks_waits_for_cancelled_builder_create() {
        use std::time::Duration;

        let (rt, _dir) = make_runtime(None, ExperimentalFeatures::default());
        let create_rt = Arc::clone(&rt);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let created_id = Arc::new(std::sync::Mutex::new(None));
        let created_id_task = Arc::clone(&created_id);

        let mut create_fut = Box::pin(spawn_guarded_builder_create(&rt, async move {
            let _ = started_tx.send(());
            let _ = release_rx.await;
            let bx = create_rt
                .create_box_impl(BoxOptions {
                    rootfs: RootfsSpec::Image("alpine:latest".into()),
                    ..Default::default()
                })
                .await?;
            *created_id_task.lock().unwrap() = Some(bx.id().clone());
            Ok(bx)
        }));

        tokio::select! {
            biased;
            _ = &mut create_fut => panic!("builder create must wait on gate"),
            res = started_rx => res.expect("create task must start"),
        }
        drop(create_fut);

        assert!(
            tokio::time::timeout(
                Duration::from_millis(50),
                crate::runtime::BoxliteRuntime::drain_pending_rollbacks(Some(5)),
            )
            .await
            .is_err(),
            "drain_pending_rollbacks must not return before cancelled builder create finishes cleanup"
        );

        let _ = release_tx.send(());
        crate::runtime::BoxliteRuntime::drain_pending_rollbacks(Some(5))
            .await
            .expect("drain completes after builder create gate opens");
        let box_id = created_id
            .lock()
            .unwrap()
            .clone()
            .expect("builder create task must have created box before dropping guard");
        assert!(rt.box_manager.box_by_id(&box_id).unwrap().is_none());
    }
}
