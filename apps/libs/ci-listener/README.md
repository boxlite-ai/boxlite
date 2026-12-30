# Shared CI Listener

This server-side TypeScript library is the common boundary for the hosted API and
standalone Listener image. Hosts supply execution and storage adapters; the shared
controller must not depend on Nest, process environment or a specific database.

`WorkerExecutor` is consumed by the native API provider, which binds operations to
the original installation scope. The actual GitHub runner remains the executable
in the worker image; this library does not execute CI steps.

The API connect service also uses the shared GitHub App JWT signer and HTTP
transport. Requests use fixed GitHub.com origins, reject redirects, bound JSON
responses to 1 MiB and keep credentials out of errors. Mutation errors distinguish
a known HTTP denial from an outcome that may have produced a remote effect; execution
controllers must persist intents before execution mutations. Key loading remains
with the host.

`CiGitHubApp` owns one App identity and private loaders for its signing key, OAuth
client secret and webhook secret. Authentication and connect verification are
shared by the hosted registry and standalone host. An optional account type
restricts new connect/admission; original cleanup retains the original App source.
Self-owned Apps can omit that type and serve both personal and organization accounts.
`ScopeApplications` atomically associates each execution scope with its original
App when the scope is first defined. Missing or conflicting associations fail closed;
there is no legacy association backfill.
Multiple Apps retain one journal, scheduling lease and host capacity provider.
`AppDeliveryRecovery.prefix` separates each App's delivery history without
creating another execution namespace or quota.

`GitHubAppSource` lists installations and issues purpose-specific credentials for
repository discovery, Actions reads, repository runners or organization runners.
It rechecks installation identity and permissions before issuing a token, requests
the least required permission, and narrows repository operations to one repository.
`GitHubCredential` keeps its token in a JavaScript private field and refuses JSON
serialization. Invalid metadata prevents use while preserving the revocation handle.
Retirement stops further requests even when revocation needs a retry. Personal
tokens use the same request interface and are never revoked by `close()`.

Credential use has a short window; the controller must close an old App credential
before issuing its replacement and keep handles until cleanup succeeds. Controller
integration now records durable issuance intents in `ListenerCredentials`;
both the standalone Node host and the API assemble those integrations through
their own execution and persistence adapters.

`GitHubAppSource.deliveryPage()` exposes one validated App webhook-delivery page,
including an opaque next cursor. Delivery IDs remain exact decimal strings, even
above JavaScript's safe integer range. Pagination validates the fixed GitHub route
and rejects a next cursor equal to the current cursor; a multi-page scan must keep
its own visited-cursor history. Empty or short pages can still carry a next cursor.

`redeliver()` requires a successful `beforeMutation` callback before POST. The
caller must persist its intent and verify the original App root and execution
lease there. HTTP 202 only confirms a redelivery request, not inbox persistence or
job execution. These helpers use App JWTs and introduce no new configuration.
Both App hosts assemble `AppDeliveryRecovery` when their existing webhook secret
configuration is present. Replayed webhooks use the existing signature verifier
and binding-authorized inbox; recovery metadata grants no execution capability.

The recovery controller keeps one App-wide background slot, alternating delivery
pages and bounded pending-item scans. It saves `replay/item/<GUID>` before advancing
`replay/progress`, so interruption repeats a page instead of dropping its work.
Incremental scans overlap the completed watermark by one minute. Cursor hashes
survive restart and detect multi-page cycles; invalid order or cursors trigger a
reported rescan without advancing the completed watermark. The protective limit is
10,000 cursors per pass, not a throughput or latency guarantee.

Before each replay, hosts recheck the App root, execution lease and current target
authority. Hosted use requires a connected current owner; standalone use verifies
the App installation is current and unsuspended. The callback persists an intent
UUID and a five-minute retry deadline before POST. An uncertain replay can repeat
the same GUID; this permission does not apply to uncertain Box or JIT creation.
A receipt proves durable inbox acceptance. A later App delivery record with the
same GUID and a 2xx response also stops transport retries, including legitimately
ignored events; neither observation proves a CI job finished. Old failed attempts
cannot reopen a confirmed GUID, and new events cannot reset an existing retry.

[GitHub's delivery history](https://docs.github.com/en/webhooks/testing-and-troubleshooting-webhooks/redelivering-webhooks)
covers three days. Replay metadata is retained for that
window and pruned in bounded steps. Unconfirmed expiry reports a retention gap;
it never settles a job notice, removes an allocation or returns resource quota.
Global backoff honors GitHub retry deadlines, while a single delivery's 400/404/422
does not cool down other targets. Bounded repository job scans remain the fallback
outside the delivery-history window. See [the controller](src/replay/recovery.ts).

`ListenerCredentials` owns per-purpose App or pinned-repository PAT borrows.
App issuance records its intent before the token POST, retains known handles
until retirement succeeds and defers an immediate remint after an uncertain
issuance. Tokens remain private and issuance records contain only metadata.

Replacement starts after retiring the previous handle. A stale borrower cannot
revoke its replacement or release the replacement's purpose lock. Concurrent
callers share one retirement operation.

Hosts must close borrows and the provider during shutdown. PAT retirement
closes the local handle without revoking the user's token.

If shutdown overlaps the write that marks a credential as issued, the listener
closes the handle first. Metadata deletion waits for that write to settle.
The opener reports any write failure even when cleanup succeeds.

```text
open()                              close()
  │ Mark version A as issued
  │ Database commits version B
  │ Reply still pending               │ Close the credential handle
  │                                   │ Wait for the same write
  ▼ Store version B in memory ───────▶│
                                      ▼ Delete metadata if version B still matches
```

The listener generates a fresh UUID for each record version. Both the scheduler
and repository scanner remember the proposed issued version B before the
transaction returns. A lost reply leaves the requested version A as the last
acknowledged version.

```text
Write B returns an error → close handle → delete only A
  ├─ A matched → done
  ├─ Same key conflicts and B is known → delete only B
  │                                       ├─ B matched → done
  │                                       └─ C present → preserve C and report conflict
  └─ Other failure → no version retry
```

Each delete still checks the original key, version and cleanup authority.
The second attempt never adopts another writer's version, even if the metadata
is identical. A successful write needs no extra database call.

Remote revocation failures retain the handle for retry. Ordinary deletion
failures also retain the handle, but retries skip successful revocation.
If deletion loses its lease, the stale owner finishes local cleanup and
leaves the metadata to the current scheduler without modifying execution state.

## Credential metadata collection

New issuance metadata records its holder's lease owner, epoch and optional
deployment, never the token. The current scheduler collects at most sixteen
credential records per step, using database time and version-conditional writes.
It skips the exact current holder and independently leased scan credentials.
Issued App metadata is eligible at its persisted expiry; stale PAT borrow metadata
requires a recorded former holder and never revokes the user's token. Unknown
issuance, invalid expiry and legacy PAT records without holder proof remain.
This collector cannot stop Boxes, unregister runners or change capacity.

A malformed non-scan credential record aborts the current page without committing
its metadata deletions or advancing the collection cursor. Subsequent cycles
report `credential-collection` with `StateCorrupt` and retry the same page;
records on later pages remain uncollected until an operator repairs the original
record or restores consistent state. Corruption does not authorize skipping or
deleting unknown metadata, revoking a PAT, or releasing worker capacity.

## Deployment retirement

A positively observed higher deployment permanently retires the old Listener;
temporary same-deployment lease loss still permits recovery and reacquisition.
The old process stops scheduling and new compensation claims, cancels discovery
and replay, and closes its worker/backend, scanner and host credential owners.
Every owner is attempted even when another close fails. Pending local revocation
uses exponential retry delay capped at sixty seconds without restarting scheduling.
An in-flight scan opening or uncancellable worker create does not delay the
other owners' retirement. The old Listener retains ownership until each actual
operation settles, closes any late reader without
querying GitHub, and retries failed retirement before returning.

The old listener stops its session if PostgreSQL invalidates the snapshot while
locking the owner row. It checks the deployment in a fresh transaction before
treating a lost lease as an expected handoff. A same-deployment takeover or an
unrelated serialization failure still produces a diagnostic.

A Scale Set can lose its lease while checking authorization, before it knows the
registration ID. After a same-deployment takeover, the warning retains the
`authority` stage and reports `LeaseLost`. Invalid lease data reports
`StateCorrupt` even during a deployment change.

During startup, the new listener can recover an existing Box while its installation
index or repository catalog is incomplete. A missing scope can trigger a drain
only after the index excludes its binding generation or a successful catalog read
excludes the scope. Another installation's pending catalog does not delay cleanup.

The current owner restores existing Box/runner identities, allocations and quota;
deployment never resets capacity or stops a running worker merely because its
creator retired. Authorized webhook ingress remains available on a retired hosted
API. Shared database/Redis pools and existing HTTP connections belong to the API
host's lifecycle. Retirement does not guarantee immediate instance termination or
eliminate database connection pressure and lock contention.

`GitHubJobs` verifies the original repository identity before and after reading a
job. A job notice must match the repository, run and job IDs returned by GitHub.
Admission also requires an unassigned queued job and a complete supported label
set containing exactly one routing label: `boxlite` for configured defaults, or
`boxlite-2vcpu-4gbmem-10gbdisk` for explicit resources. Compensation scans inspect queued, running,
waiting, pending and requested workflow runs. A changing or truncated inventory,
permission failure or API pagination cap is an error; callers retain their wake
and retry discovery instead of acknowledging an incomplete pass.

## Docker startup

Every CI worker Box requests guest privilege and prepares Docker before starting
the GitHub runner. Docker-dependent actions, service containers and scripts use
the guest-local `/var/run/docker.sock`. Bootstrap runs as root; readiness probes
and the GitHub runner execute as `runner` with the docker group active.

```text
Privileged CI Box -> Docker API ready -> run.sh -> workflow service containers -> steps
```

The official GitHub runner image supplies Docker binaries and util-linux `setpriv`.
Bootstrap switches directly to `runner:docker`, initializes the runner's
supplementary groups and sets `HOME`, `USER` and `LOGNAME` for both probes and
runner execution. The image's sudoers grants the sudo group access but excludes
root, so root bootstrap must not depend on sudo for this switch.

Other environment variables, including JIT configuration, are inherited.
Bootstrap installs `iptables` with apt when missing, starts `dockerd`, and probes
the API as the runner user. Dependency installation and readiness share a
120-second deadline; a ready daemon is reused.

Preparation failures stop startup and print the last 60 daemon log lines.
Failed JIT delivery stops an owned daemon;
an existing daemon remains untouched. Normal teardown belongs to the Box lifecycle.

Hosts need Docker-capable firmware and privileged guest support; standalone REST
creation also requires privileged creation to be enabled. Custom worker images
must supply Bash, Docker binaries, the docker group, util-linux `setpriv` and GNU
timeout, plus apt when `iptables` is absent.
See [Docker inside a Box](../../../docs/guides/docker-in-docker.md).

## Resource labels

Both hosts share resource parsing across webhook hints, compensation, job matching,
Box creation and JIT registration. `boxlite` uses configured CPU and memory with
10 GiB disk. `boxlite-2vcpu-4gbmem-10gbdisk` creates **2 vCPU, 4 GiB RAM and
10 GiB disk**; its JIT runner advertises that resource label, replacing `boxlite`.
Other requested labels must match the worker's supported platform labels.

`DEFAULT_RUNNER_LABELS` supplies the shared immutable platform labels and `boxlite`
default to both hosts and hosted scans. Per-job selection replaces `boxlite` with
the validated custom label. `DEFAULT_WORKER_DISK_GIB` supplies the same 10-GiB
default to resource validation, pool launch and both Box request adapters.

All three custom quantities must be positive decimal integers without signs,
fractions, exponent notation or leading zeroes. CPU is limited to 1–16 and memory
to 1–128 GiB. Disk must convert exactly to a safe integer byte count (at most
8,388,607 GiB); actual provisioning also remains subject to backend limits.
Labels are case-insensitive. Duplicate routing labels, multiple resource labels,
or `boxlite` combined with a resource label are rejected. Unsupported or invalid
jobs cannot reserve workers through compensation or job admission; signed
webhooks with invalid resource labels receive HTTP 400.

These labels request resources, not entitlements. Hosted creation still runs
BoxService's organization CPU, memory and disk checks and Commerce creation quota.
Standalone sends the same quantities through its authenticated REST create API,
which retains its backend checks. A hosted resource refusal before persistence
records the existing confirmed-rejection fact and returns its occupied slot.
Unknown creation outcomes retain capacity until the original Box can be reconciled.

Each allocation stores its Scale Set ID and canonical worker labels in `supply`. Recovery uses that identity to reconcile the original Box and runner. The host configuration supplies default `boxlite` resources.

Before switching an existing installation, drain its classic allocations. For each unresolved allocation, verify the original Box destruction and runner removal before clearing its journal entries. The Scale Set owner recovers allocations carrying a set ID and label snapshot.

Organization runner-group names are independent of resource labels. Admission verifies the organization, the dedicated runner group and its complete authorized repository set. The host also checks repository visibility and workflow restrictions.

The Scale Set service generates a JIT for the original worker. The listener journals the registration intent and checks its execution lease before requesting the credential. Each JIT permits one delivery and stays in memory.

Cleanup verifies the runner's unique name and set ID under its original authority. A known runner ID stays attached to its allocation even if the JIT is malformed. Idle retirement also checks that GitHub accepts removal of that runner.

Runner lookups/removals, job reads, App credential issuance and state operations
capture caller-owned identities and selectors before their first asynchronous
operation. Mutating a supplied object or array while a call waits cannot change
the verified runner ID, journaled deletion target, token purpose/repository, job
notice, execution lease, read keys or recovery prefixes used by that call.

`verifyWebhook` checks HMAC-SHA256 over the original body bytes, a bounded payload,
delivery UUID and matching event structure. The API already uses this verifier.
The standalone HTTP host must apply its own body, concurrency and timeout limits
before invoking it. `ListenerInbox` atomically stores the delivery receipt, wake
and job identity in either database, with no execution lease required. Concurrent
duplicates converge; conflicting bodies/events or job identities are rejected.
A new delivery updates record versions, so settlement using an older captured
version fails rather than removing newer work. The API uses the same inbox through its binding-authorized PostgreSQL adapter.

If the scheduler settles a wake during webhook admission, the inbox retries the
whole transaction up to three times. Each attempt rechecks the binding and reads
the current receipt, wake and job state.

`ListenerState` stores durable records through either the host's PostgreSQL pool
or the Node 24 SQLite adapter. PostgreSQL uses the single `ci_listener_state` table;
the API migration creates it. SQLite keeps `listener.sqlite` and its WAL/SHM files
in a private directory supplied by the standalone host.

Execution writes require a lease bound to the namespace, owner and epoch. Ingress
can commit receipts and notices without the scheduling lease. Batches use UUID
versions and atomic conditional writes; expired leases, stale versions, missing
roots and unsupported schemas reject admission. Point reads can carry the same
lease fence; recovery reads bounded pages from active indexes.
Permanent business roots can be seeded atomically during namespace initialization;
subsequent initialization checks their presence and never overwrites them. Recovery
selects indexed key prefixes so retained delivery receipts and inactive historical
scopes are not enumerated. Unleased reads serve ingress CAS lookups and dashboard
aggregates; they never grant permission to execute jobs.

### Execution lease storage

`@owner` stores `{owner, epoch}` with record schema 2, or adds `deployment` with
schema 3 for deployment-aware hosts; `@lease` stores `{until}` with schema 1.
The identity and its UUID record version remain stable throughout
a scheduler's tenure. Renewal extends only the deadline; takeover increments the
epoch and changes both records atomically.

Execution checks hold a shared `FOR SHARE` lock on `@owner` while validating
`@lease`, so unrelated readers and allocation transactions can overlap.

Standby ticks and webhook receipts validate an initialized journal's roots and
requested seeds in a consistent snapshot. A missing or legacy owner sends
initialization through serialized bootstrap, which rereads the roots before
creating or migrating them. Missing seeds in an existing journal fail validation.

During a standby tick, acquisition reads the owner and deadline without a row
lock. A live lease or a different deployment ends the probe immediately.

PostgreSQL checks the lease before and after guarded reads and writes.
In a dedicated `REPEATABLE READ` snapshot each check uses one statement.
The query locks only `@owner` in a materialized CTE and samples the database clock after the lock wait.

Writes and operations inside a host transaction use two statements per check.
The first locks the owner and reads the namespace anchor.
The second reads the deadline and database time so `READ COMMITTED` can see a renewal committed during the wait.

Suppose the lease expires at 10:00:30 and the same owner renews during the first statement.

```text
Time ↓     Dedicated REPEATABLE READ       Write or host at READ COMMITTED
10:00:28   SQL 1 starts                    SQL 1 starts
              │                               │
10:00:29   ───┼── Renewal commits ────────────┼── New expiry 10:00:40
              │                               │
10:00:31   SQL 1 locks @owner              SQL 1 locks @owner
              └─ sample clock 10:00:31     SQL 2 samples clock 10:00:31
           Snapshot expiry 10:00:30        Fresh expiry 10:00:40
           → reject this check             → proceed
```

Renewal shares the owner lock with workers and locks `@lease` for update before
checking expiry against database time. A worker can hold its transaction open
while the owner renews. Concurrent renewals serialize on the deadline row.

Activation, takeover and bootstrap take the owner lock exclusively, so an
identity change waits for guarded transactions and renewals to finish.
Adapters without shared point reads use the exclusive lock. SQLite serializes
transactions at the file boundary.

Renewal rejects an expired or replaced owner and never shortens its deadline,
even if a caller requests a shorter TTL. A takeover candidate rechecks the
deployment and deadline against database time after obtaining the owner lock.
The lock is held until the database transaction commits or rolls back.

A failed renewal cancels in-flight work for that Listener session. The
`listener-renewal` warning identifies that operation before the session drains.
Hosted database failures include the SQLSTATE code without query text or parameters.

Snapshot checks read the deadline without locking that frequently updated row.
For example, a snapshot can precede a renewal from 10:00:30 to 10:00:40 and still
lock the unchanged scheduler identity. An older deadline can cause conservative
lease rejection, but cannot extend authority; actual takeover changes the locked
identity and can still produce a serialization error. Neither the shared state
adapter nor the hosted adapter automatically retries transactions.

Initialization upgrades a legacy schema-1 owner containing `{owner, epoch, until}`
under the bootstrap transaction and owner lock. It preserves identity, epoch,
deadline and journal data while creating `@lease` and writing schema-2 `@owner`.
An interrupted upgrade rolls back completely; mixed or missing records fail closed.
Repeated initialization validates the existing records without resetting them.
Conditional-write conflicts during bootstrap, migration, takeover or renewal
abort the whole transaction, preserving the previous identity, deadline and journal.
Malformed identity or deadline payloads block initialization or ingress rather
than admitting new work with incomplete lease metadata.

Pre-schema-2 binaries reject owner schema 2. During that upgrade, an old scheduler stops renewing
and an upgraded instance can acquire after the preserved deadline expires.
Upgrade all hosts sharing a namespace; reverting binaries alone is unsupported,
and deleting execution state would lose recovery records. The existing PostgreSQL
and SQLite tables are retained: identity columns belong to `@owner`, and
`lease_until` belongs to `@lease`.

### Deployment eligibility

A host may construct `ListenerState(database, namespace, deployment)` with a
positive safe integer assigned by its deployment workflow. After HTTP is serving,
it calls `activate()`: a higher deployment takes the same owner lock as execution
transactions, waits for those transactions to finish, then atomically advances the
deployment and epoch, clears the owner and expires the lease. Same-deployment
activation is idempotent; an older deployment cannot move the target backwards.

The first activation upgrades owner schema 2 to 3, so earlier binaries fail closed
instead of renewing an ownership record they do not understand. Acquisition,
renewal and execution writes require the active deployment. Initialization and
webhook ingress do not activate a deployment. Unversioned standalone hosts retain
schema 2 and cannot acquire an upgraded namespace. Keep the journal when upgrading;
rolling back to an older binary requires an explicit state-format recovery plan.

No HTTP call holds this database lock. A call issued before takeover may finish,
but stale state commits fail; the replacement owner recovers its persisted intent
using original resource identifiers. A retired API may keep WebSockets open and
accept authorized ingress without retaining scheduling authority.

### Conditional admission writes

Admission commits may include read-only record-version checks. The transaction
locks those records and rejects a missing or changed version before writing any
allocation. The checked policy keeps its version, so multiple admissions can use
one snapshot until an authorized configuration update commits. Hosts still own
policy authorization and resolution.

`CapacityProvider.resolve({ scope, repository, job, lease, signal })` is the single
admission-policy port. The standalone host always returns its `CI_WORKER_MAX` total;
the hosted API resolves account settings and Commerce. The controller does not
branch on the host or know account/repository quota rules. Each policy supplies
one or more explicit `global`, `organization` or GitHub `account` limits. Every
reservation atomically increments all three usage counters, even if the current
policy selects only one. Counter CAS and policy record-version checks prevent
concurrent overspending. Zero pauses new admission; null has no numeric ceiling.
Missing or invalid policies fail closed. The capacity API reads the organization
counter directly, without reading scope or worker history.

Compensation only records pending jobs and does not query capacity. Existing worker recovery runs
before policy lookup and continues when Commerce or settings are unavailable.

Future repository rules belong in the hosted provider and candidate selection;
strict repository limits also require runner eligibility to be partitioned.
The triggering job alone does not identify the repository an organization worker
will actually execute. Repository-specific limits are not implemented.

```mermaid
flowchart TD
    G[Scale set offer] -->|scope and shared limits| P[CapacityProvider]
    P --> E[Standalone: EnvironmentCapacity]
    P --> H[Hosted: CiSettingsService]
    E -->|CI_WORKER_MAX total| R[Capacity policy and version checks]
    H -->|Account setting clamped by Commerce| R
    R --> K[ExecutionJournal: read selected usage counters]
    K -->|Counter CAS and policy version checks| S[(SQLite or PostgreSQL)]
    S -->|Reservation committed| B[Create JIT Box]
```

The storage layer does not authorize GitHub requests or platform tenants. Hosts
must recheck their live binding in the same transaction used to persist ingress,
and execution adapters must enforce authorization at the actual side-effect
boundary. Both hosts implement those checks; deployed hosted acceptance remains pending.
Temporary GitHub tokens and JIT configuration must never be written as payloads.

The execution journal retains immutable scope definitions addressed by their hash.
Known worker lookups, App authorization and quota checks use point reads; none
enumerates historical scopes. `active-scope/<scope>` and
`active-worker/<scope>/<worker>` index only unfinished allocations. Each new reservation has an independent
`supply/<allocation-id>` identity. Legacy `job/<installation>/<repository>/<job>`
records remain valid for original cleanup; new supply is not deduplicated by its
trigger job. Reservation and
final release update these memberships and the scope activity version atomically.
There is no global historical-scope catalog or 10,000-scope ceiling.

Each `active-scope/<scope>` marker stores the outstanding allocation count
(`active`) and the BoxLite `organization` from the immutable execution scope.
A later binding generation cannot change an existing scope's organization.
The last release deletes the marker.

PostgreSQL copies the marker's organization into `active_scope_organization`
in the same insert or version-checked update. The inventory index uses this
column so changing unrelated JSON payloads can still use heap-only updates.
Other records leave the column null.

On each recovery page, the Listener fills missing or null organizations on
existing markers and repairs missing PostgreSQL copies in at most one
lease-checked commit. A version conflict defers the page's updates to a later
sweep. Losing the lease stops recovery.

```text
Recovery reads {"active": 1} at version V for a scope owned by tenant-a
├─ V still current → write {"active": 1, "organization": "tenant-a"}
└─ Final release deletes V → version check fails → marker stays absent
```

Usage includes uncertain creates and all historical generations whose original
Box is not yet confirmed absent. Each quota domain keeps a permanent marker and
counter, including at zero. Losing either member of an established pair fails
closed; initialization never silently repairs it. Point reads validate referenced
records, not arbitrary unreferenced historical debris. Coordinated loss of both
a domain marker and its counter cannot always be distinguished from a new domain.

The Scale Set controller uses the existing version-2 journal. Set identities are scoped to the original installation, runner group and resource label.

Each effect records an operation UUID first. Resource IDs are immutable, and an
unknown create cannot be reset, retried or settled through a missing-resource result.

`WorkerPool` drives boot, JIT registration/delivery and cleanup through host-bound
capabilities. JIT configuration stays in memory and is sent at most once. A triggering job supplies demand rather than an exclusive assignment:
the Box may execute another authorized matching job. A completed notification alone
does not stop it. An elapsed timeout or runner absence alone does not prove
that its Box is idle. Delivered workers remain until actual exit or confirmed
[idle retirement](#surplus-idle-retirement). Physical Box capacity
returns after its original Box is confirmed absent. The allocation stays indexed
until both original resources are absent, preserving original-resource cleanup.
The host must enforce authority and execution epoch
again at actual side effects, including native Box persistence. Both host entry
points use this kernel; runtime acceptance remains a separate deployment check.

## GitHub runner scale sets

Hosted CI and the standalone Listener Box use the same TypeScript Scale Set client for every installation. The elected listener opens a cancellable session for a scope and worker specification when a queued job or recoverable work needs it. Each session sends its available capacity to GitHub and explicitly acquires eligible job requests.

Before a poll or charged retry, one lease-fenced read validates the journal format, scope, activity index and original App mapping. A second read validates the global, organization and account counters.

The journal computes the margin from that batch, including validation of domains with
no configured limit. A new reservation checks current counter versions when it commits.

The advertised capacity includes free slots and workers charged to this Scale Set,
subject to the configured limits. The listener compares this pool's charge count
before and after each quota read. A change discards that sample and returns the
shared query slot before retrying.

With a limit of two, the last two workers can release their slots during consecutive
reads. Further releases can delay this poll while other labels continue.

```text
Listener                         Worker cleanup           Poll decision
   │ 2 charged, read 0 free           │
   │◀─────────────────────────────────┤ A releases
   │ 1 charged ───────────────────────┼──────────────────▶ discard read 1
   │ 1 charged, read 1 free           │
   │◀─────────────────────────────────┤ B releases
   │ 0 charged ───────────────────────┼──────────────────▶ discard read 2
   │ 0 charged, read 2 free           │
   │ 0 charged ───────────────────────┴──────────────────▶ advertise 2
```

A signed queued webhook or an authorized repository scan wakes its matching label. The inbox retains one record per installation and workflow job ID while that job is queued. Empty polls and scale-set acquisitions preserve those records across takeover.

A signed job lifecycle event or an authorized job-status check clears its matching job. Two queued jobs for the same label wake one listener and retain separate inbox records.

Each scope admits up to 64 concurrent sessions in waiting order. A session yielding to another label or closing during shutdown keeps its registration. When a label has no queued notices, assignments, acquisitions or surviving workers, an empty poll starts retirement.

If GitHub reports an available job, an empty poll can still yield the slot to a waiting label.
The original label rejoins the queue even without a webhook. When it reopens, the listener checks the original registration again and clears this demand on an explicit zero count.

```text
Listener                         GitHub Actions
   │── poll with capacity 0 ────────▶│
   │◀─ message or empty response ───│  A message resumes ordinary scheduling.
   │   record intent in journal     │
   │   check next inbox snapshot    │
   │── read original numeric ID ────▶│
   │◀─ identity and counters ───────│
   │   confirm workers and lease    │
   │── get credentials if needed ──▶│
   │   recheck lease and demand     │
   │── DELETE original numeric ID ─▶│
   │◀─ 204 ─────────────────────────│
   │   clear ID and session cursor  │
   ⋮                                ⋮
   │── look up stable name ─────────▶│  First queued notice after retirement.
   │── create if absent, then poll ─▶│
```

Each new matching job can interrupt the zero-capacity poll, including after owner takeover. Retirement requires the original ID, name, runner group and labels, plus seven explicit zero job and runner counters from GitHub. If this read finds assigned jobs, the listener saves the count and wakes worker scheduling immediately.

The listener records its intent and checks the next owner-wide inbox snapshot started after that commit. Each retiring label examines the demand in its own scope. Other repositories can publish notices throughout the check.

Both retirement writes check the shared worker activity version and update only the retiring registration. Two idle labels in the same scope can retire together. If worker activity changes, the listener rechecks the original set for workers before retrying the write once.

The listener checks its execution lease before and after obtaining credentials for DELETE. If another owner takes over during that wait, the old owner leaves the retirement intent for its successor and sends no DELETE. Otherwise it checks for new demand and waiting labels immediately before sending the request.

The extra lease read applies only to deletion attempts. A takeover can still overlap a request already in flight, so the successor reconciles the original ID.

On takeover, the listener checks inventory wakes before discovery and reads queued jobs after discovery and registration recovery. The first `ci-listener-inbox` event records the notice count and elapsed time from the start of inbox recovery. Subsequent cycles read wakes and notices together.

A job in the first snapshot resumes polling on the original registration if it still exists. A successor also resumes the original registration if its predecessor stopped before confirming the inbox.

When work awaits discovery, a successful installation index or catalog read wakes the scheduler. It remembers progress and locally stored webhooks that arrive between the inbox snapshot and the next wait. Background refreshes without waiting work keep the ordinary tick interval.

Use `ci-listener-discovery` to time the index and the catalogs loaded for pending work. The `ci-scale-set-session-opened` event separates authorization and connection setup (`authorityMs`), registration lookup or creation (`resolveMs`) and opening the session (`openMs`). These durations exclude scheduling gaps and separate journal operations.

If GitHub reports available jobs, the listener resumes ordinary capacity polling to acquire them, even when a runner counter is missing. An idle listener can yield its slot to another waiting label after an empty zero-capacity response.

With incomplete statistics, no reported available or assigned jobs and no local work, the listener keeps the registration and retries in 50 seconds. Fresh demand wakes it sooner.

The listener holds the drained session through deletion. After a lost reply or takeover, it checks the original numeric ID. An exact-ID 404 or JSON null clears the old ID and cursor while preserving the managed name.

If the old set has work, the listener resumes it and remembers that its earlier DELETE may still take effect. A later confirmed disappearance therefore reuses the same name.

An inconclusive lookup leaves the intent in the journal for another attempt. Notices that arrive during deletion wake one replacement for that label, and GitHub determines when each job is assigned.

Shutdown keeps the registration and can interrupt a drain before the listener records its intent. On takeover the new owner reads the inbox and restores commitments and surviving workers first. A saved ID with no remaining work gets a background session to repeat the usual idle checks.

Background checks leave the last of each scope's 64 session slots for new demand. A queued job can use the original registration while it still exists. A confirmed missing ID needs no replacement until a job arrives.

For an idle ID, the listener reads the registration before requesting credentials. If the scan raced with retirement and only the parked name remains, the listener skips GitHub entirely. A later notice can still open the replacement under that name.

For a surviving ID, the listener checks authority, opens a session, polls at normal and zero capacity, then rechecks the registration before deletion. Both polls can take a full long-poll interval.

After retirement an idle repository incurs no per-label capacity reads or Actions polls. Lease renewal, inbox discovery and bounded repository scans continue. A missed webhook can delay the first job until compensation finds it.

### Recovering a reopened registration with stalled demand

The listener watches for the same queued job across two consecutive positive-capacity polls on a reopened ID. Empty responses and explicit zero assignments with an empty event list count toward the check. The listener saves and acknowledges each message before treating it as empty.

```text
Reopened ID         Two polls without work while the same notice waits
    │
    ├─ Worker or commitment present ────────▶ Keep the original ID
    ├─ GitHub reports an assignment ────────▶ Schedule against the original ID
    ├─ Missing or nonzero counter ──────────▶ Keep polling
    ▼
Seven zeros         Poll at zero capacity and check capacity again
    │
    ├─ New notice, event or quota pause ────▶ Resume on the original ID
    ▼
Retirement          Check a fresh inbox snapshot, workers and all seven counters
    │
    ▼
Confirmed removal   Resolve the same name once for the waiting jobs
```

The stalled notice stays in the inbox throughout the check. The listener resumes normal polling if that notice leaves during the drain. It continues to require an assignment before launching a Box.

A fresh replacement starts with ordinary polling. The controller remembers a successful replacement for the tracked notice in memory. A new owner must repeat the checks against its own snapshots.

The stalled path adds one preliminary statistics read and a capacity recheck before the usual retirement checks. A successful rotation can take three long polls plus the registration requests. A worker release that overlaps a membership scan triggers one fresh scan before the planner publishes charges or admits workers.

### Session retries

A failed session releases its lane during backoff. At the retry deadline only outstanding notices or recovery work reopen it. A cancellation during backoff leaves a cold label asleep.

A queued job can interrupt an idle session-open HTTP 409 backoff. With queued work, the local 409 delay is capped at five seconds plus less than 500 ms of jitter. A later `Retry-After` deadline takes precedence.

A 409 alone leaves the registration intact. If a session close fails without an HTTP status, the listener can retry that session ID once within the original 15 seconds.

A workflow can request a new specification directly:

```yaml
runs-on: boxlite-1vcpu-1gbmem-10gbdisk
```

A workflow using `runs-on: boxlite` wakes the default label. The example above wakes only its resource label in the authorized runner group.

A standalone PAT listener can also discover the specification through its authorized repository scan. Once GitHub assigns the work, the Box requests 1 vCPU, 1,024 MiB of memory and 10 GiB of disk.

GitHub reports the total assigned jobs, including running jobs. If it reports 16 and five usable workers already hold reservations, the planner can reserve up to 11 more within quota. It counts pending Box creates across restarts.

A durable target precedes message acknowledgment. A dedicated JIT configuration binds each runner to its set and its original Box. Registration recovery uses a targeted name lookup and verifies the set ID.

A late completion for a closing worker with confirmed JIT delivery needs no further work marker. If cleanup wins a concurrent write, the listener rechecks the allocation before acknowledging. A conflicting write to an active allocation keeps the message pending and reports `stage=record-work` and `errorType=StateConflict`.

The default polling deadline is two minutes. Network waits occur outside SQL transactions and the listener bounds concurrent setup and message handling across scopes. GitHub can still throttle credentials and management requests. [Reference protocol](https://github.com/actions/scaleset/tree/v0.5.0)

A failed admission or repository discovery leaves original allocations eligible for cleanup. Rediscovering a scope invalidates pending drain decisions before they can close an undispatched worker.

Hosted CI checks the installation owner's local billing state at webhook admission, before reserving capacity, and before creating a Runner Box. An accepted webhook still returns 204. The workflow job's `job-fact/<installation>/<job>` stores `rejection.code` and `rejection.message` on a billing refusal. Replayed deliveries and repository scans leave that job settled. A refused reservation releases quota and stores the same reason in `worker-rejection/<worker>` once the listener confirms that creation never happened. Other organizations and new jobs after a top-up can continue to reserve capacity.

An idle poll with pending acquisitions reconciles them against statistics for that set. An explicit zero acquired and zero assigned releases the hold. A missing acquired count preserves it.

When the listener withdraws an undispatched reservation, it marks the Box and runner absent and returns quota in the same transaction.
Worker recovery removes the allocation and its memberships. The listener can acknowledge the persisted target even if recovery finishes first.

A completed long poll can carry an older capacity estimate. The listener rechecks the current policy and charges shared quota before acquiring offers.

Ten assigned jobs with ten reserved slots and no workers in flight dispatch ten Box creates in one pass. Each worker commits its create intent before calling the Box service. The next pass counts those starts toward the target. The same transaction advances the scope activity version using its locked, current membership count.

A redelivered offer and a retry after a session-token refresh both recheck the held slots and current quota policy. The retry intent records the scope’s observed allocation version in the same transaction. If a Box starts, begins closing, or becomes absent after the worker count was read, the listener rechecks capacity before retrying the request.

One message can cancel one job and reoffer another. If worker cleanup changes scope membership before the retry intent commits, the listener recounts eligible slots and reads the current quota once more. It acquires the reoffered job only after the guarded write succeeds. A second conflict leaves the message available for redelivery.

If a scope drain released those reservations, the set must obtain new quota. Held reservations start a Box only when GitHub confirms assigned demand.

```mermaid
sequenceDiagram
    participant G as GitHub Actions
    participant L as TypeScript listener
    participant J as Quota journal
    participant B as Original Box
    L->>G: Poll with capacity
    G-->>L: Offers and assigned count
    L->>J: Reserve eligible slots against current limits
    L->>G: Acquire only the reserved offers
    L->>J: Persist the decision
    L->>G: Acknowledge the message
    G-->>L: Assigned demand
    L->>B: Create the reserved worker
    L->>G: Generate JIT for that worker
    L->>B: Deliver JIT to the original Box
```

An owner that loses an acquisition reply reconciles the first replay against the current set statistics when the session and message disagree. A worker that exits before GitHub reports it started work triggers per-specification creation backoff. A lost upload reply is recovered using the original Box and JIT delivery intent.

### Asynchronous allocation queue

GitHub sends job request IDs as signed 64-bit JSON integers. The listener preserves their exact digits across offers, acquisition and settlement, including zero and negative IDs. Pending requests use canonical decimal text in the journal.

The owner admits eligible offers under the current quota. It records the request IDs before the acquire call and persists the returned result before acknowledging the message. An idle poll keeps accepted work reserved until GitHub reports assignment or cancellation.

On idle polls and reconnects, an explicit acquired count includes jobs already assigned. At most `max(0, acquired - assigned)` additional holds remain for unassigned requests. For example, when acquired falls from two to one while assigned stays at one, only the assigned worker still needs a slot. Missing acquisition statistics preserve the outstanding holds.

The pool counts the original workers for each set. An assigned job can start its reserved Box even while other Boxes are booting. The shared work queues allow eight scope planners and 32 allocation consumers to make progress independently.

### Transaction and lock budget

The owner checks its lease at each durable change. Quota reservation checks the target version and all quota counters in one transaction.

PostgreSQL uses the API's connection pool and SQLite uses the Listener Box journal. A pending GitHub long poll holds no database connection.

### Surplus idle retirement

When assigned demand falls, the pool first withdraws surplus allocations that have no Box creation intent. For a running worker it checks the original runner ID, name and Scale Set membership.

A successful idle unregister and confirmation of absence precede stopping the Box. After a definite refusal, the next plan can check another original worker within the same surplus. Each worker keeps its retry deadline.

A queued or uncertain removal still consumes one retirement opportunity until its outcome is known. If REST returns 404 while the Scale Set still lists that runner, the pool keeps the outstanding removal charged against the surplus.

### Diagnosing a queued job

Start with the repository, run and job IDs in `ci-job-notification`. Its `result` distinguishes a stored webhook from a duplicate. An in-progress job can be joined to its worker by `runnerId`.

A Scale Set can already be polling when a queued webhook arrives. Follow its `scope`, `label` and `scaleSet` through these timestamps:

```text
session-opened → poll-started → message-received → first-reservation → acquired
assigned demand → worker-reserved → box-known → runner-known → jit-delivered → worker-released
```

The first line abbreviates `ci-scale-set-*` events. A poll logs its advertised capacity. A message logs its ID, raw offer count and assigned count when supplied, including assignment messages with zero offers.

`ci-scale-set-first-reservation` marks the first committed slot in that offer batch. `ci-scale-set-acquired` reports attempted and accepted counts per successful GitHub call. A charged redelivery can acquire work using its existing slot.

`ci-scale-set-offers-skipped` records capacity, creation backoff, unmatched offers or an unavailable slot. A `scale-set-session` warning includes the failed stage, a known HTTP status and the retry deadline in Unix milliseconds when one was scheduled. Before GitHub returns a set ID, use the scope and label.

Workers provisioned directly from assigned demand emit `ci-worker-reserved`. Use the allocation key to follow Box identity, runner identity and JIT handoff through shutdown and release. A deferred worker records its last durable effect. A lost response leaves the external outcome uncertain.

A confirmed Box creation rejection records whether admission failed, the platform rejected creation before persistence, or recovery proved the create was never dispatched. A replayed rejection uses `recorded` because the original platform status is only available on the live attempt.


A confirmed assignment remains available during a failed message poll. A planner pass reserves the difference between the assigned count and existing workers, up to the BoxLite account's available slots. Multiple GitHub scopes spend the same account quota. If 70 jobs are assigned, 20 already have workers and the account has 40 free slots, at most 40 new reservations can commit.

While disconnected, the listener credits each committed reservation against that observation, including across partial passes. A reservation that the execution queue could not dispatch keeps its original identity and target until its Box creation intent is durable. New GitHub statistics, including zero, supersede the old target.

During a polling outage, the listener counts candidates together for each Scale Set. A matching no-creation proof returns quota through the journal. Releasing a Box that exited before JIT delivery can also uncover demand.

After creation backoff the planner replaces only the shortfall. For one assignment and two candidates, a rejection and a completed job need zero replacements. A JIT delivery with an unknown result keeps its credit because the runner may have accepted work.

If the host confirms it abandoned JIT delivery before the runner could start, the listener applies the same per-label backoff. When the journal confirms Box absence and returns its quota, uncovered demand becomes eligible after backoff. The old runner’s record stays available for cleanup even if GitHub returns HTTP 503 during removal.

A held slot stays undispatched once completed workers cover the last confirmed assignment.

Credits live in the listener process. A new GitHub assignment count, including zero, supersedes the previous observation. After a restart the new session supplies fresh statistics and the journal supplies existing reservations.

A long poll carrying fresh assignment statistics also starts a new verification period. When a poll returns without fresh statistics and assigned demand is positive, a count at least 50 seconds old can trigger one optional statistics GET.

Stale sets on an owner take turns on their existing polls, sharing one optional read in flight and waiting at least five seconds between reads. Service rate-limit deadlines suppress optional reads across those sets. An empty set adds no polling traffic for this check.

Permission denials and token propagation retries stay local to the affected set. GitHub rate-limit headers or a recognized rate-limit error defer optional reads across the owner.

For example, two sets on one owner have positive assignments and receive empty poll responses after their counts expire.

```text
Set A poll -> optional statistics GET -> HTTP 429, Retry-After: 60
Set B poll during cooldown            -> skip optional GET
Retry deadline passes; Set B polls    -> one optional GET
Next waiting set                      -> eligible 5 seconds after that GET ends
```

For a failed poll, inspect `reason` first. An HTTP response supplies `httpStatus`; a rejected message also identifies its failing field and the observed value type. A connection failure can supply a recognized `transportCode`. GitHub's validated request ID, numeric `retryAfterSeconds`, quota headers and recognized error message are recorded when present. The listener's `retryAt` includes its own backoff, so that timestamp alone cannot establish provider throttling.

## Independent repository compensation

Every Listener replica runs two compensation lanes alongside the single execution
scheduler. A lane claims only work it can start immediately. The existing state
table holds repository tasks, immutable scope references and ordered due keys; PostgreSQL uses short transactions
and SKIP LOCKED candidate selection, while SQLite uses its existing serialized
write transaction. Neither keeps a database lock during GitHub requests.

Each successful binding catalog activates its own completed snapshot. A failing
installation does not block another binding's scans, and a failed catalog read is
not an empty catalog. An authoritative installation index retires removed bindings.
Repeated discovery preserves existing task deadlines. Directory staging records
its committed batch offsets, so a canceled publication resumes without rereading
already written tasks and activates only after all batches complete. Old snapshot memberships and
expired credential metadata are removed in bounded pages, without scanning retained
execution history.

A task has an owner, epoch and 60-second lease; the full scan has a 45-second
abort deadline. Different installations can run concurrently, while one App's
installation has at most one effective scan lease across replicas. Busy repository
candidates move out of the due head. Successful scans become eligible again after
five minutes; failures use capped backoff. A 429 or rate-limited 403 with a retry
header also persists an installation-wide retry deadline. Other 403 responses
remain repository failures rather than being guessed to mean rate limiting.

The scanner has GitHub jobs-read capabilities only. It reuses credential issuance
intents and retirement, but its lease cannot create allocations or change cap.
Cleanup may conditionally remove its own original credential record after lease
expiry; it cannot delete another owner's operation or issue another credential.
Unknown issuance metadata expires after two hours, beyond the maximum App token
lifetime accepted by the transport. Tokens themselves are never stored.

Publication checks the task lease, active binding snapshot and exact job identity.
Hosted publication checks the original binding generation and owner in the same
PostgreSQL transaction. Standalone publication checks its captured backend and
binding record versions. A deleted connection or superseded snapshot rejects late
results. Repeated jobs converge with webhook ingress; repository, run, account or
installation conflicts fail closed.

Claiming a due repository scan adds one indexed read of at most eight inbox records for its installation. The existing claim transaction saves the cursor with the task so another replica can continue the sweep. An empty page adds no GitHub requests.

When the queued inventory omits a job, the scanner checks its status by job ID. A confirmed in-progress or completed job clears only the version checked. Missing or inaccessible jobs keep their notices.

A delayed queued snapshot cannot restore a job whose departure was confirmed.

Scanned jobs publish resource labels. The owner persists the specification before opening the matching scale set. Only GitHub Scale Set messages can trigger a new quota reservation.

Stopping the Listener cancels and awaits both lanes and retires their credentials;
failed retirement retains its handle for retry and reports the cleanup failure.

## Worker recovery and logs

`ci-worker-reserved` records the completed reservation. Pending resource work
emits `ci-worker-execution-started` with `queueWaitMs` and
`ci-worker-execution-settled` with `durationMs`. These are management timings,
not proof that a GitHub job started or that an external mutation succeeded.
Healthy running allocations do not emit these timing events on every poll.

The owner pages active scopes and reads allocation records in batches. It counts charges by Scale Set ID and keeps each Box and runner tied to its original allocation.

The native API records a definitive creation refusal for any failure before
`onPersist` begins, including throttling, placement, image policy and prerequisite
lookups. It stores the original scope and creation-operation UUID in the same
ledger key that would hold a Box ID;
an expected-null CAS makes those outcomes mutually exclusive. Only this durable
fact yields `ConfirmedWorkerCreationRejected`. Hosted authority revocation can
use the same fence before dispatch or after a rejected native persistence
transaction rolls back. The optional `ExecutionHost.rejectUndispatchedCreate`
capability binds that proof to the exact original effect before reporting refusal;
hosts without it retain uncertain reservations. A committed original Box ID wins
over refusal and remains available for cleanup. Restart can recover the fact through
the original worker lookup. The kernel checks the original pending operation and
atomically retires its allocation and scope reference, leaving queued demand pending.
It emits `ci-worker-create-rejected`; a later attempt gets a new allocation/name.

Native lookup also corrects historical pending creates after five minutes from
reservation. It verifies the original operation and absence of a Box/ledger before
conditionally recording that refusal. A delayed Box transaction must acquire the
same ledger key and rolls back if correction wins. Time alone is not absence proof;
known IDs and unexpected same-name Boxes retain their existing ownership checks.

Ordinary HTTP errors, timeouts, failed proof persistence and uncertain persistence
outcomes keep the reservation. The standalone REST adapter does not infer this
proof from a 429 or an error-body property. Unknown creates are never repeated.
The general resource state machine still forbids requested-to-absent transitions;
the explicit refusal path is limited to an unmaterialized Box with no runner.

When Hosted has already persisted the original Box and confirms destruction,
the adapter returns the Box ID and creation effect for the requested allocation.
The pool saves that ID, then follows ordinary known-Box recovery. A restart
between those writes resumes at the same ID. A stale synchronization error
cannot overwrite a later destroy callback. Standalone keeps a requested slot
when only a REST 404 and a filtered public inventory are available.

Stopped/error Boxes are deleted by their original IDs; a lookup error retains
capacity. Confirmed absence releases physical
capacity even when GitHub registration cleanup must retry. Other allocations
still get reconciled after an ordinary per-worker error. Lease loss, corrupt or
conflicting state, abort and unretired credential handles stop further work.

If soft deletion frees a Hosted worker's name but the runner fails to confirm
destruction, the Box manager retries on the Box's assigned runner. Hosted recovery
matches the Box ID, original name and organization in the configured Hosted App's ledger.

If a V2 Box still says destroying after its last destroy job failed,
the manager submits a replacement once no incomplete job remains. A late failure
from an earlier attempt preserves a confirmed destroyed Box.

Stale-error cleanup retains the row while destruction is pending. The 24-hour
cleanup keeps a destroyed Box while a charged allocation still needs its receipt.
If historical cleanup already pruned a failed destruction, recovery keeps the
slot reserved.

A change to the primary Hosted App ID requires draining its old namespace first.

An absent Box's allocation remains in the journal until runner cleanup is confirmed.
A new supply allocation does not exclusively reserve its trigger job.
Unknown Box creation still occupies capacity and is never repeated. Cleanup debt
survives restart and remains in the paged active indexes. Runner-only cleanup debt
does not charge physical capacity or prevent matching demand from receiving new
capacity. Final release removes memberships and allocation identity without
decrementing capacity a second time.

Both production hosts write the same structured `WorkerEvent` facts: standalone
JSON on stderr, hosted API `Logger.log`/`warn`. Each includes binding/generation,
organization, installation/account, allocation, original Box/runner IDs, effect
and phases. `trigger` identifies the repository/run/job that requested capacity;
it is not an assertion that this Box executed that exact job.

| Event                         | Meaning                                                                       |
| ----------------------------- | ----------------------------------------------------------------------------- |
| `ci-worker-exited`            | Observed stopped/error and available exit code; clean exit 0 is informational |
| `ci-worker-box-absent`        | Original Box absence persisted; unexpected disappearance is a warning         |
| `ci-worker-recovery-deferred` | Cleanup/query failed; durable state remains retryable; error type only        |
| `ci-worker-released`          | Both original resources are absent; allocation record removed                 |

Logs contain no token, PEM, JIT configuration or upstream error message. Missing
exit codes remain unknown. These logs report infrastructure facts, do not cancel
a workflow and do not write to GitHub's job log or predict its final conclusion.
They are diagnostic output, not a durable audit stream: a crash after a state
commit can omit a line, while the journal still retains the recovery state.

`GitHubExecutionBackend` ties the original scope, Scale Set, executor and GitHub credentials to the live execution lease. The host rechecks authority at admission and cleanup.

`Listener.receive` records a verified notification before acknowledging it. A signed event or authorized repository scan discovers resource labels. The elected owner opens the corresponding Scale Set.

A confirmed status change clears the matching job notice and preserves concurrent replacements during compensation.

`InstallationCatalog` enumerates a complete, bounded installation inventory using
a metadata-only token. Personal accounts receive one repository scope per eligible
repository. Organization accounts share a configured selected, non-inherited
runner group managed by BoxLite. Hosted scopes always permit installed Public
repositories and additionally permit Private repositories only with explicit
`allowPrivate` consent. Standalone retains its Public switch and permits Private
repositories independently. Both hosts authorize and journal each group write
before the catalog creates or synchronizes the configured group. Membership is
exactly the eligible installed set; public access is enabled only after membership
converges. Existing default or inherited groups cannot be adopted, and other group
names are untouched. The configured name is reserved for BoxLite to manage.

The catalog reads back policy and complete membership before publishing scopes.
Provider failures withhold admission and retry from actual GitHub state, including
after an uncertain create response. No eligible repositories clears an existing
group but does not create a missing one. Correct groups require no mutation.
Standalone intents use SQLite; hosted intents use the current binding generation,
owner authority, execution lease and existing PostgreSQL state. Callers without a
mutation-authority callback can inspect matching groups but cannot provision or
repair them. Lease checks cannot fence an already-dispatched GitHub request;
subsequent reconciliation repairs drift. Existing runner identities remain usable
for original cleanup; group access changes may affect queued or unassigned jobs.

`InstallationDirectory` runs complete installation-index reads and individual
catalog refreshes in one background slot per App. The scheduler keeps processing
known scopes while catalog requests wait. Successful installations publish
independently; a failed catalog withholds that installation's admission and keeps
its durable hints. An index failure withholds new admission until a complete
index succeeds. Failed reads never count as an empty inventory or a removal.

Cold installations with durable hints take priority over unhinted catalog work.
After at most three hinted catalogs, one due background catalog gets a turn;
selection within each category remains round-robin. When eligible catalog work
exists, repeated inventory events cannot schedule two index reads consecutively.
Retry deadlines apply before either priority, so new hints cannot bypass cooldowns.
These rules allocate the single directory slot; they do not guarantee wall-clock
latency or serialize requests made by execution adapters.

Refresh requests coalesce by installation. A captured wake UUID can be settled
only after its corresponding refresh; a newer delivery remains pending. Waiting
for a retry occupies no catalog slot. Retries start at one minute and increase
to five minutes, while a later GitHub retry deadline takes precedence. Periodic
index refreshes and repeated webhooks do not clear that deadline. Installation
indexes are bounded to 10,000 entries, and the combined admitted repository cache
is bounded to 100,000 repositories. These are protective limits, not throughput
or recovery-latency guarantees.

Standalone ingress checks the configured App root and the current complete
installation/account index inside each storage transaction. A matching signed
job may be stored before its repository catalog is ready. Hosted ingress applies
the same distinction using connected installation/account bindings and current
platform authority. Notification storage grants no worker capability: admission
still requires the original repository scope, actual GitHub job and labels, and
live authorization at the execution boundary.

An installation not yet discovered by the standalone host can request only
inventory work. Its endpoint returns a failure and stores no job receipt or
notice, so that request is not acknowledged as an accepted job. Compensation
may find the queued job later, or redelivery can submit it after discovery.
In hosted use, an unconnected job is rejected without inbox writes; the connect
transaction supplies the authoritative binding and inventory wake. App delivery
recovery can request replay after target authority becomes available. Bad signatures
and mismatched known account identities cannot enqueue inventory through this path.

See [the directory protocol](src/directory.ts), [the shared inbox](src/webhook.ts),
and [the scheduler](src/listener.ts) for the implementation.

Runtime recovery covers records created by this implementation. The Node standalone
entry and image build are available. Standalone App webhook execution and multi-job
artifact transfer have [live playground evidence](https://github.com/DefeatMan/boxlite-ci-playground/actions/runs/41820205537/attempts/1).
Live organization-group and deployed hosted API acceptance remain pending.

The native API adapter is implemented in `api/src/ci/ci-native-state.ts` and
`ci-native-workers.ts`. It uses the same PostgreSQL record table for original Box
IDs and delivery attempts. `BoxService` persists the Box and its ledger atomically;
the callback rechecks the execution lease and original binding/owner before commit.
Cleanup retains the original resource identity after binding removal. Closing
allocations cannot create or receive JIT. Every JIT HTTP request checks authority
again after asynchronous Box lookup, and a durable delivery claim prevents replay.
`ci-native-host.ts` builds scopes from stored connect bindings, retaining their
original platform organization and actor. Its shared inbox checks the live binding
and owner inside every ingress read/write transaction. GitHub credentials reuse
`CiGitHubService.appSource()` and the same configured private App key as connect.
These adapters are registered as the API's runtime providers. `CiListenerService`
starts the shared controller when the platform App is configured; all replicas use
one PostgreSQL lease, with no CI state volume or worker execution API Key.

## Architecture and authentication

These diagrams describe the current code, rather than deployed acceptance.
Each host instantiates the shared controller with its own adapters.

```mermaid
flowchart TB
  GitHub[GitHub App and Actions]
  CLI[boxlite ci connect]
  subgraph Cloud[Hosted API process]
    Connect[Connect and existing BoxLite authentication]
    NativeHost[CiNativeHost and native execution adapters]
    HostedCore[Shared TypeScript Listener]
    NativeBoxes[Internal BoxService]
    PG[(Existing PostgreSQL)]
    Connect -->|binding and inventory wake in one transaction| PG
    NativeHost --- HostedCore
    HostedCore -->|state, inbox, lease and allocation journal| PG
    NativeHost -->|stored organization and actor| NativeBoxes
  end
  subgraph Standalone[Self-deployed Listener Box]
    NodeHost[Node host and REST execution adapters]
    SelfCore[Shared TypeScript Listener]
    SQLite[(Persistent private SQLite directory)]
    NodeHost --- SelfCore
    SelfCore -->|state, inbox, lease and allocation journal| SQLite
  end
  CLI --> Connect
  GitHub -->|signed webhook| NativeHost
  GitHub -->|signed webhook with an App| NodeHost
  NativeHost -->|App API credentials| GitHub
  NodeHost -->|App API credentials or single-repository PAT| GitHub
  NativeBoxes --> Worker[Ephemeral CI Box with official GitHub runner]
  NodeHost -->|BoxLite REST API with own API Key| REST[BoxLite API]
  REST --> Worker
  Worker <-->|job steps, logs and results| GitHub
```

The hosted service uses the connected binding's original organization and actor;
it does not retain a user's API Key for worker execution. Self-deployment uses
its own BoxLite API Key. The App private key and webhook secret belong to the
host. Worker Boxes receive only their JIT configuration from the Listener.

Sources: [native host](../../api/src/ci/ci-native-host.ts),
[native workers](../../api/src/ci/ci-native-workers.ts),
[standalone host](../../github-ci-runner/src/self-host.ts), and
[standalone workers](../../github-ci-runner/src/boxlite-workers.ts).

### Hosted connect

```mermaid
sequenceDiagram
  actor User
  participant CLI as BoxLite CLI
  participant API as Hosted connect API
  participant GitHub
  participant PG as PostgreSQL
  participant Listener as Shared Listener
  User->>CLI: ci connect ACCOUNT
  CLI->>API: Start with existing BoxLite authentication
  API->>PG: Check current BoxLite owner or admin authority
  API->>GitHub: Start App device authorization with client ID
  GitHub-->>API: Device code, user code and verification URL
  API->>PG: Store encrypted device code and attempt deadline
  API-->>CLI: Show verification URL and user code
  User->>GitHub: Sign in and approve device authorization
  loop Until authorized, failed or expired
    CLI->>API: Poll the original connect attempt
    API->>GitHub: Poll device authorization
  end
  API->>GitHub: Verify user authority over the target account
  API->>GitHub: Verify this App's installation and account identity
  Note over API,PG: One transaction and conflicting installation ownership is rejected
  API->>PG: Recheck current BoxLite authority and save binding
  API->>PG: Persist installation inventory wake
  API->>PG: Final clock-time checks, mark done and commit
  API-->>CLI: connected
  Listener->>PG: Read committed inventory wake on a scheduler cycle
  Listener->>GitHub: Discover eligible repositories and runner scopes
  Listener->>PG: Persist scopes and mark binding ready
  Note over CLI,Listener: connected is saved identity and ready is initialized catalog, not available capacity
```

Sources: [connect service](../../api/src/ci/ci-connect.service.ts),
[GitHub account verification](../../api/src/ci/ci-github.service.ts),
[inventory wake](../../api/src/ci/ci-native-state.ts), and
[controller cycle](src/listener.ts).

### GitHub credentials

The hosted API or standalone Box asks `ListenerCredentials` for one purpose.
PostgreSQL or SQLite stores the intent and its original scope. Tokens and
private keys stay in memory.

```text
                         GitHub App

   Catalog read                         Job or runner operation
        │                                          │
        ▼                                          ▼
   Verify installation                     Persist issuance intent
        │                                          │
        ▼                                          ▼
   Persist issuance intent                 Verify installation
        │                                          │
        └───────────────────┬──────────────────────┘
                            ▼
          Issue a token for this purpose
                            │
          Validate scope and limit use by expiry
                            │
          Perform authorized requests
                            │
          Revoke the token when the borrow closes
                            │
          Retire the record after revocation succeeds

            Self-hosted single-repository PAT

   Persist intent → Borrow configured token → Access pinned repository
                                                       │
                                                       ▼
                              Close the local handle and keep the PAT
```

The host signs a five-minute RS256 JWT with the App private key for
installation verification. Each new App borrow requests a fresh token.

A catalog read verifies the installation against the binding once. A rejected preflight leaves no issuance intent. The listener records the intent before sending the token request, so a lost reply remains recoverable.

When opening a session, the backend checks live runner access and can request the registration token with the same scoped credential. It rechecks the lease before that request and retires the credential when setup finishes. Concurrent worker checks run independently of registration failures.

Sources: [credential owner](src/credentials.ts),
[App tokens](src/github-app.ts), and [JWT signer](src/github.ts).
The webhook HMAC secret is independent from these API credentials.

### App delivery recovery

This is the working-tree recovery path. Hosted deployment acceptance remains
separate; replay metadata is not a CI result or an execution grant.

```mermaid
sequenceDiagram
  participant Host as Listener host and shared recovery
  participant State as PostgreSQL or SQLite
  participant GitHub
  participant Ingress as Existing signed webhook
  Host->>State: Verify original App root and current lease
  Host->>GitHub: GET App delivery page with App JWT
  GitHub-->>Host: Exact IDs, GUIDs, outcomes and next cursor
  Host->>State: Persist GUID records before advancing checkpoint
  Host->>Host: Select due pending GUID and check target authority
  alt Unconnected, revoked or suspended
    Host->>State: Preserve pending item and defer retry
  else Eligible target
    Host->>Host: Recheck authority immediately before mutation
    Host->>State: Persist intent UUID and retry deadline
    Host->>GitHub: POST delivery attempts with App JWT
    GitHub-->>Host: 202 request accepted
    GitHub->>Ingress: Original signed webhook with the same GUID
    Ingress->>Ingress: Verify raw HMAC and event structure
    Ingress->>State: Authorize binding and atomically store applicable inbox work
    Ingress-->>GitHub: 2xx accepted or legitimately ignored
    Host->>State: Look for a matching durable receipt
    opt No local receipt
      Host->>GitHub: Read a later delivery page
      GitHub-->>Host: Observe successful delivery for the GUID
    end
    Host->>State: Stop transport retries, retain outcome until expiry
  end
  Note over Host,State: Replay never settles a job notice or releases worker quota
```

Sources: [recovery controller](src/replay/recovery.ts),
[standalone authority](../../github-ci-runner/src/self-host.ts),
[native authority](../../api/src/ci/ci-native-host.ts), and
[signature verification and inbox](src/webhook.ts).

### One CI job from notification to cleanup

A job requesting a custom label seeds a set for that specification. When GitHub offers the job, the owner reserves quota, acquires the request and acknowledges the durable result. Assigned demand starts a Box using its own JIT configuration.

The GitHub runner executes the workflow, and the original Box and runner are reconciled independently. A confirmed Box disappearance returns physical quota. Both resource outcomes must be settled before deleting the allocation.

## Build and test

After a Listener test stops its renewal loop, inspect persisted rows through a
test database snapshot because the lease can expire during shutdown. To test owner
turnover, commit the initial records under a valid lease, then expire it in test
storage before checking renewal, takeover and recovery under the new owner.

The scale-set integration tests run with the default execution lease. On an ordinary restart,
the fixture waits for shutdown and expires the stored lease. The takeover test withholds
the DELETE reply through lease expiry and delivers it after the successor
records the replacement.

To check the backoff after two startup
failures, advance the test clock to 1,999 ms and then 2,000 ms after failure.
Use a monotonic clock for test deadlines so a paused wall clock cannot hide a hang.

Build and test from the repository root:

```sh
make build:apps:ci-listener
make test:apps:ci-listener
```

The API compiles the listener source with its own TypeScript configuration.
Run `make build:apps:api` to check that poll messages preserve the request ID types through acquisition in the hosted build.

Run under Node 24. SQLite tests always run. PostgreSQL contracts follow other API
tests: set `DB_HOST`, `DB_PORT` (default 5432), `DB_USERNAME`, `DB_PASSWORD` and
`DB_DATABASE` for the existing local test database. With `DB_HOST` unset, only
the PostgreSQL suites skip. Tests create and drop isolated schemas and reject
remote hosts. `FILTER` selects test names as on other Make
test targets. These checks do not establish real hosted or standalone CI acceptance.
When changing the optional PostgreSQL environment, use `NX_SKIP_NX_CACHE=true`
to execute the contracts rather than reuse a cached run from a different environment.

Workspace hosts import the shared pool from `@boxlite-ai/ci-listener`; SQLite uses
the separate `@boxlite-ai/ci-listener/sqlite` path, keeping its Node-only adapter out
of the hosted entry. Cross-project test fixtures use the scoped `/testing` alias.
Standalone shutdown attempts every owned resource and reports combined cleanup
failures; extracting that cleanup operation preserves failure precedence.
Cursor and label validators retain their existing ASCII-control rejection ranges.

Compensation scans can race a verified webhook inserting the same queued notice.
On an insertion conflict, the Listener rereads that notice and accepts it only if
installation, account, repository and run still match; identity conflicts remain
errors. This keeps ordinary duplicate delivery from aborting the cleanup cycle.

## Interactive repository metadata

`InstallationRepositoryReader` owns metadata-only credentials for bounded UI page
reads. Unlike execution controllers, it reserves in-memory ownership before
issuance, independent of scheduler leases and worker capacity. Its 32-slot bound
includes in-flight issuance and failed retirement. A returned invalid handle is
still revoked; cancellation cannot skip finally cleanup. Uncertain issuance waits
60 seconds before another attempt for that installation. Failed retirement is
retained for retry and shutdown, and only verified expiry permits forgetting a
known handle. Shutdown refuses new reads and drains late issuance before retirement.

Scopes carry explicit Public and Private decisions. Standalone configuration keeps
its Public switch and always permits Private, while hosted policy always permits
Public and requires explicit Private consent. Existing scope hashes are incompatible:
finish cleanup with the old Listener and start a fresh journal before upgrading.

## Hosted CI usage

The hosted API uses GitHub's signed `workflow_job` webhooks after inbox admission for a connected organization.
A valid BoxLite resource label on `queued` emits `cloud.ci.request`. For an assigned JIT runner,
`in_progress` and `completed` emit `cloud.feature.use` with `runner_started` and `runner_completed` respectively.

The three phases share an opaque Job correlation ID and use GitHub's phase timestamps.
Each accepted delivery, including a redelivery, generates a separate observation. Count distinct correlation IDs for unique Jobs.
Analytics uses the existing organization binding and the signed payload without reading worker allocations, polling GitHub, or writing scheduler state.
