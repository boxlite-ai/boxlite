use crate::{Client, invalid};
use cp_common::error::Error;
use serde::Deserialize;

const LOGS: &str = "SELECT TraceId AS trace_id, SpanId AS span_id, ServiceName AS service,
    SeverityText AS severity, Body AS body FROM otel_logs
    WHERE TraceId={trace:String} ORDER BY Timestamp,SpanId LIMIT {rows:UInt32} FORMAT JSONEachRow";
const SPANS: &str = "SELECT TraceId AS trace_id, SpanId AS span_id, ParentSpanId AS parent_span_id,
    ServiceName AS service, SpanName AS name, toString(Duration) AS duration_ns FROM otel_traces
    WHERE TraceId={trace:String} ORDER BY Timestamp,SpanId LIMIT {rows:UInt32} FORMAT JSONEachRow";
const GAUGES: &str = "SELECT ServiceName AS service, MetricName AS name, MetricUnit AS unit,
    Value AS reading, toString(toUnixTimestamp64Milli(TimeUnix)) AS timestamp_ms FROM otel_metrics_gauge
    WHERE ServiceName={service:String} AND MetricName={metric:String}
    AND TimeUnix >= fromUnixTimestamp64Milli({since:Int64})
    ORDER BY TimeUnix DESC LIMIT {rows:UInt32} FORMAT JSONEachRow";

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
}
