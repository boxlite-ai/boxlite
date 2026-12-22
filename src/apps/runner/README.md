# Runner prototype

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

The harness supplies the isolated Envoy endpoint and Pub/Sub emulator to
`tests/clients.rs`. The test starts a simulated Box through tarpc and SQLite,
writes and reads the Runner snapshot and auto-stop deadline, and verifies
that the API's ledger was untouched. It also round-trips an artifact through
a local GCS protocol server and records a usage event before acknowledging it.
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
