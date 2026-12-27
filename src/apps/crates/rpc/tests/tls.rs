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
