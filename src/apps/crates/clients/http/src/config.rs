use std::time::Duration;

#[derive(Debug, Clone, Copy)]
pub struct Config {
    pub connect: Duration,
    pub request: Duration,
    pub idle: Duration,
    pub drain: Duration,
    pub max_in_flight: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(3),
            request: Duration::from_secs(15),
            idle: Duration::from_secs(60),
            drain: Duration::from_secs(20),
            max_in_flight: 32,
        }
    }
}
