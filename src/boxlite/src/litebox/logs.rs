//! Opt-in process output for one local VM run.
use super::{BoxStatus, LiteBox, box_impl::BoxImpl};
use crate::portal::GuestSession;
use boxlite_shared::{BoxliteError, BoxliteResult, ExecutionClient, LogRequest};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

pub use boxlite_shared::{
    LogEvent, LogExit, exec_output::Event as LogOutput, log_event::Event as LogRecord,
};

/// Frames in guest delivery order. An error indicates incomplete collection.
pub type RuntimeLogs = mpsc::Receiver<BoxliteResult<LogEvent>>;
pub(crate) type LogSender = mpsc::Sender<BoxliteResult<LogEvent>>;

impl LiteBox {
    /// Arm one non-terminal output receiver before the next local boot on this handle.
    /// Disabled by default. Dropping the receiver ends collection.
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
                if !matches!(
                    local.state.read().status,
                    BoxStatus::Configured | BoxStatus::Stopped
                ) || local.shutdown_token.is_cancelled()
                {
                    return Err(BoxliteError::InvalidState(
                        "configure runtime logs before boot on a fresh handle".into(),
                    ));
                }
                let mut pending = local.pending_logs.lock();
                if !runtime_logs_enabled {
                    *pending = None;
                    return Ok(None);
                }
                if pending.as_ref().is_some_and(|sender| !sender.is_closed()) {
                    return Err(BoxliteError::InvalidState(
                        "runtime logs already configured".into(),
                    ));
                }
                let (tx, rx) = mpsc::channel(64);
                *pending = Some(tx);
                Ok(Some(rx))
            })
            .await
    }
}

/// Registration precedes Bootstrap, which can start init in the same RPC.
/// Transport shutdown, independent of the ordinary stop token, owns the reader.
pub(crate) async fn subscribe(session: &GuestSession, tx: LogSender) {
    let (requests, rx) = mpsc::channel(2);
    let open = async {
        let mut client = ExecutionClient::new(session.log_channel().await?);
        requests
            .try_send(LogRequest { acknowledge: false })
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
    let result = tokio::time::timeout(Duration::from_secs(2), open)
        .await
        .unwrap_or_else(|_| {
            Err(BoxliteError::Internal(
                "runtime log subscription timed out".into(),
            ))
        });
    let mut stream = match result {
        Ok(stream) => stream,
        Err(error) => {
            let _ = tx.try_send(Err(error));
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
                    let _ = requests.send(LogRequest { acknowledge: true }).await;
                    // Keep the request stream alive until the peer consumes the ACK.
                    let _ = tokio::time::timeout(Duration::from_secs(2), stream.message()).await;
                    return;
                }
                Ok(Some(frame)) => {
                    if tx.send(Ok(frame)).await.is_err() {
                        return;
                    }
                }
                Ok(None) => {
                    let error = BoxliteError::Internal("guest closed before log drain".into());
                    let _ = tx.send(Err(error)).await;
                    return;
                }
                Err(status) => {
                    let _ = tx.send(Err(status.into())).await;
                    return;
                }
            }
        }
    });
}
