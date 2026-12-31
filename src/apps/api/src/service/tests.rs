use super::*;
use cp_rpc::tls::MutualTls;
use rcgen::{BasicConstraints, Certificate, CertificateParams, IsCa, KeyPair};
use std::{collections::BTreeMap, env, fs, net::SocketAddr};
use tempfile::TempDir;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

pub(crate) mod accounts;

pub(super) type Test<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
pub(super) const API: &str = "api.ultra.internal";

pub(super) struct CloudProbe {
    pub port: u16,
    pub created: tokio::sync::mpsc::UnboundedSender<std::sync::Weak<gce::Cloud>>,
    pub inspected: tokio::sync::mpsc::UnboundedSender<std::sync::Weak<gce::Cloud>>,
}

pub(super) struct Issuer(Certificate, KeyPair);

impl Issuer {
    pub fn new() -> Test<Self> {
        let mut ca = CertificateParams::default();
        ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let key = KeyPair::generate()?;
        Ok(Self(ca.self_signed(&key)?, key))
    }
    fn leaf(&self, dir: &Path, stem: &str, name: &str, seconds: i64) -> Test {
        let mut params = CertificateParams::new(vec![name.into()])?;
        params.not_after = OffsetDateTime::now_utc() + Duration::seconds(seconds);
        let key = KeyPair::generate()?;
        let cert = params.signed_by(&key, &self.0, &self.1)?;
        fs::write(dir.join(format!("{stem}.crt")), cert.pem())?;
        fs::write(dir.join(format!("{stem}.key")), key.serialize_pem())?;
        Ok(())
    }
    pub fn api(&self, https: i64, rpc: i64) -> Test<TempDir> {
        let dir = tempfile::tempdir()?;
        self.leaf(dir.path(), "tls", API, https)?;
        self.leaf(dir.path(), "rpc", API, rpc)?;
        fs::write(dir.path().join("rpc-ca.crt"), self.0.pem())?;
        Ok(dir)
    }
    pub fn client(&self, name: &str) -> Test<MutualTls> {
        let dir = tempfile::tempdir()?;
        self.leaf(dir.path(), "rpc", name, 120)?;
        fs::write(dir.path().join("rpc-ca.crt"), self.0.pem())?;
        Ok(MutualTls::load(dir.path(), name)?)
    }
    pub fn http(&self, addr: SocketAddr) -> Test<reqwest::Client> {
        Ok(reqwest::Client::builder()
            .no_proxy()
            .add_root_certificate(reqwest::Certificate::from_der(self.0.der())?)
            .resolve(API, addr)
            .timeout(std::time::Duration::from_secs(3))
            .build()?)
    }
}

fn settings() -> BTreeMap<&'static str, String> {
    BTreeMap::from([
        ("CP_ENV", "ultra".into()),
        ("CP_REGION", "us-east5".into()),
        ("CP_GCP_PROJECT", "example-ultra".into()),
        ("POD_UID", Uuid::new_v4().to_string()),
        ("CP_NATIVE_DISPATCH_PORT", "50052".into()),
        ("CP_RUNNER_RPC_PORT", "50051".into()),
        ("CP_LEDGER_EPOCH", "1".into()),
        ("CP_CPU_BPS", "10000".into()),
        ("CP_MEMORY_BPS", "10000".into()),
        ("CP_REQUIRED_CAPABILITIES", r#"["image"]"#.into()),
        ("CP_DATABASE_URL", "postgres://localhost/api".into()),
        ("CP_VALKEY_URL", "redis://127.0.0.1".into()),
        ("CP_COMMERCE_PUBLIC_URL", "http://127.0.0.1:9/api".into()),
        ("CP_COMMERCE_INTERNAL_URL", "http://127.0.0.1:9".into()),
        ("CP_COMMERCE_TOKEN", "fixture-only".into()),
        ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:9".into()),
    ])
}

pub(super) fn local(dir: &Path) -> Test<Config> {
    let mut values = settings();
    for key in ["CP_DATABASE_URL", "CP_VALKEY_URL"] {
        let url = env::var(key)?;
        assert_eq!(url::Url::parse(&url)?.host_str(), Some("127.0.0.1"));
        values.insert(key, url);
    }
    let mut cfg = Config::read(dir, |key| values.get(key).cloned())?;
    let local = SocketAddr::from(([127, 0, 0, 1], 0));
    cfg.ingress.https = local;
    cfg.ingress.probes = local;
    cfg.ingress.reports = local;
    Ok(cfg)
}

#[test]
fn only_ultra_uses_the_larger_api_pools() -> Test {
    let budget = |environment: &str, values: &[(&str, &str)]| {
        let (db, cache) = config::pools(environment, &|key| {
            values
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v.to_string())
        })?;
        Ok::<_, io::Error>((
            db.min_connections,
            db.max_connections,
            cache.connections,
            cache.pipelines_per_connection,
        ))
    };
    let pg_min = "CP_API_PG_MIN_CONNECTIONS";
    let pg_max = "CP_API_PG_MAX_CONNECTIONS";
    let connections = "CP_API_VALKEY_CONNECTIONS";
    let pipelines = "CP_API_VALKEY_PIPELINES_PER_CONNECTION";
    assert_eq!(budget("ultra", &[])?, (8, 16, 4, 32));
    let baseline = [
        (pg_min, "1"),
        (pg_max, "4"),
        (connections, "1"),
        (pipelines, "8"),
    ];
    assert_eq!(budget("ultra", &baseline)?, (1, 4, 1, 8));
    for environment in ["dev", "stage", "prod"] {
        assert_eq!(
            budget(environment, &[(connections, "4"), (pg_max, "16")])?,
            (1, 4, 1, 8)
        );
    }
    for entry in [
        (pg_min, "0"),
        (pg_min, "9"),
        (pg_max, "7"),
        (pg_max, "17"),
        (connections, "0"),
        (connections, "5"),
        (pipelines, "33"),
        (pipelines, "invalid-value"),
    ] {
        let err = budget("ultra", &[entry]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(!err.to_string().contains("invalid-value"));
    }
    Ok(())
}

#[tokio::test]
async fn startup_validates_every_binding_and_never_prints_a_value_on_error() -> Test {
    let ca = Issuer::new()?;
    let dir = ca.api(120, 120)?;
    let values = settings();
    let read = |cfg: &BTreeMap<&str, String>| Config::read(dir.path(), |key| cfg.get(key).cloned());
    let cfg = read(&values)?;
    assert_eq!(cfg.database_pool.min_connections, 8);
    assert_eq!(cfg.database_pool.max_connections, 16);
    assert_eq!(cfg.valkey_pool.connections, 4);
    assert_eq!(cfg.valkey_pool.pipelines_per_connection, 32);
    assert_eq!(cfg.ingress.https.port(), 8443);
    assert_eq!(cfg.ingress.reports.port(), 50052);
    assert_eq!(cfg.ingress.probes.port(), 8080);
    assert_eq!(cfg.pod.to_string(), values["POD_UID"]);
    assert_eq!(cfg.settings.required_capabilities, ["image"]);
    assert!(matches!(
        cfg.settings.links,
        crate::RunnerLinks::Private { .. }
    ));
    for key in values.keys() {
        let mut missing = values.clone();
        missing.remove(key);
        let err = read(&missing).err().expect("required input");
        assert!(err.to_string().contains(key), "{key}");
        assert!(!format!("{err:?}").contains("fixture-only"));
    }
    for (k, v) in [
        ("POD_UID", "00000000-0000-0000-0000-000000000000"),
        ("CP_ENV", "other"),
        ("CP_GCP_PROJECT", "../path"),
        ("CP_REGION", "x/../region"),
        ("CP_CPU_BPS", "0"),
        ("CP_COMMERCE_TOKEN", "private\nvalue"),
        ("CP_NATIVE_DISPATCH_PORT", "8443"),
        ("CP_NATIVE_DISPATCH_PORT", "8080"),
        ("CP_NATIVE_DISPATCH_PORT", "0"),
        ("CP_REQUIRED_CAPABILITIES", "null"),
        ("CP_MEMORY_BPS", "0"),
        ("CP_RUNNER_RPC_PORT", "65536"),
    ] {
        let mut invalid = values.clone();
        invalid.insert(k, v.into());
        let err = read(&invalid).err().expect("invalid input accepted");
        assert!(!format!("{err:?}").contains("private"));
    }
    fs::remove_file(dir.path().join("rpc.key"))?;
    assert!(read(&values).is_err());
    Ok(())
}

#[tokio::test]
async fn capacity_poll_interval_defaults_and_validates_milliseconds() -> Test {
    let ca = Issuer::new()?;
    let dir = ca.api(120, 120)?;
    let mut values = settings();
    let read = |cfg: &BTreeMap<&str, String>| Config::read(dir.path(), |key| cfg.get(key).cloned());
    assert_eq!(
        read(&values)?.settings.capacity_poll_interval,
        std::time::Duration::from_millis(25)
    );
    for ms in [1, 7, 25, 25_000, 25_001, 60_000, 86_400_000] {
        values.insert("CP_CAPACITY_POLL_INTERVAL_MS", ms.to_string());
        assert_eq!(
            read(&values)?.settings.capacity_poll_interval,
            std::time::Duration::from_millis(ms)
        );
    }
    for value in ["0", "-1", "1.5", "", " 25", "25 ", "18446744073709551616"] {
        values.insert("CP_CAPACITY_POLL_INTERVAL_MS", value.into());
        let error = read(&values).err().expect("invalid poll interval accepted");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(error.to_string(), "invalid CP_CAPACITY_POLL_INTERVAL_MS");
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn ultra_clients_prewarm_postgres_and_reuse_four_envoy_connections() -> Test {
    use tokio::net::{TcpListener, TcpStream};
    use tokio::task::JoinSet;

    let ca = Issuer::new()?;
    let dir = ca.api(120, 120)?;
    let mut config = local(dir.path())?;
    // Count independent TCP connections, not clones of the Redis handle.
    let mut endpoint = url::Url::parse(&config.cache)?;
    let target = endpoint.socket_addrs(|| Some(6379))?[0];
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    endpoint
        .set_port(Some(listener.local_addr()?.port()))
        .unwrap();
    config.cache = endpoint.into();
    let mut streams = JoinSet::new();
    let relay = async {
        loop {
            let (mut peer, _) = listener.accept().await.unwrap();
            streams.spawn(async move {
                let mut upstream = TcpStream::connect(target).await?;
                tokio::io::copy_bidirectional(&mut peer, &mut upstream).await
            });
        }
    };
    let exercise = async {
        let clients = Clients::connect(&config).await?;
        let pool = clients.db.pool();
        assert_eq!(pool.options().get_min_connections(), 8);
        assert_eq!(pool.options().get_max_connections(), 16);
        assert_eq!(pool.size(), 8);
        for _ in 0..2 {
            let cache = clients.cache.clone();
            for _ in 0..4 {
                let pong = cache
                    .pipeline(vec![redis::cmd("PING")], cp_valkey::Effect::Read)
                    .await?;
                assert_eq!(redis::from_redis_value::<String>(&pong[0])?, "PONG");
            }
        }
        clients.shutdown().await?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    };
    tokio::select! {
        _ = relay => unreachable!(),
        result = exercise => result?,
    }
    assert_eq!(streams.len(), 4);
    streams.shutdown().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn https_or_rpc_expiry_withdraws_readiness_and_requires_new_files_on_restart() -> Test {
    use cp_contracts::redis::Key;
    use cp_valkey::Effect;
    use tokio::time::{Duration as Wait, sleep, timeout};
    // Use a named test region only in this isolated stack. Refuse to
    // overwrite any directory that does not belong to this run.
    let ca = Issuer::new()?;
    let dir = ca.api(120, 120)?;
    let bootstrap = local(dir.path())?;
    let clients = Clients::connect(&bootstrap).await?;
    let mut pool = cp_contracts::samples::pool();
    pool.config_version = 9;
    pool.regions[0].policy_version = 4;
    let key = Key::Regions.name(&bootstrap.pool.env)?;
    let exists = redis::cmd("EXISTS").arg(&key).clone();
    let rows = clients.cache.pipeline(vec![exists], Effect::Read).await?;
    assert_eq!(redis::from_redis_value::<i64>(&rows[0])?, 0);
    for (index, stem) in ["tls", "rpc"].into_iter().enumerate() {
        let long = if stem == "tls" { "rpc" } else { "tls" };
        ca.leaf(dir.path(), long, API, 120)?;
        ca.leaf(dir.path(), stem, API, 4)?;
        let config = local(dir.path())?;
        let (boxes, ingress) = config.boxes(&clients)?;
        let servers = Listeners::bind(&boxes, ingress).await?;
        let probe = format!("http://{}", servers.probe_addr());
        let client = ca.http(servers.https_addr())?;
        let url = format!("https://{API}:{}/v1/config", servers.https_addr().port());
        let exec = format!(
            "https://{API}:{}/v1/boxes/demo/exec",
            servers.https_addr().port()
        );
        let (finished, gate) = tokio::sync::oneshot::channel();
        let (exiting, drain) = tokio::sync::oneshot::channel();
        let handle = tokio::spawn(servers.run(async move {
            boxes.shutdown().await;
            exiting.send(()).unwrap();
            gate.await.unwrap();
            Ok(())
        }));
        let get = |path: &str| client.get(format!("{probe}{path}")).send();
        if index == 0 {
            assert_eq!(get("/ready").await?.status(), 503);
            assert_eq!(get("/config-version").await?.status(), 503);
            assert_eq!(get("/live").await?.status(), 200);
            let publish = redis::cmd("HSET").arg(&key).arg(pool.fields()?).clone();
            clients
                .cache
                .pipeline(vec![publish], Effect::Write)
                .await?
                .pop()
                .unwrap()
                .extract_error()?;
        }
        let config = client
            .get(&url)
            .send()
            .await?
            .error_for_status()?
            .json::<serde_json::Value>()
            .await?;
        assert_eq!(config["capabilities"]["sync_exec_enabled"], true);
        let denied = client
            .post(exec)
            .json(&serde_json::json!({"command":"pwd","sync":true}))
            .send()
            .await?;
        assert_eq!(denied.status(), 401);
        assert_eq!(denied.headers()["www-authenticate"], "Bearer");
        if index != 0 {
            timeout(Wait::from_secs(2), async {
                while get("/ready").await?.status() != 200 {
                    sleep(Wait::from_millis(10)).await;
                }
                Test::Ok(())
            })
            .await??;
            assert_eq!(get("/config-version").await?.text().await?, "9");
        }
        timeout(Wait::from_secs(7), drain).await??;
        assert_eq!(get("/ready").await?.status(), 503);
        assert_eq!(get("/config-version").await?.status(), 503);
        assert!(client.get(&url).send().await.is_err());
        assert!(local(dir.path()).is_err());
        finished.send(()).unwrap();
        assert!(handle.await?.unwrap_err().to_string().contains("expired"));
        ca.leaf(dir.path(), stem, API, 120)?;
        assert!(local(dir.path()).is_ok());
    }
    clients
        .cache
        .pipeline(vec![redis::cmd("DEL").arg(&key).clone()], Effect::Write)
        .await?
        .pop()
        .unwrap()
        .extract_error()?;
    clients.shutdown().await?;
    Ok(())
}
