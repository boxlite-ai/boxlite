//! One observer per VM run. Only the independent cursors can wait on transport.
use super::state::ExecutionState;
use crate::service::ssh::SshWorkload;
use boxlite_shared::{log_event::Event, LogEvent, LogExit, LogRequest};
use futures::{stream::BoxStream, StreamExt};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, watch};
use tonic::Status;

#[cfg(test)]
#[path = "tests/logs.rs"]
mod tests;

#[derive(Clone, Default)]
pub(crate) struct Logs(Arc<Mutex<State>>);

#[derive(Default)]
enum State {
    #[default]
    Idle,
    Active(Session),
    Finishing(watch::Receiver<bool>),
}

struct Session {
    events: mpsc::Sender<LogEvent>,
    cancel: watch::Sender<bool>,
    skipped: Arc<AtomicU64>,
    ack: oneshot::Receiver<()>,
}

pub(crate) struct Reader {
    events: mpsc::Sender<LogEvent>,
    cancel: watch::Receiver<bool>,
}

pub(crate) fn is_workload_log_eligible(tty: bool, workload: Option<&SshWorkload>) -> bool {
    !tty && matches!(workload, None | Some(SshWorkload::Exec { .. }))
}

async fn wait_cancelled(rx: &mut watch::Receiver<bool>) -> Result<(), watch::error::RecvError> {
    rx.wait_for(|cancelled| *cancelled).await.map(|_| ())
}

impl Logs {
    #[cfg(test)]
    #[allow(clippy::result_large_err)]
    pub(super) fn subscribe(
        &self,
        requests: impl futures::Stream<Item = Result<LogRequest, Status>> + Send + Unpin + 'static,
    ) -> Result<BoxStream<'static, Result<LogEvent, Status>>, Status> {
        self.subscribe_with_mode(requests, false)
    }

    #[allow(clippy::result_large_err)]
    pub(super) fn subscribe_with_mode(
        &self,
        mut requests: impl futures::Stream<Item = Result<LogRequest, Status>> + Send + Unpin + 'static,
        replace: bool,
    ) -> Result<BoxStream<'static, Result<LogEvent, Status>>, Status> {
        let mut slot = self.0.lock().unwrap();
        match &*slot {
            State::Active(s) if !s.events.is_closed() => {
                if !replace {
                    return Err(Status::already_exists("log observer already connected"));
                }
                let _ = s.cancel.send(true);
            }
            State::Finishing(_) => {
                return Err(Status::failed_precondition("log observer is shutting down"));
            }
            State::Idle | State::Active(_) => {}
        }
        let (events, mut rx) = mpsc::channel(32);
        let (cancel, mut cancel_rx) = watch::channel(false);
        let (done, ack) = oneshot::channel();
        let skipped = Arc::new(AtomicU64::new(0));
        *slot = State::Active(Session {
            events,
            cancel,
            skipped: skipped.clone(),
            ack,
        });
        Ok(Box::pin(async_stream::try_stream! {
            loop {
                let next = tokio::select! {
                    Ok(()) = wait_cancelled(&mut cancel_rx) => break,
                    event = rx.recv() => event,
                    _ = requests.next() => break,
                };
                let lost = skipped.swap(0, Ordering::Relaxed);
                if lost != 0 {
                    yield LogEvent { event: Some(Event::Skipped(lost)), ..Default::default() };
                }
                match next {
                    Some(event) => yield event,
                    None => {
                        if *cancel_rx.borrow() {
                            break;
                        }
                        // Closing admission drops the last sender once every reader has finished.
                        yield LogEvent { event: Some(Event::Drained(true)), ..Default::default() };
                        if matches!(
                            requests.next().await,
                            Some(Ok(LogRequest { acknowledge: true, .. }))
                        ) {
                            let _ = done.send(());
                        }
                        break;
                    }
                }
            }
        }))
    }

    #[cfg(test)]
    pub(crate) fn reader(&self, tty: bool, workload: Option<&SshWorkload>) -> Option<Reader> {
        if !is_workload_log_eligible(tty, workload) {
            return None;
        }
        self.acquire_reader()
    }

    pub(crate) fn acquire_reader(&self) -> Option<Reader> {
        let slot = self.0.lock().unwrap();
        let State::Active(session) = &*slot else {
            return None;
        };
        if session.events.is_closed() || *session.cancel.borrow() {
            return None;
        }
        // One sender belongs to the session and one to each active reader.
        const MAX_READERS: usize = 64;
        if session.events.strong_count() > MAX_READERS {
            session.skipped.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        Some(Reader {
            events: session.events.clone(),
            cancel: session.cancel.subscribe(),
        })
    }

    pub(crate) fn active(&self) -> bool {
        matches!(&*self.0.lock().unwrap(), State::Active(s) if !s.events.is_closed() && !*s.cancel.borrow())
    }

    pub(crate) async fn finish(&self) {
        enum Action {
            None,
            Wait(watch::Receiver<bool>),
            Lead {
                events: mpsc::Sender<LogEvent>,
                _cancel: watch::Sender<bool>,
                ack: oneshot::Receiver<()>,
                done: watch::Sender<bool>,
            },
        }
        let action = {
            let mut slot = self.0.lock().unwrap();
            match std::mem::replace(&mut *slot, State::Idle) {
                State::Idle => Action::None,
                State::Finishing(rx) => {
                    *slot = State::Finishing(rx.clone());
                    Action::Wait(rx)
                }
                State::Active(Session {
                    events,
                    cancel,
                    ack,
                    ..
                }) => {
                    let (done, rx) = watch::channel(false);
                    *slot = State::Finishing(rx);
                    Action::Lead {
                        events,
                        _cancel: cancel,
                        ack,
                        done,
                    }
                }
            }
        };
        match action {
            Action::None => {}
            Action::Wait(mut rx) => {
                let _ = rx.wait_for(|done| *done).await;
            }
            Action::Lead {
                events,
                _cancel,
                ack,
                done,
            } => {
                drop(events);
                if !matches!(
                    tokio::time::timeout(Duration::from_secs(2), ack).await,
                    Ok(Ok(()))
                ) {
                    tracing::warn!("runtime log handoff incomplete at shutdown");
                }
                let _ = done.send(true);
            }
        }
    }
}

const EXIT_OUTPUT_GRACE: Duration = Duration::from_millis(500);

impl Reader {
    pub(crate) fn follow(
        self,
        state: ExecutionState,
        execution_id: String,
        main: bool,
        started: Instant,
    ) {
        self.follow_inner(state, execution_id, main, started, EXIT_OUTPUT_GRACE, false);
    }

    pub(crate) fn follow_from_tail(
        self,
        state: ExecutionState,
        execution_id: String,
        main: bool,
        started: Instant,
    ) {
        self.follow_inner(state, execution_id, main, started, EXIT_OUTPUT_GRACE, true);
    }

    #[cfg(test)]
    pub(super) fn follow_with_grace(
        self,
        state: ExecutionState,
        execution_id: String,
        main: bool,
        started: Instant,
        grace_period: Duration,
    ) {
        self.follow_inner(state, execution_id, main, started, grace_period, false);
    }

    fn follow_inner(
        mut self,
        state: ExecutionState,
        execution_id: String,
        main: bool,
        started: Instant,
        grace_period: Duration,
        from_tail: bool,
    ) {
        tokio::spawn(async move {
            if *self.cancel.borrow() {
                return;
            }
            let frame = |event| LogEvent {
                execution_id: execution_id.clone(),
                main,
                event: Some(event),
            };
            let mut stream = if from_tail {
                state.log_stream_from_tail().await
            } else {
                state.log_stream().await
            };
            let exit = async {
                let code = state.wait_process().await.shell_code();
                (code, started.elapsed().as_millis() as u64)
            };
            tokio::pin!(exit);
            let mut exit_result = None;
            let mut output_done = false;
            let mut output_failed = false;
            let mut grace: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;

            loop {
                tokio::select! {
                    Ok(()) = wait_cancelled(&mut self.cancel) => return,
                    _ = self.events.closed() => return,
                    res = &mut exit, if exit_result.is_none() => {
                        exit_result = Some(res);
                        if !output_done {
                            grace = Some(Box::pin(tokio::time::sleep(grace_period)));
                        }
                    }
                    item = stream.next(), if !output_done => match item {
                        Some(Ok(chunk)) => {
                            if self.events.send(frame(Event::Output(chunk))).await.is_err() {
                                return;
                            }
                            tokio::task::yield_now().await;
                        }
                        Some(Err(_)) => {
                            output_failed = true;
                            output_done = true;
                            grace = None;
                        }
                        None => {
                            output_done = true;
                            grace = None;
                        }
                    },
                    _ = async { grace.as_mut().expect("grace armed").await }, if grace.is_some() => {
                        grace = None;
                        // Stop waiting if a descendant keeps a pipe open after process exit;
                        // if both pipes already hit EOF, finish draining buffered ring chunks.
                        if !state.output_finished().await {
                            output_failed = true;
                            output_done = true;
                        }
                    }
                }
                if output_done {
                    if let Some((exit_code, duration_ms)) = exit_result {
                        let _ = self
                            .events
                            .send(frame(Event::Exit(LogExit {
                                exit_code,
                                duration_ms,
                                output_failed,
                            })))
                            .await;
                        return;
                    }
                }
            }
        });
    }
}
