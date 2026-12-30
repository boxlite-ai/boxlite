//! A journal owner may submit once to a specific, already running VM.
use super::{BoxCommand, BoxStatus, LiteBox, RunnerLaunch, SyncExecResult};
use crate::portal::connection::Pinned;
use boxlite_shared::{
    BoxliteError, BoxliteResult, ExecRequest, ExecutionClient, KillRequest, ListExecutionsRequest,
    WaitRequest, WaitResponse, constants::executor, exec_output, exec_stream_response::Event,
};
use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use tokio::time::{Instant, timeout, timeout_at};

mod session;
pub use session::{RunControl, RunEvent, RunSession};

/// Preserve submission and exit evidence across timeouts and transport errors.
pub struct RunExecution<T = SyncExecResult> {
    pub id: Option<String>,
    pub submitted: bool,
    pub timed_out: bool,
    pub result: BoxliteResult<T>,
}

impl<T> RunExecution<T> {
    pub fn map<U>(self, map: impl FnOnce(T) -> U) -> RunExecution<U> {
        RunExecution {
            id: self.id,
            submitted: self.submitted,
            timed_out: self.timed_out,
            result: self.result.map(map),
        }
    }
}

#[derive(Clone, Copy)]
pub enum RunMode {
    Capture(usize),
    Stream,
}

pub enum RunOutput {
    Captured(SyncExecResult),
    Started(RunSession),
}

impl LiteBox {
    async fn pinned_guest(&self, epoch: u64) -> BoxliteResult<Arc<Pinned>> {
        let bx = self.local_box()?;
        bx.with_operation(async {
            let (info, launch) = self.local_launch_info()?;
            if epoch == 0
                || launch != Some(RunnerLaunch::Started(epoch))
                || info.status != BoxStatus::Running
                || bx.exec_shutdown_token.is_cancelled()
            {
                return Err(BoxliteError::InvalidState("stale VM launch".into()));
            }
            bx.existing_live_state_locked()
                .await?
                .guest_session
                .pinned()
                .await
        })
        .await
    }

    /// Recovery needs both the live process list and creates that have no PID yet.
    pub async fn idle_for_epoch(&self, epoch: u64) -> BoxliteResult<bool> {
        let link = self.pinned_guest(epoch).await?;
        let result = ExecutionClient::new(link.channel.clone())
            .list_executions(ListExecutionsRequest {})
            .await;
        if result.is_err() {
            link.broken.store(true, Ordering::Release);
        }
        let snapshot = result?.into_inner();
        Ok(!snapshot.sync_busy && snapshot.executions.iter().all(|e| e.is_main_session))
    }

    /// Never start a stopped Box, retry a command, or reconnect to a reused socket path.
    pub async fn exec_for_epoch(
        &self,
        epoch: u64,
        command: BoxCommand,
        limit: usize,
        deadline: Instant,
    ) -> RunExecution {
        self.run_for_epoch(epoch, command, RunMode::Capture(limit), deadline)
            .await
            .map(|out| match out {
                RunOutput::Captured(result) => result,
                RunOutput::Started(_) => unreachable!("capture mode"),
            })
    }

    /// Both modes submit once and consume the same guest acknowledgement.
    /// The deadline covers only startup when the Runner keeps the stream.
    pub async fn run_for_epoch(
        &self,
        epoch: u64,
        command: BoxCommand,
        mode: RunMode,
        deadline: Instant,
    ) -> RunExecution<RunOutput> {
        let mut submitted = false;
        let mut id = None;
        let mut link = None;
        let mut exited = None;
        let mut starting = None;
        let result = timeout_at(deadline, async {
            let budget = match mode {
                RunMode::Capture(limit) => command.sync_exec_limits(Some(limit))?.0,
                RunMode::Stream => command.timeout.unwrap_or_default(),
            };
            let bx = self.local_box()?;
            // Runtime shutdown closes the guest connection for every Box.
            // A stop of just this Box remains a distinct execution error.
            let closed = || BoxliteError::Portal("runtime closed".into());
            if bx.runtime.shutdown_token.is_cancelled() {
                return Err(closed());
            }
            let pinned = link.insert(self.pinned_guest(epoch).await?);
            let mut client = ExecutionClient::new(pinned.channel.clone());
            let mut req = ExecRequest {
                program: command.command, args: command.args, user: command.user,
                env: command.env.unwrap_or_default().into_iter().collect(),
                workdir: command.working_dir.or_else(|| bx.config.options.working_dir.clone()).unwrap_or_default(),
                timeout_ms: budget.as_millis() as u64,
                tty: command.tty.then(|| boxlite_shared::TtyConfig { rows: 24, cols: 80, ..Default::default() }),
                ..Default::default()
            };
            req.env.insert(executor::ENV_VAR.into(), format!("{}={}", executor::CONTAINER_KEY, bx.container_id()));
            let mut remaining = deadline.saturating_duration_since(Instant::now());
            if let RunMode::Capture(_) = mode {
                remaining = remaining.min(budget);
                req.timeout_ms += 5000;
                req.sync_start_ms = Some(remaining.as_millis() as u64);
            }
            if remaining.as_millis() == 0 {
                return std::future::pending().await;
            }
            let run = async {
                bx.notify_exec_started(&req.program, &req.args);
                starting = Some(bx.clone());
                submitted = true;
                let mut stream = client.exec_stream(req).await.map_err(|err| {
                    use tonic::Code;
                    match err.code() {
                        Code::Unimplemented | Code::InvalidArgument | Code::ResourceExhausted | Code::FailedPrecondition => {
                            submitted = false;
                            match err.code() {
                                Code::Unimplemented => BoxliteError::Unsupported("sync exec".into()),
                                Code::ResourceExhausted => BoxliteError::ResourceExhausted("guest busy".into()),
                                Code::FailedPrecondition => BoxliteError::InvalidState("container unavailable".into()),
                                _ => BoxliteError::InvalidArgument("sync request".into()),
                            }
                        }
                        _ => err.into(),
                    }
                })?.into_inner();
                let Some(Event::Started(first)) = stream.message().await?.and_then(|m| m.event) else {
                    return Err(BoxliteError::Rpc("missing exec acknowledgement".into()));
                };
                if let Some(error) = first.error {
                    submitted = error.reason == "outcome_unknown";
                    return Err(match error.reason.as_str() {
                        "invalid_argument" => BoxliteError::InvalidArgument(error.detail),
                        "outcome_unknown" => BoxliteError::Rpc("unconfirmed launch".into()),
                        _ => BoxliteError::Internal("guest failed to spawn".into()),
                    });
                }
                if first.execution_id.is_empty() || first.execution_id == bx.container_id() {
                    return Err(BoxliteError::Rpc("invalid execution ID".into()));
                }
                id = Some(first.execution_id);
                bx.record_exec_start(false);
                starting = None;
                let RunMode::Capture(limit) = mode else {
                    return Ok(RunOutput::Started(session::started(pinned.clone(), id.clone().unwrap(), command.tty, first.started_at_ms, stream)));
                };
                let (mut out, mut err) = (Prefix::default(), Prefix::default());
                while let Ok(Some(message)) = stream.message().await {
                    match message.event {
                            Some(Event::Output(data)) => match data.event {
                                Some(exec_output::Event::Stdout(c)) => out.push(c.data, c.offset, c.total_bytes, limit),
                                Some(exec_output::Event::Stderr(c)) => err.push(c.data, c.offset, c.total_bytes, limit),
                                None => break,
                            },
                            Some(Event::OutputFinished(end)) => {
                                if !end.diagnostic.is_empty() { out.lost = true; err.lost = true; }
                            }
                            Some(Event::ProcessExited(status)) => exited = Some(status),
                            Some(Event::Exit(status)) => return Ok(RunOutput::Captured(finish(status, out, err, limit))),
                            _ => break,
                    }
                }
                pinned.broken.store(true, Ordering::Release);
                let status = match exited.take() {
                    Some(status) => status,
                    None => client.wait(WaitRequest { execution_id: id.clone().unwrap() }).await?.into_inner(),
                };
                out.lost = true;
                err.lost = true;
                Ok(RunOutput::Captured(finish(status, out, err, limit)))
            };
            tokio::select! {
                biased;
                _ = bx.runtime.shutdown_token.cancelled() => Err(closed()),
                _ = bx.exec_shutdown_token.cancelled() => Err(BoxliteError::Stopped("VM stopped".into())),
                _ = bx.shutdown_token.cancelled() => Err(BoxliteError::Stopped("VM stopped".into())),
                result = run => result,
            }
        }).await;
        if let Some(bx) = starting {
            bx.record_exec_start(true);
        }
        let timed_out = result.is_err();
        let result =
            result.unwrap_or_else(|_| Err(BoxliteError::Execution("execution timed out".into())));
        if let Some(link) = link {
            if matches!(
                result,
                Err(BoxliteError::Rpc(_) | BoxliteError::RpcTransport(_))
            ) {
                link.broken.store(true, Ordering::Release);
            }
            if timed_out
                && exited.is_none()
                && let Some(id) = &id
            {
                let _ = timeout(
                    Duration::from_secs(1),
                    ExecutionClient::new(link.channel.clone()).kill(KillRequest {
                        execution_id: id.clone(),
                        signal: 9,
                        process_group: false,
                    }),
                )
                .await;
            }
        }
        RunExecution {
            id,
            submitted,
            timed_out,
            result,
        }
    }
}

#[derive(Default)]
struct Prefix {
    bytes: Vec<u8>,
    next: u64,
    lost: bool,
}

impl Prefix {
    fn push(&mut self, data: Vec<u8>, offset: Option<u64>, total: Option<u64>, limit: usize) {
        let offset = offset.unwrap_or(self.next);
        self.lost |= offset != self.next;
        self.next = offset.saturating_add(data.len() as u64);
        self.lost |= total.is_some_and(|n| n != self.next);
        // Lossy decoding never shrinks input. Three extra bytes disambiguate
        // a code point cut by the limit from an incomplete one at EOF.
        let keep = data.len().min(limit + 3 - self.bytes.len());
        self.bytes.extend_from_slice(&data[..keep]);
        self.lost |= keep < data.len();
    }

    fn finish(self, limit: usize) -> (String, bool) {
        let text = String::from_utf8_lossy(&self.bytes);
        let keep = text.len().min(limit);
        (
            String::from_utf8_lossy(&text.as_bytes()[..keep]).into_owned(),
            self.lost || keep < text.len(),
        )
    }
}

fn finish(exit: WaitResponse, out: Prefix, err: Prefix, limit: usize) -> SyncExecResult {
    let (stdout, stdout_truncated) = out.finish(limit);
    let (stderr, stderr_truncated) = err.finish(limit);
    SyncExecResult {
        stdout,
        stderr,
        stdout_truncated,
        stderr_truncated,
        exit_code: if exit.signal == 0 {
            exit.exit_code
        } else {
            -exit.signal
        },
        error_message: (!exit.error_message.is_empty()).then_some(exit.error_message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn capture_decodes_split_characters_and_tracks_loss_per_stream() {
        let mut out = Prefix::default();
        out.push(vec![0xc3], Some(0), None, 3);
        out.push(vec![0xa9, 0xff, b'z'], Some(1), None, 3);
        assert_eq!(out.finish(3), ("é�".into(), true));
        let mut err = Prefix::default();
        err.push(b"ok".to_vec(), Some(2), Some(4), 10);
        assert_eq!(err.finish(10), ("ok".into(), true));
    }
}
