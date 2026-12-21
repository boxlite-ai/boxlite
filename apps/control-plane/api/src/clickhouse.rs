//! Read-only access to the collector's tables for authorized operators.
//! SQL is private and fixed. Credentials never enter URLs or public error messages.
use cp_common::{
    error::{Error, Kind},
    shutdown::Shutdown,
};
use reqwest::{Client as Pool, StatusCode, Url};
use serde::{Deserialize, de::DeserializeOwned};
use std::{
    fmt,
    sync::{Arc, Mutex},
    time::Duration,
};

const LOGS: &str = "SELECT TraceId AS trace_id, SpanId AS span_id, ServiceName AS service,
    SeverityText AS severity, Body AS body FROM otel_logs
    WHERE TraceId={trace:String} ORDER BY Timestamp,SpanId LIMIT {rows:UInt32} FORMAT JSONEachRow";
const SPANS: &str = "SELECT TraceId AS trace_id, SpanId AS span_id, ParentSpanId AS parent_span_id,
    ServiceName AS service, SpanName AS name, toString(Duration) AS duration_ns FROM otel_traces
    WHERE TraceId={trace:String} ORDER BY Timestamp,SpanId LIMIT {rows:UInt32} FORMAT JSONEachRow";
const GAUGES:&str="SELECT ServiceName AS service, MetricName AS name, MetricUnit AS unit,
    Value AS reading, toString(toUnixTimestamp64Milli(TimeUnix)) AS timestamp_ms FROM otel_metrics_gauge
    WHERE ServiceName={service:String} AND MetricName={metric:String}
    AND TimeUnix >= fromUnixTimestamp64Milli({since:Int64})
    ORDER BY TimeUnix DESC LIMIT {rows:UInt32} FORMAT JSONEachRow";

/// Supply a cached username and password for each query, or None if unavailable.
pub type Credentials = Arc<dyn Fn() -> Option<(String, String)> + Send + Sync>;

#[derive(Deserialize)]
pub struct Log {
    pub trace_id: String,
    pub span_id: String,
    pub service: String,
    pub severity: String,
    pub body: String,
}

#[derive(Deserialize)]
pub struct Span {
    pub trace_id: String,
    pub span_id: String,
    pub parent_span_id: String,
    pub service: String,
    pub name: String,
    pub duration_ns: String,
}

#[derive(Deserialize)]
pub struct Gauge {
    pub service: String,
    pub name: String,
    pub unit: String,
    pub reading: f64,
    pub timestamp_ms: String,
}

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

macro_rules! redacted {
    ($($ty:ty),*)=>{$(
        impl fmt::Debug for $ty {
            fn fmt(&self,f:&mut fmt::Formatter<'_>)->fmt::Result{
                f.debug_struct(stringify!($ty)).finish_non_exhaustive()
            }
        }
    )*}
}
redacted!(Client, Log, Span, Gauge);

fn invalid(reason: &'static str) -> Error {
    Error::new(Kind::Permanent, reason)
}

fn network(error: reqwest::Error) -> Error {
    Error::new(Kind::RetryableRead, "ClickHouse transport").with_source(error.without_url())
}

fn label(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 256
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-/".contains(&b))
}

fn trace(id: &str) -> Result<&str, Error> {
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) || id.bytes().all(|b| b == b'0')
    {
        return Err(invalid("expected a nonzero trace ID"));
    }
    Ok(id)
}

impl Client {
    pub fn new(
        endpoint: &str,
        database: &str,
        config: cp_http::Config,
        max_bytes: usize,
        credentials: Credentials,
    ) -> Result<Self, Error> {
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

    pub async fn logs(&self, id: &str, limit: u32) -> Result<Vec<Log>, Error> {
        self.select(LOGS, &[("param_trace", trace(id)?)], limit)
            .await
    }

    pub async fn spans(&self, id: &str, limit: u32) -> Result<Vec<Span>, Error> {
        self.select(SPANS, &[("param_trace", trace(id)?)], limit)
            .await
    }

    pub async fn gauges(
        &self,
        service: &str,
        metric: &str,
        since_ms: u64,
        limit: u32,
    ) -> Result<Vec<Gauge>, Error> {
        if !label(service) || !label(metric) || since_ms > i64::MAX as u64 / 1_000_000 {
            return Err(invalid("invalid gauge selector"));
        }
        self.select(
            GAUGES,
            &[
                ("param_service", service),
                ("param_metric", metric),
                ("param_since", &since_ms.to_string()),
            ],
            limit,
        )
        .await
    }

    async fn select<T: DeserializeOwned>(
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
