//! Host-side consumer of the guest's box-wide log stream.
//!
//! [`LiteBox::stream_logs`](crate::LiteBox::stream_logs) follows stdout/stderr
//! of every non-TTY session (the main command and each exec) without taking
//! any session's attach slot. Events carry byte offsets; pass the offsets you
//! already hold to resume after a disconnect.

use std::collections::HashMap;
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
    /// Bytes the guest evicted before they were read.
    Gap {
        execution_id: String,
        output: LogOutput,
        lost_bytes: u64,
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
    /// Translate guest events, report gaps, and acknowledge the main session's
    /// end so the guest can power off knowing its last output arrived.
    pub(crate) fn spawn(
        mut events: tonic::Streaming<LogsEvent>,
        requests: mpsc::UnboundedSender<LogsRequest>,
        resume: &[LogOffset],
        shutdown: CancellationToken,
    ) -> Self {
        let (tx, rx) = mpsc::channel(64);
        let mut gaps = GapTracker::new(resume);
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
                for event in gaps.translate(event) {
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

/// Tracks the next expected offset of every session stream and turns jumps
/// into [`LogEvent::Gap`].
struct GapTracker {
    next: HashMap<(String, LogOutput), u64>,
}

impl GapTracker {
    fn new(resume: &[LogOffset]) -> Self {
        let mut next = HashMap::new();
        for offset in resume {
            next.insert(
                (offset.execution_id.clone(), LogOutput::Stdout),
                offset.stdout,
            );
            next.insert(
                (offset.execution_id.clone(), LogOutput::Stderr),
                offset.stderr,
            );
        }
        Self { next }
    }

    fn translate(&mut self, event: logs_event::Event) -> Vec<LogEvent> {
        match event {
            logs_event::Event::Chunk(chunk) => {
                let output = log_output(chunk.stream());
                let source = log_source(chunk.source());
                let mut events = Vec::with_capacity(2);
                events.extend(self.advance(&chunk.execution_id, output, chunk.offset));
                *self
                    .next
                    .entry((chunk.execution_id.clone(), output))
                    .or_default() = chunk.offset + chunk.data.len() as u64;
                events.push(LogEvent::Chunk {
                    execution_id: chunk.execution_id,
                    source,
                    output,
                    offset: chunk.offset,
                    data: chunk.data,
                });
                events
            }
            logs_event::Event::End(end) => {
                let mut events = Vec::with_capacity(3);
                events.extend(self.advance(&end.execution_id, LogOutput::Stdout, end.stdout_total));
                events.extend(self.advance(&end.execution_id, LogOutput::Stderr, end.stderr_total));
                self.next
                    .retain(|(execution_id, _), _| *execution_id != end.execution_id);
                events.push(LogEvent::End {
                    source: log_source(end.source()),
                    execution_id: end.execution_id,
                    stdout_total: end.stdout_total,
                    stderr_total: end.stderr_total,
                });
                events
            }
        }
    }

    /// A gap when `offset` is past what this stream has delivered.
    fn advance(&self, execution_id: &str, output: LogOutput, offset: u64) -> Option<LogEvent> {
        let expected = self
            .next
            .get(&(execution_id.to_owned(), output))
            .copied()
            .unwrap_or(0);
        (offset > expected).then(|| LogEvent::Gap {
            execution_id: execution_id.to_owned(),
            output,
            lost_bytes: offset - expected,
        })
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

#[cfg(test)]
mod tests {
    use super::*;
    use boxlite_shared::{ExecutionEnd, LogChunk};

    fn chunk(id: &str, stream: IoStream, offset: u64, data: &[u8]) -> logs_event::Event {
        logs_event::Event::Chunk(LogChunk {
            execution_id: id.into(),
            source: boxlite_shared::LogSource::Exec.into(),
            stream: stream.into(),
            offset,
            data: data.to_vec(),
        })
    }

    #[test]
    fn contiguous_chunks_report_no_gap() {
        let mut tracker = GapTracker::new(&[]);
        assert_eq!(
            tracker
                .translate(chunk("e", IoStream::Stdout, 0, b"ab"))
                .len(),
            1
        );
        assert_eq!(
            tracker
                .translate(chunk("e", IoStream::Stdout, 2, b"c"))
                .len(),
            1
        );
        assert_eq!(
            tracker
                .translate(chunk("e", IoStream::Stderr, 0, b"x"))
                .len(),
            1
        );
    }

    #[test]
    fn an_offset_jump_reports_the_evicted_bytes() {
        let mut tracker = GapTracker::new(&[LogOffset {
            execution_id: "e".into(),
            stdout: 4,
            stderr: 0,
        }]);
        let events = tracker.translate(chunk("e", IoStream::Stdout, 10, b"z"));
        assert_eq!(
            events[0],
            LogEvent::Gap {
                execution_id: "e".into(),
                output: LogOutput::Stdout,
                lost_bytes: 6,
            }
        );
    }

    #[test]
    fn an_end_past_the_delivered_bytes_reports_the_tail_gap() {
        let mut tracker = GapTracker::new(&[]);
        tracker.translate(chunk("e", IoStream::Stdout, 0, b"ab"));
        let events = tracker.translate(logs_event::Event::End(ExecutionEnd {
            execution_id: "e".into(),
            source: boxlite_shared::LogSource::Main.into(),
            stdout_total: 5,
            stderr_total: 0,
        }));
        assert_eq!(
            events,
            vec![
                LogEvent::Gap {
                    execution_id: "e".into(),
                    output: LogOutput::Stdout,
                    lost_bytes: 3,
                },
                LogEvent::End {
                    execution_id: "e".into(),
                    source: LogSource::Main,
                    stdout_total: 5,
                    stderr_total: 0,
                },
            ]
        );
    }
}
