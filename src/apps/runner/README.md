# Runner

## Native Runner

`cp_runner::next::Runner` owns the SQLite journal, lifecycle scheduling,
delivery, capacity reports, heartbeats and recovery. The `cp-runner` binary
uses this implementation. The protocol lives in `cp_contracts::dispatch`.
Use a separate listener and data directory for it. A prototype registration
uses field 13 for a different value.

Run the self-contained tests from the repository root:

```sh
make cp-test CRATE=cp-runner CP_TEST_ARGS='--lib next::'
```

For just the four-operation TCP test, select
`--lib next::tests::api::api_mock_tcp_create_stop_start_destroy`.
The [mock API](src/next/tests/api.rs) registers the Runner and drives
Create, Stop, Start and Destroy through the dispatch client. It checks
inventory, capacity events and result confirmation after each operation.
Stop retains the disk; Start reuses the instance with a new run epoch.
Destroy leaves four acknowledged events and no allocated resources.

These tests use temporary SQLite files, two TCP dispatch clients, a reporting
server and a Redis pipeline recorder. Child processes exercise journal
replay and SIGTERM while a create is blocked and a stop is waiting.
On macOS, the local Runtime test exercises inventory,
deferred cleanup, exclusive locking and removal without booting a VM. The
process evidence in this test comes from temporary files.

`ListUnconfirmedResults` returns an `EncodedResultPage`. Its repeated
field 1 holds the original encoded `ExecutionResult` messages, including
fields unknown to this process. Call `into_typed()` to read the recognized
fields. Use the original bytes when forwarding a page.

### Host integration

The binary targets Linux x86_64 with KVM. Supply a native-capable
`boxlite-shim` and matching guest in `BOXLITE_RUNTIME_DIR`, an absolute path
to the ELF guest kernel in `VMM_KERNEL`, and the Redis endpoint in
`RUNNER_REDIS_URL`. The host controls kernel selection. Runtime creates the
QCOW2 overlay and the native shim opens it through the VMM block backend.
Runner accounts for the reserved disk size, including while stopped.

To run the same mock API against a real shim, use a Linux x86_64 test
host with `/dev/kvm`, the runtime paths above, access to `alpine:latest`
and a writable cgroup v2 hierarchy. Set `RUNNER_CGROUP_PARENT` to the
absolute BoxLite cgroup parent used by Runtime. The test uses a temporary
home and checks the QCOW2 v3 header after Stop and directory removal after
Destroy. The API and Redis remain local test doubles.

```sh
make cp-test CRATE=cp-runner CP_TEST_ARGS='--lib next::tests::api::api_mock_tcp_native_shim_qcow2 -- --ignored --exact'
```

The launcher must verify the data volume is mounted and writable before
starting Runner. Pass a private JSON file matching `Config` in `src/main.rs`:

```sh
make cp-run CRATE=cp-runner CP_RUN_ARGS='--bin cp-runner -- /path/to/runner.json'
```

- Use a dedicated absolute `data_dir`. It contains `runner.disk` (the
  expected `disk_identity`), `runner.sqlite`, and the `runtime/` home.
  Never repoint an existing journal at a different home.
- Set `cgroup_parent` to Runtime's BoxLite cgroup v2 directory. Runner
  reads `<cgroup_parent>/<instance_id>/cgroup.procs` and checks the instance
  directory independently. Missing process evidence keeps capacity charged.
- Supply the provisioned physical capacities, `host` metadata, `identity_proof`
  as a byte array, `capabilities`, `runner_id`, `environment`, and `listen`
  and `api` socket addresses. Only expose the listener to trusted control
  plane peers. Deploy transport authentication outside this process.
- Choose `queue` and independent `results` and `events` budgets, each with
  `items`, `bytes` and `age_seconds`. Hitting a budget pauses creates and
  starts. Confirming a result reclaims the operation input and result
  payloads while retaining its fingerprint and outcome. Capacity events
  remain until the API acknowledges a continuous prefix of the same stream.

For upgrades, wait for the old process to exit before launching its replacement.
Registration acquires the Runtime home lock before announcing the new
process. `RuntimeBuilder::build_with_deferred_sweep` returns a one-use
cleanup handle. Recovery reconciles accepted operations and outstanding
cleanup, then protects all bound instances outside `CLEANING`. With a
nonempty protection list the shared shim cache and global socket sweep
are skipped. A journal gap or allocation mismatch leaves starts disabled:
inspect `service_health`, `ListInstances` and `ListUnconfirmedResults`
before attempting repair. On SIGTERM the process drains accepted work;
an unfinished operation remains in the journal for the next process.

## Prototype

Run `make cp-runner` at the repository root. The example creates an isolated
temporary SQLite database and binds ephemeral loopback ports. Its API stand-in
submits A and B in one batch. The simulated runtime starts A and fails B after
300 ms. The test executes a command against A, stops it twice and restarts
the Runner with the same journal. It verifies byte-for-byte result replay and
the contiguous capacity stream before deleting the temporary directory.

Expected output includes `A ACK STARTED, B ACK FAILED` and
`capacity confirmed 4/4, stopped disk retained`. Use `make cp-test CRATE=cp-runner`
for rollback, expiry, conflicting attempts, control versions and disconnects.

## Integration

Call `Runner::open` with a file path and the assigned identity, epochs and control
revision in `Settings`. Every writing connection verifies WAL and FULL before
accepting a request. Set `report_to` to the API capacity receiver for autonomous
retry. A stale or future acknowledgement cannot discard the local event prefix.
Stop the returned RPC server before awaiting `Runner::shutdown`.

The sample runtime echoes execution payloads and injects a launch failure for
the byte string `fail`. It runs no tenant commands. SQLite records accepted
work before launching. A crash after acceptance can leave a pending attempt.
The caller must reconcile that attempt with runtime inventory before proceeding.
The journal does not infer success from acceptance or replay a side effect.

## Local inventory

`Connection::list_inventory(None, 128)` starts a scan. Continue with each
`next_cursor` until it is absent, including after a short or empty page.
Each page scans at most 512 attempts plus a lookahead row. The initial
event position excludes later admissions. Attempt state is read at page time.
Only accepted work pending verification (`ACK`), active instances (`STARTED`)
and stopped instances retaining disk (`STOPPED`) appear. A stopped entry
carries the original reservation. Its CPU and memory are no longer allocated.

Result expiry does not remove inventory. A restarted Runner returns its
current host epoch on the page and the original epoch in each reservation.
A rejected or interrupted scan must be restarted and reconciled before cleanup.
Never infer deletion from absence alone. Run `make cp-test CRATE=cp-runner`
for coverage of stale cursors, restarts, disk retention and privacy.

## Runner client integration

Run these commands from the repository root with Docker Compose available.
Use the same run directory throughout. Run the cleanup command even if a
test fails.

```sh
make cp-local-up CP_GROUP=runner && make cp-integration CP_GROUP=runner
make cp-local-down CP_GROUP=runner
```

The harness supplies the isolated Envoy endpoint to
`tests/clients.rs`. The test starts a simulated Box through tarpc and SQLite,
writes and reads the Runner snapshot and auto-stop deadline, and verifies
that the API's ledger was untouched. It also round-trips an artifact through
a local GCS protocol server. The compatibility field `pending_exec_events` stays zero.
The test needs no cloud credentials.

Run `make cp-telemetry` to verify per-item trace propagation. The Runner
measures SQLite admission, runtime startup through terminal persistence,
and result replay separately. Duplicate admissions do not start a new runtime.

## Heartbeats and idle deadlines

Create one `heartbeat::Heartbeat` per registered Runner process. Register
each verified local run with `start`, then call `activity` with the latest
session state before admitting exec or attach. A refused activity must
not reach the runtime. Set `policy` to `None` to disable auto-stop.
Use `retire` on stop, deletion, migration out or loss of verified ownership.

Call `flush` with the latest RunnerSnapshot on each heartbeat. Only a new
physical sample advances `snapshot_seq`. A failed or unconfirmed write
leaves the latest change per Box and run epoch pending. Recheck registration
after rejection and use a higher heartbeat sequence on retry. After restart
or index loss, reconcile local ownership, last activity and sessions, then
call `rebuild` before publishing. Skip uncertain runs until verified.

The module keeps activity in process memory. `try_stop` checks the local
deadline, identity, policy and session guards together and enters stopping
once. The caller owns the runtime stop and recovery if it fails. The tests
cover local exclusion and real Valkey writes through Envoy. They use a
synthetic registration and physical sample. They do not run a background
API index scanner, an automatic heartbeat timer or a native runtime stop.
