use crate::{Database, Error};
use sqlx::{Postgres, Transaction};
use std::time::Instant;
use tokio::time::timeout;

impl Database {
    pub async fn begin(&self) -> Result<Transaction<'static, Postgres>, Error> {
        let start = Instant::now();
        let tx = self.pool().begin().await;
        tracing::debug!(
            pool = "postgres",
            wait_us = start.elapsed().as_micros() as u64,
            connections = self.pool().size(),
            idle = self.pool().num_idle(),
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
}
