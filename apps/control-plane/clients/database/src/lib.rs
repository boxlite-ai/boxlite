//! Process-owned SQLx pool. Callers own SQL, reconciliation and deciding when to borrow.
use sqlx::{
    ConnectOptions, PgPool, Postgres, Transaction,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use std::{
    fmt,
    time::{Duration, Instant},
};
use tokio::{sync::mpsc::Receiver, time::timeout};

#[derive(Debug, Clone, Copy)]
pub struct Config {
    pub min_connections: u32,
    pub max_connections: u32,
    pub acquire_timeout: Duration,
    pub statement_timeout: Duration,
    pub close_timeout: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            min_connections: 1,
            max_connections: 4,
            acquire_timeout: Duration::from_secs(2),
            statement_timeout: Duration::from_secs(5),
            close_timeout: Duration::from_secs(10),
        }
    }
}

#[derive(thiserror::Error)]
pub enum Error {
    #[error("invalid PostgreSQL pool settings")]
    InvalidConfig,
    #[error("PostgreSQL connection unavailable before write")]
    Unavailable(#[source] sqlx::Error),
    #[error("PostgreSQL rejected commit")]
    Rejected(#[source] sqlx::Error),
    #[error("commit outcome unknown, reconcile against primary")]
    UnknownWrite(#[source] sqlx::Error),
    #[error("PostgreSQL pool drain timed out")]
    DrainTimeout,
}

// Driver diagnostics can contain tenant input. Only expose them by explicit source access.
impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

#[derive(Clone)]
pub struct Database {
    pool: PgPool,
    config: Config,
}

impl fmt::Debug for Database {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Database")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl Database {
    pub async fn connect(url: &str, config: &Config) -> Result<Self, Error> {
        if config.max_connections == 0
            || config.min_connections > config.max_connections
            || config.acquire_timeout.is_zero()
            || config.close_timeout.is_zero()
            || !(1..=i32::MAX as u128).contains(&config.statement_timeout.as_millis())
        {
            return Err(Error::InvalidConfig);
        }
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
            pool,
            config: *config,
        })
    }

    /// For parameterized queries. Keep the lease local to SQL work.
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    pub async fn begin(&self) -> Result<Transaction<'static, Postgres>, Error> {
        let start = Instant::now();
        let tx = self.pool.begin().await;
        tracing::debug!(
            pool = "postgres",
            wait_us = start.elapsed().as_micros() as u64,
            connections = self.pool.size(),
            idle = self.pool.num_idle(),
            ok = tx.is_ok(),
            "pool acquisition"
        );
        tx.map_err(Error::Unavailable)
    }

    /// No retry. A lost acknowledgment can follow a durable commit.
    pub async fn commit(&self, tx: Transaction<'_, Postgres>) -> Result<(), Error> {
        let result = timeout(self.config.statement_timeout, tx.commit()).await;
        match result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e))
                if e.as_database_error().is_some_and(|d| {
                    d.code().is_some_and(|c| {
                        c.starts_with("23") || matches!(c.as_ref(), "40001" | "40P01")
                    })
                }) =>
            {
                Err(Error::Rejected(e))
            }
            Ok(Err(e)) => Err(Error::UnknownWrite(e)),
            Err(_) => Err(Error::UnknownWrite(sqlx::Error::Io(
                std::io::ErrorKind::TimedOut.into(),
            ))),
        }
    }

    pub async fn close(&self) -> Result<(), Error> {
        timeout(self.config.close_timeout, self.pool.close())
            .await
            .map_err(|_| Error::DrainTimeout)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct BatchPolicy {
    pub max_rows: usize,
    pub max_wait: Duration,
}

impl Default for BatchPolicy {
    fn default() -> Self {
        Self {
            max_rows: 32,
            max_wait: Duration::from_millis(8),
        }
    }
}

impl BatchPolicy {
    /// Wait for one result before borrowing a connection, then drain ready items only.
    pub async fn next<T>(&self, queue: &mut Receiver<T>) -> Result<Option<Vec<T>>, Error> {
        if self.max_rows == 0 {
            return Err(Error::InvalidConfig);
        }
        let Some(first) = queue.recv().await else {
            return Ok(None);
        };
        let start = Instant::now();
        let mut rows = vec![first];
        while rows.len() < self.max_rows && start.elapsed() < self.max_wait {
            let Ok(row) = queue.try_recv() else { break };
            rows.push(row);
        }
        Ok(Some(rows))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn lone_row_has_no_batch_delay_and_backlog_is_bounded() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let policy = BatchPolicy {
            max_rows: 2,
            max_wait: Duration::from_secs(60),
        };
        tx.try_send(1).unwrap();
        assert_eq!(
            timeout(Duration::from_secs(1), policy.next(&mut rx))
                .await
                .unwrap()
                .unwrap(),
            Some(vec![1])
        );
        for x in 2..=4 {
            tx.try_send(x).unwrap();
        }
        drop(tx);
        assert_eq!(policy.next(&mut rx).await.unwrap(), Some(vec![2, 3]));
        assert_eq!(policy.next(&mut rx).await.unwrap(), Some(vec![4]));
        assert_eq!(policy.next(&mut rx).await.unwrap(), None);
    }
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
