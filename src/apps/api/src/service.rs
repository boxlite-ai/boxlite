//! Native API bootstrap. Each process owns one set of outbound pools.
mod config;
pub(crate) mod gce;
mod listeners;
mod probes;
#[cfg(test)]
mod tests;

use config::Config;
pub use config::Ingress;
pub use listeners::Listeners;
use std::{io, path::Path, sync::Arc};

use crate::{
    Access, Action, ApiError, DrainChange, Identity, ResultOf, RetirementChecks, VerifiedRunner,
    commerce::{Commerce, PerBoxLimits},
    store::accounts::Accounts,
};
use cp_common::telemetry::{Service, Telemetry};
use cp_contracts::{
    dispatch::RegisterRunnerRequest,
    redis::native::{RunnerInfo, RunnerSnapshot},
};
use cp_database::Database;
use cp_valkey::Valkey;

struct Clients {
    db: Database,
    cache: Arc<Valkey>,
    commerce: Commerce,
    cloud: Arc<gce::Cloud>,
}

impl Clients {
    async fn connect(cfg: &Config) -> io::Result<Self> {
        let cloud = Arc::new(cfg.cloud()?);
        #[cfg(test)]
        if let Some(probe) = &cfg.cloud_probe {
            probe.created.send(Arc::downgrade(&cloud)).unwrap();
        }
        let token = cfg.token.clone();
        let commerce = Commerce::new(
            &cfg.public,
            &cfg.internal,
            Arc::new(move || Ok(token.clone())),
            Default::default(),
        )
        .map_err(|_| io::Error::other("invalid Commerce configuration"))?;
        let db = Database::connect(&cfg.db, &cfg.database_pool)
            .await
            .map_err(|_| io::Error::other("database unavailable"))?;
        let cache = match Valkey::connect(&cfg.cache, &cfg.valkey_pool).await {
            Ok(cache) => Arc::new(cache),
            Err(_) => {
                let _ = db.close().await;
                return Err(io::Error::other("Valkey unavailable"));
            }
        };
        tracing::info!(
            tokio_workers = tokio::runtime::Handle::current().metrics().num_workers(),
            pg_min = cfg.database_pool.min_connections,
            pg_max = cfg.database_pool.max_connections,
            valkey_connections = cfg.valkey_pool.connections,
            pipelines_per_connection = cfg.valkey_pool.pipelines_per_connection,
            "API connection pools ready"
        );
        Ok(Self {
            db,
            cache,
            commerce,
            cloud,
        })
    }

    async fn shutdown(self) -> io::Result<()> {
        let (billing, cache, database) =
            tokio::join!(self.commerce.close(), self.cache.close(), self.db.close());
        billing.map_err(|_| io::Error::other("Commerce shutdown failed"))?;
        cache.map_err(|_| io::Error::other("Valkey shutdown failed"))?;
        database.map_err(io::Error::other)
    }
}

pub async fn run() -> io::Result<()> {
    let cfg = Config::read(Path::new("/etc/boxlite/tls"), |name| {
        std::env::var(name).ok()
    })?;
    let (telemetry, exporter) =
        Telemetry::init(Service::Api, &cfg.ingress.otlp, 1000, 1024).map_err(io::Error::other)?;
    let result = serve(cfg, telemetry.clone()).await;
    let flushed = exporter.shutdown(std::time::Duration::from_secs(3)).await;
    let stats = telemetry.stats();
    if flushed.is_err() || stats.failed_exports != 0 || stats.dropped != 0 {
        tracing::warn!(?stats, "API telemetry incomplete");
    }
    result
}

async fn serve(cfg: Config, telemetry: Telemetry) -> io::Result<()> {
    let clients = Clients::connect(&cfg).await?;
    let (boxes, ingress) = match cfg.boxes(&clients) {
        Ok(ready) => ready,
        Err(error) => {
            clients.shutdown().await?;
            return Err(error);
        }
    };
    let finish = async {
        boxes.shutdown().await;
        clients.shutdown().await
    };
    match Listeners::bind_with_telemetry(&boxes, ingress, Some(telemetry)).await {
        Ok(listeners) => listeners.run(finish).await,
        Err(error) => {
            finish.await?;
            Err(error)
        }
    }
}

struct Authority {
    accounts: Accounts,
    pool: gce::Pool,
    cloud: Arc<gce::Cloud>,
    #[cfg(test)]
    cloud_probe: Option<tests::CloudProbe>,
}

#[async_trait::async_trait]
impl Access for Authority {
    async fn box_credential(&self, bearer: &str, _: bool) -> ResultOf<crate::BoxCredential> {
        Ok(crate::BoxCredential::api_key(bearer))
    }

    async fn authenticate(&self, bearer: &str) -> ResultOf<Identity> {
        self.accounts.authenticate(bearer).await
    }

    fn authorize(&self, who: &Identity, action: Action) -> ResultOf<()> {
        Accounts::authorize(who, action)
    }

    async fn box_limits(&self, org_id: &str) -> ResultOf<PerBoxLimits> {
        self.accounts.limits(org_id).await
    }

    async fn verify_runner(
        &self,
        registration: &RegisterRunnerRequest,
    ) -> ResultOf<VerifiedRunner> {
        #[cfg(test)]
        if let Some(probe) = &self.cloud_probe {
            probe.inspected.send(Arc::downgrade(&self.cloud)).unwrap();
        }
        let result = async {
            let vm = self
                .cloud
                .inspect(&self.pool, registration)
                .await
                .map_err(gce::credentials_error)?;
            self.accounts
                .cache
                .verify(&self.accounts.db, &self.pool, vm, registration)
                .await
        }
        .await;
        if let Err(error) = &result {
            tracing::warn!(
                code = error.code,
                "Runner registration could not be verified"
            );
        }
        result
    }

    // This entry has no administrative drain or deletion authority.
    async fn runner_authority(
        &self,
        _: &str,
        _: &str,
        _: &[u8],
    ) -> ResultOf<crate::RunnerAuthority> {
        Err(ApiError::new(403, "plan_forbidden"))
    }

    async fn removal_checks(
        &self,
        _: &crate::RunnerAuthority,
        _: &crate::Deletion,
    ) -> ResultOf<crate::RemovalChecks> {
        Err(ApiError::new(403, "plan_forbidden"))
    }

    fn authorize_drain(&self, _: &DrainChange) -> ResultOf<()> {
        Err(ApiError::new(403, "plan_forbidden"))
    }

    fn verify_retirement(
        &self,
        _: &DrainChange,
        _: &RunnerInfo,
        _: &RunnerSnapshot,
    ) -> ResultOf<RetirementChecks> {
        Err(ApiError::new(403, "plan_forbidden"))
    }
}
