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
