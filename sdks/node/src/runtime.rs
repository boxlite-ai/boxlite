use std::sync::Arc;

use boxlite::experimental::{ExperimentalFeatures, RuntimeBuilder};
use boxlite::telemetry::Sdk;
use boxlite::{BoxArchive, BoxliteOptions, BoxliteRuntime};
use napi::bindgen_prelude::*;
use napi_derive::napi;

use crate::box_handle::JsBox;
use crate::domains::JsDomainHandle;
use crate::images::JsImageHandle;
use crate::info::JsBoxInfo;
use crate::metrics::JsRuntimeMetrics;
use crate::options::{JsBoxOptions, JsBoxliteRestOptions, JsOptions, js_options_into_core};
use crate::outbound_proxy::JsOutboundProxyHandle;
use crate::secrets::{JsSecretHandle, secret_error};
use crate::util::map_err;
use crate::volumes::JsVolumeHandle;

/// BoxLite runtime instance.
///
/// The main entry point for creating and managing boxes. Each runtime
/// instance manages a separate data directory with its own boxes, images,
/// and configuration.
#[napi]
pub struct JsBoxlite {
    runtime: Arc<BoxliteRuntime>,
}

#[napi]
impl JsBoxlite {
    #[napi]
    pub fn outbound_proxies<'env>(&self, env: &'env Env) -> Result<Object<'env>> {
        let handle = self.runtime.outbound_proxies().map_err(map_err)?;
        JsOutboundProxyHandle { handle }.into_object(env)
    }

    #[napi]
    pub fn create_with_outbound_proxy<'env>(
        &self,
        env: &'env Env,
        options: JsBoxOptions,
        proxy: Option<String>,
        name: Option<String>,
        udp: Option<String>,
    ) -> Result<PromiseRaw<'env, Object<'env>>> {
        let runtime = Arc::clone(&self.runtime);
        env.spawn_future_with_callback(
            async move {
                let udp = udp
                    .as_deref()
                    .map(str::parse)
                    .transpose()
                    .map_err(map_err)?;
                let options = boxlite::CreateBoxOptions::try_from(options).map_err(map_err)?;
                let result = runtime
                    .create_with_proxy_preference(options, name, proxy.as_deref(), udp)
                    .await;
                Ok(JsManagedCreateResult {
                    result: result.map(Arc::new),
                })
            },
            |env, result| result.into_object(env),
        )
    }
    /// Create a new runtime with custom options.
    ///
    /// # Arguments
    /// * `options` - Runtime configuration (e.g., custom home directory)
    /// * `experimental_features` - Comma-separated opt-ins for the local runtime
    ///
    /// # Example
    /// ```javascript
    /// const runtime = new Boxlite({ homeDir: '/custom/path' });
    /// ```
    #[napi(constructor)]
    pub fn new(options: JsOptions, experimental_features: Option<String>) -> Result<Self> {
        let features =
            ExperimentalFeatures::parse(experimental_features.as_deref().unwrap_or_default())
                .map_err(map_err)?;
        let core_opts = js_options_into_core(options)?;
        // Executable-owned logging init (the library no longer auto-installs a subscriber).
        let _ = boxlite::init_logging_for(&core_opts.home_dir);
        let runtime = RuntimeBuilder::new(core_opts)
            .with_sdk(Sdk::Node)
            .with_features(features)
            .build()
            .map_err(map_err)?;

        Ok(Self {
            runtime: Arc::new(runtime),
        })
    }

    /// Get the default runtime instance.
    ///
    /// Uses ~/.boxlite as the home directory. This is the recommended
    /// way to get a runtime for most use cases.
    ///
    /// # Example
    /// ```javascript
    /// const runtime = Boxlite.withDefaultConfig();
    /// ```
    #[napi(factory)]
    pub fn with_default_config() -> Result<Self> {
        // Executable-owned logging init (the library no longer auto-installs a
        // subscriber). The default runtime uses `BoxliteOptions::default()`, so
        // we mirror its home_dir for the log location.
        let _ = boxlite::init_logging_for(&BoxliteOptions::default().home_dir);
        let runtime = BoxliteRuntime::default_runtime_for(Sdk::Node);
        Ok(Self {
            runtime: Arc::new(runtime.clone()),
        })
    }

    /// Initialize the default runtime with custom options.
    ///
    /// This must be called before any calls to `Boxlite.withDefaultConfig()` if you
    /// want to customize the default runtime's configuration.
    ///
    /// # Arguments
    /// * `options` - Runtime configuration
    ///
    /// # Example
    /// ```javascript
    /// Boxlite.initDefault({ homeDir: '/custom/path' });
    /// const runtime = Boxlite.withDefaultConfig(); // Uses /custom/path
    /// ```
    #[napi]
    pub fn init_default(options: JsOptions) -> Result<()> {
        let core_opts = js_options_into_core(options)?;
        let _ = boxlite::init_logging_for(&core_opts.home_dir);
        BoxliteRuntime::init_default_runtime_for(core_opts, Sdk::Node).map_err(map_err)
    }

    /// Create a runtime that connects to a remote BoxLite REST backend.
    ///
    /// Takes the `BoxliteRestOptions` class; the positional→bag
    /// adaptation lives in the binding (`JsBoxliteRestOptions::into_core`).
    #[napi(factory)]
    pub fn rest(options: &JsBoxliteRestOptions) -> Result<Self> {
        let runtime = BoxliteRuntime::rest_for(options.into(), Sdk::Node).map_err(map_err)?;
        Ok(Self {
            runtime: Arc::new(runtime),
        })
    }

    /// Import a box from a `.boxlite` archive.
    #[napi(js_name = "importBox")]
    pub async fn import_box(&self, archive_path: String, name: Option<String>) -> Result<JsBox> {
        let runtime = Arc::clone(&self.runtime);
        let archive = BoxArchive::new(archive_path);
        let handle = runtime.import_box(archive, name).await.map_err(map_err)?;
        Ok(JsBox {
            handle: Arc::new(handle),
        })
    }

    /// Create a new box.
    ///
    /// This asynchronously pulls the container image (if needed), prepares
    /// the rootfs, spawns the VM, and waits for the guest agent to be ready.
    ///
    /// # Arguments
    /// * `options` - Box configuration (image, resources, volumes, etc.)
    /// * `name` - Optional user-defined name for the box
    ///
    /// # Returns
    /// A `Promise<JsBox>` that resolves to a box handle
    ///
    /// # Example
    /// ```javascript
    /// const box = await runtime.create({
    ///   image: 'python:slim',
    ///   memoryMib: 512,
    ///   cpus: 2
    /// }, 'my-python-box');
    /// ```
    #[napi]
    pub async fn create(&self, options: JsBoxOptions, name: Option<String>) -> Result<JsBox> {
        let runtime = Arc::clone(&self.runtime);
        let options = boxlite::CreateBoxOptions::try_from(options).map_err(map_err)?;
        let handle = runtime.create(options, name).await.map_err(map_err)?;

        Ok(JsBox {
            handle: Arc::new(handle),
        })
    }

    /// Get an existing box by name, or create a new one if it doesn't exist.
    ///
    /// Returns an object with `box` (the box handle) and `created` (true if
    /// newly created, false if an existing box was found).
    ///
    /// Reuse leaves the existing box unchanged. If the request includes
    /// `denyNet` (even empty), ports, IPv6 or more than ten allow rules,
    /// the reported outbound policy must match. Cloud can return cached
    /// details for up to 10 seconds. Local reuse also checks capabilities.
    ///
    /// # Arguments
    /// * `options` - Configuration for creation and policy checks on reuse
    /// * `name` - Name to look up or assign to the new box
    ///
    /// # Example
    /// ```javascript
    /// const result = await runtime.getOrCreate({ image: 'python:slim' }, 'my-worker');
    /// console.log(`Created: ${result.created}`);
    /// const box = result.box;
    /// ```
    #[napi]
    pub async fn get_or_create(
        &self,
        options: JsBoxOptions,
        name: Option<String>,
    ) -> Result<JsGetOrCreateResult> {
        let runtime = Arc::clone(&self.runtime);
        let options = boxlite::CreateBoxOptions::try_from(options).map_err(map_err)?;
        let (handle, created) = runtime
            .get_or_create(options, name)
            .await
            .map_err(map_err)?;

        Ok(JsGetOrCreateResult {
            inner_handle: Arc::new(handle),
            inner_created: created,
        })
    }

    /// List all boxes managed by this runtime.
    ///
    /// Returns metadata for all boxes, including stopped and failed boxes.
    ///
    /// # Returns
    /// Array of box information objects
    ///
    /// # Example
    /// ```javascript
    /// const boxes = await runtime.listInfo();
    /// boxes.forEach(box => {
    ///   console.log(`${box.id}: ${box.state.status}`);
    /// });
    /// ```
    #[napi]
    pub async fn list_info(&self) -> Result<Vec<JsBoxInfo>> {
        let runtime = Arc::clone(&self.runtime);
        let infos = runtime.list_info().await.map_err(map_err)?;

        Ok(infos.into_iter().map(JsBoxInfo::from).collect())
    }

    /// Get information about a specific box by ID or name.
    ///
    /// # Arguments
    /// * `id_or_name` - Either a box ID (ULID) or user-defined name
    ///
    /// # Returns
    /// Box information if found, null otherwise
    ///
    /// # Example
    /// ```javascript
    /// const info = await runtime.getInfo('my-python-box');
    /// if (info) {
    ///   console.log(`Status: ${info.state.status}`);
    /// }
    /// ```
    #[napi]
    pub async fn get_info(&self, id_or_name: String) -> Result<Option<JsBoxInfo>> {
        let runtime = Arc::clone(&self.runtime);
        Ok(runtime
            .get_info(&id_or_name)
            .await
            .map_err(map_err)?
            .map(JsBoxInfo::from))
    }

    /// Get a box handle by ID or name (for reattach or restart).
    ///
    /// This allows you to reconnect to a box that was created in a previous
    /// session or by another process.
    ///
    /// # Arguments
    /// * `id_or_name` - Either a box ID (ULID) or user-defined name
    ///
    /// # Returns
    /// Box handle if found, null otherwise
    ///
    /// # Example
    /// ```javascript
    /// const box = await runtime.get('my-python-box');
    /// if (box) {
    ///   await box.exec('python', ['--version']);
    /// }
    /// ```
    #[napi]
    pub async fn get(&self, id_or_name: String) -> Result<Option<JsBox>> {
        tracing::trace!("JsBoxlite.get() called with id_or_name={}", id_or_name);

        let runtime = Arc::clone(&self.runtime);
        let result = runtime.get(&id_or_name).await.map_err(map_err)?;

        tracing::trace!("Rust get() returned: is_some={}", result.is_some());

        let js_box = result.map(|handle| {
            tracing::trace!("Wrapping LiteBox in JsBox for id_or_name={}", id_or_name);
            JsBox {
                handle: Arc::new(handle),
            }
        });

        tracing::trace!(
            "Returning JsBox to JavaScript: is_some={}",
            js_box.is_some()
        );
        Ok(js_box)
    }

    /// Get runtime metrics.
    ///
    /// Returns aggregated statistics about all boxes managed by this runtime.
    ///
    /// # Example
    /// ```javascript
    /// const metrics = await runtime.metrics();
    /// console.log(`Boxes created: ${metrics.boxesCreatedTotal}`);
    /// console.log(`Running: ${metrics.numRunningBoxes}`);
    /// ```
    #[napi]
    pub async fn metrics(&self) -> napi::Result<JsRuntimeMetrics> {
        let runtime = Arc::clone(&self.runtime);
        let metrics = runtime.metrics().await.map_err(map_err)?;
        Ok(JsRuntimeMetrics::from(metrics))
    }

    /// Get the runtime image handle.
    #[napi(getter)]
    pub fn images(&self) -> Result<JsImageHandle> {
        let handle = self.runtime.images().map_err(map_err)?;
        Ok(JsImageHandle {
            handle: Arc::new(handle),
        })
    }

    #[napi(getter)]
    pub fn checkpoints(&self) -> crate::checkpoints::JsCheckpointHandle {
        crate::checkpoints::JsCheckpointHandle {
            handle: Arc::new(self.runtime.checkpoints()),
        }
    }

    /// Get the runtime volume handle.
    #[napi(getter)]
    pub fn volumes(&self) -> Result<JsVolumeHandle> {
        let handle = self.runtime.volumes().map_err(map_err)?;
        Ok(JsVolumeHandle {
            handle: Arc::new(handle),
        })
    }

    /// The organization's domains (REST runtimes only).
    #[napi(getter)]
    pub fn domains(&self) -> Result<JsDomainHandle> {
        let handle = self.runtime.domains().map_err(map_err)?;
        Ok(JsDomainHandle {
            handle: Arc::new(handle),
        })
    }

    /// Manage the organization's named secrets on a hosted runtime.
    #[napi(getter)]
    pub fn secrets(&self, env: Env) -> Result<JsSecretHandle> {
        Ok(JsSecretHandle {
            handle: self
                .runtime
                .secrets()
                .map_err(|err| secret_error(env, err))?,
        })
    }

    /// Remove a box by ID or name.
    ///
    /// This stops the box (if running) and deletes all associated files
    /// (rootfs, disk, configuration).
    ///
    /// # Arguments
    /// * `id_or_name` - Either a box ID (ULID) or user-defined name
    /// * `force` - If true, stop the box first if running (default: false)
    ///
    /// # Example
    /// ```javascript
    /// await runtime.remove('my-python-box', true);
    /// ```
    #[napi]
    pub async fn remove(&self, id_or_name: String, force: Option<bool>) -> Result<()> {
        let runtime = Arc::clone(&self.runtime);
        runtime
            .remove(&id_or_name, force.unwrap_or(false))
            .await
            .map_err(map_err)
    }

    /// Close the runtime (no-op, provided for API compatibility).
    ///
    /// BoxLite doesn't require explicit cleanup, but this method is provided
    /// for consistency with other SDKs.
    #[napi]
    pub fn close(&self) -> Result<()> {
        Ok(())
    }

    /// Gracefully shutdown all boxes in this runtime.
    ///
    /// This method stops all running boxes, waiting up to `timeout` seconds
    /// for each box to stop gracefully before force-killing it.
    ///
    /// After calling this method, the runtime is permanently shut down and
    /// will return errors for any new operations (like `create()`).
    ///
    /// # Arguments
    /// * `timeout` - Seconds to wait before force-killing each box:
    ///   - `null/undefined` - Use default timeout (10 seconds)
    ///   - Positive number - Wait that many seconds
    ///   - `-1` - Wait indefinitely (no timeout)
    ///
    /// # Example
    /// ```javascript
    /// // Default 10s timeout
    /// await runtime.shutdown();
    ///
    /// // Custom 30s timeout
    /// await runtime.shutdown(30);
    ///
    /// // Wait indefinitely
    /// await runtime.shutdown(-1);
    /// ```
    #[napi]
    pub async fn shutdown(&self, timeout: Option<i32>) -> Result<()> {
        let runtime = Arc::clone(&self.runtime);
        runtime.shutdown(timeout).await.map_err(map_err)
    }
}

/// Result of a `getOrCreate` operation.
#[napi]
pub struct JsGetOrCreateResult {
    inner_handle: Arc<boxlite::LiteBox>,
    inner_created: bool,
}

#[napi(object)]
pub struct JsManagedCreateFailure {
    pub admission: String,
    pub http_status: Option<u32>,
    pub box_id: Option<String>,
    pub message: String,
}

impl std::fmt::Debug for JsManagedCreateFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JsManagedCreateFailure")
            .field("http_status", &self.http_status)
            .finish_non_exhaustive()
    }
}

struct JsManagedCreateResult {
    result: std::result::Result<Arc<boxlite::LiteBox>, boxlite::ManagedCreateError>,
}

impl std::fmt::Debug for JsManagedCreateResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JsManagedCreateResult")
            .field("created", &self.result.is_ok())
            .finish_non_exhaustive()
    }
}

impl JsManagedCreateResult {
    fn into_object(self, env: &Env) -> Result<Object<'_>> {
        let mut object = Object::new(env)?;
        let result = std::rc::Rc::new(self);
        let created = result.clone();
        object.define_properties(&[
            napi::Property::new()
                .with_utf8_name("box")?
                .with_getter_closure(move |_, _| Ok(created.get_box())),
            napi::Property::new()
                .with_utf8_name("error")?
                .with_getter_closure(move |_, _| Ok(result.error())),
        ])?;
        Ok(object)
    }

    fn get_box(&self) -> Option<JsBox> {
        self.result.as_ref().ok().map(|handle| JsBox {
            handle: Arc::clone(handle),
        })
    }

    fn error(&self) -> Option<JsManagedCreateFailure> {
        self.result
            .as_ref()
            .err()
            .map(|error| JsManagedCreateFailure {
                admission: error.admission.as_str().into(),
                http_status: error.http_status.map(u32::from),
                box_id: error.box_id.as_ref().map(|id| id.as_str().to_owned()),
                message: error.source.to_string(),
            })
    }
}

#[napi]
impl JsGetOrCreateResult {
    /// Whether the box was newly created (true) or already existed (false).
    #[napi(getter)]
    pub fn created(&self) -> bool {
        self.inner_created
    }

    /// The box handle.
    #[napi(getter, js_name = "box")]
    pub fn get_box(&self) -> JsBox {
        JsBox {
            handle: Arc::clone(&self.inner_handle),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::outbound_proxy::{JsProxyCredentialInput, JsProxyUpdate};

    #[test]
    fn managed_proxy_debug_omits_credentials_and_error_details() {
        let update = JsProxyUpdate {
            url: Some("https://private.example".into()),
            credential: Some(JsProxyCredentialInput {
                username: "private-user".into(),
                password: "private-login".into(),
            }),
            clear_credential: None,
            registration_id: "private-id".into(),
        };
        let runtime =
            BoxliteRuntime::rest(boxlite::BoxliteRestOptions::new("https://private.example"))
                .unwrap();
        let handle = JsOutboundProxyHandle {
            handle: runtime.outbound_proxies().unwrap(),
        };
        let result = JsManagedCreateResult {
            result: Err(boxlite::BoxliteError::Network("private-error".into()).into()),
        };
        let failure = result.error().unwrap();
        assert!(failure.message.contains("private-error"));
        for output in [
            format!("{update:?}"),
            format!("{handle:?}"),
            format!("{result:?}"),
            format!("{failure:?}"),
        ] {
            assert!(!output.contains("private"));
        }
    }
}
