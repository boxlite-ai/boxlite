//! Opt-in process output for one local VM run.
#[cfg(any(test, feature = "runner-internal"))]
use super::{LiteBox, box_impl::BoxImpl};
use crate::portal::GuestSession;
use boxlite_shared::{BoxliteError, BoxliteResult, ExecutionClient, LogRequest};
use parking_lot::Mutex;
use std::collections::VecDeque;
#[cfg(any(test, feature = "runner-internal"))]
use std::fmt;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Notify, mpsc};
use tokio_stream::wrappers::ReceiverStream;

#[cfg(any(test, feature = "runner-internal"))]
#[doc(hidden)]
pub use boxlite_shared::{
    LogEvent, LogExit, exec_output::Event as LogOutput, log_event::Event as LogRecord,
};
#[cfg(not(any(test, feature = "runner-internal")))]
use boxlite_shared::{LogEvent, exec_output::Event as LogOutput, log_event::Event as LogRecord};

/// Soft cap on buffered host frames before evicting the oldest data frame.
const HOST_QUEUE_CAPACITY: usize = 64;
/// Hard cap even when all buffered frames are terminal/control events.
const HOST_QUEUE_HARD_LIMIT: usize = 256;
/// Upper bound on a single gRPC log frame decoded from an untrusted guest (normal reads are 1 KiB).
const HOST_MAX_FRAME_BYTES: usize = 64 * 1024;
/// Upper bound on total buffered bytes in the host queue across all frames.
const HOST_QUEUE_MAX_BYTES: usize = 2 * 1024 * 1024;
/// Outbound client stream holds at most two protocol messages: open and final ACK.
const LOG_REQUEST_CHANNEL_CAPACITY: usize = 2;
/// Bounded setup budget so an unresponsive or older guest cannot stall boot.
const SUBSCRIBE_OPEN_TIMEOUT: Duration = Duration::from_secs(2);
/// Bounded wait after sending ACK so the peer can consume it before stream close.
const DRAIN_ACK_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

struct QueueState {
    items: VecDeque<BoxliteResult<LogEvent>>,
    buffered_bytes: usize,
    dropped_control_frames: u64,
    receiver_closed: bool,
    sender_closed: bool,
    closed_explicitly: bool,
}

struct QueueInner {
    state: Mutex<QueueState>,
    item_ready: Notify,
    receiver_gone: Notify,
}

/// Frames in guest delivery order. An error indicates incomplete collection.
#[cfg(any(test, feature = "runner-internal"))]
#[doc(hidden)]
pub struct RuntimeLogs {
    inner: Arc<QueueInner>,
}

#[cfg(any(test, feature = "runner-internal"))]
impl fmt::Debug for RuntimeLogs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.inner.state.lock();
        f.debug_struct("RuntimeLogs")
            .field("buffered_frames", &state.items.len())
            .field("buffered_bytes", &state.buffered_bytes)
            .field("sender_closed", &state.sender_closed)
            .finish()
    }
}

pub(crate) struct LogSender {
    inner: Arc<QueueInner>,
}

#[cfg(any(test, feature = "runner-internal"))]
pub(crate) fn channel() -> (LogSender, RuntimeLogs) {
    let inner = Arc::new(QueueInner {
        state: Mutex::new(QueueState {
            items: VecDeque::with_capacity(HOST_QUEUE_CAPACITY),
            buffered_bytes: 0,
            dropped_control_frames: 0,
            receiver_closed: false,
            sender_closed: false,
            closed_explicitly: false,
        }),
        item_ready: Notify::new(),
        receiver_gone: Notify::new(),
    });
    (
        LogSender {
            inner: Arc::clone(&inner),
        },
        RuntimeLogs { inner },
    )
}

#[cfg(any(test, feature = "runner-internal"))]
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
                    state.buffered_bytes = state.buffered_bytes.saturating_sub(item_bytes(&item));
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

#[cfg(any(test, feature = "runner-internal"))]
impl Drop for RuntimeLogs {
    fn drop(&mut self) {
        let mut state = self.inner.state.lock();
        state.receiver_closed = true;
        state.items.clear();
        state.buffered_bytes = 0;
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

    /// Close cleanly after the guest finishes draining (or on explicit disarm).
    pub(crate) fn finish(self) {
        let mut state = self.inner.state.lock();
        state.closed_explicitly = true;
        state.sender_closed = true;
        drop(state);
        self.inner.item_ready.notify_one();
    }

    /// Record a terminal error and close atomically so `Drop` never emits a duplicate error.
    pub(crate) fn fail(self, error: BoxliteError) {
        let mut state = self.inner.state.lock();
        if !state.receiver_closed {
            state.items.push_back(Err(error));
        }
        state.closed_explicitly = true;
        state.sender_closed = true;
        drop(state);
        self.inner.item_ready.notify_one();
    }

    /// Enqueue a validated guest frame without blocking gRPC reads, dropping the oldest data
    /// frame when full. If non-data control frames exceed the hard cap or byte budget, evict
    /// the oldest buffered frame and record the loss so the next `recv()` surfaces an error.
    pub(crate) fn push(&self, frame: LogEvent) -> bool {
        let item = Ok(frame);
        let incoming_bytes = item_bytes(&item);
        let mut state = self.inner.state.lock();
        if state.receiver_closed {
            return false;
        }

        if incoming_bytes > HOST_QUEUE_MAX_BYTES {
            if !is_droppable_data(&item) {
                state.dropped_control_frames = state.dropped_control_frames.saturating_add(1);
                drop(state);
                self.inner.item_ready.notify_one();
            }
            return true;
        }

        // First evict oldest droppable data frames to make room under soft count and byte caps.
        while state.items.len() >= HOST_QUEUE_CAPACITY
            || state.buffered_bytes.saturating_add(incoming_bytes) > HOST_QUEUE_MAX_BYTES
        {
            if let Some(idx) = state.items.iter().position(is_droppable_data) {
                if let Some(removed) = state.items.remove(idx) {
                    state.buffered_bytes =
                        state.buffered_bytes.saturating_sub(item_bytes(&removed));
                }
            } else {
                break;
            }
        }

        if state.items.len() >= HOST_QUEUE_CAPACITY
            || state.buffered_bytes.saturating_add(incoming_bytes) > HOST_QUEUE_MAX_BYTES
        {
            if is_droppable_data(&item) {
                return true;
            }
            while state.items.len() >= HOST_QUEUE_HARD_LIMIT
                || state.buffered_bytes.saturating_add(incoming_bytes) > HOST_QUEUE_MAX_BYTES
            {
                if let Some(idx) = state.items.iter().position(Result::is_ok) {
                    if let Some(removed) = state.items.remove(idx) {
                        state.buffered_bytes =
                            state.buffered_bytes.saturating_sub(item_bytes(&removed));
                    }
                    state.dropped_control_frames = state.dropped_control_frames.saturating_add(1);
                } else {
                    state.dropped_control_frames = state.dropped_control_frames.saturating_add(1);
                    drop(state);
                    self.inner.item_ready.notify_one();
                    return true;
                }
            }
        }

        state.buffered_bytes = state.buffered_bytes.saturating_add(incoming_bytes);
        state.items.push_back(item);
        drop(state);
        self.inner.item_ready.notify_one();
        true
    }
}

impl Drop for LogSender {
    fn drop(&mut self) {
        let mut state = self.inner.state.lock();
        if !state.receiver_closed && !state.closed_explicitly {
            state.items.push_back(Err(BoxliteError::Internal(
                "runtime log collection ended before drain".into(),
            )));
        }
        state.sender_closed = true;
        drop(state);
        self.inner.item_ready.notify_one();
    }
}

fn validate_frame(frame: &LogEvent) -> Result<(), &'static str> {
    match &frame.event {
        Some(LogRecord::Output(output)) => match &output.event {
            Some(LogOutput::Stdout(s)) => {
                if s.total_bytes.is_some() && !s.data.is_empty() {
                    return Err("stdout end frame carried non-empty data");
                }
                Ok(())
            }
            Some(LogOutput::Stderr(s)) => {
                if s.total_bytes.is_some() && !s.data.is_empty() {
                    return Err("stderr end frame carried non-empty data");
                }
                Ok(())
            }
            None => Err("output frame missing event payload"),
        },
        Some(LogRecord::Exit(_)) | Some(LogRecord::Skipped(_)) => Ok(()),
        Some(LogRecord::Drained(_)) => Err("unexpected non-terminal drained frame"),
        None => Err("log frame missing event payload"),
    }
}

fn item_bytes(item: &BoxliteResult<LogEvent>) -> usize {
    let Ok(frame) = item else {
        return 0;
    };
    let payload = match &frame.event {
        Some(LogRecord::Output(output)) => match &output.event {
            Some(LogOutput::Stdout(s)) => s.data.len(),
            Some(LogOutput::Stderr(s)) => s.data.len(),
            _ => 0,
        },
        _ => 0,
    };
    frame.execution_id.len().saturating_add(payload)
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

#[cfg(any(test, feature = "runner-internal"))]
impl LiteBox {
    /// Arm one non-terminal output receiver before the next local boot on this handle.
    /// Disabled by default. Dropping the receiver ends collection.
    #[doc(hidden)]
    pub async fn configure_runtime_logs(
        &self,
        runtime_logs_enabled: bool,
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
                if !runtime_logs_enabled {
                    if let Some(sender) = pending.take() {
                        sender.finish();
                    }
                    return Ok(None);
                }
                if pending.as_ref().is_some_and(|sender| !sender.is_closed()) {
                    return Err(BoxliteError::InvalidState(
                        "runtime logs already configured".into(),
                    ));
                }
                let (tx, rx) = channel();
                *pending = Some(tx);
                Ok(Some(rx))
            })
            .await
    }
}

/// Registration precedes Bootstrap on cold boot (`replace = false`), or replaces any stale
/// pre-checkpoint observer after a memory restore (`replace = true`).
/// Transport shutdown, independent of the ordinary stop token, owns the reader.
pub(crate) async fn subscribe(session: &GuestSession, tx: LogSender, replace: bool) {
    let (requests, rx) = mpsc::channel(LOG_REQUEST_CHANNEL_CAPACITY);
    let open = async {
        let mut client = ExecutionClient::new(session.log_channel().await?)
            .max_decoding_message_size(HOST_MAX_FRAME_BYTES);
        requests
            .try_send(LogRequest {
                acknowledge: false,
                replace,
            })
            .expect("empty request stream");
        client
            .subscribe_logs(ReceiverStream::new(rx))
            .await
            .map(|r| r.into_inner())
            .map_err(|status| {
                if status.code() == tonic::Code::Unimplemented {
                    BoxliteError::Unsupported("guest lacks runtime logs".into())
                } else {
                    status.into()
                }
            })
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
            tx.fail(error);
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
                            replace: false,
                        })
                        .await;
                    // Keep the request stream alive until the peer consumes the ACK.
                    let _ = tokio::time::timeout(DRAIN_ACK_WAIT_TIMEOUT, stream.message()).await;
                    tx.finish();
                    return;
                }
                Ok(Some(frame)) => {
                    if let Err(reason) = validate_frame(&frame) {
                        tx.fail(BoxliteError::Internal(format!(
                            "invalid runtime log frame from guest: {reason}"
                        )));
                        return;
                    }
                    if !tx.push(frame) {
                        return;
                    }
                }
                Ok(None) => {
                    tx.fail(BoxliteError::Internal(
                        "guest closed before log drain".into(),
                    ));
                    return;
                }
                Err(status) => {
                    tx.fail(status.into());
                    return;
                }
            }
        }
    });
}

#[cfg(test)]
#[path = "tests/logs.rs"]
mod tests;
