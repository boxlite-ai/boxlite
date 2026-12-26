use std::collections::BTreeMap;

use boxlite::SecretHandle;
use pyo3::prelude::*;

use crate::options::PySecret;
use crate::util::map_err;

/// Use the name when creating a Box and the ID when removing the secret.
#[pyclass(name = "SecretIdentity", frozen, get_all)]
pub(crate) struct PySecretIdentity {
    id: String,
    name: String,
}

/// The stored routing policy and guest placeholder for an organization secret.
#[pyclass(name = "SecretMetadata", frozen, get_all)]
pub(crate) struct PySecretMetadata {
    id: String,
    name: String,
    hosts: Vec<String>,
    headers: BTreeMap<String, String>,
    placeholder: String,
}

#[pyclass(name = "SecretHandle")]
pub(crate) struct PySecretHandle(pub(crate) SecretHandle);

#[pymethods]
impl PySecretHandle {
    /// Store a secret and return its SecretIdentity.
    fn create<'py>(&self, py: Python<'py>, secret: PySecret) -> PyResult<Bound<'py, PyAny>> {
        let handle = self.0.clone();
        let secret = secret.into();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let saved = handle.create(&secret).await.map_err(map_err)?;
            Ok(PySecretIdentity {
                id: saved.id,
                name: saved.name,
            })
        })
    }

    /// Return SecretMetadata for every secret in the organization.
    fn list<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let handle = self.0.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let secrets = handle.list().await.map_err(map_err)?;
            Ok(secrets
                .into_iter()
                .map(|secret| PySecretMetadata {
                    id: secret.id,
                    name: secret.name,
                    hosts: secret.hosts,
                    headers: secret.headers,
                    placeholder: secret.placeholder,
                })
                .collect::<Vec<_>>())
        })
    }

    /// Remove an unused organization secret by UUID.
    fn remove<'py>(&self, py: Python<'py>, id: String) -> PyResult<Bound<'py, PyAny>> {
        let handle = self.0.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            handle.remove(&id).await.map_err(map_err)?;
            Ok(())
        })
    }
}
