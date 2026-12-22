# ClickHouse telemetry reader

Use `cp_clickhouse::Client` for authorized operator queries. The reader issues
only parameterized HTTP GET requests and decodes `JSONEachRow`. Telemetry producers
continue to send OTLP to the collector. The reader neither inserts telemetry nor
accepts user-supplied SQL.

| Method | Collector table | Filtering and units |
| --- | --- | --- |
| `logs(trace_id, limit)` | `otel_logs` | Exact trace ID, ordered by timestamp and span |
| `spans(trace_id, limit)` | `otel_traces` | Same trace ID, duration in nanoseconds |
| `gauges(service, metric, since_ms, limit)` | `otel_metrics_gauge` | Inclusive Unix milliseconds, newest samples first |

[Collector settings](../../../../../apps/otel-collector/config.yaml) use the `otel` database by default.
Grant the injected reader SELECT on just the required tables in the
[exporter schema](../../../../../apps/infra/clickhouse/otel-schema-v0.144.0.sql).
Log-only accounts cannot query traces or gauges. Authorize the caller before
querying. A trace ID grants no access by itself. Never log credentials or log bodies.

## Integrate

Construct one client at process startup. The synchronous credential callback returns
a cached username and password per request and can rotate independently.
Use HTTPS for remote origins. Plain HTTP accepts only numeric loopback addresses.

```rust
use cp_clickhouse::{Client, Credentials};

async fn inspect(endpoint: &str, auth: Credentials, trace_id: &str)
    -> Result<usize, cp_common::error::Error>
{
    let pool = cp_http::Config::default();
    let reader = Client::new(endpoint, "otel", pool, 1024 * 1024, auth)?;
    let result = reader.spans(trace_id, 100).await;
    reader.close().await?;
    Ok(result?.len())
}
```

The row limit is 1 through 10,000. The byte cap includes the full response.
The client rejects unsafe origins, redirects, malformed rows and over-limit
responses. Saturated clients reject new work. Closing any clone stops admission
and waits up to the configured drain timeout.

## Verify locally

```sh
make cp-test CRATE=cp-clickhouse CP_TEST_ARGS='--test clickhouse'
make cp-local-check CP_GROUP=clickhouse
```

The first command checks authentication, bound parameters, pool reuse, timeouts,
response limits and redaction against a loopback HTTP recorder.
The second uses an isolated ClickHouse server. The test alone creates a unique
temporary database, installs three tables from the pinned collector schema, inserts
synthetic samples and drops the database. It verifies one matching row per signal
and an empty result for an unmatched service. The test does not exercise a deployed
ClickStack pipeline or managed IAM.
