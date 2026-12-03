//! Host-side consumer of the guest's box-wide log stream.
//!
//! [`LiteBox::stream_logs`](crate::LiteBox::stream_logs) follows stdout/stderr
//! of every non-TTY session (the main command and each exec) without taking
//! any session's attach slot. Events carry byte offsets; pass the offsets you
//! already hold to resume after a disconnect.

use std::pin::Pin;
use std::task::{Context, Poll};

use boxlite_shared::{
    BoxliteResult, ExecutionOffset, IoStream, LogsEndAck, LogsEvent, LogsRequest, logs_event,
    logs_request,
};
use futures::Stream;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Which kind of session produced the output.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LogSource {
    /// The box's main command.
    Main,
    /// A command started with `exec`.
    Exec,
}

/// Which output stream a chunk came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LogOutput {
    Stdout,
    Stderr,
}

/// Bytes a consumer already holds for one session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LogOffset {
    pub execution_id: String,
    pub stdout: u64,
    pub stderr: u64,
}

/// One event from [`LogStream`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LogEvent {
    /// Raw bytes as the process wrote them; not split into lines.
    Chunk {
        execution_id: String,
        source: LogSource,
        output: LogOutput,
        /// Byte position of `data` within this session's stream.
        offset: u64,
        data: Vec<u8>,
    },
    /// Both streams of the session are drained.
    End {
        execution_id: String,
        source: LogSource,
        stdout_total: u64,
        stderr_total: u64,
    },
}

/// Events from every non-TTY session in a box. Ends when the box stops or the
/// guest closes the stream.
pub struct LogStream {
    rx: mpsc::Receiver<BoxliteResult<LogEvent>>,
}

impl Stream for LogStream {
    type Item = BoxliteResult<LogEvent>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

impl LogStream {
    /// Translate guest events and acknowledge the main session's end so the
    /// guest can power off knowing its last output arrived.
    pub(crate) fn spawn(
        mut events: tonic::Streaming<LogsEvent>,
        requests: mpsc::UnboundedSender<LogsRequest>,
        shutdown: CancellationToken,
    ) -> Self {
        let (tx, rx) = mpsc::channel(64);
        tokio::spawn(async move {
            loop {
                let message = tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => return,
                    _ = tx.closed() => return,
                    message = events.message() => message,
                };
                let event = match message {
                    Ok(Some(LogsEvent { event: Some(event) })) => event,
                    Ok(Some(_)) => continue,
                    Ok(None) => return,
                    Err(status) => {
                        let _ = tx.send(Err(status.into())).await;
                        return;
                    }
                };
                let event = translate(event);
                if let LogEvent::End {
                    source: LogSource::Main,
                    ..
                } = event
                {
                    let _ = requests.send(LogsRequest {
                        msg: Some(logs_request::Msg::EndAck(LogsEndAck {})),
                    });
                }
                if tx.send(Ok(event)).await.is_err() {
                    return;
                }
            }
        });
        Self { rx }
    }
}

pub(crate) fn start_request(resume: &[LogOffset]) -> LogsRequest {
    LogsRequest {
        msg: Some(logs_request::Msg::Start(boxlite_shared::LogsStart {
            resume: resume
                .iter()
                .map(|offset| ExecutionOffset {
                    execution_id: offset.execution_id.clone(),
                    stdout_offset: offset.stdout,
                    stderr_offset: offset.stderr,
                })
                .collect(),
        })),
    }
}

fn translate(event: logs_event::Event) -> LogEvent {
    match event {
        logs_event::Event::Chunk(chunk) => LogEvent::Chunk {
            output: log_output(chunk.stream()),
            source: log_source(chunk.source()),
            execution_id: chunk.execution_id,
            offset: chunk.offset,
            data: chunk.data,
        },
        logs_event::Event::End(end) => LogEvent::End {
            source: log_source(end.source()),
            execution_id: end.execution_id,
            stdout_total: end.stdout_total,
            stderr_total: end.stderr_total,
        },
    }
}

fn log_output(stream: IoStream) -> LogOutput {
    match stream {
        IoStream::Stderr => LogOutput::Stderr,
        IoStream::Stdout | IoStream::Unspecified => LogOutput::Stdout,
    }
}

fn log_source(source: boxlite_shared::LogSource) -> LogSource {
    match source {
        boxlite_shared::LogSource::Main => LogSource::Main,
        boxlite_shared::LogSource::Exec | boxlite_shared::LogSource::Unspecified => LogSource::Exec,
    }
}
