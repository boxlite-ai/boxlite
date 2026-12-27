# Cross-service checks

The virtual workspace includes `cp-integration-tests` for integration tests and the [trace example](examples/trace.rs).
Its targets use service crates through development dependencies, keeping
service-to-service imports out of production code.

| Target | Boundary |
| --- | --- |
| [clickhouse](tests/clickhouse.rs) | Disposable tables from the pinned exporter schema, trace filters and metric units |
| [collector](tests/collector.rs) | OTLP export, log and span correlation, gauges and redaction |
| [box_lifecycle](tests/box_lifecycle.rs) | Rust SDK and HTTP through the typed Runner, host ledger, SQLite admission and PostgreSQL. Includes lost poll and commit replies |
| [sdk_runner_flow](tests/sdk_runner_flow.rs) | REST SDK, API admission, RPC, simulated Runner, PostgreSQL commit and correlated telemetry |

Run `make cp-test CRATE=cp-integration-tests` from the repository root for
the self-contained tests. Run `make cp-local-check` to also exercise the cases
that require [isolated services](../local/README.md).

### Native scheduling checks

The lifecycle harness runs the API and Runner over loopback TCP. It uses
real SQLite journals and disposable PostgreSQL and cache services. The
test provides an in-memory runtime, fixed host samples, credentials and
provisioning inventory.

The [test harness](tests/support/mod.rs) binds the RPC port before registration
and keeps it open so other tests cannot claim it. Each connection
gets its own session once the Runner registers. Restart tests control when
the replacement listener starts.

- [Control](tests/box_lifecycle/control.rs) reads the Runner's SQLite
  decision after a retry and checks the policy on the bound attempt.
- [Refresh](tests/box_lifecycle/refresh.rs) changes the host between
  ranking and binding so a stale API must recheck it.
- [Ledger](tests/box_lifecycle/ledger.rs) pauses periodic heartbeats and
  injects physical samples at known journal positions. It checks both
  arrival orders, invalid samples, release and process restart.
- [Observation](tests/box_lifecycle/observation.rs) stops the guest directly
  or loses a runtime lookup. It checks takeover, conflicting inventory,
  replay after cache expiry and the actual number of launches.
- [Queue](tests/box_lifecycle/queue.rs) waits for the owning shard's
  clock to pass the deadline before delivering a delayed command.

#### When a peer finishes a queue rejection

The [queue test](tests/box_lifecycle/queue.rs) keeps the original HTTP
request open while a second API finishes the cancellation.

| Step | Initiating API and its cache proxy | Peer API |
| --- | --- | --- |
| 1 | The proxy pauses the requeue write. | Keeps scanning. |
| 2 | The test signals local workers to stop, then releases the write while they drain. | Can claim the cancellation once it appears. |
| 3 | The queue is full. The proxy holds the final write until it sees the same result. | Saves `Done` for the rejection. |
| 4 | The original request returns 429 `queue_full`. | Replays 429 `queue_full` for the same key. |

## Telemetry

The Collector's ClickHouse exporter writes the three signals. The [query helpers](src/telemetry.rs)
use the official Rust client against the isolated loopback endpoint. Only the schema test
creates and drops its own database. Run both checks with
`make cp-local-check CP_GROUP=clickhouse` from the repository root.
