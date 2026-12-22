//! Process-owned SQLx pool. Callers own SQL, reconciliation and deciding when to borrow.

use std::fmt;

mod batch;
mod config;
mod pool;
mod transaction;

pub use batch::BatchPolicy;
pub use config::Config;
pub use pool::Database;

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
