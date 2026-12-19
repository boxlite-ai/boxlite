use super::super::GuestSession;
use super::{Connection, connect_unix, connect_with_retry};
use boxlite_shared::{
    BoxTransport, Ssh, SshClient, SshControlRequest, SshControlResponse, SshServer,
};
use std::io::IoSlice;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tonic::{Request, Response, Status};

struct Control;

#[tonic::async_trait]
impl Ssh for Control {
    type WatchUsageStream =
        futures::stream::BoxStream<'static, Result<boxlite_shared::SshUsageResponse, Status>>;

    async fn watch_usage(
        &self,
        request: Request<boxlite_shared::SshUsageRequest>,
    ) -> Result<Response<Self::WatchUsageStream>, Status> {
        let batch = self.take_usage(request).await?.into_inner();
        use futures::StreamExt;
        Ok(Response::new(
            futures::stream::iter([Ok(batch)])
                .chain(futures::stream::pending())
                .boxed(),
        ))
    }

    async fn take_usage(
        &self,
        _: Request<boxlite_shared::SshUsageRequest>,
    ) -> Result<Response<boxlite_shared::SshUsageResponse>, Status> {
        Ok(Response::new(boxlite_shared::SshUsageResponse::default()))
    }

    async fn control(
        &self,
        _: Request<SshControlRequest>,
    ) -> Result<Response<SshControlResponse>, Status> {
        Ok(Response::new(SshControlResponse::default()))
    }
}

fn spawn_ssh_server(path: &Path) -> (oneshot::Sender<()>, JoinHandle<()>) {
    if path.exists() {
        std::fs::remove_file(path).unwrap();
    }
    let listener = UnixListener::bind(path).unwrap();
    spawn_ssh_server_with_first(listener, None)
}

fn spawn_ssh_server_with_first(
    listener: UnixListener,
    first_stream: Option<UnixStream>,
) -> (oneshot::Sender<()>, JoinHandle<()>) {
    let incoming =
        futures::stream::unfold((first_stream, listener), |(first, listener)| async move {
            let item = match first {
                Some(stream) => Ok(stream),
                None => listener.accept().await.map(|(stream, _)| stream),
            };
            Some((item, (None, listener)))
        });
    let (stop, stopped) = oneshot::channel();
    let server = tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(SshServer::new(Control))
            .serve_with_incoming_shutdown(incoming, async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
    });
    (stop, server)
}

async fn assert_connects_when_listener_appears(path: PathBuf) {
    let connect_path = path.clone();
    let connection = tokio::spawn(async move { connect_unix(&connect_path).await });

    // Virtual time advances only after runnable work has drained, so the
    // connector encounters the missing/refused socket before it can listen.
    tokio::time::sleep(Duration::from_millis(100)).await;
    tokio::time::resume();

    let (stop, server) = spawn_ssh_server(&path);

    let channel = tokio::time::timeout(Duration::from_secs(2), connection)
        .await
        .expect("listener readiness must complete promptly")
        .unwrap()
        .expect("a listener appearing within the connection deadline must connect");
    SshClient::new(channel)
        .control(SshControlRequest::default())
        .await
        .expect("the recovered connection must carry a real RPC");
    stop.send(()).unwrap();
    server.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn unix_connect_retries_with_initial_1ms_backoff() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("control.sock");
    let connect_path = path.clone();
    let started = Instant::now();
    let connection = tokio::spawn(async move { connect_unix(&connect_path).await });

    // Virtual time advances only after runnable work has drained, so connect_unix
    // hits NotFound and enters its 1ms backoff sleep before the listener binds.
    tokio::time::sleep(Duration::from_micros(500)).await;
    let listener = UnixListener::bind(&path).unwrap();
    let (first_stream, _) = tokio::time::timeout(Duration::from_millis(5), listener.accept())
        .await
        .expect("connect_unix must retry and connect before 5ms")
        .unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(1) && elapsed < Duration::from_millis(10),
        "expected 1ms-scale initial backoff recovery, got {elapsed:?}"
    );

    // Resume time for tonic's HTTP/2 I/O handshake, matching the other RPC tests.
    tokio::time::resume();
    let (stop, server) = spawn_ssh_server_with_first(listener, Some(first_stream));

    let channel = tokio::time::timeout(Duration::from_secs(2), connection)
        .await
        .expect("listener readiness must complete promptly")
        .unwrap()
        .expect("a listener appearing before 1ms retry must connect");
    SshClient::new(channel)
        .control(SshControlRequest::default())
        .await
        .expect("the recovered connection must carry a real RPC");
    stop.send(()).unwrap();
    server.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn unix_connect_waits_for_missing_socket() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("control.sock");
    assert_eq!(
        UnixStream::connect(&path).await.unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    assert_connects_when_listener_appears(path).await;
}

#[tokio::test(start_paused = true)]
async fn unix_connect_waits_for_refused_socket() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("control.sock");
    drop(UnixListener::bind(&path).unwrap());
    assert_eq!(
        UnixStream::connect(&path).await.unwrap_err().kind(),
        std::io::ErrorKind::ConnectionRefused
    );
    assert_connects_when_listener_appears(path).await;
}

#[tokio::test(start_paused = true)]
async fn unix_connect_missing_socket_obeys_connection_deadline() {
    let home = tempfile::tempdir().unwrap();
    let started = Instant::now();
    let result = connect_unix(&home.path().join("missing.sock")).await;
    assert!(result.is_err());
    assert!(
        started.elapsed() >= Duration::from_secs(30),
        "a transient failure must wait for the configured connection deadline"
    );
    assert!(started.elapsed() < Duration::from_secs(31));
}

#[tokio::test(start_paused = true)]
async fn unix_connect_invalid_path_fails_without_retrying() {
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join("not-a-directory");
    std::fs::write(&file, b"").unwrap();
    let started = Instant::now();
    let result = connect_unix(&file.join("control.sock")).await;
    assert!(result.is_err());
    assert_eq!(started.elapsed(), Duration::ZERO);
}

fn spawn_counting_ssh_server(
    path: &Path,
) -> (Arc<AtomicUsize>, oneshot::Sender<()>, JoinHandle<()>) {
    if path.exists() {
        std::fs::remove_file(path).unwrap();
    }
    let listener = UnixListener::bind(path).unwrap();
    let accepts = Arc::new(AtomicUsize::new(0));
    let accepts_server = Arc::clone(&accepts);
    let incoming = futures::stream::unfold(listener, move |listener| {
        let accepts_server = Arc::clone(&accepts_server);
        async move {
            let res = listener.accept().await.map(|(stream, _)| {
                accepts_server.fetch_add(1, Ordering::SeqCst);
                stream
            });
            Some((res, listener))
        }
    });
    let (stop, stopped) = oneshot::channel();
    let server = tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(SshServer::new(Control))
            .serve_with_incoming_shutdown(incoming, async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
    });
    (accepts, stop, server)
}

#[tokio::test]
async fn connection_reset_clears_cached_channel_and_reconnects() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("box.sock");
    let (accepts, stop, server) = spawn_counting_ssh_server(&sock);

    let conn = Connection::new(BoxTransport::unix(sock));
    let ch1 = conn.channel().await.unwrap();
    SshClient::new(ch1)
        .control(SshControlRequest::default())
        .await
        .unwrap();
    // Calling channel() again reuses the cached connection without a second accept.
    let ch1_cached = conn.channel().await.unwrap();
    SshClient::new(ch1_cached)
        .control(SshControlRequest::default())
        .await
        .unwrap();
    assert_eq!(accepts.load(Ordering::SeqCst), 1);

    conn.reset().await;
    assert!(conn.channel.lock().await.is_none());
    assert_eq!(accepts.load(Ordering::SeqCst), 1);

    let ch2 = conn.channel().await.unwrap();
    SshClient::new(ch2)
        .control(SshControlRequest::default())
        .await
        .unwrap();
    assert_eq!(accepts.load(Ordering::SeqCst), 2);

    let _ = stop.send(());
    server.await.unwrap();
}

#[tokio::test]
async fn guest_session_reset_forces_new_connection() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("box.sock");
    let (accepts, stop, server) = spawn_counting_ssh_server(&sock);

    let session = GuestSession::new(BoxTransport::unix(sock));
    session
        .ssh()
        .await
        .unwrap()
        .control(SshControlRequest::default())
        .await
        .unwrap();
    // Subsequent interface calls reuse the cached channel until reset().
    session
        .ssh()
        .await
        .unwrap()
        .control(SshControlRequest::default())
        .await
        .unwrap();
    assert_eq!(accepts.load(Ordering::SeqCst), 1);

    session.reset().await;
    session
        .ssh()
        .await
        .unwrap()
        .control(SshControlRequest::default())
        .await
        .unwrap();
    assert_eq!(accepts.load(Ordering::SeqCst), 2);

    let _ = stop.send(());
    server.await.unwrap();
}

#[tokio::test]
async fn connection_reset_before_first_connect_is_noop() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("box.sock");
    let (accepts, stop, server) = spawn_counting_ssh_server(&sock);

    let conn = Connection::new(BoxTransport::unix(sock));
    conn.reset().await;
    conn.reset().await;
    let ch = conn.channel().await.unwrap();
    SshClient::new(ch)
        .control(SshControlRequest::default())
        .await
        .unwrap();
    assert_eq!(accepts.load(Ordering::SeqCst), 1);

    let _ = stop.send(());
    server.await.unwrap();
}

#[tokio::test]
async fn connection_failed_connect_does_not_cache_channel() {
    let home = tempfile::tempdir().unwrap();
    let parent = home.path().join("sock-dir");
    std::fs::write(&parent, b"").unwrap();
    let sock = parent.join("control.sock");
    let conn = Connection::new(BoxTransport::unix(sock.clone()));
    assert!(conn.channel().await.is_err());

    std::fs::remove_file(&parent).unwrap();
    std::fs::create_dir(&parent).unwrap();
    let (accepts, stop, server) = spawn_counting_ssh_server(&sock);

    let ch = conn.channel().await.unwrap();
    SshClient::new(ch)
        .control(SshControlRequest::default())
        .await
        .unwrap();
    assert_eq!(accepts.load(Ordering::SeqCst), 1);

    let _ = stop.send(());
    server.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn unix_connect_cancellation_stops_waiting() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("control.sock");
    let connect_path = path.clone();
    let connection = tokio::spawn(async move { connect_unix(&connect_path).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    connection.abort();
    assert!(connection.await.unwrap_err().is_cancelled());

    let listener = UnixListener::bind(&path).unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(1), listener.accept())
            .await
            .is_err(),
        "a cancelled connection must not retry when the socket appears"
    );
}

/// Every slice of a vectored write through the guest connection reaches the
/// peer in order.
#[tokio::test]
async fn vectored_writes_reach_the_peer_in_slice_order() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("box.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let (client, accepted) = tokio::join!(connect_with_retry(&path), listener.accept());
    let mut client = client.unwrap();
    let mut peer = accepted.unwrap().0;

    let sent = client
        .write_vectored(&[IoSlice::new(b"hello "), IoSlice::new(b"world")])
        .await
        .unwrap();
    let mut received = vec![0u8; sent];
    peer.read_exact(&mut received).await.unwrap();
    assert_eq!(received, b"hello world");
}

/// A guest agent that closes its socket must fail the host's next vectored
/// write with `EPIPE`. The plain `writev` underneath raises `SIGPIPE`, which a
/// Go or CGO host keeps lethal on a thread it does not own, so the process ends
/// with no panic. The check therefore runs in a child of this test binary.
#[cfg(target_os = "linux")]
mod closed_peer {
    use super::connect_with_retry;
    use std::io::IoSlice;
    use std::process::{Command, ExitStatus};
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;

    /// Set when this binary is the child that runs the test below.
    const CHILD: &str = "BOXLITE_TEST_CLOSED_PEER_CHILD";

    /// Exit code of a child that reached its check and passed. Libtest also
    /// exits with `0` when `--exact` selects no test, so `0` would prove nothing.
    const CHILD_PASSED: i32 = 3;

    /// Bounds a child that cannot reach its check.
    const EXIT_DEADLINE: Duration = Duration::from_secs(30);

    /// Run this binary's test `test` in a fresh process and report how it ended.
    fn exit_status(test: &str) -> ExitStatus {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test])
            .env(CHILD, "1")
            .spawn()
            .expect("spawn this test binary");
        let deadline = Instant::now() + EXIT_DEADLINE;
        loop {
            if let Some(status) = child.try_wait().expect("wait for the child") {
                return status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("the child running `{test}` did not exit within {EXIT_DEADLINE:?}");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Leave `SIGPIPE` lethal and unblocked on the calling thread, as a Go or
    /// CGO host leaves it on a thread it does not own.
    fn arm_sigpipe() {
        // SAFETY: `signal` changes only the disposition of `SIGPIPE`.
        assert_ne!(
            unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) },
            libc::SIG_ERR
        );
        // SAFETY: a zeroed signal set is valid input to the two calls below.
        let mut set: libc::sigset_t = unsafe { std::mem::zeroed() };
        // SAFETY: `set` is a live signal set, and the mask applies to this thread only.
        unsafe {
            assert_eq!(libc::sigemptyset(&mut set), 0);
            assert_eq!(libc::sigaddset(&mut set, libc::SIGPIPE), 0);
            assert_eq!(
                libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut()),
                0
            );
        }
    }

    const VECTORED_WRITE_TEST: &str =
        "portal::connection::tests::closed_peer::vectored_write_to_closed_peer_returns_epipe";

    #[tokio::test]
    async fn vectored_write_to_closed_peer_returns_epipe() {
        if std::env::var_os(CHILD).is_none() {
            let status = exit_status(VECTORED_WRITE_TEST);
            assert_eq!(status.code(), Some(CHILD_PASSED), "child ended: {status}");
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("box.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let (client, accepted) = tokio::join!(connect_with_retry(&path), listener.accept());
        let mut client = client.unwrap();

        // The guest agent closes its end. EOF shows the close has completed.
        drop(accepted.unwrap().0);
        let mut byte = [0u8; 1];
        assert_eq!(client.read(&mut byte).await.unwrap(), 0);

        arm_sigpipe();

        let error = client
            .write_vectored(&[IoSlice::new(b"hello "), IoSlice::new(b"world")])
            .await
            .expect_err("a closed peer rejects the write");
        assert_eq!(error.raw_os_error(), Some(libc::EPIPE));
        std::process::exit(CHILD_PASSED);
    }
}
