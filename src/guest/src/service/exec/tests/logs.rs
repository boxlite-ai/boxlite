use super::*;
use futures::stream;
use tokio_stream::wrappers::ReceiverStream;

#[tokio::test]
async fn admission_is_opt_in_and_excludes_terminal_and_helper_sessions() {
    let logs = Logs::default();
    assert!(logs.reader(false, None).is_none());
    let stream = logs.subscribe(stream::pending()).unwrap();
    assert!(
        matches!(logs.subscribe(stream::pending()), Err(e) if e.code()==tonic::Code::AlreadyExists)
    );
    assert!(logs.reader(false, None).is_some());
    let exec = SshWorkload::Exec {
        command: "true".into(),
    };
    assert!(logs.reader(false, Some(&exec)).is_some());
    assert!(logs.reader(true, Some(&exec)).is_none());
    assert!(logs.reader(true, None).is_none());
    for helper in [
        SshWorkload::Shell,
        SshWorkload::Sftp,
        SshWorkload::DirectStreamlocal {
            socket_path: "socket".into(),
        },
        SshWorkload::ReverseStreamlocal {
            socket_path: "socket".into(),
            ingress: "127.0.0.1:1".parse().unwrap(),
        },
    ] {
        assert!(logs.reader(false, Some(&helper)).is_none());
    }
    drop(stream);
    assert!(logs.reader(false, None).is_none());
}

#[tokio::test]
async fn drain_waits_for_readers_then_for_acknowledgement() {
    let logs = Logs::default();
    let (tx, rx) = mpsc::channel(1);
    let mut stream = logs.subscribe(ReceiverStream::new(rx)).unwrap();
    let reader = logs.reader(false, None).unwrap();
    let finish = logs.finish();
    tokio::pin!(finish);
    assert!(futures::poll!(&mut finish).is_pending());
    assert!(logs.reader(false, None).is_none());
    assert!(futures::poll!(stream.next()).is_pending());
    drop(reader);
    assert_eq!(
        stream.next().await.unwrap().unwrap().event,
        Some(Event::Drained(true))
    );
    assert!(futures::poll!(&mut finish).is_pending());
    tx.send(Ok(LogRequest {
        acknowledge: true,
        replace: false,
    }))
    .await
    .unwrap();
    assert!(stream.next().await.is_none());
    assert!(futures::poll!(&mut finish).is_ready());
}

#[tokio::test]
async fn concurrent_finish_callers_share_the_same_handoff_completion() {
    let idle = Logs::default();
    let idle_finish = idle.finish();
    tokio::pin!(idle_finish);
    assert!(futures::poll!(&mut idle_finish).is_ready());

    let logs = Logs::default();
    let (tx, rx) = mpsc::channel(1);
    let mut stream = logs.subscribe(ReceiverStream::new(rx)).unwrap();

    let first = logs.finish();
    let second = logs.finish();
    tokio::pin!(first);
    tokio::pin!(second);

    assert!(futures::poll!(&mut first).is_pending());
    assert!(futures::poll!(&mut second).is_pending());
    assert_eq!(
        stream.next().await.unwrap().unwrap().event,
        Some(Event::Drained(true))
    );
    assert!(futures::poll!(&mut second).is_pending());

    tx.send(Ok(LogRequest {
        acknowledge: true,
        replace: false,
    }))
    .await
    .unwrap();
    assert!(stream.next().await.is_none());
    assert!(futures::poll!(&mut first).is_ready());
    assert!(futures::poll!(&mut second).is_ready());
}

#[tokio::test]
async fn reader_limit_reports_skipped_executions_and_returns_capacity() {
    let logs = Logs::default();
    let mut stream = logs.subscribe(stream::pending()).unwrap();
    let readers: Vec<_> = (0..64).map(|_| logs.reader(false, None).unwrap()).collect();
    assert!(logs.reader(false, None).is_none());
    drop(readers);
    assert!(logs.reader(false, None).is_some());
    let ((), events) = tokio::join!(logs.finish(), async {
        let skipped = stream.next().await.unwrap().unwrap().event;
        drop(stream);
        skipped
    });
    assert_eq!(events, Some(Event::Skipped(1)));
}

#[tokio::test]
async fn unresponsive_log_observer_cannot_hold_shutdown_open() {
    let logs = Logs::default();
    let mut observer = logs.subscribe(stream::pending()).unwrap();
    tokio::time::timeout(Duration::from_secs(4), logs.finish())
        .await
        .expect("guest must give up on an unresponsive observer");
    assert_eq!(
        observer.next().await.unwrap().unwrap().event,
        Some(Event::Drained(true))
    );
}

#[tokio::test]
async fn shutdown_drains_wakes_log_reader_and_unblocks_finish() {
    use crate::reaper::ExitSlot;
    use crate::service::exec::exec_handle::{ExecHandle, ExitStatus};
    use nix::unistd::{pipe, Pid};

    let (_stdin_peer, stdin) = pipe().unwrap();
    let (stdout, _stdout_peer) = pipe().unwrap();
    let (stderr, _stderr_peer) = pipe().unwrap();
    let handle = ExecHandle::new(Pid::from_raw(999_001), stdin, stdout, Some(stderr)).unwrap();
    let state = ExecutionState::new_for_test(handle, ExitSlot::settled(ExitStatus::Code(0)));

    let logs = Logs::default();
    let (ack_tx, ack_rx) = mpsc::channel(1);
    let mut stream = logs.subscribe(ReceiverStream::new(ack_rx)).unwrap();
    let reader = logs.reader(false, None).unwrap();
    reader.follow_with_grace(
        state.clone(),
        "stuck-pipe".into(),
        false,
        Instant::now(),
        Duration::from_secs(10),
    );

    // Aborting pipe drains while write ends are still held must wake the log cursor.
    state.release_resources().await;

    let exit = tokio::time::timeout(Duration::from_secs(1), stream.next())
        .await
        .expect("reader must wake after shutdown_drains")
        .unwrap()
        .unwrap();
    assert!(matches!(
        exit.event,
        Some(Event::Exit(LogExit {
            exit_code: 0,
            output_failed: true,
            ..
        }))
    ));

    let ((), drained) = tokio::time::timeout(Duration::from_millis(500), async {
        tokio::join!(logs.finish(), async {
            let ev = stream.next().await.unwrap().unwrap().event;
            ack_tx
                .send(Ok(LogRequest {
                    acknowledge: true,
                    replace: false,
                }))
                .await
                .unwrap();
            assert!(stream.next().await.is_none());
            ev
        })
    })
    .await
    .expect("ACK must complete finish without hitting the 2s timeout");
    assert_eq!(drained, Some(Event::Drained(true)));
}

#[tokio::test]
async fn exited_process_with_inherited_open_pipe_emits_exit_after_grace() {
    use crate::reaper::ExitSlot;
    use crate::service::exec::exec_handle::{ExecHandle, ExitStatus};
    use nix::unistd::{pipe, Pid};

    let (_stdin_peer, stdin) = pipe().unwrap();
    let (stdout, _stdout_peer) = pipe().unwrap();
    let (stderr, _stderr_peer) = pipe().unwrap();
    let handle = ExecHandle::new(Pid::from_raw(999_002), stdin, stdout, Some(stderr)).unwrap();
    let state = ExecutionState::new_for_test(handle, ExitSlot::settled(ExitStatus::Code(7)));

    let logs = Logs::default();
    let (ack_tx, ack_rx) = mpsc::channel(1);
    let mut stream = logs.subscribe(ReceiverStream::new(ack_rx)).unwrap();
    let reader = logs.reader(false, None).unwrap();
    reader.follow_with_grace(
        state,
        "orphan-pipe".into(),
        true,
        Instant::now(),
        Duration::from_millis(50),
    );

    let exit = tokio::time::timeout(Duration::from_secs(1), stream.next())
        .await
        .expect("reader must emit Exit after post-exit pipe grace")
        .unwrap()
        .unwrap();
    assert!(matches!(
        exit.event,
        Some(Event::Exit(LogExit {
            exit_code: 7,
            output_failed: true,
            ..
        }))
    ));

    let ((), drained) = tokio::time::timeout(Duration::from_millis(500), async {
        tokio::join!(logs.finish(), async {
            let ev = stream.next().await.unwrap().unwrap().event;
            ack_tx
                .send(Ok(LogRequest {
                    acknowledge: true,
                    replace: false,
                }))
                .await
                .unwrap();
            assert!(stream.next().await.is_none());
            ev
        })
    })
    .await
    .expect("ACK must complete finish without hitting the 2s timeout");
    assert_eq!(drained, Some(Event::Drained(true)));
}

#[tokio::test]
async fn subscribe_rejects_observer_while_finishing() {
    let logs = Logs::default();
    let (_tx, rx) = mpsc::channel(1);
    let _stream = logs.subscribe(ReceiverStream::new(rx)).unwrap();

    let finish = logs.finish();
    tokio::pin!(finish);
    assert!(futures::poll!(&mut finish).is_pending());

    let err = logs.subscribe(stream::pending()).err().unwrap();
    assert_eq!(err.code(), tonic::Code::FailedPrecondition);
}

#[tokio::test]
async fn follow_streams_stdout_and_stderr_then_emits_clean_exit_on_eof() {
    use crate::reaper::ExitSlot;
    use crate::service::exec::exec_handle::{ExecHandle, ExitStatus};
    use boxlite_shared::exec_output::Event as OutputEvent;
    use nix::unistd::{pipe, write, Pid};

    let (_stdin_peer, stdin) = pipe().unwrap();
    let (stdout, stdout_peer) = pipe().unwrap();
    let (stderr, stderr_peer) = pipe().unwrap();
    write(&stdout_peer, b"hello-out\n").unwrap();
    write(&stderr_peer, b"hello-err\n").unwrap();
    drop(stdout_peer);
    drop(stderr_peer);

    let handle = ExecHandle::new(Pid::from_raw(999_003), stdin, stdout, Some(stderr)).unwrap();
    let state = ExecutionState::new_for_test(handle, ExitSlot::settled(ExitStatus::Code(0)));

    let logs = Logs::default();
    let mut stream = logs.subscribe(stream::pending()).unwrap();
    let reader = logs.reader(false, None).unwrap();
    reader.follow(state, "clean-exec".into(), false, Instant::now());

    let mut out_bytes = Vec::new();
    let mut err_bytes = Vec::new();
    let mut saw_exit = None;
    while let Ok(Some(Ok(frame))) =
        tokio::time::timeout(Duration::from_secs(2), stream.next()).await
    {
        match frame.event {
            Some(Event::Output(o)) => match o.event {
                Some(OutputEvent::Stdout(s)) => out_bytes.extend_from_slice(&s.data),
                Some(OutputEvent::Stderr(s)) => err_bytes.extend_from_slice(&s.data),
                None => {}
            },
            Some(Event::Exit(exit)) => {
                saw_exit = Some(exit);
                break;
            }
            _ => {}
        }
    }
    assert_eq!(out_bytes, b"hello-out\n");
    assert_eq!(err_bytes, b"hello-err\n");
    let exit = saw_exit.expect("clean exit frame must follow EOF");
    assert_eq!(exit.exit_code, 0);
    assert!(!exit.output_failed);
}

#[tokio::test]
async fn subscribe_replace_cancels_stale_observer_and_attaches_live_eligible_from_tail() {
    use crate::reaper::ExitSlot;
    use crate::service::exec::exec_handle::{ExecHandle, ExitStatus};
    use crate::service::exec::registry::ExecutionRegistry;
    use boxlite_shared::exec_output::Event as OutputEvent;
    use boxlite_shared::ExecutionInfo;
    use nix::unistd::{pipe, write, Pid};

    let registry = ExecutionRegistry::new();
    let (_old_req_tx, old_req_rx) = mpsc::channel(1);
    let mut stale_stream = registry
        .subscribe_logs(ReceiverStream::new(old_req_rx), false)
        .await
        .unwrap();

    // Live main execution: writes pre-checkpoint bytes, then stays running across restore.
    let (_main_in_peer, main_in) = pipe().unwrap();
    let (main_out, main_out_peer) = pipe().unwrap();
    let (main_err, main_err_peer) = pipe().unwrap();
    let (main_exit, main_exit_tx) = ExitSlot::pending_for_test();
    let main_handle =
        ExecHandle::new(Pid::from_raw(999_101), main_in, main_out, Some(main_err)).unwrap();
    let main_state = ExecutionState::new_for_test(main_handle, main_exit)
        .with_metadata(ExecutionInfo {
            execution_id: "main-1".into(),
            argv: vec!["app".into()],
            started_at: 1,
            tty: false,
            is_main_session: true,
        })
        .with_log_eligible(true);
    assert!(registry.register("main-1".into(), main_state).await);

    // Live SFTP helper (tty == false, but log_eligible == false) must NEVER be attached on restore.
    let (_sftp_in_peer, sftp_in) = pipe().unwrap();
    let (sftp_out, sftp_out_peer) = pipe().unwrap();
    let (sftp_exit, _sftp_exit_tx) = ExitSlot::pending_for_test();
    let sftp_handle = ExecHandle::new(Pid::from_raw(999_102), sftp_in, sftp_out, None).unwrap();
    let sftp_state = ExecutionState::new_for_test(sftp_handle, sftp_exit)
        .with_metadata(ExecutionInfo {
            execution_id: "sftp-1".into(),
            argv: vec!["sftp-server".into()],
            started_at: 2,
            tty: false,
            is_main_session: false,
        })
        .with_log_eligible(false);
    assert!(registry.register("sftp-1".into(), sftp_state).await);

    // Pre-checkpoint output arrives on the stale observer and is buffered in OutputManager's ring.
    write(&main_out_peer, b"before-checkpoint\n").unwrap();
    let first = tokio::time::timeout(Duration::from_secs(2), stale_stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(first.execution_id, "main-1");

    // Ordinary non-replace subscription still rejects duplicate active observer.
    assert_eq!(
        registry
            .subscribe_logs(stream::pending(), false)
            .await
            .err()
            .unwrap()
            .code(),
        tonic::Code::AlreadyExists
    );

    // Post-restore replace subscription cancels stale stream without emitting Drained and attaches from tail.
    let (_new_req_tx, new_req_rx) = mpsc::channel(1);
    let mut restored_stream = registry
        .subscribe_logs(ReceiverStream::new(new_req_rx), true)
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(1), stale_stream.next())
            .await
            .unwrap()
            .is_none(),
        "replaced observer must terminate cleanly without Drained"
    );

    // Post-restore writes: SFTP binary traffic is ignored; main's new output & exit arrive cleanly.
    write(&sftp_out_peer, b"\x00\x01sftp-payload\n").unwrap();
    write(&main_out_peer, b"after-restore\n").unwrap();
    drop(main_out_peer);
    drop(main_err_peer);
    let _ = main_exit_tx.send(Some(ExitStatus::Code(0)));

    let mut post_restore_out = Vec::new();
    let mut saw_exit = false;
    while let Ok(Some(Ok(frame))) =
        tokio::time::timeout(Duration::from_secs(2), restored_stream.next()).await
    {
        assert_eq!(
            frame.execution_id, "main-1",
            "non-eligible SFTP session must never emit log frames"
        );
        assert!(frame.main);
        match frame.event {
            Some(Event::Output(o)) => {
                if let Some(OutputEvent::Stdout(s)) = o.event {
                    post_restore_out.extend_from_slice(&s.data);
                }
            }
            Some(Event::Exit(exit)) => {
                assert_eq!(exit.exit_code, 0);
                saw_exit = true;
                break;
            }
            _ => {}
        }
    }
    assert_eq!(post_restore_out, b"after-restore\n");
    assert!(saw_exit);
    drop(sftp_out_peer);
}
