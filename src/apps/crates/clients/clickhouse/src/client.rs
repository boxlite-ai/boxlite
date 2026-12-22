use crate::invalid;
use cp_common::{
    error::{Error, Kind},
    shutdown::Shutdown,
};
use reqwest::{Client as Pool, StatusCode, Url};
use serde::de::DeserializeOwned;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

/// Supply a cached username and password for each query, or None if unavailable.
pub type Credentials = Arc<dyn Fn() -> Option<(String, String)> + Send + Sync>;

#[derive(Clone)]
pub struct Client {
    origin: Url,
    database: String,
    credentials: Credentials,
    pool: Arc<Mutex<Option<Pool>>>,
    gate: Shutdown,
    drain: Duration,
    max_bytes: usize,
}

fn network(error: reqwest::Error) -> Error {
    Error::new(Kind::RetryableRead, "ClickHouse transport").with_source(error.without_url())
}

impl Client {
    pub fn new(
        endpoint: &str,
        database: &str,
        config: cp_http::Config,
        max_bytes: usize,
        credentials: Credentials,
    ) -> Result<Self, Error> {
        let origin = crate::config::validate(endpoint, database, config, max_bytes)?;
        let pool = Pool::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(config.connect)
            .timeout(config.request)
            .pool_idle_timeout(config.idle)
            .pool_max_idle_per_host(config.max_in_flight)
            .build()
            .map_err(|_| invalid("build ClickHouse client"))?;
        let gate = Shutdown::new(config.max_in_flight);
        gate.health().set_ready(true);
        Ok(Self {
            origin,
            database: database.into(),
            credentials,
            pool: Arc::new(Mutex::new(Some(pool))),
            gate,
            drain: config.drain,
            max_bytes,
        })
    }

    pub(crate) async fn select<T: DeserializeOwned>(
        &self,
        sql: &'static str,
        params: &[(&str, &str)],
        limit: u32,
    ) -> Result<Vec<T>, Error> {
        if !(1..=10_000).contains(&limit) {
            return Err(invalid("invalid ClickHouse row limit"));
        }
        let _lease = self.gate.try_enter()?;
        let pool = self
            .pool
            .lock()
            .map_err(|_| invalid("ClickHouse unavailable"))?
            .clone()
            .ok_or_else(|| invalid("ClickHouse closed"))?;
        let (user, password) = (self.credentials)()
            .filter(|(user, pwd)| !user.is_empty() && !pwd.is_empty() && !user.contains(':'))
            .ok_or_else(|| Error::new(Kind::Rejected, "ClickHouse credentials unavailable"))?;
        let mut response = pool
            .get(self.origin.clone())
            .basic_auth(user, Some(password))
            .query(&[
                ("database", self.database.as_str()),
                ("query", sql),
                ("wait_end_of_query", "1"),
                ("param_rows", &limit.to_string()),
            ])
            .query(params)
            .send()
            .await
            .map_err(network)?;
        let status = response.status();
        if status != StatusCode::OK {
            let kind = match status {
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Kind::Rejected,
                StatusCode::TOO_MANY_REQUESTS | StatusCode::REQUEST_TIMEOUT => Kind::RetryableRead,
                s if s.is_server_error() => Kind::RetryableRead,
                _ => Kind::Permanent,
            };
            return Err(Error::new(kind, "ClickHouse rejected query"));
        }
        let mut data = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(network)? {
            if chunk.len() > self.max_bytes - data.len() {
                return Err(invalid("ClickHouse response too large"));
            }
            data.extend_from_slice(&chunk);
        }
        let mut rows = Vec::new();
        for line in data.split(|byte| *byte == b'\n').filter(|s| !s.is_empty()) {
            if rows.len() >= limit as usize {
                return Err(invalid("ClickHouse row limit exceeded"));
            }
            rows.push(
                serde_json::from_slice(line)
                    .map_err(|_| invalid("invalid ClickHouse JSONEachRow"))?,
            );
        }
        Ok(rows)
    }

    /// Stop admission across clones before releasing pooled idle connections.
    pub async fn close(&self) -> Result<(), Error> {
        let drained = self.gate.drain(self.drain).await;
        self.pool
            .lock()
            .map_err(|_| invalid("ClickHouse unavailable"))?
            .take();
        drained.map_err(|_| Error::new(Kind::RetryableRead, "ClickHouse drain timed out"))
    }
}
