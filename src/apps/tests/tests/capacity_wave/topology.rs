use super::*;
use cp_api::{Access, Action, ApiError, Identity, VerifiedRunner, commerce::PerBoxLimits};
use cp_contracts::{
    dispatch::RegisterRunnerRequest,
    redis::native::{RunnerInfo, RunnerSnapshot},
};
use cp_runner::next::{BacklogLimit, InstanceRuntime, RedisHeartbeat};
use std::io;
use support::{Inventory, endpoint, runner::MockRuntime};

pub struct Pool {
    pub orgs: Vec<String>,
    pub hosts: Vec<Arc<Inventory>>,
}

#[async_trait::async_trait]
impl Access for Pool {
    async fn authenticate(&self, token: &str) -> Result<Identity, ApiError> {
        if !self.orgs.iter().any(|id| id == token) {
            return Err(ApiError::new(401, "unauthorized"));
        }
        Ok(Identity {
            org_id: token.into(),
            caller_id: "owner".into(),
            permissions: Default::default(),
        })
    }
    fn authorize(&self, who: &Identity, action: Action) -> Result<(), ApiError> {
        self.hosts[0].authorize(who, action)
    }
    async fn box_limits(&self, _: &str) -> Result<PerBoxLimits, ApiError> {
        Ok(PerBoxLimits::default())
    }
    async fn verify_runner(&self, r: &RegisterRunnerRequest) -> Result<VerifiedRunner, ApiError> {
        self.hosts
            .iter()
            .find(|h| h.runner.runner_id == r.runner_id)
            .ok_or(ApiError::new(403, "runner_forbidden"))?
            .verify_runner(r)
            .await
    }
    async fn runner_authority(
        &self,
        _: &str,
        _: &str,
        _: &[u8],
    ) -> Result<cp_api::RunnerAuthority, ApiError> {
        Err(ApiError::new(403, "plan_forbidden"))
    }
    async fn removal_checks(
        &self,
        _: &cp_api::RunnerAuthority,
        _: &cp_api::Deletion,
    ) -> Result<cp_api::RemovalChecks, ApiError> {
        Err(ApiError::new(403, "plan_forbidden"))
    }
    fn authorize_drain(&self, _: &cp_api::DrainChange) -> Result<(), ApiError> {
        Err(ApiError::new(403, "plan_forbidden"))
    }
    fn verify_retirement(
        &self,
        _: &cp_api::DrainChange,
        _: &RunnerInfo,
        _: &RunnerSnapshot,
    ) -> Result<cp_api::RetirementChecks, ApiError> {
        Err(ApiError::new(403, "plan_forbidden"))
    }
}

pub fn proxy(index: usize) -> Test<String> {
    endpoint(
        if index.is_multiple_of(2) {
            "CP_VALKEY_URL"
        } else {
            "CP_SECONDARY_VALKEY_URL"
        },
        "redis",
    )
}

pub struct Pod {
    pub http: cp_api::HttpServer,
    pub control: Arc<cp_rpc::Server>,
    pub db: cp_database::Database,
    api: cp_api::Boxes,
    cache: Arc<cp_valkey::Valkey>,
    commerce: cp_api::commerce::Commerce,
}

impl Pod {
    pub async fn start(
        cfg: cp_api::Settings,
        pool: Arc<Pool>,
        otlp: String,
        i: usize,
    ) -> Test<Self> {
        let db = cp_database::Database::connect(
            &endpoint("CP_DATABASE_URL", "postgres")?,
            &cp_database::Config {
                min_connections: 8,
                max_connections: 16,
                ..Default::default()
            },
        )
        .await?;
        assert!((8..=16).contains(&db.pool().size()));
        for (name, expected) in [
            ("server_version_num", "180006"),
            ("max_connections", "1000"),
            ("reserved_connections", "0"),
            ("superuser_reserved_connections", "30"),
            ("max_worker_processes", "64"),
            ("max_parallel_workers", "8"),
            ("max_parallel_workers_per_gather", "2"),
            ("autovacuum_max_workers", "3"),
            ("synchronous_commit", "on"),
        ] {
            let value: String = sqlx::query_scalar("SELECT current_setting($1)")
                .bind(name)
                .fetch_one(db.pool())
                .await?;
            assert_eq!(value, expected, "{name}");
        }
        let cache = Arc::new(
            cp_valkey::Valkey::connect(
                &proxy(i)?,
                &cp_valkey::Config {
                    connections: 4,
                    pipelines_per_connection: 32,
                    ..Default::default()
                },
            )
            .await?,
        );
        let (mut plans, commerce) = support::commerce_fixture().await?;
        tokio::spawn(async move {
            loop {
                plans.receive().await;
            }
        });
        let api = cp_api::Boxes::new(
            cfg,
            Uuid::new_v4(),
            db.clone(),
            cache.clone(),
            pool,
            commerce.clone(),
        )?;
        let control = Arc::new(api.listen(LOCAL).await?);
        let http =
            cp_api::HttpServer::bind_with_otlp(LOCAL, Default::default(), api.clone(), &otlp)
                .await?;
        Ok(Self {
            http,
            control,
            db,
            api,
            cache,
            commerce,
        })
    }
    pub async fn close(self) -> Test {
        self.http.shutdown().await?;
        Arc::try_unwrap(self.control)
            .map_err(|_| "control channel still in use")?
            .shutdown()
            .await?;
        self.api.shutdown().await;
        self.commerce.close().await?;
        self.cache.close().await?;
        self.db.close().await?;
        Ok(())
    }
}

pub async fn start_host(
    i: usize,
    host: Arc<Inventory>,
    cfg: cp_api::Settings,
    control: Arc<cp_rpc::Server>,
    ready: tokio::sync::oneshot::Sender<Runner>,
    journal: std::path::PathBuf,
) -> Test<Runner> {
    let limit = BacklogLimit {
        items: 4096,
        bytes: 1 << 26,
        age: Duration::from_secs(120),
    };
    let mut settings = cp_runner::next::Settings::new(
        journal,
        host.runner.clone(),
        cfg.environment.clone(),
        limit,
        limit,
        1024,
    );
    settings.events.items = 8192;
    settings.host.reserved_cpu_milli = 500;
    settings.host.reserved_mem_mib = 512;
    let sink = Arc::new(RedisHeartbeat::connect(&proxy(i)?).await?);
    // Deterministic jitter forces simultaneous completions and out-of-order replies.
    let runtime = async {
        Ok(
            MockRuntime::with_delay(|n| 180 + (n % 13 * 37 % 13 * 10) as u64)
                as Arc<dyn InstanceRuntime>,
        )
    };
    let runner = support::register(
        &settings,
        runtime,
        &control,
        sink,
        &cfg,
        Duration::from_secs(8),
        None,
    )
    .await?;
    ready
        .send(runner.clone())
        .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
    runner.recover().await?;
    Ok(runner)
}
