//! Box-wide log collection.
//!
//! One `StreamLogs` stream follows the output of every non-TTY session — the
//! main command and each exec — through readers that never take a session's
//! attach slot, so collection and an attached client cannot block each other.
//! Chunks carry their byte offset; a collector that reconnects names the
//! offsets it already has and the guest resumes from there.

use super::output::{AttachStream, ResumeOffsets};
use super::registry::ExecutionRegistry;
use boxlite_shared::{
    exec_output, logs_event, logs_request, ExecutionEnd, IoStream, LogChunk, LogSource, LogsEvent,
    LogsRequest, LogsStart,
};
use futures::stream::{BoxStream, SelectAll, Stream, StreamExt as _};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tonic::Status;
use tracing::{debug, info};

/// How long power-off waits for the collector to confirm the main session's
/// last bytes once it has been sent.
const MAIN_END_ACK_TIMEOUT: Duration = Duration::from_secs(3);

/// Owns the single collection slot and the main session's delivery signal.
#[derive(Clone)]
pub(crate) struct LogCollector {
    connected: Arc<AtomicBool>,
    main_delivered: watch::Sender<bool>,
}

/// Releases the collection slot when the stream ends.
struct CollectorSlot(Arc<AtomicBool>);

impl Drop for CollectorSlot {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Default for LogCollector {
    fn default() -> Self {
        Self {
            connected: Arc::new(AtomicBool::new(false)),
            main_delivered: watch::channel(false).0,
        }
    }
}

impl LogCollector {
    /// Start following every session's output for one collector.
    #[allow(clippy::result_large_err)]
    pub(crate) fn stream(
        &self,
        registry: ExecutionRegistry,
        start: LogsStart,
        mut requests: impl Stream<Item = Result<LogsRequest, Status>> + Send + Unpin + 'static,
    ) -> Result<mpsc::Receiver<Result<LogsEvent, Status>>, Status> {
        if self
            .connected
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(Status::already_exists("a log stream is already connected"));
        }
        let slot = CollectorSlot(Arc::clone(&self.connected));
        let resume = start
            .resume
            .into_iter()
            .map(|offset| {
                let from = ResumeOffsets {
                    stdout: offset.stdout_offset,
                    stderr: offset.stderr_offset,
                };
                (offset.execution_id, from)
            })
            .collect();

        let collector = self.clone();
        tokio::spawn(async move {
            while let Some(Ok(request)) = requests.next().await {
                if let Some(logs_request::Msg::EndAck(_)) = request.msg {
                    collector.mark_main_delivered();
                }
            }
        });

        let (tx, rx) = mpsc::channel(64);
        let collector = self.clone();
        tokio::spawn(async move {
            collector.follow(registry, resume, tx).await;
            drop(slot);
            info!("log stream ended");
        });
        Ok(rx)
    }

    /// After the main session exits: wait until a connected collector confirms
    /// its last output, or for `fallback` when none is connected.
    pub(crate) async fn wait_main_delivered(&self, fallback: Duration) {
        if !self.connected.load(Ordering::Acquire) {
            tokio::time::sleep(fallback).await;
            return;
        }
        let mut delivered = self.main_delivered.subscribe();
        if tokio::time::timeout(MAIN_END_ACK_TIMEOUT, delivered.wait_for(|done| *done))
            .await
            .is_err()
        {
            info!("log collector did not confirm the main session's output in time");
        }
    }

    fn mark_main_delivered(&self) {
        self.main_delivered.send_replace(true);
    }

    async fn follow(
        &self,
        registry: ExecutionRegistry,
        resume: HashMap<String, ResumeOffsets>,
        tx: mpsc::Sender<Result<LogsEvent, Status>>,
    ) {
        let mut registrations = registry.subscribe_registrations();
        let mut followed = HashSet::new();
        let mut readers = SelectAll::new();
        let mut rescan = true;
        loop {
            if rescan {
                registrations.borrow_and_update();
                for (id, state) in registry.output_sessions().await {
                    if !followed.insert(id.clone()) {
                        continue;
                    }
                    let Some(info) = state.metadata() else {
                        continue;
                    };
                    let source = if info.is_main_session {
                        LogSource::Main
                    } else {
                        LogSource::Exec
                    };
                    if info.tty {
                        // TTY output is a terminal, not a log; nothing to deliver.
                        if source == LogSource::Main {
                            self.mark_main_delivered();
                        }
                        continue;
                    }
                    debug!(execution_id = %id, ?source, "following session output");
                    let from = resume.get(&id).copied().unwrap_or_default();
                    let reader = state.log_stream(from).await;
                    readers.push(session_events(id, source, reader));
                }
                rescan = false;
            }

            tokio::select! {
                _ = tx.closed() => return,
                changed = registrations.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    rescan = true;
                }
                Some(event) = readers.next() => {
                    if tx.send(Ok(event)).await.is_err() {
                        return;
                    }
                }
            }
        }
    }
}

/// One session's output as log events, closed by its `ExecutionEnd`.
fn session_events(
    execution_id: String,
    source: LogSource,
    mut reader: AttachStream,
) -> BoxStream<'static, LogsEvent> {
    let events = async_stream::stream! {
        let (mut stdout_total, mut stderr_total) = (0, 0);
        // A reader failure ends the session's output; its end still follows.
        while let Some(Ok(output)) = reader.next().await {
            let (stream, data, offset, total) = match output.event {
                Some(exec_output::Event::Stdout(c)) => (IoStream::Stdout, c.data, c.offset, c.total_bytes),
                Some(exec_output::Event::Stderr(c)) => (IoStream::Stderr, c.data, c.offset, c.total_bytes),
                None => continue,
            };
            if let Some(total) = total {
                match stream {
                    IoStream::Stderr => stderr_total = total,
                    _ => stdout_total = total,
                }
                continue;
            }
            yield LogsEvent {
                event: Some(logs_event::Event::Chunk(LogChunk {
                    execution_id: execution_id.clone(),
                    source: source.into(),
                    stream: stream.into(),
                    offset: offset.unwrap_or(0),
                    data,
                })),
            };
        }
        yield LogsEvent {
            event: Some(logs_event::Event::End(ExecutionEnd {
                execution_id,
                source: source.into(),
                stdout_total,
                stderr_total,
            })),
        };
    };
    events.boxed()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reaper::ExitSlot;
    use crate::service::exec::exec_handle::ExecHandle;
    use crate::service::exec::state::ExecutionState;
    use nix::unistd::{pipe, Pid};
    use std::io::Write as _;
    use std::os::fd::OwnedFd;

    /// A registered session whose stdout the test writes through `stdout`.
    struct Session {
        stdout: std::fs::File,
        _stderr: OwnedFd,
        _stdin: OwnedFd,
        _exit: watch::Sender<Option<crate::service::exec::exec_handle::ExitStatus>>,
    }

    async fn register(
        registry: &ExecutionRegistry,
        id: &str,
        pid: i32,
        tty: bool,
        is_main_session: bool,
    ) -> Session {
        let (stdin_peer, stdin) = pipe().unwrap();
        let (stdout, stdout_peer) = pipe().unwrap();
        let (stderr, stderr_peer) = pipe().unwrap();
        let handle = ExecHandle::new(Pid::from_raw(pid), stdin, stdout, Some(stderr)).unwrap();
        let (exit, exit_tx) = ExitSlot::pending_for_test();
        let state = ExecutionState::new_for_test(handle, exit).with_metadata(
            boxlite_shared::ExecutionInfo {
                execution_id: id.into(),
                argv: vec!["sh".into()],
                started_at: 0,
                tty,
                is_main_session,
            },
        );
        assert!(registry.register(id.into(), state).await);
        Session {
            stdout: stdout_peer.into(),
            _stderr: stderr_peer,
            _stdin: stdin_peer,
            _exit: exit_tx,
        }
    }

    async fn next_event(rx: &mut mpsc::Receiver<Result<LogsEvent, Status>>) -> logs_event::Event {
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("log event before deadline")
            .expect("log stream open")
            .expect("log event")
            .event
            .expect("event body")
    }

    fn no_requests() -> futures::stream::Pending<Result<LogsRequest, Status>> {
        futures::stream::pending()
    }

    #[tokio::test]
    async fn follows_every_non_tty_session_including_later_ones() {
        let registry = ExecutionRegistry::new();
        let collector = LogCollector::default();
        let mut main = register(&registry, "main", 30_001, false, true).await;
        let mut tty = register(&registry, "shell", 30_002, true, false).await;
        let mut rx = collector
            .stream(registry.clone(), LogsStart::default(), no_requests())
            .unwrap();

        main.stdout.write_all(b"hello\n").unwrap();
        tty.stdout.write_all(b"prompt$ ").unwrap();
        let logs_event::Event::Chunk(chunk) = next_event(&mut rx).await else {
            panic!("expected a chunk");
        };
        assert_eq!(
            (chunk.execution_id.as_str(), chunk.source(), chunk.stream()),
            ("main", LogSource::Main, IoStream::Stdout)
        );
        assert_eq!((chunk.offset, chunk.data.as_slice()), (0, &b"hello\n"[..]));

        let mut exec = register(&registry, "exec-1", 30_003, false, false).await;
        exec.stdout.write_all(b"hi\n").unwrap();
        let logs_event::Event::Chunk(chunk) = next_event(&mut rx).await else {
            panic!("expected a chunk");
        };
        assert_eq!(
            (chunk.execution_id.as_str(), chunk.source()),
            ("exec-1", LogSource::Exec)
        );

        drop(exec);
        let logs_event::Event::End(end) = next_event(&mut rx).await else {
            panic!("expected the exec's end");
        };
        assert_eq!((end.execution_id.as_str(), end.stdout_total), ("exec-1", 3));
    }

    #[tokio::test]
    async fn resumes_each_session_from_its_offset() {
        let registry = ExecutionRegistry::new();
        let collector = LogCollector::default();
        let mut main = register(&registry, "main", 30_011, false, true).await;
        main.stdout.write_all(b"seen-").unwrap();
        main.stdout.write_all(b"new\n").unwrap();
        // Let both writes reach the ring before the reader starts.
        tokio::time::sleep(Duration::from_millis(50)).await;

        let start = LogsStart {
            resume: vec![boxlite_shared::ExecutionOffset {
                execution_id: "main".into(),
                stdout_offset: 5,
                stderr_offset: 0,
            }],
        };
        let mut rx = collector
            .stream(registry.clone(), start, no_requests())
            .unwrap();

        let logs_event::Event::Chunk(chunk) = next_event(&mut rx).await else {
            panic!("expected a chunk");
        };
        assert_eq!((chunk.offset, chunk.data.as_slice()), (5, &b"new\n"[..]));
    }

    #[tokio::test]
    async fn one_stream_at_a_time() {
        let registry = ExecutionRegistry::new();
        let collector = LogCollector::default();
        let first = collector
            .stream(registry.clone(), LogsStart::default(), no_requests())
            .unwrap();
        let second = collector.stream(registry.clone(), LogsStart::default(), no_requests());
        assert_eq!(second.unwrap_err().code(), tonic::Code::AlreadyExists);

        drop(first);
        // The follower notices the closed receiver and frees the slot.
        tokio::time::timeout(Duration::from_secs(2), async {
            while collector.connected.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("slot released");
        assert!(collector
            .stream(registry, LogsStart::default(), no_requests())
            .is_ok());
    }

    #[tokio::test]
    async fn power_off_waits_for_the_main_end_ack() {
        let registry = ExecutionRegistry::new();
        let collector = LogCollector::default();
        let (acks, ack_rx) = mpsc::unbounded_channel();
        let _rx = collector
            .stream(
                registry,
                LogsStart::default(),
                tokio_stream::wrappers::UnboundedReceiverStream::new(ack_rx),
            )
            .unwrap();

        let wait = tokio::spawn({
            let collector = collector.clone();
            async move { collector.wait_main_delivered(Duration::ZERO).await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!wait.is_finished(), "a connected collector holds power-off");

        acks.send(Ok(LogsRequest {
            msg: Some(logs_request::Msg::EndAck(boxlite_shared::LogsEndAck {})),
        }))
        .unwrap();
        tokio::time::timeout(Duration::from_secs(1), wait)
            .await
            .expect("the ack releases power-off")
            .unwrap();
    }
}
