use super::*;

#[tokio::test]
async fn poll_or_spawn_connects_synchronously_to_unix_socket() {
    let dir = tempfile::tempdir().unwrap();
    let sock_path = dir.path().join("ready.sock");
    let listener = std::os::unix::net::UnixListener::bind(&sock_path).unwrap();
    listener.set_nonblocking(true).unwrap();
    let uri = format!("unix://{}", sock_path.display());

    // In a current_thread runtime, a non-blocking accept() immediately after
    // poll_or_spawn returns (without yielding) only succeeds if the connect was
    // initiated synchronously on the first poll rather than deferred to spawn.
    poll_or_spawn(async move {
        notify_host_ready(uri).await.unwrap();
    })
    .await;

    assert!(
        listener.accept().is_ok(),
        "host should see connection immediately without yielding"
    );
}

#[tokio::test]
async fn poll_or_spawn_completes_pending_future_without_missed_wakeup() {
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

    poll_or_spawn(async move {
        let _ = rx.await;
        let _ = done_tx.send(());
    })
    .await;

    // Signal after poll_or_spawn returned Pending and spawned the future.
    let _ = tx.send(());
    tokio::time::timeout(std::time::Duration::from_secs(1), done_rx)
        .await
        .expect("spawned future should wake and complete")
        .unwrap();
}

#[tokio::test]
async fn notify_host_ready_failure_does_not_panic_when_polled_or_spawned() {
    let dir = tempfile::tempdir().unwrap();
    let missing_sock = dir.path().join("missing.sock");
    let uri = format!("unix://{}", missing_sock.display());
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

    poll_or_spawn(async move {
        let err = notify_host_ready(uri).await.unwrap_err();
        assert!(matches!(err, BoxliteError::Internal(_)));
        let _ = done_tx.send(());
    })
    .await;

    tokio::time::timeout(std::time::Duration::from_secs(1), done_rx)
        .await
        .expect("failed notify should be logged without blocking")
        .unwrap();
}
