use std::sync::Arc;

use boxlite::Execution;
use napi::bindgen_prelude::*;
use napi_derive::napi;
use tokio::sync::Mutex;

use crate::util::map_err;

// Error messages for stream access
const ERR_STDIN_UNAVAILABLE: &str = "stdin stream not available";
const ERR_STDOUT_UNAVAILABLE: &str = "stdout stream not available";
const ERR_STDERR_UNAVAILABLE: &str = "stderr stream not available";

/// Metadata for a running or retained completed guest execution, including its main process.
#[napi(object)]
#[derive(Debug)]
pub struct JsExecutionInfo {
    pub execution_id: String,
    pub argv: Vec<String>,
    /// Start time in Unix milliseconds.
    pub started_at: f64,
    pub tty: bool,
    pub is_main_session: bool,
    /// Execution state: `running` or `completed`.
    pub status: String,
}

impl From<boxlite::litebox::ExecutionInfo> for JsExecutionInfo {
    fn from(info: boxlite::litebox::ExecutionInfo) -> Self {
        Self {
            execution_id: info.execution_id,
            argv: info.argv,
            started_at: info.started_at as f64,
            tty: info.tty,
            is_main_session: info.is_main_session,
            status: info.status,
        }
    }
}

/// Execution result containing the exit code.
#[napi(object)]
#[derive(Clone, Debug)]
pub struct JsExecResult {
    /// Process exit code (0 = success, non-zero = error)
    pub exit_code: i32,
    /// Diagnostic error message when process died unexpectedly.
    /// Undefined if the process exited normally.
    pub error_message: Option<String>,
}

/// Result of a synchronous command execution.
#[napi(object)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JsSyncExecResult {
    /// Process exit code (0 = success, non-zero = error)
    pub exit_code: i32,
    /// Collected standard output
    pub stdout: String,
    /// Collected standard error
    pub stderr: String,
    /// Whether stdout was truncated (exceeded maxOutputBytes or guest output buffering dropped data)
    pub stdout_truncated: bool,
    /// Whether stderr was truncated (exceeded maxOutputBytes or guest output buffering dropped data)
    pub stderr_truncated: bool,
    /// Diagnostic error message when process died unexpectedly.
    /// Undefined if the process exited normally.
    pub error_message: Option<String>,
}

impl From<boxlite::SyncExecResult> for JsSyncExecResult {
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

/// Stdout stream for reading command output.
///
/// Provides line-by-line access to stdout via async iteration.
#[napi]
pub struct JsExecStdout {
    pub(crate) stream: Arc<Mutex<boxlite::ExecStdout>>,
}

#[napi]
impl JsExecStdout {
    /// Read the next line from stdout.
    ///
    /// Returns null when the stream is closed (EOF).
    ///
    /// # Example
    /// ```javascript
    /// const stdout = execution.stdout();
    /// while (true) {
    ///   const line = await stdout.next();
    ///   if (line === null) break;
    ///   console.log(line);
    /// }
    /// ```
    #[napi]
    pub async fn next(&self) -> Result<Option<String>> {
        use futures::StreamExt;
        let mut guard = self.stream.lock().await;
        Ok(guard.next().await)
    }
}

/// Stderr stream for reading command error output.
///
/// Provides line-by-line access to stderr via async iteration.
#[napi]
pub struct JsExecStderr {
    pub(crate) stream: Arc<Mutex<boxlite::ExecStderr>>,
}

#[napi]
impl JsExecStderr {
    /// Read the next line from stderr.
    ///
    /// Returns null when the stream is closed (EOF).
    ///
    /// # Example
    /// ```javascript
    /// const stderr = execution.stderr();
    /// while (true) {
    ///   const line = await stderr.next();
    ///   if (line === null) break;
    ///   console.error(line);
    /// }
    /// ```
    #[napi]
    pub async fn next(&self) -> Result<Option<String>> {
        use futures::StreamExt;
        let mut guard = self.stream.lock().await;
        Ok(guard.next().await)
    }
}

/// Stdin stream for writing data to command input.
#[napi]
pub struct JsExecStdin {
    pub(crate) stream: Arc<Mutex<boxlite::ExecStdin>>,
}

#[napi]
impl JsExecStdin {
    /// Write data to stdin.
    ///
    /// # Arguments
    /// * `data` - Bytes to write (Buffer or Uint8Array)
    ///
    /// # Example
    /// ```javascript
    /// const stdin = execution.stdin();
    /// await stdin.write(Buffer.from('hello\n'));
    /// await stdin.write(new Uint8Array([10])); // newline
    /// ```
    #[napi]
    pub async fn write(&self, data: Buffer) -> Result<()> {
        let mut guard = self.stream.lock().await;
        guard.write_all(data.as_ref()).await.map_err(map_err)
    }

    /// Send a string to stdin (automatically encodes as UTF-8).
    ///
    /// # Arguments
    /// * `text` - String to write
    ///
    /// # Example
    /// ```javascript
    /// const stdin = execution.stdin();
    /// await stdin.writeString('Hello, world!\n');
    /// ```
    #[napi]
    pub async fn write_string(&self, text: String) -> Result<()> {
        self.write(text.into_bytes().into()).await
    }

    /// Close stdin stream, signaling EOF to the process.
    ///
    /// After closing, the process will receive EOF on its stdin.
    /// This is necessary for commands like `tar xf -` that read
    /// until EOF before processing.
    ///
    /// # Example
    /// ```javascript
    /// const stdin = await execution.stdin();
    /// await stdin.write(Buffer.from(data));
    /// await stdin.close();
    /// ```
    #[napi]
    pub async fn close(&self) -> Result<()> {
        let mut guard = self.stream.lock().await;
        guard.close();
        Ok(())
    }
}

/// Execution handle for a running command.
///
/// Provides access to stdin/stdout/stderr streams and allows waiting
/// for the command to complete.
#[napi]
pub struct JsExecution {
    pub(crate) execution: Arc<Mutex<Execution>>,
}

#[napi]
impl JsExecution {
    /// Get the execution's unique identifier.
    ///
    /// # Example
    /// ```javascript
    /// console.log(`Execution ID: ${execution.id()}`);
    /// ```
    #[napi]
    pub async fn id(&self) -> String {
        let guard = self.execution.lock().await;
        guard.id().clone()
    }

    /// Get stdin writer.
    ///
    /// Returns an error if stdin is not available (e.g., command
    /// doesn't support stdin or it was already consumed).
    ///
    /// # Example
    /// ```javascript
    /// const stdin = execution.stdin();
    /// await stdin.writeString('input data\n');
    /// ```
    #[napi]
    pub async fn stdin(&self) -> Result<JsExecStdin> {
        let mut guard = self.execution.lock().await;
        match guard.stdin() {
            Some(stream) => Ok(JsExecStdin {
                stream: Arc::new(Mutex::new(stream)),
            }),
            None => Err(Error::from_reason(ERR_STDIN_UNAVAILABLE)),
        }
    }

    /// Get stdout reader.
    ///
    /// Returns an error if stdout is not available.
    ///
    /// # Example
    /// ```javascript
    /// const stdout = execution.stdout();
    /// while (true) {
    ///   const line = await stdout.next();
    ///   if (line === null) break;
    ///   console.log(line);
    /// }
    /// ```
    #[napi]
    pub async fn stdout(&self) -> Result<JsExecStdout> {
        let mut guard = self.execution.lock().await;
        match guard.stdout() {
            Some(stream) => Ok(JsExecStdout {
                stream: Arc::new(Mutex::new(stream)),
            }),
            None => Err(Error::from_reason(ERR_STDOUT_UNAVAILABLE)),
        }
    }

    /// Get stderr reader.
    ///
    /// Returns an error if stderr is not available.
    ///
    /// # Example
    /// ```javascript
    /// const stderr = execution.stderr();
    /// while (true) {
    ///   const line = await stderr.next();
    ///   if (line === null) break;
    ///   console.error(line);
    /// }
    /// ```
    #[napi]
    pub async fn stderr(&self) -> Result<JsExecStderr> {
        let mut guard = self.execution.lock().await;
        match guard.stderr() {
            Some(stream) => Ok(JsExecStderr {
                stream: Arc::new(Mutex::new(stream)),
            }),
            None => Err(Error::from_reason(ERR_STDERR_UNAVAILABLE)),
        }
    }

    /// Wait for the command to complete.
    ///
    /// Blocks until the process exits and returns the exit code.
    ///
    /// # Returns
    /// A `Promise<JsExecResult>` with the exit code
    ///
    /// # Example
    /// ```javascript
    /// const result = await execution.wait();
    /// if (result.exitCode !== 0) {
    ///   console.error(`Command failed with exit code ${result.exitCode}`);
    /// }
    /// ```
    #[napi]
    pub async fn wait(&self) -> Result<JsExecResult> {
        let exec = self.execution.lock().await.clone();
        let exec_result = exec.wait().await.map_err(map_err)?;
        Ok(JsExecResult {
            exit_code: exec_result.exit_code,
            error_message: exec_result.error_message,
        })
    }

    /// Kill the running command (send SIGKILL).
    #[napi]
    pub async fn kill(&self) -> Result<()> {
        let exec = self.execution.lock().await.clone();
        exec.kill().await.map_err(map_err)
    }

    /// Resize the TTY window (only works for TTY-enabled executions).
    #[napi(js_name = "resizeTty")]
    pub async fn resize_tty(&self, rows: u32, cols: u32) -> Result<()> {
        let exec = self.execution.lock().await.clone();
        exec.resize_tty(rows, cols).await.map_err(map_err)
    }

    /// Send a signal to the running process.
    #[napi]
    pub async fn signal(&self, signal: i32) -> Result<()> {
        let exec = self.execution.lock().await.clone();
        exec.signal(signal).await.map_err(map_err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn js_sync_exec_result_from_core_preserves_all_fields() {
        let core = boxlite::SyncExecResult {
            exit_code: 42,
            stdout: "out".to_string(),
            stderr: "err".to_string(),
            stdout_truncated: true,
            stderr_truncated: false,
            error_message: Some("terminated by signal".to_string()),
        };

        let js = JsSyncExecResult::from(core);
        assert_eq!(
            js,
            JsSyncExecResult {
                exit_code: 42,
                stdout: "out".to_string(),
                stderr: "err".to_string(),
                stdout_truncated: true,
                stderr_truncated: false,
                error_message: Some("terminated by signal".to_string()),
            }
        );
    }

    #[test]
    fn js_sync_exec_result_from_core_handles_none_error_message() {
        let core = boxlite::SyncExecResult {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
            stdout_truncated: false,
            stderr_truncated: true,
            error_message: None,
        };

        let js = JsSyncExecResult::from(core);
        assert_eq!(js.exit_code, 0);
        assert!(!js.stdout_truncated);
        assert!(js.stderr_truncated);
        assert_eq!(js.error_message, None);
    }
}
