use crate::db::{BoxStore, Database};
use crate::experimental::ExperimentalFeatures;
use crate::images::{ImageDiskManager, ImageManager};
use crate::litebox::box_impl::{BoxEvent, BoxRun};
use crate::litebox::config::BoxConfig;
use crate::litebox::{BoxManager, LiteBox, LocalSnapshotBackend, SharedBoxImpl};
use crate::lock::{LockGuard, LockManager, Locker};
use crate::metrics::{RuntimeMetrics, RuntimeMetricsStorage};
use crate::rootfs::guest::{GuestRootfs, GuestRootfsManager};
use crate::runtime::app_snapshot::AppSnapshotConfig;
use crate::runtime::id::{BoxID, BoxIDMint};
use crate::runtime::layout::{BoxFilesystemLayout, FilesystemLayout, FsLayoutConfig};
use crate::runtime::lock::RuntimeLock;
use crate::runtime::options::{BoxArchive, BoxOptions, BoxliteOptions};
use crate::runtime::signal_handler::timeout_to_duration;
use crate::runtime::types::{BoxInfo, BoxState, BoxStatus, ContainerID};
use crate::vmm::controller::{ShimHandler, VmmHandler};
use boxlite_shared::{BoxliteError, BoxliteResult};
use chrono::Utc;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock, Weak};
use tokio::sync::OnceCell;
use tokio_util::sync::CancellationToken;

// A fingerprinted record must match both the admitted run and the live process.
fn reconnect_for_cleanup(
    config: &BoxConfig,
    layout: &BoxFilesystemLayout,
    pid: u32,
) -> BoxliteResult<Option<crate::vmm::VmHandle>> {
    use crate::vmm::{VmHandle, VmIdentity};
    let path = layout.pid_file_path();
    if !path.try_exists()? {
        return Ok(None);
    }
    let process = crate::util::PidFileReader::at(path).read()?;
    if process.pid != pid {
        return Err(BoxliteError::InvalidState("shim PID changed".into()));
    }
    if process.start_time.is_none() {
        return Ok(None);
    }
    // A launcher can exit before the watcher commits its status. Keep its
    // record for stop_run to verify before reaping any detached descendants.
    let identity = VmIdentity {
        box_id: config.id.clone(),
        layout: layout.clone(),
        engine: config.engine_kind,
        process,
    };
    if crate::util::process_start_time(pid) != process.start_time
        && crate::util::is_process_alive(pid)
    {
        return Err(BoxliteError::InvalidState("shim identity changed".into()));
    }
    Ok(Some(VmHandle::new(
        identity,
        ShimHandler::from_pid(pid, config.id.clone()),
    )))
}

fn stop_unverified(pid: u32, id: &BoxID) {
    // SIGTERM triggers shim's graceful shutdown handler (Guest.Shutdown RPC)
    unsafe {
        libc::kill(pid as i32, libc::SIGTERM);
    }

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while crate::util::is_process_alive(pid) {
        if std::time::Instant::now() >= deadline {
            eprintln!(
                "[boxlite] Shim didn't exit after SIGTERM, force killing: id={id}, pid={pid}"
            );
            crate::util::kill_process(pid);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

fn litebox_from_impl(box_impl: SharedBoxImpl) -> BoxliteResult<LiteBox> {
    // Startup recovery, fresh boot and handle handout share one watcher per run.
    box_impl.watch_running_box()?;

    let box_backend: Arc<dyn crate::runtime::backend::BoxBackend> = box_impl.clone();
    let network_backend: Arc<dyn crate::runtime::backend::BoxNetworkBackend> = box_impl.clone();
    let snapshot_backend: Arc<dyn crate::runtime::backend::SnapshotBackend> =
        Arc::new(LocalSnapshotBackend::new(box_impl));
    Ok(LiteBox::new(box_backend, network_backend, snapshot_backend))
}

/// Record that the box's main command is over, taking its exit code from the
/// guest-written exit file.
///
/// Two callers reach this from opposite directions and must agree: the live
/// watcher in `BoxImpl` (a long-lived runtime sees the shim die) and
/// `recover_boxes` (a fresh process finds a Running box with a dead shim).
/// A missing record leaves `exit_code` as None rather than inventing a 0 —
/// the box stopped, but nobody witnessed how.
pub(crate) fn record_main_command_exit(state: &mut BoxState, exit_file: &std::path::Path) {
    if let Some(record) = boxlite_shared::layout::ExitRecord::read(exit_file) {
        state.exit_code = Some(record.exit_code);
    }
    state.mark_stop();
}

/// Archive the active exit file as `exit.previous`, freeing the canonical
/// slot for the next crash. Single-slot rotation — any prior `exit.previous`
/// is overwritten. NotFound on source is tolerated.
pub(crate) fn stash_exit_file(layout: &BoxFilesystemLayout) {
    let src = layout.exit_file_path();
    let dst = layout.exit_previous_path();
    match std::fs::rename(&src, &dst) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!(
            error = %e,
            src = %src.display(),
            "Failed to stash exit file"
        ),
    }
}

/// Remove a staged/residual checkpoint directory only after DB state is committed.
pub(crate) fn clear_aborted_checkpoint(box_id: &BoxID, checkpoint_dir: &std::path::Path) {
    if checkpoint_dir.exists()
        && let Err(e) = std::fs::remove_dir_all(checkpoint_dir)
    {
        tracing::warn!(
            box_id = %box_id,
            path = %checkpoint_dir.display(),
            error = %e,
            "Failed to remove staged checkpoint directory during recovery"
        );
    }
}

/// Settle an uncommitted app-snapshot restore (never committed `Running + started_at`)
/// as `Failed` with cleared launch provenance so `BoxBuilder::resolve_init_flags`
/// never reuses an uncommitted template COW disk.
fn settle_uncommitted_app_restore_failed(state: &mut BoxState, reason: &str) {
    state.set_pid(None);
    state.started_at = None;
    state.pending_memory_restore = false;
    state.pending_memory_restore_guest_rootfs = None;
    state.pending_app_restore = false;
    state.container_id = None;
    state.rootfs_initialized = Some(false);
    state.resolved_image = None;
    state.mark_failed(reason);
}

/// Best-effort removal of an uncommitted app-snapshot COW disk after DB state is persisted.
fn remove_uncommitted_app_restore_disk(box_id: &BoxID, box_layout: &BoxFilesystemLayout) {
    let disk_path = box_layout.disk_path();
    if let Err(error) = std::fs::remove_file(&disk_path)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(
            box_id = %box_id,
            path = %disk_path.display(),
            %error,
            "Failed to remove uncommitted app snapshot disk during recovery"
        );
    }
}

/// Move a directory tree, falling back to recursive copy + remove if rename
/// fails with EXDEV. The import/clone staging dir and the canonical boxes dir
/// can live on different filesystems (e.g. a tmpfs scratch area vs the on-disk
/// data dir), where a plain `rename()` fails with "Invalid cross-device link".
fn move_dir_cross_fs(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    match std::fs::rename(src, dst) {
        Ok(()) => {
            sync_directory_tree(dst)?;
            sync_parent_directory(src)?;
            if src.parent() != dst.parent() {
                sync_parent_directory(dst)?;
            }
            Ok(())
        }
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
            copy_dir_recursive(src, dst)?;
            sync_directory_tree(dst)?;
            sync_parent_directory(dst)?;
            std::fs::remove_dir_all(src).and_then(|()| sync_parent_directory(src))
        }
        Err(e) => Err(e),
    }
}

fn sync_parent_directory(path: &std::path::Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}

fn sync_directory_tree(path: &std::path::Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let child = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            sync_directory_tree(&child)?;
        } else if file_type.is_file() {
            std::fs::File::open(child)?.sync_all()?;
        }
    }
    std::fs::File::open(path)?.sync_all()
}

fn cleanup_clone_staging_after_error(
    staging: tempfile::TempDir,
    dependencies: &crate::db::BackingDependencyStore,
    intent: crate::db::BackingIntent,
    reason: &str,
) {
    let staging_path = staging.path().to_path_buf();
    drop(staging);
    match staging_path.try_exists() {
        Ok(false) => {
            if let Err(error) = dependencies.cancel_intents_under(&staging_path) {
                tracing::warn!(
                    path = %staging_path.display(),
                    %error,
                    reason,
                    "Could not cancel clone intents after staging cleanup"
                );
            }
            if let Err(error) = dependencies.reconcile_intent(intent) {
                tracing::warn!(
                    path = %staging_path.display(),
                    %error,
                    reason,
                    "Could not reconcile clone intent after staging cleanup"
                );
            }
        }
        Ok(true) => tracing::warn!(
            path = %staging_path.display(),
            reason,
            "Keeping clone backing intent because staging cleanup failed"
        ),
        Err(error) => tracing::warn!(
            path = %staging_path.display(),
            %error,
            reason,
            "Keeping clone backing intent after uncertain staging cleanup"
        ),
    }
}

fn cleanup_unpublished_box_home(
    box_home: &std::path::Path,
    staging_dir: &std::path::Path,
    dependencies: &crate::db::BackingDependencyStore,
    intent: Option<crate::db::BackingIntent>,
) -> BoxliteResult<()> {
    for path in [box_home, staging_dir] {
        match std::fs::remove_dir_all(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(BoxliteError::Storage(format!(
                    "Failed to clean unpublished box path {}: {error}",
                    path.display()
                )));
            }
        }
    }
    if let Some(intent) = intent
        && let Err(error) = dependencies.cancel(intent)
    {
        tracing::warn!(
            path = %box_home.display(),
            %error,
            "Could not cancel clone backing intent after unpublished box cleanup"
        );
    }
    Ok(())
}

fn spawn_provision_cleanup_monitor(
    runtime_lock: Arc<RuntimeLock>,
    pending: PendingProvisionGuard,
    box_home: PathBuf,
    staging_dir: PathBuf,
    dependencies: crate::db::BackingDependencyStore,
    intent: Option<crate::db::BackingIntent>,
    move_done: tokio::sync::oneshot::Receiver<()>,
    published: tokio::sync::oneshot::Receiver<()>,
) -> tokio::task::JoinHandle<()> {
    // This async monitor owns cleanup until the Box row is durable. The
    // publication receiver closes if provisioning exits before persistence.
    // Wait for the move worker first so cleanup cannot race a directory copy.
    tokio::spawn(async move {
        let _ = move_done.await;
        if published.await.is_err() {
            let cleanup_path = box_home.clone();
            let cleanup = tokio::task::spawn_blocking(move || {
                let _pending = pending;
                let _runtime_lock = runtime_lock;
                cleanup_unpublished_box_home(&box_home, &staging_dir, &dependencies, intent)
            });
            match cleanup.await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => tracing::warn!(
                    path = %cleanup_path.display(),
                    %error,
                    "Could not clean unpublished box after provisioning was abandoned"
                ),
                Err(error) => tracing::warn!(
                    path = %cleanup_path.display(),
                    %error,
                    "Unpublished box cleanup task failed after provisioning was abandoned"
                ),
            }
        }
    })
}

/// Recursively copy a directory tree, preserving symlinks as symlinks.
fn copy_dir_recursive(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let ty = entry.file_type()?;
        if ty.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else if ty.is_symlink() {
            let target = std::fs::read_link(&from)?;
            std::os::unix::fs::symlink(target, &to)?;
        } else {
            std::fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

/// Internal runtime state protected by single lock.
///
/// **Shared via Arc**: This is the actual shared state that can be cloned cheaply.
pub type SharedRuntimeImpl = Arc<RuntimeImpl>;

/// Tracks in-flight async/background `CleanupGuard` rollbacks so `shutdown()`
/// and `shutdown_sync()` can wait for them before returning.
pub(crate) struct RollbackTracker {
    count: std::sync::Mutex<usize>,
    cv: std::sync::Condvar,
    watch_tx: tokio::sync::watch::Sender<usize>,
    _watch_rx: tokio::sync::watch::Receiver<usize>,
}

impl RollbackTracker {
    fn new() -> Self {
        let (watch_tx, _watch_rx) = tokio::sync::watch::channel(0);
        Self {
            count: std::sync::Mutex::new(0),
            cv: std::sync::Condvar::new(),
            watch_tx,
            _watch_rx,
        }
    }

    fn increment(&self) {
        let mut guard = self.count.lock().unwrap_or_else(|e| e.into_inner());
        *guard += 1;
        let _ = self.watch_tx.send(*guard);
    }

    fn decrement(&self) {
        let mut guard = self.count.lock().unwrap_or_else(|e| e.into_inner());
        *guard = guard.saturating_sub(1);
        let _ = self.watch_tx.send(*guard);
        if *guard == 0 {
            self.cv.notify_all();
        }
    }

    async fn wait_async(&self, deadline: Option<tokio::time::Instant>) -> Result<(), ()> {
        let mut rx = self.watch_tx.subscribe();
        if *rx.borrow_and_update() == 0 {
            return Ok(());
        }
        let wait = rx.wait_for(|&n| n == 0);
        match deadline {
            Some(dl) => match tokio::time::timeout_at(dl, wait).await {
                Ok(Ok(_)) | Ok(Err(_)) => Ok(()),
                Err(_) => Err(()),
            },
            None => {
                let _ = wait.await;
                Ok(())
            }
        }
    }

    fn wait_sync(&self, timeout: std::time::Duration) -> bool {
        let guard = self.count.lock().unwrap_or_else(|e| e.into_inner());
        if *guard == 0 {
            return true;
        }
        let (guard, result) = self
            .cv
            .wait_timeout_while(guard, timeout, |n| *n > 0)
            .unwrap_or_else(|e| e.into_inner());
        !result.timed_out() || *guard == 0
    }
}

/// Process-wide counter for in-flight `CleanupGuard` rollbacks so non-default
/// runtimes dropped without an explicit `shutdown()` still get a bounded
/// wait during normal process exit.
struct GlobalPendingRollbacks {
    count: std::sync::Mutex<usize>,
    cv: std::sync::Condvar,
}

impl GlobalPendingRollbacks {
    const fn new() -> Self {
        Self {
            count: std::sync::Mutex::new(0),
            cv: std::sync::Condvar::new(),
        }
    }

    fn increment(&self) {
        let mut guard = self.count.lock().unwrap_or_else(|e| e.into_inner());
        *guard += 1;
    }

    fn decrement(&self) {
        let mut guard = self.count.lock().unwrap_or_else(|e| e.into_inner());
        *guard = guard.saturating_sub(1);
        if *guard == 0 {
            self.cv.notify_all();
        }
    }

    fn wait_sync(&self, timeout: std::time::Duration) -> bool {
        let guard = self.count.lock().unwrap_or_else(|e| e.into_inner());
        if *guard == 0 {
            return true;
        }
        let (guard, result) = self
            .cv
            .wait_timeout_while(guard, timeout, |n| *n > 0)
            .unwrap_or_else(|e| e.into_inner());
        !result.timed_out() || *guard == 0
    }
}

static GLOBAL_PENDING_ROLLBACKS: GlobalPendingRollbacks = GlobalPendingRollbacks::new();
static ROLLBACK_ATEXIT_ONCE: std::sync::Once = std::sync::Once::new();

extern "C" fn wait_pending_rollbacks_on_exit() {
    let _ = std::panic::catch_unwind(|| {
        if !GLOBAL_PENDING_ROLLBACKS.wait_sync(std::time::Duration::from_secs(10)) {
            tracing::warn!("Pending rollbacks timed out during process exit");
        }
    });
}

/// Process-wide registry of weak references to each local runtime's
/// `RollbackTracker`.
///
/// Storing `Weak` avoids extending any `RuntimeImpl` or `RollbackTracker`
/// lifetime while letting process-exit barriers await in-flight async
/// rollbacks across all default and non-default runtimes (including runtimes
/// whose `BoxliteRuntime` handle was already dropped, since
/// `PendingRollbackGuard` keeps its `Arc<RollbackTracker>` alive until the
/// rollback finishes).
struct RollbackRegistry {
    trackers: std::sync::Mutex<Vec<Weak<RollbackTracker>>>,
}

impl RollbackRegistry {
    const fn new() -> Self {
        Self {
            trackers: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn register(&self, tracker: &Arc<RollbackTracker>) {
        let mut guard = self.trackers.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|w| w.strong_count() > 0);
        guard.push(Arc::downgrade(tracker));
    }

    fn snapshot_and_prune(&self) -> Vec<Arc<RollbackTracker>> {
        let mut guard = self.trackers.lock().unwrap_or_else(|e| e.into_inner());
        let mut active = Vec::new();
        guard.retain(|w| match w.upgrade() {
            Some(tracker) => {
                active.push(tracker);
                true
            }
            None => false,
        });
        active
    }

    fn prune(&self) {
        let mut guard = self.trackers.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|w| w.strong_count() > 0);
    }

    async fn wait_all(&self, deadline: Option<tokio::time::Instant>) -> BoxliteResult<()> {
        let active = self.snapshot_and_prune();
        let results =
            futures::future::join_all(active.iter().map(|t| t.wait_async(deadline))).await;
        drop(active);
        self.prune();
        if results.into_iter().any(|r| r.is_err()) {
            return Err(BoxliteError::Internal(
                "Pending rollbacks timed out".to_string(),
            ));
        }
        Ok(())
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.trackers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    #[cfg(test)]
    fn contains_tracker(&self, target: &Weak<RollbackTracker>) -> bool {
        self.trackers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|w| Weak::ptr_eq(w, target))
    }
}

static ROLLBACK_REGISTRY: RollbackRegistry = RollbackRegistry::new();

pub(crate) async fn wait_all_pending_rollbacks(timeout: Option<i32>) -> BoxliteResult<()> {
    let deadline = timeout_to_duration(timeout).map(|d| tokio::time::Instant::now() + d);
    wait_all_pending_rollbacks_with_deadline(deadline).await
}

pub(crate) async fn wait_all_pending_rollbacks_with_deadline(
    deadline: Option<tokio::time::Instant>,
) -> BoxliteResult<()> {
    ROLLBACK_REGISTRY.wait_all(deadline).await
}

#[cfg(test)]
pub(crate) fn rollback_registry_contains(target: &Weak<RollbackTracker>) -> bool {
    ROLLBACK_REGISTRY.contains_tracker(target)
}

/// RAII token keeping `RollbackTracker` incremented until an in-flight
/// `CleanupPayload` or detached stop worker finishes releasing its resources
/// and locks.
pub(crate) struct PendingRollbackGuard(Arc<RollbackTracker>);

impl Drop for PendingRollbackGuard {
    fn drop(&mut self) {
        self.0.decrement();
        GLOBAL_PENDING_ROLLBACKS.decrement();
    }
}

/// Tracks provisioning workers and cleanup that shutdown must wait for before
/// releasing the runtime home lock.
struct PendingProvisionGuard(Arc<RollbackTracker>);

impl PendingProvisionGuard {
    fn new(tracker: Arc<RollbackTracker>) -> Self {
        tracker.increment();
        Self(tracker)
    }
}

impl Drop for PendingProvisionGuard {
    fn drop(&mut self) {
        self.0.decrement();
    }
}

#[cfg(test)]
struct ProvisionMoveTestGate {
    started: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}

#[cfg(test)]
impl ProvisionMoveTestGate {
    fn new() -> Self {
        Self {
            started: tokio::sync::Notify::new(),
            resume: tokio::sync::Notify::new(),
        }
    }
}

/// Runtime inner implementation.
///
/// **Locking Strategy**:
/// - `sync_state`: Empty coordination lock - acquire when multi-step operations
///   on box_manager/image_manager need atomicity
/// - All managers have internal locking for individual operations
/// - Immutable fields: No lock needed - never change after creation
/// - Atomic fields: Lock-free (RuntimeMetricsStorage uses AtomicU64)
pub struct RuntimeImpl {
    /// Coordination lock for multi-step atomic operations.
    /// Acquire this BEFORE accessing box_manager/image_manager
    /// when you need atomicity across multiple operations.
    pub(crate) sync_state: RwLock<SynchronizedState>,
    pub(crate) watchers: Arc<crate::litebox::BoxWatchers>,

    // ========================================================================
    // COORDINATION REQUIRED: Acquire sync_state lock for multi-step operations
    // ========================================================================
    /// Box manager with integrated persistence (has internal RwLock)
    pub(crate) box_manager: BoxManager,
    /// Local managed-volume storage
    pub(crate) local_volume_store: crate::volumes::LocalVolumeStore,
    /// Image management (has internal RwLock via ImageStore)
    pub(crate) image_manager: ImageManager,

    // ========================================================================
    // NO COORDINATION NEEDED: Immutable or internally synchronized
    // ========================================================================
    /// Filesystem layout (immutable after init)
    pub(crate) layout: FilesystemLayout,
    /// Pure image disk cache manager (image layers → ext4, no guest binary)
    pub(crate) image_disk_mgr: ImageDiskManager,
    /// Versioned guest rootfs manager (image disk + guest binary → ext4)
    pub(crate) guest_rootfs_mgr: GuestRootfsManager,
    /// Guest rootfs lazy initialization (Arc<OnceCell>)
    pub(crate) guest_rootfs: Arc<OnceCell<GuestRootfs>>,
    /// Runtime-wide metrics (AtomicU64 based, lock-free)
    pub(crate) runtime_metrics: RuntimeMetricsStorage,

    /// Immutable release-candidate capability opt-ins for this runtime.
    pub(crate) experimental_features: ExperimentalFeatures,

    /// Resolved application snapshot pre-configuration (immutable after init).
    pub(crate) app_snapshots: AppSnapshotConfig,
    /// Search registry hosts extracted from `BoxliteOptions::image_registries`.
    pub(crate) app_snapshot_search_registries: Vec<String>,
    /// Lazy single-flight guard ensuring configured app snapshot templates are
    /// prepared at most once on the first user-facing `create()` / `get_or_create()`.
    app_snapshot_prepared: OnceCell<()>,

    /// Base disk manager for clone base lifecycle and ref-count tracking.
    pub(crate) base_disk_mgr: crate::disk::BaseDiskManager,

    /// Snapshot manager for per-box snapshot lifecycle (create, remove, restore).
    pub(crate) snapshot_mgr: crate::litebox::snapshot_mgr::SnapshotManager,

    /// Per-entity lock manager for multiprocess-safe locking.
    ///
    /// Provides locks for individual entities (boxes, volumes, etc.) that work
    /// across multiple processes. Similar to Podman's lock manager.
    pub(crate) lock_manager: Arc<dyn LockManager>,
    /// Shared disk admission in a separate namespace, using persisted lifecycle IDs.
    pub(crate) disk_lock_manager: Arc<dyn LockManager>,
    sync_cleanup_pending: AtomicBool,
    pending_box_storage_cleanup:
        std::sync::Mutex<HashMap<String, (PathBuf, Vec<crate::BaseDiskID>)>>,
    box_storage_cleanup_lock: std::sync::Mutex<()>,
    pending_cleanup_retry_active: AtomicBool,
    pending_cleanup_retry_workers: std::sync::Mutex<Vec<std::thread::JoinHandle<()>>>,

    /// Abstract factory for boxes' network control backends (the one place a
    /// concrete backend is chosen). Boxes create their backend through this, so
    /// no call site names a concrete backend — see [`crate::net::NetworkBackendFactory`].
    pub(crate) network_factory: Arc<dyn crate::net::NetworkBackendFactory>,

    /// Runtime filesystem lock (held for lifetime and shared with detached stop
    /// workers). Prevents multiple runtimes from using the same BOXLITE_HOME
    /// directory concurrently.
    pub(crate) _runtime_lock: Arc<RuntimeLock>,

    // ========================================================================
    // SHUTDOWN COORDINATION
    // ========================================================================
    /// Cancellation token for coordinated shutdown.
    /// When cancelled, all in-flight operations should terminate gracefully.
    /// Use `.is_cancelled()` for sync checks, `.cancelled()` for async select!.
    /// Child tokens are passed to each box via `.child_token()`.
    pub(crate) shutdown_token: CancellationToken,

    /// Tracks in-flight async/background `CleanupGuard` rollbacks so
    /// `shutdown()` / `shutdown_sync()` wait for them before returning.
    pending_rollbacks: Arc<RollbackTracker>,
    /// Tracks in-flight Box provisioning through staging moves and persistence.
    pending_provisions: Arc<RollbackTracker>,
    #[cfg(test)]
    provision_move_test_gate: std::sync::Mutex<Option<Arc<ProvisionMoveTestGate>>>,
}

/// Synchronized state protected by RwLock.
///
/// Acquire this when you need atomicity across multiple operations on
/// box_manager or image_manager.
pub struct SynchronizedState {
    /// Cache of active BoxImpl instances by ID.
    /// Uses Weak to allow automatic cleanup when all handles are dropped.
    active_boxes_by_id: HashMap<BoxID, Weak<crate::litebox::box_impl::BoxImpl>>,
    /// Cache of active BoxImpl instances by name (only for named boxes).
    active_boxes_by_name: HashMap<String, Weak<crate::litebox::box_impl::BoxImpl>>,
    /// Per-box parent cancellation tokens for execution operations.
    /// For `force = true` removal, evicted and cancelled after admission—before
    /// force-stop teardown on active boxes, or on confirmed removal for inactive
    /// boxes—even after all `LiteBox` handles are dropped. Pre-teardown failures
    /// and non-force removals (including natural-exit auto-removal) never cancel
    /// the token; non-force removals drop the map entry so buffered output and
    /// exit status can drain.
    box_exec_tokens: HashMap<BoxID, CancellationToken>,
    /// Monotonic counter incremented under `sync_state` write lock whenever a removed
    /// box's cache entry and execution token are cleared, used to detect removals
    /// that raced with an unlocked DB lookup.
    removal_epoch: u64,
    /// Bounded history of `(removal_epoch, BoxID)` pairs for recent removals so
    /// unrelated removals do not force DB lookup retries.
    recent_removals: VecDeque<(u64, BoxID)>,
}

const MAX_RECENT_REMOVALS: usize = 256;

/// Headroom `ImageDiskManager` reserves in every image disk it builds, for
/// the `boxlite-guest` binary `GuestRootfsManager` injects into a copy of it
/// afterward. `ImageDiskManager` folds this into its cache key
/// (`disk_path`), so a disk cached under a different value is never reused.
///
/// Fixed, not derived from the real guest binary's current size: this
/// manager has no GC (unlike `GuestRootfsManager`'s paired `version_key` +
/// `gc()`), so a value that changed on every guest-binary rebuild would
/// orphan a cache entry per digest on every rebuild — a routine, frequent
/// event for developers. Because this is instead a source-level constant, it
/// only changes on the rare, deliberate occasions *this number itself* gets
/// edited (e.g. if a future guest binary outgrows it), each such change
/// creating at most one new generation of cache entries, not a continuous
/// leak. An unstripped debug build measures ~232 MB (see
/// `guest_binary_fits_in_image_disk_headroom` below); 512 MiB covers that
/// with margin to grow, in both debug and (far smaller) release builds, at
/// the cost of some unused — but sparse, so cheap on disk — space in every
/// cached image disk.
const IMAGE_DISK_GUEST_BINARY_HEADROOM_BYTES: u64 = 512 * 1024 * 1024;

pub(crate) struct CloneDependency {
    pub base_disk_id: crate::BaseDiskID,
    pub source_admission: Arc<crate::lock::OwnedLockGuard>,
    pub backing_intent: crate::db::BackingIntent,
    pub staging_guard: Option<tempfile::TempDir>,
}

impl RuntimeImpl {
    pub(crate) fn app_snapshots(&self) -> &AppSnapshotConfig {
        &self.app_snapshots
    }

    pub(crate) fn app_snapshot_search_registries(&self) -> &[String] {
        &self.app_snapshot_search_registries
    }

    /// Lazily prepare all configured application snapshot templates once on the
    /// first user-facing `create()` / `get_or_create()` call.
    ///
    /// Never invoke from `create_box_impl_inner`, since template preparation
    /// itself creates builder boxes through that internal path.
    async fn ensure_app_snapshots_prepared(self: &Arc<Self>) {
        if !self.app_snapshots.enabled || self.app_snapshots.profiles.is_empty() {
            return;
        }
        self.app_snapshot_prepared
            .get_or_init(|| async {
                Box::pin(super::app_snapshot_prepare::prepare_configured_profiles_fail_open(self))
                    .await;
            })
            .await;
    }

    #[cfg(test)]
    pub(crate) fn app_snapshot_prepared_initialized(&self) -> bool {
        self.app_snapshot_prepared.initialized()
    }

    fn cleanup_handle(
        &self,
        config: &BoxConfig,
        layout: &BoxFilesystemLayout,
        run: BoxRun,
    ) -> BoxliteResult<Option<crate::vmm::VmHandle>> {
        let cached = self
            .sync_state
            .read()
            .unwrap()
            .active_boxes_by_id
            .get(&config.id)
            .and_then(Weak::upgrade);
        // A missing fingerprint is only a legacy record on first attachment.
        if let Some(bx) = cached
            && BoxRun::from_state(&bx.state.read()) == Some(run)
            && let Some(vm) = bx.live_vm()
        {
            vm.verify_for_cleanup(run.pid)?;
            return Ok(Some(vm));
        }
        if let Some(process) = self.watchers.verified_shim(&config.id, run) {
            let identity = crate::vmm::VmIdentity {
                box_id: config.id.clone(),
                layout: layout.clone(),
                engine: config.engine_kind,
                process,
            };
            let vm = crate::vmm::VmHandle::from_pid(identity);
            vm.verify_for_cleanup(run.pid)?;
            return Ok(Some(vm));
        }
        reconnect_for_cleanup(config, layout, run.pid)
    }

    // ========================================================================
    // CONSTRUCTION
    // ========================================================================

    /// Create a new RuntimeInnerImpl with the provided options.
    ///
    /// Performs all initialization: filesystem setup, locks, managers, and box recovery.
    pub fn new(options: BoxliteOptions) -> BoxliteResult<SharedRuntimeImpl> {
        Self::new_with_experimental_features(options, ExperimentalFeatures::default())
    }

    pub(crate) fn new_with_experimental_features(
        options: BoxliteOptions,
        experimental_features: ExperimentalFeatures,
    ) -> BoxliteResult<SharedRuntimeImpl> {
        let _sys = crate::system_check::SystemCheck::run()?;
        Self::initialize(options, experimental_features)
    }

    /// Build a runtime without host validation, so unit tests also run on hosts
    /// without usable virtualization, such as CI runners. Tests using this must
    /// not exercise VM or hypervisor operations. App snapshots are disabled by
    /// default so unrelated tests never inherit host `BOXLITE_APP_SNAPSHOTS`.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn new_for_test(options: BoxliteOptions) -> BoxliteResult<SharedRuntimeImpl> {
        Self::initialize_inner(options, ExperimentalFeatures::default(), None, true)
    }

    /// Build a test runtime with an injected `AppSnapshotConfig`, avoiding
    /// global environment mutation across parallel unit tests.
    #[cfg(test)]
    pub(crate) fn new_for_test_with_app_snapshots(
        options: BoxliteOptions,
        app_snapshots: Option<AppSnapshotConfig>,
    ) -> BoxliteResult<SharedRuntimeImpl> {
        Self::initialize_with_app_snapshots_for_test(
            options,
            ExperimentalFeatures::default(),
            app_snapshots,
        )
    }

    /// Like [`Self::new_for_test`], with explicit experimental opt-ins.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn new_for_test_with_features(
        options: BoxliteOptions,
        experimental_features: ExperimentalFeatures,
    ) -> BoxliteResult<SharedRuntimeImpl> {
        Self::initialize_inner(options, experimental_features, None, true)
    }

    pub(super) fn initialize(
        options: BoxliteOptions,
        experimental_features: ExperimentalFeatures,
    ) -> BoxliteResult<SharedRuntimeImpl> {
        Self::initialize_inner(options, experimental_features, None, false)
    }

    #[cfg(test)]
    pub(super) fn initialize_with_app_snapshots_for_test(
        options: BoxliteOptions,
        experimental_features: ExperimentalFeatures,
        app_snapshots: Option<AppSnapshotConfig>,
    ) -> BoxliteResult<SharedRuntimeImpl> {
        Self::initialize_inner(options, experimental_features, app_snapshots, true)
    }

    #[cfg(test)]
    pub(crate) fn initialize_with_app_snapshots_fail_open_for_test(
        options: BoxliteOptions,
        app_snapshots: AppSnapshotConfig,
    ) -> BoxliteResult<SharedRuntimeImpl> {
        Self::initialize_inner(
            options,
            ExperimentalFeatures::default(),
            Some(app_snapshots),
            false,
        )
    }

    fn initialize_inner(
        options: BoxliteOptions,
        experimental_features: ExperimentalFeatures,
        app_snapshots_override: Option<AppSnapshotConfig>,
        strict_app_snapshot_errors: bool,
    ) -> BoxliteResult<SharedRuntimeImpl> {
        // Validate Early: Check preconditions before expensive work
        if !options.home_dir.is_absolute() {
            return Err(BoxliteError::Internal(format!(
                "home_dir must be absolute path, got: {}",
                options.home_dir.display()
            )));
        }
        // Before the home exists, so a bad proxy or snapshot config leaves nothing behind.
        if let Some(proxy) = &options.image_registry_proxy {
            crate::images::image_registry_proxy::validate(proxy)?;
        }
        let mut app_snapshots = match app_snapshots_override {
            #[cfg(test)]
            Some(override_cfg) => {
                if strict_app_snapshot_errors {
                    AppSnapshotConfig::resolve(Some(override_cfg))?
                } else {
                    override_cfg
                }
            }
            #[cfg(not(test))]
            Some(_) => AppSnapshotConfig::from_env(),
            None => {
                if strict_app_snapshot_errors {
                    AppSnapshotConfig::default()
                } else {
                    AppSnapshotConfig::from_env()
                }
            }
        };
        let mut app_snapshot_search_registries: Vec<String> = Vec::new();
        for registry in options.image_registries.iter().filter(|r| r.search) {
            if !app_snapshot_search_registries.contains(&registry.host) {
                app_snapshot_search_registries.push(registry.host.clone());
            }
        }
        if app_snapshots.enabled
            && let Err(err) =
                app_snapshots.validate_unique_profiles(&app_snapshot_search_registries)
        {
            if strict_app_snapshot_errors {
                return Err(err);
            }
            tracing::warn!(
                env = crate::runtime::app_snapshot::BOXLITE_APP_SNAPSHOTS,
                error = %err,
                "Invalid BOXLITE_APP_SNAPSHOTS profile uniqueness; disabling app snapshots (fail-open)"
            );
            app_snapshots = AppSnapshotConfig::default();
        }

        // Configure bind mount support based on platform
        #[cfg(target_os = "linux")]
        let fs_config = FsLayoutConfig::with_bind_mount();
        #[cfg(not(target_os = "linux"))]
        let fs_config = FsLayoutConfig::without_bind_mount();

        let layout = FilesystemLayout::new(options.home_dir.clone(), fs_config);
        if let Err(err) = app_snapshots.validate_against_layout(&layout) {
            if strict_app_snapshot_errors {
                return Err(err);
            }
            tracing::warn!(
                env = crate::runtime::app_snapshot::BOXLITE_APP_SNAPSHOTS,
                error = %err,
                "Invalid BOXLITE_APP_SNAPSHOTS directory layout; disabling app snapshots (fail-open)"
            );
            app_snapshots = AppSnapshotConfig::default();
        }

        layout.prepare().map_err(|e| {
            BoxliteError::Storage(format!(
                "Failed to initialize filesystem at {}: {}",
                layout.home_dir().display(),
                e
            ))
        })?;

        let runtime_lock = RuntimeLock::acquire(layout.home_dir()).map_err(|e| {
            BoxliteError::Internal(format!(
                "Failed to acquire runtime lock at {}: {}",
                layout.home_dir().display(),
                e
            ))
        })?;

        crate::jailer::shim_cache::cleanup_stale(&layout.shims_dir(), None);

        // Clean temp dir contents to avoid stale files from previous runs
        if let Ok(entries) = std::fs::read_dir(layout.temp_dir()) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    let _ = std::fs::remove_dir_all(&path);
                } else {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }

        // Sweep socket binding symlinks whose boxes are gone (crash leftovers
        // that per-box removal never saw).
        crate::net::socket_path::BoxSockets::sweep_stale();

        let db_path = layout.db_path();
        let db = Database::open(&db_path).map_err(|e| {
            BoxliteError::Storage(format!(
                "Failed to initialize database at {}: {}",
                db_path.display(),
                e
            ))
        })?;

        let image_manager = ImageManager::new(
            layout.images_dir(),
            db.clone(),
            options.image_registries,
            options.image_registry_proxy,
        )
        .map_err(|e| {
            BoxliteError::Storage(format!(
                "Failed to initialize image manager at {}: {}",
                layout.images_dir().display(),
                e
            ))
        })?;

        let base_disk_store = crate::db::BaseDiskStore::new(db.clone());
        let base_disk_mgr =
            crate::disk::BaseDiskManager::new(layout.bases_dir(), base_disk_store.clone());
        let snapshot_store = crate::db::SnapshotStore::new(db.clone());
        let snapshot_mgr = crate::litebox::snapshot_mgr::SnapshotManager::new(snapshot_store);
        let box_store = BoxStore::new(db);
        let box_manager = BoxManager::new(box_store);
        let local_volume_store =
            crate::volumes::LocalVolumeStore::new(layout.volumes_dir(), box_manager.clone())
                .map_err(|error| {
                    BoxliteError::Storage(format!(
                        "Failed to initialize local volume store: {error}"
                    ))
                })?;
        // Reconcile staging/trash left by a crashed volume operation before
        // any box can start and refer to a volume.
        local_volume_store.recover().map_err(|error| {
            BoxliteError::Storage(format!("Failed to recover local volume store: {error}"))
        })?;

        // Lock files are only flock carriers, rebuilt from the database at
        // startup, so they need no disk: where /dev/shm is a usable tmpfs both
        // namespaces live in memory (TmpFileLockManager, which also creates
        // each file outside the allocation lock so a slow creation queues no
        // concurrent create); elsewhere they stay under the home as
        // FileLockManagers.
        let lock_manager: Arc<dyn LockManager> = layout.lock_manager()?;
        let disk_lock_manager: Arc<dyn LockManager> = layout.disk_lock_manager()?;

        tracing::debug!(
            lock_dir = %layout.locks_dir().display(),
            "Initialized lock manager"
        );

        // See IMAGE_DISK_GUEST_BINARY_HEADROOM_BYTES for why this is a fixed
        // budget rather than derived from the guest binary actually on disk.
        let image_disk_mgr = ImageDiskManager::new(
            layout.image_layout().disk_images_dir(),
            layout.temp_dir(),
            IMAGE_DISK_GUEST_BINARY_HEADROOM_BYTES,
        );
        let guest_rootfs_mgr = GuestRootfsManager::new(base_disk_mgr.clone(), layout.temp_dir());

        let inner = Arc::new(Self {
            sync_state: RwLock::new(SynchronizedState {
                active_boxes_by_id: HashMap::new(),
                active_boxes_by_name: HashMap::new(),
                box_exec_tokens: HashMap::new(),
                removal_epoch: 0,
                recent_removals: VecDeque::new(),
            }),
            watchers: Default::default(),
            box_manager,
            local_volume_store,
            image_manager,
            layout,
            image_disk_mgr,
            guest_rootfs_mgr,
            guest_rootfs: Arc::new(OnceCell::new()),
            runtime_metrics: RuntimeMetricsStorage::new(),
            experimental_features,
            app_snapshots,
            app_snapshot_search_registries,
            app_snapshot_prepared: OnceCell::new(),
            base_disk_mgr,
            snapshot_mgr,
            lock_manager,
            disk_lock_manager,
            sync_cleanup_pending: AtomicBool::new(false),
            pending_box_storage_cleanup: std::sync::Mutex::new(HashMap::new()),
            box_storage_cleanup_lock: std::sync::Mutex::new(()),
            pending_cleanup_retry_active: AtomicBool::new(false),
            pending_cleanup_retry_workers: std::sync::Mutex::new(Vec::new()),
            network_factory: crate::net::default_factory(),
            _runtime_lock: Arc::new(runtime_lock),
            shutdown_token: CancellationToken::new(),
            pending_rollbacks: Arc::new(RollbackTracker::new()),
            pending_provisions: Arc::new(RollbackTracker::new()),
            #[cfg(test)]
            provision_move_test_gate: std::sync::Mutex::new(None),
        });

        tracing::debug!("initialized runtime");

        // Recover boxes from database
        for (bx, shim) in inner.recover_boxes()? {
            inner
                .watchers
                .arm(&bx, &bx.state.read(), None, Some(shim))?;
        }

        ROLLBACK_REGISTRY.register(&inner.pending_rollbacks);

        Ok(inner)
    }

    // ========================================================================
    // PUBLIC API - BOX OPERATIONS
    // ========================================================================

    /// Create a box handle.
    ///
    /// Allocates lock, persists to database with Configured status, and returns
    /// a LiteBox handle. The VM is not started until start() or exec() is called.
    ///
    /// This method is async for API consistency with other runtime methods.
    pub async fn create(
        self: &Arc<Self>,
        options: BoxOptions,
        name: Option<String>,
    ) -> BoxliteResult<LiteBox> {
        self.ensure_app_snapshots_prepared().await;
        let (litebox, _created) = self
            .create_inner(options, name, false, None, |_| std::future::ready(()))
            .await?;
        Ok(litebox)
    }

    #[cfg(test)]
    pub(crate) async fn create_with_post_persist_hook<F, Fut>(
        self: &Arc<Self>,
        options: BoxOptions,
        name: Option<String>,
        post_persist: F,
    ) -> BoxliteResult<LiteBox>
    where
        F: FnMut(&BoxID) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let (litebox, _created) = self
            .create_inner(options, name, false, None, post_persist)
            .await?;
        Ok(litebox)
    }

    /// Get an existing box by name, or create a new one if it doesn't exist.
    ///
    /// Returns `(LiteBox, true)` if a new box was created, or `(LiteBox, false)`
    /// if an existing box with the given name was found. When an existing box is
    /// returned, general options are ignored, but its capability policy must
    /// match exactly and it must already provide any required nested
    /// virtualization, so reuse cannot silently weaken privileges or drop a
    /// requested capability.
    pub async fn get_or_create(
        self: &Arc<Self>,
        options: BoxOptions,
        name: Option<String>,
    ) -> BoxliteResult<(LiteBox, bool)> {
        self.ensure_app_snapshots_prepared().await;
        self.create_inner(options, name, true, None, |_| std::future::ready(()))
            .await
    }

    /// Import a box from a `.boxlite` archive.
    ///
    /// Creates a new box with a new ID from archived disk images and
    /// configuration. The imported box starts in `Stopped` state.
    pub async fn import_box(
        self: &Arc<Self>,
        archive: BoxArchive,
        name: Option<String>,
    ) -> BoxliteResult<LiteBox> {
        if self.shutdown_token.is_cancelled() {
            return Err(BoxliteError::Stopped(
                "Cannot import box: runtime has been shut down".into(),
            ));
        }
        super::import::import_box(self, archive, name).await
    }

    /// Create an unnamed local box and return its internal `BoxImpl` handle.
    #[cfg_attr(
        not(any(
            test,
            all(feature = "native", target_os = "linux", target_arch = "x86_64")
        )),
        allow(dead_code)
    )]
    pub(crate) async fn create_box_impl(
        self: &Arc<Self>,
        options: BoxOptions,
    ) -> BoxliteResult<SharedBoxImpl> {
        let (box_impl, _created) = self
            .create_box_impl_inner(options, None, false, None, |_| std::future::ready(()))
            .await?;
        Ok(box_impl)
    }

    /// Inner create logic shared by `create()` and `get_or_create()`.
    ///
    /// When `reuse_existing` is false, returns an error if a box with the same
    /// name already exists (standard create behavior). When true, returns the
    /// existing box with `created=false`.
    async fn create_inner<F, Fut>(
        self: &Arc<Self>,
        options: BoxOptions,
        name: Option<String>,
        reuse_existing: bool,
        restore_key: Option<String>,
        post_persist: F,
    ) -> BoxliteResult<(LiteBox, bool)>
    where
        F: FnMut(&BoxID) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let (box_impl, created) = self
            .create_box_impl_inner(options, name, reuse_existing, restore_key, post_persist)
            .await?;
        Ok((litebox_from_impl(box_impl)?, created))
    }

    async fn create_box_impl_inner<F, Fut>(
        self: &Arc<Self>,
        options: BoxOptions,
        name: Option<String>,
        reuse_existing: bool,
        restore_key: Option<String>,
        mut post_persist: F,
    ) -> BoxliteResult<(SharedBoxImpl, bool)>
    where
        F: FnMut(&BoxID) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        // Check if runtime has been shut down
        if self.shutdown_token.is_cancelled() {
            return Err(BoxliteError::Stopped(
                "Cannot create box: runtime has been shut down".into(),
            ));
        }
        if matches!(
            options.rootfs,
            crate::runtime::options::RootfsSpec::Checkpoint(_)
        ) {
            return Err(BoxliteError::Unsupported(
                crate::runtime::checkpoints::UNSUPPORTED_ON_LOCAL.into(),
            ));
        }

        loop {
            if let Some(name) = &name {
                let observed_epoch = self.sync_state.read().unwrap().removal_epoch;
                if let Some((config, state)) = self.box_manager.box_by_name(name)? {
                    if reuse_existing {
                        let Some(adopted) = self.adopt_existing_box_impl_if_epoch(
                            &options,
                            config,
                            state,
                            observed_epoch,
                        )?
                        else {
                            continue;
                        };
                        return Ok(adopted);
                    }
                    return Err(BoxliteError::InvalidArgument(format!(
                        "box with name '{}' already exists",
                        name
                    )));
                }
            }

            // Only a new box is held to the vCPU ceiling: reuse above ignores
            // general options, so a box persisted with more vCPUs stays reachable.
            options.validate_cpus()?;
            options.validate_secrets()?;

            // Initialize box variables with defaults
            let (mut config, mut state) = self.init_box_variables(&options, name.clone());

            let mut persist_epoch = self.sync_state.read().unwrap().removal_epoch;

            // Persist Configured state only after both lock namespaces are allocated.
            // Persisting a new box also registers its selected volume holders.
            // Clone/import re-registers volume holders before the new box persists.
            if let Err(e) = self
                .persist_box_with_locks(
                    &mut config,
                    &mut state,
                    crate::volumes::VolumeReferenceMode::Selector,
                    None,
                    restore_key.clone(),
                    None,
                    None,
                )
                .await
            {
                // A concurrent creator may have claimed this name since the initial lookup.
                if reuse_existing && let Some(name) = &name {
                    let observed_epoch = self.sync_state.read().unwrap().removal_epoch;
                    if let Some((config, state)) = self.box_manager.box_by_name(name)? {
                        let Some(adopted) = self.adopt_existing_box_impl_if_epoch(
                            &options,
                            config,
                            state,
                            observed_epoch,
                        )?
                        else {
                            continue;
                        };
                        return Ok(adopted);
                    }
                }

                return Err(e);
            }

            tracing::debug!(
                box_id = %config.id,
                lock_id = ?state.lock_id,
                "Created box with Configured status"
            );

            post_persist(&config.id).await;

            // Create LiteBox handle with shared BoxImpl
            // This also checks in-memory cache for duplicate names, while guarding
            // against a concurrent removal between persist and cache insertion.
            let box_id = config.id.clone();
            let (box_impl, inserted) = loop {
                match self.try_get_or_create_box_impl_if_epoch(config, state, persist_epoch) {
                    Some(pair) => break pair,
                    None => {
                        persist_epoch = self.sync_state.read().unwrap().removal_epoch;
                        let Some((fresh_config, fresh_state)) =
                            self.box_manager.box_by_id(&box_id)?
                        else {
                            return Err(BoxliteError::NotFound(box_id.to_string()));
                        };
                        config = fresh_config;
                        state = fresh_state;
                    }
                }
            };
            if !inserted && box_impl.id() != &box_id {
                return Err(BoxliteError::InvalidArgument(
                    "box with this name already exists".into(),
                ));
            }

            // Increment boxes_created counter (lock-free!)
            self.runtime_metrics
                .boxes_created
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

            return Ok((box_impl, true));
        }
    }

    /// Adopt a box found either by the initial lookup or duplicate-create recovery
    /// when no removal completed since the DB lookup.
    fn adopt_existing_box_impl_if_epoch(
        self: &Arc<Self>,
        requested: &BoxOptions,
        config: BoxConfig,
        state: BoxState,
        expected_epoch: u64,
    ) -> BoxliteResult<Option<(SharedBoxImpl, bool)>> {
        Self::check_options_compatibility(requested, &config)?;
        let policy = requested.outbound_config();
        if policy.requires_reuse_check()
            && !BoxInfo::new(&config, &state)
                .network
                .is_some_and(|network| policy.matches_saved_policy(&network.outbound))
        {
            return Err(BoxliteError::Unsupported(format!(
                "cannot verify outbound policy for existing box {:?}",
                config.name.as_deref().unwrap_or_else(|| config.id.as_str())
            )));
        }
        let Some((box_impl, _)) =
            self.try_get_or_create_box_impl_if_epoch(config, state, expected_epoch)
        else {
            return Ok(None);
        };
        Ok(Some((box_impl, false)))
    }

    /// Reject reuse when the request disagrees with the box's stored options.
    ///
    /// Outbound reuse also depends on the current policy in BoxState.
    fn check_options_compatibility(
        requested: &BoxOptions,
        actual: &BoxConfig,
    ) -> BoxliteResult<()> {
        let box_name = actual.name.as_deref().unwrap_or_else(|| actual.id.as_str());

        // One-way: a nested-capable box satisfies any request, but a plain box
        // cannot satisfy one that needs /dev/kvm. Reusing it would look like a
        // success and defer the failure into the guest.
        if requested.advanced.nested_virtualization
            && !actual.options.advanced.nested_virtualization
        {
            return Err(BoxliteError::Unsupported(format!(
                "box '{box_name}' was created without nested virtualization and cannot satisfy a required nested virtualization request; use a different name or recreate the box"
            )));
        }
        // The engine is fixed at creation: a box on one VMM cannot serve a
        // request for another, so compare against the persisted kind. An
        // unset engine is the default one, as at creation.
        let engine = requested.advanced.vmm.unwrap_or_default();
        if engine != actual.engine_kind {
            return Err(BoxliteError::Unsupported(format!(
                "box '{box_name}' runs on the {:?} engine and cannot satisfy a request for the {engine:?} engine; use a different name or recreate the box",
                actual.engine_kind
            )));
        }
        if requested.advanced.privileged && !actual.options.advanced.privileged {
            return Err(BoxliteError::Unsupported(format!(
                "box '{box_name}' was created without privileged support and cannot satisfy a required privileged request; use a different name or recreate the box"
            )));
        }
        // The mirror case: privileged governs mount hardening (readonly
        // paths, /sys write access) as well as capabilities, so a privileged
        // box can look capability-compatible with a non-privileged request
        // (e.g. one that explicitly asks for `capabilities.add = ["ALL"]`)
        // while still granting more than that request asked for. Reject
        // instead of silently upgrading it.
        if !requested.advanced.privileged && actual.options.advanced.privileged {
            return Err(BoxliteError::Unsupported(format!(
                "box '{box_name}' was created with privileged mode and would grant more than the requested non-privileged security policy; use a different name or recreate the box"
            )));
        }

        // Compare effective capabilities, not the raw field: a privileged
        // box persisted by an earlier version of this option has `add=["ALL"]`
        // mutated into its stored capabilities, while a new privileged
        // request idiomatically leaves capabilities empty — both resolve to
        // the same thing.
        requested
            .advanced
            .effective_capabilities()
            .check_compatibility(&actual.options.advanced.effective_capabilities(), box_name)?;

        Ok(())
    }

    /// Get a handle to an existing box by ID or name.
    ///
    /// Returns a LiteBox handle that can be used to operate on the box.
    /// Checks in-memory cache first (for boxes not yet persisted), then DB.
    ///
    /// If another handle to the same box exists, they share the same BoxImpl
    /// (and thus the same LiveState if initialized).
    pub async fn get(self: &Arc<Self>, id_or_name: &str) -> BoxliteResult<Option<LiteBox>> {
        self.get_inner(id_or_name, || async {}).await
    }

    #[cfg(test)]
    pub(crate) async fn get_with_post_lookup_hook<F, Fut>(
        self: &Arc<Self>,
        id_or_name: &str,
        post_lookup: F,
    ) -> BoxliteResult<Option<LiteBox>>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        self.get_inner(id_or_name, post_lookup).await
    }

    async fn get_inner<F, Fut>(
        self: &Arc<Self>,
        id_or_name: &str,
        mut post_lookup: F,
    ) -> BoxliteResult<Option<LiteBox>>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        tracing::trace!(id_or_name = %id_or_name, "RuntimeInnerImpl::get called");

        let parsed_id = BoxID::parse(id_or_name);

        loop {
            // Check in-memory cache first (for boxes created but not yet persisted)
            let (cached_by_name, observed_epoch) = {
                let sync = self.sync_state.read().unwrap();

                // Try as BoxID first
                if let Some(box_id) = &parsed_id
                    && let Some(weak) = sync.active_boxes_by_id.get(box_id)
                    && let Some(strong) = weak.upgrade()
                {
                    tracing::trace!(box_id = %box_id, "Found box in cache by ID");
                    return Ok(Some(litebox_from_impl(strong)?));
                }

                // Try as name. An exact ID outranks a box merely named like it.
                let cached = sync
                    .active_boxes_by_name
                    .get(id_or_name)
                    .and_then(|weak| weak.upgrade());
                if parsed_id.is_none()
                    && let Some(strong) = cached
                {
                    tracing::trace!(name = %id_or_name, "Found box in cache by name");
                    return Ok(Some(litebox_from_impl(strong)?));
                }
                (cached, sync.removal_epoch)
            };

            if let Some(strong) = cached_by_name {
                // Only reached when `parsed_id` is `Some(box_id)`: the ID missed
                // the cache but a live box carries it as a name. A persisted box
                // with that exact ID still wins.
                let box_id = parsed_id.clone().expect("cached-by-name implies parsed ID");
                let this = Arc::clone(self);
                let db_result =
                    tokio::task::spawn_blocking(move || this.box_manager.box_by_id(&box_id))
                        .await
                        .map_err(|e| {
                            BoxliteError::Internal(format!("spawn_blocking failed: {}", e))
                        })??;

                if let Some((config, state)) = db_result {
                    post_lookup().await;
                    let Some((box_impl, _)) =
                        self.try_get_or_create_box_impl_if_epoch(config, state, observed_epoch)
                    else {
                        continue;
                    };
                    return Ok(Some(litebox_from_impl(box_impl)?));
                }
                return Ok(Some(litebox_from_impl(strong)?));
            }

            // Fall back to DB lookup (for persisted boxes) - run on blocking thread pool
            let this = Arc::clone(self);
            let id_or_name_owned = id_or_name.to_string();
            let db_result =
                tokio::task::spawn_blocking(move || this.box_manager.lookup_box(&id_or_name_owned))
                    .await
                    .map_err(|e| {
                        BoxliteError::Internal(format!("spawn_blocking failed: {}", e))
                    })??;

            if let Some((config, state)) = db_result {
                post_lookup().await;

                tracing::trace!(
                    box_id = %config.id,
                    name = ?config.name,
                    "Retrieved box from DB, getting or creating BoxImpl"
                );

                let Some((box_impl, _)) =
                    self.try_get_or_create_box_impl_if_epoch(config, state, observed_epoch)
                else {
                    continue;
                };
                tracing::trace!(id_or_name = %id_or_name, "LiteBox created successfully");
                return Ok(Some(litebox_from_impl(box_impl)?));
            }

            tracing::trace!(id_or_name = %id_or_name, "Box not found");
            return Ok(None);
        }
    }

    /// Remove a box completely by ID or name.
    pub fn remove(self: &Arc<Self>, id_or_name: &str, force: bool) -> BoxliteResult<()> {
        let box_id = self.resolve_id(id_or_name)?;
        self.remove_box(&box_id, force)
    }

    // ========================================================================
    // PUBLIC API - QUERY OPERATIONS
    // ========================================================================

    /// Get information about a specific box by ID or name (without creating a handle).
    ///
    /// Checks in-memory cache first (for boxes not yet persisted), then database.
    pub async fn get_info(self: &Arc<Self>, id_or_name: &str) -> BoxliteResult<Option<BoxInfo>> {
        // Check in-memory cache first (for boxes created but not yet persisted)
        let parsed_id = BoxID::parse(id_or_name);
        let mut cached_by_name_only = false;
        let cached_box = {
            let sync = self.sync_state.read().unwrap();

            // Try as BoxID first
            let by_id = parsed_id
                .as_ref()
                .and_then(|box_id| sync.active_boxes_by_id.get(box_id))
                .and_then(|weak| weak.upgrade());
            match by_id {
                Some(strong) => Some(strong),
                None => {
                    // An exact ID outranks a box merely named like it.
                    let cached = sync
                        .active_boxes_by_name
                        .get(id_or_name)
                        .and_then(|weak| weak.upgrade());
                    cached_by_name_only = cached.is_some();
                    cached
                }
            }
        };

        if cached_by_name_only && let Some(box_id) = &parsed_id {
            let this = Arc::clone(self);
            let box_id = box_id.clone();
            let db_result =
                tokio::task::spawn_blocking(move || this.box_manager.box_by_id(&box_id))
                    .await
                    .map_err(|e| {
                        BoxliteError::Internal(format!("spawn_blocking failed: {}", e))
                    })??;
            if let Some((config, state)) = db_result {
                return Ok(Some(BoxInfo::new(&config, &state)));
            }
        }

        if let Some(box_impl) = cached_box {
            box_impl.refresh_network_policy()?;
            return Ok(Some(box_impl.info()));
        }

        // Fall back to DB lookup - run on blocking thread pool
        let this = Arc::clone(self);
        let id_or_name_owned = id_or_name.to_string();
        let db_result =
            tokio::task::spawn_blocking(move || this.box_manager.lookup_box(&id_or_name_owned))
                .await
                .map_err(|e| BoxliteError::Internal(format!("spawn_blocking failed: {}", e)))??;

        Ok(db_result.map(|(config, state)| BoxInfo::new(&config, &state)))
    }

    /// List all boxes, sorted by creation time (newest first).
    ///
    /// Includes both persisted boxes (from database) and in-memory boxes
    /// (created but not yet persisted).
    pub async fn list_info(self: &Arc<Self>) -> BoxliteResult<Vec<BoxInfo>> {
        use std::collections::HashSet;

        // Get boxes from database - run on blocking thread pool
        let this = Arc::clone(self);
        let db_boxes = tokio::task::spawn_blocking(move || this.box_manager.all_boxes(true))
            .await
            .map_err(|e| BoxliteError::Internal(format!("spawn_blocking failed: {}", e)))??;

        let mut seen_ids = HashSet::with_capacity(db_boxes.len());
        let mut infos = Vec::with_capacity(db_boxes.len());
        for (config, state) in db_boxes {
            seen_ids.insert(config.id.clone());
            // Database rows are the cross-process freshness authority. Build
            // their metadata directly instead of manufacturing live handles.
            infos.push(BoxInfo::new(&config, &state));
        }

        // Add in-memory boxes not yet persisted. `info()` reads the box's
        // shim.pid, so collect the handles first rather than doing that file
        // I/O while holding the cache lock.
        let in_memory_only: Vec<_> = {
            let sync = self.sync_state.read().unwrap();
            sync.active_boxes_by_id
                .iter()
                .filter(|(box_id, _)| !seen_ids.contains(*box_id))
                .filter_map(|(_, weak)| weak.upgrade())
                .collect()
        };
        infos.extend(in_memory_only.iter().map(|box_impl| box_impl.info()));

        // Sort by creation time (newest first)
        infos.sort_by_key(|b| std::cmp::Reverse(b.created_at));
        Ok(infos)
    }

    /// Check if a box with the given ID or name exists.
    ///
    /// Checks in-memory cache first (for boxes not yet persisted), then database.
    pub async fn exists(self: &Arc<Self>, id_or_name: &str) -> BoxliteResult<bool> {
        // Check in-memory cache first
        {
            let sync = self.sync_state.read().unwrap();

            // Try as BoxID first
            if let Some(box_id) = BoxID::parse(id_or_name)
                && let Some(weak) = sync.active_boxes_by_id.get(&box_id)
                && weak.upgrade().is_some()
            {
                return Ok(true);
            }

            // Try as name
            if let Some(weak) = sync.active_boxes_by_name.get(id_or_name)
                && weak.upgrade().is_some()
            {
                return Ok(true);
            }
        }

        // Fall back to DB lookup - run on blocking thread pool
        let this = Arc::clone(self);
        let id_or_name_owned = id_or_name.to_string();
        let db_result =
            tokio::task::spawn_blocking(move || this.box_manager.lookup_box_id(&id_or_name_owned))
                .await
                .map_err(|e| BoxliteError::Internal(format!("spawn_blocking failed: {}", e)))??;

        Ok(db_result.is_some())
    }

    // ========================================================================
    // PUBLIC API - METRICS
    // ========================================================================

    /// Get runtime-wide metrics.
    pub async fn metrics(&self) -> RuntimeMetrics {
        RuntimeMetrics::new(self.runtime_metrics.clone())
    }

    pub(crate) fn begin_rollback(&self) -> PendingRollbackGuard {
        ROLLBACK_ATEXIT_ONCE.call_once(|| {
            let rc = unsafe { libc::atexit(wait_pending_rollbacks_on_exit) };
            if rc != 0 {
                tracing::warn!(
                    rc,
                    "Failed to register process-exit pending-rollback waiter"
                );
            }
        });
        GLOBAL_PENDING_ROLLBACKS.increment();
        self.pending_rollbacks.increment();
        PendingRollbackGuard(Arc::clone(&self.pending_rollbacks))
    }

    pub(crate) async fn wait_pending_rollbacks_async(
        &self,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<(), ()> {
        self.pending_rollbacks.wait_async(deadline).await
    }

    fn wait_pending_rollbacks_sync(&self, timeout: std::time::Duration) -> bool {
        self.pending_rollbacks.wait_sync(timeout)
    }

    async fn wait_pending_provisions_async(
        &self,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<(), ()> {
        self.pending_provisions.wait_async(deadline).await
    }

    fn wait_pending_provisions_sync(&self, timeout: std::time::Duration) -> bool {
        self.pending_provisions.wait_sync(timeout)
    }

    async fn wait_pending_cleanup_retry_async(
        &self,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<(), ()> {
        loop {
            let has_running_worker = {
                let mut workers = self
                    .pending_cleanup_retry_workers
                    .lock()
                    .expect("pending cleanup retry worker lock poisoned");
                workers.retain(|worker| !worker.is_finished());
                !workers.is_empty()
            };
            if !has_running_worker {
                return Ok(());
            }

            let pause = tokio::time::sleep(std::time::Duration::from_millis(10));
            if let Some(deadline) = deadline {
                tokio::time::timeout_at(deadline, pause)
                    .await
                    .map_err(|_| ())?;
            } else {
                pause.await;
            }
        }
    }

    fn wait_pending_cleanup_retry_sync(&self, timeout: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let has_running_worker = {
                let mut workers = self
                    .pending_cleanup_retry_workers
                    .lock()
                    .expect("pending cleanup retry worker lock poisoned");
                workers.retain(|worker| !worker.is_finished());
                !workers.is_empty()
            };
            if !has_running_worker {
                return true;
            }

            let now = std::time::Instant::now();
            if now >= deadline {
                return false;
            }
            std::thread::sleep(
                std::time::Duration::from_millis(10).min(deadline.saturating_duration_since(now)),
            );
        }
    }

    fn wait_pending_shutdown_work_sync(&self, timeout: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        let rollbacks_done = self.wait_pending_rollbacks_sync(
            deadline.saturating_duration_since(std::time::Instant::now()),
        );
        if !rollbacks_done {
            tracing::warn!("Pending rollbacks timed out during sync shutdown");
        }
        let cleanup_done = self.wait_pending_cleanup_retry_sync(
            deadline.saturating_duration_since(std::time::Instant::now()),
        );
        if !cleanup_done {
            tracing::warn!("Pending box storage cleanup timed out during sync shutdown");
        }
        let provisions_done = self.wait_pending_provisions_sync(
            deadline.saturating_duration_since(std::time::Instant::now()),
        );
        if !provisions_done {
            tracing::warn!("Pending box provisioning timed out during sync shutdown");
        }
        if !rollbacks_done || !cleanup_done || !provisions_done {
            self.sync_cleanup_pending.store(true, Ordering::Release);
        }
        rollbacks_done && cleanup_done && provisions_done
    }

    #[cfg(test)]
    pub(crate) fn pending_rollbacks_weak(&self) -> Weak<RollbackTracker> {
        Arc::downgrade(&self.pending_rollbacks)
    }

    // ========================================================================
    // PUBLIC API - SHUTDOWN
    // ========================================================================

    /// Gracefully shutdown all non-detached boxes in this runtime.
    ///
    /// This method:
    /// 1. Marks the runtime as shut down (no new operations allowed)
    /// 2. Cancels the shutdown token (signals in-flight operations)
    /// 3. Stops all active non-detached boxes with the given timeout
    ///
    /// Detached boxes (`detach=true`) are skipped — they are designed to
    /// survive parent process exit and runtime shutdown.
    ///
    /// # Arguments
    /// * `timeout` - Seconds before force-kill. None=10s, Some(-1)=infinite
    ///
    /// # Returns
    /// Ok(()) if all boxes stopped successfully, Err if any box failed to stop.
    pub async fn shutdown(self: &Arc<Self>, timeout: Option<i32>) -> BoxliteResult<()> {
        use std::collections::HashSet;

        let timeout_duration = timeout_to_duration(timeout);
        let mut deadline = timeout_duration.map(|d| tokio::time::Instant::now() + d);

        // Even if already cancelled, wait for any in-flight rollbacks within the deadline.
        if self.shutdown_token.is_cancelled() {
            let rollbacks_pending = self.wait_pending_rollbacks_async(deadline).await.is_err();
            let cleanup_pending = self
                .wait_pending_cleanup_retry_async(deadline)
                .await
                .is_err();
            let provisions_pending = self.wait_pending_provisions_async(deadline).await.is_err();
            return if rollbacks_pending || cleanup_pending || provisions_pending {
                self.sync_cleanup_pending.store(true, Ordering::Release);
                let mut pending = Vec::new();
                if rollbacks_pending {
                    pending.push("pending rollbacks");
                }
                if cleanup_pending {
                    pending.push("pending box storage cleanup");
                }
                if provisions_pending {
                    pending.push("pending box provisioning");
                }
                Err(BoxliteError::Internal(format!(
                    "Shutdown completed with errors: {}: timeout",
                    pending.join(", ")
                )))
            } else {
                Ok(())
            };
        }

        tracing::info!("Initiating runtime shutdown");

        // Cancel the shutdown token - marks shutdown and signals all in-flight operations
        self.shutdown_token.cancel();
        self.watchers.reap_pending_exits();
        // Drop must retry if any await below is cancelled or incomplete.
        self.sync_cleanup_pending.store(true, Ordering::Release);

        // Let any provision that passed its shutdown check finish (including
        // its blocking DB write) before sweeping persisted boxes. Otherwise a
        // late provision can publish after this shutdown snapshot was taken.
        let provisioning_timed_out = self.wait_pending_provisions_async(deadline).await.is_err();
        if provisioning_timed_out {
            self.sync_cleanup_pending.store(true, Ordering::Release);
            // The provisioning wait may consume the whole shutdown budget.
            // Give existing boxes a fresh budget to stop before returning the
            // provisioning timeout to the caller.
            deadline = timeout_duration.map(|duration| tokio::time::Instant::now() + duration);
        }

        // Collect all active non-detached boxes
        let mut active_boxes: Vec<SharedBoxImpl> = {
            let sync = self.sync_state.read().unwrap();
            sync.active_boxes_by_id
                .values()
                .filter_map(|weak| weak.upgrade())
                .filter(|box_impl| !box_impl.config.options.detach)
                .collect()
        };
        let mut seen_ids: HashSet<BoxID> = active_boxes.iter().map(|bx| bx.id().clone()).collect();

        // Also sweep non-detached Paused boxes persisted in the DB even when
        // no strong LiteBox handle remains in memory.
        let mut errors = Vec::new();
        let mut db_paused_sweep_failed = false;
        let mut has_db_only_running = false;
        // When the DB is unavailable or times out, keep sync_cleanup_pending set
        // instead of failing shutdown() so in-memory active boxes and watchers
        // still drain (matches watcher_shutdown_reaps_child_after_failed_state_read).
        if provisioning_timed_out {
            errors.push("pending box provisioning: timeout".to_string());
        }
        let box_manager = self.box_manager.clone();
        let sweep_task = tokio::task::spawn_blocking(move || box_manager.all_boxes(true));
        let sweep_result = if let Some(dl) = deadline {
            tokio::time::timeout_at(dl, sweep_task).await
        } else {
            Ok(sweep_task.await)
        };
        match sweep_result {
            Ok(Ok(Ok(db_boxes))) => {
                for (config, state) in db_boxes {
                    if config.options.detach {
                        continue;
                    }
                    if state.status == BoxStatus::Paused && seen_ids.insert(config.id.clone()) {
                        let (bx, _) = self.get_or_create_box_impl(config, state);
                        active_boxes.push(bx);
                    } else if state.status == BoxStatus::Running && !seen_ids.contains(&config.id) {
                        has_db_only_running = true;
                    }
                }
            }
            Ok(Ok(Err(error))) => {
                db_paused_sweep_failed = true;
                tracing::warn!(%error, "Failed to query DB for paused boxes during shutdown");
            }
            Ok(Err(error)) => {
                db_paused_sweep_failed = true;
                tracing::warn!(%error, "Failed to join DB paused-box sweep during shutdown");
            }
            Err(_) => {
                db_paused_sweep_failed = true;
                tracing::warn!("DB paused-box sweep timed out during shutdown");
            }
        }

        if active_boxes.is_empty() {
            // Live LiteBox handles may already have dropped (for example when a
            // CLI subcommand returns before the exit barrier runs), leaving
            // non-detached Running records only in the DB. Keep sync_cleanup_pending
            // set so Drop -> shutdown_sync_inner() still sweeps DB records.
            self.sync_cleanup_pending.store(true, Ordering::Release);
            tracing::info!("No active boxes to shutdown");
        } else {
            tracing::info!(count = active_boxes.len(), "Stopping active boxes");

            // Stop all boxes concurrently under the shared deadline
            let stop_futures = active_boxes.iter().map(|box_impl| {
                let box_id = box_impl.id().to_string();
                async move {
                    let result = if let Some(dl) = deadline {
                        tokio::time::timeout_at(dl, box_impl.stop_with_deadline(Some(dl))).await
                    } else {
                        // Infinite timeout
                        Ok(box_impl.stop().await)
                    };
                    (box_id, result)
                }
            });

            // Drop must retry if this await is cancelled or any stop is incomplete.
            self.sync_cleanup_pending.store(true, Ordering::Release);
            let results = futures::future::join_all(stop_futures).await;

            // Check for errors
            for (box_id, result) in results {
                match result {
                    Ok(Ok(())) => {
                        tracing::debug!(box_id = %box_id, "Box stopped gracefully");
                    }
                    Ok(Err(e)) => {
                        tracing::warn!(box_id = %box_id, error = %e, "Box stop failed");
                        errors.push(format!("{}: {}", box_id, e));
                    }
                    Err(_) => {
                        tracing::warn!(box_id = %box_id, "Box stop timed out");
                        errors.push(format!("{}: timeout", box_id));
                    }
                }
            }
        }

        if self.wait_pending_rollbacks_async(deadline).await.is_err() {
            self.sync_cleanup_pending.store(true, Ordering::Release);
            tracing::warn!("Pending rollbacks timed out during shutdown");
            errors.push("pending rollbacks: timeout".to_string());
        }
        if self
            .wait_pending_cleanup_retry_async(deadline)
            .await
            .is_err()
        {
            self.sync_cleanup_pending.store(true, Ordering::Release);
            tracing::warn!("Pending box storage cleanup timed out during shutdown");
            errors.push("pending box storage cleanup: timeout".to_string());
        }
        if self.wait_pending_provisions_async(deadline).await.is_err() {
            self.sync_cleanup_pending.store(true, Ordering::Release);
            tracing::warn!("Pending box provisioning timed out during shutdown");
            if !provisioning_timed_out {
                errors.push("pending box provisioning: timeout".to_string());
            }
        }

        if errors.is_empty() {
            if !db_paused_sweep_failed && !active_boxes.is_empty() && !has_db_only_running {
                self.sync_cleanup_pending.store(false, Ordering::Release);
            }
            tracing::info!("Runtime shutdown complete");
            Ok(())
        } else {
            self.sync_cleanup_pending.store(true, Ordering::Release);
            Err(BoxliteError::Internal(format!(
                "Shutdown completed with errors: {}",
                errors.join(", ")
            )))
        }
    }

    /// Synchronous shutdown for atexit/Drop contexts.
    ///
    /// At atexit/Drop time, all `LiteBox` handles are gone (Weak refs dead),
    /// so async `shutdown()` would find nothing. This method queries the DB
    /// directly and sends SIGTERM to shim processes. The shim's SIGTERM handler
    /// does graceful Guest.Shutdown() RPC (qcow2 flush) before exiting.
    ///
    /// Detached boxes are skipped (same contract as async `shutdown()`).
    pub(crate) fn shutdown_sync(&self) {
        self.shutdown_sync_inner(true);
    }

    pub(crate) fn shutdown_sync_inner(&self, wait_rollbacks: bool) {
        if self.shutdown_token.is_cancelled() && !self.sync_cleanup_pending.load(Ordering::Acquire)
        {
            if wait_rollbacks {
                self.wait_pending_shutdown_work_sync(std::time::Duration::from_secs(5));
            }
            return;
        }
        self.shutdown_token.cancel();
        self.watchers.reap_pending_exits();
        self.sync_cleanup_pending.store(false, Ordering::Release);

        let provision_timeout = if wait_rollbacks {
            std::time::Duration::from_secs(5)
        } else {
            std::time::Duration::ZERO
        };
        let provisioning_timed_out = !self.wait_pending_provisions_sync(provision_timeout);
        if provisioning_timed_out {
            self.sync_cleanup_pending.store(true, Ordering::Release);
            tracing::warn!(
                "Sync shutdown continuing with active boxes while provisioning is in progress"
            );
            // The explicit shutdown path must still stop already-persisted
            // boxes. Drop uses a zero wait and leaves cleanup to the pending
            // provision monitor when it cannot safely wait here.
            if !wait_rollbacks {
                return;
            }
        }

        let boxes = match self.box_manager.all_boxes(true) {
            Ok(b) => b,
            Err(e) => {
                self.sync_cleanup_pending.store(true, Ordering::Release);
                eprintln!("[boxlite] Failed to query boxes during sync shutdown: {e}");
                if wait_rollbacks {
                    self.wait_pending_shutdown_work_sync(std::time::Duration::from_secs(5));
                }
                return;
            }
        };

        for (config, _) in boxes {
            if config.options.detach {
                continue;
            }
            let locker = match self.box_locker(&config.id) {
                Ok(locker) => locker,
                Err(error) => {
                    self.sync_cleanup_pending.store(true, Ordering::Release);
                    tracing::warn!(
                        box_id = %config.id,
                        error = %error,
                        "Sync shutdown deferred: failed to retrieve box lock"
                    );
                    continue;
                }
            };
            let _guard = if let Some(locker) = locker.as_deref() {
                match LockGuard::try_new(locker) {
                    Some(guard) => Some(guard),
                    None => {
                        self.sync_cleanup_pending.store(true, Ordering::Release);
                        tracing::warn!(
                            box_id = %config.id,
                            "Sync shutdown deferred: box is busy"
                        );
                        continue;
                    }
                }
            } else {
                None
            };
            let mut state = match self.box_manager.update_box(&config.id) {
                Ok(state) => state,
                Err(BoxliteError::NotFound(_)) => continue,
                Err(error) => {
                    self.sync_cleanup_pending.store(true, Ordering::Release);
                    tracing::warn!(
                        box_id = %config.id,
                        error = %error,
                        "Sync shutdown deferred: failed to refresh box state"
                    );
                    continue;
                }
            };
            if state.status != BoxStatus::Running && state.status != BoxStatus::Paused {
                continue;
            }
            if state.status == BoxStatus::Paused {
                let box_layout = self
                    .layout
                    .box_layout(config.id.as_str(), false)
                    .expect("box_layout is infallible");
                let pid_path = box_layout.pid_file_path();
                let checkpoint_dir = box_layout.checkpoint_dir();
                let has_checkpoint = checkpoint_dir.try_exists().unwrap_or(true);
                let pid_reader = crate::util::PidFileReader::at(&pid_path);
                let stop_result = match pid_reader.inspect_for_pid(state.pid) {
                    crate::util::PausedShimState::UnverifiedLive => {
                        self.sync_cleanup_pending.store(true, Ordering::Release);
                        tracing::error!(
                            box_id = %config.id,
                            pid = ?state.pid,
                            "Sync shutdown deferred: refusing to signal unverified paused shim PID"
                        );
                        continue;
                    }
                    crate::util::PausedShimState::Live(shim) => {
                        let process = shim.identity();
                        let vm = crate::vmm::VmHandle::from_pid(crate::vmm::VmIdentity {
                            box_id: config.id.clone(),
                            layout: box_layout.clone(),
                            engine: config.engine_kind,
                            process,
                        });
                        vm.stop_with_timeout(std::time::Duration::from_secs(5))
                            .and_then(|()| match pid_reader.inspect_for_pid(state.pid) {
                                crate::util::PausedShimState::Exited => Ok(()),
                                crate::util::PausedShimState::Live(_)
                                | crate::util::PausedShimState::UnverifiedLive => {
                                    Err(BoxliteError::InvalidState(format!(
                                        "Box {} paused shim remained alive after sync shutdown",
                                        config.id
                                    )))
                                }
                            })
                            .and_then(|()| {
                                if config.options.advanced.security.jailer_enabled {
                                    crate::jailer::reap_box_and_verify_empty_sync_if_available(
                                        &config.id,
                                        std::time::Duration::from_secs(5),
                                    )
                                } else {
                                    Ok(())
                                }
                            })
                    }
                    crate::util::PausedShimState::Exited => {
                        if config.options.advanced.security.jailer_enabled {
                            crate::jailer::reap_box_and_verify_empty_sync_if_available(
                                &config.id,
                                std::time::Duration::from_secs(5),
                            )
                        } else {
                            Ok(())
                        }
                    }
                };
                if let Err(error) = stop_result {
                    self.sync_cleanup_pending.store(true, Ordering::Release);
                    tracing::warn!(
                        %error,
                        box_id = %config.id,
                        "Sync shutdown deferred: failed to clean up paused box"
                    );
                    continue;
                }
                state.set_status(BoxStatus::Stopped);
                state.set_pid(None);
                state.started_at = None;
                state.pending_memory_restore = false;
                state.pending_memory_restore_guest_rootfs = None;
                if let Err(error) = self.box_manager.save_box(&config.id, &state) {
                    self.sync_cleanup_pending.store(true, Ordering::Release);
                    tracing::warn!(
                        %error,
                        box_id = %config.id,
                        "Sync shutdown deferred: failed to persist Stopped state for paused box"
                    );
                    continue;
                }
                let _ = std::fs::remove_file(&pid_path);
                if has_checkpoint {
                    clear_aborted_checkpoint(&config.id, &checkpoint_dir);
                }
                continue;
            }
            let Some(run) = BoxRun::from_state(&state) else {
                continue;
            };
            let pid = run.pid;
            if self.watchers.exit_observed(&config.id, run) {
                // The watcher owns this wait status and preserves the released PID marker.
                continue;
            }
            if !crate::util::is_process_alive(pid)
                && self.watchers.verified_shim(&config.id, run).is_none()
            {
                continue;
            }

            let box_layout = self
                .layout
                .box_layout(config.id.as_str(), false)
                .expect("box_layout is infallible");
            let has_checkpoint = box_layout.checkpoint_dir().try_exists().unwrap_or(true);
            let verified_checkpoint_shim = if has_checkpoint || state.pending_memory_restore {
                match crate::util::PidFileReader::at(box_layout.pid_file_path())
                    .inspect_for_pid(state.pid)
                {
                    crate::util::PausedShimState::Live(shim) => Some(shim.identity()),
                    crate::util::PausedShimState::UnverifiedLive => {
                        self.sync_cleanup_pending.store(true, Ordering::Release);
                        tracing::warn!(
                            box_id = %config.id,
                            pid = pid,
                            "Sync shutdown deferred: refusing to signal unverified checkpoint shim PID"
                        );
                        continue;
                    }
                    crate::util::PausedShimState::Exited => {
                        tracing::warn!(
                            box_id = %config.id,
                            pid = pid,
                            "Sync shutdown skipped: checkpoint shim exited or PID was reused"
                        );
                        continue;
                    }
                }
            } else {
                None
            };

            eprintln!(
                "[boxlite] Auto-stopping non-detached box: id={}, pid={pid}",
                config.id
            );

            let stop = self
                .cleanup_handle(&config, &box_layout, run)
                .and_then(|vm| match vm {
                    Some(vm) => vm.stop_with_timeout(std::time::Duration::from_secs(5)),
                    None => {
                        if let Some(process) = verified_checkpoint_shim {
                            let vm = crate::vmm::VmHandle::from_pid(crate::vmm::VmIdentity {
                                box_id: config.id.clone(),
                                layout: box_layout.clone(),
                                engine: config.engine_kind,
                                process,
                            });
                            vm.verify_for_cleanup(pid)?;
                            vm.stop_with_timeout(std::time::Duration::from_secs(5))
                        } else {
                            stop_unverified(pid, &config.id);
                            Ok(())
                        }
                    }
                });
            if let Err(error) = stop {
                self.sync_cleanup_pending.store(true, Ordering::Release);
                tracing::warn!(%error, box_id = %config.id, "Sync shutdown deferred");
                continue;
            }

            // The third way a box dies, and it must report the exit code like the
            // other two. `stop()` records it, and so does the live watcher — but
            // this path is the one a *non-detached* box takes when its runtime
            // goes away, which is every `boxlite create` + `boxlite start`. Left
            // as a bare `mark_stop()`, it marked the box Stopped with no code, and
            // `recover_boxes` could not backfill it afterwards (its branch only
            // fires on a box still marked Running). `inspect .State.ExitCode`
            // answered 0 for a command that exited 23.
            let exit_file = box_layout.container_exit_file(
                state
                    .container_id
                    .as_ref()
                    .map_or(config.container.id.as_str(), ContainerID::as_str),
            );
            record_main_command_exit(&mut state, &exit_file);
            let _ = self.box_manager.save_box(&config.id, &state);

            let _ = std::fs::remove_file(box_layout.pid_file_path());
        }

        if wait_rollbacks {
            self.wait_pending_shutdown_work_sync(std::time::Duration::from_secs(5));
        }
    }

    // ========================================================================
    // INTERNAL - BOX OPERATIONS
    // ========================================================================

    /// Resolve an ID or name to the actual box ID.
    ///
    /// Checks in-memory cache first (for boxes not yet persisted), then database.
    fn resolve_id(&self, id_or_name: &str) -> BoxliteResult<BoxID> {
        let parsed_id = BoxID::parse(id_or_name);
        // Check in-memory cache first
        let cached_by_name = {
            let sync = self.sync_state.read().unwrap();

            // Try as BoxID first
            if let Some(box_id) = &parsed_id
                && let Some(weak) = sync.active_boxes_by_id.get(box_id)
                && weak.upgrade().is_some()
            {
                return Ok(box_id.clone());
            }

            // Try as name. An exact ID outranks a box merely named like it.
            sync.active_boxes_by_name
                .get(id_or_name)
                .and_then(|weak| weak.upgrade())
        };

        if let Some(strong) = cached_by_name {
            if let Some(box_id) = &parsed_id {
                // Outside the lock: the DB lookup must not run under `sync_state`.
                if self.box_manager.has_box(box_id)? {
                    return Ok(box_id.clone());
                }
            }
            return Ok(strong.id().clone());
        }

        // Fall back to DB lookup
        self.box_manager
            .lookup_box_id(id_or_name)?
            .ok_or_else(|| BoxliteError::NotFound(id_or_name.to_string()))
    }

    /// Remove a box from the runtime (internal implementation).
    ///
    /// This is the internal implementation called by both `BoxliteRuntime::remove()`
    /// and `LiteBox::stop()` when its removal policy is enabled.
    ///
    /// Handles both persisted boxes (in database) and in-memory-only boxes
    /// (created but not yet started).
    ///
    /// # Arguments
    /// * `id` - Box ID to remove
    /// * `force` - If true, kill the process first if running
    ///
    /// # Errors
    /// - Box not found
    /// - Box is active and force=false
    pub(crate) fn remove_box(self: &Arc<Self>, id: &BoxID, force: bool) -> BoxliteResult<()> {
        crate::litebox::box_impl::BoxImpl::try_with_operation(self, id, || {
            self.remove_box_locked(id, force)
        })
    }

    #[cfg(test)]
    pub(crate) fn remove_box_with_before_stop_hook<F>(
        self: &Arc<Self>,
        id: &BoxID,
        force: bool,
        before_stop: F,
    ) -> BoxliteResult<()>
    where
        F: FnMut(),
    {
        crate::litebox::box_impl::BoxImpl::try_with_operation(self, id, || {
            self.remove_box_locked_inner(id, force, before_stop)
        })
    }

    #[cfg(test)]
    pub(crate) fn cached_box_impl(&self, id: &BoxID) -> Option<SharedBoxImpl> {
        let sync = self.sync_state.read().unwrap();
        sync.active_boxes_by_id
            .get(id)
            .and_then(|weak| weak.upgrade())
    }

    #[cfg(test)]
    pub(crate) fn insert_cached_box_for_test(
        &self,
        bx: &SharedBoxImpl,
        exec_token: Option<CancellationToken>,
    ) {
        let mut sync = self.sync_state.write().unwrap();
        sync.active_boxes_by_id
            .insert(bx.id().clone(), Arc::downgrade(bx));
        if let Some(token) = exec_token {
            sync.box_exec_tokens.insert(bx.id().clone(), token);
        }
    }

    pub(crate) async fn apply_box_observation(
        self: &Arc<Self>,
        id: &BoxID,
        run: BoxRun,
        event: BoxEvent<'_>,
    ) -> BoxliteResult<Option<crate::litebox::HealthStatus>> {
        loop {
            let cached_or_epoch = {
                let sync = self.sync_state.read().unwrap();
                if let Some(box_impl) = sync
                    .active_boxes_by_id
                    .get(id)
                    .and_then(|weak| weak.upgrade())
                {
                    Ok(box_impl)
                } else {
                    Err(sync.removal_epoch)
                }
            };
            let observed_epoch = match cached_or_epoch {
                Ok(box_impl) => {
                    // The facade owns its config and state; update_box still refreshes state
                    // under lifecycle admission, so resolving it needs no persistence reads.
                    return match box_impl.apply_observation(run, event).await {
                        // A missing lock is retryable; only a missing row drops the event.
                        Err(BoxliteError::NotFound(_))
                            if self.box_manager.box_by_id(id)?.is_none() =>
                        {
                            Ok(None)
                        }
                        result => result,
                    };
                }
                Err(epoch) => epoch,
            };
            let Some((config, state)) = self.box_manager.box_by_id(id)? else {
                return Ok(None);
            };
            // Resolve the facade without arming a watcher or retaining it between events.
            let Some((box_impl, _)) =
                self.try_get_or_create_box_impl_if_epoch(config, state, observed_epoch)
            else {
                continue;
            };
            return box_impl.apply_observation(run, event).await;
        }
    }

    pub(crate) fn box_locker(&self, id: &BoxID) -> BoxliteResult<Option<Arc<dyn Locker>>> {
        self.box_manager
            .box_by_id(id)?
            .and_then(|(_, state)| state.lock_id)
            .map(|id| self.lock_manager.retrieve(id))
            .transpose()
    }

    /// Caller holds the box's entity lock, if the box has one.
    pub(crate) fn remove_box_locked(
        self: &Arc<Self>,
        id: &BoxID,
        force: bool,
    ) -> BoxliteResult<()> {
        self.remove_box_locked_inner(id, force, || {})
    }

    fn remove_box_locked_inner<F>(
        self: &Arc<Self>,
        id: &BoxID,
        force: bool,
        before_stop: F,
    ) -> BoxliteResult<()>
    where
        F: FnMut(),
    {
        tracing::debug!(box_id = %id, force = force, "RuntimeInnerImpl::remove_box called");

        // Try to get box from database first
        if let Some((config, state)) = self.box_manager.box_by_id(id)? {
            // Lifecycle is already held: never wait for disk admission here.
            let lock_id = state
                .lock_id
                .ok_or_else(|| BoxliteError::Internal(format!("box {id} is missing lock_id")))?;
            let disk_locker = self.disk_lock_manager.retrieve(lock_id).map_err(|error| {
                match error {
                    BoxliteError::NotFound(_) => BoxliteError::InvalidState(format!(
                        "box {id} disk lock {lock_id} is missing; cannot confirm disk admission for removal; \
                         restore the lock or restart the runtime for recovery, then retry removal"
                    )),
                    error => error,
                }
            })?;
            let _disk_guard = LockGuard::try_new(disk_locker.as_ref()).ok_or_else(|| {
                BoxliteError::InvalidState(format!(
                    "box {id} has a disk operation in progress; retry removal"
                ))
            })?;
            return self.remove_box_holding_admissions_inner(
                id,
                force,
                config,
                state,
                lock_id,
                before_stop,
            );
        }

        // Box not in database - check in-memory cache
        let box_impl = {
            let sync = self.sync_state.read().unwrap();
            sync.active_boxes_by_id
                .get(id)
                .and_then(|weak| weak.upgrade())
        };

        if let Some(box_impl) = box_impl {
            // Box exists in-memory only (not yet started/persisted)
            let (status, state_pid, lock_id) = {
                let state = box_impl.state.read();
                (state.status, state.pid, state.lock_id)
            };
            if lock_id.is_some() {
                // Persisted box missing from DB: a concurrent removal already deleted the DB row
                // and owns cleanup and exec token termination.
                return Err(BoxliteError::NotFound(id.to_string()));
            }
            if status.is_active() && !force {
                return Err(BoxliteError::InvalidState(format!(
                    "cannot remove active box {} (status: {:?}). Use force=true to stop first",
                    id, status
                )));
            }
            let is_paused = status == BoxStatus::Paused;
            let (paused_vm, paused_exited) = if force && is_paused {
                match crate::util::PidFileReader::at(box_impl.layout.pid_file_path())
                    .inspect_for_pid(state_pid)
                {
                    crate::util::PausedShimState::Live(shim) => (
                        Some(crate::vmm::VmHandle::from_pid(crate::vmm::VmIdentity {
                            box_id: box_impl.config.id.clone(),
                            layout: box_impl.layout.clone(),
                            engine: box_impl.config.engine_kind,
                            process: shim.identity(),
                        })),
                        false,
                    ),
                    crate::util::PausedShimState::Exited => (None, true),
                    crate::util::PausedShimState::UnverifiedLive => {
                        return Err(BoxliteError::InvalidState(format!(
                            "cannot force-remove paused box {} without verified shim.pid identity",
                            id
                        )));
                    }
                }
            } else {
                (None, false)
            };
            if paused_exited {
                // Reap any surviving detached sandbox process tree by box ID
                // without signalling a potentially reused bare PID.
                crate::jailer::try_reap_box(id).map_err(|e| {
                    BoxliteError::InvalidState(format!(
                        "cannot remove paused box {}: failed to reap sandbox cgroup: {}",
                        id, e
                    ))
                })?;
            } else if let Some(vm) = paused_vm {
                tracing::info!(
                    box_id = %id,
                    pid = vm.pid(),
                    "Force stopping in-memory paused box process tree"
                );
                vm.stop_with_timeout(std::time::Duration::from_secs(2))?;
                if !matches!(
                    crate::util::PidFileReader::at(box_impl.layout.pid_file_path())
                        .inspect_for_pid(state_pid),
                    crate::util::PausedShimState::Exited
                ) {
                    return Err(BoxliteError::InvalidState(format!(
                        "cannot remove paused box {} until shim exit is confirmed",
                        id
                    )));
                }
            }

            // 1. Remove all base disk refs for this box (returns affected base IDs for GC)
            match self
                .base_disk_mgr
                .store()
                .remove_all_refs_for_box(id.as_ref())
            {
                Ok(affected) => {
                    self.cleanup_removed_box_storage(id, &box_impl.config.box_home, &affected)
                }
                Err(error) => {
                    tracing::warn!(box_id = %id, %error, "Keeping box directory after reference cleanup failed")
                }
            }

            // Invalidate cache and finish exec tokens atomically
            self.finish_removed_box_state(id, box_impl.config.name.as_deref(), force);

            box_impl.config.sockets().remove();

            tracing::info!(box_id = %id, "Removed in-memory box");
            return Ok(());
        }

        // Box not found anywhere
        Err(BoxliteError::NotFound(id.to_string()))
    }

    /// Return the Box IDs whose indexed disk paths depend on `excluded_home`.
    ///
    /// Paths outside `boxes/` are intermediate base layers rather than Box
    /// owners. The traversal still follows them so a clone disk above such a
    /// layer is admitted, while unrelated Boxes never enter the lock set.
    fn dependent_box_ids_for_cleanup(
        &self,
        removed: &BoxID,
        excluded_home: &std::path::Path,
    ) -> Option<std::collections::HashSet<BoxID>> {
        let boxes_dir = self.layout.boxes_dir().canonicalize().ok()?;
        let child_paths = self
            .base_disk_mgr
            .dependencies()
            .external_child_paths(excluded_home)
            .ok()?;
        let mut ids = std::collections::HashSet::new();
        for child in child_paths {
            let Ok(relative) = child.strip_prefix(&boxes_dir) else {
                continue;
            };
            let Some(component) = relative.components().next() else {
                continue;
            };
            let Some(id) = component.as_os_str().to_str().and_then(BoxID::parse) else {
                continue;
            };
            if &id != removed {
                ids.insert(id);
            }
        }
        Some(ids)
    }

    /// Keep only external dependent Box admissions stable from dependency
    /// queries through the final unlink. A busy dependent defers cleanup
    /// instead of blocking unrelated Boxes in the Runtime.
    fn with_dependent_disk_admissions<T>(
        &self,
        removed: &BoxID,
        excluded_home: &std::path::Path,
        operation: impl FnOnce() -> T,
    ) -> Option<T> {
        let disk_admissions = || -> Option<Vec<(BoxID, crate::lock::LockId)>> {
            let mut admissions = Vec::new();
            for id in self.dependent_box_ids_for_cleanup(removed, excluded_home)? {
                match self.box_manager.box_by_id(&id) {
                    // A dependency index can outlive a Box row while recovery
                    // finishes. The missing Box cannot hold a disk lock, so it
                    // must not block cleanup forever.
                    Ok(None) => continue,
                    Ok(Some((_, state))) => {
                        admissions.push((id, state.lock_id?));
                    }
                    // A storage error means the lock set is incomplete. Defer
                    // cleanup and retry after the database becomes readable.
                    Err(error) => {
                        tracing::warn!(
                            box_id = %id,
                            error = ?error,
                            "Cannot load dependent Box while admitting storage cleanup"
                        );
                        return None;
                    }
                }
            }
            admissions.sort_by(|left, right| left.0.as_str().cmp(right.0.as_str()));
            Some(admissions)
        };
        let admissions = disk_admissions()?;
        let lockers = admissions
            .iter()
            .map(|(_, id)| self.disk_lock_manager.retrieve(*id).ok())
            .collect::<Option<Vec<_>>>()?;
        let _guards = lockers
            .iter()
            .map(|locker| crate::lock::ReadLockGuard::try_new(locker.as_ref()))
            .collect::<Option<Vec<_>>>()?;

        // A clone can commit or a lock ID can be recycled while acquiring the guards.
        if disk_admissions().as_ref() != Some(&admissions) {
            return None;
        }
        Some(operation())
    }

    /// Reclaim bases before removing their snapshot ancestors. If inspection
    /// cannot be completed, leave the directory for recovery.
    fn cleanup_removed_box_storage(
        self: &Arc<Self>,
        removed: &BoxID,
        home: &std::path::Path,
        affected: &[crate::BaseDiskID],
    ) {
        self.defer_box_storage_cleanup(removed.as_str(), home, affected);
        let admitted = self.with_dependent_disk_admissions(removed, home, || {
            let _cleanup = self
                .box_storage_cleanup_lock
                .lock()
                .expect("box storage cleanup lock poisoned");
            let made_progress =
                self.cleanup_box_storage_exclusive(removed.as_str(), home, affected);
            self.retry_pending_box_storage_cleanup(removed.as_str(), made_progress);
        });
        if admitted.is_none() {
            tracing::debug!(box_id = %removed, "Deferring box storage cleanup until disk admissions are available");
            self.schedule_pending_box_storage_retry();
        }
    }

    fn defer_box_storage_cleanup(
        &self,
        id: &str,
        home: &std::path::Path,
        affected: &[crate::BaseDiskID],
    ) {
        self.pending_box_storage_cleanup
            .lock()
            .expect("pending box storage cleanup lock poisoned")
            .insert(id.to_owned(), (home.to_path_buf(), affected.to_vec()));
    }

    fn finish_box_storage_cleanup(&self, id: &str) {
        self.pending_box_storage_cleanup
            .lock()
            .expect("pending box storage cleanup lock poisoned")
            .remove(id);
    }

    fn retry_pending_box_storage_cleanup(&self, just_removed: &str, initial_progress: bool) {
        let mut exclude_just_removed = true;
        let mut made_progress_before_pass = initial_progress;
        loop {
            let pending_before = self
                .pending_box_storage_cleanup
                .lock()
                .expect("pending box storage cleanup lock poisoned")
                .iter()
                .map(|(id, (home, affected))| (id.clone(), home.clone(), affected.clone()))
                .collect::<Vec<_>>();
            let pending = pending_before
                .iter()
                .filter(|(id, _, _)| !exclude_just_removed || id.as_str() != just_removed)
                .cloned()
                .collect::<Vec<_>>();
            let mut made_progress = made_progress_before_pass;
            made_progress_before_pass = false;
            for (id, home, affected) in pending {
                made_progress |= self.cleanup_box_storage_exclusive(&id, &home, &affected);
            }
            let pending_after = self
                .pending_box_storage_cleanup
                .lock()
                .expect("pending box storage cleanup lock poisoned")
                .keys()
                .cloned()
                .collect::<Vec<_>>();
            made_progress |= pending_before
                .iter()
                .any(|(id, _, _)| !pending_after.contains(id));
            if !made_progress {
                break;
            }
            exclude_just_removed = false;
        }
    }

    fn schedule_pending_box_storage_retry(self: &Arc<Self>) {
        let mut workers = self
            .pending_cleanup_retry_workers
            .lock()
            .expect("pending cleanup retry worker lock poisoned");
        workers.retain(|worker| !worker.is_finished());
        if self.shutdown_token.is_cancelled() {
            return;
        }
        if self
            .pending_cleanup_retry_active
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }

        let weak_runtime = Arc::downgrade(self);
        let spawn = std::thread::Builder::new()
            .name("box-storage-cleanup-retry".into())
            .spawn(move || loop {
                let Some(runtime) = weak_runtime.upgrade() else {
                    break;
                };
                if runtime.shutdown_token.is_cancelled() {
                    runtime
                        .pending_cleanup_retry_active
                        .store(false, Ordering::Release);
                    break;
                }
                let pending = runtime
                    .pending_box_storage_cleanup
                    .lock()
                    .expect("pending box storage cleanup lock poisoned")
                    .iter()
                    .map(|(id, (home, affected))| (id.clone(), home.clone(), affected.clone()))
                    .collect::<Vec<_>>();
                if pending.is_empty() {
                    runtime
                        .pending_cleanup_retry_active
                        .store(false, Ordering::Release);
                    let has_new_pending = !runtime
                        .pending_box_storage_cleanup
                        .lock()
                        .expect("pending box storage cleanup lock poisoned")
                        .is_empty();
                    if has_new_pending
                        && runtime
                            .pending_cleanup_retry_active
                            .compare_exchange(
                                false,
                                true,
                                Ordering::AcqRel,
                                Ordering::Acquire,
                            )
                            .is_ok()
                    {
                        continue;
                    }
                    break;
                }

                let pending_ids = pending
                    .iter()
                    .map(|(id, _, _)| id.clone())
                    .collect::<Vec<_>>();
                let _cleanup = runtime
                    .box_storage_cleanup_lock
                    .lock()
                    .expect("box storage cleanup lock poisoned");
                let mut admission_blocked = false;
                let mut made_progress = false;
                for (id, home, affected) in pending {
                    if runtime.shutdown_token.is_cancelled() {
                        break;
                    }
                    let Some(box_id) = BoxID::parse(&id) else {
                        tracing::error!(box_id = %id, "Skipping pending cleanup with an invalid Box ID");
                        continue;
                    };
                    match runtime.with_dependent_disk_admissions(&box_id, &home, || {
                        runtime.cleanup_box_storage_exclusive(&id, &home, &affected)
                    }) {
                        Some(progress) => made_progress |= progress,
                        None => admission_blocked = true,
                    }
                }

                runtime
                    .pending_cleanup_retry_active
                    .store(false, Ordering::Release);
                let pending_after = runtime
                    .pending_box_storage_cleanup
                    .lock()
                    .expect("pending box storage cleanup lock poisoned")
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>();
                let still_pending = !pending_after.is_empty();
                let has_new_pending = pending_after
                    .iter()
                    .any(|id| !pending_ids.contains(id));
                made_progress |= pending_ids
                    .iter()
                    .any(|id| !pending_after.contains(id));
                // Entries are visited in HashMap order. A later entry may
                // release a base that an earlier entry needed, or make
                // partial cleanup progress before a later error. Revisit the
                // queue while a pass changed storage; a pass with no progress
                // stops, avoiding a busy loop on persistent errors.
                if (admission_blocked && still_pending)
                    || has_new_pending
                    || (made_progress && still_pending)
                {
                    if runtime
                        .pending_cleanup_retry_active
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                    {
                        drop(_cleanup);
                        if admission_blocked {
                            // Do not keep the Runtime alive while waiting for
                            // another operation to release its disk admission.
                            // The next iteration upgrades the Weak again; if
                            // all external handles were dropped meanwhile,
                            // Runtime::drop can run and cancel this worker.
                            drop(runtime);
                            std::thread::sleep(std::time::Duration::from_millis(250));
                        }
                        continue;
                    }
                }
                break;
            });
        match spawn {
            Ok(worker) => workers.push(worker),
            Err(error) => {
                self.pending_cleanup_retry_active
                    .store(false, Ordering::Release);
                tracing::warn!(%error, "Could not start pending box storage cleanup retry worker");
            }
        }
    }

    /// Requires stable disk admissions, or the runtime lock during startup.
    fn cleanup_box_storage_exclusive(
        &self,
        removed: &str,
        home: &std::path::Path,
        affected: &[crate::BaseDiskID],
    ) -> bool {
        let boxes_dir = self.layout.boxes_dir();
        let home_exists = match home.try_exists() {
            Ok(exists) => exists,
            Err(error) => {
                tracing::warn!(box_id = %removed, %error, "Cannot inspect box directory");
                self.defer_box_storage_cleanup(removed, home, affected);
                return false;
            }
        };
        if !home_exists {
            let snapshot_result =
                self.snapshot_mgr
                    .remove_all_for_box(removed, home, &Default::default());
            let mut made_progress = snapshot_result.made_progress;
            let retain = snapshot_result.retain_box_home;
            match self
                .base_disk_mgr
                .dependencies()
                .remove_children_under(home)
            {
                Ok(deleted) => {
                    made_progress |= deleted > 0;
                    if retain {
                        self.defer_box_storage_cleanup(removed, home, affected);
                    } else {
                        self.finish_box_storage_cleanup(removed);
                    }
                }
                Err(error) => {
                    tracing::warn!(box_id = %removed, %error, "Could not clear removed box backing edges");
                    self.defer_box_storage_cleanup(removed, home, affected);
                }
            }
            for base_id in affected {
                made_progress |= self.base_disk_mgr.try_gc_base(base_id, &boxes_dir);
            }
            return made_progress;
        }
        // The active disk can itself be a backing file in an interrupted
        // operation. Inspect external chains before unlinking it.
        let paths = match self.base_disk_mgr.external_backing_paths(&boxes_dir, home) {
            Ok(paths) => paths,
            Err(error) => {
                tracing::warn!(box_id = %removed, %error, "Keeping box directory after incomplete disk inspection");
                self.defer_box_storage_cleanup(removed, home, affected);
                return false;
            }
        };
        let mut made_progress = false;
        let container = home
            .join("disks")
            .join(crate::disk::constants::filenames::CONTAINER_DISK);
        let dependencies = self.base_disk_mgr.dependencies();
        let (container_path, container_exists) = match container.canonicalize() {
            Ok(path) => (path, true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match dependencies.normalized_path(&container) {
                    Ok(path) => (path, false),
                    Err(error) => {
                        tracing::warn!(box_id = %removed, %error, "Cannot resolve removed container disk path");
                        self.defer_box_storage_cleanup(removed, home, affected);
                        return false;
                    }
                }
            }
            Err(error) => {
                tracing::warn!(box_id = %removed, %error, "Cannot inspect removed container disk");
                self.defer_box_storage_cleanup(removed, home, affected);
                return false;
            }
        };
        if paths.contains(&container_path) {
            self.defer_box_storage_cleanup(removed, home, affected);
            return false;
        }
        if container_exists {
            match std::fs::remove_file(&container) {
                Ok(()) => made_progress = true,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    tracing::warn!(box_id = %removed, %error, "Keeping box directory after disk removal failed");
                    self.defer_box_storage_cleanup(removed, home, affected);
                    return false;
                }
            }
        }
        if let Err(error) = dependencies.remove_child(&container) {
            tracing::warn!(box_id = %removed, %error, "Could not clear removed container backing edge");
            self.defer_box_storage_cleanup(removed, home, affected);
            return made_progress;
        }
        for base_id in affected {
            made_progress |= self.base_disk_mgr.try_gc_base(base_id, &boxes_dir);
        }
        let snapshot_result = match self.base_disk_mgr.external_backing_paths(&boxes_dir, home) {
            Ok(paths) => self.snapshot_mgr.remove_all_for_box(removed, home, &paths),
            Err(error) => {
                tracing::warn!(box_id = %removed, %error, "Keeping box directory after incomplete disk inspection");
                self.defer_box_storage_cleanup(removed, home, affected);
                return made_progress;
            }
        };
        made_progress |= snapshot_result.made_progress;
        let mut retain = snapshot_result.retain_box_home;
        if retain {
            for base_id in affected {
                made_progress |= self.base_disk_mgr.try_gc_base(base_id, &boxes_dir);
            }
            let snapshot_result = match self.base_disk_mgr.external_backing_paths(&boxes_dir, home)
            {
                Ok(paths) => self.snapshot_mgr.remove_all_for_box(removed, home, &paths),
                Err(error) => {
                    tracing::warn!(box_id = %removed, %error, "Keeping box directory after incomplete disk inspection");
                    self.defer_box_storage_cleanup(removed, home, affected);
                    return made_progress;
                }
            };
            made_progress |= snapshot_result.made_progress;
            retain = snapshot_result.retain_box_home;
        }
        if retain {
            self.defer_box_storage_cleanup(removed, home, affected);
            return made_progress;
        }
        if let Err(error) = std::fs::remove_dir_all(home) {
            tracing::warn!(box_id = %removed, %error, "Failed to remove box directory");
            self.defer_box_storage_cleanup(removed, home, affected);
            return made_progress;
        }
        made_progress = true;
        if let Err(error) = self
            .base_disk_mgr
            .dependencies()
            .remove_children_under(home)
        {
            tracing::warn!(box_id = %removed, %error, "Could not clear removed box backing edges");
            self.defer_box_storage_cleanup(removed, home, affected);
            return made_progress;
        }
        // The removed box's snapshots may themselves have held the last
        // reference to a base that was kept during the first pass.
        for base_id in affected {
            made_progress |= self.base_disk_mgr.try_gc_base(base_id, &boxes_dir);
        }
        self.finish_box_storage_cleanup(removed);
        made_progress
    }

    /// Caller must hold this box's lifecycle and disk write admissions and pass
    /// its refreshed config/state and the admitted lock ID.
    pub(crate) fn remove_box_holding_admissions(
        self: &Arc<Self>,
        id: &BoxID,
        force: bool,
        config: BoxConfig,
        state: BoxState,
        lock_id: crate::lock::LockId,
    ) -> BoxliteResult<()> {
        self.remove_box_holding_admissions_inner(id, force, config, state, lock_id, || {})
    }

    fn remove_box_holding_admissions_inner<F>(
        self: &Arc<Self>,
        id: &BoxID,
        force: bool,
        config: BoxConfig,
        state: BoxState,
        lock_id: crate::lock::LockId,
        mut before_stop: F,
    ) -> BoxliteResult<()>
    where
        F: FnMut(),
    {
        let mut state = state;
        let is_paused = state.status == BoxStatus::Paused;
        if state.status.is_active() || state.pid.is_some() {
            if force {
                // An identity refusal must leave the running box's handles usable.
                let run = BoxRun::from_state(&state);
                let observed =
                    run.filter(|&run| !is_paused && self.watchers.exit_observed(id, run));
                let layout = if is_paused || run.is_some() {
                    Some(self.layout.box_layout(id.as_str(), false)?)
                } else {
                    None
                };
                let (verified, paused_exited) = if is_paused {
                    let layout = layout.as_ref().expect("layout resolved for paused box");
                    match crate::util::PidFileReader::at(layout.pid_file_path())
                        .inspect_for_pid(state.pid)
                    {
                        crate::util::PausedShimState::Live(shim) => (
                            Some(crate::vmm::VmHandle::from_pid(crate::vmm::VmIdentity {
                                box_id: config.id.clone(),
                                layout: layout.clone(),
                                engine: config.engine_kind,
                                process: shim.identity(),
                            })),
                            false,
                        ),
                        crate::util::PausedShimState::Exited => (None, true),
                        crate::util::PausedShimState::UnverifiedLive => {
                            return Err(BoxliteError::InvalidState(format!(
                                "cannot force-remove paused box {} without verified shim.pid identity",
                                id
                            )));
                        }
                    }
                } else if let Some(run) = run.filter(|_| observed.is_none()) {
                    let layout = layout.as_ref().expect("layout resolved for run");
                    (self.cleanup_handle(&config, layout, run)?, false)
                } else {
                    (None, false)
                };

                // Evict cached handle/token and cancel in-flight exec waiters before
                // tearing down the VM/shim so transport/Wait failures observe shutdown
                // cancellation without leaving a cancelled parent token or stale cache
                // behind if a subsequent DB save/remove fails.
                let token = {
                    let mut sync = self.sync_state.write().unwrap();
                    sync.active_boxes_by_id.remove(id);
                    if let Some(name) = config.name.as_deref() {
                        sync.active_boxes_by_name.remove(name);
                    }
                    sync.box_exec_tokens.remove(id)
                };
                if let Some(token) = token {
                    token.cancel();
                }
                before_stop();

                // Stop the box's whole process tree through the same handler
                // teardown `LiteBox::stop()` uses: it SIGTERMs the recorded
                // pid (the outer launcher), then reaps any survivors of a
                // detached box's inner pid-ns tree (inner bwrap + shim + VM) —
                // which a single-pid kill misses, since #851 stopped tying
                // detached boxes to the launcher's lifetime.
                let stopped = if observed.is_some() {
                    crate::jailer::reap_box(id);
                    true
                } else if paused_exited {
                    // Reap any surviving detached sandbox process tree by box ID
                    // without signalling a potentially reused bare PID.
                    crate::jailer::try_reap_box(id).map_err(|e| {
                        BoxliteError::InvalidState(format!(
                            "cannot remove paused box {}: failed to reap sandbox cgroup: {}",
                            id, e
                        ))
                    })?;
                    true
                } else if let Some(vm) = verified {
                    tracing::info!(box_id = %id, pid = vm.pid(), "Force stopping box process tree");
                    vm.stop_with_timeout(std::time::Duration::from_secs(2))?;
                    if is_paused
                        && let Some(layout) = &layout
                        && !matches!(
                            crate::util::PidFileReader::at(layout.pid_file_path())
                                .inspect_for_pid(state.pid),
                            crate::util::PausedShimState::Exited
                        )
                    {
                        return Err(BoxliteError::InvalidState(format!(
                            "cannot remove paused box {} until shim exit is confirmed",
                            id
                        )));
                    }
                    true
                } else if let Some(pid) = state.pid {
                    tracing::info!(box_id = %id, pid = pid, "Force stopping box process tree");
                    let mut handler = ShimHandler::from_pid(pid, config.id.clone());
                    handler.stop().is_ok()
                } else {
                    false
                };
                // Update status to stopped and save
                state.set_status(BoxStatus::Stopped);
                state.set_pid(None);
                state.pending_memory_restore = false;
                state.pending_memory_restore_guest_rootfs = None;
                self.box_manager.save_box(id, &state)?;
                if let Some(run) = observed {
                    self.watchers.reap_committed_exit(id, run);
                } else if paused_exited
                    && let Some(run) = run
                    && (self.watchers.exit_observed(id, run)
                        || self.watchers.verified_shim(id, run).is_some())
                {
                    self.watchers.reap_committed_exit(id, run);
                }
                if stopped && let Some(run) = run {
                    self.watchers.cancel(id, run);
                }
            } else {
                // Non-force mode: error on active box
                return Err(BoxliteError::InvalidState(format!(
                    "cannot remove box {} with live pid {:?} (status: {:?}). Use force=true to stop first",
                    id, state.pid, state.status
                )));
            }
        }

        // Check if other boxes depend on this box's disks (COW backing references).
        if !force {
            let dependents = find_boxes_depending_on(self, id.as_ref())?;
            if !dependents.is_empty() {
                return Err(BoxliteError::InvalidState(format!(
                    "Cannot remove box: boxes [{}] have clone dependencies on it. \
                     Remove those first or use force=true.",
                    dependents.join(", ")
                )));
            }
        }

        // Remove from BoxManager (database-first), then invalidate cache and finish exec tokens atomically
        self.box_manager.remove_box(id)?;
        self.finish_removed_box_state(id, config.name.as_deref(), force);

        // 1. Remove all base disk refs for this box (returns affected base IDs for GC)
        match self
            .base_disk_mgr
            .store()
            .remove_all_refs_for_box(id.as_ref())
        {
            Ok(affected) => self.cleanup_removed_box_storage(id, &config.box_home, &affected),
            Err(error) => {
                tracing::warn!(box_id = %id, %error, "Keeping box directory after reference cleanup failed")
            }
        }

        config.sockets().remove();
        self.free_box_locks(lock_id);

        tracing::info!(box_id = %id, "Removed box");
        Ok(())
    }

    // ========================================================================
    // INTERNAL - INITIALIZATION
    // ========================================================================

    /// Initialize box variables with defaults.
    ///
    /// Creates config and state for a new box. State starts with Configured status.
    /// Lock allocation and DB persistence happen in create() immediately after this.
    fn init_box_variables(
        &self,
        options: &BoxOptions,
        name: Option<String>,
    ) -> (BoxConfig, BoxState) {
        use crate::litebox::config::ContainerRuntimeConfig;

        // Generate unique box ID (12-char Base62)
        let box_id = BoxIDMint::mint();

        // Generate container ID (64-char hex)
        let container_id = ContainerID::new();

        // Record creation timestamp
        let now = Utc::now();

        // Derive paths from ID (computed from layout + ID)
        let box_home = self.layout.boxes_dir().join(box_id.as_str());
        // Create container runtime config
        let container = ContainerRuntimeConfig { id: container_id };

        // Create config with defaults + user options. Socket paths are NOT
        // stored — they derive from (box_home, id) at point of use via
        // BoxConfig::sockets(), so they can never go stale.
        // Preserve an explicit empty list through both named reuse checks.
        // Only newly stored port and IPv6 allows need an empty marker.
        let mut stored = options.clone();
        stored.deny_net = options.outbound_config().for_storage().deny_net;
        let config = BoxConfig {
            id: box_id,
            name,
            created_at: now,
            container,
            options: stored,
            engine_kind: options.advanced.vmm.unwrap_or_default(),
            box_home,
        };

        // Create initial state (status = Configured)
        let state = BoxState::new();

        (config, state)
    }

    /// Provision a new box: create identity, persist config+state, return LiteBox.
    ///
    /// Caller provides `staging_dir` (already created with disks in place) and
    /// `options` for the box configuration. The staging directory is renamed to
    /// the canonical `boxes_dir/<box_id>` path. Clones and disk imports start
    /// stopped; full memory checkpoint imports start configured with a pending
    /// restore latch.
    ///
    /// `resolved_image` is what the staged disk was built from, when the caller
    /// knows. It has to be passed in: the new box's first start reuses that
    /// disk, and a start that reuses a disk records nothing of its own.
    ///
    /// On failure, cleans up the allocated lock and box directory.
    pub(crate) async fn provision_box(
        self: &Arc<Self>,
        staging_dir: std::path::PathBuf,
        name: Option<String>,
        options: BoxOptions,
        restore_key: Option<String>,
        resolved_image: Option<crate::images::ResolvedImage>,
        clone_dependency: Option<CloneDependency>,
    ) -> BoxliteResult<LiteBox> {
        self.provision_box_with_restore(
            staging_dir,
            name,
            options,
            restore_key,
            resolved_image,
            clone_dependency,
            None,
            None,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn provision_box_with_restore(
        self: &Arc<Self>,
        staging_dir: std::path::PathBuf,
        name: Option<String>,
        options: BoxOptions,
        restore_key: Option<String>,
        resolved_image: Option<crate::images::ResolvedImage>,
        clone_dependency: Option<CloneDependency>,
        restore_container_id: Option<ContainerID>,
        restore_outbound_policy: Option<crate::runtime::options::OutboundNetworkConfig>,
        restore_guest_rootfs: Option<bool>,
        staging_guard: Option<tempfile::TempDir>,
    ) -> BoxliteResult<LiteBox> {
        // Clone staging has a durable backing intent before provisioning starts.
        // Keep the operation alive if its caller drops the future, so staging
        // can still become a persisted Box instead of being abandoned midway.
        let runtime = Arc::clone(self);
        let pending = PendingProvisionGuard::new(Arc::clone(&self.pending_provisions));
        tokio::spawn(async move {
            let _pending = pending;
            runtime
                .provision_box_with_restore_inner(
                    staging_dir,
                    name,
                    options,
                    restore_key,
                    resolved_image,
                    clone_dependency,
                    restore_container_id,
                    restore_outbound_policy,
                    restore_guest_rootfs,
                    staging_guard,
                )
                .await
        })
        .await
        .map_err(|error| BoxliteError::Internal(format!("Box provisioning task failed: {error}")))?
    }

    #[allow(clippy::too_many_arguments)]
    async fn provision_box_with_restore_inner(
        self: &Arc<Self>,
        staging_dir: std::path::PathBuf,
        name: Option<String>,
        options: BoxOptions,
        restore_key: Option<String>,
        resolved_image: Option<crate::images::ResolvedImage>,
        mut clone_dependency: Option<CloneDependency>,
        restore_container_id: Option<ContainerID>,
        restore_outbound_policy: Option<crate::runtime::options::OutboundNetworkConfig>,
        restore_guest_rootfs: Option<bool>,
        staging_guard: Option<tempfile::TempDir>,
    ) -> BoxliteResult<LiteBox> {
        use crate::litebox::config::ContainerRuntimeConfig;

        let box_id = BoxIDMint::mint();
        let has_memory_restore = restore_container_id.is_some();
        let container_id = restore_container_id.unwrap_or_default();
        let now = Utc::now();

        // Move staging dir to canonical path (cross-fs safe: staging may be on
        // a different filesystem than the boxes dir).
        let box_home = self.layout.boxes_dir().join(box_id.as_str());
        let backing_intent = clone_dependency
            .as_ref()
            .map(|dependency| dependency.backing_intent);
        let clone_staging_guard = clone_dependency
            .as_mut()
            .and_then(|dependency| dependency.staging_guard.take());
        if self.shutdown_token.is_cancelled() {
            if let (Some(intent), Some(staging)) = (backing_intent, clone_staging_guard) {
                cleanup_clone_staging_after_error(
                    staging,
                    self.base_disk_mgr.dependencies(),
                    intent,
                    "runtime shut down before clone provisioning",
                );
            }
            return Err(BoxliteError::Stopped(
                "Cannot provision box: runtime has been shut down".into(),
            ));
        }
        if let Some(intent) = backing_intent {
            let child_path = box_home
                .join("disks")
                .join(crate::disk::constants::filenames::CONTAINER_DISK);
            let dependencies = self.base_disk_mgr.dependencies();
            if let Err(error) = dependencies.retarget(intent, &child_path) {
                if let Some(staging) = clone_staging_guard {
                    cleanup_clone_staging_after_error(
                        staging,
                        dependencies,
                        intent,
                        "clone backing intent retarget failed",
                    );
                }
                return Err(error);
            }
        }
        // Keep cleanup ownership until the Box row is durable. If this future
        // is cancelled at any await, the monitor waits for the move worker and
        // removes any unpublished paths plus its backing intent.
        let (move_done_tx, move_done_rx) = tokio::sync::oneshot::channel();
        let (published_tx, published_rx) = tokio::sync::oneshot::channel();
        let cleanup_monitor = spawn_provision_cleanup_monitor(
            Arc::clone(&self._runtime_lock),
            PendingProvisionGuard::new(Arc::clone(&self.pending_provisions)),
            box_home.clone(),
            staging_dir.clone(),
            self.base_disk_mgr.dependencies().clone(),
            backing_intent,
            move_done_rx,
            published_rx,
        );
        drop(cleanup_monitor);

        #[cfg(test)]
        let move_gate = self
            .provision_move_test_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        #[cfg(test)]
        if let Some(gate) = move_gate {
            gate.started.notify_one();
            gate.resume.notified().await;
        }

        // Directory moves may fall back to a recursive copy and sync every
        // file before publication. Keep that blocking filesystem work off the
        // async executor and keep staging TempDirs alive while it runs.
        let staging_dir_for_move = staging_dir.clone();
        let box_home_for_move = box_home.clone();
        let dependencies = self.base_disk_mgr.dependencies().clone();
        let move_runtime_lock = Arc::clone(&self._runtime_lock);
        let pending_move = PendingProvisionGuard::new(Arc::clone(&self.pending_provisions));
        let move_result = tokio::task::spawn_blocking(move || {
            let _pending_move = pending_move;
            let _runtime_lock = move_runtime_lock;
            let mut staging_guards = (staging_guard, clone_staging_guard);
            let result = move_dir_cross_fs(&staging_dir_for_move, &box_home_for_move);
            if result.is_err()
                && let Some(intent) = backing_intent
            {
                let child_path = box_home_for_move
                    .join("disks")
                    .join(crate::disk::constants::filenames::CONTAINER_DISK);
                match child_path.try_exists() {
                    Ok(true) => tracing::warn!(
                        path = %child_path.display(),
                        "Keeping clone backing intent after partial directory move"
                    ),
                    Err(check_error) => tracing::warn!(
                        path = %child_path.display(),
                        %check_error,
                        "Keeping clone backing intent after uncertain failed move"
                    ),
                    Ok(false) => {
                        drop(std::mem::replace(
                            &mut staging_guards,
                            (None, None),
                        ));
                        let staged_child = staging_dir_for_move
                            .join("disks")
                            .join(crate::disk::constants::filenames::CONTAINER_DISK);
                        match staged_child.try_exists() {
                            Ok(true) => {
                                if let Err(retarget_error) =
                                    dependencies.retarget(intent, &staged_child)
                                {
                                    tracing::warn!(
                                        path = %staged_child.display(),
                                        %retarget_error,
                                        "Could not retarget clone intent after failed directory move"
                                    );
                                }
                            }
                            Ok(false) => {
                                if let Err(cancel_error) = dependencies.cancel(intent) {
                                    tracing::warn!(
                                        path = %child_path.display(),
                                        %cancel_error,
                                        "Could not cancel clone intent after failed directory move"
                                    );
                                }
                            }
                            Err(check_error) => tracing::warn!(
                                path = %staged_child.display(),
                                %check_error,
                                "Keeping clone backing intent after uncertain staging check"
                            ),
                        }
                    }
                }
            }
            drop(staging_guards);
            let _ = move_done_tx.send(());
            result
        })
        .await
        .map_err(|error| {
            BoxliteError::Internal(format!("Box directory move task failed: {error}"))
        })?;
        if let Err(error) = move_result {
            return Err(BoxliteError::Storage(format!(
                "Failed to move {} to {}: {}",
                staging_dir.display(),
                box_home.display(),
                error
            )));
        }
        if self.shutdown_token.is_cancelled() {
            return Err(BoxliteError::Stopped(
                "Cannot finish box provisioning: runtime has been shut down".into(),
            ));
        }

        let engine_kind = options.advanced.vmm.unwrap_or_default();
        let mut config = BoxConfig {
            id: box_id.clone(),
            name,
            created_at: now,
            container: ContainerRuntimeConfig { id: container_id },
            options,
            engine_kind,
            box_home,
        };

        let mut state = BoxState::new();
        let initial_status = if has_memory_restore {
            BoxStatus::Configured
        } else {
            BoxStatus::Stopped
        };
        state.set_status(initial_status);
        state.resolved_image = resolved_image;
        state.pending_memory_restore = has_memory_restore;
        state.pending_memory_restore_guest_rootfs = if has_memory_restore {
            restore_guest_rootfs
        } else {
            None
        };
        if has_memory_restore {
            state.rootfs_initialized = Some(true);
        }
        state.outbound_policy = restore_outbound_policy;

        if let Err(e) = self
            .persist_box_with_locks(
                &mut config,
                &mut state,
                crate::volumes::VolumeReferenceMode::CanonicalId,
                clone_dependency,
                restore_key,
                Some(PendingProvisionGuard::new(Arc::clone(
                    &self.pending_provisions,
                ))),
                Some(published_tx),
            )
            .await
        {
            let removed = match std::fs::remove_dir_all(&config.box_home) {
                Ok(()) => true,
                Err(cleanup_error) if cleanup_error.kind() == std::io::ErrorKind::NotFound => true,
                Err(cleanup_error) => {
                    tracing::warn!(
                        path = %config.box_home.display(),
                        %cleanup_error,
                        "Keeping clone backing intent after failed box cleanup"
                    );
                    false
                }
            };
            if removed && let Some(intent) = backing_intent {
                let _ = self.base_disk_mgr.dependencies().cancel(intent);
            }
            config.sockets().remove();
            return Err(e);
        }

        self.get(box_id.as_str()).await?.ok_or_else(|| {
            BoxliteError::Internal("Provisioned box not found after persist".to_string())
        })
    }

    /// Allocate the paired namespaces before publishing the persisted lock ID.
    /// A numeric ID stays unavailable until its disk namespace is clean.
    async fn persist_box_with_locks(
        self: &Arc<Self>,
        config: &mut BoxConfig,
        state: &mut BoxState,
        mode: crate::volumes::VolumeReferenceMode,
        clone_dependency: Option<CloneDependency>,
        restore_key: Option<String>,
        pending_provision: Option<PendingProvisionGuard>,
        provision_published: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> BoxliteResult<()> {
        let id = self.lock_manager.allocate()?;
        if let Err(e) = self.disk_lock_manager.allocate_and_retrieve(id) {
            tracing::warn!(lock_id = %id, error = %e,
                "Retaining lifecycle ID to prevent reuse against residual disk locks; recovery required");
            return Err(e);
        }
        state.set_lock_id(id);

        let store = self.local_volume_store.clone();
        let runtime = Arc::clone(self);
        let mut persisted_config = config.clone();
        let state_for_persist = state.clone();
        let (base_disk_id, source_admission, backing_intent) = clone_dependency
            .map(|dependency| {
                (
                    Some(dependency.base_disk_id),
                    Some(dependency.source_admission),
                    Some(dependency.backing_intent),
                )
            })
            .unwrap_or((None, None, None));
        let dependencies = self.base_disk_mgr.dependencies().clone();
        let persist_task = tokio::task::spawn_blocking(move || {
            // Drop the Runtime Arc before decrementing the tracker, so
            // shutdown cannot observe zero while the worker still holds the
            // runtime home lock alive.
            let _pending_provision = pending_provision;
            let _runtime = runtime;
            let _source_admission = source_admission;
            use crate::db::BoxOrigin;
            let origin = base_disk_id
                .as_ref()
                .map(BoxOrigin::Clone)
                .or_else(|| restore_key.as_deref().map(BoxOrigin::Restore));
            let result = store.add_box_with_resolved_volumes(
                &mut persisted_config,
                &state_for_persist,
                mode,
                origin,
            );
            if result.is_ok() {
                // Signal durable publication before intent finalization so a
                // cancellation cannot remove an already-persisted Box. The
                // pending intent is independently retried by startup recovery.
                if let Some(published) = provision_published {
                    let _ = published.send(());
                }
                if let Some(intent) = backing_intent
                    && let Err(error) = dependencies.commit(intent)
                {
                    tracing::error!(
                        %error,
                        "Clone box was persisted but its backing intent could not be committed; retaining it for recovery"
                    );
                    if let Err(reconcile_error) = dependencies.reconcile_intent(intent) {
                        tracing::warn!(
                            %reconcile_error,
                            "Could not reconcile persisted clone backing intent; startup recovery will retry"
                        );
                    }
                }
            }
            (persisted_config, result)
        });
        let (persisted_config, persist_result) = match persist_task.await {
            Ok(result) => result,
            Err(error) => {
                self.free_box_locks(id);
                return Err(BoxliteError::Internal(format!(
                    "box persist task failed: {error}"
                )));
            }
        };
        if let Err(e) = persist_result {
            self.free_box_locks(id);
            return Err(e);
        }
        *config = persisted_config;
        Ok(())
    }

    /// A numeric ID stays unavailable until its disk namespace is clean.
    fn free_box_locks(&self, id: crate::lock::LockId) {
        if let Err(e) = self.disk_lock_manager.free(id) {
            tracing::warn!(lock_id = %id, error = %e,
                "Retaining lifecycle ID to prevent reuse against residual disk locks; recovery required");
            return;
        }
        if let Err(e) = self.lock_manager.free(id) {
            tracing::warn!(lock_id = %id, error = %e, "Failed to free lifecycle lock");
        }
    }

    /// Recover pending snapshots after the backing index can guard and follow moves.
    fn recover_pending_snapshots(&self, persisted: &[(BoxConfig, BoxState)]) -> BoxliteResult<()> {
        use crate::util::PidFileReader;

        let persisted_by_id: HashMap<&str, (&BoxConfig, &BoxState)> = persisted
            .iter()
            .map(|(config, state)| (config.id.as_str(), (config, state)))
            .collect();
        let boxes_dir = self.layout.boxes_dir();
        if boxes_dir.exists()
            && let Ok(entries) = std::fs::read_dir(&boxes_dir)
        {
            for entry in entries.flatten() {
                if !entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false) {
                    continue;
                }
                let path = entry.path();
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                let Some((box_config, box_state)) = persisted_by_id.get(name_str.as_ref()).copied()
                else {
                    continue;
                };
                if box_state.pending_memory_restore || box_state.status == BoxStatus::Paused {
                    tracing::warn!(
                        path = %path.display(),
                        "Skipping pending snapshot recovery for box with pending/paused checkpoint state"
                    );
                    continue;
                }
                let expected_pid = box_state.pid;
                let shim_state =
                    PidFileReader::at(path.join("shim.pid")).inspect_for_pid(expected_pid);
                if !matches!(shim_state, crate::util::PausedShimState::Exited) {
                    tracing::warn!(
                        path = %path.display(),
                        pid = ?expected_pid,
                        ?shim_state,
                        "Skipping pending snapshot recovery for box with live or unverified shim"
                    );
                    continue;
                }
                match BoxFilesystemLayout::checkpoint_dir_for(&path).try_exists() {
                    Ok(false) => {
                        let marker = path.join(".snapshot_pending");
                        if marker.exists() {
                            let mut snapshot_published = false;
                            let mut pending_snapshot_dir = None;
                            if let Ok(content) = std::fs::read_to_string(&marker)
                                && let Ok(value) =
                                    serde_json::from_str::<serde_json::Value>(&content)
                                && let Some(snapshot_dir) =
                                    value.get("snapshot_dir").and_then(|path| path.as_str())
                            {
                                pending_snapshot_dir = Some(PathBuf::from(snapshot_dir));
                                match self.snapshot_mgr.recover_pending_metadata(
                                    box_config.id.as_str(),
                                    &box_config.box_home,
                                    pending_snapshot_dir.as_deref().expect("set above"),
                                ) {
                                    Ok(published) => snapshot_published = published,
                                    Err(error) => {
                                        tracing::error!(path = %marker.display(), %error, "Could not recover pending snapshot metadata; keeping marker");
                                        continue;
                                    }
                                }
                            }
                            if let Some(snapshot_dir) = pending_snapshot_dir.as_ref() {
                                let snapshot_disk = snapshot_dir
                                    .join(crate::disk::constants::filenames::CONTAINER_DISK);
                                let container_disk = box_config
                                    .box_home
                                    .join("disks")
                                    .join(crate::disk::constants::filenames::CONTAINER_DISK);
                                if !snapshot_disk.exists() && container_disk.exists() {
                                    let has_dependents = match self
                                        .base_disk_mgr
                                        .dependencies()
                                        .has_dependents(&snapshot_disk)
                                    {
                                        Ok(has_dependents) => has_dependents,
                                        Err(error) => {
                                            tracing::error!(
                                                path = %marker.display(),
                                                %error,
                                                "Cannot verify snapshot dependents; keeping marker until backing index is available"
                                            );
                                            continue;
                                        }
                                    };
                                    if !has_dependents {
                                        if let Err(error) = self
                                            .base_disk_mgr
                                            .dependencies()
                                            .reconcile_child_from_disk(&container_disk)
                                        {
                                            tracing::error!(
                                                path = %marker.display(),
                                                %error,
                                                "Cannot reconcile container backing dependency; keeping snapshot marker"
                                            );
                                            continue;
                                        }
                                        match std::fs::remove_file(&marker) {
                                            Ok(()) => {
                                                if let Err(error) =
                                                    std::fs::File::open(&box_config.box_home)
                                                        .and_then(|directory| directory.sync_all())
                                                {
                                                    tracing::error!(
                                                        path = %marker.display(),
                                                        %error,
                                                        "Removed stale snapshot marker but could not sync its directory"
                                                    );
                                                    continue;
                                                }
                                            }
                                            Err(error)
                                                if error.kind() == std::io::ErrorKind::NotFound => {
                                            }
                                            Err(error) => {
                                                tracing::error!(
                                                    path = %marker.display(),
                                                    %error,
                                                    "Cannot remove stale snapshot marker; keeping it for a later recovery pass"
                                                );
                                                continue;
                                            }
                                        }
                                        tracing::info!(
                                            path = %marker.display(),
                                            "Removed stale snapshot marker for a deleted snapshot"
                                        );
                                    }
                                }
                            }
                            if let Err(error) = crate::litebox::local_snapshot::recover_pending_snapshot_with_dependencies(
                                &path,
                                self.base_disk_mgr.dependencies(),
                                snapshot_published,
                            ) {
                                tracing::error!(path = %path.display(), %error, "Pending snapshot recovery failed; preserving the marker and disk state");
                                if error.disk_paths_may_have_changed
                                    && let Err(invalidate_error) =
                                        self.base_disk_mgr.dependencies().invalidate()
                                {
                                    return Err(BoxliteError::Storage(format!(
                                        "Pending snapshot recovery failed ({error}); could not invalidate backing index: {invalidate_error}"
                                    )));
                                }
                            } else if let Some(snapshot_dir) = pending_snapshot_dir
                                && !snapshot_dir.exists()
                                && let Some(name) =
                                    snapshot_dir.file_name().and_then(|name| name.to_str())
                                && self
                                    .snapshot_mgr
                                    .get(box_config.id.as_str(), name)?
                                    .is_some()
                            {
                                // Recovery moved the old source disk back into
                                // disks/. Remove metadata rebuilt while an
                                // external clone still protected the snapshot.
                                self.snapshot_mgr.remove(box_config.id.as_str(), name)?;
                            }
                        }
                        if let Err(error) = self.snapshot_mgr.recover_orphan_snapshot_dirs(
                            box_config.id.as_str(),
                            &box_config.box_home,
                        ) {
                            tracing::error!(path = %path.display(), %error, "Could not recover orphan snapshot directories");
                        }
                    }
                    Ok(true) => {
                        tracing::warn!(
                            path = %path.display(),
                            "Skipping pending snapshot recovery while checkpoint directory exists"
                        );
                    }
                    Err(e) => {
                        tracing::error!(
                            path = %path.display(),
                            error = %e,
                            "Skipping pending snapshot recovery due to unreadable checkpoint directory"
                        );
                    }
                }
            }
        }
        Ok(())
    }

    /// Recover boxes from persistent storage on runtime startup.
    fn recover_boxes(
        self: &Arc<Self>,
    ) -> BoxliteResult<Vec<(SharedBoxImpl, crate::util::PidRecord)>> {
        use crate::util::PidFileReader;

        // Check for system reboot and reset active boxes
        self.box_manager.check_and_handle_reboot()?;

        // Clear all locks before recovery - safe because we hold the runtime lock.
        // This ensures a clean slate for lock allocation during recovery.
        self.disk_lock_manager.clear_all_locks()?;
        self.lock_manager.clear_all_locks()?;

        let removed_staging = self
            .base_disk_mgr
            .cleanup_interrupted_fork_staging(&self.layout.boxes_dir());
        if removed_staging > 0 {
            tracing::info!(
                removed = removed_staging,
                "Removed interrupted disk staging files"
            );
        }

        // Phase 0: Scan filesystem for orphaned directories (no DB record)
        // These can occur when:
        // - Box creation succeeded but DB persist failed
        // - Process crashed after directory creation but before DB insert
        // - Old boxes from before persistence was implemented
        let persisted = self.box_manager.all_boxes(true)?;

        // Initialize the index before recovery so snapshot moves can check
        // external dependents and update both affected child paths atomically.
        if let Err(error) = self
            .base_disk_mgr
            .initialize_backing_dependencies(&self.layout.boxes_dir())
        {
            tracing::error!(%error, "QCOW2 backing dependency index is unavailable; disk cleanup will fail closed");
            if let Err(invalidate_error) = self.base_disk_mgr.dependencies().invalidate() {
                return Err(BoxliteError::Storage(format!(
                    "QCOW2 backing index initialization failed ({error}); could not persist unavailable state: {invalidate_error}"
                )));
            }
        }
        self.recover_pending_snapshots(&persisted)?;
        self.cleanup_orphaned_directories()?;

        // Phase 1: Clean up boxes that shouldn't persist
        // - remove-on-stop boxes (auto_delete): ephemeral, shouldn't survive restarts
        // - Orphaned active boxes: was Running but directory is missing (crashed mid-operation)
        //
        // Note: We don't remove Configured or Stopped boxes without directories because:
        // - Configured boxes: created but never started, no directory yet (this is valid)
        // - Stopped boxes: might not have a directory if never started
        // - Only Running boxes must have a directory
        let mut boxes_to_remove = Vec::new();
        for (config, state) in &persisted {
            let shim_state =
                PidFileReader::at(config.box_home.join("shim.pid")).inspect_for_pid(state.pid);
            if !matches!(shim_state, crate::util::PausedShimState::Exited) {
                tracing::warn!(
                    box_id = %config.id,
                    pid = ?state.pid,
                    ?shim_state,
                    "Skipping recovery removal because shim is live or unverified"
                );
                continue;
            }
            let should_remove = if config.options.removes_on_stop() {
                tracing::info!(
                    box_id = %config.id,
                    "Removing ephemeral (remove-on-stop) box during recovery"
                );
                true
            } else if state.status.is_active() && !config.box_home.exists() {
                // Only remove orphaned boxes that were in an active state
                // Stopped boxes might not have a directory if never started
                tracing::warn!(
                    box_id = %config.id,
                    status = ?state.status,
                    box_home = %config.box_home.display(),
                    "Removing orphaned active box (directory missing) during recovery"
                );
                true
            } else {
                false
            };

            if should_remove {
                boxes_to_remove.push(config.id.clone());
            }
        }

        // Remove invalid boxes from database and cleanup their directories
        for box_id in &boxes_to_remove {
            if let Err(e) = self.box_manager.remove_box(box_id) {
                tracing::warn!(
                    box_id = %box_id,
                    error = %e,
                    "Failed to remove box from database during recovery cleanup"
                );
                continue;
            }
            if let Some((config, _)) = persisted.iter().find(|(c, _)| &c.id == box_id) {
                config.sockets().remove();
                match self
                    .base_disk_mgr
                    .store()
                    .remove_all_refs_for_box(box_id.as_str())
                {
                    Ok(affected) => {
                        self.cleanup_box_storage_exclusive(
                            box_id.as_str(),
                            &config.box_home,
                            &affected,
                        );
                    }
                    Err(error) => {
                        tracing::warn!(%box_id, %error, "Keeping box directory after reference cleanup failed")
                    }
                }
            }
        }

        if !boxes_to_remove.is_empty() {
            tracing::info!(
                "Cleaned up {} boxes during recovery (remove-on-stop or orphaned)",
                boxes_to_remove.len()
            );
        }

        // A crash or a busy disk admission can interrupt deletion after the
        // last ref was removed. Retry indexed clone bases before recovering
        // snapshots, then revisit directories held by those bases.
        match self.base_disk_mgr.store().unreferenced_clone_bases() {
            Ok(bases) if !bases.is_empty() => {
                for base in bases {
                    self.base_disk_mgr
                        .try_gc_base(base.id(), &self.layout.boxes_dir());
                }
                self.cleanup_orphaned_directories()?;
            }
            Ok(_) => {}
            Err(error) => tracing::warn!(%error, "Failed to find unreferenced clone bases"),
        }

        // Phase 2: Recover remaining valid boxes
        let persisted = self.box_manager.all_boxes(true)?;

        tracing::info!("Recovering {} boxes from database", persisted.len());

        // Reserve persisted IDs before allocating any IDs for legacy rows.
        for (_, state) in &persisted {
            if let Some(lock_id) = state.lock_id {
                self.lock_manager.allocate_and_retrieve(lock_id)?;
                if let Err(e) = self.disk_lock_manager.allocate_and_retrieve(lock_id) {
                    let _ = self.lock_manager.free(lock_id);
                    return Err(e);
                }
            }
        }

        let mut watchers = Vec::new();
        for (config, state) in persisted {
            if let Some(watcher) = self.recover_single_box(config, state)? {
                watchers.push(watcher);
            }
        }

        // GC unreferenced guest rootfs entries
        if let Err(e) = self.guest_rootfs_mgr.gc(&self.layout.boxes_dir()) {
            tracing::warn!("Guest rootfs GC failed: {}", e);
        }

        // Then reclaim base files no DB record and no overlay claims — the
        // per-kind collectors above work from records, so a file whose row is
        // gone is invisible to them.
        if let Err(e) = self.base_disk_mgr.gc_orphans(&self.layout.boxes_dir()) {
            tracing::warn!("Orphaned base disk GC failed: {}", e);
        }

        tracing::info!("Box recovery complete");
        Ok(watchers)
    }

    /// Recover a single persisted box using DB state and `PidFileReader` liveness.
    ///
    /// Returns `Ok(Some((box_impl, shim_record)))` when a live `Running` shim
    /// should be watched, `Ok(None)` otherwise. Per-box checkpoint/PID
    /// filesystem probe errors are logged and skipped so one bad box cannot
    /// block healthy boxes; lock-table and DB persistence errors propagate to
    /// `recover_boxes()` and reject runtime initialization.
    fn recover_single_box(
        self: &Arc<Self>,
        config: BoxConfig,
        state: BoxState,
    ) -> BoxliteResult<Option<(SharedBoxImpl, crate::util::PidRecord)>> {
        self.recover_single_box_with_cgroup_hooks(
            config,
            state,
            crate::jailer::verify_jailed_cgroup_empty_if_available,
            |id| {
                crate::jailer::reap_box_and_verify_empty_sync_if_available(
                    id,
                    std::time::Duration::from_secs(5),
                )
            },
        )
    }

    fn recover_single_box_with_cgroup_hooks(
        self: &Arc<Self>,
        config: BoxConfig,
        mut state: BoxState,
        cgroup_check: impl Fn(&BoxID) -> BoxliteResult<()>,
        cgroup_reap: impl Fn(&BoxID) -> BoxliteResult<()>,
    ) -> BoxliteResult<Option<(SharedBoxImpl, crate::util::PidRecord)>> {
        use crate::util::{PausedShimState, PidFileReader};

        let box_id = config.id.clone();
        let original_status = state.status;
        let original_pid = state.pid;
        let original_started_at = state.started_at;
        let original_lock_id = state.lock_id;
        let original_pending_memory_restore = state.pending_memory_restore;
        let original_pending_app_restore = state.pending_app_restore;
        if state.lock_id.is_none() {
            let lock_id = self.lock_manager.allocate()?;
            if let Err(e) = self.disk_lock_manager.allocate_and_retrieve(lock_id) {
                let _ = self.lock_manager.free(lock_id);
                return Err(e);
            }
            state.set_lock_id(lock_id);
        }

        let box_layout = self.layout.box_layout(box_id.as_str(), false)?;
        let pid_path = box_layout.pid_file_path();
        let exit_path = box_layout.exit_file_path();
        let checkpoint_dir = box_layout.checkpoint_dir();
        let (had_pid_file, had_stale_exit, has_checkpoint) = match (|| -> std::io::Result<_> {
            Ok((
                pid_path.try_exists()?,
                exit_path.try_exists()?,
                checkpoint_dir.try_exists()?,
            ))
        })() {
            Ok(flags) => flags,
            Err(error) => {
                // Persist a newly allocated legacy lock_id before skipping the
                // unreadable box; DB persistence failures remain hard errors.
                if state.lock_id != original_lock_id {
                    self.box_manager.save_box(&box_id, &state)?;
                }
                tracing::error!(
                    box_id = %box_id,
                    error = %error,
                    "Failed to inspect box checkpoint/PID files during recovery; skipping box"
                );
                return Ok(None);
            }
        };
        let pid_reader = PidFileReader::at(&pid_path);
        let strict_unverified = has_checkpoint
            || state.pending_memory_restore
            || state.pending_app_restore
            || state.status == BoxStatus::Paused;
        let shim = if strict_unverified {
            match pid_reader.inspect_for_pid(state.pid) {
                PausedShimState::Live(record) => Some(record.identity()),
                PausedShimState::Exited => None,
                PausedShimState::UnverifiedLive => {
                    // Persist a newly allocated legacy lock_id before skipping the
                    // unverified box; DB persistence failures remain hard errors.
                    if state.lock_id != original_lock_id {
                        self.box_manager.save_box(&box_id, &state)?;
                    }
                    tracing::error!(
                        box_id = %box_id,
                        pid = ?state.pid,
                        "Unverified live PID during recovery; refusing to mutate state \
                         or delete checkpoint"
                    );
                    return Ok(None);
                }
            }
        } else {
            // Preserve the existing recovery contract for ordinary non-Paused
            // boxes without checkpoint state: missing or corrupt shim.pid
            // settles as exited, while a live legacy single-line shim.pid
            // remains adoptable.
            pid_reader.live_shim().map(|record| record.identity())
        };

        let is_uncommitted_app_restore = !has_checkpoint
            && !state.pending_memory_restore
            && state.pending_app_restore
            && original_started_at.is_none();
        let mut retire_checkpoint = false;
        let mut remove_uncommitted_app_disk = false;
        match shim {
            Some(record) => {
                if state.status == BoxStatus::Paused
                    || (has_checkpoint && state.status != BoxStatus::Running)
                    || (state.pending_app_restore && state.status != BoxStatus::Running)
                {
                    let vm = crate::vmm::VmHandle::from_pid(crate::vmm::VmIdentity {
                        box_id: box_id.clone(),
                        layout: box_layout.clone(),
                        engine: config.engine_kind,
                        process: record,
                    });
                    let cleanup = vm
                        .stop_with_timeout(std::time::Duration::from_secs(5))
                        .and_then(|()| match pid_reader.inspect_for_pid(Some(record.pid)) {
                            PausedShimState::Exited => Ok(()),
                            PausedShimState::Live(_) | PausedShimState::UnverifiedLive => {
                                Err(BoxliteError::InvalidState(format!(
                                    "Box {box_id} shim {} remained alive after recovery stop",
                                    record.pid
                                )))
                            }
                        })
                        .and_then(|()| {
                            if config.options.advanced.security.jailer_enabled {
                                cgroup_reap(&box_id)
                            } else {
                                Ok(())
                            }
                        });
                    match cleanup {
                        Ok(()) => {
                            if is_uncommitted_app_restore {
                                settle_uncommitted_app_restore_failed(
                                    &mut state,
                                    "uncommitted app snapshot restore stopped during recovery",
                                );
                                remove_uncommitted_app_disk = true;
                            } else {
                                state.set_status(BoxStatus::Stopped);
                                state.set_pid(None);
                                state.started_at = None;
                                state.pending_memory_restore = false;
                                state.pending_memory_restore_guest_rootfs = None;
                                state.pending_app_restore = false;
                            }
                            self.box_manager.save_box(&box_id, &state)?;
                            let _ = std::fs::remove_file(&pid_path);
                            if has_checkpoint {
                                clear_aborted_checkpoint(&box_id, &checkpoint_dir);
                            }
                            if remove_uncommitted_app_disk {
                                remove_uncommitted_app_restore_disk(&box_id, &box_layout);
                            }
                            tracing::info!(
                                box_id = %box_id,
                                pid = record.pid,
                                has_checkpoint,
                                is_uncommitted_app_restore,
                                "Stopped live uncommitted checkpoint, app restore, or paused shim during recovery"
                            );
                        }
                        Err(error) => {
                            state.set_status(BoxStatus::Paused);
                            state.set_pid(Some(record.pid));
                            state.started_at = None;
                            state.pending_memory_restore = false;
                            state.pending_memory_restore_guest_rootfs = None;
                            if state.status != original_status
                                || state.pid != original_pid
                                || state.started_at != original_started_at
                                || state.lock_id != original_lock_id
                                || state.pending_memory_restore != original_pending_memory_restore
                            {
                                self.box_manager.save_box(&box_id, &state)?;
                            }
                            tracing::warn!(
                                box_id = %box_id,
                                pid = record.pid,
                                has_checkpoint,
                                %error,
                                "Failed to clean up live uncommitted checkpoint or paused shim during recovery; \
                                 fencing as Paused without retiring checkpoint"
                            );
                        }
                    }
                    return Ok(None);
                }

                state.adopt_recovered_shim(record.pid);
                if had_stale_exit {
                    stash_exit_file(&box_layout);
                    tracing::warn!(box_id = %box_id, pid = record.pid, "Stashed exit file from an earlier lifecycle");
                }
                tracing::info!(box_id = %box_id, pid = record.pid, "Recovered running box from PID file");
            }
            None => {
                if strict_unverified && config.options.advanced.security.jailer_enabled {
                    match cgroup_check(&box_id) {
                        Ok(()) => {}
                        Err(BoxliteError::InvalidState(reason)) => {
                            match cgroup_reap(&box_id) {
                                Ok(()) => {
                                    if is_uncommitted_app_restore {
                                        settle_uncommitted_app_restore_failed(
                                            &mut state,
                                            "uncommitted app snapshot restore cgroup reaped during recovery",
                                        );
                                        remove_uncommitted_app_disk = true;
                                    } else {
                                        state.set_status(BoxStatus::Stopped);
                                        state.set_pid(None);
                                        state.started_at = None;
                                        state.pending_memory_restore = false;
                                        state.pending_memory_restore_guest_rootfs = None;
                                        state.pending_app_restore = false;
                                    }
                                    self.box_manager.save_box(&box_id, &state)?;
                                    let _ = std::fs::remove_file(&pid_path);
                                    if has_checkpoint {
                                        clear_aborted_checkpoint(&box_id, &checkpoint_dir);
                                    }
                                    if remove_uncommitted_app_disk {
                                        remove_uncommitted_app_restore_disk(&box_id, &box_layout);
                                    }
                                    tracing::info!(
                                        box_id = %box_id,
                                        reason = %reason,
                                        has_checkpoint,
                                        is_uncommitted_app_restore,
                                        "Reaped live jailed box cgroup after shim exit during recovery"
                                    );
                                }
                                Err(reap_error) => {
                                    state.set_status(BoxStatus::Paused);
                                    state.set_pid(None);
                                    state.started_at = None;
                                    state.pending_memory_restore = false;
                                    state.pending_memory_restore_guest_rootfs = None;
                                    if state.status != original_status
                                        || state.pid != original_pid
                                        || state.started_at != original_started_at
                                        || state.lock_id != original_lock_id
                                        || state.pending_memory_restore
                                            != original_pending_memory_restore
                                    {
                                        self.box_manager.save_box(&box_id, &state)?;
                                    }
                                    tracing::warn!(
                                        box_id = %box_id,
                                        reason = %reason,
                                        error = %reap_error,
                                        "Failed to reap live jailed box cgroup after shim exit; \
                                         fencing as Paused without retiring checkpoint"
                                    );
                                }
                            }
                            return Ok(None);
                        }
                        Err(error) => {
                            if state.lock_id != original_lock_id {
                                self.box_manager.save_box(&box_id, &state)?;
                            }
                            tracing::error!(
                                box_id = %box_id,
                                error = %error,
                                "Failed to verify jailed box cgroup during recovery; \
                                 refusing to mutate state or delete checkpoint"
                            );
                            return Ok(None);
                        }
                    }
                }
                let restore_not_spawned = state.pending_memory_restore
                    && matches!(state.status, BoxStatus::Configured | BoxStatus::Failed);

                if had_stale_exit && crate::vmm::ExitInfo::from_file(&exit_path).is_some() {
                    // Shim crashed in a prior lifecycle. Surface as
                    // Failed with the crash report; the exit file
                    // stays as the failure artifact (active slot).
                    let report = crate::litebox::CrashReport::from_exit_file(
                        &exit_path,
                        &box_layout.console_output_path(),
                        &box_layout.stderr_file_path(),
                        box_id.as_str(),
                        None,
                    );
                    state.mark_failed(&report.client_message);
                    if !restore_not_spawned {
                        retire_checkpoint = true;
                    }
                    tracing::error!(
                        box_id = %box_id,
                        "Box crashed in a prior lifecycle:\n{}",
                        report.operator_report
                    );
                    tracing::warn!(
                        box_id = %box_id,
                        "Box crashed; marked Failed with crash report"
                    );
                } else if state.status == BoxStatus::Running {
                    // A Running box whose shim is gone: the guest powered
                    // off because its main command exited (docker
                    // semantics), and no live watcher was around to see it
                    // — this process was not running at the time. Take the
                    // exit code from the record the guest left behind.
                    //
                    // App-snapshot restored boxes persist their active container id in
                    // BoxState.container_id; cold-booted boxes fall back to config.
                    if is_uncommitted_app_restore {
                        settle_uncommitted_app_restore_failed(
                            &mut state,
                            "uncommitted app snapshot restore exited before commit",
                        );
                        remove_uncommitted_app_disk = true;
                        retire_checkpoint = true;
                    } else {
                        let exit_file = box_layout.container_exit_file(
                            state
                                .container_id
                                .as_ref()
                                .map_or(config.container.id.as_str(), ContainerID::as_str),
                        );
                        record_main_command_exit(&mut state, &exit_file);
                        retire_checkpoint = true;
                    }
                    tracing::warn!(
                        box_id = %box_id,
                        exit_code = ?state.exit_code,
                        is_uncommitted_app_restore,
                        "Shim not verifiable (file missing, process dead, or PID reuse); \
                         settling box during recovery"
                    );
                } else if !restore_not_spawned
                    && (has_checkpoint
                        || had_pid_file
                        || state.status != BoxStatus::Configured
                        || state.pending_app_restore)
                {
                    retire_checkpoint = true;
                    if is_uncommitted_app_restore {
                        settle_uncommitted_app_restore_failed(
                            &mut state,
                            "uncommitted app snapshot restore cleared during recovery",
                        );
                        remove_uncommitted_app_disk = true;
                    } else {
                        match state.status {
                            BoxStatus::Configured | BoxStatus::Paused | BoxStatus::Stopping => {
                                state.mark_stop();
                            }
                            _ if state.pid.is_some() => {
                                state.set_pid(None);
                            }
                            _ => {}
                        }
                    }
                }
            }
        }

        if retire_checkpoint {
            state.pending_memory_restore = false;
            state.pending_memory_restore_guest_rootfs = None;
            if is_uncommitted_app_restore {
                state.container_id = None;
                state.rootfs_initialized = Some(false);
                state.resolved_image = None;
                remove_uncommitted_app_disk = true;
            }
            state.pending_app_restore = false;
        }
        // Save updated state to database before removing checkpoint evidence.
        if state.status != original_status
            || state.pid != original_pid
            || state.lock_id != original_lock_id
            || state.pending_memory_restore != original_pending_memory_restore
            || state.pending_app_restore != original_pending_app_restore
        {
            self.box_manager.save_box(&box_id, &state)?;
        }
        if retire_checkpoint && has_checkpoint {
            clear_aborted_checkpoint(&box_id, &checkpoint_dir);
        }
        if remove_uncommitted_app_disk {
            remove_uncommitted_app_restore_disk(&box_id, &box_layout);
        }
        if shim.is_none() && had_pid_file {
            let _ = std::fs::remove_file(&pid_path);
        }
        if let Some(shim) = shim {
            let (bx, _) = self.get_or_create_box_impl(config, state);
            Ok(Some((bx, shim)))
        } else {
            Ok(None)
        }
    }

    /// Scan filesystem for orphaned box directories and remove them.
    ///
    /// Orphaned directories are those that exist in ~/.boxlite/boxes/
    /// but have no corresponding record in the database. This can occur when:
    /// - Box creation succeeded but database persist failed
    /// - Process crashed after directory creation but before DB insert
    /// - Old boxes from before persistence was implemented
    fn cleanup_orphaned_directories(&self) -> BoxliteResult<()> {
        use std::collections::HashSet;

        let boxes_dir = self.layout.boxes_dir();
        if !boxes_dir.exists() {
            return Ok(());
        }

        // Scan filesystem for box directories
        let fs_box_ids: HashSet<String> = match std::fs::read_dir(&boxes_dir) {
            Ok(entries) => entries
                .filter_map(|entry| entry.ok())
                .filter(|entry| entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false))
                .filter_map(|entry| entry.file_name().to_str().map(String::from))
                .collect(),
            Err(e) => {
                tracing::warn!(
                    path = %boxes_dir.display(),
                    error = %e,
                    "Failed to scan boxes directory for orphans"
                );
                return Ok(()); // Non-fatal, continue with recovery
            }
        };

        if fs_box_ids.is_empty() {
            return Ok(());
        }

        // Load all box IDs from database
        let db_box_ids: HashSet<String> = self
            .box_manager
            .all_box_configs()?
            .into_iter()
            .map(|cfg| cfg.id.to_string())
            .collect();

        // Find orphaned directories (exist on filesystem but not in DB)
        let orphaned: Vec<_> = fs_box_ids.difference(&db_box_ids).collect();

        if orphaned.is_empty() {
            return Ok(());
        }

        tracing::info!(
            count = orphaned.len(),
            "Found orphaned box directories (no DB record)"
        );

        for orphan_id in orphaned {
            let orphan_dir = boxes_dir.join(orphan_id);
            if !matches!(
                crate::util::PidFileReader::at(orphan_dir.join("shim.pid")).inspect_for_pid(None),
                crate::util::PausedShimState::Exited
            ) {
                tracing::error!(
                    box_id = %orphan_id,
                    path = %orphan_dir.display(),
                    "Skipping orphaned directory removal because a live shim is recorded"
                );
                continue;
            }
            let referenced = match self
                .base_disk_mgr
                .external_backing_paths(&boxes_dir, &orphan_dir)
            {
                Ok(paths) => paths,
                Err(error) => {
                    tracing::warn!(box_id = %orphan_id, %error, "Keeping orphan directory after incomplete disk inspection");
                    continue;
                }
            };
            // A crash may have removed the box record before its references
            // and active disk. Do not unlink a disk used by another chain.
            let container = orphan_dir
                .join("disks")
                .join(crate::disk::constants::filenames::CONTAINER_DISK);
            if let Ok(path) = container.canonicalize()
                && !referenced.contains(&path)
                && let Err(error) = std::fs::remove_file(&container)
            {
                tracing::warn!(box_id = %orphan_id, %error, "Keeping orphan after disk removal failed");
                continue;
            }
            let store = self.base_disk_mgr.store();
            let mut affected = match store.remove_all_refs_for_box(orphan_id) {
                Ok(ids) => ids,
                Err(error) => {
                    tracing::warn!(box_id = %orphan_id, %error, "Keeping orphan after reference cleanup failed");
                    continue;
                }
            };
            match store.list_by_box(
                orphan_id,
                Some(crate::disk::base_disk::BaseDiskKind::CloneBase),
            ) {
                Ok(bases) => affected.extend(bases.into_iter().map(|base| base.id().clone())),
                Err(error) => {
                    tracing::warn!(box_id = %orphan_id, %error, "Keeping orphan after base lookup failed");
                    continue;
                }
            }
            self.cleanup_box_storage_exclusive(orphan_id, &orphan_dir, &affected);
            if orphan_dir.exists() {
                continue;
            }
            tracing::warn!(
                box_id = %orphan_id,
                path = %orphan_dir.display(),
                "Removing orphaned box directory (no database record)"
            );

            crate::net::socket_path::BoxSockets::new(
                orphan_id.clone(),
                orphan_dir.join(crate::runtime::layout::dirs::SOCKETS_DIR),
            )
            .remove();
        }

        Ok(())
    }

    // ========================================================================
    // INTERNAL - BOX IMPL CACHE
    // ========================================================================

    fn get_or_create_box_impl_locked(
        self: &Arc<Self>,
        sync: &mut SynchronizedState,
        config: BoxConfig,
        state: BoxState,
    ) -> (SharedBoxImpl, bool) {
        use crate::litebox::box_impl::BoxImpl;

        let box_id = config.id.clone();
        let box_name = config.name.clone();

        // Check by name first (if provided) - prevents duplicate names
        if let Some(ref name) = box_name
            && let Some(weak) = sync.active_boxes_by_name.get(name)
        {
            if let Some(strong) = weak.upgrade() {
                tracing::trace!(name = %name, "Reusing cached BoxImpl by name");
                return (strong, false);
            }
            // Dead weak ref, clean it up
            sync.active_boxes_by_name.remove(name);
        }

        // Check by ID
        if let Some(weak) = sync.active_boxes_by_id.get(&box_id) {
            if let Some(strong) = weak.upgrade() {
                tracing::trace!(box_id = %box_id, "Reusing cached BoxImpl by ID");
                return (strong, false);
            }
            // Dead weak ref, clean it up
            sync.active_boxes_by_id.remove(&box_id);
        }

        // Create new BoxImpl and cache in both maps
        // Pass a child token so box can be cancelled independently or via runtime shutdown
        let box_token = self.shutdown_token.child_token();
        let exec_token = sync
            .box_exec_tokens
            .entry(box_id.clone())
            .or_insert_with(|| self.shutdown_token.child_token())
            .child_token();
        let box_impl = Arc::new(
            BoxImpl::new(config, state, Arc::clone(self), box_token)
                .with_exec_shutdown_token(exec_token),
        );
        let weak = Arc::downgrade(&box_impl);

        sync.active_boxes_by_id.insert(box_id.clone(), weak.clone());
        if let Some(name) = box_name {
            sync.active_boxes_by_name.insert(name.clone(), weak);
            tracing::trace!(box_id = %box_id, name = %name, "Created and cached new BoxImpl");
        } else {
            tracing::trace!(box_id = %box_id, "Created and cached new BoxImpl (unnamed)");
        }

        (box_impl, true)
    }

    /// Get existing BoxImpl from cache or create new one.
    ///
    /// Returns `(SharedBoxImpl, inserted)` where `inserted` is true if a new BoxImpl
    /// was created, false if an existing one was returned.
    ///
    /// Checks both by name (if provided) and by ID. This prevents duplicate names
    /// even for boxes not yet persisted to database.
    fn get_or_create_box_impl(
        self: &Arc<Self>,
        config: BoxConfig,
        state: BoxState,
    ) -> (SharedBoxImpl, bool) {
        let mut sync = self.sync_state.write().unwrap();
        self.get_or_create_box_impl_locked(&mut sync, config, state)
    }

    /// Get existing BoxImpl from cache or create new one only when `removal_epoch`
    /// matches `expected_epoch`.
    ///
    /// Returns `None` if a box removal finished since the caller's DB lookup.
    fn try_get_or_create_box_impl_if_epoch(
        self: &Arc<Self>,
        config: BoxConfig,
        state: BoxState,
        expected_epoch: u64,
    ) -> Option<(SharedBoxImpl, bool)> {
        let mut sync = self.sync_state.write().unwrap();
        let delta = sync.removal_epoch.wrapping_sub(expected_epoch);
        if delta != 0 {
            if delta > sync.recent_removals.len() as u64 {
                return None;
            }
            if sync
                .recent_removals
                .iter()
                .rev()
                .take(delta as usize)
                .any(|(_, removed_id)| removed_id == &config.id)
            {
                return None;
            }
        }
        Some(self.get_or_create_box_impl_locked(&mut sync, config, state))
    }

    /// Remove BoxImpl from cache.
    ///
    /// Called when box is stopped or removed. Existing handles become stale;
    /// new handles from runtime.get() will get a fresh BoxImpl.
    pub(crate) fn invalidate_box_impl(&self, box_id: &BoxID, box_name: Option<&str>) {
        let mut sync = self.sync_state.write().unwrap();
        sync.active_boxes_by_id.remove(box_id);
        if let Some(name) = box_name {
            sync.active_boxes_by_name.remove(name);
        }
        tracing::trace!(box_id = %box_id, name = ?box_name, "Invalidated BoxImpl cache");
    }

    /// Invalidate cached `BoxImpl` entries and remove the box's execution shutdown token
    /// under a single `sync_state` write lock, cancelling the token after releasing the lock
    /// when `cancel` is true.
    pub(crate) fn finish_removed_box_state(
        &self,
        box_id: &BoxID,
        box_name: Option<&str>,
        cancel: bool,
    ) {
        let token = {
            let mut sync = self.sync_state.write().unwrap();
            sync.active_boxes_by_id.remove(box_id);
            if let Some(name) = box_name {
                sync.active_boxes_by_name.remove(name);
            }
            let removal_epoch = sync.removal_epoch.wrapping_add(1);
            sync.removal_epoch = removal_epoch;
            if sync.recent_removals.len() == MAX_RECENT_REMOVALS {
                sync.recent_removals.pop_front();
            }
            sync.recent_removals
                .push_back((removal_epoch, box_id.clone()));
            sync.box_exec_tokens.remove(box_id)
        };
        tracing::trace!(box_id = %box_id, name = ?box_name, "Invalidated BoxImpl cache");
        if cancel && let Some(token) = token {
            token.cancel();
        }
    }

    /// Acquire coordination lock for multi-step atomic operations.
    ///
    /// Use this when you need atomicity across multiple operations on
    /// box_manager or image_manager.
    #[allow(unused)]
    pub(crate) fn acquire_write(
        &self,
    ) -> BoxliteResult<std::sync::RwLockWriteGuard<'_, SynchronizedState>> {
        self.sync_state
            .write()
            .map_err(|e| BoxliteError::Internal(format!("Coordination lock poisoned: {}", e)))
    }
}

/// Find boxes that depend on bases created from this box.
///
/// Uses the `base_disk_ref` table: looks up bases where `source_box_id` matches,
/// then finds other boxes that reference those bases.
///
/// Used to prevent removing a box that other boxes depend on (COW clones).
fn find_boxes_depending_on(runtime: &RuntimeImpl, box_id: &str) -> BoxliteResult<Vec<String>> {
    use std::collections::HashSet;

    let bases = runtime.base_disk_mgr.store().list_by_box(box_id, None)?;

    let mut dependents = HashSet::new();
    for base in &bases {
        for dep_box_id in runtime.base_disk_mgr.store().dependent_boxes(base.id())? {
            if dep_box_id != box_id {
                dependents.insert(dep_box_id);
            }
        }
    }
    Ok(dependents.into_iter().collect())
}

/// Reject qcow2 disks that contain backing file references.
///
/// Imported disks must be standalone — a backing reference could point to
/// arbitrary host files (e.g. /etc/shadow) and leak their contents.
impl std::fmt::Debug for RuntimeImpl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeInner")
            .field("home_dir", &self.layout.home_dir())
            .finish()
    }
}

// ============================================================================
// LocalRuntime — RuntimeBackend adapter for local VM execution
// ============================================================================

/// Adapter bridging `RuntimeImpl` (Arc-receiver methods) to `RuntimeBackend` trait.
///
/// `RuntimeImpl` methods use `self: &Arc<Self>` for back-references from `BoxImpl`.
/// Trait methods use `&self`. This newtype holds the Arc as a field to bridge the gap.
pub(crate) struct LocalRuntime(pub(crate) SharedRuntimeImpl);

fn reject_local_unsupported_options(options: &BoxOptions) -> BoxliteResult<()> {
    // Local runtimes support auto_delete as a remove-on-stop policy, but AutoStop
    // needs a sweeper that the local runtime does not have, so it stays REST-only.
    if options.auto_stop.is_some_and(|seconds| seconds > 0) {
        return Err(BoxliteError::Unsupported(
            "AutoStop is only supported by REST runtimes".into(),
        ));
    }

    Ok(())
}

pub(crate) async fn sanitize_local_options(
    features: &ExperimentalFeatures,
    options: BoxOptions,
) -> BoxliteResult<BoxOptions> {
    reject_local_unsupported_options(&options)?;
    features.require_for_options(&options)?;
    tokio::task::spawn_blocking(move || {
        let mut options = options;
        options.sanitize()?;
        Ok(options)
    })
    .await
    .map_err(|error| {
        BoxliteError::Internal(format!(
            "failed to join box option validation task: {error}"
        ))
    })?
}

#[async_trait::async_trait]
impl super::backend::RuntimeBackend for LocalRuntime {
    async fn create(
        &self,
        options: crate::CreateBoxOptions,
        name: Option<String>,
    ) -> BoxliteResult<LiteBox> {
        let options =
            sanitize_local_options(&self.0.experimental_features, options.try_into()?).await?;
        self.0.create(options, name).await
    }

    #[cfg(feature = "runner-internal")]
    async fn create_for_runner(
        &self,
        options: crate::CreateBoxOptions,
        name: Option<String>,
        key: String,
    ) -> BoxliteResult<LiteBox> {
        self.0.ensure_app_snapshots_prepared().await;
        let options =
            sanitize_local_options(&self.0.experimental_features, options.try_into()?).await?;
        let (bx, _) = self
            .0
            .create_inner(options, name, false, Some(key), |_| std::future::ready(()))
            .await?;
        Ok(bx)
    }

    async fn get_or_create(
        &self,
        options: crate::CreateBoxOptions,
        name: Option<String>,
    ) -> BoxliteResult<(LiteBox, bool)> {
        let options =
            sanitize_local_options(&self.0.experimental_features, options.try_into()?).await?;
        self.0.get_or_create(options, name).await
    }

    async fn get(&self, id_or_name: &str) -> BoxliteResult<Option<LiteBox>> {
        self.0.get(id_or_name).await
    }

    async fn get_info(&self, id_or_name: &str) -> BoxliteResult<Option<BoxInfo>> {
        self.0.get_info(id_or_name).await
    }

    async fn list_info(&self) -> BoxliteResult<Vec<BoxInfo>> {
        self.0.list_info().await
    }

    async fn exists(&self, id_or_name: &str) -> BoxliteResult<bool> {
        self.0.exists(id_or_name).await
    }

    async fn metrics(&self) -> BoxliteResult<RuntimeMetrics> {
        Ok(self.0.metrics().await)
    }

    async fn remove(&self, id_or_name: &str, force: bool) -> BoxliteResult<()> {
        self.0.remove(id_or_name, force)
    }

    async fn shutdown(&self, timeout: Option<i32>) -> BoxliteResult<()> {
        self.0.shutdown(timeout).await
    }

    async fn import_box(
        &self,
        archive: BoxArchive,
        name: Option<String>,
    ) -> BoxliteResult<LiteBox> {
        self.0.import_box(archive, name).await
    }

    fn shutdown_sync(&self) {
        self.0.shutdown_sync();
    }
}

// Image operations (separate from RuntimeBackend)
#[async_trait::async_trait]
impl super::images::ImageBackend for LocalRuntime {
    async fn pull_image(&self, image_ref: &str) -> BoxliteResult<crate::images::ImageObject> {
        if self.0.shutdown_token.is_cancelled() {
            return Err(BoxliteError::Stopped(
                "Cannot pull image: runtime has been shut down".into(),
            ));
        }
        self.0.image_manager.pull(image_ref).await
    }

    async fn list_images(&self) -> BoxliteResult<Vec<crate::runtime::types::ImageInfo>> {
        if self.0.shutdown_token.is_cancelled() {
            return Err(BoxliteError::Stopped(
                "Cannot list images: runtime has been shut down".into(),
            ));
        }
        self.0.image_manager.list().await
    }

    async fn get_image(&self, name: &str) -> BoxliteResult<crate::runtime::types::ImageDetail> {
        if self.0.shutdown_token.is_cancelled() {
            return Err(BoxliteError::Stopped(
                "Cannot read images: runtime has been shut down".into(),
            ));
        }
        self.0.image_manager.get(name).await
    }

    async fn remove_image(&self, name: &str) -> BoxliteResult<()> {
        if self.0.shutdown_token.is_cancelled() {
            return Err(BoxliteError::Stopped(
                "Cannot remove images: runtime has been shut down".into(),
            ));
        }
        self.0.image_manager.remove(name).await
    }

    async fn image_usage(&self) -> BoxliteResult<crate::runtime::types::ImageUsage> {
        Err(BoxliteError::Unsupported(
            "image usage counts a server's catalog against its limit; \
             an embedded runtime has a local cache with no limit"
                .into(),
        ))
    }

    async fn create_alias(
        &self,
        _name: &str,
        _alias: &str,
        _digest: &str,
    ) -> BoxliteResult<crate::runtime::types::ImageDetail> {
        Err(BoxliteError::Unsupported(
            "creating an alias requires a server's catalog; an embedded runtime has a \
             local cache, which resolves a tag afresh for each new box"
                .into(),
        ))
    }
    async fn delete_alias(&self, _name: &str, _alias: &str) -> BoxliteResult<()> {
        Err(BoxliteError::Unsupported(
            "alias deletion requires a server catalog".into(),
        ))
    }
}

// Named-volume operations (separate from RuntimeBackend).
// Each volume action performs filesystem work on a blocking thread while
// retaining an async shutdown check on the caller thread.
#[async_trait::async_trait]
impl super::volumes::VolumeBackend for LocalRuntime {
    async fn create_volume(
        &self,
        options: super::volumes::VolumeOptions<'_>,
    ) -> BoxliteResult<crate::volumes::VolumeInfo> {
        if let Some(backend) = options.storage_backend {
            return Err(BoxliteError::Unsupported(format!(
                "storage_backend ({backend}) is only supported by remote runtimes"
            )));
        }
        if self.0.shutdown_token.is_cancelled() {
            return Err(BoxliteError::Stopped(
                "Cannot create volume: runtime is shut down".into(),
            ));
        }
        let store = self.0.local_volume_store.clone();
        let name = options.name.map(str::to_owned);
        tokio::task::spawn_blocking(move || store.create(name.as_deref()))
            .await
            .map_err(|error| {
                BoxliteError::Internal(format!("volume create task failed: {error}"))
            })?
    }

    async fn list_volumes(&self) -> BoxliteResult<Vec<crate::volumes::VolumeInfo>> {
        if self.0.shutdown_token.is_cancelled() {
            return Err(BoxliteError::Stopped(
                "Cannot list volumes: runtime is shut down".into(),
            ));
        }
        let store = self.0.local_volume_store.clone();
        tokio::task::spawn_blocking(move || store.list())
            .await
            .map_err(|error| BoxliteError::Internal(format!("volume list task failed: {error}")))?
    }

    async fn get_volume(&self, id: &str) -> BoxliteResult<crate::volumes::VolumeInfo> {
        if self.0.shutdown_token.is_cancelled() {
            return Err(BoxliteError::Stopped(
                "Cannot get volume: runtime is shut down".into(),
            ));
        }
        let store = self.0.local_volume_store.clone();
        let id = id.to_owned();
        tokio::task::spawn_blocking(move || store.get(&id))
            .await
            .map_err(|error| BoxliteError::Internal(format!("volume get task failed: {error}")))?
    }

    async fn remove_volume(&self, id: &str, force: bool) -> BoxliteResult<()> {
        if self.0.shutdown_token.is_cancelled() {
            return Err(BoxliteError::Stopped(
                "Cannot remove volume: runtime is shut down".into(),
            ));
        }
        let store = self.0.local_volume_store.clone();
        let id = id.to_owned();
        tokio::task::spawn_blocking(move || store.remove(&id, force))
            .await
            .map_err(|error| {
                BoxliteError::Internal(format!("volume remove task failed: {error}"))
            })?
    }
}

// ============================================================================
// Drop — Safety net for non-default runtimes
// ============================================================================

impl Drop for RuntimeImpl {
    fn drop(&mut self) {
        // The synchronous path also retries cleanup deferred by a busy box.
        // shutdown_sync_inner(false) skips waiting on pending rollbacks because
        // Arc<RuntimeImpl> has already reached zero; waiting here could
        // self-deadlock if CleanupPayload drops RuntimeImpl before
        // PendingRollbackGuard.
        self.shutdown_sync_inner(false);
        self.watchers.runtime_dropped.cancel();
    }
}

// ============================================================================
// TESTS
// ============================================================================

#[cfg(test)]
mod tests {
    mod vm_cleanup;
    mod watcher_recovery;

    use super::*;
    use crate::experimental::custom_kernel::KernelOptions;
    use crate::litebox::config::{BoxConfig, ContainerRuntimeConfig};
    use crate::runtime::backend::RuntimeBackend;
    use crate::runtime::images::ImageBackend;
    use crate::runtime::options::{RootfsSpec, VolumeSpec};
    use crate::runtime::volumes::{VolumeBackend, VolumeOptions};
    use crate::vmm::guest_binary::GuestBinary;
    use tempfile::TempDir;

    /// `IMAGE_DISK_GUEST_BINARY_HEADROOM_BYTES` must stay ahead of the real
    /// embedded `boxlite-guest` binary — silently falling behind would
    /// reintroduce the exact "Could not allocate block in ext2 filesystem"
    /// failure this constant exists to prevent, undetected until a real box
    /// tried to boot. Skipped when the guest binary isn't assembled (no
    /// `make guest`/`make runtime:debug`).
    #[test]
    fn guest_binary_fits_in_image_disk_headroom() {
        let Ok(guest) = GuestBinary::get() else {
            eprintln!("skipping: boxlite-guest not found (run `make guest`)");
            return;
        };
        let guest_len = std::fs::metadata(guest.path())
            .expect("stat resolved guest binary")
            .len();
        assert!(
            guest_len < IMAGE_DISK_GUEST_BINARY_HEADROOM_BYTES,
            "guest binary is {} MiB, headroom budget is only {} MiB -- bump \
             IMAGE_DISK_GUEST_BINARY_HEADROOM_BYTES",
            guest_len / (1024 * 1024),
            IMAGE_DISK_GUEST_BINARY_HEADROOM_BYTES / (1024 * 1024)
        );
    }

    #[tokio::test]
    async fn local_runtime_rejects_explicit_lifecycle_policy() {
        let features = ExperimentalFeatures::default();
        let mut options = BoxOptions::default();
        assert!(
            sanitize_local_options(&features, options.clone())
                .await
                .is_ok()
        );

        options.auto_stop = Some(0);
        assert!(
            sanitize_local_options(&features, options.clone())
                .await
                .is_ok()
        );

        options.auto_stop = Some(1);
        assert!(matches!(
            sanitize_local_options(&features, options.clone()).await,
            Err(BoxliteError::Unsupported(_))
        ));
        options.auto_stop = None;
        options.auto_delete = Some(3600);
        assert!(sanitize_local_options(&features, options).await.is_ok());
    }

    #[tokio::test]
    async fn local_runtime_sanitizes_managed_mounts_but_rejects_mixed_mount_lists() {
        use crate::runtime::options::{MountSpec, VolumeSpec};

        let features = ExperimentalFeatures::default();
        let host_bind = BoxOptions {
            volumes: vec![VolumeSpec::bind_mount("/tmp/data", "/data")],
            ..Default::default()
        };
        assert!(sanitize_local_options(&features, host_bind).await.is_ok());

        let managed = BoxOptions {
            volumes: vec![VolumeSpec::managed_volume("my-data", "/data")],
            ..Default::default()
        };
        assert!(sanitize_local_options(&features, managed).await.is_ok());
        let typed = BoxOptions {
            mounts: vec![MountSpec::volume_mount("my-data", "/data")],
            ..Default::default()
        };
        assert!(sanitize_local_options(&features, typed).await.is_ok());

        let mixed = BoxOptions {
            volumes: vec![VolumeSpec::managed_volume("my-data", "/data")],
            mounts: vec![MountSpec::volume_mount("my-data", "/data")],
            ..Default::default()
        };
        let error = sanitize_local_options(&features, mixed)
            .await
            .expect_err("non-empty volumes and mounts must be rejected");
        assert!(
            matches!(error, BoxliteError::InvalidArgument(_)),
            "{error:?}"
        );
    }

    /// The bundled guest kernel brings up at most `MAX_CPUS` vCPUs. Without
    /// this guard a larger request boots anyway and the guest silently runs
    /// on fewer CPUs than the box reports.
    #[tokio::test]
    async fn create_rejects_cpus_outside_guest_kernel_range() {
        let (runtime, _dir) = create_test_runtime();
        let local = LocalRuntime(Arc::clone(&runtime));
        for cpus in [0.0, 0.124, 17.0, 24.0] {
            let name = format!("cpus-{cpus}");
            let options = BoxOptions {
                cpus: Some(cpus),
                ..Default::default()
            };
            let error = RuntimeBackend::create(&local, options.into_entries(), Some(name.clone()))
                .await
                .err()
                .expect("cpus outside 0.125..=16 must be rejected at create");

            assert!(
                matches!(error, BoxliteError::InvalidArgument(_)),
                "{error:?}"
            );
            let message = error.to_string();
            assert!(message.contains("cpus"), "{message}");
            if cpus > 16.0 {
                assert!(message.contains("16"), "{message}");
            }
            assert!(
                runtime.box_manager.lookup_box(&name).unwrap().is_none(),
                "a rejected create must not persist a box"
            );
        }

        for cpus in [None, Some(1.0), Some(16.0)] {
            let options = BoxOptions {
                cpus,
                ..Default::default()
            };
            RuntimeBackend::create(&local, options.into_entries(), None)
                .await
                .unwrap_or_else(|error| panic!("cpus {cpus:?} must be accepted: {error}"));
        }
    }

    fn seed_box_with_c4_prefix(runtime: &RuntimeImpl) {
        let id = BoxID::parse("c4abcdefghij").unwrap();
        let config = BoxConfig {
            box_home: runtime.layout.boxes_dir().join(id.as_str()),
            id,
            name: None,
            created_at: Utc::now(),
            container: ContainerRuntimeConfig {
                id: ContainerID::parse(&"a".repeat(ContainerID::FULL_LENGTH)).unwrap(),
            },
            options: BoxOptions::default(),
            engine_kind: Default::default(),
        };
        runtime
            .box_manager
            .add_box(&config, &BoxState::new())
            .unwrap();
    }

    #[tokio::test]
    async fn get_or_create_allows_name_matching_id_prefix() {
        let (runtime, _dir) = create_test_runtime();
        seed_box_with_c4_prefix(&runtime);
        let (named, created) = runtime
            .get_or_create(BoxOptions::default(), Some("c4".into()))
            .await
            .unwrap();
        assert!(created, "adopted ID {} by prefix", named.id());
        assert_eq!(named.name(), Some("c4"));

        let (reused, created) = runtime
            .get_or_create(BoxOptions::default(), Some("c4".into()))
            .await
            .unwrap();
        assert!(!created);
        assert_eq!(reused.id(), named.id());
        assert!(matches!(
            runtime.create(BoxOptions::default(), Some("c4".into())).await,
            Err(BoxliteError::InvalidArgument(message)) if message == "box with name 'c4' already exists"
        ));
    }

    #[tokio::test]
    async fn get_or_create_preserves_persist_error_for_name_matching_id_prefix() {
        let (runtime, _dir) = create_test_runtime();
        seed_box_with_c4_prefix(&runtime);
        let options = BoxOptions {
            volumes: vec![VolumeSpec::managed_volume("missing", "/data")],
            ..Default::default()
        };
        let error = runtime
            .get_or_create(options, Some("c4".into()))
            .await
            .err()
            .expect("ID prefix adoption hid a missing volume");
        assert!(matches!(error, BoxliteError::NotFound(message) if message == "volume missing"));
    }

    /// Reuse ignores general options, cpus included. A box persisted with more
    /// vCPUs than the guest kernel supports (created before the ceiling) must
    /// still be returned by `get_or_create`, while a new one is refused.
    #[tokio::test]
    async fn get_or_create_reuses_existing_box_beyond_guest_kernel_cpus() {
        let (runtime, _dir) = create_test_runtime();
        let mut config = test_box_config_in_layout(false, &runtime);
        config.name = Some("legacy".to_string());
        config.options.cpus = Some(24.0);
        runtime
            .box_manager
            .add_box(&config, &BoxState::new())
            .unwrap();
        let local = LocalRuntime(Arc::clone(&runtime));
        let request = || BoxOptions {
            cpus: Some(24.0),
            ..Default::default()
        };

        let (_, created) = RuntimeBackend::get_or_create(
            &local,
            request().into_entries(),
            Some("legacy".to_string()),
        )
        .await
        .expect("an existing box is reused whatever cpus it was created with");
        assert!(!created);

        let error = RuntimeBackend::get_or_create(
            &local,
            request().into_entries(),
            Some("fresh".to_string()),
        )
        .await
        .err()
        .expect("a new box beyond the guest kernel's vCPUs must be rejected");
        assert!(
            matches!(error, BoxliteError::InvalidArgument(_)),
            "{error:?}"
        );
    }

    /// A custom kernel may be built with a larger `CONFIG_NR_CPUS`, so the
    /// bundled kernel's ceiling must not apply to it.
    #[tokio::test]
    async fn custom_kernel_is_not_bound_by_bundled_kernel_cpu_limit() {
        let (runtime, _dir) = create_test_runtime();
        let mut options = BoxOptions {
            cpus: Some(24.0),
            ..Default::default()
        };
        options.advanced.kernel = Some(KernelOptions::new("/custom/vmlinux"));

        runtime
            .create(options, None)
            .await
            .expect("a custom kernel sets its own vCPU ceiling");
    }

    #[tokio::test]
    async fn local_runtime_sanitizes_typed_bind_mounts() {
        use crate::runtime::options::MountSpec;

        let options = BoxOptions {
            mounts: vec![MountSpec::bind_mount("/tmp/data", "/data")],
            ..Default::default()
        };
        sanitize_local_options(&ExperimentalFeatures::default(), options)
            .await
            .expect("typed bind mounts share the local resolution path");
    }

    #[test]
    fn options_compatibility_normalizes_capability_names() {
        let mut actual = test_box_config(false);
        actual
            .options
            .advanced
            .set_capabilities(Some(crate::ContainerCapabilities {
                add: vec!["NET_ADMIN".to_string(), "CAP_SYS_ADMIN".to_string()],
                ..Default::default()
            }))
            .unwrap();
        let mut requested_advanced = crate::AdvancedBoxOptions::default();
        requested_advanced
            .set_capabilities(Some(crate::ContainerCapabilities {
                add: vec!["sys_admin".to_string(), "CAP_NET_ADMIN".to_string()],
                ..Default::default()
            }))
            .unwrap();
        let requested = BoxOptions {
            advanced: requested_advanced,
            ..Default::default()
        };

        assert!(RuntimeImpl::check_options_compatibility(&requested, &actual).is_ok());
    }

    #[test]
    fn check_options_compatibility_rejects_non_privileged_request_reusing_a_privileged_box() {
        // A privileged box's effective capabilities are `add=["ALL"]` — the
        // same shape a non-privileged request can reach explicitly. Matching
        // only on effective capabilities would let this request silently
        // adopt the privileged box and inherit its cleared readonly paths
        // and writable /sys, even though it never asked for privileged mode.
        let mut actual = test_box_config(false);
        actual.options.advanced.privileged = true;

        let mut requested_advanced = crate::AdvancedBoxOptions::default();
        requested_advanced
            .set_capabilities(Some(crate::ContainerCapabilities {
                add: vec!["ALL".to_string()],
                ..Default::default()
            }))
            .unwrap();
        let requested = BoxOptions {
            advanced: requested_advanced,
            ..Default::default()
        };

        assert!(matches!(
            RuntimeImpl::check_options_compatibility(&requested, &actual),
            Err(BoxliteError::Unsupported(_))
        ));
    }

    #[test]
    fn check_options_compatibility_rejects_a_default_request_reusing_a_native_box() {
        // An unset engine means the default engine, so a native box cannot
        // satisfy it any more than a request that names Libkrun.
        let mut actual = test_box_config(false);
        actual.engine_kind = crate::vmm::VmmKind::Native;
        let requested = BoxOptions::default();

        match RuntimeImpl::check_options_compatibility(&requested, &actual) {
            Err(BoxliteError::Unsupported(message)) => {
                assert!(message.contains("Native"), "{message}");
                assert!(message.contains("Libkrun"), "{message}");
            }
            other => panic!("expected Unsupported, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn named_reuse_checks_current_outbound_policy_without_replacing_it() {
        use crate::{NetworkSpec, OutboundNetworkConfig};

        let (runtime, _dir) = create_test_runtime();
        let local = LocalRuntime(Arc::clone(&runtime));
        let mut config = test_box_config_in_layout(false, &runtime);
        config.name = Some("worker".into());
        let mut state = BoxState::new();
        state.outbound_policy = Some(OutboundNetworkConfig {
            mode: crate::NetworkMode::Enabled,
            deny_net: Some(vec!["blocked.example".into()]),
            ..Default::default()
        });
        runtime.box_manager.add_box(&config, &state).unwrap();
        let reuse = |allow_net, deny_net| {
            RuntimeBackend::get_or_create(
                &local,
                BoxOptions {
                    network: NetworkSpec::Enabled { allow_net },
                    deny_net,
                    ..Default::default()
                }
                .into_entries(),
                config.name.clone(),
            )
        };
        for (allow, deny) in [
            (vec![], Some(vec![])),
            (vec![], Some(vec!["other.example".into()])),
            (vec!["api.example:443".into()], None),
            (vec!["2001:db8::1".into()], None),
            ((0..11).map(|n| format!("host{n}.example")).collect(), None),
        ] {
            assert!(matches!(
                reuse(allow, deny).await,
                Err(BoxliteError::Unsupported(_))
            ));
        }
        for deny in [None, Some(vec![" blocked.example ".into()])] {
            let (bx, created) = reuse(vec![], deny).await.unwrap();
            assert!(!created);
            assert_eq!(bx.id(), &config.id);
        }
        let (_, saved) = runtime.box_manager.box_by_id(&config.id).unwrap().unwrap();
        assert_eq!(saved.outbound_policy, state.outbound_policy);
    }

    #[tokio::test]
    async fn get_or_create_rejects_incompatible_existing_options() {
        let (runtime, _dir) = create_test_runtime();
        let mut config = test_box_config_in_layout(false, &runtime);
        config.name = Some("existing".to_string());
        config
            .options
            .advanced
            .set_capabilities(Some(crate::ContainerCapabilities {
                drop: vec!["NET_RAW".to_string()],
                ..Default::default()
            }))
            .unwrap();
        runtime
            .box_manager
            .add_box(&config, &BoxState::new())
            .unwrap();

        let result = runtime
            .get_or_create(BoxOptions::default(), Some("existing".to_string()))
            .await;

        assert!(matches!(result, Err(BoxliteError::InvalidArgument(_))));
    }

    #[tokio::test]
    async fn local_option_validation_uses_injected_features() {
        let mut options = BoxOptions::default();
        options.advanced.kernel = Some(KernelOptions::new("/definitely/missing/vmlinux"));

        let disabled_error =
            sanitize_local_options(&ExperimentalFeatures::default(), options.clone())
                .await
                .expect_err("custom kernel must be disabled by default");
        assert!(
            disabled_error
                .to_string()
                .contains("BOXLITE_EXPERIMENTAL=custom-kernel")
        );

        let enabled = ExperimentalFeatures::parse("custom-kernel").unwrap();
        let validation_error = sanitize_local_options(&enabled, options)
            .await
            .expect_err("enabled feature should continue to kernel validation");
        assert!(
            validation_error
                .to_string()
                .contains("custom kernel must be a regular file")
        );
    }

    #[tokio::test]
    async fn nested_virtualization_validation_uses_injected_features() {
        let mut advanced = crate::runtime::advanced_options::AdvancedBoxOptions::default();
        advanced.nested_virtualization = true;
        let options = BoxOptions {
            advanced,
            ..Default::default()
        };

        let error = sanitize_local_options(&ExperimentalFeatures::default(), options.clone())
            .await
            .expect_err("nested virtualization must be disabled by default");
        assert!(
            error
                .to_string()
                .contains("BOXLITE_EXPERIMENTAL=nested-virtualization")
        );

        let enabled = ExperimentalFeatures::parse("nested-virtualization").unwrap();
        sanitize_local_options(&enabled, options).await.unwrap();
    }

    #[tokio::test]
    async fn privileged_options_do_not_require_experimental_features() {
        let mut advanced = crate::runtime::advanced_options::AdvancedBoxOptions::default();
        advanced.privileged = true;
        let options = BoxOptions {
            advanced,
            ..Default::default()
        };

        sanitize_local_options(&ExperimentalFeatures::default(), options)
            .await
            .expect("privileged mode should be available without an experimental opt-in");
    }

    /// Create a RuntimeImpl with isolated temp directory.
    pub(super) fn create_test_runtime() -> (SharedRuntimeImpl, TempDir) {
        let temp_dir = TempDir::new_in("/tmp").expect("Failed to create temp dir");
        let options = BoxliteOptions {
            home_dir: temp_dir.path().to_path_buf(),
            image_registries: vec![],
            ..Default::default()
        };
        let runtime = RuntimeImpl::new_for_test(options).expect("Failed to create runtime");
        (runtime, temp_dir)
    }

    const WORKSPACE: VolumeOptions<'static> = VolumeOptions {
        name: Some("workspace"),
        storage_backend: None,
    };

    #[tokio::test]
    async fn local_volume_crud_uses_canonical_ids_without_implicit_creation() {
        let (runtime, _dir) = create_test_runtime();
        let local = LocalRuntime(Arc::clone(&runtime));
        let missing_id = uuid::Uuid::new_v4().to_string();

        let error = local
            .get_volume(&missing_id)
            .await
            .expect_err("an unknown canonical id must be NotFound");
        assert!(matches!(error, BoxliteError::NotFound(_)), "{error:?}");

        let created = local
            .create_volume(WORKSPACE)
            .await
            .expect("create a local volume");
        assert_eq!(created.name, "workspace");
        assert_eq!(
            created.id,
            uuid::Uuid::parse_str(&created.id).unwrap().to_string()
        );
        assert_eq!(created.size_bytes, None);

        let error = local
            .create_volume(WORKSPACE)
            .await
            .expect_err("a duplicate name must be rejected");
        assert!(matches!(error, BoxliteError::AlreadyExists(_)), "{error:?}");

        let fetched = local
            .get_volume(&created.id)
            .await
            .expect("get by canonical id");
        assert_eq!(fetched.id, created.id);
        assert_eq!(fetched.name, created.name);
        assert_eq!(fetched.created_at, created.created_at);
        assert_eq!(local.list_volumes().await.unwrap().len(), 1);

        local
            .remove_volume(&created.id, false)
            .await
            .expect("remove");
        let error = local
            .get_volume(&created.id)
            .await
            .expect_err("the removed id must be NotFound");
        assert!(matches!(error, BoxliteError::NotFound(_)), "{error:?}");
        assert!(local.list_volumes().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn local_volume_remove_rejects_persisted_holders_even_with_force() {
        let (runtime, _dir) = create_test_runtime();
        let local = LocalRuntime(Arc::clone(&runtime));
        let volume = local.create_volume(WORKSPACE).await.unwrap();
        let box_id = BoxIDMint::mint();
        let config = BoxConfig {
            id: box_id.clone(),
            name: None,
            created_at: Utc::now(),
            container: ContainerRuntimeConfig {
                id: ContainerID::new(),
            },
            options: BoxOptions {
                volumes: vec![VolumeSpec::managed_volume(&volume.id, "/workspace")],
                auto_delete: Some(0),
                ..Default::default()
            },
            engine_kind: crate::vmm::VmmKind::Libkrun,
            box_home: runtime.layout.boxes_dir().join(box_id.as_str()),
        };
        runtime
            .box_manager
            .add_box(&config, &BoxState::new())
            .expect("seed a volume holder");

        for force in [false, true] {
            let error = local
                .remove_volume(&volume.id, force)
                .await
                .expect_err("a persisted box must prevent volume removal");
            assert!(matches!(error, BoxliteError::InvalidState(_)), "{error:?}");
            local.get_volume(&volume.id).await.expect("payload remains");
        }

        runtime.box_manager.remove_box(&box_id).unwrap();
        local
            .remove_volume(&volume.id, true)
            .await
            .expect("remove after holder deletion");
    }

    #[tokio::test]
    async fn local_box_create_persists_canonical_volume_id_and_rejects_duplicates() {
        let (runtime, _dir) = create_test_runtime();
        let local = LocalRuntime(Arc::clone(&runtime));
        let volume = local.create_volume(WORKSPACE).await.unwrap();
        let litebox = RuntimeBackend::create(
            &local,
            BoxOptions {
                volumes: vec![VolumeSpec::managed_volume("workspace", "/workspace")],
                auto_delete: Some(0),
                ..Default::default()
            }
            .into_entries(),
            None,
        )
        .await
        .expect("create a box from a volume name");
        let (config, _) = runtime
            .box_manager
            .box_by_id(litebox.id())
            .unwrap()
            .unwrap();
        assert_eq!(
            config.options.volumes[0].managed_volume.as_deref(),
            Some(volume.id.as_str())
        );
        assert!(config.options.volumes[0].host_path.is_empty());

        let before = runtime.box_manager.all_box_configs().unwrap().len();
        let error = RuntimeBackend::create(
            &local,
            BoxOptions {
                volumes: vec![
                    VolumeSpec::managed_volume(&volume.id, "/one"),
                    VolumeSpec::managed_volume("workspace", "/two"),
                ],
                auto_delete: Some(0),
                ..Default::default()
            }
            .into_entries(),
            None,
        )
        .await
        .err()
        .expect("aliases of one volume are still a duplicate mount");
        assert!(
            matches!(error, BoxliteError::InvalidArgument(_)),
            "{error:?}"
        );
        let typed_error = RuntimeBackend::create(
            &local,
            BoxOptions {
                mounts: vec![
                    crate::runtime::options::MountSpec::volume_mount(&volume.id, "/one"),
                    crate::runtime::options::MountSpec::volume_mount("workspace", "/two"),
                ],
                auto_delete: Some(0),
                ..Default::default()
            }
            .into_entries(),
            None,
        )
        .await
        .err()
        .expect("typed aliases of one volume are also duplicates");
        assert!(
            matches!(typed_error, BoxliteError::InvalidArgument(_)),
            "{typed_error:?}"
        );
        assert_eq!(runtime.box_manager.all_box_configs().unwrap().len(), before);
    }

    fn secret_without_hosts() -> crate::runtime::options::Secret {
        crate::runtime::options::Secret {
            name: "legacy".to_string(),
            hosts: vec![],
            placeholder: "<BOXLITE_SECRET:legacy>".to_string(),
            value: "real-value".to_string(),
            headers: Some(std::collections::BTreeMap::from([(
                "Authorization".into(),
                "Bearer {value}".into(),
            )])),
        }
    }

    /// A replayed create names a box that already exists. It must adopt that
    /// box even when the secrets it carries predate the create-time rules.
    #[tokio::test]
    async fn get_or_create_adopts_an_existing_box_despite_a_pre_rule_secret() {
        let (runtime, _dir) = create_test_runtime();
        let local = LocalRuntime(Arc::clone(&runtime));
        RuntimeBackend::create(
            &local,
            BoxOptions::default().into_entries(),
            Some("replayed".into()),
        )
        .await
        .expect("create a box without secrets");

        let options = BoxOptions {
            secrets: vec![secret_without_hosts()],
            ..Default::default()
        };
        let (_, created) =
            RuntimeBackend::get_or_create(&local, options.into_entries(), Some("replayed".into()))
                .await
                .expect("adopting an existing box must not validate the request's secrets");
        assert!(!created);
    }

    #[tokio::test]
    async fn create_rejects_a_new_box_with_a_secret_without_hosts() {
        let (runtime, _dir) = create_test_runtime();
        let local = LocalRuntime(Arc::clone(&runtime));
        let options = BoxOptions {
            secrets: vec![secret_without_hosts()],
            ..Default::default()
        };
        let error =
            RuntimeBackend::get_or_create(&local, options.into_entries(), Some("new-box".into()))
                .await
                .err()
                .expect("a new box must hold to the secret rules");
        assert!(
            matches!(error, BoxliteError::InvalidArgument(_)),
            "{error:?}"
        );
        assert!(!error.to_string().contains("real-value"), "{error}");
    }

    /// Create a minimal BoxConfig for testing.
    fn test_box_config(detach: bool) -> BoxConfig {
        BoxConfig {
            id: BoxIDMint::mint(),
            name: None,
            created_at: Utc::now(),
            container: ContainerRuntimeConfig {
                id: ContainerID::new(),
            },
            options: BoxOptions {
                rootfs: RootfsSpec::Image("alpine:latest".into()),
                detach,
                auto_delete: Some(0),
                ..Default::default()
            },
            engine_kind: crate::vmm::VmmKind::Libkrun,
            box_home: std::path::PathBuf::from("/tmp/test-box"),
        }
    }

    /// Create a BoxState with Running status and a given PID.
    pub(super) fn running_state(pid: u32) -> BoxState {
        let mut state = BoxState::new();
        state.status = BoxStatus::Running;
        state.pid = Some(pid);
        state
    }

    /// Spawn a dummy sleep process and return its PID.
    pub(super) fn spawn_dummy_process() -> (u32, std::process::Child) {
        let child = std::process::Command::new("sleep")
            .arg("300")
            .spawn()
            .expect("Failed to spawn dummy process");
        let pid = child.id();
        (pid, child)
    }

    pub(super) struct ChildGuard(pub(super) std::process::Child);

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Spawn a process that ignores SIGTERM (for force-kill testing).
    fn spawn_sigterm_ignoring_process() -> (u32, std::process::Child) {
        let child = std::process::Command::new("sh")
            .arg("-c")
            .arg("trap '' TERM; sleep 300")
            .spawn()
            .expect("Failed to spawn SIGTERM-ignoring process");
        let pid = child.id();
        // Wait for the trap to be installed
        std::thread::sleep(std::time::Duration::from_millis(200));
        (pid, child)
    }

    /// Create a BoxConfig whose box_home aligns with the runtime's layout.
    /// This is needed for tests that verify PID file operations.
    pub(super) fn test_box_config_in_layout(detach: bool, runtime: &RuntimeImpl) -> BoxConfig {
        let id = BoxIDMint::mint();
        let box_home = runtime.layout.boxes_dir().join(id.as_str());
        BoxConfig {
            id,
            name: None,
            created_at: Utc::now(),
            container: ContainerRuntimeConfig {
                id: ContainerID::new(),
            },
            options: BoxOptions {
                rootfs: RootfsSpec::Image("alpine:latest".into()),
                detach,
                auto_delete: Some(0),
                ..Default::default()
            },
            engine_kind: crate::vmm::VmmKind::Libkrun,
            box_home,
        }
    }

    #[tokio::test]
    async fn get_info_does_not_create_cached_box_handle() {
        let (runtime, _dir) = create_test_runtime();
        let config = test_box_config(false);
        let state = BoxState::new();
        runtime
            .box_manager
            .add_box(&config, &state)
            .expect("Failed to add box");

        let is_cached = || {
            runtime
                .sync_state
                .read()
                .unwrap()
                .active_boxes_by_id
                .contains_key(&config.id)
        };
        assert!(!is_cached());

        let info = runtime
            .get_info(config.id.as_str())
            .await
            .expect("Failed to query box info")
            .expect("Box info must exist");

        assert_eq!(info.id, config.id);
        assert!(!is_cached(), "metadata lookup must not cache a live handle");
    }

    #[tokio::test]
    async fn list_info_prefers_fresh_database_state_over_cached_box() {
        let (runtime, _dir) = create_test_runtime();
        let config = test_box_config(false);
        let cached_state = BoxState::new();
        runtime
            .box_manager
            .add_box(&config, &cached_state)
            .expect("Failed to add box");

        let (cached_box, inserted) = runtime.get_or_create_box_impl(config.clone(), cached_state);
        assert!(inserted);
        assert_eq!(cached_box.info().status, BoxStatus::Configured);

        let mut fresh_state = BoxState::new();
        fresh_state.status = BoxStatus::Stopped;
        runtime
            .box_manager
            .save_box(&config.id, &fresh_state)
            .expect("Failed to update box state");

        let infos = runtime.list_info().await.expect("Failed to list box info");

        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0].status, BoxStatus::Stopped);
        assert_eq!(cached_box.info().status, BoxStatus::Configured);
    }

    // ====================================================================
    // shutdown() tests
    // ====================================================================

    #[tokio::test]
    async fn test_shutdown_is_idempotent() {
        let (runtime, _dir) = create_test_runtime();

        // First shutdown should succeed
        let result1 = runtime.shutdown(None).await;
        assert!(result1.is_ok());
        assert!(runtime.shutdown_token.is_cancelled());

        // Second shutdown should also succeed (no-op)
        let result2 = runtime.shutdown(None).await;
        assert!(result2.is_ok());
    }

    #[tokio::test]
    async fn test_shutdown_cancels_token() {
        let (runtime, _dir) = create_test_runtime();

        assert!(!runtime.shutdown_token.is_cancelled());
        runtime.shutdown(None).await.unwrap();
        assert!(runtime.shutdown_token.is_cancelled());
    }

    #[tokio::test]
    async fn test_shutdown_with_empty_active_boxes() {
        let (runtime, _dir) = create_test_runtime();

        // No boxes created — shutdown should complete cleanly
        let result = runtime.shutdown(Some(1)).await;
        assert!(result.is_ok());
    }

    // ====================================================================
    // shutdown_sync() tests
    // ====================================================================

    #[test]
    fn test_shutdown_sync_cancels_token() {
        let (runtime, _dir) = create_test_runtime();

        assert!(!runtime.shutdown_token.is_cancelled());
        runtime.shutdown_sync();
        assert!(runtime.shutdown_token.is_cancelled());
    }

    #[test]
    fn test_shutdown_sync_is_idempotent() {
        let (runtime, _dir) = create_test_runtime();

        runtime.shutdown_sync();
        assert!(runtime.shutdown_token.is_cancelled());

        // Second call should be no-op (token already cancelled)
        runtime.shutdown_sync();
        assert!(runtime.shutdown_token.is_cancelled());
    }

    #[test]
    fn test_shutdown_sync_stops_non_detached_running_box() {
        let (runtime, _dir) = create_test_runtime();

        // Spawn a dummy process to simulate a shim
        let (pid, mut child) = spawn_dummy_process();

        // Insert a non-detached Running box into the DB
        let config = test_box_config(false); // detach=false
        let state = running_state(pid);
        runtime
            .box_manager
            .add_box(&config, &state)
            .expect("Failed to add box");

        // shutdown_sync should kill the process
        runtime.shutdown_sync();

        // Process should be dead
        let wait_result = child.try_wait().expect("Failed to check child");
        // Give a moment for the process to die
        if wait_result.is_none() {
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        assert!(
            !crate::util::is_process_alive(pid),
            "Non-detached process should be killed by shutdown_sync"
        );

        // Verify DB state updated to Stopped
        let (_, updated_state) = runtime
            .box_manager
            .box_by_id(&config.id)
            .expect("Failed to query box")
            .expect("Box should exist");
        assert_eq!(updated_state.status, BoxStatus::Stopped);
        assert!(updated_state.pid.is_none());
    }

    #[test]
    fn test_shutdown_sync_skips_detached_box() {
        let (runtime, _dir) = create_test_runtime();

        // Spawn a dummy process to simulate a detached shim
        let (pid, mut child) = spawn_dummy_process();

        // Insert a detached Running box into the DB
        let config = test_box_config(true); // detach=true
        let state = running_state(pid);
        runtime
            .box_manager
            .add_box(&config, &state)
            .expect("Failed to add box");

        // shutdown_sync should skip detached boxes
        runtime.shutdown_sync();

        // Process should still be alive
        assert!(
            crate::util::is_process_alive(pid),
            "Detached process should NOT be killed by shutdown_sync"
        );

        // Verify DB state NOT changed (still Running)
        let (_, db_state) = runtime
            .box_manager
            .box_by_id(&config.id)
            .expect("Failed to query box")
            .expect("Box should exist");
        assert_eq!(db_state.status, BoxStatus::Running);
        assert_eq!(db_state.pid, Some(pid));

        // Cleanup
        child.kill().ok();
        child.wait().ok();
    }

    #[test]
    fn test_shutdown_sync_skips_stopped_box() {
        let (runtime, _dir) = create_test_runtime();

        // Insert a Stopped box into the DB
        let config = test_box_config(false);
        let mut state = BoxState::new();
        state.status = BoxStatus::Stopped;
        state.pid = None;
        runtime
            .box_manager
            .add_box(&config, &state)
            .expect("Failed to add box");

        // shutdown_sync should skip non-running boxes
        runtime.shutdown_sync();

        // Verify DB state unchanged
        let (_, db_state) = runtime
            .box_manager
            .box_by_id(&config.id)
            .expect("Failed to query box")
            .expect("Box should exist");
        assert_eq!(db_state.status, BoxStatus::Stopped);
    }

    #[test]
    fn test_shutdown_sync_skips_dead_pid() {
        let (runtime, _dir) = create_test_runtime();

        // Use an invalid PID (not a real process)
        let dead_pid = 999_999_999u32;

        let config = test_box_config(false);
        let state = running_state(dead_pid);
        runtime
            .box_manager
            .add_box(&config, &state)
            .expect("Failed to add box");

        // shutdown_sync should skip dead PIDs without errors
        runtime.shutdown_sync();

        // DB state should NOT be updated (process was already dead)
        let (_, db_state) = runtime
            .box_manager
            .box_by_id(&config.id)
            .expect("Failed to query box")
            .expect("Box should exist");
        assert_eq!(db_state.status, BoxStatus::Running);
    }

    #[test]
    fn test_shutdown_sync_mixed_boxes() {
        let (runtime, _dir) = create_test_runtime();

        // Spawn two dummy processes
        let (pid_regular, mut child_regular) = spawn_dummy_process();
        let (pid_detached, mut child_detached) = spawn_dummy_process();

        // Non-detached running box
        let config_regular = test_box_config(false);
        let state_regular = running_state(pid_regular);
        runtime
            .box_manager
            .add_box(&config_regular, &state_regular)
            .unwrap();

        // Detached running box
        let config_detached = test_box_config(true);
        let state_detached = running_state(pid_detached);
        runtime
            .box_manager
            .add_box(&config_detached, &state_detached)
            .unwrap();

        // Stopped box (should be skipped regardless)
        let config_stopped = test_box_config(false);
        let mut state_stopped = BoxState::new();
        state_stopped.status = BoxStatus::Stopped;
        runtime
            .box_manager
            .add_box(&config_stopped, &state_stopped)
            .unwrap();

        runtime.shutdown_sync();

        // Non-detached box: killed, DB updated
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(
            !crate::util::is_process_alive(pid_regular),
            "Non-detached box should be killed"
        );
        let (_, db_regular) = runtime
            .box_manager
            .box_by_id(&config_regular.id)
            .unwrap()
            .unwrap();
        assert_eq!(db_regular.status, BoxStatus::Stopped);

        // Detached box: still alive, DB unchanged
        assert!(
            crate::util::is_process_alive(pid_detached),
            "Detached box should survive"
        );
        let (_, db_detached) = runtime
            .box_manager
            .box_by_id(&config_detached.id)
            .unwrap()
            .unwrap();
        assert_eq!(db_detached.status, BoxStatus::Running);

        // Stopped box: DB unchanged
        let (_, db_stopped) = runtime
            .box_manager
            .box_by_id(&config_stopped.id)
            .unwrap()
            .unwrap();
        assert_eq!(db_stopped.status, BoxStatus::Stopped);

        // Cleanup
        child_regular.kill().ok();
        child_regular.wait().ok();
        child_detached.kill().ok();
        child_detached.wait().ok();
    }

    // ====================================================================
    // Drop tests
    // ====================================================================

    #[test]
    fn test_drop_triggers_shutdown_sync_when_not_cancelled() {
        let (runtime, _dir) = create_test_runtime();

        // Spawn a dummy process
        let (pid, mut child) = spawn_dummy_process();

        let config = test_box_config(false);
        let state = running_state(pid);
        runtime.box_manager.add_box(&config, &state).unwrap();

        // Drop the runtime without calling shutdown
        drop(runtime);

        // Process should be killed by Drop → shutdown_sync
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(
            !crate::util::is_process_alive(pid),
            "Drop should trigger shutdown_sync and kill the process"
        );

        // Cleanup
        child.kill().ok();
        child.wait().ok();
    }

    #[tokio::test]
    async fn test_drop_skips_when_shutdown_already_called() {
        let (runtime, _dir) = create_test_runtime();

        // Spawn a dummy process for a detached box
        let (pid, mut child) = spawn_dummy_process();

        let config = test_box_config(true); // detached
        let state = running_state(pid);
        runtime.box_manager.add_box(&config, &state).unwrap();

        // Call shutdown explicitly (async) — skips detached boxes
        runtime.shutdown(None).await.unwrap();

        // Token is now cancelled
        assert!(runtime.shutdown_token.is_cancelled());

        // Drop should be no-op since token is already cancelled
        drop(runtime);

        // Detached process should still be alive
        assert!(
            crate::util::is_process_alive(pid),
            "Detached process should survive both shutdown() and Drop"
        );

        // Cleanup
        child.kill().ok();
        child.wait().ok();
    }

    #[tokio::test]
    async fn test_shutdown_then_drop_stops_non_detached_running_box_without_live_handle() {
        let (runtime, _dir) = create_test_runtime();

        // Spawn a live dummy process for a non-detached Running box whose
        // in-memory LiteBox handle has already dropped (as in CLI exit barrier).
        let (pid, mut child) = spawn_dummy_process();

        let config = test_box_config_in_layout(false, &runtime);
        let state = running_state(pid);
        runtime.box_manager.add_box(&config, &state).unwrap();
        let box_manager = runtime.box_manager.clone();

        // Async shutdown finds no live LiteBox handles in active_boxes_by_id,
        // so Drop must still sweep DB records for non-detached Running boxes.
        runtime.shutdown(Some(5)).await.unwrap();
        drop(runtime);

        std::thread::sleep(std::time::Duration::from_millis(200));
        let alive = crate::util::is_process_alive(pid);
        let persisted_status = box_manager.update_box(&config.id).unwrap().status;

        // Always clean up child process before asserting.
        child.kill().ok();
        child.wait().ok();

        assert!(
            !alive,
            "non-detached process without live handle must be stopped on shutdown() + drop()"
        );
        assert_eq!(
            persisted_status,
            BoxStatus::Stopped,
            "non-detached box DB status must transition to Stopped after shutdown() + drop()"
        );
    }

    // ====================================================================
    // shutdown() detach filter tests (async, uses in-memory cache)
    // ====================================================================

    #[tokio::test]
    async fn test_shutdown_with_no_boxes_returns_ok() {
        let (runtime, _dir) = create_test_runtime();
        let result = runtime.shutdown(None).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_shutdown_then_shutdown_sync_is_noop() {
        let (runtime, _dir) = create_test_runtime();

        // Async shutdown first
        runtime.shutdown(None).await.unwrap();
        assert!(runtime.shutdown_token.is_cancelled());

        // Sync shutdown should be no-op
        runtime.shutdown_sync();
        assert!(runtime.shutdown_token.is_cancelled());
    }

    #[test]
    fn test_shutdown_sync_then_async_shutdown_is_noop() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let (runtime, _dir) = create_test_runtime();

        // Sync shutdown first
        runtime.shutdown_sync();
        assert!(runtime.shutdown_token.is_cancelled());

        // Async shutdown should be no-op
        let result = rt.block_on(runtime.shutdown(None));
        assert!(result.is_ok());
    }

    // ====================================================================
    // PID file removal
    // ====================================================================

    #[test]
    fn test_shutdown_sync_removes_pid_file() {
        let (runtime, _dir) = create_test_runtime();

        let (pid, mut child) = spawn_dummy_process();

        // Use config with box_home aligned to runtime layout
        let config = test_box_config_in_layout(false, &runtime);
        let state = running_state(pid);

        // Create the box directory and PID file
        let layout = runtime
            .layout
            .box_layout(config.id.as_str(), false)
            .expect("box_layout is infallible");
        std::fs::create_dir_all(layout.root()).expect("Failed to create box directory");
        let pid_file = layout.pid_file_path();
        std::fs::write(&pid_file, pid.to_string()).expect("Failed to write PID file");
        assert!(pid_file.exists(), "PID file should exist before shutdown");

        runtime
            .box_manager
            .add_box(&config, &state)
            .expect("Failed to add box");

        runtime.shutdown_sync();

        // PID file should be removed
        assert!(
            !pid_file.exists(),
            "PID file should be removed after shutdown_sync"
        );

        // Process should be dead
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(!crate::util::is_process_alive(pid));

        // DB should be updated to Stopped
        let (_, db_state) = runtime.box_manager.box_by_id(&config.id).unwrap().unwrap();
        assert_eq!(db_state.status, BoxStatus::Stopped);
        assert!(db_state.pid.is_none());

        child.kill().ok();
        child.wait().ok();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_recovery_marks_unverified_live_shim_running() {
        let (runtime, _dir) = create_test_runtime();

        // Legacy recovery checks liveness, not argv[0]. Keep the real name
        // so multicall coreutils can select its sleep applet.
        let mut child = std::process::Command::new("sleep")
            .arg("300")
            .spawn()
            .expect("Failed to spawn legacy shim process");
        let pid = child.id();

        let config = test_box_config_in_layout(false, &runtime);
        let state = running_state(pid);

        let layout = runtime
            .layout
            .box_layout(config.id.as_str(), false)
            .expect("box_layout is infallible");
        std::fs::create_dir_all(layout.root()).expect("Failed to create box directory");
        let pid_file = layout.pid_file_path();
        std::fs::write(&pid_file, pid.to_string()).expect("Failed to write PID file");

        runtime
            .box_manager
            .add_box(&config, &state)
            .expect("Failed to add box");

        runtime.recover_boxes().expect("Failed to recover boxes");

        let (_, db_state) = runtime.box_manager.box_by_id(&config.id).unwrap().unwrap();
        assert_eq!(db_state.status, BoxStatus::Running);
        assert_eq!(db_state.pid, Some(pid));
        assert!(
            pid_file.exists(),
            "Unverified live shim PID file should be preserved"
        );

        child.kill().ok();
        child.wait().ok();
    }

    #[test]
    fn test_remove_box_refuses_live_pid_without_force_even_unknown() {
        let (runtime, _dir) = create_test_runtime();

        let (pid, mut child) = spawn_dummy_process();
        let config = test_box_config_in_layout(false, &runtime);
        let mut state = BoxState::new();
        state.set_status(BoxStatus::Unknown);
        state.set_pid(Some(pid));
        let lock_id = runtime
            .lock_manager
            .allocate()
            .expect("Failed to allocate lock");
        state.set_lock_id(lock_id);
        runtime
            .disk_lock_manager
            .allocate_and_retrieve(lock_id)
            .unwrap();

        runtime
            .box_manager
            .add_box(&config, &state)
            .expect("Failed to add box");

        let result = runtime.remove_box(&config.id, false);
        assert!(result.is_err());
        assert!(
            crate::util::is_process_alive(pid),
            "Non-force remove must not orphan or kill the live process"
        );
        assert!(
            runtime.box_manager.box_by_id(&config.id).unwrap().is_some(),
            "Box should remain in DB after rejected remove"
        );

        runtime
            .remove_box(&config.id, true)
            .expect("Force remove should kill process and remove box");
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(
            !crate::util::is_process_alive(pid),
            "Force remove should kill the live process"
        );
        assert!(runtime.box_manager.box_by_id(&config.id).unwrap().is_none());

        child.wait().ok();
    }

    /// Write a two-line `shim.pid` whose start-time matches the live PID
    /// so the recovery and stop fingerprint checks adopt it.
    pub(super) fn write_pid_file_with_fingerprint(pid_file: &std::path::Path, pid: u32) {
        if let Some(parent) = pid_file.parent() {
            std::fs::create_dir_all(parent).expect("create box directory");
        }
        let st = crate::util::process_start_time(pid).expect("OS reports start_time");
        std::fs::write(pid_file, format!("{pid}\n{st}\n")).expect("write shim.pid");
    }

    #[test]
    fn test_recovery_promotes_configured_box_with_verified_live_shim() {
        let (runtime, _dir) = create_test_runtime();
        let (pid, child) = spawn_dummy_process();
        let child = ChildGuard(child);
        let config = test_box_config_in_layout(false, &runtime);
        let state = BoxState::new();

        let layout = runtime
            .layout
            .box_layout(config.id.as_str(), false)
            .expect("box_layout is infallible");
        let pid_file = layout.pid_file_path();
        write_pid_file_with_fingerprint(&pid_file, pid);

        runtime
            .box_manager
            .add_box(&config, &state)
            .expect("Failed to add box");

        let (_, persisted_before) = runtime.box_manager.box_by_id(&config.id).unwrap().unwrap();
        assert_eq!(persisted_before.status, BoxStatus::Configured);
        assert!(persisted_before.pid.is_none());

        runtime.recover_boxes().expect("Failed to recover boxes");

        let (_, recovered) = runtime.box_manager.box_by_id(&config.id).unwrap().unwrap();
        assert_eq!(recovered.status, BoxStatus::Running);
        assert_eq!(recovered.pid, Some(pid));
        assert!(
            crate::util::is_process_alive(pid),
            "Recovery must adopt, not stop, the verified live shim"
        );

        drop(child);
    }

    #[tokio::test]
    async fn test_stop_kills_recovered_pid_without_live_state() {
        let (runtime, _dir) = create_test_runtime();
        let config = test_box_config_in_layout(false, &runtime);

        let (pid, mut child) = spawn_dummy_process();
        let mut state = running_state(pid);
        let lock_id = runtime
            .lock_manager
            .allocate()
            .expect("Failed to allocate lock");
        state.set_lock_id(lock_id);

        let layout = runtime
            .layout
            .box_layout(config.id.as_str(), false)
            .expect("box_layout is infallible");
        let pid_file = layout.pid_file_path();
        write_pid_file_with_fingerprint(&pid_file, pid);

        runtime
            .box_manager
            .add_box(&config, &state)
            .expect("Failed to add box");

        let litebox = runtime
            .get(config.id.as_str())
            .await
            .expect("Failed to get box")
            .expect("Box should exist");

        litebox.stop().await.expect("Stop should succeed");

        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(
            !crate::util::is_process_alive(pid),
            "Stop should kill recovered process when no LiveState is cached"
        );
        assert!(!pid_file.exists(), "PID file should be removed on stop");

        let (_, db_state) = runtime.box_manager.box_by_id(&config.id).unwrap().unwrap();
        assert_eq!(db_state.status, BoxStatus::Stopped);
        assert!(db_state.pid.is_none());

        child.wait().ok();
    }

    #[tokio::test]
    async fn test_exec_unknown_state_returns_error_without_panic() {
        use crate::litebox::BoxCommand;

        let (runtime, _dir) = create_test_runtime();

        let config = test_box_config_in_layout(false, &runtime);
        let mut state = BoxState::new();
        state.set_status(BoxStatus::Unknown);
        let lock_id = runtime
            .lock_manager
            .allocate()
            .expect("Failed to allocate lock");
        state.set_lock_id(lock_id);

        runtime
            .box_manager
            .add_box(&config, &state)
            .expect("Failed to add box");

        let litebox = runtime
            .get(config.id.as_str())
            .await
            .expect("Failed to get box")
            .expect("Box should exist");

        // Refused by the status gate on `exec` (BoxStatus::can_exec), before any
        // attempt to boot a VM. It used to be refused a layer deeper, by the
        // init pipeline's plan lookup ("Cannot initialize box in Unknown
        // state"); the gate now catches it first, because a lazy boot is no
        // longer a harmless thing to attempt — it runs the box's main command.
        let result = litebox.exec(BoxCommand::new("true")).await;
        match result {
            Err(BoxliteError::InvalidState(msg)) => {
                assert!(
                    msg.contains("unknown"),
                    "the refusal must name the state that caused it, got: {msg}"
                );
            }
            Err(other) => panic!("Expected InvalidState error, got: {other}"),
            Ok(_) => panic!("Expected InvalidState error, got success"),
        }
    }

    // ====================================================================
    // Reproducer tests for follow-up fixes (see PR #492 review)
    //
    // These tests assert the *desired* behavior, not the current behavior.
    // They are written before the implementing fix so reviewers can `git
    // checkout <test commit>~1` and observe the failure mode.
    // ====================================================================

    /// REPRO: stop() must not kill a PID that does not belong to this box.
    ///
    /// Today the recovered-pid branch in `BoxImpl::stop` kills any non-
    /// `Configured|Stopped` PID without verifying the process is ours, which
    /// is a PID-reuse hazard. The fix is to call `process_identity` first.
    #[tokio::test]
    async fn test_stop_does_not_kill_unrelated_process_repro() {
        let (runtime, _dir) = create_test_runtime();

        // Spawn a plain `sleep` (NOT a boxlite-shim) — recovery should treat
        // its PID as foreign.
        let (pid, mut child) = spawn_dummy_process();
        let config = test_box_config_in_layout(false, &runtime);
        let mut state = running_state(pid);
        let lock_id = runtime
            .lock_manager
            .allocate()
            .expect("Failed to allocate lock");
        state.set_lock_id(lock_id);

        let layout = runtime
            .layout
            .box_layout(config.id.as_str(), false)
            .expect("box_layout is infallible");
        std::fs::create_dir_all(layout.root()).expect("Failed to create box directory");
        let pid_file = layout.pid_file_path();
        // Write a two-line PID file with a DELIBERATELY WRONG start_time.
        // This simulates PID reuse: the recorded fingerprint won't match
        // the OS's current reading for `pid`, so ProcessIdentity is
        // Absent and stop() must not kill the foreign process.
        let wrong_start_time = crate::util::process_start_time(pid)
            .map(|st| st.wrapping_add(1))
            .unwrap_or(u64::MAX);
        std::fs::write(&pid_file, format!("{pid}\n{wrong_start_time}\n"))
            .expect("Failed to write PID file");

        runtime
            .box_manager
            .add_box(&config, &state)
            .expect("Failed to add box");

        let litebox = runtime
            .get(config.id.as_str())
            .await
            .expect("Failed to get box")
            .expect("Box should exist");

        // The fix will return Ok and leave the foreign process alone.
        let _ = litebox.stop().await;

        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(
            crate::util::is_process_alive(pid),
            "stop() killed a process that did not belong to this box (PID-reuse hazard)"
        );

        let _ = child.kill();
        let _ = child.wait();
    }

    /// REPRO: a box in `Failed` state must be retryable.
    ///
    /// `BoxStatus::can_start()` and the `Failed` doc both promise retry.
    /// Today `init_live_state` rejects `Failed` with "Cannot initialize box
    /// <id> in failed state" before reaching the restart pipeline.
    #[tokio::test]
    async fn test_failed_state_is_retryable_repro() {
        use crate::litebox::BoxCommand;

        let (runtime, _dir) = create_test_runtime();

        let config = test_box_config_in_layout(false, &runtime);
        let mut state = BoxState::new();
        state.set_status(BoxStatus::Failed);
        let lock_id = runtime
            .lock_manager
            .allocate()
            .expect("Failed to allocate lock");
        state.set_lock_id(lock_id);

        runtime
            .box_manager
            .add_box(&config, &state)
            .expect("Failed to add box");

        let litebox = runtime
            .get(config.id.as_str())
            .await
            .expect("Failed to get box")
            .expect("Box should exist");

        let result = litebox.exec(BoxCommand::new("true")).await;
        if let Err(BoxliteError::InvalidState(msg)) = &result {
            assert!(
                !msg.contains("in failed state"),
                "Failed-state retry was rejected by the init_live_state guard \
                 (PR #492 added this guard but Failed should still be retryable per \
                 BoxStatus::can_start). Error: {msg}"
            );
        }
        // Other errors (Engine/Internal/etc.) are fine — they mean we got past
        // the guard and into the real pipeline, which is the desired behavior.
    }

    // ====================================================================
    // Edge case: Running box with no PID
    // ====================================================================

    #[test]
    fn test_shutdown_sync_skips_running_box_with_no_pid() {
        let (runtime, _dir) = create_test_runtime();

        // Running box with pid=None (anomalous but possible after crash)
        let config = test_box_config(false);
        let mut state = BoxState::new();
        state.status = BoxStatus::Running;
        state.pid = None;

        runtime
            .box_manager
            .add_box(&config, &state)
            .expect("Failed to add box");

        // Should not panic — the `let Some(pid) = state.pid else { continue }` skips it
        runtime.shutdown_sync();

        // DB state should remain unchanged (continue skips mark_stop)
        let (_, db_state) = runtime.box_manager.box_by_id(&config.id).unwrap().unwrap();
        assert_eq!(db_state.status, BoxStatus::Running);
        assert!(db_state.pid.is_none());
    }

    // ====================================================================
    // Force-kill path (SIGTERM timeout → SIGKILL)
    // ====================================================================

    #[test]
    fn test_shutdown_sync_force_kills_stuck_process() {
        let (runtime, _dir) = create_test_runtime();

        // Spawn a process that ignores SIGTERM
        let (pid, mut child) = spawn_sigterm_ignoring_process();

        let config = test_box_config(false);
        let state = running_state(pid);
        runtime.box_manager.add_box(&config, &state).unwrap();

        let start = std::time::Instant::now();
        runtime.shutdown_sync();
        let elapsed = start.elapsed();

        // Should have waited ~5s before force killing
        assert!(
            elapsed >= std::time::Duration::from_secs(4),
            "Expected ~5s timeout before force kill, got {:?}",
            elapsed
        );

        // Process must be dead (SIGKILL)
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(
            !crate::util::is_process_alive(pid),
            "Process should be force-killed after SIGTERM timeout"
        );

        // DB should be updated to Stopped
        let (_, db_state) = runtime.box_manager.box_by_id(&config.id).unwrap().unwrap();
        assert_eq!(db_state.status, BoxStatus::Stopped);

        child.kill().ok();
        child.wait().ok();
    }

    // ====================================================================
    // Backend trait delegation
    // ====================================================================

    #[test]
    fn test_shutdown_sync_delegates_through_local_runtime() {
        let (runtime, _dir) = create_test_runtime();

        let (pid, mut child) = spawn_dummy_process();

        let config = test_box_config(false);
        let state = running_state(pid);
        runtime.box_manager.add_box(&config, &state).unwrap();

        // Wrap in LocalRuntime (the backend wrapper) and call via trait
        let local = LocalRuntime(Arc::clone(&runtime));
        RuntimeBackend::shutdown_sync(&local);

        // Token should be cancelled (proves delegation to RuntimeImpl)
        assert!(runtime.shutdown_token.is_cancelled());

        // Process should be dead
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(!crate::util::is_process_alive(pid));

        // DB should be updated
        let (_, db_state) = runtime.box_manager.box_by_id(&config.id).unwrap().unwrap();
        assert_eq!(db_state.status, BoxStatus::Stopped);

        child.kill().ok();
        child.wait().ok();
    }

    #[tokio::test]
    async fn test_import_box_delegates_through_local_runtime() {
        let (runtime, dir) = create_test_runtime();
        let missing_archive = dir.path().join("missing.boxlite");

        let local = LocalRuntime(Arc::clone(&runtime));
        let result = RuntimeBackend::import_box(
            &local,
            BoxArchive::new(missing_archive),
            Some("imported".to_string()),
        )
        .await;

        match result {
            Err(BoxliteError::NotFound(msg)) => {
                assert!(
                    msg.contains("Archive not found"),
                    "Expected archive-not-found error, got: {msg}"
                );
            }
            _ => panic!("Expected NotFound for missing archive"),
        }
    }

    #[tokio::test]
    async fn get_or_create_rejects_nested_virtualization_upgrade() {
        let (runtime, _dir) = create_test_runtime();
        let name = Some("plain-box".to_string());

        let (_, created) = runtime
            .get_or_create(
                BoxOptions {
                    rootfs: RootfsSpec::Image("alpine:latest".into()),
                    ..Default::default()
                },
                name.clone(),
            )
            .await
            .unwrap();
        assert!(created);

        let mut nested_advanced = crate::runtime::advanced_options::AdvancedBoxOptions::default();
        nested_advanced.nested_virtualization = true;
        let result = runtime
            .get_or_create(
                BoxOptions {
                    rootfs: RootfsSpec::Image("alpine:latest".into()),
                    advanced: nested_advanced,
                    ..Default::default()
                },
                name,
            )
            .await;

        match result {
            Err(BoxliteError::Unsupported(message)) => {
                assert!(message.contains("nested virtualization"));
                assert!(message.contains("plain-box"));
            }
            Err(other) => panic!("expected Unsupported error, got: {other}"),
            Ok(_) => panic!("get_or_create must not reuse a non-nested box"),
        }
    }

    #[tokio::test]
    async fn get_or_create_rejects_another_engine() {
        let (runtime, _dir) = create_test_runtime();
        let name = Some("libkrun-box".to_string());

        let (_, created) = runtime
            .get_or_create(
                BoxOptions {
                    rootfs: RootfsSpec::Image("alpine:latest".into()),
                    ..Default::default()
                },
                name.clone(),
            )
            .await
            .unwrap();
        assert!(created);

        let mut native_advanced = crate::runtime::advanced_options::AdvancedBoxOptions::default();
        native_advanced.vmm = Some(crate::vmm::VmmKind::Native);
        let result = runtime
            .get_or_create(
                BoxOptions {
                    rootfs: RootfsSpec::Image("alpine:latest".into()),
                    advanced: native_advanced,
                    ..Default::default()
                },
                name,
            )
            .await;

        match result {
            Err(BoxliteError::Unsupported(message)) => {
                assert!(message.contains("Libkrun"), "{message}");
                assert!(message.contains("Native"), "{message}");
                assert!(message.contains("libkrun-box"), "{message}");
            }
            Err(other) => panic!("expected Unsupported error, got: {other}"),
            Ok(_) => panic!("get_or_create must not reuse a box on another engine"),
        }
    }

    #[tokio::test]
    async fn get_or_create_rejects_privileged_upgrade() {
        let (runtime, _dir) = create_test_runtime();
        let name = Some("plain-box".to_string());

        let (_, created) = runtime
            .get_or_create(
                BoxOptions {
                    rootfs: RootfsSpec::Image("alpine:latest".into()),
                    ..Default::default()
                },
                name.clone(),
            )
            .await
            .unwrap();
        assert!(created);

        let mut advanced = crate::runtime::advanced_options::AdvancedBoxOptions::default();
        advanced.set_privileged(true);

        let result = runtime
            .get_or_create(
                BoxOptions {
                    rootfs: RootfsSpec::Image("alpine:latest".into()),
                    advanced,
                    ..Default::default()
                },
                name,
            )
            .await;

        match result {
            Err(BoxliteError::Unsupported(message)) => {
                assert!(message.contains("privileged"));
                assert!(message.contains("plain-box"));
            }
            Err(other) => panic!("expected Unsupported error, got: {other}"),
            Ok(_) => panic!("get_or_create must not reuse a non-privileged box"),
        }
    }

    #[tokio::test]
    async fn get_or_create_allows_nested_box_for_default_request() {
        let (runtime, _dir) = create_test_runtime();
        let name = Some("nested-box".to_string());

        let mut nested_advanced = crate::runtime::advanced_options::AdvancedBoxOptions::default();
        nested_advanced.nested_virtualization = true;
        let (nested_box, created) = runtime
            .get_or_create(
                BoxOptions {
                    rootfs: RootfsSpec::Image("alpine:latest".into()),
                    advanced: nested_advanced,
                    ..Default::default()
                },
                name.clone(),
            )
            .await
            .unwrap();
        assert!(created);

        let (reused_box, created) = runtime
            .get_or_create(
                BoxOptions {
                    rootfs: RootfsSpec::Image("alpine:latest".into()),
                    ..Default::default()
                },
                name,
            )
            .await
            .unwrap();

        assert!(!created);
        assert_eq!(reused_box.id(), nested_box.id());
    }

    // ====================================================================
    // Post-shutdown operation rejection
    // ====================================================================

    #[tokio::test]
    async fn test_import_after_shutdown_returns_stopped_before_archive_validation() {
        let (runtime, dir) = create_test_runtime();
        runtime.shutdown_token.cancel();

        let result = runtime
            .import_box(
                BoxArchive::new(dir.path().join("missing.boxlite")),
                Some("imported".to_string()),
            )
            .await;

        match result {
            Err(BoxliteError::Stopped(message)) => {
                assert!(message.contains("shut down"), "{message}");
            }
            Err(other) => panic!("expected Stopped before archive validation, got: {other}"),
            Ok(_) => panic!("import should fail after shutdown"),
        }
    }

    #[tokio::test]
    async fn test_create_after_shutdown_returns_stopped() {
        let (runtime, _dir) = create_test_runtime();

        // Shutdown the runtime
        runtime.shutdown(None).await.unwrap();

        // Attempt to create a box — should be rejected
        let result = runtime
            .create_inner(
                BoxOptions {
                    rootfs: RootfsSpec::Image("alpine:latest".into()),
                    ..Default::default()
                },
                Some("test-box".into()),
                false,
                None,
                |_| std::future::ready(()),
            )
            .await;

        match result {
            Err(BoxliteError::Stopped(msg)) => {
                assert!(
                    msg.contains("shut down"),
                    "Error should mention 'shut down': {msg}"
                );
            }
            Err(other) => panic!("Expected Stopped error, got: {other}"),
            Ok(_) => panic!("create should fail after shutdown"),
        }
    }

    #[tokio::test]
    async fn test_pull_image_after_shutdown_returns_stopped() {
        let (runtime, _dir) = create_test_runtime();
        let local_runtime = LocalRuntime(runtime.clone());

        runtime.shutdown(None).await.unwrap();

        let result = local_runtime.pull_image("alpine:latest").await;

        match result {
            Err(BoxliteError::Stopped(msg)) => {
                assert!(
                    msg.contains("shut down"),
                    "Error should mention 'shut down': {msg}"
                );
            }
            Err(other) => panic!("Expected Stopped error, got: {other}"),
            Ok(_) => panic!("pull_image should fail after shutdown"),
        }
    }

    #[tokio::test]
    async fn test_list_images_after_shutdown_returns_stopped() {
        let (runtime, _dir) = create_test_runtime();
        let local_runtime = LocalRuntime(runtime.clone());

        runtime.shutdown(None).await.unwrap();

        let result = local_runtime.list_images().await;

        match result {
            Err(BoxliteError::Stopped(msg)) => {
                assert!(
                    msg.contains("shut down"),
                    "Error should mention 'shut down': {msg}"
                );
            }
            Err(other) => panic!("Expected Stopped error, got: {other}"),
            Ok(_) => panic!("list_images should fail after shutdown"),
        }
    }

    // ====================================================================
    // Remove box clone dependency guard (Fix #7)
    // ====================================================================

    #[tokio::test]
    async fn test_remove_box_blocked_by_clone_dependency() {
        let (runtime, _dir) = create_test_runtime();

        // Create box A with a disk.
        let mut config_a = test_box_config_in_layout(false, &runtime);
        let mut state_a = BoxState::new();
        let disks_a = config_a.box_home.join("disks");
        std::fs::create_dir_all(&disks_a).unwrap();

        // Create a standalone qcow2 for box A.
        let disk_a = disks_a.join("disk.qcow2");
        crate::disk::qcow2::write_test_qcow2(&disk_a, None);

        runtime
            .persist_box_with_locks(
                &mut config_a,
                &mut state_a,
                crate::volumes::VolumeReferenceMode::CanonicalId,
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        // Create box B.
        let config_b = test_box_config_in_layout(false, &runtime);
        let state_b = BoxState::new();
        let disks_b = config_b.box_home.join("disks");
        std::fs::create_dir_all(&disks_b).unwrap();

        let disk_b = disks_b.join("disk.qcow2");
        crate::disk::qcow2::write_test_qcow2(&disk_b, None);

        runtime.box_manager.add_box(&config_b, &state_b).unwrap();

        // Simulate a clone dependency: create a base_disk record from A,
        // then add a ref from B to that base (B is a clone of A).
        let base_disk = crate::disk::BaseDisk {
            id: crate::BaseDiskID::parse("testB001").unwrap(),
            source_box_id: config_a.id.to_string(),
            name: None,
            kind: crate::disk::BaseDiskKind::CloneBase,
            disk_info: crate::disk::DiskInfo {
                base_path: disk_a.to_string_lossy().to_string(),
                container_disk_bytes: 0,
                size_bytes: 0,
            },
            created_at: 0,
        };
        runtime.base_disk_mgr.store().insert(&base_disk).unwrap();
        runtime
            .base_disk_mgr
            .store()
            .add_ref(
                &crate::BaseDiskID::parse("testB001").unwrap(),
                config_b.id.as_ref(),
            )
            .unwrap();

        // Try to remove box A (non-force) — should fail.
        let result = runtime.remove_box(&config_a.id, false);
        assert!(result.is_err());
        let msg = format!("{}", result.unwrap_err());
        assert!(
            msg.contains("clone dependencies"),
            "Expected dependency error, got: {msg}"
        );
        assert!(msg.contains(&config_b.id.to_string()));
    }

    #[tokio::test]
    async fn test_remove_box_succeeds_when_no_dependents() {
        let (runtime, _dir) = create_test_runtime();

        let mut config = test_box_config_in_layout(false, &runtime);
        let mut state = BoxState::new();
        let disks_dir = config.box_home.join("disks");
        std::fs::create_dir_all(&disks_dir).unwrap();

        // Standalone disk (no backing).
        let disk = disks_dir.join("disk.qcow2");
        crate::disk::qcow2::write_test_qcow2(&disk, None);

        runtime
            .persist_box_with_locks(
                &mut config,
                &mut state,
                crate::volumes::VolumeReferenceMode::CanonicalId,
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        // The socket binding symlink must be removed with the box.
        config.sockets().ensure().unwrap();
        let binding_dir = config.sockets().binding_dir();
        assert!(std::fs::symlink_metadata(&binding_dir).is_ok());

        let result = runtime.remove_box(&config.id, false);
        assert!(result.is_ok());
        assert!(
            std::fs::symlink_metadata(&binding_dir).is_err(),
            "remove_box must unlink the socket binding symlink"
        );
    }

    #[tokio::test]
    async fn test_remove_box_with_force_ignores_dependents() {
        let (runtime, _dir) = create_test_runtime();

        // Create box A.
        let mut config_a = test_box_config_in_layout(false, &runtime);
        let mut state_a = BoxState::new();
        let disks_a = config_a.box_home.join("disks");
        std::fs::create_dir_all(&disks_a).unwrap();
        let disk_a = disks_a.join("disk.qcow2");
        crate::disk::qcow2::write_test_qcow2(&disk_a, None);
        runtime
            .persist_box_with_locks(
                &mut config_a,
                &mut state_a,
                crate::volumes::VolumeReferenceMode::CanonicalId,
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        // Create box B.
        let config_b = test_box_config_in_layout(false, &runtime);
        let state_b = BoxState::new();
        let disks_b = config_b.box_home.join("disks");
        std::fs::create_dir_all(&disks_b).unwrap();
        let disk_b = disks_b.join("disk.qcow2");
        crate::disk::qcow2::write_test_qcow2(&disk_b, None);
        runtime.box_manager.add_box(&config_b, &state_b).unwrap();

        // Simulate clone dependency via DB refs (B depends on base from A).
        let base_disk = crate::disk::BaseDisk {
            id: crate::BaseDiskID::parse("testB002").unwrap(),
            source_box_id: config_a.id.to_string(),
            name: None,
            kind: crate::disk::BaseDiskKind::CloneBase,
            disk_info: crate::disk::DiskInfo {
                base_path: disk_a.to_string_lossy().to_string(),
                container_disk_bytes: 0,
                size_bytes: 0,
            },
            created_at: 0,
        };
        runtime.base_disk_mgr.store().insert(&base_disk).unwrap();
        runtime
            .base_disk_mgr
            .store()
            .add_ref(
                &crate::BaseDiskID::parse("testB002").unwrap(),
                config_b.id.as_ref(),
            )
            .unwrap();

        // Force remove should succeed despite dependency.
        let result = runtime.remove_box(&config_a.id, true);
        assert!(result.is_ok());
    }

    // ====================================================================
    // Stop spawn-guard: stop() on non-Running states must not spawn a VM.
    // The state.status pre-filter in stop() prevents live_state() from
    // routing through init_live_state -> BoxBuilder for Configured/Failed
    // boxes, which would otherwise trigger the full spawn pipeline.
    // ====================================================================

    #[tokio::test]
    async fn test_stop_configured_does_not_spawn() {
        let (runtime, _dir) = create_test_runtime();
        let config = test_box_config_in_layout(false, &runtime);
        let mut state = BoxState::new();
        // BoxState::new defaults to Configured
        assert_eq!(state.status, BoxStatus::Configured);
        let lock_id = runtime
            .lock_manager
            .allocate()
            .expect("Failed to allocate lock");
        state.set_lock_id(lock_id);
        runtime
            .box_manager
            .add_box(&config, &state)
            .expect("Failed to add box");

        let litebox = runtime
            .get(config.id.as_str())
            .await
            .expect("get")
            .expect("Box should exist");

        let start = std::time::Instant::now();
        let _ = litebox.stop().await;
        let elapsed = start.elapsed();

        // Fast path — no spawn attempted. A real spawn takes seconds (rootfs
        // prep + libkrun init); the no-spawn cleanup path completes in
        // milliseconds. 2s is a generous upper bound.
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "stop() on Configured took {:?}; likely triggered spawn pipeline",
            elapsed
        );

        // mark_stop is gated on !is_configured, so state stays Configured.
        let (_, db_state) = runtime.box_manager.box_by_id(&config.id).unwrap().unwrap();
        assert_eq!(db_state.status, BoxStatus::Configured);
    }

    #[tokio::test]
    async fn test_stop_failed_does_not_spawn() {
        let (runtime, _dir) = create_test_runtime();
        let config = test_box_config_in_layout(false, &runtime);
        let mut state = BoxState::new();
        state.mark_failed("simulated prior failure");
        assert_eq!(state.status, BoxStatus::Failed);
        let lock_id = runtime
            .lock_manager
            .allocate()
            .expect("Failed to allocate lock");
        state.set_lock_id(lock_id);
        runtime
            .box_manager
            .add_box(&config, &state)
            .expect("Failed to add box");

        let litebox = runtime
            .get(config.id.as_str())
            .await
            .expect("get")
            .expect("Box should exist");

        let start = std::time::Instant::now();
        let _ = litebox.stop().await;
        let elapsed = start.elapsed();

        // Fast path — no spawn attempted. Stop on Failed boxes should be a
        // cleanup-only operation since there is no live shim to attach.
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "stop() on Failed took {:?}; likely triggered spawn pipeline",
            elapsed
        );

        // Unstarted Failed boxes stay Failed on stop() so failure state and
        // uninitialized rootfs metadata are not rewritten to Stopped.
        let (_, db_state) = runtime.box_manager.box_by_id(&config.id).unwrap().unwrap();
        assert_eq!(db_state.status, BoxStatus::Failed);
    }
    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn fractional_cpus_named_reuse_preserves_saved_allocation() {
        for saved_cpus in [2.0, 0.5] {
            let (runtime, _dir) = create_test_runtime();
            let local = LocalRuntime(Arc::clone(&runtime));
            let options = BoxOptions {
                cpus: Some(saved_cpus),
                ..Default::default()
            };
            let (created, is_new) = RuntimeBackend::get_or_create(
                &local,
                options.clone().into_entries(),
                Some("fractional".into()),
            )
            .await
            .unwrap();
            assert!(is_new);
            assert_eq!(created.info().await.unwrap().cpus, saved_cpus);

            for cpus in [Some(1.0), Some(2.0), Some(0.5), Some(1.5), None] {
                let (reused, is_new) = RuntimeBackend::get_or_create(
                    &local,
                    BoxOptions {
                        cpus,
                        ..options.clone()
                    }
                    .into_entries(),
                    Some("fractional".into()),
                )
                .await
                .unwrap();
                assert!(!is_new);
                assert_eq!(reused.id(), created.id());
                assert_eq!(reused.info().await.unwrap().cpus, saved_cpus);
                let (config, _) = runtime
                    .box_manager
                    .lookup_box("fractional")
                    .unwrap()
                    .unwrap();
                assert_eq!(config.options.cpus, Some(saved_cpus));
            }

            let error = RuntimeBackend::create(
                &local,
                BoxOptions {
                    cpus: Some(1.5),
                    ..options
                }
                .into_entries(),
                Some("fractional".into()),
            )
            .await
            .err()
            .expect("create must reject a duplicate name instead of reusing it");
            assert!(matches!(error, BoxliteError::InvalidArgument(_)));
            assert!(error.to_string().contains("already exists"));
        }
    }

    #[test]
    fn fractional_cpus_config_reads_main_but_rejects_experimental_limits() {
        let (runtime, _dir) = create_test_runtime();
        let config = test_box_config_in_layout(false, &runtime);
        let mut value = serde_json::to_value(config).unwrap();
        for cpus in [serde_json::json!(24), serde_json::json!(1.5)] {
            value["options"]["cpus"] = cpus.clone();
            value["options"]["unused_legacy_field"] = serde_json::json!(true);
            let config: BoxConfig = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(config.options.cpus, cpus.as_f64());
        }
        for field in ["cpu_limit", "cpu_limit_millicpu"] {
            value["options"][field] = serde_json::json!(125);
            let error = serde_json::from_value::<BoxConfig>(value.clone()).unwrap_err();
            assert!(error.to_string().contains(field));
            value["options"][field] = serde_json::Value::Null;
            serde_json::from_value::<BoxConfig>(value.clone()).unwrap();
        }
    }

    /// A box whose *name* equals another box's ID must not shadow a lookup by
    /// that exact ID.
    #[tokio::test]
    async fn persisted_exact_id_takes_precedence_over_cached_box_name() {
        let (runtime, _dir) = create_test_runtime();
        let box_a = runtime.create(BoxOptions::default(), None).await.unwrap();
        let box_a_id = box_a.id().clone();
        drop(box_a);

        let box_b = runtime
            .create(BoxOptions::default(), Some(box_a_id.to_string()))
            .await
            .unwrap();
        let box_b_id = box_b.id().clone();

        assert_eq!(
            runtime
                .get_info(box_a_id.as_str())
                .await
                .unwrap()
                .unwrap()
                .id,
            box_a_id
        );
        let fetched = runtime.get(box_a_id.as_str()).await.unwrap().unwrap();
        assert_eq!(fetched.id(), &box_a_id);
        drop(fetched);

        runtime.remove(box_a_id.as_str(), true).unwrap();
        assert!(
            !runtime.box_manager.has_box(&box_a_id).unwrap(),
            "remove must target box A"
        );
        assert!(runtime.box_manager.has_box(&box_b_id).unwrap());
        let now_b = runtime
            .get(box_a_id.as_str())
            .await
            .unwrap()
            .expect("name falls through to the live box B");
        assert_eq!(now_b.id(), &box_b_id);
    }

    #[tokio::test]
    async fn rollback_registry_prunes_dead_weak_refs_without_leaking() {
        let registry = RollbackRegistry::new();

        let t1 = Arc::new(RollbackTracker::new());
        let t2 = Arc::new(RollbackTracker::new());
        registry.register(&t1);
        registry.register(&t2);
        assert_eq!(registry.len(), 2);

        // Dropping t1 without pruning leaves a dead Weak until the next
        // snapshot/prune/register call.
        drop(t1);
        let active = registry.snapshot_and_prune();
        assert_eq!(active.len(), 1);
        assert_eq!(registry.len(), 1);
        drop(active);

        // Dropping t2 and running wait_all prunes all dead entries to 0.
        drop(t2);
        registry.wait_all(None).await.unwrap();
        assert_eq!(registry.len(), 0);

        // Registering a new tracker also prunes any dead entries first.
        let t3 = Arc::new(RollbackTracker::new());
        registry.register(&t3);
        drop(t3);
        let t4 = Arc::new(RollbackTracker::new());
        registry.register(&t4);
        assert_eq!(registry.len(), 1);
        drop(t4);
        registry.prune();
        assert_eq!(registry.len(), 0);
    }

    #[tokio::test]
    async fn rollback_registry_waits_for_guard_after_runtime_tracker_ref_dropped() {
        let registry = RollbackRegistry::new();

        let tracker = Arc::new(RollbackTracker::new());
        let tracker_weak = Arc::downgrade(&tracker);
        registry.register(&tracker);

        // Simulate an in-flight rollback: PendingRollbackGuard holds the only
        // remaining Arc<RollbackTracker> once the runtime's own Arc is dropped.
        tracker.increment();
        GLOBAL_PENDING_ROLLBACKS.increment();
        let guard = PendingRollbackGuard(Arc::clone(&tracker));
        drop(tracker);

        assert!(
            tracker_weak.upgrade().is_some(),
            "PendingRollbackGuard must keep RollbackTracker alive after runtime ref drops"
        );

        let short_deadline =
            Some(tokio::time::Instant::now() + std::time::Duration::from_millis(40));
        let err = registry
            .wait_all(short_deadline)
            .await
            .expect_err("wait_all must time out while PendingRollbackGuard is held");
        assert!(err.to_string().contains("timed out"));
        assert_eq!(registry.len(), 1);

        // Releasing the guard lets wait_all complete and prunes the dead Weak to 0.
        drop(guard);
        assert!(tracker_weak.upgrade().is_none());
        registry
            .wait_all(Some(
                tokio::time::Instant::now() + std::time::Duration::from_secs(2),
            ))
            .await
            .unwrap();
        assert_eq!(registry.len(), 0);
    }
}

#[cfg(test)]
#[path = "tests/disk_lock.rs"]
mod disk_lock_tests;

#[cfg(test)]
#[path = "tests/locks_dir.rs"]
mod locks_dir_tests;

#[cfg(test)]
#[path = "tests/force_remove_exec_wait.rs"]
mod force_remove_exec_wait_tests;

#[cfg(test)]
#[path = "tests/recovery_checkpoint.rs"]
mod recovery_checkpoint_tests;
