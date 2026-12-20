use super::*;
use boxlite_shared::{
    ExecResponse, Execution as ExecutionService, ExecutionServer, KillResponse,
    ListExecutionsRequest, ListExecutionsResponse, ResizeTtyRequest, ResizeTtyResponse,
    SendInputAck,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::{future::Future, pin::Pin, time::Duration};
use tokio::sync::oneshot;
use tokio_stream::StreamExt;
use tonic::{Request, Response, Status, Streaming};

#[derive(Debug)]
struct WaitCall {
    execution_id: String,
    result: oneshot::Sender<Result<WaitResponse, Status>>,
    cancelled: oneshot::Receiver<()>,
}

struct CancelOnDrop(Option<oneshot::Sender<()>>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(());
        }
    }
}

type ExecFrame = Result<ExecStreamResponse, Status>;
type StreamCall = (ExecRequest, mpsc::UnboundedSender<ExecFrame>);

struct RecordingExecutionService {
    execs: mpsc::UnboundedSender<ExecRequest>,
    streams: Option<mpsc::UnboundedSender<StreamCall>>,
    waits: mpsc::UnboundedSender<WaitCall>,
    attaches: mpsc::UnboundedSender<(String, oneshot::Receiver<()>)>,
    attach_pending: Arc<AtomicBool>,
    send_input_started: mpsc::UnboundedSender<()>,
    send_input_calls: Arc<AtomicUsize>,
    send_input_frames: mpsc::UnboundedSender<ExecStdin>,
    send_input_stream_ended: mpsc::UnboundedSender<()>,
    fail_send_input: Arc<AtomicBool>,
}

#[tonic::async_trait]
impl ExecutionService for RecordingExecutionService {
    async fn exec(&self, request: Request<ExecRequest>) -> Result<Response<ExecResponse>, Status> {
        let _ = self.execs.send(request.into_inner());
        Ok(Response::new(ExecResponse {
            execution_id: "exec-1".to_string(),
            pid: 100,
            started_at_ms: 1,
            error: None,
        }))
    }

    type ExecStreamStream = Pin<Box<dyn futures::Stream<Item = ExecFrame> + Send>>;

    async fn exec_stream(
        &self,
        request: Request<ExecRequest>,
    ) -> Result<Response<Self::ExecStreamStream>, Status> {
        let Some(streams) = &self.streams else {
            return Err(Status::unimplemented("legacy guest"));
        };
        let (tx, rx) = mpsc::unbounded_channel();
        streams.send((request.into_inner(), tx)).unwrap();
        let stream = futures::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|frame| (frame, rx))
        });
        Ok(Response::new(Box::pin(stream)))
    }

    async fn list_executions(
        &self,
        _: Request<ListExecutionsRequest>,
    ) -> Result<Response<ListExecutionsResponse>, Status> {
        Err(Status::unimplemented("list is not used by these tests"))
    }

    type AttachStream =
        Pin<Box<dyn futures::Stream<Item = Result<ExecOutput, Status>> + Send + 'static>>;

    async fn attach(
        &self,
        request: Request<AttachRequest>,
    ) -> Result<Response<Self::AttachStream>, Status> {
        let (cancelled_tx, cancelled) = oneshot::channel();
        let _cancel_on_drop = CancelOnDrop(Some(cancelled_tx));
        self.attaches
            .send((request.into_inner().execution_id, cancelled))
            .expect("attach recorder must remain open");
        if self.attach_pending.load(Ordering::SeqCst) {
            std::future::pending().await
        } else {
            let stream: Self::AttachStream = Box::pin(futures::stream::pending());
            Ok(Response::new(stream))
        }
    }

    async fn send_input(
        &self,
        request: Request<Streaming<ExecStdin>>,
    ) -> Result<Response<SendInputAck>, Status> {
        self.send_input_calls.fetch_add(1, Ordering::SeqCst);
        let _ = self.send_input_started.send(());

        if self.fail_send_input.load(Ordering::SeqCst) {
            return Err(Status::internal("mock send_input failure"));
        }

        let mut stream = request.into_inner();
        while let Some(item) = stream.next().await {
            match item {
                Ok(frame) => {
                    let _ = self.send_input_frames.send(frame);
                }
                Err(_) => break,
            }
        }
        let _ = self.send_input_stream_ended.send(());
        Ok(Response::new(SendInputAck {}))
    }

    async fn wait(&self, request: Request<WaitRequest>) -> Result<Response<WaitResponse>, Status> {
        let (result, response) = oneshot::channel();
        let (cancelled_tx, cancelled) = oneshot::channel();
        let mut cancel_on_drop = CancelOnDrop(Some(cancelled_tx));
        self.waits
            .send(WaitCall {
                execution_id: request.into_inner().execution_id,
                result,
                cancelled,
            })
            .expect("wait recorder must remain open");
        let response = response.await.expect("test must supply a wait response");
        cancel_on_drop.0 = None;
        response.map(Response::new)
    }

    async fn kill(&self, _: Request<KillRequest>) -> Result<Response<KillResponse>, Status> {
        Err(Status::unimplemented("kill is not used by these tests"))
    }

    async fn resize_tty(
        &self,
        _: Request<ResizeTtyRequest>,
    ) -> Result<Response<ResizeTtyResponse>, Status> {
        Err(Status::unimplemented("resize is not used by these tests"))
    }
}

struct RpcFixture {
    interface: ExecutionInterface,
    execs: mpsc::UnboundedReceiver<ExecRequest>,
    streams: mpsc::UnboundedReceiver<StreamCall>,
    waits: mpsc::UnboundedReceiver<WaitCall>,
    attaches: mpsc::UnboundedReceiver<(String, oneshot::Receiver<()>)>,
    attach_pending: Arc<AtomicBool>,
    send_input_started: mpsc::UnboundedReceiver<()>,
    send_input_calls: Arc<AtomicUsize>,
    send_input_frames: mpsc::UnboundedReceiver<ExecStdin>,
    send_input_stream_ended: mpsc::UnboundedReceiver<()>,
    fail_send_input: Arc<AtomicBool>,
    server: tokio::task::JoinHandle<()>,
}

impl RpcFixture {
    async fn new() -> Self {
        Self::with_exec_stream(false).await
    }

    async fn with_exec_stream(exec_stream: bool) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (execs_tx, execs) = mpsc::unbounded_channel();
        let (streams_tx, streams) = mpsc::unbounded_channel();
        let (waits_tx, waits) = mpsc::unbounded_channel();
        let (attaches_tx, attaches) = mpsc::unbounded_channel();
        let (send_input_started_tx, send_input_started) = mpsc::unbounded_channel();
        let (send_input_frames_tx, send_input_frames) = mpsc::unbounded_channel();
        let (send_input_stream_ended_tx, send_input_stream_ended) = mpsc::unbounded_channel();
        let attach_pending = Arc::new(AtomicBool::new(true));
        let send_input_calls = Arc::new(AtomicUsize::new(0));
        let fail_send_input = Arc::new(AtomicBool::new(false));
        let service = RecordingExecutionService {
            execs: execs_tx,
            streams: exec_stream.then_some(streams_tx),
            waits: waits_tx,
            attaches: attaches_tx,
            attach_pending: Arc::clone(&attach_pending),
            send_input_started: send_input_started_tx,
            send_input_calls: Arc::clone(&send_input_calls),
            send_input_frames: send_input_frames_tx,
            send_input_stream_ended: send_input_stream_ended_tx,
            fail_send_input: Arc::clone(&fail_send_input),
        };
        let incoming = futures::stream::unfold(listener, |listener| async move {
            let connection = listener.accept().await.map(|(socket, _)| socket);
            Some((connection, listener))
        });
        let server = tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(ExecutionServer::new(service))
                .serve_with_incoming(incoming)
                .await
                .unwrap();
        });
        let channel = Channel::from_shared(format!("http://{address}"))
            .unwrap()
            .connect()
            .await
            .unwrap();
        Self {
            interface: ExecutionInterface::new(channel),
            execs,
            streams,
            waits,
            attaches,
            attach_pending,
            send_input_started,
            send_input_calls,
            send_input_frames,
            send_input_stream_ended,
            fail_send_input,
            server,
        }
    }

    async fn begin_stream(&mut self) -> (ExecComponents, mpsc::UnboundedSender<ExecFrame>) {
        let mut interface = self.interface.clone();
        let exec = tokio::spawn(async move {
            interface
                .exec(BoxCommand::new("command"), CancellationToken::new())
                .await
        });
        let (request, frames) = within_deadline(self.streams.recv()).await.unwrap();
        assert_eq!(request.program, "command");
        send_frame(
            &frames,
            ExecStreamEvent::Started(ExecResponse {
                execution_id: "stream-id".into(),
                ..Default::default()
            }),
        );
        let exec = within_deadline(exec).await.unwrap().unwrap();
        assert_eq!(exec.execution_id, "stream-id");
        (exec, frames)
    }

    async fn next_wait(&mut self) -> WaitCall {
        within_deadline(self.waits.recv())
            .await
            .expect("wait recorder closed before request entered")
    }
}

impl Drop for RpcFixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn within_deadline<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(2), future)
        .await
        .expect("execution RPC did not complete before test deadline")
}

#[tokio::test]
async fn wait_survives_dropping_one_execution_clone() {
    let mut fixture = RpcFixture::new().await;
    let execution = fixture
        .interface
        .control_existing("survivor", CancellationToken::new());
    let survivor = execution.clone();
    let call = fixture.next_wait().await;
    assert_eq!(call.execution_id, "survivor");

    drop(execution);
    call.result
        .send(Ok(WaitResponse {
            exit_code: 42,
            ..Default::default()
        }))
        .unwrap();
    let result = within_deadline(survivor.wait()).await.unwrap();
    assert_eq!(result.exit_code, 42);
    assert_eq!(result.error_message, None);
}

#[tokio::test]
async fn wait_cancels_when_last_execution_clone_drops() {
    let mut fixture = RpcFixture::new().await;
    let execution = fixture
        .interface
        .control_existing("abandoned", CancellationToken::new());
    let last_clone = execution.clone();
    let mut call = fixture.next_wait().await;
    assert_eq!(call.execution_id, "abandoned");

    drop(execution);
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut call.cancelled)
            .await
            .is_err(),
        "dropping one clone must leave the survivor's wait request active"
    );
    drop(last_clone);
    within_deadline(call.cancelled)
        .await
        .expect("server must observe cancellation of the abandoned wait");
}

#[tokio::test]
async fn wait_preserves_sighup_and_sigkill_diagnostics() {
    let mut fixture = RpcFixture::new().await;
    for (execution_id, signal, diagnostic) in [
        ("sighup", libc::SIGHUP, ""),
        ("sigkill", libc::SIGKILL, "guest reported an OOM kill"),
    ] {
        let execution = fixture
            .interface
            .control_existing(execution_id, CancellationToken::new());
        let call = fixture.next_wait().await;
        assert_eq!(call.execution_id, execution_id);
        call.result
            .send(Ok(WaitResponse {
                signal,
                error_message: diagnostic.into(),
                ..Default::default()
            }))
            .unwrap();

        let result = within_deadline(execution.wait()).await.unwrap();
        assert_eq!(result.exit_code, -signal);
        assert_eq!(
            result.error_message.as_deref(),
            (!diagnostic.is_empty()).then_some(diagnostic)
        );
    }
}

#[tokio::test]
async fn wait_rpc_failure_returns_error_without_terminal_result() {
    let mut fixture = RpcFixture::new().await;
    let execution = fixture
        .interface
        .control_existing("rpc-failure", CancellationToken::new());
    let call = fixture.next_wait().await;
    assert_eq!(call.execution_id, "rpc-failure");
    call.result
        .send(Err(Status::unavailable("guest connection lost")))
        .unwrap();

    let error = within_deadline(execution.wait()).await.unwrap_err();
    assert!(matches!(
        &error,
        BoxliteError::Internal(message) if message.contains("no longer observable")
    ));
}

#[tokio::test]
async fn wait_returns_shutdown_sentinel_when_cancelled_concurrently_with_unavailable_rpc() {
    for _ in 0..16 {
        let mut fixture = RpcFixture::new().await;
        let shutdown = CancellationToken::new();
        let execution = fixture
            .interface
            .control_existing("shutdown-race", shutdown.clone());
        let call = fixture.next_wait().await;

        shutdown.cancel();
        let _ = call.result.send(Err(Status::unavailable("VM stopped")));

        let result = within_deadline(execution.wait())
            .await
            .expect("cancelled Wait RPC returning Unavailable must yield shutdown sentinel");
        assert_eq!(result.exit_code, -1);
        assert_eq!(result.error_message, None);
    }
}

#[tokio::test]
async fn wait_for_exit_future_sends_shutdown_sentinel_when_wait_polls_cancel_before_error() {
    struct CancelThenUnavailable {
        shutdown: CancellationToken,
    }

    impl std::future::Future for CancelThenUnavailable {
        type Output = Result<tonic::Response<WaitResponse>, Status>;

        fn poll(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Self::Output> {
            // Cancel inside poll() so the biased shutdown_token.cancelled() branch
            // was still Pending when select! polled it first.
            self.shutdown.cancel();
            std::task::Poll::Ready(Err(Status::unavailable("VM stopped")))
        }
    }

    let shutdown = CancellationToken::new();
    let (result_tx, mut result_rx) = mpsc::unbounded_channel();

    ExecProtocol::wait_for_exit_future(
        CancelThenUnavailable {
            shutdown: shutdown.clone(),
        },
        "cancel-in-poll",
        super::ExitSink::existing(result_tx),
        &shutdown,
    )
    .await;

    let result = result_rx
        .try_recv()
        .expect("Err branch must send shutdown sentinel when token is cancelled");
    assert_eq!(result.exit_code, -1);
    assert_eq!(result.error_message, None);
}

#[tokio::test]
async fn wait_shutdown_preserves_exit_file_fallback_status() {
    let mut fixture = RpcFixture::new().await;
    let shutdown = CancellationToken::new();
    let execution = fixture
        .interface
        .control_existing("shutdown", shutdown.clone());
    let call = fixture.next_wait().await;
    assert_eq!(call.execution_id, "shutdown");

    shutdown.cancel();
    let result = within_deadline(execution.wait()).await.unwrap();
    assert_eq!(result.exit_code, -1);
    assert_eq!(result.error_message, None);
    within_deadline(call.cancelled)
        .await
        .expect("shutdown must cancel the guest wait request");
}

#[tokio::test]
async fn attach_existing_cancels_pending_claim_on_shutdown() {
    let mut fixture = RpcFixture::new().await;
    let shutdown = CancellationToken::new();
    let mut interface = fixture.interface.clone();
    let attach_shutdown = shutdown.clone();
    let attach = tokio::spawn(async move {
        interface
            .attach_existing("pending-attach", false, attach_shutdown)
            .await
    });
    let (execution_id, cancelled) = within_deadline(fixture.attaches.recv()).await.unwrap();
    assert_eq!(execution_id, "pending-attach");

    shutdown.cancel();
    let outcome = within_deadline(attach).await.unwrap();
    assert!(matches!(outcome, Err(BoxliteError::Stopped(_))));
    within_deadline(cancelled)
        .await
        .expect("shutdown must cancel the guest attach request");
    assert!(matches!(
        fixture.waits.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn lazy_stdin_opens_send_input_only_on_first_write_and_sends_eof_on_drop() {
    let mut fixture = RpcFixture::new().await;
    let shutdown = CancellationToken::new();
    let mut components = within_deadline(
        fixture
            .interface
            .exec(BoxCommand::new("/bin/cat"), shutdown),
    )
    .await
    .unwrap();
    let wait_call = fixture.next_wait().await;
    assert_eq!(wait_call.execution_id, "exec-1");

    // Give the background task a chance to poll; SendInput must stay unopened.
    tokio::task::yield_now().await;
    assert_eq!(fixture.send_input_calls.load(Ordering::SeqCst), 0);
    assert!(fixture.send_input_started.try_recv().is_err());

    let stdin_tx = components.stdin_tx.take().expect("exec must wire stdin");
    stdin_tx.send(b"hello ".to_vec()).unwrap();
    within_deadline(fixture.send_input_started.recv())
        .await
        .expect("first write must open SendInput RPC");

    let frame1 = within_deadline(fixture.send_input_frames.recv())
        .await
        .unwrap();
    assert_eq!(frame1.execution_id, "exec-1");
    assert_eq!(frame1.data, b"hello ");
    assert!(!frame1.close);

    stdin_tx.send(b"world".to_vec()).unwrap();
    let frame2 = within_deadline(fixture.send_input_frames.recv())
        .await
        .unwrap();
    assert_eq!(frame2.execution_id, "exec-1");
    assert_eq!(frame2.data, b"world");
    assert!(!frame2.close);

    drop(stdin_tx);
    let eof = within_deadline(fixture.send_input_frames.recv())
        .await
        .unwrap();
    assert_eq!(eof.execution_id, "exec-1");
    assert!(eof.data.is_empty());
    assert!(eof.close);
    within_deadline(fixture.send_input_stream_ended.recv())
        .await
        .unwrap();

    wait_call
        .result
        .send(Ok(WaitResponse {
            exit_code: 0,
            ..Default::default()
        }))
        .unwrap();
    let result = within_deadline(components.result_rx.recv()).await.unwrap();
    assert_eq!(result.exit_code, 0);
    assert_eq!(fixture.send_input_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn lazy_stdin_sends_single_eof_frame_when_closed_without_write() {
    let mut fixture = RpcFixture::new().await;
    let shutdown = CancellationToken::new();
    let mut components = within_deadline(
        fixture
            .interface
            .exec(BoxCommand::new("/bin/true"), shutdown),
    )
    .await
    .unwrap();
    let wait_call = fixture.next_wait().await;

    assert_eq!(fixture.send_input_calls.load(Ordering::SeqCst), 0);

    drop(components.stdin_tx.take().expect("exec must wire stdin"));
    within_deadline(fixture.send_input_started.recv())
        .await
        .expect("dropping stdin_tx without write must open SendInput for EOF");

    let eof = within_deadline(fixture.send_input_frames.recv())
        .await
        .unwrap();
    assert_eq!(eof.execution_id, "exec-1");
    assert!(eof.data.is_empty());
    assert!(eof.close);
    within_deadline(fixture.send_input_stream_ended.recv())
        .await
        .unwrap();
    assert!(fixture.send_input_frames.try_recv().is_err());

    wait_call
        .result
        .send(Ok(WaitResponse {
            exit_code: 0,
            ..Default::default()
        }))
        .unwrap();
    let result = within_deadline(components.result_rx.recv()).await.unwrap();
    assert_eq!(result.exit_code, 0);
}

#[tokio::test]
async fn read_only_attach_and_wait_existing_never_invoke_send_input() {
    let mut fixture = RpcFixture::new().await;
    fixture.attach_pending.store(false, Ordering::SeqCst);
    let shutdown = CancellationToken::new();

    let ro_components = within_deadline(fixture.interface.attach_existing(
        "ro-attach",
        false,
        shutdown.clone(),
    ))
    .await
    .unwrap();
    assert!(ro_components.stdin_tx.is_none());

    let wait_ro = fixture.next_wait().await;
    assert_eq!(wait_ro.execution_id, "ro-attach");
    wait_ro
        .result
        .send(Ok(WaitResponse {
            exit_code: 0,
            ..Default::default()
        }))
        .unwrap();
    let mut ro_result_rx = ro_components.result_rx;
    assert_eq!(
        within_deadline(ro_result_rx.recv())
            .await
            .unwrap()
            .exit_code,
        0
    );

    let mut wait_only_rx = fixture.interface.wait_existing("wait-only", shutdown);
    let wait_only = fixture.next_wait().await;
    assert_eq!(wait_only.execution_id, "wait-only");
    wait_only
        .result
        .send(Ok(WaitResponse {
            exit_code: 7,
            ..Default::default()
        }))
        .unwrap();
    assert_eq!(
        within_deadline(wait_only_rx.recv())
            .await
            .unwrap()
            .exit_code,
        7
    );

    tokio::task::yield_now().await;
    assert_eq!(fixture.send_input_calls.load(Ordering::SeqCst), 0);
    assert!(fixture.send_input_started.try_recv().is_err());
}

#[tokio::test]
async fn stdin_writes_and_eof_succeed_after_wait_returns() {
    let mut fixture = RpcFixture::new().await;
    let shutdown = CancellationToken::new();
    let mut components =
        within_deadline(fixture.interface.exec(BoxCommand::new("/bin/sh"), shutdown))
            .await
            .unwrap();
    let wait_call = fixture.next_wait().await;

    // Complete Wait before any stdin activity.
    wait_call
        .result
        .send(Ok(WaitResponse {
            exit_code: 0,
            ..Default::default()
        }))
        .unwrap();
    let result = within_deadline(components.result_rx.recv()).await.unwrap();
    assert_eq!(result.exit_code, 0);
    assert_eq!(fixture.send_input_calls.load(Ordering::SeqCst), 0);

    // Background task must still be alive to forward stdin and EOF.
    let stdin_tx = components.stdin_tx.take().unwrap();
    stdin_tx.send(b"after-wait".to_vec()).unwrap();
    within_deadline(fixture.send_input_started.recv())
        .await
        .unwrap();

    let frame = within_deadline(fixture.send_input_frames.recv())
        .await
        .unwrap();
    assert_eq!(frame.data, b"after-wait");
    assert!(!frame.close);

    drop(stdin_tx);
    let eof = within_deadline(fixture.send_input_frames.recv())
        .await
        .unwrap();
    assert!(eof.data.is_empty());
    assert!(eof.close);
    within_deadline(fixture.send_input_stream_ended.recv())
        .await
        .unwrap();
}

#[tokio::test]
async fn closing_stdin_without_write_after_wait_returns_sends_eof() {
    let mut fixture = RpcFixture::new().await;
    let shutdown = CancellationToken::new();
    let mut components =
        within_deadline(fixture.interface.exec(BoxCommand::new("/bin/sh"), shutdown))
            .await
            .unwrap();
    let wait_call = fixture.next_wait().await;

    // Complete Wait before any stdin activity.
    wait_call
        .result
        .send(Ok(WaitResponse {
            exit_code: 0,
            ..Default::default()
        }))
        .unwrap();
    let result = within_deadline(components.result_rx.recv()).await.unwrap();
    assert_eq!(result.exit_code, 0);
    assert_eq!(fixture.send_input_calls.load(Ordering::SeqCst), 0);

    // Dropping stdin_tx without writing after Wait must still open SendInput for EOF.
    drop(components.stdin_tx.take().unwrap());
    within_deadline(fixture.send_input_started.recv())
        .await
        .unwrap();

    let eof = within_deadline(fixture.send_input_frames.recv())
        .await
        .unwrap();
    assert!(eof.data.is_empty());
    assert!(eof.close);
    within_deadline(fixture.send_input_stream_ended.recv())
        .await
        .unwrap();
    assert!(fixture.send_input_frames.try_recv().is_err());
}

#[tokio::test]
async fn shutdown_cancels_wait_with_sentinel_and_exits_blocked_send_stdin() {
    // Subcase 1: send_stdin blocked before first write when shutdown fires.
    let mut fixture = RpcFixture::new().await;
    let shutdown = CancellationToken::new();
    let mut components = within_deadline(
        fixture
            .interface
            .exec(BoxCommand::new("/bin/sleep"), shutdown.clone()),
    )
    .await
    .unwrap();
    let wait_call = fixture.next_wait().await;

    shutdown.cancel();
    let sentinel = within_deadline(components.result_rx.recv())
        .await
        .expect("shutdown must deliver sentinel ExecResult");
    assert_eq!(sentinel.exit_code, -1);
    assert_eq!(sentinel.error_message, None);
    within_deadline(wait_call.cancelled)
        .await
        .expect("shutdown must cancel Wait RPC");
    within_deadline(components.stdin_tx.as_ref().unwrap().closed()).await;
    assert_eq!(fixture.send_input_calls.load(Ordering::SeqCst), 0);

    // Subcase 2: send_stdin actively streaming when shutdown fires.
    let mut fixture2 = RpcFixture::new().await;
    let shutdown2 = CancellationToken::new();
    let mut components2 = within_deadline(
        fixture2
            .interface
            .exec(BoxCommand::new("/bin/cat"), shutdown2.clone()),
    )
    .await
    .unwrap();
    let wait_call2 = fixture2.next_wait().await;
    let stdin_tx = components2.stdin_tx.take().unwrap();
    stdin_tx.send(b"partial".to_vec()).unwrap();
    within_deadline(fixture2.send_input_started.recv())
        .await
        .unwrap();
    let frame = within_deadline(fixture2.send_input_frames.recv())
        .await
        .unwrap();
    assert_eq!(frame.data, b"partial");

    shutdown2.cancel();
    let sentinel2 = within_deadline(components2.result_rx.recv()).await.unwrap();
    assert_eq!(sentinel2.exit_code, -1);
    assert_eq!(sentinel2.error_message, None);
    within_deadline(wait_call2.cancelled).await.unwrap();
    within_deadline(fixture2.send_input_stream_ended.recv())
        .await
        .expect("cancelling shutdown must terminate active SendInput stream");
}

#[tokio::test]
async fn dropping_result_rx_cancels_wait_for_exit_without_hanging() {
    let mut fixture = RpcFixture::new().await;
    let shutdown = CancellationToken::new();
    let components = within_deadline(
        fixture
            .interface
            .exec(BoxCommand::new("/bin/cat"), shutdown),
    )
    .await
    .unwrap();
    let wait_call = fixture.next_wait().await;

    drop(components.result_rx);
    within_deadline(wait_call.cancelled)
        .await
        .expect("dropping result_rx must cancel wait_for_exit");

    drop(components.stdin_tx);
    let eof = within_deadline(fixture.send_input_frames.recv())
        .await
        .unwrap();
    assert!(eof.close);
    within_deadline(fixture.send_input_stream_ended.recv())
        .await
        .unwrap();
}

#[tokio::test]
async fn wait_and_send_input_rpc_errors_complete_cleanly() {
    let mut fixture = RpcFixture::new().await;
    fixture.fail_send_input.store(true, Ordering::SeqCst);
    let shutdown = CancellationToken::new();
    let mut components = within_deadline(
        fixture
            .interface
            .exec(BoxCommand::new("/bin/cat"), shutdown),
    )
    .await
    .unwrap();
    let wait_call = fixture.next_wait().await;

    // Trigger SendInput error path.
    let stdin_tx = components.stdin_tx.take().unwrap();
    stdin_tx.send(b"x".to_vec()).unwrap();
    within_deadline(fixture.send_input_started.recv())
        .await
        .unwrap();
    within_deadline(stdin_tx.closed()).await;

    // Trigger Wait error path: result_rx closes with no ExecResult.
    wait_call
        .result
        .send(Err(Status::unavailable("transport closed")))
        .unwrap();
    assert!(within_deadline(components.result_rx.recv()).await.is_none());
}

fn send_frame(frames: &mpsc::UnboundedSender<ExecFrame>, event: ExecStreamEvent) {
    frames
        .send(Ok(ExecStreamResponse { event: Some(event) }))
        .unwrap();
}

#[tokio::test]
async fn exec_stream_preserves_utf8_early_exit_and_lazy_stdin() {
    let mut fixture = RpcFixture::with_exec_stream(true).await;
    let (mut exec, frames) = fixture.begin_stream().await;
    let status = WaitResponse {
        signal: libc::SIGKILL,
        error_message: "init exited".into(),
        ..Default::default()
    };
    let stdout = |data: &[u8], offset| {
        ExecStreamEvent::Output(ExecOutput {
            event: Some(exec_output::Event::Stdout(boxlite_shared::Stdout {
                data: data.to_vec(),
                offset: Some(offset),
                total_bytes: None,
            })),
        })
    };
    send_frame(&frames, stdout(&[b'a', 0xe2], 0));
    assert_eq!(
        within_deadline(exec.stdout_rx.recv()).await.as_deref(),
        Some("a")
    );
    send_frame(&frames, ExecStreamEvent::ProcessExited(status.clone()));
    let result = within_deadline(exec.result_rx.recv()).await.unwrap();
    assert_eq!(result.exit_code, -libc::SIGKILL);
    assert_eq!(result.error_message.as_deref(), Some("init exited"));
    assert_eq!(fixture.send_input_calls.load(Ordering::SeqCst), 0);
    let stdin = exec.stdin_tx.take().unwrap();
    stdin.send(b"after exit".to_vec()).unwrap();
    drop(stdin);
    let input = within_deadline(fixture.send_input_frames.recv())
        .await
        .unwrap();
    assert_eq!(input.execution_id, "stream-id");
    assert_eq!(input.data, b"after exit");
    assert!(!input.close);
    assert!(
        within_deadline(fixture.send_input_frames.recv())
            .await
            .unwrap()
            .close
    );

    send_frame(&frames, stdout(&[0x94, 0x80], 2));
    send_frame(
        &frames,
        ExecStreamEvent::Output(ExecOutput {
            event: Some(exec_output::Event::Stderr(boxlite_shared::Stderr {
                data: b"diagnostic".to_vec(),
                ..Default::default()
            })),
        }),
    );
    send_frame(&frames, ExecStreamEvent::Exit(status));
    assert_eq!(
        within_deadline(exec.stdout_rx.recv()).await.as_deref(),
        Some("─")
    );
    assert_eq!(
        within_deadline(exec.stderr_rx.recv()).await.as_deref(),
        Some("diagnostic")
    );
    assert!(within_deadline(exec.stdout_rx.recv()).await.is_none());
    assert!(within_deadline(exec.result_rx.recv()).await.is_none());
    assert!(fixture.execs.try_recv().is_err());
    assert!(fixture.attaches.try_recv().is_err());
    assert!(fixture.waits.try_recv().is_err());
}

#[tokio::test]
async fn output_failure_closes_channels_before_exec_stream_exit() {
    let mut fixture = RpcFixture::with_exec_stream(true).await;
    let (mut exec, frames) = fixture.begin_stream().await;
    send_frame(
        &frames,
        ExecStreamEvent::OutputFinished(boxlite_shared::ExecStreamOutputFinished {
            diagnostic: "Attach stream error: reader failed".into(),
        }),
    );
    assert!(within_deadline(exec.stdout_rx.recv()).await.is_none());
    assert_eq!(
        within_deadline(exec.stderr_rx.recv()).await.as_deref(),
        Some("Attach stream error: reader failed")
    );
    assert!(within_deadline(exec.stderr_rx.recv()).await.is_none());
    assert!(matches!(
        exec.result_rx.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    send_frame(
        &frames,
        ExecStreamEvent::Exit(WaitResponse {
            exit_code: 42,
            ..Default::default()
        }),
    );
    assert_eq!(
        within_deadline(exec.result_rx.recv())
            .await
            .unwrap()
            .exit_code,
        42
    );
}

#[tokio::test]
async fn exec_stream_unimplemented_falls_back_to_exec_attach_and_wait() {
    let mut fixture = RpcFixture::new().await;
    let shutdown = CancellationToken::new();
    let mut exec = within_deadline(
        fixture
            .interface
            .exec(BoxCommand::new("legacy"), shutdown.clone()),
    )
    .await
    .unwrap();
    assert_eq!(exec.execution_id, "exec-1");
    assert_eq!(
        within_deadline(fixture.execs.recv()).await.unwrap().program,
        "legacy"
    );
    let (id, _) = within_deadline(fixture.attaches.recv()).await.unwrap();
    assert_eq!(id, "exec-1");
    let call = fixture.next_wait().await;
    assert_eq!(call.execution_id, "exec-1");
    call.result
        .send(Ok(WaitResponse {
            exit_code: 17,
            ..Default::default()
        }))
        .unwrap();
    assert_eq!(
        within_deadline(exec.result_rx.recv())
            .await
            .unwrap()
            .exit_code,
        17
    );
    shutdown.cancel();
}

#[tokio::test]
async fn exec_stream_trailers_unimplemented_falls_back_to_exec_attach_and_wait() {
    let mut fixture = RpcFixture::with_exec_stream(true).await;
    let mut interface = fixture.interface.clone();
    let shutdown = CancellationToken::new();
    let exec_shutdown = shutdown.clone();
    let exec_task = tokio::spawn(async move {
        interface
            .exec(BoxCommand::new("legacy-trailers"), exec_shutdown)
            .await
    });
    let (request, frames) = within_deadline(fixture.streams.recv()).await.unwrap();
    assert_eq!(request.program, "legacy-trailers");
    frames
        .send(Err(Status::unimplemented("trailers unimplemented")))
        .unwrap();

    let mut exec = within_deadline(exec_task).await.unwrap().unwrap();
    assert_eq!(exec.execution_id, "exec-1");
    assert_eq!(
        within_deadline(fixture.execs.recv()).await.unwrap().program,
        "legacy-trailers"
    );
    let (id, _) = within_deadline(fixture.attaches.recv()).await.unwrap();
    assert_eq!(id, "exec-1");
    let call = fixture.next_wait().await;
    call.result
        .send(Ok(WaitResponse {
            exit_code: 23,
            ..Default::default()
        }))
        .unwrap();
    assert_eq!(
        within_deadline(exec.result_rx.recv())
            .await
            .unwrap()
            .exit_code,
        23
    );
    shutdown.cancel();
}

#[tokio::test]
async fn exec_stream_missing_started_frame_errors() {
    let mut fixture = RpcFixture::with_exec_stream(true).await;
    let mut interface = fixture.interface.clone();
    let exec_task = tokio::spawn(async move {
        interface
            .exec(BoxCommand::new("missing-started"), CancellationToken::new())
            .await
    });
    let (_, frames) = within_deadline(fixture.streams.recv()).await.unwrap();
    send_frame(
        &frames,
        ExecStreamEvent::Exit(WaitResponse {
            exit_code: 0,
            ..Default::default()
        }),
    );
    let err = match within_deadline(exec_task).await.unwrap() {
        Ok(_) => panic!("expected missing started frame error"),
        Err(err) => err,
    };
    assert!(matches!(err, BoxliteError::Internal(ref msg) if msg.contains("started frame")));
    assert!(fixture.execs.try_recv().is_err());
}

#[tokio::test]
async fn exec_stream_empty_execution_id_errors() {
    let mut fixture = RpcFixture::with_exec_stream(true).await;
    let mut interface = fixture.interface.clone();
    let exec_task = tokio::spawn(async move {
        interface
            .exec(BoxCommand::new("empty-id"), CancellationToken::new())
            .await
    });
    let (_, frames) = within_deadline(fixture.streams.recv()).await.unwrap();
    send_frame(&frames, ExecStreamEvent::Started(ExecResponse::default()));
    let err = match within_deadline(exec_task).await.unwrap() {
        Ok(_) => panic!("expected empty execution_id error"),
        Err(err) => err,
    };
    assert!(matches!(err, BoxliteError::Internal(ref msg) if msg.contains("execution ID")));
}

#[tokio::test]
async fn exec_stream_unexpected_started_ends_without_recovery_and_unknown_event_is_ignored() {
    // Subcase 1: duplicate Started after handshake ends without Wait recovery.
    let mut fixture = RpcFixture::with_exec_stream(true).await;
    let (mut exec, frames) = fixture.begin_stream().await;
    send_frame(&frames, ExecStreamEvent::Started(ExecResponse::default()));
    assert_eq!(
        within_deadline(exec.stderr_rx.recv()).await.as_deref(),
        Some("ExecStream received an unexpected frame")
    );
    assert!(within_deadline(exec.result_rx.recv()).await.is_none());
    assert!(fixture.waits.try_recv().is_err());

    // Subcase 2: unknown event (None) is ignored and subsequent Output/Exit succeed.
    let mut fixture = RpcFixture::with_exec_stream(true).await;
    let (mut exec, frames) = fixture.begin_stream().await;
    frames.send(Ok(ExecStreamResponse { event: None })).unwrap();
    send_frame(
        &frames,
        ExecStreamEvent::Output(ExecOutput {
            event: Some(exec_output::Event::Stdout(boxlite_shared::Stdout {
                data: b"after-unknown".to_vec(),
                ..Default::default()
            })),
        }),
    );
    send_frame(
        &frames,
        ExecStreamEvent::Exit(WaitResponse {
            exit_code: 7,
            ..Default::default()
        }),
    );
    assert_eq!(
        within_deadline(exec.stdout_rx.recv()).await.as_deref(),
        Some("after-unknown")
    );
    assert!(within_deadline(exec.stdout_rx.recv()).await.is_none());
    assert_eq!(
        within_deadline(exec.result_rx.recv())
            .await
            .unwrap()
            .exit_code,
        7
    );
    assert!(fixture.waits.try_recv().is_err());
}

#[tokio::test]
async fn exec_stream_eof_without_exit_recovers_via_wait() {
    let mut fixture = RpcFixture::with_exec_stream(true).await;
    let (mut exec, frames) = fixture.begin_stream().await;
    drop(frames);

    assert_eq!(
        within_deadline(exec.stderr_rx.recv()).await.as_deref(),
        Some("ExecStream ended without a final exit frame")
    );
    let call = fixture.next_wait().await;
    assert_eq!(call.execution_id, "stream-id");
    call.result
        .send(Ok(WaitResponse {
            exit_code: 9,
            ..Default::default()
        }))
        .unwrap();
    assert_eq!(
        within_deadline(exec.result_rx.recv())
            .await
            .unwrap()
            .exit_code,
        9
    );
}

#[tokio::test]
async fn exec_stream_shutdown_cancellation_behavior() {
    // Subcase 1: pre-cancelled shutdown_token fails before dispatching any RPC.
    let mut fixture = RpcFixture::with_exec_stream(true).await;
    let shutdown = CancellationToken::new();
    shutdown.cancel();
    let err = match within_deadline(
        fixture
            .interface
            .exec(BoxCommand::new("pre-cancelled"), shutdown),
    )
    .await
    {
        Ok(_) => panic!("expected shutdown cancellation error before dispatch"),
        Err(err) => err,
    };
    assert!(matches!(err, BoxliteError::Stopped(_)));
    assert!(fixture.streams.try_recv().is_err());
    assert!(fixture.execs.try_recv().is_err());

    // Subcase 2: shutdown cancelled while exec_stream handshake is in flight
    // completes Started, returns real execution_id, and sends -1 sentinel.
    let mut fixture = RpcFixture::with_exec_stream(true).await;
    let mut interface = fixture.interface.clone();
    let shutdown = CancellationToken::new();
    let exec_shutdown = shutdown.clone();
    let exec_task = tokio::spawn(async move {
        interface
            .exec(BoxCommand::new("cancel-in-flight"), exec_shutdown)
            .await
    });
    let (_, frames) = within_deadline(fixture.streams.recv()).await.unwrap();
    shutdown.cancel();
    send_frame(
        &frames,
        ExecStreamEvent::Started(ExecResponse {
            execution_id: "in-flight-id".into(),
            ..Default::default()
        }),
    );
    let mut exec = within_deadline(exec_task).await.unwrap().unwrap();
    assert_eq!(exec.execution_id, "in-flight-id");
    let result = within_deadline(exec.result_rx.recv()).await.unwrap();
    assert_eq!(result.exit_code, -1);
    assert!(result.error_message.is_none());
    assert!(within_deadline(exec.result_rx.recv()).await.is_none());
    assert!(fixture.execs.try_recv().is_err());
    assert!(fixture.waits.try_recv().is_err());

    // Subcase 3: shutdown cancelled while stream is running sends -1 sentinel.
    let mut fixture = RpcFixture::with_exec_stream(true).await;
    let mut interface = fixture.interface.clone();
    let shutdown = CancellationToken::new();
    let exec_shutdown = shutdown.clone();
    let exec_task = tokio::spawn(async move {
        interface
            .exec(BoxCommand::new("cancel-running"), exec_shutdown)
            .await
    });
    let (_, frames) = within_deadline(fixture.streams.recv()).await.unwrap();
    send_frame(
        &frames,
        ExecStreamEvent::Started(ExecResponse {
            execution_id: "stream-cancel".into(),
            ..Default::default()
        }),
    );
    let mut exec = within_deadline(exec_task).await.unwrap().unwrap();
    shutdown.cancel();
    let result = within_deadline(exec.result_rx.recv()).await.unwrap();
    assert_eq!(result.exit_code, -1);
    assert!(result.error_message.is_none());
    assert!(within_deadline(exec.result_rx.recv()).await.is_none());

    // Subcase 4: shutdown cancelled before Unimplemented fallback skips legacy exec.
    let mut fixture = RpcFixture::with_exec_stream(true).await;
    let mut interface = fixture.interface.clone();
    let shutdown = CancellationToken::new();
    let exec_shutdown = shutdown.clone();
    let exec_task = tokio::spawn(async move {
        interface
            .exec(BoxCommand::new("cancel-before-fallback"), exec_shutdown)
            .await
    });
    let (_, frames) = within_deadline(fixture.streams.recv()).await.unwrap();
    shutdown.cancel();
    frames
        .send(Err(Status::unimplemented("legacy guest")))
        .unwrap();
    let err = match within_deadline(exec_task).await.unwrap() {
        Ok(_) => panic!("expected shutdown cancellation error before fallback"),
        Err(err) => err,
    };
    assert!(matches!(err, BoxliteError::Stopped(_)));
    assert!(fixture.execs.try_recv().is_err());
}

#[tokio::test]
async fn dropping_exec_stream_output_releases_the_reader_but_wait_still_works() {
    let mut fixture = RpcFixture::with_exec_stream(true).await;
    let (exec, frames) = fixture.begin_stream().await;
    let mut result = exec.result_rx;
    drop(exec.stdout_rx);
    drop(exec.stderr_rx);

    let call = fixture.next_wait().await;
    assert_eq!(call.execution_id, "stream-id");
    within_deadline(frames.closed()).await;
    call.result
        .send(Ok(WaitResponse {
            exit_code: 3,
            ..Default::default()
        }))
        .unwrap();
    assert_eq!(within_deadline(result.recv()).await.unwrap().exit_code, 3);
    assert!(fixture.execs.try_recv().is_err());
    assert!(fixture.attaches.try_recv().is_err());
}

#[tokio::test]
async fn exec_stream_never_retries_after_started() {
    let mut fixture = RpcFixture::with_exec_stream(true).await;
    let (mut exec, frames) = fixture.begin_stream().await;
    frames
        .send(Err(Status::unimplemented("too late to retry")))
        .unwrap();
    assert!(within_deadline(exec.result_rx.recv()).await.is_none());
    assert!(fixture.execs.try_recv().is_err());
    assert!(fixture.waits.try_recv().is_err());
}

#[tokio::test]
async fn exec_stream_transport_error_before_started_errors_without_replay() {
    let mut fixture = RpcFixture::with_exec_stream(true).await;
    let mut interface = fixture.interface.clone();
    let exec_task = tokio::spawn(async move {
        interface
            .exec(
                BoxCommand::new("unavailable-before"),
                CancellationToken::new(),
            )
            .await
    });
    let (_, frames) = within_deadline(fixture.streams.recv()).await.unwrap();
    frames
        .send(Err(Status::unavailable("transport down")))
        .unwrap();
    let err = match within_deadline(exec_task).await.unwrap() {
        Ok(_) => panic!("expected transport error before started"),
        Err(err) => err,
    };
    assert!(matches!(err, BoxliteError::Rpc(_)));
    assert!(fixture.execs.try_recv().is_err());
    assert!(fixture.waits.try_recv().is_err());
}

#[tokio::test]
async fn exec_stream_transport_error_after_started_recovers_via_wait_without_replay() {
    let mut fixture = RpcFixture::with_exec_stream(true).await;
    let (mut exec, frames) = fixture.begin_stream().await;
    frames
        .send(Err(Status::unavailable("transport reset")))
        .unwrap();

    let stderr = within_deadline(exec.stderr_rx.recv()).await.unwrap();
    assert!(stderr.contains("ExecStream failed:"));
    assert!(stderr.contains("transport reset"));

    let call = fixture.next_wait().await;
    assert_eq!(call.execution_id, "stream-id");
    call.result
        .send(Ok(WaitResponse {
            exit_code: 11,
            ..Default::default()
        }))
        .unwrap();
    assert_eq!(
        within_deadline(exec.result_rx.recv())
            .await
            .unwrap()
            .exit_code,
        11
    );
    assert!(fixture.execs.try_recv().is_err());
    assert!(fixture.waits.try_recv().is_err());
}

#[tokio::test]
async fn exec_stream_started_exec_error_maps_without_fallback_or_wait() {
    let mut fixture = RpcFixture::with_exec_stream(true).await;
    let mut interface = fixture.interface.clone();
    let exec_task = tokio::spawn(async move {
        interface
            .exec(BoxCommand::new("bad-user"), CancellationToken::new())
            .await
    });
    let (_, frames) = within_deadline(fixture.streams.recv()).await.unwrap();
    send_frame(
        &frames,
        ExecStreamEvent::Started(ExecResponse {
            execution_id: String::new(),
            error: Some(boxlite_shared::ExecError {
                reason: "invalid_argument".into(),
                detail: "User 'nobody-here' not found".into(),
            }),
            ..Default::default()
        }),
    );
    let err = match within_deadline(exec_task).await.unwrap() {
        Ok(_) => panic!("expected invalid_argument error from Started"),
        Err(err) => err,
    };
    assert!(matches!(
        err,
        BoxliteError::InvalidArgument(ref msg) if msg == "User 'nobody-here' not found"
    ));
    assert!(fixture.execs.try_recv().is_err());
    assert!(fixture.waits.try_recv().is_err());
}

#[tokio::test]
async fn exec_stream_empty_output_finished_and_post_process_exited_eof_or_shutdown() {
    // Subcase 1: empty diagnostic OutputFinished closes stdout/stderr cleanly,
    // and EOF after ProcessExited does not duplicate result or trigger Wait.
    let mut fixture = RpcFixture::with_exec_stream(true).await;
    let (mut exec, frames) = fixture.begin_stream().await;
    send_frame(
        &frames,
        ExecStreamEvent::OutputFinished(boxlite_shared::ExecStreamOutputFinished {
            diagnostic: String::new(),
        }),
    );
    assert!(within_deadline(exec.stdout_rx.recv()).await.is_none());
    assert!(within_deadline(exec.stderr_rx.recv()).await.is_none());
    send_frame(
        &frames,
        ExecStreamEvent::ProcessExited(WaitResponse {
            exit_code: 5,
            ..Default::default()
        }),
    );
    assert_eq!(
        within_deadline(exec.result_rx.recv())
            .await
            .unwrap()
            .exit_code,
        5
    );
    drop(frames);
    assert!(within_deadline(exec.result_rx.recv()).await.is_none());
    assert!(fixture.waits.try_recv().is_err());

    // Subcase 2: shutdown after ProcessExited does not send a duplicate -1 sentinel.
    let mut fixture = RpcFixture::with_exec_stream(true).await;
    let mut interface = fixture.interface.clone();
    let shutdown = CancellationToken::new();
    let exec_shutdown = shutdown.clone();
    let exec_task = tokio::spawn(async move {
        interface
            .exec(BoxCommand::new("exited-then-shutdown"), exec_shutdown)
            .await
    });
    let (_, frames) = within_deadline(fixture.streams.recv()).await.unwrap();
    send_frame(
        &frames,
        ExecStreamEvent::Started(ExecResponse {
            execution_id: "exited-id".into(),
            ..Default::default()
        }),
    );
    let mut exec = within_deadline(exec_task).await.unwrap().unwrap();
    send_frame(
        &frames,
        ExecStreamEvent::ProcessExited(WaitResponse {
            exit_code: 0,
            ..Default::default()
        }),
    );
    assert_eq!(
        within_deadline(exec.result_rx.recv())
            .await
            .unwrap()
            .exit_code,
        0
    );
    shutdown.cancel();
    assert!(within_deadline(exec.result_rx.recv()).await.is_none());
    assert!(fixture.waits.try_recv().is_err());
}

#[tokio::test]
async fn telemetry_only_completes_a_guest_exit_even_when_both_results_are_minus_one() {
    let receiver = crate::telemetry::receiver::Receiver::bind().await;
    let home = tempfile::tempdir().unwrap();
    let collector = Arc::new(receiver.start(home.path(), crate::telemetry::Sdk::Rust));
    let id = crate::BoxIDMint::mint();
    for cancel in [true, false] {
        let mut fixture = RpcFixture::with_exec_stream(true).await;
        let mut interface = fixture.interface.clone();
        let shutdown = CancellationToken::new();
        let cancel_rpc = shutdown.clone();
        let observer = collector.clone();
        let id = id.clone();
        let task = tokio::spawn(async move {
            interface
                .exec_observed(BoxCommand::new("private-command"), cancel_rpc, || {
                    observer.accepted(&id)
                })
                .await
        });
        let (_, frames) = within_deadline(fixture.streams.recv()).await.unwrap();
        receiver.idle().await;
        send_frame(
            &frames,
            ExecStreamEvent::Started(ExecResponse {
                execution_id: "private-exec-id".into(),
                ..Default::default()
            }),
        );
        let mut exec = within_deadline(task).await.unwrap().unwrap();
        let start = receiver.next().await;
        assert_eq!(start.body["events"][0]["event"], "box.exec");
        assert!(!start.body.to_string().contains("private-"));
        let parent = start.body["events"][0]["event_id"].clone();
        start.accept().await;
        if cancel {
            shutdown.cancel();
        } else {
            drop(frames);
            let wait = fixture.next_wait().await;
            wait.result
                .send(Ok(WaitResponse {
                    signal: 1,
                    error_message: "private-diagnostic".into(),
                    ..Default::default()
                }))
                .unwrap();
        }
        let result = within_deadline(exec.result_rx.recv()).await.unwrap();
        assert_eq!(result.exit_code, -1);
        if !cancel {
            let exit = receiver.next().await;
            assert!(!exit.body.to_string().contains("private-"));
            let event = &exit.body["events"][0];
            assert_eq!(event["event"], "box.exec.completed");
            assert_eq!(event["exec_event_id"], parent);
            assert_eq!(event["exit_code"], -1);
            assert_eq!(event["success"], false);
            exit.accept().await;
        }
        receiver.idle().await;
    }
    collector.finish();
}
