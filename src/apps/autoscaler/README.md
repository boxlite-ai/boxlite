# Next-pool Autoscaler

`autoscaler-next` runs as two replicas in namespace `cp-ENV`. The service
requires the incrementally migrated database, the initialized pool row, an
existing `autoscaler-next` Kubernetes Lease and Workload Identity. The example
below is independent of this service.

## Native Runner enrollment

Follow the [ultra bootstrap guide](../deploy/certificates/README.md) and apply
`0005_runner_certificate.sql` before setting `CP_RUNNER_ISSUER=1`. Both
replicas serve private HTTPS on port 8443 independently of the Lease. Each
holds a constrained Runner intermediate and a separate HTTPS key. The root
signing keys stay offline. The VM generates and keeps its RPC private key.

First issuance requires a signed CSR, a GCE identity token bound to that
request and live VM evidence matching a successful insert in the creation
plan. A VM may boot before reconciliation observes the operation. In that
case the issuer returns 503 and the host retries the same request. A committed
response is recoverable from PostgreSQL on either replica. The enrollment
table holds public certificates and identifiers only. A conflicting key,
expired enrollment or active drain blocks bootstrap. This path does not
authorize renewal, revocation or VM deletion.

## Service and clients

Build with `make cp-build CRATE=cp-autoscaler`. The deployment job mounts a
JSON file at `CP_SCALER_CONFIG`. Set `CP_ENV`, `POD_UID`, `CP_DATABASE_URL`,
`CP_VALKEY_URL`, `CP_API_TOKEN`, `CP_SCALER_PEERS` and three distinct
`CP_SCALER_{READ,OPS,RELEASE}_TOKEN` credentials. Use a private network for
port 8081. Health routes on port 8080 are `/live`, `/ready`, `/leader` and
`/config-version`. Both replicas sample the pool. Only the Lease holder with
the matching database term can authorize writes. SIGTERM and SIGINT stop
admission and allow bounded shutdown.

A new configuration takes effect after a full directory and inventory read.
The same version must carry the same settings. Newer versions cannot change
environment, network origins or project. Start in observe mode with no stable
pointer, then use the [release job](../deploy/README.md) to bind a verified
empty pool. The `scale_out` mode permits expansion and `auto` additionally
permits safe retirement. Both require the regional launch flag for creation.
Multiple machine types use the embedded GLOP model with Python and OR-Tools.
Every result, including the fallback allocation, must pass integer capacity,
placement, budget and price checks.

Set `CP_SCALER_URL`, `CP_REGION` and the role-specific `CP_SCALER_TOKEN` in a
private operations shell. Examples of read-only commands follow.

```sh
cp-scaler status --env dev
cp-scaler status --env dev --request-id "$REQUEST_ID"
```

Operations accepts `reserve --count N`, `scale --count N`, `auto`,
`suspend-scale-in`, `resume-scale-in` and `drain --runner ID`. Supply
`--env ENV --request-id UUID --reason TEXT` and optional `--ttl 30m` for
temporary changes. The release credential owns `pause`, `renew`,
`set-stable` and `resume`. A timed-out mutation requires a receipt lookup
using the original request ID. Expired pauses stay in force.

On takeover, reconcile any submitting, growing or deleting plans before
authorizing new work. Unknown outcomes keep their reservations. Unsent
intents may be cancelled and recomputed. A pending delete requires evidence
about the original instance, disk and credentials. A lost stop or resume
acknowledgment requires a matching API fence and fresh Runner evidence.

For scale-in, the plan keeps the stop revision until the API confirms
retirement. For example, after stop 42 the API can issue retirement 43.
Only a fresh snapshot with `retiring=1`, `retired=1` and
`applied_control_rev=43` from the same process, matching registration,
ledger and API inventory can advance that plan to deletion. A report for
42 or a report owned by another plan leaves the VM protected.

## Recover a drain plan

Both manual and automatic plans record `empty_only: true` in the original
`request_spec`. A manual plan shares its request UUID. An automatic plan
has two distinct version 4 UUIDs and sets `automatic: true`.

A missing policy or inconsistent origin blocks execution. Keep the policy separate
from the [HTTP target](../crates/contracts/src/runner/drain.rs).

Delegated replacements carry their release and candidate request UUIDs
instead of the empty-host policy. Only the delegated executor can submit
the deletion for those plans.

When upgrading from a writer that omits `empty_only`, the new writer
cannot cancel or resume drains that lack the original policy. Never
add the flag to a stored request.

1. Prevent new manual and automatic drains until the old writer exits.
   `suspend-scale-in` still permits manual drains.
2. Let the old writer settle existing plans. For each pool, run
   `cp-scaler status --env ENV --region REGION` and require
   `verified=true`, `unresolved=false` and `inflight=0`.
3. Defer handoff if either source of new drains remains active or
   any check is missing or fails.

[Status](src/admin.rs) reads plans before [inventory](src/reconcile/verify.rs).
A drain created between reads can yield `unresolved=false` and `inflight=1`.
Even a clean result cannot prevent a later write.

On takeover, the next writer reads the current plan from PostgreSQL.
A request accepted before takeover can finish before its result reaches
the plan. A new request from the old writer is rejected.

After a lost reply, match the plan owner and original instance to the
current registration and the same process's heartbeat. If the Runner
already applied the decision, record its revision without resending it.

If the same process still reports the previous revision, the current
writer can retry the recorded decision before evaluating fleet capacity.
The controller leaves the plan unchanged for that cycle. It waits for
the matching heartbeat to enter the ledger before counting the Runner.

Before refreshing cloud quotas, the writer checks VM creation records
and handles pending deliveries, expired drains and cancellations. A
quota outage cannot strand those plans. The writer ends that cycle
without starting a drain, expanding the pool or issuing a deletion.

After a confirmed stop, `suspend-scale-in` moves an automatic drain
without an expiry to `cancelling` even during a quota outage.
The writer retries a pending control first.

Suspension also applies to an authorized release drain.
A manual drain keeps its own deadline.

Completing a resume requires both Create and Start admission. A full
launch queue closes both until a fresh heartbeat reports room.

When a drain expires in `draining`, persist `cancelling` before resuming.
Starting from revision 1, the first decision in the Runner's cache slot
determines the next step.

| First decision | Next step |
| --- | --- |
| Cancellation publishes revision 2 with `draining=false` | A delayed stop expecting revision 1 fails. Confirm revision 2. |
| Stop publishes revision 2 with `draining=true` | Confirm the stopped process, then resume at revision 3. |

If the stop was published but never reached the Runner, retry revision 2
even if cancellation or a pool pause has begun. Wait for the original
process to confirm revision 2 before requesting revision 3. The writer
can inspect the applied decision in both `cancelling` and `resuming`
after the drain deadline.

For a pending deletion, [reconcile](src/reconcile/retire.rs) uses the
project, zone and original decimal VM ID. Together with the environment,
these fields determine the [stable Runner UUID](../crates/clients/gce/src/lib.rs).
Both services recalculate it.

The deletion UUID identifies the request and the operation name identifies
the receipt. Recovery only reads cloud state.

Compute and the API must agree on the operation even if the previous
writer lost the receipt. A missing or different ID leaves the plan in
`deleting` without issuing another delete.

The saved data attachment must match the original registration. The trusted
inventory checks the numeric identities and disposition of both disks.

| Observation | Decision |
| --- | --- |
| No unique successful delete operation for the request, an inconsistent receipt or a partial page | Keep the plan open. |
| The original ID still exists, or a different ID occupies the same name | Stop before requesting revocation evidence. |
| The original ID has disappeared and the matching operation succeeded | Ask the [Runner API](../api/README.md#private-runner-requests) for disk and credential outcomes. |
| A disk changed identity, a retained disk lacks handoff or revocation remains unverified | Keep the two outcomes separate. Only complete evidence allows settlement. |

For example, if VM `101` is replaced by VM `102` named `runner-a`,
the original operation must still identify `101`. Reconciliation never
deletes `102` or sends a second delete for `101`.

## Fixed-time example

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

`examples/handoff_local/handoff.rs` models namespace, pool, pod identity and a unique term per
acquisition. The in-memory Lease serializes transitions within this example.
Legacy and next use separate holders and cannot renew each other's terms.
Only the current next leader can submit or mark delivery. The database update
also checks the saved identity, status and revision. The service uses Kubernetes election and a database writer term. The example uses an in-memory election.

`Cloud` in the same module is the replaceable interface. Its only implementation
uses `cp-http` with the listener it binds to `127.0.0.1:0`. The listener retains
requests in memory for the scenario. No cloud endpoint, ambient credentials,
VM creation or deletion is involved.

Run `make cp-test CRATE=cp-autoscaler` for expiry, cancellation, existing
holds, incomplete pages, stale generations, cross-pool isolation, old leader
rejection and receipt mismatches.
