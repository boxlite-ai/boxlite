# API request audit

The HTTP server sends one JSON line per completed request to stdout, excluding
health probes. The GKE node logging agent collects stdout for Cloud Logging.
Operational telemetry uses OTLP separately. Do not export raw audit records to ClickHouse.

The request ID is the audit event ID. Keyed creates retain their operation ID
across retries. Each request gets its own event ID. The record includes HTTP status,
action, timestamp and available organization, operation and Box identifiers.
It excludes tokens, headers, command arguments, request bodies and response bodies.

An accepted HTTP request does not establish a final execution outcome. Timeouts
and server errors are recorded as unknown. Verified execution follow-ups must be
recorded separately under the same operation ID when reconciliation is integrated.

The request path never waits on the logging agent. The writer buffers up to 1,024
lines and counts queue drops and write failures in `HttpServer::audit_stats`.
Shutdown drains the writer within the server drain deadline. Abrupt termination
can lose buffered events. A successful local write cannot confirm cloud delivery.

Run `make cp-test CRATE=cp-api` for HTTP correlation, overload, timeouts and writer
failure. The tests use a local writer and do not require cloud credentials.
