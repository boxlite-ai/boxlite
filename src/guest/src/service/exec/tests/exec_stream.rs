use super::*;

#[tokio::test]
async fn rejected_command_streams_diagnostic_and_final_status() {
    let server = GuestServer::new(crate::layout::GuestLayout::new());
    let response = server
        .exec_stream(Request::new(ExecRequest {
            program: "boxlite-exec-stream-missing-program".into(),
            ..Default::default()
        }))
        .await
        .unwrap();
    let mut stream = response.into_inner();
    let Some(ExecStreamEvent::Started(started)) = stream.next().await.unwrap().unwrap().event
    else {
        panic!("expected started frame");
    };
    assert!(!started.execution_id.is_empty());
    assert!(started.error.is_none());
    let mut diagnostic = Vec::new();
    loop {
        match stream.next().await.unwrap().unwrap().event.unwrap() {
            ExecStreamEvent::Output(ExecOutput {
                event: Some(boxlite_shared::exec_output::Event::Stderr(chunk)),
            }) => diagnostic.extend(chunk.data),
            ExecStreamEvent::ProcessExited(status) => assert_eq!(status.exit_code, 127),
            ExecStreamEvent::OutputFinished(end) => assert!(end.diagnostic.is_empty()),
            ExecStreamEvent::Exit(status) => {
                assert_eq!(status.exit_code, 127);
                break;
            }
            other => panic!("unexpected frame {other:?}"),
        }
    }
    assert!(String::from_utf8(diagnostic).unwrap().contains("not found"));
    assert!(stream.next().await.is_none());
}

#[tokio::test]
async fn exec_stream_reports_exit_before_an_inherited_pipe_closes() {
    let (writer, output) = mpsc::channel(1);
    let status = WaitResponse {
        exit_code: 17,
        ..Default::default()
    };
    let stream = execution_frames(ExecResponse::default(), Ok(output), async {
        Ok(status.clone())
    });
    tokio::pin!(stream);
    assert!(matches!(
        stream.next().await.unwrap().unwrap().event,
        Some(ExecStreamEvent::Started(_))
    ));
    let early = tokio::time::timeout(std::time::Duration::from_secs(1), stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        early.event,
        Some(ExecStreamEvent::ProcessExited(status.clone()))
    );
    drop(writer);
    assert_eq!(
        stream.next().await.unwrap().unwrap().event,
        Some(ExecStreamEvent::Exit(status.clone()))
    );
    assert!(stream.next().await.is_none());
}

#[tokio::test]
async fn started_error_sends_only_started_frame_and_ends() {
    let server = GuestServer::new(crate::layout::GuestLayout::new());
    let mut env = std::collections::HashMap::new();
    env.insert(
        executor_const::ENV_VAR.to_string(),
        format!("{}=", executor_const::CONTAINER_KEY),
    );
    let response = server
        .exec_stream(Request::new(ExecRequest {
            program: "/bin/true".into(),
            env,
            ..Default::default()
        }))
        .await
        .unwrap();
    let mut stream = response.into_inner();
    let Some(ExecStreamEvent::Started(started)) = stream.next().await.unwrap().unwrap().event
    else {
        panic!("expected started frame");
    };
    assert!(started.error.is_some());
    assert!(stream.next().await.is_none());
}

#[tokio::test]
async fn attach_failure_emits_output_finished_diagnostic_then_exit() {
    let status = WaitResponse {
        exit_code: 5,
        ..Default::default()
    };
    let stream = execution_frames(
        ExecResponse::default(),
        Err(ExecutionError::NotFound("exec-missing".into())),
        async { Ok(status.clone()) },
    );
    tokio::pin!(stream);
    assert!(matches!(
        stream.next().await.unwrap().unwrap().event,
        Some(ExecStreamEvent::Started(_))
    ));
    match stream.next().await.unwrap().unwrap().event {
        Some(ExecStreamEvent::OutputFinished(end)) => {
            assert!(end.diagnostic.contains("Attach failed:"));
        }
        other => panic!("expected OutputFinished with diagnostic, got {other:?}"),
    }
    assert_eq!(
        stream.next().await.unwrap().unwrap().event,
        Some(ExecStreamEvent::Exit(status.clone()))
    );
    assert!(stream.next().await.is_none());
}

#[tokio::test]
async fn output_eof_before_exit_emits_empty_output_finished_then_exit() {
    let (writer, output) = mpsc::channel(1);
    drop(writer);
    let (exit_tx, exit_rx) = tokio::sync::oneshot::channel();
    let status = WaitResponse {
        exit_code: 21,
        ..Default::default()
    };
    let stream = execution_frames(ExecResponse::default(), Ok(output), async move {
        Ok(exit_rx.await.unwrap())
    });
    tokio::pin!(stream);
    assert!(matches!(
        stream.next().await.unwrap().unwrap().event,
        Some(ExecStreamEvent::Started(_))
    ));
    assert_eq!(
        stream.next().await.unwrap().unwrap().event,
        Some(ExecStreamEvent::OutputFinished(ExecStreamOutputFinished {
            diagnostic: String::new(),
        }))
    );
    exit_tx.send(status.clone()).unwrap();
    assert_eq!(
        stream.next().await.unwrap().unwrap().event,
        Some(ExecStreamEvent::Exit(status))
    );
    assert!(stream.next().await.is_none());
}

#[tokio::test]
async fn output_stream_error_before_exit_emits_diagnostic_then_exit() {
    let (writer, output) = mpsc::channel(1);
    writer
        .send(Err(Status::internal("pipe broken")))
        .await
        .unwrap();
    let (exit_tx, exit_rx) = tokio::sync::oneshot::channel();
    let status = WaitResponse {
        exit_code: 9,
        ..Default::default()
    };
    let stream = execution_frames(ExecResponse::default(), Ok(output), async move {
        Ok(exit_rx.await.unwrap())
    });
    tokio::pin!(stream);
    assert!(matches!(
        stream.next().await.unwrap().unwrap().event,
        Some(ExecStreamEvent::Started(_))
    ));
    match stream.next().await.unwrap().unwrap().event {
        Some(ExecStreamEvent::OutputFinished(end)) => {
            assert!(end.diagnostic.contains("Attach stream error:"));
            assert!(end.diagnostic.contains("pipe broken"));
        }
        other => panic!("expected OutputFinished with stream error, got {other:?}"),
    }
    exit_tx.send(status.clone()).unwrap();
    assert_eq!(
        stream.next().await.unwrap().unwrap().event,
        Some(ExecStreamEvent::Exit(status))
    );
    assert!(stream.next().await.is_none());
}

#[tokio::test]
async fn output_stream_error_after_exit_emits_process_exited_diagnostic_then_exit() {
    let (writer, output) = mpsc::channel(1);
    writer
        .send(Err(Status::internal("pipe broken")))
        .await
        .unwrap();
    let status = WaitResponse {
        exit_code: 9,
        ..Default::default()
    };
    let stream = execution_frames(ExecResponse::default(), Ok(output), async {
        Ok(status.clone())
    });
    tokio::pin!(stream);
    assert!(matches!(
        stream.next().await.unwrap().unwrap().event,
        Some(ExecStreamEvent::Started(_))
    ));
    assert_eq!(
        stream.next().await.unwrap().unwrap().event,
        Some(ExecStreamEvent::ProcessExited(status.clone()))
    );
    match stream.next().await.unwrap().unwrap().event {
        Some(ExecStreamEvent::OutputFinished(end)) => {
            assert!(end.diagnostic.contains("Attach stream error:"));
            assert!(end.diagnostic.contains("pipe broken"));
        }
        other => panic!("expected OutputFinished with stream error, got {other:?}"),
    }
    assert_eq!(
        stream.next().await.unwrap().unwrap().event,
        Some(ExecStreamEvent::Exit(status.clone()))
    );
    assert!(stream.next().await.is_none());
}

#[tokio::test]
async fn lookup_failure_returns_err_status_from_stream() {
    let (_writer, output) = mpsc::channel(1);
    let stream = execution_frames(ExecResponse::default(), Ok(output), async {
        Err(Status::not_found("execution missing"))
    });
    tokio::pin!(stream);
    assert!(matches!(
        stream.next().await.unwrap().unwrap().event,
        Some(ExecStreamEvent::Started(_))
    ));
    let err = stream.next().await.unwrap().unwrap_err();
    assert_eq!(err.code(), tonic::Code::NotFound);
    assert!(stream.next().await.is_none());
}

#[test]
fn timed_guest_exec_streams_output_before_killing_unresponsive_process() {
    // Keep the production singleton reaper and subreaper state local to the
    // test, including when Cargo runs multiple tests in the same process.
    const CHILD: &str = "BOXLITE_TIMED_EXEC_STREAM_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                concat!(
                    "service::exec::exec_stream_tests::",
                    "timed_guest_exec_streams_output_before_killing_unresponsive_process"
                ),
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "timed execution subprocess failed: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        return;
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(check_guest_timeout());
}

async fn check_guest_timeout() {
    use std::time::Duration;

    let _guard = crate::reaper::reap_test_guard().await;
    assert!(crate::reaper::REAPER
        .set(crate::reaper::Reaper::install())
        .is_ok());
    let server = GuestServer::new(crate::layout::GuestLayout::new());

    for tty in [
        None,
        Some(boxlite_shared::TtyConfig {
            rows: 24,
            cols: 80,
            ..Default::default()
        }),
    ] {
        let response = server
            .exec_stream(Request::new(ExecRequest {
                program: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    "trap '' TERM; printf 'ready\\n'; exec sleep 30".into(),
                ],
                tty,
                timeout_ms: 1000,
                ..Default::default()
            }))
            .await
            .unwrap();

        let (stdout, exit) = tokio::time::timeout(Duration::from_secs(8), async {
            let mut frames = response.into_inner();
            let Some(ExecStreamEvent::Started(started)) =
                frames.next().await.unwrap().unwrap().event
            else {
                panic!("expected started frame");
            };
            assert!(started.error.is_none());
            let mut stdout = Vec::new();
            while let Some(frame) = frames.next().await {
                match frame.unwrap().event.unwrap() {
                    ExecStreamEvent::Output(ExecOutput {
                        event: Some(boxlite_shared::exec_output::Event::Stdout(chunk)),
                    }) => stdout.extend(chunk.data),
                    ExecStreamEvent::ProcessExited(status) => {
                        assert_eq!(status.signal, nix::libc::SIGKILL)
                    }
                    ExecStreamEvent::Exit(status) => return (stdout, status),
                    _ => {}
                }
            }
            panic!("stream ended without the command's exit status");
        })
        .await
        .expect("timed execution should finish after SIGKILL");
        assert_eq!(exit.signal, nix::libc::SIGKILL);
        assert_eq!(std::str::from_utf8(&stdout).unwrap().trim_end(), "ready");
    }
}
