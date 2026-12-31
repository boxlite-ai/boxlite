use crate::{Config, Error};
use cp_common::telemetry::client::ClientMetrics;
use sqlx::{
    ConnectOptions, PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use std::fmt;
use tokio::time::timeout;

#[derive(Clone)]
pub struct Database {
    pub(super) metrics: ClientMetrics,
    pool: PgPool,
    pub(super) config: Config,
}

impl fmt::Debug for Database {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Database")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl Database {
    pub fn with_metrics(mut self, metrics: ClientMetrics) -> Self {
        self.metrics = metrics;
        self
    }

    pub async fn connect(url: &str, config: &Config) -> Result<Self, Error> {
        config.validate()?;
        let options = url
            .parse::<PgConnectOptions>()
            .map_err(|_| Error::InvalidConfig)?
            .disable_statement_logging()
            .options([(
                "statement_timeout",
                config.statement_timeout.as_millis().to_string(),
            )]);
        let pool = PgPoolOptions::new()
            .min_connections(config.min_connections)
            .max_connections(config.max_connections)
            .acquire_timeout(config.acquire_timeout)
            .connect_with(options)
            .await
            .map_err(Error::Unavailable)?;
        Ok(Self {
            metrics: ClientMetrics::default(),
            pool,
            config: *config,
        })
    }

    /// For parameterized queries. Keep the lease local to SQL work.
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    pub async fn close(&self) -> Result<(), Error> {
        timeout(self.config.close_timeout, self.pool.close())
            .await
            .map_err(|_| Error::DrainTimeout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn invalid_limits_fail_before_network_or_secret_logging() {
        let bad = Config {
            min_connections: 2,
            max_connections: 1,
            ..Config::default()
        };
        let e = Database::connect("postgres://name:secret@127.0.0.1/db", &bad)
            .await
            .unwrap_err();
        assert!(matches!(e, Error::InvalidConfig));
        assert!(!format!("{e:?}").contains("secret"));
    }
}
