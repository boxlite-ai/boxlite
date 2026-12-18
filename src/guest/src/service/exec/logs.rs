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

pub(crate) const LOG_SOURCE_FILTER_HEADER: &str = "x-boxlite-log-source-filter";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LogSourceFilter {
    pub(crate) main: bool,
    pub(crate) exec: bool,
}

impl Default for LogSourceFilter {
    fn default() -> Self {
        Self {
            main: true,
            exec: true,
        }
    }
}

impl LogSourceFilter {
    pub(crate) fn admits(self, main: bool) -> bool {
        if main {
            self.main
        } else {
            self.exec
        }
    }
}

struct Session {
    events: mpsc::Sender<LogEvent>,
    skipped: Arc<AtomicU64>,
    ack: oneshot::Receiver<()>,
    filter: LogSourceFilter,
}

pub(crate) struct Reader(mpsc::Sender<LogEvent>);

impl Logs {
    #[allow(clippy::result_large_err)]
    pub(super) fn subscribe(
        &self,
        mut requests: impl futures::Stream<Item = Result<LogRequest, Status>> + Send + Unpin + 'static,
        filter: LogSourceFilter,
    ) -> Result<BoxStream<'static, Result<LogEvent, Status>>, Status> {
        if !filter.main && !filter.exec {
            return Err(Status::invalid_argument(
                "at least one log source must be enabled",
            ));
        }
        let mut slot = self.0.lock().unwrap();
        match &*slot {
            State::Active(s) if !s.events.is_closed() => {
                return Err(Status::already_exists("log observer already connected"));
            }
            State::Finishing(_) => {
                return Err(Status::failed_precondition("log observer is shutting down"));
            }
            State::Idle | State::Active(_) => {}
        }
        let (events, mut rx) = mpsc::channel(32);
        let (done, ack) = oneshot::channel();
        let skipped = Arc::new(AtomicU64::new(0));
        *slot = State::Active(Session {
            events,
            skipped: skipped.clone(),
            ack,
            filter,
        });
        Ok(Box::pin(async_stream::try_stream! {
            loop {
                let next = tokio::select! {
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
                        // Closing admission drops the last sender once every reader has finished.
                        yield LogEvent { event: Some(Event::Drained(true)), ..Default::default() };
                        if matches!(
                            requests.next().await,
                            Some(Ok(LogRequest {
                                acknowledge: true,
                                ..
                            }))
                        ) {
                            let _ = done.send(());
                        }
                        break;
                    }
                }
            }
        }))
    }

    pub(crate) fn reader(
        &self,
        tty: bool,
        workload: Option<&SshWorkload>,
        is_main: bool,
    ) -> Option<Reader> {
        if tty || !matches!(workload, None | Some(SshWorkload::Exec { .. })) {
            return None;
        }
        let slot = self.0.lock().unwrap();
        let State::Active(session) = &*slot else {
            return None;
        };
        if session.events.is_closed() || !session.filter.admits(is_main) {
            return None;
        }
        // One sender belongs to the session and one to each active reader.
        const MAX_READERS: usize = 64;
        if session.events.strong_count() > MAX_READERS {
            session.skipped.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        Some(Reader(session.events.clone()))
    }

    pub(crate) fn active(&self) -> bool {
        matches!(&*self.0.lock().unwrap(), State::Active(s) if !s.events.is_closed())
    }

    pub(crate) async fn finish(&self) {
        enum Action {
            None,
            Wait(watch::Receiver<bool>),
            Lead {
                events: mpsc::Sender<LogEvent>,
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
                State::Active(Session { events, ack, .. }) => {
                    let (done, rx) = watch::channel(false);
                    *slot = State::Finishing(rx);
                    Action::Lead { events, ack, done }
                }
            }
        };
        match action {
            Action::None => {}
            Action::Wait(mut rx) => {
                let _ = rx.wait_for(|done| *done).await;
            }
            Action::Lead { events, ack, done } => {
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
        self.follow_with_grace(state, execution_id, main, started, EXIT_OUTPUT_GRACE);
    }

    pub(super) fn follow_with_grace(
        self,
        state: ExecutionState,
        execution_id: String,
        main: bool,
        started: Instant,
        grace_period: Duration,
    ) {
        tokio::spawn(async move {
            let frame = |event| LogEvent {
                execution_id: execution_id.clone(),
                main,
                event: Some(event),
            };
            let mut stream = state.log_stream().await;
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
                    _ = self.0.closed() => return,
                    res = &mut exit, if exit_result.is_none() => {
                        exit_result = Some(res);
                        if !output_done {
                            grace = Some(Box::pin(tokio::time::sleep(grace_period)));
                        }
                    }
                    item = stream.next(), if !output_done => match item {
                        Some(Ok(chunk)) => {
                            if self.0.send(frame(Event::Output(chunk))).await.is_err() {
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
                            .0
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
