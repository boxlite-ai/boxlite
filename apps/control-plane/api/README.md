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
