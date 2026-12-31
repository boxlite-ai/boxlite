use super::{Authority, Clients, gce::Pool};
use crate::{Boxes, Limits, Overcommit, RunnerLinks, Settings, store::accounts::Accounts};
use cp_rpc::tls::{self, MutualTls};
use std::{
    io,
    net::SocketAddr,
    num::NonZeroU16,
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime},
};
use tokio_rustls::TlsAcceptor;
use uuid::Uuid;

pub(super) struct Config {
    pub pod: Uuid,
    pub db: String,
    pub cache: String,
    pub database_pool: cp_database::Config,
    pub valkey_pool: cp_valkey::Config,
    pub public: String,
    pub internal: String,
    pub token: String,
    pub pool: Pool,
    pub settings: Settings,
    pub ingress: Ingress,
    #[cfg(test)]
    pub cloud_probe: Option<super::tests::CloudProbe>,
}

pub struct Ingress {
    pub https: SocketAddr,
    pub reports: SocketAddr,
    pub probes: SocketAddr,
    pub otlp: String,
    pub acceptor: TlsAcceptor,
    pub expires: SystemTime,
    pub limits: Limits,
}

fn invalid(name: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, format!("invalid {name}"))
}

// The connection budget belongs to one native API process. Other services
// use the same clients with independent budgets.
pub(super) fn pools(
    environment: &str,
    env: &impl Fn(&str) -> Option<String>,
) -> io::Result<(cp_database::Config, cp_valkey::Config)> {
    let mut db = cp_database::Config::default();
    let mut cache = cp_valkey::Config::default();
    if environment == "ultra" {
        let limit = |key: &str, maximum: u32| match env(key) {
            None => Ok(maximum),
            Some(value) => value
                .parse::<u32>()
                .ok()
                .filter(|v| (1..=maximum).contains(v))
                .ok_or_else(|| invalid(key)),
        };
        db.min_connections = limit("CP_API_PG_MIN_CONNECTIONS", 8)?;
        db.max_connections = limit("CP_API_PG_MAX_CONNECTIONS", 16)?;
        if db.min_connections > db.max_connections {
            return Err(invalid("CP_API_PG_MIN_CONNECTIONS"));
        }
        cache.connections = limit("CP_API_VALKEY_CONNECTIONS", 4)? as usize;
        cache.pipelines_per_connection = limit("CP_API_VALKEY_PIPELINES_PER_CONNECTION", 32)?;
    }
    Ok((db, cache))
}

impl Config {
    pub fn read(dir: &Path, env: impl Fn(&str) -> Option<String>) -> io::Result<Self> {
        let required = |name: &str| {
            env(name)
                .filter(|v| !v.is_empty() && v.trim() == v)
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, format!("{name} required"))
                })
        };
        let port = |name: &str| {
            required(name)?
                .parse::<NonZeroU16>()
                .map_err(|_| invalid(name))
        };
        let bps = |name: &str| {
            required(name)?
                .parse::<u32>()
                .ok()
                .filter(|v| *v > 0)
                .ok_or_else(|| invalid(name))
        };
        let environment = required("CP_ENV")?;
        if !matches!(environment.as_str(), "ultra" | "dev" | "stage" | "prod") {
            return Err(invalid("CP_ENV"));
        }
        let (database_pool, valkey_pool) = pools(&environment, &env)?;
        let region = required("CP_REGION")?;
        let project = required("CP_GCP_PROJECT")?;
        let valid = |s: &str| {
            s.bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        };
        if !valid(&region)
            || !region.ends_with(|c: char| c.is_ascii_digit())
            || !valid(&project)
            || !(6..=30).contains(&project.len())
            || !project.starts_with(|c: char| c.is_ascii_lowercase())
            || project.ends_with('-')
        {
            return Err(invalid("GCE scope"));
        }
        let pod = Uuid::parse_str(&required("POD_UID")?)
            .ok()
            .filter(|id| !id.is_nil())
            .ok_or_else(|| invalid("POD_UID"))?;
        let reports = port("CP_NATIVE_DISPATCH_PORT")?.get();
        let runner_port = port("CP_RUNNER_RPC_PORT")?;
        if reports < 1024 || matches!(reports, 8080 | 8443) {
            return Err(invalid("CP_NATIVE_DISPATCH_PORT"));
        }
        let ledger_epoch = required("CP_LEDGER_EPOCH")?
            .parse()
            .ok()
            .filter(|v| (1..=cp_contracts::types::MAX_LUA).contains(v))
            .ok_or_else(|| invalid("CP_LEDGER_EPOCH"))?;
        let overcommit = Overcommit {
            cpu_bps: bps("CP_CPU_BPS")?,
            memory_bps: bps("CP_MEMORY_BPS")?,
        };
        let defaults = Settings::default();
        let capacity_poll_interval = match env("CP_CAPACITY_POLL_INTERVAL_MS") {
            None => defaults.capacity_poll_interval,
            Some(value) => value
                .parse::<u64>()
                .ok()
                .filter(|ms| *ms > 0)
                .map(Duration::from_millis)
                .filter(|duration| tokio::time::Instant::now().checked_add(*duration).is_some())
                .ok_or_else(|| invalid("CP_CAPACITY_POLL_INTERVAL_MS"))?,
        };
        let caps: Vec<String> = serde_json::from_str(&required("CP_REQUIRED_CAPABILITIES")?)
            .map_err(|_| invalid("CP_REQUIRED_CAPABILITIES"))?;
        if caps.iter().any(|cap| cap.is_empty() || cap.trim() != cap) {
            return Err(invalid("CP_REQUIRED_CAPABILITIES"));
        }
        let db = required("CP_DATABASE_URL")?;
        let cache = required("CP_VALKEY_URL")?;
        let public = required("CP_COMMERCE_PUBLIC_URL")?;
        let internal = required("CP_COMMERCE_INTERNAL_URL")?;
        let token = required("CP_COMMERCE_TOKEN")?;
        if !token.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(invalid("CP_COMMERCE_TOKEN"));
        }
        let otlp = required("OTEL_EXPORTER_OTLP_ENDPOINT")?;
        let name = format!("api.{environment}.internal");
        let (acceptor, expires) = tls::https(dir, &name)?;
        let tls = MutualTls::load(dir, &name)?;
        let expires = expires.min(tls.expires_at());
        let settings = Settings {
            region: region.clone(),
            environment: environment.clone(),
            links: RunnerLinks::Private { tls, runner_port },
            required_capabilities: caps,
            overcommit,
            ledger_epoch,
            capacity_poll_interval,
            ..defaults
        };
        // An admitted request may need its entire HTTP budget, including
        // the time to persist and return a Runner result.
        let mut limits = Limits::default();
        limits.drain = limits.timeout;
        let bind = |port| SocketAddr::from(([0, 0, 0, 0], port));
        Ok(Self {
            pod,
            db,
            cache,
            database_pool,
            valkey_pool,
            public,
            internal,
            token,
            pool: Pool {
                env: environment,
                region,
                project,
                runner_port: runner_port.get(),
            },
            settings,
            #[cfg(test)]
            cloud_probe: None,
            ingress: Ingress {
                https: bind(8443),
                reports: bind(reports),
                probes: bind(8080),
                otlp,
                acceptor,
                expires,
                limits,
            },
        })
    }

    pub fn cloud(&self) -> io::Result<super::gce::Cloud> {
        #[cfg(test)]
        if let Some(probe) = &self.cloud_probe {
            return super::gce::Cloud::loopback(probe.port);
        }
        super::gce::Cloud::new(self.settings.rpc.timeout)
    }

    pub fn boxes(self, clients: &Clients) -> io::Result<(Boxes, Ingress)> {
        let boxes = Boxes::with_access(
            self.settings,
            self.pod,
            clients.db.clone(),
            clients.cache.clone(),
            |cache| {
                Arc::new(Authority {
                    accounts: Accounts::new(clients.db.clone(), cache),
                    pool: self.pool,
                    cloud: clients.cloud.clone(),
                    #[cfg(test)]
                    cloud_probe: self.cloud_probe,
                })
            },
            clients.commerce.clone(),
        )
        .map_err(io::Error::other)?;
        Ok((boxes, self.ingress))
    }
}
