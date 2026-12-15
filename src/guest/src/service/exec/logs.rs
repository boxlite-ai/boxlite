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
use tokio::sync::{mpsc, oneshot};
use tonic::Status;

#[cfg(test)]
#[path = "tests/logs.rs"]
mod tests;

#[derive(Clone, Default)]
pub(crate) struct Logs(Arc<Mutex<Option<Session>>>);

struct Session {
    events: mpsc::Sender<LogEvent>,
    skipped: Arc<AtomicU64>,
    ack: oneshot::Receiver<()>,
}

pub(crate) struct Reader(mpsc::Sender<LogEvent>);

impl Logs {
    #[allow(clippy::result_large_err)]
    pub(super) fn subscribe(
        &self,
        mut requests: impl futures::Stream<Item = Result<LogRequest, Status>> + Send + Unpin + 'static,
    ) -> Result<BoxStream<'static, Result<LogEvent, Status>>, Status> {
        let mut slot = self.0.lock().unwrap();
        if slot.as_ref().is_some_and(|s| !s.events.is_closed()) {
            return Err(Status::already_exists("log observer already connected"));
        }
        let (events, mut rx) = mpsc::channel(8);
        let (done, ack) = oneshot::channel();
        let skipped = Arc::new(AtomicU64::new(0));
        *slot = Some(Session {
            events,
            skipped: skipped.clone(),
            ack,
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
                        if matches!(requests.next().await, Some(Ok(LogRequest { acknowledge: true }))) {
                            let _ = done.send(());
                        }
                        break;
                    }
                }
            }
        }))
    }

    pub(crate) fn reader(&self, tty: bool, workload: Option<&SshWorkload>) -> Option<Reader> {
        if tty || !matches!(workload, None | Some(SshWorkload::Exec { .. })) {
            return None;
        }
        let slot = self.0.lock().unwrap();
        let session = slot.as_ref().filter(|s| !s.events.is_closed())?;
        // One sender belongs to the session and one to each active reader.
        const MAX_READERS: usize = 64;
        if session.events.strong_count() > MAX_READERS {
            session.skipped.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        Some(Reader(session.events.clone()))
    }

    pub(crate) fn active(&self) -> bool {
        self.0
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|s| !s.events.is_closed())
    }

    pub(crate) async fn finish(&self) {
        let session = self.0.lock().unwrap().take();
        if let Some(Session { events, ack, .. }) = session {
            drop(events);
            if !matches!(
                tokio::time::timeout(Duration::from_secs(2), ack).await,
                Ok(Ok(()))
            ) {
                tracing::warn!("runtime log handoff incomplete at shutdown");
            }
        }
    }
}

impl Reader {
    pub(crate) fn follow(
        self,
        state: ExecutionState,
        execution_id: String,
        main: bool,
        started: Instant,
    ) {
        tokio::spawn(async move {
            let frame = |event| LogEvent {
                execution_id: execution_id.clone(),
                main,
                event: Some(event),
            };
            let output = async {
                let mut stream = state.log_stream().await;
                while let Some(item) = stream.next().await {
                    let Ok(chunk) = item else { return true };
                    if self.0.send(frame(Event::Output(chunk))).await.is_err() {
                        return true;
                    }
                }
                false
            };
            // A descendant may keep a pipe open after the process exits.
            let exit = async {
                let code = state.wait_process().await.shell_code();
                (code, started.elapsed().as_millis() as u64)
            };
            tokio::select! {
                _ = self.0.closed() => {}
                result = async { tokio::join!(exit, output) } => {
                    let ((exit_code, duration_ms), output_failed) = result;
                    let _ = self.0.send(frame(Event::Exit(LogExit { exit_code, duration_ms, output_failed }))).await;
                }
            }
        });
    }
}
