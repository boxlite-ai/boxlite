# Commerce in the typed Box pool

## TL;DR

The API admits each new Box against one organisation grant and reports closed usage periods asynchronously.

## Embed the API

The [native API](README.md#run-the-native-api) owns this setup. It reads
administrator limits from the organisation on the same primary and reuses
the Pod's Commerce client for admission, reconciliation and usage delivery.
Follow these steps when embedding the library in another host.

1. Apply [the migrations](../migrations/) in order. All regions of a pool share
   the primary, the cache namespace and the same organisation limit.
2. Create one [Commerce client](../crates/clients/commerce/README.md) with
   `cp_api::commerce::Commerce::new(public, internal, credentials, config)`.
   Pass a clone to [`Boxes::new`](src/app/boxes.rs). The service attaches the
   shared Valkey client and starts its [background tasks](src/worker/commerce.rs).
3. Implement `Access::box_limits` using the verified organisation record.
   Authenticate and authorise requests even on a cache hit. The API uses
   the lowercase, hyphenated organisation UUID for the optional path prefix,
   operation IDs, quota keys and balance decisions.
4. Stop the listeners, call `Boxes::shutdown`, then close the shared clients.

Use a new pool. The migration adds columns for exact specifications and open
intervals without inferring starts or ownership from existing data.
Running two independent pools against one organisation limit would double
the available grant.

## Admission

A subscription and the public catalog share a deadline of at most 30 seconds
across [the process and Valkey](src/commerce.rs). Concurrent requests share
one subscription loader per organisation and one catalog loader per API.
Valid local hits return before joining a pending load. Only the loader
prepares Valkey and HTTP requests, after releasing the cache mutex.
Waiters recheck the version and deadline before applying their own
administrator limits. A missing active plan triggers one catalog refresh.

Concurrent callers requesting the same version and read mode share the
failure category. Catalog callers share failures only for the same refresh
mode. The API does not cache failures. A later call can retry immediately,
and a waiting caller can take over if the loader is cancelled.

An empty subscription or a suspended plan uses the first
catalog entry for the Box count. Only an explicit `concurrencyLimit: null`
means unlimited, while zero denies new Boxes.

A nondefault administrator limit replaces all three per-Box limits. Defaults
are 4 vCPU, 8 GiB of memory and 10 GiB of disk. An unverified entitlement
blocks new grants while permitting keyed replay.

```mermaid
sequenceDiagram
    participant A as API
    participant V as Valkey
    participant R as Runner
    participant P as PostgreSQL
    A->>V: Check replay, authorisation and operation revision
    alt Waiting for capacity
        A->>V: Take a queue position only
        A->>A: Recheck eligibility and select a host
    end
    A->>V: Bind the candidate and hold one organisation grant
    A->>V: Reserve host resources
    A->>R: Submit Create
    R-->>A: Journal receipt, capacity events and terminal result
    A->>P: Commit owner, original specification and start time
    P-->>A: Commit or verified readback
    A->>V: Convert the matching hold to used
    Note over A,V: A peer can finish the same operation after an interruption
```

For example, two APIs see one grant left. The first successful
[operation script](src/store/operation.lua) reserves it. The second request
receives `429 resource_exhausted`.

Stop retains the grant, Start reuses it,
and only a confirmed Delete releases it in the original creation slice.
A late Create confirmation cannot restore an already deleted owner.

| Evidence | What it proves |
| --- | --- |
| `quota_hold_id` and Box ID | Which provisional organisation grant belongs to this operation |
| Runner hold and contiguous `seq` | Which host resources have been accounted for |
| Primary ownership and execution proof | Which candidate may become an owner |
| Commerce `eventKey` | Which completed interval can be retried safely |

### Changing the grant

Configure all 16 [Autoscaler slices](README.md#how-the-autoscaler-reads-waiting-requests)
for a fresh pool. An operation ID starting with `b` uses slice `11` for
queueing, allocation and repair, and bit 11 in the request mask.
The version issuer and the allocator share one authorisation record on slice `00`.

Each request registers its slice in `begin`. Within one API process, callers
with the same organisation, quota version and round share the work from
freeze through finish. If the caller doing that work disconnects and its
task is cancelled, a waiter can resume the round. Each caller retries its
own admission against the resulting grant.

1. The API [allocates an authorisation version](src/commerce/cache.rs)
   before fetching a subscription. A late loader cannot replace a newer
   publication. The pinned `entitlements` API still requires the requested version.
2. The [allocator](src/store/quota/allocation.rs) freezes new holds across
   all 16 slices, counts owners and holds, then splits free capacity evenly.
   A downgrade preserves existing Boxes and blocks new ones while usage
   meets or exceeds the limit.
3. Slices requesting grants in this round take priority for any remainder.
   Publishing one immutable plan clears the temporary request mask.
4. A peer can complete an interrupted install and close any damaged
   slice for repair. The operation script checks local grant, expiry and
   version after each distribution, including the final retry.
5. The [repair path](src/store/quota/recovery.rs) compares primary ownership,
   queue membership and pending operations in batches of 128. A revision
   change invalidates the read. Incomplete evidence keeps the slice closed.

### Recovering a damaged slice

The [operation check index](src/store/operation.rs) keeps reconciliation
deadlines at nonnegative scores. Negative scores record the sizes of each
organisation's nonempty pending and owner indexes separately. A counter
reset to zero cannot hide a missing index while this evidence survives.

| Evidence | Recovery |
| --- | --- |
| Counts lost, pending index intact | Match the operation records against the queue and primary owners |
| Owner index missing | Rebuild from primary owners, including stopped Boxes |
| Pending index incomplete | Scan the affected slice in bounded pages, return only this organisation's checks and verify every missing operation |
| Evidence missing or inconsistent | Keep the slice closed and retry after reconciliation |

For example, a Runner has accepted the last grant when the counters and
pending receipts disappear. The [surviving operation](../tests/tests/box_lifecycle/commerce/recovery.rs)
still consumes the grant, so a competing Create gets 429.

This repair requires a surviving operation check index. Loss of the entire
cache requires fencing dispatch and reconciling Runner state before admission.

### Concurrent queue repair

Two APIs can rebuild the same missing queue count. The pending index, its
count, the operation records and queue membership are read separately.
A dequeue between reads can make valid records disagree.

```mermaid
sequenceDiagram
    participant A as API A
    participant V as Redis or Valkey
    participant B as API B
    A->>V: Read two pending requests at revision 4
    opt A peer finishes the repair
        B->>V: Dequeue and settle one Create
    end
    A->>V: Check membership of both requests
    V-->>A: One waiter remains
    A->>V: Read the allocation round and revision together
    alt A peer advanced the round or revision
        V-->>A: Revision 7
        A->>V: Retry admission against the current grant and deadline
    else No evidence of progress
        A->>A: Keep reservations and reject admission
    end
```

Only a mismatch during repair triggers the extra read. The read cannot
grant a Box or extend the retry budget.

With two free grants, the
[concurrent waiters](../tests/tests/box_lifecycle/commerce/queue_repair.rs)
each get one Box. If records are missing and neither the round nor the
revision advances, the API still returns `503 commerce_unavailable`.

## Usage and recovery

The [creation writer](src/backend/lifecycle/writer.rs) opens a period for
a successful owner. A [lifecycle change](src/store/lifecycle/change.sql)
closes it in the same statement that stores the new state and result.

| Change | End of the prior period | Next allocation |
| --- | --- | --- |
| Stop | Running CPU, memory and disk | Retained disk |
| Start | Retained disk | Full specification, next run epoch |
| Delete | Last live allocation | None |
| Daily rollover | Current allocation after 24 hours | Same allocation and epoch |
| Verified guest exit | Running CPU, memory and disk | Retained disk |

### Guest exits and failed state changes

The [observation writer](src/store/lifecycle/observe.sql) uses the same
[Outbox insert](src/store/usage/close.sql) as Start, Stop and Delete.

1. A failed change keeps the open allocation in `usage_before_verify` while
   the Box is in `PENDING_VERIFY`. Replaying that request returns its failure.
2. After [verification](README.md#recover-a-guest-exit-or-a-failed-start-or-stop),
   one statement records the state and cuts the period only if the allocation
   changed. The primary's clock sets the boundary at verification.
3. A changed version or a newer daily boundary prevents the write. If the
   Outbox insert fails, the state stays unchanged and the check can retry.

A stopped Box retains its disk and grant. A failed launch that leaves it
stopped keeps the disk period's start and epoch, even if the run number advanced.

### Delete recovery

When [Delete fails](README.md#recover-a-failed-forced-delete), the API
keeps the original failure for replay. It saves the open allocation's
state in `usage_before_verify` as the Box enters `PENDING_VERIFY`.

```mermaid
sequenceDiagram
    participant A as Reconciling API
    participant R as Original Runner
    participant P as PostgreSQL
    participant V as Original Create slice
    A->>P: Save failed Delete and preserve the allocation
    Note over P,V: The grant remains in use during verification
    A->>R: Request cleanup for the original instance and run
    alt Cleanup succeeds
        R-->>A: Return the cleanup result
    else Runner already cleaned up
        R-->>A: Reject the attempt
        A->>A: Verify the closed attempt, original failure and full release
    end
    A->>R: Check for the instance or residuals by Box ID
    R-->>A: No remaining target
    A->>P: Commit verified cleanup, destruction and the final period
    P-->>A: Commit or matching result on readback
    A->>V: Release the matching Box and Create receipt
    V-->>A: Released or already settled
```

A capacity release alone cannot close the period. While verification is
pending, daily rollover skips the Box and the snapshot worker withholds
the full replacement. Other closed periods can still reach Commerce.

| Outcome | Accounting |
| --- | --- |
| Cleanup also fails | Keep the grant and open period in `PENDING_VERIFY` |
| Running Box destroyed | Close CPU, memory and disk |
| Stopped Box destroyed | Close only the retained disk |
| Outbox insert fails | Roll back destruction and keep the period open |
| Quota release interrupted | A peer reads the committed outcome and retries release without adding a period |

The next complete snapshot omits the destroyed Box.

### Daily rollover and delivery

The daily job skips busy Boxes and processes up to 64 at once. A lifecycle
writer that waited for the same row uses the updated start. Equal boundaries
produce no zero-length event.

The [outbox insert](src/store/usage/close.sql)
splits gaps longer than 45 days and keeps exact CPU, MiB and byte values.

```mermaid
sequenceDiagram
    participant A as Sending API
    participant P as PostgreSQL
    participant C as Commerce
    participant B as Another API
    A->>P: Claim up to 512 due periods for 60 seconds
    P-->>A: Release row locks and return immutable periods
    A->>C: POST /internal/usage-events
    Note over A,C: Response lost
    B->>P: Reclaim after expiry or retry delay
    B->>C: Retry the same events and keys
    C-->>B: Accepted or deduplicated
    B->>P: Acknowledge only its own unexpired claim
```

PostgreSQL plans each [claim](src/store/usage.rs) against the current
backlog. A plan cached while the outbox is empty can scan all pending and
delivered rows to lease one batch of 512.

The [sender](src/worker/commerce/delivery.rs) limits payload size and splits
explicitly rejected batches to isolate bad events. An unconfirmed send
backs off up to 15 minutes. HTTP runs outside database statements.

[Runner retirement](src/store/usage/drained.sql) requires contiguous durable
periods and no open allocation or pending lifecycle intent. Another API can
finish delivering a durable backlog.

## Snapshots and balances

Two independent [database claims](src/store/usage/collection.rs) elect
one sender per task across regions. Each claim expires after 60 seconds.

- Every five minutes, read all allocations at one database cutoff. Send an
  empty list only for a verified empty pool. Withhold unverified snapshots
  and those above 100,000 allocations, and log a warning.
- Publishing slices individually would overwrite the global view. An
  oversized snapshot leaves the balance estimate stale until the next
  complete snapshot succeeds.
- Refresh billing states every 30 seconds. APIs read the last shared
  decision on startup and poll for changes every five seconds.
- A known negative balance blocks Create and Start. Only a verified ZERO or
  POSITIVE clears it. Missing rows, errors and timeouts retain the decision.

Snapshot freshness does not affect confirmed usage or organisation grants.

## Local checks

From the repository root with Docker and Compose, run `make cp-local-check`.
The [lifecycle tests](../tests/tests/box_lifecycle/commerce.rs) use HTTP,
Runner RPC, SQLite, PostgreSQL and Envoy with both Redis and Valkey.
They supply test identities, inventory, fixed host samples, a simulated VM
and a loopback Commerce service.

The [cleanup tests](../tests/tests/box_lifecycle/commerce/cleanup.rs)
cover a successful cleanup request and a Runner restart on the same SQLite
database. Each test stops the original API's recovery tasks after the primary
commits. A second API releases one grant and replays the original HTTP 502.

The [slice checks](../tests/tests/box_lifecycle/commerce/authorization.rs)
move a single grant through all 16 slices. Each Create must record the
operation on the expected slice and leave one used grant with zero holds.
After Delete the same slice must show zero used grants and zero holds.

The cold-start test also reads the authorisation record on `00` after both
APIs return. Its `issued` and `version` fields must match the published
`quota_version` in that successful run.

For a larger database-only run, use an isolated local stack. Allow room for
one million lifecycle rows, the outbox, indexes and write-ahead logs.

```sh
make cp-local-up
python3 -B src/apps/local/with_endpoints.py make cp-test CRATE=cp-api \
  CP_COMMERCE_BENCH_ROWS=1000000 CP_COMMERCE_STOP_ROUNDS=1000 \
  CP_TEST_ARGS='--lib worker::commerce::tests:: -- --ignored --test-threads=1 --nocapture'
make cp-local-down
```

The [benchmark](src/worker/commerce/tests/bench.rs) runs five tasks against
one pool. It times daily rollover and then claiming with simulated
acknowledgments. It checks every interval and expects zero outstanding rows.

The [contention test](src/worker/commerce/tests/lifecycle.rs) measures
Stop intent and commit time with and without a competing daily batch.
Neither measure includes remote Commerce latency or VM startup.
