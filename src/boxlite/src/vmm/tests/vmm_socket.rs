use super::*;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;

const GROW: &[u8] = br#"{"block_id":"container","bytes":4096}"#;
const TEST_TIMEOUT: Duration = Duration::from_secs(5);

fn assert_pipe_eof_bounded(pipe_read: &mut File) {
    let mut pollfd = libc::pollfd {
        fd: pipe_read.as_raw_fd(),
        events: libc::POLLIN | libc::POLLHUP,
        revents: 0,
    };
    // SAFETY: `pollfd` points to a single valid `libc::pollfd`.
    let ready = unsafe { libc::poll(&mut pollfd, 1, 500) };
    assert!(
        ready > 0,
        "pipe read end did not reach EOF within 500ms (FD leaked)"
    );
    let mut eof_buf = [0u8; 1];
    assert_eq!(pipe_read.read(&mut eof_buf).unwrap(), 0);
}

fn runtime() -> Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .unwrap()
}

fn answer(
    runtime: &Runtime,
    stream: UnixStream,
    owner: libc::uid_t,
    handler: &mut impl FnMut(ControlOp, Vec<File>) -> ControlResponse,
) -> io::Result<()> {
    answer_with_shutdown(runtime, stream, owner, handler, || {
        panic!("unexpected shim shutdown")
    })
}

fn echo_resize(op: ControlOp, files: Vec<File>) -> ControlResponse {
    assert!(files.is_empty());
    match op {
        ControlOp::ResizeDisk { bytes, .. } => Ok(ControlReply::DiskSize(bytes)),
        _ => panic!("expected a resize request"),
    }
}

fn http_request(method: &str, path: &str, body: &[u8]) -> Vec<u8> {
    let headers = format!(
        "{method} {path} HTTP/1.1\r\nHost: vmm\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len(),
    );
    [headers.as_bytes(), body].concat()
}

fn write_http(mut stream: &UnixStream, method: &str, path: &str, body: &[u8]) {
    stream.write_all(&http_request(method, path, body)).unwrap();
}

fn owner_uid() -> libc::uid_t {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() }
}

fn set_response_timeout(stream: &UnixStream) {
    // Darwin can reject timeout changes after the peer disconnects.
    stream.set_read_timeout(Some(TEST_TIMEOUT)).unwrap();
}

fn read_http(mut stream: &UnixStream) -> String {
    let mut response = String::new();
    if let Err(error) = stream.read_to_string(&mut response) {
        // Rejecting a request can close the socket with unread input.
        assert!(
            error.kind() == io::ErrorKind::ConnectionReset && !response.is_empty(),
            "{error}"
        );
    }
    response
}

fn raw_http(path: &Path, method: &str, route: &str, body: &[u8]) -> String {
    let client = UnixStream::connect(path).unwrap();
    set_response_timeout(&client);
    write_http(&client, method, route, body);
    read_http(&client)
}

#[test]
fn http_resize_reaches_the_handler() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vmm.sock");
    serve(&path, |op, _| match op {
        ControlOp::ResizeDisk { block_id, bytes } => {
            assert_eq!(block_id, "container");
            assert_eq!(bytes, 4096);
            Ok(ControlReply::DiskSize(bytes))
        }
        _ => panic!("expected a resize request"),
    })
    .unwrap();
    let reply = raw_http(&path, "POST", RESIZE_PATH, GROW);
    assert!(reply.starts_with("HTTP/1.1 200 "), "{reply}");
    assert!(reply.ends_with(r#"{"Ok":{"disk_size":4096}}"#), "{reply}");
}

#[tokio::test]
async fn a_request_reaches_the_handler_and_its_answer_returns() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vmm.sock");
    serve(&path, |op, _| match op {
        ControlOp::ResizeDisk { block_id, bytes } if block_id == "container" => {
            Ok(ControlReply::DiskSize(bytes))
        }
        ControlOp::ResizeDisk { block_id, .. } => {
            Err(ControlError::InvalidInput(format!("no disk {block_id}")))
        }
        _ => panic!("expected a resize request"),
    })
    .unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "the socket is owner-only");

    assert_eq!(
        timeout(TEST_TIMEOUT, request_resize(&path, "container", 4096))
            .await
            .unwrap()
            .unwrap(),
        Ok(ControlReply::DiskSize(4096))
    );
    assert_eq!(
        timeout(TEST_TIMEOUT, request_resize(&path, "missing", 4096))
            .await
            .unwrap()
            .unwrap(),
        Err(ControlError::InvalidInput("no disk missing".into()))
    );
}

#[tokio::test]
async fn client_returns_reply_when_socket_shutdown_would_fail() {
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    struct ShutdownFails(tokio::net::UnixStream);

    impl AsyncRead for ShutdownFails {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.0).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for ShutdownFails {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<io::Result<usize>> {
            Pin::new(&mut self.0).poll_write(cx, bytes)
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.0).poll_flush(cx)
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            // Darwin can report ENOTCONN when the peer already closed.
            Poll::Ready(Err(io::ErrorKind::NotConnected.into()))
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vmm.sock");
    serve(&path, echo_resize).unwrap();
    let stream = tokio::net::UnixStream::connect(&path).await.unwrap();

    let reply = timeout(
        TEST_TIMEOUT,
        exchange_http(
            TokioIo::new(ShutdownFails(stream)),
            RESIZE_PATH,
            GROW.to_vec(),
            MAX_BODY,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(reply, Ok(ControlReply::DiskSize(4096)));
}

#[test]
fn accept_recovers_from_temporary_errors_with_bounded_backoff() {
    let (client, stream) = UnixStream::pair().unwrap();
    set_response_timeout(&client);
    write_http(&client, "POST", RESIZE_PATH, GROW);

    let accept_error = |errno| Err(io::Error::from_raw_os_error(errno));
    let incoming = [
        accept_error(libc::EMFILE),
        accept_error(libc::ENFILE),
        accept_error(libc::ECONNABORTED),
        accept_error(libc::EINTR),
        accept_error(libc::EMFILE),
        accept_error(libc::ENFILE),
        accept_error(libc::EMFILE),
        accept_error(libc::ENFILE),
        Ok(stream),
        accept_error(libc::EMFILE),
        accept_error(libc::EBADF),
    ];
    let incoming = incoming.into_iter().chain(std::iter::once_with(|| {
        panic!("the listener must stop accepting after EBADF")
    }));
    let mut waits = Vec::new();
    serve_connections(&runtime(), incoming, owner_uid(), echo_resize, |delay| {
        waits.push(delay)
    });

    let reply = read_http(&client);
    assert!(reply.starts_with("HTTP/1.1 200 "), "{reply}");
    assert_eq!(waits, [5, 10, 20, 40, 50, 50, 5].map(Duration::from_millis));
}

#[test]
fn only_the_versioned_post_route_can_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vmm.sock");
    serve(&path, |_, _| panic!("invalid requests must not dispatch")).unwrap();

    let reply = raw_http(&path, "POST", "/v2/resize-disk", GROW);
    assert!(reply.starts_with("HTTP/1.1 404 "), "{reply}");
    let reply = raw_http(&path, "GET", RESIZE_PATH, &[]);
    assert!(reply.starts_with("HTTP/1.1 405 "), "{reply}");
    assert!(reply.contains("\r\nallow: POST\r\n"), "{reply}");
}

#[test]
fn request_size_and_read_deadlines_are_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vmm.sock");
    serve(&path, |op, directory| {
        assert!(matches!(&op, ControlOp::ResizeDisk { block_id, .. } if block_id == "container"));
        echo_resize(op, directory)
    })
    .unwrap();

    let mut headers = UnixStream::connect(&path).unwrap();
    set_response_timeout(&headers);
    let mut request = format!("POST {RESIZE_PATH} HTTP/1.1\r\nHost: vmm\r\nX-Pad: ").into_bytes();
    request.resize(HTTP_BUFFER, b'x');
    headers.write_all(&request).unwrap();
    let reply = read_http(&headers);
    assert!(reply.starts_with("HTTP/1.1 431 "), "{reply}");

    let padded_json = [GROW, &vec![b' '; MAX_BODY + 1 - GROW.len()]].concat();
    let reply = raw_http(&path, "POST", RESIZE_PATH, &padded_json);
    assert!(reply.starts_with("HTTP/1.1 413 "), "{reply}");

    let reply = raw_http(&path, "POST", RESIZE_PATH, &padded_json[..MAX_BODY]);
    assert!(reply.starts_with("HTTP/1.1 200 "), "{reply}");

    let mut blocked = UnixStream::connect(&path).unwrap();
    set_response_timeout(&blocked);
    blocked
        .write_all(b"POST /v1/resize-disk HTTP/1.1\r\nHost: vmm\r\nContent-Length: 50\r\n\r\n{")
        .unwrap();
    let reply = read_http(&blocked);
    assert!(reply.starts_with("HTTP/1.1 408 "), "{reply}");

    let _silent = UnixStream::connect(&path).unwrap();
    let reply = raw_http(&path, "POST", RESIZE_PATH, GROW);
    assert!(reply.starts_with("HTTP/1.1 200 "), "{reply}");
}

#[test]
fn only_complete_first_requests_dispatch_when_clients_disconnect_before_accept() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vmm.sock");
    let listener = UnixListener::bind(&path).unwrap();

    let client = UnixStream::connect(&path).unwrap();
    write_http(&client, "POST", RESIZE_PATH, GROW);
    write_http(
        &client,
        "POST",
        RESIZE_PATH,
        br#"{"block_id":"container","bytes":8192}"#,
    );
    drop(client);

    let mut partial = UnixStream::connect(&path).unwrap();
    partial
        .write_all(b"POST /v1/resize-disk HTTP/1.1\r\nHost: vmm\r\nContent-Length: 50\r\n\r\n{")
        .unwrap();
    drop(partial);
    let client = UnixStream::connect(&path).unwrap();
    set_response_timeout(&client);
    write_http(&client, "POST", RESIZE_PATH, GROW);

    let mut submitted = Vec::new();
    serve_connections(
        &runtime(),
        listener.incoming().take(3),
        owner_uid(),
        |op, directory| {
            let reply = echo_resize(op, directory);
            match &reply {
                Ok(ControlReply::DiskSize(bytes)) => submitted.push(*bytes),
                _ => panic!("expected a resize reply"),
            }
            reply
        },
        std::thread::sleep,
    );
    assert_eq!(submitted, [4096, 4096]);
    let reply = read_http(&client);
    assert!(reply.starts_with("HTTP/1.1 200 "), "{reply}");
}

#[test]
fn a_stalled_reply_releases_the_connection_at_the_deadline() {
    let (client, mut stream) = UnixStream::pair().unwrap();
    stream.set_nonblocking(true).unwrap();
    loop {
        match stream.write(&[0; 4096]) {
            Ok(size) => assert!(size > 0),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(error) => panic!("fill socket buffer: {error}"),
        }
    }
    write_http(&client, "POST", RESIZE_PATH, GROW);

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    let mut dispatched = false;
    let error = answer(&runtime, stream, owner_uid(), &mut |op, directory| {
        dispatched = true;
        echo_resize(op, directory)
    })
    .unwrap_err();
    assert!(dispatched, "only the reply should stall");
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
}

#[test]
fn serving_replaces_a_stale_socket() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vmm.sock");
    drop(UnixListener::bind(&path).unwrap());
    serve(&path, echo_resize).unwrap();
    let reply = raw_http(&path, "POST", RESIZE_PATH, GROW);
    assert!(reply.starts_with("HTTP/1.1 200 "), "{reply}");
}

#[test]
fn resize_requires_a_block_id_and_rejects_index_only_requests() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vmm.sock");
    serve(&path, |_, _| {
        panic!("invalid requests must not reach the handler")
    })
    .unwrap();
    for body in [
        br#"{"bytes":4096}"#.as_slice(),
        br#"{"index":0,"bytes":4096}"#.as_slice(),
    ] {
        let reply = raw_http(&path, "POST", RESIZE_PATH, body);
        assert!(reply.starts_with("HTTP/1.1 400 "), "{reply}");
    }
}

#[test]
fn a_framed_client_cannot_dispatch_to_an_http_shim() {
    let body = br#"{"version":1,"op":"resize_disk","block_id":"container","bytes":4096}"#;
    let (mut client, stream) = UnixStream::pair().unwrap();
    set_response_timeout(&client);
    client
        .write_all(&[&(body.len() as u32).to_le_bytes(), body.as_slice()].concat())
        .unwrap();
    client.shutdown(std::net::Shutdown::Write).unwrap();

    let _ = answer(&runtime(), stream, owner_uid(), &mut |_, _| {
        panic!("framed requests must not dispatch")
    });
    let reply = read_http(&client);
    assert!(
        reply.is_empty() || reply.starts_with("HTTP/1.1 400 "),
        "{reply}"
    );
}

#[tokio::test]
async fn the_client_rejects_an_oversized_reply() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vmm.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let peer = async {
        let (stream, _) = listener.accept().await.unwrap();
        let _ = hyper::server::conn::http1::Builder::new()
            .keep_alive(false)
            .header_read_timeout(None)
            .serve_connection(
                TokioIo::new(stream),
                hyper::service::service_fn(|request: Request<Incoming>| async {
                    let _ = request.into_body().collect().await.unwrap();
                    Ok::<_, Infallible>(Response::new(Full::new(Bytes::from(vec![
                        b' ';
                        MAX_BODY + 1
                    ]))))
                }),
            )
            .await;
    };
    let (reply, ()) = timeout(TEST_TIMEOUT, async {
        tokio::join!(request_resize(&path, "container", 4096), peer)
    })
    .await
    .unwrap();
    assert!(
        reply
            .unwrap_err()
            .into_inner()
            .unwrap()
            .is::<LengthLimitError>()
    );
}

#[cfg(all(
    feature = "native",
    target_os = "linux",
    target_arch = "x86_64",
    target_env = "gnu"
))]
#[test]
fn http_runs_under_the_production_vmm_filter() {
    const CHILD: &str = "BOXLITE_TEST_HTTP_SECCOMP_CHILD";
    const DONE: &str = "HTTP resize served under VMM seccomp";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "vmm::vmm_socket::tests::http_runs_under_the_production_vmm_filter",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains(DONE),
            "{:?}\n{stdout}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr),
        );
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    crate::jailer::seccomp::apply_vmm_filter("vmm-http-test").unwrap();
    let path = dir.path().join("vmm.sock");
    serve(&path, echo_resize).unwrap();
    let reply = raw_http(&path, "POST", RESIZE_PATH, GROW);
    assert!(reply.starts_with("HTTP/1.1 200 "), "{reply}");
    println!("{DONE}");
}

const CHECKPOINT_BODY: &[u8] = br#"{"op":"pause"}"#;
const PAUSED: ControlReply = ControlReply::Vm(VmReply::Paused);

fn checkpoint_op() -> ControlOp {
    ControlOp::Vm {
        command: VmCommand::Pause,
    }
}

#[tokio::test]
async fn checkpoint_client_posts_only_the_command() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vmm.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let client = tokio::task::spawn_blocking(move || request(&path, checkpoint_op(), TEST_TIMEOUT));
    let peer = async {
        let (stream, _) = listener.accept().await.unwrap();
        let service = hyper::service::service_fn(|request: Request<Incoming>| async move {
            assert_eq!(request.method(), Method::POST);
            assert_eq!(request.uri(), "/v1/vm-control");
            let body = request.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
                serde_json::from_slice::<serde_json::Value>(CHECKPOINT_BODY).unwrap()
            );
            let reply = json_reply(StatusCode::OK, &Ok(PAUSED), MAX_CHECKPOINT_BODY);
            Ok::<_, Infallible>(reply)
        });
        hyper::server::conn::http1::Builder::new()
            .keep_alive(false)
            .header_read_timeout(None)
            .serve_connection(TokioIo::new(stream), service)
            .await
            .unwrap();
    };
    timeout(TEST_TIMEOUT, peer).await.unwrap();
    assert_eq!(client.await.unwrap().unwrap(), PAUSED);
}

#[test]
fn vm_control_wire_roundtrips_all_three_commands_and_rejects_unknown_fields() {
    let pairs = [
        (VmCommand::Pause, VmReply::Paused, "pause", "paused"),
        (VmCommand::Save, VmReply::Saved, "save", "saved"),
        (VmCommand::Resume, VmReply::Resumed, "resume", "resumed"),
        (
            VmCommand::Stop,
            VmReply::StopRequested,
            "stop",
            "stop_requested",
        ),
    ];

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vmm.sock");
    serve(&path, move |op, files| {
        assert!(files.is_empty());
        let ControlOp::Vm { command } = op else {
            panic!("expected ControlOp::Vm, got {op:?}");
        };
        let (_, reply, _, _) = pairs
            .iter()
            .find(|(cmd, _, _, _)| *cmd == command)
            .expect("unexpected VmCommand");
        Ok(ControlReply::Vm(*reply))
    })
    .unwrap();

    for (command, reply, op_name, status_name) in pairs {
        let cmd_json = serde_json::to_value(command).unwrap();
        assert_eq!(cmd_json, serde_json::json!({ "op": op_name }));
        let reply_json = serde_json::to_value(reply).unwrap();
        assert_eq!(reply_json, serde_json::json!({ "status": status_name }));

        let got = exchange(&path, ControlOp::Vm { command }, &[], TEST_TIMEOUT).unwrap();
        assert_eq!(got, Ok(ControlReply::Vm(reply)));

        for (extra_key, extra_val) in [
            ("version", serde_json::json!(1)),
            ("path", serde_json::json!("/tmp/checkpoint")),
        ] {
            let mut bad_cmd = cmd_json.clone();
            bad_cmd[extra_key] = extra_val;
            let cmd_bytes = serde_json::to_vec(&bad_cmd).unwrap();
            let http_reply = raw_http(&path, "POST", CHECKPOINT_PATH, &cmd_bytes);
            assert!(
                http_reply.starts_with("HTTP/1.1 400 "),
                "expected 400 for unknown field {extra_key} on {command:?}: {http_reply}"
            );
            assert!(serde_json::from_slice::<VmCommand>(&cmd_bytes).is_err());
        }

        for (extra_key, extra_val) in [
            ("version", serde_json::json!(1)),
            ("guest_rootfs_path", serde_json::json!("/tmp/rootfs")),
            ("vm_state_bytes", serde_json::json!(4096)),
        ] {
            let mut bad_reply = reply_json.clone();
            bad_reply[extra_key] = extra_val;
            assert!(serde_json::from_value::<VmReply>(bad_reply).is_err());
        }
    }
}

#[test]
fn checkpoint_handler_can_report_unsupported() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vmm.sock");
    serve(&path, |op, _| {
        assert_eq!(op, checkpoint_op());
        Err(ControlError::Unsupported("capture unavailable".into()))
    })
    .unwrap();
    let reply = raw_http(&path, "POST", CHECKPOINT_PATH, CHECKPOINT_BODY);
    assert!(reply.starts_with("HTTP/1.1 501 "), "{reply}");
    assert!(reply.contains("capture unavailable"), "{reply}");
}

#[test]
fn checkpoint_dispatches_only_strict_vm_commands() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vmm.sock");
    let (sent, received) = std::sync::mpsc::channel();
    serve(&path, move |op, _| {
        sent.send(op).unwrap();
        Ok(PAUSED)
    })
    .unwrap();
    let reply = raw_http(&path, "POST", "/v1/vm-control", CHECKPOINT_BODY);
    assert!(reply.starts_with("HTTP/1.1 200 "), "{reply}");
    let (_, body) = reply.split_once("\r\n\r\n").unwrap();
    let response: ControlResponse = serde_json::from_str(body).unwrap();
    assert_eq!(response, Ok(PAUSED));
    assert_eq!(received.try_recv().unwrap(), checkpoint_op());

    for body in [
        r#"{"op":"pause","version":1}"#,
        r#"{"op":"save","path":"/tmp/escape"}"#,
        r#"{"op":"resume","extra":true}"#,
        r#"{"op":"prepare_pause"}"#,
        r#"{"op":"revoke"}"#,
        r#"{"op":"resize_disk","bytes":100,"block_id":"vda"}"#,
        "{",
    ] {
        let reply = raw_http(&path, "POST", CHECKPOINT_PATH, body.as_bytes());
        assert!(reply.starts_with("HTTP/1.1 400 "), "{body}: {reply}");
    }
    let reply = raw_http(&path, "POST", "/v2/vm-control", CHECKPOINT_BODY);
    assert!(reply.starts_with("HTTP/1.1 404 "), "{reply}");
    let reply = raw_http(&path, "GET", CHECKPOINT_PATH, CHECKPOINT_BODY);
    assert!(reply.starts_with("HTTP/1.1 405 "), "{reply}");

    let mut padded = CHECKPOINT_BODY.to_vec();
    padded.resize(64 * 1024 + 1, b' ');
    let reply = raw_http(&path, "POST", CHECKPOINT_PATH, &padded);
    assert!(reply.starts_with("HTTP/1.1 413 "), "{reply}");

    let partial = UnixStream::connect(&path).unwrap();
    partial
        .set_read_timeout(Some(READ_TIMEOUT + Duration::from_secs(1)))
        .unwrap();
    (&partial)
        .write_all(b"POST /v1/vm-control HTTP/1.1\r\nHost: vmm\r\nContent-Length: 32\r\n\r\n{")
        .unwrap();
    let reply = read_http(&partial);
    assert!(reply.starts_with("HTTP/1.1 408 "), "{reply}");
    assert!(received.try_recv().is_err(), "invalid request dispatched");

    padded.pop();
    let reply = raw_http(&path, "POST", CHECKPOINT_PATH, &padded);
    assert!(reply.starts_with("HTTP/1.1 200 "), "{reply}");
    assert_eq!(received.try_recv().unwrap(), checkpoint_op());
}

#[test]
fn checkpoint_request_rejects_an_attached_descriptor() {
    let (mut client, server) = UnixStream::pair().unwrap();
    transport::prepare_stream(&client).unwrap();
    let file = tempfile::tempfile().unwrap();
    let request = http_request("POST", CHECKPOINT_PATH, CHECKPOINT_BODY);
    assert_eq!(
        transport::send_with_files(client.as_raw_fd(), &request[..1], &[file.as_raw_fd()]).unwrap(),
        1
    );
    client.write_all(&request[1..]).unwrap();
    client.set_nonblocking(false).unwrap();
    set_response_timeout(&client);
    answer(&runtime(), server, owner_uid(), &mut |_, _| {
        panic!("descriptor must not dispatch")
    })
    .unwrap();
    let reply = read_http(&client);
    assert!(reply.starts_with("HTTP/1.1 400 "), "{reply}");
    assert!(reply.contains("unexpected file descriptor"), "{reply}");
}

#[test]
fn terminal_checkpoint_failure_replies_before_shim_shutdown() {
    let (client, server) = UnixStream::pair().unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    write_http(&client, "POST", CHECKPOINT_PATH, CHECKPOINT_BODY);
    let mut terminated = false;
    answer_with_shutdown(
        &runtime(),
        server,
        owner_uid(),
        &mut |_, _| Err(ControlError::ShimShutdown("guest terminated".into())),
        || {
            let http = read_http(&client);
            assert!(http.starts_with("HTTP/1.1 500 "), "{http}");
            let (_, body) = http.split_once("\r\n\r\n").unwrap();
            let reply: ControlResponse = serde_json::from_str(body).unwrap();
            assert_eq!(reply, Err(ControlError::Failed("guest terminated".into())));
            terminated = true;
        },
    )
    .unwrap();
    assert!(terminated);
}

#[test]
fn checkpoint_roundtrips_and_enforces_peer_uid() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vmm.sock");
    serve(&path, move |op, files| {
        assert!(files.is_empty());
        assert_eq!(op, checkpoint_op());
        Ok(PAUSED)
    })
    .unwrap();
    assert_eq!(
        request(&path, checkpoint_op(), TEST_TIMEOUT).unwrap(),
        PAUSED
    );

    // A listener owned by a different uid must refuse VM control.
    let foreign_sock = dir.path().join("foreign.sock");
    let listener = UnixListener::bind(&foreign_sock).unwrap();
    let foreign_owner = owner_uid() + 1;
    std::thread::spawn(move || {
        serve_connections(
            &runtime(),
            listener.incoming().take(1),
            foreign_owner,
            |_, _| panic!("foreign peer must be rejected before handler"),
            std::thread::sleep,
        );
    });
    let err = request(&foreign_sock, checkpoint_op(), TEST_TIMEOUT).unwrap_err();
    assert!(matches!(err, BoxliteError::Engine(msg) if msg.contains("uid")));
}

#[test]
fn exchange_resize_roundtrips_across_platforms() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vmm.sock");
    serve(&path, echo_resize).unwrap();

    let reply = exchange(
        &path,
        ControlOp::ResizeDisk {
            block_id: "container".into(),
            bytes: 8192,
        },
        &[],
        TEST_TIMEOUT,
    )
    .unwrap();
    assert_eq!(reply, Ok(ControlReply::DiskSize(8192)));
}

#[test]
fn same_user_accepts_owner_and_rejects_foreign_uid() {
    let (client, server) = UnixStream::pair().unwrap();
    assert!(transport::same_user(&server, owner_uid()).unwrap());
    assert!(!transport::same_user(&server, owner_uid() + 1).unwrap());
    drop(client);
}

#[test]
fn resize_request_rejects_an_attached_descriptor() {
    let (mut client, server) = UnixStream::pair().unwrap();
    transport::prepare_stream(&client).unwrap();
    let file = tempfile::tempfile().unwrap();
    let request = http_request("POST", RESIZE_PATH, GROW);
    assert_eq!(
        transport::send_with_files(client.as_raw_fd(), &request[..1], &[file.as_raw_fd()]).unwrap(),
        1
    );
    client.write_all(&request[1..]).unwrap();
    client.set_nonblocking(false).unwrap();
    set_response_timeout(&client);
    answer(&runtime(), server, owner_uid(), &mut |_, _| {
        panic!("descriptor must not dispatch")
    })
    .unwrap();
    let reply = read_http(&client);
    assert!(reply.starts_with("HTTP/1.1 400 "), "{reply}");
}

#[test]
fn large_ancillary_write_times_out_when_peer_does_not_read() {
    let (sender, peer) = UnixStream::pair().unwrap();
    transport::prepare_stream(&sender).unwrap();
    let buffer: libc::c_int = 8 * 1024;
    // SAFETY: buffer is a live c_int, and sender owns the socket.
    assert_eq!(
        unsafe {
            libc::setsockopt(
                sender.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                (&buffer as *const libc::c_int).cast(),
                size_of_val(&buffer) as libc::socklen_t,
            )
        },
        0
    );

    let timeout = Duration::from_millis(100);
    let (done, result) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        runtime().block_on(async {
            use tokio::io::AsyncWriteExt;
            let sender = tokio::net::UnixStream::from_std(sender).unwrap();
            let file = tempfile::tempfile().unwrap();
            let (mut sender, _) = transport::AncillaryIo::new(sender, vec![file]);
            let start = std::time::Instant::now();
            let result = tokio::time::timeout(timeout, sender.write_all(&[0; 32 * 1024])).await;
            let _ = done.send((result, start.elapsed()));
        });
    });
    // Bound the test even on a transport that blocks indefinitely in sendmsg.
    let result = result.recv_timeout(Duration::from_secs(1));
    drop(peer);
    let (result, elapsed) = result.expect("sendmsg blocked beyond the frame deadline");
    assert!(
        result.is_err(),
        "the peer has not drained the socket buffer: {result:?}"
    );
    assert!(
        elapsed >= timeout,
        "send timed out before the deadline: {elapsed:?}"
    );
}

#[test]
fn truncated_ancillary_fds_are_rejected_without_out_of_bounds_read() {
    use std::mem::zeroed;
    use std::os::fd::{FromRawFd, RawFd};

    let (client, server) = UnixStream::pair().unwrap();
    let mut pipe_fds = [0 as RawFd; 2];
    // SAFETY: `pipe_fds` is a valid 2-element array for `pipe`.
    assert_eq!(unsafe { libc::pipe(pipe_fds.as_mut_ptr()) }, 0);
    // SAFETY: `pipe` returned fresh owned read/write descriptors.
    let mut pipe_read = unsafe { File::from_raw_fd(pipe_fds[0]) };
    // SAFETY: `pipe` returned fresh owned read/write descriptors.
    let pipe_write = unsafe { File::from_raw_fd(pipe_fds[1]) };
    let fds = [pipe_write.as_raw_fd(); 20];
    let request = http_request("POST", RESIZE_PATH, GROW);

    #[repr(C)]
    struct LargeAncillary {
        alignment: [libc::cmsghdr; 0],
        bytes: [u8; 256],
    }
    let mut control = LargeAncillary {
        alignment: [],
        bytes: [0; 256],
    };
    let mut iov = libc::iovec {
        iov_base: request.as_ptr().cast_mut().cast(),
        iov_len: request.len(),
    };
    // SAFETY: a zeroed msghdr has no optional address pointers.
    let mut msg: libc::msghdr = unsafe { zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.bytes.as_mut_ptr().cast();
    // SAFETY: `control` is 256 bytes and fits 20 RawFds.
    let sent = unsafe {
        msg.msg_controllen = libc::CMSG_SPACE(std::mem::size_of_val(&fds) as _) as _;
        let header = libc::CMSG_FIRSTHDR(&msg);
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(std::mem::size_of_val(&fds) as _) as _;
        let data = libc::CMSG_DATA(header).cast::<RawFd>();
        for (i, fd) in fds.iter().enumerate() {
            std::ptr::write_unaligned(data.add(i), *fd);
        }
        libc::sendmsg(client.as_raw_fd(), &msg, 0)
    };
    assert_eq!(sent as usize, request.len());
    drop(pipe_write);

    // Direct AncillaryIo read must fail with InvalidData without out-of-bounds read or FD leaks.
    runtime().block_on(async {
        use tokio::io::AsyncReadExt;
        transport::prepare_stream(&server).unwrap();
        let server = tokio::net::UnixStream::from_std(server).unwrap();
        let (mut io, received) = transport::AncillaryIo::new(server, Vec::new());
        let mut buf = [0u8; 64];
        let err = io.read(&mut buf).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(received.take().is_empty());
    });
    drop(client);

    assert_pipe_eof_bounded(&mut pipe_read);
}

#[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
mod mounts {
    use super::*;
    use crate::vmm::controller::mount_control::{MountControlClient, MountRequestId, Registry};
    use boxlite_vmm::AggregateFs;
    use std::os::fd::AsRawFd;
    use std::path::PathBuf;
    use std::sync::Arc;

    const TIMEOUT: Duration = Duration::from_secs(5);
    const REQUEST_ID: MountRequestId = [7; 16];

    fn fixture() -> (tempfile::TempDir, Arc<AggregateFs>, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vmm.sock");
        let tag = dir.path().to_str().unwrap().to_owned();
        let fs = Arc::new(AggregateFs::new(vec![]).unwrap());
        boxlite_vmm::insert_aggregate(&tag, fs.clone());
        let mut registry = Registry::default();
        serve(&path, move |op, files| {
            registry
                .request(&tag, op, files.into_iter().next())
                .map_err(|error| ControlError::Mount(error.raw_os_error().unwrap()))
        })
        .unwrap();
        (dir, fs, path)
    }

    fn registration(target: &str, request_id: MountRequestId) -> ControlOp {
        ControlOp::RegisterMount {
            source: "/source".into(),
            target: target.into(),
            read_only: false,
            request_id,
        }
    }

    #[test]
    fn mount_route_rejects_unknown_and_resize_operations() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vmm.sock");
        serve(&path, |_, _| {
            panic!("invalid mount requests must not dispatch")
        })
        .unwrap();
        for body in [
            br#"{"op":"reboot"}"#.as_slice(),
            br#"{"op":"resize_disk","block_id":"vda","bytes":4096}"#.as_slice(),
            br#"{"op":"attach_disk","block_id":"vda","formats":["Raw"]}"#.as_slice(),
        ] {
            let reply = raw_http(&path, "POST", MOUNT_PATH, body);
            assert!(reply.starts_with("HTTP/1.1 400 "), "{reply}");
        }
        // Also send AttachDisk with an attached FD to /v1/mount-control so parse_mount is exercised.
        let file = tempfile::tempfile().unwrap();
        let request = http_request(
            "POST",
            MOUNT_PATH,
            br#"{"op":"attach_disk","block_id":"vda","formats":["Raw"]}"#,
        );
        let mut stream = UnixStream::connect(&path).unwrap();
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        assert_eq!(
            transport::send_with_files(stream.as_raw_fd(), &request[..1], &[file.as_raw_fd()])
                .unwrap(),
            1
        );
        stream.write_all(&request[1..]).unwrap();
        let reply = read_http(&stream);
        assert!(reply.starts_with("HTTP/1.1 400 "), "{reply}");
        assert!(reply.contains("expected a mount operation"), "{reply}");
    }

    #[test]
    fn fragmented_directory_delivery_survives_an_unread_reply() {
        let (dir, _fs, path) = fixture();
        let directory = File::open(dir.path()).unwrap();
        let mut stream = UnixStream::connect(&path).unwrap();
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        let body = serde_json::to_vec(&registration("/data", REQUEST_ID)).unwrap();
        let request = http_request("POST", MOUNT_PATH, &body);
        assert_eq!(
            transport::send_with_files(stream.as_raw_fd(), &request[..1], &[directory.as_raw_fd()])
                .unwrap(),
            1
        );
        stream.write_all(&request[1..]).unwrap();
        stream.read_exact(&mut [0]).unwrap();
        drop(stream);

        let client = MountControlClient::new(path);
        let records = client.list().unwrap();
        let [mount] = records.as_slice() else {
            panic!("expected one recoverable registration, got {records:?}");
        };
        assert_eq!(mount.target, "/data");
        // The reply never arrived: only the request's ID finds the export.
        assert_eq!(
            client.find_registered(REQUEST_ID).unwrap().as_ref(),
            Some(mount)
        );
        assert!(client.find_registered([8; 16]).unwrap().is_none());
        client.remove(&mount.export).unwrap();
        assert!(client.list().unwrap().is_empty());
    }

    #[test]
    fn invalid_descriptors_do_not_publish_a_mount() {
        let (dir, _fs, path) = fixture();
        let directory = File::open(dir.path()).unwrap();
        assert_eq!(
            exchange(&path, registration("/data", REQUEST_ID), &[], TIMEOUT).unwrap(),
            Err(ControlError::Mount(libc::EINVAL))
        );
        assert_eq!(
            exchange(
                &path,
                ControlOp::ListMounts,
                std::slice::from_ref(&directory),
                TIMEOUT
            )
            .unwrap(),
            Err(ControlError::Mount(libc::EINVAL))
        );
        let file = tempfile::tempfile().unwrap();
        assert_eq!(
            exchange(
                &path,
                registration("/data", REQUEST_ID),
                std::slice::from_ref(&file),
                TIMEOUT
            )
            .unwrap(),
            Err(ControlError::Mount(libc::ENOTDIR))
        );
        let dir2 = File::open(dir.path()).unwrap();
        assert_eq!(
            exchange(
                &path,
                registration("/data", REQUEST_ID),
                &[directory.try_clone().unwrap(), dir2],
                TIMEOUT
            )
            .unwrap(),
            Err(ControlError::Mount(libc::EINVAL))
        );
        let body = serde_json::to_vec(&registration("/data", REQUEST_ID)).unwrap();
        let request = http_request("POST", MOUNT_PATH, &body);
        let mut stream = UnixStream::connect(&path).unwrap();
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        // Put the second descriptor on the final byte of the body.
        let last = request.len() - 1;
        let send_descriptor = |stream: &UnixStream, bytes: &[u8]| {
            assert_eq!(
                transport::send_with_files(stream.as_raw_fd(), bytes, &[directory.as_raw_fd()])
                    .unwrap(),
                1
            );
        };
        send_descriptor(&stream, &request[..1]);
        stream.write_all(&request[1..last]).unwrap();
        send_descriptor(&stream, &request[last..]);
        let mut reply = [0; 1];
        match stream.read(&mut reply) {
            Ok(0) => {}
            Err(error) if error.kind() == io::ErrorKind::ConnectionReset => {}
            result => panic!("malformed descriptor exchange stayed open: {result:?}"),
        }
        let client = MountControlClient::new(path);
        assert!(client.list().unwrap().is_empty());
        client
            .register(
                "/source".into(),
                "/data".into(),
                directory,
                false,
                REQUEST_ID,
            )
            .unwrap();
    }

    #[test]
    fn a_trailing_descriptor_does_not_publish_a_mount() {
        let dir = tempfile::tempdir().unwrap();
        let tag = dir.path().to_str().unwrap();
        let filesystem = Arc::new(AggregateFs::new(vec![]).unwrap());
        boxlite_vmm::insert_aggregate(tag, filesystem);
        let directory = File::open(dir.path()).unwrap();
        let body = serde_json::to_vec(&registration("/data", REQUEST_ID)).unwrap();
        let (mut client, stream) = UnixStream::pair().unwrap();

        // Queue the complete HTTP request before the byte carrying the descriptor.
        client
            .write_all(&http_request("POST", MOUNT_PATH, &body))
            .unwrap();
        assert_eq!(
            transport::send_with_files(client.as_raw_fd(), b"x", &[directory.as_raw_fd()]).unwrap(),
            1
        );
        client.shutdown(std::net::Shutdown::Write).unwrap();

        let mut registry = Registry::default();
        let mut dispatches = 0;
        let _ = answer(&runtime(), stream, owner_uid(), &mut |op, files| {
            dispatches += 1;
            registry
                .request(tag, op, files.into_iter().next())
                .map_err(|error| ControlError::Mount(error.raw_os_error().unwrap()))
        });
        assert_eq!(
            registry.request(tag, ControlOp::ListMounts, None).unwrap(),
            ControlReply::Mounts(vec![]),
            "a descriptor beyond the request body must not publish a mount"
        );
        assert_eq!(dispatches, 0);
    }

    #[test]
    fn mount_list_fits_after_registration_reaches_capacity() {
        let (dir, _fs, path) = fixture();
        let client = MountControlClient::new(path);
        let mut admitted = 0;
        loop {
            let result = client.register(
                "\\".repeat(2000),
                format!("/{admitted}{}", "\"".repeat(2000)),
                File::open(dir.path()).unwrap(),
                true,
                (admitted as u128).to_be_bytes(),
            );
            match result {
                Ok(_) => admitted += 1,
                Err(error) => {
                    assert_eq!(error.raw_os_error(), Some(libc::ENOSPC));
                    break;
                }
            }
        }
        let mounts = client.list().unwrap();
        assert!(admitted > 0);
        assert_eq!(mounts.len(), admitted);
        for mount in mounts {
            client.remove(&mount.export).unwrap();
        }
        assert!(client.list().unwrap().is_empty());
    }

    #[test]
    fn client_deadline_includes_a_full_listener_backlog() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vmm.sock");
        let listener = UnixListener::bind(&path).unwrap();
        // SAFETY: the fd belongs to a live Unix listener.
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
        let queued = UnixStream::connect(&path).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            tx.send(exchange(
                &path,
                ControlOp::ListMounts,
                &[],
                Duration::from_millis(100),
            ))
            .unwrap();
        });
        let result = rx.recv_timeout(TIMEOUT);
        drop(queued);
        drop(listener);
        assert_eq!(result.unwrap().unwrap_err().kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn another_uid_is_refused_mount_control() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vmm.sock");
        let tag = dir.path().to_str().unwrap().to_owned();
        let fs = Arc::new(AggregateFs::new(vec![]).unwrap());
        boxlite_vmm::insert_aggregate(&tag, fs.clone());
        let mut registry = Registry::default();
        let listener = UnixListener::bind(&path).unwrap();
        let owner = owner_uid() + 1;
        let handled = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&handled);
        std::thread::spawn(move || {
            serve_connections(
                &runtime(),
                listener.incoming().take(2),
                owner,
                move |op, files| {
                    seen.fetch_add(1, Ordering::SeqCst);
                    registry
                        .request(&tag, op, files.into_iter().next())
                        .map_err(|error| ControlError::Mount(error.raw_os_error().unwrap()))
                },
                std::thread::sleep,
            )
        });
        for (op, files) in [
            (ControlOp::ListMounts, Vec::new()),
            (
                registration("/data", REQUEST_ID),
                vec![File::open(dir.path()).unwrap()],
            ),
        ] {
            assert_eq!(
                exchange(&path, op, &files, TIMEOUT).unwrap(),
                Err(ControlError::Mount(libc::EPERM))
            );
        }
        assert_eq!(
            handled.load(Ordering::SeqCst),
            0,
            "a refused request must not reach the registry"
        );
    }

    #[test]
    fn client_deadline_includes_a_silent_peer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vmm.sock");
        let _silent_peer = UnixListener::bind(&path).unwrap();
        let result = exchange(
            &path,
            ControlOp::ListMounts,
            &[],
            Duration::from_millis(100),
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[tokio::test]
async fn resize_client_validates_replies_and_reports_unsupported_shims() {
    use boxlite_shared::BoxliteError;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vmm.sock");
    assert!(matches!(
        grow_disk(&path, "vda", 4096).await,
        Err(BoxliteError::Unsupported(_))
    ));
    serve(&path, |op, _| match op {
        ControlOp::ResizeDisk {
            block_id,
            bytes: 4096 | 8192,
        } if block_id == "vda" => Ok(ControlReply::DiskSize(4096)),
        _ => Err(ControlError::Unsupported("old engine".into())),
    })
    .unwrap();
    grow_disk(&path, "vda", 4096).await.unwrap();
    assert!(matches!(
        grow_disk(&path, "vda", 8192).await,
        Err(BoxliteError::Engine(_))
    ));
    assert!(matches!(
        grow_disk(&path, "vda", 16384).await,
        Err(BoxliteError::Unsupported(_))
    ));
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[tokio::test]
async fn an_http_client_reports_uncertainty_with_a_framed_shim() {
    use boxlite_shared::BoxliteError;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vmm.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let old_peer = async {
        use tokio::io::AsyncReadExt;
        let (mut stream, _) = listener.accept().await.unwrap();
        let length = stream.read_u32_le().await.unwrap();
        assert_eq!(length, u32::from_le_bytes(*b"POST"));
        assert!(length > 4096);
    };
    let (reply, ()) = timeout(CLIENT_TIMEOUT, async {
        tokio::join!(grow_disk(&path, "vda", 4096), old_peer)
    })
    .await
    .unwrap();
    assert!(matches!(
        reply,
        Err(BoxliteError::Engine(message)) if message.contains("completion is unknown")
            && message.contains("retry the target")
            && message.contains("matching versions")
    ));
}

#[test]
fn ancillary_io_roundtrips_1_and_max_fds() {
    use std::io::Seek;

    for count in [1usize, MAX_ANCILLARY_FDS] {
        let (client, server) = UnixStream::pair().unwrap();
        transport::prepare_stream(&client).unwrap();
        transport::prepare_stream(&server).unwrap();

        let mut outgoing = Vec::with_capacity(count);
        for i in 0..count {
            let mut file = tempfile::tempfile().unwrap();
            write!(file, "layer-{i}").unwrap();
            file.rewind().unwrap();
            outgoing.push(file);
        }

        runtime().block_on(async {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let client = tokio::net::UnixStream::from_std(client).unwrap();
            let server = tokio::net::UnixStream::from_std(server).unwrap();
            let (mut writer, _) = transport::AncillaryIo::new(client, outgoing);
            let (mut reader, received) = transport::AncillaryIo::new(server, Vec::new());

            writer.write_all(b"hello-world").await.unwrap();
            writer.shutdown().await.unwrap();

            let mut buf = Vec::new();
            reader.read_to_end(&mut buf).await.unwrap();
            assert_eq!(buf, b"hello-world");

            let files = received.take();
            assert_eq!(files.len(), count);
            for (i, mut file) in files.into_iter().enumerate() {
                let mut content = String::new();
                file.read_to_string(&mut content).unwrap();
                assert_eq!(content, format!("layer-{i}"));
            }
        });
    }
}

#[test]
fn ancillary_io_rejects_nine_fds_without_leaking() {
    use std::mem::zeroed;
    use std::os::fd::{FromRawFd, RawFd};

    let (client, server) = UnixStream::pair().unwrap();
    let mut pipe_fds = [0 as RawFd; 2];
    // SAFETY: `pipe_fds` is a valid 2-element array for `pipe`.
    assert_eq!(unsafe { libc::pipe(pipe_fds.as_mut_ptr()) }, 0);
    // SAFETY: `pipe` returned fresh owned descriptors.
    let mut pipe_read = unsafe { File::from_raw_fd(pipe_fds[0]) };
    let pipe_write = unsafe { File::from_raw_fd(pipe_fds[1]) };
    let fds = [pipe_write.as_raw_fd(); MAX_ANCILLARY_FDS + 1];
    let payload = b"x";

    #[repr(C)]
    struct ControlBuf {
        alignment: [libc::cmsghdr; 0],
        bytes: [u8; 256],
    }
    let mut control = ControlBuf {
        alignment: [],
        bytes: [0; 256],
    };
    let mut iov = libc::iovec {
        iov_base: payload.as_ptr().cast_mut().cast(),
        iov_len: payload.len(),
    };
    // SAFETY: zeroed msghdr and valid control buffer for 9 RawFds.
    let sent = unsafe {
        let mut msg: libc::msghdr = zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.bytes.as_mut_ptr().cast();
        msg.msg_controllen = libc::CMSG_SPACE(std::mem::size_of_val(&fds) as _) as _;
        let header = libc::CMSG_FIRSTHDR(&msg);
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(std::mem::size_of_val(&fds) as _) as _;
        let data = libc::CMSG_DATA(header).cast::<RawFd>();
        for (i, fd) in fds.iter().enumerate() {
            std::ptr::write_unaligned(data.add(i), *fd);
        }
        libc::sendmsg(client.as_raw_fd(), &msg, 0)
    };
    assert_eq!(sent as usize, payload.len());
    drop(pipe_write);

    runtime().block_on(async {
        use tokio::io::AsyncReadExt;
        transport::prepare_stream(&server).unwrap();
        let server = tokio::net::UnixStream::from_std(server).unwrap();
        let (mut io, received) = transport::AncillaryIo::new(server, Vec::new());
        let mut buf = [0u8; 16];
        let err = io.read(&mut buf).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(received.take().is_empty());
    });
    drop(client);

    assert_pipe_eof_bounded(&mut pipe_read);
}

#[test]
fn ancillary_io_rejects_fd_after_first_byte_without_leaking() {
    use std::os::fd::{FromRawFd, RawFd};

    let (mut client, server) = UnixStream::pair().unwrap();
    let mut pipe_fds = [0 as RawFd; 2];
    // SAFETY: `pipe_fds` is a valid 2-element array for `pipe`.
    assert_eq!(unsafe { libc::pipe(pipe_fds.as_mut_ptr()) }, 0);
    // SAFETY: `pipe` returned fresh owned descriptors.
    let mut pipe_read = unsafe { File::from_raw_fd(pipe_fds[0]) };
    let pipe_write = unsafe { File::from_raw_fd(pipe_fds[1]) };

    client.write_all(b"a").unwrap();
    assert_eq!(
        transport::send_with_files(client.as_raw_fd(), b"b", &[pipe_write.as_raw_fd()]).unwrap(),
        1
    );
    drop(pipe_write);

    runtime().block_on(async {
        use tokio::io::AsyncReadExt;
        transport::prepare_stream(&server).unwrap();
        let server = tokio::net::UnixStream::from_std(server).unwrap();
        let (mut io, received) = transport::AncillaryIo::new(server, Vec::new());
        let mut first = [0u8; 1];
        io.read_exact(&mut first).await.unwrap();
        assert_eq!(&first, b"a");
        let mut second = [0u8; 8];
        let err = io.read(&mut second).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(received.take().is_empty());
    });
    drop(client);

    assert_pipe_eof_bounded(&mut pipe_read);
}

#[test]
fn ancillary_io_rejects_duplicate_scm_rights_cmsgs_without_leaking() {
    use std::mem::zeroed;
    use std::os::fd::{FromRawFd, RawFd};

    let (client, server) = UnixStream::pair().unwrap();
    let mut pipe_fds = [0 as RawFd; 2];
    // SAFETY: `pipe_fds` is a valid 2-element array for `pipe`.
    assert_eq!(unsafe { libc::pipe(pipe_fds.as_mut_ptr()) }, 0);
    // SAFETY: `pipe` returned fresh owned descriptors.
    let mut pipe_read = unsafe { File::from_raw_fd(pipe_fds[0]) };
    let pipe_write = unsafe { File::from_raw_fd(pipe_fds[1]) };
    let payload = b"x";

    #[repr(C)]
    struct ControlBuf {
        alignment: [libc::cmsghdr; 0],
        bytes: [u8; 256],
    }
    let mut control = ControlBuf {
        alignment: [],
        bytes: [0; 256],
    };
    let mut iov = libc::iovec {
        iov_base: payload.as_ptr().cast_mut().cast(),
        iov_len: payload.len(),
    };
    // SAFETY: construct two back-to-back SCM_RIGHTS cmsgs in one sendmsg.
    let sent = unsafe {
        let single_space = libc::CMSG_SPACE(size_of::<RawFd>() as _) as usize;
        let mut msg: libc::msghdr = zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.bytes.as_mut_ptr().cast();
        msg.msg_controllen = (single_space * 2) as _;

        let first = libc::CMSG_FIRSTHDR(&msg);
        (*first).cmsg_level = libc::SOL_SOCKET;
        (*first).cmsg_type = libc::SCM_RIGHTS;
        (*first).cmsg_len = libc::CMSG_LEN(size_of::<RawFd>() as _) as _;
        std::ptr::write_unaligned(
            libc::CMSG_DATA(first).cast::<RawFd>(),
            pipe_write.as_raw_fd(),
        );

        let second = libc::CMSG_NXTHDR(&msg, first);
        assert!(!second.is_null());
        (*second).cmsg_level = libc::SOL_SOCKET;
        (*second).cmsg_type = libc::SCM_RIGHTS;
        (*second).cmsg_len = libc::CMSG_LEN(size_of::<RawFd>() as _) as _;
        std::ptr::write_unaligned(
            libc::CMSG_DATA(second).cast::<RawFd>(),
            pipe_write.as_raw_fd(),
        );

        libc::sendmsg(client.as_raw_fd(), &msg, 0)
    };
    let send_err = (sent < 0).then(io::Error::last_os_error);
    drop(pipe_write);

    // Some kernels reject duplicate SCM_RIGHTS at sendmsg time with EINVAL;
    // Linux merges multiple SCM_RIGHTS cmsgs into one during scm_fp_copy/scm_detach_fds.
    if let Some(err) = send_err {
        assert_eq!(
            err.raw_os_error(),
            Some(libc::EINVAL),
            "unexpected sendmsg error for duplicate SCM_RIGHTS: {err}"
        );
        drop(server);
    } else {
        assert_eq!(
            sent, 1,
            "sendmsg must deliver the 1-byte payload when accepted"
        );
        runtime().block_on(async {
            use tokio::io::AsyncReadExt;
            transport::prepare_stream(&server).unwrap();
            let server = tokio::net::UnixStream::from_std(server).unwrap();
            let (mut io, received) = transport::AncillaryIo::new(server, Vec::new());
            let mut buf = [0u8; 16];
            match io.read(&mut buf).await {
                Err(err) => {
                    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
                    assert!(received.take().is_empty());
                }
                #[cfg(target_os = "linux")]
                Ok(n) => {
                    assert_eq!(n, 1);
                    let files = received.take();
                    assert_eq!(files.len(), 2, "Linux kernel merges duplicate SCM_RIGHTS");
                    drop(files);
                }
                #[cfg(not(target_os = "linux"))]
                Ok(n) => panic!("expected InvalidData for duplicate SCM_RIGHTS, got Ok({n})"),
            }
        });
    }
    drop(client);

    assert_pipe_eof_bounded(&mut pipe_read);
}

#[test]
fn send_with_files_rejects_empty_and_over_limit() {
    let (client, _server) = UnixStream::pair().unwrap();
    let file = tempfile::tempfile().unwrap();
    let err = transport::send_with_files(client.as_raw_fd(), b"x", &[]).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    let too_many = vec![file.as_raw_fd(); MAX_ANCILLARY_FDS + 1];
    let err = transport::send_with_files(client.as_raw_fd(), b"x", &too_many).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
}

#[test]
fn check_request_validates_attach_disk() {
    use crate::vmm::DiskFormat;

    let valid = ControlOp::AttachDisk {
        block_id: "vda".into(),
        formats: vec![DiskFormat::Qcow2, DiskFormat::Raw],
    };
    assert_eq!(check_request(&valid, 2, Ok(true)), Ok(()));
    assert!(matches!(
        check_request(&valid, 2, Ok(false)),
        Err(ControlError::Failed(msg)) if msg.contains("uid")
    ));
    let cred_err = io::Error::from_raw_os_error(libc::EPERM);
    assert!(matches!(
        check_request(&valid, 2, Err(&cred_err)),
        Err(ControlError::Failed(msg)) if msg.contains("credentials")
    ));

    let empty_id = ControlOp::AttachDisk {
        block_id: String::new(),
        formats: vec![DiskFormat::Raw],
    };
    assert!(matches!(
        check_request(&empty_id, 1, Ok(true)),
        Err(ControlError::InvalidInput(_))
    ));
    assert!(matches!(
        check_request(&valid, 0, Ok(true)),
        Err(ControlError::InvalidInput(_))
    ));
    assert!(matches!(
        check_request(&valid, 1, Ok(true)),
        Err(ControlError::InvalidInput(_))
    ));
    let empty_formats = ControlOp::AttachDisk {
        block_id: "vda".into(),
        formats: Vec::new(),
    };
    assert!(matches!(
        check_request(&empty_formats, 0, Ok(true)),
        Err(ControlError::InvalidInput(_))
    ));
    let max_formats = ControlOp::AttachDisk {
        block_id: "vda".into(),
        formats: vec![DiskFormat::Raw; MAX_ANCILLARY_FDS],
    };
    assert_eq!(
        check_request(&max_formats, MAX_ANCILLARY_FDS, Ok(true)),
        Ok(())
    );
    let nine_formats = ControlOp::AttachDisk {
        block_id: "vda".into(),
        formats: vec![DiskFormat::Raw; MAX_ANCILLARY_FDS + 1],
    };
    assert!(matches!(
        check_request(&nine_formats, MAX_ANCILLARY_FDS + 1, Ok(true)),
        Err(ControlError::InvalidInput(_))
    ));
}

#[test]
fn attach_disk_roundtrips_and_maps_already_bound_to_409_and_already_exists() {
    use crate::vmm::DiskFormat;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vmm.sock");
    let bound = std::sync::atomic::AtomicBool::new(false);
    serve(&path, move |op, files| match op {
        ControlOp::AttachDisk { block_id, formats } => {
            assert_eq!(block_id, "vda");
            assert_eq!(formats, vec![DiskFormat::Qcow2, DiskFormat::Raw]);
            assert_eq!(files.len(), 2);
            if bound.swap(true, std::sync::atomic::Ordering::SeqCst) {
                Err(ControlError::AlreadyBound(
                    "disk vda is already bound".into(),
                ))
            } else {
                Ok(ControlReply::DiskSize(64 * 1024 * 1024))
            }
        }
        _ => panic!("expected AttachDisk"),
    })
    .unwrap();

    let f1 = tempfile::tempfile().unwrap();
    let f2 = tempfile::tempfile().unwrap();
    let op = ControlOp::AttachDisk {
        block_id: "vda".into(),
        formats: vec![DiskFormat::Qcow2, DiskFormat::Raw],
    };
    let first = exchange(&path, op.clone(), &[f1, f2], TEST_TIMEOUT).unwrap();
    assert_eq!(first, Ok(ControlReply::DiskSize(64 * 1024 * 1024)));

    let f3 = tempfile::tempfile().unwrap();
    let f4 = tempfile::tempfile().unwrap();
    let second = exchange(&path, op, &[f3, f4], TEST_TIMEOUT).unwrap();
    assert_eq!(
        second,
        Err(ControlError::AlreadyBound(
            "disk vda is already bound".into()
        ))
    );
    assert_eq!(reply_status(&second), StatusCode::CONFLICT);

    // Verify `request()` maps AlreadyBound to BoxliteError::AlreadyExists.
    let err_path = dir.path().join("already_bound.sock");
    serve(&err_path, |_, _| {
        Err(ControlError::AlreadyBound("already attached".into()))
    })
    .unwrap();
    let err = request(
        &err_path,
        ControlOp::ResizeDisk {
            block_id: "vda".into(),
            bytes: 4096,
        },
        TEST_TIMEOUT,
    )
    .unwrap_err();
    assert!(matches!(err, BoxliteError::AlreadyExists(msg) if msg == "already attached"));
}
