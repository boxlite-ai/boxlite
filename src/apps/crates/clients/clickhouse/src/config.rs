use crate::invalid;
use cp_common::error::Error;
use reqwest::Url;
use std::time::Duration;

pub(crate) fn validate(
    endpoint: &str,
    database: &str,
    config: cp_http::Config,
    max_bytes: usize,
) -> Result<Url, Error> {
    let origin = Url::parse(endpoint).map_err(|_| invalid("invalid ClickHouse endpoint"))?;
    let loopback = matches!(origin.host_str(), Some("127.0.0.1" | "[::1]"));
    if !(origin.scheme() == "https" || (origin.scheme() == "http" && loopback))
        || !origin.username().is_empty()
        || origin.password().is_some()
        || origin.query().is_some()
        || origin.fragment().is_some()
        || database.is_empty()
        || database.len() > 128
        || !database
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        || config.max_in_flight == 0
        || max_bytes == 0
        || [config.connect, config.request, config.idle, config.drain]
            .iter()
            .any(Duration::is_zero)
    {
        return Err(invalid("invalid ClickHouse configuration"));
    }
    Ok(origin)
}
