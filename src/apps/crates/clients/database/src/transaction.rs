use crate::{Database, Error};
use sqlx::{
    Postgres, Transaction,
    postgres::{PgArguments, PgDatabaseError, PgRow, PgSeverity},
    query::Query,
};
use std::time::Instant;
use tokio::time::timeout;

impl Database {
    fn trace_acquire(&self, start: Instant, ok: bool) {
        tracing::debug!(
            pool = "postgres",
            wait_us = start.elapsed().as_micros() as u64,
            connections = self.pool().size(),
            idle = self.pool().num_idle(),
            ok,
            "pool acquisition"
        );
    }

    pub async fn begin(&self) -> Result<Transaction<'static, Postgres>, Error> {
        let start = Instant::now();
        let tx = self.pool().begin().await;
        self.trace_acquire(start, tx.is_ok());
        tx.map_err(Error::Unavailable)
    }

    /// Run one write in PostgreSQL's implicit transaction. Only a complete
    /// response confirms the commit, even if RETURNING rows arrived earlier.
    pub async fn autocommit(
        &self,
        query: Query<'_, Postgres, PgArguments>,
    ) -> Result<Vec<PgRow>, Error> {
        let start = Instant::now();
        let lease = self.pool().acquire().await;
        self.trace_acquire(start, lease.is_ok());
        let mut conn = lease.map_err(Error::Unavailable)?;
        match timeout(self.config.statement_timeout, query.fetch_all(&mut *conn)).await {
            Ok(Ok(rows)) => Ok(rows),
            Ok(Err(e)) if rejected_statement(&e) => Err(Error::Rejected(e)),
            Ok(Err(e @ (sqlx::Error::Encode(_) | sqlx::Error::InvalidArgument(_)))) => {
                Err(Error::Unavailable(e))
            }
            Ok(Err(e)) => Err(Error::UnknownWrite(e)),
            Err(_) => {
                // Recovery must be able to borrow a connection even with a
                // single-slot pool and a peer that never finishes its reply.
                conn.close_on_drop();
                Err(Error::UnknownWrite(sqlx::Error::Io(
                    std::io::ErrorKind::TimedOut.into(),
                )))
            }
        }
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

// A connection failure or an explicit "statement completion unknown" can
// arrive as an ErrorResponse even when the write has already committed.
fn rejected_statement(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .and_then(|e| e.try_downcast_ref::<PgDatabaseError>())
        .is_some_and(|e| {
            e.severity() == PgSeverity::Error && !e.code().starts_with("08") && e.code() != "40003"
        })
}
