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
    tx.send(Ok(LogRequest { acknowledge: true })).await.unwrap();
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

    tx.send(Ok(LogRequest { acknowledge: true })).await.unwrap();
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
                .send(Ok(LogRequest { acknowledge: true }))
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
                .send(Ok(LogRequest { acknowledge: true }))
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
