# Control-plane process primitives

From the repository root, run `make cp-test CRATE=cp-common`. The tests read
[local settings](examples/local.json) and cover invalid settings, private error
causes, shutdown races, late readiness callbacks, sampling and offline export.

## Startup and drain

Load shared limits with `config::load::<cp_common::config::Limits>(path).await`.
For process-specific JSON, derive Deserialize on the service type, implement
`config::Validate` and include validation for any nested limits.
The JSON reader rejects files above 1 MiB.

Create `shutdown::Shutdown::new(limits.max_in_flight)` once. Set
`shutdown.health().set_ready(true)` after the dependencies are ready. Retain
the guard from `shutdown.try_enter()` through the final response or stream.
Background workers await `shutdown.cancelled()` to stop accepting work.

Call `shutdown.drain(timeout).await` before closing the outbound pools. On
`Pending(n)`, cancel unfinished tasks and preserve unresolved business records
for reconciliation. A shutdown deadline provides no evidence of rollback.
Log only `error::Error` or its recovery kind. Source errors can contain inputs.

## Telemetry

Run `make cp-telemetry` to generate success, timeout and retry outcomes.
An API process sends three trace contexts to a separate Runner process.
The local OTLP/HTTP JSON receiver verifies parent span IDs, log correlation,
queue and startup metrics, and removal of a malformed private header. Expect
seven spans, logs and metric samples. The child exits and the listener closes.
The first generator passes context as arguments. The second uses the
[HTTP and tarpc example](../../tests/examples/trace.rs). Two authenticated
requests share one RPC batch. A child Runner commits each ACK to SQLite,
simulates startup and returns STARTED. The example omits the lifecycle
database to simulate an unresolved commit, so both clients must receive
422. The sink verifies both independent HTTP → RPC → Runner span chains
and their logs, then the child and temporary database are removed.

To rerun only the second probe, use
`make cp-run CRATE=cp-integration-tests CP_RUN_ARGS='--example trace'`.

Run `make cp-local-check CP_GROUP=telemetry` to insert the isolated
[Collector](examples/collector.yaml). The harness supplies the Collector URL
and a temporary callback port reachable by Docker. A missing or unreachable
sink fails verification. The replayable fixture uses synthetic data only.

Call `Telemetry::init(service, endpoint, sample_per_mille, capacity)` once in
the service's Tokio runtime. Set the local Collector's OTLP/HTTP base URL
in `OTEL_EXPORTER_OTLP_ENDPOINT` for the API and the optional `CP_OTLP_URL`
for the Runner. The exporter appends the signal path.

### Periodic metrics

Build instruments once from `telemetry.meter()`. Keep the handles across
requests and client reconnects. For example, call
`meter.u64_counter("example.calls").build()` at startup and
`calls.add(1, &[])` at each start.

Use `Latency::Rpc.histogram(meter, name)`
for RPC latency and record elapsed floating-point milliseconds. HTTP and
database operations have their own bucket boundaries.

The SDK aggregates in memory independently of trace sampling and timestamps
each snapshot at collection. Set `OTEL_METRIC_EXPORT_INTERVAL` to a positive
integer in milliseconds (default 5000). Use 1000 for load tests.

Group by `service.instance.id` and start time before calculating changes
in cumulative counters or histogram buckets. Readings of 6 then 10 mean
4 more calls. A missing baseline leaves the change unknown.

Drain business work before calling `exporter.shutdown(remaining).await` once.
Final SDK collection and queue draining share at most three seconds of the
remaining time. A timeout means delivery is unconfirmed.

```text
Time  →  Stop admission    Business drained       Shared deadline
Service  ├── finish work ──┤                     │
SDK                        ├── collect → POST ───┤
Queue                      ├── drain → POST ─────┤
Owner                      └── wait for both ────┴→ return or time out
```

Each SDK provider starts on its own shutdown worker before serving requests.
Dropping its owner also requests final collection. Inspect
`stats().failed_exports` for transport errors and rejected metric batches.

### Client call metrics

The native API and Runner create one `ClientMetrics` from the process meter.
Clones and reconnects reuse its instruments.

With no Runner endpoint the
default handle records nothing. Trace sampling does not affect these counts.

| Instrument | Labels | Recorded value |
| --- | --- | --- |
| `cp.rpc.client.calls` | method | Starts of typed dispatch calls, before the permit wait |
| `cp.rpc.client.inflight` | method | Active calls, including waiters |
| `cp.rpc.client.duration` | method, result | Milliseconds through reply, failure or cancellation |
| `cp.db.calls` | system, operation | Starts at the boundaries below |
| `cp.db.duration` | system, operation, result | Milliseconds per completed or cancelled call |

Each duration contributes one sample with `ok`, `error`, `timeout`,
`unknown` or `cancelled`. An interrupted write can have an unknown outcome.
Cancellation describes the caller, even when a Valkey worker continues
waiting for a reply.

A pipeline with a server error keeps each command's
reply and reports an error for the call.

| System | Operation | Batch histogram and input unit |
| --- | --- | --- |
| valkey | pipeline, eval | `cp.db.valkey.batch_size` counts commands before permit acquisition, including one per EVAL |
| postgresql | begin | Includes pool acquisition, with no batch sample |
| postgresql | transaction | `cp.db.postgresql.batch_size` counts writer input rows after begin, before locks |
| sqlite | transaction | `cp.db.sqlite.batch_size` counts journal jobs grouped by the writer |

A Submit with ten items and a cancelled resend yields two starts, two
duration samples and zero remaining active calls.

A replay can submit the
same PostgreSQL row twice. The transaction timer ends at commit or failure,
before any readback. Input rows do not establish how many rows were inserted.

Run `make cp-test CRATE=cp-integration-tests CP_TEST_ARGS="--test client_metrics"`
to inspect these boundaries with loopback RPC, Valkey and OTLP peers.

### Queued signals

Clones share an exporter queue. Begin a span with `start(stage,
traceparent)`, inject `span.traceparent()` into each outgoing item, then call
`finish(outcome)` or `gauge(value)`. Valid W3C version 00 parents retain their
sampling flag.

Dropped spans report cancellation. The worker batches up to
128 samples per signal. It sends the signals concurrently, with one request
in flight per signal and a two-second HTTP deadline per attempt.

Observe `stats().dropped` and `stats().failed_exports`. Later batches can
recover independently.

For [Create](../../api/README.md#trace-a-create-request), `Span::trace`
exports only sampled spans, without per-stage logs or
gauges. The `trace_file` example writes selected fields from the API and
Runner OTLP/HTTP JSON batches to a private local JSON Lines file.

The stage gauges below use only the `outcome` label. Keep their names
distinct from SDK instruments. Operation IDs, command text, tokens and arbitrary
tenant input are excluded.

The API sends unsampled request audits to the same
internal OTLP logs pipeline under the `cp.audit` scope. Commerce receives usage
separately.

| Metric | Unit | Collection site |
| --- | --- | --- |
| cp.http.duration | ms | HTTP request through response body |
| cp.rpc.duration | ms | RPC invocation through reply |
| cp.pool.wait | ms | Acquisition of connection or permit |
| cp.queue.wait | ms | Admission queue residence |
| cp.reserve.duration | ms | Resource preauthorization |
| cp.accept.duration | ms | Receipt persistence |
| cp.start.duration | ms | Runtime startup |
| cp.commit.duration | ms | Lifecycle transaction |
| cp.replay.duration | ms | Original-result retrieval |
| cp.upload.duration, cp.download.duration | ms | Storage HTTP requests |
| cp.message.backlog | messages | Pending outbox records |
| cp.cpu.used, cp.memory.used, cp.disk.used | millicores, MiB, bytes | Valid host samples |
| cp.scale.deficit | hosts | Autoscaler decision |

For an isolated ClickStack installation, use the existing
[Collector configuration](../../../../apps/otel-collector/config.yaml) as a reference.
The optional [ClickHouse pipeline](examples/clickhouse.yaml) accepts synthetic
OTLP data and expects a local ClickHouse HTTP endpoint, a database and
credentials supplied at launch. Configure HyperDX to read that database.
Do not load the optional pipeline into the automated test project.
