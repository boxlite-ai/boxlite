use crate::Error;
use std::time::Duration;
use tokio::sync::Semaphore;

#[derive(Debug, Clone, Copy)]
pub struct Config {
    pub connections: usize,
    pub pipelines_per_connection: u32,
    pub max_commands: usize,
    pub acquire_timeout: Duration,
    pub connect_timeout: Duration,
    pub response_timeout: Duration,
    pub drain_timeout: Duration,
    pub rotate_interval: Duration,
    pub reconnect_retries: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            connections: 1,
            pipelines_per_connection: 8,
            max_commands: 256,
            acquire_timeout: Duration::from_secs(1),
            connect_timeout: Duration::from_secs(2),
            response_timeout: Duration::from_secs(2),
            drain_timeout: Duration::from_secs(10),
            rotate_interval: Duration::from_millis(250),
            reconnect_retries: 2,
        }
    }
}

impl Config {
    pub(super) fn validate(&self) -> Result<(), Error> {
        if self.connections == 0
            || self.max_commands == 0
            || self.pipelines_per_connection == 0
            || self.pipelines_per_connection as usize > Semaphore::MAX_PERMITS
            || self.acquire_timeout.is_zero()
            || self.connect_timeout.is_zero()
            || self.response_timeout.is_zero()
            || self.drain_timeout.is_zero()
        {
            return Err(Error::InvalidConfig);
        }
        Ok(())
    }
}
