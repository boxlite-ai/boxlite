# HTTP prototype

Run `make cp-test CRATE=cp-api` from the repository root for the existing
Rust REST client and loopback tests. The tests bind ephemeral ports, use a
test-only bearer verifier and shut down the listener and WebSocket tunnels.
The client creates a Box, runs a synchronous command and stops the Box. Other
tests reject duplicate idempotency headers, check the legacy request fingerprint,
enforce request limits and relay binary and control frames over an upgraded socket.

For isolated dependencies, use `make cp-local-up`, `make cp-api`, then
`make cp-local-down` with the same local run directory. The admission test
uses distinct synthetic Runner and organisation IDs in the local environment.
Do not point it at existing data.

## Service boundary

Implement `Backend` and bind it with `HttpServer::bind`. Authentication receives
a bearer token. Authorise each operation and check the current Box owner before
opening a session. The attach hook must return the upstream socket after a successful
WebSocket upgrade. The default hook denies access. The HTTP layer enforces
bounded request bodies and concurrency, adds a request ID and limits shutdown time.

The prototype accepts single-scope paths and an optional organisation ID prefix.
The backend receives the generated create operation ID and the request fingerprint
separately. A failed write can outlive its HTTP caller. Reconcile against the
primary and the original Runner before deciding how to finish it.

## Admission and capacity

`backend::admission` uses the local environment and quota slice 07. The Lua
scripts expect version 1 quota grants and valid timestamps. Enqueue when no
candidate is available. Only the owning pod with the current operation revision
may dequeue or cancel. `reserve_candidates` keeps the organisation hold when a
candidate definitively closes the old attempt before dispatch. A communication
error stops the loop and preserves evidence for reconciliation.

Use `apply` for both piggybacked events and independent reports. A gap ends
the contiguous prefix. An invalid binding prevents the pending prefix from
being published. Only call `settle` after the primary has confirmed the matching
terminal result. Failure also requires evidence that resources were released.

## Connect a service

Follow [the end-to-end test](../tests/tests/sdk_runner_flow.rs) for initialization and shutdown.
The verifier in `backend::registration::register` supplies the trusted VM,
disk, placement, epochs and control revision. The test uses a local proof.
An older retry cannot reopen a draining host. Retry the same registration
to repair a missing regional index entry. Establish a verified ledger before
enabling dispatch.

Reuse [Commerce](COMMERCE.md) and verify caller permissions even on a cache
hit. This example has one region, quota slice 07 and grant version 1.
Call `requeue` only after confirming the host attempt closed and its quota
hold was returned. The new queue position preserves the original deadline.
Call `alignment::adopt` when a new physical sample arrives. A sample ahead
of the contiguous ledger must wait for capacity reports. More than 4096
uncovered accepts can require an up-to-date sample. Reconcile a lagging
legacy ledger with no estimate index before reopening dispatch.

Share one `lifecycle::Writer` per process. A solitary creation goes straight
to PostgreSQL. Queued items can share a bounded transaction. An ambiguous
commit requires primary verification. Drain the writer before closing the
database. Write [request audit records](AUDIT.md) asynchronously to stdout. Send telemetry to the
OpenTelemetry Collector over OTLP. The API does not connect to ClickHouse.
