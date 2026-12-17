use super::*;
use boxlite_shared::{
    AttachRequest, BoxTransport, ExecOutput, ExecRequest, ExecResponse, ExecStdin,
    ExecStreamResponse, Execution as ExecutionService, ExecutionServer, KillRequest, KillResponse,
    ListExecutionsRequest, ListExecutionsResponse, ResizeTtyRequest, ResizeTtyResponse,
    SendInputAck, Stdout, WaitRequest, WaitResponse,
};
use futures::StreamExt;
use std::pin::Pin;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::{Request, Response, Status};

fn stdout_chunk(offset: u64, byte: u8) -> LogEvent {
    LogEvent {
        execution_id: "exec-1".into(),
        main: true,
        event: Some(LogRecord::Output(ExecOutput {
            event: Some(LogOutput::Stdout(Stdout {
                data: vec![byte],
                offset: Some(offset),
                total_bytes: None,
            })),
        })),
    }
}

fn exit_frame(id: &str, code: i32) -> LogEvent {
    LogEvent {
        execution_id: id.into(),
        main: false,
        event: Some(LogRecord::Exit(LogExit {
            exit_code: code,
            duration_ms: 5,
            output_failed: false,
        })),
    }
}

#[tokio::test]
async fn drop_oldest_queue_preserves_tail_and_terminal_events_without_blocking() {
    let (tx, mut rx) = channel();
    for i in 0..100u64 {
        assert!(tx.push(Ok(stdout_chunk(i, (i % 251) as u8))));
    }
    assert!(tx.push(Ok(LogEvent {
        execution_id: "exec-1".into(),
        main: true,
        event: Some(LogRecord::Output(ExecOutput {
            event: Some(LogOutput::Stdout(Stdout {
                data: Vec::new(),
                offset: None,
                total_bytes: Some(100),
            })),
        })),
    })));
    assert!(tx.push(Ok(LogEvent {
        execution_id: "exec-1".into(),
        main: true,
        event: Some(LogRecord::Exit(LogExit {
            exit_code: 0,
            duration_ms: 5,
            output_failed: false,
        })),
    })));
    tx.mark_clean_close();
    drop(tx);

    let mut first_offset = None;
    let mut last_offset = None;
    let mut saw_total = None;
    let mut saw_exit = false;
    while let Some(item) = rx.recv().await {
        let frame = item.unwrap();
        match frame.event.unwrap() {
            LogRecord::Output(o) => {
                if let Some(LogOutput::Stdout(s)) = o.event {
                    if let Some(total) = s.total_bytes {
                        saw_total = Some(total);
                    } else if let Some(off) = s.offset {
                        first_offset.get_or_insert(off);
                        last_offset = Some(off);
                    }
                }
            }
            LogRecord::Exit(e) => {
                assert_eq!(e.exit_code, 0);
                saw_exit = true;
            }
            other => panic!("unexpected event {other:?}"),
        }
    }
    assert!(
        first_offset.unwrap() > 0,
        "oldest data frames must be evicted"
    );
    assert_eq!(last_offset, Some(99), "tail data frames must be preserved");
    assert_eq!(saw_total, Some(100), "stream end marker must be preserved");
    assert!(saw_exit, "exit event must be preserved");
}

#[tokio::test]
async fn drop_oldest_queue_reports_control_overflow_and_keeps_errors() {
    let (tx, mut rx) = channel();
    assert!(tx.push(Err(BoxliteError::Internal("sticky error".into()))));
    for i in 0..260u64 {
        assert!(tx.push(Ok(exit_frame(&format!("exec-{i}"), i as i32))));
    }
    tx.mark_clean_close();
    drop(tx);

    // First recv reports the number of evicted control frames.
    let overflow = rx.recv().await.unwrap().unwrap_err();
    assert!(
        overflow.to_string().contains("dropped 5 control frames"),
        "unexpected overflow message: {overflow}"
    );
    // The earlier Err item must never be evicted by Ok control frames.
    let sticky = rx.recv().await.unwrap().unwrap_err();
    assert!(sticky.to_string().contains("sticky error"));

    let mut remaining = Vec::new();
    while let Some(item) = rx.recv().await {
        remaining.push(item.unwrap().execution_id);
    }
    assert_eq!(remaining.len(), 255);
    assert_eq!(remaining.first().map(String::as_str), Some("exec-5"));
    assert_eq!(remaining.last().map(String::as_str), Some("exec-259"));
}

#[tokio::test]
async fn unexpected_sender_drop_emits_error_while_clean_close_returns_none() {
    let (tx, mut rx) = channel();
    drop(tx);
    let err = rx.recv().await.unwrap().unwrap_err();
    assert!(err.to_string().contains("ended before drain"));
    assert!(rx.recv().await.is_none());

    let (tx, mut rx) = channel();
    tx.mark_clean_close();
    drop(tx);
    assert!(rx.recv().await.is_none());
}

#[tokio::test]
async fn drop_oldest_queue_notifies_sender_when_receiver_drops() {
    let (tx, rx) = channel();
    let closed = tokio::spawn(async move {
        tx.closed().await;
        assert!(!tx.push(Ok(stdout_chunk(0, b'x'))));
    });
    drop(rx);
    tokio::time::timeout(Duration::from_secs(1), closed)
        .await
        .expect("sender must observe receiver drop promptly")
        .unwrap();
}

enum FakeMode {
    DrainWithAck(std::sync::Mutex<Option<oneshot::Sender<bool>>>),
    DrainWithHeader {
        emit_header: bool,
        seen_open: std::sync::Mutex<Option<oneshot::Sender<(bool, bool)>>>,
    },
    CloseEarly,
    StreamError,
}

struct FakeLogService {
    mode: FakeMode,
}

#[tonic::async_trait]
impl ExecutionService for FakeLogService {
    async fn exec(&self, _: Request<ExecRequest>) -> Result<Response<ExecResponse>, Status> {
        Err(Status::unimplemented("unused"))
    }
    type ExecStreamStream =
        Pin<Box<dyn futures::Stream<Item = Result<ExecStreamResponse, Status>> + Send + 'static>>;
    async fn exec_stream(
        &self,
        _: Request<ExecRequest>,
    ) -> Result<Response<Self::ExecStreamStream>, Status> {
        Err(Status::unimplemented("unused"))
    }
    async fn list_executions(
        &self,
        _: Request<ListExecutionsRequest>,
    ) -> Result<Response<ListExecutionsResponse>, Status> {
        Err(Status::unimplemented("unused"))
    }
    type AttachStream =
        Pin<Box<dyn futures::Stream<Item = Result<ExecOutput, Status>> + Send + 'static>>;
    async fn attach(
        &self,
        _: Request<AttachRequest>,
    ) -> Result<Response<Self::AttachStream>, Status> {
        Err(Status::unimplemented("unused"))
    }
    async fn send_input(
        &self,
        _: Request<tonic::Streaming<ExecStdin>>,
    ) -> Result<Response<SendInputAck>, Status> {
        Err(Status::unimplemented("unused"))
    }
    async fn wait(&self, _: Request<WaitRequest>) -> Result<Response<WaitResponse>, Status> {
        Err(Status::unimplemented("unused"))
    }
    async fn kill(&self, _: Request<KillRequest>) -> Result<Response<KillResponse>, Status> {
        Err(Status::unimplemented("unused"))
    }
    async fn resize_tty(
        &self,
        _: Request<ResizeTtyRequest>,
    ) -> Result<Response<ResizeTtyResponse>, Status> {
        Err(Status::unimplemented("unused"))
    }

    type SubscribeLogsStream =
        Pin<Box<dyn futures::Stream<Item = Result<LogEvent, Status>> + Send + 'static>>;

    async fn subscribe_logs(
        &self,
        request: Request<tonic::Streaming<LogRequest>>,
    ) -> Result<Response<Self::SubscribeLogsStream>, Status> {
        let mut reqs = request.into_inner();
        let first = reqs.message().await?.expect("open request");
        assert!(!first.acknowledge);
        let mut emit_filter_header = false;
        let stream: Self::SubscribeLogsStream = match &self.mode {
            FakeMode::DrainWithAck(ack_slot) => {
                let ack_tx = ack_slot.lock().unwrap().take();
                Box::pin(async_stream::try_stream! {
                    yield stdout_chunk(0, b'a');
                    yield exit_frame("exec-1", 0);
                    yield LogEvent {
                        event: Some(LogRecord::Drained(true)),
                        ..Default::default()
                    };
                    let acked = matches!(
                        reqs.next().await,
                        Some(Ok(LogRequest { acknowledge: true, .. }))
                    );
                    if let Some(tx) = ack_tx {
                        let _ = tx.send(acked);
                    }
                })
            }
            FakeMode::DrainWithHeader {
                emit_header,
                seen_open,
            } => {
                emit_filter_header = *emit_header;
                if let Some(tx) = seen_open.lock().unwrap().take() {
                    let _ = tx.send((first.exclude_main, first.exclude_exec));
                }
                Box::pin(async_stream::try_stream! {
                    yield stdout_chunk(0, b'm');
                    yield exit_frame("exec-1", 0);
                    yield LogEvent {
                        event: Some(LogRecord::Drained(true)),
                        ..Default::default()
                    };
                    let _ = reqs.next().await;
                })
            }
            FakeMode::CloseEarly => Box::pin(async_stream::try_stream! {
                yield stdout_chunk(0, b'b');
            }),
            FakeMode::StreamError => Box::pin(futures::stream::iter(vec![Err(Status::internal(
                "transport boom",
            ))])),
        };
        let mut resp = Response::new(stream);
        if emit_filter_header {
            resp.metadata_mut().insert(
                LOG_SOURCE_FILTER_HEADER,
                tonic::metadata::MetadataValue::from_static("1"),
            );
        }
        Ok(resp)
    }
}

async fn start_fake_server(mode: FakeMode) -> (u16, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let incoming = TcpListenerStream::new(listener);
    let handle = tokio::spawn(async move {
        let _ = tonic::transport::Server::builder()
            .add_service(ExecutionServer::new(FakeLogService { mode }))
            .serve_with_incoming(incoming)
            .await;
    });
    (port, handle)
}

#[tokio::test]
async fn subscribe_streams_frames_and_acknowledges_drained() {
    let (ack_tx, ack_rx) = oneshot::channel();
    let (port, server) =
        start_fake_server(FakeMode::DrainWithAck(std::sync::Mutex::new(Some(ack_tx)))).await;
    let session = GuestSession::new(BoxTransport::Tcp { port });
    let (tx, mut logs) = channel();
    subscribe(&session, tx).await;

    let first = logs.recv().await.unwrap().unwrap();
    assert!(matches!(first.event, Some(LogRecord::Output(_))));
    let second = logs.recv().await.unwrap().unwrap();
    assert!(matches!(
        second.event,
        Some(LogRecord::Exit(LogExit { exit_code: 0, .. }))
    ));
    assert!(logs.recv().await.is_none());
    assert!(
        tokio::time::timeout(Duration::from_secs(2), ack_rx)
            .await
            .unwrap()
            .unwrap()
    );
    server.abort();
}

#[tokio::test]
async fn subscribe_reports_early_guest_close_and_stream_errors() {
    let (port, server) = start_fake_server(FakeMode::CloseEarly).await;
    let session = GuestSession::new(BoxTransport::Tcp { port });
    let (tx, mut logs) = channel();
    subscribe(&session, tx).await;
    assert!(matches!(
        logs.recv().await.unwrap().unwrap().event,
        Some(LogRecord::Output(_))
    ));
    let err = logs.recv().await.unwrap().unwrap_err();
    assert!(err.to_string().contains("guest closed before log drain"));
    assert!(logs.recv().await.is_none());
    server.abort();

    let (port, server) = start_fake_server(FakeMode::StreamError).await;
    let session = GuestSession::new(BoxTransport::Tcp { port });
    let (tx, mut logs) = channel();
    subscribe(&session, tx).await;
    let err = logs.recv().await.unwrap().unwrap_err();
    assert!(err.to_string().contains("transport boom"));
    assert!(logs.recv().await.is_none());
    server.abort();
}

#[tokio::test]
async fn partial_source_filter_refuses_legacy_guest_without_capability_header() {
    let (seen_tx, seen_rx) = oneshot::channel();
    let (port, server) = start_fake_server(FakeMode::DrainWithHeader {
        emit_header: false,
        seen_open: std::sync::Mutex::new(Some(seen_tx)),
    })
    .await;
    let session = GuestSession::new(BoxTransport::Tcp { port });
    let (tx, mut logs) = channel_with_sources(RuntimeLogSources {
        main: true,
        exec: false,
    });
    subscribe(&session, tx).await;

    assert_eq!(seen_rx.await.unwrap(), (false, true));
    let err = logs.recv().await.unwrap().unwrap_err();
    assert!(matches!(err, BoxliteError::Unsupported(_)));
    assert!(logs.recv().await.is_none());
    server.abort();
}

#[tokio::test]
async fn partial_source_filter_accepts_capable_guest_and_filters_mismatched_frames() {
    let (seen_tx, seen_rx) = oneshot::channel();
    let (port, server) = start_fake_server(FakeMode::DrainWithHeader {
        emit_header: true,
        seen_open: std::sync::Mutex::new(Some(seen_tx)),
    })
    .await;
    let session = GuestSession::new(BoxTransport::Tcp { port });
    let (tx, mut logs) = channel_with_sources(RuntimeLogSources {
        main: true,
        exec: false,
    });
    subscribe(&session, tx).await;

    assert_eq!(seen_rx.await.unwrap(), (false, true));
    // stdout_chunk is main=true (admitted), exit_frame is main=false (filtered by defense in depth).
    let first = logs.recv().await.unwrap().unwrap();
    assert!(first.main);
    assert!(logs.recv().await.is_none());
    server.abort();
}
