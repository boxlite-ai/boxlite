# API request audit

`HttpServer::bind` requires `CP_OTLP_URL`. Pass the telemetry endpoint explicitly
to `HttpServer::bind_with_otlp` when the service already has it. Use an internal
Collector that exports only to authorized destinations. The control plane's
[ClickHouse example](../crates/common/examples/clickhouse.yaml) uses one OTLP
logs pipeline and one table for operations and audit. Both have the same access
and retention policy. Review these before deployment and never route this stream
to a tenant log exporter.

For each completed HTTP request except health probes the API queues one record,
independent of trace sampling. Find it using the response's `x-request-id`.
For [native Create](README.md#trace-a-create-request), `x-trace-id` also
appears in the OTLP log's trace ID and the `trace_id` attribute. This ID
can come from a caller. Use `x-request-id` to distinguish individual attempts.

```sql
SELECT Timestamp, LogAttributes
FROM otel.otel_logs
WHERE ScopeName = 'cp.audit' AND Body = 'cp.audit.request'
  AND LogAttributes['event_id'] = {request_id:String}
```

Keyed creates retain their operation ID across requests. Each request has its
own event ID. The allowlist contains the action, outcome, HTTP status, timestamp
and available organization, operation and Box identifiers. Tokens, headers,
command arguments and raw request and response bodies are excluded.

Exec and session requests record `exec_stage`, `elapsed_ms`, `output_bytes`, a valid
incoming `trace_id` and any `error_code`. The byte count covers stdout and
stderr before JSON escaping, including on replay. When `exec_stage` is
`replay`, `box_id` identifies the Box that ran the command, even after
deletion or name reuse. Elapsed time ends when the API prepares the response.

The API queues synchronous 200 results and asynchronous 201 handles when
the write finishes. A new handle records `started` and zero output bytes.
For attach, `attached` records a successful 101 handshake. The audit
excludes WebSocket frames.

`response_write` is `flushed` after the final socket flush or `incomplete`
if the connection closes first. A client can receive a 200 header and a
partial body. A successful flush cannot confirm receipt by the client.

An accepted request does not establish a final execution outcome. Timeouts and
server errors are recorded as unknown. Verified execution follow-ups still need
reconciliation under the same operation ID.

Each API instance buffers up to 8,192 requests in memory. Its worker batches up
to 256 records with up to 5 ms of coalescing. Transport errors and HTTP 429,
502, 503 and 504 can cause up to two retries with identical IDs and timestamps.
A partial rejection flags the whole batch as unconfirmed without retry.
`HttpServer::audit_stats` counts queue drops and unconfirmed records. Shutdown
waits within the server drain deadline. Crashes and backpressure can lose events,
and retries can duplicate them. Collector acceptance does not confirm database
persistence. Use event IDs when reconciling.

Run `make cp-test CRATE=cp-api` for request correlation, timeouts, retry and
failure handling. `make cp-local-check` verifies the SDK request in ClickHouse.
The injected writer in `bind_with_audit` is for isolated tests and benchmarks.
