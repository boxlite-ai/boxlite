//! Bounded, multiplexed tarpc connections. Callers own write reconciliation.
mod connection;
mod dispatch;
pub use dispatch::{DispatchClient, ExecLink};
mod operations;
mod server;
pub mod tls;
mod transport;

pub use connection::{Connection, Pool};
pub use server::{Server, Upgrade};
use std::{io, time::Duration};

#[derive(Debug, Clone)]
pub struct Config {
    pub metrics: cp_common::telemetry::client::ClientMetrics,
    pub connections: usize,
    pub in_flight: usize,
    pub pending_items: usize,
    pub frame_bytes: usize,
    pub timeout: Duration,
    pub result_timeout: Duration,
    pub idle: Duration,
    pub reconnect: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            metrics: Default::default(),
            connections: 2500,
            in_flight: 64,
            pending_items: 4096,
            frame_bytes: 8 * 1024 * 1024,
            timeout: Duration::from_secs(5),
            result_timeout: Duration::from_secs(30),
            idle: Duration::from_secs(120),
            reconnect: Duration::from_millis(100),
        }
    }
}

impl Config {
    fn validate(&self) -> io::Result<()> {
        if self.connections == 0
            || !(3..=tokio::sync::Semaphore::MAX_PERMITS).contains(&self.in_flight)
            || self.pending_items == 0
            || !(1..=u32::MAX as usize).contains(&self.frame_bytes)
            || [self.timeout, self.result_timeout, self.idle, self.reconnect]
                .iter()
                .any(|d| d.is_zero() || d.as_secs() > 86400)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid RPC limits",
            ));
        }
        Ok(())
    }
}
