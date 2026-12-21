# Control-plane prototype

Run from the repository root with the workspace Rust toolchain, Make and
`protoc` for the existing BoxLite REST SDK dependency. Use Python 3.10+ and
a local Docker Engine with Compose v2 for [integration](local/README.md).
The examples use synthetic identities, loopback listeners and a simulated
runtime. Keep the listeners private. No cloud account is needed.

```sh
make cp-test
make cp-local-check
```

The first command runs local Rust, SQLite and loopback tests. The second
also provisions dependencies, runs the ignored infrastructure tests and
four examples, and removes the project. Inspect `target/cp-local/*/tests.log`.
Use `make cp-test CRATE=cp-contracts` to select one package.

## Pick an entry point

| Consumer | Standalone command | Observable result |
| --- | --- | --- |
| [API](api/README.md) | `make cp-local-up CP_GROUP=api && make cp-api` | Rust REST create, exec and stop. A failed launch returns 503. Retry and replacement API checks keep one row per operation. |
| [Runner](runner/README.md) | `make cp-runner` | One success, one failure, byte-exact replay after restart and four confirmed capacity events |
| [Autoscaler](../autoscaler/next/README.md) | `make cp-autoscaler` | Five eligible requests and a deficit of one host |
| [Telemetry](common/README.md) | `make cp-telemetry` | Correlated HTTP and Runner traces using a local OTLP receiver |

Run `make cp-local-down` after a manual startup, including on failure.
To exercise the real Collector or the Autoscaler storage path, start the
corresponding group and run `make cp-integration CP_GROUP=telemetry` or
`make cp-integration CP_GROUP=autoscaler`. Use the same group for startup.
Each example closes its own sockets. Only the local Docker project holds data
between invocations.

## Shared libraries

Start with [contracts](contracts/README.md), [common](common/README.md)
and [RPC](rpc/README.md). Create one pool or client per process. Borrow a
database connection only for SQL work. Release cache permits before waiting
for a Runner. Keep lifecycle SQL and admission Lua in the API.

| Client | Integration point |
| --- | --- |
| [PostgreSQL](clients/database/src/lib.rs) | `Database::connect`, `begin`, `commit`, `close` and the [migration](migrations/0001_control_plane.sql) |
| [Valkey](clients/valkey/src/lib.rs) | `Valkey::connect` to Envoy, bounded pipelines, same-slot Lua and rotation |
| [HTTP](clients/http/README.md) | Shared reqwest client for outbound services |
| [Pub/Sub](clients/pubsub/README.md) | Explicit authentication, publish, pull and acknowledgement |
| [Storage](clients/storage/README.md) | Conditional GCS writes and verified streamed reads |

See the [check matrix](ci/README.md) and [benchmark instructions](bench/README.md).
The integration suite covers the public boundaries. A production scheduler,
inventory reconciliation, real identity checks, durable business event
consumers and native VM qualification require separate work.
