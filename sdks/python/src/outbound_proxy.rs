//! Python wrappers for Cloud organization proxy management.

use boxlite::{OutboundProxyHandle, ProxyCredential, ProxyCredentialChange};
use pyo3::{exceptions::PyRuntimeError, prelude::*};

use crate::util::map_err;

pyo3::import_exception!(boxlite.errors, ManagedCreateError);

pub(crate) fn map_managed_create_error(error: boxlite::ManagedCreateError) -> PyErr {
    ManagedCreateError::new_err((
        error.admission.as_str(),
        error.http_status,
        error.box_id.as_ref().map(|id| id.as_str().to_owned()),
        error.source.to_string(),
    ))
}

pub(crate) fn public_value(value: impl serde::Serialize) -> PyResult<Py<PyAny>> {
    let json = serde_json::to_string(&value)
        .map_err(|_| PyRuntimeError::new_err("invalid public proxy response"))?;
    Python::attach(|py| Ok(py.import("json")?.call_method1("loads", (json,))?.unbind()))
}

#[pyclass(name = "ProxyCredential")]
pub(crate) struct PyProxyCredential(ProxyCredential);

#[pymethods]
impl PyProxyCredential {
    #[new]
    fn new(username: String, password: String) -> PyResult<Self> {
        ProxyCredential::new(username, password)
            .map(Self)
            .map_err(map_err)
    }

    fn __repr__(&self) -> &'static str {
        "ProxyCredential([redacted])"
    }
}

#[pyclass(name = "OutboundProxyHandle")]
pub(crate) struct PyOutboundProxyHandle(pub(crate) OutboundProxyHandle);

#[pymethods]
impl PyOutboundProxyHandle {
    fn list<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let registry = self.0.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            public_value(registry.list().await.map_err(map_err)?)
        })
    }

    fn get<'py>(&self, py: Python<'py>, name: String) -> PyResult<Bound<'py, PyAny>> {
        let registry = self.0.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            public_value(registry.get(&name).await.map_err(map_err)?)
        })
    }

    #[pyo3(signature = (name, url, credential=None))]
    fn create<'py>(
        &self,
        py: Python<'py>,
        name: String,
        url: String,
        credential: Option<PyRef<'_, PyProxyCredential>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let registry = self.0.clone();
        let credential = credential.map(|credential| credential.0.clone());
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            public_value(
                registry
                    .create(&name, &url, credential.as_ref())
                    .await
                    .map_err(map_err)?,
            )
        })
    }

    #[pyo3(signature = (name, *, registration_id, url=None, credential=None, clear_credential=false))]
    fn update<'py>(
        slf: PyRef<'py, Self>,
        name: String,
        registration_id: String,
        url: Option<String>,
        credential: Option<PyRef<'_, PyProxyCredential>>,
        clear_credential: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        let change = ProxyCredentialChange::from_options(
            credential.map(|value| value.0.clone()),
            clear_credential,
        )
        .map_err(map_err)?;
        let registry = slf.0.clone();
        pyo3_async_runtimes::tokio::future_into_py(slf.py(), async move {
            public_value(
                registry
                    .update(&name, &registration_id, url.as_deref(), change)
                    .await
                    .map_err(map_err)?,
            )
        })
    }

    fn remove<'py>(
        &self,
        py: Python<'py>,
        name: String,
        registration_id: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        let registry = self.0.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            public_value(
                registry
                    .remove(&name, &registration_id)
                    .await
                    .map_err(map_err)?,
            )
        })
    }
}

// Preserve the difference between an omitted keyword and explicit None.
pub(crate) fn selection(
    kwargs: Option<&Bound<'_, pyo3::types::PyDict>>,
) -> PyResult<Option<Option<String>>> {
    let Some(args) = kwargs.filter(|a| !a.is_empty()) else {
        return Ok(None);
    };
    if args.len() == 1
        && let Some(value) = args.get_item("proxy")?
    {
        return Ok(Some(value.extract()?));
    }
    Err(pyo3::exceptions::PyTypeError::new_err(
        "expected only the proxy keyword",
    ))
}
