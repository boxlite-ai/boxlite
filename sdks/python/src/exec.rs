use crate::util::map_err;
use boxlite::Execution;
use pyo3::{Bound, PyAny, PyRef, PyResult, Python, pyclass, pymethods};
use std::sync::Arc;
use tokio::sync::Mutex;

/// A running or retained completed guest execution, including the main process.
#[pyclass(name = "ExecutionInfo", get_all, frozen)]
pub(crate) struct PyExecutionInfo {
    pub(crate) execution_id: String,
    pub(crate) argv: Vec<String>,
    /// Start time in Unix milliseconds.
    pub(crate) started_at: u64,
    pub(crate) tty: bool,
    pub(crate) is_main_session: bool,
    /// Execution state: `running` or `completed`.
    pub(crate) status: String,
}

impl From<boxlite::litebox::ExecutionInfo> for PyExecutionInfo {
    fn from(info: boxlite::litebox::ExecutionInfo) -> Self {
        Self {
            execution_id: info.execution_id,
            argv: info.argv,
            started_at: info.started_at,
            tty: info.tty,
            is_main_session: info.is_main_session,
            status: info.status,
        }
    }
}

#[pyclass(name = "ExecStdout")]
pub(crate) struct PyExecStdout {
    pub(crate) stream: Arc<Mutex<boxlite::ExecStdout>>,
}

#[pymethods]
impl PyExecStdout {
    fn __aiter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __anext__<'a>(&self, py: Python<'a>) -> PyResult<Option<Bound<'a, PyAny>>> {
        let stream = Arc::clone(&self.stream);

        let future = pyo3_async_runtimes::tokio::future_into_py(py, async move {
            use futures::StreamExt;
            let mut guard = stream.lock().await;
            match guard.next().await {
                Some(line) => Ok(line),
                None => Err(pyo3::exceptions::PyStopAsyncIteration::new_err("")),
            }
        })?;

        Ok(Some(future))
    }

    fn __repr__(&self) -> String {
        "ExecStdout(...)".to_string()
    }
}

#[pyclass(name = "ExecStdin")]
pub(crate) struct PyExecStdin {
    pub(crate) stream: Arc<Mutex<boxlite::ExecStdin>>,
}

#[pymethods]
impl PyExecStdin {
    /// Send data to stdin.
    fn send_input<'a>(&self, py: Python<'a>, data: Vec<u8>) -> PyResult<Bound<'a, PyAny>> {
        let stream = Arc::clone(&self.stream);

        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let mut guard = stream.lock().await;
            guard.write_all(&data).await.map_err(map_err)?;
            Ok(())
        })
    }

    /// Close stdin stream, signaling EOF to the process.
    fn close<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let stream = Arc::clone(&self.stream);

        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let mut guard = stream.lock().await;
            guard.close();
            Ok(())
        })
    }

    /// Check if stdin is closed.
    fn is_closed<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let stream = Arc::clone(&self.stream);

        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let guard = stream.lock().await;
            Ok(guard.is_closed())
        })
    }

    fn __repr__(&self) -> String {
        "ExecStdin(...)".to_string()
    }
}

#[pyclass(name = "ExecStderr")]
pub(crate) struct PyExecStderr {
    pub(crate) stream: Arc<Mutex<boxlite::ExecStderr>>,
}

#[pymethods]
impl PyExecStderr {
    fn __aiter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __anext__<'a>(&self, py: Python<'a>) -> PyResult<Option<Bound<'a, PyAny>>> {
        let stream = Arc::clone(&self.stream);

        let future = pyo3_async_runtimes::tokio::future_into_py(py, async move {
            use futures::StreamExt;
            let mut guard = stream.lock().await;
            match guard.next().await {
                Some(line) => Ok(line),
                None => Err(pyo3::exceptions::PyStopAsyncIteration::new_err("")),
            }
        })?;

        Ok(Some(future))
    }

    fn __repr__(&self) -> String {
        "ExecStderr(...)".to_string()
    }
}

#[pyclass(name = "ExecResult")]
pub(crate) struct PyExecResult {
    #[pyo3(get, set)]
    pub(crate) exit_code: i32,
    #[pyo3(get, set)]
    pub(crate) error_message: Option<String>,
}

#[pyclass(name = "Execution")]
pub(crate) struct PyExecution {
    pub(crate) execution: Arc<Execution>,
}

#[pymethods]
impl PyExecution {
    fn id(&self) -> PyResult<String> {
        Ok(self.execution.id().clone())
    }

    fn stdin(&self) -> PyResult<PyExecStdin> {
        let execution = unsafe { &mut *(Arc::as_ptr(&self.execution) as *mut Execution) };
        match execution.stdin() {
            Some(stream) => Ok(PyExecStdin {
                stream: Arc::new(Mutex::new(stream)),
            }),
            None => Err(pyo3::exceptions::PyRuntimeError::new_err(
                "stdin stream not available",
            )),
        }
    }

    fn stdout(&self) -> PyResult<PyExecStdout> {
        let execution = unsafe { &mut *(Arc::as_ptr(&self.execution) as *mut Execution) };
        match execution.stdout() {
            Some(stream) => Ok(PyExecStdout {
                stream: Arc::new(Mutex::new(stream)),
            }),
            None => Err(pyo3::exceptions::PyRuntimeError::new_err(
                "stdout stream not available",
            )),
        }
    }

    fn stderr(&self) -> PyResult<PyExecStderr> {
        let execution = unsafe { &mut *(Arc::as_ptr(&self.execution) as *mut Execution) };
        match execution.stderr() {
            Some(stream) => Ok(PyExecStderr {
                stream: Arc::new(Mutex::new(stream)),
            }),
            None => Err(pyo3::exceptions::PyRuntimeError::new_err(
                "stderr stream not available",
            )),
        }
    }

    fn wait<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let execution = Arc::clone(&self.execution);

        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let exec_result = execution.wait().await.map_err(map_err)?;
            Ok(PyExecResult {
                exit_code: exec_result.exit_code,
                error_message: exec_result.error_message,
            })
        })
    }

    fn kill<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let execution = Arc::clone(&self.execution);

        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            execution.kill().await.map_err(map_err)?;
            Ok(())
        })
    }

    /// Resize PTY terminal window.
    ///
    /// Only works for executions started with TTY enabled (tty=True).
    fn resize_tty<'a>(&self, py: Python<'a>, rows: u32, cols: u32) -> PyResult<Bound<'a, PyAny>> {
        let execution = Arc::clone(&self.execution);

        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            execution.resize_tty(rows, cols).await.map_err(map_err)?;
            Ok(())
        })
    }

    /// Send a POSIX signal to the running process.
    fn signal<'a>(&self, py: Python<'a>, signal: i32) -> PyResult<Bound<'a, PyAny>> {
        let execution = Arc::clone(&self.execution);

        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            execution.signal(signal).await.map_err(map_err)?;
            Ok(())
        })
    }

    fn __repr__(&self) -> String {
        "Execution(...)".to_string()
    }
}

/// Result of a synchronous, non-interactive command execution.
#[pyclass(name = "SyncExecResult", get_all, frozen, eq)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PySyncExecResult {
    pub(crate) exit_code: i32,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) stdout_truncated: bool,
    pub(crate) stderr_truncated: bool,
    pub(crate) error_message: Option<String>,
}

impl From<boxlite::SyncExecResult> for PySyncExecResult {
    fn from(res: boxlite::SyncExecResult) -> Self {
        Self {
            exit_code: res.exit_code,
            stdout: res.stdout,
            stderr: res.stderr,
            stdout_truncated: res.stdout_truncated,
            stderr_truncated: res.stderr_truncated,
            error_message: res.error_message,
        }
    }
}

#[pymethods]
impl PySyncExecResult {
    #[new]
    #[pyo3(signature = (exit_code, stdout, stderr, stdout_truncated=false, stderr_truncated=false, error_message=None))]
    fn new(
        exit_code: i32,
        stdout: String,
        stderr: String,
        stdout_truncated: bool,
        stderr_truncated: bool,
        error_message: Option<String>,
    ) -> Self {
        Self {
            exit_code,
            stdout,
            stderr,
            stdout_truncated,
            stderr_truncated,
            error_message,
        }
    }

    fn __repr__(&self) -> String {
        format!(
            "SyncExecResult(exit_code={}, stdout={:?}, stderr={:?}, stdout_truncated={}, stderr_truncated={}, error_message={:?})",
            self.exit_code,
            self.stdout,
            self.stderr,
            self.stdout_truncated,
            self.stderr_truncated,
            self.error_message
        )
    }
}

#[cfg(test)]
mod tests {
    use super::PySyncExecResult;

    #[test]
    fn sync_exec_result_from_core_preserves_fields() {
        let core = boxlite::SyncExecResult {
            exit_code: 42,
            stdout: "out".into(),
            stderr: "err".into(),
            stdout_truncated: true,
            stderr_truncated: false,
            error_message: Some("timed out".into()),
        };

        let py_res = PySyncExecResult::from(core);
        assert_eq!(py_res.exit_code, 42);
        assert_eq!(py_res.stdout, "out");
        assert_eq!(py_res.stderr, "err");
        assert!(py_res.stdout_truncated);
        assert!(!py_res.stderr_truncated);
        assert_eq!(py_res.error_message.as_deref(), Some("timed out"));
    }

    #[test]
    fn sync_exec_result_new_and_equality() {
        let a = PySyncExecResult::new(0, "ok".into(), "".into(), false, false, None);
        let b = PySyncExecResult::new(0, "ok".into(), "".into(), false, false, None);
        let c = PySyncExecResult::new(1, "ok".into(), "".into(), false, false, None);
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert!(a.__repr__().contains("exit_code=0"));
    }
}
