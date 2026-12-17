//! Opt-in process output for one local VM run.
use super::{LiteBox, box_impl::BoxImpl};
use crate::portal::GuestSession;
use boxlite_shared::{BoxliteError, BoxliteResult, ExecutionClient, LogRequest};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Notify, mpsc};
use tokio_stream::wrappers::ReceiverStream;

pub use boxlite_shared::{
    LogEvent, LogExit, exec_output::Event as LogOutput, log_event::Event as LogRecord,
};

/// Soft cap on buffered host frames before evicting the oldest data frame.
const HOST_QUEUE_CAPACITY: usize = 64;
/// Hard cap even when all buffered frames are terminal/control events.
const HOST_QUEUE_HARD_LIMIT: usize = 256;
/// Outbound client stream holds at most two protocol messages: open and final ACK.
const LOG_REQUEST_CHANNEL_CAPACITY: usize = 2;
/// Bounded setup budget so an unresponsive or older guest cannot stall boot.
const SUBSCRIBE_OPEN_TIMEOUT: Duration = Duration::from_secs(2);
/// Bounded wait after sending ACK so the peer can consume it before stream close.
const DRAIN_ACK_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

struct QueueState {
    items: VecDeque<BoxliteResult<LogEvent>>,
    dropped_control_frames: u64,
    receiver_closed: bool,
    sender_closed: bool,
    clean_close: bool,
}

struct QueueInner {
    state: Mutex<QueueState>,
    item_ready: Notify,
    receiver_gone: Notify,
}

/// Frames in guest delivery order. An error indicates incomplete collection.
pub struct RuntimeLogs {
    inner: Arc<QueueInner>,
}

/// Response metadata header emitted by guests that enforce `LogRequest` source filters.
pub const LOG_SOURCE_FILTER_HEADER: &str = "x-boxlite-log-source-filter";

/// Which non-terminal log sources are authorized for one local VM run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuntimeLogSources {
    pub main: bool,
    pub exec: bool,
}

impl RuntimeLogSources {
    pub const ALL: Self = Self {
        main: true,
        exec: true,
    };
    pub const NONE: Self = Self {
        main: false,
        exec: false,
    };

    pub const fn any(self) -> bool {
        self.main || self.exec
    }

    pub const fn is_partial(self) -> bool {
        self.main != self.exec
    }

    pub const fn admits(self, main: bool) -> bool {
        if main { self.main } else { self.exec }
    }
}

pub(crate) struct LogSender {
    inner: Arc<QueueInner>,
    sources: RuntimeLogSources,
}

#[cfg(test)]
pub(crate) fn channel() -> (LogSender, RuntimeLogs) {
    channel_with_sources(RuntimeLogSources::ALL)
}

pub(crate) fn channel_with_sources(sources: RuntimeLogSources) -> (LogSender, RuntimeLogs) {
    let inner = Arc::new(QueueInner {
        state: Mutex::new(QueueState {
            items: VecDeque::with_capacity(HOST_QUEUE_CAPACITY),
            dropped_control_frames: 0,
            receiver_closed: false,
            sender_closed: false,
            clean_close: false,
        }),
        item_ready: Notify::new(),
        receiver_gone: Notify::new(),
    });
    (
        LogSender {
            inner: Arc::clone(&inner),
            sources,
        },
        RuntimeLogs { inner },
    )
}

impl RuntimeLogs {
    /// Receive the next log event, or `None` after the guest finishes draining.
    pub async fn recv(&mut self) -> Option<BoxliteResult<LogEvent>> {
        loop {
            {
                let mut state = self.inner.state.lock();
                if state.dropped_control_frames > 0 {
                    let dropped = std::mem::take(&mut state.dropped_control_frames);
                    return Some(Err(BoxliteError::Internal(format!(
                        "runtime log host queue dropped {dropped} control frames"
                    ))));
                }
                if let Some(item) = state.items.pop_front() {
                    return Some(item);
                }
                if state.sender_closed {
                    return None;
                }
            }
            self.inner.item_ready.notified().await;
        }
    }
}

impl Drop for RuntimeLogs {
    fn drop(&mut self) {
        let mut state = self.inner.state.lock();
        state.receiver_closed = true;
        state.items.clear();
        drop(state);
        self.inner.receiver_gone.notify_one();
    }
}

impl LogSender {
    pub(crate) fn is_closed(&self) -> bool {
        self.inner.state.lock().receiver_closed
    }

    async fn closed(&self) {
        loop {
            if self.is_closed() {
                return;
            }
            self.inner.receiver_gone.notified().await;
        }
    }

    pub(crate) fn mark_clean_close(&self) {
        self.inner.state.lock().clean_close = true;
    }

    /// Enqueue without blocking gRPC reads, dropping the oldest data frame when full.
    /// If non-data control frames exceed the hard cap, evict the oldest non-error frame
    /// and record the loss so the next `recv()` surfaces an incomplete-collection error.
    fn push(&self, item: BoxliteResult<LogEvent>) -> bool {
        let mut state = self.inner.state.lock();
        if state.receiver_closed {
            return false;
        }
        if state.items.len() >= HOST_QUEUE_CAPACITY {
            if let Some(idx) = state.items.iter().position(is_droppable_data) {
                state.items.remove(idx);
            } else if is_droppable_data(&item) {
                return true;
            } else if state.items.len() >= HOST_QUEUE_HARD_LIMIT {
                if let Some(idx) = state.items.iter().position(Result::is_ok) {
                    state.items.remove(idx);
                    state.dropped_control_frames = state.dropped_control_frames.saturating_add(1);
                } else if item.is_ok() {
                    state.dropped_control_frames = state.dropped_control_frames.saturating_add(1);
                    drop(state);
                    self.inner.item_ready.notify_one();
                    return true;
                } else {
                    return true;
                }
            }
        }
        state.items.push_back(item);
        drop(state);
        self.inner.item_ready.notify_one();
        true
    }
}

impl Drop for LogSender {
    fn drop(&mut self) {
        let mut state = self.inner.state.lock();
        if !state.receiver_closed && !state.clean_close && !state.items.iter().any(Result::is_err) {
            state.items.push_back(Err(BoxliteError::Internal(
                "runtime log collection ended before drain".into(),
            )));
        }
        state.sender_closed = true;
        drop(state);
        self.inner.item_ready.notify_one();
    }
}

fn is_droppable_data(item: &BoxliteResult<LogEvent>) -> bool {
    matches!(
        item,
        Ok(LogEvent {
            event: Some(LogRecord::Output(output)),
            ..
        }) if matches!(
            output.event,
            Some(LogOutput::Stdout(ref s)) if s.total_bytes.is_none()
        ) || matches!(
            output.event,
            Some(LogOutput::Stderr(ref s)) if s.total_bytes.is_none()
        )
    )
}

impl LiteBox {
    /// Arm one non-terminal output receiver before the next local boot on this handle.
    /// Disabled by default. Dropping the receiver ends collection.
    pub async fn configure_runtime_logs(
        &self,
        runtime_logs_enabled: bool,
    ) -> BoxliteResult<Option<RuntimeLogs>> {
        let sources = if runtime_logs_enabled {
            RuntimeLogSources::ALL
        } else {
            RuntimeLogSources::NONE
        };
        self.configure_runtime_logs_sources(sources).await
    }

    /// Arm one non-terminal output receiver restricted to the authorized sources.
    #[doc(hidden)]
    pub async fn configure_runtime_logs_sources(
        &self,
        sources: RuntimeLogSources,
    ) -> BoxliteResult<Option<RuntimeLogs>> {
        let local = self
            .box_backend
            .clone()
            .as_any_arc()
            .downcast::<BoxImpl>()
            .map_err(|_| BoxliteError::Unsupported("runtime logs require a local box".into()))?;
        local
            .with_operation(async {
                if !local.can_configure_runtime_logs() {
                    return Err(BoxliteError::InvalidState(
                        "configure runtime logs before boot on a fresh handle".into(),
                    ));
                }
                let mut pending = local.pending_logs.lock();
                if !sources.any() {
                    if let Some(sender) = pending.take() {
                        sender.mark_clean_close();
                    }
                    return Ok(None);
                }
                if pending.as_ref().is_some_and(|sender| !sender.is_closed()) {
                    return Err(BoxliteError::InvalidState(
                        "runtime logs already configured".into(),
                    ));
                }
                let (tx, rx) = channel_with_sources(sources);
                *pending = Some(tx);
                Ok(Some(rx))
            })
            .await
    }
}

/// Registration precedes Bootstrap, which can start init in the same RPC.
/// Transport shutdown, independent of the ordinary stop token, owns the reader.
pub(crate) async fn subscribe(session: &GuestSession, tx: LogSender) {
    let sources = tx.sources;
    if !sources.any() {
        tx.mark_clean_close();
        return;
    }
    let (requests, rx) = mpsc::channel(LOG_REQUEST_CHANNEL_CAPACITY);
    let open = async {
        let mut client = ExecutionClient::new(session.log_channel().await?);
        requests
            .try_send(LogRequest {
                acknowledge: false,
                exclude_main: !sources.main,
                exclude_exec: !sources.exec,
            })
            .expect("empty request stream");
        let response = client
            .subscribe_logs(ReceiverStream::new(rx))
            .await
            .map_err(|status| {
                if status.code() == tonic::Code::Unimplemented {
                    BoxliteError::Unsupported("guest lacks runtime logs".into())
                } else {
                    status.into()
                }
            })?;
        let supports_filter = response
            .metadata()
            .get(LOG_SOURCE_FILTER_HEADER)
            .and_then(|v| v.to_str().ok())
            == Some("1");
        if sources.is_partial() && !supports_filter {
            return Err(BoxliteError::Unsupported(
                "guest lacks runtime log source filtering".into(),
            ));
        }
        Ok(response.into_inner())
    };
    let result = tokio::time::timeout(SUBSCRIBE_OPEN_TIMEOUT, open)
        .await
        .unwrap_or_else(|_| {
            Err(BoxliteError::Internal(
                "runtime log subscription timed out".into(),
            ))
        });
    let mut stream = match result {
        Ok(stream) => stream,
        Err(error) => {
            let _ = tx.push(Err(error));
            return;
        }
    };
    tokio::spawn(async move {
        loop {
            let message = tokio::select! {
                _ = tx.closed() => return,
                message = stream.message() => message,
            };
            match message {
                Ok(Some(frame)) if matches!(frame.event, Some(LogRecord::Drained(true))) => {
                    let _ = requests
                        .send(LogRequest {
                            acknowledge: true,
                            exclude_main: false,
                            exclude_exec: false,
                        })
                        .await;
                    // Keep the request stream alive until the peer consumes the ACK.
                    let _ = tokio::time::timeout(DRAIN_ACK_WAIT_TIMEOUT, stream.message()).await;
                    tx.mark_clean_close();
                    return;
                }
                Ok(Some(frame)) => {
                    // Defense in depth: never surface frames from unauthorized sources.
                    if matches!(frame.event, Some(LogRecord::Output(_) | LogRecord::Exit(_)))
                        && !sources.admits(frame.main)
                    {
                        continue;
                    }
                    if !tx.push(Ok(frame)) {
                        return;
                    }
                }
                Ok(None) => {
                    let error = BoxliteError::Internal("guest closed before log drain".into());
                    let _ = tx.push(Err(error));
                    return;
                }
                Err(status) => {
                    let _ = tx.push(Err(status.into()));
                    return;
                }
            }
        }
    });
}

#[cfg(test)]
#[path = "tests/logs.rs"]
mod tests;
