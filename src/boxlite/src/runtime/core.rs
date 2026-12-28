//! High-level sandbox runtime structures.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

#[cfg(test)]
use crate::BoxOptions;
use crate::experimental::ExperimentalFeatures;
use crate::litebox::LiteBox;
use crate::metrics::RuntimeMetrics;
use crate::runtime::backend::RuntimeBackend;
use crate::runtime::checkpoints::{CheckpointBackend, CheckpointHandle};
use crate::runtime::images::ImageBackend;
use crate::runtime::options::{BoxArchive, BoxliteOptions, CreateBoxOptions, SecretBindings};
use crate::runtime::registries::RegistryBackend;
use crate::runtime::rt_impl::{LocalRuntime, RuntimeImpl};
use crate::runtime::secrets::{SecretBackend, SecretHandle};
use crate::runtime::signal_handler::install_signal_handler;
use crate::runtime::types::BoxInfo;
use crate::runtime::volumes::VolumeBackend;
use crate::telemetry::{
    Sdk,
    usage::{Operation, Usage},
};
use boxlite_shared::errors::{BoxliteError, BoxliteResult};

#[cfg(feature = "rest")]
use crate::rest::runtime::RestRuntime;
// ============================================================================
// GLOBAL DEFAULT RUNTIME
// ============================================================================

/// Global default runtime singleton (lazy initialization).
///
/// This runtime uses `BoxliteOptions::default()` for configuration.
/// Most applications should use this instead of creating custom runtimes.
static DEFAULT_RUNTIME: OnceLock<BoxliteRuntime> = OnceLock::new();

/// Flag to ensure atexit handler is only registered once.
static ATEXIT_INSTALLED: AtomicBool = AtomicBool::new(false);

/// Atexit handler: stops non-detached boxes on normal process exit.
///
/// The default runtime is `static` (never drops), so `Drop` won't fire.
/// This atexit handler covers the normal exit path. Signal handler covers
/// SIGTERM/SIGINT. Together they ensure all exit paths are handled.
extern "C" fn shutdown_on_exit() {
    if let Some(rt) = DEFAULT_RUNTIME.get() {
        rt.backend.shutdown_sync();
    }
}
// ============================================================================
// PUBLIC API
// ============================================================================

/// BoxliteRuntime provides the main entry point for creating and managing Boxes.
///
/// **Architecture**: Backend-agnostic — delegates to a `RuntimeBackend` implementation.
/// The default backend manages local VMs. Alternative backends (e.g., REST API)
/// can be selected via named constructors.
///
/// **Lock Behavior** (local backend): Only one local runtime can use a given
/// `BOXLITE_HOME` directory at a time. The filesystem lock is automatically
/// released when dropped.
///
/// **Cloning**: Runtime is cheaply cloneable via `Arc` - all clones share the same state.
#[derive(Clone)]
pub struct BoxliteRuntime {
    pub(crate) usage: Usage,
    backend: Arc<dyn RuntimeBackend>,
    checkpoint_backend: Option<Arc<dyn CheckpointBackend>>,
    /// Image capability — an `Arc` view of the same backend, local or REST.
    image_backend: Arc<dyn ImageBackend>,
    /// Named-volume capability — an `Arc` view of the same backend (local or
    /// REST), mirroring `image_backend` / `images()`. Surfaced via `volumes()`.
    /// The concrete backend returns `Unsupported` until one is wired up.
    volume_backend: Option<Arc<dyn VolumeBackend>>,
    /// Identity capability — `Some` only for backends with a notion of
    /// remote identity (currently REST; an `Arc` view of the same backend,
    /// not a second client). Surfaced via `auth()`, mirroring
    /// `image_backend` / `images()`.
    auth_backend: Option<Arc<dyn crate::runtime::auth::AuthBackend>>,
    /// Registry-login capability — `Some` only for REST, like `auth_backend`.
    /// Surfaced via `registries()`.
    registry_backend: Option<Arc<dyn RegistryBackend>>,
    /// Organization domains — `Some` only for REST, like `auth_backend`.
    /// Surfaced via `domains()`.
    domain_backend: Option<Arc<dyn crate::runtime::domains::DomainBackend>>,
    secret_backend: Option<Arc<dyn SecretBackend>>,
    outbound_proxy_backend: Option<Arc<dyn crate::runtime::outbound_proxy::OutboundProxyBackend>>,
    /// Direct handle to the local `RuntimeImpl` for crate-internal unit tests.
    #[cfg(test)]
    local_impl: Option<Arc<RuntimeImpl>>,
}

// ============================================================================
// RUNTIME IMPLEMENTATION
// ============================================================================

impl BoxliteRuntime {
    /// Create a new BoxliteRuntime with the provided options (local backend).
    ///
    /// **Prepare Before Execute**: All setup (filesystem, locks, managers) completes
    /// before returning. No partial initialization states.
    ///
    /// # Errors
    ///
    /// Returns error if:
    /// - Another `BoxliteRuntime` is already using the same home directory
    /// - Filesystem initialization fails
    /// - Image API initialization fails
    pub fn new(options: BoxliteOptions) -> BoxliteResult<Self> {
        let usage = Usage::local(Sdk::Rust, &options.home_dir);
        Ok(Self::from_local(
            LocalRuntime(RuntimeImpl::new(options)?),
            usage,
        ))
    }

    pub(crate) fn new_with_experimental_features(
        options: BoxliteOptions,
        features: ExperimentalFeatures,
        sdk: Sdk,
    ) -> BoxliteResult<Self> {
        let usage = Usage::local(sdk, &options.home_dir);
        let local = LocalRuntime(RuntimeImpl::new_with_experimental_features(
            options, features,
        )?);
        Ok(Self::from_local(local, usage))
    }

    /// Build a local runtime without host validation, for tests on hosts without
    /// usable virtualization, such as CI runners. Callers must not exercise VM or
    /// hypervisor operations.
    #[cfg(any(test, feature = "test-support"))]
    pub fn new_for_test(options: BoxliteOptions) -> BoxliteResult<Self> {
        let local = LocalRuntime(RuntimeImpl::new_for_test(options)?);
        Ok(Self::from_local(local, Usage::default()))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn new_for_test_with_features(
        options: BoxliteOptions,
        features: ExperimentalFeatures,
    ) -> BoxliteResult<Self> {
        let local = LocalRuntime(RuntimeImpl::new_for_test_with_features(options, features)?);
        Ok(Self::from_local(local, Usage::default()))
    }

    pub(super) fn from_local(local: LocalRuntime, usage: Usage) -> Self {
        #[cfg(test)]
        let local_impl = Some(Arc::clone(&local.0));
        let backend_arc = Arc::new(local);
        let image_backend = Arc::clone(&backend_arc) as Arc<dyn ImageBackend>;
        let volume_backend = Arc::clone(&backend_arc) as Arc<dyn VolumeBackend>;
        Self {
            usage,
            backend: backend_arc,
            checkpoint_backend: None,
            image_backend,
            volume_backend: Some(volume_backend),
            auth_backend: None,
            registry_backend: None,
            domain_backend: None,
            secret_backend: None,
            outbound_proxy_backend: None,
            #[cfg(test)]
            local_impl,
        }
    }

    #[cfg(test)]
    pub(crate) fn local_impl_for_test(&self) -> Option<Arc<RuntimeImpl>> {
        self.local_impl.as_ref().map(Arc::clone)
    }

    /// Create a REST-backed runtime connecting to a remote BoxLite API server.
    ///
    /// All box operations are delegated to the remote server via HTTP.
    /// The server manages its own VM lifecycle — this client just sends requests.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use boxlite::runtime::BoxliteRuntime;
    /// use boxlite::BoxliteRestOptions;
    ///
    /// let runtime = BoxliteRuntime::rest(
    ///     BoxliteRestOptions::new("https://api.example.com")
    ///         .with_api_key("blk_live_opaque".into())
    /// )?;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    #[cfg(feature = "rest")]
    pub fn rest(config: crate::rest::options::BoxliteRestOptions) -> BoxliteResult<Self> {
        Self::rest_for(config, Sdk::Rust)
    }

    #[doc(hidden)]
    #[cfg(feature = "rest")]
    pub fn rest_for(
        config: crate::rest::options::BoxliteRestOptions,
        sdk: Sdk,
    ) -> BoxliteResult<Self> {
        let usage = crate::telemetry::usage::Usage::remote_client(
            sdk,
            &config.url,
            config.path_prefix.as_deref(),
        );
        let rest_runtime = Arc::new(RestRuntime::new(&config)?);
        let auth_backend = Arc::clone(&rest_runtime) as Arc<dyn crate::runtime::auth::AuthBackend>;
        let image_backend = Arc::clone(&rest_runtime) as Arc<dyn ImageBackend>;
        let volume_backend = Arc::clone(&rest_runtime) as Arc<dyn VolumeBackend>;
        let registry_backend = Arc::clone(&rest_runtime) as Arc<dyn RegistryBackend>;
        let domain_backend =
            Arc::clone(&rest_runtime) as Arc<dyn crate::runtime::domains::DomainBackend>;
        let checkpoint_backend = Arc::clone(&rest_runtime) as Arc<dyn CheckpointBackend>;
        let secret_backend = Arc::clone(&rest_runtime) as Arc<dyn SecretBackend>;
        let outbound_proxy_backend = rest_runtime.outbound_proxy_backend();
        Ok(Self {
            usage,
            backend: rest_runtime,
            checkpoint_backend: Some(checkpoint_backend),
            image_backend,
            volume_backend: Some(volume_backend),
            auth_backend: Some(auth_backend),
            registry_backend: Some(registry_backend),
            domain_backend: Some(domain_backend),
            secret_backend: Some(secret_backend),
            outbound_proxy_backend: Some(outbound_proxy_backend),
            #[cfg(test)]
            local_impl: None,
        })
    }

    /// Create a new runtime with default options.
    ///
    /// This is equivalent to `BoxliteRuntime::new(BoxliteOptions::default())`
    /// but returns a `Result` instead of panicking.
    ///
    /// Prefer `default_runtime()` for most use cases (shares global instance).
    /// Use this when you need an owned, non-global runtime with default config.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use boxlite::runtime::BoxliteRuntime;
    ///
    /// let runtime = BoxliteRuntime::with_defaults()?;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn with_defaults() -> BoxliteResult<Self> {
        Self::new(BoxliteOptions::default())
    }

    /// Get or initialize the default global runtime with automatic signal handling.
    ///
    /// This runtime uses `BoxliteOptions::default()` for configuration.
    /// The runtime is created lazily on first access and reused for all
    /// subsequent calls.
    ///
    /// **Signal Handling**: On first call, this also installs SIGTERM and SIGINT
    /// handlers that will gracefully shutdown all boxes before exiting. This is
    /// the recommended way to use BoxLite for simple applications.
    ///
    /// For applications that need custom signal handling, use `BoxliteRuntime::new()`
    /// instead and call `shutdown()` manually in your signal handler.
    ///
    /// # Panics
    ///
    /// Panics if runtime initialization fails. This indicates a serious
    /// system issue (e.g., cannot create home directory, filesystem lock).
    ///
    /// # Example
    ///
    /// ```no_run
    /// use boxlite::runtime::BoxliteRuntime;
    ///
    /// let runtime = BoxliteRuntime::default_runtime();
    /// // SIGTERM/SIGINT will automatically trigger graceful shutdown
    /// // All subsequent calls return the same runtime
    /// let same_runtime = BoxliteRuntime::default_runtime();
    /// ```
    pub fn default_runtime() -> &'static Self {
        Self::default_runtime_for(Sdk::Rust)
    }

    #[doc(hidden)]
    pub fn default_runtime_for(sdk: Sdk) -> &'static Self {
        let rt = DEFAULT_RUNTIME.get_or_init(|| {
            crate::experimental::RuntimeBuilder::new(BoxliteOptions::default())
                .with_sdk(sdk)
                .build()
                .unwrap_or_else(|e| panic!("Failed to initialize BoxliteRuntime:\n\n{e}"))
        });

        // Register atexit handler (once) for normal exit cleanup.
        // The default runtime is static (never drops), so Drop won't fire.
        // This covers normal process exit; signal handler covers SIGTERM/SIGINT.
        if ATEXIT_INSTALLED
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            unsafe {
                libc::atexit(shutdown_on_exit);
            }
        }

        // Install signal handler for graceful shutdown.
        // Thread-based: works from any context (sync or async, with or without Tokio).
        // When signal is received, the shutdown callback stops all boxes gracefully.
        let backend = rt.backend.clone();
        install_signal_handler(move || async move {
            let _ = backend.shutdown(None).await;
        });

        rt
    }

    /// Try to get the default runtime if it's been initialized.
    ///
    /// Returns `None` if the default runtime hasn't been created yet.
    /// Useful for checking if default runtime exists without creating it.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use boxlite::runtime::BoxliteRuntime;
    ///
    /// if let Some(runtime) = BoxliteRuntime::try_default_runtime() {
    ///     println!("Default runtime already exists");
    /// } else {
    ///     println!("Default runtime not yet created");
    /// }
    /// ```
    pub fn try_default_runtime() -> Option<&'static Self> {
        DEFAULT_RUNTIME.get()
    }

    /// Initialize the default runtime with custom options.
    ///
    /// This must be called before the first use of `default_runtime()`.
    /// Returns an error if the default runtime has already been initialized.
    ///
    /// # Errors
    ///
    /// Returns error if:
    /// - Default runtime already initialized (call this early in main!)
    /// - Runtime initialization fails (filesystem, lock, etc.)
    ///
    /// # Example
    ///
    /// ```ignore
    /// use boxlite::runtime::{BoxliteRuntime, BoxliteOptions};
    /// use std::path::PathBuf;
    ///
    /// fn main() -> Result<(), Box<dyn std::error::Error>> {
    ///     let mut opts = BoxliteOptions::default();
    ///     opts.home_dir = PathBuf::from("/custom/boxlite");
    ///
    ///     BoxliteRuntime::init_default_runtime(opts)?;
    ///
    ///     // All subsequent default_runtime() calls use custom config
    ///     let runtime = BoxliteRuntime::default_runtime();
    ///     Ok(())
    /// }
    /// ```
    pub fn init_default_runtime(options: BoxliteOptions) -> BoxliteResult<()> {
        Self::init_default_runtime_for(options, Sdk::Rust)
    }

    #[doc(hidden)]
    pub fn init_default_runtime_for(options: BoxliteOptions, sdk: Sdk) -> BoxliteResult<()> {
        let runtime = crate::experimental::RuntimeBuilder::new(options)
            .with_sdk(sdk)
            .build()?;
        DEFAULT_RUNTIME
            .set(runtime)
            .map_err(|_| BoxliteError::Internal(
                "Default runtime already initialized. Call init_default_runtime() before any use of default_runtime().".into()
            ))
    }

    // ========================================================================
    // BOX LIFECYCLE OPERATIONS (delegate to backend)
    // ========================================================================

    /// Create a box handle.
    ///
    /// Allocates a lock, persists the box to database with `Configured` status,
    /// and returns a LiteBox handle. The VM is not started until `start()` or
    /// `exec()` is called.
    ///
    /// The box is immediately visible in `list_info()` after creation.
    pub async fn create(
        &self,
        options: CreateBoxOptions<impl Into<SecretBindings>>,
        name: Option<String>,
    ) -> BoxliteResult<LiteBox> {
        // Reject incompatible option combinations at the create boundary (fail
        // here, not at start), uniformly for the local and REST backends.
        let options = options.into_entries();
        options.sanitize_create()?;
        let keys = self.usage.create_keys(&options, name.is_some());
        let bx = self.backend.create(options, name).await?;
        self.usage.operation(Operation::Create(bx.id(), &keys));
        Ok(bx.with_usage(&self.usage))
    }

    /// Open the organization outbound-proxy registry.
    pub fn outbound_proxies(&self) -> BoxliteResult<crate::OutboundProxyHandle> {
        self.outbound_proxy_backend
            .clone()
            .map(crate::OutboundProxyHandle)
            .ok_or_else(crate::runtime::outbound_proxy::requires_cloud)
    }

    /// Create with an explicit registered proxy name or an explicit unbound selection.
    pub async fn create_with_managed_outbound_proxy(
        &self,
        options: CreateBoxOptions<impl Into<SecretBindings>>,
        name: Option<String>,
        proxy: Option<&str>,
    ) -> Result<LiteBox, crate::ManagedCreateError> {
        self.create_with_proxy_preference(options, name, proxy, None)
            .await
    }

    /// Create a Cloud Box with a registered proxy and explicit UDP preference.
    pub async fn create_with_managed_proxy_udp(
        &self,
        options: CreateBoxOptions<impl Into<SecretBindings>>,
        name: Option<String>,
        proxy: &str,
        udp: crate::OutboundUdpMode,
    ) -> Result<LiteBox, crate::ManagedCreateError> {
        self.create_with_proxy_preference(options, name, Some(proxy), Some(udp))
            .await
    }

    /// Create a Cloud Box with independently optional SDK arguments.
    /// An explicit UDP preference always requires a proxy registration.
    pub async fn create_with_proxy_preference(
        &self,
        options: CreateBoxOptions<impl Into<SecretBindings>>,
        name: Option<String>,
        proxy: Option<&str>,
        udp: Option<crate::OutboundUdpMode>,
    ) -> Result<LiteBox, crate::ManagedCreateError> {
        options.sanitize_create()?;
        let options = options.into_entries();
        if udp.is_some() && proxy.is_none() {
            return Err(BoxliteError::InvalidArgument(
                "UDP selection requires an outbound proxy".into(),
            )
            .into());
        }
        if udp == Some(crate::OutboundUdpMode::Proxy)
            && matches!(&options.network, crate::NetworkSpec::Disabled)
        {
            return Err(BoxliteError::InvalidArgument(
                "UDP forwarding requires enabled outbound networking".into(),
            )
            .into());
        }
        if matches!(&options.rootfs, crate::RootfsSpec::Checkpoint(_)) {
            return Err(BoxliteError::InvalidArgument(
                "a checkpoint Box inherits its outbound policy".into(),
            )
            .into());
        }
        let proxy = proxy
            .map(crate::runtime::outbound_proxy::proxy_name)
            .transpose()?;
        self.backend
            .create_with_managed_outbound_proxy(options, name, proxy, udp)
            .await
    }

    /// Persist a replacement under a trusted Runner key. Never adopt by name.
    #[cfg(feature = "runner-internal")]
    #[doc(hidden)]
    pub async fn create_for_runner(
        &self,
        options: CreateBoxOptions,
        name: Option<String>,
        key: String,
    ) -> BoxliteResult<LiteBox> {
        options.sanitize_create()?;
        self.backend.create_for_runner(options, name, key).await
    }

    /// Get an existing box by name, or create a new one if it doesn't exist.
    ///
    /// Returns `(LiteBox, true)` if a new box was created, or `(LiteBox, false)`
    /// if an existing box with the given name was found. Explicit denials
    /// (including an empty list), port or IPv6 rules, and more than ten allows
    /// require a matching reported policy. Reuse never rewrites that policy.
    /// Cloud can return cached details for up to 10 seconds.
    /// Other compatibility checks depend on the backend.
    pub async fn get_or_create(
        &self,
        options: CreateBoxOptions<impl Into<SecretBindings>>,
        name: Option<String>,
    ) -> BoxliteResult<(LiteBox, bool)> {
        let options = options.into_entries();
        options.sanitize_create()?;
        let keys = self.usage.create_keys(&options, name.is_some());
        let (bx, created) = self.backend.get_or_create(options, name).await?;
        if created {
            self.usage.operation(Operation::Create(bx.id(), &keys));
        } else {
            self.usage.count(&["box.reuse"]);
        }
        Ok((bx.with_usage(&self.usage), created))
    }

    /// Get a handle to an existing box by ID or name.
    ///
    /// The `id_or_name` parameter can be either:
    /// - A box ID (full or prefix)
    /// - A user-defined box name
    pub async fn get(&self, id_or_name: &str) -> BoxliteResult<Option<LiteBox>> {
        self.backend
            .get(id_or_name)
            .await
            .inspect(|_| self.usage.count(&["box.get"]))
            .map(|b| b.map(|bx| bx.with_usage(&self.usage)))
    }

    /// Get information about a specific box by ID or name (without creating a handle).
    pub async fn get_info(&self, id_or_name: &str) -> BoxliteResult<Option<BoxInfo>> {
        self.backend
            .get_info(id_or_name)
            .await
            .inspect(|_| self.usage.count(&["box.inspect"]))
    }

    /// List all boxes, sorted by creation time (newest first).
    pub async fn list_info(&self) -> BoxliteResult<Vec<BoxInfo>> {
        self.backend
            .list_info()
            .await
            .inspect(|_| self.usage.count(&["box.list"]))
    }

    /// Check if a box with the given ID or name exists.
    pub async fn exists(&self, id_or_name: &str) -> BoxliteResult<bool> {
        self.backend
            .exists(id_or_name)
            .await
            .inspect(|_| self.usage.count(&["box.exists"]))
    }

    /// Get runtime-wide metrics.
    pub async fn metrics(&self) -> BoxliteResult<RuntimeMetrics> {
        self.backend
            .metrics()
            .await
            .inspect(|_| self.usage.count(&["runtime.metrics"]))
    }

    /// Remove a box completely by ID or name.
    pub async fn remove(&self, id_or_name: &str, force: bool) -> BoxliteResult<()> {
        self.backend.remove(id_or_name, force).await?;
        self.usage.operation(Operation::Remove {
            key: id_or_name,
            force,
        });
        Ok(())
    }

    /// Import a box from a `.boxlite` archive.
    ///
    /// Creates a new box with a new ID from archived disk images and configuration.
    /// Pass `name=None` to keep the imported box unnamed.
    /// Support depends on backend capabilities (local backends implement import).
    pub async fn import_box(
        &self,
        archive: BoxArchive,
        name: Option<String>,
    ) -> BoxliteResult<LiteBox> {
        let bx = self.backend.import_box(archive, name).await?;
        self.usage.count(&["box.import"]);
        Ok(bx.with_usage(&self.usage))
    }

    /// REST-managed disk checkpoints. Operations return Unsupported on local runtimes.
    pub fn checkpoints(&self) -> CheckpointHandle {
        CheckpointHandle::new(
            self.checkpoint_backend.as_ref().map(Arc::clone),
            &self.usage,
        )
    }

    // ========================================================================
    // SHUTDOWN OPERATIONS
    // ========================================================================

    /// Gracefully shutdown all boxes in this runtime.
    ///
    /// This method stops all running boxes, waiting up to `timeout` seconds
    /// for each box to stop gracefully before force-killing it.
    ///
    /// After calling this method, the runtime is permanently shut down and
    /// will return errors for any new operations (like `create()`).
    ///
    /// # Arguments
    ///
    /// * `timeout` - Seconds to wait before force-killing each box:
    ///   - `None` - Use default timeout (10 seconds)
    ///   - `Some(n)` where n > 0 - Wait n seconds
    ///   - `Some(-1)` - Wait indefinitely (no timeout)
    ///
    /// # Example
    ///
    /// ```no_run
    /// use boxlite::runtime::BoxliteRuntime;
    ///
    /// #[tokio::main]
    /// async fn main() -> Result<(), Box<dyn std::error::Error>> {
    ///     let runtime = BoxliteRuntime::new(Default::default())?;
    ///
    ///     // ... create and use boxes ...
    ///
    ///     // On signal or shutdown request:
    ///     runtime.shutdown(None).await?; // Default 10s timeout
    ///     // or
    ///     runtime.shutdown(Some(30)).await?; // 30s timeout
    ///     // or
    ///     runtime.shutdown(Some(-1)).await?; // Wait forever
    ///
    ///     Ok(())
    /// }
    /// ```
    pub async fn shutdown(&self, timeout: Option<i32>) -> BoxliteResult<()> {
        self.backend.shutdown(timeout).await
    }

    #[doc(hidden)]
    pub async fn drain_pending_rollbacks(timeout: Option<i32>) -> BoxliteResult<()> {
        super::rt_impl::wait_all_pending_rollbacks(timeout).await
    }

    // ========================================================================
    // IMAGE OPERATIONS (via ImageHandle)
    // ========================================================================

    /// Get a handle for the images this runtime can boot from.
    ///
    /// On an embedded runtime that is the local cache; on a REST runtime, the
    /// server's catalog. This abstraction separates image management from
    /// runtime management, following the same pattern as `LiteBox` for box
    /// operations.
    ///
    /// # Errors
    ///
    /// None: both backends hold images. The `Result` is kept so callers
    /// written when a REST runtime refused here still compile.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use boxlite::runtime::BoxliteRuntime;
    ///
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let runtime = BoxliteRuntime::with_defaults()?;
    /// let images = runtime.images()?;
    ///
    /// // Pull an image
    /// let image = images.pull("alpine:latest").await?;
    /// println!("Pulled: {}", image.reference());
    ///
    /// // List all images
    /// let all_images = images.list().await?;
    /// println!("Total images: {}", all_images.len());
    /// # Ok(())
    /// # }
    /// ```
    pub fn images(&self) -> BoxliteResult<crate::runtime::ImageHandle> {
        Ok(crate::runtime::ImageHandle::new(
            Arc::clone(&self.image_backend),
            self.registry_backend.as_ref().map(Arc::clone),
            &self.usage,
        ))
    }

    // ========================================================================
    // NAMED VOLUME OPERATIONS (via VolumeHandle)
    // ========================================================================

    /// Get a handle for named-volume operations (create, list, get, remove).
    ///
    /// Returns a [`VolumeHandle`](crate::runtime::VolumeHandle) over this
    /// runtime's `<home>/volumes` tree, following the same accessor pattern as
    /// `images()`.
    ///
    /// # Errors
    ///
    /// The handle's operations currently return `BoxliteError::Unsupported`
    /// until a concrete volume backend is wired up.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use boxlite::runtime::BoxliteRuntime;
    ///
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let runtime = BoxliteRuntime::with_defaults()?;
    /// let volumes = runtime.volumes()?;
    /// let info = volumes.create(Some("my-data")).await?;
    /// println!("created volume {}", info.id);
    /// # Ok(())
    /// # }
    /// ```
    pub fn volumes(&self) -> BoxliteResult<crate::runtime::VolumeHandle> {
        match &self.volume_backend {
            Some(backend) => Ok(crate::runtime::VolumeHandle::new(
                Arc::clone(backend),
                &self.usage,
            )),
            None => Err(BoxliteError::Unsupported(
                "Named volume operations are not available on this runtime".to_string(),
            )),
        }
    }

    /// Get a handle for identity operations (`whoami`).
    ///
    /// Returns an [`AuthHandle`](crate::AuthHandle) that resolves the calling
    /// credential's identity via `GET /v1/me`. Identity is deliberately kept
    /// off the generic runtime API and off the `RuntimeBackend` trait — this
    /// accessor mirrors `images()` / `ImageHandle`. The handle is an `Arc`
    /// view of the same REST backend as box operations (no second client).
    ///
    /// # Errors
    ///
    /// Returns `BoxliteError::Unsupported` for non-REST runtimes (local
    /// runtimes have no remote identity).
    ///
    /// # Example
    ///
    /// ```no_run
    /// use boxlite::{BoxliteRuntime, BoxliteRestOptions};
    ///
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let runtime = BoxliteRuntime::rest(
    ///     BoxliteRestOptions::new("https://api.example.com")
    ///         .with_api_key("blk_live_opaque"),
    /// )?;
    /// let me = runtime.auth()?.whoami().await?;
    /// println!("{}", me.sub);
    /// # Ok(())
    /// # }
    /// ```
    pub fn auth(&self) -> BoxliteResult<crate::runtime::auth::AuthHandle> {
        match &self.auth_backend {
            Some(backend) => Ok(crate::runtime::auth::AuthHandle::new(
                Arc::clone(backend),
                &self.usage,
            )),
            None => Err(BoxliteError::Unsupported(
                "identity (auth) is only available on REST runtimes".to_string(),
            )),
        }
    }

    /// Manage named organization secrets. Embedded runtimes only accept inline secrets.
    pub fn secrets(&self) -> BoxliteResult<SecretHandle> {
        let backend = self.secret_backend.as_ref().ok_or_else(|| {
            BoxliteError::Unsupported(
                "secret_store_not_supported: organization secrets require a hosted runtime".into(),
            )
        })?;
        backend.check_secret_store()?;
        Ok(SecretHandle::new(Arc::clone(backend)))
    }

    /// Get a handle for the organization's domains.
    ///
    /// Returns a [`DomainHandle`](crate::DomainHandle) that lists the domains
    /// the organization holds, binds one to a box port and unbinds it, all by
    /// name. Mirrors `auth()`: an `Arc` view of the same REST backend, and
    /// `Unsupported` on a local runtime, which publishes nothing.
    pub fn domains(&self) -> BoxliteResult<crate::runtime::DomainHandle> {
        match &self.domain_backend {
            Some(backend) => Ok(crate::runtime::DomainHandle::new(
                Arc::clone(backend),
                &self.usage,
            )),
            None => Err(BoxliteError::Unsupported(
                "domains are only available on REST runtimes".to_string(),
            )),
        }
    }
}

// ============================================================================
// DEBUG
// ============================================================================

impl std::fmt::Debug for BoxliteRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BoxliteRuntime").finish_non_exhaustive()
    }
}

// ============================================================================
// THREAD SAFETY ASSERTIONS
// ============================================================================

// Compile-time assertions to ensure BoxliteRuntime is Send + Sync
// This is critical for multithreaded usage (e.g., Python GIL release)
const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    let _ = assert_send_sync::<BoxliteRuntime>;
};

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn runtime_builder_build_for_test_disables_app_snapshots() {
        let temp_dir = TempDir::new_in("/tmp").expect("temp dir");
        let rt = crate::experimental::RuntimeBuilder::new(BoxliteOptions {
            home_dir: temp_dir.path().to_path_buf(),
            ..Default::default()
        })
        .build_for_test()
        .expect("build_for_test");
        assert!(!rt.local_impl.as_ref().unwrap().app_snapshots().enabled);
    }

    fn local_runtime() -> (BoxliteRuntime, TempDir) {
        let temp_dir = TempDir::new_in("/tmp").expect("temp dir");
        let runtime = BoxliteRuntime::new_for_test(BoxliteOptions {
            home_dir: temp_dir.path().to_path_buf(),
            image_registries: vec![],
            ..Default::default()
        })
        .expect("local runtime");
        (runtime, temp_dir)
    }

    fn reporting_runtime(
        home: &TempDir,
        receiver: &crate::telemetry::receiver::Receiver,
    ) -> BoxliteRuntime {
        let local = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: home.path().into(),
            ..Default::default()
        })
        .unwrap();
        BoxliteRuntime::from_local(
            LocalRuntime(local),
            receiver.start(home.path(), Sdk::Python),
        )
    }

    #[tokio::test]
    async fn telemetry_batch_counts_one_call_and_records_each_result() {
        let home = TempDir::new_in("/tmp").unwrap();
        let receiver = crate::telemetry::receiver::Receiver::bind().await;
        let runtime = reporting_runtime(&home, &receiver);
        let options = || BoxOptions {
            rootfs: crate::RootfsSpec::Image("private-image:latest".into()),
            ..Default::default()
        };
        let boxes = [
            runtime.create(options(), None).await.unwrap(),
            runtime.create(options(), None).await.unwrap(),
        ];
        receiver.next().await;
        runtime.usage.operation(Operation::CloneBatch(&boxes));
        assert_eq!(runtime.usage.recorded_count("box.clone_batch"), 1);
        let body = receiver.next().await.body;
        let events = body["events"].as_array().unwrap();
        assert_eq!(events.len(), 2);
        assert!(events.iter().all(|e| e["event"] == "box.clone"));
        assert_ne!(events[0]["box_ref"], events[1]["box_ref"]);
        assert_eq!(events[0]["timestamp"], events[1]["timestamp"]);
        runtime.shutdown(None).await.unwrap();
    }

    #[tokio::test]
    async fn telemetry_ignores_automatic_removal_during_recovery() {
        let home = TempDir::new_in("/tmp").unwrap();
        let receiver = crate::telemetry::receiver::Receiver::bind().await;
        {
            let runtime = reporting_runtime(&home, &receiver);
            let options = BoxOptions {
                rootfs: crate::RootfsSpec::Image("alpine:latest".into()),
                auto_delete: Some(1),
                ..Default::default()
            };
            runtime.create(options, None).await.unwrap();
            let request = receiver.next().await;
            assert_eq!(request.body["events"][0]["event"], "box.create");
            runtime.shutdown(None).await.unwrap();
        }
        let runtime = reporting_runtime(&home, &receiver);
        assert!(runtime.list_info().await.unwrap().is_empty());
        runtime.shutdown(None).await.unwrap();
        receiver.idle().await;
    }

    #[tokio::test]
    async fn telemetry_counts_committed_creates_and_omits_names_and_raw_ids() {
        let home = TempDir::new_in("/tmp").unwrap();
        let receiver = crate::telemetry::receiver::Receiver::bind().await;
        let runtime = reporting_runtime(&home, &receiver);
        let name = "private-customer-box";
        let options = || BoxOptions {
            rootfs: crate::RootfsSpec::Image("private-image:latest".into()),
            auto_delete: Some(0),
            ..Default::default()
        };
        let (bx, created) = runtime
            .get_or_create(options(), Some(name.into()))
            .await
            .unwrap();
        assert!(created);
        let request = receiver.next().await;
        assert_eq!(request.body["events"][0]["sdk"], "python");
        let first = &request.body["events"][0];
        assert_eq!(first["event"], "box.create");
        assert_eq!(first["success"], true);
        let reference = first["box_ref"].clone();
        assert!(reference.is_string());
        for value in [name, "private-image", bx.id().as_str()] {
            assert!(!request.body.to_string().contains(value));
        }

        let (_, created) = runtime
            .get_or_create(options(), Some(name.into()))
            .await
            .unwrap();
        assert!(!created);
        assert!(runtime.create(options(), Some(name.into())).await.is_err());
        bx.stop().await.unwrap();
        bx.stop().await.unwrap();
        runtime.remove(bx.id().as_str(), false).await.unwrap();
        let next = receiver.next().await;
        let events = next.body["events"].as_array().unwrap();
        assert_eq!(events.len(), 3);
        for (event, kind) in events.iter().zip(["box.stop", "box.stop", "box.remove"]) {
            assert_eq!(event["event"], kind);
            assert_eq!(event["box_ref"], reference);
            assert!(event.get("trigger").is_none());
        }
        assert!(!next.body.to_string().contains(name));
        runtime.create(options(), Some(name.into())).await.unwrap();
        receiver.next().await;
        runtime.remove(name, false).await.unwrap();
        assert_eq!(runtime.usage.recorded_count("box.delete"), 2);
        assert_eq!(runtime.usage.recorded_count("box.create"), 2);
        assert_eq!(runtime.usage.recorded_count("box.reuse"), 1);
        runtime.shutdown(None).await.unwrap();
        receiver.idle().await;
    }

    #[tokio::test]
    async fn local_checkpoint_operations_are_unsupported_without_creating_storage() {
        let (runtime, home) = local_runtime();
        let checkpoints = runtime.checkpoints();
        let errors = [
            checkpoints
                .create("source", Some("base".into()))
                .await
                .expect_err("local checkpoint creation must fail"),
            checkpoints.list().await.unwrap_err(),
            checkpoints.get("base").await.unwrap_err(),
            checkpoints.remove("base", false).await.unwrap_err(),
            checkpoints.remove("base", true).await.unwrap_err(),
            runtime
                .create(
                    BoxOptions {
                        rootfs: crate::RootfsSpec::Checkpoint("base".into()),
                        ..Default::default()
                    },
                    Some("worker".into()),
                )
                .await
                .err()
                .expect("local create from a checkpoint must fail"),
            runtime
                .get_or_create(
                    BoxOptions {
                        rootfs: crate::RootfsSpec::Checkpoint("base".into()),
                        ..Default::default()
                    },
                    Some("worker".into()),
                )
                .await
                .err()
                .expect("local get_or_create from a checkpoint must fail"),
        ];
        for error in errors {
            assert!(matches!(error, BoxliteError::Unsupported(_)), "{error}");
            assert!(error.to_string().contains("REST runtimes"), "{error}");
        }
        assert!(!home.path().join("checkpoints").exists());
        assert!(runtime.list_info().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn create_rejects_detached_remove_on_stop() {
        // Remove-on-stop (auto_delete>0) with detach=true is contradictory. The
        // create boundary must reject it up front rather than deferring to start().
        let (runtime, _dir) = local_runtime();
        let opts = BoxOptions {
            auto_delete: Some(1),
            detach: true,
            ..Default::default()
        };
        let err = runtime
            .create(opts, None)
            .await
            .err()
            .expect("detached remove-on-stop must be rejected at create");
        // POL-356: caller-input validation errors map to InvalidArgument
        // (→ HTTP 400 over boxlite serve), not Config (→ 500) — this is the
        // caller's mistake, not a server/environment fault.
        assert!(
            matches!(err, BoxliteError::InvalidArgument(_)),
            "expected an InvalidArgument error, got: {err:?}"
        );
        assert!(
            err.to_string().contains("remove-on-stop is incompatible"),
            "unexpected message: {err}"
        );
    }

    #[test]
    fn secrets_are_unsupported_on_a_local_runtime() {
        let (runtime, _dir) = local_runtime();
        assert!(matches!(
            runtime.secrets(),
            Err(BoxliteError::Unsupported(_))
        ));
    }

    /// A local runtime pulls with the logins in its options; it has no
    /// server to keep any, so the handle is refused rather than handed out.
    #[test]
    fn registries_are_unsupported_on_a_local_runtime() {
        let (runtime, _dir) = local_runtime();

        let err = runtime
            .images()
            .unwrap()
            .registries()
            .err()
            .expect("a local runtime has no registry logins");

        assert!(matches!(err, BoxliteError::Unsupported(_)), "{err:?}");
        assert!(err.to_string().contains("image_registries"), "{err}");
    }
}
