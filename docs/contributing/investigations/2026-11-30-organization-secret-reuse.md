**Status:** Implemented on the integration baseline. Hosted two-Box acceptance remains pending.

# Named organization secrets and Box-owned cleanup

A hosted client can save a credential once and reference its name in several Boxes. A value supplied during Box creation belongs to that Box until permanent destruction.

## Behavior before this change

The hosted API transfers inline values before inserting the Box. If the insert fails or the API exits after transfer, the Secret Server may retain the encrypted records without an owner in the API database. A timeout also leaves the remote commit outcome unknown. See [Box creation](https://github.com/boxlite-ai/boxlite/blob/fa986d2737731da0e143ce988a78b799c101d862/apps/api/src/box/services/box.service.ts) and the [inline transfer design](https://github.com/boxlite-ai/boxlite/issues/2736).

The [Secret Server schema](https://github.com/boxlite-ai/boxlite/blob/fa986d2737731da0e143ce988a78b799c101d862/apps/secret-server/internal/database/migrations/00001_initial.sql) already defines organization ownership, immutable policies and a per-organization unique index. The [credential issuer](https://github.com/boxlite-ai/boxlite/blob/fa986d2737731da0e143ce988a78b799c101d862/apps/api/src/box/services/secret-credential.service.ts) already binds an explicit set of IDs to a Box, its organization and its assigned Runner.

## Choosing how Boxes share a credential

Box A and Box B must use one organization-owned value. Removing A must preserve B’s access, and neither Box should receive plaintext in its environment.

| Method | Projects or existing behavior | Trade-off | Decision |
| --- | --- | --- | --- |
| Keep inline creation only | [BoxLite inline transfer](https://github.com/boxlite-ai/boxlite/issues/2736) | Callers must resubmit the value for each Box. Each transfer produces a separate Box-owned record. | Retain for private credentials. It cannot implement a shared name. |
| Copy a shared value for each consumer | The [CSI driver’s optional sync](https://secrets-store-csi-driver.sigs.k8s.io/topics/sync-as-kubernetes-secret) materializes a Kubernetes Secret. | An analogous per-Box copy would add ciphertext, writes and cleanup for each consumer. | Reject per-Box copies. |
| Resolve an external name at each start | The [CSI driver](https://secrets-store-csi-driver.sigs.k8s.io/concepts.html#secretproviderclass) uses a namespace-scoped provider configuration at mount time. ECS can fetch the [current secret version](https://docs.aws.amazon.com/AmazonECS/latest/developerguide/secrets-envvar-secrets-manager.html). | Startup must handle changes in what the name selects. The guest-visible volume or environment also conflicts with proxy-only use. | Adapt name scoping. Keep the resolved identity across restarts. |
| Resolve once and grant the stored ID | ECS can select a [specific secret version](https://docs.aws.amazon.com/AmazonECS/latest/developerguide/secrets-envvar-secrets-manager.html). BoxLite’s [fetch service](https://github.com/boxlite-ai/boxlite/blob/d9015c980be210c4784e0289db036635ff15dc8c/apps/secret-server/internal/fetch/handler.go#L118-L146) already checks tenant and ownership for every granted ID. | Admission requires one metadata lookup. Subsequent grants reuse the saved IDs and the deployed policy model. | **Pick.** Share one encrypted row and keep the value behind Runner authentication and the host proxy. |

## Creating and using a shared credential

1. An authorized caller sends `POST /api/v1/secrets` with a name, value, hosts, headers and optional placeholder. Derive the organization and creator from the authenticated context. Add a dedicated organization write permission for provisioning shared credentials. Apply the existing suspension checks and enforce scope for restricted API keys.
2. The API calls the authenticated write role at `POST /internal/v1/organizations/{org_id}/secrets`. Reuse the inline write validator, placeholder default and single-value encryption. Insert one row with organization scope and a null Box ID. Return 201 with ID and name. A normalized-name conflict in that organization returns 409.
3. In a Box create request, each array element is either a complete inline secret or an object containing only a secret name. Reject ambiguous objects, client-selected IDs and per-reference policy overrides. Resolve references with one authenticated `POST /internal/v1/organizations/{org_id}/secrets/resolve`. Select only IDs, names and injection policy for active organization rows. A missing, disabled or foreign name produces the same failure for the whole batch.
4. Validate the combined policy before writing inline values. Check the aggregate count, normalized names and case-insensitive host/header collisions across both variants. Persist the canonical name, ID and policy for each entry in request order. Named references require the hosted secret store. The existing inline feature flag and local SDK inline behavior retain their defaults.
5. The API issues a grant for the stored IDs. The Runner authenticates to the existing fetch endpoint. The fetch service validates the single-use credential and every row's ownership before decryption. A subsequent create job that needs credentials obtains a new grant for the original IDs. Guest processes use placeholders, and the host proxy applies the configured policy.

For example, save an organization secret named `openai`. Create Box A with an inline service credential and `{"secret":"openai"}` in the same array. Create Box B with just the reference. Each Box has its own credential grant. A Box creator can use the shared credential only through its saved routing policy.

```mermaid
sequenceDiagram
    participant C as SDK
    participant A as Hosted API
    participant S as Secret Server
    participant R as Assigned Runner
    C->>A: Create Box with inline entry and name
    A->>S: Resolve name in caller organization
    S-->>A: ID, canonical name and injection policy
    A->>S: Store inline entry under Box ID
    S-->>A: Inline ID
    A->>R: CREATE_BOX with one-use credential
    R->>S: Fetch with identity and credential
    S->>A: Redeem credential for assigned Runner
    A-->>S: Organization, Box and authorized IDs
    S-->>R: Values and policies for this grant
```

Use a distinct reference representation at the SDK boundary, preserving existing inline constructors and serialization. Capture requests from public remote SDK entry points for omitted, inline, named and mixed inputs. Local backends must reject a hosted reference before starting a Box. Dynamic attachment, rotation and name resolution on restart are outside this contract.

## Cleanup ownership and recovery

Before the first inline transfer, durably insert a creation intent keyed by organization and server-assigned Box ID, containing no value. The active creator locks that row, checks it is still pending, transfers the values and finalizes the intent in the same API transaction that inserts the Box. Reuse the transaction that enforces creation limits and runs the persistence callback. Bound the remote call and lock hold time. A rollback leaves the pre-existing intent visible to recovery.

A worker claims abandoned intents using row locks and skips locked rows. Recheck eligibility in the transaction that changes the intent to cleanup pending. If recovery claims an abandoned intent first, a resumed creator must fail before writing or publishing the Box. A retry that legitimately owns a pending attempt retains it. Age alone cannot authorize deletion. Once a Box exists, enqueue cleanup in the same transaction that records confirmed destruction, including automatic destruction. Also enqueue when the API permanently deletes the Box row, including the seven-day sweep of stale destruction errors. A retained error row keeps its secrets. Keep ownership through stop, restart, logical delete and recoverable errors.

`DELETE /internal/v1/boxes/{box_id}/secrets` accepts the trusted API's organization context. In a single transaction take the Box write lock, record a durable retirement marker for that organization and Box, and delete rows matching organization, Box and Box scope. Under the same lock, inline writes must check the marker before inserting. This prevents a delayed POST from recreating records after an apparently successful DELETE. Return 204 on repeated cleanup. Organization records never qualify. The worker acknowledges cleanup and clears the destroyed Box's references only after success. Persist retry scheduling with capped backoff so an API or Secret Server restart can resume delivery.

For records created before intent tracking, drain old writers before enabling orphan reconciliation. Page over distinct organization/Box owners of Box-scoped rows using an authenticated internal scan. Recheck authoritative API Box and intent state at claim time and skip every live or recoverable owner. Reconcile already-destroyed owners through the same cleanup worker. An unavailable database leaves the candidate pending. The rollout must also prevent reuse of retired Box IDs.

### Concurrent creation and cleanup

The API database decides which attempt may publish the Box. The Secret Server database serializes retirement with writes for the same Box.

```mermaid
sequenceDiagram
    participant C as Creator
    participant D as API database
    participant W as Cleanup worker
    participant S as Secret Server
    C->>D: Commit intent for organization and Box
    C->>D: Lock pending intent in Box insertion transaction
    C->>S: Send inline write
    W->>D: Try to claim abandoned intent, skip locked row
    alt Creator commits
        C->>D: Insert Box and finalize intent atomically
        W->>D: Recheck ownership, preserve recoverable Box
        D->>D: On confirmed destruction, enqueue cleanup atomically
    else Creator rolls back or dies
        D->>D: Release row lock, keep committed intent
        W->>D: Recheck eligibility and claim abandoned intent
        C->>D: A resumed creator observes lost ownership and stops
    end
    W->>S: DELETE using trusted organization and Box
    S->>S: Lock Box, record retirement and delete private rows, commit
    opt Earlier POST reaches store after retirement
        S->>S: Lock Box, observe retirement, reject insertion
    end
    alt Worker receives 204
        W->>D: Acknowledge cleanup and clear destroyed Box references
    else Response lost or service unavailable
        W->>D: Retain pending task and schedule retry
    end
```

| Method | Relevant precedent | Decision |
| --- | --- | --- |
| Synchronous cleanup in the create error handler | Existing transfer before Box insertion | A process exit can skip the handler and a late POST can follow deletion. |
| Durable cleanup intent and idempotent delivery | [Transactional outbox](https://microservices.io/patterns/data/transactional-outbox.html), [Kubernetes finalizers](https://kubernetes.io/docs/concepts/overview/working-with-objects/finalizers/) | Persist eligibility with the lifecycle transition so retries survive crashes. |
| Serialize writes and retirement | [Box write store](https://github.com/boxlite-ai/boxlite/pull/3103), [PostgreSQL advisory locks](https://www.postgresql.org/docs/current/explicit-locking.html#ADVISORY-LOCKS) | Reuse the existing per-Box transaction lock. Persist retirement because a lock ends at commit. |

## Validation

| Boundary | Planned proof |
| --- | --- |
| Secret Server and PostgreSQL | Same-org normalized collisions return 409, different organizations can use the same name, unauthorized writes fail, metadata resolution excludes encrypted and plaintext value fields. |
| Public API and SDK | Verify actual request bodies and permissions for named and mixed inputs. A foreign name and a missing name have identical public responses. A failed mixed create publishes no Box or credential. |
| Cleanup and concurrency | Pause the transfer and race recovery, kill the creator after the remote commit, lose the DELETE response, retry after service recovery and deliver an old write after cleanup. Observe final rows from a second connection. |
| Existing owners | Stop, restart and failed destruction preserve both references. Exercise automatic and explicit destruction, an older orphan and cross-tenant or cross-Box cleanup attempts. |
| Two live Boxes | Use a controlled HTTPS upstream that returns only an authentication verdict. Verify both credentials on A and the shared credential on B. Check guest environment and output for placeholders and absence of values. Repeat after A restarts. Delete A, observe its private row disappear, and make a fresh authenticated request from B. |

The live test depends on the [inline writer](https://github.com/boxlite-ai/boxlite/pull/3103), [fetch service](https://github.com/boxlite-ai/boxlite/pull/3024) and [Runner fetch client](https://github.com/boxlite-ai/boxlite/pull/2747). The Runner and service must use the same fetch path. The service integration test exercises mixed grants and private retirement against PostgreSQL. The two-Box case also requires a deployment of this change with an attested Runner, two organizations and a working HTTPS preview.
