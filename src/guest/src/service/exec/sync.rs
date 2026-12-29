//! A disconnected RPC cannot drop a submitted zygote build. The worker owns
//! the reservation, exit slot and both pipes, even before the first frame.
use super::*;
use crate::container::{
    zygote::{monotonic_ms, Progress, SyncStart},
    SpawnFailure, SpawnResult,
};
use nix::sys::signal::Signal;
use process_instance::ProcessInstance;
use state::ExecutionState;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

#[expect(
    clippy::result_large_err,
    reason = "the tonic service returns Status directly"
)]
pub(super) async fn stream(
    server: &GuestServer,
    req: ExecRequest,
    budget: u64,
) -> Result<Response<<GuestServer as Execution>::ExecStreamStream>, Status> {
    let until = monotonic_ms().saturating_add(budget);
    let container = req
        .env
        .get(executor_const::ENV_VAR)
        .and_then(|value| value.strip_prefix("container="))
        .filter(|id| is_single_path_component(id))
        .ok_or_else(|| Status::invalid_argument("container required"))?;
    if req.execution_id.is_some()
        || req.tty.is_some()
        || req.program.is_empty()
        || !(1..=300_000).contains(&budget)
        || !(5_001..=305_000).contains(&req.timeout_ms)
    {
        return Err(Status::invalid_argument("invalid sync request"));
    }
    let registry = server.registry.clone();
    let permit = registry
        .sync_slot()
        .ok_or_else(|| Status::resource_exhausted("sync capacity"))?;
    let container = server
        .containers
        .lock()
        .await
        .get(container)
        .cloned()
        .ok_or_else(|| Status::failed_precondition("container unavailable"))?;
    let id = execution_id_for_request(None, false).expect("guest-assigned ID");
    let reservation = registry
        .reserve(id.clone())
        .await
        .ok_or_else(|| Status::unavailable("guest shutting down"))?;
    let (tx, mut rx) = mpsc::channel(8);
    let cancelled = CancellationToken::new();
    let cancel = cancelled.clone().drop_guard();
    let start = Arc::new(SyncStart {
        until,
        cancelled,
        progress: std::sync::Mutex::new(Progress::BeforeSpawn),
    });
    tokio::spawn(async move {
        let _slot = permit;
        let spawned_at;
        let created = {
            let container = container.lock().await;
            if start.cancelled.is_cancelled() || monotonic_ms() >= until {
                registry.release_reservation(&reservation).await;
                let _ = tx
                    .send(Err(Status::deadline_exceeded("sync start expired")))
                    .await;
                return;
            }
            let mut cmd = container
                .cmd()
                .for_sync(start.clone())
                .program(&req.program)
                .args(&req.args)
                .envs(req.env.iter());
            if !req.workdir.is_empty() {
                cmd = cmd.current_dir(&req.workdir);
            }
            if let Some(user) = req.user.filter(|s| !s.is_empty()) {
                cmd = cmd.with_user(user);
            }
            spawned_at = Instant::now();
            cmd.spawn_build().await
        };
        let (state, pid, process) = match created {
            Ok(SpawnResult::Ready(mut child)) => {
                child.close_stdin();
                let pid = child.pid();
                let exit = reaper().register(pid, spawned_at).await;
                let process = ProcessInstance::capture(pid).filter(|_| !exit.has_exited());
                (
                    ExecutionState::new_with_init_health(child, container, exit, process),
                    pid.as_raw() as u32,
                    process,
                )
            }
            Ok(SpawnResult::PtyPending(_)) => unreachable!("no tty"),
            Err(SpawnFailure::Rejected(rejection)) => {
                (ExecutionState::rejected(rejection, false).await, 0, None)
            }
            Err(SpawnFailure::Failed(error)) => {
                let progress = *start.progress.lock().unwrap();
                let response = match progress {
                    Progress::BeforeSpawn => spawn_failure_response(&id, error),
                    Progress::Child {
                        may_have_run: false,
                        ..
                    } => spawn_error(&id, "tenant setup failed".into()),
                    _ => error_response(id.clone(), "outcome_unknown", "launch not confirmed"),
                };
                let _ = tx
                    .send(Ok(exec_stream_frame(ExecStreamEvent::Started(response))))
                    .await;
                match progress {
                    Progress::BeforeSpawn => {}
                    Progress::Child { pid, .. } => {
                        let exit = reaper().register(pid, spawned_at).await;
                        {
                            // The zygote uses CLONE_PARENT. Until this slot
                            // settles, only our reaper can free the child's PID.
                            let _fence = crate::reaper::reap_fence();
                            if !exit.has_exited() {
                                let _ = nix::sys::signal::kill(pid, Signal::SIGKILL);
                            }
                        }
                        exit.get().await;
                        reaper().release_slot(&exit);
                    }
                    Progress::Submitted => {
                        // No PID to signal. Keep one bounded slot busy until VM shutdown.
                        warn!(execution_id = %id, "lost sync creation acknowledgement");
                        _slot.forget();
                        return;
                    }
                }
                registry.release_reservation(&reservation).await;
                return;
            }
        };
        let at = now_ms();
        let state = state.with_metadata(boxlite_shared::ExecutionInfo {
            execution_id: id.clone(),
            started_at: at,
            ..Default::default()
        });
        let fallback = Duration::from_millis(req.timeout_ms);
        let deadline = tokio::time::Instant::now() + fallback;
        if pid != 0 {
            state
                .set_timeout_task(timeout::start_timeout_watcher(
                    timeout::TimeoutTarget::new(process),
                    id.clone(),
                    fallback,
                ))
                .await;
        }
        let published = registry.publish(&reservation, state.clone()).await;
        if !published || monotonic_ms() >= until {
            let _ = state.signal_owned_process_if_current(Signal::SIGKILL).await;
        }
        // Do not run the normal retention observer. Even an instant command
        // must transfer its buffered output before releasing the registry entry.
        let started = ExecResponse {
            execution_id: id.clone(),
            pid,
            started_at_ms: at,
            error: None,
        };
        if published {
            let deliver = async {
                let output = state.attach(&id).await;
                let frames = execution_frames(started, output, async {
                    Ok(state.wait_exit(&id).await.into())
                });
                tokio::pin!(frames);
                while let Some(frame) = frames.next().await {
                    if tx.send(frame).await.is_err() {
                        break;
                    }
                }
            };
            tokio::select! {
                _ = start.cancelled.cancelled() => {}
                _ = tokio::time::timeout_at(deadline, deliver) => {}
            }
        }
        drop(tx);
        state.expire_output().await;
        state.wait_process().await;
        if published {
            registry.release_ephemeral(&id).await;
        } else {
            state.release_resources().await;
        }
    });
    Ok(Response::new(Box::pin(async_stream::stream! {
        let _cancel = cancel;
        while let Some(frame) = rx.recv().await { yield frame; }
    })))
}

fn reaper() -> &'static crate::reaper::Reaper {
    crate::reaper::REAPER
        .get()
        .expect("reaper installed at startup")
}
