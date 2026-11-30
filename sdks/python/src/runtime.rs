use std::sync::Arc;

use boxlite::experimental::{ExperimentalFeatures, RuntimeBuilder};
use boxlite::{BoxArchive, BoxOptions, BoxliteOptions, BoxliteRuntime, CreateBoxOptions};
use pyo3::{prelude::*, types::PyDict};

use crate::box_handle::PyBox;
use crate::domains::PyDomainHandle;
use crate::images::PyImageHandle;
use crate::info::PyBoxInfo;
use crate::metrics::PyRuntimeMetrics;
use crate::options::{PyBoxOptions, PyBoxliteRestOptions, PyOptions};
use crate::util::{map_err, map_outbound_err, outbound_policy};
use crate::volumes::PyVolumeHandle;

fn complete_create_options(options: PyBoxOptions) -> PyResult<BoxOptions> {
    if options
        .network
        .as_ref()
        .is_some_and(|network| network.outbound.is_some())
    {
        return Err(map_err(boxlite::BoxliteError::InvalidArgument(
            "complete policy cannot be combined with legacy outbound options".into(),
        )));
    }
    CreateBoxOptions::try_from(options)
        .and_then(BoxOptions::try_from)
        .map_err(map_err)
}

#[pyclass(name = "Boxlite")]
pub(crate) struct PyBoxlite {
    pub(crate) runtime: Arc<BoxliteRuntime>,
}

#[pymethods]
impl PyBoxlite {
    #[new]
    #[pyo3(signature = (options, *, experimental_features = ""))]
    fn new(options: PyOptions, experimental_features: &str) -> PyResult<Self> {
        let features = ExperimentalFeatures::parse(experimental_features).map_err(map_err)?;
        let core_opts = options.into_core()?;
        // Executable-owned logging init (the library no longer auto-installs a subscriber).
        let _ = boxlite::init_logging_for(&core_opts.home_dir);
        let runtime = RuntimeBuilder::new(core_opts)
            .with_features(features)
            .build()
            .map_err(map_err)?;

        Ok(Self {
            runtime: Arc::new(runtime),
        })
    }

    #[staticmethod]
    fn default() -> PyResult<Self> {
        // Executable-owned logging init (the library no longer auto-installs a
        // subscriber). The default runtime uses `BoxliteOptions::default()`, so
        // we mirror its home_dir for the log location.
        let _ = boxlite::init_logging_for(&BoxliteOptions::default().home_dir);
        let runtime = BoxliteRuntime::default_runtime();
        Ok(Self {
            runtime: Arc::new(runtime.clone()),
        })
    }

    /// Create a REST-backed runtime connecting to a remote BoxLite server.
    ///
    /// All box operations are delegated to the remote server via HTTP.
    ///
    /// Example::
    ///
    ///     opts = boxlite.BoxliteRestOptions(url="https://api.example.com")
    ///     runtime = boxlite.Boxlite.rest(opts)
    ///
    ///     # From environment variables
    ///     opts = boxlite.BoxliteRestOptions.from_env()
    ///     runtime = boxlite.Boxlite.rest(opts)
    #[staticmethod]
    fn rest(options: PyBoxliteRestOptions) -> PyResult<Self> {
        let runtime = BoxliteRuntime::rest(options.into()).map_err(map_err)?;
        Ok(Self {
            runtime: Arc::new(runtime),
        })
    }

    #[staticmethod]
    fn init_default(options: PyOptions) -> PyResult<()> {
        let core_opts = options.into_core()?;
        let _ = boxlite::init_logging_for(&core_opts.home_dir);
        BoxliteRuntime::init_default_runtime(core_opts).map_err(map_err)
    }

    #[pyo3(signature = (options, name=None))]
    fn create<'py>(
        &self,
        py: Python<'py>,
        options: PyBoxOptions,
        name: Option<String>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let runtime = Arc::clone(&self.runtime);
        let opts = boxlite::CreateBoxOptions::try_from(options).map_err(map_err)?;
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let handle = runtime.create(opts, name).await.map_err(map_err)?;
            Ok(PyBox {
                handle: Arc::new(handle),
            })
        })
    }

    #[pyo3(signature = (options, policy, name=None))]
    fn create_with_outbound_policy<'py>(
        &self,
        py: Python<'py>,
        options: PyBoxOptions,
        policy: &Bound<'_, PyDict>,
        name: Option<String>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let options = complete_create_options(options)?;
        let policy = outbound_policy(policy)?;
        let runtime = Arc::clone(&self.runtime);
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let handle = runtime
                .create_with_complete_outbound_policy(options, name, policy)
                .await
                .map_err(map_outbound_err)?;
            Ok(PyBox {
                handle: Arc::new(handle),
            })
        })
    }

    #[pyo3(signature = (options, policy, name=None))]
    fn get_or_create_with_outbound_policy<'py>(
        &self,
        py: Python<'py>,
        options: PyBoxOptions,
        policy: &Bound<'_, PyDict>,
        name: Option<String>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let options = complete_create_options(options)?;
        let policy = outbound_policy(policy)?;
        let runtime = Arc::clone(&self.runtime);
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let (handle, created) = runtime
                .get_or_create_with_complete_outbound_policy(options, name, policy)
                .await
                .map_err(map_outbound_err)?;
            Ok((
                PyBox {
                    handle: Arc::new(handle),
                },
                created,
            ))
        })
    }

    #[pyo3(signature = (_state=None))]
    fn list_info<'py>(
        &self,
        py: Python<'py>,
        _state: Option<String>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let runtime = Arc::clone(&self.runtime);
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let infos = runtime.list_info().await.map_err(map_err)?;
            Ok(infos.into_iter().map(PyBoxInfo::from).collect::<Vec<_>>())
        })
    }

    /// Get information about a specific box by ID or name.
    fn get_info<'py>(&self, py: Python<'py>, id_or_name: String) -> PyResult<Bound<'py, PyAny>> {
        let runtime = Arc::clone(&self.runtime);
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            Ok(runtime
                .get_info(&id_or_name)
                .await
                .map_err(map_err)?
                .map(PyBoxInfo::from))
        })
    }

    /// Get a box handle by ID or name (for reattach or restart).
    fn get<'py>(&self, py: Python<'py>, id_or_name: String) -> PyResult<Bound<'py, PyAny>> {
        let runtime = Arc::clone(&self.runtime);
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            tracing::trace!("Python get() called with id_or_name={}", id_or_name);

            let result = runtime.get(&id_or_name).await.map_err(map_err)?;

            tracing::trace!("Rust get() returned: is_some={}", result.is_some());

            let py_box = result.map(|handle| {
                tracing::trace!("Wrapping LiteBox in PyBox for id_or_name={}", id_or_name);
                PyBox {
                    handle: Arc::new(handle),
                }
            });

            tracing::trace!("Returning PyBox to Python: is_some={}", py_box.is_some());
            Ok(py_box)
        })
    }

    /// Get an existing box by name, or create a new one if it doesn't exist.
    #[pyo3(signature = (options, name=None))]
    fn get_or_create<'py>(
        &self,
        py: Python<'py>,
        options: PyBoxOptions,
        name: Option<String>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let runtime = Arc::clone(&self.runtime);
        let opts = boxlite::CreateBoxOptions::try_from(options).map_err(map_err)?;
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let (handle, created) = runtime.get_or_create(opts, name).await.map_err(map_err)?;
            Ok((
                PyBox {
                    handle: Arc::new(handle),
                },
                created,
            ))
        })
    }

    fn metrics<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let runtime = Arc::clone(&self.runtime);
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let metrics = runtime.metrics().await.map_err(map_err)?;
            Ok(PyRuntimeMetrics::from(metrics))
        })
    }

    #[getter]
    fn images(&self) -> PyResult<PyImageHandle> {
        let handle = self.runtime.images().map_err(map_err)?;
        Ok(PyImageHandle {
            handle: Arc::new(handle),
        })
    }

    #[getter]
    fn checkpoints(&self) -> crate::checkpoints::PyCheckpointHandle {
        crate::checkpoints::PyCheckpointHandle {
            handle: Arc::new(self.runtime.checkpoints()),
        }
    }

    /// Return the runtime-scoped named-volume handle.
    ///
    /// The handle exposes asynchronous create, list, get, and remove operations
    /// for backends that support named volumes. Unsupported backends raise the
    /// same BoxLite error they return through the lower-level runtime API.
    #[getter]
    fn volumes(&self) -> PyResult<PyVolumeHandle> {
        let handle = self.runtime.volumes().map_err(map_err)?;
        Ok(PyVolumeHandle {
            handle: Arc::new(handle),
        })
    }

    /// Return the organization's domain handle: list, bind and unbind
    /// domains by name. A local runtime raises the same unsupported error as
    /// the runtime API.
    #[getter]
    fn domains(&self) -> PyResult<PyDomainHandle> {
        let handle = self.runtime.domains().map_err(map_err)?;
        Ok(PyDomainHandle {
            handle: Arc::new(handle),
        })
    }

    /// Remove a box by ID or name.
    #[pyo3(signature = (id_or_name, force=false))]
    fn remove<'py>(
        &self,
        py: Python<'py>,
        id_or_name: String,
        force: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        let runtime = Arc::clone(&self.runtime);
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            runtime.remove(&id_or_name, force).await.map_err(map_err)?;
            Ok(())
        })
    }

    fn close(&self) -> PyResult<()> {
        Ok(())
    }

    /// Gracefully shutdown all boxes in this runtime.
    #[pyo3(signature = (timeout=None))]
    fn shutdown<'py>(&self, py: Python<'py>, timeout: Option<i32>) -> PyResult<Bound<'py, PyAny>> {
        let runtime = Arc::clone(&self.runtime);
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            runtime.shutdown(timeout).await.map_err(map_err)?;
            Ok(())
        })
    }

    // ========================================================================
    // IMPORT (kept on runtime - export moved to Box)
    // ========================================================================

    /// Import a box from a `.boxlite` archive.
    ///
    /// Returns a Box handle for the imported box.
    /// If `name` is omitted, the imported box remains unnamed.
    /// Server implementations must pass `untrusted=True` for uploaded bytes so
    /// host-only features and filesystem paths are rejected and server-owned
    /// security is enforced.
    #[pyo3(signature = (archive_path, name=None, *, untrusted=false))]
    fn import_box<'py>(
        &self,
        py: Python<'py>,
        archive_path: String,
        name: Option<String>,
        untrusted: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        let runtime = Arc::clone(&self.runtime);
        let archive = if untrusted {
            BoxArchive::from_untrusted_upload(archive_path)
        } else {
            BoxArchive::new(archive_path)
        };
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let handle = runtime.import_box(archive, name).await.map_err(map_err)?;
            Ok(PyBox {
                handle: Arc::new(handle),
            })
        })
    }

    fn __enter__(slf: PyRef<'_, Self>) -> PyResult<PyRef<'_, Self>> {
        Ok(slf)
    }

    fn __exit__(
        &self,
        _exc_type: Py<PyAny>,
        _exc_val: Py<PyAny>,
        _exc_tb: Py<PyAny>,
    ) -> PyResult<()> {
        self.close()
    }

    fn __repr__(&self) -> String {
        "Boxlite(open=true)".to_string()
    }
}
