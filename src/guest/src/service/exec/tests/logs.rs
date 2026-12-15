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
    finish.await;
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
