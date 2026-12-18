use crate::db::{BoxStore, Database};
use crate::experimental::ExperimentalFeatures;
use crate::images::{ImageDiskManager, ImageManager};
use crate::litebox::box_impl::{BoxEvent, BoxRun};
use crate::litebox::config::BoxConfig;
use crate::litebox::{BoxManager, LiteBox, LocalSnapshotBackend, SharedBoxImpl};
use crate::lock::{FileLockManager, LockGuard, LockManager, Locker};
use crate::metrics::{RuntimeMetrics, RuntimeMetricsStorage};
use crate::rootfs::guest::{GuestRootfs, GuestRootfsManager};
use crate::runtime::id::{BoxID, BoxIDMint};
use crate::runtime::layout::{BoxFilesystemLayout, FilesystemLayout, FsLayoutConfig};
use crate::runtime::lock::RuntimeLock;
use crate::runtime::options::{BoxArchive, BoxOptions, BoxliteOptions};
use crate::runtime::signal_handler::timeout_to_duration;
use crate::runtime::types::{BoxInfo, BoxState, BoxStatus, ContainerID};
use crate::runtime::warm_pool::{WarmPoolConfig, WarmPoolManager};
use crate::vmm::controller::{ShimHandler, VmmHandler};
use boxlite_shared::{BoxliteError, BoxliteResult};
use chrono::Utc;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock, Weak};
use tokio::sync::OnceCell;
use tokio_util::sync::CancellationToken;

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

/// Move a directory tree, falling back to recursive copy + remove if rename
/// fails with EXDEV. The import/clone staging dir and the canonical boxes dir
/// can live on different filesystems (e.g. a tmpfs scratch area vs the on-disk
/// data dir), where a plain `rename()` fails with "Invalid cross-device link".
fn move_dir_cross_fs(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    match std::fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
            copy_dir_recursive(src, dst)?;
            std::fs::remove_dir_all(src)
        }
        Err(e) => Err(e),
    }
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

    /// Abstract factory for boxes' network control backends (the one place a
    /// concrete backend is chosen). Boxes create their backend through this, so
    /// no call site names a concrete backend — see [`crate::net::NetworkBackendFactory`].
    pub(crate) network_factory: Arc<dyn crate::net::NetworkBackendFactory>,

    /// Optional warm VM pool manager for two-stage boot acceleration.
    pub(crate) warm_pool: Option<Arc<WarmPoolManager>>,

    /// Runtime filesystem lock (held for lifetime). Prevent from multiple process run on same
    /// BOXLITE_HOME directory
    pub(crate) _runtime_lock: RuntimeLock,

    // ========================================================================
    // SHUTDOWN COORDINATION
    // ========================================================================
    /// Cancellation token for coordinated shutdown.
    /// When cancelled, all in-flight operations should terminate gracefully.
    /// Use `.is_cancelled()` for sync checks, `.cancelled()` for async select!.
    /// Child tokens are passed to each box via `.child_token()`.
    pub(crate) shutdown_token: CancellationToken,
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
}

impl RuntimeImpl {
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
    /// not exercise VM or hypervisor operations.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn new_for_test(options: BoxliteOptions) -> BoxliteResult<SharedRuntimeImpl> {
        Self::initialize(options, ExperimentalFeatures::default())
    }

    /// Like [`Self::new_for_test`], with explicit experimental opt-ins.
    #[cfg(all(test, feature = "native", target_os = "linux", target_arch = "x86_64"))]
    pub(crate) fn new_for_test_with_features(
        options: BoxliteOptions,
        experimental_features: ExperimentalFeatures,
    ) -> BoxliteResult<SharedRuntimeImpl> {
        Self::initialize(options, experimental_features)
    }

    /// Build a test runtime with an attached `WarmPoolManager`.
    #[cfg(test)]
    pub(crate) fn new_for_test_with_warm_pool(
        options: BoxliteOptions,
        warm_pool: WarmPoolConfig,
    ) -> BoxliteResult<SharedRuntimeImpl> {
        Self::initialize_with_warm_pool(options, ExperimentalFeatures::default(), Some(warm_pool))
    }

    pub(super) fn initialize(
        options: BoxliteOptions,
        experimental_features: ExperimentalFeatures,
    ) -> BoxliteResult<SharedRuntimeImpl> {
        let warm_pool_config = match &options.warm_pool {
            Some(warm_pool) => {
                warm_pool.validate()?;
                Some(WarmPoolConfig::from(warm_pool))
            }
            None => None,
        };
        Self::initialize_with_warm_pool(options, experimental_features, warm_pool_config)
    }

    /// Initialize a runtime with an optional internal [`WarmPoolConfig`].
    ///
    /// Never spawns Tokio tasks synchronously; background warming and the
    /// TTL/health reaper start lazily on the first async pool operation.
    pub(crate) fn initialize_with_warm_pool(
        options: BoxliteOptions,
        experimental_features: ExperimentalFeatures,
        warm_pool_config: Option<WarmPoolConfig>,
    ) -> BoxliteResult<SharedRuntimeImpl> {
        // Validate Early: Check preconditions before expensive work
        if !options.home_dir.is_absolute() {
            return Err(BoxliteError::Internal(format!(
                "home_dir must be absolute path, got: {}",
                options.home_dir.display()
            )));
        }
        // Before the home exists, so a bad proxy or warm-pool config leaves nothing behind.
        if let Some(proxy) = &options.image_registry_proxy {
            crate::images::image_registry_proxy::validate(proxy)?;
        }
        if let Some(pool_config) = &warm_pool_config {
            pool_config.validate()?;
        }

        // Configure bind mount support based on platform
        #[cfg(target_os = "linux")]
        let fs_config = FsLayoutConfig::with_bind_mount();
        #[cfg(not(target_os = "linux"))]
        let fs_config = FsLayoutConfig::without_bind_mount();

        let layout = FilesystemLayout::new(options.home_dir.clone(), fs_config);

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

        // Initialize lock manager for per-entity multiprocess-safe locking
        let lock_manager: Arc<dyn LockManager> =
            Arc::new(FileLockManager::new(layout.locks_dir()).map_err(|e| {
                BoxliteError::Storage(format!(
                    "Failed to initialize lock manager at {}: {}",
                    layout.locks_dir().display(),
                    e
                ))
            })?);

        let disk_lock_manager: Arc<dyn LockManager> =
            Arc::new(FileLockManager::new(layout.disk_locks_dir())?);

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

        let runtime_metrics = RuntimeMetricsStorage::new();
        let shutdown_token = CancellationToken::new();
        let inner = Arc::new_cyclic(|weak| {
            let warm_pool = warm_pool_config.map(|config| {
                WarmPoolManager::new(
                    config,
                    weak.clone(),
                    runtime_metrics.clone(),
                    &shutdown_token,
                )
                .expect("warm_pool_config validated before runtime construction")
            });
            Self {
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
                runtime_metrics,
                experimental_features,
                base_disk_mgr,
                snapshot_mgr,
                lock_manager,
                disk_lock_manager,
                sync_cleanup_pending: AtomicBool::new(false),
                network_factory: crate::net::default_factory(),
                warm_pool,
                _runtime_lock: runtime_lock,
                shutdown_token,
            }
        });

        tracing::debug!("initialized runtime");

        // Reap crashed/orphaned warm VM carriers before box recovery so any
        // committed box whose disk still lives in `warm_vms/` is archived into
        // `boxes/{box_id}` before `recover_boxes()` inspects box directories.
        inner.reap_warm_vms()?;

        // Recover boxes from database
        for (bx, shim) in inner.recover_boxes()? {
            inner
                .watchers
                .arm(&bx, &bx.state.read(), None, Some(shim))?;
        }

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
        let (litebox, _created) = self
            .create_inner(options, name, false, |_| std::future::ready(()))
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
            .create_inner(options, name, false, post_persist)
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
        self.create_inner(options, name, true, |_| std::future::ready(()))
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
        mut post_persist: F,
    ) -> BoxliteResult<(LiteBox, bool)>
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
            // Check DB for existing name — use lookup_box to get full (config, state)
            // so we can build the LiteBox directly without a second lookup
            if let Some(ref name) = name {
                let observed_epoch = self.sync_state.read().unwrap().removal_epoch;
                if let Some((config, state)) = self.box_manager.lookup_box(name)? {
                    if reuse_existing {
                        let Some(adopted) = self.adopt_existing_box_if_epoch(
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
                )
                .await
            {
                // TOCTOU race recovery: lookup_box (line ~268) and add_box are
                // separate non-atomic operations. Between them, another concurrent
                // caller can complete the full create path and persist first:
                //
                //   Task A: lookup("w") → None     Task B: lookup("w") → None
                //   Task A: add_box() → Ok         Task B: add_box() → Err (duplicate)
                //
                // When reuse_existing=true, recover by re-reading the winner's box.
                if reuse_existing && let Some(ref name) = name {
                    let observed_epoch = self.sync_state.read().unwrap().removal_epoch;
                    if let Some((config, state)) = self.box_manager.lookup_box(name)? {
                        let Some(adopted) = self.adopt_existing_box_if_epoch(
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

            return Ok((litebox_from_impl(box_impl)?, true));
        }
    }

    /// Adopt a box found either by the initial lookup or duplicate-create recovery
    /// when no removal completed since the DB lookup.
    fn adopt_existing_box_if_epoch(
        self: &Arc<Self>,
        requested: &BoxOptions,
        config: BoxConfig,
        state: BoxState,
        expected_epoch: u64,
    ) -> BoxliteResult<Option<(LiteBox, bool)>> {
        Self::check_options_compatibility(requested, &config)?;
        let Some((box_impl, _)) =
            self.try_get_or_create_box_impl_if_epoch(config, state, expected_epoch)
        else {
            return Ok(None);
        };
        Ok(Some((litebox_from_impl(box_impl)?, false)))
    }

    /// Reject reuse when the request disagrees with the box's stored options.
    ///
    /// Only the capability policy is compared: silently adopting a box whose
    /// privileges differ from the request is the case that matters for safety.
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
        let engine = requested.advanced.engine.unwrap_or_default();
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

        loop {
            // Check in-memory cache first (for boxes created but not yet persisted)
            let observed_epoch = {
                let sync = self.sync_state.read().unwrap();

                // Try as BoxID first
                if let Some(box_id) = BoxID::parse(id_or_name)
                    && let Some(weak) = sync.active_boxes_by_id.get(&box_id)
                    && let Some(strong) = weak.upgrade()
                {
                    tracing::trace!(box_id = %box_id, "Found box in cache by ID");
                    return Ok(Some(litebox_from_impl(strong)?));
                }

                // Try as name
                if let Some(weak) = sync.active_boxes_by_name.get(id_or_name)
                    && let Some(strong) = weak.upgrade()
                {
                    tracing::trace!(name = %id_or_name, "Found box in cache by name");
                    return Ok(Some(litebox_from_impl(strong)?));
                }

                sync.removal_epoch
            };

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
    pub fn remove(&self, id_or_name: &str, force: bool) -> BoxliteResult<()> {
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
        let cached_box = {
            let sync = self.sync_state.read().unwrap();

            // Try as BoxID first
            if let Some(box_id) = BoxID::parse(id_or_name)
                && let Some(weak) = sync.active_boxes_by_id.get(&box_id)
                && let Some(strong) = weak.upgrade()
            {
                Some(strong)
            } else if let Some(weak) = sync.active_boxes_by_name.get(id_or_name) {
                weak.upgrade()
            } else {
                None
            }
        };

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
    pub async fn shutdown(&self, timeout: Option<i32>) -> BoxliteResult<()> {
        // Check if already shut down (idempotent)
        if self.shutdown_token.is_cancelled() {
            return Ok(());
        }

        tracing::info!("Initiating runtime shutdown");

        // Cancel the shutdown token - marks shutdown and signals all in-flight operations
        self.shutdown_token.cancel();
        self.watchers.reap_pending_exits();

        // Convert timeout to duration before draining warm pool and active boxes.
        let timeout_duration = timeout_to_duration(timeout);

        // Drain warm pool carriers before the empty-boxes early return so idle
        // warm VMs are always cleaned up even when no boxes are active.
        if let Some(pool) = &self.warm_pool {
            self.sync_cleanup_pending.store(true, Ordering::Release);
            pool.drain(timeout_duration).await;
        }

        // Collect all active non-detached boxes
        let active_boxes: Vec<SharedBoxImpl> = {
            let sync = self.sync_state.read().unwrap();
            sync.active_boxes_by_id
                .values()
                .filter_map(|weak| weak.upgrade())
                .filter(|box_impl| !box_impl.config.options.detach)
                .collect()
        };

        if active_boxes.is_empty() {
            self.sync_cleanup_pending.store(false, Ordering::Release);
            tracing::info!("No active boxes to shutdown");
            return Ok(());
        }

        tracing::info!(count = active_boxes.len(), "Stopping active boxes");

        // Stop all boxes concurrently
        let stop_futures = active_boxes.iter().map(|box_impl| {
            let box_id = box_impl.id().to_string();
            async move {
                let result = if let Some(duration) = timeout_duration {
                    tokio::time::timeout(duration, box_impl.stop()).await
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
        let mut errors = Vec::new();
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

        if errors.is_empty() {
            self.sync_cleanup_pending.store(false, Ordering::Release);
            tracing::info!("Runtime shutdown complete");
            Ok(())
        } else {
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
        // Idempotent parallel warm-pool drain (pure std::thread::scope, no Tokio).
        if let Some(pool) = &self.warm_pool {
            pool.drain_sync();
        }
        if self.shutdown_token.is_cancelled() && !self.sync_cleanup_pending.load(Ordering::Acquire)
        {
            return;
        }
        self.shutdown_token.cancel();
        self.watchers.reap_pending_exits();
        self.sync_cleanup_pending.store(false, Ordering::Release);

        let boxes = match self.box_manager.all_boxes(true) {
            Ok(b) => b,
            Err(e) => {
                self.sync_cleanup_pending.store(true, Ordering::Release);
                eprintln!("[boxlite] Failed to query boxes during sync shutdown: {e}");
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
            if state.status != BoxStatus::Running {
                continue;
            }
            let Some(run) = BoxRun::from_state(&state) else {
                continue;
            };
            let pid = run.pid;
            if self.watchers.exit_observed(&config.id, run) || !crate::util::is_process_alive(pid) {
                continue;
            }

            eprintln!(
                "[boxlite] Auto-stopping non-detached box: id={}, pid={pid}",
                config.id
            );

            // SIGTERM triggers shim's graceful shutdown handler (Guest.Shutdown RPC)
            unsafe {
                libc::kill(pid as i32, libc::SIGTERM);
            }

            // Wait for shim to finish graceful shutdown (3s guest RPC + margin)
            let start = std::time::Instant::now();
            let timeout = std::time::Duration::from_secs(5);
            loop {
                if !crate::util::is_process_alive(pid) {
                    break;
                }
                if start.elapsed() > timeout {
                    eprintln!(
                        "[boxlite] Shim didn't exit after SIGTERM, force killing: id={}, pid={pid}",
                        config.id
                    );
                    crate::util::kill_process(pid);
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }

            let box_layout = self
                .layout
                .box_layout(config.id.as_str(), false)
                .expect("box_layout is infallible");

            if let Some((vm_id, carrier_layout)) = self.find_claimed_carrier(&config.id) {
                crate::jailer::reap_box(&vm_id);
                let preserve_payload = !config.options.removes_on_stop();
                if let Err(err) = crate::runtime::carrier::archive_carrier_dir(
                    &carrier_layout,
                    &box_layout,
                    Some(config.container.id.as_str()),
                    preserve_payload,
                ) {
                    tracing::warn!(
                        box_id = %config.id,
                        vm_id = %vm_id,
                        error = %err,
                        "Failed to archive warm VM carrier during sync shutdown"
                    );
                }
            }

            // The third way a box dies, and it must report the exit code like the
            // other two. `stop()` records it, and so does the live watcher — but
            // this path is the one a *non-detached* box takes when its runtime
            // goes away, which is every `boxlite create` + `boxlite start`. Left
            // as a bare `mark_stop()`, it marked the box Stopped with no code, and
            // `recover_boxes` could not backfill it afterwards (its branch only
            // fires on a box still marked Running). `inspect .State.ExitCode`
            // answered 0 for a command that exited 23.
            record_main_command_exit(
                &mut state,
                &box_layout.container_exit_file(config.container.id.as_str()),
            );
            let _ = self.box_manager.save_box(&config.id, &state);

            let _ = std::fs::remove_file(box_layout.pid_file_path());
        }
    }

    // ========================================================================
    // INTERNAL - BOX OPERATIONS
    // ========================================================================

    /// Resolve an ID or name to the actual box ID.
    ///
    /// Checks in-memory cache first (for boxes not yet persisted), then database.
    fn resolve_id(&self, id_or_name: &str) -> BoxliteResult<BoxID> {
        // Check in-memory cache first
        {
            let sync = self.sync_state.read().unwrap();

            // Try as BoxID first
            if let Some(box_id) = BoxID::parse(id_or_name)
                && let Some(weak) = sync.active_boxes_by_id.get(&box_id)
                && weak.upgrade().is_some()
            {
                return Ok(box_id);
            }

            // Try as name
            if let Some(weak) = sync.active_boxes_by_name.get(id_or_name)
                && let Some(strong) = weak.upgrade()
            {
                return Ok(strong.id().clone());
            }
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
    pub(crate) fn remove_box(&self, id: &BoxID, force: bool) -> BoxliteResult<()> {
        crate::litebox::box_impl::BoxImpl::try_with_operation(self, id, || {
            self.remove_box_locked(id, force)
        })
    }

    #[cfg(test)]
    pub(crate) fn remove_box_with_before_stop_hook<F>(
        &self,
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
    fn cached_box_impl(&self, id: &BoxID) -> Option<SharedBoxImpl> {
        let sync = self.sync_state.read().unwrap();
        sync.active_boxes_by_id
            .get(id)
            .and_then(|weak| weak.upgrade())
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
    pub(crate) fn remove_box_locked(&self, id: &BoxID, force: bool) -> BoxliteResult<()> {
        self.remove_box_locked_inner(id, force, || {})
    }

    fn remove_box_locked_inner<F>(
        &self,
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
            let state = box_impl.state.read();
            if state.lock_id.is_some() {
                // Persisted box missing from DB: a concurrent removal already deleted the DB row
                // and owns cleanup and exec token termination.
                return Err(BoxliteError::NotFound(id.to_string()));
            }
            if state.status.is_active() && !force {
                return Err(BoxliteError::InvalidState(format!(
                    "cannot remove active box {} (status: {:?}). Use force=true to stop first",
                    id, state.status
                )));
            }
            drop(state);

            // 1. Remove all base disk refs for this box (returns affected base IDs for GC)
            let affected_base_ids = self
                .base_disk_mgr
                .store()
                .remove_all_refs_for_box(id.as_ref())
                .unwrap_or_default();

            // 2. Delete container disk file
            let disks_dir = box_impl.config.box_home.join("disks");
            let container = disks_dir.join(crate::disk::constants::filenames::CONTAINER_DISK);
            let _ = std::fs::remove_file(&container);

            // 3. Remove all snapshots for this box (files + DB records).
            self.snapshot_mgr
                .remove_all_for_box(id.as_ref(), &box_impl.config.box_home);

            // 4. GC each affected base (may cascade to parents)
            for base_id in affected_base_ids {
                self.gc_removed_box_base(id, &base_id);
            }

            // Invalidate cache and finish exec tokens atomically
            self.finish_removed_box_state(id, box_impl.config.name.as_deref(), force);

            // Delete box directory + its socket binding symlink
            box_impl.config.sockets().remove();
            let box_home = &box_impl.config.box_home;
            if box_home.exists()
                && let Err(e) = std::fs::remove_dir_all(box_home)
            {
                tracing::warn!(
                    box_id = %id,
                    path = %box_home.display(),
                    error = %e,
                    "Failed to cleanup box directory"
                );
            }

            tracing::info!(box_id = %id, "Removed in-memory box");
            return Ok(());
        }

        // Box not found anywhere
        Err(BoxliteError::NotFound(id.to_string()))
    }

    /// Other boxes can fork or move a backing file between directories. Keep their
    /// disk admissions stable from the first header read through the final unlink.
    /// Removal owns the victim's admission; a busy clone keeps its creator's admission
    /// through registration, even if its client has dropped the request.
    fn gc_removed_box_base(&self, removed: &BoxID, base_id: &crate::BaseDiskID) {
        let store = self.base_disk_mgr.store();
        if store.has_dependents(base_id).unwrap_or(true) {
            return;
        }
        let Ok(Some(base)) = store.find_by_id(base_id) else {
            return;
        };

        let disk_admissions = || -> Option<Vec<_>> {
            let mut admissions: Vec<_> = self
                .box_manager
                .all_boxes(true)
                .ok()?
                .into_iter()
                .filter(|(config, _)| &config.id != removed)
                .map(|(config, state)| Some((config.id, state.lock_id?)))
                .collect::<Option<_>>()?;
            if let Some(creator) = admissions
                .iter()
                .position(|(id, _)| id.as_str() == base.source_box_id())
            {
                admissions.swap(0, creator);
            }
            Some(admissions)
        };
        let Some(admissions) = disk_admissions() else {
            return;
        };
        let Some(lockers) = admissions
            .iter()
            .map(|(_, id)| self.disk_lock_manager.retrieve(*id).ok())
            .collect::<Option<Vec<_>>>()
        else {
            return;
        };
        let Some(_guards) = lockers
            .iter()
            .map(|locker| crate::lock::ReadLockGuard::try_new(locker.as_ref()))
            .collect::<Option<Vec<_>>>()
        else {
            return;
        };

        // A clone can commit or a lock ID can be recycled while acquiring the guards.
        if disk_admissions().as_ref() != Some(&admissions) {
            return;
        }
        let boxes_dir = self.layout.boxes_dir();
        self.base_disk_mgr.try_gc_base(base_id, &boxes_dir);
    }

    /// Caller must hold this box's lifecycle and disk write admissions and pass
    /// its refreshed config/state and the admitted lock ID.
    pub(crate) fn remove_box_holding_admissions(
        &self,
        id: &BoxID,
        force: bool,
        config: BoxConfig,
        state: BoxState,
        lock_id: crate::lock::LockId,
    ) -> BoxliteResult<()> {
        self.remove_box_holding_admissions_inner(id, force, config, state, lock_id, || {})
    }

    fn remove_box_holding_admissions_inner<F>(
        &self,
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
        if state.status.is_active() || state.pid.is_some() {
            if force {
                // Evict cached handle/token and cancel in-flight exec waiters before
                // tearing down the VM/shim so transport/Wait failures observe shutdown
                // cancellation without leaving a cancelled parent token or stale cache
                // behind if a subsequent DB save/remove fails.
                let (evicted_carrier, token) = {
                    let mut sync = self.sync_state.write().unwrap();
                    let evicted_carrier = sync
                        .active_boxes_by_id
                        .remove(id)
                        .and_then(|bx| bx.upgrade())
                        .and_then(|bx| bx.take_carrier());
                    if let Some(name) = config.name.as_deref() {
                        sync.active_boxes_by_name.remove(name);
                    }
                    let token = sync.box_exec_tokens.remove(id);
                    (evicted_carrier, token)
                };
                let carrier = evicted_carrier.or_else(|| {
                    self.find_claimed_carrier(id).map(|(vm_id, layout)| {
                        crate::runtime::carrier::VmCarrier::new(vm_id, layout)
                    })
                });
                let target_vm_id = carrier
                    .as_ref()
                    .map(|c| c.vm_id().clone())
                    .unwrap_or_else(|| config.id.clone());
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
                let run = BoxRun::from_state(&state);
                let observed = run.filter(|&run| self.watchers.exit_observed(id, run));
                let stopped = if observed.is_some() {
                    crate::jailer::reap_box(&target_vm_id);
                    true
                } else if let Some(pid) = state.pid {
                    tracing::info!(
                        box_id = %id,
                        vm_id = %target_vm_id,
                        pid = pid,
                        "Force stopping box process tree"
                    );
                    let mut handler = ShimHandler::from_pid(pid, target_vm_id.clone());
                    handler.stop().is_ok()
                } else {
                    false
                };
                if let Some(carrier) = carrier
                    && (stopped || state.pid.is_none())
                    && let Err(err) = carrier.cleanup_only()
                {
                    tracing::warn!(
                        box_id = %id,
                        vm_id = %carrier.vm_id(),
                        error = %err,
                        "Failed to clean up warm VM carrier during force remove"
                    );
                }
                // Update status to stopped and save
                state.set_status(BoxStatus::Stopped);
                state.set_pid(None);
                self.box_manager.save_box(id, &state)?;
                if let Some(run) = observed {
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
        let affected_base_ids = self
            .base_disk_mgr
            .store()
            .remove_all_refs_for_box(id.as_ref())
            .unwrap_or_default();

        // 2. Delete container disk file
        let disks_dir = config.box_home.join("disks");
        let container = disks_dir.join(crate::disk::constants::filenames::CONTAINER_DISK);
        let _ = std::fs::remove_file(&container);

        // 3. Remove all snapshots for this box (files + DB records).
        self.snapshot_mgr
            .remove_all_for_box(id.as_ref(), &config.box_home);

        // 4. GC each affected base (may cascade to parents)
        for base_id in affected_base_ids {
            self.gc_removed_box_base(id, &base_id);
        }

        // Delete box directory + its socket binding symlink
        config.sockets().remove();
        let box_home = config.box_home;
        if box_home.exists()
            && let Err(e) = std::fs::remove_dir_all(&box_home)
        {
            tracing::warn!(
                box_id = %id,
                path = %box_home.display(),
                error = %e,
                "Failed to cleanup box directory"
            );
        }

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
        let config = BoxConfig {
            id: box_id,
            name,
            created_at: now,
            container,
            options: options.clone(),
            engine_kind: options.advanced.engine.unwrap_or_default(),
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
    /// the canonical `boxes_dir/<box_id>` path. The box is persisted with the
    /// given `initial_status` (typically `Stopped` for clone/import operations).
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
        initial_status: BoxStatus,
        resolved_image: Option<crate::images::ResolvedImage>,
        clone_dependency: Option<CloneDependency>,
    ) -> BoxliteResult<LiteBox> {
        use crate::litebox::config::ContainerRuntimeConfig;

        let box_id = BoxIDMint::mint();
        let container_id = ContainerID::new();
        let now = Utc::now();

        // Move staging dir to canonical path (cross-fs safe: staging may be on
        // a different filesystem than the boxes dir).
        let box_home = self.layout.boxes_dir().join(box_id.as_str());
        move_dir_cross_fs(&staging_dir, &box_home).map_err(|e| {
            BoxliteError::Storage(format!(
                "Failed to move {} to {}: {}",
                staging_dir.display(),
                box_home.display(),
                e
            ))
        })?;

        let engine_kind = options.advanced.engine.unwrap_or_default();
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
        state.set_status(initial_status);
        state.resolved_image = resolved_image;

        if let Err(e) = self
            .persist_box_with_locks(
                &mut config,
                &mut state,
                crate::volumes::VolumeReferenceMode::CanonicalId,
                clone_dependency,
            )
            .await
        {
            let _ = std::fs::remove_dir_all(&config.box_home);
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
        let (base_disk_id, source_admission) = clone_dependency
            .map(|dependency| {
                (
                    Some(dependency.base_disk_id),
                    Some(dependency.source_admission),
                )
            })
            .unwrap_or((None, None));
        let persist_task = tokio::task::spawn_blocking(move || {
            let _runtime = runtime;
            let _source_admission = source_admission;
            let result = match base_disk_id {
                Some(ref id) => store.add_clone_box_with_resolved_volumes(
                    &mut persisted_config,
                    &state_for_persist,
                    mode,
                    id,
                ),
                None => store.add_box_with_resolved_volumes(
                    &mut persisted_config,
                    &state_for_persist,
                    mode,
                ),
            };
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

    /// Find a warm-VM carrier directory in `warm_vms/` whose `.claimed_by` points to `box_id`.
    pub(crate) fn find_claimed_carrier(
        &self,
        box_id: &BoxID,
    ) -> Option<(BoxID, BoxFilesystemLayout)> {
        let warm_vms_dir = self.layout.warm_vms_dir();
        let entries = std::fs::read_dir(&warm_vms_dir).ok()?;
        for entry in entries.flatten() {
            let path = entry.path();
            if !std::fs::symlink_metadata(&path)
                .map(|m| m.is_dir())
                .unwrap_or(false)
            {
                continue;
            }
            let Some(vm_id) = entry.file_name().to_str().and_then(BoxID::parse) else {
                continue;
            };
            if matches!(
                crate::runtime::carrier::read_claimed_by(&path),
                Ok(Some(ref claimed)) if claimed == box_id
            ) {
                return Some((vm_id.clone(), self.layout.warm_vm_layout(vm_id.as_str())));
            }
        }
        None
    }

    /// Reap crashed or orphaned warm VM carrier directories under `warm_vms/`
    /// before `recover_boxes()` inspects `boxes/{box_id}`.
    fn reap_warm_vms(&self) -> BoxliteResult<()> {
        self.reap_warm_vms_with_stopper(|pid, vm_id| ShimHandler::from_pid(pid, vm_id).stop())
    }

    fn reap_warm_vms_with_stopper<F>(&self, stop_shim: F) -> BoxliteResult<()>
    where
        F: Fn(u32, BoxID) -> BoxliteResult<()>,
    {
        use crate::runtime::carrier::{CLAIMED_BY_TMP_FILE, archive_carrier_dir, read_claimed_by};
        use crate::util::PidFileReader;

        let warm_vms_dir = self.layout.warm_vms_dir();
        if !warm_vms_dir.exists() {
            return Ok(());
        }

        let reap_and_cleanup =
            |vm_id: &BoxID, layout: &BoxFilesystemLayout, live_pid: Option<u32>| {
                if let Some(pid) = live_pid
                    && let Err(err) = stop_shim(pid, vm_id.clone())
                {
                    tracing::warn!(
                        vm_id = %vm_id,
                        pid = pid,
                        error = %err,
                        "Failed to stop warm VM carrier shim; retaining carrier directory"
                    );
                    return;
                }
                crate::jailer::reap_box(vm_id);
                if let Err(err) = layout.cleanup() {
                    tracing::warn!(
                        vm_id = %vm_id,
                        error = %err,
                        "Failed to clean up warm VM carrier directory"
                    );
                }
            };

        let entries = std::fs::read_dir(&warm_vms_dir).map_err(|e| {
            BoxliteError::Storage(format!(
                "failed to read warm_vms dir {}: {e}",
                warm_vms_dir.display()
            ))
        })?;

        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if !meta.is_dir() {
                if let Err(e) = std::fs::remove_file(&path) {
                    tracing::warn!(path = %path.display(), error = %e, "Failed to remove stray entry in warm_vms/");
                }
                continue;
            }

            let Some(vm_id) = entry.file_name().to_str().and_then(BoxID::parse) else {
                tracing::warn!(path = %path.display(), "Removing warm_vms/ entry with invalid vm_id");
                let _ = std::fs::remove_dir_all(&path);
                continue;
            };

            let carrier_layout = self.layout.warm_vm_layout(vm_id.as_str());
            let tmp_marker = carrier_layout.root().join(CLAIMED_BY_TMP_FILE);
            if std::fs::symlink_metadata(&tmp_marker).is_ok() {
                let _ = std::fs::remove_file(&tmp_marker);
            }

            let live_pid = PidFileReader::at(carrier_layout.pid_file_path())
                .live_shim()
                .map(|s| s.identity().pid);

            let claimed_box_id = match read_claimed_by(carrier_layout.root()) {
                Ok(Some(box_id)) => box_id,
                Ok(None) => {
                    // Case A: unclaimed carrier.
                    reap_and_cleanup(&vm_id, &carrier_layout, live_pid);
                    continue;
                }
                Err(err) => {
                    // Case C: unreadable/empty/corrupt `.claimed_by`.
                    tracing::warn!(
                        vm_id = %vm_id,
                        error = %err,
                        "Corrupt .claimed_by in warm VM carrier; reaping carrier"
                    );
                    reap_and_cleanup(&vm_id, &carrier_layout, live_pid);
                    continue;
                }
            };

            let Some((config, state)) = self.box_manager.box_by_id(&claimed_box_id)? else {
                // Case B1: claimed box has no DB record.
                reap_and_cleanup(&vm_id, &carrier_layout, live_pid);
                continue;
            };

            if config.options.removes_on_stop() {
                // Case B2: ephemeral box will be deleted in recover_boxes() Phase 1.
                reap_and_cleanup(&vm_id, &carrier_layout, live_pid);
                continue;
            }

            if state.status.is_configured() && state.started_at.is_none() {
                // Case B3a: claimed but crashed before committing Running.
                reap_and_cleanup(&vm_id, &carrier_layout, live_pid);
                continue;
            }

            let box_layout = self.layout.box_layout(config.id.as_str(), false)?;
            if box_layout.disk_path().exists() {
                // Case B3b: target disk already exists; never overwrite it.
                let box_live_pid = PidFileReader::at(box_layout.pid_file_path())
                    .live_shim()
                    .map(|s| s.identity().pid);
                if let Some(pid) = live_pid {
                    if Some(pid) == box_live_pid {
                        tracing::warn!(
                            box_id = %claimed_box_id,
                            vm_id = %vm_id,
                            pid = pid,
                            "Carrier PID matches live box PID; skipping carrier stop"
                        );
                    } else if let Err(err) = stop_shim(pid, vm_id.clone()) {
                        tracing::warn!(
                            box_id = %claimed_box_id,
                            vm_id = %vm_id,
                            pid = pid,
                            error = %err,
                            "Failed to stop redundant warm VM carrier shim; retaining carrier"
                        );
                        continue;
                    } else {
                        crate::jailer::reap_box(&vm_id);
                    }
                } else {
                    crate::jailer::reap_box(&vm_id);
                }
                if let Err(err) = archive_carrier_dir(
                    &carrier_layout,
                    &box_layout,
                    Some(config.container.id.as_str()),
                    true,
                ) {
                    tracing::warn!(
                        box_id = %claimed_box_id,
                        vm_id = %vm_id,
                        error = %err,
                        "Failed to backfill logs and clean up redundant carrier"
                    );
                }
                continue;
            }

            if state.started_at.is_some() {
                // Case B3c: committed Running/Stopped/Failed box missing target disk.
                // If stopping a live carrier shim fails, abort recovery with Err so
                // `recover_boxes()` does not delete the active box row.
                if let Some(pid) = live_pid {
                    stop_shim(pid, vm_id.clone())?;
                }
                crate::jailer::reap_box(&vm_id);
                archive_carrier_dir(
                    &carrier_layout,
                    &box_layout,
                    Some(config.container.id.as_str()),
                    true,
                )?;
                continue;
            }

            reap_and_cleanup(&vm_id, &carrier_layout, live_pid);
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

        // Phase 0: Scan filesystem for orphaned directories (no DB record)
        // These can occur when:
        // - Box creation succeeded but DB persist failed
        // - Process crashed after directory creation but before DB insert
        // - Old boxes from before persistence was implemented
        self.cleanup_orphaned_directories()?;

        let persisted = self.box_manager.all_boxes(true)?;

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
            // Find the config to get box_home path
            if let Some((config, _)) = persisted.iter().find(|(c, _)| &c.id == box_id) {
                // Clean up box directory + binding symlink if they exist
                config.sockets().remove();
                if config.box_home.exists()
                    && let Err(e) = std::fs::remove_dir_all(&config.box_home)
                {
                    tracing::warn!(
                        box_id = %box_id,
                        path = %config.box_home.display(),
                        error = %e,
                        "Failed to cleanup box directory during recovery"
                    );
                }
            }

            // Remove from database
            if let Err(e) = self.box_manager.remove_box(box_id) {
                tracing::warn!(
                    box_id = %box_id,
                    error = %e,
                    "Failed to remove box from database during recovery cleanup"
                );
            }
        }

        if !boxes_to_remove.is_empty() {
            tracing::info!(
                "Cleaned up {} boxes during recovery (remove-on-stop or orphaned)",
                boxes_to_remove.len()
            );
        }

        // Phase 1.5: Recover any pending snapshots that were interrupted by a crash.
        {
            let boxes_dir = self.layout.boxes_dir();
            if boxes_dir.exists()
                && let Ok(entries) = std::fs::read_dir(&boxes_dir)
            {
                for entry in entries.flatten() {
                    if entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false) {
                        crate::litebox::local_snapshot::recover_pending_snapshot(&entry.path());
                    }
                }
            }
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
        for (config, mut state) in persisted {
            let box_id = &config.id;
            let original_status = state.status;
            let original_pid = state.pid;
            let original_lock_id = state.lock_id;
            if state.lock_id.is_none() {
                let lock_id = self.lock_manager.allocate()?;
                self.disk_lock_manager.allocate_and_retrieve(lock_id)?;
                state.set_lock_id(lock_id);
            }

            let box_layout = self.layout.box_layout(box_id.as_str(), false)?;
            let pid_path = box_layout.pid_file_path();
            let exit_path = box_layout.exit_file_path();
            let had_stale_exit = exit_path.exists();

            let shim = PidFileReader::at(&pid_path)
                .live_shim()
                .map(|record| record.identity());
            match shim {
                Some(record) => {
                    state.adopt_recovered_shim(record.pid);
                    if had_stale_exit {
                        stash_exit_file(&box_layout);
                        tracing::warn!(box_id = %box_id, pid = record.pid, "Stashed exit file from an earlier lifecycle");
                    }
                    if record.start_time.is_none() {
                        tracing::warn!(box_id = %box_id, pid = record.pid, "Recovered legacy shim without a start-time fingerprint");
                    } else {
                        tracing::info!(box_id = %box_id, pid = record.pid, "Recovered running box from PID file");
                    }
                }
                None => {
                    // PID is dead or missing — clean the stale PID file.
                    let _ = std::fs::remove_file(&pid_path);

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
                        // The container id lives in the box *config*
                        // (BoxState.container_id is never persisted).
                        record_main_command_exit(
                            &mut state,
                            &box_layout.container_exit_file(config.container.id.as_str()),
                        );
                        tracing::warn!(
                            box_id = %box_id,
                            exit_code = ?state.exit_code,
                            "Shim not verifiable (file missing, process dead, or PID reuse); \
                             marked Stopped"
                        );
                    }
                }
            }

            // Save updated state to database if changed
            if state.status != original_status
                || state.pid != original_pid
                || state.lock_id != original_lock_id
            {
                self.box_manager.save_box(box_id, &state)?;
            }
            if let Some(shim) = shim {
                let (bx, _) = self.get_or_create_box_impl(config, state);
                watchers.push((bx, shim));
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
            .all_boxes(false)?
            .into_iter()
            .map(|(cfg, _)| cfg.id.to_string())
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
            if let Err(e) = std::fs::remove_dir_all(&orphan_dir) {
                tracing::error!(
                    box_id = %orphan_id,
                    path = %orphan_dir.display(),
                    error = %e,
                    "Failed to remove orphaned box directory"
                );
            }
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

async fn sanitize_local_options(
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
    async fn create_volume(&self, name: Option<&str>) -> BoxliteResult<crate::volumes::VolumeInfo> {
        if self.0.shutdown_token.is_cancelled() {
            return Err(BoxliteError::Stopped(
                "Cannot create volume: runtime is shut down".into(),
            ));
        }
        let store = self.0.local_volume_store.clone();
        let name = name.map(str::to_owned);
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
        // shutdown_sync() logs per-box when it actually stops something.
        self.shutdown_sync();
        self.watchers.runtime_dropped.cancel();
    }
}

// ============================================================================
// TESTS
// ============================================================================

#[cfg(test)]
mod tests {
    mod watcher_recovery;

    use super::*;
    use crate::experimental::custom_kernel::KernelOptions;
    use crate::litebox::config::{BoxConfig, ContainerRuntimeConfig};
    use crate::runtime::backend::RuntimeBackend;
    use crate::runtime::images::ImageBackend;
    use crate::runtime::options::{RootfsSpec, VolumeSpec};
    use crate::runtime::volumes::VolumeBackend;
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
    fn create_test_runtime() -> (SharedRuntimeImpl, TempDir) {
        let temp_dir = TempDir::new_in("/tmp").expect("Failed to create temp dir");
        let options = BoxliteOptions {
            home_dir: temp_dir.path().to_path_buf(),
            image_registries: vec![],
            ..Default::default()
        };
        let runtime = RuntimeImpl::new_for_test(options).expect("Failed to create runtime");
        (runtime, temp_dir)
    }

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
            .create_volume(Some("workspace"))
            .await
            .expect("create a local volume");
        assert_eq!(created.name, "workspace");
        assert_eq!(
            created.id,
            uuid::Uuid::parse_str(&created.id).unwrap().to_string()
        );
        assert_eq!(created.size_bytes, None);

        let error = local
            .create_volume(Some("workspace"))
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
        let volume = local.create_volume(Some("workspace")).await.unwrap();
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
        let volume = local.create_volume(Some("workspace")).await.unwrap();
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
    fn running_state(pid: u32) -> BoxState {
        let mut state = BoxState::new();
        state.status = BoxStatus::Running;
        state.pid = Some(pid);
        state
    }

    /// Spawn a dummy sleep process and return its PID.
    fn spawn_dummy_process() -> (u32, std::process::Child) {
        let child = std::process::Command::new("sleep")
            .arg("300")
            .spawn()
            .expect("Failed to spawn dummy process");
        let pid = child.id();
        (pid, child)
    }

    struct ChildGuard(std::process::Child);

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
    fn test_box_config_in_layout(detach: bool, runtime: &RuntimeImpl) -> BoxConfig {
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
    fn write_pid_file_with_fingerprint(pid_file: &std::path::Path, pid: u32) {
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
        native_advanced.engine = Some(crate::vmm::VmmKind::Native);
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

        // mark_stop runs for non-Configured states; Failed -> Stopped.
        let (_, db_state) = runtime.box_manager.box_by_id(&config.id).unwrap().unwrap();
        assert_eq!(db_state.status, BoxStatus::Stopped);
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

    // ====================================================================
    // Warm VM carrier crash reaping (`reap_warm_vms`) — all 7 scenarios
    // ====================================================================

    fn write_carrier_pid(layout: &BoxFilesystemLayout, pid: u32, start_time: Option<u64>) {
        let writer = crate::util::PidFileWriter::at(&layout.pid_file_path()).unwrap();
        writer
            .write_shim(&crate::util::ShimPidRecord::with_runtime_port_control(
                crate::util::PidRecord { pid, start_time },
            ))
            .unwrap();
    }

    fn setup_carrier_with_payload(
        runtime: &RuntimeImpl,
        vm_id: &BoxID,
        disk_bytes: &[u8],
        log_bytes: &[u8],
        cid: Option<&str>,
    ) -> BoxFilesystemLayout {
        runtime.layout.ensure_warm_vms_dir().unwrap();
        let layout = runtime.layout.warm_vm_layout(vm_id.as_str());
        layout.prepare().unwrap();
        std::fs::write(layout.disk_path(), disk_bytes).unwrap();
        std::fs::write(layout.logs_dir().join("console.log"), log_bytes).unwrap();
        if let Some(cid) = cid {
            let exit_path = layout.container_exit_file(cid);
            std::fs::create_dir_all(exit_path.parent().unwrap()).unwrap();
            std::fs::write(&exit_path, r#"{"exit_code":17}"#).unwrap();
        }
        layout
    }

    #[test]
    fn test_reap_warm_vms_scenarios_a_c_b1_b2_b3a() {
        let (runtime, _dir) = create_test_runtime();
        runtime.layout.ensure_warm_vms_dir().unwrap();

        // Stray non-directory file + invalid vm_id directory under warm_vms/.
        let stray_file = runtime.layout.warm_vms_dir().join("stray.txt");
        std::fs::write(&stray_file, b"stray").unwrap();
        let invalid_dir = runtime.layout.warm_vms_dir().join("bad..id");
        std::fs::create_dir_all(&invalid_dir).unwrap();

        // Scenario A: unclaimed carrier with a real live child process (`sleep`) + stray `.claimed_by.tmp`.
        let vm_a = crate::runtime::carrier::mint_warm_vm_id();
        let layout_a = setup_carrier_with_payload(&runtime, &vm_a, b"disk-a", b"log-a", None);
        std::fs::write(
            layout_a
                .root()
                .join(crate::runtime::carrier::CLAIMED_BY_TMP_FILE),
            b"partial",
        )
        .unwrap();
        let mut child_a = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .expect("spawn sleep");
        let pid_a = child_a.id();
        write_carrier_pid(&layout_a, pid_a, crate::util::process_start_time(pid_a));

        // Scenario C: corrupt `.claimed_by` with stale/nonexistent PID.
        let vm_c = crate::runtime::carrier::mint_warm_vm_id();
        let layout_c = setup_carrier_with_payload(&runtime, &vm_c, b"disk-c", b"log-c", None);
        std::fs::write(
            layout_c
                .root()
                .join(crate::runtime::carrier::CLAIMED_BY_FILE),
            [0xff, 0xfe],
        )
        .unwrap();
        write_carrier_pid(&layout_c, 999_999, Some(1));

        // Scenario B1: valid `.claimed_by` pointing to a box_id absent from DB.
        let vm_b1 = crate::runtime::carrier::mint_warm_vm_id();
        let layout_b1 = setup_carrier_with_payload(&runtime, &vm_b1, b"disk-b1", b"log-b1", None);
        let mut carrier_b1 = crate::runtime::carrier::VmCarrier::new(vm_b1, layout_b1.clone());
        carrier_b1.mark_claimed(&BoxIDMint::mint()).unwrap();

        // Scenario B2: valid `.claimed_by` pointing to a `removes_on_stop() == true` box.
        let mut cfg_b2 = test_box_config_in_layout(false, &runtime);
        cfg_b2.options.auto_delete = Some(1);
        assert!(cfg_b2.options.removes_on_stop());
        let mut st_b2 = BoxState::new();
        st_b2.set_status(BoxStatus::Running);
        st_b2.mark_started();
        runtime.box_manager.add_box(&cfg_b2, &st_b2).unwrap();
        let vm_b2 = crate::runtime::carrier::mint_warm_vm_id();
        let layout_b2 = setup_carrier_with_payload(&runtime, &vm_b2, b"disk-b2", b"log-b2", None);
        let mut carrier_b2 = crate::runtime::carrier::VmCarrier::new(vm_b2, layout_b2.clone());
        carrier_b2.mark_claimed(&cfg_b2.id).unwrap();

        // Scenario B3a: `removes_on_stop() == false`, `Configured`, `started_at.is_none()`.
        let cfg_b3a = test_box_config_in_layout(false, &runtime);
        let st_b3a = BoxState::new();
        assert_eq!(st_b3a.status, BoxStatus::Configured);
        assert!(st_b3a.started_at.is_none());
        runtime.box_manager.add_box(&cfg_b3a, &st_b3a).unwrap();
        let vm_b3a = crate::runtime::carrier::mint_warm_vm_id();
        let layout_b3a =
            setup_carrier_with_payload(&runtime, &vm_b3a, b"disk-b3a", b"log-b3a", None);
        let mut carrier_b3a = crate::runtime::carrier::VmCarrier::new(vm_b3a, layout_b3a.clone());
        carrier_b3a.mark_claimed(&cfg_b3a.id).unwrap();

        runtime.reap_warm_vms().unwrap();
        let _ = child_a.wait();

        assert!(!stray_file.exists());
        assert!(!invalid_dir.exists());
        assert!(!crate::util::is_process_alive(pid_a));
        assert!(!layout_a.root().exists());
        assert!(!layout_c.root().exists());
        assert!(!layout_b1.root().exists());
        assert!(!layout_b2.root().exists());
        assert!(!layout_b3a.root().exists());

        // B3a must NOT archive disk and must keep box Configured.
        let box_b3a_layout = runtime
            .layout
            .box_layout(cfg_b3a.id.as_str(), false)
            .unwrap();
        assert!(!box_b3a_layout.disk_path().exists());
        let (_, st_after) = runtime.box_manager.box_by_id(&cfg_b3a.id).unwrap().unwrap();
        assert_eq!(st_after.status, BoxStatus::Configured);
    }

    #[test]
    fn test_reap_warm_vms_scenario_b3b_never_overwrites_existing_disk() {
        let (runtime, _dir) = create_test_runtime();
        let cfg = test_box_config_in_layout(false, &runtime);
        let mut st = BoxState::new();
        st.set_status(BoxStatus::Stopped);
        st.mark_started();
        runtime.box_manager.add_box(&cfg, &st).unwrap();

        let box_layout = runtime.layout.box_layout(cfg.id.as_str(), false).unwrap();
        std::fs::create_dir_all(box_layout.disks_dir()).unwrap();
        std::fs::write(box_layout.disk_path(), b"canonical-box-disk").unwrap();

        let vm_id = crate::runtime::carrier::mint_warm_vm_id();
        let carrier_layout =
            setup_carrier_with_payload(&runtime, &vm_id, b"stale-carrier-disk", b"extra-log", None);
        let mut carrier = crate::runtime::carrier::VmCarrier::new(vm_id, carrier_layout.clone());
        carrier.mark_claimed(&cfg.id).unwrap();

        runtime.reap_warm_vms().unwrap();

        assert!(!carrier_layout.root().exists());
        assert_eq!(
            std::fs::read(box_layout.disk_path()).unwrap(),
            b"canonical-box-disk"
        );
        assert_eq!(
            std::fs::read(box_layout.logs_dir().join("console.log")).unwrap(),
            b"extra-log"
        );
    }

    #[test]
    fn test_reap_warm_vms_scenario_b3c_archives_for_recover_boxes_and_aborts_on_stop_err() {
        let (runtime, _dir) = create_test_runtime();

        // B3c success: Running box with missing `boxes/{box_id}` gets archived before `recover_boxes()`.
        let cfg_ok = test_box_config_in_layout(false, &runtime);
        let mut st_ok = BoxState::new();
        st_ok.set_status(BoxStatus::Running);
        st_ok.mark_started();
        runtime.box_manager.add_box(&cfg_ok, &st_ok).unwrap();
        let vm_ok = crate::runtime::carrier::mint_warm_vm_id();
        let layout_ok = setup_carrier_with_payload(
            &runtime,
            &vm_ok,
            b"recovered-qcow2",
            b"recovered-log",
            Some(cfg_ok.container.id.as_str()),
        );
        let mut carrier_ok = crate::runtime::carrier::VmCarrier::new(vm_ok, layout_ok.clone());
        carrier_ok.mark_claimed(&cfg_ok.id).unwrap();

        runtime.reap_warm_vms().unwrap();
        assert!(!layout_ok.root().exists());
        let box_layout_ok = runtime
            .layout
            .box_layout(cfg_ok.id.as_str(), false)
            .unwrap();
        assert_eq!(
            std::fs::read(box_layout_ok.disk_path()).unwrap(),
            b"recovered-qcow2"
        );
        assert_eq!(
            std::fs::read(box_layout_ok.logs_dir().join("console.log")).unwrap(),
            b"recovered-log"
        );

        // `recover_boxes()` now sees `boxes/{box_id}` exists and retains the box row.
        runtime.recover_boxes().unwrap();
        let (_, recovered_state) = runtime
            .box_manager
            .box_by_id(&cfg_ok.id)
            .unwrap()
            .expect("B3c box must survive recover_boxes()");
        assert_eq!(recovered_state.status, BoxStatus::Stopped);
        assert_eq!(recovered_state.exit_code, Some(17));

        // B3c stop() failure: must return Err and leave carrier directory untouched.
        let cfg_fail = test_box_config_in_layout(false, &runtime);
        let mut st_fail = BoxState::new();
        st_fail.set_status(BoxStatus::Running);
        st_fail.mark_started();
        runtime.box_manager.add_box(&cfg_fail, &st_fail).unwrap();
        let vm_fail = crate::runtime::carrier::mint_warm_vm_id();
        let layout_fail =
            setup_carrier_with_payload(&runtime, &vm_fail, b"live-carrier-disk", b"log", None);
        let mut child_fail = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .expect("spawn sleep");
        let pid_fail = child_fail.id();
        write_carrier_pid(
            &layout_fail,
            pid_fail,
            crate::util::process_start_time(pid_fail),
        );
        let mut carrier_fail =
            crate::runtime::carrier::VmCarrier::new(vm_fail, layout_fail.clone());
        carrier_fail.mark_claimed(&cfg_fail.id).unwrap();

        let err = runtime
            .reap_warm_vms_with_stopper(|_, _| {
                Err(BoxliteError::Internal("simulated stop failure".into()))
            })
            .unwrap_err();
        assert!(err.to_string().contains("simulated stop failure"));
        assert!(layout_fail.disk_path().exists());
        assert!(
            !runtime
                .layout
                .box_layout(cfg_fail.id.as_str(), false)
                .unwrap()
                .disk_path()
                .exists()
        );

        let _ = child_fail.kill();
        let _ = child_fail.wait();
    }

    #[tokio::test]
    async fn shutdown_drains_warm_pool_even_with_no_active_boxes() {
        let temp_dir = TempDir::new_in("/tmp").expect("create temp dir");
        let runtime = RuntimeImpl::new_for_test_with_warm_pool(
            BoxliteOptions {
                home_dir: temp_dir.path().to_path_buf(),
                image_registries: vec![],
                ..Default::default()
            },
            WarmPoolConfig::default(),
        )
        .expect("create runtime with warm pool");

        let pool = runtime.warm_pool.as_ref().expect("warm pool attached");
        assert!(!pool.is_drained());
        assert!(!pool.is_shutting_down());

        runtime.shutdown(Some(2)).await.expect("shutdown succeeds");

        assert!(pool.is_drained());
        assert!(pool.is_shutting_down());
        assert!(pool.is_cancelled());
        assert_eq!(
            runtime
                .runtime_metrics
                .warm_pool_size
                .load(Ordering::Relaxed),
            0
        );
    }

    #[test]
    fn shutdown_sync_drains_warm_pool_without_tokio_runtime() {
        let temp_dir = TempDir::new_in("/tmp").expect("create temp dir");
        let runtime = RuntimeImpl::new_for_test_with_warm_pool(
            BoxliteOptions {
                home_dir: temp_dir.path().to_path_buf(),
                image_registries: vec![],
                ..Default::default()
            },
            WarmPoolConfig::default(),
        )
        .expect("initialize_with_warm_pool must not require Tokio");

        let pool = runtime.warm_pool.as_ref().expect("warm pool attached");
        assert!(!pool.is_drained());

        runtime.shutdown_sync();

        assert!(pool.is_drained());
        assert!(pool.is_shutting_down());
        assert!(pool.is_cancelled());
        assert_eq!(
            runtime
                .runtime_metrics
                .warm_pool_size
                .load(Ordering::Relaxed),
            0
        );
    }

    #[test]
    fn initialize_with_invalid_warm_pool_config_fails_early() {
        let temp_dir = TempDir::new_in("/tmp").expect("create temp dir");
        let home_dir = temp_dir.path().join("never-created");
        let err = RuntimeImpl::new_for_test_with_warm_pool(
            BoxliteOptions {
                home_dir: home_dir.clone(),
                image_registries: vec![],
                ..Default::default()
            },
            WarmPoolConfig {
                target_size: 0,
                ..WarmPoolConfig::default()
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("target_size"));
        assert!(!home_dir.exists());
    }

    #[test]
    fn drop_runtime_with_idle_warm_vm_has_no_arc_cycle_and_drains_carrier() {
        use crate::disk::{Disk, DiskFormat};
        use crate::images::ContainerImageConfig;
        use crate::litebox::WarmVm;
        use crate::metrics::BoxMetricsStorage;
        use crate::net::{NetworkBackendConfig, OutboundRevision};
        use crate::portal::GuestSession;
        use crate::portal::interfaces::ContainerRootfsInitConfig;
        use crate::runtime::carrier::{VmCarrier, mint_warm_vm_id};
        use crate::runtime::options::NetworkSpec;
        use crate::runtime::warm_pool::{
            CanonicalNetworkSpec, HwProfile, WarmVmSpecKey, WarmVmTemplate,
        };
        use crate::vmm::VmmKind;
        use crate::vmm::controller::VmmMetrics;
        use crate::volumes::GuestVolumeManager;

        struct StopFlagHandler {
            stopped: Arc<AtomicBool>,
        }

        impl VmmHandler for StopFlagHandler {
            fn stop(&mut self) -> BoxliteResult<()> {
                self.stopped.store(true, Ordering::Release);
                Ok(())
            }
            fn metrics(&self) -> BoxliteResult<VmmMetrics> {
                Ok(VmmMetrics::default())
            }
            fn is_running(&self) -> bool {
                !self.stopped.load(Ordering::Acquire)
            }
            fn pid(&self) -> u32 {
                4242
            }
        }

        let temp_dir = TempDir::new_in("/tmp").expect("create temp dir");
        let runtime = RuntimeImpl::new_for_test_with_warm_pool(
            BoxliteOptions {
                home_dir: temp_dir.path().to_path_buf(),
                image_registries: vec![],
                ..Default::default()
            },
            WarmPoolConfig::default(),
        )
        .expect("create runtime with warm pool");

        let vm_id = mint_warm_vm_id();
        runtime.layout.ensure_warm_vms_dir().unwrap();
        let carrier_layout = runtime.layout.warm_vm_layout(vm_id.as_str());
        carrier_layout.prepare().expect("prepare carrier layout");
        assert!(carrier_layout.root().exists());

        let stopped = Arc::new(AtomicBool::new(false));
        let mut guard = WarmVm::new_guard_for_test(vm_id.clone());
        guard.set_layout(carrier_layout.clone());
        guard.set_handler(Box::new(StopFlagHandler {
            stopped: Arc::clone(&stopped),
        }));

        let network = runtime
            .network_factory
            .create(&NetworkBackendConfig {
                outbound_disabled: true,
                socket_path: carrier_layout.net_backend_socket_path(),
                allow_net: Vec::new(),
                secrets: Vec::new(),
                ca_dir: carrier_layout.ca_dir(),
                rate_limit: Default::default(),
            })
            .expect("default network backend");

        let warm_vm = WarmVm {
            carrier: VmCarrier::new(vm_id, carrier_layout.clone()),
            guard,
            guest_session: GuestSession::new(boxlite_shared::BoxTransport::unix(
                carrier_layout.root().join("guest.sock"),
            )),
            network,
            stage1_outbound_revision: OutboundRevision::fresh(),
            base_image_config: ContainerImageConfig::default(),
            resolved_image: None,
            container_disk: Disk::new(carrier_layout.disk_path(), DiskFormat::Qcow2, true),
            guest_disk: None,
            volume_mgr: GuestVolumeManager::new(),
            rootfs_init: ContainerRootfsInitConfig::DiskImage {
                device: "/dev/vdb".into(),
                need_format: false,
                need_resize: false,
            },
            ca_cert_pem: None,
            #[cfg(target_os = "linux")]
            bind_mount: None,
            created_at: std::time::Instant::now(),
            stage1_metrics: BoxMetricsStorage::new(),
        };

        let key = WarmVmSpecKey {
            base_disk_digest: "sha256:base".into(),
            manifest_digest: "sha256:manifest".into(),
            hw_profile: HwProfile {
                cpus: 1,
                memory_mib: 1024,
                disk_size_gb: None,
            },
            inbound_network: CanonicalNetworkSpec::Disabled,
            engine: VmmKind::default(),
            privileged: false,
            capabilities: None,
        };
        let template = WarmVmTemplate {
            pinned_image_ref: "alpine@sha256:manifest".into(),
            hw_profile: key.hw_profile,
            inbound_network: NetworkSpec::Disabled,
            engine: key.engine,
            privileged: false,
            capabilities: None,
        };

        let pool = runtime.warm_pool.as_ref().expect("warm pool attached");
        pool.insert_idle_for_test(key, template, warm_vm);
        assert_eq!(
            runtime
                .runtime_metrics
                .warm_pool_size
                .load(Ordering::Relaxed),
            1
        );

        let weak_runtime = Arc::downgrade(&runtime);
        let metrics = runtime.runtime_metrics.clone();

        // Dropping the last strong RuntimeImpl handle without calling shutdown()
        // must drop RuntimeImpl (no Arc cycle) and run shutdown_sync() -> drain_sync().
        drop(runtime);

        assert!(
            weak_runtime.upgrade().is_none(),
            "RuntimeImpl leaked due to an Arc cycle with idle WarmVm"
        );
        assert!(
            stopped.load(Ordering::Acquire),
            "drain_sync() must stop the idle WarmVm handler on RuntimeImpl Drop"
        );
        assert!(
            !carrier_layout.root().exists(),
            "idle WarmVm carrier directory must be cleaned up on RuntimeImpl Drop"
        );
        assert_eq!(metrics.warm_pool_size.load(Ordering::Relaxed), 0);
        assert_eq!(metrics.warm_pool_evictions.load(Ordering::Relaxed), 1);
    }
}

#[cfg(test)]
#[path = "tests/disk_lock.rs"]
mod disk_lock_tests;

#[cfg(test)]
#[path = "tests/force_remove_exec_wait.rs"]
mod force_remove_exec_wait_tests;
