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

## Telemetry

The Collector's ClickHouse exporter writes the three signals. The [query helpers](src/telemetry.rs)
use the official Rust client against the isolated loopback endpoint. Only the schema test
creates and drops its own database. Run both checks with
`make cp-local-check CP_GROUP=clickhouse` from the repository root.
