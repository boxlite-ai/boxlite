# Local control-plane checks

Use a local Docker Engine with Compose v2, Python 3.10+, Make and the workspace Rust toolchain.
Select the Docker context before starting. Keep it selected through cleanup.

On macOS with the Colima user-mode network, check that the VM gateway
`192.168.5.2` points to the host before setting `CP_LOCAL_COLIMA=1`.
This explicitly maps the Collector callback when the guest DNS resolver
does not provide `host.docker.internal`. Other configurations keep the
normal Docker name lookup.

## Run and retain evidence

From the repository root, run the complete local suite once.

```sh
make cp-local-config
make cp-local-check
```

The first command validates Compose syntax without starting a service. The second runs the
Rust suite, infrastructure integration tests, proxy restarts and all four examples. A failed
step returns nonzero. Each invocation creates a private run under `target/cp-local/`.
Inspect `tests.log`, `containers.log`, the cluster creation logs and, on failure, `failure.log`.
The check tears down its project on success and on ordinary failures.

To download missing images ahead of time, run `make cp-local-pull` with the same
`CP_GROUP` as the check. This command does not start containers or change the active project.
The full suite selects each Redis test by target within the workspace so Cargo can reuse
the compiled binaries. It runs the business tests against both Redis and Valkey.

For iterative debugging, keep the services running and rerun a subset.

```sh
make cp-local-up
make cp-integration CP_GROUP=api
make cp-integration CP_GROUP=runner
make cp-integration CP_GROUP=autoscaler
make cp-integration CP_GROUP=telemetry
make cp-local-down
```

Set `CP_GROUP` on both startup and integration to provision only one group. Other choices
are `database`, `valkey`, `clickhouse`, and the default `all`. Set a distinct `CP_RUN_DIR` for
another session. The runner refuses to replace an active project. After an interruption,
run `make cp-local-down` using the same directory. The command scopes cleanup to the
generated project name and its volumes, then removes the temporary password and endpoints.

### Concurrent creation and capacity accounting

Run `make cp-local-check CP_GROUP=capacity` in a separate run directory.
To repeat against a running profile, use `make cp-local-up CP_GROUP=capacity`,
`make cp-integration CP_GROUP=capacity` and `make cp-local-down` with the same
`CP_RUN_DIR`. The capacity profile uses its own database and cache topology.

* PostgreSQL 18.6 runs with a two CPU limit. Each API checks the server's
  connection limits, worker settings and synchronous commit before load.
* Two Valkey 9.1 primaries each own 8,192 slots and have one replica.
  Two Envoy processes route the traffic. This setup exercises sharding.
  Two voting primaries cannot demonstrate automatic failover after a primary loss.
* Three API replicas each use four request and four background workers
  sharing 8–16 PostgreSQL connections and four Valkey connections with
  32 pipelines each. Two Runner runtimes
  each use 32 workers and a separate SQLite journal.

Ten synthetic organizations each create one warm-up Box. After cleanup,
a barrier releases ten requests per organization. After checking and deleting
that batch, the test runs four more waves of 100 creates without waiting for
the journal between waves. It checks HTTP 201, PostgreSQL lifecycle rows,
journal acknowledgements, released holds and both ledgers after deletion.
The output separates client latency from time to drain the remaining work.
Guest starts use a repeatable 180–300 ms delay. The test exercises real RPC
and storage on one host. Absolute timings exclude KVM, image pulls, managed
storage and inter-node networking. Use the same host and profile for comparisons.

| Component | Local boundary | Evidence |
| --- | --- | --- |
| PostgreSQL 16 | Empty database migrated on startup | Lost commit acknowledgment, targeted uniqueness conflict, pool exhaustion and backend termination |
| Valkey and Redis | Separate three-primary clusters behind independent Envoy instances | Partial pipeline error, same-slot Lua, proxy restart, readback and rotation |
| OTLP | Collector forwarding to the sample receiver | Correlated spans, logs and metrics |

Host mappings use loopback and fixed per-run ports so Envoy restarts preserve the client
endpoint. The collector forwards to a dedicated temporary listener on the host. The local
suite uses neither production credentials nor live cloud services. Managed failover, IAM,
HyperDX UI queries and VM performance need separate validation.

## Check a native pool locally

From the repository root, use the [offline reader](../deploy/README.md#offline-pool-readiness)
with redacted input. Run its tests and the isolated API suite separately.

```sh
make cp-release-test
make cp-local-check CP_GROUP=api
```

The first command runs offline tests with synthetic inputs. The second
starts disposable services and runs the ignored API and lifecycle tests.
Cache the [container images](stack.py) and Rust dependencies before working
without network access.

Run `make cp-local-check` with the default group to exercise both
backends. Check the following results separately in `tests.log`.

- Redis must pass `--test box_lifecycle -- --ignored`.
- Valkey must pass `make cp-api`, including the native HTTPS account
  test and `create_trace_crosses_native_dispatch`. `CP_GROUP=api`
  exercises only Valkey.
- The default and Autoscaler groups run `certificate::tests::bootstrap`
  separately with a test schema and simulated instance evidence.
  Require one pass and zero ignored tests.

| Check | Local evidence | Still requires direct verification |
| --- | --- | --- |
| [Release inputs](../deploy/tests/test_readiness.py) | Missing and conflicting observations, API setting references and slice differences on both replicas | Actual mounted files, process settings and source mappings |
| [Runner startup](../deploy/tests/test_native_boot.py) | [Package verification](../deploy/tests/test_package_boot.py) precedes certificate checks and disk mounting. A failed capacity check leaves a fresh disk unbound. | VM identity, storage, registration and current capacity |
| [Database schema](../api/src/store/accounts/tests/schema.rs) | The historical four files and the full candidate both lack account tables. Only the candidate contains `0005_runner_certificate.sql`. | Tables and permissions on the selected primary |
| [HTTPS access](../api/src/service/tests/accounts.rs) | Synthetic accounts, organisation isolation, permissions, connection reuse and cache expiry | Actual account access and upstream availability |
| [Box limits](../tests/tests/box_lifecycle.rs) | CPU, memory and disk boundaries, two API instances competing for one grant and release after Delete | Approved limits and current usage |
| [Waiting requests](../tests/tests/box_lifecycle/native.rs) | HTTP Create, Pod queue entries and Autoscaler demand through Envoy | Actual Pod discovery, grants and scaling actions |

Both the empty-schema check and the account fixture apply every candidate
SQL file in filename order. Fixture setup cannot establish the
[native initialization order](../deploy/README.md#environment-selection-and-recovery)
or prove the selected primary has the right migration ledger.

The HTTPS tests use a protected operation to
check authentication and cache expiry. A successful configuration read
alone cannot establish the caller's identity.

Look for `native::autoscaler_waiter_slice_00` through
`native::autoscaler_waiter_slice_15` in `tests.log`. Each case exercises
three independent exits from a one-slot queue.

| Trigger | Original request and retry | Effective demand after exit |
| --- | --- | --- |
| Stop frees capacity | 201 with the same Box | 0 |
| A peer lowers the grant before Stop | 429 `resource_exhausted` | 0 |
| The queue deadline passes | 503 `no_capacity` | 0 |

The [cancellation test](../tests/tests/box_lifecycle/native.rs) pauses the
owner's next command, including a poll, so the peer can finish first.
The [queue write](../api/src/store/operation.lua) releases the slot when
the request leaves `Waiting`.

```text
Owner API and test proxy              Queue shard                 Peer API
Forward Cancelling ─────────────────► revision r
                                      slots in use 1 → 0
Hold the next owner command           Done, revision r+1 ◄──────── commit
Check Done and zero slots in use ◄─── within 1.5 seconds
Resume and send the same Done ──────► no second release
```

Timeouts identify the slice, exit path and expected condition.

### Delayed queue writes

The three `queue::delayed_queue_` cases give one slice two seats and one
queue slot. A keyed Create consumes one seat and fills the host. The
second request has six seconds, including 4,850 ms reserved for execution.

The [proxy](../tests/tests/box_lifecycle/queue/proxy.rs) waits until
both the process and shard clocks reach the queue deadline. It forwards
the selected operation while the execution budget is still live.
It pairs commands with replies in order, including handshakes, and drains
the connection after API shutdown.

- Allow two seconds for enqueue and three seconds to observe the pause,
  including a peer's expiry when applicable.
- Each case has a 20-second deadline through normal shutdown.
- After a failure, owner and fixture cleanup each have a separate
  two-second limit.

Require both the completed write and the first script reply.

| Delayed transition | First script reply | State after HTTP 503 `no_capacity` |
| --- | --- | --- |
| Admission | `expired` | No target record, queue entry or change in quota revision |
| Promotion after Stop | `expired` | Waiting revision + 2, terminal 503, same response on replay |
| Promotion after a peer completes expiry | `conflict` | Same terminal record and expiration through replay |

The [independent reader](../tests/tests/box_lifecycle/queue/state.rs)
checks each receipt mapping, index, quota revision and physical queue.
An enqueue and exit each increment the quota revision once. An extra
hold and return cannot hide behind a final count of zero.

A rejected promotion must leave no host attempt, even a closed one.
Check the Runner's ledger, SQLite submissions and runtime starts
separately. Only the first Box starts.

Run the proxy fault tests with `make cp-test`. Look for the script
and quota [controls](../tests/tests/box_lifecycle/queue/controls.rs)
in both backend sections.

The tests supply Pod identities and use an in-memory runtime. They check
the [queue contract](../api/README.md#how-the-autoscaler-reads-waiting-requests)
with real PostgreSQL, SQLite, Redis and Valkey. A passing run cannot certify a
deployed pool or authorize a rollout.

## Local service coverage

Use `make cp-local-up CP_GROUP=clickhouse`, then
`make cp-integration CP_GROUP=clickhouse` and `make cp-local-down`.
The project starts ClickHouse and a second Collector with a database exporter.
Tests query logs, spans and gauges using a temporary local user. The API group
also checks the original SDK trace through that database and looks up the API
request audit by event ID in the same ClickHouse logs table. Commerce and GCS
use loopback protocol servers. The full suite repeats admission, alignment, entitlement
cache and creation checks against the separate Redis Cluster through Envoy.
