use cp_contracts::dispatch::{RunnerRequest, RunnerResponse};
use cp_rpc::{
    Config, DispatchClient, Server,
    tls::{self, MutualTls},
};
use rcgen::{BasicConstraints, Certificate, CertificateParams, IsCa, KeyPair};
use std::{
    fs, io,
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime},
};
use time::OffsetDateTime;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};

const API: &str = "api.ultra.internal";
const RUNNER: &str = "r.runner.ultra.internal";
const LOCAL: SocketAddr = SocketAddr::V4(std::net::SocketAddrV4::new(
    std::net::Ipv4Addr::LOCALHOST,
    0,
));

struct Authority(Certificate, KeyPair);
impl Authority {
    fn new() -> Self {
        let mut ca = CertificateParams::default();
        ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let key = KeyPair::generate().unwrap();
        Self(ca.self_signed(&key).unwrap(), key)
    }

    fn files(&self, names: &[&str], start: i64, end: i64) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let mut leaf =
            CertificateParams::new(names.iter().map(|s| s.to_string()).collect::<Vec<_>>())
                .unwrap();
        let now = OffsetDateTime::now_utc();
        leaf.not_before = now + time::Duration::seconds(start);
        leaf.not_after = now + time::Duration::seconds(end);
        let key = KeyPair::generate().unwrap();
        let cert = leaf.signed_by(&key, &self.0, &self.1).unwrap();
        for stem in ["tls", "rpc"] {
            fs::write(d.path().join(format!("{stem}.crt")), cert.pem()).unwrap();
            fs::write(d.path().join(format!("{stem}.key")), key.serialize_pem()).unwrap();
        }
        fs::write(d.path().join("rpc-ca.crt"), self.0.pem()).unwrap();
        d
    }

    fn issue(&self, name: &str, seconds: i64) -> MutualTls {
        MutualTls::load(self.files(&[name], -60, seconds).path(), name).unwrap()
    }
}

#[test]
fn reject_ambiguous_names_invalid_dates_and_wrong_keys_before_listening() {
    let ca = Authority::new();
    for dir in [
        ca.files(&[API, RUNNER], -60, 60),
        ca.files(&["*.ultra.internal"], -60, 60),
        ca.files(&[RUNNER], -60, 60),
        ca.files(&[API], -60, -1),
        ca.files(&[API], 15, 60),
    ] {
        assert!(MutualTls::load(dir.path(), API).is_err());
        assert!(tls::https(dir.path(), API).is_err());
    }
    let good = ca.files(&[API], -60, 60);
    assert!(tls::https(good.path(), API).is_ok());
    let other = ca.files(&[API], -60, 60);
    for file in ["rpc.key", "tls.key"] {
        fs::copy(other.path().join(file), good.path().join(file)).unwrap();
    }
    assert!(MutualTls::load(good.path(), API).is_err());
    assert!(tls::https(good.path(), API).is_err());
}

async fn listen(
    addr: SocketAddr,
    tls: MutualTls,
    sessions: Arc<AtomicUsize>,
    calls: Arc<AtomicUsize>,
) -> Server {
    let cfg = Config {
        timeout: Duration::from_secs(1),
        ..Config::default()
    };
    Server::dispatch_on(addr, cfg, Some(tls), move |peer| {
        if peer != Some(API) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        sessions.fetch_add(1, Ordering::Relaxed);
        let calls = calls.clone();
        Ok(move |_: RunnerRequest| {
            calls.fetch_add(1, Ordering::Relaxed);
            async { Ok(RunnerResponse::default()) }
        })
    })
    .await
    .unwrap()
}

fn client(addr: SocketAddr, tls: MutualTls, target: &str) -> DispatchClient<RunnerRequest> {
    DispatchClient::authenticated(addr, Config::default(), tls, target.into()).unwrap()
}

#[tokio::test]
async fn exec_reuses_one_authenticated_connection_and_discards_interrupted_frames() -> io::Result<()>
{
    use cp_contracts::dispatch::{
        Command, CommandOutput, ExecRequest, ExecResponse, runner_request, runner_response,
    };
    use tokio::time::Instant;
    let ca = Authority::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let sessions = Arc::new(AtomicUsize::new(0));
    let opened = sessions.clone();
    let cfg = Config {
        frame_bytes: 1024,
        ..Default::default()
    };
    let server = Server::dispatch_on(
        LOCAL,
        cfg.clone(),
        Some(ca.issue(RUNNER, 60)),
        move |peer| {
            if peer != Some(API) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            opened.fetch_add(1, Ordering::SeqCst);
            let seen = seen.clone();
            Ok(move |request: RunnerRequest| {
                seen.fetch_add(1, Ordering::SeqCst);
                async move {
                    let Some(runner_request::Msg::Exec(r)) = request.msg else {
                        return Ok(RunnerResponse::default());
                    };
                    if r.request_id == "blocked" {
                        std::future::pending::<()>().await;
                    }
                    let size = r.command.unwrap().max_output_bytes as usize;
                    let reply = ExecResponse {
                        request_id: r.request_id,
                        output: Some(CommandOutput {
                            stdout: "o".repeat(size),
                            stderr: "e".repeat(size),
                            ..Default::default()
                        }),
                        ..Default::default()
                    };
                    Ok(RunnerResponse {
                        msg: Some(runner_response::Msg::Exec(Box::new(reply))),
                    })
                }
            })
        },
    )
    .await?;
    let connect = |peer| {
        DispatchClient::<RunnerRequest>::authenticated(
            server.addr(),
            cfg.clone(),
            ca.issue(peer, 60),
            RUNNER.into(),
        )
    };
    let client = connect(API)?;
    let request = |id: &str, size| ExecRequest {
        request_id: id.into(),
        command: Some(Command {
            max_output_bytes: size,
            ..Default::default()
        }),
        ..Default::default()
    };
    let by = || Instant::now() + Duration::from_secs(8);
    let mut link = client.connect_exec().await?;
    for size in [10 << 20, 1024] {
        let response = link.execute(request("ok", size), by(), by()).await?;
        let output = response.output.unwrap();
        assert_eq!(output.stdout.len(), size as usize);
        assert_eq!(output.stderr.len(), size as usize);
        assert!(link.valid());
    }
    assert_eq!(sessions.load(Ordering::SeqCst), 1);
    // A separate control call must complete while the exec handler is blocked.
    let blocked = timeout(
        Duration::from_millis(500),
        link.execute(request("blocked", 1024), by(), by()),
    );
    let (interrupted, control) = tokio::join!(blocked, client.call(RunnerRequest::default()));
    control?;
    assert!(interrupted.is_err());
    assert!(!link.valid());
    assert!(
        link.execute(request("late", 1024), by(), by())
            .await
            .is_err()
    );
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    let mut fresh = client.connect_exec().await?;
    assert!(
        fresh
            .execute(request(&"x".repeat(2048), 1024), by(), by())
            .await
            .is_err()
    );
    let mut expired = client.connect_exec().await?;
    assert!(
        expired
            .execute(request("expired", 1024), Instant::now(), by())
            .await
            .is_err()
    );
    if let Ok(mut invalid) = connect("api.other.internal")?.connect_exec().await {
        assert!(
            invalid
                .execute(request("denied", 1024), by(), by())
                .await
                .is_err()
        );
    }
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    server.shutdown().await
}

#[tokio::test]
async fn attach_takes_over_a_reused_exec_socket_and_releases_the_exec_slot() -> io::Result<()> {
    use cp_contracts::dispatch::{
        ExecRequest, ExecResponse, ExecStage, SessionAction, SessionRequest, runner_request,
        runner_response,
    };
    use tokio::time::Instant;
    let ca = Authority::new();
    let cfg = Config {
        connections: 2,
        ..Default::default()
    };
    let sockets = Arc::new(AtomicUsize::new(0));
    let accepted = sockets.clone();
    let server = Server::dispatch_upgradable(
        LOCAL,
        cfg.clone(),
        Some(ca.issue(RUNNER, 60)),
        move |peer| {
            assert_eq!(peer, Some(API));
            accepted.fetch_add(1, Ordering::SeqCst);
            Ok(|request: RunnerRequest| async move {
                let Some(runner_request::Msg::Exec(r)) = request.msg else {
                    unreachable!()
                };
                let mut reply = ExecResponse::default();
                let mut upgrade: Option<cp_rpc::Upgrade> = None;
                if r.session.is_some() {
                    reply.stage = ExecStage::Attached as i32;
                    upgrade = Some(Box::new(|mut io| {
                        Box::pin(async move {
                            io.write_all(b"first").await.unwrap();
                            let mut input = [0; 3];
                            io.read_exact(&mut input).await.unwrap();
                            io.write_all(&input).await.unwrap();
                        })
                    }));
                }
                Ok((
                    RunnerResponse {
                        msg: Some(runner_response::Msg::Exec(Box::new(reply))),
                    },
                    upgrade,
                ))
            })
        },
    )
    .await?;
    let client = DispatchClient::<RunnerRequest>::authenticated(
        server.addr(),
        cfg,
        ca.issue(API, 60),
        RUNNER.into(),
    )?;
    let by = Instant::now() + Duration::from_secs(5);
    let mut link = client.connect_exec().await?;
    link.execute(ExecRequest::default(), by, by).await?;
    let request = ExecRequest {
        session: Some(SessionRequest {
            execution_id: String::new(),
            action: Some(SessionAction::Attach(true)),
        }),
        ..Default::default()
    };
    assert_eq!(
        link.execute(request, by, by).await?.stage(),
        ExecStage::Attached
    );
    assert!(!link.valid());
    assert_eq!(sockets.load(Ordering::SeqCst), 1);
    let (mut client_io, proxy) = tokio::io::duplex(32);
    let relay = tokio::spawn(link.relay(proxy));
    tokio::time::timeout_at(by, async {
        let mut first = [0; 5];
        client_io.read_exact(&mut first).await?;
        assert_eq!(&first, b"first");
        client
            .connect_exec()
            .await?
            .execute(ExecRequest::default(), by, by)
            .await?;
        client_io.write_all(b"abc").await?;
        let mut echo = [0; 3];
        client_io.read_exact(&mut echo).await?;
        assert_eq!(&echo, b"abc");
        // The client is still open when the Runner hangs up.
        relay.await?;
        assert_eq!(client_io.read(&mut echo).await?, 0);
        Ok::<_, io::Error>(())
    })
    .await??;
    server.shutdown().await
}

#[tokio::test]
async fn stalled_exec_writes_expire_in_both_directions() -> io::Result<()> {
    use cp_contracts::dispatch::{
        Command, CommandOutput, Dispatch, ExecRequest, ExecResponse, runner_request,
        runner_response,
    };
    use tokio::time::Instant;
    let request = |max_output_bytes| ExecRequest {
        command: Some(Command {
            max_output_bytes,
            ..Default::default()
        }),
        ..Default::default()
    };
    let cfg = Config {
        connections: 2,
        ..Default::default()
    };
    // A large in-flight frame makes the write wait on the peer's receive window.
    let sink = tokio::net::TcpSocket::new_v4()?;
    sink.set_recv_buffer_size(8192)?;
    sink.bind(LOCAL)?;
    let sink = sink.listen(1)?;
    let client = DispatchClient::<RunnerRequest>::new(sink.local_addr()?, cfg.clone())?;
    let mut link = client.connect_exec().await?;
    let (mut peer, _) = sink.accept().await?;
    let mut large = request(1024);
    large.request_id = "x".repeat(6 << 20);
    let by = Instant::now() + Duration::from_millis(500);
    let result = link.execute(large, by, by + Duration::from_secs(5)).await;
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
    assert!(!link.valid());
    drop(link);
    let mut partial = Vec::new();
    timeout(Duration::from_secs(3), peer.read_to_end(&mut partial)).await??;
    assert!(!partial.is_empty() && partial.len() < 6 << 20);

    // One execution slot is available. A stalled response must release it
    // even when the caller keeps the first socket open.
    let server = Server::dispatch(LOCAL, cfg.clone(), || {
        |r: RunnerRequest| async move {
            let Some(runner_request::Msg::Exec(r)) = r.msg else {
                return Ok(RunnerResponse::default());
            };
            let size = r.command.unwrap().max_output_bytes as usize;
            let reply = ExecResponse {
                output: Some(CommandOutput {
                    stdout: "o".repeat(size),
                    stderr: "e".repeat(size),
                    ..Default::default()
                }),
                ..Default::default()
            };
            Ok(RunnerResponse {
                msg: Some(runner_response::Msg::Exec(Box::new(reply))),
            })
        }
    })
    .await?;
    let socket = tokio::net::TcpSocket::new_v4()?;
    socket.set_recv_buffer_size(8192)?;
    let mut stalled = socket.connect(server.addr()).await?;
    let mut context = tarpc::context::current();
    context.deadline = std::time::Instant::now() + Duration::from_secs(1);
    let frame = RunnerRequest::encode(tarpc::ClientMessage::Request(tarpc::Request {
        context,
        id: 1,
        message: RunnerRequest {
            msg: Some(runner_request::Msg::Exec(Box::new(request(10 << 20)))),
        },
    }))?;
    stalled.write_u32(frame.len() as u32).await?;
    stalled.write_all(&frame).await?;
    let length = timeout(Duration::from_secs(2), stalled.read_u32()).await??;
    assert!(length >= 20 << 20);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let fresh = DispatchClient::<RunnerRequest>::new(server.addr(), cfg)?;
    let mut link = fresh.connect_exec().await?;
    let by = Instant::now() + Duration::from_secs(2);
    let out = link.execute(request(1024), by, by).await?.output.unwrap();
    assert_eq!(out.stdout.len(), 1024);
    partial.clear();
    timeout(Duration::from_secs(3), stalled.read_to_end(&mut partial)).await??;
    assert!(partial.len() < length as usize);
    server.shutdown().await
}

#[tokio::test]
async fn only_the_expected_peer_can_dispatch_and_reuse_or_reconnect() {
    let ca = Authority::new();
    let sessions = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(AtomicUsize::new(0));
    let server = listen(LOCAL, ca.issue(RUNNER, 60), sessions.clone(), calls.clone()).await;
    let addr = server.addr();
    let api = ca.issue(API, 60);
    for transport in [
        client(addr, ca.issue(RUNNER, 60), RUNNER),
        client(addr, ca.issue("api.other.internal", 60), RUNNER),
        client(addr, Authority::new().issue(API, 60), RUNNER),
        client(addr, api.clone(), "other.runner.ultra.internal"),
        DispatchClient::new(addr, Config::default()).unwrap(),
    ] {
        assert!(transport.call(RunnerRequest::default()).await.is_err());
    }
    // A TLS client that trusts the server but has no certificate must also fail.
    let mut roots = tokio_rustls::rustls::RootCertStore::empty();
    roots.add(ca.0.der().clone()).unwrap();
    let config = tokio_rustls::rustls::ClientConfig::builder_with_provider(Arc::new(
        tokio_rustls::rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    if let Ok(mut stream) = tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(
            RUNNER.try_into().unwrap(),
            TcpStream::connect(addr).await.unwrap(),
        )
        .await
    {
        assert!(
            timeout(Duration::from_secs(2), stream.read_u8())
                .await
                .unwrap()
                .is_err()
        );
    }
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    assert_eq!(sessions.load(Ordering::Relaxed), 0);
    let mut stalled = TcpStream::connect(addr).await.unwrap();
    stalled.write_all(&[22]).await.unwrap();
    // Close the first channel while keeping the same port reserved for
    // reconnects. Only forward encrypted bytes, never terminate TLS here.
    let relay = TcpListener::bind(LOCAL).await.unwrap();
    let c = client(relay.local_addr().unwrap(), api, RUNNER);
    let (cut, dropped) = tokio::sync::oneshot::channel();
    let (closed, eof) = tokio::sync::oneshot::channel();
    let forwarding = tokio::spawn(async move {
        let forward = || async {
            let (mut source, _) = relay.accept().await.unwrap();
            let mut target = TcpStream::connect(addr).await.unwrap();
            let _ = tokio::io::copy_bidirectional(&mut source, &mut target).await;
        };
        tokio::select! {
            _ = dropped => {},
            _ = forward() => panic!("unexpected disconnect"),
        }
        closed.send(()).unwrap();
        forward().await;
    });
    for _ in 0..4 {
        c.call(Default::default()).await.unwrap();
    }
    assert_eq!(sessions.load(Ordering::Relaxed), 1);
    assert!(
        timeout(Duration::from_secs(2), stalled.read_u8())
            .await
            .unwrap()
            .is_err()
    );
    cut.send(()).unwrap();
    eof.await.unwrap();
    // A call racing the EOF can fail. The next call makes a new connection.
    if c.call(Default::default()).await.is_err() {
        c.call(Default::default()).await.unwrap();
    }
    assert_eq!(sessions.load(Ordering::Relaxed), 2);
    assert_eq!(calls.load(Ordering::Relaxed), 5);
    server.shutdown().await.unwrap();
    drop(c);
    forwarding.await.unwrap();
}

#[tokio::test]
async fn a_live_session_ends_at_the_earlier_of_client_and_server_expiry() {
    let ca = Authority::new();
    let check = |server_seconds, client_seconds| {
        let server_tls = ca.issue(RUNNER, server_seconds);
        let client_tls = ca.issue(API, client_seconds);
        async move {
            let calls = Arc::new(AtomicUsize::new(0));
            let end = client_tls.expires_at().min(server_tls.expires_at());
            let s = listen(LOCAL, server_tls, Arc::default(), calls.clone()).await;
            let c = client(s.addr(), client_tls, RUNNER);
            c.call(Default::default()).await.unwrap();
            tokio::time::sleep(
                end.duration_since(SystemTime::now()).unwrap() + Duration::from_millis(60),
            )
            .await;
            for _ in 0..2 {
                assert!(c.call(Default::default()).await.is_err());
            }
            assert_eq!(calls.load(Ordering::Relaxed), 1);
            s.shutdown().await.unwrap();
        }
    };
    tokio::join!(check(3, 60), check(60, 3));
}
