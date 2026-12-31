//! Command execution types
//!
//! Type definitions for executing commands in a box.
//! The actual execution logic is in BoxImpl::exec().

use super::LiteBox;
use crate::BoxliteError;
use crate::portal::interfaces::exec::OutputDrops;
use crate::runtime::backend::ExecBackend;
use crate::telemetry::usage::options as usage_options;
use boxlite_shared::errors::BoxliteResult;
use futures::{Stream, StreamExt};
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::sync::mpsc;

pub const DEFAULT_SYNC_EXEC_TIMEOUT_SECS: f64 = 30.0;
pub const MIN_SYNC_EXEC_TIMEOUT_SECS: f64 = 0.1;
pub const MAX_SYNC_EXEC_TIMEOUT_SECS: f64 = 300.0;
pub const DEFAULT_SYNC_EXEC_MAX_OUTPUT_BYTES: usize = 1024 * 1024;
pub const MIN_SYNC_EXEC_MAX_OUTPUT_BYTES: usize = 1024;
pub const MAX_SYNC_EXEC_MAX_OUTPUT_BYTES: usize = 10 * 1024 * 1024;

/// Validate synchronous exec parameters and resolve their defaults.
pub fn validate_sync_exec(
    command: &str,
    tty: bool,
    timeout_seconds: Option<f64>,
    max_output_bytes: Option<usize>,
) -> BoxliteResult<(Duration, usize)> {
    if command.is_empty() {
        return Err(BoxliteError::InvalidArgument(
            "command must not be empty".into(),
        ));
    }
    if tty {
        return Err(BoxliteError::InvalidArgument(
            "sync exec does not support tty".into(),
        ));
    }
    let seconds = timeout_seconds.unwrap_or(DEFAULT_SYNC_EXEC_TIMEOUT_SECS);
    if !(MIN_SYNC_EXEC_TIMEOUT_SECS..=MAX_SYNC_EXEC_TIMEOUT_SECS).contains(&seconds) {
        return Err(BoxliteError::InvalidArgument(format!(
            "timeout_seconds must be in {MIN_SYNC_EXEC_TIMEOUT_SECS}..={MAX_SYNC_EXEC_TIMEOUT_SECS}"
        )));
    }
    let limit = max_output_bytes.unwrap_or(DEFAULT_SYNC_EXEC_MAX_OUTPUT_BYTES);
    if !(MIN_SYNC_EXEC_MAX_OUTPUT_BYTES..=MAX_SYNC_EXEC_MAX_OUTPUT_BYTES).contains(&limit) {
        return Err(BoxliteError::InvalidArgument(format!(
            "max_output_bytes must be in {MIN_SYNC_EXEC_MAX_OUTPUT_BYTES}..={MAX_SYNC_EXEC_MAX_OUTPUT_BYTES}"
        )));
    }
    Ok((Duration::from_secs_f64(seconds), limit))
}

/// Command builder for executing programs in a box.
///
/// Provides a builder API similar to `std::process::Command`.
///
/// # Examples
///
/// ```rust,no_run
/// # use boxlite::BoxCommand;
/// # use std::time::Duration;
/// let cmd = BoxCommand::new("python3")
///     .args(["-c", "print('hello')"])
///     .env("PYTHONPATH", "/app")
///     .timeout(Duration::from_secs(30))
///     .working_dir("/workspace");
/// ```
#[derive(Clone, Debug)]
pub struct BoxCommand {
    pub(crate) command: String,
    pub(crate) args: Vec<String>,
    pub(crate) env: Option<Vec<(String, String)>>,
    pub(crate) timeout: Option<Duration>,
    pub(crate) working_dir: Option<String>,
    pub(crate) tty: bool,
    pub(crate) user: Option<String>,
}

impl BoxCommand {
    pub(crate) fn sync_exec_limits(
        &self,
        max_output_bytes: Option<usize>,
    ) -> BoxliteResult<(Duration, usize)> {
        validate_sync_exec(
            &self.command,
            self.tty,
            self.timeout.map(|d| d.as_secs_f64()),
            max_output_bytes,
        )
    }

    /// Create a new command.
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            args: vec![],
            env: None,
            timeout: None,
            working_dir: None,
            tty: false,
            user: None,
        }
    }

    /// Add a single argument.
    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    /// Add multiple arguments.
    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    /// Set an environment variable.
    pub fn env(mut self, key: impl Into<String>, val: impl Into<String>) -> Self {
        self.env
            .get_or_insert_with(Vec::new)
            .push((key.into(), val.into()));
        self
    }

    /// Set execution timeout.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Set execution timeout from API-facing seconds.
    pub fn timeout_seconds(self, seconds: f64) -> BoxliteResult<Self> {
        let timeout = Duration::try_from_secs_f64(seconds).map_err(|_| {
            BoxliteError::InvalidArgument(
                "timeout_seconds must be a non-negative finite number".to_string(),
            )
        })?;
        Ok(self.timeout(timeout))
    }

    /// Set working directory.
    pub fn working_dir(mut self, dir: impl Into<String>) -> Self {
        self.working_dir = Some(dir.into());
        self
    }

    /// Enable TTY (pseudo-terminal) for interactive sessions.
    ///
    /// Terminal size is auto-detected from the current terminal.
    pub fn tty(mut self, enable: bool) -> Self {
        self.tty = enable;
        self
    }

    /// Set the user to run the command as.
    ///
    /// Format: `<name|uid>[:<group|gid>]` (same as `docker exec --user`).
    /// If not set, uses the container's default user from image config.
    pub fn user(mut self, spec: impl Into<String>) -> Self {
        let s = spec.into();
        self.user = if s.trim().is_empty() { None } else { Some(s) };
        self
    }

    /// Run to completion and return the collected output instead of a live
    /// [`Execution`].
    ///
    /// Stdin receives EOF and TTY mode is rejected. The timeout defaults to 30
    /// seconds and must be between 0.1 and 300 seconds, inclusive.
    ///
    /// ```rust,no_run
    /// # async fn example(litebox: &boxlite::LiteBox) -> Result<(), Box<dyn std::error::Error>> {
    /// use boxlite::BoxCommand;
    ///
    /// let result = BoxCommand::new("ls").arg("-la").sync().run(litebox).await?;
    /// println!("{} {}", result.exit_code, result.stdout);
    /// # Ok(())
    /// # }
    /// ```
    pub fn sync(self) -> SyncCommand {
        SyncCommand {
            command: self,
            max_output_bytes: None,
        }
    }
}

/// A [`BoxCommand`] that runs to completion. Created by [`BoxCommand::sync`].
#[derive(Clone, Debug)]
pub struct SyncCommand {
    command: BoxCommand,
    max_output_bytes: Option<usize>,
}

impl SyncCommand {
    /// Set the capture limit for each output stream (default: 1 MiB).
    /// The limit must be between 1 KiB and 10 MiB, inclusive.
    pub fn max_output_bytes(mut self, limit: usize) -> Self {
        self.max_output_bytes = Some(limit);
        self
    }

    /// Run the command in `litebox`, starting the box if needed, and wait for
    /// it to finish.
    pub async fn run(self, litebox: &LiteBox) -> BoxliteResult<SyncExecResult> {
        let keys = usage_options::exec(&self.command, true, self.max_output_bytes.is_some());
        let result = litebox
            .box_backend
            .run_sync(self.command, self.max_output_bytes)
            .await?;
        litebox.usage.count(&keys);
        Ok(result)
    }
}

/// Handle to a running command execution.
///
/// Similar to `std::process::Child` but for remote execution in a guest.
/// Provides access to stdin, stdout, stderr streams and control operations.
///
/// # Examples
///
/// ```rust,no_run
/// # async fn example(litebox: &boxlite::LiteBox) -> Result<(), Box<dyn std::error::Error>> {
/// use boxlite::BoxCommand;
/// use futures::StreamExt;
///
/// let mut execution = litebox.exec(BoxCommand::new("ls").arg("-la")).await?;
///
/// // Read stdout
/// let mut stdout = execution.stdout.take().unwrap();
/// while let Some(line) = stdout.next().await {
///     println!("{}", line);
/// }
///
/// // Wait for completion
/// let status = execution.wait().await?;
/// println!("Exit code: {}", status.exit_code);
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct Execution {
    pub(super) usage: crate::telemetry::usage::Usage,
    id: ExecutionId,
    inner: std::sync::Arc<tokio::sync::Mutex<ExecutionInner>>,
    /// Result-channel state held on a separate lock so a parked `wait()`
    /// can never block `kill()`/`signal()`/`resize_tty()`.
    wait_state: std::sync::Arc<WaitState>,
    output_drops: Option<OutputDrops>,
}

pub(crate) struct ExecutionInner {
    interface: Box<dyn ExecBackend>,

    /// Standard input stream (write-only).
    stdin: Option<ExecStdin>,

    /// Standard output stream (read-only).
    stdout: Option<ExecStdout>,

    /// Standard error stream (read-only).
    stderr: Option<ExecStderr>,
}

/// Independent lock domain for `Execution::wait`. Held only by waiters; never
/// contended with `interface`-using ops (`kill`, `signal`, `resize_tty`).
///
/// `OnceCell::get_or_init` ensures the result channel is read at most
/// once; concurrent waiters past the first one observe the cached value
/// without ever locking `rx`.
struct WaitState {
    cached: tokio::sync::OnceCell<BoxliteResult<ExecResult>>,
    rx: tokio::sync::Mutex<WaitReceiver>,
}

pub(crate) enum WaitReceiver {
    Process(mpsc::UnboundedReceiver<ExecResult>),
    #[cfg(feature = "rest")]
    Remote(mpsc::UnboundedReceiver<BoxliteResult<ExecResult>>),
}

impl From<mpsc::UnboundedReceiver<ExecResult>> for WaitReceiver {
    fn from(rx: mpsc::UnboundedReceiver<ExecResult>) -> Self {
        Self::Process(rx)
    }
}

#[cfg(feature = "rest")]
impl From<mpsc::UnboundedReceiver<BoxliteResult<ExecResult>>> for WaitReceiver {
    fn from(rx: mpsc::UnboundedReceiver<BoxliteResult<ExecResult>>) -> Self {
        Self::Remote(rx)
    }
}

/// Immutable metadata for a currently live guest session.
///
/// Discovery is not history: completed sessions disappear even when their
/// wait status or output remains in the guest's bounded retention cache.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct ExecutionInfo {
    pub execution_id: String,
    pub argv: Vec<String>,
    /// Spawn time as Unix epoch milliseconds.
    pub started_at: u64,
    pub tty: bool,
    pub is_main_session: bool,
}

/// Unique identifier for an execution.
pub type ExecutionId = String;

impl Execution {
    /// Create a new Execution (internal use).
    pub(crate) fn new(
        execution_id: ExecutionId,
        interface: Box<dyn ExecBackend>,
        result_rx: impl Into<WaitReceiver>,
        stdin: Option<ExecStdin>,
        stdout: Option<ExecStdout>,
        stderr: Option<ExecStderr>,
    ) -> Self {
        let inner = ExecutionInner {
            interface,
            stdin,
            stdout,
            stderr,
        };
        let wait_state = WaitState {
            cached: tokio::sync::OnceCell::new(),
            rx: tokio::sync::Mutex::new(result_rx.into()),
        };

        Self {
            id: execution_id,
            usage: Default::default(),
            inner: std::sync::Arc::new(tokio::sync::Mutex::new(inner)),
            wait_state: std::sync::Arc::new(wait_state),
            output_drops: None,
        }
    }

    pub(crate) fn with_output_drops(mut self, drops: OutputDrops) -> Self {
        self.output_drops = Some(drops);
        self
    }

    /// Get the execution ID.
    pub fn id(&self) -> &ExecutionId {
        &self.id
    }

    /// Take the stdin stream (can only be called once).
    pub fn stdin(&mut self) -> Option<ExecStdin> {
        futures::executor::block_on(async {
            let mut inner = self.inner.lock().await;
            inner.stdin.take()
        })
    }

    /// Take the stdout stream (can only be called once).
    pub fn stdout(&mut self) -> Option<ExecStdout> {
        futures::executor::block_on(async {
            let mut inner = self.inner.lock().await;
            inner.stdout.take()
        })
    }

    /// Take the stderr stream (can only be called once).
    pub fn stderr(&mut self) -> Option<ExecStderr> {
        futures::executor::block_on(async {
            let mut inner = self.inner.lock().await;
            inner.stderr.take()
        })
    }

    /// Wait for the execution to complete.
    ///
    /// Returns the exit status once the execution finishes. If the result is
    /// already cached, returns immediately. Otherwise, awaits the next value
    /// from the result channel.
    ///
    /// The lock domain is `wait_state`, independent of `inner`, so a parked
    /// wait does not block `kill`/`signal`/`resize_tty`.
    pub async fn wait(&self) -> BoxliteResult<ExecResult> {
        self.wait_state
            .cached
            .get_or_init(|| async {
                let received = match &mut *self.wait_state.rx.lock().await {
                    WaitReceiver::Process(rx) => rx.recv().await.map(Ok),
                    #[cfg(feature = "rest")]
                    WaitReceiver::Remote(rx) => rx.recv().await,
                };
                if matches!(&received, Some(Ok(_))) {
                    self.usage.count(&["execution.wait"]);
                }
                received.unwrap_or_else(|| Err(BoxliteError::Internal(
                    "execution status is no longer observable (the session ended or the connection was lost)".into(),
                )))
            })
            .await
            .clone()
    }

    /// Terminate the execution and release server-side resources. For the
    /// REST backend this is `DELETE /executions/{id}` (atomic kill + evict).
    /// For the local backend this falls back to `signal(SIGKILL)`.
    ///
    /// Takes `&self` because state mutation happens through the internal
    /// `inner` mutex — there is no Rust-level invariant requiring exclusive
    /// access to the handle. Callers can share `Execution` via `Arc<Execution>`
    /// and call `kill()` without a wrapping outer mutex.
    pub async fn kill(&self) -> BoxliteResult<()> {
        let mut inner = self.inner.lock().await;
        inner.interface.kill(&self.id).await?;
        drop(inner);
        self.usage.count(&["execution.kill"]);
        Ok(())
    }

    /// Send a Unix signal to the execution. The execution continues running
    /// (or not) based on whether the process honors the signal.
    pub async fn signal(&self, signal: i32) -> BoxliteResult<()> {
        let mut inner = self.inner.lock().await;
        inner.interface.signal(&self.id, signal).await?;
        drop(inner);
        self.usage.count(&["execution.signal"]);
        Ok(())
    }

    /// Resize PTY terminal window.
    ///
    /// Only works for executions started with TTY enabled.
    pub async fn resize_tty(&self, rows: u32, cols: u32) -> BoxliteResult<()> {
        let mut inner = self.inner.lock().await;
        inner
            .interface
            .resize_tty(&self.id, rows, cols, 0, 0)
            .await?;
        drop(inner);
        self.usage.count(&["execution.resize_tty"]);
        Ok(())
    }

    /// Build a stub `Execution` for cross-crate tests.
    ///
    /// The stub backend no-ops every control operation. Callers drive
    /// the execution through the returned channel handles:
    ///  - send to `stdout_tx` / `stderr_tx` to produce output
    ///  - send to `result_tx` to signal process completion
    ///  - receive from `stdin_rx` to observe stdin writes
    #[cfg(feature = "test-support")]
    #[allow(clippy::type_complexity)]
    pub fn stub(
        id: &str,
    ) -> (
        Self,
        mpsc::UnboundedSender<String>,
        mpsc::UnboundedSender<String>,
        mpsc::UnboundedReceiver<Vec<u8>>,
        mpsc::UnboundedSender<ExecResult>,
    ) {
        Self::stub_with_kill_hook(id, || {})
    }

    /// Build a stub that invokes a hook when killed.
    #[cfg(feature = "test-support")]
    #[allow(clippy::type_complexity)]
    pub fn stub_with_kill_hook(
        id: &str,
        on_kill: impl FnMut() + Send + Sync + 'static,
    ) -> (
        Self,
        mpsc::UnboundedSender<String>,
        mpsc::UnboundedSender<String>,
        mpsc::UnboundedReceiver<Vec<u8>>,
        mpsc::UnboundedSender<ExecResult>,
    ) {
        use async_trait::async_trait;

        struct StubBackend<F>(F);
        #[async_trait]
        impl<F: FnMut() + Send + Sync> ExecBackend for StubBackend<F> {
            async fn kill(&mut self, _: &str) -> BoxliteResult<()> {
                (self.0)();
                Ok(())
            }
            async fn signal(&mut self, _: &str, _: i32) -> BoxliteResult<()> {
                Ok(())
            }
            async fn resize_tty(
                &mut self,
                _: &str,
                _: u32,
                _: u32,
                _: u32,
                _: u32,
            ) -> BoxliteResult<()> {
                Ok(())
            }
        }

        let (stdout_tx, stdout_rx) = mpsc::unbounded_channel::<String>();
        let (stderr_tx, stderr_rx) = mpsc::unbounded_channel::<String>();
        let (stdin_tx, stdin_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (result_tx, result_rx) = mpsc::unbounded_channel::<ExecResult>();

        let exec = Self::new(
            id.to_string(),
            Box::new(StubBackend(on_kill)),
            result_rx,
            Some(ExecStdin::new(stdin_tx)),
            Some(ExecStdout::new(stdout_rx)),
            Some(ExecStderr::new(stderr_rx)),
        );
        (exec, stdout_tx, stderr_tx, stdin_rx, result_tx)
    }
}

/// Exit status and bounded output of a non-interactive execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncExecResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub error_message: Option<String>,
}

/// Close stdin and collect both output streams while waiting for exit.
/// The limit applies independently to the bytes exposed by each `Execution`
/// output stream. The captured prefix is decoded lossily if it cuts a code point.
pub async fn collect_sync_execution(
    execution: &mut Execution,
    max_output_bytes: usize,
) -> BoxliteResult<SyncExecResult> {
    drop(execution.stdin());
    let stdout = execution.stdout();
    let stderr = execution.stderr();
    let output = async {
        Ok(tokio::join!(
            capture_output(stdout, max_output_bytes),
            capture_output(stderr, max_output_bytes),
        ))
    };
    let (exit, ((stdout, stdout_truncated), (stderr, stderr_truncated))) =
        tokio::try_join!(execution.wait(), output)?;
    // Read the drop markers after EOF so late gap reports are included.
    let (stdout_dropped, stderr_dropped) =
        execution
            .output_drops
            .as_ref()
            .map_or((false, false), |drops| {
                (
                    drops.stdout.load(Ordering::Relaxed),
                    drops.stderr.load(Ordering::Relaxed),
                )
            });
    Ok(SyncExecResult {
        exit_code: exit.exit_code,
        stdout,
        stderr,
        stdout_truncated: stdout_truncated || stdout_dropped,
        stderr_truncated: stderr_truncated || stderr_dropped,
        error_message: exit.error_message,
    })
}

async fn capture_output(
    stream: Option<impl Stream<Item = String> + Unpin>,
    limit: usize,
) -> (String, bool) {
    let mut bytes = Vec::new();
    let mut truncated = false;
    if let Some(mut stream) = stream {
        while let Some(chunk) = stream.next().await {
            let keep = chunk.len().min(limit - bytes.len());
            bytes.extend_from_slice(&chunk.as_bytes()[..keep]);
            truncated |= keep < chunk.len();
        }
    }
    (String::from_utf8_lossy(&bytes).into_owned(), truncated)
}

/// Exit status of a process.
#[derive(Clone, Debug)]
pub struct ExecResult {
    /// Exit code (0 = success). If terminated by signal, code is negative signal number.
    pub exit_code: i32,
    /// Diagnostic message when process died unexpectedly
    /// (e.g., container init death causing PID namespace teardown).
    /// None if the process exited normally.
    pub error_message: Option<String>,
}

impl ExecResult {
    /// Returns true if the exit code was 0.
    pub fn success(&self) -> bool {
        self.exit_code == 0
    }

    pub fn code(&self) -> i32 {
        self.exit_code
    }
}

/// Standard input stream (write-only).
pub struct ExecStdin {
    sender: Option<mpsc::UnboundedSender<Vec<u8>>>,
}

impl ExecStdin {
    pub(crate) fn new(sender: mpsc::UnboundedSender<Vec<u8>>) -> Self {
        Self {
            sender: Some(sender),
        }
    }

    /// Write data to stdin.
    pub async fn write(&mut self, data: &[u8]) -> BoxliteResult<()> {
        match &self.sender {
            Some(sender) => sender.send(data.to_vec()).map_err(|_| {
                boxlite_shared::BoxliteError::Internal("stdin channel closed".to_string())
            }),
            None => Err(boxlite_shared::BoxliteError::Internal(
                "stdin already closed".to_string(),
            )),
        }
    }

    /// Write all data to stdin.
    pub async fn write_all(&mut self, data: &[u8]) -> BoxliteResult<()> {
        self.write(data).await
    }

    /// Close stdin stream, signaling EOF to the process.
    pub fn close(&mut self) {
        self.sender = None;
    }

    /// Check if stdin is closed.
    pub fn is_closed(&self) -> bool {
        self.sender.is_none()
    }
}

/// Standard output stream (read-only).
pub struct ExecStdout {
    receiver: mpsc::UnboundedReceiver<String>,
}

impl ExecStdout {
    pub(crate) fn new(receiver: mpsc::UnboundedReceiver<String>) -> Self {
        Self { receiver }
    }
}

impl Stream for ExecStdout {
    type Item = String;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.receiver.poll_recv(cx)
    }
}

/// Standard error stream (read-only).
pub struct ExecStderr {
    receiver: mpsc::UnboundedReceiver<String>,
}

impl ExecStderr {
    pub(crate) fn new(receiver: mpsc::UnboundedReceiver<String>) -> Self {
        Self { receiver }
    }
}

impl Stream for ExecStderr {
    type Item = String;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.receiver.poll_recv(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_box_command_user_builder() {
        let cmd = BoxCommand::new("whoami").user("abc:staff");
        assert_eq!(cmd.user, Some("abc:staff".to_string()));
    }

    #[test]
    fn test_box_command_default_no_user() {
        let cmd = BoxCommand::new("ls");
        assert_eq!(cmd.user, None);
    }

    #[test]
    fn test_box_command_user_numeric() {
        let cmd = BoxCommand::new("id").user("1000:1000");
        assert_eq!(cmd.user, Some("1000:1000".to_string()));
    }

    #[test]
    fn test_box_command_user_empty_string_becomes_none() {
        let cmd = BoxCommand::new("id").user("");
        assert_eq!(cmd.user, None);
    }

    #[test]
    fn test_box_command_user_whitespace_only_becomes_none() {
        let cmd = BoxCommand::new("id").user("  ");
        assert_eq!(cmd.user, None);
    }

    #[test]
    fn timeout_seconds_rejects_negative_and_non_finite_values() {
        for seconds in [-1.0, f64::NAN, f64::INFINITY] {
            let err = BoxCommand::new("true")
                .timeout_seconds(seconds)
                .expect_err("invalid timeout should fail");

            assert!(
                matches!(err, BoxliteError::InvalidArgument(ref msg) if msg.contains("timeout_seconds")),
                "unexpected error for {seconds:?}: {err}"
            );
        }
    }

    #[test]
    fn timeout_seconds_accepts_positive_finite_values() {
        let cmd = BoxCommand::new("true")
            .timeout_seconds(1.5)
            .expect("positive finite timeout should be accepted");

        assert_eq!(cmd.timeout, Some(Duration::from_millis(1500)));
    }

    // ─── wait must not block kill ─────────────────────────────────────
    //
    // `kill`/`signal`/`resize_tty` need the inner mutex. If `wait`
    // held the inner mutex across `result_rx.recv().await`, a parked
    // wait would block them indefinitely. wait operates on its own
    // `wait_state` lock domain so the inner mutex stays available.

    use crate::runtime::backend::ExecBackend;
    use async_trait::async_trait;
    use std::sync::Arc as StdArc;
    use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
    use tokio::sync::mpsc as tokio_mpsc;

    struct StubExecBackend {
        kill_observed: StdArc<AtomicBool>,
    }

    #[async_trait]
    impl ExecBackend for StubExecBackend {
        async fn signal(&mut self, _execution_id: &str, _signal: i32) -> BoxliteResult<()> {
            self.kill_observed.store(true, AtomicOrdering::SeqCst);
            Ok(())
        }
        async fn resize_tty(
            &mut self,
            _execution_id: &str,
            _rows: u32,
            _cols: u32,
            _x_pixels: u32,
            _y_pixels: u32,
        ) -> BoxliteResult<()> {
            Ok(())
        }
    }

    #[test]
    fn sync_exec_validates_parameters() {
        assert_eq!(
            validate_sync_exec("true", false, None, None).unwrap(),
            (Duration::from_secs(30), 1024 * 1024)
        );
        for (command, tty, timeout, limit) in [
            ("", false, None, None),
            ("true", true, None, None),
            ("true", false, Some(0.099), None),
            ("true", false, Some(300.001), None),
            ("true", false, Some(f64::NAN), None),
            ("true", false, Some(f64::INFINITY), None),
            ("true", false, None, Some(1023)),
            ("true", false, None, Some(10 * 1024 * 1024 + 1)),
        ] {
            assert!(matches!(
                validate_sync_exec(command, tty, timeout, limit),
                Err(BoxliteError::InvalidArgument(_))
            ));
        }
        for (seconds, limit) in [(0.1, 1024), (300.0, 10 * 1024 * 1024)] {
            assert!(validate_sync_exec("true", false, Some(seconds), Some(limit)).is_ok());
        }
    }

    #[tokio::test]
    async fn sync_exec_collects_until_eof_even_after_truncation() {
        for (limit, expected, truncated, code) in [(32, "abé-tail", false, 0), (3, "ab�", true, 7)]
        {
            let (stdout_tx, stdout_rx) = mpsc::unbounded_channel();
            let (stderr_tx, stderr_rx) = mpsc::unbounded_channel();
            let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel();
            let (result_tx, result_rx) = mpsc::unbounded_channel();
            let mut execution = Execution::new(
                "sync".into(),
                Box::new(StubExecBackend {
                    kill_observed: StdArc::default(),
                }),
                result_rx,
                Some(ExecStdin::new(stdin_tx)),
                Some(ExecStdout::new(stdout_rx)),
                Some(ExecStderr::new(stderr_rx)),
            );
            let error_message = (code != 0).then(|| "exit diagnostic".to_string());
            let producer = async {
                assert!(stdin_rx.recv().await.is_none());
                result_tx
                    .send(ExecResult {
                        exit_code: code,
                        error_message: error_message.clone(),
                    })
                    .unwrap();
                stdout_tx.send("abé".into()).unwrap();
                tokio::task::yield_now().await;
                stdout_tx.send("-tail".into()).unwrap();
                stderr_tx.send("err".into()).unwrap();
                drop((stdout_tx, stderr_tx));
            };
            let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
                tokio::join!(collect_sync_execution(&mut execution, limit), producer)
            })
            .await
            .unwrap();
            assert_eq!(
                result.unwrap(),
                SyncExecResult {
                    exit_code: code,
                    stdout: expected.into(),
                    stderr: "err".into(),
                    stdout_truncated: truncated,
                    stderr_truncated: false,
                    error_message,
                }
            );
        }
    }

    #[tokio::test]
    async fn sync_exec_reports_guest_drops_below_the_capture_limit() {
        for (stdout_dropped, stderr_dropped) in [(true, false), (false, true)] {
            let (stdout_tx, stdout_rx) = mpsc::unbounded_channel();
            let (stderr_tx, stderr_rx) = mpsc::unbounded_channel();
            let (result_tx, result_rx) = mpsc::unbounded_channel();
            let mut execution = Execution::new(
                "sync".into(),
                Box::new(StubExecBackend {
                    kill_observed: StdArc::default(),
                }),
                result_rx,
                None,
                Some(ExecStdout::new(stdout_rx)),
                Some(ExecStderr::new(stderr_rx)),
            )
            .with_output_drops(OutputDrops {
                stdout: StdArc::new(AtomicBool::new(stdout_dropped)),
                stderr: StdArc::new(AtomicBool::new(stderr_dropped)),
            });
            stdout_tx.send("out".into()).unwrap();
            stderr_tx.send("err".into()).unwrap();
            result_tx
                .send(ExecResult {
                    exit_code: 0,
                    error_message: None,
                })
                .unwrap();
            drop((stdout_tx, stderr_tx, result_tx));

            let result = collect_sync_execution(&mut execution, 1024).await.unwrap();
            assert_eq!(result.stdout, "out");
            assert_eq!(result.stderr, "err");
            assert_eq!(result.stdout_truncated, stdout_dropped);
            assert_eq!(result.stderr_truncated, stderr_dropped);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn wait_does_not_block_kill() {
        let (_result_tx, result_rx) = tokio_mpsc::unbounded_channel::<ExecResult>();
        let kill_observed = StdArc::new(AtomicBool::new(false));
        let backend = Box::new(StubExecBackend {
            kill_observed: kill_observed.clone(),
        });

        let exec = Execution::new(
            "test-exec".to_string(),
            backend,
            result_rx,
            None,
            None,
            None,
        );

        // Park a `wait` future. With the bug present, `wait` would hold
        // `inner.lock()` across `recv().await` and `kill` below would
        // never get the lock.
        let wait_clone = exec.clone();
        tokio::spawn(async move {
            let _ = wait_clone.wait().await;
        });

        // Give the wait task a tick to grab whatever locks it needs.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        // Kill must resolve within bounded time even though wait is
        // parked. With the bug present, this awaits forever.
        let result = tokio::time::timeout(std::time::Duration::from_millis(500), exec.signal(9))
            .await
            .expect(
                "kill/signal blocked by parked wait — Execution lock split \
             regressed; see src/boxlite/src/litebox/exec.rs::wait",
            );
        assert!(result.is_ok());
        assert!(kill_observed.load(AtomicOrdering::SeqCst));
    }
}
