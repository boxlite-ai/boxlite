use super::*;
use crate::BoxliteRuntime;
use crate::litebox::copy::CopyOptions;
use crate::litebox::snapshot_mgr::SnapshotInfo;
use crate::litebox::{
    BoxCommand, BoxTunnel, Execution, SshConfig, SshStatus, SyncExecResult, TunnelOptions,
};
use crate::metrics::BoxMetrics;
use crate::runtime::backend::{BoxBackend, BoxNetworkBackend, SnapshotBackend};
use crate::runtime::id::{BoxID, BoxIDMint};
use crate::runtime::options::{
    BoxArchive, BoxOptions, BoxliteOptions, CloneOptions, ExportOptions, SnapshotOptions,
};
use crate::runtime::types::BoxInfo;
use boxlite_shared::{
    AttachRequest, BoxTransport, ExecOutput, ExecRequest, ExecResponse, ExecStdin,
    ExecStreamResponse, Execution as ExecutionService, ExecutionServer, KillRequest, KillResponse,
    ListExecutionsRequest, ListExecutionsResponse, ResizeTtyRequest, ResizeTtyResponse,
    SendInputAck, Stderr, Stdout, WaitRequest, WaitResponse,
};
use futures::StreamExt;
use std::any::Any;
use std::net::SocketAddr;
use std::path::Path;
use std::pin::Pin;
use tempfile::TempDir;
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

fn stderr_chunk(offset: u64, byte: u8) -> LogEvent {
    LogEvent {
        execution_id: "exec-1".into(),
        main: true,
        event: Some(LogRecord::Output(ExecOutput {
            event: Some(LogOutput::Stderr(Stderr {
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
        assert!(tx.push(stdout_chunk(i, (i % 251) as u8)));
    }
    assert!(tx.push(LogEvent {
        execution_id: "exec-1".into(),
        main: true,
        event: Some(LogRecord::Output(ExecOutput {
            event: Some(LogOutput::Stdout(Stdout {
                data: Vec::new(),
                offset: None,
                total_bytes: Some(100),
            })),
        })),
    }));
    assert!(tx.push(LogEvent {
        execution_id: "exec-1".into(),
        main: true,
        event: Some(LogRecord::Exit(LogExit {
            exit_code: 0,
            duration_ms: 5,
            output_failed: false,
        })),
    }));
    tx.finish();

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
async fn drop_oldest_queue_reports_control_overflow_and_keeps_terminal_error() {
    let (tx, mut rx) = channel();
    for i in 0..260u64 {
        assert!(tx.push(exit_frame(&format!("exec-{i}"), i as i32)));
    }
    tx.fail(BoxliteError::Internal("sticky error".into()));

    // First recv reports the number of evicted control frames.
    let overflow = rx.recv().await.unwrap().unwrap_err();
    assert!(
        overflow.to_string().contains("dropped 4 control frames"),
        "unexpected overflow message: {overflow}"
    );

    let mut remaining = Vec::new();
    let mut saw_sticky = false;
    while let Some(item) = rx.recv().await {
        match item {
            Ok(frame) => remaining.push(frame.execution_id),
            Err(err) => {
                assert!(err.to_string().contains("sticky error"));
                saw_sticky = true;
            }
        }
    }
    assert!(saw_sticky);
    assert_eq!(remaining.len(), 256);
    assert_eq!(remaining.first().map(String::as_str), Some("exec-4"));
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
    tx.finish();
    assert!(rx.recv().await.is_none());
}

#[tokio::test]
async fn fail_never_emits_duplicate_error_under_concurrent_recv() {
    for _ in 0..32 {
        let (tx, mut rx) = channel();
        let reader = tokio::spawn(async move {
            let mut errs = Vec::new();
            while let Some(item) = rx.recv().await {
                if let Err(err) = item {
                    errs.push(err.to_string());
                }
            }
            errs
        });
        tokio::task::yield_now().await;
        tx.fail(BoxliteError::Unsupported("guest lacks runtime logs".into()));
        let errs = reader.await.unwrap();
        assert_eq!(errs.len(), 1, "expected exactly one error, got: {errs:?}");
        assert!(errs[0].contains("guest lacks runtime logs"));
    }
}

#[tokio::test]
async fn drop_oldest_queue_notifies_sender_when_receiver_drops() {
    let (tx, rx) = channel();
    let closed = tokio::spawn(async move {
        tx.closed().await;
        assert!(!tx.push(stdout_chunk(0, b'x')));
    });
    drop(rx);
    tokio::time::timeout(Duration::from_secs(1), closed)
        .await
        .expect("sender must observe receiver drop promptly")
        .unwrap();
}

enum FakeMode {
    DrainWithAck(std::sync::Mutex<Option<oneshot::Sender<bool>>>),
    CloseEarly,
    StreamError,
    Unimplemented,
    FailedPrecondition,
    HangOpen,
    MalformedEndWithData,
    NonTerminalDrainedFalse,
    OversizedFrame,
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
        match &self.mode {
            FakeMode::Unimplemented => return Err(Status::unimplemented("older guest")),
            FakeMode::FailedPrecondition => {
                return Err(Status::failed_precondition("already initialized"));
            }
            FakeMode::HangOpen => {
                futures::future::pending::<()>().await;
                unreachable!()
            }
            _ => {}
        }
        let mut reqs = request.into_inner();
        let first = reqs.message().await?.expect("open request");
        assert!(!first.acknowledge);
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
                        Some(Ok(LogRequest {
                            acknowledge: true,
                            replace: false,
                        }))
                    );
                    if let Some(tx) = ack_tx {
                        let _ = tx.send(acked);
                    }
                })
            }
            FakeMode::CloseEarly => Box::pin(async_stream::try_stream! {
                yield stdout_chunk(0, b'b');
            }),
            FakeMode::StreamError => Box::pin(futures::stream::iter(vec![Err(Status::internal(
                "transport boom",
            ))])),
            FakeMode::MalformedEndWithData => Box::pin(async_stream::try_stream! {
                yield LogEvent {
                    execution_id: "exec-1".into(),
                    main: true,
                    event: Some(LogRecord::Output(ExecOutput {
                        event: Some(LogOutput::Stdout(Stdout {
                            data: vec![b'x'; 16],
                            offset: Some(0),
                            total_bytes: Some(0),
                        })),
                    })),
                };
            }),
            FakeMode::NonTerminalDrainedFalse => Box::pin(async_stream::try_stream! {
                yield LogEvent {
                    event: Some(LogRecord::Drained(false)),
                    ..Default::default()
                };
            }),
            FakeMode::OversizedFrame => Box::pin(async_stream::try_stream! {
                yield LogEvent {
                    execution_id: "exec-1".into(),
                    main: true,
                    event: Some(LogRecord::Output(ExecOutput {
                        event: Some(LogOutput::Stdout(Stdout {
                            data: vec![b'a'; HOST_MAX_FRAME_BYTES + 1024],
                            offset: Some(0),
                            total_bytes: None,
                        })),
                    })),
                };
            }),
            FakeMode::Unimplemented | FakeMode::FailedPrecondition | FakeMode::HangOpen => {
                unreachable!()
            }
        };
        Ok(Response::new(stream))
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
    subscribe(&session, tx, false).await;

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
    subscribe(&session, tx, false).await;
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
    subscribe(&session, tx, false).await;
    let err = logs.recv().await.unwrap().unwrap_err();
    assert!(err.to_string().contains("transport boom"));
    assert!(logs.recv().await.is_none());
    server.abort();
}

#[tokio::test]
async fn drop_oldest_queue_drops_incoming_stderr_when_full_of_control_frames_and_bounds_bytes() {
    let (tx, mut rx) = channel();
    for i in 0..HOST_QUEUE_CAPACITY {
        assert!(tx.push(exit_frame(&format!("ctrl-{i}"), i as i32)));
    }
    // Queue holds only non-droppable control frames: incoming droppable stderr is dropped.
    assert!(tx.push(stderr_chunk(0, b'e')));
    tx.finish();

    let mut count = 0;
    while let Some(item) = rx.recv().await {
        assert!(matches!(item.unwrap().event, Some(LogRecord::Exit(_))));
        count += 1;
    }
    assert_eq!(count, HOST_QUEUE_CAPACITY);

    // Control frames with large IDs are bounded by HOST_QUEUE_MAX_BYTES even below hard count cap.
    let (tx, mut rx) = channel();
    let big_id = "x".repeat(32 * 1024);
    for i in 0..80 {
        assert!(tx.push(exit_frame(&format!("{big_id}-{i}"), i)));
    }
    let buffered_bytes = tx.inner.state.lock().buffered_bytes;
    assert!(
        buffered_bytes <= HOST_QUEUE_MAX_BYTES,
        "buffered_bytes {buffered_bytes} exceeded {HOST_QUEUE_MAX_BYTES}"
    );
    tx.finish();

    let dropped_err = rx.recv().await.unwrap().unwrap_err();
    assert!(dropped_err.to_string().contains("control frames"));
}

#[tokio::test]
async fn subscribe_rejects_malformed_and_oversized_guest_frames() {
    for (mode, expected) in [
        (
            FakeMode::MalformedEndWithData,
            "stdout end frame carried non-empty data",
        ),
        (
            FakeMode::NonTerminalDrainedFalse,
            "unexpected non-terminal drained frame",
        ),
        (FakeMode::OversizedFrame, "message length too large"),
    ] {
        let (port, server) = start_fake_server(mode).await;
        let session = GuestSession::new(BoxTransport::Tcp { port });
        let (tx, mut logs) = channel();
        subscribe(&session, tx, false).await;
        let err = logs.recv().await.unwrap().unwrap_err();
        assert!(
            err.to_string().to_lowercase().contains(expected),
            "expected {expected:?}, got: {err}"
        );
        assert!(logs.recv().await.is_none());
        server.abort();
    }
}

#[tokio::test]
async fn subscribe_maps_unimplemented_rpc_errors_and_open_timeout() {
    let (port, server) = start_fake_server(FakeMode::Unimplemented).await;
    let session = GuestSession::new(BoxTransport::Tcp { port });
    let (tx, mut logs) = channel();
    subscribe(&session, tx, false).await;
    let err = logs.recv().await.unwrap().unwrap_err();
    assert!(matches!(err, BoxliteError::Unsupported(_)));
    server.abort();

    let (port, server) = start_fake_server(FakeMode::FailedPrecondition).await;
    let session = GuestSession::new(BoxTransport::Tcp { port });
    let (tx, mut logs) = channel();
    subscribe(&session, tx, false).await;
    let err = logs.recv().await.unwrap().unwrap_err();
    assert!(err.to_string().contains("already initialized"));
    server.abort();

    let (port, server) = start_fake_server(FakeMode::HangOpen).await;
    let session = GuestSession::new(BoxTransport::Tcp { port });
    let (tx, mut logs) = channel();
    subscribe(&session, tx, false).await;
    let err = logs.recv().await.unwrap().unwrap_err();
    assert!(err.to_string().contains("timed out"));
    server.abort();
}

struct NonLocalBox(BoxID);

#[async_trait::async_trait]
impl BoxBackend for NonLocalBox {
    fn as_any_arc(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }
    fn id(&self) -> &BoxID {
        &self.0
    }
    fn name(&self) -> Option<&str> {
        None
    }
    async fn info(&self) -> BoxliteResult<BoxInfo> {
        unreachable!()
    }
    async fn start(&self, _: Option<crate::litebox::state::BootLimits>) -> BoxliteResult<()> {
        unreachable!()
    }
    async fn exec(&self, _: BoxCommand) -> BoxliteResult<Execution> {
        unreachable!()
    }
    async fn run_sync(&self, _: BoxCommand, _: Option<usize>) -> BoxliteResult<SyncExecResult> {
        unreachable!()
    }
    async fn list_executions(&self) -> BoxliteResult<Vec<crate::ExecutionInfo>> {
        unreachable!()
    }
    async fn get_execution(&self, _: &str) -> BoxliteResult<Execution> {
        unreachable!()
    }
    async fn metrics(&self) -> BoxliteResult<BoxMetrics> {
        unreachable!()
    }
    async fn stop(&self) -> BoxliteResult<()> {
        unreachable!()
    }
    async fn copy_into(&self, _: &Path, _: &str, _: CopyOptions) -> BoxliteResult<()> {
        unreachable!()
    }
    async fn copy_out(&self, _: &str, _: &Path, _: CopyOptions) -> BoxliteResult<()> {
        unreachable!()
    }
    async fn copy_in_stream(
        self: Arc<Self>,
        _: boxlite_shared::BoxByteStream,
        _: String,
        _: CopyOptions,
    ) -> BoxliteResult<()> {
        unreachable!()
    }
    async fn copy_out_stream(
        self: Arc<Self>,
        _: String,
        _: CopyOptions,
    ) -> BoxliteResult<boxlite_shared::BoxByteStream> {
        unreachable!()
    }
    async fn clone_box(&self, _: CloneOptions, _: Option<String>) -> BoxliteResult<LiteBox> {
        unreachable!()
    }
    async fn clone_boxes(
        &self,
        _: CloneOptions,
        _: usize,
        _: Vec<String>,
    ) -> BoxliteResult<Vec<LiteBox>> {
        unreachable!()
    }
    async fn export_box(&self, _: ExportOptions, _: &Path) -> BoxliteResult<BoxArchive> {
        unreachable!()
    }
    async fn ssh_configure(&self, _: SshConfig) -> BoxliteResult<SshStatus> {
        unreachable!()
    }
    async fn ssh_status(&self) -> BoxliteResult<SshStatus> {
        unreachable!()
    }
    async fn ssh_disable(&self) -> BoxliteResult<SshStatus> {
        unreachable!()
    }
}

#[async_trait::async_trait]
impl BoxNetworkBackend for NonLocalBox {
    async fn tunnel(&self, _: SocketAddr, _: TunnelOptions) -> BoxliteResult<BoxTunnel> {
        unreachable!()
    }
}

#[async_trait::async_trait]
impl SnapshotBackend for NonLocalBox {
    async fn create(&self, _: SnapshotOptions, _: &str) -> BoxliteResult<SnapshotInfo> {
        unreachable!()
    }
    async fn list(&self) -> BoxliteResult<Vec<SnapshotInfo>> {
        unreachable!()
    }
    async fn get(&self, _: &str) -> BoxliteResult<Option<SnapshotInfo>> {
        unreachable!()
    }
    async fn remove(&self, _: &str) -> BoxliteResult<()> {
        unreachable!()
    }
    async fn restore(&self, _: &str) -> BoxliteResult<()> {
        unreachable!()
    }
}

#[tokio::test]
async fn configure_runtime_logs_enforces_local_fresh_handle_lifecycle() {
    // Non-local backend is rejected with Unsupported.
    let non_local = Arc::new(NonLocalBox(BoxIDMint::mint()));
    let remote = LiteBox::new(
        non_local.clone() as Arc<dyn BoxBackend>,
        non_local.clone() as Arc<dyn BoxNetworkBackend>,
        non_local as Arc<dyn SnapshotBackend>,
    );
    let err = remote.configure_runtime_logs(true).await.err().unwrap();
    assert!(matches!(err, BoxliteError::Unsupported(_)));

    // Local fresh handle: disable -> enable -> duplicate rejected -> disable disarms cleanly ->
    // re-enable after receiver drop succeeds -> invalidated handle rejected.
    let temp = TempDir::new_in("/tmp").unwrap();
    let runtime = BoxliteRuntime::new_for_test(BoxliteOptions {
        home_dir: temp.path().to_path_buf(),
        image_registries: vec![],
        ..Default::default()
    })
    .unwrap();
    let bx = runtime.create(BoxOptions::default(), None).await.unwrap();

    assert!(bx.configure_runtime_logs(false).await.unwrap().is_none());

    let mut rx1 = bx
        .configure_runtime_logs(true)
        .await
        .unwrap()
        .expect("enabling returns receiver");
    let dup = bx.configure_runtime_logs(true).await.err().unwrap();
    assert!(matches!(dup, BoxliteError::InvalidState(_)));

    // Disabling disarms pending sender cleanly (no incomplete-drain error).
    assert!(bx.configure_runtime_logs(false).await.unwrap().is_none());
    assert!(rx1.recv().await.is_none());

    // Dropping the receiver allows re-arming before boot.
    let rx2 = bx
        .configure_runtime_logs(true)
        .await
        .unwrap()
        .expect("re-arming after disable succeeds");
    drop(rx2);
    let rx3 = bx
        .configure_runtime_logs(true)
        .await
        .unwrap()
        .expect("re-arming after receiver drop succeeds");
    drop(rx3);

    let local = bx
        .box_backend
        .clone()
        .as_any_arc()
        .downcast::<BoxImpl>()
        .unwrap();

    // Memory checkpoint restore handles can arm runtime logs for post-restore attachment.
    {
        let mut state = local.runtime.box_manager.update_box(local.id()).unwrap();
        state.pending_memory_restore = true;
        local
            .runtime
            .box_manager
            .save_box(local.id(), &state)
            .unwrap();
    }
    let rx_restore = bx
        .configure_runtime_logs(true)
        .await
        .unwrap()
        .expect("memory checkpoint restore handles accept runtime logs");
    drop(rx_restore);
    {
        let mut state = local.runtime.box_manager.update_box(local.id()).unwrap();
        state.pending_memory_restore = false;
        local
            .runtime
            .box_manager
            .save_box(local.id(), &state)
            .unwrap();
    }

    // Once the handle is invalidated, configure_runtime_logs rejects further changes.
    local.shutdown_token.cancel();
    let stale = bx.configure_runtime_logs(true).await.err().unwrap();
    assert!(matches!(stale, BoxliteError::InvalidState(_)));

    // Stopping an already-Stopped persistent handle with armed pending_logs drops the sender promptly.
    let persistent = runtime
        .create(
            BoxOptions {
                auto_delete: Some(0),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    let persistent_local = persistent
        .box_backend
        .clone()
        .as_any_arc()
        .downcast::<BoxImpl>()
        .unwrap();
    {
        let mut state = persistent_local
            .runtime
            .box_manager
            .update_box(persistent_local.id())
            .unwrap();
        state.status = crate::runtime::types::BoxStatus::Stopped;
        persistent_local
            .runtime
            .box_manager
            .save_box(persistent_local.id(), &state)
            .unwrap();
    }
    let mut rx_stopped = persistent
        .configure_runtime_logs(true)
        .await
        .unwrap()
        .expect("re-arming on stopped handle succeeds");
    persistent.stop().await.unwrap();
    let stop_err = tokio::time::timeout(Duration::from_secs(1), rx_stopped.recv())
        .await
        .expect("stop() on Stopped handle must release pending_logs")
        .unwrap()
        .unwrap_err();
    assert!(stop_err.to_string().contains("ended before drain"));
}

#[tokio::test]
async fn start_failure_before_builder_handoff_closes_pending_runtime_logs() {
    let temp = TempDir::new_in("/tmp").unwrap();
    let runtime = BoxliteRuntime::new_for_test(BoxliteOptions {
        home_dir: temp.path().to_path_buf(),
        image_registries: vec![],
        ..Default::default()
    })
    .unwrap();
    let bx = runtime.create(BoxOptions::default(), None).await.unwrap();
    let mut rx = bx
        .configure_runtime_logs(true)
        .await
        .unwrap()
        .expect("enabling returns receiver");

    // Force build_live_state to fail on box_manager.update_box() before the
    // pending_logs handoff to BoxBuilder.
    let local = bx
        .box_backend
        .clone()
        .as_any_arc()
        .downcast::<BoxImpl>()
        .unwrap();
    local.runtime.box_manager.remove_box(local.id()).unwrap();

    assert!(bx.start().await.is_err());

    let err = tokio::time::timeout(Duration::from_secs(1), rx.recv())
        .await
        .expect("start() failure before handoff must release pending_logs")
        .expect("unexpected clean EOF on failed start")
        .unwrap_err();
    assert!(err.to_string().contains("ended before drain"));
    assert!(rx.recv().await.is_none());
    drop(bx);
}

#[tokio::test]
async fn removing_configured_box_releases_pending_runtime_logs_while_handle_retained() {
    let temp = TempDir::new_in("/tmp").unwrap();
    let runtime = BoxliteRuntime::new_for_test(BoxliteOptions {
        home_dir: temp.path().to_path_buf(),
        image_registries: vec![],
        ..Default::default()
    })
    .unwrap();
    let bx = runtime.create(BoxOptions::default(), None).await.unwrap();
    let mut rx = bx
        .configure_runtime_logs(true)
        .await
        .unwrap()
        .expect("enabling returns receiver");

    runtime.remove(bx.id().as_str(), false).await.unwrap();

    let first = tokio::time::timeout(Duration::from_secs(1), rx.recv())
        .await
        .expect("removing a Configured box must release pending_logs even if LiteBox is retained")
        .expect("unexpected clean EOF on box removal");
    let err = first.unwrap_err();
    assert!(err.to_string().contains("ended before drain"));
    assert!(rx.recv().await.is_none());
    drop(bx);
}

#[tokio::test]
async fn runtime_shutdown_releases_pending_runtime_logs_on_detached_box() {
    let temp = TempDir::new_in("/tmp").unwrap();
    let runtime = BoxliteRuntime::new_for_test(BoxliteOptions {
        home_dir: temp.path().to_path_buf(),
        image_registries: vec![],
        ..Default::default()
    })
    .unwrap();
    let bx = runtime
        .create(
            BoxOptions {
                detach: true,
                auto_delete: Some(0),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    let mut rx = bx
        .configure_runtime_logs(true)
        .await
        .unwrap()
        .expect("enabling returns receiver");

    runtime.shutdown(None).await.unwrap();

    let err = tokio::time::timeout(Duration::from_secs(1), rx.recv())
        .await
        .expect("runtime.shutdown() must release pending_logs on detached unbooted box")
        .expect("unexpected clean EOF on runtime shutdown")
        .unwrap_err();
    assert!(err.to_string().contains("ended before drain"));
    assert!(rx.recv().await.is_none());
    drop(bx);
}
