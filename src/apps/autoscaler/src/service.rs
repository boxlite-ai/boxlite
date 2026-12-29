//! Process lifetime and read-only standby loop. Renewal is independent of all
//! slow I/O. A term is published to writers only after PostgreSQL handoff.
use crate::{
    Result, admin,
    gcp::{Cloud, Config},
    leader_election::{Election, Grant, RENEW},
    plan_store::Store,
    reconcile::{Controller, Verifier},
    runtime::{elect, health},
    valkey_source::{Pods, Source},
};
use cp_common::{
    config::{Validate, load},
    error::{Error, Kind},
    shutdown::Shutdown,
    telemetry::{Service, Telemetry},
};
use cp_contracts::config::PoolConfig;
use cp_database::Database;
use cp_valkey::Valkey;
use std::{
    env,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    net::TcpListener,
    sync::watch,
    time::{MissedTickBehavior, interval, timeout},
};

#[derive(serde::Deserialize, Debug, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub pool: PoolConfig,
    pub gcp: Config,
    pub mode: String,
    pub reserve_ratio: f64,
    #[serde(default)]
    pub test_scale_in: bool,
    pub slices: Vec<String>,
}

impl Validate for Settings {
    fn validate(&self) -> std::result::Result<(), Error> {
        let bad = || {
            Error::new(
                Kind::Permanent,
                "invalid or mismatched next-pool configuration",
            )
        };
        self.pool.validate().map_err(|_| bad())?;
        self.gcp.validate().map_err(|_| bad())?;
        let region = &self.pool.regions[0];
        if std::env::var_os("CP_ULTRA_NATIVE_DELIVERY").is_some()
            && (!self.gcp.native_delivery_shape()
                || self.mode == "auto"
                || self.pool.max_instances > 4
                || region.max_instances > 4)
        {
            return Err(bad());
        }
        if (self.test_scale_in && (self.gcp.environment != "ultra" || !self.gcp.is_mock_pool()))
            || self.gcp.region != region.region_id
            || self.pool.config_version != self.gcp.config_version
            || !matches!(
                self.gcp.environment.as_str(),
                "dev" | "stage" | "prod" | "local" | "ultra"
            )
            || (self.gcp.is_mock_pool()
                && self.pool.max_instances.min(region.max_instances)
                    > cp_contracts::config::ULTRA_MOCK_MAX_INSTANCES)
            || !matches!(self.mode.as_str(), "observe" | "scale_out" | "auto")
            || self.slices.is_empty()
            || self.slices.len() > 256
            || self
                .slices
                .iter()
                .any(|s| s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()))
            || self
                .slices
                .iter()
                .collect::<std::collections::HashSet<_>>()
                .len()
                != self.slices.len()
            || !(0.0..0.4).contains(&self.reserve_ratio)
            || self.reserve_ratio == 0.0
            || self.gcp.machines.iter().any(|m| {
                !region.machine_types.contains(&m.machine) || !region.zones.contains(&m.zone)
            })
            || region
                .machine_types
                .iter()
                .any(|name| !self.gcp.machines.iter().any(|m| m.machine == *name))
        {
            return Err(bad());
        }
        Ok(())
    }
}

impl Settings {
    /// Build a fresh decision engine on every new revision. No time spent
    /// under a shorter window is credited to a subsequent longer one.
    pub fn policy(&self) -> Result<crate::policy::Engine> {
        self.validate()?;
        crate::policy::Engine::configured(self.reserve_ratio, self.scale_in())
    }

    pub(crate) fn scale_in(&self) -> crate::observations::ScaleIn {
        use crate::observations::ScaleIn;
        if self.test_scale_in && self.gcp.environment == "ultra" && self.gcp.is_mock_pool() {
            ScaleIn::ULTRA_FAST
        } else {
            ScaleIn::STANDARD
        }
    }

    fn successor(&self, old: &Self) -> Result<()> {
        self.pool.accept_after(&old.pool)?;
        if self.gcp.environment != old.gcp.environment
            || self.gcp.pool_id != old.gcp.pool_id
            || self.gcp.is_mock_pool() != old.gcp.is_mock_pool()
            || self.gcp.project != old.gcp.project
            || self.gcp.endpoints != old.gcp.endpoints
            || (self != old && self.pool.config_version <= old.pool.config_version)
        {
            return Err("immutable identity or revision conflict".into());
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(crate) struct Runtime {
    pub settings: Settings,
    pub cloud: Cloud,
    pub store: Store,
    pub pods: Arc<Pods>,
    pub cache: Arc<Valkey>,
    pub api: cp_http::Client,
    pub telemetry: Telemetry,
}
impl Runtime {
    pub fn source(&self) -> Source<'_> {
        Source {
            cache: &self.cache,
            env: &self.store.env,
            region: &self.store.region,
            project: &self.settings.gcp.project,
        }
    }
}

pub(crate) fn now() -> u64 {
    chrono::Utc::now().timestamp_millis().max(0) as u64
}

async fn watch_pool(
    path: &str,
    current: watch::Sender<Runtime>,
    leader: watch::Receiver<Option<Grant>>,
    stop: Shutdown,
    version: Arc<AtomicU64>,
) -> Result<()> {
    let mut timer = interval(RENEW);
    timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut controller = Controller::default();
    loop {
        tokio::select! {_=stop.cancelled()=>return Ok(()),_=timer.tick()=>{}}
        let result: Result<()> = async {
            let mut runtime = current.borrow().clone();
            let proposed: Settings = load(path).await?;
            proposed.successor(&runtime.settings)?;
            if proposed != runtime.settings {
                runtime.cloud = Cloud::workload(proposed.gcp.clone())?;
                runtime.settings = proposed;
            }
            let grant = leader.borrow().clone();
            let sample = controller.observe(&runtime).await?;
            if runtime.settings != current.borrow().settings {
                current.send_replace(runtime.clone());
            }
            version.store(runtime.settings.pool.config_version, Ordering::Release);
            stop.health().set_ready(true);
            let _permit = stop.try_enter()?;
            controller.step(&runtime, grant.as_ref(), sample).await
        }
        .await;
        if let Err(error) = result {
            // Avoid printing SQL, tokens or response bodies from source errors.
            eprintln!(
                "scaler reconciliation deferred: {}",
                error
                    .downcast_ref::<cp_common::error::Error>()
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "inspect dependencies, inventory and plan revisions".into())
            );
            stop.health().set_ready(false);
        }
    }
}

fn required(key: &str) -> Result<String> {
    env::var(key)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| format!("{key} required").into())
}

pub async fn run() -> Result<()> {
    let path = required("CP_SCALER_CONFIG")?;
    let settings: Settings = load(&path).await?;
    let cfg = &settings.gcp;
    if cfg.environment != required("CP_ENV")? {
        return Err("explicit environment does not match config".into());
    }
    if cfg.environment == "ultra"
        && (required("CP_WORKLOAD_ACCOUNT")? != "autoscaler-next"
            || required("CP_RELEASE_CHANNEL")? != cfg.channel()
            || !matches!(
                required("CP_VALKEY_URL")?.as_str(),
                "redis://envoy.ultra.svc:6379" | "redis://envoy.ultra.internal:6379"
            )
            || cfg.is_mock_pool() && env::var_os("CP_API_CA_FILE").is_none())
    {
        return Err("unexpected ultra account, release channel, cache or CA".into());
    }
    let election = Election::in_cluster(&cfg.environment)?;
    let pods = Arc::new(Pods::in_cluster()?);
    let cloud = Cloud::workload(cfg.clone())?;
    let token = required("CP_API_TOKEN")?;
    let auth: cp_http::Credentials = Arc::new(move || Ok(token.clone()));
    let api = if cfg.environment == "ultra" && env::var_os("CP_API_CA_FILE").is_some() {
        let ca = tokio::fs::read(required("CP_API_CA_FILE")?).await?;
        cp_http::Client::authenticated_with_ca(&cfg.endpoints.api, Default::default(), auth, &ca)?
    } else {
        cp_http::Client::authenticated(&cfg.endpoints.api, Default::default(), auth)?
    };
    let listener = TcpListener::bind("0.0.0.0:8080").await?;
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let database_url = required("CP_DATABASE_URL")?;
    let db = Database::connect(&database_url, &Default::default()).await?;
    let issuer_config = cfg.clone();
    let store = Store::new(db.clone(), &cfg.environment, &cfg.region, &cfg.project)?;
    store.snapshot().await?;
    let cache = Arc::new(Valkey::connect(&required("CP_VALKEY_URL")?, &Default::default()).await?);
    let (telemetry, exporter) =
        Telemetry::init(Service::Autoscaler, &cfg.endpoints.otlp, 1000, 1024)?;
    let runtime = Runtime {
        settings,
        cloud,
        store: store.clone(),
        cache: cache.clone(),
        pods,
        api: api.clone(),
        telemetry,
    };
    let (current, rx) = watch::channel(runtime);
    let (tx, leader) = watch::channel(None);
    let stop = Shutdown::new(1);
    let version = Arc::new(AtomicU64::new(0));
    let mut worker = Box::pin(watch_pool(
        &path,
        current,
        leader.clone(),
        stop.clone(),
        version.clone(),
    ));
    let mut finished = false;
    let result = tokio::select! {
        _=term.recv()=>Ok(()),
        signal=tokio::signal::ctrl_c()=>signal.map_err(Into::into),
        _=elect(election,store.clone(),tx)=>Err("election stopped".into()),
        r=health(listener,stop.clone(),leader.clone(),version)=>r,
        r=admin::serve("0.0.0.0:8081".parse()?,store,leader.clone(),Verifier(rx))=>r,
        r=crate::certificate::serve(&issuer_config,&database_url)=>r,
        r=&mut worker=>{finished=true;r},
    };
    stop.cancel();
    if !finished {
        let _ = timeout(Duration::from_secs(15), &mut worker).await;
    }
    drop(worker);
    let (db_result, cache_result, api_result, export_result) = tokio::join!(
        db.close(),
        cache.close(),
        api.close(),
        exporter.shutdown(Duration::from_secs(5))
    );
    db_result?;
    cache_result?;
    api_result?;
    export_result?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validates_full_config_before_opening_clients() {
        let gcp: Config = serde_json::from_str(include_str!("../tests/fixtures/gcp.json")).unwrap();
        let mut pool = cp_contracts::samples::pool();
        pool.regions[0].machine_types = vec!["n4-standard-32".into(), "n4-standard-64".into()];
        pool.regions[0].zones.push("us-east5-b".into());
        let mut s = Settings {
            pool,
            gcp,
            mode: "observe".into(),
            reserve_ratio: 0.3,
            test_scale_in: false,
            slices: vec!["07".into()],
        };
        s.validate().unwrap();
        s.test_scale_in = true;
        assert!(s.validate().is_err());
        s.test_scale_in = false;
        let old = s.clone();
        s.mode = "auto".into();
        assert!(s.successor(&old).is_err());
        s.pool.config_version += 1;
        assert!(s.validate().is_err());
        s.gcp.config_version += 1;
        s.validate().unwrap();
        s.successor(&old).unwrap();
        s.slices = (0..16).map(|n| format!("{n:02}")).collect();
        let current = s.clone();
        s.successor(&current).unwrap();
        s.slices.reverse();
        s.validate().unwrap();
        assert!(s.successor(&current).is_err());
        s.pool.config_version += 1;
        s.gcp.config_version += 1;
        s.successor(&current).unwrap();
        s.gcp.environment = "stage".into();
        assert!(s.validate().is_err());
    }
}
