//! Read back the isolated Collector's tables with the official ClickHouse client.
use clickhouse::{Client, Row, error::Result};
use serde::Deserialize;
use std::env;
use url::Url;

pub fn loopback(key: &str) -> Url {
    let url = Url::parse(&env::var(key).unwrap()).unwrap();
    assert!(
        url.scheme() == "http"
            && url.host_str() == Some("127.0.0.1")
            && url.port().is_some()
            && url.path() == "/"
            && url.query().is_none()
            && url.fragment().is_none()
            && url.username().is_empty()
            && url.password().is_none()
    );
    url
}

pub fn local_database() -> Client {
    Client::default()
        .with_url(loopback("CP_CLICKHOUSE_URL").as_str())
        .with_user(env::var("CP_CLICKHOUSE_USER").unwrap())
        .with_password(env::var("CP_CLICKHOUSE_PASSWORD").unwrap())
        .with_database("otel")
        .with_option("max_execution_time", "10")
}

const LOGS: &str = "SELECT TraceId AS trace_id, SpanId AS span_id, ServiceName AS service,
    SeverityText AS severity, Body AS body FROM otel_logs
    WHERE TraceId={trace:String} ORDER BY Timestamp,SpanId LIMIT 64";
const SPANS: &str = "SELECT TraceId AS trace_id, SpanId AS span_id, ParentSpanId AS parent_span_id,
    ServiceName AS service, SpanName AS name, Duration AS duration_ns FROM otel_traces
    WHERE TraceId={trace:String} ORDER BY Timestamp,SpanId LIMIT 64";
const GAUGES: &str = "SELECT ServiceName AS service, MetricName AS name, MetricUnit AS unit,
    Value AS reading, toUnixTimestamp64Milli(TimeUnix) AS timestamp_ms FROM otel_metrics_gauge
    WHERE ServiceName={service:String} AND MetricName={metric:String}
    AND TimeUnix >= fromUnixTimestamp64Milli({since:Int64})
    ORDER BY TimeUnix DESC LIMIT 100";

#[derive(Row, Deserialize)]
pub struct Log {
    pub trace_id: String,
    pub span_id: String,
    pub service: String,
    pub severity: String,
    pub body: String,
}

#[derive(Row, Deserialize)]
pub struct Span {
    pub trace_id: String,
    pub span_id: String,
    pub parent_span_id: String,
    pub service: String,
    pub name: String,
    pub duration_ns: u64,
}

#[derive(Row, Deserialize)]
pub struct Gauge {
    pub service: String,
    pub name: String,
    pub unit: String,
    pub reading: f64,
    pub timestamp_ms: i64,
}

pub async fn logs(db: &Client, trace: &str) -> Result<Vec<Log>> {
    db.query(LOGS).param("trace", trace).fetch_all().await
}

pub async fn spans(db: &Client, trace: &str) -> Result<Vec<Span>> {
    db.query(SPANS).param("trace", trace).fetch_all().await
}

pub async fn gauges(db: &Client, service: &str, metric: &str, since_ms: i64) -> Result<Vec<Gauge>> {
    db.query(GAUGES)
        .param("service", service)
        .param("metric", metric)
        .param("since", since_ms)
        .fetch_all()
        .await
}
