use std::time::Duration;

#[derive(Debug, Clone, Copy)]
pub struct Config {
    /// Test DNS for a private HTTPS origin. TLS still checks its service name.
    #[cfg(feature = "test-loopback")]
    pub loopback: Option<std::net::SocketAddr>,
    pub connect: Duration,
    pub request: Duration,
    pub idle: Duration,
    pub drain: Duration,
    pub max_in_flight: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            #[cfg(feature = "test-loopback")]
            loopback: None,
            connect: Duration::from_secs(3),
            request: Duration::from_secs(15),
            idle: Duration::from_secs(60),
            drain: Duration::from_secs(20),
            max_in_flight: 32,
        }
    }
}
