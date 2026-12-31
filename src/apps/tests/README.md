# Cross-service checks

The virtual workspace includes `cp-integration-tests` for integration tests and the [trace example](examples/trace.rs).
Its targets use service crates through development dependencies, keeping
service-to-service imports out of production code.

| Target | Boundary |
| --- | --- |
| [clickhouse](tests/clickhouse.rs) | Disposable tables from the pinned exporter schema, trace filters and metric units |
| [collector](tests/collector.rs) | OTLP export, log and span correlation, gauges and redaction |
| [box_lifecycle](tests/box_lifecycle.rs) | Rust SDK and HTTP through the typed Runner, host ledger, SQLite admission and PostgreSQL. Includes lost poll and commit replies |
| [api_runner_kvm](tests/api_runner_kvm.rs) | HTTP lifecycle and synchronous exec through Runner, native KVM boots and QCOW2 persistence. Run separately with `make cp-api-runner-kvm` |
| [sdk_runner_flow](tests/sdk_runner_flow.rs) | REST SDK, API admission, RPC, simulated Runner, PostgreSQL commit and correlated telemetry |

Run `make cp-test CRATE=cp-integration-tests` from the repository root for
the self-contained tests. Run `make cp-local-check` to also exercise the cases
that require [isolated services](../local/README.md).

### Native scheduling checks

The lifecycle harness runs the API and Runner over loopback TCP. It uses
real SQLite journals and disposable PostgreSQL and cache services.
`box_lifecycle` uses an in-memory runtime so it can inject faults and
control when an operation finishes.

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
- [Exec cache](tests/box_lifecycle/exec_cache.rs) runs two HTTP APIs with
  separate local hints, shared Valkey and PostgreSQL, and a native Runner.
  Session-local account tables exercise the API key lookup. PostgreSQL's
  prepared statement counters distinguish key lookups from Box-only reads.
  The latency test includes loopback HTTP and an in-memory runtime.

#### Private Runner operations

Run `make cp-local-check CP_GROUP=all` for the
[Runner operations tests](tests/box_lifecycle/runner_operations.rs) with
Redis and Valkey. The Autoscaler client uses a loopback HTTPS listener,
a test CA and the service name on its certificate.

The test verifier binds each grant to the allowed request bytes and
action. The service's default authority remains closed.

A relay drops the encrypted reply after request authorization. A different
API checks the plan and the same Runner process reports the applied revision.
After recovery, separate requests start a retained Box and create a new one.

The [delivery tests](tests/box_lifecycle/runner_operations/delivery.rs)
disconnect the control listener while the same Runner keeps its SQLite
state. After reconnection they check that inspection sends nothing, a
retry preserves both revisions and only the matching heartbeat permits
the plan to advance.

The [disk growth test](../crates/contracts/tests/drain.rs) checks that a
larger mount permits delivery while the ledger keeps the old capacity.

Run `make cp-local-check CP_GROUP=autoscaler` for the
[quota outage tests](../autoscaler/src/reconcile/retire/tests.rs).
Suspending scale-in cancels an automatic drain without an expiry and
leaves a manual drain in place until expiry.
The tests also reject a VM that disagrees with its creation record.

A separate deleting plan tests missing disk and revocation evidence without
a live registration. Cloud observations, executor grants and the guest
runtime are synthetic.

The [handoff tests](tests/box_lifecycle/runner_operations/handoff.rs)
use the Autoscaler plan store and two simulated lease terms. A new stop
or resume from the old writer must fail.

For an accepted request with a lost reply, the next writer has only
inspection rights on the Runner API.
It records the applied revision in PostgreSQL. Two cases race an accepted
stop against cancellation, letting each publish first.

The tests disconnect the Runner during handoff, expiry and a pool pause.
A pausing pool rejects a new stop but can deliver a saved one. The pause
completes only after the Runner confirms recovery and the drain closes.

A loopback Compute service accepts one deletion. The writer saves its receipt, exits
before saving it or loses the connection.

The successor checks the original request UUID and numeric VM ID in all
three cases. A replacement with the same name blocks confirmation.
Conflicting operation IDs or missing revocation keep the plan open.

#### Exec cache hits and misses

The wire tests wait for Create confirmation and the capacity report. They
remove the Runner from the isolated scheduling directory before starting
the measured API. This keeps background reads out of the trace while exec
still looks up the assigned Runner by ID. A TCP relay holds the credential
read until the expected hash reads arrive, then forwards the batch to Envoy.

| Starting state | Expected behaviour for an unkeyed exec by Box ID |
| --- | --- |
| Both hints and shared records present, lease valid | One batch of four reads, zero primary queries, one execution. |
| Credential, route or both absent, hints present | One primary query, refill only the missing records, then hit on the next request. |
| Both shared records and the organisation hint absent | The first request fills the credential. The second checks the route generation and fills the route. |
| Shared records present, either local hint missing | Resolve the remaining keys from shared data without a primary query. The next request uses the four-read batch. |
| Valid lease but no heartbeat | Use the four-read batch and execute once. |
| Registration or ledger missing, or renewal needs a missing heartbeat | Read the full lease and return 503 without executing. After restoration, verify execution and the next four-read hit. |

#### When a peer finishes a queue rejection

The [queue test](tests/box_lifecycle/queue.rs) keeps the original HTTP
request open while a second API finishes the cancellation.

| Step | Initiating API and its cache proxy | Peer API |
| --- | --- | --- |
| 1 | The proxy pauses the requeue write. | Keeps scanning. |
| 2 | The test signals local workers to stop, then releases the write while they drain. | Can claim the cancellation once it appears. |
| 3 | The queue is full. The proxy holds the final write until it sees the same result. | Saves `Done` for the rejection. |
| 4 | The original request returns 429 `queue_full`. | Replays 429 `queue_full` for the same key. |

### HTTP lifecycle on Linux KVM

Prepare the [native Runner prerequisites](../runner/README.md#runner-on-linux-kvm),
including `make cp-native-runtime` and `RUNNER_CGROUP_PARENT`. From the
repository root, start the [local stack](../local/README.md) with just
PostgreSQL and Valkey through Envoy:

```sh
make cp-local-up CP_GROUP=autoscaler
make cp-api-runner-kvm
make cp-local-down
```

If you already have disposable services with the migrations applied, set
`CP_DATABASE_URL` and `CP_VALKEY_URL` to their `127.0.0.1` endpoints with
explicit ports and run only the middle command. Use the Envoy port for Valkey.

The test moves a short-lived child into a temporary cgroup before launching
a VM. It requires permission to move processes and write `cgroup.kill`.
An SSH session can create directories yet lack permission to move processes.

For a delegated systemd user, run the middle command in the user service:

```sh
systemd-run --user --scope make cp-api-runner-kvm
```

Use the same scope for `make cp-runner-kvm` over SSH. Without migration
rights that separate test can pass while a detached shim stays alive.

The test creates an Alpine Box over HTTP. A direct guest probe reads the
Linux boot ID independently of the [synchronous exec API](../api/README.md#synchronous-execution).
Two `POST /v1/boxes/{id}/exec` requests with the same key must return
identical bytes, separate stdout and stderr, and exit code 7. A fresh
command checks that the Box appended its boot ID to disk exactly once.
A command with a 300 ms timeout must return HTTP 408.

After Stop, a fresh exec must return 409 and leave the instance cgroup
empty. Stop releases CPU and memory and retains the QCOW2 v3 disk. Start
must reuse the instance. Another exec must read the single saved line
and the new kernel's boot ID. Both boots must populate the instance cgroup.

Forced Delete must empty the cgroup, remove the instance directory and
leave no allocated resources or unconfirmed results. A subsequent GET
must return 404. The guest probe only connects to the socket of the
instance recorded by the API.

The [harness](tests/support/mod.rs) supplies test identities and inventory,
fixed host samples and a loopback Commerce service. Search for
`TODO(api-runner-kvm)` there to replace these inputs. The KVM target requires
one passing test. Ordinary `cp-test` and `cp-api` runs exclude it.

## Telemetry

The Collector's ClickHouse exporter writes the three signals. The [query helpers](src/telemetry.rs)
use the official Rust client against the isolated loopback endpoint. Only the schema test
creates and drops its own database. Run both checks with
`make cp-local-check CP_GROUP=clickhouse` from the repository root.
