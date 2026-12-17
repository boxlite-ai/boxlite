use super::*;
use crate::BoxCommand;
use crate::disk::{Disk, DiskFormat};
use crate::litebox::box_impl::{BoxImpl, LiveState};
use crate::metrics::BoxMetricsStorage;
use crate::portal::GuestSession;
use crate::vmm::controller::{VmmHandler, VmmMetrics};
use boxlite_shared::{
    AttachRequest, BoxTransport, ExecOutput, ExecRequest, ExecResponse, ExecStdin,
    ExecStreamResponse, Execution as ExecutionService, ExecutionInfo as GuestExecutionInfo,
    ExecutionServer, KillRequest, KillResponse, ListExecutionsRequest, ListExecutionsResponse,
    ResizeTtyRequest, ResizeTtyResponse, SendInputAck, WaitRequest, WaitResponse,
    exec_stream_response::Event as ExecStreamEvent,
};
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;
use tokio::net::UnixListener;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tonic::{Request, Response, Status, Streaming};

struct DummyVmmHandler;

impl VmmHandler for DummyVmmHandler {
    fn stop(&mut self) -> BoxliteResult<()> {
        Ok(())
    }

    fn metrics(&self) -> BoxliteResult<VmmMetrics> {
        Ok(VmmMetrics::default())
    }

    fn is_running(&self) -> bool {
        true
    }

    fn pid(&self) -> u32 {
        0
    }
}

type ExecFrame = Result<ExecStreamResponse, Status>;
type WaitResponder = tokio::sync::oneshot::Sender<Result<WaitResponse, Status>>;
type ListExecutionsFn = Arc<
    dyn Fn() -> Pin<Box<dyn std::future::Future<Output = Vec<GuestExecutionInfo>> + Send>>
        + Send
        + Sync,
>;

struct MockExecService {
    streams: mpsc::UnboundedSender<mpsc::UnboundedSender<ExecFrame>>,
    wait_entered: mpsc::UnboundedSender<String>,
    wait_responders: mpsc::UnboundedSender<WaitResponder>,
    list_executions_fn: Option<ListExecutionsFn>,
}

#[tonic::async_trait]
impl ExecutionService for MockExecService {
    async fn exec(&self, _: Request<ExecRequest>) -> Result<Response<ExecResponse>, Status> {
        Err(Status::unimplemented("exec_stream is used"))
    }

    type ExecStreamStream = Pin<Box<dyn futures::Stream<Item = ExecFrame> + Send>>;

    async fn exec_stream(
        &self,
        _: Request<ExecRequest>,
    ) -> Result<Response<Self::ExecStreamStream>, Status> {
        let (tx, rx) = mpsc::unbounded_channel();
        let _ = self.streams.send(tx);
        let stream = futures::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|frame| (frame, rx))
        });
        Ok(Response::new(Box::pin(stream)))
    }

    async fn list_executions(
        &self,
        _: Request<ListExecutionsRequest>,
    ) -> Result<Response<ListExecutionsResponse>, Status> {
        let executions = match &self.list_executions_fn {
            Some(f) => f().await,
            None => Vec::new(),
        };
        Ok(Response::new(ListExecutionsResponse { executions }))
    }

    type AttachStream =
        Pin<Box<dyn futures::Stream<Item = Result<ExecOutput, Status>> + Send + 'static>>;

    async fn attach(
        &self,
        _: Request<AttachRequest>,
    ) -> Result<Response<Self::AttachStream>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn send_input(
        &self,
        _: Request<Streaming<ExecStdin>>,
    ) -> Result<Response<SendInputAck>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn wait(&self, req: Request<WaitRequest>) -> Result<Response<WaitResponse>, Status> {
        let _ = self.wait_entered.send(req.into_inner().execution_id);
        let (tx, rx) = tokio::sync::oneshot::channel();
        if self.wait_responders.send(tx).is_ok()
            && let Ok(outcome) = rx.await
        {
            return outcome.map(Response::new);
        }
        // Keep wait pending if called after stream disconnect without a responder.
        std::future::pending::<()>().await;
        unreachable!()
    }

    async fn kill(&self, _: Request<KillRequest>) -> Result<Response<KillResponse>, Status> {
        Ok(Response::new(KillResponse::default()))
    }

    async fn resize_tty(
        &self,
        _: Request<ResizeTtyRequest>,
    ) -> Result<Response<ResizeTtyResponse>, Status> {
        Ok(Response::new(ResizeTtyResponse::default()))
    }

    type SubscribeLogsStream = futures::stream::Empty<Result<boxlite_shared::LogEvent, Status>>;

    async fn subscribe_logs(
        &self,
        _: Request<Streaming<boxlite_shared::LogRequest>>,
    ) -> Result<Response<Self::SubscribeLogsStream>, Status> {
        Err(Status::unimplemented("not used"))
    }
}

fn spawn_mock_exec_server(
    socket_path: &Path,
) -> (
    mpsc::UnboundedReceiver<mpsc::UnboundedSender<ExecFrame>>,
    mpsc::UnboundedReceiver<String>,
    mpsc::UnboundedReceiver<WaitResponder>,
    JoinHandle<()>,
) {
    spawn_mock_exec_server_with_list_executions(socket_path, None)
}

fn spawn_mock_exec_server_with_list_executions(
    socket_path: &Path,
    list_executions_fn: Option<ListExecutionsFn>,
) -> (
    mpsc::UnboundedReceiver<mpsc::UnboundedSender<ExecFrame>>,
    mpsc::UnboundedReceiver<String>,
    mpsc::UnboundedReceiver<WaitResponder>,
    JoinHandle<()>,
) {
    if let Some(parent) = socket_path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    if socket_path.exists() {
        std::fs::remove_file(socket_path).unwrap();
    }
    let listener = UnixListener::bind(socket_path).unwrap();
    let incoming = futures::stream::unfold(listener, |listener| async move {
        let item = listener.accept().await.map(|(stream, _)| stream);
        Some((item, listener))
    });
    let (streams_tx, streams_rx) = mpsc::unbounded_channel();
    let (wait_entered_tx, wait_entered_rx) = mpsc::unbounded_channel();
    let (wait_responders_tx, wait_responders_rx) = mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let _ = tonic::transport::Server::builder()
            .add_service(ExecutionServer::new(MockExecService {
                streams: streams_tx,
                wait_entered: wait_entered_tx,
                wait_responders: wait_responders_tx,
                list_executions_fn,
            }))
            .serve_with_incoming(incoming)
            .await;
    });
    (streams_rx, wait_entered_rx, wait_responders_rx, server)
}

async fn setup_running_box_with_mock_exec_and_wait_control(
    home: &TempDir,
) -> (
    Arc<RuntimeImpl>,
    LiteBox,
    BoxID,
    mpsc::UnboundedReceiver<mpsc::UnboundedSender<ExecFrame>>,
    mpsc::UnboundedReceiver<String>,
    mpsc::UnboundedReceiver<WaitResponder>,
    JoinHandle<()>,
) {
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().to_owned(),
        ..Default::default()
    })
    .unwrap();

    let handle = runtime
        .create(
            BoxOptions {
                auto_delete: Some(0),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    let box_id = handle.id().clone();

    let box_impl = runtime
        .cached_box_impl(&box_id)
        .expect("created box must be cached");

    let sock_path = box_impl.config.box_home.join("exec.sock");
    let (streams_rx, wait_entered_rx, wait_responders_rx, server) =
        spawn_mock_exec_server(&sock_path);

    {
        let mut state = box_impl.state.write();
        state.status = BoxStatus::Running;
        state.mark_started();
        runtime.box_manager.save_box(&box_id, &state).unwrap();
    }

    let live = LiveState::new(
        Arc::new(Mutex::new(Box::new(DummyVmmHandler))),
        GuestSession::new(BoxTransport::unix(sock_path)),
        None,
        None,
        BoxMetricsStorage::new(),
        Disk::new(
            box_impl.config.box_home.join("container.qcow2"),
            DiskFormat::Qcow2,
            true,
        ),
        None,
        #[cfg(target_os = "linux")]
        None,
    );
    assert!(box_impl.set_live_for_test(live));

    (
        runtime,
        handle,
        box_id,
        streams_rx,
        wait_entered_rx,
        wait_responders_rx,
        server,
    )
}

async fn setup_running_box_with_mock_exec_and_wait_signal(
    home: &TempDir,
) -> (
    Arc<RuntimeImpl>,
    LiteBox,
    BoxID,
    mpsc::UnboundedReceiver<mpsc::UnboundedSender<ExecFrame>>,
    mpsc::UnboundedReceiver<String>,
    JoinHandle<()>,
) {
    let (runtime, handle, box_id, streams_rx, wait_entered_rx, _wait_responders_rx, server) =
        setup_running_box_with_mock_exec_and_wait_control(home).await;
    (runtime, handle, box_id, streams_rx, wait_entered_rx, server)
}

async fn setup_running_box_with_mock_exec(
    home: &TempDir,
) -> (
    Arc<RuntimeImpl>,
    LiteBox,
    BoxID,
    mpsc::UnboundedReceiver<mpsc::UnboundedSender<ExecFrame>>,
    JoinHandle<()>,
) {
    let (runtime, handle, box_id, streams_rx, _wait_entered_rx, server) =
        setup_running_box_with_mock_exec_and_wait_signal(home).await;
    (runtime, handle, box_id, streams_rx, server)
}

fn send_started(frames: &mpsc::UnboundedSender<ExecFrame>, execution_id: &str) {
    frames
        .send(Ok(ExecStreamResponse {
            event: Some(ExecStreamEvent::Started(ExecResponse {
                execution_id: execution_id.to_string(),
                pid: 123,
                started_at_ms: 1,
                error: None,
            })),
        }))
        .unwrap();
}

fn send_exit(frames: &mpsc::UnboundedSender<ExecFrame>, exit_code: i32) {
    frames
        .send(Ok(ExecStreamResponse {
            event: Some(ExecStreamEvent::Exit(WaitResponse {
                exit_code,
                ..Default::default()
            })),
        }))
        .unwrap();
}

fn send_stdout(frames: &mpsc::UnboundedSender<ExecFrame>, text: &str) {
    frames
        .send(Ok(ExecStreamResponse {
            event: Some(ExecStreamEvent::Output(ExecOutput {
                event: Some(boxlite_shared::exec_output::Event::Stdout(
                    boxlite_shared::Stdout {
                        data: text.as_bytes().to_vec(),
                        offset: None,
                        total_bytes: None,
                    },
                )),
            })),
        }))
        .unwrap();
}

#[tokio::test]
async fn force_remove_cancels_in_flight_exec_wait_with_retained_handle() {
    let home = TempDir::new_in("/tmp").unwrap();
    let (runtime, handle, box_id, mut streams_rx, server) =
        setup_running_box_with_mock_exec(&home).await;

    let exec_fut = handle.exec(BoxCommand::new("sleep").arg("3600"));
    let (execution, frames) = tokio::join!(exec_fut, async {
        let frames = streams_rx.recv().await.unwrap();
        send_started(&frames, "exec-retained");
        frames
    });
    let execution = execution.unwrap();
    let wait_task = tokio::spawn(async move { execution.wait().await });

    tokio::time::sleep(Duration::from_millis(50)).await;

    // Simulate VM teardown: close active gRPC stream and force-remove the box.
    server.abort();
    drop(frames);
    runtime.remove_box(&box_id, true).unwrap();

    let result = tokio::time::timeout(Duration::from_secs(2), wait_task)
        .await
        .expect("exec.wait() must not hang waiting for 30s Unix socket reconnect")
        .unwrap()
        .unwrap();
    assert_eq!(result.exit_code, -1);
    assert_eq!(result.error_message, None);
}

#[tokio::test]
async fn force_remove_cancels_in_flight_exec_wait_after_all_handles_dropped() {
    let home = TempDir::new_in("/tmp").unwrap();
    let (runtime, handle, box_id, mut streams_rx, server) =
        setup_running_box_with_mock_exec(&home).await;

    let exec_fut = handle.exec(BoxCommand::new("sleep").arg("3600"));
    let (execution, frames) = tokio::join!(exec_fut, async {
        let frames = streams_rx.recv().await.unwrap();
        send_started(&frames, "exec-dropped");
        frames
    });
    let execution = execution.unwrap();
    let wait_task = tokio::spawn(async move { execution.wait().await });

    // Drop all LiteBox handles before force-removing (mirrors `boxlite serve`).
    drop(handle);
    assert!(
        runtime.cached_box_impl(&box_id).is_none(),
        "BoxImpl weak cache must be empty once all LiteBox handles are dropped"
    );

    tokio::time::sleep(Duration::from_millis(50)).await;

    server.abort();
    drop(frames);
    runtime.remove_box(&box_id, true).unwrap();

    let result = tokio::time::timeout(Duration::from_secs(2), wait_task)
        .await
        .expect("exec.wait() must terminate immediately even after all LiteBox handles dropped")
        .unwrap()
        .unwrap();
    assert_eq!(result.exit_code, -1);
    assert_eq!(result.error_message, None);
}

#[tokio::test]
async fn failed_remove_preserves_in_flight_exec_wait() {
    let home = TempDir::new_in("/tmp").unwrap();
    let (runtime, handle, box_id, mut streams_rx, server) =
        setup_running_box_with_mock_exec(&home).await;

    let exec_fut = handle.exec(BoxCommand::new("sleep").arg("1"));
    let (execution, frames) = tokio::join!(exec_fut, async {
        let frames = streams_rx.recv().await.unwrap();
        send_started(&frames, "exec-preserved");
        frames
    });
    let execution = execution.unwrap();
    let wait_task = tokio::spawn(async move { execution.wait().await });

    // 1. Non-force removal of an active box fails with InvalidState and must not cancel exec.
    let err = runtime.remove_box(&box_id, false).unwrap_err();
    assert!(matches!(err, BoxliteError::InvalidState(_)));

    // 2. Force removal blocked by a busy disk lock fails with InvalidState and must not cancel exec.
    let lock_id = runtime
        .box_manager
        .box_by_id(&box_id)
        .unwrap()
        .unwrap()
        .1
        .lock_id
        .unwrap();
    let disk_locker = runtime.disk_lock_manager.retrieve(lock_id).unwrap();
    let disk_guard = crate::lock::LockGuard::try_new(disk_locker.as_ref()).unwrap();
    let err = runtime.remove_box(&box_id, true).unwrap_err();
    assert!(matches!(err, BoxliteError::InvalidState(_)));
    drop(disk_guard);

    // The in-flight execution still receives its normal Exit frame.
    send_exit(&frames, 0);
    let result = tokio::time::timeout(Duration::from_secs(2), wait_task)
        .await
        .expect("exec.wait() should receive normal exit")
        .unwrap()
        .unwrap();
    assert_eq!(result.exit_code, 0);
    assert_eq!(result.error_message, None);

    server.abort();
    drop(handle);
    runtime.remove_box(&box_id, true).unwrap();
}

#[tokio::test]
async fn stop_then_get_yields_uncancelled_exec_shutdown_token() {
    let home = TempDir::new_in("/tmp").unwrap();
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().to_owned(),
        ..Default::default()
    })
    .unwrap();

    let handle = runtime
        .create(
            BoxOptions {
                auto_delete: Some(0),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    let box_id = handle.id().clone();
    let old_box_impl: Arc<BoxImpl> = runtime.cached_box_impl(&box_id).unwrap();
    assert!(!old_box_impl.exec_token_for_test().is_cancelled());

    // Simulate a running box without a live VM so stop() transitions it to Stopped.
    {
        let mut state = old_box_impl.state.write();
        state.status = BoxStatus::Running;
        runtime.box_manager.save_box(&box_id, &state).unwrap();
    }

    handle.stop().await.unwrap();
    assert!(old_box_impl.exec_token_for_test().is_cancelled());
    drop(old_box_impl);
    drop(handle);

    let new_handle = runtime.get(box_id.as_str()).await.unwrap().unwrap();
    let new_box_impl = runtime.cached_box_impl(&box_id).unwrap();
    assert!(
        !new_box_impl.exec_token_for_test().is_cancelled(),
        "new handle after stop() must receive an uncancelled exec_shutdown_token"
    );

    drop(new_box_impl);
    drop(new_handle);
    runtime.remove_box(&box_id, true).unwrap();
}

#[tokio::test]
async fn non_force_remove_preserves_trailing_stdout_and_exit_code() {
    use futures::StreamExt;

    let home = TempDir::new_in("/tmp").unwrap();
    let (runtime, handle, box_id, mut streams_rx, server) =
        setup_running_box_with_mock_exec(&home).await;
    let box_impl = runtime.cached_box_impl(&box_id).unwrap();

    let exec_fut = handle.exec(BoxCommand::new("echo").arg("done"));
    let (execution, frames) = tokio::join!(exec_fut, async {
        let frames = streams_rx.recv().await.unwrap();
        send_started(&frames, "exec-non-force");
        frames
    });
    let mut execution = execution.unwrap();
    let mut stdout = execution.stdout().unwrap();
    let wait_task = tokio::spawn(async move { execution.wait().await });

    // Simulate natural exit before non-force removal (same path as complete_exit_cleanup).
    {
        let mut state = box_impl.state.write();
        state.set_status(BoxStatus::Stopped);
        state.set_pid(None);
        runtime.box_manager.save_box(&box_id, &state).unwrap();
    }

    runtime.remove_box(&box_id, false).unwrap();

    assert!(
        !box_impl.exec_token_for_test().is_cancelled(),
        "non-force removal must not cancel exec_shutdown_token"
    );
    assert!(
        !runtime
            .sync_state
            .read()
            .unwrap()
            .box_exec_tokens
            .contains_key(&box_id),
        "non-force removal must remove box_exec_tokens entry"
    );

    // Deliver trailing stdout and exit status after removal.
    send_stdout(&frames, "trailing-output\n");
    send_exit(&frames, 23);
    drop(frames);

    let mut collected = String::new();
    while let Some(chunk) = tokio::time::timeout(Duration::from_secs(2), stdout.next())
        .await
        .expect("stdout should drain without hanging")
    {
        collected.push_str(&chunk);
    }
    assert_eq!(collected, "trailing-output\n");

    let result = tokio::time::timeout(Duration::from_secs(2), wait_task)
        .await
        .expect("exec.wait() must receive exit status after non-force remove")
        .unwrap()
        .unwrap();
    assert_eq!(result.exit_code, 23);
    assert_eq!(result.error_message, None);

    server.abort();
}

#[tokio::test]
async fn force_remove_after_stopped_state_still_cancels_in_flight_exec_wait() {
    let home = TempDir::new_in("/tmp").unwrap();
    let (runtime, handle, box_id, mut streams_rx, server) =
        setup_running_box_with_mock_exec(&home).await;
    let box_impl = runtime.cached_box_impl(&box_id).unwrap();

    let exec_fut = handle.exec(BoxCommand::new("sleep").arg("3600"));
    let (execution, frames) = tokio::join!(exec_fut, async {
        let frames = streams_rx.recv().await.unwrap();
        send_started(&frames, "exec-stopped-force");
        frames
    });
    let execution = execution.unwrap();
    let wait_task = tokio::spawn(async move { execution.wait().await });

    tokio::time::sleep(Duration::from_millis(50)).await;

    // Simulate watcher racing ahead and marking the box Stopped before explicit force removal.
    {
        let mut state = box_impl.state.write();
        state.set_status(BoxStatus::Stopped);
        state.set_pid(None);
        runtime.box_manager.save_box(&box_id, &state).unwrap();
    }

    server.abort();
    drop(frames);
    runtime.remove_box(&box_id, true).unwrap();

    let result = tokio::time::timeout(Duration::from_secs(2), wait_task)
        .await
        .expect("exec.wait() must terminate immediately on force=true even after Stopped")
        .unwrap()
        .unwrap();
    assert_eq!(result.exit_code, -1);
    assert_eq!(result.error_message, None);
}

#[tokio::test]
async fn non_force_remove_after_db_delete_does_not_steal_force_remove_exec_token() {
    let home = TempDir::new_in("/tmp").unwrap();
    let (runtime, handle, box_id, mut streams_rx, server) =
        setup_running_box_with_mock_exec(&home).await;
    let box_impl = runtime.cached_box_impl(&box_id).unwrap();

    let exec_fut = handle.exec(BoxCommand::new("sleep").arg("3600"));
    let (execution, frames) = tokio::join!(exec_fut, async {
        let frames = streams_rx.recv().await.unwrap();
        send_started(&frames, "exec-db-delete-race");
        frames
    });
    let execution = execution.unwrap();
    let wait_task = tokio::spawn(async move { execution.wait().await });

    tokio::time::sleep(Duration::from_millis(50)).await;

    // Transition persisted box (with lock_id) to Stopped while handle keeps it in active_boxes_by_id.
    {
        let mut state = box_impl.state.write();
        assert!(state.lock_id.is_some());
        state.set_status(BoxStatus::Stopped);
        state.set_pid(None);
        runtime.box_manager.save_box(&box_id, &state).unwrap();
    }

    // Simulate concurrent force-remove having deleted the DB row before finishing exec tokens.
    runtime.box_manager.remove_box(&box_id).unwrap();

    // Concurrent non-force remove must treat the persisted box as NotFound and not steal the token.
    let err = runtime
        .remove_box(&box_id, false)
        .expect_err("persisted box missing from DB must return NotFound");
    assert!(
        matches!(err, BoxliteError::NotFound(_)),
        "expected NotFound, got {err:?}"
    );

    // Force-remove resuming at finish_removed_box_state must still cancel the in-flight exec wait.
    server.abort();
    drop(frames);
    runtime.finish_removed_box_state(&box_id, box_impl.config.name.as_deref(), true);

    let result = tokio::time::timeout(Duration::from_secs(2), wait_task)
        .await
        .expect("exec.wait() must terminate immediately when force-remove finishes exec tokens")
        .unwrap()
        .unwrap();
    assert_eq!(result.exit_code, -1);
    assert_eq!(result.error_message, None);
}

#[tokio::test]
async fn get_does_not_resurrect_box_removed_between_db_lookup_and_cache_insert() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let home = TempDir::new_in("/tmp").unwrap();
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().to_owned(),
        ..Default::default()
    })
    .unwrap();

    let name = "p1-concurrent-remove-target";
    let handle = runtime
        .create(
            BoxOptions {
                auto_delete: Some(0),
                ..Default::default()
            },
            Some(name.to_string()),
        )
        .await
        .unwrap();
    let box_id = handle.id().clone();
    drop(handle);

    assert!(
        runtime.cached_box_impl(&box_id).is_none(),
        "box must only exist in DB before get()"
    );

    let removed_once = Arc::new(AtomicBool::new(false));
    let runtime_for_hook = Arc::clone(&runtime);
    let box_id_for_hook = box_id.clone();
    let removed_flag = Arc::clone(&removed_once);

    let fetched = runtime
        .get_with_post_lookup_hook(box_id.as_str(), move || {
            let runtime = Arc::clone(&runtime_for_hook);
            let box_id = box_id_for_hook.clone();
            let removed_flag = Arc::clone(&removed_flag);
            async move {
                if !removed_flag.swap(true, Ordering::SeqCst) {
                    runtime.remove(box_id.as_str(), true).unwrap();
                }
            }
        })
        .await
        .unwrap();

    assert!(
        fetched.is_none(),
        "get() must return None when the box is removed after DB lookup"
    );
    assert!(!runtime.exists(box_id.as_str()).await.unwrap());
    assert!(!runtime.exists(name).await.unwrap());
    assert!(
        !runtime
            .sync_state
            .read()
            .unwrap()
            .box_exec_tokens
            .contains_key(&box_id),
        "box_exec_tokens must not retain a token for a removed box"
    );

    let recreated = runtime
        .create(
            BoxOptions {
                auto_delete: Some(0),
                ..Default::default()
            },
            Some(name.to_string()),
        )
        .await
        .unwrap();
    assert_ne!(recreated.id(), &box_id);

    let rows = runtime.box_manager.all_box_configs().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(&rows[0].id, recreated.id());

    drop(recreated);
    runtime.remove_box(&rows[0].id, true).unwrap();
}

#[tokio::test]
async fn get_retries_and_returns_target_when_unrelated_box_is_removed_during_lookup() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let home = TempDir::new_in("/tmp").unwrap();
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().to_owned(),
        ..Default::default()
    })
    .unwrap();

    let target = runtime
        .create(
            BoxOptions {
                auto_delete: Some(0),
                ..Default::default()
            },
            Some("p1-target-box".to_string()),
        )
        .await
        .unwrap();
    let target_id = target.id().clone();
    drop(target);

    let mut unrelated_ids = Vec::with_capacity(32);
    for idx in 0..32 {
        let unrelated = runtime
            .create(
                BoxOptions {
                    auto_delete: Some(0),
                    ..Default::default()
                },
                Some(format!("p1-unrelated-box-{idx}")),
            )
            .await
            .unwrap();
        unrelated_ids.push(unrelated.id().clone());
        drop(unrelated);
    }

    let lookup_calls = Arc::new(AtomicUsize::new(0));
    let runtime_for_hook = Arc::clone(&runtime);
    let unrelated_for_hook = unrelated_ids.clone();
    let calls_for_hook = Arc::clone(&lookup_calls);

    let fetched = runtime
        .get_with_post_lookup_hook(target_id.as_str(), move || {
            let runtime = Arc::clone(&runtime_for_hook);
            let unrelated_ids = unrelated_for_hook.clone();
            let calls = Arc::clone(&calls_for_hook);
            async move {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    for unrelated_id in unrelated_ids {
                        runtime.remove(unrelated_id.as_str(), true).unwrap();
                    }
                }
            }
        })
        .await
        .unwrap()
        .expect("get() must return the surviving target box");

    assert_eq!(fetched.id(), &target_id);
    assert_eq!(
        lookup_calls.load(Ordering::SeqCst),
        1,
        "unrelated removals must not force get() to retry DB lookup"
    );
    for unrelated_id in unrelated_ids {
        assert!(!runtime.exists(unrelated_id.as_str()).await.unwrap());
    }

    drop(fetched);
    runtime.remove_box(&target_id, true).unwrap();
}

#[tokio::test]
async fn force_remove_cancels_pending_recovery_wait_rpc() {
    let home = TempDir::new_in("/tmp").unwrap();
    let (runtime, handle, box_id, mut streams_rx, mut wait_entered_rx, server) =
        setup_running_box_with_mock_exec_and_wait_signal(&home).await;

    let execution_id = "exec-pending-recovery-wait";
    let exec_fut = handle.exec(BoxCommand::new("sleep").arg("3600"));
    let (execution, frames) = tokio::join!(exec_fut, async {
        let frames = streams_rx.recv().await.unwrap();
        send_started(&frames, execution_id);
        frames
    });
    let execution = execution.unwrap();
    let wait_task = tokio::spawn(async move { execution.wait().await });

    // Close only the active stream while keeping the mock server alive so execution.wait()
    // falls back to the recovery Wait RPC.
    drop(frames);
    let entered_id = tokio::time::timeout(Duration::from_secs(2), wait_entered_rx.recv())
        .await
        .expect("recovery Wait RPC should enter MockExecService::wait")
        .expect("wait_entered channel should yield execution_id");
    assert_eq!(entered_id, execution_id);

    runtime.remove_box(&box_id, true).unwrap();

    let result = tokio::time::timeout(Duration::from_secs(2), wait_task)
        .await
        .expect("exec.wait() must cancel pending recovery Wait RPC on force remove")
        .unwrap()
        .unwrap();
    assert_eq!(result.exit_code, -1);
    assert_eq!(result.error_message, None);

    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn force_remove_cancels_exec_token_before_vm_stop_causes_wait_unavailable() {
    let home = TempDir::new_in("/tmp").unwrap();
    let (
        runtime,
        handle,
        box_id,
        mut streams_rx,
        mut wait_entered_rx,
        mut wait_responders_rx,
        server,
    ) = setup_running_box_with_mock_exec_and_wait_control(&home).await;

    let execution_id = "exec-p2-vm-stop-unavailable";
    let exec_fut = handle.exec(BoxCommand::new("sleep").arg("3600"));
    let (execution, frames) = tokio::join!(exec_fut, async {
        let frames = streams_rx.recv().await.unwrap();
        send_started(&frames, execution_id);
        frames
    });
    let execution = execution.unwrap();
    let (wait_done_tx, wait_done_rx) = std::sync::mpsc::channel();
    let wait_task = tokio::spawn(async move {
        let result = execution.wait().await;
        let _ = wait_done_tx.send(result.is_ok());
        (execution, result)
    });

    // Close the stream so execution.wait() enters the recovery Wait RPC.
    drop(frames);
    let entered_id = tokio::time::timeout(Duration::from_secs(2), wait_entered_rx.recv())
        .await
        .expect("recovery Wait RPC should enter MockExecService::wait")
        .expect("wait_entered channel should yield execution_id");
    assert_eq!(entered_id, execution_id);
    let mut wait_responder = Some(
        tokio::time::timeout(Duration::from_secs(2), wait_responders_rx.recv())
            .await
            .expect("wait_responders should yield responder")
            .expect("wait_responders channel should remain open"),
    );

    // Simulate VM stop tearing down the guest transport with Status::unavailable
    // BEFORE VM teardown / box_manager.remove_box() / finish_removed_box_state() runs.
    let runtime_for_hook = Arc::clone(&runtime);
    let box_id_for_hook = box_id.clone();
    runtime
        .remove_box_with_before_stop_hook(&box_id, true, move || {
            assert!(
                !runtime_for_hook
                    .sync_state
                    .read()
                    .unwrap()
                    .box_exec_tokens
                    .contains_key(&box_id_for_hook),
                "force remove must remove box_exec_tokens entry before VM stop"
            );
            assert!(
                runtime_for_hook.cached_box_impl(&box_id_for_hook).is_none(),
                "force remove must evict cached BoxImpl before VM stop"
            );
            if let Some(responder) = wait_responder.take() {
                let _ = responder.send(Err(Status::unavailable("VM stopped")));
            }
            let wait_succeeded = wait_done_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("execution.wait() must complete during before_stop before VM stop");
            assert!(
                wait_succeeded,
                "execution.wait() must succeed with shutdown sentinel during before_stop"
            );
        })
        .unwrap();

    let (execution, first_result) = tokio::time::timeout(Duration::from_secs(2), wait_task)
        .await
        .expect("exec.wait() must complete without hanging")
        .unwrap();
    let first_result = first_result.expect(
        "force remove must cancel exec token before VM stop so Unavailable does not cache Internal error",
    );
    assert_eq!(first_result.exit_code, -1);
    assert_eq!(first_result.error_message, None);

    let cached_result = execution
        .wait()
        .await
        .expect("subsequent execution.wait() must not return a cached Internal error");
    assert_eq!(cached_result.exit_code, -1);
    assert_eq!(cached_result.error_message, None);

    server.abort();
}

#[tokio::test]
async fn exec_and_attach_reject_cancelled_exec_token_without_implicit_boot() {
    let home = TempDir::new_in("/tmp").unwrap();
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().to_owned(),
        ..Default::default()
    })
    .unwrap();

    let handle = runtime
        .create(
            BoxOptions {
                auto_delete: Some(0),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    let box_id = handle.id().clone();
    let box_impl = runtime
        .cached_box_impl(&box_id)
        .expect("created box must be cached");

    // Simulate a stopped box (no user main command, uninitialized live) whose
    // exec_shutdown_token was cancelled by force remove while DB row deletion failed.
    {
        let mut state = box_impl.state.write();
        state.set_status(BoxStatus::Stopped);
        runtime.box_manager.save_box(&box_id, &state).unwrap();
    }
    assert!(!box_impl.is_live_initialized_for_test());
    box_impl.exec_token_for_test().cancel();

    // Hold the lifecycle admission lock so only the entry-point check can return
    // immediately without timing out.
    let lock_id = box_impl.state.read().lock_id.unwrap();
    let locker = runtime.lock_manager.retrieve(lock_id).unwrap();
    let lock_guard = crate::lock::LockGuard::new_async(locker.as_ref()).await;

    let exec_err =
        tokio::time::timeout(Duration::from_secs(1), handle.exec(BoxCommand::new("true")))
            .await
            .expect("exec() entry check must reject without waiting on lifecycle lock")
            .err()
            .expect("exec() must reject cancelled exec_shutdown_token");
    assert!(
        matches!(exec_err, BoxliteError::Stopped(_)),
        "expected Stopped error from exec(), got: {exec_err:?}"
    );
    assert!(
        !box_impl.is_live_initialized_for_test(),
        "exec() must not implicitly boot VM when exec_shutdown_token is cancelled"
    );
    assert_eq!(
        runtime
            .box_manager
            .box_by_id(&box_id)
            .unwrap()
            .unwrap()
            .1
            .status,
        BoxStatus::Stopped
    );

    let attach_err = tokio::time::timeout(
        Duration::from_secs(1),
        handle.attach(crate::litebox::AttachOptions::main()),
    )
    .await
    .expect("attach() entry check must reject without waiting on lifecycle lock")
    .err()
    .expect("attach() must reject cancelled exec_shutdown_token");
    assert!(
        matches!(attach_err, BoxliteError::Stopped(_)),
        "expected Stopped error from attach(), got: {attach_err:?}"
    );
    assert!(
        !box_impl.is_live_initialized_for_test(),
        "attach() must not implicitly boot VM when exec_shutdown_token is cancelled"
    );
    assert_eq!(
        runtime
            .box_manager
            .box_by_id(&box_id)
            .unwrap()
            .unwrap()
            .1
            .status,
        BoxStatus::Stopped
    );

    drop(lock_guard);
    drop(box_impl);
    drop(handle);
    runtime.remove_box(&box_id, true).unwrap();
}

#[tokio::test]
async fn exec_rechecks_exec_token_under_lifecycle_lock_before_implicit_boot() {
    let home = TempDir::new_in("/tmp").unwrap();
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().to_owned(),
        ..Default::default()
    })
    .unwrap();

    let handle = runtime
        .create(
            BoxOptions {
                auto_delete: Some(0),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    let box_id = handle.id().clone();
    let box_impl = runtime
        .cached_box_impl(&box_id)
        .expect("created box must be cached");

    {
        let mut state = box_impl.state.write();
        state.set_status(BoxStatus::Stopped);
        runtime.box_manager.save_box(&box_id, &state).unwrap();
    }
    assert!(!box_impl.is_live_initialized_for_test());

    // Hold the lifecycle admission lock so exec() passes its entry check while
    // exec_shutdown_token is still uncancelled, then blocks waiting for the lock.
    let lock_id = box_impl.state.read().lock_id.unwrap();
    let locker = runtime.lock_manager.retrieve(lock_id).unwrap();
    let lock_guard = crate::lock::LockGuard::new_async(locker.as_ref()).await;

    let exec_err = {
        let exec_fut = handle.exec(BoxCommand::new("true"));
        tokio::pin!(exec_fut);
        assert!(
            futures::poll!(&mut exec_fut).is_pending(),
            "exec() should pass entry check and block on the lifecycle admission lock"
        );

        // Simulate force remove cancelling exec_shutdown_token while exec() waits for the lock.
        box_impl.exec_token_for_test().cancel();
        drop(lock_guard);

        tokio::time::timeout(Duration::from_secs(2), exec_fut)
            .await
            .expect("exec() must finish once lifecycle lock is released")
            .err()
            .expect("exec() must reject cancelled exec_shutdown_token after acquiring lock")
    };
    assert!(
        matches!(exec_err, BoxliteError::Stopped(_)),
        "expected Stopped error after lock recheck, got: {exec_err:?}"
    );
    assert!(
        !box_impl.is_live_initialized_for_test(),
        "exec() must not implicitly boot VM when exec_shutdown_token is cancelled while waiting for lock"
    );
    assert_eq!(
        runtime
            .box_manager
            .box_by_id(&box_id)
            .unwrap()
            .unwrap()
            .1
            .status,
        BoxStatus::Stopped
    );

    drop(box_impl);
    drop(handle);
    runtime.remove_box(&box_id, true).unwrap();
}

#[tokio::test]
async fn attach_rechecks_exec_token_under_lifecycle_lock_before_implicit_boot() {
    let home = TempDir::new_in("/tmp").unwrap();
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().to_owned(),
        ..Default::default()
    })
    .unwrap();

    let handle = runtime
        .create(
            BoxOptions {
                auto_delete: Some(0),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    let box_id = handle.id().clone();
    let box_impl = runtime
        .cached_box_impl(&box_id)
        .expect("created box must be cached");

    {
        let mut state = box_impl.state.write();
        state.set_status(BoxStatus::Running);
        runtime.box_manager.save_box(&box_id, &state).unwrap();
    }
    assert!(!box_impl.is_live_initialized_for_test());

    // Hold the lifecycle admission lock so attach(main) passes entry and status
    // checks while exec_shutdown_token is uncancelled, then blocks on the lock.
    let lock_id = box_impl.state.read().lock_id.unwrap();
    let locker = runtime.lock_manager.retrieve(lock_id).unwrap();
    let lock_guard = crate::lock::LockGuard::new_async(locker.as_ref()).await;

    let attach_err = {
        let attach_fut = handle.attach(crate::litebox::AttachOptions::main());
        tokio::pin!(attach_fut);
        assert!(
            futures::poll!(&mut attach_fut).is_pending(),
            "attach(main) should pass entry/status checks and block on the lifecycle admission lock"
        );

        // Simulate force remove cancelling exec_shutdown_token and persisting Stopped
        // while attach() waits for the lock (with DB row deletion failing).
        box_impl.exec_token_for_test().cancel();
        {
            let mut state = box_impl.state.write();
            state.set_status(BoxStatus::Stopped);
            runtime.box_manager.save_box(&box_id, &state).unwrap();
        }
        drop(lock_guard);

        tokio::time::timeout(Duration::from_secs(2), attach_fut)
            .await
            .expect("attach() must finish once lifecycle lock is released")
            .err()
            .expect("attach() must reject cancelled exec_shutdown_token after acquiring lock")
    };
    assert!(
        matches!(attach_err, BoxliteError::Stopped(_)),
        "expected Stopped error after lock recheck, got: {attach_err:?}"
    );
    assert!(
        !box_impl.is_live_initialized_for_test(),
        "attach() must not implicitly boot VM when exec_shutdown_token is cancelled while waiting for lock"
    );
    assert_eq!(
        runtime
            .box_manager
            .box_by_id(&box_id)
            .unwrap()
            .unwrap()
            .1
            .status,
        BoxStatus::Stopped
    );

    drop(box_impl);
    drop(handle);
    runtime.remove_box(&box_id, true).unwrap();
}

#[tokio::test]
async fn create_does_not_resurrect_box_removed_between_persist_and_cache_insert() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let home = TempDir::new_in("/tmp").unwrap();
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().to_owned(),
        ..Default::default()
    })
    .unwrap();

    let name = "demo";
    let removed_once = Arc::new(AtomicBool::new(false));
    let removed_id_slot: Arc<Mutex<Option<BoxID>>> = Arc::new(Mutex::new(None));
    let runtime_for_hook = Arc::clone(&runtime);
    let removed_flag = Arc::clone(&removed_once);
    let removed_id_for_hook = Arc::clone(&removed_id_slot);

    let err = runtime
        .create_with_post_persist_hook(
            BoxOptions {
                auto_delete: Some(0),
                ..Default::default()
            },
            Some(name.to_string()),
            move |box_id| {
                let runtime = Arc::clone(&runtime_for_hook);
                let removed_flag = Arc::clone(&removed_flag);
                let removed_id_slot = Arc::clone(&removed_id_for_hook);
                let box_id = box_id.clone();
                async move {
                    if !removed_flag.swap(true, Ordering::SeqCst) {
                        *removed_id_slot.lock().unwrap() = Some(box_id);
                        runtime.remove(name, true).unwrap();
                    }
                }
            },
        )
        .await
        .err()
        .expect(
            "create() must return NotFound when box is removed between persist and cache insert",
        );

    assert!(
        matches!(err, BoxliteError::NotFound(_)),
        "expected NotFound error, got: {err:?}"
    );

    let removed_id = removed_id_slot
        .lock()
        .unwrap()
        .clone()
        .expect("post_persist hook must have recorded removed box ID");
    assert!(!runtime.exists(name).await.unwrap());
    assert!(!runtime.exists(removed_id.as_str()).await.unwrap());
    assert!(
        !runtime
            .sync_state
            .read()
            .unwrap()
            .box_exec_tokens
            .contains_key(&removed_id),
        "box_exec_tokens must not retain a token for a box removed before cache insert"
    );
    assert!(runtime.cached_box_impl(&removed_id).is_none());

    let recreated = runtime
        .create(
            BoxOptions {
                auto_delete: Some(0),
                ..Default::default()
            },
            Some(name.to_string()),
        )
        .await
        .unwrap();
    assert_ne!(recreated.id(), &removed_id);

    let rows = runtime.box_manager.all_box_configs().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(&rows[0].id, recreated.id());

    drop(recreated);
    runtime.remove_box(&rows[0].id, true).unwrap();
}

#[tokio::test]
async fn force_remove_post_teardown_db_delete_failure_cancels_wait_without_poisoning_tokens() {
    let home = TempDir::new_in("/tmp").unwrap();
    let (runtime, handle, box_id, mut streams_rx, server) =
        setup_running_box_with_mock_exec(&home).await;

    let exec_fut = handle.exec(BoxCommand::new("sleep").arg("3600"));
    let (execution, frames) = tokio::join!(exec_fut, async {
        let frames = streams_rx.recv().await.unwrap();
        send_started(&frames, "exec-db-delete-failure");
        frames
    });
    let execution = execution.unwrap();
    let wait_task = tokio::spawn(async move { execution.wait().await });

    tokio::time::sleep(Duration::from_millis(50)).await;

    server.abort();
    drop(frames);

    runtime
        .box_manager
        .db()
        .conn()
        .execute_batch(
            "CREATE TRIGGER fail_box_delete BEFORE DELETE ON box_config
             BEGIN
                 SELECT RAISE(ABORT, 'injected delete failure');
             END;",
        )
        .unwrap();

    let err = runtime.remove_box(&box_id, true).unwrap_err();
    assert!(
        matches!(err, BoxliteError::Database(_)),
        "expected Database error from injected trigger, got: {err:?}"
    );

    // 1. In-flight execution.wait() must have returned promptly with shutdown sentinel.
    let result = tokio::time::timeout(Duration::from_secs(2), wait_task)
        .await
        .expect("exec.wait() must complete promptly even when post-teardown DB delete fails")
        .unwrap()
        .unwrap();
    assert_eq!(result.exit_code, -1);
    assert_eq!(result.error_message, None);

    // 2. DB row is saved as Stopped, exec token removed, and cache invalidated.
    assert_eq!(
        runtime
            .box_manager
            .box_by_id(&box_id)
            .unwrap()
            .unwrap()
            .1
            .status,
        BoxStatus::Stopped
    );
    assert!(
        !runtime
            .sync_state
            .read()
            .unwrap()
            .box_exec_tokens
            .contains_key(&box_id),
        "box_exec_tokens must be evicted even when DB delete fails"
    );
    assert!(runtime.cached_box_impl(&box_id).is_none());

    // 4. Old handle must reject exec() with Stopped.
    let old_exec_err = handle
        .exec(BoxCommand::new("true"))
        .await
        .err()
        .expect("old handle exec() must fail with Stopped");
    assert!(
        matches!(old_exec_err, BoxliteError::Stopped(_)),
        "old handle exec() must fail with Stopped, got: {old_exec_err:?}"
    );

    // 3. Re-fetching via runtime.get() yields a fresh uncancelled exec_shutdown_token,
    //    and retrying remove_box() after dropping the trigger succeeds cleanly.
    let fresh = runtime
        .get(box_id.as_str())
        .await
        .unwrap()
        .expect("box row still exists in DB after failed delete");
    let fresh_impl = runtime
        .cached_box_impl(&box_id)
        .expect("fresh handle must populate cached BoxImpl");
    assert!(
        !fresh_impl.exec_token_for_test().is_cancelled(),
        "fresh handle from runtime.get() must receive an uncancelled exec_shutdown_token"
    );

    drop(fresh_impl);
    drop(fresh);
    drop(handle);

    runtime
        .box_manager
        .db()
        .conn()
        .execute_batch("DROP TRIGGER fail_box_delete;")
        .unwrap();

    runtime.remove_box(&box_id, true).unwrap();
    assert!(!runtime.exists(box_id.as_str()).await.unwrap());
    assert!(
        !runtime
            .sync_state
            .read()
            .unwrap()
            .box_exec_tokens
            .contains_key(&box_id)
    );
}

async fn setup_running_box_with_list_executions(
    home: &TempDir,
    list_executions_fn: ListExecutionsFn,
) -> (
    Arc<RuntimeImpl>,
    LiteBox,
    BoxID,
    mpsc::UnboundedReceiver<String>,
    JoinHandle<()>,
) {
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().to_owned(),
        ..Default::default()
    })
    .unwrap();

    let handle = runtime
        .create(
            BoxOptions {
                auto_delete: Some(0),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    let box_id = handle.id().clone();

    let box_impl = runtime
        .cached_box_impl(&box_id)
        .expect("created box must be cached");

    let sock_path = box_impl.config.box_home.join("exec.sock");
    let (_streams_rx, wait_entered_rx, _wait_responders_rx, server) =
        spawn_mock_exec_server_with_list_executions(&sock_path, Some(list_executions_fn));

    {
        let mut state = box_impl.state.write();
        state.status = BoxStatus::Running;
        state.mark_started();
        runtime.box_manager.save_box(&box_id, &state).unwrap();
    }

    let live = LiveState::new(
        Arc::new(Mutex::new(Box::new(DummyVmmHandler))),
        GuestSession::new(BoxTransport::unix(sock_path)),
        None,
        None,
        BoxMetricsStorage::new(),
        Disk::new(
            box_impl.config.box_home.join("container.qcow2"),
            DiskFormat::Qcow2,
            true,
        ),
        None,
        #[cfg(target_os = "linux")]
        None,
    );
    assert!(box_impl.set_live_for_test(live));

    (runtime, handle, box_id, wait_entered_rx, server)
}

#[tokio::test]
async fn get_execution_rejects_cancelled_handle_when_save_box_fails_with_reachable_guest() {
    let home = TempDir::new_in("/tmp").unwrap();
    let main_id_slot: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let main_id_for_list = Arc::clone(&main_id_slot);

    let (runtime, handle, box_id, mut wait_entered_rx, server) =
        setup_running_box_with_list_executions(
            &home,
            Arc::new(move || {
                let main_id_for_list = Arc::clone(&main_id_for_list);
                Box::pin(async move {
                    let main_id = main_id_for_list.lock().unwrap().clone().unwrap();
                    vec![
                        GuestExecutionInfo {
                            execution_id: main_id,
                            is_main_session: true,
                            ..Default::default()
                        },
                        GuestExecutionInfo {
                            execution_id: "aux-exec".into(),
                            ..Default::default()
                        },
                    ]
                })
            }),
        )
        .await;

    let box_impl = runtime.cached_box_impl(&box_id).unwrap();
    let main_id = box_impl.container_id().to_owned();
    *main_id_slot.lock().unwrap() = Some(main_id.clone());

    runtime
        .box_manager
        .db()
        .conn()
        .execute_batch(
            "CREATE TRIGGER fail_box_state_update BEFORE UPDATE ON box_state
             BEGIN
                 SELECT RAISE(ABORT, 'injected state update failure');
             END;",
        )
        .unwrap();

    let err = runtime.remove_box(&box_id, true).unwrap_err();
    assert!(
        matches!(err, BoxliteError::Database(_)),
        "expected Database error from injected trigger, got: {err:?}"
    );
    assert!(
        box_impl.exec_token_for_test().is_cancelled(),
        "exec_shutdown_token must be cancelled even when save_box fails"
    );
    assert_eq!(
        box_impl.state.read().status,
        BoxStatus::Running,
        "in-memory status remains Running when save_box fails"
    );

    let main_err = handle
        .executions()
        .get(&main_id)
        .await
        .err()
        .expect("old handle executions().get(main_id) must fail with Stopped");
    assert!(
        matches!(main_err, BoxliteError::Stopped(_)),
        "expected Stopped error for main_id, got: {main_err:?}"
    );

    let aux_err = handle
        .executions()
        .get("aux-exec")
        .await
        .err()
        .expect("old handle executions().get(\"aux-exec\") must fail with Stopped");
    assert!(
        matches!(aux_err, BoxliteError::Stopped(_)),
        "expected Stopped error for aux-exec, got: {aux_err:?}"
    );

    assert!(
        wait_entered_rx.try_recv().is_err(),
        "get() on cancelled handle must not initiate any Wait RPC"
    );

    drop(box_impl);
    drop(handle);
    runtime
        .box_manager
        .db()
        .conn()
        .execute_batch("DROP TRIGGER fail_box_state_update;")
        .unwrap();
    runtime.remove_box(&box_id, true).unwrap();
    server.abort();
}

#[tokio::test]
async fn get_execution_rejects_handle_cancelled_during_list_executions_rpc() {
    let home = TempDir::new_in("/tmp").unwrap();
    let main_id_slot: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let main_id_for_list = Arc::clone(&main_id_slot);

    let (list_entered_tx, mut list_entered_rx) = mpsc::unbounded_channel::<()>();
    let (release_tx, release_rx) = mpsc::unbounded_channel::<()>();
    let release_rx = Arc::new(tokio::sync::Mutex::new(release_rx));

    let (runtime, handle, box_id, mut wait_entered_rx, server) =
        setup_running_box_with_list_executions(
            &home,
            Arc::new(move || {
                let main_id_for_list = Arc::clone(&main_id_for_list);
                let list_entered_tx = list_entered_tx.clone();
                let release_rx = Arc::clone(&release_rx);
                Box::pin(async move {
                    let _ = list_entered_tx.send(());
                    let _ = release_rx.lock().await.recv().await;
                    let main_id = main_id_for_list.lock().unwrap().clone().unwrap();
                    vec![
                        GuestExecutionInfo {
                            execution_id: main_id,
                            is_main_session: true,
                            ..Default::default()
                        },
                        GuestExecutionInfo {
                            execution_id: "aux-exec".into(),
                            ..Default::default()
                        },
                    ]
                })
            }),
        )
        .await;

    let box_impl = runtime.cached_box_impl(&box_id).unwrap();
    let main_id = box_impl.container_id().to_owned();
    *main_id_slot.lock().unwrap() = Some(main_id.clone());

    let main_executions = handle.executions();
    let aux_executions = handle.executions();
    let (main_res, aux_res, ()) = tokio::join!(
        main_executions.get(&main_id),
        aux_executions.get("aux-exec"),
        async {
            tokio::time::timeout(Duration::from_secs(2), list_entered_rx.recv())
                .await
                .expect("first get() must enter list_executions RPC")
                .unwrap();
            tokio::time::timeout(Duration::from_secs(2), list_entered_rx.recv())
                .await
                .expect("second get() must enter list_executions RPC")
                .unwrap();

            box_impl.exec_token_for_test().cancel();
            let _ = release_tx.send(());
            let _ = release_tx.send(());
        }
    );

    let main_err = main_res
        .err()
        .expect("get(main_id) cancelled during list_executions RPC must fail with Stopped");
    assert!(
        matches!(main_err, BoxliteError::Stopped(_)),
        "expected Stopped error for main_id, got: {main_err:?}"
    );

    let aux_err = aux_res
        .err()
        .expect("get(\"aux-exec\") cancelled during list_executions RPC must fail with Stopped");
    assert!(
        matches!(aux_err, BoxliteError::Stopped(_)),
        "expected Stopped error for aux-exec, got: {aux_err:?}"
    );

    assert!(
        wait_entered_rx.try_recv().is_err(),
        "get() cancelled during list_executions RPC must not initiate any Wait RPC"
    );

    drop(box_impl);
    drop(handle);
    runtime.remove_box(&box_id, true).unwrap();
    server.abort();
}
