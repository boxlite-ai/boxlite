use crate::Error;
use std::time::Duration;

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

impl Config {
    pub(super) fn validate(&self) -> Result<(), Error> {
        if self.max_connections == 0
            || self.min_connections > self.max_connections
            || self.acquire_timeout.is_zero()
            || self.close_timeout.is_zero()
            || !(1..=i32::MAX as u128).contains(&self.statement_timeout.as_millis())
        {
            return Err(Error::InvalidConfig);
        }
        Ok(())
    }
}
