use super::*;
use boxlite::litebox::{RunMode, RunOutput};
use boxlite::{BoxCommand, BoxliteError};
use tokio::time::{Instant, timeout_at};
use tracing::Instrument;

/// The worker and the waiting RPC compete for a single handoff. Once the
/// worker wins, dropping the receiver can only discard the result.
struct Cancel(Arc<AtomicBool>);
impl Drop for Cancel {
    fn drop(&mut self) {
        self.0.swap(true, Ordering::AcqRel);
    }
}

impl State {
    pub(super) async fn confirm_idle(&self, work: &Work) -> bool {
        if !self.activity.needs_probe(&work.item.box_id, work.epoch) {
            return true;
        }
        let probe = async {
            let bx = self.runtime.instance(work.id.clone()).await?;
            bx.idle(work.epoch).await
        };
        let idle = matches!(
            tokio::time::timeout(self.cfg.rpc.timeout, probe).await,
            Ok(Ok(true))
        );
        if !idle {
            tracing::warn!(box_id = %work.item.box_id, "guest execution still active or unconfirmed; skipping automatic stop");
        }
        idle
    }

    pub(super) async fn exec(self: &Arc<Self>, mut r: ExecRequest) -> ExecResponse {
        let start = Instant::now();
        let mut reply = ExecResponse {
            runner_process_id: self.cfg.registration.runner_process_id.clone(),
            request_id: r.request_id.clone(),
            run_epoch: r.run_epoch,
            stage: ExecStage::Rejected as i32,
            ..Default::default()
        };
        let Some(command) = r.command.take().filter(Command::valid) else {
            reply.error = "invalid_argument".into();
            return reply;
        };
        let until = start
            + if command.streaming {
                Duration::from_secs(10)
            } else {
                Duration::from_micros(command.timeout_us)
            };
        let limit = command.max_output_bytes as usize;
        let send_by =
            start + Duration::from_millis(r.accept_until_ms.saturating_sub(now()).min(5000));
        let cancel = Cancel(Arc::default());
        let take = cancel.0.clone();
        let state = self.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let trace_id = cp_common::telemetry::trace_id(&r.traceparent);
        let span = tracing::info_span!("exec", trace_id = trace_id.as_deref());
        self.workers.spawn(
            async move {
                let task = state.run_command(r, command, take, send_by, until);
                tokio::select! {
                    biased;
                    _ = state.abort.cancelled() => {}
                    outcome = task => { let _ = tx.send(outcome); }
                }
            }
            .instrument(span),
        );
        match rx.await {
            Ok(Ok(execution)) => {
                reply.execution_id = execution.id.unwrap_or_default();
                if execution.timed_out {
                    reply.stage = ExecStage::TimedOut as i32;
                    reply.error = "timeout".into();
                } else {
                    match execution.result {
                        Ok(None) => reply.stage = ExecStage::Started as i32,
                        Ok(Some(output)) => {
                            let output = CommandOutput {
                                exit_code: output.exit_code,
                                stdout: output.stdout,
                                stderr: output.stderr,
                                stdout_truncated: output.stdout_truncated,
                                stderr_truncated: output.stderr_truncated,
                                error_message: output.error_message.filter(|s| !s.is_empty()),
                            };
                            if output.fits(limit) {
                                reply.stage = ExecStage::Exited as i32;
                                reply.output = Some(output);
                            } else {
                                reply.stage = ExecStage::Unknown as i32;
                                reply.error = "upstream_unavailable".into();
                            }
                        }
                        Err(error) => {
                            if execution.submitted {
                                reply.stage = ExecStage::Unknown as i32;
                            }
                            reply.error = classify(error).into();
                        }
                    }
                }
            }
            Ok(Err(code)) => reply.error = code.into(),
            Err(_) => {
                reply.stage = ExecStage::Unknown as i32;
                reply.error = "upstream_unavailable".into();
            }
        }
        reply
    }

    async fn run_command(
        self: &Arc<Self>,
        r: ExecRequest,
        command: Command,
        take: Arc<AtomicBool>,
        send_by: Instant,
        until: Instant,
    ) -> Result<boxlite::litebox::RunExecution<Option<boxlite::SyncExecResult>>, &'static str> {
        let _slot = self
            .executions
            .try_acquire()
            .map_err(|_| "resource_exhausted")?;
        let _memory = self
            .output
            .try_acquire_many(command.max_output_bytes * 8 + (256 << 10))
            .map_err(|_| "resource_exhausted")?;
        let (access, session) = self.admit(&r, send_by, || {
            let access = self.activity.command(&r)?;
            let session = if command.streaming {
                Some((self.session_budget.reserve()?, self.activity.session(&r)?))
            } else {
                None
            };
            if take.swap(true, Ordering::AcqRel) {
                return Err("invalid_state");
            }
            Ok((access, session))
        })?;
        let instance = self.exec_instance(&r, until).await?;
        let mut cmd = BoxCommand::new(command.program)
            .args(command.args)
            .tty(command.tty);
        if command.timeout_us != 0 {
            cmd = cmd.timeout(Duration::from_micros(command.timeout_us));
        }
        for (key, value) in command.env {
            if key != "BOXLITE_EXECUTOR" {
                cmd = cmd.env(key, value);
            }
        }
        if let Some(dir) = command.working_dir.filter(|s| !s.is_empty()) {
            cmd = cmd.working_dir(dir);
        }
        if let Some(user) = command.user.filter(|u| !u.is_empty()) {
            cmd = cmd.user(user);
        }
        let mode = if command.streaming {
            RunMode::Stream
        } else {
            RunMode::Capture(command.max_output_bytes as usize)
        };
        let _launch = match &session {
            Some((_, (_, registry))) => Some(registry.launching().await),
            None => None,
        };
        let mut execution = instance.run(r.run_epoch, cmd, mode, until).await;
        let result = match execution.result {
            Ok(RunOutput::Started(started)) => {
                let (permit, (guard, registry)) = session.ok_or("upstream_unavailable")?;
                execution.id = Some(started.info.execution_id.clone());
                self.register_session(&r, registry, started, permit, Some(guard))?;
                Ok(None)
            }
            Ok(RunOutput::Captured(output)) => Ok(Some(output)),
            Err(error) => Err(error),
        };
        if execution.submitted && result.is_err() {
            self.activity.require_probe(&r.box_id, r.run_epoch);
        }
        drop(access);
        Ok(boxlite::litebox::RunExecution {
            id: execution.id,
            submitted: execution.submitted,
            timed_out: execution.timed_out,
            result,
        })
    }

    pub(super) fn admit<T>(
        &self,
        r: &ExecRequest,
        send_by: Instant,
        acquire: impl FnOnce() -> Result<T, &'static str>,
    ) -> Result<T, &'static str> {
        let owner = self.scheduler.owner(&r.box_id);
        let _guard = owner.claim().ok_or("invalid_state")?;
        if !self.ready.load(Ordering::Acquire)
            || self.draining.load(Ordering::Acquire)
            || !self.healthy.load(Ordering::Acquire)
            || self.db.stats().control.retiring
            || self.stop.is_cancelled()
            || !rpc::identifier(&r.request_id)
            || r.runner_id != self.cfg.registration.runner_id
            || r.runner_process_id != self.cfg.registration.runner_process_id
            || Instant::now() >= send_by
            || now() > r.accept_until_ms
        {
            return Err("invalid_state");
        }
        acquire()
    }

    pub(super) async fn exec_instance(
        &self,
        r: &ExecRequest,
        until: Instant,
    ) -> Result<Box<dyn Instance>, &'static str> {
        match timeout_at(until, self.runtime.instance(r.instance_id.clone())).await {
            Ok(Ok(bx)) if bx.id() == r.instance_id => Ok(bx),
            Ok(Err(RuntimeError::Missing)) => Err("instance_missing"),
            Ok(Err(RuntimeError::Exec(code))) => Err(code),
            Ok(Err(RuntimeError::InvalidInput)) => Err("invalid_argument"),
            Ok(Err(RuntimeError::Busy)) => Err("invalid_state"),
            Ok(_) => Err("upstream_unavailable"),
            Err(_) => Err("lookup_timeout"),
        }
    }
}

pub(super) fn classify(error: BoxliteError) -> &'static str {
    // Only send categories. A guest diagnostic can contain host paths,
    // environment values or init output.
    if matches!(&error, BoxliteError::Portal(detail) if detail == "runtime closed") {
        return "runtime_closed";
    }
    if matches!(&error, BoxliteError::ResourceExhausted(detail) if detail == "guest busy") {
        return "upstream_unavailable";
    }
    if let BoxliteError::InvalidArgument(detail) = &error {
        if detail.starts_with("User '") && detail.contains("' not found in ") {
            return "user_not_found";
        }
        if detail.starts_with("Group '") && detail.contains("' not found in ") {
            return "group_not_found";
        }
        match detail.as_str() {
            "Invalid UID '4294967295': reserved credential ID" => return "invalid_uid",
            "Invalid GID '4294967295': reserved credential ID" => return "invalid_gid",
            _ => {}
        }
    }
    error.http().2
}
