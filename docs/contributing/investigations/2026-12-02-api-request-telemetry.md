# API request telemetry

2026-12-02

## Problem

Create, exec, and attach need one server-side request timeline shared by authentication, authorization,
controller instrumentation, database calls, Redis calls, and runner forwarding. Controller decorators alone start
after the API preamble and cannot provide that timeline. The observed gaps are compounded by late SDK startup,
missing Cloud Trace header extraction, and duplicate framework spans.

This change concerns telemetry only. It does not change the exporter or collector, log correlation, the runner job
trace payload, request admission, or database query performance.

## Request model

Start the OpenTelemetry SDK while `tracing.ts` is evaluated, before the application imports load Express and Nest.
Register one request middleware before body parsers and all application middleware. Its `SERVER` span is the single
HTTP request root; automatic incoming HTTP spans are disabled so they cannot duplicate it. The root starts at the
Express entry point and ends at the response terminal event. This covers parsing, middleware, guards, interceptors,
and handlers while remaining comparable with the Cloud Run request envelope.

Use a composite propagator in this order:

1. Extract `x-cloud-trace-context` when it is valid.
2. Extract W3C `traceparent` and `tracestate`, taking precedence when both formats are present.
3. Extract W3C baggage.

Injection remains W3C-only. Existing runner propagation therefore keeps its current contract, while clients that
send only Cloud Trace headers can join the API trace. The Cloud Trace parser accepts a 32-character lowercase trace
ID and a decimal, non-zero 64-bit span ID; `o=1` means sampled. Malformed headers are ignored.

The stage SDK uses `AlwaysOnSampler` so an unsampled remote parent cannot suppress the complete API request tree.
This is deliberate for full-request validation: metrics and traces both cover every request, at the cost of increased
trace export and storage. Production sampling policy must be evaluated separately rather than inferred from this
stage setting.

Express supplies `http.route` after routing. The request middleware fills it from `req.baseUrl` and `req.route.path`
before ending the root and recording its metric. Route templates, methods, and status codes are low-cardinality
attributes; resource and identity IDs remain on business spans and never become metric attributes.

Node `upgrade` events bypass the HTTP request instrumentation. The attach proxy explicitly extracts the same
propagation context before starting `box.exec.ws` as a `SERVER` root. That root ends when the upgraded socket closes;
its lifetime is deliberately separate from HTTP POST duration. Existing authentication, lookup, connect, and
handshake spans remain children.

## Metrics

Record the standard `http.server.request.duration` histogram in the request middleware for create, exec, simulate,
and other HTTP requests. It uses the semantic-convention unit of seconds and HTTP latency bucket boundaries. Its
method, route, status code, protocol, and error dimensions support latency percentiles without a second e2e timer.
Existing `box.create_http_duration`, `box.exec_http_duration`, and `box.create_simulate_http_duration` metrics continue
to measure the business handler or proxied response stage.
Existing WS handshake metrics measure setup; no full-socket-lifetime histogram is added because interactive session
length is not request latency.

The useful comparisons are:

- `http.server.request.duration`: complete API request.
- `box.*_http_duration`: controller/proxy stage, excluding the API preamble.
- `auth.api_key_validate_duration` and organization/audit metrics: preamble components.
- `db_transaction_duration`: transaction wall time, including begin, commit, or rollback.
- `box.exec.ws_handshake_duration`: attach setup only.

## Span structure

Keep a request root and meaningful business stages. Express request-handler and middleware spans are ignored;
explicit authentication, organization, audit, and service spans provide the useful stages. The Nest controller
decorator instrumentation is disabled because the explicit `box.*` operation spans already describe the business
work. This removes duplicate `Class.method` layers and framework noise.

`job.wait` carries only the low-cardinality `job.type`. Its start timestamp is the job creation time. Job and box IDs
remain available on the parent `job` span, avoiding duplicate high-cardinality attributes on every wait span.

`DatabaseTelemetry` wraps the default TypeORM entity manager's `transaction` method. A `db.transaction` span starts
before TypeORM issues `START` and ends after `COMMIT` or `ROLLBACK`, with an outcome attribute. Queries in the
callback inherit that span through the active OpenTelemetry context. Nested calls use the same mechanism and remain
explicit rather than being collapsed into an ambiguous timer.

The ioredis request hook adds `db.operation.category` without copying keys into a new attribute. Known state-change
channels/keys are `state_notification`; API-key, organization, runner, region, and TypeORM cache keys are `cache`;
box quota/admission keys are `quota`; and unrecognized commands are `other`. Existing command names and
`db.statement` remain intact.

## Acceptance mapping

| Check | Implementation and proof |
| --- | --- |
| A1, A6 | Early SDK startup, one HTTP `SERVER` root, terminal response events, route attributes, and a real HTTP request test |
| A2 | Existing decorator/response tests plus real HTTP requests assert one create, exec, or simulate span per request |
| A3, A4 | Composite propagation and active context tests join authentication and business spans to the client trace |
| A5 | Standard e2e duration minus business-stage duration; child spans replace the residual-only preamble analysis |
| A7 | Runner test checks wait type and start time while IDs stay on the parent job span |
| A8 | TypeORM transaction tests cover commit and rollback boundaries |
| A9 | ioredis hook tests cover all category decisions without exposing key contents |
| A10 | Real HTTP tests reject Express request-handler/middleware fragments and Nest controller duplicates |

Local tests prove instrumentation behavior and parentage. The stage-only numeric thresholds—envelope delta below
10 ms p50, at least 95 of 100 requests joined, and residual agreement within 20 ms—require a deployed load-test run
and are not claimed by unit tests.

## Exec attach optimization POC

The attach path keeps the public exec and attach protocols intact while reducing upstream setup work. An
`x-boxlite-attach-ticket` response header can carry a 30-second HMAC grant. API Pods validate the grant in memory
using `BOXLITE_ATTACH_GRANT_SECRET` (or the proxy key as a fallback), avoiding another user and organization lookup.
The grant contains only the execution, box, organization, role, and expiry; it does not contain runner credentials or
email. It is a short-lived capability, not a stateless replay-prevention mechanism. Existing opaque Redis tickets
and bearer authentication remain supported.

API-to-runner attach multiplexing uses the `boxlite-attach-mux-v1` subprotocol. The API maps each public attach to a
logical execution channel on a shared upstream connection. Connection establishment is singleflight, and an idle
connection closes after 30 seconds without channels. Output, exit, and close frames are queued until the public
client finishes its upgrade, preserving short-command behavior. The old attach proxy remains the fallback when the
runner does not advertise mux support.

Runner status updates use a five-millisecond, 32-item in-memory batch per API Pod. A single PostgreSQL statement
applies all updates and returns rows. Only returned jobs are acknowledged and passed to completion handling; invalid
or missing jobs retain their previous errors. The batch does not move job state to Redis or acknowledge work before
PostgreSQL commits. Shared runner agents retain up to 32 idle sockets per origin to reduce fresh handshakes.
