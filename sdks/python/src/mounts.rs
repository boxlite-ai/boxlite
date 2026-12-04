use std::str::FromStr;

use boxlite::runtime::options::{MountSpec, MountType};
use boxlite::{BoxliteError, MountHandle, MountInfo, MountOptions};
use pyo3::prelude::*;

use crate::util::map_err;

#[pyclass(name = "MountOptions", get_all, set_all)]
pub(crate) struct PyMountOptions {
    r#type: Option<String>,
    source: Option<String>,
    target: String,
    read_only: bool,
    managed_volume: Option<String>,
}

#[pymethods]
impl PyMountOptions {
    #[new]
    #[pyo3(signature = (*, r#type = None, source = None, target, read_only = false, managed_volume = None))]
    fn new(
        r#type: Option<String>,
        source: Option<String>,
        target: String,
        read_only: bool,
        managed_volume: Option<String>,
    ) -> Self {
        Self {
            r#type,
            source,
            target,
            read_only,
            managed_volume,
        }
    }
}

#[pyclass(name = "MountInfo", frozen, get_all)]
pub(crate) struct PyMountInfo {
    source: String,
    target: String,
    read_only: bool,
    state: String,
    managed_volume: Option<String>,
    sub_path: Option<String>,
}

impl From<MountInfo> for PyMountInfo {
    fn from(info: MountInfo) -> Self {
        Self {
            source: info.source.display().to_string(),
            target: info.target.display().to_string(),
            read_only: info.read_only,
            state: info.state.to_string(),
            managed_volume: info.managed_volume,
            sub_path: info.sub_path,
        }
    }
}

/// Runtime directory and managed volume mounts of one box, reached as `box.mount`.
///
/// A mount's `state` is `configured` while it is saved for the box's next
/// start, `preparing` until the guest confirms it, `mounted` once it is
/// visible in the container and `detaching` while its removal is incomplete.
/// No operation starts the box.
#[pyclass(name = "MountHandle")]
pub(crate) struct PyMountHandle(pub(crate) MountHandle);

#[pymethods]
impl PyMountHandle {
    /// Deliver a host directory or local managed volume into the container.
    ///
    /// A running box answers once the guest confirmed the mount. A stopped
    /// box saves it for its next start and answers `configured`.
    fn add<'py>(&self, py: Python<'py>, options: &PyMountOptions) -> PyResult<Bound<'py, PyAny>> {
        let mount = self.0.clone();
        let mount_options = if let Some(kind) = options.r#type.as_deref() {
            let mount_type = MountType::from_str(kind).map_err(map_err)?;
            if options.managed_volume.is_some() {
                return Err(map_err(BoxliteError::InvalidArgument(
                    "an explicit mount type cannot be combined with managed_volume".into(),
                )));
            }
            let spec = MountSpec {
                mount_type,
                source: options.source.clone(),
                target: options.target.clone(),
                read_only: options.read_only,
                sub_path: None,
            };
            spec.validate().map_err(map_err)?;
            spec.into()
        } else {
            MountOptions {
                source: options.source.as_deref().unwrap_or_default().into(),
                target: (&options.target).into(),
                read_only: options.read_only,
                managed_volume: options.managed_volume.clone(),
                sub_path: None,
            }
        };
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            mount
                .add(mount_options)
                .await
                .map(PyMountInfo::from)
                .map_err(map_err)
        })
    }

    /// Remove the mount at `target`, saved or live. Raises `NotFoundError`
    /// when no mount is there.
    fn remove<'py>(&self, py: Python<'py>, target: String) -> PyResult<Bound<'py, PyAny>> {
        let mount = self.0.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            mount.remove(target).await.map_err(map_err)
        })
    }

    /// Every mount of the box, saved or live.
    fn list<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let mount = self.0.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            Ok(mount
                .list()
                .await
                .map_err(map_err)?
                .into_iter()
                .map(PyMountInfo::from)
                .collect::<Vec<_>>())
        })
    }

    /// The mount at `target`, or `None` when no mount is there.
    fn get<'py>(&self, py: Python<'py>, target: String) -> PyResult<Bound<'py, PyAny>> {
        let mount = self.0.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            Ok(mount
                .get(target)
                .await
                .map_err(map_err)?
                .map(PyMountInfo::from))
        })
    }
}
