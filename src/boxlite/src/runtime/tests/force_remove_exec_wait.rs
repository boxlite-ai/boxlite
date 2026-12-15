use super::*;
use crate::BoxCommand;
use crate::disk::{Disk, DiskFormat};
use crate::litebox::box_impl::{BoxImpl, LiveState};
use crate::metrics::BoxMetricsStorage;
use crate::portal::GuestSession;
use crate::vmm::controller::{VmmHandler, VmmMetrics};
use boxlite_shared::{
    AttachRequest, BoxTransport, ExecOutput, ExecRequest, ExecResponse, ExecStdin,
    ExecStreamResponse, Execution as ExecutionService, ExecutionServer, KillRequest, KillResponse,
    ListExecutionsRequest, ListExecutionsResponse, ResizeTtyRequest, ResizeTtyResponse,
    SendInputAck, WaitRequest, WaitResponse, exec_stream_response::Event as ExecStreamEvent,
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

struct MockExecService {
    streams: mpsc::UnboundedSender<mpsc::UnboundedSender<ExecFrame>>,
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
        Ok(Response::new(ListExecutionsResponse {
            executions: Vec::new(),
        }))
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

    async fn wait(&self, _: Request<WaitRequest>) -> Result<Response<WaitResponse>, Status> {
        // Keep wait pending if called after stream disconnect.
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
}

fn spawn_mock_exec_server(
    socket_path: &Path,
) -> (
    mpsc::UnboundedReceiver<mpsc::UnboundedSender<ExecFrame>>,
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
    let server = tokio::spawn(async move {
        let _ = tonic::transport::Server::builder()
            .add_service(ExecutionServer::new(MockExecService {
                streams: streams_tx,
            }))
            .serve_with_incoming(incoming)
            .await;
    });
    (streams_rx, server)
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
    let (streams_rx, server) = spawn_mock_exec_server(&sock_path);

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
