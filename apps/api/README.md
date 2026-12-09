# API

The NestJS control-plane service. See the
[hosted platform](../../docs/contributing/architecture/platform/README.md) for how it fits with
the other services and [service interfaces](../../docs/contributing/architecture/platform/api.md)
for its interfaces.

## Development runtime

API development and tests require Node.js 22.14+ within the 22.x line, or 24.10+,
as declared in [`../package.json`](../package.json). The database must be PostgreSQL
16 or later; startup reads `server_version_num` and refuses to serve on an older server.
Use Node.js 24 locally to match the production image:

```bash
nvm install 24
nvm use 24
corepack enable
```

The disposable-email dependency requires this runtime range. The Jest adapter uses
Node's native loader to exercise the published ESM package and its bundled domain list.
The API test configuration repeats the shared CI Listener aliases alongside that
dependency's type mapping because TypeScript replaces inherited `paths` as a whole.

Account-link flow tests load the Auth0 Action template with every deployment placeholder filled.
Their SPA fixtures leave the optional MCP resource URL empty, matching the deployment default.

The MCP attach telemetry fixture uses Node's event emitter for WebSocket listeners.
It checks that a ticketed attach request produces no outgoing client span and
that exported span attributes and events omit the ticket. The MCP controller
tests use a real private WebSocket to check execution output and
insufficient-balance refusals.

The MCP dispatcher streaming test sends data every 50 ms for longer than its
one-second idle deadline, leaving scheduling room on coverage-instrumented CI.
It checks every response byte and total elapsed time; a separate stalled-route
case still verifies idle cancellation. The fixture stops sending when its socket closes.
The PostgreSQL worker takeover test expires the stored lease at the pre-persistence
hook, then acquires a replacement through the real lease store. Preparation keeps
the normal lease duration, so CI scheduling cannot expire it before the tested boundary.

### Listener configuration tests

`BOXLITE_LISTEN_HOST` selects the API listener address; unset or empty retains
`0.0.0.0`, while the managed local E2E launcher supplies `127.0.0.1`.
`make test:apps:api TEST_FILES=main.spec.ts` exercises the real bootstrap entry
with infrastructure dependencies mocked and checks the address passed to Nest's
listener for all three cases. It does not start PostgreSQL or a VM.
The CI Listener service is mocked at the service boundary, so bootstrap tests do
not load its runtime and archive dependencies through the partial filesystem mock.
They also check that Listener startup occurs once, after HTTP starts listening;
the Listener's own suites exercise its implementation.

### Hosted CI lease storage

The hosted listener stores scheduler identity and epoch in `@owner`, and its
renewable deadline in `@lease`. Execution checks lock the stable identity row;
renewal validates that identity and updates only the deadline. A snapshot created
before renewal can therefore lock the same owner without a renewal-induced
serialization failure. There is no automatic transaction retry; actual takeover
or other database failures still propagate.

Initialization atomically upgrades existing combined owner records while
preserving their identity, epoch, deadline and execution journal. Old binaries
reject the upgraded owner schema and stop renewing, so rollout can pause
scheduling until the preserved lease expires. This is a forward state-format
upgrade: do not revert to an older binary or delete the journal to roll back.
See [shared lease semantics](../libs/ci-listener/README.md#execution-lease-storage)
for locking, expiry and migration rules.

When `CI_SCHEDULER_GENERATION` is configured, the serving host activates that
deployment only after HTTP starts listening. Activation waits for outstanding
execution transactions, advances the owner epoch and deployment atomically, and
expires the old lease. Old deployments cannot renew, reacquire or commit execution
writes, even while their WebSockets remain open. The owner uses schema 3; workers,
resource identities and quota records are preserved. Ingress stays independent of
execution eligibility. See [deployment eligibility](../libs/ci-listener/README.md#deployment-eligibility).

`make test:apps:api TEST_FILES=ci-native-state.spec.ts` exercises concurrent
renewal without snapshot restarts, takeover fencing and error propagation against
PostgreSQL. Supply `DB_HOST`, `DB_PORT`, `DB_USERNAME`, `DB_PASSWORD` if needed,
and `DB_DATABASE` for a disposable local database; without `DB_HOST`, it skips.
The suite creates and drops its own schema and accepts only loopback database hosts.

### Production entity metadata checks

`make build:apps:api` and the API Docker build validate PostgreSQL entity metadata
from the compiled production `main.js`. The check stops before Nest initializes
services and rejects unsupported column types without database or Redis access.
It covers compiled mappings, not full application startup or deployed schema compatibility.
Enum-backed varchar columns need an explicit SQL type: `Checkpoint.sourceState`
uses `@Column('varchar')` because production compilation can emit `Object` metadata
for the imported `BoxState` enum even when source-level Jest tests pass.

## Organization role authorization

The organization-role routes require OWNER membership, including listing roles.
OrganizationActionGuard reads method requirements before controller requirements;
a controller-level OWNER requirement applies to methods without an override.
System administrator exemptions and API-key capability checks retain their own rules.

Role update and delete carry the authorized organization ID into the service.
Custom-role lookup requires both that organization ID and the requested role ID;
a foreign or unknown custom role returns 404 without changing stored data.
Missing organization or role IDs are rejected before querying. Global roles remain
visible in role listings and reject update or delete with 403.

For example, an OWNER of A can edit A's custom role, but using B's role ID through
A's route returns 404. A MEMBER of A receives 403 on all four role routes.
Updated permissions apply to assigned members when their membership is reloaded;
OrganizationAccessGuard caches memberships for up to ten seconds. Role update and
delete invalidate every member holding the role after the write commits, so a
permission change does not wait out the TTL. The loaded member list only names those
memberships: update writes the role row alone, and delete removes the role's
assignments itself, so an assignment changed concurrently is left as it is.

Run `make test:apps:api TEST_FILES='organization-action.guard.spec|organization-role.authorization'`
with `DB_HOST=127.0.0.1`, `DB_PORT`, `DB_USERNAME`, `DB_DATABASE`, and any required
`DB_PASSWORD` for a disposable PostgreSQL database. The HTTP/storage suite creates
and drops a unique schema, requires a loopback database host, and skips without
`DB_HOST`. It exercises the production authorization guard and repository queries;
JWT identity setup, rate limiting, and Redis transport use test doubles.

## Organization suspension

Organization access caches organization records as JSON for 60 seconds. Suspension,
unsuspension, email-verification unsuspension, and deletion invalidate the entry after their
transactions commit. Cache backfills carry a Redis generation: an in-flight query that started
before invalidation cannot write its old result back afterward. On cache reads, organization
timestamps are restored to `Date` values, including `suspendedUntil`; a null deadline keeps a
suspension indefinite. Failed invalidation falls back to the 60-second TTL.

`OrganizationAccessCache` backs the HTTP guards and the WebSocket attach path with the
same `organization:<id>` and `organization-user:<id>:<userId>` keys, JSON shapes and TTLs,
so whichever writer landed last sets the expiry and every reader observes the same
freshness. Organization identifiers are keyed in canonical lowercase, so a mixed-case,
bare or braced UUID from a URL shares the entry its canonical form fills and invalidates;
a malformed spelling keeps its own key and fails in the loader. User ids stay
verbatim, because PostgreSQL compares them case-sensitively. A Redis read, parse or write
failure falls back to the database value instead of denying the request. Backfills run through `SET ... IF`
against a per-key Redis generation counter, so a load that began before an invalidation
cannot write its stale result back afterwards; concurrent misses for one key share a
single in-flight load within the process. Suspension, unsuspension, email-verification
unsuspension, deletion, rename, default-region, network-egress, experimental-config and
nested-virtualization writes invalidate the organization entry after commit; membership
add, update, removal, account-link moves and custom-role changes invalidate the affected
membership entries. A failed invalidation falls back to the TTL. Deleting a custom role
removes its assignments and the role in one transaction and invalidates the memberships
the assignment delete returned. The role delete is conditional on no assignment remaining,
and an assignment that lands meanwhile is rolled back and retried so it is removed and
reported as well: one committed between the two statements leaves the conditional at zero
rows, and one still uncommitted there trips the role's foreign key once it commits, because
the delete waits on its key share without re-evaluating the conditional. No role row lock
is taken, so a concurrent assignment cannot deadlock with it.

## Request metadata caches

API-key validation runs through one in-flight Promise per key hash within each API
process, so concurrent requests presenting the same bearer token share a single
Redis or PostgreSQL lookup instead of stampeding it on a cold key. The resolved user
is cached under `api-key:user:<userId>` for `API_KEY_USER_CACHE_TTL_SECONDS`. The
runner auth context is additionally kept in a 10,000-entry in-process LRU for 60 seconds,
keyed by key hash, so a runner polling or reporting repeatedly does not re-read its
key on every request; a cached context is returned before the user-key lookup and is
never shared across strategy instances. Revoking or rotating a runner key therefore
takes up to 60 seconds to reach a process that already cached it, and each API
instance holds its own copy. `GET /runners/me` reads the runner row uncached and
rejects a key that no longer matches, so a key rotated in place never reaches the
previous key's holder through that window. `ENABLE_RUNNER_AUTH_CACHE=false` bypasses that LRU
without a redeploy.

`isNestedVirtualizationEnabled` keeps the policy in a 1,000-entry in-process LRU for
60 seconds and coalesces concurrent misses through the same singleflight. That cache
serves create admission only. Create dispatch reads the current row through
`readNestedVirtualizationPolicy`, never the cache, so an administrator's disable takes
effect on the next dispatch on every instance; a nested Box is never downgraded after
the fact, so this is the one read that must not be stale. `ENABLE_API_MODULE_CACHE`
defaults to true; set it to false to read the policy from PostgreSQL on every call.
`setNestedVirtualizationEnabled` drops the local entry, so an administrator change
reaches the instance that made it immediately. Warm-pool eligibility is part of admission,
so for up to 60 seconds after enabling, another instance may still claim a plain warm
Box; disabling is immediate on every instance. Both `ENABLE_API_MODULE_CACHE` and
`ENABLE_RUNNER_AUTH_CACHE` are read when configuration loads; changing either requires
a restart.

## Registration configuration

Turnstile registration protection is opt-in. Leave `TURNSTILE_SITEKEY` unset or
blank to create local users automatically after OIDC authentication, without a
widget or Cloudflare credentials. A nonempty sitekey enables protection and then
requires `TURNSTILE_SECRET_KEY` and `TURNSTILE_EXPECTED_HOSTNAMES`. Hostnames are a
comma-separated list without schemes, ports or paths. `TURNSTILE_TIMEOUT_MS`
defaults to 5000 and must be a positive integer when enabled. Invalid enabled
settings stop startup and identify the setting without printing its value.
Hostname matching ignores DNS letter case and requires an exact allowlist entry;
subdomains and suffixes are not implicitly trusted.

`GET /api/config` omits `turnstile` when protection is disabled. When enabled, it
publishes only `turnstile.sitekey` and `turnstile.action` (`signup`).
The secret, allowed hostnames and verification timeout remain server-side. Restart
the API to change a widget configuration; the dashboard reads it at runtime.
The generated TypeScript and Go configuration models accept an absent `turnstile`.

## Hosted Box inventory

`GET /v1/boxes` and its prefixed alias return an organization-scoped live list,
ordered by immutable Box ID ascending. `pageSize` defaults to 100 and accepts
integers from 1 through 1000. Follow `next_page_token` as `pageToken` until the
response omits it; repeat the same `status` selection. Page size may change.
MCP `listBoxes` delegates to this REST operation and uses the same continuation.
A resolved organization is required, including for system administrators; requests
without one return 400 before querying inventory. A non-`default` path prefix must
match the resolved organization; unresolved or mismatched prefixes return 400.

Deployment must coordinate client upgrades with the bounded server response.
Previously released native clients that issue only one list request return at most
the first 100 Boxes after this server change. Upgrade those SDK/CLI clients to a
version that follows continuation tokens before deploying this behavior for
organizations with larger inventories; this endpoint has no legacy unbounded mode.
The cloud E2E sweep follows every inventory continuation before selecting stale
Boxes, and network-policy readback follows pages until it finds the target Box.
Both remain correct when the organization inventory exceeds the default page size.

Filtering occurs before the database limit and matches the response's public
`status`, including desired-state transitions. For example, a stored started Box
targeting stopped matches `stopping`, while a stopped Box targeting started matches
`configured`. Archived Boxes match `stopped`; eligible errors and resizing match
`unknown`. `paused` and `failed` are accepted but currently have no hosted matches.
Destroyed Boxes and error Boxes targeting destruction remain excluded.

Tokens are opaque, versioned and bound to organization, resource and status;
malformed or incompatible tokens and invalid/repeated query values return 400.
Base64url is encoding, not a signature: tokens carry a position, and every page
reapplies authorization using the current authenticated organization. Deleting the
boundary Box does not prevent continuation. Concurrent state changes and inserts
behind the cursor require a fresh scan for a complete current inventory; pages
are not a cross-request snapshot or creation-time ordering.

Run `make test:apps:api TEST_FILES=box-inventory.integration.spec` with `DB_HOST`,
`DB_PORT`, `DB_USERNAME`, `DB_DATABASE` and any required `DB_PASSWORD` to exercise
real PostgreSQL queries, REST validation and MCP dispatch. The suite uses a unique
schema and drops it afterward; it skips without `DB_HOST`. Authentication guards
and enrichment dependencies are replaced in this harness, so it does not establish
credential-policy enforcement or deployed infrastructure behavior.

## HTTP forwarding to runners

The REST controller owns one HTTP proxy for execution, file, metrics and SSH
management requests. After admission it resolves the runner for the current Box.
The destination, internal Box path, credential and timeout belong to that request.
File transfers disable the upstream timeout, `POST /exec` allows six minutes (360s) — and `sync: true` requests verify that the target runner advertises the `sync-exec` capability before forwarding — while other routes use five minutes.
Overlapping operations can complete or disconnect independently.

## Request idempotency and replay

Hosted `/api/v1` writes returning finite JSON or empty responses honour an optional
`Idempotency-Key` UUID header through `RequestReplayInterceptor`, after authentication,
organization membership, and resource permissions. New write routes are covered automatically;
controllers do not opt in or manage reservations. Requests without the header execute normally.
File transfers, WebSocket upgrades, and public or private tunnel preparation reject the header before
their operation begins. Organization invitations retain their separate transactional replay, including
their declared MCP `Idempotency-Key` input.

For example, retrying `POST /boxes` with the same key and input returns the original Box ID
and creation response even after quota fills or the Box changes state. Object key order is
ignored; target parameters, query values, arrays, types, explicit null, and absent bodies matter.
Equivalent organization-prefixed routes share identity after the prefix is authorized.

Hosted Box API errors expose `code` and `message` at the top level; local runtime errors
nest these fields under `error`. Both use the shared OpenAPI `ErrorResponse` definition.
The mismatch, pending, and unknown status/code pairs follow [E2B's idempotent creation contract](https://docs.e2b.dev/sandbox/idempotency).

| Condition                                                                      | Response                                                     |
| ------------------------------------------------------------------------------ | ------------------------------------------------------------ |
| Original success recorded                                                      | Original status, serialized bytes, Content-Type and Location |
| Invalid or duplicate key, or a keyed request body with a non-JSON content type | `400`                                                        |
| Same key with changed business input                                           | `409 idempotency_request_mismatch`                           |
| Original owner still active                                                    | `409 idempotency_in_progress`                                |
| Outcome cannot be confirmed                                                    | `422 idempotency_outcome_unknown`; no redispatch             |
| Reservation storage unavailable                                                | `503 idempotency_storage_unavailable`; no dispatch           |

Records expire 24 hours after first use. Heartbeats and retries preserve this absolute deadline.
Only trusted validation or proven pre-effect admission errors make the same key retryable.
Submitted work, downstream errors, disconnects, and unclassified exceptions retain the fence;
the original owner can still record a late success. Never automatically switch keys after unknown.
The response representation is limited to 1 MiB. Oversized responses and interrupted runner
responses retain unknown. Records store the response, request fingerprint, and trusted resource
metadata so audit entries for the original request and its replays identify the same resource.
Cookie, CORS, authentication, and tracking headers belong to the current request.

Replay uses a dedicated Redis connection with one-second connection and command deadlines,
and no offline command queue or command resend. It requires `maxmemory-policy=noeviction`,
which it checks with `INFO memory`. The ElastiCache and Memorystore stacks set this policy.

```mermaid
sequenceDiagram
    participant Client
    participant API
    participant Redis
    Client->>API: Send keyed write
    API->>Redis: Send claim with owner token
    API-->>Client: Deadline expires, 503 before dispatch
    API->>Redis: Queue cleanup on the same connection
    Note over Redis: Redis resumes and processes the claim before cleanup
    alt Token still owns a fresh reservation
        Redis->>Redis: Delete reservation
    else Token still owns a reclaimed reservation
        Redis->>Redis: Restore retryable state with original fingerprint and expiry
    else Owner differs or a response exists
        Note over Redis: Preserve the current record
    end
```

Capacity refusal rejects new keyed work before dispatch. Success delivery does not wait for
response persistence; a retry in that short window receives 409. Redis loss, expiration, or
manual deletion ends the guarantee. `GET /config` advertises `PT24H` and served operation IDs.
MCP forwards the same key and business input; wait options only control result observation.

Deployment must drain keyed writes, replace every API replica, then reopen traffic. A rollback
must retain the shared reader/fence or stop the affected writes; a version that ignores valid
keys cannot safely receive retries.

Run `make test:apps:api TEST_FILES='request-replay|volume-access.guard|image-admission.service|box.service.spec'`
with `REDIS_HOST/REDIS_PORT` for HTTP replay, Redis ownership, runner proxy, authorization and refund regressions.
The suite focuses on shared replay boundaries rather than repeating every business resource's persistence tests.
Missing Redis configuration skips integration tests and does not establish the contract.
The capacity test requires a local `redis-server` executable to start an isolated noeviction instance.
Install it before running the replay integration suite; a missing executable fails that test.

Cross-replica assertions wait for the exact record to become complete: receiving the owner's
HTTP success alone does not establish that Redis has stored it. Transport tests cover keyed file
rejection and WebSocket attachment before side effects; existing guard tests cover trusted resource ownership.
Storage fault regressions hold a real Redis reservation past the caller deadline and verify its release;
corrupt records, oversized responses and unsafe eviction policies retain the request fence or reject dispatch.
The concurrent HTTP test observes a renewed owner heartbeat before retrying on another replica.
Disconnect tests confirm that an unfinished owner remains fenced and can publish its late response;
failed outcome persistence also keeps retries from dispatching the business operation again.

A Box rejected at its creation limit refunds exactly one cold-pull charge to the window that paid it.
Refunds preserve the window's expiry; an expired ticket cannot debit a replacement window.

## Registration email policy

With protection enabled, new OIDC identities register through `POST /api/auth/register`,
using an API-audience Access Token and a `turnstileToken` string of 1–2048 characters.
Ordinary JWT-authenticated requests then return `403 registration_required` until that
account exists. Database-account email verification remains an Auth0 Action responsibility.
The API's registration email policy requires an email address for a new local user.
`UserService.create` trims and lowercases each non-empty email, validates its syntax,
then rejects disposable domains before persisting the user or creating a default organization.
This covers database, social and enterprise OIDC identities, CLI authentication and administrator-created users.

| Rejection                          | HTTP status | Error code         |
| ---------------------------------- | ----------- | ------------------ |
| New OIDC identity has no email     | 403         | `email_required`   |
| Provided email has invalid syntax  | 400         | `invalid_email`    |
| Disposable domain or its subdomain | 403         | `disposable_email` |

Existing users can still log in, update their email and link identities; the email-free bootstrap administrator is preserved.
Auth0 signup and verification emails are unchanged: this policy rejects local BoxLite account creation after authentication.
The API uses the bundled list from `@visulima/disposable-email-domains/edge`, pinned to version `2.0.20`.
The list includes `drtall.com` and `emailkeep.com` and matches their subdomains.
Deploy the API after upgrading the package to apply the new list.

Run `make test:apps:api TEST_FILES='user.service.registration-email|jwt.strategy'` for the registration checks,
and `make build:apps:api` to validate the production bundle and dependency imports.

## Coupon link claims

`POST /api/organizations/:organizationId/coupon-claims` accepts
`{ "eventId": "evt_coupon_001", "couponCode": "ABCD-EFGH" }` from a verified
organization owner. The API sends a `RedeemCouponAfterBindCard` event to
`POST /internal/organization/:organizationId/billing-events` with a UTC
`occurredAt`, the supplied event ID, and `data: { "coupon_code": "ABCD-EFGH" }`.
It checks the current owner membership and uses the organization's stored UUID in the Commerce path.

Set `BILLING_API_URL` to enable claims and `USAGE_EXPORT_TOKEN` to authenticate
the internal request. The destination defaults to the origin of `BILLING_API_URL`.
For example, `https://commerce.example/api/billing` sends claims to
`https://commerce.example/internal/organization/:organizationId/billing-events`.
`USAGE_EXPORT_URL` overrides that origin and preserves any configured path prefix.
With `BILLING_API_URL` unset, the endpoint returns HTTP 503 even when both usage export settings are present.

The first accepted delivery returns HTTP 202 with `status: "pending"` and
`result: null`. Retrying the same event ID reads its current status and saved
result. Coupon eligibility errors preserve the Commerce status and reason.
After a timeout, retry the same organization, code and event ID. Registration
commits before the Dashboard submits a claim.

## Background lifecycle requests

The [billing admission snapshot](../../docs/contributing/architecture/platform/api.md#organization-billing-admission)
supplies both the process-local admission set and each collection's stop batch.
The collector and stop worker hold separate Redis leases. A new collection
replaces the stop batch even if admission membership is unchanged. Only rows
confirmed negative in that collection authorize new stops.

Automated stop requests use `BoxService.stop` with a platform operation context.
A stable `started` Box moves to `pending=true`, `desiredState=stopped`, and emits
the normal Stop event. The existing manager and Runner complete the transition.
Conditional repository updates serialize competing lifecycle requests and reject
a Stop if the Box's organization changed after lookup.

With billing enabled, each idle API replica tries to acquire the stop lease
every five seconds (about 12 attempts per minute). The lease owner then checks
for a pending batch.

The worker submits stops sequentially within 30 seconds of the start of the
Commerce request. It waits for each submitted operation and saves the last attempted
creation timestamp and ID in a shared Redis checkpoint before releasing its lease.
The next run starts after that position and wraps around, including when a different
worker acquires the lease or the previous Box no longer appears in the candidates.
Only the current lease owner may save progress. Failed attempts advance it too.
The checkpoint uses the lease key as a Redis hash tag, preserving the lease key
while keeping both keys in one slot. Lease acquisition waits at most one second;
cancellation releases any lease returned after that wait ends.

Background Stop lookups and updates limit each database lock wait to 500 ms. A lock
timeout rolls back the transaction before processing the next candidate; a later
run can retry that Box. The setting ends with the transaction and does not affect
ordinary user Stop requests. Bounded lookups bypass the query cache and retain
ID-first lookup with name fallback. Candidate reads use a separate transaction with the
same lock wait bound, so a table lock cannot keep the scan waiting indefinitely.

The automatic stop worker cancels pending work in `beforeApplicationShutdown` and
awaits submitted operations before releasing its lease. This finishes before HTTP
connections drain, so a long request cannot keep a worker submitting new stops.
Cancellation does not undo an accepted Stop intent. Integration tests check
persisted intent and lifecycle events; physical Runner shutdown requires
end-to-end verification.

The shutdown tests start collection and sweeping explicitly while the HTTP
adapter holds the drain open. A separate integration test runs the real
scheduler and checks that it submits Stop intents for running Boxes.

Run `make test:apps:api TEST_FILES='box-billing-state|billing-snapshots|redis-lock.provider'`
with the test PostgreSQL and Redis settings to exercise publication, fencing,
HTTP deadlines, stop dispatch and shutdown.

### Billing snapshot load and partial-stack verification

A local run on December 6, 2026 used two Nest API processes and a separate
Nest process serving the Commerce controller.
PostgreSQL held 100 synthetic wallet organizations in connection-local tables
created from the Commerce table definitions. The fixture included negative,
zero and positive balances and 49 remaining subscription lots, 25 expired.
Both API processes used the same isolated Redis keyspace. A blocked stop
callback held the sweep lease while collection and distribution continued.

| Measurement                                  |       Result |
| -------------------------------------------- | -----------: |
| Sequential authenticated aggregate requests  |          100 |
| Organizations per response                   |          100 |
| JSON response size                           | 10,561 bytes |
| HTTP p99, including body transfer            |      4.50 ms |
| PostgreSQL query and mapping p99             |      3.11 ms |
| HTTP timeouts                                |            0 |
| Margin to the 10-second deadline at HTTP p99 |  9,995.50 ms |

The request test measured elapsed milliseconds from acknowledged Redis
publication to each API's in-memory update. It held the stop callback for
185 seconds.

| Wallet transition                          | API 1 | API 2 |
| ------------------------------------------ | ----: | ----: |
| Nonnegative to negative                    | 4,962 | 4,962 |
| Negative through ERROR and absence to zero | 4,933 | 4,936 |
| Zero to negative                           | 4,930 | 4,935 |
| Negative to positive                       | 4,848 | 4,853 |

Both processes retained the same blocked version during the ERROR and
missing-row collections. The other organization stayed allowed. Across six
collections, the interval from HTTP completion to the next request ranged
from 30,002 to 30,080 ms.

A stable-version run recorded API check completions 4,986–5,013 ms apart.

For both organizations, the harness sent `POST /api/v1/boxes` to each Nest
listener. Both APIs returned 403 for the restricted organization and 201 for
the other. The denied responses carried `insufficient_balance`. Fresh requests
returned the same statuses after the single-organization ERROR and again after
the wallet row was absent. After either zero or positive recovery, both APIs
returned 201 for both organizations.

The benchmark exercised the production Commerce aggregate query, controller
and service authentication with the three wallet tables at this fixture size.
The Box request test used the production Box controller and organization
permission guard with fixture tenant identities, membership, quota and Box
creation. The separate lifecycle integration suite
verifies persisted stop intents. Physical Runner execution remains outside
this test.

Use `make coverage:api TEST_FILES='<spec pattern>'` for focused coverage checks.
This selects test files while retaining the configured coverage sources and exclusions.
A pattern matching no test files fails. PostgreSQL/Redis integration suites require
`DB_HOST`, `REDIS_HOST`, and the corresponding connection settings; they skip when
either host is unset.
The `api:test` cache includes PostgreSQL and Redis hosts, ports, usernames, passwords,
and the database name, so changing connection settings invalidates cached results.
Coverage runs bypass the cache.

## Checkpoint capture

`POST /api/v1/checkpoints` accepts `source_box_id`, an optional `name` and an optional
`kind` of `disk` or `full`. Omission selects `disk`. Explicit `null` returns HTTP 400.

- `disk` requires an idle, `stopped` source Box. Stop the Box and wait for `stopped`
  before capture.
- `full` returns `400 Bad Request` with `code: "unsupported"` when checkpoints are
  disabled, `MEMORY_CHECKPOINTS_ENABLED=true` is not set, or the source runner
  lacks `memory_checkpoint`. When enabled, full capture requires an idle, running
  (`started`) Box on a runner with `memory_checkpoint`. Its responses include
  `kind: "full"` and omit `memory_size_bytes` while `creating`. Once `ready`, they
  report the known memory size, including `0`.

`GET /api/v1/config` reports `capabilities.memory_checkpoints_enabled: false` when
full capture is disabled and `true` when it is enabled.

`GET /api/v1/checkpoints` and `GET /api/v1/checkpoints/{id-or-name}` read the
organization's records. Create, list and detail responses include the checkpoint's
`kind`. Disk checkpoints omit `memory_size_bytes`. List and detail responses omit
stored environment values and internal object locations.

The routes also accept the organization path prefix. Capture requires Box write
permission, and reads require organization membership under the Box read policy.
Checkpoint operations stay outside the MCP OAuth allowlist, like export/import.
The `checkpoints` collection name is reserved and cannot be claimed as an application subdomain.

Both kinds require a source on a ready v2 runner, without volumes or secrets.
A source state mismatch returns HTTP 409 with `code: "invalid_state"`.
Checkpoint capture does not automatically stop the source. Creating a checkpoint
holds the source's `BOX` job slot until native export completes. The completion
transaction clears its checkpoint ownership marker and creates an
`UPLOAD_CHECKPOINT` job under `CHECKPOINT`, so upload does not hold the source's
job slot. Only a matching successful upload makes the checkpoint `ready`. Runner
failures or invalid archive metadata make it `failed`; they do not recreate or
destroy the source.

The checkpoint persists its captured execution settings and immutable archive
identity. It has no source Box foreign key: deleting the source after export
does not delete the checkpoint. Duplicate or stale callbacks cannot advance a
newer operation. A reconciliation task replays durable terminal jobs after a
lost callback or API restart.

`POST /api/v1/boxes` accepts `checkpoint_id` and an optional `name` to create a
new Box from a ready checkpoint. It returns `201` with the Box and requires Box
write permission. `checkpoint_id` is mutually exclusive with `image` and
`rootfs_path`. The Box inherits the checkpoint's saved settings, so any other
field returns `400`. Requests without `checkpoint_id` are unchanged.
The existing scheduler selects a compatible ready v2 runner; creation skips the
warm pool. Box admission, the import operation and its job commit together, so
quota, name conflicts or a checkpoint deleted during admission leave no job.

`DELETE /api/v1/checkpoints/{id-or-name}` requires Box write permission and
returns 204 after object and metadata deletion. It refuses active capture and
pending or failed import use. `force=true` ignores absence only. Object deletion
runs outside the database transaction after persisting `deleting`; failures
retain that state and quota for retry. Checkpoints also protect their referenced
organization image and matching registry credential after source deletion.

Capture source selectors and checkpoint selectors resolve an exact ID before
falling back to a name within the organization. An existing name cannot shadow
an ID during capture, Box creation or deletion. Checkpoint creation rejects names that
match an existing checkpoint ID in that organization.

Creating a Box from a checkpoint emits the ordinary `BoxEvents.CREATED`
notification after the Box, import job and operation commit. Failed admission
does not emit it; listener failures are logged without repeating creation.

The import completion transaction verifies operation ID, target sequence and
current job ownership, then marks the Box `stopped` and clears its checkpoint
ownership. The desired state `started` then starts it. Late or replayed callbacks cannot commit
an older attempt. If that commit fails after native import, reconciliation
replays the durable success receipt without scheduling another import.

A failed import, including a terminal runner job whose success receipt is
missing or invalid, leaves the Box in `error` and keeps its checkpoint use.
There is no in-place retry or replacement: delete the Box, then create another
from the checkpoint. The HTTP state wait is bounded to 30 seconds and does not
cancel accepted runner work. Every post-admission wait failure includes the
`boxId` error field, even when a terminal failure occurs before timeout.
Clients must query that identity before submitting another create.
The REST SDK includes the admitted identity in its error message as
`(boxId: ID)`, including terminal import failures, so callers can find the Box.

Checkpoint-created Boxes record the ordinary `box.create` requested event after
admission, followed by success or exception when the import outcome commits.
Invalid success receipts record exceptions. Replayed callbacks do not duplicate
outcomes; a process crash after commit can still lose the in-process log.

`POST /api/v1/boxes/import` is not routed on the cloud API; binary archive
upload stays unavailable there.

Explicit target deletion cancels its import operation and advances the target
sequence before scheduling native destruction. Late callbacks cannot commit
configuration; the runner also durably retires that public target before native
destruction, preventing delayed imports from recreating it. An already absent
native target counts as successful destruction.
Cancelled checkpoint targets remain eligible for destruction retries even in
`error`; retention cleanup keeps their rows until native deletion is confirmed.
Checkpoint deletion, including force, rejects cancelled targets that have not
reached `destroyed`, before deleting any archive or operation marker. This keeps
both periodic destruction retries and retention protection active.
Export completion commits the upload job before notifying the runner's Redis
queue. If notification fails, the durable job remains available to polling.

| Boundary                  | Job owner               | Source busy    | Archive ownership and retry                                                          |
| ------------------------- | ----------------------- | -------------- | ------------------------------------------------------------------------------------ |
| Export pending or running | Source `BOX`            | Yes            | Runner retains its private export directory.                                         |
| Export receipt accepted   | `CHECKPOINT` upload job | No             | Checkpoint owns the immutable archive; upload retries reuse it.                      |
| Upload receipt accepted   | No active capture job   | No             | Object storage holds the archive; runner staging can be reclaimed.                   |
| Import pending or failed  | New `BOX`               | Not applicable | Operation retains checkpoint use and Box ownership until completion or Box deletion. |

Run the transaction and HTTP admission checks with
`make test:apps:api TEST_FILES='checkpoint|job-state-handler'`, providing
`DB_HOST`, `DB_PORT`, `DB_USERNAME`, `DB_PASSWORD` and `DB_DATABASE` for a test
PostgreSQL instance. Without `DB_HOST`, the database suites are skipped.
Checkpoint ownership lives in `box_checkpoint_state`, an optional one-to-one
record keyed by `boxId`. Ordinary Box queries do not load this table. Lifecycle
synchronization and deletion explicitly read Box and checkpoint ownership in
one query; callback transactions lock the checkpoint, Box, coordination record,
then operation in that order. The Box lock also serializes first use before a
coordination record exists.

Export releases `activeJobId` after the native export finishes. Import failure
retains ownership until the Box is deleted; success clears it while retaining
`sequence`. Deleting a Box with an unfinished import advances `sequence`, so
receipts from the cancelled import are rejected. Soft deletion
retains the coordination row; physical Box deletion cascades only that row,
leaving independent archives and operation history intact.

New Box creation validates and locks its checkpoint before insertion, then
writes checkpoint coordination after the Box exists, all in the same admission
transaction. The checkpoint migration creates these separate tables without
adding columns to `box`; unrelated Box-only fixtures do not need that migration.
Fixtures exercising lifecycle synchronization or deletion must register
`BoxCheckpointState` and create its table, even when no checkpoint is active.
The transaction tests inject a failure after the Box write and before operation
completion; they verify rollback and concurrent replay against PostgreSQL.

Provision `CHECKPOINT_ARCHIVE_PREFIX=gs://<bucket>/checkpoints/` and grant the
API/runner identities object access. Storage alone does not enable admission.
After compatible runners are deployed, set `CHECKPOINTS_ENABLED=true` to allow
capture and checkpoint import; it defaults to false, including mdeploy stacks.
Disabling admission keeps existing records readable and lets accepted jobs finish. The optional
`CHECKPOINT_MAX_PER_ORGANIZATION` defaults to 10; creating, ready, failed and
deleting records all count. Quota and name checks run in the transaction that
creates the export job. An unset prefix returns 503 before source mutation.

Apply the checkpoint pre-deploy migration before API instances that map its
archive, operation and coordination tables, and before enabling
`MEMORY_CHECKPOINTS_ENABLED=true`. Enable capture after compatible runners are
available. Rollback refuses while checkpoints or incomplete checkpoint jobs
remain; it retains the additive, unused PostgreSQL job-resource enum value.

## Secret headers

Both creation APIs require a secret's non-empty `headers` map, for example
`{"Authorization": "Bot {value}", "X-Key": "{value}"}`. All entries use that
secret's value; omission, null and empty maps are rejected.
Validation runs before persistence and applies the shared
[secret configuration rules](../../docs/reference/configuration.md#secrets),
including templates, control bytes and case-insensitive host/header conflicts.
Different secrets may share a host when they configure different headers.

Upgrade every eligible runner before upgrading the API or accepting custom
`headers`. Old runners silently ignore the map and use the default Authorization
template; the API currently has no runner capability gate for this feature.
Do not dispatch creation or recovery with custom headers to old runners,
including during rollback. Keep such workloads on upgraded runners.

## User creation transactions

User creation inserts a new row and reads database defaults in the same transaction
that emits the creation event and creates the default organization and owner. An
organization failure rolls back the user. Creating a duplicate user ID returns
`409 user_already_exists` without replacing data; other database errors retain their
original behavior. Concurrent attempts can commit only one user and default organization.
Both the current `user_id_pk` and legacy `PK_cace4a159ff9f2512dd42373760` user
primary-key constraints receive this duplicate-ID handling.

## First local registration

When protection is enabled, registration verifies the challenge server-side, including its hostname and `signup`
action, before inserting the user and creating their default organization in one
transaction. A new account returns `201 UserDto`; an existing identity returns `200`
without validating the challenge again. Both require a valid JWT and request body.

Challenge rejection returns `403 turnstile_verification_failed`; verification service
failure returns `503 turnstile_unavailable`. Neither creates a local account. The
internal registration endpoint is excluded from public Swagger and MCP tools.
Existing users, including MCP tokens without profile claims, keep their local profile
and existing permissions. When protection is enabled, new MCP users first register in Dashboard.
Notification connections check local user existence before joining rooms.
A failed user lookup closes the transport before room admission so Socket.IO can
retry after recovery. Unknown users and invalid credentials are rejected.

## WebSocket upgrades on the shared HTTP server

Socket.IO notifications at `/api/socket.io/` and the exec attach proxy both
listen on the API's HTTP server, so each upgrade reaches both. The notification
gateway disables engine.io's `destroyUpgrade` cleanup, which ends any upgrade
outside its own path that has written nothing after one second: a legitimate
attach handshake waits for the Box to resume and for the runner to answer.
`main.ts` closes upgrades on every other path itself.

```mermaid
sequenceDiagram
  participant C as Client
  participant H as http.Server
  participant E as engine.io (Socket.IO)
  participant M as main.ts
  participant R as Runner
  C->>H: GET …/attach (Upgrade)
  H->>E: upgrade(req, socket)
  Note over E: not /api/socket.io/, no action
  H->>M: upgrade(req, socket)
  M->>M: authenticate, resume Box, audit
  M->>R: forward the upgrade
  R-->>C: 101 on the same socket
```

Node removes the HTTP server's socket `error` listener when it emits `upgrade`,
so the attach handler owns the client socket from that moment: a client reset
during authentication, Box resume or lookup ends the handshake without an audit
record or a runner request. The same handler bounds the handshake with 120
seconds, the four 30-second waits `ensureReady` can make before the runner
answers. On expiry the client receives `504 Gateway Timeout` and both
connections close; the deadline ends as soon as the runner answers.

## Box create load simulation

`POST /api/v1/boxes/create-simulate` and its organization-prefix alias accept the
same body and require the same Box/volume permissions as REST creation, plus an
optional `emtpy_exec` boolean. The internal routes are excluded from OpenAPI and
generated clients.

`emtpy_exec` defaults to `false`. In that mode the API reads the current
organization policy, region, Commerce limits, image admission/resolution, requested
volumes and Filestore placement, the warm-pool skip flag, and available runners. It
skips warm-pool candidate claims and their queries, checkpoint admission, quota
locking, cold-pull accounting, Secret transfer, Box/Job persistence, lifecycle
events, mutation auditing, organization activity, and runner readiness waits. No
create operation is sent to a runner.

Billing, organization nested-virtualization, and Region reads use the same caches
and singleflight paths as real creation. Billing cache misses backfill the existing
Redis entries, and both Billing resolvers share an organization-plan response within
one simulation request. These cache writes do not modify Box or other business
state. Outer authentication caches and request rate limiting retain their normal
behavior.

Set `emtpy_exec: true` in the POST body to measure the request-handling baseline.
The handler then skips the simulation service and Commerce resolvers after normal
authentication, authorization, and DTO validation. Responses contain the selected
mode, handler latency in whole microseconds, and the instance address:

```json
{ "emtpy_exec": true, "latency_us": 123, "host_for_stat": "203.0.113.10" }
```

The public egress or instance-metadata address is cached once per process. Failed
lookups fall back to a non-internal local IPv4 address. Latency includes the first
address lookup when it occurs during a request. Both modes record
`box_create_simulate_http_duration`; full simulation also records
`box_service_create_simulate_duration` and the existing child stage timings.

Run the read/write boundary, real HTTP route, and trace checks with:

```bash
make test:apps:api \
  TEST_FILES='box-create-simulate|host-for-stat|boxlite-rest-routing|api-timing-traces'
```

## Box startup timeouts

REST creation persists the Box before waiting up to 30 seconds for `STARTED`.
If the wait expires, HTTP 408 includes the existing Box's public `boxId` in the
flat error body. The Box continues starting; clients can read its state with
their existing organization-scoped credentials instead of repeating creation.
The same identity accompanies other Box state-wait timeouts.

Image-preparation timeouts retain `progress` and `Retry-After`. The ID remains
available even if the best-effort progress lookup fails. HTTP status, message,
and synchronous SDK behavior are unchanged; a timeout is not a running Box.

## Create hot path: pool retention, warmup, runner-only auth, and create snapshots

The PostgreSQL pool retains 20 connections by default (`DB_POOL_MIN=20`); the idle timeout defaults
to 30 seconds (`DB_POOL_IDLE_TIMEOUT_MS`). An unset `DB_POOL_MAX` resolves to
`max(10, DB_POOL_MIN)` so the ceiling always holds the configured floor, and `DB_POOL_MIN` is
clamped to a lower explicit `DB_POOL_MAX`. All three knobs must be whole numbers: a malformed value
fails boot instead of silently becoming `NaN`, and an idle timeout beyond the Node.js 32-bit timer
limit fails boot the same way. After `app.init()` and before `listen()`, bootstrap issues `SELECT 1`
through every configured minimum connection in parallel, so the first requests do not pay fresh
physical-connection setup. Warmup is skipped entirely when `skipConnections` is enabled or the floor
is `0`, logs failures, and bounds the startup wait to 30 seconds before proceeding to `listen()`.

`DB_POOL_AGGRESSIVE_WARMUP_ENABLED=true` holds the pool at its ceiling instead of its floor: the floor
becomes `DB_POOL_MAX`, and the boot warmup fills to the ceiling in rounds of five connections. Each
opened connection stays checked out until it has answered `SELECT 1` and the fill ends, because
pg-pool hands a released client to the next caller and the pool would never grow. `DatabasePoolWarmup`
then ticks every ten seconds to replace what was lost and to prove one batch of the idle connections.
pg-pool hands out the most recently released client first, so the tick checks every idle connection
out for a moment, returns all but the five longest-idle that have not answered in the current cycle,
and runs `SELECT 1` on those five; once nothing idle is left unproven the cycle starts over, so a
full cycle covers the pool and any connection rebuilt along the way. A ping gets two seconds to
answer, and a connection that misses it has its socket destroyed before it is handed back as broken,
to be replaced by a later tick. The batch is skipped while requests are queued for a connection, and a
drain under way is returned untouched once a request queues or the shutdown starts. A
fill opens five connections at a time and holds what it opened until it ends; pg-pool hands out an
idle client before it opens one, so the fill checks the idle connections out only while the new ones
are started and returns them without a query. It steps aside between rounds while requests are queued
and stops at the first refused connection so a recovering primary is not pressed. Shutdown waits for a
tick that still holds connections before the pool is ended. Pooled sockets turn on TCP keepalive with a
60-second idle delay: neither the Node client (`keepAlive: false` by default) nor the server
(`tcp_keepalives_idle` at its operating-system default) keeps an idle flow alive by itself, and a flow
idle for 350 seconds is forgotten by the network on current AWS instance types. With the switch off
none of this runs and the pool keeps only its `DB_POOL_MIN` floor.

`JobController` routes authenticate through `RunnerAuthGuard` alone. The guard resolves the
bearer token itself via `ApiKeyStrategy.validateRunner(token)`, which skips the
user API-key lookup path entirely and reads a 60-second, 10,000-entry in-process LRU of runner
contexts keyed by the SHA-256 token hash (`api_module_cache_access{cache="runner_auth"}` counts
hits and misses). A cold miss queries only Runner credentials; revocation or rotation can take
up to 60 seconds to reach every API instance, and a token that is empty, whitespace-only, or
contains embedded whitespace is rejected before any credential lookup. `GET /jobs/:jobId` goes
through a method-level `JobAccessGuard` (list and poll endpoints scope by `runnerId` directly),
while status updates are scoped to the calling runner inside `JobService.updateRunnerJobStatus`
—the runner id is part of the UPDATE's WHERE clause. `validate` stays single-parameter
because passport invokes it as `validate(token, verifiedCallback)`; a second flag parameter
would receive that callback.

Fresh create passes the returned Box state into `waitForStarted` as the initial snapshot. The
state waiter skips its pre-subscription database read but still performs the post-subscription
uncached read that closes the event-registration race, so readiness semantics are unchanged.

## Runner state reports

Runners push their local view to `PUT /box/{boxId}/state`, and `BoxService.updateState`
is the entry point. A report matching the stored state is a no-op, and a stale
`creating` report for a `started` Box is acknowledged without writing: writing it
would move the Box backwards, leave `desiredState` at `started`, and the pending
invariant would then block destroy with "state change in progress". Real runtime
exits (`stopped`, `error`) still write. A `started` report for a Box still shown
as starting completes its stalled startup job once that job has stopped making
progress on its own.

## Registry credential rotation

`PUT /api/images/registries/{id}` replaces a stored username and password/token with `write:registries` permission.
Both fields are required, with the same validation limits as creation; other fields are refused.
The credential ID, registry host, repository prefix, creator and creation time remain unchanged, even while Boxes depend on it.

Deletion still refuses credentials selected by non-destroyed Boxes.

Rotation checks organization-scoped existence, then writes a fresh secret outside any database transaction.
A short PostgreSQL transaction locks and rechecks the credential, reads its current secret version, and updates the login and pointer.
After acknowledged commit, rotation retires the version read under lock; no secret-store call holds the update transaction open.
This reuses Secret Manager and exclusive local files without a migration or new IAM permissions.
Lock contention returns 409 for retry; another organization's credential returns 404 before any secret write.

Deletion or another rotation can finish while the replacement is being written.
A credential deleted before the locked recheck returns 404 and cleans up the replacement; a concurrent rotation retires the version current at the lock.
Transaction-start, lock and pre-commit update failures clean up the replacement after the transaction rejects, preserving the original failure.
An uncertain COMMIT outcome retains both secrets and emits an `update outcome is unknown` warning; reconcile the stored pointer before retiring either version.
A failed old-secret retirement emits `Could not destroy unused registry secret`; the committed update remains successful and cleanup needs retrying.

The warning identifies a version and the cleanup error cause, never its password; the API cannot read registry passwords or validate them upstream.

Before reusing a private bearer, each proxy queries the current credential metadata and compares its secret version with the cached token's version.
After update commits, newly started pulls reject old-version bearers even if old-secret retirement fails.
Secret payloads are read only on authentication challenges; unchanged credentials still reuse their bearer token.

Normally, each private manifest/blob request adds one control-plane lookup; lookup failures reject the pull even when a bearer is warm.
If a secret read races retirement, the proxy refreshes authorized metadata and retries that read once before failing the pull.
Requests whose lookup preceded update may finish; another rotation during the retry can still require a caller retry.
The upstream token itself is not revoked, and anonymous lookup caching keeps its existing TTL.

Deploy the API and proxy before the dashboard; older proxies retain the prior five-minute cache delay until upgraded.
This operation is additive to the control-plane API and does not add portable SDK methods.

Run `make test:apps:api TEST_FILES='registry/'`; set the normal `DB_*` variables to include the real-PostgreSQL mutation tests.
These cover live/stopped Boxes, organization isolation, rollback, concurrent mutations and lost COMMIT acknowledgment with real secret files.
Design: [registry credential updates](https://github.com/boxlite-ai/boxlite/issues/2304).

## Build bootstrap check

Run `make check:apps:api-bootstrap` to compile the API and load its production bundle with the
public example configuration and a temporary RSA identity key. The check creates the full Nest
module, initializes Express routes, loads the PostgreSQL WASM parser, and exports OpenAPI in an
isolated temporary directory. It replaces the existing PostgreSQL seed and Redis subscription
hooks for this check; it does not exercise live database or cache connections. The API image
runs the same route and parser check against its production dependencies while building.
The Node bundle reads `NODE_ENV` at startup so a production container emits JSON logs even
when the build process used development settings. `pino-pretty` is a development dependency.

## Account deletion tests

`src/user/user-deletion-memberships.spec.ts` exercises account deletion through the real services
and event handlers. Its database double runs nested transaction callbacks with the same manager
and supports deletion by ID or field criteria; only the outer transaction records a commit.
The assertions check domain cleanup, preservation of shared organizations and their domains,
and membership revocation after the outer commit. Run it from the repository root with
`make test:apps:api TEST_FILES=user-deletion-memberships.spec.ts`.
The double checks callback execution and row selection; the real-Postgres organization-domain
lifecycle tests cover database rollback.

## Guest Docker privilege

REST creation accepts `advanced.privileged` (default false) and advertises
`privileged_enabled` in `/v1/config`. The option is stored on the Box and
forwarded by both runner adapters on creation and by v0 recovery. Subsequent
starts reuse the runtime's persisted guest settings. The
pre-deploy migration initializes existing Boxes to false. Privileged requests
require fresh Boxes, so a warm-pool Box cannot silently discard the requested
guest policy.

Runner v0 info and v2 health reports advertise `supportsPrivileged`. The API
stores it with a false default and clears it when a report omits it or sends
false. A failed v0 info read leaves the capability column untouched; a successful
report with the field omitted still clears it. Timed-out checks recheck cancellation
after reading the runner and before submitting a health update, so a delayed read
cannot resume and overwrite a retry's report or emit a stale state event.
Privileged creation and migration
select only runners reporting support; create and v0 recovery also reject an
unsupported target before dispatch.
Ordinary Boxes retain the existing scheduling rules. `/v1/config` describes API
support independently of current runner capacity. Run the pre-deploy migration
before updating the API; each upgraded runner becomes eligible after reporting
its capability.

This enables guest capabilities and writable kernel mounts. Runner host sandbox
settings remain independent; REST rejects host security options and explicit
capability policies. Operators must supply a Docker-capable guest kernel as
described in the [DinD guide](../../docs/guides/docker-in-docker.md).

Migration-backed integration suites that query `Box`, including usage accounting,
run `AddGuestPrivileged1792540800000` so their schema includes the persisted field.
The organization nesting migration adds only the Admin allowlist switch; nesting
is selected only at Cloud create; restart uses the existing runtime BoxConfig,
without a new Cloud Box field. See
[the rollout contract](../../docs/contributing/architecture/platform/api.md#organization-nested-virtualization-allowlist-rc).

## GitHub CI installation connect (in development)

The CI controller implements `POST /api/v1/{prefix}/ci/connect`,
`POST /api/v1/{prefix}/ci/connect/{id}/poll`, and
`DELETE /api/v1/{prefix}/ci/connect/{id}`. Browser connect adds
`GET /api/v1/{prefix}/ci/connect/configuration`,
`POST /api/v1/{prefix}/ci/connect/web`, and
`POST /api/v1/{prefix}/ci/connect/{id}/complete`,
`POST /api/v1/{prefix}/ci/connect/{id}/select`, and
`POST /api/v1/{prefix}/ci/connect/{id}/installation`. Routes without `{prefix}` use the existing
authenticated organization. These experimental routes are excluded from generated clients.

Start accepts `github_account`, `follow_installation: true`, and
`allow_private_repositories`. Existing platform authentication and organization guards
require an owner or the explicit platform-admin exception; API keys additionally need
`write:boxes` and `delete:boxes`. Transactions remain scoped to the initiating user and
organization. GitHub device authorization proves personal-account ownership or active
organization-admin membership and cross-checks the installation through App authentication.

The Dashboard uses a dedicated GitHub **OAuth App** for identity discovery. It
requests exactly `read:user read:org` with independent state and S256 PKCE; it
rejects missing or excess granted scopes. The two **CI GitHub Apps** supply runner
permissions separately. CLI Device Flow keeps its existing App-specific contract.
New browser starts accept `follow_installation: true`,
`allow_private_repositories: false`, and optional `select_account: true` to force
GitHub's account picker. The optional legacy `account_type` field does not choose
the identity client. The original OAuth client remains pinned to each attempt.

Set `CI_GITHUB_OAUTH_CLIENT_ID` as a plain API setting and
`CI_GITHUB_OAUTH_CLIENT_SECRET` as a workload secret reference. They must be distinct
from the CI Apps. Without both, new browser connect is unavailable; scheduling and
running installed CI workloads remain independent. CLI connect uses the Login OAuth
App's server credentials to look up the account type before starting the selected
CI App's Device Flow. Credentials stay on the server; account discovery does not
require additional user scopes. Existing `CI_GITHUB_APP_CLIENT_SECRET` and
`CI_GITHUB_ORG_APP_CLIENT_SECRET` settings only support legacy web grants during
transition, rather than new Dashboard sign-in. No Auth0 identity-provider tokens
are needed, and switching the CI GitHub identity does not switch the BoxLite login.

The OAuth App callback is `${DASHBOARD_URL}/settings/ci/callback`; use an exact
HTTPS origin, or explicit localhost HTTP for local development. Both CI Apps use
that URL as their **Setup URL**, with automatic OAuth during installation disabled.
The bootstrap removes callback parameters before loading app/telemetry code.
Only attempt ID, original BoxLite organization ID and expiry enter tab-scoped
session storage; codes/state stay in memory and verifiers/tokens stay on the API.
An uncertain code exchange is terminal and never retried. An authenticated
`GET /api/v1/{prefix}/ci/connect/{id}` resumes the same grant after reload.

After login, the API reads the personal identity and paginated active organization
memberships. Only owner (`admin`) memberships become choices. It checks each
choice using the corresponding CI App JWT, independently of the OAuth client's
installation inventory. A verified installation offers **Connect**; an actual
installation lookup 404 offers **Install**. Other upstream errors remain failures.
`POST /api/v1/{prefix}/ci/connect/{id}/accounts` accepts only numeric `account_id`
and boolean `allow_private_repositories`. Existing connection policy is preserved;
use Update to change it. Legacy `/select` still accepts installation IDs and
consumes its original App-specific grant once.

Transient upstream failures leave the grant retryable without extending its expiry.
Clear a newly saved target after failure so it does not produce an Install prompt.
Preserve an earlier pending target if verification failed before replacement.

OAuth-visible memberships are not a complete organization inventory. Organization
OAuth approval or an active SAML session may be required even if the CI App is
installed. The picker retains a **Missing organization?** recovery action linking
to GitHub access settings/help and fresh authorization. Never infer “uninstalled”
from an omitted membership or claim the user owns no organizations.

For Install, persist the selected account, CI App and fresh installation state in
an encrypted target context. The install URL uses that CI App; returning to the
picker never automatically repeats the redirect. `/installation` verifies state,
current owner membership, target App/account and the returned installation ID
before binding. A naked callback cannot claim an account. Successful account-based
connections return refreshed choices with green checks and retain the encrypted
user token for additional choices only within the original five-minute deadline.
The deadline is never extended. Close/Switch clears the unfinished grant while
preserving committed bindings. Expiry blocks authorization immediately; abandoned
ciphertext/context is physically cleared on the next start or authenticated read,
without a promised five-minute background deletion job. Refresh tokens are discarded.

Delete cancels all unfinished browser grants in the original BoxLite organization,
including grants issued by a separate OAuth client, plus matching-App Device Flow
attempts. It clears temporary credentials, target context and leases before
locking/disabling the binding. Finalization uses the same attempt-before-binding
lock order and rechecks cancellation/deadlines before commit. If Delete wins,
an old callback cannot reactivate or wake inventory; a new verified grant may
reconnect. Independent completed bindings and original worker cleanup remain.

Apply `1794000000000-add-ci-web-target-migration` after the existing connect/web/
selection migrations before deploying this flow. New OAuth fields are optional
in the mstage API catalog; the secret belongs to both API and secret groups.

```mermaid
sequenceDiagram
    actor User
    participant UI as Dashboard
    participant API as CI API
    participant OAuth as Identity OAuth App
    participant CI as Selected CI App
    User->>UI: Connect GitHub
    UI->>OAuth: Authorize identity and membership reads with PKCE
    OAuth-->>UI: Code and state
    UI->>API: Complete original grant after scrubbing URL
    API-->>UI: Personal and OAuth-visible owned accounts
    User->>UI: Choose account
    UI->>API: Account ID and explicit Private repository consent
    API->>CI: Verify installation with target App JWT
    alt Already installed
        API-->>UI: Bind and show green check
    else Missing installation
        API-->>UI: Matching CI App install URL with fresh state
        User->>CI: Install
        CI-->>UI: Setup callback
        UI->>API: Verify original target, owner, state and installation
        API-->>UI: Bind and show green check
    end
```

Design: [Account-first CI connect](https://linear.app/polygala/issue/BUI-1511/github-ci-account-first-connect-flow).

## GitHub CI webhook ingress (in development)

`POST /api/v1/ci/github/webhook` (Personal App) and
`POST /api/v1/ci/github/webhook/organization` (Organization App) accept GitHub's signed notifications without a
BoxLite API Key. Only this route uses raw bytes, capped at 1 MiB; compressed bodies
and non-JSON content types are rejected. `CI_GITHUB_WEBHOOK_SECRET` is injected by
the deployment platform from a secret reference. Its trimmed UTF-8 value must be
32–256 bytes; raw configuration is capped at 64 KiB. Configure the same trimmed
value as the GitHub App webhook secret, separately from the App private key.

HMAC-SHA256 verification precedes JSON parsing and database access. The shared
`Listener.receive` and `ListenerInbox` store receipts, notices and wakes in
`ci_listener_state`. Each ingress read/write transaction rechecks the configured
App, live installation binding and original actor's current owner/admin authority.
Unbound or revoked workflow notifications return 503 without storing a receipt.
An unconnected installation does not enqueue inventory: connect itself commits
the authoritative binding and wake together. Job notifications cannot create or
claim a connection, and revoked authority or known account mismatches store no inbox work.
Signed installation changes may record discovery hints even after a binding is
removed; those hints grant no execution authority.

Delivery UUID and body/event digest prevent conflicting replay. Distinct deliveries
update opaque record versions; settlement matches the captured version so an older
observation cannot erase newer work. Repository/run/job identity conflicts return
409 and roll back all inbox writes. A notice is demand to verify through GitHub,
not an exclusive job assignment or executable instructions.

HTTP 204 follows durable commit, duplicate recognition or a valid ignored event.
HTTP 503 retains unsettled work on database failure or capacity exhaustion. Requests,
secret reads and unsettled persistence operations are bounded; a response timeout
does not free a still-running operation. A late commit remains idempotent on retry.
Receipts are currently retained; automatic retention pruning is not implemented.

GitHub does not automatically retry failed webhook deliveries. The shared controller
uses App-wide delivery recovery when the webhook secret is configured, alongside
bounded compensation scans. The shared controller saves exact delivery IDs, GUIDs,
scan checkpoints and retry intents in PostgreSQL, then rechecks the current connect
binding and owner before requesting replay. Missing or revoked bindings cannot send
a replay or obtain execution authority. POST 202 only confirms a request; a local
receipt or later successful delivery observation stops transport retries. Recovery
metadata expires after the available history window; business receipts and unknown
resource allocations are not pruned by that cleanup.
A normal queued-job webhook supplies its exact job ID; it does not trigger short
polling of every repository. Apply the
connect and shared-state migrations before enabling this receiver. Real hosted App
CI and recovery acceptance are still pending.

### JIT Box deletion and capacity recovery

Hosted worker recovery checks the recorded Box ID and organization before
interpreting its lifecycle state. V2 polling reads jobs by the globally unique
Box ID, preferring an incomplete job to the latest terminal result.
A destroy callback applies while the Box is marked for deletion.

Platform soft deletion renames the Box. A confirmed `DESTROYED` record for that original ID releases its physical capacity
even after the rename. Pending deletion retains capacity until confirmation.

Unknown IDs, conflicting ledgers, foreign organizations and renamed live Boxes
remain denied. After confirmed Box absence releases physical capacity, the
allocation remains recorded until the original runner cleanup also finishes.
A successful CI job alone does not prove that cleanup finished.

## Custom domain tests

Run `make test:apps:api TEST_FILES='custom-domain|domain.service'` for domain setup,
ownership transfer, cleanup, subscription and routing checks. Use disposable
PostgreSQL through `DB_*` and Redis through `REDIS_*`; these tests may destroy test data.
Set `BOXLITE_TEST_REDIS_URL` explicitly to enable the subscription integration suite.
DNS, Commerce and certificate-provider responses are controlled in these tests;
real issuance and renewal require [deployment acceptance](../infra/docs/gcp/deployment.md#customer-domain-https).

## Admin Box image

`GET /api/admin/boxes` and `GET /api/admin/boxes/{id}` include `image`, the stored
Box image reference, or null when none is recorded. Both select the existing
column in their current queries and use the same response projection; no extra
lookup or migration is required. For example, a Box created from `python:3.13`
returns `"image": "python:3.13"` in both responses. Upgrade strict consumers to
accept this field before rolling out the added response property.

## Business events

`recordBusinessEvent` (`src/common/utils/business-event.util.ts`) writes one structured log record
per business event; the attributes reach OTLP through nestjs-pino, where alerts query them.
Eligible events send the same sanitized attributes through the consent-checked client shared with HTTP metrics.
Activity does not require the optional logging ClickHouse instance.

| Event                                               | Recorded by                                                                                                                                                                                                        | Outcomes                                                    |
| --------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ----------------------------------------------------------- |
| `user.registration`                                 | `UserService.create`, through `recordOutcomes`                                                                                                                                                                     | requested, success, exception                               |
| `user.login`                                        | `LoginEventRecorder`                                                                                                                                                                                               | success                                                     |
| `org.active`                                        | `OrganizationActivityInterceptor`, best effort on a person's first request in an organization each UTC hour; a process exit or lost Redis acknowledgment after claiming the key can suppress the rest of that hour | success                                                     |
| `box.create`, `box.start`, `box.stop`, `box.delete` | `BoxService`, the auto-stop and auto-delete crons                                                                                                                                                                  | requested                                                   |
| `box.create`, `box.start`, `box.stop`, `box.delete` | `JobStateHandler`, when the runner job finishes                                                                                                                                                                    | success, exception                                          |
| `box.exec`, `box.file_upload`                       | `BoxliteProxyController`, for `POST …/exec` and `PUT …/files`                                                                                                                                                      | requested, then success or exception by the response status |
| `tunnel.create`                                     | `BoxliteProxyController`, through `recordOutcomes`                                                                                                                                                                 | requested, success, exception                               |
| `api_key.create`                                    | `ApiKeyService`, including platform bootstrap                                                                                                                                                                      | requested, success, exception                               |
| `volume.create`, `volume.delete`                    | `VolumeService`, shared by REST and Dashboard                                                                                                                                                                      | requested, success, exception                               |
| `box.open`                                          | Authenticated preview proxy through the last-activity endpoint                                                                                                                                                     | success (sampled anonymous presence)                        |

Volume success means the command entered the lifecycle queue, not that backing storage is ready or deleted.
Force-deleting a missing or already-deleting volume is a no-op and emits no event. Mutation failures carry fixed
categories, never resource names, key material or database error messages. API-key correlation is a fresh UUID
for the attempt; volume correlation is the volume ID.

Browser presence requires an admitted GET with `Sec-Fetch-Mode: navigate` and `Sec-Fetch-Dest: document`.
The proxy sends `X-BoxLite-Preview-Open: 1` to the existing last-activity route; only the proxy role may trigger
an observation. The API derives organization from the stored box and leaves user/actor unknown. Assets, iframes,
polls and denied requests do not emit it; admission does not prove the guest rendered successfully.
Per-box proxy singleflight and a separate 60-second cooldown bound attempts (including failed delivery), with a
two-second request timeout. API Redis NX/EX 60 deduplicates across replicas; Redis failure suppresses the event.
The API waits at most 1.5 seconds for the complete preview sequence, including the activity
lock, buffered timestamp, deduplication and box lookup. A deadline suppresses the event and
subsequent steps; ordinary heartbeat waits and errors keep their existing behavior. Already
submitted shared Redis commands cannot be cancelled: a late lock can consume its throttle
TTL without buffering activity, and an in-flight timestamp or expiring NX marker may still
land. This deadline bounds handler waiting, not the shared Redis queue.
Forwarding continues on telemetry failure. Reloads collapse and delivery is best effort: this is neither a
navigation count nor a visitor count, and it does not add to requested-operation totals.

API/proxy warnings identify the box and failing observation stage; proxy HTTP failures also
identify the status, and transport failures distinguish timeouts. Raw database, Redis and URL
error strings are excluded because they may contain credentials or user data.

The preview marker is internal to the proxy/API exchange and is absent from the public OpenAPI parameters;
ordinary heartbeat clients keep their existing signature and need no new header.

At most 1,440 preview events per continuously active box/day reach PostHog. Include these sampled
observations when reviewing the project's ingestion budget and retention settings.

For v2 runners, JobStateHandler records a `box.start` success or exception after persisting
the START_BOX job result. Accepted start requests retain their organization and caller context.
Activity adds no database column or migration and remains best-effort telemetry, not an
exactly-once outbox. Legacy v0 runners retain request events; terminal start outcomes are
outside this contract, including instance recreation across synchronization cycles.

Caller-attribution tests cover JWT and API-key administrators and both proxied exec/upload
error categories without changing authentication policy.

Box events go through `src/box/utils/box-business-event.util.ts`: the request and the outcome are
recorded in different places, so one call cannot cover both. A proxied call that fails with an
HTTP status records `http_<status>`; a client that disconnects first records `client_closed`.
An already finished/closed response is accounted for after the box lookup, and outcome
listeners are removed once recorded. Organization-presence Redis warnings use fixed categories,
not raw error strings.

An event names its entity by `correlation.id`: the user id for `user.*` and `org.active`, the box
id for box and tunnel events (volume ID or an API-key attempt UUID for those mutations). It also carries `organization.id`, so an organization's activity
can be counted from the log alone. `user.login` has none, since a login spans organizations, and a
registration carries its default organization on success only.

### Occurrence identity and job timing

Every business-event occurrence has an `event.id` UUID, created once before logging and analytics fan-out.
PostHog receives it through the capture `uuid` option; both sinks receive the same `event.timestamp`.
That field records source occurrence time when supplied, otherwise observation time.

Native OTLP log time remains observation time. Replaying yesterday's completed job produces
a log today with yesterday's `event.timestamp`. Operational occurrence-time queries must use that attribute.

| Field                                                  | Source and meaning                                                   |
| ------------------------------------------------------ | -------------------------------------------------------------------- |
| `event.id`                                             | Occurrence UUID, separate from resource identity                     |
| `job.id`                                               | Existing runner Job ID                                               |
| `job.created_at`, `job.started_at`, `job.completed_at` | Valid timestamps from the persisted Job                              |
| `job.duration_ms`                                      | Milliseconds from Job creation to completion, serialized as a string |

Finished job outcomes derive occurrence identity from Job ID, event name and logical outcome.
Repeated observations retain their UUID, completion time and duration; different jobs on one Box remain distinct.
`JobService` preserves the first terminal timestamp while allowing result metadata refresh and completion callbacks.

| Available source timing                | Emitted evidence                                                                 |
| -------------------------------------- | -------------------------------------------------------------------------------- |
| Job ID and valid completion time       | Stable replay identity and source occurrence time                                |
| Valid, ordered creation and completion | `job.duration_ms`, including zero                                                |
| Valid start time                       | `job.started_at`, independently of duration eligibility                          |
| Missing or invalid completion          | Ordinary occurrence identity; unsupported completion fields and duration omitted |

Job timing excludes the customer's request before job creation and does not establish guest application readiness.
Checkpoint-import outcomes use the accepted business receipt; an invalid receipt remains an exception even if its transport job completed.
Source payloads and raw runner errors are excluded.

### Cloud readiness metrics

`cloud.box.create`, `cloud.box.start` and `cloud.box.resume` record server-side attempts through the shared PostHog/operational-log recorder.
They carry `cloud_metrics_schema = '1'` in PostHog and have no `activity_schema`.
Existing Activity operation totals exclude this event family.

REST create/start observations cover canonical and prefixed v1 routes whose handlers wait for `STARTED`.
Resume observations cover API proxy requests, WebSocket attaches and preview `ensure-ready`.
Each caller that observes a pending start records one resume attempt, including when the Box reaches `STARTED` during lifecycle lock acquisition. Already-ready traffic emits no resume attempt. A stop-then-start wait counts as one attempt.

HTTP ingress time is captured before body parsing and authentication, then only admitted operations are recorded.
WebSocket timing starts at upgrade dispatch. A successful duration ends when the API observes `STARTED`, before dashboard notification enrichment and response metadata reads such as last activity. Client networking and guest application readiness are outside this measurement.

| Attribute                | Contract                                                           |
| ------------------------ | ------------------------------------------------------------------ |
| `operation.id`           | UUID per invocation, shared by requested and terminal occurrences  |
| `operation.requested_at` | Original initiation time, retained on the terminal event           |
| `operation.scope`        | `rest_api` or `proxy_api`                                          |
| `operation.boundary`     | `cloud_api_to_started`                                             |
| `operation.duration_ms`  | Nonnegative monotonic elapsed milliseconds, serialized as a string |
| `operation.result`       | `success`, `service_error`, `timeout`, `user_error` or `cancelled` |
| `box.id`                 | Resolved resource ID when known; raw request names excluded        |

For this event family, `correlation.id` identifies the operation; use `box.id` for the resource.
Requested and terminal occurrences have different `event.id` values. A terminal observation is recorded once per invocation.

Runtime transition failures count as `service_error` while preserving their existing HTTP 400 response. This includes a Box created from a checkpoint that fails to start; its response includes the admitted Box ID.
HTTP 408/504 count as `timeout`; other 4xx responses count as `user_error`.
Unexpected errors and 5xx responses count as `service_error`; observable cancellation is separate.

Guard refusals precede these observations. Resume policy checks before `ensureReady` and asynchronous dashboard admission routes remain outside this request cohort.
Direct service invocation uses invocation time when an ingress timestamp is unavailable.

`traffic.kind` is `unknown`: source headers do not prove probe or external customer identity.
Use authoritative organization classification before presenting separate customer/probe rates.

Delivery remains best effort. A process exit can leave a requested occurrence without its terminal observation;
report that sample as unobserved, rather than inventing a timeout.

Recorded timeouts remain failures if the Box later becomes ready.
Count distinct `operation.id` values and assign results to their initiation window.
Success rate is successes divided by successes plus service failures and timeouts; show user errors, cancellations and unobserved attempts separately.

Compute P50/P95 from successful `operation.duration_ms` values, with sample size and failure counts alongside.
For example, this HogQL query groups terminal duplicates before calculating successful readiness timing:

```sql
SELECT event, count() AS samples,
       quantile(0.50)(duration_ms) / 1000 AS p50_seconds,
       quantile(0.95)(duration_ms) / 1000 AS p95_seconds
FROM (
  SELECT event, properties['operation.id'] AS operation_id,
         min(toFloat(properties['operation.duration_ms'])) AS duration_ms
  FROM events
  WHERE properties.cloud_metrics_schema = '1'
    AND properties.environment = '<producer-environment>'
    AND properties['operation.result'] = 'success'
    AND properties['operation.boundary'] = 'cloud_api_to_started'
    AND properties['operation.requested_at'] >= '2026-11-01T00:00:00.000Z'
    AND properties['operation.requested_at'] < '2026-11-08T00:00:00.000Z'
    AND timestamp >= toDateTime('2026-11-01 00:00:00')
    AND timestamp < toDateTime('2026-11-08 00:05:00')
  GROUP BY event, operation_id
)
GROUP BY event
```

This example has not run against a live PostHog project.
Initiation timestamps are canonical UTC ISO strings; the five-minute completion grace is illustrative.
Choose and disclose an observation cutoff, and check ingestion loss, source clocks and organization classification separately.

See PostHog's [aggregations](https://posthog.com/docs/sql/aggregations) and
[type conversions](https://posthog.com/docs/sql/expressions) for the supported query functions.

### Cloud feature-use evidence

`cloud.feature.use` reports accepted SSH authentication, successful preview forwarding,
established tunnels, GitHub-reported CI job activity on an assigned BoxLite JIT runner, successful starts with tenant-owned images and committed checkpoint use.
It uses `cloud_metrics_schema='1'` and the same occurrence UUID/time in PostHog and OTLP logs.

| Feature      | Evidence boundary                                                                                                       | Excluded evidence                                                           |
| ------------ | ----------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------- |
| SSH          | Accepted signed key or certificate, once per authenticated connection                                                   | Key probes, denied logins, SSH configuration                                |
| Tunnel       | Accepted CONNECT with a Runner connection, HTTP 101, or guest HTTP 2xx/3xx                                              | Tunnel preparation, authorization failures, failed upstream requests        |
| CI           | Signed `workflow_job.in_progress` or `completed` with a BoxLite label and assigned JIT runner                           | Worker creation, queued jobs, external runners, unassigned cancellations    |
| Custom image | Successful create/start job with stored `imageIsOrgOwned=true`                                                          | Admission alone, failed jobs, curated images, unknown historical provenance |
| Checkpoint   | Archive upload committed as ready (`archive_ready`), or an owned import receipt committed as completed (`box_restored`) | Create clicks, queued exports, failed or cancelled imports and replay       |

Feature attributes are `feature.name`, `feature.evidence` and `feature.source`.
`correlation.id` identifies the CI Job for CI events and the Box for other features. Login, key, command, URL, repository and workflow names are omitted.
Source evidence does not identify customer versus internal/probe traffic; use an authoritative organization cohort.

`POST /api/telemetry/feature-usage` accepts at most 100 observations using existing Runner/Proxy authentication.
Customer credentials are refused. The API resolves organization from the stored Box and checks Runner ownership;
producers cannot choose a tenant. Only SSH evidence is accepted from Runners, and only tunnel evidence from Proxies.
Unknown/deleted Boxes, warm stock, incompatible producers and timestamps outside seven days old/five minutes future are excluded.
The response's `accepted` count measures local capture calls. Each observation starts its consent check independently.
Eligible cache hits can be delivered while unrelated observations in the same batch are still waiting for PostgreSQL.
The API returns without waiting for consent checks or HTTP delivery.

```mermaid
flowchart LR
    SSH[Guest accepted SSH auth] --> Buffer[Local buffer: 128]
    Buffer --> Collector[Runner background polling]
    Proxy[Proxy forwarding] --> Queue[Nonblocking queue: 1024]
    Collector --> Queue
    Queue --> Batch[Background batches: 100]
    Batch --> Ingest[API ownership validation]
    CI[Managed CI execution] --> Event[Business event]
    Image[Started tenant image] --> Event
    Ingest --> Event
    Event --> Consent[Check personal and creator grants]
    Consent -->|Eligible| PH[PostHog]
    Event --> OTLP[OTLP / HyperDX]
```

Guest producers use a try-lock; a full or contended buffer drops evidence.
Runners poll every five seconds, with four concurrent one-second reads and at most 64 Boxes per round, rotating across larger inventories.
Reads never boot a VM. The native/Go SDK exposes an explicit local drain; it does not send analytics.
Older Guests return Unsupported. Run API ingestion before enabling reporting binaries, and ship the updated Guest with the native library to collect SSH.

The Cloud reporter uses a dedicated HTTP transport, a one-second flush timer and a two-second request deadline, without retries or redirects.
Forwarding and SSH authentication never await uploads; shutdown cancels uploads instead of flushing them synchronously.
Overflow and collection failures have diagnostics, and failed uploads count observations as delivery-unconfirmed.
API rejection counts are logged separately. Memory queues are volatile; process/Guest exits, failed drains and resource deletion can lose evidence.
The hosted API records CI activity after accepting a signed GitHub `workflow_job` webhook for a connected organization.
A BoxLite resource label on `queued` emits `cloud.ci.request` at `created_at`.
An assigned runner ID and BoxLite JIT name on `in_progress` or `completed` emit `runner_started` at `started_at` or `runner_completed` at `completed_at`.
Completion counts the reported end of execution for every conclusion, including failure.
The creator's current analytics grant must cover Job creation (`ci.job_created_at` on usage events), including for delayed deliveries.
Each accepted receipt has its own event ID. All three phases share an opaque Job correlation ID, derived from installation, repository and Job IDs.
Count distinct correlation IDs for unique Jobs or event IDs for observations. Missing webhooks and dropped analytics can leave a partial lifecycle.
These observations identify the receiving API environment and organization. They do not identify the executing Box or Listener.

Adoption is the intersection of feature-using organizations with an explicitly eligible, active organization cohort.
Do not label all organizations eligible, or an absent event as confirmed non-use.
These events do not supply a capability/entitlement snapshot or a customer/probe organization registry.
Keep that eligibility cohort authoritative and report telemetry coverage separately.

This illustrative HogQL query returns per-organization usage and distinct UTC usage days for a chosen week;
it does not prescribe an eligibility denominator or a repeat-use threshold:

```sql
SELECT properties['organization.id'] AS organization_id,
       properties['feature.name'] AS feature,
       uniq(properties['event.id']) AS observations,
       uniq(toDate(toTimeZone(timestamp, 'UTC'))) AS usage_days
FROM events
WHERE event = 'cloud.feature.use'
  AND properties.cloud_metrics_schema = '1'
  AND properties.environment = '<producer-environment>'
  AND properties['event.outcome'] = 'success'
  AND (feature != 'ci' OR properties['feature.evidence'] IN ('runner_started', 'runner_completed'))
  AND timestamp >= toDateTime('2026-11-01 00:00:00', 'UTC')
  AND timestamp < toDateTime('2026-11-08 00:00:00', 'UTC')
GROUP BY organization_id, feature
```

The query has not run against a live PostHog project. Supply the eligible cohort before computing adoption or repeat-use percentages.
For time-aligned operation success, join requested and terminal `cloud.box.*` occurrences on `operation.id`,
filter `operation.requested_at` into the reporting window, and disclose the terminal observation cutoff.
A timeout stays a timeout; a missing terminal remains unobserved.

### Cloud API product operations

Filter on `properties.environment` to select the deployment for Cloud API operations, Console pageviews and clicks, and lifecycle events. Events ingested before these producers carried the field can have an unknown environment.

Use `cloud.api.operation` for finished Cloud API requests. Select `properties['api.operation']` for the action, `properties['http.status_class']` for `2xx`, `4xx` or `5xx`, and `properties['client.source']` for attribution. For example, filter on `image.alias.create` and `2xx` to count successful alias requests across the supported clients. Each completed HTTP attempt counts separately, including client retries.

| Product                        | Actions measured                                                                                                                                                            |
| ------------------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Boxes, executions, files       | Create, delete, start, stop, recover, request an attach ticket, start/signal/kill an execution, upload/download files                                                       |
| Network, SSH, tunnels          | Update inbound/outbound settings, configure/enable/disable SSH, prepare/revoke a tunnel                                                                                     |
| Checkpoints                    | Request capture, delete, create a Box from a checkpoint (`checkpoint.restore`)                                                                                              |
| Images, registries, volumes    | Add/remove an alias, remove an image, create/update/delete credentials, create/delete a volume                                                                              |
| Domains                        | Claim, bind, unbind; create, verify, prepare, advance or delete a custom domain                                                                                             |
| CI                             | Start/cancel a connection flow, select/complete an installation, update/remove a connection, change CI settings                                                             |
| Onboarding and billing actions | Rename an organization, save onboarding, create/copy a quickstart handoff, submit a coupon claim or cancellation feedback. Only the operation and HTTP result are captured. |
| Organization infrastructure    | Create/delete one's own API key, open the webhook portal                                                                                                                    |

For `volume.create`, group by `volume.storage_backend` to distinguish standard object storage (`standard`) from GCP Filestore (`performance`). The field reflects the requested class, including the default `standard` when omitted. Filter on `http.status_class=2xx` for successful requests. An unrecognized or null class leaves the field absent. Historical events without the field have an unknown class.

Both v1 route spellings and the equivalent Console routes use the same action where available. The shared native SDK and CLI report `sdk`, the Dashboard reports `dashboard`, and verified in-process tool delegation reports `mcp`. Client source is descriptive; unmarked or unrecognized clients are `unattributed`.

The HTTP response must finish after the guards verify the actor's organization membership. The request admission time anchors the consent check for the member and the org creator. A full queue, disabled analytics or early disconnect drops the measurement. The listener does no network or database work that the handler must await.

Status polling, terminal resize frames, credential introspection and local-only SDK calls produce no operation rows. File and execution requests contribute at most one row per finished HTTP response, regardless of stream size. Use `cloud.feature.use` for committed checkpoint outcomes, an actual SSH session or tunnel traffic; the HTTP rows measure different stages and should not be summed with click or feature events.

### Querying Activity in PostHog

The producer uses the existing `POSTHOG_API_KEY`, `POSTHOG_HOST` and `POSTHOG_ENVIRONMENT` settings.
Cloud deployments set `POSTHOG_ENVIRONMENT` to the deployed stage name on both AWS and GCP.
Without the key or host, analytics is disabled while business operations and operational logs continue.
Product analytics requires a current, explicit personal grant. An organization inherits its recorded creator’s choice. An event that identifies both a person and an organization needs both grants. An unknown subject, an unavailable decision, or an event predating the most recent grant produces no PostHog event. Dashboard activity and Cloud metrics therefore describe the consenting population. Operational logging, metering and functional flag evaluation run independently.

Each event gets an asynchronous consent check and, if eligible, one HTTP attempt. An API instance shares concurrent reads for the same subject.
Only messages needing a SQL lookup count towards the per-process backlog. Set `POSTHOG_CONSENT_BACKLOG_LIMIT` in the mstage API group to override the default of 1,000. Each excess message increments `posthog_consent_backlog_dropped_total`.
Up to two SQL consent reads run concurrently on a pool of at least three connections, one on a pool of two, and none on a pool of one.
The SQL slot is released after the query. HTTP deliveries have no application-level concurrency limit.
Redis caches each organization creator and each user's grant time or denial for 30 seconds. A cache miss reads PostgreSQL without an explicit lock; the read finishes before the PostHog transfer.
Saving a choice invalidates that user's cache entry, and linking accounts invalidates the moved organizations' cached creators. An in-flight transfer may finish after withdrawal. A stale cache entry expires within 30 seconds.
The Console reads membership and effective consent together when loading organization preferences. A saturated consent backlog or unavailable Redis, database or transport can lose optional analytics. Retention follows the PostHog project.

An Activity consumer needs the PostHog **API origin** (for example `https://us.posthog.com`, distinct
from an ingestion origin such as `https://us.i.posthog.com`), project ID and a backend-only personal
API key scoped to that project with **Query Read** permission. The producer's project capture key
cannot authorize reads. Keep the query key out of browser code.

Send a `POST /api/projects/<project-id>/query/` request with `Authorization: Bearer <query-read-key>`
and `Content-Type: application/json`. For example, this illustrative HogQL query counts requested
operations and failures in a half-open UTC window, grouped into Shanghai days:

```json
{
  "name": "customer_activity_days",
  "query": {
    "kind": "HogQLQuery",
    "query": "SELECT toString(toDate(toTimeZone(timestamp, 'Asia/Shanghai'))) AS day, countIf(properties['event.outcome'] = 'requested') AS operations, countIf(properties['event.outcome'] = 'exception') AS failures FROM events WHERE properties.activity_schema = '1' AND properties.environment = '<producer-environment>' AND properties['organization.id'] = '<organization-id>' AND timestamp >= fromUnixTimestamp64Milli(1793030400000) AND timestamp < fromUnixTimestamp64Milli(1793203200000) GROUP BY day ORDER BY day DESC LIMIT 32"
  }
}
```

Replace the example organization/environment and bounds with validated values; never interpolate raw
request text into SQL. Use explicit limits, bounded requests and strict response validation. PostHog
returns `columns` and positional `results` arrays, unlike ClickHouse's JSON object rows. See the
[Query API](https://posthog.com/docs/api/queries) and [supported SQL functions](https://posthog.com/docs/sql/clickhouse-functions).
The example documents the contract; it has not been executed against a live PostHog project.

| Activity field       | PostHog value                                                                            |
| -------------------- | ---------------------------------------------------------------------------------------- |
| Event/time           | `event`, `timestamp` (source occurrence time, otherwise emission time)                   |
| Outcome/entity       | `properties['event.outcome']`, `properties['correlation.id']`                            |
| Organization/person  | `properties['organization.id']`, optional `properties['user.id']`                        |
| Actor/reason/failure | `properties['actor.kind']`, `properties['event.reason']`, `properties['exception.type']` |
| Client/auth          | `properties['client.source']`, `properties['sdk.version']`, `properties['auth.method']`  |

Always filter `properties.activity_schema = '1'` and the exact configured producer environment, including
nested queries. Legacy `api_*` events remain available for existing analytics but are not Activity rows.
Organization-scoped events also carry the existing `organization` group. Unknown people use namespaced
anonymous/platform distinct IDs with person profiles disabled; do not treat those IDs as people.
`user.login` has no organization: associate it only with users observed in the requested organization
and time window. Registration has an organization only on success.

For steps, select the fields above, group equal steps per minute, and request the UI limit plus one
to report truncation. Include requested/exception outcomes plus successes for `org.active`, `box.open`,
`user.login` and `user.registration`; ordinary success records confirm requests already listed.
Only requested outcomes contribute to operation totals. Preview presence remains anonymous and sampled.

### Console onboarding analytics

Filter `console_onboarding_step` by `action` for Welcome and Quickstart interactions. Use `selection` to
break down the saved Use Case, deployment mode, SDK tab or template. Welcome Starter subscription
confirmation records `starter_sub_click`. The Quickstart template picker records
`quickstart_template_create_click` when the user clicks Create Box.

Welcome form clicks record `org_name_submit_click` or `use_case_submit_click`. A successful Use Case
save separately records `use_case_selected` with the saved option. Use Case and Credits record separate
Back actions. Check card status, Explore with BoxLite and Start quickstart also have distinct actions.

The organization ID is the `organization` group. Selecting **Product analytics** starts Console submission
for new clicks and pageviews in the current scope. Pageviews from before the selection are excluded.

Saving the selection updates the personal preference without an additional GET.
A fresh scoped consent response takes precedence once the opt-in write has settled.
The API checks the saved user and creator grants against each event's original timestamp before delivery.

### Signup attribution

The Console keeps the first eligible source in the current tab for up to 24 hours. At a signup entry it checks `utm_source`, `ref`, the hostname forwarded by the website, then the browser’s external HTTP(S) referrer. An untagged link from X can produce `x.com` or `t.co`, depending on the hostname the browser supplies.

Use public campaign labels for `utm_source`, `ref`, `utm_medium`, `utm_campaign` and `utm_content`. Each label may contain 1–64 ASCII letters, digits, underscores or hyphens and must start with a letter or digit. For example, `spring_26` is valid.

An identifier that fits the same format can also pass, so keep personal identifiers and secrets out of campaign links. For browser referrers, the Console keeps only the external hostname and skips login callbacks.

Signup attribution uses the same **Product analytics** choice as Console page visits and clicks. After a saved grant, the Console may submit the pending source to `POST /analytics/signup-source`. The API verifies the grant, the account creation window and the creator-owned default organization.

The API accepts one eligible claim per account, including across UTC midnight and concurrent tabs. It marks the claim in the existing consent row and submits `signup_attributed` with `signup.source` and `signup.source_type` for best-effort delivery. A delivery failure after the claim can therefore leave the signup unattributed.

Filter the API's info logs by `event.name = signup.attribution`. The `received` outcome lists the
validated source and source type, plus medium and campaign when present. It is emitted before eligibility
checks, so a receipt can be followed by a skip or no PostHog delivery.

The `skipped` outcome includes a `reason`, `sending` marks the HTTP request start, and `delivered`
includes the observed PostHog 2xx `http_status`. Visibility in PostHog queries depends on subsequent ingestion.

A refusal, account switch or expiry discards the pending source. Earlier page visits and clicks are never replayed.

### Who asked: the operation context

A service that records an event takes a required `ctx: Context` (`src/common/context/`) from its
caller. The compiler rejects a call that omits it.

```ts
return this.userService.create(createUserDto, Context.admin())
await this.stop(event.boxId, undefined, Context.platform(PlatformReason.ORG_SUSPENSION))
```

| Context                    | `actor.kind` | `event.reason`                                             |
| -------------------------- | ------------ | ---------------------------------------------------------- |
| `Context.user(actor?)`     | `user`       | —                                                          |
| `Context.admin(actor?)`    | `admin`      | —                                                          |
| `Context.platform(reason)` | `platform`   | the `PlatformReason`, such as `auto_stop` or `auto_resume` |

- Only the platform gives a reason; user and admin contexts have none.
- A request handler names its caller with `@UserContext() ctx`, or `requestContext(req)` where it
  already holds the request: `user.id`, `auth.method` (`api_key` or `jwt`) and, when the client
  sends `X-BoxLite-Source` or `X-BoxLite-SDK-Version`, `client.source` and `sdk.version`. Values must be 1–64 ASCII
  characters using letters, digits, `_`, `.`, `+`, `/`, space or `-`; invalid values are omitted.
- The Dashboard sends source `dashboard`. The shared native REST transport sends source
  `sdk` and its compiled BoxLite version on HTTP and API WebSocket requests, including file
  operations. Rust, Python, Node, C, Go and the CLI use that transport; the label identifies
  the SDK transport, not a particular language or a verified caller. Guest tunnel traffic
  is not labeled. Older or third-party clients may still omit these optional headers.
  HTTP test servers with explicit CORS allowlists must also permit `X-BoxLite-Source`.
- The boot-time admin seed registers as `Context.platform(PlatformReason.BOOTSTRAP)`.
- Job outcome events carry no context: the runner reports after the request has ended.
- Admin box recovery and user creation retain the authenticated administrator in `Context.admin(actor)`.
- The shared request context selects admin/user from the authenticated role, including tunnels,
  proxied exec/uploads and decorated mutation handlers. Client headers cannot choose actor kind;
  requested and terminal events retain the same caller identity. Service callers with no person
  keep their existing user context without an actor; explicit admin/platform decisions stay separate.
- Add caller-decided fields to `Context`, not new service parameters.

### Maintaining Activity coverage

Test both the Dashboard volume controller and the REST controller: each must forward the
caller's context to the shared service. API-key tests should exercise generated keys and
`ensureApiKeyValue` with a missing configured key, preserving platform bootstrap attribution
and keeping key material out of events. Ordinary heartbeats must update activity without
writing a preview cooldown or emitting `box.open`.

Include administrator and member principals in HTTP tests of the shared request decorator.
With authentication guards stubbed, these tests establish caller attribution, not access policy.
The HTTP suite mounts both Dashboard and REST volume routes for create/delete, preserving the
ID generated by the service through readiness lookup and response conversion. The marker test
instead runs the real organization/resource guards: an authorized member heartbeat must return
201 while ignoring a client-supplied preview marker. Recorder-failure and per-box cooldown
isolation cases protect the best-effort observation contract. If cancellation arrives during throttle-lock acquisition,
release only the acquired owner before skipping the timestamp write, so the next heartbeat is not
throttled by a cancelled observation. Successful writes retain the normal throttle TTL.
With `REDIS_HOST` set, the throttle suite exercises cancellation and ownership replacement against real Redis.

Run `make coverage:api` from the repository root to include these paths in the API LCOV
report at `target/coverage/api/lcov.info`. The patch coverage requirement remains 90%; a
passing test suite alone does not establish coverage of these caller boundaries.

Run `make test:apps:dashboard FILTER='sends the dashboard activity source'` to check the Dashboard's
source header on authenticated requests. This target filters test names;
omit `FILTER` to run all Dashboard unit tests.

## Authenticated rate limits

Shared organization quotas and custom limits use the validated organization or the
organization bound to a verified API key. JWT requests before organization authorization
use a user quota. Organization headers alone cannot select a new counter or custom limits.

## Admin organization metadata

System administrators read registration fields on the existing organization routes.
Authenticate with `Authorization: Bearer <admin-api-key>` or an administrator JWT;
an ordinary organization's API key does not grant system-wide access.

Upgrade every producer instance before enabling the updated consumer. Old list cursors
must be discarded because the default ordering now uses creation time and ID. Existing
callers needing current-month usage must explicitly select `include=usage`. Roll back
consumers before producers; mixed-version traffic is not supported during activation.

- `GET /api/admin/organizations` returns a bounded page with `createdAt`,
  stored `createdBy`, nullable current `creator`, member/Box counts and impact.
  `q` searches name or exact ID. `createdFrom` is inclusive and `createdTo` exclusive;
  timestamps require an offset and at most millisecond precision. `limit` is 1–200 (default 50).
  `boxCountScope=all` counts every retained state, including destroyed and archived,
  while impact considers only non-destroyed, non-archived Boxes. Omitting this parameter
  excludes destroyed and archived Boxes from the count.
  `organizationId=<UUID>` selects an exact primary key; it cannot combine with `q`.
  `include=memberEmails` adds `memberEmails` to each item: up to 200 non-empty emails per
  organization, ordered by user ID, `[]` when none. Omitting it keeps the existing fields and cursors.
  Registration collectors use the same full page with `boxCountScope=all` and date bounds.
  Creator lookup and inventory aggregation are restricted to the page's organization IDs;
  no separate per-organization inventory call is needed for the first observation.
  The list always returns `AdminOrganizationOverviewPage`, including counts and impact.
- `GET /api/admin/organizations/{organizationId}` returns flat organization
  details with registration, member/Box pages and impact. A missing organization returns 404.
  `memberCursor`, `boxCursor` and `sectionLimit` page each section. Explicit `include=usage`
  adds existing UTC month-to-date usage; `include=activation` adds retained activation
  evidence. Comma-separated `include=usage,activation` selects both. Omitting `include`
  reads neither section.

Admin detail also returns the stored `suspended` boolean from the same organization
lookup. This flag does not evaluate `suspendedUntil` or establish whether Boxes have
stopped. The response property is optional and read-only in generated clients for
older-server compatibility; an absent flag means unknown, never false. No schema
migration or additional query is needed.

`createdAt` is organization creation time, not user signup or first Box creation. `createdBy`
is the stored creator association, independent of current membership. Account linking
rewrites it to the primary user ID, so it is not an immutable historical identity.
When a creator no longer exists and the organization survives, `creator` is null; an existing
user without an email has `creator.email:null`. Names and email describe current identity.
The list response includes `creator.emailVerified` when the account's
current verification state is available. The organization detail response includes
creator fields (`userId`, `email`, `displayName`) and does not query verification state.
Pages read live data and exclude deleted organizations.
All-state counts cover only retained rows, not lifetime successful creations: cleanup can
remove destroyed rows and pending/failed rows can remain. `observedAt` remains the last
business modification; consumers must measure successful-read freshness separately.

List order and cursor seek both use creation time truncated to milliseconds plus
UUID, ascending. Cursors bind `q`, date filters and count scope and exact organization ID; changing them returns 400. Default-read cursors retain their prior encoding. Unknown
parameters, invalid dates, UUIDs, and incompatible
cursors return `400 invalid_organization_query`. Invalid credentials return 401;
non-admin access returns 403. Consumers may ignore additive fields but must validate
required fields and project their own allowed response fields.

For organizations created on October 20 in UTC+08:00, use this half-open UTC interval:

```bash
curl --get "$BOXLITE_API_URL/api/admin/organizations" \
  --header "Authorization: Bearer $BOXLITE_API_KEY" \
  --data-urlencode "createdFrom=2026-10-19T16:00:00Z" \
  --data-urlencode "createdTo=2026-10-20T16:00:00Z" \
  --data-urlencode "limit=50"
```

Keep the same filters while following `nextCursor` until null. Continue member
and Box cursors independently on detail. Responses use `Cache-Control: private, no-store`.

### Generated clients

The TypeScript organization-list method accepts Axios request options in the original
sixth position or after the new filters in the eighth position. A caller that also passes
`include` puts the options ninth. This applies to the class, factory, functional interface
and request creator. For an initialized `admin` client:

```typescript
const options = { headers: { Authorization: `Bearer ${adminApiKey}` }, timeout: 5000 }
// Existing callers keep their headers and other Axios options.
await admin.adminListOrganizationsOverview(undefined, undefined, 50, undefined, undefined, options)
// New callers can select all retained Box states and an exact organization.
await admin.adminListOrganizationsOverview(
  undefined,
  undefined,
  50,
  undefined,
  undefined,
  'all',
  organizationId,
  options,
)
// Callers that select member emails pass the options after include.
await admin.adminListOrganizationsOverview(
  undefined,
  undefined,
  50,
  undefined,
  undefined,
  undefined,
  undefined,
  'memberEmails',
  options,
)
```

Request options remain outside URL query parameters. The TypeScript generation
postprocessor preserves both forms and fails if the expected generated signatures change.

The Go client uses `AdminOrganizationCreator` and `NullableAdminOrganizationCreator`
for both organization-list and detail models. Existing constructor and getter/setter
signatures remain compatible. For example, a value from `NewAdminOrganizationCreator`
can be passed directly to the overview's `SetCreator`.
The optional `EmailVerified` field carries verification from list responses;
`GetEmailVerifiedOk` distinguishes an absent state from `false`.
The Go generation postprocessor preserves these model names and signatures while
the HTTP schemas retain their separate list and detail fields.

Existing organization operation IDs and top-level response models are retained. Registration fields
are required; usage and activation remain optional, present only when selected. Query
parameters have explicit Swagger string types; runtime validation still applies. Regenerate the committed
clients from `apps/` with the pinned generator in `openapitools.json`:

```bash
yarn nx run api-client:generate:api-client
yarn nx run api-client-go:generate:api-client
yarn nx run analytics-api-client:generate:api-client
```

Use the example API environment and a local Redis for offline export, as in the API client
drift workflow. Commit generated methods, models, OpenAPI and generator indexes together;
a second uncached generation must leave them unchanged.

## Admin recorded resource usage

### Design and reuse

`GET /api/admin/usage` integrates recorded allocation periods over a half-open time window.
It uses the existing administrator guards, ledger tables, and Redis connection. Historical
organization, region and Box dimensions come from each period, without joining current Boxes;
deleted Boxes and reassigned resources therefore retain their recorded attribution.
The period writer records CPU in vCPU and memory/disk in GiB (`usage/usage-event.ts`).
Stopped Boxes can have storage-only periods.

The archive worker moves closed periods in one transaction and assigns new archive row IDs.
One SQL statement reads live and archive with `UNION ALL`, under PostgreSQL's statement snapshot,
so the move cannot duplicate or lose a period between reads. Allocations are cast to `numeric`
before integration; decimal strings avoid further JavaScript floating-point loss. This cannot
recover precision already lost in the ledger's floating-point columns.
See [PostgreSQL statement snapshots](https://www.postgresql.org/docs/18/transaction-iso.html#XACT-READ-COMMITTED)
and [exact numeric types](https://www.postgresql.org/docs/18/datatype-numeric.html#DATATYPE-NUMERIC-DECIMAL).

Event handling can fail, and reconciliation starts a correction at the current time rather
than backfilling the gap (`usage/services/usage.service.ts`). Every response therefore reports
`coverage: {status: "unknown", reason: "usage_events_not_backfilled"}`. Empty items mean no
recorded periods, not zero actual usage. Even a recorded value of `"0"` cannot establish a
complete zero total. `sourcePeriodCount` counts participating periods, not completeness.
No historical retention watermark is inferred from the oldest remaining row.

### Query and response

Authenticate with an Admin API key or administrator JWT. All pages reapply the normal guards.
Required `from` and `to` are RFC 3339 instants with an explicit timezone and at most milliseconds;
`to` cannot be in the future. `granularity` defaults to `window`; `hour` permits up to 7 days,
and `day`/`window` up to 90 days. Fixed hour/day buckets start at `from`, with the final bucket
clipped at `to`; they are not calendar/DST buckets.

`metrics` is a unique comma-separated selection of `computeVcpuSeconds,storageByteSeconds,
memoryGibSeconds`, defaulting to the first two. Values integrate allocation times overlap
seconds; storage converts GiB to bytes. They describe allocated resources, not utilization
or money. `groupBy` selects one or two of `organizationId,regionId,boxId`, defaulting to
`organizationId`. Optional filters use these same names. Organization IDs are UUIDs; Region
and Box filters allow 1–128 ASCII letters, digits, `.`, `_`, `:`, `-`, starting with a letter
or digit. The ledger stores string IDs, including historical IDs. Warm-pool unassigned
organization periods are excluded. Lists are normalized in the order shown above.

`limit` is 1–200 (default 50). Repeat all query conditions with `cursor` (maximum 2048 characters)
for subsequent pages. The response contains `queryId`, `generatedAt`, `expiresAt`,
`definitionVersion: "resource-usage-v1"`, normalized `query`, `coverage`, `items`, and
nullable `nextCursor`. Query excludes pagination and identity. Each item contains bucket
`from/to`, only selected `dimensions` and decimal-string `values`, and `sourcePeriodCount`
(1–200000). Only groups with recorded periods are returned.

```bash
curl --get "$BOXLITE_API_URL/api/admin/usage" \
  --header "Authorization: Bearer $BOXLITE_API_KEY" \
  --data-urlencode "from=2026-10-18T16:00:00Z" \
  --data-urlencode "to=2026-10-19T16:00:00Z" \
  --data-urlencode "groupBy=organizationId,regionId" \
  --data-urlencode "metrics=computeVcpuSeconds,memoryGibSeconds"
```

### Limits, pagination and verification

A first page calculates a fixed result, limited to 200000 candidate periods, 5000 result
rows, 2 MiB serialized cache data, and a 5-second database statement timeout. Limits fail
the whole query; there is no successful truncation. General ledger time-window indexes
support storage-only periods that the existing CPU-positive concurrency indexes omit.
The indexes build concurrently outside a transaction so ledger writes can continue.
CLI and application migration runners use `each`; other migrations remain transactional.
Retries preserve valid indexes and rebuild invalid leftovers from interrupted builds.
See [migration rollback](src/migrations/README.md#reverting-migrations) for the explicit
nontransactional revert required by these indexes. Builds still consume I/O and wait for
older transactions, so deployment planning must account for ledger size and transaction age.
These are protective bounds; production capacity requires workload testing before deployment.

Redis stores the result for 15 minutes without renewing expiration, using
[SET with expiration](https://redis.io/docs/latest/commands/set/). All pages share the same
query identity, timestamps and data; no database transaction spans requests. The cache binds
the normalized query, definition version and authenticated user. Any valid credential of that
user may continue, because Admin access belongs to the user rather than to one API key; the
binding omits key material so no credential digest is rehashed.
Optional `X-Usage-Snapshot-Owner` is exactly 64 lowercase hex characters and adds a caller
partition to that binding. It is not authentication and grants no access. Do not expose
that partition or use it as a substitute for authorization. Cursors are opaque and have no
independent authority.

Known errors are `400 invalid_usage_query`, `410 usage_query_expired`,
`422 usage_query_too_large`, and `503 usage_source_unavailable`. Expiration requires restarting
the complete query; oversize requires a narrower window or filters. Database/Redis failures
and malformed source data must not become empty success. Responses use `Cache-Control:
private, no-store`.

Verification covers real PostgreSQL integration/clipping, historic dimensions, sparse zeros,
open/archive rows, precision and budget limits; real Redis checks cover stable pagination,
identity/query binding, expiration and failure. HTTP checks cover validation, guards and
exported DTO schemas. Regenerate the clients together with other API DTO changes and require
a second uncached generation to produce no changes. These checks do not establish production
load capacity or historical completeness.

## Organization activation evidence

`GET /api/admin/organizations/{organizationId}?include=activation`
adds an optional `activation` section to the existing flat detail. A missing organization
returns 404. Omitting this selection avoids the facts query and field.

```json
{
  "activation": {
    "organizationId": "de80ad96-daa5-48a6-ad18-fb58aff3bbbf",
    "lastBoxCreatedAt": "2026-10-20T01:00:00.000Z",
    "lastBoxModifiedAt": "2026-10-20T01:00:01.000Z",
    "observedAt": "2026-10-20T02:00:00.000Z"
  }
}
```

`lastBoxCreatedAt` is the maximum retained Box creation or warm-pool claim time.
`lastBoxModifiedAt` is the maximum observed successful-start or accepted-deletion
time. Start means entering `started`; delete means the first request setting
`desiredState=destroyed`. Stops, label changes, retries, deletion completion and
delayed physical cleanup do not advance them. Use current Box state to identify
running Boxes; timestamps do not measure ongoing execution or user interaction.
Automatic lifecycle actions also count.

`BoxRepository` records these times after the Box write commits. By default it
buffers activity in memory for one second, keeps the newest creation and
modification times per organization, then writes pending organizations in ID
order and chunks of at most 1000. Each chunk uses one transaction and one
multi-row upsert. If an organization was deleted before flushing, the chunk's
foreign-key failure falls back to per-organization writes so healthy
organizations still commit. `GREATEST` keeps timestamps monotonic.
Box transactions never wait on the facts row. Each attempt waits at most one
second for it before giving up; the synchronous configuration instead performs one
upsert immediately after each Box commit. Updates are best effort: a final
failure is logged and drops the affected advances; a process exit before the
buffer flushes loses unflushed advances. A later event of the same kind repairs
them. Writes that bypass `BoxRepository`, such as raw SQL, are not recorded.

Facts survive Box deletion and are removed with the organization; a deleted
organization's foreign key rejects new writes. Preexisting organizations only
backfill maximum retained creation time; past start/delete history is unavailable
and remains null. Null therefore means none was recorded, not proof of inactivity:
compare the organization's `createdAt` with the tracking start, which is when the
facts migration ran in that environment. Box transfers
between real organizations do not move times to the destination.

The pre-deploy migration creates the facts table and backfills retained Box
creation evidence; it installs no triggers. It requires a transaction, limits lock
waits to five seconds and individual statements to sixty seconds, and rolls back
if either limit is exceeded; organization writes wait until the backfill commits.
During a rolling deploy, instances on the previous revision write no facts; the
next recorded creation, start or deletion request creates any missing row. Production migration
duration is unmeasured. Metadata validation rules and administrator authorization
apply to this selection. See the [activation design](../../docs/contributing/investigations/organization-activation-facts.md#review-follow-up-optimistic-updates-outside-box-transactions)
for the source evidence, concurrency model and verification boundaries.

## Onboarding persistence

See [organization onboarding](onboarding.md) for the profile, personal prompt
draft and idempotent handoff API contracts, migration order, and frontend integration behavior.

## Retention-policy reads and login activity

Retention-policy workers reuse the existing Backoffice Admin credential for
`GET /api/admin/organizations`. The endpoint retains its existing Admin authorization;
no policy-specific key or role is required. Registration reads use `createdFrom`, `createdTo`
and `boxCountScope=all`. Exact-org reads use `organizationId=<UUID>&boxCountScope=all`.

R2 reuses successful `user.login` records from `LoginEventRecorder`, with the user ID in
`correlation.id` and the observation time in `event.timestamp`. The existing recorder logs
first API use of each newly issued token, including refreshed tokens. R2 therefore treats a
qualifying token-use record as return activity; it does not require a new interactive login.
No additional event or issuer-claim configuration is required. Redis/log failures can omit records.

## Toolbox rollout compatibility

This removal release omits `toolboxProxyUrl` from Box responses and generated clients,
and drops the unused `region.toolboxProxyUrl` column. Before deploying it, every
dependent Runner/API instance must run the compatibility release containing
[#2470](https://github.com/boxlite-ai/boxlite/pull/2470) or newer, and the rollback
window for earlier readers must be closed. Upgrading only the API is insufficient.
Startup loads migrations recursively: naming a directory `post-deploy` does not defer execution.

The compatibility-release Go client accepts the omitted field; older required-field
decoders do not. Consumers of removed generated SDK members must update their source.
The historical baseline remains unchanged; the new contract migration removes the
column on both fresh and existing installations. Its down migration restores a nullable
column with NULL values, not the deleted URLs or support for pre-compatibility binaries.

Run `make test:apps:api TEST_FILES='toolbox-removal'` with `DB_*` set for PostgreSQL
coverage. To test real compatible/new Go decoders, install Go 1.23+ and set
`COMPAT_API_CLIENT_ROOT` to an exported compatibility-release `apps/libs/api-client-go`
directory. Decoder tests consume unmodified responses from the current Box producer.

## Destroy persistence and organization activity

Ordinary destroy persistence uses one conditional `UPDATE` CTE that also deletes
`secret_credential`; it does not open a separate transaction. A state/pending
mismatch returns a Box conflict, and because credential deletion selects only
updated rows, a conflict cannot revoke credentials. The CTE returns the committed
`runnerId` and places it on the event's Box. A migration import that commits before
the update therefore cannot send reconciliation to the previous Runner. The CTE also
binds the post-invariant `pending` value, so re-destroying an already-destroyed Box
keeps its terminal `pending=false` instead of recording a new state change. Checkpoint
targets retain their separate multi-row locking and cancellation transaction. The explicit
`DESTROYED` event carries the committed Box and post-cancellation checkpoint
snapshot, which the manager uses after acquiring the lifecycle Redis lock.
Events without that marker and periodic reconciliation still read fresh Box and
checkpoint state. Conditional state writes and the lock-code check remain in
force. Entering `DESTROYING` or `DESTROYED` does not advance `box_last_activity`;
existing activity rows are retained for other readers. The destroy action returns
the API version from the Runner it already loaded, so the manager does not issue
a second Runner query; other lifecycle actions retain their existing cache.

`BOX_ORGANIZATION_ACTIVITY_ASYNC` defaults to true. Organization activation-fact writes
run after the Box transaction without delaying its caller. A one-second in-memory
buffer coalesces each organization's maximum timestamps and flushes pending
organizations in ID order, in chunks of at most 1000 with one transaction and
upsert per chunk, with at most three attempts and
jittered exponential backoff. At most one flush runs per process; writes buffered
while a flush is in flight are written by the flush scheduled after it finishes.
A write whose organization row no longer exists fails the foreign-key check once
and is dropped without retries. Module shutdown cancels the scheduled flush.
`GREATEST` keeps timestamps monotonic. A final
failure or process exit before flushing can lose activity updates; set the
variable to false to wait for one best-effort upsert synchronously after each Box
commit, without retries.

## Direct CREATE_BOX dispatch POC

`RUNNER_DIRECT_CREATE_ENABLED` defaults to true and can be set to false for emergency rollback. Only an ordinary fresh CREATE_BOX assigned to a READY v2 Runner whose latest scheduling record declares `direct-create-v1` and has an `apiUrl` uses direct dispatch. Other job types, checkpoint recovery, unsupported Runners, and disabled configurations retain PENDING insertion, Redis notification, and long-poll claiming.

WebSocket attach authenticates through `ApiKeyStrategy`'s read-only lookups: the
bearer's key and its user come from the same Redis entries and TTLs that HTTP
authentication uses, and key-bound tickets are looked up by hash the same way. Misses
backfill those entries, but attach does not update `lastUsedAt` or try runner and region
credentials. The organization and membership come from `OrganizationAccessCache`, read
concurrently since neither depends on the other. JWT verification, ticket consumption
and binding, expiry, the owner exception, `write:boxes`, and organization isolation are
unchanged. A cached administrator exemption skips every membership check, so it is
confirmed against the live user row first, one primary-key read for a rare role: a
demoted administrator attaches as the live role and a deleted user is refused, instead of
both waiting for the 60-second user entry to expire.

`BoxliteProxyController` and WebSocket attach share one `RunnerProxyAgents` provider per
API process, holding one HTTP and one HTTPS agent for runner forwarding only. Each
protocol is capped at 512 total sockets, with at most 64 sockets and 16 free sockets per
runner origin; upgraded WebSocket sockets leave the free pool for their lifetime.
File transfers use a second pair of agents with the same bounds. A transfer holds its
socket for the whole upload or download and `proxyFiles` sets no upstream timeout, and
a queued request's proxy timeout only starts once Node assigns it a socket, so without
its own pool a runner serving 64 large transfers would hold every exec and termination
request behind them indefinitely.

The WebSocket proxy verifies the runner's TLS certificate against the API process's
trust store; an HTTPS runner must present a certificate the API trusts, through the
bundled root certificates, `NODE_EXTRA_CA_CERTS`, or a `ca` supplied through the optional
`RUNNER_PROXY_TLS` provider (`{ provide: RUNNER_PROXY_TLS, useValue: { ca } }`). That `ca`
is trusted in addition to the bundled roots, so HTTPS runners with public certificates
keep working; `NODE_EXTRA_CA_CERTS` is not consulted once `ca` is set, so pass those
certificates in it as well. The REST proxy keeps its existing `secure: false`. Because Node does not reuse a TLS socket across
requests with different verification settings, an HTTPS runner's WebSocket upgrade opens
its own connection instead of reusing the REST socket; over plain HTTP the upgrade
reuses the pooled socket. Only a
socket still parked in the pool is destroyed after 45 seconds idle: Node hands a free
socket to a new request or an upgrade without emitting any event, so the expiry check
looks at the pool rather than relying on a reuse notification. Module shutdown clears
every pending timer and destroys only the pooled sockets, so in-flight requests finish.

A pooled agent can hand out a keep-alive socket whose peer already went away; that
upgrade would otherwise hang until the client-facing deadline described under
[WebSocket upgrades on the shared HTTP server](#websocket-upgrades-on-the-shared-http-server).
A WebSocket upgrade sent on a reused runner socket therefore carries its own 10-second
deadline that destroys the runner request, after which the handshake's normal error
path closes the client socket. A fresh runner connection keeps the 120-second
client-facing deadline and its `504 Gateway Timeout`. Established WebSockets have no
deadline, and proxying does not retry non-idempotent POSTs.
`ENABLE_API_MODULE_CACHE` controls the organization nested-virtualization and region metadata
caches and defaults to true. Set it to false to bypass their reads and writes. Both use a
60-second TTL; the nested-policy cache is an in-process LRU, while region lookup uses the
existing TypeORM query cache. Administrator changes can therefore take up to 60 seconds to
reach every API instance. The switch does not disable other existing caches.
`isEnableApiModuleCache` also accepts an organization ID so a future organization-specific
override can supersede the global default.

Runner bearer-token authentication has a separate in-process, 60-second LRU keyed by the
SHA-256 token hash. A hit bypasses both the user-key miss and Runner lookup; revocation or
rotation can take up to 60 seconds and each API instance has its own cache. JobController uses
this runner-only path directly, so a cold miss queries Runner credentials without first paying
for a user API-key lookup. `RunnerAuthGuard` enters it through the dedicated
`ApiKeyStrategy.validateRunner(token)` method; the Passport-facing `validate(token)` entry point
never selects runner-only mode, because Passport forwards its `done` callback as an extra
argument to `validate`. Set
`ENABLE_RUNNER_AUTH_CACHE=false` to bypass both cache reads and writes independently of the
metadata-cache switch. Existing explicit `findOne(id, true)` region lookups retain their
original 30-second shared TTL and use cache keys separate from the switch-enabled 60-second path.
Runner IDs, region lookups and organization policy must not be used as a substitute for the
required organization-suspension check on proxy execution.

User API-key authentication caches the complete principal (`apiKey`, user ID, role, email, and
organization ID) in a 10,000-entry local LRU for 60 seconds and in Redis for 72 hours. Both are
capped by `expiresAt` with a five-second safety margin; invalid keys and failures are not cached.
`API_KEY_VALIDATION_CACHE_TTL_SECONDS` can lower the shared TTL. A local hit performs no Redis or
PostgreSQL lookup, and `lastUsedAt` updates asynchronously. The existing
`api-key:validation:<hash>` namespace holds either the legacy API-key JSON or `{apiKey,user}`, so
key revocation, membership removal, account deletion, and User updates invalidate the same entries.
Other API instances can retain local entries for up to 60 seconds. As with other DEL-based caches,
a final Redis invalidation failure can leave an entry until its TTL.

Organization snapshots use a 1,000-entry local LRU for 60 seconds and Redis for 72 hours.
Organization-scoped API keys with matching permissions skip membership loading; JWT requests keep
the existing membership path. BoxStartAction also reads start metadata through this access cache,
while ordinary `OrganizationService.findOne()` callers retain their uncached default. Name,
default Region, network, suspension, and experimental-config
writes invalidate the shared snapshot. Organization deletion removes all of its API keys in the
same current PostgreSQL operation, then sets `api-key:org-blocked:<orgId>` for seven days and
deletes their validation entries. A Lua write barrier prevents a pre-delete in-flight lookup from
repopulating Redis. The transaction is a current-storage implementation detail, not a requirement
for a future store that provides idempotent deletion and compensation.

HTTP runner proxying and WebSocket attach use `RunnerService.findProxyTarget`, which caches only
`id`, `apiUrl`, `proxyUrl`, and `apiKey` for 60 seconds. The positive-result LRU holds 10,000
entries per API process and has a separate TypeORM cache key from full Runner entities. CPU,
memory, disk, Box-count, availability, and health updates do not invalidate this narrow cache;
endpoint or key changes and Runner deletion do. Other API instances expire their local entries
within the same 60-second bound. Full Runner lookups retain their existing cache and dynamic
fields for scheduling and lifecycle callers.

API-key validation, nested-policy reads, Region lookups, Runner lookups, and organization or
membership cache misses share one in-flight Promise per resource key within each API process.
Identical available-Runner scheduling queries also share their in-flight database read and retain
a non-empty Top-10 candidate list in a 1,000-entry local LRU for one second. Scheduling-eligibility
writes clear the local candidate cache; health and score changes rely on the TTL. Other API
instances can use a stale scheduling snapshot until it expires. Empty results and failures are not
memoized, so later requests can retry. Every caller receives independent entities rather than a
shared mutable ORM instance. Cache hits do not require
singleflight and multiple API instances can still each perform one backfill.

Create entry tracing separates `auth.api_key_validate`, organization access/permission guards,
`audit.request_prepare`, image and warm-pool work, Runner selection, and `box.repository_insert`; the
existing `box.create_http`, `box.service_create`, and dispatch spans remain their parents or
neighbors. Cache reads add `cache.name` and `cache.result` (`hit`, `miss`, or `bypass`) to the
active span. TypeORM query-cache reads use `typeorm.query_cache_read` and report the actual result
as `hit`, `miss`, or `stale`, rather than treating a singleflight join as a cache hit. PG, Redis,
and HTTP automatic instrumentation remains enabled under the active parent span. Commerce
singleflight joins and local LRU hits for nested virtualization and Runner proxy targets do not
create another span or histogram. Only the loader emits the Redis/PG/Commerce resolution operation.
Region uses a 1,000-entry local positive-result LRU for five minutes in front of its shared
30/60-second query cache. Region update, deletion, and proxy-key regeneration clear the local
variants after the write; other API instances retain entries until their local TTL expires.

Fresh create passes the already known initial Box state into the state waiter. The waiter skips
its redundant pre-subscription cached read but still performs the post-subscription uncached
read that closes the event-registration race. This removes PG/Redis work without weakening the
readiness guarantee. Ordinary fresh inserts also carry their committed Box and null checkpoint
snapshot into CREATED reconciliation, skipping the lifecycle manager's repeated checkpoint read.
Checkpoint recovery events omit that snapshot and retain the fresh checkpoint-state read.

Before the API listens, bootstrap issues `SELECT 1` through `DB_POOL_MIN` connections in
parallel. This makes the configured minimum an eager warm pool rather than only an idle-retention
floor. Warmup waits for all attempts and logs failures without preventing startup, preserving
existing database-outage behavior while avoiding cold physical connection setup on the first
requests when PostgreSQL is healthy.
`DatabaseTelemetry` exposes the current `pg.Pool` counts as `db_pool_connections_total`,
`db_pool_connections_idle`, and `db_pool_requests_waiting`. Its `db_pool_connection_wait_duration`
histogram wraps both Promise and Callback forms of `pool.connect()`, measuring connection checkout
rather than SQL execution. Checkouts lasting at least 10ms also record whether they created a
client, pool wait, physical connection, socket connect, and startup/authentication-to-ready time
on the existing pool span, without adding a connection span. Pool occupancy, checkout latency,
and the query/create-entry spans can therefore be compared without connection identifiers or
credentials in telemetry. PostgreSQL
queries lasting at least 10ms add protocol timing to their existing driver span without creating
another span: queue length and wait, first-response type and wait, submit-to-command-complete wait,
command-complete-to-ready-for-query wait, and ready-for-query-to-callback duration. This separates
client queueing, server/row processing, protocol completion, and callback scheduling while keeping
fast-query spans small. `RuntimeNodeInstrumentation` independently exports
`nodejs.eventloop.delay.min/mean/p50/p90/p99/max` in seconds on the metric export interval, so
slow-query windows can be compared with process-wide event-loop stalls.

`DB_POOL_AGGRESSIVE_WARMUP_ENABLED=true` holds the pool at its ceiling instead of its floor: the floor
becomes `DB_POOL_MAX`, and the boot warmup fills to the ceiling in rounds of five connections. Each
opened connection stays checked out until it has answered `SELECT 1` and the fill ends, because
pg-pool hands a released client to the next caller and the pool would never grow. `DatabasePoolWarmup`
then ticks every ten seconds to replace what was lost and to prove one batch of the idle connections.
pg-pool hands out the most recently released client first, so the tick checks every idle connection
out for a moment, returns all but the five longest-idle that have not answered in the current cycle,
and runs `SELECT 1` on those five; once nothing idle is left unproven the cycle starts over, so a
full cycle covers the pool and any connection rebuilt along the way. A ping gets two seconds to
answer, and a connection that misses it has its socket destroyed before it is handed back as broken,
to be replaced by a later tick. The batch is skipped while requests are queued for a connection. A
fill opens five connections at a time and holds what it opened until it ends, stepping aside between
rounds while requests are queued; it stops at the first refused connection so a recovering primary
is not pressed. Pooled sockets turn on TCP keepalive with a
60-second idle delay: neither the Node client (`keepAlive: false` by default) nor the server
(`tcp_keepalives_idle` at its operating-system default) keeps an idle flow alive by itself, and a flow
idle for 350 seconds is forgotten by the network on current AWS instance types. With the switch off
none of this runs and the pool keeps only its `DB_POOL_MIN` floor.

`JobController` routes authenticate through `RunnerAuthGuard` alone. The guard resolves the
bearer token itself via `ApiKeyStrategy.validateRunner(token)`, which skips the
user API-key lookup path entirely and reads a 60-second, 10,000-entry in-process LRU of runner
contexts keyed by the SHA-256 token hash (`api_module_cache_access{cache="runner_auth"}` counts
hits and misses). A cold miss queries only Runner credentials; revocation or rotation can take
up to 60 seconds to reach every API instance, and a token that is empty, whitespace-only, or
contains embedded whitespace is rejected before any credential lookup. `GET /jobs/:jobId` goes
through a method-level `JobAccessGuard` (list and poll endpoints scope by `runnerId` directly),
while status updates are scoped to the calling runner inside `JobService.updateRunnerJobStatus`
—the runner id is part of the UPDATE's WHERE clause. `validate` stays single-parameter
because passport invokes it as `validate(token, verifiedCallback)`; a second flag parameter
would receive that callback.

Fresh create passes the returned Box state into `waitForStarted` as the initial snapshot. The
state waiter skips its pre-subscription database read but still performs the post-subscription
uncached read that closes the event-registration race, so readiness semantics are unchanged.
The automatic HTTP span starts when Node accepts the request; correlating it with an earlier LB receipt timestamp
still requires joining the LB's own request log or a trusted ingress timestamp. A prepend Node HTTP
`request` listener captures the earliest application ingress before Express. Each route span carries
`http.request.pre_route.duration_ms`, and the `http.server.pre_route.duration` histogram uses the
same low-cardinality method/route/status attributes without adding another span. Joining these
values with the Cloud Run request log separates Cloud Run-to-Node waiting, Node-to-route dispatch,
and route execution for both create and exec.

WebSocket attach reads API keys and users through `ApiKeyStrategy`'s read-only lookup methods,
including key-bound ticket lookup by hash. Misses backfill the same Redis entries and TTLs as
ordinary HTTP authentication, but attach does not update `lastUsedAt` or try Runner/Region
credentials. Organization and membership reads use `OrganizationAccessCache`, including its
10-second membership TTL and local-60-second/shared-72-hour Organization TTLs, singleflight,
explicit invalidation and generation check that prevents an in-flight stale load from overwriting
invalidation. Membership and organization reads are
independent and run concurrently. JWT verification, ticket GETDEL consumption and binding,
expiry, administrator/owner exceptions, `write:boxes`, and organization isolation are unchanged.

`BoxliteProxyController` and WebSocket attach share one `RunnerProxyAgents` provider per API
process, containing one HTTP and one HTTPS Agent for Runner forwarding only. Each protocol is
capped at 512 total sockets (1,024 combined), with at most 64 sockets and 16 free sockets per
Runner origin. These counts include active file transfers, streaming exec and upgraded
WebSockets; an upgraded socket is detached from the free pool for its lifetime. Only free
sockets are destroyed after 45 seconds idle, rather than using an Agent activity timeout.
Reassignment clears that socket's idle timer, and module shutdown clears all pending timers and
destroys the pools. Runner WS handshakes have a separate absolute 10-second deadline; established
WebSockets have no such deadline. Proxying does not automatically retry non-idempotent POSTs.
Existing proxy spans and duration metrics carry `runner.protocol`/`protocol` and
`runner.reused_socket`/`reused_socket` from the actual socket-allocation event, together with
the existing outcome, so new and reused connections can be compared without recording credentials.

Box organization lookups use a 10,000-entry, 120-second positive-result LRU in each API process.
ID and name entries are separate, and name keys include the organization ID. Missing Boxes are
not cached. Rename, deletion, destruction, and warm-pool organization assignment clear the local
and shared query-cache variants; other API instances age out local entries within 120 seconds.
This cache does not contain `runnerId` or mutable runtime state. Complete Box lookups retain
their separate 10-second cache.

`BOX_SYNC_STATES_CRON` controls the compensating state scan and defaults to one minute.
Set it to `*/10 * * * * *` to restore the previous ten-second interval. Ordinary runner
callbacks and events still update state immediately; the interval only bounds recovery of
missed work, subject to backlog and lock contention.

Proxy execution starts its initial Redis activity write without awaiting it. A valid request
counts as activity even if runner forwarding later fails, and activity failure is logged without
changing the exec response; there is no retry. The write still uses the same throttle and
10-second PostgreSQL batch flush. AutoResume and runner readiness remain awaited. AutoStop
rechecks activity under the Box state lock and, if the first read is stale, waits 30ms before a
second read. This debounce reduces the chance of stopping during an unobserved asynchronous
write but is not a strict barrier: Redis failure or process exit can still lose activity.

### Redis Box creation quota POC

`BOX_CREATION_QUOTA_REDIS_ENABLED` defaults to true and can be set to false for emergency rollback.
The explicit false setting retains the PostgreSQL advisory-lock and COUNT
path. Redis mode initializes an organization from its counted PostgreSQL Box IDs, then uses
one atomic Lua operation to reserve a Box ID with INCR. Over-limit reservations are
immediately decremented and never enter the Box persistence transaction. Successful creates
remain counted; definite rollback releases the reservation. A duplicate Box ID conflicts
without releasing the existing owner's reservation. Existing Box transactions, related
writes, and row locks are unchanged.

Each organization has a count, a Box-ID hash, and a ready marker. These keys have no TTL.
Missing count/ready metadata, or a positive count without its Box hash, revokes ready until
rebuild completion rather than exposing partially backfilled counts. Unlimited creates use
the ordinary persistence path and are tracked asynchronously so a later plan limit starts
with existing Boxes included. Counted-to-excluded state transitions
release a reservation, while excluded-to-counted transitions such as ERROR recovery count it
again. Repeated events cannot decrement or increment the same Box twice.

A limited create returns 503 when Redis admission is unavailable or initialization fails.
Unlimited creates remain available and rely on later tracking. Running Redis and legacy
PostgreSQL admission together during a mixed-version rollout can overshoot because their
checks do not coordinate.

Every API process runs best-effort reconciliation each minute for dirty and initialized
organizations. It uses idempotent per-Box corrections and aligns the count with the Redis
hash; it never assigns a PostgreSQL COUNT directly. Recent reservations are preserved for up
to five minutes unless their persisted Box is already excluded. Reconciliation repairs the
counter and blocks further overshoot, but never deletes an excess Box.

This POC has no distributed scheduler lease. API replicas can scan the same organization,
process exit can lose local dirty work, and zero API replicas means no reconciliation. Event
reordering can require another pass. A distributed lease or dedicated worker is the future
direction when bounded recovery time and continuous repair are required.

Run `make test:apps:api TEST_FILES='box-creation-quota'` with `DB_*` and `REDIS_*` set for the
real PostgreSQL/Redis admission, concurrency, rollback, recovery, and reconciliation tests.

### Speculative commercial admission

`BOX_CREATION_SPECULATIVE_CREATE_ENABLED` defaults to true and requires Redis Box creation quota,
because post-dispatch admission uses Redis reservations. When both are enabled, ordinary fresh
and warm-pool creates persist `creationAdmission=pending`,
dispatch Runner creation, and resolve Commerce concurrency and per-box limits concurrently with
startup. Checkpoint creates and deployments with either switch disabled retain synchronous admission.
A successful HTTP response still requires both `admitted` and
`STARTED`; this mode does not return a Box before startup.

Post-dispatch quota uses the same atomic Redis reservation as synchronous admission. A terminal
Box state observed after tracking releases the reservation, closing the race where CREATE fails
before commercial admission finishes. A rejected request is marked `rejected` and scheduled for
compensation without waiting for destruction. CREATE-in-progress Boxes are destroyed only after
the existing CREATE callback settles; the existing DESTROY job, secret cleanup, and events are
then reused. CREATED and subsequent DESTROYED events both remain visible to downstream consumers,
and already established exec/WebSocket connections are not forcibly cut by admission.

The compensation module coalesces duplicate request/callback/cron work per Box and runs at most
16 concurrent cleanups per API process, with at most 128 locally queued Box IDs. Overflow remains
persisted as `rejected` and is retried by cron rather than retained as another local Promise. A
ten-second cron retries rejected Boxes while excluding already-destroyed history, exposes rejected
backlog and oldest-age gauges, and rejects pending admissions older than five minutes so process
exit cannot leave them indefinitely. There is deliberately no pre-dispatch speculative quota cap:
invalid commercial requests can consume Runner work, image pulls, and warm-pool inventory until
compensation completes.

The create path currently skips registry admission, catalog limits, and cold-pull budget spending
as a temporary workaround, but always retains image resolution and the resolved ref/digest. This
workaround is replaced by the formal image-admission change when that lands.

Run the focused unit coverage with
`make test:apps:api TEST_FILES='speculative-create-admission|box-creation-compensation|creation-admission|boxlite-box.controller.creation-limit|box-state-waiter|box.service'`.

## Destroy persistence and organization activity

Ordinary destroy persistence uses one conditional `UPDATE` CTE that also deletes
`secret_credential`; it does not open a separate transaction. A state/pending
mismatch returns a Box conflict, and because credential deletion selects only
updated rows, a conflict cannot revoke credentials. The CTE returns the committed
`runnerId` and places it on the event's Box. A migration import that commits before
the update therefore cannot send reconciliation to the previous Runner. The CTE also
binds the post-invariant `pending` value, so re-destroying an already-destroyed Box
keeps its terminal `pending=false` instead of recording a new state change. Checkpoint
targets retain their separate multi-row locking and cancellation transaction. The explicit
`DESTROYED` event carries the committed Box and post-cancellation checkpoint
snapshot, which the manager uses after acquiring the lifecycle Redis lock.
Events without that marker and periodic reconciliation still read fresh Box and
checkpoint state. Conditional state writes and the lock-code check remain in
force. Entering `DESTROYING` or `DESTROYED` does not advance `box_last_activity`;
existing activity rows are retained for other readers. The destroy action returns
the API version from the Runner it already loaded, so the manager does not issue
a second Runner query; other lifecycle actions retain their existing cache.

`BOX_ORGANIZATION_ACTIVITY_ASYNC` defaults to true. Organization activation-fact writes
run after the Box transaction without delaying its caller. A one-second in-memory
buffer coalesces each organization's maximum timestamps and flushes pending
organizations in ID order, in chunks of at most 1000 with one transaction and
upsert per chunk, with at most three attempts and
jittered exponential backoff. At most one flush runs per process; writes buffered
while a flush is in flight are written by the flush scheduled after it finishes.
A write whose organization row no longer exists fails the foreign-key check once
and is dropped without retries. Module shutdown cancels the scheduled flush.
`GREATEST` keeps timestamps monotonic. A final
failure or process exit before flushing can lose activity updates; set the
variable to false to wait for one best-effort upsert synchronously after each Box
commit, without retries.

## Mutation auditing

`AUDIT_ASYNC_WRITES_ENABLED` defaults to false, so business writes wait for the pending
`audit_log` INSERT and response lease before invoking the handler; an initial audit failure
refuses the mutation. Set it to true to construct the pending identity and start its INSERT
without waiting for that write before invoking the handler. Async audit insertion or completion
failures do not roll back the business mutation and can leave a missing or unknown (`0`)
record. Each request serializes its own pending INSERT, response lease and completion write.
Response listeners are registered synchronously before forwarding, so a fast response is
still captured. Audit status remains the HTTP outcome, not an execution's exit code.

The portable REST aliases share auditing for volume creation/deletion, image deletion,
domain claim/bind/unbind, execution start/signal/termination, file upload, SSH
configuration/enable/disable, and tunnel creation/revocation. Organization experimental
configuration and attach-ticket issuance are audited too. Resource names resolved by
handlers become canonical target IDs without another lookup. Domain unbind records an
update to the normalized hostname because the organization still owns the domain.

Box creation, startup, recovery and volume creation retain the resolved target ID before subsequent
conversion or waiting can fail. Failures before a Box is returned or resolved retain
the original request identifier, or no target for creation. Recovery still returns its
current DTO on timeout; a reported error remains a failed operation.
Startup uses the first resolved Box ID for its mutation, with an ID-only lookup and
organization check, so reusing the original name cannot redirect the operation.
Leaving an organization targets that organization; linking or unlinking an account
targets the secondary `provider|userId`. Invalid identity fields leave the target empty.

Proxy operations use response completion: `finish` records the response status;
`close` before completion or a response error records unknown (`0`). Completion is
claimed once before persisting, and its listeners are removed. A client disconnect is
captured by those listeners even while the initial insert is pending. `finish` confirms
server-side transmission, not client receipt.

Response-completion audits acquire a five-minute database lease after the pending INSERT,
renewed every minute. Active uploads and streaming responses remain pending beyond
30 minutes. A failed renewal closes the response in synchronous mode; asynchronous mode
records unknown without destroying the response. A crashed owner's expired lease allows
the usual age-based reconciliation. Completion stops renewal and conditionally updates only
the still-pending, unexpired row, so a late response cannot overwrite an unknown result or
recreate a published record. In synchronous mode, initial audit insertion and lease acquisition
share one five-second deadline before the handler is called. Pre-handler acquisition failures
and database timeouts return 503 without invoking the handler; unexpected audit failures return 500. Asynchronous mode enqueues the initial lease renewal with the batched INSERT, so the
lease becomes effective when that flush lands rather than before the handler runs; asynchronous
acquisition and result-write failures log their cause and preserve the handler's result.
Deploy the additive lease-column migration before the API; all reconcilers must be
upgraded before this protection applies. Remove new API writers before rolling back
the column.

Audit metadata excludes command arguments, including the entire `cmd` and `entrypoint`
fields on Box creation, as well as file contents, SSH secrets, tunnel tokens,
attach tickets, and raw configuration bodies. Terminal resize, file download, metrics,
runner/box/job callbacks, preview readiness and access exchanges, and onboarding helpers
receive no new audit. Webhook portal access remains unchanged.
MCP calls inherit the target REST operation's audit without a second MCP record.
Attach-ticket metadata accepts only string execution IDs; invalid objects and arrays
are excluded before request validation runs.

WebSocket attach upgrades start a pending `attach` insert after authorization and
Box/Runner resolution without waiting for it before forwarding. An insert failure or
timeout is logged and does not refuse or interrupt the connection, so it can leave no
attach row. Each session serializes its initial insert, completion and detach writes;
a fast Runner response or client close is queued until the insert has returned its log
ID. Runner acceptance completes it with `101`, without waiting for disconnect; this
observes the upstream handshake, not proof of client receipt. A refused handshake
records the upstream HTTP status; failure or an observed disconnect before acceptance
records unknown (`0`) and produces no `detach`.

The first observed socket close after acceptance inserts a separate `detach` row.
For example, `attach(connectionId=X, status=101)` pairs with
`detach(connectionId=X, status=200, durationMs=...)`. Both retain the verified actor,
organization, canonical Box ID and execution ID. Metadata contains `connectionId`,
`connectedAt`, and, on detach, `disconnectedAt`, monotonic `durationMs` and `hadError`.
Detach status `200` means the close event was observed; it is neither an HTTP response
nor a WebSocket close code. `hadError` only describes transport errors observed before
the first close, not the user's intent or the WebSocket close-frame reason.

The proxy does not inspect terminal frames for auditing. Successful long connections
are already finalized and do not enter the 30-minute pending-log reconciliation.
Completion or detach persistence failures emit a fixed diagnostic without interrupting
an established connection; a failed completion remains eligible for reconciliation.
Process termination can leave no detach record; this does not infer a disconnect time.
API Key, JWT and one-time ticket authentication share this lifecycle and retain their
existing authorization policy. Completed detach inserts also honor `audit.consoleLogEnabled`.

Each attach audit write has a five-second deadline, including pool acquisition and
transaction cleanup. A timeout emits a diagnostic for the initial insert, completion or
detach without changing the established connection; an initial timeout does not block
the upgrade. Active database connections are closed on expiry; transaction-local
SQL timeouts use the budget remaining after acquisition and transaction start, with a
lock wait capped at one second. A timed-out commit can have an uncertain result and
is not retried. Completion logs are emitted only after a successful commit.

Synchronous, direct-asynchronous, and in-process batched audit writes use the shared
PostgreSQL pool. The default worker consumer owns a separate one-connection pool per API
instance, so it does not consume `DB_POOL_MAX` slots and adds one database connection.
`DB_POOL_CONNECTION_TIMEOUT_MS` defaults to 5000 and accepts integers from 1 through
2147483647; zero cannot disable the acquisition deadline. This setting applies to the shared
pool and the audit worker. Shared-pool size remains controlled by `DB_POOL_MAX`.
The driver removes expired queued acquisitions even while every connection is occupied.
The acquisition timer starts when each connection is requested, independently of the
shared HTTP audit deadline: driver cleanup can finish after the caller has timed out.
Late acquisitions are released without executing SQL. Time limits bound waiting duration,
not the number of queued requests under arbitrary load.

For example, 100 synchronous audit requests can reuse a smaller connection pool; requests wait
for available connections within their deadlines. If initial insertion takes four seconds,
the response lease has about one second left before forwarding must be refused.

```text
Synchronous: HTTP request -> audit insert -> initial lease -> handler -> result audit
                          <--- shared five seconds --->              < five seconds >
                                expiry -> 503, no handler

Asynchronous:  HTTP request -> handler -> response
                    └-> IPC -> resident audit worker -> ordered queue -> PostgreSQL
```

Closed attach sessions remove listeners and socket/request references without waiting
for persistence. Handler-completion HTTP result writes have independent five-second
deadlines; response-completion audits use the lease writes described above.

When asynchronous auditing is enabled, `AUDIT_WRITE_BATCHING_ENABLED` and
`BOXLITE_AUDIT_CONSUMER_THREAD_ENABLED` default to true. A resident `worker_threads` consumer owns the
bounded FIFO, folding, drain loop, and an independent single-connection `pg` pool. The API
thread sends plain commands in same-tick IPC frames without awaiting database completion;
a bounded outstanding-command set prevents unbounded IPC backlog. Telemetry and write results
return through the worker's message port. Setting `BOXLITE_AUDIT_CONSUMER_THREAD_ENABLED=false` runs the
same consumer in-process while retaining batching.

Each API instance owns one bounded FIFO of 2,048 commands and one drain loop. A flush grabs
at most 64 commands and checks out one connection without an explicit multi-statement
transaction; non-empty batches continue immediately, while an empty queue polls after 50 ms
or wakes on enqueue. Handler completion folds into a still-queued pending INSERT for the same
UUID, including final outcome and metadata. An INSERT already in flight instead receives a
conditional UPDATE. Consecutive lease renewals fold to the latest renewal, while response
completion retains its pending-and-unexpired lease predicate.

`AUDIT_WRITE_BATCHING_ENABLED=false` selects direct asynchronous writes without changing the
business-response contract. A full queue drops the incoming command rather than blocking or
writing directly; a completion that folds into a queued INSERT needs no additional slot.
NUL bytes are stripped from audited text and metadata fields, since PostgreSQL rejects them
and one user-controlled value used to poison its whole folded group. When a multi-row
statement fails with a deterministic data or constraint SQLSTATE (`22xxx`/`23xxx`), the
group retries row by row within the remaining flush deadline, so one poisoned row no longer
drops its batch mates; the row that still fails suppresses later commands for its UUID.
Connection-level failures abort the rest of that flush instead of retrying every group on
a dead client, and the aborting statement still counts and logs like any other failure.
A failed initial INSERT suppresses later commands for that UUID; the API
thread applies the same latch to inserts dropped before they cross IPC, and a failed
completion after a successful INSERT remains reconcilable to unknown. Shutdown stops
admission, drains for at most five seconds, and drops the remaining backlog once.

An unexpected worker-thread failure rejects its in-flight commands without replaying them
and respawns the worker with capped backoff (1 s doubling to 30 s), so auditing survives a
transient thread crash instead of staying disabled until process restart; a failure during
shutdown ends the drain immediately instead of waiting out its budget. The worker thread
logs through the plain Nest logger — it runs outside the Nest application, so its (rare,
error-level) lines bypass the Pino NDJSON pipeline and OTel spans. Waiters reject
with the failure message only — driver errors carry the whole multi-row parameter list,
including other tenants' audit fields. A shutdown abort and the flush deadline tear the
checked-out client down through its real shutdown path, and a shared connection whose
session-timeout restoration fails is killed rather than returned to the pool looking healthy.

OpenTelemetry exposes `audit_write_queue_depth`, `audit_write_oldest_command_age_ms`,
`audit_write_queue_dropped_total`, `audit_write_flush_size`, `audit_write_flush_duration_ms`,
`audit_write_statement_failures_total`, `audit_write_folded_total`, and
`audit_reconciled_unknown_total`. Load comparisons should measure pool wait, connection
acquisition, statement round trips, transaction count, and database CPU; no production latency
improvement is asserted by the functional tests.

Account-link adoption audits only after signature and identity validation. It records
the primary/secondary IDs and the local ownership migration result, without an arbitrary
organization association. Local success does not claim that subsequent Auth0 linking
succeeded. Retry attempts are recorded even when adoption is already complete.

Run `make test:apps:api TEST_FILES='audit-write-batcher.*spec|audit-write-worker.spec|audit-refine.spec|audit-targets.spec|audit-special-writes.spec|audit-backfill.*spec|audit-response-lease.spec|audit-response-lifetime.integration.spec|1794196800000'`;
set the normal `DB_*` variables to include PostgreSQL concurrency and migration tests.
Run `make test:apps:api TEST_FILES='attach-audit.*spec|audit-write-deadline.*spec|audit-backfill.*spec|boxlite-ws-proxy.service.spec'`
for real local WebSocket lifecycle and authentication tests.
See the [audit schema](../../docs/contributing/architecture/platform/schema.md#audit_log)
for backfill limits and index details.

## Runner job status callback

`POST /jobs/:id/status` is the terminal callback every runner job ends on, whether
the runner claimed the job by long-poll or any other path. `JobService.updateRunnerJobStatus`
runs it as one conditional UPDATE: the runner's identity and the legal status
transition are part of the WHERE clause, so a runner can only touch its own jobs and an
invalid transition still answers 409 without the separate ownership read the guard used
to make. Zero updated rows distinguish a foreign or missing job (404) from a refused
transition. On completion the statement also strips `secretCredential` from a CREATE_BOX
payload in SQL, then the normal completion handling runs. `completedAt` keeps the first
terminal timestamp across idempotent retries, as `startedAt` does, so runner retries do
not move the recorded completion time. It is never earlier than `startedAt`, which another
API instance with a skewed clock may have recorded, so job durations are never negative.
The jsonb guard is `pg_input_is_valid`, the reason for the PostgreSQL 16 floor above.

## Box creation and readiness

`POST /v1/{prefix}/boxes` returns the persisted Box identity with HTTP 201 without
waiting for runner startup. A new Box can report `configured`; an already running
warm Box reports `running`. Cloud startup continues in the background.

Callers retain `box_id` and observe that same Box until it is ready. The explicit
start endpoint retains its existing startup wait; the Listener observes the original
ID and registers a JIT runner only after `running`. A lost creation response remains
an uncertain outcome and must not trigger a blind retry or adoption by name.

### Creation quota index

Limited creates use PostgreSQL transaction locks and count committed Boxes in a
separate `READ COMMITTED` statement after locking. Cached Box data cannot admit a request.
Older API instances, warm-pool claims, checkpoint restores, and other callback-based
creates take the original organization lock exclusively.

To try parallel admission, an ordinary one-Box insert needs a safe integer request
limit of at least 8.
It randomly selects one of 8 organization lanes without checking whether it is free.
It locks that lane, then takes the original lock in shared mode.

Parallel admission requires a nonnegative safe integer count and at least 8 slots
under the request's resolved limit.

At the count snapshot, other admitted inserts that are not yet visible still hold
their lanes. At most 8 additional slots are needed, including this insert.

Otherwise the first transaction finishes without writing. A new transaction takes the
exclusive lock and checks the exact limit against a fresh count. Limits below 8 and
limits that are not safe integers take the exclusive path directly.

A limit of 1000 allows parallel admission at 850 or 992 counted Boxes. At 993 the
exclusive path can still fill the remaining slots. No separate threshold is configured.

Each request's resolved limit is checked at admission, not refreshed at commit. With a
common resolved limit, concurrent limited creates do not exceed it.

A later request with a higher limit can bring the count above an earlier request's
lower limit before the earlier request commits. A plan change does not revoke an
existing admission.

Lock waits share about five seconds; the count and writes retain the connection's
default lock timeout. Box and last activity still commit together.

Older exclusive-only instances still exclude parallel writers on the original key.
Parallel releases must use that same key, lane namespaces, and lane count. An earlier
parallel release may fall back sooner, but shares the same eight lanes and does not
add capacity.

Mix these releases only if the admission-time contract above is acceptable. A mixed
rollout does not preserve the earlier request's lower limit at its commit.

The partial B-tree `box_creation_quota_idx` on `box("organizationId")` limits the
count scan to rows outside `error`, `destroying`, `destroyed`, `archiving`, and `archived`.
If PostgreSQL cannot use the index, including during rollout or rollback, admission
still enforces the same cap. Recheck index eligibility if the quota predicate changes.

The pre-deploy migration runs outside a transaction. Use one migration runner
and allow for extra database I/O during the build. Retry after cancellation:
the migration replaces a matching invalid index but refuses a same-name object
with a different definition.

For online rollback, use TypeORM revert with `--transaction none` when this is
the latest applied migration. The concurrent drop does not require an API rollback.

## Native hosted CI Listener (in development)

`CiListenerService` imports the shared TypeScript `Listener` directly. Every API
replica can receive signed webhooks; a PostgreSQL execution lease selects one
scheduler. Each replica also runs two independent repository scan lanes;
PostgreSQL task leases serialize scans per GitHub installation across replicas.
Scans write missed jobs into the existing queue and never occupy runner cap.
Publication rechecks the original connection generation and owner in its write
transaction, so deleting a connection prevents late scan results from returning.
No CI process, private RPC channel or API-container state volume is required. The shared journal retains original execution identities across restarts.

The host modules divide responsibilities:

| Module                   | Responsibility                                                                              |
| ------------------------ | ------------------------------------------------------------------------------------------- |
| `ci-native-state.ts`     | Existing PostgreSQL pool, fixed App namespace, original binding and current owner authority |
| `ci-native-host.ts`      | Connected installation discovery, scoped GitHub credentials and binding-authorized inbox    |
| `ci-native-workers.ts`   | Internal BoxService creation/lifecycle and one-attempt JIT delivery                         |
| `ci-listener.service.ts` | API lifecycle, shared controller startup, ingress and shutdown                              |

Connect fixes the BoxLite organization/actor and GitHub installation. Jobs cannot
select another tenant. Discovery publishes catalog scopes before marking that binding
ready; readiness describes initialization, not available execution capacity.
Reconnecting the same verified installation refreshes a renamed GitHub account
without changing its binding ID or private-repository policy. A rename advances
the generation and schedules catalog initialization again. Connect serializes
admission across tenants and refuses a new or reactivated binding beyond the
hosted Apps' 10,000 active-binding discovery limit; an existing active reconnect
does not consume another slot.
Personal accounts use one runner pool per repository; organizations use the configured
selected, non-inherited runner group with the exact eligible repository inventory.
BoxLite creates or synchronizes its dedicated group automatically. Public repositories authorized for the App are always eligible. The Private
option additionally permits installed private repositories when enabled; by default
private repositories are excluded. Each write requires a current
binding generation, owner and execution lease, with a durable intent recorded
before the GitHub request. Policy and repository membership are read back before
readiness. Default and inherited groups cannot be adopted; other groups are not
modified. An UPDATE saves desired policy and wakes this asynchronous synchronization.
The shared installation directory publishes successful catalogs independently.
An installation failure withholds that installation's new admissions and retains
its hints; other initialized accounts continue. Catalog requests run outside the
scheduler tick, with per-installation retry deadlines. A failed complete binding
index withholds admission until index recovery. This has local integration checks;
deployed dev acceptance is still pending.

### Original-resource and execution fencing

The shared journal keeps historical scopes, active allocations, quotas and external
operation intents. The native ledger uses `box-native/<allocation-id>` in the same
state table. BoxService's `onPersist` callback checks the current execution epoch,
original binding and owner, and records the actual Box ID in the Box transaction.
A denied or stale callback rolls back both rows. Commerce limits still apply;
providing the callback forces fresh Box creation.

Cleanup uses the known original Box ID and scope, even after admission is revoked.
A missing ownership record is an error.

For a created Box, the native adapter
requires the original ID and organization on a row in the `DESTROYED` state
before returning physical capacity. A missing row leaves destruction unconfirmed.

Runner cleanup debt and its original allocation identity remain until
GitHub runner absence is confirmed. An elapsed timeout or a completed notice does not prove
a running Box is idle.

Every hosted installation uses GitHub Scale Set messages. A signed job webhook discovers new resource labels automatically.

The elected owner reserves the organization's quota before acquiring an offer and starts the Box when GitHub reports assigned demand. [Shared scheduling protocol](../libs/ci-listener/README.md#github-runner-scale-sets)

The controller reconciles its set allocations alongside new capacity demand.
Transient journal initialization failures retry through the existing session
loop. An unexpectedly stopped hosted scheduler rejects new webhook ingress
instead of acknowledging work that this replica cannot schedule.

One ordinary cleanup failure does not skip other workers; an absent Box's pending
runner cleanup does not hold physical capacity. Query failures retain capacity
until the original outcome is known.

Lease loss, corrupt/conflicting state, abort
and pending credential retirement stop further work. These rules match standalone
Listener Boxes and recover from the existing PostgreSQL journal after restart.

A newer deployment permanently retires the old hosted Listener after its local
credential, discovery, replay and compensation owners have closed. Successful
token revocation followed by a lease-lost metadata deletion no longer keeps that
old process in a retry loop; the current scheduler owns eligible metadata
collection. Remote revocation failures retain their handles and retry with backoff.
Existing Box/runner recovery and quota remain with the current execution lease.
Normal deployment retirement preserves authorized webhook ingress. API connections
and shared database pools remain under the API host's shutdown lifecycle. See the
[deployment retirement contract](../libs/ci-listener/README.md#deployment-retirement).

The CI state migration refuses rollback while its table contains any records.
Stop the Listener and reconcile retained resource and credential state before
attempting rollback; the migration never silently discards the cleanup ledger.

API logs receive shared worker events with original binding, tenant, Box/runner,
trigger repository/run/job, state phases and effect. Clean exit 0 is informational;
unknown stop, error, unexpected deletion and deferred cleanup warn. Logs exclude
credentials and upstream error messages. They do not cancel CI, modify GitHub job
logs or infer a job's final status. See the
[event contract](../libs/ci-listener/README.md#worker-recovery-and-logs).

JIT configuration remains in memory until one delivery attempt. A durable claim in
the native ledger precedes private `.boxlite-jitconfig` content and its `.ready`
marker. Each upload rechecks the lease, original binding/owner, Box ID and runner
assignment after asynchronous resource lookup. Closing allocations reject admission.
Failed, cancelled and uncertain delivery attempts retain their claim. Requests reject
redirects and have a 30-second deadline. Runner credentials stay inside the API;
execution Boxes receive neither the App private key nor a BoxLite API Key.

### Personal and Organization Apps

`CiGitHubApp` shares authentication, connect verification and credential issuance
between both hosts. Hosted `CiGitHubService` selects a CI App by verified account type for binding and by persisted CI client
ID for existing work. Browser identity discovery uses the separate OAuth client. The Personal
App requests repository Administration: Write and Actions: Read. The Organization
App requests organization Self-hosted runners: Write and Actions: Read, without
repository Administration. Both retain GitHub's default Metadata: Read and
subscribe to Workflow job events; neither needs Members: Read.

Both Apps share one PostgreSQL namespace, scheduling lease and BoxLite account
quota. Adding the Organization App does not double concurrency. Each scope has an
immutable original App association; missing or conflicting associations deny
execution. Original scopes are assigned to the original CI App once before the
association protocol activates. Do not replace that App or remove its credentials
while original cleanup work remains. New-connect role restrictions do not prevent
cleanup using the original App. Delivery recovery keeps separate App checkpoints.

### Hosted configuration and deployment

| Setting                                                          | Hosted API behavior                                                                                                            |
| ---------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------ |
| `CI_GITHUB_OAUTH_CLIENT_ID`                                      | Separate OAuth App identity for new Dashboard connect; plain API setting                                                       |
| `CI_GITHUB_OAUTH_CLIENT_SECRET`                                  | OAuth App client secret reference; required with the identity client ID                                                        |
| `CI_GITHUB_APP_CLIENT_ID` / `CI_GITHUB_APP_SLUG`                 | Personal App identity; required storage anchor when hosted CI is enabled                                                       |
| `CI_GITHUB_APP_CLIENT_SECRET`                                    | Optional secret reference for legacy browser grants; opaque single-line OAuth client secret, distinct from the RSA private key |
| `CI_GITHUB_APP_PRIVATE_KEY`                                      | Secret reference resolving to a private RSA PEM, at most 64 KiB; held in API memory                                            |
| `CI_GITHUB_WEBHOOK_SECRET`                                       | Secret reference resolving to the HMAC value described above; also enables delivery recovery                                   |
| `CI_GITHUB_ORG_APP_CLIENT_ID` / `CI_GITHUB_ORG_APP_SLUG`         | Optional Organization App identity, distinct from the Personal App                                                             |
| `CI_GITHUB_ORG_APP_PRIVATE_KEY` / `CI_GITHUB_ORG_WEBHOOK_SECRET` | Organization App private-key and HMAC secret references; required together when that App is configured                         |
| `CI_GITHUB_ORG_APP_CLIENT_SECRET`                                | Optional Organization App OAuth secret reference for legacy browser grants                                                     |
| `CI_SECRET_ENCRYPTION_KEY`                                       | Secret reference resolving to a canonical base64 encoding of 32 bytes for temporary connect state                              |
| `CI_WORKER_CPUS` / `CI_WORKER_MEMORY_GB`                         | Defaults 2 CPUs / 2 GB; 1 GB = 1024 MiB                                                                                        |
| `CI_WORKER_IMAGE` / `CI_WORKER_GROUP_NAME`                       | Defaults `ghcr.io/boxlite-ai/boxlite-jitbox:latest` / `boxlite-ci-runner`. Set `CI_WORKER_IMAGE` to select a different image.  |
| `CI_SCHEDULER_GENERATION`                                        | Positive deployment generation; mdeploy uses `GITHUB_RUN_ID` or an explicit per-deploy override, never process startup time    |

The default JitBox image includes GNU Make for Linux x86-64 jobs. After an
organization first boots the tag, its image catalog pins the digest. To adopt a
later build published under the same tag, update the organization's catalog tag.

Hosted execution requires neither `BOXLITE_API_KEY` nor `CI_STATE_DIR`. Use the
`boxlite` workflow label for configured defaults, or
`boxlite-2vcpu-4gbmem-10gbdisk` to request 2 vCPU, 4 GiB RAM and 10 GiB disk.
Organization resource ceilings and Commerce creation quota still apply at Box
creation; labels do not grant quota. See the shared [resource-label contract](../libs/ci-listener/README.md#resource-labels)
for bounds, conflicts and recovery. Runner-group names remain independent of labels;
existing BoxLite authentication remains on
connect and Box APIs. Shared scheduling state uses the existing DataSource and
migration `1793700000000-add-ci-listener-state-migration.ts`, alongside the connect
migration `1793664000000`.

The committed mstage catalog declares these CI fields as optional API inputs.
When CI is configured, App identity and slug must be plain settings; all three
credentials must use mstage secret references. The deployment platform resolves
them into the API environment. Standalone Listener Boxes use their own private-file
configuration; the hosted API does not load secret files or accept their file inputs.
See [mdeploy CI configuration](../infra/mdeploy/README.md#hosted-github-ci-listener)
for reference syntax and deployment behavior.

Run Node 24 and use `make build:apps:api`. On GCP Cloud Run, background scheduling
requires CPU allocation while idle and at least one minimum instance. mdeploy adds
`cpuIdle: false` for custom domains and defaults to one minimum instance when hosted CI is configured.
An explicit `deploy.api.minInstances` overrides that default, including zero.
This incurs idle instance costs. The database lease handles restarts and overlapping replicas; minimum instances
do not guarantee that a process never restarts. These settings and formal hosted-App CI
still require dev deployment acceptance.

Apply `1793786400000-add-ci-web-connect-migration` and
`1793894400000-add-ci-account-selection-migration` before deploying the browser
connect endpoints, in addition to the existing connect/state migrations. The new
columns expand the same attempt table; Device Flow rows default to `device`.
Build both API and Dashboard artifacts for browser connect. On GCP, the API
Dockerfile bundles and serves both, so deploying that image updates the API and
Dashboard in one Cloud Run revision. The optional
`CI_GITHUB_OAUTH_CLIENT_SECRET` reference enables the Dashboard grant and authenticated
account discovery for CLI connect; both require the Login OAuth App credentials.
GCP dev acceptance still needs the real
browser authorization, webhook and CI workflow checks after deployment.

### Hosted CI capacity

`GET/PATCH /api/v1/{organization-prefix}/ci/settings` uses the existing owner identity
and, for API keys, both Box write/delete permissions. Set `max_concurrent_jobs` to
`null` to inherit Commerce, `0` to pause new workers, or a nonnegative integer no
greater than the account allowance. A later plan downgrade clamps the configured
value. One BoxLite account shares this total across every connected installation
and repository; hosted capacity does not read `CI_WORKER_MAX`. Ordinary Boxes also
consume Commerce capacity, and the native Box creation transaction enforces that
final limit. Existing workers continue and recover after the limit is lowered.

The hosted `CiSettingsService` implements `CapacityProvider.resolve()`, while standalone
uses its fixed environment adapter. Policy versions and the execution index are
checked in the reservation transaction. Dashboard → CI → Runners shows and edits
this account total; Connects shows connected-account setup state.
Repository-specific limits are not available yet.

Native creation classifies failures by their persistence boundary, rather than an
exception whitelist. Any failure before `onPersist` begins records a definitive
refusal: cold-pull throttling, unavailable placement, image policy, organization
lookup and Commerce failures all return their CI reservation immediately. Queued
demand remains eligible for later scheduling. An error after persistence begins
retains capacity until the original ledger can establish the outcome.

The scheduler's existing background recovery also checks historical native creates
with no known Box ID. After five minutes from reservation, it rereads the original
scope, operation and ledger. If no Box or ownership record exists, a conditional
rejection write fences a delayed creation transaction before the slot is returned.
The Box row and original-ID ledger commit together, so a creation that loses that
write must roll back. A committed original Box always retains its ID and capacity;
a same-name Box without ownership is never adopted or removed.

This correction applies to existing records after deployment, including historical
scopes after disconnect. Five minutes enables correction; sweep time and temporary
failures can extend recovery. Lease loss, database/proof-write failures and corrupt
identity retain capacity for subsequent checks. No timeout alone authorizes release,
and standalone REST creation retains its original uncertainty contract. See the shared
[worker recovery contract](../libs/ci-listener/README.md#worker-recovery-and-logs).

### Hosted CI asynchronous scheduling

The shared Listener maintains independent scope-planning and allocation-execution
queues under the current execution lease. Each committed reservation is eligible
for execution immediately; a slow Box create or JIT delivery does not hold a
whole scheduling batch open. The PostgreSQL allocation journal is the durable
source; in-memory queues are bounded execution indexes, not another service.

Scope planners use eight concurrent I/O positions and allocation consumers use 32. These management budgets are separate from organization/Commerce limits.
Scale Set target versions fence delayed allocation and retirement tasks. [Queue and shutdown contracts](../libs/ci-listener/README.md#asynchronous-allocation-queue)

### Hosted CI management

`GET /api/v1/{organization-prefix}/ci/runners` uses existing organization Box-read
access: membership permits reading without a separate Box-read permission enum.
It accepts `page` (default 1) and `limit` (default 25, maximum 200), returns
`items`, `total`, `page`, `totalPages`, and `capacity`, and reuses the safe Box DTO conversion.
Optional `name` is a string of at most 128 characters. It trims outer whitespace
and matches a case-insensitive literal substring before count and pagination;
SQL wildcard characters have no special meaning. Capacity remains unfiltered.
Original native CI ledger IDs establish JIT identity; matching names do not.
Both original scope and current Box organization must match. Destroyed Boxes are
excluded; stopped/error/transitional Boxes remain visible until cleanup completes.

`capacity` contains `available`, `used`, `max_concurrent_jobs`, `commerce_limit`,
and `effective_limit`. Members may read this aggregate without owner settings access.
It contains no connection identities or credentials. `used` counts catalog-referenced
active allocations in this hosted namespace and original organization whose Box
phase is not `absent`, including reserved creation and cleanup. It is independent
of inventory pagination and Box row existence. The read-only repeatable-read
transaction validates scope and allocation records without borrowing a leader lease;
broken references or provider failures return errors rather than a zero/unlimited guess.
Owner writes retain the existing PATCH settings endpoint and authority checks.

`PATCH /api/v1/{organization-prefix}/ci/connections/{bindingId}` accepts only
`{ "allow_private_repositories": boolean }`, with the same owner and Box write/delete
key authorization as settings. It returns 204; a changed policy advances generation,
sets provisioning and writes the existing durable inventory wake in one transaction.
An identical value preserves state and generation but still rechecks key expiry.
Unknown/foreign bindings return 404; disabled connections return 409. Binding,
verified GitHub identity, original actor, quota, authorization attempts and workers
remain intact. Delivered jobs continue through original-resource recovery and
cleanup; workers not yet given JIT may retire when old admission is rejected.
The inventory wake asynchronously synchronizes BoxLite's dedicated Organization
runner group with the saved private-repository policy. The connection remains
provisioning until GitHub policy and repository membership pass readback; remote
failures retry without discarding the desired policy.
See the [update design](../../docs/contributing/investigations/2026-11-06-ci-connection-update.md).

`DELETE /api/v1/{organization-prefix}/ci/connections/{bindingId}` requires the
current owner and both Box write/delete key scopes. Unknown or foreign bindings
return 404. Success returns 204, disables the binding, and advances its generation
once; repeated deletion is idempotent. Settings omit disabled connections.
The transaction cancels all unfinished browser attempts for the organization and matching-App Device Flow attempts
and clears temporary credentials, locking attempts before the binding to match
finalization. A subsequent verified request may reactivate that same organization's
binding with a fresh generation; another tenant cannot claim it.

Admission already holding its binding lock may finish before deletion commits.
Later admissions fail; original workers retain cleanup authority and the shared
quota remains unchanged. Deletion does not uninstall the GitHub App or cancel a
GitHub workflow. These management routes also support `/api/v1/ci/...` with the
authenticated organization. Design: [CI Dashboard navigation and connection lifecycle](https://linear.app/polygala/issue/BUI-1471/ci-dashboard-navigation-and-connection-lifecycle).

### CI repository metadata and visibility cutover

Owner-authorized `GET /v1/{org}/ci/connections/{id}/repositories` and
`GET /v1/{org}/ci/connect/{id}/accounts/{account}/repositories` return one page
(default 25, maximum 100) of the original installation's authorized repositories.
The browser supplies a binding or active grant/account, never an App or arbitrary
installation identity. Both routes recheck current BoxLite ownership and captured
authority after GitHub returns, before disclosing metadata. Results include
visibility, total, selection mode, next page and the installation settings URL.

Hosted Public eligibility is always enabled; `allow_private_repositories` explicitly
opts into Private jobs. Catalog filtering, job reads, pre-Box creation and JIT
delivery enforce the same decision. Managed runner groups permit Public and
select only eligible authorized repositories. A policy update advances generation;
already delivered workers keep their original cleanup identities.

The initial CI schema creates `allow_private` with a false default; there is no
Public-to-Private conversion migration because CI has not shipped. Existing
dev installations must follow [Resetting development CI state](#resetting-development-ci-state).
Clearing rows alone does not update the old column layout.

Standalone users
also need old-resource cleanup followed by a fresh journal because scope hashes
now include Private eligibility; their existing Public environment setting retains
its meaning and Private remains allowed. No cleanup across a discarded journal is
promised. Deployment and dev data reset remain operator actions.

### Resetting development CI state

1. Use the old version to finish worker and GitHub runner cleanup, then stop all
   hosted API replicas and standalone Listeners that write the state being reset.
2. For hosted state, use the API's configured database and schema to recreate only
   the CI tables and remove their exact entries from TypeORM's `migrations` table:

   ```sql
   BEGIN;
   DROP TABLE IF EXISTS ci_connect_attempt;
   DROP TABLE IF EXISTS ci_installation_binding;
   DROP TABLE IF EXISTS ci_listener_state;
   DELETE FROM migrations WHERE name IN (
     'AddCiConnect1793664000000',
     'AddCiListenerState1793700000000',
     'AddCiWebConnect1793786400000',
     'AddCiAccountSelection1793894400000',
     'AddCiWebTarget1794000000000'
   );
   COMMIT;
   ```

3. Before starting the new API, run the complete
   [pre-deploy migration set](src/migrations/README.md#migration-scripts) with the same `DB_*` settings.
   The five entries above restore the connection tables, Listener journal, web OAuth
   fields, account-selection state and web target, respectively.
   Other tables and migration records remain intact; retained CI history would
   incorrectly make these migrations appear already applied.
   Match exact names, since unrelated migrations can share a timestamp.
4. For standalone state, move the cleaned old `CI_STATE_DIR` aside and start with
   an empty private state directory; PostgreSQL reset steps do not apply to SQLite.
5. Restart the configured hosts and reconnect the GitHub installations.

## Retired cloud operations

The removal release deletes these operations (paths relative to the hosted API base):

| Removed operation                                                            | Supported path or behavior                                                                                  |
| ---------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------- |
| `POST /users/{id}/regenerate-key-pair`                                       | SSH gateway keys have no consumer; account creation no longer generates them                                |
| `GET /box/{id}/telemetry/logs`, `traces`, `traces/{traceId}`, `metrics`      | Dashboard queries the independent Analytics API                                                             |
| `GET /object-storage/push-access`                                            | Runner archives use infrastructure credentials; managed volumes retain their own S3 provisioning            |
| `GET /box`                                                                   | Use `/box/paginated` or portable `/v1` listing                                                              |
| `PUT /box/{id}/labels`                                                       | No replacement mutation; stored labels and label filters remain                                             |
| `POST /box/{id}/autostop/{interval}`, `POST /box/{id}/autodelete/{interval}` | Set `auto_stop` and `auto_delete` in seconds when creating a Box through `/v1`; dynamic updates are retired |
| `GET /volumes/by-name/{name}`                                                | Look up volumes by ID; managed-volume selectors still accept names                                          |

Removed operations return 404 and are absent from regenerated TypeScript and Go cloud clients.
External consumers must stop calling them before this release; absence of repository callers does not establish absence of external use.
Existing Boxes retain their stored lifecycle intervals and background enforcement. New Boxes accept `auto_stop` and `auto_delete` in seconds at creation; there is no API to change these intervals after creation.
Dashboard owns its normalized telemetry display types, independently of the removed cloud schemas.

The nullable physical `user.keyPair` column remains for older API instances and rollback; the current entity no longer maps it.
No user-key data migration runs in this release. `User.publicKeys` and historical audit action identifiers remain unchanged.

## Organization cancellation feedback

The Console uses `PUT /api/organizations/:organizationId/cancellation-feedback` after confirming cancellation through the existing billing API. The endpoint accepts `{ "reasons": ["other"], "intent": null, "note": "My project ended" }` and returns 204 only after updating the organization's nullable `cancellationFeedback` JSONB field.

Reasons are stable IDs; intent is optional, and custom text is limited to 1,000 characters and requires `other`. Unknown fields and empty answers are rejected. The server supplies `submittedBy` and `submittedAt` and stores the last accepted write, replacing the previous object.

JWT authentication, organization access and a current OWNER membership are required, including for administrator accounts. API keys cannot submit feedback. Ordinary entity queries omit the field (`select: false`), and OrganizationDto does not expose it.

Feedback is not a cancellation receipt or subscription history. Writing it never changes a subscription, and a save failure must not reverse a completed cancellation. Authorized database operators can inspect the field using existing restricted database access.

Deploy the additive pre-deploy migration and API before the updated Console. Billing requires no deployment for this feature. Reverting the schema migration drops saved feedback, so retain the column during an application rollback if data must be preserved.

Run `make test:apps:api TEST_FILES=cancellation-feedback` with `CANCELLATION_TEST_DATABASE_URL` pointing at a disposable loopback PostgreSQL database. The integration suite creates an isolated schema and exercises real JWT verification, organization guards, validation and latest-value replacement. It verifies independent reads and persistence after restarting the API and its database connection.

## Create and exec timing metrics

The API records millisecond OpenTelemetry histograms for Box creation and exec request lifecycles, creation orchestration, startup waits, job dispatch and completion, notifications, Commerce, audit writes, and the external services used by image, volume and secret handling. Durations use a monotonic clock. These metrics use the existing OTLP exporter and 30-second metric reader; no additional collector or ClickHouse configuration is required. Successful operations do not emit additional logs, and existing logs are unchanged.

| Area                            | Histogram names                                                                                                                                                                                                                                 |
| ------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| HTTP interfaces                 | `box_create_http_duration`, `box_exec_http_duration`                                                                                                                                                                                            |
| Create orchestration            | `box_service_create_duration`, `box_persist_available_runner_duration`, `box_runner_select_duration`, `box_created_event_duration`, `box_start_action_duration`, `box_runner_create_dispatch_duration`                                          |
| Exec proxy and readiness        | `box_runner_proxy_setup_duration`, `box_lookup_duration`, `box_activity_update_duration`, `box_auto_resume_duration`, `box_auto_resume_start_duration`, `box_proxy_start_duration`, `box_runner_lookup_duration`                                |
| Runner HTTP upstream            | `box_runner_proxy_connect_duration`, `box_runner_proxy_ttfb_duration`, `box_runner_proxy_upstream_duration`                                                                                                                                     |
| WebSocket attach                | `box_exec_ws_auth_duration`, `box_exec_ws_lookup_duration`, `box_exec_ws_connect_duration`, `box_exec_ws_handshake_duration`                                                                                                                    |
| Startup wait                    | `box_state_wait_duration`, `box_state_subscription_duration`, `box_state_wait_dto_duration`                                                                                                                                                     |
| Job dispatch and completion     | `box_job_create_duration`, `box_job_notify_duration`, `box_job_status_update_duration`, `box_create_job_completion_duration`, `box_create_job_completion_update_duration`                                                                       |
| State notification              | `box_state_notification_duration`, `box_state_notification_dto_duration`, `box_state_notification_publish_duration`                                                                                                                             |
| Commerce and audit              | `commerce_box_limit_resolve_duration`, `commerce_box_limit_cache_read_duration`, `commerce_box_limit_fetch_duration`, `audit_create_duration`, `audit_update_duration`, `audit_pending_lease_duration`, `audit_pending_lease_complete_duration` |
| Secret and Filestore boundaries | `secret_store_transfer_duration`, `secret_store_auth_duration`, `secret_store_http_duration`, `secret_credential_issue_duration`, `filestore_lookup_duration`                                                                                   |
| Image and volume resolution     | `image_admission_duration`, `image_resolve_duration`, `image_curated_pin_duration`, `volume_validate_duration`                                                                                                                                  |

The histogram labels are the existing decorator's `component`, `method`, and `status` (`success`, `error`, or `timeout` where supported); Box, job, organization, and secret values are not metric labels. Most methods also emit a same-named OpenTelemetry span without the `_duration` suffix. `BoxManager.handleBoxCreatedEvent` and `BoxStartAction.run` retain their existing spans and add only these histograms.

Timing boundaries matter:

- `box.create_http` covers the create controller handler. Middleware and guards remain covered by the existing HTTP/Nest spans; `box.service_create`, persistence, and runner selection are nested below it.
- `box.exec.http` starts when a POST exec enters the controller and ends when the runner response finishes, closes, errors, or rejects during setup. For async exec this measures execution acceptance, not process completion; the runner's `box.exec.wait` span measures the process lifetime. For `sync=true`, the same API span remains open until the runner returns the completed execution and its response finishes. The Runner's `box.exec.sync` span measures `Cmd.Exec` (native submission/spawn, waiting and bounded output as one boundary), and `box.exec.sync_response` separately measures the successful response write; neither async ExecManager span is synthesized for sync requests. `box.runner_proxy_setup` measures only forwarding setup and is nested below the API span. Finish/close/event duplication records only once.
- Ordinary exec activity updates are asynchronous and have no separate custom timer; their Redis operations remain visible through automatic instrumentation. `box_activity_update_duration` is retained only for preview-open observation. `box.auto_resume` starts after the STARTED-snapshot fast path, so only an actual resume receives that span and histogram.
- `box.runner_proxy_ttfb` starts at `http-proxy-middleware`'s `proxyReq` event and ends at `proxyRes`. `box.runner_proxy_upstream` starts at the same event and ends at the upstream response's `end`, early `close`, request/response `error`, or `timeout`. `box.runner_proxy_connect` is its child and ends at connection establishment or reuse. These are direct upstream measurements, not estimates derived from `box.runner_proxy_setup`. Their histogram status is `success`, `error`, or `timeout`.
- `box.exec.ws` covers the actual Node `upgrade` path through client socket close/error. Its `box.exec.ws_auth` and `box.exec.ws_lookup` children measure authentication and box/runner resolution (including auto-resume). `box.exec.ws_handshake` starts with the upstream upgrade and ends after the API writes the 101 response to the client socket, or at terminal failure: `http-proxy` emits `open` only after that write, and the attach-mux `handleUpgrade` path follows the same boundary. `box.exec.ws_connect` is the handshake's child and ends when the upstream connection is ready or reused. These paths do not pass through the Nest controller. The Runner's `box.exec.ws_resolve` and `box.exec.ws_accept` spans separate execution resolution/adoption from its Upgrade response. The root `box.exec.ws` span has no histogram: it remains open for the attach connection and its end is not the 101 event. Do not subtract the client's dial→101 duration from this root span or from a Cloud Run WebSocket request envelope that ends at connection close; those measurements have different end boundaries.
- HTTP `proxyReq` and WS `proxyReqWs` inject W3C `traceparent` from their captured operation contexts. Event callbacks retain those contexts explicitly instead of depending on a later `context.active()`. Span attributes include `box_id` and `execution_id` where known; these identifiers never become histogram labels. No output/data frame creates a span, metric, or additional log.
- `box.state_wait_dto` remains a child of `box.state_wait` when a Redis message or timeout invokes the waiter callback.
- `audit_pending_lease_complete_duration` includes an in-flight renewal wait and the terminal audit write.
- `box_job_status_update_duration` ends after the status update schedules asynchronous completion handling; use the completion histograms for that later work. A batched terminal status flush restores each updated Job's saved W3C `traceContext` around its own completion handler, so Jobs for different Boxes do not share the flush callback's trace. A missing or invalid saved context starts an independent root; batching still uses one conditional PostgreSQL update and retains the existing per-Job error handling.
- `box_state_notification_publish_duration` records when the Redis publish Promise settles, although the notification handler does not await it.
- `secret_store_auth_duration` applies only to Google identity acquisition, not a configured development token. Secret Server spans retain operation status but suppress raw exception messages and stack traces.
- `filestore_lookup_duration` covers the actual Filestore lookup, rather than a cache hit.
- `secret_credential_issue_duration` records one issuance once, including when the public method opens its own transaction.

Create entry tracing also covers `auth.api_key_validate`, `auth.organization_access`, `audit.request_prepare`, warm-pool work, `box.repository_insert`, Region lookup, organization nested-virtualization lookup, and Commerce resource-limit resolution. `DatabaseTelemetry` exposes PostgreSQL pool counts as `db_pool_connections_total`, `db_pool_connections_idle`, and `db_pool_requests_waiting`, plus `db_pool_connection_wait_duration` for pool acquisition. TypeORM query-cache reads use `typeorm.query_cache_read` and report `hit`, `miss`, or `stale`; these metrics observe the existing main-branch storage behavior without changing transaction or insert boundaries.

With `OTEL_ENABLED=true`, the API starts its SDK before importing Nest and creates one HTTP `SERVER` root before body parsing. It extracts Cloud Trace and W3C context, suppresses duplicate automatic incoming/framework spans, and records the standard `http.server.request.duration` histogram in seconds. Pre-header disconnects omit the response status, 4xx responses leave the server span status unset, and 5xx responses record `error.type`. `db.transaction` spans include TypeORM commit or rollback. Redis spans retain only the command name in `db.statement` and classify cache, state-notification, quota/admission, cleanup, and other operations without exporting keys, arguments, or values. Outbound HTTP instrumentation suppresses only ticketed attach upgrades, so single-use MCP attach tickets are not exported; other outbound requests remain traced. WebSocket attach upgrades start a separate `SERVER` root because they bypass HTTP middleware. See [the request telemetry investigation](../../docs/contributing/investigations/2026-12-02-api-request-telemetry.md).

Run `make test:apps:api TEST_FILES='create-box-instrumentation|api-timing-traces|proxy-telemetry|boxlite-proxy.controller|boxlite-ws-proxy.service|database-telemetry|cache-metrics|api-request-telemetry|tracing-startup'` to verify the real in-memory OpenTelemetry histogram contracts, including asynchronous publish, transaction recursion, create/exec parentage, response completion, upstream connection/TTFB/error/timeout, WebSocket denial/handshake/socket termination, trace propagation, client disconnects, database pool/cache/transaction behavior, and HTTP request roots.

The Backoffice OpenAPI reader is intentionally restricted to `otel_logs`; the added spans and histograms do not become queryable through that account. Querying them requires Backoffice support and a separately approved least-privilege reader for `otel_traces` and `otel_metrics_histogram`. See [the ClickHouse access guide](../infra/docs/clickhouse.md#query-scope-for-latency-measurements). A `503` from `/v1/telemetry/query` is an external Backoffice capability/configuration issue, not something the API's OTLP exporter can enable.
