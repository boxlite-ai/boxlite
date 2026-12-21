# New-pool scaling example

Run `make cp-autoscaler` for the fixed-time example. The clock enters
`effective` and `assess` as milliseconds. Replace the synthetic input with
a complete directory and one consistent snapshot per host. Duplicate pages
must agree. Missing queue rows invalidate the calculation.

```sh
make cp-local-up CP_GROUP=autoscaler
make cp-integration CP_GROUP=autoscaler
make cp-local-down
```

Run the cleanup command even after failure. The fixture producer seeds
a unique environment in Valkey. The reader fetches the region, registration,
snapshot, ledger, queue and quota twice through Envoy. The plan writer uses
PostgreSQL. Lease ownership and cloud delivery are simulated.

Of ten queued items, five fit the remaining grant. The ready host has room
for two. The full, stale and draining hosts contribute no spare capacity.
Expect a deficit of 3000 millicores, 1536 MiB and 3072 bytes, or one host.
A stale sample blocks scale-in. A standby skips delivery and the next leader
reuses the committed plan. No cloud requests are issued.

Run `make cp-test CRATE=cp-autoscaler` for expired requests, cancellations,
existing holds, incomplete pages and stale generations. A confirmed drain
sample still requires inventory and ownership checks before removal.
