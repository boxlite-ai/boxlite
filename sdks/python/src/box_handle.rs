use std::sync::Arc;

use crate::agents::PyAgents;
use crate::exec::{PyExecution, PySyncExecResult};
use crate::executions::PyExecutions;
use crate::info::PyBoxInfo;
use crate::metrics::PyBoxMetrics;
use crate::mounts::PyMountHandle;
use crate::network::PyNetworkHandle;
use crate::snapshot_options::{PyCloneOptions, PyExportOptions};
use crate::snapshots::PySnapshotHandle;
use crate::ssh::PySshHandle;
use crate::util::map_err;
use boxlite::{BoxCommand, BoxResources, CloneOptions, ExportOptions, LiteBox, ResizeOptions};
use pyo3::prelude::*;

#[pyclass(name = "BoxResources")]
#[derive(Clone)]
pub(crate) struct PyBoxResources {
    #[pyo3(get)]
    pub(crate) disk_size_gb: u64,
    #[pyo3(get)]
    pub(crate) memory_mib: Option<u32>,
    #[pyo3(get)]
    pub(crate) requested_memory_mib: Option<u32>,
    #[pyo3(get)]
    pub(crate) plugged_hotplug_memory_mib: Option<u32>,
    #[pyo3(get)]
    pub(crate) pending_memory_mib: Option<u32>,
    #[pyo3(get)]
    pub(crate) cpus: Option<f64>,
    #[pyo3(get)]
    pub(crate) max_cpus: u8,
}

impl From<BoxResources> for PyBoxResources {
    fn from(res: BoxResources) -> Self {
        Self {
            disk_size_gb: res.disk_size_gb,
            memory_mib: res.memory_mib,
            requested_memory_mib: res.requested_memory_mib,
            plugged_hotplug_memory_mib: res.plugged_hotplug_memory_mib,
            pending_memory_mib: res.pending_memory_mib,
            cpus: res.cpus.map(|c| c.cores()),
            max_cpus: res.max_cpus,
        }
    }
}

#[pymethods]
impl PyBoxResources {
    fn __repr__(&self) -> String {
        format!(
            "BoxResources(cpus={:?}, memory_mib={:?}, disk_size_gb={})",
            self.cpus, self.memory_mib, self.disk_size_gb
        )
    }
}

#[pyclass(name = "Box")]
pub(crate) struct PyBox {
    pub(crate) handle: Arc<LiteBox>,
}

#[pymethods]
impl PyBox {
    /// Get the agent namespace without starting the Box.
    #[getter]
    fn agents<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let native = Py::new(py, PyAgents::new(self.handle.agents()))?;
        py.import("boxlite.agents")?
            .getattr("Agents")?
            .call1((native,))
    }

    #[getter]
    fn id(&self) -> PyResult<String> {
        Ok(self.handle.id().to_string())
    }

    #[getter]
    fn name(&self) -> Option<String> {
        self.handle.name().map(|s| s.to_string())
    }

    fn info<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let handle = Arc::clone(&self.handle);
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let info = handle.info().await.map_err(map_err)?;
            Ok(PyBoxInfo::from(info))
        })
    }

    #[pyo3(signature = (*, cpus=None, memory_mib=None, disk_size_gb=None))]
    fn resize<'py>(
        &self,
        py: Python<'py>,
        cpus: Option<f64>,
        memory_mib: Option<u32>,
        disk_size_gb: Option<u64>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let handle = Arc::clone(&self.handle);
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let res = handle
                .resize(ResizeOptions {
                    cpus,
                    memory_mib,
                    disk_size_gb,
                })
                .await
                .map_err(map_err)?;
            Ok(PyBoxResources::from(res))
        })
    }

    /// Get the live execution namespace without starting the box.
    ///
    /// Usage: `await box.executions().list()`, `await box.executions().get(id)`.
    fn executions(&self) -> PyExecutions {
        PyExecutions::new(Arc::clone(&self.handle))
    }

    /// Get the snapshot handle for snapshot operations.
    ///
    /// Usage: `box.snapshot.create("name")`, `box.snapshot.list()`, etc.
    #[getter]
    fn snapshot(&self) -> PySnapshotHandle {
        PySnapshotHandle {
            handle: Arc::clone(&self.handle),
        }
    }

    /// Get the network handle for this box.
    #[getter]
    fn network(&self) -> PyNetworkHandle {
        PyNetworkHandle {
            handle: Arc::clone(&self.handle),
        }
    }

    /// Get the SSH control handle for this box.
    ///
    /// Usage: `await box.ssh.configure(config)`, `await box.ssh.status()`.
    #[getter]
    fn ssh(&self) -> PySshHandle {
        PySshHandle::new(self.handle.ssh())
    }

    /// Get runtime directory mounts without starting the box.
    #[getter]
    fn mount(&self) -> PyMountHandle {
        PyMountHandle(self.handle.mount())
    }

    #[pyo3(signature = (command, args=None, env=None, tty=false, user=None, timeout_secs=None, cwd=None))]
    #[allow(clippy::too_many_arguments)]
    fn exec<'a>(
        &self,
        py: Python<'a>,
        command: String,
        args: Option<Vec<String>>,
        env: Option<Vec<(String, String)>>,
        tty: bool,
        user: Option<String>,
        timeout_secs: Option<f64>,
        cwd: Option<String>,
    ) -> PyResult<Bound<'a, PyAny>> {
        let handle = Arc::clone(&self.handle);
        let args = args.unwrap_or_default();

        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let cmd = build_box_command(command, args, env, tty, user, timeout_secs, cwd)?;
            let execution = handle.exec(cmd).await.map_err(map_err)?;

            Ok(PyExecution {
                execution: Arc::new(execution),
            })
        })
    }

    #[pyo3(signature = (command, args=None, env=None, user=None, timeout_secs=None, cwd=None, max_output_bytes=None))]
    #[allow(clippy::too_many_arguments)]
    fn exec_sync<'a>(
        &self,
        py: Python<'a>,
        command: String,
        args: Option<Vec<String>>,
        env: Option<Vec<(String, String)>>,
        user: Option<String>,
        timeout_secs: Option<f64>,
        cwd: Option<String>,
        max_output_bytes: Option<i64>,
    ) -> PyResult<Bound<'a, PyAny>> {
        let handle = Arc::clone(&self.handle);
        let args = args.unwrap_or_default();

        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let max_output_bytes = parse_max_output_bytes(max_output_bytes)?;
            let cmd = build_box_command(command, args, env, false, user, timeout_secs, cwd)?;
            let result = match max_output_bytes {
                Some(limit) => handle.exec_sync_with_limit(cmd, limit).await,
                None => handle.exec_sync(cmd).await,
            }
            .map_err(map_err)?;

            Ok(PySyncExecResult::from(result))
        })
    }

    /// Attach to a session in the box (docker-py shape):
    /// - no argument → the box's main command session (`run`'s COMMAND
    ///   runs as the container init; this follows it).
    /// - with `execution_id` → reattach to that exec session on a fresh
    ///   WebSocket; the caller discards any previous handle for the same
    ///   id. Raises if the server reports the session is no longer
    ///   attachable.
    /// - `stdin=False` → read-only attach (docker's `--no-stdin`). The
    ///   returned execution has no stdin, and the server refuses writes on
    ///   the socket rather than trusting the client.
    #[pyo3(signature = (execution_id=None, stdin=true))]
    fn attach<'a>(
        &self,
        py: Python<'a>,
        execution_id: Option<String>,
        stdin: bool,
    ) -> PyResult<Bound<'a, PyAny>> {
        let handle = Arc::clone(&self.handle);
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let mut options = match execution_id {
                Some(id) => boxlite::AttachOptions::execution(id),
                None => boxlite::AttachOptions::main(),
            };
            if !stdin {
                options = options.read_only();
            }
            let execution = handle.attach(options).await.map_err(map_err)?;
            Ok(PyExecution {
                execution: Arc::new(execution),
            })
        })
    }

    /// Start the box (initialize VM).
    fn start<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let handle = Arc::clone(&self.handle);

        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            handle.start().await.map_err(map_err)?;
            Ok(())
        })
    }

    /// Stop the box (preserves state for restart).
    fn stop<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let handle = Arc::clone(&self.handle);

        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            handle.stop().await.map_err(map_err)?;
            Ok(())
        })
    }

    fn metrics<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let handle = Arc::clone(&self.handle);

        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let metrics = handle.metrics().await.map_err(map_err)?;
            Ok(PyBoxMetrics::from(metrics))
        })
    }

    /// Export this box as a portable `.boxlite` archive.
    #[pyo3(signature = (*, options=None, dest))]
    fn export<'a>(
        &self,
        py: Python<'a>,
        options: Option<PyExportOptions>,
        dest: String,
    ) -> PyResult<Bound<'a, PyAny>> {
        let handle = Arc::clone(&self.handle);
        let options: ExportOptions = options.map(Into::into).unwrap_or_default();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let archive = handle
                .export(options, std::path::Path::new(&dest))
                .await
                .map_err(map_err)?;
            Ok(archive.path().to_string_lossy().to_string())
        })
    }

    /// Clone this box, creating a new box with copied disks.
    #[pyo3(signature = (*, options=None, name=None))]
    fn clone_box<'a>(
        &self,
        py: Python<'a>,
        options: Option<PyCloneOptions>,
        name: Option<String>,
    ) -> PyResult<Bound<'a, PyAny>> {
        let handle = Arc::clone(&self.handle);
        let options: CloneOptions = options.map(Into::into).unwrap_or_default();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let cloned = handle.clone_box(options, name).await.map_err(map_err)?;
            Ok(PyBox {
                handle: Arc::new(cloned),
            })
        })
    }

    /// Copy from host into the box container rootfs.
    #[pyo3(signature = (host_path, container_dest, copy_options=None))]
    fn copy_in<'a>(
        &self,
        py: Python<'a>,
        host_path: String,
        container_dest: String,
        copy_options: Option<crate::options::PyCopyOptions>,
    ) -> PyResult<Bound<'a, PyAny>> {
        let handle = Arc::clone(&self.handle);
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let opts: boxlite::CopyOptions =
                copy_options.map_or_else(boxlite::CopyOptions::default, Into::into);

            handle
                .copy_into(std::path::Path::new(&host_path), &container_dest, opts)
                .await
                .map_err(map_err)?;
            Ok(())
        })
    }

    /// Copy from box container rootfs to host.
    #[pyo3(signature = (container_src, host_dest, copy_options=None))]
    fn copy_out<'a>(
        &self,
        py: Python<'a>,
        container_src: String,
        host_dest: String,
        copy_options: Option<crate::options::PyCopyOptions>,
    ) -> PyResult<Bound<'a, PyAny>> {
        let handle = Arc::clone(&self.handle);
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let opts: boxlite::CopyOptions =
                copy_options.map_or_else(boxlite::CopyOptions::default, Into::into);

            handle
                .copy_out(&container_src, std::path::Path::new(&host_dest), opts)
                .await
                .map_err(map_err)?;
            Ok(())
        })
    }

    /// Enter async context manager - auto-starts the box (Testcontainers pattern).
    fn __aenter__<'a>(slf: PyRefMut<'_, Self>, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let handle = Arc::clone(&slf.handle);

        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            // Auto-start on context entry
            handle.start().await.map_err(map_err)?;
            Ok(PyBox { handle })
        })
    }

    #[allow(unsafe_op_in_unsafe_fn)]
    fn __aexit__<'a>(
        slf: PyRefMut<'a, Self>,
        py: Python<'a>,
        _exc_type: Py<PyAny>,
        _exc_val: Py<PyAny>,
        _exc_tb: Py<PyAny>,
    ) -> PyResult<Bound<'a, PyAny>> {
        let handle = Arc::clone(&slf.handle);

        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            handle.stop().await.map_err(map_err)?;
            Ok(())
        })
    }

    fn __repr__(&self) -> String {
        format!("Box(id={:?})", self.handle.id().to_string())
    }
}

fn build_box_command(
    command: String,
    args: Vec<String>,
    env: Option<Vec<(String, String)>>,
    tty: bool,
    user: Option<String>,
    timeout_secs: Option<f64>,
    cwd: Option<String>,
) -> PyResult<BoxCommand> {
    let mut cmd = BoxCommand::new(command);
    cmd = cmd.args(args);
    if let Some(env_vars) = env {
        for (k, v) in env_vars {
            cmd = cmd.env(k, v);
        }
    }
    if tty {
        cmd = cmd.tty(true);
    }
    if let Some(user) = user {
        cmd = cmd.user(user);
    }
    if let Some(secs) = timeout_secs {
        cmd = cmd.timeout_seconds(secs).map_err(map_err)?;
    }
    if let Some(cwd) = cwd {
        cmd = cmd.working_dir(cwd);
    }
    Ok(cmd)
}

fn parse_max_output_bytes(value: Option<i64>) -> PyResult<Option<usize>> {
    match value {
        None => Ok(None),
        Some(v) => usize::try_from(v).map(Some).map_err(|_| {
            map_err(boxlite::BoxliteError::InvalidArgument(
                "max_output_bytes must be in 1024..=10485760".into(),
            ))
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::{build_box_command, parse_max_output_bytes};
    use pyo3::types::{PyAnyMethods, PyTypeMethods};

    #[test]
    fn parse_max_output_bytes_accepts_none_and_non_negative() {
        pyo3::Python::attach(|_| {
            assert_eq!(parse_max_output_bytes(None).unwrap(), None);
            assert_eq!(parse_max_output_bytes(Some(0)).unwrap(), Some(0));
            assert_eq!(parse_max_output_bytes(Some(1024)).unwrap(), Some(1024));
            assert_eq!(
                parse_max_output_bytes(Some(10_485_760)).unwrap(),
                Some(10_485_760)
            );
        });
    }

    fn put_the_package_on_the_import_path(py: pyo3::Python<'_>) {
        let path = py.import("sys").unwrap().getattr("path").unwrap();
        let package_root = env!("CARGO_MANIFEST_DIR");
        if !path.contains(package_root).unwrap() {
            path.call_method1("insert", (0, package_root)).unwrap();
        }
    }

    #[test]
    fn parse_max_output_bytes_rejects_negative_as_invalid_argument() {
        pyo3::Python::attach(|py| {
            put_the_package_on_the_import_path(py);
            let err = parse_max_output_bytes(Some(-1)).unwrap_err();
            let exc_name = err.value(py).get_type().name().unwrap().to_string();
            assert_eq!(exc_name, "InvalidArgumentError");
        });
    }

    #[test]
    fn build_box_command_rejects_negative_timeout() {
        pyo3::Python::attach(|py| {
            put_the_package_on_the_import_path(py);
            let err = build_box_command(
                "echo".into(),
                vec!["hi".into()],
                None,
                false,
                None,
                Some(-1.0),
                None,
            )
            .unwrap_err();
            let exc_name = err.value(py).get_type().name().unwrap().to_string();
            assert_eq!(exc_name, "InvalidArgumentError");
        });
    }
}
