#[path = "../../../crates/clients/http/tests/support/mod.rs"]
#[allow(dead_code)]
pub(crate) mod recorder;
pub(super) mod runner;
use cp_api::commerce::{Commerce, PerBoxLimits};
use cp_api::{
    Access, Action, ApiError, Boxes, HttpServer, Identity, RunnerLinks, Settings, VerifiedRunner,
};
use cp_contracts::{
    dispatch::{ControlPlaneRequest, ControlState, RegisterRunnerRequest, Resources},
    redis::{Fields, Key},
};
use cp_database::Database;
use cp_rpc::{DispatchClient, Server, tls::MutualTls};
use cp_runner::next::{BacklogLimit, HeartbeatSink, InstanceRuntime, RedisHeartbeat, Runner};
use cp_valkey::Valkey;
use redis::AsyncCommands;
use reqwest::{Client, RequestBuilder};
use runner::{MockRuntime, Sample};
use serde_json::Value;
use std::{
    io,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::Arc,
    time::Duration,
};
use uuid::Uuid;

pub type Test<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
pub const LOCAL: SocketAddr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));

#[derive(Clone)]
pub struct Inventory {
    pub org: String,
    pub other: String,
    pub runner: RegisterRunnerRequest,
    pub verified: VerifiedRunner,
    pub executor: Option<Executor>,
}

#[derive(Clone)]
pub struct Executor {
    pub token: String,
    pub requests: Vec<(String, Vec<u8>)>,
    pub authority: cp_api::RunnerAuthority,
    pub before_drain: Option<Arc<dyn Fn() + Send + Sync>>,
    pub cut_reply: Option<(&'static str, Arc<std::sync::atomic::AtomicBool>)>,
    pub removal: Option<cp_api::RemovalChecks>,
    pub removal_reads: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

// TODO(api-runner-kvm): authenticate callers and verify Runner identity with real credentials.
#[async_trait::async_trait]
impl Access for Inventory {
    async fn box_credential(
        &self,
        token: &str,
        write: bool,
    ) -> Result<cp_api::BoxCredential, ApiError> {
        if token.starts_with("native-") {
            return Ok(cp_api::BoxCredential::api_key(token));
        }
        let who = self.authenticate(token).await?;
        self.authorize(&who, if write { Action::Start } else { Action::Get })?;
        Ok(cp_api::BoxCredential::Verified(who))
    }

    async fn authenticate(&self, token: &str) -> Result<Identity, ApiError> {
        let org = match token {
            "owner" | "reader" => &self.org,
            "other" => &self.other,
            "compact-owner" => {
                return Ok(Identity {
                    permissions: Default::default(),
                    org_id: self.org.replace('-', "").to_ascii_uppercase(),
                    caller_id: "owner".into(),
                });
            }
            _ => return Err(ApiError::new(401, "unauthorized")),
        };
        Ok(Identity {
            permissions: Default::default(),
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
    async fn box_limits(&self, _: &str) -> Result<PerBoxLimits, ApiError> {
        Ok(PerBoxLimits::default())
    }
    async fn verify_runner(&self, r: &RegisterRunnerRequest) -> Result<VerifiedRunner, ApiError> {
        let known = &self.runner;
        (r.runner_id == known.runner_id
            && r.rpc_addr == known.rpc_addr
            && r.disk_identity == known.disk_identity
            && r.identity_proof == known.identity_proof
            && r.capabilities == known.capabilities
            && r.image_digest == known.image_digest
            && r.physical == known.physical)
            .then(|| self.verified.clone())
            .ok_or(ApiError::new(403, "runner_forbidden"))
    }
    async fn runner_authority(
        &self,
        bearer: &str,
        operation: &str,
        body: &[u8],
    ) -> Result<cp_api::RunnerAuthority, ApiError> {
        if let Some(executor) = &self.executor
            && executor.token == bearer
            && executor
                .requests
                .iter()
                .any(|(action, bytes)| action == operation && bytes == body)
        {
            return Ok(executor.authority.clone());
        }
        Err(ApiError::new(403, "plan_forbidden"))
    }

    async fn removal_checks(
        &self,
        authority: &cp_api::RunnerAuthority,
        deletion: &cp_api::Deletion,
    ) -> Result<cp_api::RemovalChecks, ApiError> {
        let caller = self
            .executor
            .as_ref()
            .filter(|e| {
                e.authority.plan_id == authority.plan_id
                    && authority.plan_id == deletion.target.plan_id
            })
            .ok_or(ApiError::new(403, "plan_forbidden"))?;
        caller
            .removal_reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        caller
            .removal
            .clone()
            .ok_or(ApiError::new(503, "runner_evidence_unavailable"))
    }

    fn authorize_drain(&self, change: &cp_api::DrainChange) -> Result<(), ApiError> {
        if change.runner_id != self.runner.runner_id || change.plan_id == "unauthorized" {
            return Err(ApiError::new(403, "plan_forbidden"));
        }
        if let Some(executor) = &self.executor {
            if let Some(hook) = &executor.before_drain {
                hook();
            }
            // Rejects before the control check must reach the client.
            if let Some((action, armed)) = &executor.cut_reply
                && *action
                    == if change.draining {
                        "drain/stop"
                    } else {
                        "drain/resume"
                    }
            {
                armed.store(true, std::sync::atomic::Ordering::Release);
            }
        }
        Ok(())
    }
    fn verify_retirement(
        &self,
        change: &cp_api::DrainChange,
        info: &cp_contracts::redis::native::RunnerInfo,
        sample: &cp_contracts::redis::native::RunnerSnapshot,
    ) -> Result<cp_api::RetirementChecks, ApiError> {
        if info.vm_instance_id != self.verified.vm_instance_id
            || info.data_disk_ref != self.verified.data_disk_ref
            || sample.runner_process_id != change.runner_process_id
        {
            return Err(ApiError::new(403, "wrong_inventory"));
        }
        Ok(cp_api::RetirementChecks {
            prior_dispatches_checked: true,
            authorized_attempts: 0,
            accepted_operations: 0,
            active_sessions: 0,
            retained_data: 0,
            pending_cleanup: 0,
            migration_settled: true,
            other_stops_cleared: true,
            usage_persisted: change.plan_id != "unsettled",
        })
    }
}

pub struct Timeouts {
    pub operation: Duration,
    pub request: Duration,
    pub registration: Duration,
    pub drain: Duration,
}

pub struct Rig<R = MockRuntime> {
    pub pod_uid: Uuid,
    pub api: Boxes,
    pub commerce: Commerce,
    pub plans: recorder::Server,
    pub http: HttpServer,
    pub control: Server,
    pub server: Option<Server>,
    pub runner: Runner,
    pub runner_tls: Option<MutualTls>,
    runner_settings: cp_runner::next::Settings,
    sink: Arc<dyn HeartbeatSink>,
    pub runtime: Arc<R>,
    pub cfg: Settings,
    pub inventory: Arc<Inventory>,
    pub client: Client,
    pub db: Database,
    pub cache: Arc<Valkey>,
    pub redis: redis::aio::ConnectionManager,
    pub journal: std::path::PathBuf,
    _dir: tempfile::TempDir,
}

pub async fn response(req: RequestBuilder, status: u16) -> Test<Value> {
    let res = req.send().await?;
    let code = res.status().as_u16();
    let raw = res.bytes().await?;
    assert_eq!(code, status, "{}", String::from_utf8_lossy(&raw));
    if status == 204 {
        assert!(raw.is_empty());
        return Ok(Value::Null);
    }
    Ok(serde_json::from_slice(&raw)?)
}

pub(super) fn endpoint(name: &str, scheme: &str) -> Test<String> {
    let s = std::env::var(name)?;
    let url = url::Url::parse(&s)?;
    assert_eq!(url.scheme(), scheme);
    assert_eq!(url.host_str(), Some("127.0.0.1"));
    assert!(url.port().is_some() && url.query().is_none());
    Ok(s)
}

impl Rig {
    const REGISTRATION: Duration = Duration::from_secs(8);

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
        Self::with_sink(physical, timeout, environment, org, |heartbeat| {
            Arc::new(heartbeat)
        })
        .await
    }

    pub async fn with_sink(
        physical: Resources,
        timeout: Duration,
        environment: String,
        org: String,
        sink: impl FnOnce(RedisHeartbeat) -> Arc<dyn HeartbeatSink>,
    ) -> Test<Self> {
        Self::with_runtime(
            physical,
            Timeouts {
                operation: timeout,
                request: Duration::from_secs(12),
                registration: Self::REGISTRATION,
                drain: Duration::from_secs(2),
            },
            environment,
            org,
            sink,
            |_| async { Ok(MockRuntime::new()) },
        )
        .await
    }
}

impl<R: InstanceRuntime + 'static> Rig<R> {
    /// Keep the journal and guest state. Expose the new listener only when
    /// the test is ready for API recovery to query the new process.
    pub async fn restart(&mut self) -> Test {
        self.runner = register(
            &self.runner_settings,
            async { Ok(self.runtime.clone() as Arc<dyn InstanceRuntime>) },
            &self.control,
            self.sink.clone(),
            &self.cfg,
            Rig::REGISTRATION,
            self.runner_tls.clone(),
        )
        .await?;
        self.runner.recover().await?;
        Ok(())
    }
    pub async fn with_runtime<F: Future<Output = io::Result<Arc<R>>>>(
        physical: Resources,
        timeouts: Timeouts,
        environment: String,
        org: String,
        sink: impl FnOnce(RedisHeartbeat) -> Arc<dyn HeartbeatSink>,
        open: impl FnOnce(&cp_runner::next::Settings) -> F,
    ) -> Test<Self> {
        Self::with_runtime_on(physical, timeouts, environment, org, sink, None, open).await
    }

    pub async fn with_runtime_on<F: Future<Output = io::Result<Arc<R>>>>(
        physical: Resources,
        timeouts: Timeouts,
        environment: String,
        org: String,
        sink: impl FnOnce(RedisHeartbeat) -> Arc<dyn HeartbeatSink>,
        private_ip: Option<Ipv4Addr>,
        open: impl FnOnce(&cp_runner::next::Settings) -> F,
    ) -> Test<Self> {
        let db = Database::connect(
            &endpoint("CP_DATABASE_URL", "postgres")?,
            &Default::default(),
        )
        .await?;
        let url = endpoint("CP_VALKEY_URL", "redis")?;
        let cache = Arc::new(Valkey::connect(&url, &Default::default()).await?);
        let sink = sink(RedisHeartbeat::connect(&url).await?);
        let mut redis = redis::Client::open(url)?.get_connection_manager().await?;
        let mut pool = cp_contracts::samples::pool();
        pool.regions[0].region_id = "local".into();
        pool.regions[0].zones = vec!["local-a".into()];
        pool.regions[0].policy_version = 4;
        redis::cmd("HSET")
            .arg(Key::Regions.name(&environment)?)
            .arg(pool.fields()?)
            .query_async::<()>(&mut redis)
            .await?;
        // The test inventory and the Runner share a process. Pin its startup
        // digest even if a concurrent build replaces the executable on disk.
        let verified = verified_runner()?;
        let id = verified.runner_id(&environment);
        let (server, ready, links, runner_tls) = if let Some(ip) = private_ip {
            if !ip.is_private() {
                return Err("expected a private IPv4 address on this host".into());
            }
            let name = format!("api.{environment}.internal");
            let (api, runner) = credentials(&name, &format!("{id}.runner.{environment}.internal"))?;
            let (server, ready) =
                bound_runner((ip, 0).into(), Some(runner.clone()), Some(name)).await?;
            let links = RunnerLinks::Private {
                tls: api,
                runner_port: server.addr().port().try_into()?,
            };
            (server, ready, links, Some(runner))
        } else {
            let (server, ready) = runner_endpoint().await?;
            (server, ready, RunnerLinks::Loopback, None)
        };
        let inventory = inventory(org, verified, &environment, server.addr(), physical);
        let cfg = Settings {
            links,
            environment,
            ledger_epoch: 12,
            operation_timeout: timeouts.operation,
            execution_reserve: timeouts.operation / 2,
            required_capabilities: vec!["image".into()],
            ..Default::default()
        };
        // TODO(api-runner-kvm): point Commerce at an isolated external billing service.
        let (plans, commerce) = commerce_fixture().await?;
        let pod_uid = Uuid::new_v4();
        let api = Boxes::new(
            cfg.clone(),
            pod_uid,
            db.clone(),
            cache.clone(),
            inventory.clone(),
            commerce.clone(),
        )?;
        let mut limits = cp_api::Limits::default();
        limits.timeout = limits.timeout.max(timeouts.request);
        let http = HttpServer::bind_with_audit(LOCAL, limits, api.clone(), io::sink()).await?;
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
        settings.drain_wait = timeouts.drain;
        // Runner opens the runtime only after it has validated the journal.
        let mut runtime = None;
        let init = async {
            let rt = open(&settings).await?;
            runtime = Some(rt.clone());
            Ok(rt as Arc<dyn InstanceRuntime>)
        };
        let runner = register(
            &settings,
            init,
            &control,
            sink.clone(),
            &cfg,
            timeouts.registration,
            runner_tls.clone(),
        )
        .await?;
        ready
            .send(runner.clone())
            .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
        runner.recover().await?;
        let client = Client::builder()
            .no_proxy()
            .timeout(timeouts.request)
            .build()?;
        let rig = Self {
            pod_uid,
            api,
            commerce,
            plans,
            http,
            control,
            server: Some(server),
            runner,
            runner_tls,
            runner_settings: settings,
            sink,
            runtime: runtime.expect("registered Runner opened its runtime"),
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
                if sample.get("accepting_create").is_some_and(|v| v == "1")
                    && sample.contains_key("snapshot_seq")
                    && rig.ledger().await?.get("applied_snapshot_seq") == sample.get("snapshot_seq")
                {
                    return Test::Ok(());
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await??;
        Ok(rig)
    }

    pub async fn peer(&self, cfg: Settings) -> Test<(Boxes, HttpServer)> {
        let api = Boxes::new(
            cfg,
            Uuid::new_v4(),
            self.db.clone(),
            self.cache.clone(),
            self.inventory.clone(),
            self.commerce.clone(),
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

    pub async fn record(&self, id: &str) -> Test<(String, i64, i64, String)> {
        Ok(sqlx::query_as(
            "SELECT state,box_op_seq,run_epoch,instance_id FROM box_lifecycle
             WHERE box_id=$1 AND org_id=$2::text::uuid",
        )
        .bind(id)
        .bind(&self.inventory.org)
        .fetch_one(self.db.pool())
        .await?)
    }

    pub async fn assert_lifecycle_settled(&self, id: &str) -> Test {
        self.wait_until(|| {
            let p = self.runner.progress();
            p.acked_seq == 4 && p.pending_results == 0
        })
        .await?;
        let progress = self.runner.progress();
        assert_eq!(progress.event_seq, 4);
        assert_eq!(progress.allocated, Resources::default());
        let ledger = self.ledger().await?;
        for field in [
            "held_cpu_milli",
            "held_mem_mib",
            "held_disk_bytes",
            "allocated_cpu_milli",
            "allocated_mem_mib",
            "allocated_disk_bytes",
            "holds",
        ] {
            assert_eq!(ledger[field], "0", "{field}");
        }
        assert_eq!(ledger["applied_through"], "4");
        let journal: (i64, i64, i64, i64) = self.sqlite()?.query_row(
            "SELECT count(*),count(result_confirmed_ms),count(nullif(hold_id,'')),count(result_bytes)
             FROM operation WHERE box_id=?",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        assert_eq!(journal, (4, 4, 1, 0));
        Ok(())
    }

    pub fn registration(&self) -> RegisterRunnerRequest {
        let stats = self.runner.progress();
        RegisterRunnerRequest {
            runner_process_id: self.runner.process_id().into(),
            stream_epoch: stats.stream_epoch,
            boot_seq: stats.boot_seq,
            event_seq: stats.event_seq,
            acked_seq: stats.acked_seq,
            binary_digest: self.inventory.verified.binary_digest.clone(),
            supported_wire_formats: vec!["prost-v1".into()],
            ..self.inventory.runner.clone()
        }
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
        let http = self.http.shutdown().await;
        assert!(self.runner.shutdown().await);
        http?;
        if let Some(server) = self.server {
            server.shutdown().await?;
        }
        self.control.shutdown().await?;
        self.api.shutdown().await;
        self.commerce.close().await?;
        self.cache.close().await?;
        self.db.close().await?;
        Ok(())
    }
}

fn credentials(api: &str, runner: &str) -> Test<(MutualTls, MutualTls)> {
    use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
    let mut root = CertificateParams::default();
    root.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let signer = KeyPair::generate()?;
    let ca = root.self_signed(&signer)?;
    let issue = |name: &str| -> Test<MutualTls> {
        let dir = tempfile::tempdir()?;
        let key = KeyPair::generate()?;
        let cert = CertificateParams::new(vec![name.to_string()])?.signed_by(&key, &ca, &signer)?;
        std::fs::write(dir.path().join("rpc-ca.crt"), ca.pem())?;
        std::fs::write(dir.path().join("rpc.crt"), cert.pem())?;
        std::fs::write(dir.path().join("rpc.key"), key.serialize_pem())?;
        Ok(MutualTls::load(dir.path(), name)?)
    };
    Ok((issue(api)?, issue(runner)?))
}

// Bind before advertising the endpoint. Give each socket its own session
// once the real Runner has registered.
pub(super) async fn runner_endpoint() -> Test<(Server, tokio::sync::oneshot::Sender<Runner>)> {
    bound_runner(LOCAL, None, None).await
}

async fn bound_runner(
    addr: SocketAddr,
    tls: Option<MutualTls>,
    expected: Option<String>,
) -> Test<(Server, tokio::sync::oneshot::Sender<Runner>)> {
    use futures::FutureExt;
    let (ready, pending) = tokio::sync::oneshot::channel::<Runner>();
    let pending = pending.shared();
    let server = Server::dispatch_upgradable(addr, Default::default(), tls, move |peer| {
        if peer != expected.as_deref() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let session = pending
            .clone()
            .map(|r| r.map(|runner| runner.session()))
            .shared();
        Ok(move |request| {
            let session = session.clone();
            async move {
                let session = session.await.map_err(|_| io::ErrorKind::NotConnected)?;
                Ok(session.dispatch(request).await)
            }
        })
    })
    .await?;
    Ok((server, ready))
}

pub(super) async fn register(
    settings: &cp_runner::next::Settings,
    runtime: impl Future<Output = io::Result<Arc<dyn InstanceRuntime>>>,
    control: &Server,
    sink: Arc<dyn HeartbeatSink>,
    cfg: &Settings,
    timeout: Duration,
    tls: Option<MutualTls>,
) -> Test<Runner> {
    let reports = match tls {
        Some(tls) => DispatchClient::<ControlPlaneRequest>::authenticated(
            control.addr(),
            cfg.rpc.clone(),
            tls,
            format!("api.{}.internal", cfg.environment),
        )?,
        None => DispatchClient::new(control.addr(), cfg.rpc.clone())?,
    };
    let register = Runner::register(
        settings.clone(),
        runtime,
        Arc::new(reports),
        sink,
        // TODO(api-runner-kvm): use LinuxSampler for the test data volume and cgroup.
        Arc::new(Sample(settings.registration.physical.unwrap())),
    );
    Ok(tokio::time::timeout(timeout, register).await??)
}

#[tokio::test]
async fn runner_owns_its_rpc_port_before_registration() -> Test {
    let (server, _ready) = runner_endpoint().await?;
    let competing = tokio::net::TcpListener::bind(server.addr()).await;
    assert_eq!(competing.unwrap_err().kind(), io::ErrorKind::AddrInUse);
    server.shutdown().await?;
    Ok(())
}

pub(super) async fn commerce_fixture() -> Test<(recorder::Server, Commerce)> {
    let plans = recorder::Server::start(|request| {
            match request.uri().path() {
                "/api/plan" => recorder::reply(200, r#"[{"id":"pro","concurrencyLimit":1000}]"#),
                path if path.starts_with("/api/organization/") => recorder::reply(200,
                    r#"{"plan":{"planId":"pro","entitlements":"active","perBoxLimits":{"maxCpuPerBox":255,"maxMemoryPerBox":1024,"maxDiskPerBox":1024}}}"#),
                "/internal/billing-states" => recorder::reply(200, "[]"),
                "/internal/usage-events" | "/internal/allocation-snapshot" => recorder::reply(200, "{}"),
                _ => recorder::reply(404, "{}"),
            }
        }).await;
    let commerce = Commerce::new(
        &format!("{}/api", plans.url),
        &plans.url,
        Arc::new(|| Ok("local-test".into())),
        Default::default(),
    )?;
    Ok((plans, commerce))
}

pub(super) fn verified_runner() -> Test<VerifiedRunner> {
    let mut executable = Default::default();
    cp_runner::registration::identify(&mut executable)?;
    let verified = VerifiedRunner {
        binary_digest: executable.binary_digest,
        project_id: "test-project".into(),
        zone: "local-a".into(),
        vm_instance_id: (Uuid::new_v4().as_u64_pair().0).to_string(),
        data_disk_ref: format!("disks/{}", Uuid::new_v4()),
        drain_plan_id: None,
        control: ControlState {
            control_version: 1,
            ..Default::default()
        },
    };
    Ok(verified)
}

pub(super) fn inventory(
    org: String,
    verified: VerifiedRunner,
    environment: &str,
    rpc: SocketAddr,
    physical: Resources,
) -> Arc<Inventory> {
    let id = verified.runner_id(environment);
    Arc::new(Inventory {
        executor: None,
        org,
        other: Uuid::new_v4().to_string(),
        runner: RegisterRunnerRequest {
            runner_id: id,
            disk_identity: Uuid::new_v4().to_string(),
            identity_proof: Uuid::new_v4().as_bytes().to_vec(),
            rpc_addr: rpc.to_string(),
            physical: Some(physical),
            image_digest: format!("sha256:{}", "b".repeat(64)),
            capabilities: vec!["image".into()],
            protocol_version: "dispatch-v1".into(),
            runtime_version: env!("CARGO_PKG_VERSION").into(),
            ..Default::default()
        },
        verified,
    })
}
