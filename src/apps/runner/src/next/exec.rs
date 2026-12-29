use super::*;
use boxlite::{BoxCommand, BoxliteError};
use tokio::time::{Instant, timeout_at};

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
        let until = start + Duration::from_micros(command.timeout_us);
        let send_by =
            start + Duration::from_millis(r.accept_until_ms.saturating_sub(now()).min(5000));
        let cancel = Cancel(Arc::default());
        let take = cancel.0.clone();
        let state = self.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.workers.spawn(async move {
            let task = state.run_command(r, command, take, send_by, until);
            tokio::select! {
                biased;
                _ = state.abort.cancelled() => {}
                outcome = task => { let _ = tx.send(outcome); }
            }
        });
        match rx.await {
            Ok(Ok(execution)) => {
                reply.execution_id = execution.id.unwrap_or_default();
                if execution.timed_out {
                    reply.stage = ExecStage::TimedOut as i32;
                    reply.error = "timeout".into();
                } else {
                    match execution.result {
                        Ok(output) => {
                            reply.stage = ExecStage::Exited as i32;
                            reply.output = Some(CommandOutput {
                                exit_code: output.exit_code,
                                stdout: output.stdout,
                                stderr: output.stderr,
                                stdout_truncated: output.stdout_truncated,
                                stderr_truncated: output.stderr_truncated,
                                error_message: output.error_message.map(|mut s| {
                                    let mut end = s.len().min(65536);
                                    while !s.is_char_boundary(end) {
                                        end -= 1;
                                    }
                                    s.truncate(end);
                                    s
                                }),
                            });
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
        &self,
        r: ExecRequest,
        command: Command,
        take: Arc<AtomicBool>,
        send_by: Instant,
        until: Instant,
    ) -> Result<boxlite::litebox::RunExecution, &'static str> {
        let _slot = self
            .executions
            .try_acquire()
            .map_err(|_| "resource_exhausted")?;
        let _memory = self
            .output
            .try_acquire_many(command.max_output_bytes * 8 + (256 << 10))
            .map_err(|_| "resource_exhausted")?;
        let owner = self.scheduler.owner(&r.box_id);
        let access = {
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
            let access = self.activity.command(&r)?;
            if take.swap(true, Ordering::AcqRel) {
                return Err("invalid_state");
            }
            access
        };
        let instance = match timeout_at(until, self.runtime.instance(r.instance_id.clone())).await {
            Ok(Ok(bx)) if bx.id() == r.instance_id => bx,
            Ok(Err(RuntimeError::Missing)) => return Err("instance_missing"),
            Ok(_) => return Err("upstream_unavailable"),
            Err(_) => return Err("timeout"),
        };
        let mut cmd = BoxCommand::new(command.program)
            .args(command.args)
            .timeout(Duration::from_micros(command.timeout_us));
        for (key, value) in command.env {
            if key != "BOXLITE_EXECUTOR" {
                cmd = cmd.env(key, value);
            }
        }
        if let Some(dir) = command.working_dir {
            cmd = cmd.working_dir(dir);
        }
        if let Some(user) = command.user.filter(|u| !u.is_empty()) {
            cmd = cmd.user(user);
        }
        let execution = instance
            .exec(r.run_epoch, cmd, command.max_output_bytes as usize, until)
            .await;
        if execution.submitted && execution.result.is_err() {
            self.activity.require_probe(&r.box_id, r.run_epoch);
        }
        drop(access);
        Ok(execution)
    }
}

fn classify(error: BoxliteError) -> &'static str {
    match error {
        BoxliteError::InvalidArgument(_) => "invalid_argument",
        BoxliteError::InvalidState(_) => "invalid_state",
        BoxliteError::Stopped(_) => "stopped",
        BoxliteError::Unsupported(_) | BoxliteError::UnsupportedEngine => "unsupported",
        BoxliteError::Execution(_) => "execution_failed",
        BoxliteError::Database(_) => "database_error",
        BoxliteError::Engine(_) => "engine_unavailable",
        BoxliteError::Network(_) => "network_unavailable",
        BoxliteError::Portal(_)
        | BoxliteError::Rpc(_)
        | BoxliteError::RpcTransport(_)
        | BoxliteError::ResourceExhausted(_) => "upstream_unavailable",
        _ => "internal",
    }
}
