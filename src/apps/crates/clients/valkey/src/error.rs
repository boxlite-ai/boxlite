use std::fmt;

#[derive(thiserror::Error)]
pub enum Error {
    #[error("invalid Valkey pool settings")]
    InvalidConfig,
    #[error("pipeline has an invalid command, size or effect")]
    InvalidCommand,
    #[error("Lua keys must share a slot")]
    CrossSlot,
    #[error("Valkey pool closed")]
    Closed,
    #[error("Valkey pipeline capacity unavailable before send")]
    Busy,
    #[error("Valkey connection unavailable")]
    Connect(#[source] redis::RedisError),
    #[error("Valkey read interrupted")]
    RetryRead(#[source] redis::RedisError),
    #[error("Valkey write outcome unknown, reconcile before retry")]
    UnknownWrite(#[source] redis::RedisError),
    #[error("Valkey connection drain timed out")]
    DrainTimeout,
}
impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

pub(super) fn timed_out() -> redis::RedisError {
    std::io::Error::from(std::io::ErrorKind::TimedOut).into()
}
