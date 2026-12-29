use super::*;
use boxlite_shared::{
    AttachRequest, ExecOutput, ExecRequest, ExecResponse, Execution as ExecutionService,
    ExecutionInfo as GuestExecutionInfo, ExecutionServer, KillRequest, KillResponse,
    ListExecutionsRequest, ListExecutionsResponse, ResizeTtyRequest, ResizeTtyResponse,
    SendInputAck, WaitRequest, WaitResponse,
};
use std::pin::Pin;

struct ExitRecoveryGuest {
    main_id: String,
}

#[tonic::async_trait]
impl ExecutionService for ExitRecoveryGuest {
    async fn exec(&self, _: Request<ExecRequest>) -> Result<Response<ExecResponse>, Status> {
        panic!("recovering an execution must not start a command");
    }

    type ExecStreamStream = futures::stream::Iter<
        std::vec::IntoIter<Result<boxlite_shared::ExecStreamResponse, Status>>,
    >;

    async fn exec_stream(
        &self,
        req: Request<ExecRequest>,
    ) -> Result<Response<Self::ExecStreamStream>, Status> {
        use boxlite_shared::{ExecStreamResponse, exec_stream_response::Event};
        let req = req.into_inner();
        assert!(req.sync_start_ms.is_some());
        assert_eq!(req.program, "run");
        assert_eq!(req.workdir, "/workspace");
        assert_eq!(
            req.env["BOXLITE_EXECUTOR"],
            format!("container={}", self.main_id)
        );
        if req.args == ["reject"] {
            return Err(Status::invalid_argument("invalid request"));
        }
        let frame = |event| Ok(ExecStreamResponse { event: Some(event) });
        if req.args == ["user"] {
            return Ok(Response::new(futures::stream::iter(vec![frame(
                Event::Started(ExecResponse {
                    error: Some(boxlite_shared::ExecError {
                        reason: "invalid_argument".into(),
                        detail: "User 'nobody' not found in /rootfs/etc/passwd".into(),
                    }),
                    ..Default::default()
                }),
            )])));
        }
        Ok(Response::new(futures::stream::iter(vec![
            frame(Event::Started(ExecResponse {
                execution_id: "child".into(),
                ..Default::default()
            })),
            frame(Event::Exit(WaitResponse {
                exit_code: 7,
                ..Default::default()
            })),
        ])))
    }

    async fn list_executions(
        &self,
        _: Request<ListExecutionsRequest>,
    ) -> Result<Response<ListExecutionsResponse>, Status> {
        Ok(Response::new(ListExecutionsResponse {
            sync_busy: false,
            executions: vec![
                GuestExecutionInfo {
                    execution_id: self.main_id.clone(),
                    is_main_session: true,
                    ..Default::default()
                },
                GuestExecutionInfo {
                    execution_id: "auxiliary".into(),
                    ..Default::default()
                },
            ],
        }))
    }

    type AttachStream =
        Pin<Box<dyn futures::Stream<Item = Result<ExecOutput, Status>> + Send + 'static>>;

    async fn attach(
        &self,
        _: Request<AttachRequest>,
    ) -> Result<Response<Self::AttachStream>, Status> {
        panic!("control recovery must not claim an output reader");
    }

    async fn send_input(
        &self,
        _: Request<tonic::Streaming<boxlite_shared::ExecStdin>>,
    ) -> Result<Response<SendInputAck>, Status> {
        panic!("control recovery must not claim stdin");
    }

    async fn wait(&self, request: Request<WaitRequest>) -> Result<Response<WaitResponse>, Status> {
        if request.into_inner().execution_id == self.main_id {
            return Err(Status::unavailable(
                "guest powered off after writing init exit",
            ));
        }
        Ok(Response::new(WaitResponse {
            signal: libc::SIGHUP,
            error_message: "guest reported SIGHUP".into(),
            ..Default::default()
        }))
    }

    async fn kill(&self, _: Request<KillRequest>) -> Result<Response<KillResponse>, Status> {
        panic!("recovering an execution must not kill it");
    }

    async fn resize_tty(
        &self,
        _: Request<ResizeTtyRequest>,
    ) -> Result<Response<ResizeTtyResponse>, Status> {
        panic!("recovering an execution must not resize it");
    }
}

fn journaled_box(inner: &Arc<BoxImpl>) -> crate::LiteBox {
    {
        let mut state = inner.state.write();
        state.pid = Some(inner.live.get().unwrap().vm.pid());
        state.runner_launch = Some(crate::litebox::RunnerLaunch::Started(2));
        inner
            .runtime
            .box_manager
            .save_box(inner.id(), &state)
            .unwrap();
    }
    crate::LiteBox::new(
        inner.clone(),
        inner.clone(),
        Arc::new(crate::litebox::LocalSnapshotBackend::new(inner.clone())),
    )
}

#[tokio::test]
async fn runner_exec_reports_runtime_shutdown_before_submission() {
    let fixture = running_box_for_start_test(Arc::new(StartGate::default())).await;
    let bx = journaled_box(&fixture.box_impl);
    fixture.box_impl.runtime.shutdown_token.cancel();
    let run = bx
        .exec_for_epoch(
            2,
            BoxCommand::new("pwd"),
            1024,
            tokio::time::Instant::now() + Duration::from_secs(5),
        )
        .await;
    assert!(!run.submitted && !run.timed_out);
    assert_eq!(run.result.unwrap_err().http().2, "upstream_unavailable");
}

#[tokio::test]
async fn runner_exec_counts_start_attempts_without_probing_or_restarting() {
    struct Starts(AtomicUsize);
    impl EventListener for Starts {
        fn on_exec_started(&self, _: &BoxID, command: &str, args: &[String]) {
            assert_eq!(command, "run");
            assert_eq!(args.len(), 1);
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
    let dir = TempDir::new_in("/tmp").unwrap();
    let socket = dir.path().join("guest.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let incoming = futures::stream::unfold(listener, |listener| async move {
        Some((listener.accept().await.map(|(socket, _)| socket), listener))
    });
    let gate = Arc::new(StartGate::default());
    let mut fixture = running_box_for_start_test_with_live(gate.clone(), |live| {
        live.guest_session = GuestSession::new(BoxTransport::unix(socket));
    })
    .await;
    let inner = Arc::get_mut(&mut fixture.box_impl).unwrap();
    inner.config.options.working_dir = Some("/workspace".into());
    let starts = Arc::new(Starts(AtomicUsize::new(0)));
    inner.event_listeners.push(starts.clone());
    let main_id = inner.container_id().to_owned();
    fixture.server.abort();
    fixture.server = tokio::spawn(async move {
        Server::builder()
            .add_service(ExecutionServer::new(ExitRecoveryGuest { main_id }))
            .serve_with_incoming(incoming)
            .await
            .unwrap();
    });
    let inner = &fixture.box_impl;
    let bx = journaled_box(inner);
    let run = |epoch, arg: &str| {
        bx.exec_for_epoch(
            epoch,
            BoxCommand::new("run")
                .arg(arg)
                .env("BOXLITE_EXECUTOR", "guest"),
            1024,
            tokio::time::Instant::now() + Duration::from_secs(5),
        )
    };
    let live = inner.live.get().unwrap();
    assert!(!run(1, "stale").await.submitted);
    assert_eq!(run(2, "ok").await.result.unwrap().exit_code, 7);
    assert!(matches!(
        run(2, "reject").await.result,
        Err(BoxliteError::InvalidArgument(_))
    ));
    assert_eq!(starts.0.load(Ordering::Relaxed), 2);
    assert_eq!(live.metrics.commands_executed.load(Ordering::Relaxed), 2);
    assert_eq!(live.metrics.exec_errors.load(Ordering::Relaxed), 1);
    let runtime = &inner.runtime.runtime_metrics;
    assert_eq!(runtime.total_commands.load(Ordering::Relaxed), 2);
    assert_eq!(runtime.total_exec_errors.load(Ordering::Relaxed), 1);
    assert!(matches!(run(2, "user").await.result,
        Err(BoxliteError::InvalidArgument(message)) if message.contains("User 'nobody' not found")));
    assert_eq!(gate.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn recovered_main_wait_uses_exit_file_without_changing_auxiliary_status() {
    let gate = Arc::new(StartGate::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind execution guest");
    let address = listener.local_addr().expect("execution guest address");
    let incoming = tonic::transport::server::TcpIncoming::from_listener(listener, true, None)
        .expect("configure execution guest listener");
    let mut fixture = running_box_for_start_test_with_live(Arc::clone(&gate), |live| {
        live.guest_session = GuestSession::new(BoxTransport::tcp(address.port()));
    })
    .await;
    let main_id = fixture.box_impl.container_id().to_owned();
    fixture.server.abort();
    fixture.server = tokio::spawn(async move {
        Server::builder()
            .add_service(ExecutionServer::new(ExitRecoveryGuest { main_id }))
            .serve_with_incoming(incoming)
            .await
            .expect("serve execution guest");
    });
    let box_impl = &fixture.box_impl;
    let exit_file = box_impl.layout.container_exit_file(box_impl.container_id());
    std::fs::create_dir_all(exit_file.parent().unwrap()).expect("create exit-file directory");
    boxlite_shared::layout::ExitRecord { exit_code: 129 }
        .write(&exit_file)
        .expect("write guest exit record");

    for (id, expected) in [(box_impl.container_id(), 129), ("auxiliary", -libc::SIGHUP)] {
        let mut execution = box_impl.get_execution(id).await.expect("recover execution");
        assert!(execution.stdin().is_none());
        assert!(execution.stdout().is_none());
        assert!(execution.stderr().is_none());
        let result = tokio::time::timeout(Duration::from_secs(5), execution.wait())
            .await
            .expect("recovered wait must complete")
            .expect("wait for recovered execution");
        assert_eq!(result.exit_code, expected);
        let diagnostic = if id == box_impl.container_id() {
            None
        } else {
            Some("guest reported SIGHUP")
        };
        assert_eq!(result.error_message.as_deref(), diagnostic);
    }
    assert_eq!(gate.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn dropping_main_wait_receiver_releases_the_upstream() {
    let fixture = running_box_for_start_test(Arc::new(StartGate::default())).await;
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let downstream = fixture
        .box_impl
        .exit_code_from_file_when_portal_has_none(rx);
    drop(downstream);
    tokio::time::timeout(Duration::from_secs(1), tx.closed())
        .await
        .expect("discarding a recovered main handle retained its upstream wait");
}

struct BindingBlocker(std::path::PathBuf);

impl Drop for BindingBlocker {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[tokio::test]
async fn cold_execution_list_failure_preserves_running_shim() {
    let temp_dir = TempDir::new_in("/tmp").expect("create temp dir");
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: temp_dir.path().to_path_buf(),
        image_registries: vec![],
        ..Default::default()
    })
    .expect("create runtime");
    let (mut child, id, pid) = running_box_with_standin(&runtime, false, 0, Vec::new());
    let layout = runtime
        .layout
        .box_layout(id.as_str(), false)
        .expect("box layout");
    let sockets = layout.sockets();
    sockets.ensure().expect("prepare socket binding parent");
    sockets.remove();
    let binding = sockets.binding_dir();
    std::fs::write(&binding, "occupied binding path").expect("place binding blocker");
    let _blocker = BindingBlocker(binding.clone());
    let litebox = runtime
        .get(id.as_str())
        .await
        .expect("get box")
        .expect("box exists");

    let error = litebox
        .executions()
        .list()
        .await
        .expect_err("guest reconnect must reject the non-symlink binding");
    let message = error.to_string();
    assert!(message.contains("not a symlink"), "{message}");
    assert!(
        message.contains(&binding.display().to_string()),
        "{message}"
    );
    let (_, persisted) = runtime
        .box_manager
        .box_by_id(&id)
        .expect("load persisted box")
        .expect("box remains registered");
    assert_eq!(persisted.status, BoxStatus::Running);
    assert_eq!(persisted.pid, Some(pid));
    assert!(
        child
            .0
            .try_wait()
            .expect("query stand-in process")
            .is_none(),
        "failed discovery must leave the existing shim alive"
    );
}

#[tokio::test]
async fn list_executions_rejects_paused_and_leaves_idle_boxes_unstarted() {
    let temp_dir = TempDir::new_in("/tmp").expect("create temp dir");
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: temp_dir.path().to_path_buf(),
        image_registries: vec![],
        ..Default::default()
    })
    .expect("create runtime");
    for status in [BoxStatus::Configured, BoxStatus::Stopped, BoxStatus::Paused] {
        let id = BoxIDMint::mint();
        let config = BoxConfig {
            id: id.clone(),
            name: None,
            created_at: Utc::now(),
            container: ContainerRuntimeConfig {
                id: ContainerID::new(),
            },
            options: BoxOptions {
                rootfs: RootfsSpec::Image("alpine:latest".into()),
                ..Default::default()
            },
            engine_kind: VmmKind::Libkrun,
            box_home: runtime.layout.boxes_dir().join(id.as_str()),
        };
        let mut state = BoxState::new();
        state.status = status;
        runtime
            .box_manager
            .add_box(&config, &state)
            .expect("persist test box");
        let box_impl = BoxImpl::new(
            config,
            state,
            runtime.clone(),
            runtime.shutdown_token.child_token(),
        );

        let result = box_impl.list_executions().await;
        if status == BoxStatus::Paused {
            assert!(matches!(result, Err(BoxliteError::InvalidState(_))));
        } else {
            assert!(result.expect("list idle box").is_empty());
        }
        assert_eq!(box_impl.state.read().status, status);
        assert!(!box_impl.live.initialized());
        assert!(!box_impl.container_start.initialized());
        let (_, persisted) = runtime
            .box_manager
            .box_by_id(&id)
            .expect("load persisted box")
            .expect("box remains registered");
        assert_eq!(persisted.status, status);
        assert_eq!(persisted.pid, None);
    }
}
