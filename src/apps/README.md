# Cloud workspace

> --- Rewrite this quote block if million-boxes project is on the next stage.
> 
> BoxLite project structure may be not so clear in this time, since we have next-gen arch under developing and still need to keep the old version in maintain.
> 
> `src/apps/` this directory is specifically for million-boxes project, considered as next generation of boxlite control-plane.
> 
> If million-boxes project is completely published, the old codes may be removed in the future.

This virtual workspace owns its Cargo.lock and release profile. The repository
root builds the Runtime separately. Keep public wire types in `crates/contracts`
and process configuration in `crates/common`. Only the Runner may link the
Runtime in production. The [native Runner](runner/README.md#native-runner)
uses the local Runtime. The prototype example simulates startup. Cross-service
tests and the trace example live in the [test package](tests/README.md).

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

| Component | Standalone command | Observable result |
| --- | --- | --- |
| [API](api/README.md#run-the-native-api) | `make cp-local-check CP_GROUP=api` | HTTPS lifecycle, readiness, Runner registration, replacement Pod and Commerce recovery. The native binary shares one scheduler and its connection pools across listeners. |
| [Typed lifecycle](api/README.md#synchronous-lifecycle) | `make cp-local-check CP_GROUP=api` | Create, Get, Stop, Start and Delete with the SQLite Runner and a test runtime. No VM is required. |
| [Runner](runner/README.md) | `make cp-runner` | One success, one failure, byte-exact replay after restart and four confirmed capacity events |
| [Autoscaler](autoscaler/README.md) | `make cp-autoscaler` | Five eligible requests and a deficit of one host |
| [Telemetry](crates/common/README.md) | `make cp-telemetry` | Correlated HTTP and Runner traces using a local OTLP receiver |

Run `make cp-local-down` after a manual startup, including on failure.
To exercise the real Collector or the Autoscaler storage path, start the
corresponding group and run `make cp-integration CP_GROUP=telemetry` or
`make cp-integration CP_GROUP=autoscaler`. Use the same group for startup.
Each example closes its own sockets. Only the local Docker project holds data
between invocations.

## Shared libraries

Start with [contracts](crates/contracts/README.md), [common](crates/common/README.md)
and [RPC](crates/rpc/README.md). Create one pool or client per process. Borrow a
database connection only for SQL work. Release cache permits before waiting
for a Runner. Keep lifecycle SQL and admission Lua in the API.

| Client | Integration point |
| --- | --- |
| [PostgreSQL](crates/clients/database/src/lib.rs) | `Database::connect`, `begin`, `commit`, `close` and the [migration](migrations/0001_control_plane.sql) |
| [Valkey](crates/clients/valkey/src/lib.rs) | `Valkey::connect` to Envoy, bounded pipelines, same-slot Lua and rotation |
| [HTTP](crates/clients/http/README.md) | Shared reqwest client for outbound services |
| [Storage](crates/clients/storage/README.md) | Conditional GCS writes and verified streamed reads |
| [Commerce](crates/clients/commerce/README.md) | Authenticated reads, period uploads and full snapshots. API owns cache and quota policy. |

See the [check matrix](ci/README.md) and [benchmark instructions](bench/README.md).
The integration suite covers the public boundaries. A production scheduler,
inventory reconciliation, real identity checks and native VM qualification
require separate work.

The [typed Box API](api/COMMERCE.md) owns organisation
grants, allocation snapshots and delivery of closed usage periods.

## Source layout

Use snake_case file names. Keep each client’s public exports in `src/lib.rs`.
Use `name.rs` for a module and `name/` for its children. Keep `mod.rs` in
single-file directories specified by the control-plane contracts and in
`tests/support/` or `examples/support/` to avoid extra Cargo targets.

| Client | Implementation modules |
| --- | --- |
| [Database](crates/clients/database/src/) | [Pool settings](crates/clients/database/src/config.rs), [pool lifecycle](crates/clients/database/src/pool.rs), [transactions](crates/clients/database/src/transaction.rs), [batch policy](crates/clients/database/src/batch.rs) |
| [Valkey](crates/clients/valkey/src/) | `config.rs`, `pool.rs`, `command.rs`, `error.rs` |
| [HTTP](crates/clients/http/src/) | `config.rs`, `client.rs`, `response.rs` |
| [Storage](crates/clients/storage/src/) | `client.rs`, `metadata.rs` |
| [Commerce](crates/clients/commerce/src/) | `client.rs`, `plans.rs`, `billing.rs`, `usage.rs`, `referral.rs` |

## Service adapters and working examples

| Caller | Start here | Local verification |
| --- | --- | --- |
| API server | [HttpServer::bind and Backend](api/README.md) | [Rust REST client and WebSocket](api/tests/http.rs) |
| API and Runner | [Pool::connection and Server::bind](crates/rpc/README.md) | [Two versions in separate processes](ci/peers/README.md) |
| API | [Commerce admission and recovery](api/COMMERCE.md) | [Plan cache](api/tests/commerce.rs), [quota](tests/tests/box_lifecycle/commerce.rs) and [usage delivery](api/src/worker/commerce/tests/) |
| API | [Lifecycle writer](api/src/backend/lifecycle/writer.rs) | [Late acknowledgement and partial conflicts](api/tests/lifecycle_batch.rs) |
| API | [OTLP request audit](api/AUDIT.md) | [Request correlation, denial and timeout](api/tests/http.rs) |
| Runner | [Heartbeat, storage and usage publication](runner/README.md) | [Real adapters on local endpoints](runner/tests/clients.rs) |
| Telemetry producer | [Telemetry::init](crates/common/README.md) | [OTLP Collector to local ClickHouse](tests/tests/collector.rs) |
| Integration tests | [Telemetry queries](tests/src/telemetry.rs) | [Read back a trace from an SDK creation](tests/tests/sdk_runner_flow.rs) |

The eight libraries own shared protocols, transport and process primitives.
The service modules own credentials policy, business requests and lifecycle
decisions. Inject a credential
provider when constructing clients and stop work before closing their pools.
