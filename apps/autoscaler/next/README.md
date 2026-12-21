# New-pool scaling example

Run `make cp-autoscaler` without endpoint variables for the fixed-time example.
The clock enters `effective` and `assess` as milliseconds. Replace the
synthetic input with a complete directory and one consistent snapshot per
host. Duplicate pages must agree. Missing queue rows invalidate the
calculation.

Of ten queued items, five fit the remaining grant. The ready host has room
for two. The full, stale and draining hosts contribute no spare capacity.
Expect a deficit of 3000 millicores, 1536 MiB and 3072 bytes, or one host.
A stale sample blocks scale-in. A confirmed drain sample still requires
inventory and ownership checks before removal.

## Verify handoff locally

```sh
make cp-local-up CP_GROUP=autoscaler
make cp-integration CP_GROUP=autoscaler
make cp-local-down
```

Run the cleanup command even after failure. The fixture producer seeds a
unique environment in Valkey. The reader fetches the region, registration,
snapshot, ledger, queue and quota twice through Envoy. The writer stores each
regional batch in PostgreSQL before submitting it. The fixture records the
environment and pool as a delimited prefix of `plan_id`. Each batch has one
immutable request ID, region and target count.

The command checks two cases, each with its own loopback server and plan.

1. The first leader receives the receipt and commits delivery. A standby
   takes over and finds no pending work.
2. The server records the POST and closes the socket before sending headers.
   The original leader loses its Lease. The successor discovers the pending
   row in PostgreSQL and issues a GET using its saved request ID. The returned
   plan, request ID, region and target must match before it can record delivery.

Both cases assert one POST, one delivery at revision 2 and no unfinished row
on a second check. Only the second case expects a GET. An absent or conflicting
receipt keeps the plan pending and stops this run. This also applies to a
crash between the database insert and the POST.

## Simulation boundaries

`src/handoff.rs` models namespace, pool, pod identity and a unique term per
acquisition. The in-memory Lease serializes transitions within this example.
Legacy and next use separate holders and cannot renew each other's terms.
Only the current next leader can submit or mark delivery. The database update
also checks the saved identity, status and revision. There is no PostgreSQL
lease table. A real distributed deployment would need Kubernetes election,
renewal and loss handling.

`Cloud` in the same module is the replaceable interface. Its only implementation
uses `cp-http` with the listener it binds to `127.0.0.1:0`. The listener retains
requests in memory for the scenario. No cloud endpoint, ambient credentials,
VM creation or deletion is involved.

Run `make cp-test CRATE=cp-autoscaler` for expiry, cancellation, existing
holds, incomplete pages, stale generations, cross-pool isolation, old leader
rejection and receipt mismatches.
