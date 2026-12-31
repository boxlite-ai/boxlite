use crate::{Database, Error};
use cp_common::telemetry::client::{Call, CallResult, DatabaseCall};
use sqlx::{Postgres, Transaction};
use std::time::Instant;
use tokio::time::timeout;

impl Database {
    pub fn transaction_timer(&self, rows: usize) -> Call<'_> {
        self.metrics.database(DatabaseCall::Transaction(rows))
    }

    pub async fn begin(&self) -> Result<Transaction<'static, Postgres>, Error> {
        let start = Instant::now();
        let call = self.metrics.database(DatabaseCall::Begin);
        let tx = self.pool().begin().await;
        call.finish(match &tx {
            Ok(_) => CallResult::Ok,
            Err(sqlx::Error::PoolTimedOut) => CallResult::Timeout,
            Err(_) => CallResult::Error,
        });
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
