use super::{Authority, Clients, gce::Pool};
use crate::{
    Boxes, Limits, Overcommit, RunnerLinks, Settings,
    store::{Cache, accounts::Accounts},
};
use cp_rpc::tls::{self, MutualTls};
use std::{io, net::SocketAddr, num::NonZeroU16, path::Path, sync::Arc, time::SystemTime};
use tokio_rustls::TlsAcceptor;
use uuid::Uuid;

pub(super) struct Config {
    pub pod: Uuid,
    pub db: String,
    pub cache: String,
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
            ..Default::default()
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
        let accounts = Accounts::new(
            clients.db.clone(),
            Cache::new(
                clients.cache.clone(),
                self.pool.env.clone(),
                self.pool.region.clone(),
                self.settings.ledger_epoch,
            )
            .map_err(io::Error::other)?,
        );
        let access = Arc::new(Authority {
            accounts,
            pool: self.pool,
            cloud: clients.cloud.clone(),
            #[cfg(test)]
            cloud_probe: self.cloud_probe,
        });
        let boxes = Boxes::new(
            self.settings,
            self.pod,
            clients.db.clone(),
            clients.cache.clone(),
            access,
            clients.commerce.clone(),
        )
        .map_err(io::Error::other)?;
        Ok((boxes, self.ingress))
    }
}
