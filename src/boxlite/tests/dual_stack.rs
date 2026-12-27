//! Opt-in test against listeners owned by this process on the Runner host.
#![cfg(all(feature = "native", feature = "rest"))]

use boxlite::{
    BoxCommand, BoxOptions, BoxStatus, BoxliteOptions, BoxliteRestOptions, BoxliteRuntime,
    CheckpointState, LiteBox, OutboundNetworkConfig, RootfsSpec,
};
use boxlite_test_utils::home::PerTestBoxHome;
use futures::FutureExt;
use std::{
    env,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    panic::{AssertUnwindSafe, resume_unwind},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, UdpSocket},
    time::timeout,
};

const PROBE: &str = r#"
import socket, sys
address, port, protocol, expected, marker = sys.argv[1:]
family = socket.AF_INET6 if ':' in address else socket.AF_INET
kind = socket.SOCK_DGRAM if protocol == 'udp' else socket.SOCK_STREAM
with socket.socket(family, kind) as s:
    s.settimeout(2)
    try:
        s.connect((address, int(port)))
        s.sendall(marker.encode())
        reply = s.recv(64)
    except (TimeoutError, ConnectionError):
        reply = b''
    assert (reply == marker.encode()) == (expected == 'true'), (address, port, protocol, reply)
"#;

struct Peer {
    tcp: TcpListener,
    udp: UdpSocket,
    port: u16,
}

impl Peer {
    async fn bind(ip: IpAddr) -> Self {
        let tcp = TcpListener::bind((ip, 0)).await.unwrap();
        let port = tcp.local_addr().unwrap().port();
        let udp = UdpSocket::bind((ip, port)).await.unwrap();
        Self { tcp, udp, port }
    }

    async fn probe(&self, bx: &LiteBox, ip: IpAddr, protocol: &str, allowed: bool) {
        let marker = uuid::Uuid::new_v4().simple().to_string();
        let guest = async {
            let command = BoxCommand::new("python3").args(vec![
                "-c".to_owned(),
                PROBE.to_owned(),
                ip.to_string(),
                self.port.to_string(),
                protocol.to_owned(),
                allowed.to_string(),
                marker.clone(),
            ]);
            let result = bx.exec(command).await.unwrap().wait().await.unwrap();
            assert_eq!(
                result.exit_code, 0,
                "{protocol} {ip}:{} allowed={allowed}",
                self.port
            );
        };
        let receive = async {
            let mut bytes = [0; 32];
            let source = if protocol == "udp" {
                let (len, addr) = self.udp.recv_from(&mut bytes).await.unwrap();
                assert_eq!(len, bytes.len());
                self.udp.send_to(&bytes, addr).await.unwrap();
                addr
            } else {
                let (mut stream, addr) = self.tcp.accept().await.unwrap();
                stream.read_exact(&mut bytes).await.unwrap();
                stream.write_all(&bytes).await.unwrap();
                addr
            };
            assert_eq!(source.is_ipv4(), ip.to_canonical().is_ipv4());
            assert_eq!(bytes.as_slice(), marker.as_bytes());
            eprintln!("{protocol} {ip}:{} received from {source}", self.port);
        };
        if allowed {
            tokio::join!(guest, receive);
        } else {
            // Cover the entire guest operation and a late delivery after its exit.
            tokio::select! {
                biased;
                _ = receive => panic!("denied {protocol} delivered to {ip}:{}", self.port),
                _ = async { guest.await; tokio::time::sleep(Duration::from_millis(150)).await; } => {}
            }
        }
    }
}

async fn check(
    bx: &LiteBox,
    policy: &OutboundNetworkConfig,
    peers: &[(IpAddr, [Peer; 2])],
    denied: Option<usize>,
) {
    let actual = bx.info().await.unwrap().network.unwrap().outbound;
    assert_eq!(actual.mode, policy.mode);
    assert_eq!(actual.allow_net, policy.allow_net);
    assert_eq!(actual.deny_net, policy.deny_net);
    for (ip, pair) in peers {
        for (index, peer) in pair.iter().enumerate() {
            for protocol in ["tcp", "udp"] {
                let allowed = Some(index) != denied;
                peer.probe(bx, *ip, protocol, allowed).await;
                if let IpAddr::V4(v4) = ip {
                    peer.probe(bx, IpAddr::V6(v4.to_ipv6_mapped()), protocol, allowed)
                        .await;
                }
            }
        }
    }
}

async fn stop(rt: &BoxliteRuntime, bx: &LiteBox) {
    bx.stop().await.unwrap();
    while rt.get_info(bx.id().as_str()).await.unwrap().unwrap().status != BoxStatus::Stopped {
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

enum Resource {
    Box(String),
    Checkpoint(String),
}

async fn remove_checkpoint(rt: &BoxliteRuntime, id: &str) -> boxlite::BoxliteResult<()> {
    // Cloud can still be finishing the checkpoint or destroying its restore
    // target. All attempts share the per-resource cleanup deadline.
    loop {
        match rt.checkpoints().remove(id, false).await {
            Err(boxlite::BoxliteError::InvalidState(message))
                if matches!(
                    message.as_str(),
                    "Checkpoint is being created or used by a Box operation"
                        | "Checkpoint target destruction is still pending; retry deletion"
                ) =>
            {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            result => return result,
        }
    }
}

#[tokio::test]
async fn checkpoint_cleanup_retries_busy_deletes() {
    use tokio::io::{AsyncBufReadExt, BufReader};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let rt = BoxliteRuntime::rest(BoxliteRestOptions::new(url)).unwrap();
    let server = tokio::spawn(async move {
        for (status, message) in [
            (
                "409 Conflict",
                "Checkpoint is being created or used by a Box operation",
            ),
            (
                "409 Conflict",
                "Checkpoint target destruction is still pending; retry deletion",
            ),
            ("204 No Content", ""),
            ("409 Conflict", "Checkpoint deletion ownership changed"),
        ] {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = BufReader::new(&mut stream).lines();
            assert_eq!(
                request.next_line().await.unwrap().unwrap(),
                "DELETE /v1/checkpoints/dual-test HTTP/1.1"
            );
            while request
                .next_line()
                .await
                .unwrap()
                .is_some_and(|s| !s.is_empty())
            {}
            let body = if message.is_empty() {
                String::new()
            } else {
                serde_json::json!({"message": message}).to_string()
            };
            let response = format!(
                "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        }
    });
    timeout(Duration::from_secs(10), remove_checkpoint(&rt, "dual-test"))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        remove_checkpoint(&rt, "dual-test").await,
        Err(boxlite::BoxliteError::InvalidState(msg)) if msg == "Checkpoint deletion ownership changed"
    ));
    server.await.unwrap();
}

async fn exercise(mode: &str, connect: impl Fn() -> BoxliteRuntime, created: &mut Vec<Resource>) {
    let rt = connect();
    let v4: Ipv4Addr = env::var("BOXLITE_TEST_PEER4").unwrap().parse().unwrap();
    let v6: Ipv6Addr = env::var("BOXLITE_TEST_PEER6").unwrap().parse().unwrap();
    let mut peers = vec![];
    for ip in [IpAddr::V4(v4), IpAddr::V6(v6)] {
        peers.push((ip, [Peer::bind(ip).await, Peer::bind(ip).await]));
    }
    let policy = |denied: Option<usize>| OutboundNetworkConfig {
        allow_net: vec![v4.to_string(), v6.to_string()],
        deny_net: Some(match denied {
            None => vec![],
            Some(index) => vec![
                format!("{v4}:{}", peers[0].1[index].port),
                format!("[{v6}]:{}", peers[1].1[index].port),
            ],
        }),
        ..Default::default()
    };
    let bx = rt
        .create(
            BoxOptions {
                rootfs: RootfsSpec::Image(env::var("BOXLITE_E2E_IMAGE").unwrap()),
                auto_delete: Some(0),
                detach: mode == "embedded",
                deny_net: policy(None).deny_net,
                network: boxlite::NetworkSpec::Enabled {
                    allow_net: policy(None).allow_net,
                },
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    let id = bx.id().to_string();
    created.push(Resource::Box(id.clone()));
    bx.start().await.unwrap();
    let pid = bx.info().await.unwrap().pid;
    check(&bx, &policy(None), &peers, None).await;
    for denied in [Some(0), Some(1)] {
        bx.network().update_outbound(policy(denied)).await.unwrap();
        check(&bx, &policy(denied), &peers, denied).await;
    }
    drop(bx);
    drop(rt);
    // Reconnect while the VM is live. REST reconnects the client, whereas
    // embedded mode also drops the local Runtime and adopts the detached VM.
    let rt = connect();
    let adopted = rt.get(&id).await.unwrap().unwrap();
    let info = adopted.info().await.unwrap();
    assert_eq!(info.status, BoxStatus::Running);
    if mode == "embedded" {
        assert!(pid.is_some());
        assert_eq!(pid, info.pid);
    }
    check(&adopted, &policy(Some(1)), &peers, Some(1)).await;
    stop(&rt, &adopted).await;
    drop(adopted);
    let restarted = rt.get(&id).await.unwrap().unwrap();
    restarted.start().await.unwrap();
    check(&restarted, &policy(Some(1)), &peers, Some(1)).await;
    restarted
        .network()
        .update_outbound(policy(None))
        .await
        .unwrap();
    check(&restarted, &policy(None), &peers, None).await;
    if mode == "cloud" {
        restarted
            .network()
            .update_outbound(policy(Some(1)))
            .await
            .unwrap();
    }
    stop(&rt, &restarted).await;
    if mode == "cloud" {
        let archives = rt.checkpoints();
        let checkpoint = archives
            .create(&id, Some(format!("dual-{id}")))
            .await
            .unwrap();
        created.push(Resource::Checkpoint(checkpoint.id.clone()));
        loop {
            let state = archives.get(&checkpoint.id).await.unwrap();
            match state.state {
                CheckpointState::Creating => tokio::time::sleep(Duration::from_secs(1)).await,
                CheckpointState::Ready => break,
                _ => panic!("checkpoint failed: {:?}", state.error_reason),
            }
        }
        let copy = rt
            .create(
                BoxOptions {
                    rootfs: RootfsSpec::Checkpoint(checkpoint.id.clone()),
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();
        created.push(Resource::Box(copy.id().to_string()));
        assert_ne!(copy.id(), restarted.id());
        copy.start().await.unwrap();
        check(&copy, &policy(Some(1)), &peers, Some(1)).await;
    }
}

#[tokio::test]
#[ignore = "requires dual-stack host and controlled peers"]
async fn dual_stack_local_peers() {
    let mode = env::var("BOXLITE_TEST_PATH").unwrap();
    let home = (mode == "embedded").then(PerTestBoxHome::new);
    let connect = || {
        match mode.as_str() {
            "embedded" => BoxliteRuntime::new(BoxliteOptions {
                home_dir: home.as_ref().unwrap().path.clone(),
                ..Default::default()
            }),
            "serve" | "cloud" => BoxliteRuntime::rest(
                BoxliteRestOptions::new(env::var("BOXLITE_E2E_URL").unwrap())
                    .with_api_key(env::var("BOXLITE_E2E_API_KEY").unwrap()),
            ),
            _ => panic!("choose embedded, serve or cloud"),
        }
        .unwrap()
    };
    let mut created = Vec::new();
    let run = timeout(
        Duration::from_secs(300),
        exercise(&mode, connect, &mut created),
    );
    let outcome = AssertUnwindSafe(run).catch_unwind().await;
    // A detached Guest outlives a cancelled test. Release dependants first,
    // outside the exercise deadline, even when an earlier removal fails.
    let mut failed = false;
    if !created.is_empty() {
        let rt = connect();
        for resource in created.into_iter().rev() {
            let remove = async {
                match resource {
                    Resource::Box(id) => rt.remove(&id, true).await,
                    Resource::Checkpoint(id) => remove_checkpoint(&rt, &id).await,
                }
            };
            match timeout(Duration::from_secs(30), remove).await {
                Ok(Ok(())) => continue,
                Ok(Err(err)) => eprintln!("dual-stack cleanup failed: {err}"),
                Err(_) => eprintln!("dual-stack cleanup timed out"),
            }
            failed = true;
        }
    }
    match outcome {
        Err(panic) => resume_unwind(panic),
        Ok(result) => result.expect("dual-stack exercise timed out"),
    }
    assert!(!failed, "dual-stack resources remain");
}
