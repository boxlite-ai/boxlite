//! Execution service interface.
//!
//! High-level API for execution operations. New executions prefer ExecStream;
//! legacy guests and existing sessions use separate Attach and Wait calls.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::litebox::{BoxCommand, ExecResult};
use boxlite_shared::{
    AttachRequest, BoxliteError, BoxliteResult, ExecOutput, ExecRequest, ExecResponse, ExecStdin,
    ExecStreamResponse, ExecutionClient, KillRequest, WaitRequest, WaitResponse, exec_output,
    exec_stream_response::Event as ExecStreamEvent,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tonic::transport::Channel;
use tonic::{Code, Streaming};

/// Execution service interface.
#[derive(Clone)]
pub struct ExecutionInterface {
    client: ExecutionClient<Channel>,
}

/// Components for building an Execution.
pub struct ExecComponents {
    pub execution_id: String,
    /// `None` for a read-only attach, which has no stdin writer.
    pub stdin_tx: Option<mpsc::UnboundedSender<Vec<u8>>>,
    pub stdout_rx: mpsc::UnboundedReceiver<String>,
    pub stderr_rx: mpsc::UnboundedReceiver<String>,
    pub result_rx: mpsc::UnboundedReceiver<ExecResult>,
    pub(crate) output_drops: OutputDrops,
}

// A new guest execution owns one completion, even if its stream falls back to
// Wait. Attach and reconnect only observe an existing execution.
struct ExitSink {
    tx: mpsc::UnboundedSender<ExecResult>,
    execution: Option<crate::telemetry::Execution>,
}

impl ExitSink {
    fn existing(tx: mpsc::UnboundedSender<ExecResult>) -> Self {
        Self {
            tx,
            execution: None,
        }
    }

    fn exited(&mut self, status: WaitResponse) {
        let result = ExecProtocol::map_wait_response(status);
        if let Some(execution) = self.execution.take() {
            execution.completed(result.exit_code);
        }
        let _ = self.tx.send(result);
    }

    fn cancelled(&self) {
        let _ = self.tx.send(ExecResult {
            exit_code: -1,
            error_message: None,
        });
    }
}

#[derive(Clone)]
pub(crate) struct OutputDrops {
    pub stdout: Arc<AtomicBool>,
    pub stderr: Arc<AtomicBool>,
}

impl ExecutionInterface {
    /// Create from a channel.
    pub fn new(channel: Channel) -> Self {
        Self {
            client: ExecutionClient::new(channel),
        }
    }

    pub async fn list_executions(&mut self) -> BoxliteResult<Vec<crate::ExecutionInfo>> {
        let response = self
            .client
            .list_executions(boxlite_shared::ListExecutionsRequest {})
            .await?
            .into_inner();
        Ok(response
            .executions
            .into_iter()
            .map(|info| crate::ExecutionInfo {
                execution_id: info.execution_id,
                argv: info.argv,
                started_at: info.started_at,
                tty: info.tty,
                is_main_session: info.is_main_session,
            })
            .collect())
    }

    /// Controls and wait do not acquire the session's output reader lease.
    /// Dropping the last handle cancels its wait RPC without signalling the process.
    pub fn control_existing(
        &self,
        execution_id: &str,
        shutdown: CancellationToken,
    ) -> crate::Execution {
        let rx = self.wait_existing(execution_id, shutdown);
        crate::Execution::new(
            execution_id.to_owned(),
            Box::new(self.clone()),
            rx,
            None,
            None,
            None,
        )
    }

    pub(crate) fn wait_existing(
        &self,
        execution_id: &str,
        shutdown: CancellationToken,
    ) -> mpsc::UnboundedReceiver<ExecResult> {
        let (tx, rx) = mpsc::unbounded_channel();
        ExecProtocol::spawn_wait(
            self.client.clone(),
            execution_id.to_owned(),
            ExitSink::existing(tx),
            shutdown,
            None,
        );
        rx
    }

    /// Execute a command and return execution components.
    ///
    /// # Arguments
    /// * `command` - The command to execute
    /// * `shutdown_token` - Cancellation token to abort background tasks on shutdown
    pub async fn exec(
        &mut self,
        command: BoxCommand,
        shutdown_token: CancellationToken,
    ) -> BoxliteResult<ExecComponents> {
        self.exec_observed(command, shutdown_token, || None).await
    }

    pub(crate) async fn exec_observed(
        &mut self,
        command: BoxCommand,
        shutdown_token: CancellationToken,
        accepted: impl FnOnce() -> Option<crate::telemetry::Execution>,
    ) -> BoxliteResult<ExecComponents> {
        // Create channels
        let (stdin_tx, stdin_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (stdout_tx, stdout_rx) = mpsc::unbounded_channel::<String>();
        let (stderr_tx, stderr_rx) = mpsc::unbounded_channel::<String>();
        let (result_tx, result_rx) = mpsc::unbounded_channel();

        // Build request
        let request = ExecProtocol::build_exec_request(&command);

        tracing::debug!(command = %command.command, "exec RPC: sending request");

        let (response, stream) = match self.try_exec_stream(&request, &shutdown_token).await? {
            Some((started, stream)) => (started, Some(stream)),
            None => {
                if shutdown_token.is_cancelled() {
                    return Err(BoxliteError::Stopped(
                        "Exec cancelled during shutdown".into(),
                    ));
                }
                let response = self.client.exec(request).await?;
                (response.into_inner(), None)
            }
        };
        if let Some(err) = response.error {
            return Err(map_exec_error(&err.reason, err.detail));
        }

        let execution_id = response.execution_id;

        tracing::debug!(execution_id = %execution_id, "spawning background streams");

        if stream.is_some() && execution_id.is_empty() {
            return Err(BoxliteError::Internal(
                "ExecStream started without an execution ID".into(),
            ));
        }
        let result_tx = ExitSink {
            tx: result_tx,
            execution: accepted(),
        };
        let output_drops = if let Some(stream) = stream {
            let stdout = OutputTracker::new(stdout_tx);
            let stderr = OutputTracker::new(stderr_tx);
            let output_drops = OutputDrops {
                stdout: Arc::clone(&stdout.dropped),
                stderr: Arc::clone(&stderr.dropped),
            };
            let client = self.client.clone();
            let id = execution_id.clone();
            tokio::spawn(async move {
                let output = ExecProtocol::run_exec_stream(
                    client.clone(),
                    &id,
                    stream,
                    (stdout, stderr),
                    result_tx,
                    &shutdown_token,
                );
                let stdin = ExecProtocol::send_stdin(client, &id, stdin_rx, &shutdown_token);
                // Descendants may still own stdin after the leader exits.
                tokio::join!(biased; output, stdin);
            });
            output_drops
        } else {
            let output_drops = ExecProtocol::spawn_attach(
                self.client.clone(),
                execution_id.clone(),
                stdout_tx,
                stderr_tx,
                shutdown_token.clone(),
                None,
            );

            // Drive optional stdin from the existing wait task.
            ExecProtocol::spawn_wait(
                self.client.clone(),
                execution_id.clone(),
                result_tx,
                shutdown_token,
                Some(stdin_rx),
            );
            output_drops
        };

        Ok(ExecComponents {
            execution_id,
            stdin_tx: Some(stdin_tx),
            stdout_rx,
            stderr_rx,
            result_rx,
            output_drops,
        })
    }

    async fn try_exec_stream(
        &mut self,
        request: &ExecRequest,
        shutdown_token: &CancellationToken,
    ) -> BoxliteResult<Option<(ExecResponse, Streaming<ExecStreamResponse>)>> {
        // Check cancellation before dispatching; an in-flight start RPC must
        // finish its handshake so a live detached Box is not left with an
        // unregistered process.
        if shutdown_token.is_cancelled() {
            return Err(BoxliteError::Stopped(
                "Exec cancelled during shutdown".into(),
            ));
        }
        let mut stream = match self.client.exec_stream(request.clone()).await {
            Ok(response) => response.into_inner(),
            Err(status) if status.code() == Code::Unimplemented => return Ok(None),
            Err(status) => return Err(status.into()),
        };
        // An old peer can report Unimplemented in headers or trailers. Never
        // retry after Started, or after any other error: exec is not idempotent.
        match stream.message().await {
            Ok(Some(ExecStreamResponse {
                event: Some(ExecStreamEvent::Started(started)),
            })) => Ok(Some((started, stream))),
            Err(status) if status.code() == Code::Unimplemented => Ok(None),
            Err(status) => Err(status.into()),
            Ok(_) => Err(BoxliteError::Internal(
                "ExecStream missing its started frame".into(),
            )),
        }
    }

    /// Attach to an already-registered execution session by id, without
    /// spawning anything — wires the same attach/wait streams as
    /// [`Self::exec`] against an existing session (e.g. the container's
    /// init process, registered by the guest under execution_id =
    /// container_id).
    ///
    /// `wire_stdin` false is a read-only attach: no `SendInput` stream is
    /// opened, so the session has no host-side writer at all.
    pub async fn attach_existing(
        &mut self,
        execution_id: &str,
        wire_stdin: bool,
        shutdown_token: CancellationToken,
    ) -> BoxliteResult<ExecComponents> {
        let (stdout_tx, stdout_rx) = mpsc::unbounded_channel::<String>();
        let (stderr_tx, stderr_rx) = mpsc::unbounded_channel::<String>();
        let (result_tx, result_rx) = mpsc::unbounded_channel();

        let execution_id = execution_id.to_string();
        tracing::debug!(execution_id = %execution_id, wire_stdin, "attaching to existing session");
        // Claim the reader before exposing a handle or opening stdin. Otherwise
        // an active-reader rejection would be hidden in background stderr.
        let response = tokio::select! {
            biased;
            _ = shutdown_token.cancelled() => {
                return Err(BoxliteError::Stopped("Attach cancelled during shutdown".into()));
            }
            response = self.client.attach(AttachRequest {
                execution_id: execution_id.clone(),
            }) => response,
        };
        let stream = response
            .map_err(|status| match status.code() {
                tonic::Code::AlreadyExists => BoxliteError::AlreadyExists(status.message().into()),
                tonic::Code::NotFound => BoxliteError::SessionReaped(status.message().into()),
                _ => status.into(),
            })?
            .into_inner();

        let (stdin_tx, stdin_rx) = if wire_stdin {
            let (tx, rx) = mpsc::unbounded_channel();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };

        let output_drops = ExecProtocol::spawn_attach(
            self.client.clone(),
            execution_id.clone(),
            stdout_tx,
            stderr_tx,
            shutdown_token.clone(),
            Some(stream),
        );
        ExecProtocol::spawn_wait(
            self.client.clone(),
            execution_id.clone(),
            ExitSink::existing(result_tx),
            shutdown_token,
            stdin_rx,
        );

        Ok(ExecComponents {
            execution_id,
            stdin_tx,
            stdout_rx,
            stderr_rx,
            result_rx,
            output_drops,
        })
    }

    /// Wait for execution to complete.
    #[allow(dead_code)] // API method for future use
    pub async fn wait(&mut self, execution_id: &str) -> BoxliteResult<ExecResult> {
        let request = WaitRequest {
            execution_id: execution_id.to_string(),
        };

        let response = self.client.wait(request).await?.into_inner();
        Ok(ExecProtocol::map_wait_response(response))
    }

    /// Send a signal to an execution. Despite the underlying gRPC method
    /// being named `kill`, this is a generic signal-sending operation —
    /// pass `9` for SIGKILL, `15` for SIGTERM, `2` for SIGINT, etc.
    pub async fn signal(&mut self, execution_id: &str, signal: i32) -> BoxliteResult<()> {
        let request = KillRequest {
            execution_id: execution_id.to_string(),
            signal,
            // Host signals address the execution's leader; process-group
            // teardown is an in-guest policy (see the SSH bridge).
            process_group: false,
        };

        let response = self.client.kill(request).await?.into_inner();

        if response.success {
            Ok(())
        } else {
            Err(BoxliteError::Internal(
                response
                    .error
                    .unwrap_or_else(|| "Signal failed".to_string()),
            ))
        }
    }

    /// Resize PTY terminal window.
    pub async fn resize_tty(
        &mut self,
        execution_id: &str,
        rows: u32,
        cols: u32,
        x_pixels: u32,
        y_pixels: u32,
    ) -> BoxliteResult<()> {
        use boxlite_shared::ResizeTtyRequest;

        let request = ResizeTtyRequest {
            execution_id: execution_id.to_string(),
            rows,
            cols,
            x_pixels,
            y_pixels,
        };

        let response = self.client.resize_tty(request).await?.into_inner();

        if response.success {
            Ok(())
        } else {
            Err(BoxliteError::Internal(
                response
                    .error
                    .unwrap_or_else(|| "Resize TTY failed".to_string()),
            ))
        }
    }
}

// ============================================================================
// ExecBackend trait implementation
// ============================================================================

#[async_trait::async_trait]
impl crate::runtime::backend::ExecBackend for ExecutionInterface {
    async fn signal(&mut self, execution_id: &str, signal: i32) -> BoxliteResult<()> {
        self.signal(execution_id, signal).await
    }

    // kill() uses the trait default (signal(id, SIGKILL)) — local backend
    // has no separate "evict" step beyond the kernel-level signal.

    async fn resize_tty(
        &mut self,
        execution_id: &str,
        rows: u32,
        cols: u32,
        x_pixels: u32,
        y_pixels: u32,
    ) -> BoxliteResult<()> {
        self.resize_tty(execution_id, rows, cols, x_pixels, y_pixels)
            .await
    }
}

// ============================================================================
// Helper: Protocol wiring
// ============================================================================

struct ExecProtocol;

impl ExecProtocol {
    fn build_exec_request(command: &BoxCommand) -> ExecRequest {
        use boxlite_shared::TtyConfig;

        ExecRequest {
            execution_id: None,
            program: command.command.clone(),
            args: command.args.clone(),
            env: command
                .env
                .clone()
                .unwrap_or_default()
                .into_iter()
                .collect(),
            workdir: command.working_dir.clone().unwrap_or_default(),
            timeout_ms: command.timeout.map(|d| d.as_millis() as u64).unwrap_or(0),
            tty: if command.tty {
                let (rows, cols) = crate::util::get_terminal_size();
                Some(TtyConfig {
                    rows,
                    cols,
                    x_pixels: 0,
                    y_pixels: 0,
                    // The host CLI sends no RFC 4254 modes; SSH sessions do.
                    modes: Vec::new(),
                })
            } else {
                None
            },
            user: command.user.clone(),
        }
    }

    fn map_wait_response(resp: WaitResponse) -> ExecResult {
        let code = if resp.signal != 0 {
            -resp.signal
        } else {
            resp.exit_code
        };
        let error_message = if resp.error_message.is_empty() {
            None
        } else {
            Some(resp.error_message)
        };
        ExecResult {
            exit_code: code,
            error_message,
        }
    }

    async fn run_exec_stream(
        client: ExecutionClient<Channel>,
        execution_id: &str,
        mut stream: Streaming<ExecStreamResponse>,
        output: (OutputTracker, OutputTracker),
        mut result_tx: ExitSink,
        shutdown_token: &CancellationToken,
    ) {
        let mut output = Some(output);
        let mut exit_seen = false;
        let (diagnostic, recover_exit) = loop {
            let message = tokio::select! {
                biased;
                _ = shutdown_token.cancelled() => {
                    if !exit_seen {
                        result_tx.cancelled();
                    }
                    break (None, false);
                }
                _ = result_tx.tx.closed(), if output.is_none() => break (None, false),
                _ = async {
                    if let Some((stdout, stderr)) = &output {
                        stdout.stream.tx.closed().await;
                        stderr.stream.tx.closed().await;
                    }
                }, if output.is_some() => {
                    // Release the single guest reader lease, just as Attach
                    // does when both output consumers leave. If Wait is
                    // still wanted, keep it alive independently of output.
                    drop(stream);
                    if !exit_seen {
                        Self::wait_for_exit(client, execution_id, result_tx, shutdown_token).await;
                    }
                    return;
                }
                message = stream.message() => message,
            };
            match message {
                Ok(Some(frame)) => match frame.event {
                    Some(ExecStreamEvent::Output(chunk)) => {
                        if let Some((stdout, stderr)) = &mut output {
                            Self::route_output(chunk, stdout, stderr);
                        }
                    }
                    Some(ExecStreamEvent::OutputFinished(end)) => {
                        Self::finish_exec_output(output.take(), Some(end.diagnostic));
                    }
                    Some(ExecStreamEvent::ProcessExited(status)) => {
                        if !exit_seen {
                            result_tx.exited(status);
                            exit_seen = true;
                        }
                    }
                    Some(ExecStreamEvent::Exit(status)) => {
                        if !exit_seen {
                            result_tx.exited(status);
                        }
                        break (None, false);
                    }
                    Some(ExecStreamEvent::Started(_)) => {
                        break (
                            Some("ExecStream received an unexpected frame".into()),
                            false,
                        );
                    }
                    None => {
                        tracing::debug!(%execution_id, "ignoring unknown ExecStream event");
                    }
                },
                Ok(None) => {
                    if shutdown_token.is_cancelled() {
                        if !exit_seen {
                            result_tx.cancelled();
                        }
                        break (None, false);
                    }
                    break (
                        Some("ExecStream ended without a final exit frame".into()),
                        true,
                    );
                }
                Err(error) => {
                    if shutdown_token.is_cancelled() {
                        if !exit_seen {
                            result_tx.cancelled();
                        }
                        break (None, false);
                    }
                    // Unimplemented after Started is a protocol error, not a reset.
                    break (
                        Some(format!("ExecStream failed: {error}")),
                        error.code() != Code::Unimplemented,
                    );
                }
            }
        };
        if let Some(diagnostic) = &diagnostic {
            tracing::warn!(%execution_id, %diagnostic);
        }
        Self::finish_exec_output(output, diagnostic);
        if recover_exit && !exit_seen {
            // The execution outlives its output stream. Wait by ID without replaying Exec.
            drop(stream);
            Self::wait_for_exit(client, execution_id, result_tx, shutdown_token).await;
        }
    }

    fn finish_exec_output(
        output: Option<(OutputTracker, OutputTracker)>,
        diagnostic: Option<String>,
    ) {
        if let Some((mut stdout, mut stderr)) = output {
            stdout.flush();
            stderr.flush();
            if let Some(diagnostic) = diagnostic.filter(|text| !text.is_empty()) {
                let _ = stderr.stream.tx.send(diagnostic);
            }
        }
    }

    fn spawn_attach(
        mut client: ExecutionClient<Channel>,
        execution_id: String,
        stdout_tx: mpsc::UnboundedSender<String>,
        stderr_tx: mpsc::UnboundedSender<String>,
        shutdown_token: CancellationToken,
        connected: Option<tonic::Streaming<ExecOutput>>,
    ) -> OutputDrops {
        let stdout_closed = stdout_tx.clone();
        let stderr_closed = stderr_tx.clone();
        let mut stdout = OutputTracker::new(stdout_tx);
        let mut stderr = OutputTracker::new(stderr_tx);
        let output_drops = OutputDrops {
            stdout: Arc::clone(&stdout.dropped),
            stderr: Arc::clone(&stderr.dropped),
        };
        tokio::spawn(async move {
            let request = AttachRequest {
                execution_id: execution_id.clone(),
            };

            // Use select! to handle cancellation during initial attach
            let response = match connected {
                Some(stream) => Ok(tonic::Response::new(stream)),
                None => tokio::select! {
                    biased;
                    _ = shutdown_token.cancelled() => {
                        tracing::debug!(execution_id = %execution_id, "attach cancelled during connect");
                        return;
                    }
                    result = client.attach(request) => result,
                },
            };

            match response {
                Ok(response) => {
                    tracing::debug!(execution_id = %execution_id, "attach stream connected");
                    let mut stream = response.into_inner();
                    let mut message_count = 0u64;
                    // Per-stream UTF-8 decoder state. The gRPC layer chunks the
                    // PTY's byte stream at arbitrary offsets, which can land
                    // mid-codepoint for any multi-byte char (e.g. `─` is 3
                    // bytes, `👋` is 4). Decoding each chunk independently with
                    // `from_utf8_lossy` substitutes U+FFFD on both sides of the
                    // cut, doubling visible columns and desyncing TUI cursor
                    // math (see https://github.com/.../issues/...). Holding
                    // the trailing partial across chunks fixes this.
                    loop {
                        // Use select! to handle cancellation while streaming
                        let output = tokio::select! {
                            biased;
                            _ = shutdown_token.cancelled() => {
                                tracing::debug!(
                                    execution_id = %execution_id,
                                    message_count,
                                    "Attach stream cancelled during shutdown"
                                );
                                stdout.flush();
                                stderr.flush();
                                break;
                            }
                            _ = async {
                                stdout_closed.closed().await;
                                stderr_closed.closed().await;
                            } => {
                                // Every output receiver was dropped. Stop reading so
                                // a later client can acquire the guest reader lease;
                                // the process and its independent wait remain alive.
                                break;
                            }
                            msg = stream.message() => msg,
                        };

                        match output.transpose() {
                            Some(Ok(output)) => {
                                message_count += 1;
                                Self::route_output(output, &mut stdout, &mut stderr);
                            }
                            Some(Err(e)) => {
                                tracing::debug!(
                                    execution_id = %execution_id,
                                    error = %e,
                                    message_count,
                                    "Attach stream error, breaking"
                                );
                                // Flush before pushing the error message so
                                // the held-over partial bytes (as U+FFFD)
                                // arrive in correct order ahead of the
                                // synthesized "Attach stream error: …" line.
                                stdout.flush();
                                stderr.flush();
                                let _ =
                                    stderr.stream.tx.send(format!("Attach stream error: {}", e));
                                break;
                            }
                            None => {
                                // Stream ended normally — flush any partial
                                // bytes still in the decoders as U+FFFD,
                                // matching `from_utf8_lossy` semantics for
                                // a truncated input at EOF.
                                stdout.flush();
                                stderr.flush();
                                break;
                            }
                        }
                    }

                    tracing::debug!(
                        execution_id = %execution_id,
                        message_count,
                        "Attach stream ended"
                    );
                }
                Err(e) => {
                    tracing::debug!(execution_id = %execution_id, error = %e, "Attach failed");
                    let _ = stderr.stream.tx.send(format!("Attach failed: {}", e));
                }
            }
        });
        output_drops
    }

    fn route_output(output: ExecOutput, stdout: &mut OutputTracker, stderr: &mut OutputTracker) {
        match output.event {
            Some(exec_output::Event::Stdout(chunk)) => {
                tracing::trace!(len = chunk.data.len(), "Received exec stdout");
                Self::forward_output(
                    stdout,
                    "stdout",
                    chunk.offset,
                    chunk.data,
                    chunk.total_bytes,
                );
            }
            Some(exec_output::Event::Stderr(chunk)) => {
                tracing::trace!(len = chunk.data.len(), "Received exec stderr");
                Self::forward_output(
                    stderr,
                    "stderr",
                    chunk.offset,
                    chunk.data,
                    chunk.total_bytes,
                );
            }
            None => {}
        }
    }

    fn forward_output(
        output: &mut OutputTracker,
        source: &str,
        offset: Option<u64>,
        data: Vec<u8>,
        total_bytes: Option<u64>,
    ) {
        match output.receive(offset, data, total_bytes) {
            ReceivedOutput::Data { data, lost_bytes } => {
                if let Some(lost_bytes) = lost_bytes {
                    Self::report_gap(output, source, lost_bytes);
                }
                output.stream.send_bytes(data);
            }
            ReceivedOutput::End { lost_bytes } => {
                if let Some(lost_bytes) = lost_bytes {
                    Self::report_gap(output, source, lost_bytes);
                }
            }
            ReceivedOutput::Ignore => {}
        }
    }

    fn report_gap(output: &mut OutputTracker, source: &str, lost_bytes: u64) {
        output.dropped.store(true, Ordering::Relaxed);
        tracing::warn!(
            source,
            lost_bytes,
            "Guest output buffer dropped older output"
        );
        let _ = output.stream.tx.send(format!(
            "[boxlite] {source} output dropped {lost_bytes} bytes\r\n"
        ));
    }

    fn spawn_wait(
        client: ExecutionClient<Channel>,
        execution_id: String,
        result_tx: ExitSink,
        shutdown_token: CancellationToken,
        stdin_rx: Option<mpsc::UnboundedReceiver<Vec<u8>>>,
    ) {
        tokio::spawn(async move {
            let wait =
                Self::wait_for_exit(client.clone(), &execution_id, result_tx, &shutdown_token);
            if let Some(stdin_rx) = stdin_rx {
                let stdin = Self::send_stdin(client, &execution_id, stdin_rx, &shutdown_token);
                // Wait reports the first process's exit, not that its
                // descendants have closed stdin. Keep serving the input
                // handle so dropping it can still deliver EOF after Wait.
                tokio::join!(biased; wait, stdin);
            } else {
                wait.await;
            }
        });
    }

    async fn wait_for_exit(
        mut client: ExecutionClient<Channel>,
        execution_id: &str,
        result_tx: ExitSink,
        shutdown_token: &CancellationToken,
    ) {
        let wait_fut = client.wait(WaitRequest {
            execution_id: execution_id.to_owned(),
        });
        Self::wait_for_exit_future(wait_fut, execution_id, result_tx, shutdown_token).await;
    }

    async fn wait_for_exit_future<F>(
        wait_fut: F,
        execution_id: &str,
        mut result_tx: ExitSink,
        shutdown_token: &CancellationToken,
    ) where
        F: std::future::Future<Output = Result<tonic::Response<WaitResponse>, tonic::Status>>,
    {
        let result = tokio::select! {
            biased;
            _ = shutdown_token.cancelled() => {
                // Preserve the shutdown sentinel used by the main-session
                // exit-file fallback when the guest connection closes.
                result_tx.cancelled();
                return;
            }
            _ = result_tx.tx.closed() => return,
            result = wait_fut => result,
        };

        match result {
            Ok(resp) => {
                result_tx.exited(resp.into_inner());
            }
            Err(error) => {
                if shutdown_token.is_cancelled() {
                    result_tx.cancelled();
                } else {
                    tracing::warn!(%execution_id, %error, "Wait failed");
                }
            }
        }
    }

    async fn send_stdin(
        mut client: ExecutionClient<Channel>,
        execution_id: &str,
        mut stdin_rx: mpsc::UnboundedReceiver<Vec<u8>>,
        shutdown_token: &CancellationToken,
    ) {
        tokio::select! {
            biased;
            _ = shutdown_token.cancelled() => {}
            result = async {
                // Wait for data or EOF before opening the HTTP/2 stream. A
                // sender closed before any write still needs a close frame.
                let first = stdin_rx.recv().await;
                let id = execution_id.to_owned();
                let stream = async_stream::stream! {
                    let mut next = first;
                    while let Some(data) = next {
                        yield ExecStdin { execution_id: id.clone(), data, close: false };
                        next = stdin_rx.recv().await;
                    }
                    yield ExecStdin { execution_id: id, data: Vec::new(), close: true };
                };
                client.send_input(stream).await
            } => {
                if let Err(error) = result {
                    tracing::warn!(%execution_id, %error, "SendInput failed");
                }
            }
        }
    }
}

// ============================================================================
// Streaming UTF-8 decoder
// ============================================================================

/// Lossy UTF-8 decoder that preserves a trailing incomplete codepoint across
/// `decode` calls.
///
/// `String::from_utf8_lossy` works on a single buffer; when the producer
/// chunks bytes at arbitrary offsets (gRPC frames, network reads), a
/// multi-byte codepoint can land split across two chunks and each side gets
/// replaced with U+FFFD. This decoder holds back the trailing 1-3 bytes of
/// an incomplete sequence and splices them onto the next chunk, so a single
/// split codepoint emits as one character (or one U+FFFD for genuinely
/// invalid bytes), not two. The partial lives in a fixed 4-byte buffer — the
/// same shape as the `utf-8` crate's `Incomplete` and vte's `partial_utf8` —
/// so the decoder never heap-allocates for its own state.
///
/// `flush()` returns U+FFFD for any bytes still held when the stream ends —
/// matches `from_utf8_lossy` semantics for a truncated tail.
#[derive(Default)]
struct Utf8StreamDecoder {
    /// 1-3 trailing bytes from the previous chunk that form the start of an
    /// incomplete-but-valid multi-byte codepoint, held until the continuation
    /// bytes arrive. Definitively invalid bytes are emitted as U+FFFD
    /// immediately rather than held, so this never accumulates garbage; a
    /// codepoint is at most 4 bytes, so 4 slots always suffice.
    partial: [u8; 4],
    /// How many of `partial`'s leading bytes are currently held (0-3).
    partial_len: u8,
}

impl Utf8StreamDecoder {
    /// Decode `chunk`, splicing any held-over bytes from the previous call
    /// onto its front. Returns the decoded text; bytes that form the start of
    /// a possibly-incomplete codepoint at the end are held for the next call.
    ///
    /// Takes the chunk by value so the hot path — no held partial and the
    /// whole chunk valid (clean boundaries, ASCII traffic) — can hand the
    /// allocation straight to the returned `String` without copying.
    fn decode(&mut self, chunk: Vec<u8>) -> String {
        if self.partial_len == 0 {
            return match String::from_utf8(chunk) {
                Ok(text) => text,
                Err(e) => {
                    let bytes = e.into_bytes();
                    let mut out = String::with_capacity(bytes.len());
                    self.scan_into(&mut out, &bytes);
                    out
                }
            };
        }

        let mut out = String::with_capacity(chunk.len() + self.partial.len());
        let consumed = self.complete_partial(&mut out, &chunk);
        self.scan_into(&mut out, &chunk[consumed..]);
        out
    }

    /// Resolve the held partial codepoint against the start of `input`,
    /// returning how many `input` bytes were consumed. At most one codepoint
    /// is completed here; everything past it goes back to the caller's bulk
    /// scan. Mirrors the `utf-8` crate's `Incomplete::try_complete` / vte's
    /// `advance_partial_utf8`.
    fn complete_partial(&mut self, out: &mut String, input: &[u8]) -> usize {
        let old = self.partial_len as usize;
        let to_copy = input.len().min(self.partial.len() - old);
        self.partial[old..old + to_copy].copy_from_slice(&input[..to_copy]);
        let len = old + to_copy;

        match std::str::from_utf8(&self.partial[..len]) {
            // Whole buffer valid: the held codepoint completed (plus any
            // chunk bytes that rode along in the copy).
            Ok(text) => {
                out.push_str(text);
                self.partial_len = 0;
                to_copy
            }
            Err(e) => {
                let valid_up_to = e.valid_up_to();
                if valid_up_to > 0 {
                    // Completed mid-buffer; the bytes after it (whatever made
                    // from_utf8 stop) are re-scanned by the caller, so count
                    // only the chunk bytes inside the valid prefix.
                    // SAFETY: bytes [0..valid_up_to] are valid UTF-8 by the
                    // definition of `valid_up_to`.
                    out.push_str(unsafe {
                        std::str::from_utf8_unchecked(&self.partial[..valid_up_to])
                    });
                    self.partial_len = 0;
                    valid_up_to - old
                } else {
                    match e.error_len() {
                        // The held prefix turned out to be a dead end (e.g. a
                        // lead byte whose continuation never came): one U+FFFD
                        // covers the whole invalid sequence; the chunk byte
                        // that disproved it is re-scanned by the caller.
                        Some(bad) => {
                            out.push('\u{FFFD}');
                            self.partial_len = 0;
                            bad - old
                        }
                        // Still a valid-but-incomplete prefix: keep waiting.
                        // (`input` was shorter than the free space, so all of
                        // it was absorbed.)
                        None => {
                            self.partial_len = len as u8;
                            to_copy
                        }
                    }
                }
            }
        }
    }

    /// Walk `rest`, emitting valid runs and one U+FFFD per definitively
    /// invalid sequence, until only an incomplete-but-valid tail remains.
    /// Resuming *after* each error (rather than lossy-decoding the whole
    /// remainder in one shot) is what lets an invalid byte sit immediately
    /// before a codepoint that splits at the chunk boundary without
    /// flattening that still-incomplete codepoint into spurious U+FFFD.
    ///
    /// Caller must have resolved any previous partial (`partial_len == 0`).
    fn scan_into(&mut self, out: &mut String, mut rest: &[u8]) {
        loop {
            match std::str::from_utf8(rest) {
                Ok(valid) => {
                    out.push_str(valid);
                    return;
                }
                Err(e) => {
                    let valid_up_to = e.valid_up_to();
                    // SAFETY: bytes [0..valid_up_to] are valid UTF-8 by the
                    // definition of `valid_up_to`.
                    out.push_str(unsafe { std::str::from_utf8_unchecked(&rest[..valid_up_to]) });
                    match e.error_len() {
                        // Definitively invalid: emit one U+FFFD and resume
                        // scanning after the bad bytes.
                        Some(bad) => {
                            out.push('\u{FFFD}');
                            rest = &rest[valid_up_to + bad..];
                        }
                        // Slice ended mid-codepoint: hold the (<= 3 byte) tail
                        // for the next chunk.
                        None => {
                            let tail = &rest[valid_up_to..];
                            self.partial[..tail.len()].copy_from_slice(tail);
                            self.partial_len = tail.len() as u8;
                            return;
                        }
                    }
                }
            }
        }
    }

    /// Drain any held-over partial codepoint as U+FFFD. Call when the stream
    /// ends so callers don't silently lose trailing invalid bytes. The held
    /// bytes are always a single incomplete codepoint prefix, so this is
    /// exactly one replacement char — same as `from_utf8_lossy` on the tail.
    fn flush(&mut self) -> String {
        if self.partial_len == 0 {
            return String::new();
        }
        self.partial_len = 0;
        "\u{FFFD}".to_string()
    }
}

/// One output stream's channel sender paired with its UTF-8 decoder state,
/// so the two can't drift apart across the attach loop's branches (the same
/// co-location tungstenite uses in `StringCollector`).
struct DecodedStream {
    tx: mpsc::UnboundedSender<String>,
    decoder: Utf8StreamDecoder,
}

impl DecodedStream {
    fn new(tx: mpsc::UnboundedSender<String>) -> Self {
        Self {
            tx,
            decoder: Utf8StreamDecoder::default(),
        }
    }

    /// Decode a wire chunk and forward any completed text to the receiver.
    fn send_bytes(&mut self, data: Vec<u8>) {
        let text = self.decoder.decode(data);
        if !text.is_empty() {
            let _ = self.tx.send(text);
        }
    }

    /// Drain a held partial codepoint as U+FFFD when the stream ends.
    fn flush(&mut self) {
        let tail = self.decoder.flush();
        if !tail.is_empty() {
            let _ = self.tx.send(tail);
        }
    }
}

struct OutputTracker {
    expected_offset: u64,
    stream: DecodedStream,
    dropped: Arc<AtomicBool>,
}

enum ReceivedOutput {
    Data {
        data: Vec<u8>,
        lost_bytes: Option<u64>,
    },
    End {
        lost_bytes: Option<u64>,
    },
    Ignore,
}

impl OutputTracker {
    fn new(tx: mpsc::UnboundedSender<String>) -> Self {
        Self {
            expected_offset: 0,
            stream: DecodedStream::new(tx),
            dropped: Arc::default(),
        }
    }

    fn receive(
        &mut self,
        offset: Option<u64>,
        data: Vec<u8>,
        total_bytes: Option<u64>,
    ) -> ReceivedOutput {
        if let Some(total_bytes) = total_bytes {
            let Some(offset) = offset else {
                tracing::warn!(total_bytes, "Exec output end frame has no offset");
                return ReceivedOutput::Ignore;
            };
            if !data.is_empty() || offset != total_bytes {
                tracing::warn!(offset, total_bytes, "Invalid exec output end frame");
                return ReceivedOutput::Ignore;
            }
            if total_bytes < self.expected_offset {
                tracing::warn!(
                    expected_offset = self.expected_offset,
                    total_bytes,
                    "Exec output end frame moved backwards"
                );
                return ReceivedOutput::Ignore;
            }

            let lost_bytes = total_bytes - self.expected_offset;
            self.expected_offset = total_bytes;
            self.stream.flush();
            return ReceivedOutput::End {
                lost_bytes: (lost_bytes > 0).then_some(lost_bytes),
            };
        }

        let Some(offset) = offset else {
            self.expected_offset += data.len() as u64;
            return ReceivedOutput::Data {
                data,
                lost_bytes: None,
            };
        };

        if offset < self.expected_offset {
            tracing::warn!(
                expected_offset = self.expected_offset,
                offset,
                "Exec output chunk moved backwards"
            );
            return ReceivedOutput::Ignore;
        }

        let lost_bytes = offset - self.expected_offset;
        if lost_bytes > 0 {
            self.stream.flush();
        }
        self.expected_offset = offset + data.len() as u64;
        ReceivedOutput::Data {
            data,
            lost_bytes: (lost_bytes > 0).then_some(lost_bytes),
        }
    }

    fn flush(&mut self) {
        self.stream.flush();
    }
}

/// Map a guest exec error to its client-visible class: an unknown exec user
/// or group is the caller's mistake (#2116) and must surface as
/// InvalidArgument rather than an internal fault.
fn map_exec_error(reason: &str, detail: String) -> BoxliteError {
    match reason {
        "invalid_argument" => BoxliteError::InvalidArgument(detail),
        _ => BoxliteError::Internal(format!("{}: {}", reason, detail)),
    }
}

// ============================================================================
// UNIT TESTS
// ============================================================================

#[cfg(test)]
#[path = "exec/tests/mod.rs"]
mod rpc_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// An unknown exec user or group is the caller's mistake (#2116) and
    /// must reach clients as InvalidArgument, not an internal fault.
    #[test]
    fn exec_error_reason_maps_to_client_class() {
        assert!(matches!(
            map_exec_error("invalid_argument", "User 'x' not found".into()),
            BoxliteError::InvalidArgument(_)
        ));
        assert!(matches!(
            map_exec_error("spawn_failed", "boom".into()),
            BoxliteError::Internal(_)
        ));
    }

    /// Test that CancellationToken correctly signals cancelled state.
    #[tokio::test]
    async fn test_cancellation_token_basic() {
        let token = CancellationToken::new();

        // Initially not cancelled
        assert!(!token.is_cancelled());

        // Cancel it
        token.cancel();

        // Now cancelled
        assert!(token.is_cancelled());

        // cancelled() future resolves immediately when already cancelled
        tokio::time::timeout(Duration::from_millis(10), token.cancelled())
            .await
            .expect("cancelled() should resolve immediately when token is cancelled");
    }

    /// Test that child tokens are cancelled when parent is cancelled.
    #[tokio::test]
    async fn test_child_token_cancelled_with_parent() {
        let parent = CancellationToken::new();
        let child = parent.child_token();

        // Initially neither cancelled
        assert!(!parent.is_cancelled());
        assert!(!child.is_cancelled());

        // Cancel parent
        parent.cancel();

        // Both should be cancelled
        assert!(parent.is_cancelled());
        assert!(child.is_cancelled());
    }

    /// Test that cancelling child does not cancel parent.
    #[tokio::test]
    async fn test_child_token_independent_cancel() {
        let parent = CancellationToken::new();
        let child = parent.child_token();

        // Cancel child only
        child.cancel();

        // Child cancelled, parent not
        assert!(child.is_cancelled());
        assert!(!parent.is_cancelled());
    }

    /// Test that multiple children are all cancelled when parent is cancelled.
    #[tokio::test]
    async fn test_multiple_children_cancelled() {
        let runtime_token = CancellationToken::new();
        let box1_token = runtime_token.child_token();
        let box2_token = runtime_token.child_token();
        let box3_token = runtime_token.child_token();

        // Cancel runtime (simulates shutdown)
        runtime_token.cancel();

        // All boxes should be cancelled
        assert!(box1_token.is_cancelled());
        assert!(box2_token.is_cancelled());
        assert!(box3_token.is_cancelled());
    }

    /// Test that tokio::select! with cancelled() returns immediately when token is cancelled.
    #[tokio::test]
    async fn test_select_with_cancelled_token() {
        let token = CancellationToken::new();

        // Cancel before select
        token.cancel();

        // Select should immediately return the cancelled branch
        let result = tokio::select! {
            biased;
            _ = token.cancelled() => "cancelled",
            _ = tokio::time::sleep(Duration::from_secs(10)) => "timeout",
        };

        assert_eq!(result, "cancelled");
    }

    /// Test that tokio::select! with cancelled() waits until token is cancelled.
    #[tokio::test]
    async fn test_select_waits_for_cancellation() {
        let token = CancellationToken::new();
        let token_clone = token.clone();

        // Spawn task that cancels after short delay
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            token_clone.cancel();
        });

        let start = std::time::Instant::now();

        // Select should wait for cancellation
        let result = tokio::select! {
            biased;
            _ = token.cancelled() => "cancelled",
            _ = tokio::time::sleep(Duration::from_secs(10)) => "timeout",
        };

        let elapsed = start.elapsed();

        assert_eq!(result, "cancelled");
        // Should have waited ~50ms, not 10s
        assert!(elapsed < Duration::from_secs(1));
        assert!(elapsed >= Duration::from_millis(40)); // Allow some variance
    }

    /// Test simulating spawn_attach cancellation behavior.
    /// When token is cancelled, the task should exit cleanly.
    #[tokio::test]
    async fn test_spawn_attach_cancellation_exits() {
        let token = CancellationToken::new();
        let (stdout_tx, _stdout_rx) = mpsc::unbounded_channel::<String>();
        let (_stderr_tx, _stderr_rx) = mpsc::unbounded_channel::<String>();

        // Simulate spawn_attach's cancellation handling in streaming loop
        let token_clone = token.clone();
        let handle = tokio::spawn(async move {
            let mut iterations = 0;
            loop {
                tokio::select! {
                    biased;
                    _ = token_clone.cancelled() => {
                        return iterations;
                    }
                    _ = tokio::time::sleep(Duration::from_millis(10)) => {
                        // Simulate receiving output
                        let _ = stdout_tx.send("output".to_string());
                        iterations += 1;
                    }
                }
            }
        });

        // Let it run for a bit
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Cancel
        token.cancel();

        // Should complete quickly
        let result = tokio::time::timeout(Duration::from_millis(100), handle).await;
        assert!(result.is_ok(), "Task should complete after cancellation");

        let iterations = result.unwrap().unwrap();
        assert!(
            iterations > 0,
            "Should have processed some iterations before cancel"
        );
        println!("Processed {} iterations before cancellation", iterations);
    }

    /// Test that runtime shutdown cascades to all boxes.
    #[tokio::test]
    async fn test_runtime_shutdown_cascades_to_boxes() {
        // Simulate runtime with multiple boxes
        let runtime_token = CancellationToken::new();

        // Create box tokens (children of runtime)
        let box1_token = runtime_token.child_token();
        let box2_token = runtime_token.child_token();

        // Create execution tokens (children of box tokens)
        let exec1_token = box1_token.child_token();
        let exec2_token = box2_token.child_token();

        // Spawn tasks simulating wait() on each execution
        let (tx1, mut rx1) = mpsc::unbounded_channel();
        let (tx2, mut rx2) = mpsc::unbounded_channel();

        let exec1_clone = exec1_token.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = exec1_clone.cancelled() => {
                    let _ = tx1.send("cancelled");
                }
                _ = tokio::time::sleep(Duration::from_secs(3600)) => {}
            }
        });

        let exec2_clone = exec2_token.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = exec2_clone.cancelled() => {
                    let _ = tx2.send("cancelled");
                }
                _ = tokio::time::sleep(Duration::from_secs(3600)) => {}
            }
        });

        // Runtime shutdown
        runtime_token.cancel();

        // All executions should be cancelled
        let result1 = tokio::time::timeout(Duration::from_millis(100), rx1.recv()).await;
        let result2 = tokio::time::timeout(Duration::from_millis(100), rx2.recv()).await;

        assert!(result1.is_ok());
        assert!(result2.is_ok());
        assert_eq!(result1.unwrap(), Some("cancelled"));
        assert_eq!(result2.unwrap(), Some("cancelled"));
    }

    // ========================================================================
    // Utf8StreamDecoder
    //
    // Reproducer for the bug where `from_utf8_lossy` on each gRPC chunk
    // independently doubles a multi-byte char straddling the chunk boundary
    // ("─" → "��"), desyncing TUI cursor math in pi/htop/ncdu/etc.
    // ========================================================================

    /// 3-byte char split between two chunks must decode to one char, not two
    /// U+FFFD. This is the exact pattern observed in the wild.
    #[test]
    fn utf8_decoder_joins_3byte_split_across_chunks() {
        let mut d = Utf8StreamDecoder::default();
        // "─" is E2 94 80. Split into [E2] and [94 80].
        let a = d.decode(vec![0xE2]);
        let b = d.decode(vec![0x94, 0x80]);
        assert_eq!(a, "");
        assert_eq!(b, "─");
    }

    /// 4-byte char (emoji) split anywhere across two chunks — every cut
    /// point should still recover the original char.
    #[test]
    fn utf8_decoder_joins_4byte_split_at_every_cut() {
        // "👋" is F0 9F 91 8B.
        let bytes = "👋".as_bytes();
        for cut in 1..bytes.len() {
            let mut d = Utf8StreamDecoder::default();
            let head = d.decode(bytes[..cut].to_vec());
            let tail = d.decode(bytes[cut..].to_vec());
            assert_eq!(
                format!("{head}{tail}"),
                "👋",
                "cut at {cut} did not reassemble cleanly"
            );
        }
    }

    /// A char split across THREE chunks (one byte at a time) — bytes must
    /// keep accumulating in the holdover until the codepoint completes.
    #[test]
    fn utf8_decoder_joins_4byte_split_one_byte_per_chunk() {
        let mut d = Utf8StreamDecoder::default();
        let bytes = "👋".as_bytes();
        let r1 = d.decode(vec![bytes[0]]);
        let r2 = d.decode(vec![bytes[1]]);
        let r3 = d.decode(vec![bytes[2]]);
        let r4 = d.decode(vec![bytes[3]]);
        assert_eq!(r1, "");
        assert_eq!(r2, "");
        assert_eq!(r3, "");
        assert_eq!(r4, "👋");
    }

    /// Mix of ASCII + multi-byte split — the ASCII prefix must emit
    /// immediately, only the trailing partial codepoint should be held.
    #[test]
    fn utf8_decoder_emits_ascii_prefix_and_holds_partial_tail() {
        let mut d = Utf8StreamDecoder::default();
        // "hi─" = 68 69 + E2 94 80; deliver [68 69 E2] then [94 80].
        let r1 = d.decode(vec![0x68, 0x69, 0xE2]);
        let r2 = d.decode(vec![0x94, 0x80]);
        assert_eq!(r1, "hi");
        assert_eq!(r2, "─");
    }

    /// Genuinely invalid bytes must still be replaced with U+FFFD — we
    /// shouldn't paper over real corruption by holding bytes forever.
    #[test]
    fn utf8_decoder_emits_replacement_for_definitively_invalid_bytes() {
        let mut d = Utf8StreamDecoder::default();
        // 0xFF is never valid in UTF-8.
        let out = d.decode(vec![b'a', 0xFF, b'b']);
        assert_eq!(out, "a\u{FFFD}b");
    }

    /// An invalid byte immediately followed by a codepoint that splits across
    /// the chunk boundary must emit one U+FFFD for the bad byte and then
    /// recover the split char — not flatten the still-incomplete tail into
    /// extra U+FFFD. Regression: the error path lossy-decoded the whole tail,
    /// so the held partial of "─"/"👋" surfaced as spurious replacements.
    #[test]
    fn utf8_decoder_holds_split_codepoint_after_invalid_byte() {
        // 3-byte "─" (E2 94 80) preceded by a stray 0xFF, split at the cut.
        let mut d = Utf8StreamDecoder::default();
        let a = d.decode(vec![0xFF, 0xE2]);
        let b = d.decode(vec![0x94, 0x80]);
        assert_eq!(format!("{a}{b}"), "\u{FFFD}─");

        // 4-byte "👋" (F0 9F 91 8B) preceded by two stray 0xFF bytes.
        let mut d = Utf8StreamDecoder::default();
        let a = d.decode(vec![0xFF, 0xFF, 0xF0, 0x9F]);
        let b = d.decode(vec![0x91, 0x8B]);
        assert_eq!(format!("{a}{b}"), "\u{FFFD}\u{FFFD}👋");
    }

    /// flush() at EOF must emit U+FFFD for held-over bytes so the truncated
    /// tail isn't silently dropped.
    #[test]
    fn utf8_decoder_flush_emits_replacement_for_truncated_tail() {
        let mut d = Utf8StreamDecoder::default();
        // Send only the first byte of "─" then "EOF".
        let mid = d.decode(vec![0xE2]);
        let tail = d.flush();
        assert_eq!(mid, "");
        assert_eq!(tail, "\u{FFFD}");
        // Subsequent flush is a no-op.
        assert_eq!(d.flush(), "");
    }

    /// Clean ASCII traffic (the hot path) must allocate-and-emit without
    /// any holdover state, run after run.
    #[test]
    fn utf8_decoder_passthrough_for_pure_ascii() {
        let mut d = Utf8StreamDecoder::default();
        assert_eq!(d.decode(b"hello".to_vec()), "hello");
        assert_eq!(d.decode(b" world\n".to_vec()), " world\n");
        assert_eq!(d.flush(), "");
    }

    /// A truncated surrogate prefix (ED A0) can never complete into a valid
    /// char (UTF-8 excludes U+D800..U+DFFF), and std classifies it as
    /// definitively invalid (`error_len() == Some`) rather than incomplete —
    /// so it must be replaced immediately, never held. (CPython's stateful
    /// decoder notably defers this exact case to the next chunk; we follow
    /// std/WHATWG: ED and A0 are two separate maximal invalid sequences,
    /// hence two U+FFFD.)
    #[test]
    fn utf8_decoder_replaces_truncated_surrogate_prefix_immediately() {
        let mut d = Utf8StreamDecoder::default();
        assert_eq!(d.decode(vec![0xED, 0xA0]), "\u{FFFD}\u{FFFD}");
        // Nothing was held: the next chunk decodes independently.
        assert_eq!(d.decode(b"ok".to_vec()), "ok");
    }

    /// The shape that bit E2B in production (their PR #505): a large read
    /// whose final byte is the lead of a 3-byte char (0xE2 landing exactly
    /// on the 8 KiB boundary), continuation arriving in the next chunk. The
    /// valid prefix must emit immediately and the split char must reassemble.
    #[test]
    fn utf8_decoder_handles_large_chunk_ending_mid_codepoint() {
        let mut chunk = vec![b'x'; 8191];
        chunk.push(0xE2);
        let mut d = Utf8StreamDecoder::default();
        let head = d.decode(chunk);
        assert_eq!(head.len(), 8191);
        assert!(head.bytes().all(|b| b == b'x'));
        assert_eq!(d.decode(vec![0x94, 0x80]), "─");
    }

    /// decode() takes the chunk by value so the hot path (no holdover, fully
    /// valid bytes) hands the chunk's allocation straight to the returned
    /// String. Pointer equality proves no copy happened.
    #[test]
    fn utf8_decoder_reuses_allocation_on_clean_chunks() {
        let chunk = "clean utf-8 ─ line\n".as_bytes().to_vec();
        let ptr = chunk.as_ptr();
        let mut d = Utf8StreamDecoder::default();
        let out = d.decode(chunk);
        assert_eq!(out, "clean utf-8 ─ line\n");
        assert_eq!(out.as_ptr(), ptr);
    }

    /// route_output uses the decoder; verify it doesn't double-emit U+FFFD
    /// when a 3-byte char straddles two ExecOutput messages. This is the
    /// integration-shaped reproducer for the original bug.
    #[test]
    fn route_output_recovers_split_codepoint_across_messages() {
        use boxlite_shared::{Stdout as StdoutMsg, exec_output};

        let (stdout_tx, mut stdout_rx) = mpsc::unbounded_channel::<String>();
        let (stderr_tx, mut stderr_rx) = mpsc::unbounded_channel::<String>();
        let mut stdout = OutputTracker::new(stdout_tx);
        let mut stderr = OutputTracker::new(stderr_tx);

        let mk_stdout = |offset, bytes: Vec<u8>| ExecOutput {
            event: Some(exec_output::Event::Stdout(StdoutMsg {
                data: bytes,
                offset: Some(offset),
                total_bytes: None,
            })),
        };

        // "─" split into [E2] and [94 80] across two messages.
        ExecProtocol::route_output(mk_stdout(0, vec![0xE2]), &mut stdout, &mut stderr);
        ExecProtocol::route_output(mk_stdout(1, vec![0x94, 0x80]), &mut stdout, &mut stderr);

        // First message: holdover only, no emission.
        // Second message: complete "─" emitted.
        let mut received = String::new();
        while let Ok(s) = stdout_rx.try_recv() {
            received.push_str(&s);
        }
        assert_eq!(received, "─");
        assert!(stderr_rx.try_recv().is_err());
    }

    #[test]
    fn output_gap_only_flushes_the_affected_utf8_decoder() {
        use boxlite_shared::{Stderr as StderrMsg, Stdout as StdoutMsg, exec_output};

        let (stdout_tx, mut stdout_rx) = mpsc::unbounded_channel::<String>();
        let (stderr_tx, mut stderr_rx) = mpsc::unbounded_channel::<String>();
        let mut stdout = OutputTracker::new(stdout_tx);
        let mut stderr = OutputTracker::new(stderr_tx);

        let output = |event| ExecOutput { event: Some(event) };
        ExecProtocol::route_output(
            output(exec_output::Event::Stderr(StderrMsg {
                data: vec![0xE2],
                offset: Some(0),
                total_bytes: None,
            })),
            &mut stdout,
            &mut stderr,
        );
        ExecProtocol::route_output(
            output(exec_output::Event::Stdout(StdoutMsg {
                data: b"after-gap".to_vec(),
                offset: Some(1),
                total_bytes: None,
            })),
            &mut stdout,
            &mut stderr,
        );
        ExecProtocol::route_output(
            output(exec_output::Event::Stderr(StderrMsg {
                data: vec![0x94, 0x80],
                offset: Some(1),
                total_bytes: None,
            })),
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(
            stdout_rx.try_recv().ok(),
            Some("[boxlite] stdout output dropped 1 bytes\r\n".to_string())
        );
        assert_eq!(stdout_rx.try_recv().ok(), Some("after-gap".to_string()));
        assert_eq!(stderr_rx.try_recv().ok(), Some("─".to_string()));
        assert!(stdout.dropped.load(Ordering::Relaxed));
        assert!(!stderr.dropped.load(Ordering::Relaxed));
    }

    #[test]
    fn output_end_reports_a_missing_tail() {
        use boxlite_shared::{Stdout as StdoutMsg, exec_output};

        let (stdout_tx, mut stdout_rx) = mpsc::unbounded_channel::<String>();
        let (stderr_tx, mut stderr_rx) = mpsc::unbounded_channel::<String>();
        let mut stdout = OutputTracker::new(stdout_tx);
        let mut stderr = OutputTracker::new(stderr_tx);

        let output = |event| ExecOutput { event: Some(event) };
        ExecProtocol::route_output(
            output(exec_output::Event::Stdout(StdoutMsg {
                data: b"hello".to_vec(),
                offset: Some(0),
                total_bytes: None,
            })),
            &mut stdout,
            &mut stderr,
        );
        ExecProtocol::route_output(
            output(exec_output::Event::Stdout(StdoutMsg {
                data: Vec::new(),
                offset: Some(10),
                total_bytes: Some(10),
            })),
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(stdout_rx.try_recv().ok(), Some("hello".to_string()));
        assert_eq!(
            stdout_rx.try_recv().ok(),
            Some("[boxlite] stdout output dropped 5 bytes\r\n".to_string())
        );
        assert!(stderr_rx.try_recv().is_err());
    }

    #[test]
    fn legacy_output_without_offsets_remains_contiguous() {
        use boxlite_shared::{Stdout as StdoutMsg, exec_output};

        let (stdout_tx, mut stdout_rx) = mpsc::unbounded_channel::<String>();
        let (stderr_tx, mut stderr_rx) = mpsc::unbounded_channel::<String>();
        let mut stdout = OutputTracker::new(stdout_tx);
        let mut stderr = OutputTracker::new(stderr_tx);

        let output = |data| ExecOutput {
            event: Some(exec_output::Event::Stdout(StdoutMsg {
                data,
                offset: None,
                total_bytes: None,
            })),
        };
        ExecProtocol::route_output(output(b"hello ".to_vec()), &mut stdout, &mut stderr);
        ExecProtocol::route_output(output(b"world".to_vec()), &mut stdout, &mut stderr);

        assert_eq!(stdout_rx.try_recv().ok(), Some("hello ".to_string()));
        assert_eq!(stdout_rx.try_recv().ok(), Some("world".to_string()));
        assert!(stderr_rx.try_recv().is_err());
    }

    /// Flushing a DecodedStream must drain held-over bytes, leave the
    /// decoder in a valid drained state, and be idempotent. The attach loop
    /// flushes both streams on every exit path (clean EOF, transport error,
    /// shutdown cancellation) so trailing partial UTF-8 bytes are never
    /// silently dropped — keeping the helper correct keeps all three paths
    /// correct.
    #[test]
    fn decoded_stream_flush_drains_held_bytes_on_any_exit_path() {
        let (stdout_tx, mut stdout_rx) = mpsc::unbounded_channel::<String>();
        let (stderr_tx, mut stderr_rx) = mpsc::unbounded_channel::<String>();
        let mut stdout = DecodedStream::new(stdout_tx);
        let mut stderr = DecodedStream::new(stderr_tx);

        // Seed each stream with the first byte of a 3-byte codepoint so it
        // has held-over bytes that would be lost without an explicit flush.
        stdout.send_bytes(vec![0xE2]);
        stderr.send_bytes(vec![0xE2]);
        assert!(stdout_rx.try_recv().is_err());
        assert!(stderr_rx.try_recv().is_err());

        stdout.flush();
        stderr.flush();

        // Both channels must receive U+FFFD (matches from_utf8_lossy on a
        // truncated tail). Without the flush, error/shutdown paths silently
        // dropped these bytes.
        assert_eq!(stdout_rx.try_recv().ok(), Some("\u{FFFD}".to_string()));
        assert_eq!(stderr_rx.try_recv().ok(), Some("\u{FFFD}".to_string()));
        // Idempotent: a second flush is a no-op (channels stay empty).
        stdout.flush();
        stderr.flush();
        assert!(stdout_rx.try_recv().is_err());
        assert!(stderr_rx.try_recv().is_err());
    }
}
