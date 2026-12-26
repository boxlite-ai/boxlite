mod runner;
use cp_api::{Access, Action, ApiError, Boxes, HttpServer, Identity, Settings};
use cp_contracts::{
    dispatch::{ControlPlaneRequest, RegisterRunnerRequest, Resources},
    redis::{Fields, Key},
};
use cp_database::Database;
use cp_rpc::{DispatchClient, Server};
use cp_runner::next::{BacklogLimit, InstanceRuntime, RedisHeartbeat, Runner};
use cp_valkey::Valkey;
use redis::AsyncCommands;
use reqwest::{Client, RequestBuilder};
use runner::{MockRuntime, Sample};
use std::{
    io,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::Arc,
    time::Duration,
};
use tokio::net::TcpListener;
use uuid::Uuid;

pub type Test<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
pub const LOCAL: SocketAddr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));

pub struct Inventory {
    pub org: String,
    pub other: String,
    pub runner: RegisterRunnerRequest,
}

impl Access for Inventory {
    fn authenticate(&self, token: &str) -> Result<Identity, ApiError> {
        let org = match token {
            "owner" | "reader" => &self.org,
            "other" => &self.other,
            _ => return Err(ApiError::new(401, "unauthorized")),
        };
        Ok(Identity {
            org_id: org.clone(),
            caller_id: token.into(),
        })
    }
    fn authorize(&self, who: &Identity, action: Action) -> Result<(), ApiError> {
        if who.caller_id == "reader" && action != Action::Get {
            return Err(ApiError::new(403, "forbidden"));
        }
        Ok(())
    }
    fn trust_runner(&self, r: &RegisterRunnerRequest) -> bool {
        let known = &self.runner;
        r.runner_id == known.runner_id
            && r.rpc_addr == known.rpc_addr
            && r.disk_identity == known.disk_identity
            && r.identity_proof == known.identity_proof
            && r.capabilities == known.capabilities
            && r.physical == known.physical
    }
}

pub struct Rig {
    pub api: Boxes,
    pub http: HttpServer,
    pub control: Server,
    pub server: Option<Server>,
    pub runner: Runner,
    runner_settings: cp_runner::next::Settings,
    pub runtime: Arc<MockRuntime>,
    pub cfg: Settings,
    pub inventory: Arc<Inventory>,
    pub client: Client,
    pub db: Database,
    pub cache: Arc<Valkey>,
    pub redis: redis::aio::ConnectionManager,
    pub journal: std::path::PathBuf,
    _dir: tempfile::TempDir,
}

fn endpoint(name: &str, scheme: &str) -> Test<String> {
    let s = std::env::var(name)?;
    let url = url::Url::parse(&s)?;
    assert_eq!(url.scheme(), scheme);
    assert_eq!(url.host_str(), Some("127.0.0.1"));
    assert!(url.port().is_some() && url.query().is_none());
    Ok(s)
}

impl Rig {
    pub async fn start(physical: Resources, timeout: Duration) -> Test<Self> {
        Self::in_pool(
            physical,
            timeout,
            Uuid::new_v4().simple().to_string(),
            Uuid::new_v4().to_string(),
        )
        .await
    }

    pub async fn in_pool(
        physical: Resources,
        timeout: Duration,
        environment: String,
        org: String,
    ) -> Test<Self> {
        let db = Database::connect(
            &endpoint("CP_DATABASE_URL", "postgres")?,
            &Default::default(),
        )
        .await?;
        let url = endpoint("CP_VALKEY_URL", "redis")?;
        let cache = Arc::new(Valkey::connect(&url, &Default::default()).await?);
        let redis = redis::Client::open(url)?.get_connection_manager().await?;
        let addr = TcpListener::bind(LOCAL).await?.local_addr()?;
        let inventory = Arc::new(Inventory {
            org,
            other: Uuid::new_v4().to_string(),
            runner: RegisterRunnerRequest {
                runner_id: Uuid::new_v4().to_string(),
                disk_identity: Uuid::new_v4().to_string(),
                identity_proof: Uuid::new_v4().as_bytes().to_vec(),
                rpc_addr: addr.to_string(),
                physical: Some(physical),
                capabilities: vec!["image".into()],
                protocol_version: "dispatch-v1".into(),
                runtime_version: env!("CARGO_PKG_VERSION").into(),
                ..Default::default()
            },
        });
        let cfg = Settings {
            environment,
            operation_timeout: timeout,
            execution_reserve: timeout / 2,
            required_capabilities: vec!["image".into()],
            ..Default::default()
        };
        let api = Boxes::new(cfg.clone(), db.clone(), cache.clone(), inventory.clone())?;
        let http =
            HttpServer::bind_with_audit(LOCAL, Default::default(), api.clone(), io::sink()).await?;
        let control = api.listen(LOCAL).await?;
        let dir = tempfile::tempdir()?;
        let journal = dir.path().join("runner.sqlite");
        let limit = BacklogLimit {
            items: 1000,
            bytes: 1 << 24,
            age: Duration::from_secs(60),
        };
        let mut settings = cp_runner::next::Settings::new(
            journal.clone(),
            inventory.runner.clone(),
            cfg.environment.clone(),
            limit,
            limit,
            128,
        );
        settings.report_interval = Duration::from_millis(80);
        settings.heartbeat_interval = Duration::from_millis(750);
        settings.resend = Duration::from_millis(100);
        settings.drain_wait = Duration::from_secs(2);
        let runtime = MockRuntime::new();
        let runner = register(&settings, &runtime, &control, &redis, &cfg).await?;
        let server = Some(runner.listen(addr).await?);
        runner.recover().await?;
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(12))
            .build()?;
        let rig = Self {
            api,
            http,
            control,
            server,
            runner,
            runner_settings: settings,
            runtime,
            cfg,
            inventory,
            client,
            db,
            cache,
            redis,
            journal,
            _dir: dir,
        };
        tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                let sample = rig
                    .fields(Key::Snapshot(&rig.inventory.runner.runner_id))
                    .await?;
                if sample.get("accepting_create").is_some_and(|v| v == "1") {
                    return Test::Ok(());
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await??;
        Ok(rig)
    }

    /// Keep the journal and guest state. Expose the new listener only when
    /// the test is ready for API recovery to query the new process.
    pub async fn restart(&mut self) -> Test {
        self.runner = register(
            &self.runner_settings,
            &self.runtime,
            &self.control,
            &self.redis,
            &self.cfg,
        )
        .await?;
        self.runner.recover().await?;
        Ok(())
    }

    pub async fn peer(&self, cfg: Settings) -> Test<(Boxes, HttpServer)> {
        let api = Boxes::new(
            cfg,
            self.db.clone(),
            self.cache.clone(),
            self.inventory.clone(),
        )?;
        let http =
            HttpServer::bind_with_audit(LOCAL, Default::default(), api.clone(), io::sink()).await?;
        Ok((api, http))
    }

    pub fn url(&self) -> String {
        format!("http://{}/v1/boxes", self.http.addr())
    }
    pub fn post(&self, path: &str) -> RequestBuilder {
        self.client
            .post(format!("{}{path}", self.url()))
            .bearer_auth("owner")
    }

    pub async fn fields(&self, key: Key<'_>) -> Test<Fields> {
        let name = key.name(&self.cfg.environment)?;
        Ok(self.redis.clone().hgetall(name).await?)
    }

    pub async fn ledger(&self) -> Test<Fields> {
        self.fields(Key::Ledger(&self.inventory.runner.runner_id))
            .await
    }

    pub fn sqlite(&self) -> Test<rusqlite::Connection> {
        Ok(rusqlite::Connection::open_with_flags(
            &self.journal,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?)
    }

    pub async fn wait_until(&self, ready: impl Fn() -> bool) -> Test {
        tokio::time::timeout(Duration::from_secs(6), async {
            while !ready() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await?;
        Ok(())
    }

    pub async fn shutdown(self) -> Test {
        self.http.shutdown().await?;
        assert!(self.runner.shutdown().await);
        if let Some(server) = self.server {
            server.shutdown().await?;
        }
        self.control.shutdown().await?;
        self.api.shutdown().await;
        self.cache.close().await?;
        self.db.close().await?;
        Ok(())
    }
}

async fn register(
    settings: &cp_runner::next::Settings,
    runtime: &Arc<MockRuntime>,
    control: &Server,
    redis: &redis::aio::ConnectionManager,
    cfg: &Settings,
) -> Test<Runner> {
    let register = Runner::register(
        settings.clone(),
        async { Ok(runtime.clone() as Arc<dyn InstanceRuntime>) },
        Arc::new(DispatchClient::<ControlPlaneRequest>::new(
            control.addr(),
            cfg.rpc.clone(),
        )?),
        Arc::new(RedisHeartbeat(redis.clone())),
        Arc::new(Sample),
    );
    Ok(tokio::time::timeout(Duration::from_secs(8), register).await??)
}
