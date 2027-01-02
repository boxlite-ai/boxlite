# API

The NestJS control-plane service. See the
[hosted platform](../../docs/contributing/architecture/platform/README.md) for how it fits with
the other services and [service interfaces](../../docs/contributing/architecture/platform/api.md)
for its interfaces.

## Development runtime

API development and tests require Node.js 22.22+ within the 22.x line, or 24.10+,
as declared in [`../package.json`](../package.json). The database must be PostgreSQL
16 or later; startup reads `server_version_num` and refuses to serve on an older server.
Use Node.js 24 locally to match the production image:

```bash
nvm install 24
nvm use 24
corepack enable
```

The PostHog SDK sets the Node.js 22 minimum. The Jest adapter for disposable email uses
Node's native loader to exercise the published ESM package and its bundled domain list.
The API test configuration repeats the shared CI Listener aliases alongside that
dependency's type mapping because TypeScript replaces inherited `paths` as a whole.

### Test compilation

Jest compiles each API file on its own (`isolatedModules` in
[`tsconfig.spec.json`](tsconfig.spec.json)), so workers do not each type-check the
whole program. `make test:apps:api` therefore passes on code with type errors. Run
`make typecheck:apps:api` to check the API and its specs; `API Tests` does so in CI.

Compiling a file alone makes TypeScript add a run-time guard around every decorator
type it imports. [`test/jest-transformer.cjs`](test/jest-transformer.cjs) wraps
`ts-jest` and hides those guards from Istanbul, because Codecov would report each one
as a partly covered line. If a TypeScript upgrade changes the guard's text,
`src/jest-transformer.spec.ts` fails; update the pattern in the wrapper.

### Test fixtures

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

Routes marked `@CurrentOrganizationPermissions()`, including Box secret binding reads,
load the organization and any required membership with its assigned roles from the
database on every request.

Other routes can cache memberships for up to ten seconds.
Role updates and deletions invalidate affected memberships after commit.
If invalidation fails, cached routes can serve the previous permissions until expiry.

The loaded member list identifies which entries to invalidate. An update writes
only the role row. A delete removes the role's assignments directly, preserving
concurrent changes to other assignments.

Run `make test:apps:api TEST_FILES='organization-action.guard.spec|organization-role.authorization'`
with `DB_HOST=127.0.0.1`, `DB_PORT`, `DB_USERNAME`, `DB_DATABASE`, and any required
`DB_PASSWORD` for a disposable PostgreSQL database. The HTTP/storage suite creates
and drops a unique schema, requires a loopback database host, and skips without
`DB_HOST`. It exercises the production authorization guard and repository queries;
JWT identity setup, rate limiting, and Redis transport use test doubles.

### Permissions a member loses

A key keeps its own permissions, so it is deleted when its owner loses one of them. This happens when an owner of the
organization gives a member another role, edits a role, or deletes one.

For example, Ben and Cara both have the role Dev, and an owner removes `write:boxes` from it:

| Member | Other roles | Result |
| --- | --- | --- |
| Ben | None | Every API key of Ben's that holds `write:boxes` is deleted, even if it holds other permissions too |
| Cara | Ops, which has `write:boxes` | Cara's API keys stay |

When anyone loses `write:boxes`, the organization's [Box keys](#agent-model-relay) are deleted too.

- `PERMISSIONS_UNASSIGNED` carries the lost permissions of one member. Listeners delete keys in the transaction that changes
  the role, so a failure changes nothing. Caches clear after the commit, within the [limits below](#request-metadata-caches).
- Role edits and deletions in one organization wait for each other. Otherwise two at once could each count on the other role.
- **Limit:** a key can still be missed if a role is edited while its owner's roles change, or while the key is created.
- **Older keys:** keys that outlived a role edit made by an earlier API version stay. Delete them on the API Keys page.

## Organization suspension

Organization access caches organization records as JSON for 30 minutes in Redis,
with a 60-second process-local layer in front of it. The shared TTL is the bound
on how long a failed invalidation can keep a suspended or deleted organization
reachable, and the invalidation itself retries with backoff before reporting
failure. On cache reads,
`suspendedUntil` is restored to a `Date` so temporary suspensions are enforced until their
deadline on both cached and database reads. A null deadline keeps a suspension indefinite.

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
membership entries. A failed invalidation falls back to the TTL. Static
invalidation clears the shared Redis entry and the writing instance's local
entry; other replicas may serve a changed organization from their local layer
for up to 60 seconds, a window the author accepted because organization
metadata changes rarely and the next Redis read after expiry self-corrects.
Deleting a custom role
removes its assignments and the role in one transaction and invalidates the memberships
the assignment delete returned. The role delete is conditional on no assignment remaining,
and an assignment that lands meanwhile is rolled back and retried so it is removed and
reported as well: one committed between the two statements leaves the conditional at zero
rows, and one still uncommitted there trips the role's foreign key once it commits, because
the delete waits on its key share without re-evaluating the conditional. No role row lock
is taken, so a concurrent assignment cannot deadlock with it.

## Request metadata caches

API-key and resolved-user validation uses a shared Redis entry for three hours by default
(`API_KEY_VALIDATION_CACHE_TTL_SECONDS=10800`), capped to expire five seconds before
the API key itself. Cached expiry is checked again on every read. A successful
user lookup is stored with the key in the same validation entry, with a
60-second process-local principal layer in front of Redis; shared hits therefore
avoid both the API-key and User PostgreSQL reads, including after the independent
60-second user cache expires. The shared entry lives under `api-key:validation:v2:<hash>`;
reads consult only that versioned name, so entries of any other shape age out instead of
being read with the wrong one. Fills also write the previous release's flat key-only payload
under the unversioned `api-key:validation:<hash>` with the same TTL, in the same Lua call, so
replicas on the earlier release keep reading fresh data during a rolling upgrade. A role or
email change writes a 60-second `api-key:user-changed:<userId>` tombstone, then deletes the
user entry and both names of the affected keys' shared validation entries right after the
write commits: a request that read an entry before the commit meets the tombstone in the fill
guard and skips the refill, keeping its fresh database answer uncached, while no instance
invalidates its 60-second local principal layer, so every replica, including the one that
made the change, serves the previous entry until that layer expires. Revocations tombstone
the key under the unversioned `api-key:revoked:<hash>` and delete both validation names, so
a revocation on this release clears both replica generations at once; a revocation performed
by a replica on the earlier release cannot delete the versioned entry, which expires with
its own TTL, and the flat entries its racing refills recreate are never read here. Two
lifetimes bound how long a revoked key can keep authenticating on this release: the shared
entry's TTL (three hours by default; the first rollout runs at the reduced
`API_KEY_VALIDATION_CACHE_TTL_SECONDS` value and pre-existing entries keep the TTL they
were written with), and the 60-second local principal layer in front of it — a revocation
on another replica clears the shared entries but cannot evict a warm local principal, so
the worst case is the configured TTL plus one local window. Failed
shared invalidation falls back to the three-hour TTL. Legacy entries containing only an API
key remain readable and are upgraded after the next successful user lookup — an account link
relies on that: it deletes each moved key's entry, tombstones the moved user and reseeds the
keys with a short-lived key-only copy, so the next lookup serves the key immediately and
re-resolves the new owner instead of caching the old one for the full TTL.
Deleting an
organization removes its API keys in the deletion transaction, then sets a
seven-day organization-block marker and deletes their validation entries. Cache
fills check that marker atomically so an in-flight database read cannot restore a
deleted organization's key. Redis fill failures retain the existing behavior: a
key already validated by PostgreSQL can still authenticate.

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

Box creation reads the [organization VMM and nesting policies](../../docs/contributing/architecture/platform/api.md#native-vmm-rollout-by-organization)
together before checking warm-pool eligibility and again at dispatch. Within
one API process, concurrent requests for the same organization and stage share
one query until it completes.

Admission caches both flags for 60 seconds by default. Set `ENABLE_API_MODULE_CACHE=false`
to disable this cache and region caching. Dispatch always bypasses the admission
cache. Both stages still share concurrent reads when caching is disabled.

## Registration configuration

Turnstile registration protection is opt-in. Leave `TURNSTILE_SITEKEY` unset or
blank to run without the widget or Cloudflare credentials. New OIDC identities
create local users automatically only when both Turnstile and legal consent are disabled. A nonempty sitekey enables protection and then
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

### Registration consent

Set all four API environment variables to enable legal consent:
`LEGAL_TOS_VERSION`, `LEGAL_PRIVACY_VERSION`, `LEGAL_TOS_URL`, and
`LEGAL_PRIVACY_URL`. The URLs must be absolute HTTP(S) URLs without credentials.
Leave all four unset for deployments that do not require consent. When enabled,
`GET /api/config` publishes the versions and URLs in its optional `legal` field.

New OIDC users then submit `accepted: true`, `tosVersion`, and `privacyVersion`
to `POST /api/auth/register`. A missing or false acceptance returns
`400 consent_required`. A missing or stale version returns
`409 legal_version_mismatch`. Include `turnstileToken` when Turnstile is enabled.
The API creates the user, default organization and consent record in one
transaction and assigns the timestamp in PostgreSQL. Existing users do not
accept again. The registration record retains the identity that accepted the
terms, even when accounts are linked or unlinked. There is no backfill,
transfer of acceptance, or storage of document text. New API callers receive
`403 registration_required` with the configured console URL and a retry hint.
Automatic browser handoff in the CLI is separate work.

Apply the additive migration and deploy the API and consent-capable console
before setting these variables. Enforcement starts per instance when it
restarts. During that first rollout window, an instance still using the old
configuration can create a user without consent. After the rollout, check for
users created during the window with no record. To roll back enforcement, unset
all four settings and restart the API. Keep the
`registration_consent` table and its rows during an application rollback.
The migration's down operation drops the table and destroys the history.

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

## Agent accounts

A person connects ChatGPT or an API key, or selects a [named key](#named-keys-and-recovery) shared by an organization owner.
The routes exist while `AGENTS_CONSOLE_ENABLED=true`.

| Route under `/v1/{organizationId}` | Result |
| --- | --- |
| `GET /agent-accounts` | Available accounts and models by agent. Dashboard sessions also get named keys, `shared` and `can_manage` |
| `POST /agent-accounts/chatgpt/connect` | `{url}`, where the person signs in. With [one-time codes](#chatgpt-with-a-one-time-code), `{url, code}` |
| `POST /agent-accounts/chatgpt/complete` | Takes `code` and `state`. First registration requires the issued `client_id`. For a known client, send it if returned. A mismatch fails |
| `POST /agent-accounts/{provider}/connect`                                   | Takes `{key}`, and `fields` where [the provider needs them](#keys-for-other-providers). Tries the key, then saves it. For every provider but `chatgpt` |
| `POST /agent-accounts/{provider}/test`, `DELETE /agent-accounts/{provider}` | Test, and remove. `{revoked: false}` means OpenAI did not confirm the end of the session |

Connecting and removing need a person who is signed in to the Dashboard: an API key gets `403`.
No response or log contains a credential. For example, Ana's list shows `"status": "connected"`, and Ben's shows `"none"`.

| Setting | Use |
| --- | --- |
| `AGENT_ACCOUNT_ENCRYPTION_KEYS` | Comma-separated keys, each the base64 of 32 random bytes. The first encrypts, and all of them decrypt. Without one no account is available |
| `OPENAI_DEVICE_SIGN_IN` | `true` connects ChatGPT with a [one-time code](#chatgpt-with-a-one-time-code) instead of the browser flow. Off by default |
| `OPENAI_SIGN_IN_REDIRECT_URI` | This API's `/api/agent-accounts/chatgpt/callback`, for the browser flow |
| `OPENAI_SIGN_IN_CLIENT_ID` | The client ID OpenAI approved. Needed unless the redirect address is `http://127.0.0.1` with a port, such as `:3000` |
| `AGENT_ACCOUNT_TYPES` | Comma-separated types to offer besides `chatgpt` and `openai`, such as `openrouter,grok`. Disabled types show "Not available yet" except `codex-cli`, which stays hidden |
| `AGENT_ACCOUNT_PAIRS` | Extra [agent and provider combinations](#agent-rollout), disabled by default |
| `OPENAI_API_URL` | Where OpenAI keys are used, by default `https://api.openai.com/v1`. A ChatGPT token always goes to OpenAI |

- **ChatGPT plan:** it works only while the person is the organization's only member. Members share Boxes, and [OpenAI's terms](https://openai.com/policies/sign-in-with-chatgpt-terms/), section 3.1, forbid answering one person's requests with another's plan.
- [OpenAI requires approval for commercial plan usage](https://developers.openai.com/siwc/quickstart). Under the public terms, persistent sign-in storage must be local and under the user's control. Enable this connection only where the account store and runtime meet the applicable terms.
- **When someone joins:** the next use of the plan gets `409`, and the list shows `unavailable` with a `message`. The account stays, can be removed, and works again once the others have left. API keys are not affected.

### ChatGPT with a one-time code

`OPENAI_DEVICE_SIGN_IN=true` lets a person connect their ChatGPT plan without a client ID of your own. It follows
[Codex's device sign-in](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/login/src/device_code_auth.rs) and uses Codex's public client ID.

> OpenAI says this authentication ["has never been permitted for commercial or hosted services"](https://learn.chatgpt.com/docs/app-server#auth-endpoints). Decide whether to accept that before turning it on.

```text
Dashboard                 API                       OpenAI
connect ----------------> ask for a code ---------> code
person enters the code ---------------------------> approved
GET /agent-accounts ----> ask if approved --------> tokens, sealed in the API
```

- **Finishing:** the Dashboard's `GET /agent-accounts` completes the sign-in and writes the audit record. Requests with an API key never do.
- **Polling:** all API instances together ask OpenAI once per interval. A code works for 15 minutes, and a new one replaces it.
- **Failures:** the list carries `sign_in_error` until the person gets a new code.
- **Removal:** removing the account also cancels a pending code. If a sign-in is being finished at that moment, the API does not save it and ends its session.
- **Agents:** only Codex can use these accounts. The relay sends its requests to `chatgpt.com/backend-api/codex` and sets `ChatGPT-Account-ID` itself.
- **Renewal:** only a `401` or an ended session expires the account. Another refusal, such as Cloudflare's `403`, leaves it connected.
- **Codex updates:** change `CODEX_VERSION` in [`openai.client.ts`](src/agent-accounts/openai.client.ts) together with the [Runner's pinned program](../infra/mdeploy/runner-codex/codex.json). A test compares them.

To roll out, update every API instance first, then set the switch and redeploy. Before offering it to people, connect a
real plan, run Codex in two Boxes, let the token renew and remove the account.

To stop, unset the switch and redeploy. The relay then answers `403` for these accounts, and they stay listed with **Remove**.
An earlier API cannot decrypt them, so after a rollback the person has to connect again, and no token is sent anywhere.

### Keys for other providers

[`KEY_PROVIDERS`](src/agent-accounts/key-providers.ts) has one entry per provider, which accounts, relay and agent settings read.
A new provider is one entry there, one value in the database's check and one line in the Dashboard's catalog.

| Type | Formats | How a key is proven |
| --- | --- | --- |
| `openrouter` | Chat, Responses | `GET /key`, because the list of models is public |
| `ollama` | Chat, Responses, Messages | An empty Chat request, for the same reason |
| `anthropic` | Messages | The list of models |
| `opencode-go` | Chat, Responses, Messages | `GET /v1/usage`; `403` means no subscription |
| `grok` | Responses, Chat | `GET /api-key`; `400` means a wrong key |
| `muse` | Responses, Chat | The list of models |
| `aster` | Chat | An empty Chat request |
| `foundry`              | Responses, Messages       | The list of base models                               |
| `bedrock`              | Responses, Chat, Messages | The lists of inference profiles and foundation models |
| `openai-compatible`    | Chat or Responses           | An empty request in the selected format               |
| `anthropic-compatible` | Messages                  | An empty Messages request                             |

An empty request costs nothing: the provider refuses it for its content, but only after it accepted the key.

For example, Ana saves an OpenRouter key and picks `openai/gpt-6.3-astra`. OpenCode in her Box then runs
`openrouter/openai/gpt-6.3-astra`, and the relay adds her key to each request.

The following providers accept `fields` besides the key.

| Type                                        | Fields                                                                                             |
| ------------------------------------------- | -------------------------------------------------------------------------------------------------- |
| `foundry`                                   | `resource`, and the deployments in `deployments` or `claude`, because Azure does not list them     |
| `bedrock`                                   | `region`, and `accessKeyId` when the key is a secret access key. The relay then signs each request |
| `openai-compatible`, `anthropic-compatible` | `address`, and `models` when the server does not list them                                         |
| `ollama` | Optional public HTTPS `address` ending in `/v1`, and comma-separated `models`. Omit both for Ollama Cloud |

For `openai-compatible`, set `format` to `responses` for a Responses server. Omitting it selects Chat Completions.

Their addresses go through [`sendToProvider`](src/agent-accounts/provider-request.ts), for the key check, the list and the relay alike:

1. Only HTTPS is allowed.
2. The name is resolved once, and refused if any result is not public.
3. The connection goes to that result, so a later DNS change has no effect.
4. A redirect is an error.

For example, `https://models.example.com/v1` that resolves to `169.254.169.254` answers `400`, and nothing is sent.

- **Turn a type on** in `AGENT_ACCOUNT_TYPES` once an agent has done several turns with a real key.
- **Turning one off** keeps the saved accounts, but nothing can use them until it is on again.
- **Bedrock models:** AWS offers some, such as Nova and Llama, only in its own formats. The relay does not carry those, so [`BEDROCK_OWN_FORMAT`](src/agent-accounts/key-providers.ts) hides them.
- **Bedrock keys that expire:** AWS answers `403` both to those and to missing permissions, so the account stays connected and the agent shows AWS's message.
- **Rolling back:** an earlier API cannot decrypt these accounts, so it never sends their keys anywhere. Agents that use them get no replies until the next update.

### Agent rollout

Enable the account type and pair only after verifying them in your deployment.
For example, `AGENT_ACCOUNT_TYPES=foundry,bedrock` and `AGENT_ACCOUNT_PAIRS=codex:foundry,claude:bedrock`
allow two more combinations. The picker and launch service both use [the model map](src/agent-accounts/key-providers.ts).

| Program | Existing routes | Additional pairs to verify, written as `agent:provider` |
| --- | --- | --- |
| Codex | ChatGPT, OpenAI | `codex:foundry` for OpenAI deployments, `codex:openai-compatible` with Responses, `codex:ollama` |
| Claude Code | [Connected subscription](#managed-claude-subscriptions) with `claude-plan` or independent terminal login with `claude` | `claude:anthropic`, `claude:anthropic-compatible`, `claude:bedrock`, `claude:foundry`, `claude:ollama`. Messages models only |
| OpenCode | Enabled key providers, ChatGPT | `opencode:openai-compatible` with Responses, `opencode:ollama` for custom servers or models |
| Pi | None | `pi:opencode-go`, `pi:aster`, `pi:openrouter`, `pi:openai-compatible` with Responses, `pi:ollama` |
| Muse Code | None | `muse:muse` for an API key, or type `muse-plan` for sign-in |
| Gemini through Antigravity | None | Type `google` for sign-in. Verify personal and Google Cloud accounts separately |
| GitHub Copilot | None | Type `copilot` for sign-in |

For each pair, install the program in a fresh Box, choose a real model and have it edit a file.
Reopen the session, ask a follow-up about the edit, and verify the payer in the provider's usage history.
Repeat for each supported CPU architecture and sign-in mode.

[Grok Build keys](https://docs.grok.com/build/agents-window/security/api-keys) require a separate SDK integration.
Grok Build remains unavailable. The `grok` account serves inference through OpenCode.

### Named keys and recovery

In **Agent accounts**, save a personal key or, as an owner, an organization key. A selection overrides the
personal default, which takes precedence over the organization default. Check the payer before starting.

Members with Box access can spend through a running agent, including on a personal key. Keep personal
sign-ins in single-member organizations. OpenCode Go keys work in teams only as personal keys.

| Dashboard route under `/v1/{organizationId}` | Use |
| --- | --- |
| `POST /agent-keys` | Send `label`, `scope` (`personal` or `organization`), `provider`, `key`, optional `fields`, `is_default` and `allowed_models` (provider IDs). Returns `id`. Include the ID to reconnect the same account |
| `POST /agent-keys/{id}/test` | Refresh the provider's model list |
| `DELETE /agent-keys/{id}` | End every Box grant containing this key. To change the endpoint or model policy, remove the key and create a new one |
| `GET /agent-keys/boxes/{boxId}` | Read the payer, status, reported limits and any eligible next payer for a Box you started |
| `POST /agent-keys/boxes/{boxId}/switch` | Confirm the next payer for the whole Box with `{"revision":"…"}`. Only the winning confirmation returns 204 |

Pass the named key's `credential_id` to [agent starts](#agent-starts). Switching is off unless you
include `fallback_ids`, an ordered list of up to four additional API key IDs.

For each named key, look up `<agent>/<model>` in `fallback_ids_by_model` using the full model name,
such as `opencode/foundry/my-deployment`. The list shows key IDs and keeps endpoint addresses private.

- Each key must authorize the same agent, provider, model, format and endpoint.
- A missing entry means no fallback. ChatGPT, in-terminal sign-ins and OpenCode Go subscriptions cannot participate.

The relay checks the Box, membership, permissions, model and grant after receiving the request and
again before each retry. Revoking access stops subsequent authorizations. A request already dispatched
may finish and incur a charge.

A complete JSON `402` or `429` refusal with `error.code` equal to
`insufficient_quota`, `quota_exhausted` or `credits_exhausted` can advance one step.
For OpenAI, a `429` with [`credit_balance_exhausted`](https://developers.openai.com/api/docs/guides/error-codes/)
also qualifies. With switching off, the original refusal reaches the agent and the payer shows `quota`.
Simultaneous refusals on A each retry their own inference on B after rechecking access.
Throttles, spending caps, network errors and streams never trigger an automatic switch.

An OpenAI Responses stream can start with HTTP 200 and end in a failed turn.
The relay checks complete, uncompressed events up to 64 KiB for the four quota codes above.
It reads `code` or `error.code` on an `error` event and `response.error.code` on `response.failed`.
Even if both events arrive, the relay records quota once and forwards the original bytes without replay.
A new request with a successful `response.completed` can clear the warning. Headers alone cannot.

```text
Request 1   A refuses → advance A to B → authorize B → retry request 1
Request 2   A refuses → A changed     → authorize B → retry request 2
Late reply  A accepts earlier request → keep the newer refusal and its reset
Revocation  remove B  → grant deleted → deny further requests
```

#### Switch after a quota report

The signed-in launcher can wait for reset or choose **Switch and continue**.
Switching changes the payer for the whole Box without making a model request.
Check any partial edits before sending a new message in the same conversation.

For a started Box with a recorded quota refusal and an eligible next key, the read includes
`next.label`, `next.scope` and an opaque `next.revision`. Send only that revision to confirm.

After a lost reply or a 409, read the current payer again. A later refusal, a changed connection
or another switch invalidates the previous choice. A rejected key needs reconnection.

Switching, reconnection and removal lock keys before updating grants.
Launch, confirmation and default changes lock multiple keys in ID order, even when the launcher's payer order differs.
The relay still follows the launcher's order.

The conditional update checks the refusal version so two confirmations
cannot skip a key. The relay checks access again before spending.

```text
Time   Tab 1                       Tab 2                       Box
  1    Reads A → B                 Reads A → B                 A at quota
  2    Confirms B                  Confirms B                  A at quota
  3    Update wins, receives 204   Waits for the grant         B active
  4                                Stale update, receives 409  B active
  5    Sends a new message         Reads current payer B       Relay checks B
```

When B is the default and the launcher reconnects A as the new default, both operations need A and B.

| First lock holder | While the other operation waits | After commit |
| --- | --- | --- |
| Reconnection | Replaces A and changes the default | Confirmation sees the new generation and returns 409 |
| Confirmation | Advances the payer to B | Reconnecting A changes the default for future starts. B keeps paying for this Box |

Before rollback, stop new starts, drain Boxes using named keys and verify `agent_key_grant` is empty.
Keep `agent_key` and the encryption keys for re-upgrade.
Before rolling back sign-in support, follow the [personal Box procedure](#agents-with-their-own-sign-in).

### How an account is kept

- **Sign-in:** a sign-in works once, for 15 minutes, and only for the person who started it.
- Personal accounts retain the organization, user and provider encryption binding. Saves, renewals and key rotation add the personal scope and row ID inside the encrypted JSON. Named keys authenticate scope, owner, provider and row ID separately.
- **Renewal:** `credential()` locks the row, because each refresh token works once. If OpenAI's answer is lost, the account becomes `expired`.
- **Refusal:** after a `401` the token is renewed once. If the new one is refused too, the account becomes `expired`. A `403` is a policy or region limit, so the account stays.
- **Leaving:** a person who leaves the organization loses the account in the same transaction. A sign-in that was still running is not saved.
- **Linked sign-ins:** when one sign-in is linked into another, its accounts are deleted, because they are encrypted for the old user ID. The person connects again and starts new agents, while their BoxLite API keys keep working.
- **Audit:** connecting and removing an account are recorded as `create` and `delete` of an `agent_account`.

To replace the encryption key without asking anyone to connect again:

1. Set `AGENT_ACCOUNT_ENCRYPTION_KEYS=OLD,NEW` and deploy, so every API instance can read both.
2. Set it to `NEW,OLD` and deploy. An hourly job then encrypts the stored accounts with `NEW`.
3. Check both rotation jobs for `Sealed … accounts` and `Sealed … named agent keys`. Wait for a full cycle without another rewrite. Resolve any unreadable credentials before dropping a key.
4. Set it to `NEW` and deploy. An account whose key is gone has to be connected again.

To try it with a local model, set `OPENAI_API_URL=http://127.0.0.1:11434/v1` for Ollama and connect any key.

## Agent model relay

An agent in a Box calls its model through `/api/agent-model/v1`. The Box holds a random key, and only the
relay ever sees the real credential of the person who started the agent.

```
agent in Ana's Box --Box key--> relay --Ana's credential--> OpenAI
```

For example, Codex posts to `/api/agent-model/v1/responses` with `Authorization: Bearer blm_…`. The relay finds the
account behind the key, swaps the header and streams the reply back unchanged. An agent that speaks Anthropic's format
may send its key in `x-api-key` instead.

| Path | Accounts |
| --- | --- |
| `responses` | OpenAI's two, and every provider with this format |
| `models` | OpenAI's two. A named key returns only the model granted to its Box |
| `messages`, `chat/completions` | Every [provider with this format](#keys-for-other-providers) |

| Condition | Answer |
| --- | --- |
| Unknown key, stopped or deleted Box, the person left, or the organization is suspended | `401` |
| The account needs a new sign-in | `401`, asking to connect it |
| A ChatGPT plan in an organization with other members, or an account type that is turned off | `403` |
| More than eight requests at once from one Box, counted across API instances | `429` |
| A body over 32 MiB, or one that takes over 60 seconds to arrive | `413`, or a closed connection |
| One API instance holds 256 MiB of requests, or 64 MiB for this organization | `503` with `Retry-After` |

Any other path answers `404`, and so does one that the account's provider does not serve.

For a named key, the relay checks the model in the full request body.
It reserves space for the upload and a normalized copy until dispatch finishes.
The queue keeps only the completion state.

- **Up to 1 MiB:** read on the API's own thread, typically in under 20 ms.
- **Larger:** read one at a time in `model-request.worker.ts`. A 32 MiB body can take over a second. If the agent hangs up while waiting, its body is skipped.

Teammates can open the Box, so they can use the account through its agent, and could copy the key. These rules limit that:

- `AgentModelService.issueKey` ties a key to one person's account and replaces the Box's earlier key. Only its hash is stored.
- Removing the account deletes its keys, so connecting again does not bring a copied key back. An account that only expired keeps them.
- Asking to delete a Box ends its key at once.
- When anyone leaves the organization or [loses `write:boxes`](#permissions-a-member-loses), all its keys are deleted. Its agents get no more replies and have to be started again.
- An API version from before the relay does not delete keys. After rolling back to one, empty `agent_model_key` before updating again.

Named grants use `bkn_` Box keys and require uncompressed JSON. The body budget reserves space for
both the uploaded and normalized request. The relay forwards only the approved
model and records reported request counts and reset times for [recovery](#named-keys-and-recovery).

For provider-level accounts with `blm_` keys, the relay passes the body through unchanged.

- When OpenAI answers `401`, the relay asks OpenAI itself whether the credential still works. Only that answer renews or expires
  the account, so nothing an agent sends can disconnect the person's other agents.
- Headers that choose an organization or project are not passed on.
- A request is held in memory until OpenAI starts to answer, because it may have to be sent twice.
- A streaming reply counts as Box activity every 50 seconds, so a working Box is not auto-stopped.
- Logs name the Box, route, status, size and time, never the content or a credential.

## Agent starts

`POST /v1/{org}/agent-starts` makes a Box with an agent at work in it and answers `202` with an
`id`. `GET /v1/{org}/agent-starts/{id}` reports progress, and only the person who started it can read it.

```json
{
  "task": "Fix the build",
  "agent": "codex",
  "account": "openai",
  "model": "gpt-6",
  "repository": "octocat/Hello-World"
}
```

The job moves through `box`, `install`, `repository`, `agent` and `done`. It calls the public Box and agent routes as that
person through `McpDispatcher`, so quotas, billing, permissions and audit apply.

Who can do what:

- **Sharing:** members share the Box, like every other one. `GET /v1/{org}/agents` names the account only to the person who started the agent.
- **Lost key:** `key_revoked` in that list is `true` once the Box's [key](#agent-model-relay) is deleted. The agent then has to be started again, even if the account is connected again.
- **API keys:** they cannot start an agent, because that would spend the person's connected account.
- **Repository settings:** OpenCode ignores a repository's own settings and plugins, which could send the Box's key elsewhere. It still reads its `AGENTS.md`.
- Managed sessions stop after 30 minutes without activity. A message wakes them. Terminal sessions use the eight-hour idle window below.
- **Analytics:** the job's calls have `client.source` `dashboard`, not `mcp`.

#### Repeated shell calls in Anthropic-compatible Messages

New OpenCode Boxes using an `anthropic-compatible` account or named key run a shell command at most once per uninterrupted
assistant reply. A managed plugin compares the exact command, supplied working directory, background mode and effective timeout.
Each repeated call gets its own tool error, even if the first call is still running or fails.

For example, `printf X >> marker`, `pwd`, then the same append in one reply adds one `X`.
This applies to reads too. To repeat a command intentionally, use a loop or ask again in a later reply.

The plugin keeps its reservations in memory. If OpenCode restarts during a reply, recovery can repeat an interrupted command.

#### Models of a running agent

The agent page can switch the model between turns. [`BoxModels`](src/agent-model/box-models.service.ts) decides what it may choose:

- **At the start:** the settings of an OpenCode agent list every model of the account, each with the request format it needs. OpenCode already knows OpenAI's own models. A named key lists its one model.
- **Reading the list:** the API asks the account and the agent, and offers what both know. Codex also runs models that it does not list; those come without effort levels.
- **Named keys:** a message that names another model than the key's gets `409`, and the Runner never sees it. Neither does it see a message that is not sent as `application/json`, which gets `400`.
- **Account unreadable:** the read fails, and the page then shows no picker.
- **OpenCode agents started earlier** have only their first model in their settings. When the account's other models are missing there, the page shows no picker.

#### Failed and repeated starts

- **Failure:** the response carries `error`, and the job then deletes its Box. The Box can still exist for a moment after `error` appears, so a test must wait for the deletion.
- **Interruption:** the row is refreshed every 15 seconds. After two minutes of silence, `cleanUp` ends the start.
- **Retries:** a client that lost the answer repeats its [`Idempotency-Key`](#request-idempotency-and-replay) and gets the same `id`.
- **Late Boxes:** the Box name is saved before the Box exists, so `cleanUp` also deletes one that appears afterwards. Once its ID is known, only that Box is deleted.
- **Retention:** rows are deleted after a day. The row of a failed start stays until its Box can be deleted.

| Setting                        | Use                                                                              |
| ------------------------------ | -------------------------------------------------------------------------------- |
| `AGENTS_CONSOLE_ENABLED`       | Turns on the agent routes, starts and the relay                                  |
| `AGENT_ACCOUNT_ENCRYPTION_KEYS` | Encrypts [agent accounts](#agent-accounts)                                      |
| `AGENT_MODEL_URL`              | The relay's address as a Box reaches it, ending in `/api/agent-model/v1`         |

Keyed starts need `AGENT_MODEL_URL`. The Box image supplies OpenCode and Codex.
For terminal launches, the API installs the pinned program, clones the selected public repository and opens a persistent
terminal with `agent_id` set to `terminal`. Managed Claude subscriptions use a `claude_` conversation ID.

Reopening attaches to the same session without repeating the initial task.
If you leave the setup screens of Claude Code, Muse Code or GitHub Copilot before it receives the task, reopening gives it the task again.
Claude Code and Muse Code can ask for onboarding or workspace trust when the interactive session opens.

With a key, Claude Code starts the first task in Manual mode. A successful start means the terminal opened.
Open it to approve edits and check the result of the task.

### Managed Claude subscriptions

With `claude-plan` in `AGENT_ACCOUNT_TYPES`, the Dashboard can connect a personal or shared subscription and start Claude Code in chat.
The independent `claude` setting only controls [in-terminal sign-in](#agents-with-their-own-sign-in).

Enable this flow only under [Anthropic approval for the integration](https://code.claude.com/docs/en/agent-sdk/overview#get-started).
Use the same account encryption keys on all API replicas. Apply the [subscription migration](../../docs/contributing/architecture/platform/schema.md#agent_key-and-agent_key_grant) and deploy compatible Runners first.

1. In **Agent accounts**, connect a Claude subscription. Pick a name and scope. An organization owner can share a connection or require personal subscriptions.
2. Approve in the browser and return the code to the dialog. Alternatively, import a token from `claude setup-token`.
3. Choose **Claude Code**, a connection and a model. A teammate who uses this workspace spends the same subscription. The Box receives only a revocable grant.

```text
Dashboard → POST /v1/{org}/agent-starts → Claude Code in the Box
                                            ↓
                           model relay checks the grant → Anthropic
```

For example, use the connection ID and a model returned by `GET /v1/{org}/agent-accounts`.

```json
{
  "agent": "claude",
  "account": "claude-plan",
  "credential_id": "b24ff017-3554-418c-8c35-487fdc38cadb",
  "model": "claude-sonnet-4-6",
  "task": "Explain the build"
}
```

Sign-in holds an NDJSON stream open while the CLI waits up to five minutes for the code.
The API cancels sign-in when it sees a disconnect. A proxy can keep the request open after the browser loses the stream.
In that case, the Dashboard posts the same connection details and `attempt_id` to `/claude-plan/attempt`
with `action: "check"` to see whether the CLI is still waiting. Closing the dialog sends `action: "cancel"`.
Neither action extends the deadline or affects a submitted code. Another replica can complete the same attempt through Redis.
Only the same user in the same organization can complete the attempt, once.
The label, scope, replacement ID and `keep_chats` choice must match on `/connect` and `/complete`.
Browser sign-in runs the pinned `claude auth login --claudeai` in a private, temporary home.
Its access token, single-use refresh token, scopes and expiry stay encrypted at the API.
Connections with `auto_renew` refresh within five minutes of access-token expiry or on a rejected model request.
Replicas lock that connection during the exchange. A concurrent request reuses the saved result.
A 401 before output permits one replay against the same connection. A refused refresh grant requires sign-in.
An explicit HTTP 429 or 5xx during renewal gets one retry within 15 seconds.
Persistent errors and ambiguous CLI failures preserve the connection and stop that request.
Imported setup tokens have no refresh grant or known expiry. Renew them by signing in again.

Removing a connection ends access for every Box that selected it, including as a fallback.
Replacing it does the same unless the owner supplies its `id` and `keep_chats: true`.
This lets existing Boxes and teammates spend the new subscription across the original scope.
The token does not identify its subscriber to BoxLite. Check the account before granting access.
Files and transcripts stay in the Box in either case.

Under `/v1/{org}/agent-accounts/claude-plan`, post the complete ordered `ids` for one scope
to `/order`. An owner can post either `personal_only` or `automatic_fallback` to `/policy`.
Requiring personal plans revokes every grant that includes a shared plan in that organization.
Turning off automatic fallback stops switching and automatic waits for existing grants too.

Each Claude grant permits one model and up to four additional plans. The relay switches plans only on a complete
HTTP 429 rate-limit error that identifies a rejected five-hour or seven-day subscription window.
It skips exhausted plans across Boxes until reset, or for an hour if the reset is unknown.
Usage percentages and generic throttles alone never change the payer.
When every eligible plan is limited and no agent takes over, Claude Code can wait for the earliest known reset for up to seven days.
The Box keeps running and can incur charges. Stop the turn or send another message to cancel the wait.

For a browser connection the scheduler claims a usage read every five minutes across replicas.
The owner can also post `{"id":"<connection UUID>"}` to `/v1/{org}/agent-accounts/claude-plan/usage`.
Within two minutes of a reading or attempt, the API returns 204 without requesting another reading.
Refresh the account list after a 204. Imported tokens report usage only through model requests.
Agent accounts and chat keep the last successful reading for an hour after a failed check.
`usage_at` dates the reading. Each reported window has a utilization fraction and an optional reset time.
An absent reading means usage is unknown. A new reading showing room in the exhausted window clears its hold.

#### Continue on another agent

Add an optional `fallback_agent` to the Claude start request. For example, with an available ChatGPT model
in a one-member organization, use `{"agent":"codex","account":"chatgpt","model":"gpt-6"}`.
Use the exact model returned in the target's `models` list. OpenCode models include their provider prefix.
For a named API key include its `credential_id` inside `fallback_agent`.

```text
All selected Claude plans exhausted → Claude stops → POST /agent-model/v1/fallback
  → relay authorizes the second key → Codex or OpenCode continues in the same Box
```

The second key cannot spend before activation. The target, account and model are fixed at launch.
The relay checks membership, organization policy, Box state and the selected account on each request.
Removing either account revokes the grant. Turning off automatic fallback disables the second key.
The [same chat](../../docs/reference/agents.md#claude-code-in-a-provisioned-box) keeps its history and shows the new payer.
Login errors, generic throttles and uncertain tool outcomes do not authorize handoff.

To stop new charges across the deployment, remove `claude-plan` from every replica. To revert the migration, disconnect all plans first.

Before rollout, check a real model list, a tool approval and denial, a teammate's follow-up and an idle restart.
Verify disconnect on another API replica. The subscription token must stay out of the Box, browser responses, audit records and request logs.

### Agents with their own sign-in

`POST /v1/{org}/agent-starts/terminal` takes `{"agent":"claude","repository":"octocat/Hello-World","task":"Explain the build"}`.
The repository and task are optional. You can also sign in through `gemini`, `muse`, `copilot` or `codex`.

```text
Ana opens Claude Code -> Box + tmux + Claude Code -> Ana signs in inside the terminal
Ana closes the page   -> Claude Code keeps working -> Ana comes back to the same screen
the Box stops         -> Claude Code and its sign-in are gone, the files stay
```

With in-terminal sign-in, the provider's program handles authentication. The following rules protect personal terminals, including [terminals linked to a dashboard account](#codex-cli).

- **Memory only:** the program's settings folder is in `/dev/shm`, so no disk, disk checkpoint or Runner move holds the sign-in. Full checkpoints answer `400`, because they hold memory.
- **Conversations:** Claude Code, Muse Code and GitHub Copilot keep them on the Box's disk, without the sign-in. `/dev/shm` is too small for them. Whoever opens a disk checkpoint of the Box can read them.
- **One member:** an [`agent_terminal`](../../docs/contributing/architecture/platform/schema.md#agent_terminal) row marks the Box. It starts, wakes and recovers only while its organization has one member, and otherwise answers `409`.
- **Joining:** accepting an invitation first stops every running marked Box and answers `409` until they have stopped. The invitation stays open. A Box that is being recovered meanwhile is stopped again.
- **Waking:** `auto_resume` is off, so only the person wakes the Box.
- **Idle stop:** the Box stops 8 hours after its last terminal closes. An open terminal counts as activity.
- Before reverting personal Box protection, remove `claude`, `google`, `muse-plan`, `copilot` and `codex-cli` from `AGENT_ACCOUNT_TYPES` on every replica. Have owners save their work and delete each Box listed by `SELECT box_id FROM agent_terminal`. The migration refuses rollback until they are deleted.

The [terminal installer](src/agent-starts/terminal-programs.ts) pins the version, address and checksum of each program it downloads. The Box refuses a mismatch.
To update Claude Code, verify the extracted executable against the checksums in the release manifest.

Before adding `claude` to `AGENT_ACCOUNT_TYPES`:

1. Accept Anthropic's Commercial Terms for the installation.
2. Sign in with a real plan, then search the Box's disk for the sign-in, and expect nothing.

Before enabling Google or Muse sign-in, verify where the pinned version stores credentials.
Stop and wake the Box. Check that files survive and that the program asks for a fresh sign-in.

#### GitHub Copilot

The `copilot` type opens the official [Copilot CLI](https://github.com/github/copilot-cli).
The terminal runs `copilot login --device-code` first, because the program drops a task that comes before a sign-in.

- **Memory:** the sign-in and settings. A stop clears them, so the next start asks for a new code.
- **Disk:** the program, which unpacks about 380 MB into `/home/boxlite/.cache/copilot`, and the conversations.

To update it, take both checksums from the release's `SHA256SUMS.txt`.
Before adding `copilot` to `AGENT_ACCOUNT_TYPES`:

1. Confirm that your use fits the [CLI license](https://github.com/github/copilot-cli/blob/main/LICENSE.md) and GitHub's terms.
2. Sign in with a real plan, then search the Box's disk for the sign-in, and expect nothing.
3. Stop and wake the Box. Expect a new sign-in, and then the last conversation.

#### Codex CLI

The optional `codex-cli` account lets a sole member open the [Runner's pinned program](../infra/mdeploy/runner-codex/codex.json).
Choose how the terminal gets model access when calling `POST /v1/{org}/agent-starts/terminal`.

| Request | Behavior |
| --- | --- |
| `{"agent":"codex","account":"chatgpt","model":"gpt-6"}` | Use a model offered by the connected ChatGPT account. Each Box gets its own relay key |
| `{"agent":"codex"}` | Sign in inside this Box. The CLI receives no relay key |

The linked launch checks the plan and model before creating a Box and marks the Box private before issuing its key.
The account belongs to this user and organization.

Removing it invalidates every linked Box key, including those for managed chat.
Signing in again to renew an existing connection preserves those keys.

The CLI home holds session history, any in-terminal login and the pending first prompt in memory.

- If setup closes before the CLI saves a conversation, reopening the terminal retries the prompt.
- After a session is saved, reopening resumes it.
- Stopping the Box clears the CLI home and preserves workspace files. A linked terminal restores its relay settings on wake. A standalone terminal needs a fresh login.

Before adding `codex-cli` to `AGENT_ACCOUNT_TYPES`, confirm provider requirements for your deployment.
[OpenAI restricts hosted app-server authentication](https://learn.chatgpt.com/docs/app-server#auth-endpoints).
Verify that only a standalone terminal asks for another login after stop and wake.

## Box lookup cache and exec admission snapshots

Box lookups by ID, name and auth token are served through TypeORM query-result
cache entries (10 second lookup TTL, 60 second org-ID TTL). Committed Box writes
invalidate these entries through `BoxLookupCacheInvalidationService`, whose
invalidation runs outside the database transaction so cache calls never extend
transaction scope. Where a stale entry would defeat the caller's next
out-of-band step — admission commits, checkpoint transitions, checkpoint and
migration job receivers — the caller awaits `invalidateAndWait`, which races a
1s local deadline: a connected-but-silent Redis answers after that deadline and
the missed DEL expires with the cache TTL. State updates that emit change
events await the same sweep before emitting, so event consumers read rows the
cache has already forgotten; the terminal create-path writes keep the
invalidation fire-and-forget, where a stale entry self-heals within the TTL.

Committed Box writes also write through a STARTED exec-admission snapshot to
Redis under `box:exec-snapshot:v1:<boxId>`. An admission commit
(`PENDING -> ADMITTED`) rides the same write-through with the admitted
projection and its DB-monotonic stamp, so the first exec after the create
response reads the admitted snapshot instead of a stale pre-commit cache row.
The snapshot is an intentionally
partial projection (id, organizationId, name, runnerId, state, desiredState,
pending, autoResume, autoStop, updatedAt). Every committed Box write stamps
`updatedAt` from one DB-side monotonic source
(`GREATEST(clock_timestamp(), "updatedAt" + interval '1 millisecond')`, see
`box-monotonic-updated-at.ts`) and returns it for the write-through, so the
snapshot guard rejects strictly older projections in every direction — an
out-of-order STOP, pending or STARTED callback can neither overwrite newer
state nor lower the watermark for a later stale ready write. Equal timestamps
(artifacts from rows written before the monotonic stamp) conservatively keep
the non-ready projection. Checkpoint and checkpoint-job paths pass an explicit
projection; they never invalidate through a full `Box` entity. If the Redis
pipeline fails, the snapshot key is deleted so admission falls back to the
database (fail-closed). The ordering fence itself outlives the projection:
each write-through also maintains `box:exec-snapshot-wm:v1:<boxId>` (last
accepted timestamp, one hour TTL), so a projection expiring or being deleted
cannot reset the ordering history and let a delayed stale write-through
through.

`POST` exec admits STARTED Boxes from one Redis GET through
`BoxService.findStartedExecAdmissionById` and falls back to the full
`findOneByIdOrName` lookup on a miss or an invalid snapshot. A validated
snapshot hit also skips the auto-resume re-read (`ensureReady`): the request
still runs the suspended-organization gate, and the admission check runs
before forwarding. Callers that need the complete entity keep using
`findOneByIdOrName`. Set `BOX_EXEC_SNAPSHOT_READ_ENABLED=false` to disable
snapshot reads — every exec admission then goes through the full lookup path
(query-result cached), which keeps admission accurate while a write-through
rollout is incomplete (old pods do not delete snapshot keys on STOP/DELETE).

Run `make test:apps:api TEST_FILES='box-lookup-cache|checkpoint\.service|box\.service'`
to exercise the write-through, the read guard and the admission lookup.

### Create-path fencing, capability reads, migrations and credential locks

The CREATE_BOX job fence (`JobService.insertJobAtSnapshot`) pins the insert to
the committed Box version it was dispatched from. A speculative first dispatch
snapshots the Box while its admission is still pending, so that fence accepts
one legitimate race: the `pending -> admitted` transition. `transitionCreationAdmission`
locks the eligible Box row before computing a timestamp at least 1 ms past its
latest `updatedAt`, even if startup committed while admission waited. It writes
that value to `updatedAt` and `creationAdmissionUpdatedAt`. They match only while the
admission write is the row's last write, and every later write re-bumps
`updatedAt` alone and fences the insert again. An admitted or rejected
snapshot, and the DESTROY_BOX fence, keep the exact-version predicate.

`RunnerCapabilityCacheService` shares concurrent report reads for the same
runner within one API replica. `RUNNER_CAPABILITY_CACHE_TTL_MS` accepts a
nonnegative safe integer in milliseconds; `0` disables the cache and invalid
values use the 3s default. `RunnerService.invalidateRunnerCache` retires that
runner's entry and pending read locally. Other replicas can keep a report
for the configured TTL, which can exceed 60 seconds. For example, with a
five-minute TTL, `runnerInfo` rejects a heartbeat older than 60 seconds
without evicting the report. The v2 adapter reads the latest committed runner
report from PostgreSQL for each Filestore or read-only mount check. Nested
virtualization probes still share the cache. A cached report can
miss a heartbeat handled by another replica and wrongly put a Box in `ERROR`.

Startup migrations run inside the `dataSourceFactory` registered on `TypeOrmModule.forRootAsync`
(`advisory-locked-migrations.ts`) under a session-level
`pg_advisory_lock('BOXL','MIGR')`, so concurrent Cloud Run instances serialize
instead of racing `CREATE INDEX CONCURRENTLY` against each other. The lock
wait budget (`MIGRATION_LOCK_TIMEOUT_MS`, default 120s) covers the dedicated
PostgreSQL connection handshake, probes and retry delays. The handshake is
also limited by `DB_POOL_CONNECTION_TIMEOUT_MS` (default 5s). Neither timeout
limits migration execution. TCP keepalive probes start after 60 seconds of
inactivity on the lock connection. Losing that session releases the lock.
If the client reports a disconnect during migration, startup fails when the
executor returns. This cannot cancel migrations running on a separate connection.
On failure
the API disconnects immediately. After successful migrations, it allows the
same time as the handshake for a graceful close, then forces a disconnect
and fails startup if the server stays silent.

The hot-path index migration keeps the previous indexes until every
replacement is `indisvalid`, so an aborted build fails loudly and the failed (unrecorded)
migration safely rebuilds on the next boot; one-off repairs of a broken
deployment are a manual ops runbook
([repairing the API hot-path indexes](./docs/repair-hot-path-indexes.md)), not a
migration. A summary log line under
the `StartupMigrations` context reports the boot's pool-setup, lock-wait and
executor durations plus the executed migration names. Two boundaries: the lock
is cooperative within one image version — a rollback or an old-image scale-up
runs the previous boot path without it (recorded migrations make that a
millisecond no-op), and the ops CLI (`migrations/data-source.ts
migration:run`) bypasses it entirely, so manual repairs during a running
deployment should respect that. A migration slower than
`MIGRATION_LOCK_TIMEOUT_MS` makes the other replicas fail their boot and retry
until it finishes; raise the knob for deliberately long index builds.

A speculative create whose image is proxy-routed still owes the registry
credential its shared lock while the Box is invisible. That insert runs as one
autocommit statement (`BoxRepository.insertBoxWithCredentialLock`): the
statement takes `FOR SHARE NOWAIT` on every credential for the organization
and registry host before writing the Box and its activity marker in one round
trip. For example, when both `acme/` and `acme/team/` match, neither can be
deleted during the insert. After commit, only the longest matching prefix
is required by that Box.

### Create-path Redis command budget

The create request historically issued ~52 Redis commands (per-key invalidation
DELs across three state transitions, a guaranteed TypeORM cache miss re-read
for the just-inserted Box, and per-command socket writes). Four coordinated
changes bring that to ~21 without changing any invalidation target or read
semantics:

- `BoxLookupCacheInvalidationService.remove` sends a single DEL for all lookup
  keys. A Redis error permits per-key deletes within the same one-second budget.
  After a CROSSSLOT rejection, the instance uses per-key deletes for the rest
  of its lifetime.
  - A local timeout ends the attempt even if the wall clock shows time left.
    The API logs the timeout and sends no second batch.
  - Redis can still finish the original delete after the API stops waiting.
- For a newly inserted Box marked `freshFromInsert`, the waiter skips the
  immediate cached read if Redis has already acknowledged the subscription.
  A pending subscription still needs this read after acknowledgement to
  recover events missed during setup. Checkpoint restores always keep the
  read because the runner can report a failure before callback registration.
  The uncached PostgreSQL read stays armed for 2 seconds in either case.
- `RunnerService.findAvailableRunners` writes the candidate rows through to
  the per-id lookup and apiVersion caches (same anti-stale generation guard
  `findOne` uses), so BoxStartAction's re-read is served locally instead of a
  shared-cache GET. The lookup TTL is 5s and the candidate-list TTL is 2s —
  freshness is event-driven (eligibility and runner-reported writes
  invalidate immediately), the TTLs are only the lost-invalidation backstop.
- The business Redis client (not the throttler instance) enables ioredis
  `enableAutoPipelining`, merging same-tick commands into one socket flush;
  subscribe/multi/auth-class commands keep their direct path and manual
  pipelines are unaffected. `PUBLISH` is additionally pinned out of batching
  (`BUSINESS_REDIS_AUTOPYPELINING_IGNORED_COMMANDS`): a pipelined batch that
  loses the connection after a partial reply aborts its remaining commands
  instead of re-sending them, and the readiness waiters settle on that
  publish. A standalone `PUBLISH` can be replayed if the connection returns
  before the retry budget runs out. Publishes are low-frequency, so the
  batching win on the create path (DELs and EVALs) is untouched.

`RedisLockProvider.getCode` sends the lock `GET` separately on the same
connection. After a partial reply and disconnect, ioredis can replay the
read within the reconnect budget without replaying the runner operation.
State changes still require the same lock owner. In particular, `CREATING`
lets reconciliation check progress rather than dispatch another create.
The read uses the same Redis key prefix as the lock write. Other `GET`
commands retain automatic batching. If the periodic sync cannot check a
Box's lock, it skips that Box for this pass and continues with the others.

### Redis connection management

`TypedConfigService.getRedisConfig` sets `keepAlive: 10000` to enable TCP
probes after 10 seconds of idle time. Detection of a dead peer depends on
the platform. `maxRetriesPerRequest: 8` limits reconnect attempts, not
elapsed time. If Redis stops processing commands but the kernel still
answers TCP probes, neither setting bounds the wait. Callers need an
application-level deadline for that case. The throttler client keeps an explicit
`maxRetriesPerRequest: 20` — rate-limited endpoints have no catch around the
storage INCR, so they stay slow-but-successful across a failover window
instead of failing to 500s. `RedisConnectionManager` attaches
structured error handlers (one warn per failure streak, reset on reconnect)
to the two long-lived clients; the pub/sub subscribers created through
`duplicate()` carry their own handlers at the creation sites. An
application-level PING is available behind `REDIS_PING_INTERVAL_MS`
(unset or `0` disables it; `1` through `2147483647` sends one PING per
client per interval in milliseconds). The socket.io gateway/emitter duplicates
override `maxRetriesPerRequest: null` and `enableAutoPipelining: false`
(`SOCKET_IO_REDIS_CLIENT_OPTIONS`): their publishes are fire-and-forget, and
a rejected publish would be an unhandled rejection (fatal on Node >= 15) —
broadcasts queue across failovers and drain on reconnect instead.
Auto-pipelining stays a business-client-only change: a pipelined batch that
loses the connection after a partial reply rejects its remaining commands
with `AbortError` immediately, a path no retry limit covers, and publishes
are low-volume enough that one socket write each costs nothing.

The checkpoint reconciliation sweep replays terminal checkpoint jobs whose
callback was lost; it runs every 10 seconds. It now drives from the small
pending sides instead of one LEFT JOIN over both tables. Each side is one
capped query, and the results merge on completion order.

The partial indexes `checkpoint_creating_job_idx` and
`checkpoint_operation_pending_job_idx` keep each side a handful of entries
with job primary-key probes. The pending sets only hold stuck rows, so an
idle system reads an empty index. Before this change the sweep was the
database's slowest statement: 1.96s mean over ~113k executions, about 0.8
of the instance's 2 vCPUs.

The organization usage-window reads (`OrganizationOverviewService`,
`usage.sql.ts` UNION) filter by organizationId equality plus a startAt
range. Both tables lacked an org-leading window index; the
(organizationId, endAt) index is partial on `cpu > 0`, which these reads
do not filter on. `idx_box_usage_periods_org_window` and
`idx_box_usage_periods_archive_org_window` add (organizationId, startAt)
to each table.

## HTTP forwarding to runners

The REST controller owns one HTTP proxy for execution, file, metrics and SSH
management requests. After admission it resolves the runner for the current Box.
The destination, internal Box path, credential and timeout belong to that request.
File transfers disable the upstream timeout, `POST /exec` allows six minutes (360s) — and `sync: true` requests verify that the target runner advertises the `sync-exec` capability before forwarding — while other routes use five minutes.
Overlapping operations can complete or disconnect independently.

The internal preview `ensure-ready` endpoint uses HTTP status to control polling.
A refused Box state returns `400` with a specific cause. The preview proxy stops
polling and maps that cause to the public HTTP status. A lock wait that times
out returns `408` internally so the proxy can continue its normal polling.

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
Use the error code to decide whether a write reached the service. A `503` can mean
that reservation failed before dispatch or that a dispatched write has an unknown outcome.

| Condition                                                                      | Response                                                     |
| ------------------------------------------------------------------------------ | ------------------------------------------------------------ |
| Original success recorded                                                      | Original status, serialized bytes, Content-Type and Location |
| Invalid or duplicate key, or a keyed request body with a non-JSON content type | `400`                                                        |
| Same key with changed business input                                           | `409 idempotency_request_mismatch`                           |
| Original owner still active                                                    | `409 idempotency_in_progress`                                |
| Outcome cannot be confirmed                                                    | `422 idempotency_outcome_unknown`, or `503` when caused by a platform failure. No redispatch. |
| Reservation storage unavailable                                                | `503 idempotency_storage_unavailable`; no dispatch           |

Records expire 24 hours after first use. Heartbeats and retries preserve this absolute deadline.
Only trusted validation or proven pre-effect admission errors make the same key retryable.
Submitted work, downstream errors, disconnects, and unclassified exceptions retain the fence.
The original owner can still record a late success. During a rolling upgrade, older replicas
may return `422` for the same unknown outcome that newer replicas identify as `503`.
Neither response carries `Retry-After`. Never automatically switch keys after an unknown outcome.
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
using an API-audience Access Token. When Turnstile is enabled, include a
`turnstileToken` string of 1–2048 characters.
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

## Hosted file upload sessions

The hosted REST API accepts ordered, binary upload chunks when
`FILE_UPLOAD_CHUNKS_ENABLED=true`. Enable it after the serving API revisions and
Runner fleet support upload sessions. Session creation verifies that the Runner
accepts upload admissions and that the target Box is currently running; it does
not probe the live Guest's streaming version or cancellation capability.

`GET /api/v1/config` advertises the switch as `capabilities.file_upload_chunks_enabled`.
Turning it off stops new sessions while existing sessions can finish.

Create a session with `POST /api/v1/boxes/{box_id}/file-uploads` and a JSON body
containing a non-empty `path` (no NUL bytes) and optional boolean `overwrite`
(default `true`). The `201` response returns `upload_id`, `chunk_size_bytes`
(up to `1 MiB` / `1,048,576` bytes), and the canonical `upload_url` (also sent in
`Location`).

Send each chunk via `PATCH` to the returned `upload_url` with:

- `Content-Type: application/octet-stream` (optional `Content-Encoding: identity`
  only; other types or encodings return `415`)
- a positive `Content-Length` without `Transfer-Encoding`, at most `1 MiB`
  (`413` above the limit)
- a single decimal `Upload-Offset` matching the session's next expected byte

For example, a five-byte chunk at offset zero returns `204` with
`Upload-Offset: 5`.

After an interrupted append, query the session with `GET` (checking both `state`
and `next_offset` to confirm the session is still `receiving` rather than in a
terminal state) or `HEAD` (which returns `Cache-Control: no-store` and
`Upload-Offset` with an empty body when only the offset is needed) before
sending more bytes. Complete the session with `POST .../complete` and a JSON body
containing positive `total_bytes`, then wait for the Guest extraction result.

Suspended organizations are rejected on `POST` session creation, `PATCH` chunk
append, and `POST .../complete` even when auto-resume is disabled or skipped;
`GET`, `HEAD`, and cancel `DELETE` remain available. Upstream Runner `401`
rejections are sanitized to `502 Bad Gateway` (`code: "upstream_unavailable"`).

`POST /api/v1/boxes/{box_id}/file-uploads` records `UPLOAD_FILES` audit events
on session creation (not extraction completion) using the same standard `@Audit`
hook as `PUT /files`, without adding new Redis state. CORS exposes the
`Upload-Offset`, `Location`, and `Retry-After` response headers. This REST
upload path is outside the MCP catalog.

```mermaid
flowchart LR
    Client -->|binary PATCH| API[Hosted API]
    API -->|authenticated stream| Runner[Runner upload session]
    Runner -->|ordered tar stream| Guest[Guest extractor]
```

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
  report the known memory size, including `0`. Full checkpoints also persist the
  source runner's `sourceCpuModel` and `sourceCpuFingerprint` (disk checkpoints
  leave both `null`).

Runners optionally report `cpuModel` and `cpuFingerprint` (strings, max 255
characters) on `POST /runners/healthcheck`. Values are trimmed and empty or
whitespace-only inputs are stored as `null`; heartbeats with `infoFailed` leave
the stored values untouched. Changes to either field clear the candidate cache
(`topScoreRunnersCache`) and bump `runnerSelectionGeneration`.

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
warm pool. When restoring a `full` checkpoint that recorded a
`sourceCpuFingerprint`, scheduling passes `requiredCpuFingerprint` to the SQL
`where` filter (keeping `topScoreRunnersCache` active) and the transaction
rechecks `runner.cpuFingerprint === checkpoint.sourceCpuFingerprint` in
`assertRunner`, failing closed with `503` (`code: "upstream_unavailable"`) on a
mismatch or `null` runner fingerprint. Legacy `full` checkpoints with
`sourceCpuFingerprint: null` remain recoverable on any runner advertising
`memory_checkpoint`, and `disk` checkpoints apply no CPU constraint. Box
admission, the import operation and its job commit together, so quota, name
conflicts or a checkpoint deleted during admission leave no job.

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
current job ownership, then marks the Box `stopped` and clears checkpoint
ownership. After commit, the `checkpoint_restored` state event wakes BoxManager.

BoxManager waits up to 30 seconds for the Box lock, then reads the current
state and desired state. For a stopped Box that still requests `started`, it
runs the normal startup checks and queues `START_BOX` on the ready runner.
If the stored desired state is already `destroyed`, reconciliation follows it.

Calling `BoxService.destroy` during an ordinary pending restart after import
returns HTTP 409 (`Box state change in progress`). A restart waiting for a
filestore volume has a separate deletion exception.

The creation handler can still hold the lock when the import commits.

```text
API waiter       CREATED handler       Import receiver      Restore listener
wait for STARTED     lock Box
       │             see active import
       │             │                 commit STOPPED ────→ wait for lock
       │             release lock ────────────────────────→ acquire lock
       │                                                    read current intent
       │                                                    ├─ started   → START_BOX
       │                                                    └─ stored destroy → DESTROY_BOX
```

The restore listener starts its ten-second sync budget after obtaining a
renewable lease. Ordinary sync includes the Redis lock request in that budget.
Both release only the lock they own.

For a stopped Box, v2 dispatch checks Redis ownership and queues `START_BOX`
against the Box snapshot. It checks ownership again before writing `starting`
and the activity timestamp. No PostgreSQL row lock spans these steps.

```text
BoxManager    check owner → enqueue START_BOX → check owner → write STARTING
Runner                            ↓
                          poll or receive notice
```

A failed ownership check leaves the Box available for reconciliation. Each
Redis check has at most one second and ends early on lease cancellation.

Sync failures, runner errors and startup timeouts follow the same rule.
Before writing `ERROR`, the worker checks Redis ownership before requesting
the Box row lock and again after acquiring it. If ownership changed during
the wait, the old worker leaves the Box unchanged even when its lifecycle
fields still match.

The ten-second budget limits dispatch and retries. A v0 runner may reject
a request after that window, or a slow status check may reveal a startup
timeout. The worker records the failure if both ownership checks succeed.

An inbound access change can advance the Box version before insertion.
BoxManager then rechecks ownership and reads the current Box and checkpoint
within the original sync budget. A stored destroy intent takes priority.

The job survives a failed state write. If notification fails, the runner
can poll for the job. The unique index prevents duplicate unfinished jobs
for the same Box and runner.

Once the job finishes, another sync can queue a start before the callback
updates the Box. A callback that reads `stopped` can lose its update if
`starting` is written first. The Box can then stay in `starting` and lose
the original runner error.

Late or replayed import callbacks cannot commit an older attempt. If the
transaction fails after native import, reconciliation replays the durable success receipt
without scheduling another import. If the event is lost or the lock wait
expires, periodic state synchronization can still pick up the Box.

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

The `checkpoint restore dispatch` cases also require `REDIS_HOST`. Set
`REDIS_PORT` if Redis uses a port other than 6379 and provide `REDIS_USERNAME`
and `REDIS_PASSWORD` when authentication is enabled.

Checkpoint ownership lives in `box_checkpoint_state`, an optional one-to-one
record keyed by `boxId`. Ordinary Box queries do not load this table. Lifecycle
synchronization and deletion read Box and checkpoint ownership in one query.

Callback transactions lock the checkpoint, Box, coordination record,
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
After checking Cloud App, attach and notification routes, `main.ts` sends an
empty HTTP 404 with `Connection: close` before closing an unmatched upgrade.

`GET /api/v1/boxes/{boxId}/attach` connects to the existing main process.
The optional organization prefix works as on execution attach. Use a bearer
with Box write access. Execution tickets authorize only their named execution.
The `101` response includes `x-boxlite-execution-id`. Connecting through the
execution route while that socket is active returns `409`. Both routes accept
`stdin=0` or `stdin=false` for read-only access. After authentication, the API
rejects invalid or repeated `stdin` values with `400` before resuming the Box
or updating its last activity time.

For a failed handshake, find `http.request.completed` with `http.operation=box.attach`.
Check `attach.stage` and `attach.reason`. When the request reached the Runner,
use the event's trace ID to find its `trace_id`, `stage` and `reason` fields.
For example, `claim` with `slot_occupied` identifies a second client.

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

## Redis client timeouts

The shared Redis client leaves command deadlines to each operation. When a
quota request times out, the service releases its reservation by token.
If a repair lock arrives after cancellation, the service releases it too.

Socket.IO keeps command timeouts disabled on its dedicated connections.

The TypeORM query cache gives each read and write one second. A timed-out
read falls back to PostgreSQL. A timed-out write still returns the PostgreSQL
result.

## Box startup timeouts

REST creation persists the Box before starting its 30-second wait for `STARTED`.
If a REST wait is still pending after 2 seconds, it checks PostgreSQL directly.
At the notification deadline, the shared waiter stops listening for that request
and uses the existing organization-scoped Box lookup. Admitted lookups use the
normal query cache and shared PostgreSQL pool. REST gives the lookup and response
enrichment 2 seconds to finish before returning HTTP 408.

At the deadline, Dashboard recovery reuses `lastActivityAt` from the initial
response snapshot. The timestamp can be stale and stays absent if the snapshot
had no activity. Dashboard still fetches current activity when it receives a
startup notification.

Strict waits use the Box update time for `lastActivityAt` at the deadline.
This keeps a slow Redis activity read from delaying success or hiding image
progress in a timeout response. If admission cancels a create during the
lookup, the waiter skips the readiness callback.

The waiter matches the stored Box state against the target for both notifications
and lookups. Response DTOs use the public state mapping, which can show a
transition such as `STARTING` while the stored state is `STOPPED`.

HTTP 408 includes the existing public `boxId` when the Box is still transitioning
or the lookup fails. Clients can read that Box's state as startup continues.
Image-preparation timeouts include `progress` and `Retry-After` when available.
Dashboard recovery returns the current Box when it is still transitioning.

The API starts the shared Box state subscriber in the background during module
initialization. `SKIP_CONNECTIONS=true` skips starting the subscriber at boot.

The shared subscriber probes Redis every 5 seconds. A probe with no
reply within 1 second closes that connection. The client then reconnects and
subscribes again so new Box notifications reach active waiters.

### Speculative creation and startup failure

The create waiter and its failure diagnostic read the exact Box ID and
organization from PostgreSQL while admission is pending. Public reads still
require admission. A cancellation can race a startup failure, so the API
allows up to two seconds to retrieve the saved error before falling back.

```mermaid
sequenceDiagram
    participant C as Caller
    participant A as API
    participant D as Database
    participant R as Runner
    A->>D: Create pending Box for organization
    par Admission
        A->>D: Finalize or reject admission
    and Startup
        A->>R: Start Box
        A->>D: Wait by exact tenant and ID
    end
    alt Startup fails first
        A->>A: Cancel pending admission
        A-->>C: Report startup failure
    else Admission conflict or cancellation
        A->>D: Read recorded error within two seconds
        A-->>C: Use recorded failure or original fallback
    else Genuine commercial rejection
        A-->>C: Preserve rejection
    else Both succeed
        A-->>C: Hand off admitted Box
    end
```

A detail lookup by name reads fresh data so remote callers can verify an
explicit denial list on reuse. A matching ID lookup can use the query cache.
These checks describe the saved rules at the time of the read.

### Extended startup attempts

Deploy the API first and drain older extended jobs before updating Runners.
Older APIs can acknowledge one attempt more than once and leave acknowledged
jobs outside the expiry sweep. Resume extended traffic after both sides support
the same protocol.

The Runner consumes the dispatch marker once, while the attempt is fresh.
A lost acknowledgement can prevent execution. The ten-minute expiry sweep
rechecks ownership and age under lock and commits the Box and job changes
together.

After reassignment it fails only the expired job and leaves the
successor's Box and reservation intact.

See [Runner recovery and shutdown](../runner/README.md#extended-outbound-startup-and-shutdown)
for retry guidance.

## Create hot path: pool retention, warmup, runner-only auth, and create snapshots

The PostgreSQL pool defaults `DB_POOL_MIN=0` with a 30-second idle timeout
(`DB_POOL_IDLE_TIMEOUT_MS`) — the no-retained-connections posture unset deployments on
small database tiers need — but that is what `DB_POOL_AGGRESSIVE_WARMUP_ENABLED=false`
selects: the default-on warmup raises the effective floor to the ceiling, so a default
deployment retains every pooled connection (see below). An unset `DB_POOL_MAX` resolves to
`max(10, DB_POOL_MIN)` so the
ceiling always holds the configured floor, and `DB_POOL_MIN` is clamped to a lower explicit
`DB_POOL_MAX`. All three knobs must be whole numbers: a malformed value fails boot instead of
silently becoming `NaN`, and an idle timeout beyond the Node.js 32-bit timer limit fails boot
the same way. Sized stages opt in to a warm floor through their stage store — stage and
production set `DB_POOL_MIN=20` against their database connection budgets, while dev leaves
the floor unset. After `app.init()` and before `listen()`,
bootstrap issues `SELECT 1` through every configured minimum connection in parallel, so the
first requests do not pay fresh physical-connection setup. Warmup is skipped entirely when
`skipConnections` is enabled or the floor is `0`, logs failures, and bounds the startup wait
to 30 seconds before proceeding to `listen()`.

`DB_POOL_AGGRESSIVE_WARMUP_ENABLED` holds the pool at its ceiling instead of its floor by
default — the floor becomes `DB_POOL_MAX`, and the boot warmup fills to the ceiling in
rounds of five connections; set `DB_POOL_AGGRESSIVE_WARMUP_ENABLED=false` to fall back to
the floor. Each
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
fill opens five connections at a time and hands each one back as soon as its proof answers; pg-pool hands out an
idle client before it opens one, so the fill checks the idle connections out only while the new ones
are started and returns them without a query. It steps aside while requests are queued — between
rounds, and during the checkout drain, where it hands back what it borrowed — stops at the first
refused connection so a recovering primary is not pressed, and the boot fill defers to a tick that is
still running. Shutdown waits for a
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

Fresh create passes the inserted Box state to `waitForStarted`. When the
subscription is ready, a startup notification within 2 seconds settles
the wait without a database read. Otherwise the fresh read checks PostgreSQL
after 2 seconds if the wait is still pending.

## Runner state reports

Runners push their local view to `PUT /box/{boxId}/state`, and `BoxService.updateState`
is the entry point. A report matching the stored state is a no-op, and a stale
`creating` report for a `started` Box is acknowledged without writing: writing it
would move the Box backwards, leave `desiredState` at `started`, and the pending
invariant would then block destroy with "state change in progress". Real runtime
exits (`stopped`, `error`) still write. A `started` report for a Box still shown
as starting completes its stalled startup job once that job has stopped making
progress on its own.

## Runner disk expansion decisions

Use one `runner.disk_expansion` entry with `disk.expansion_result` equal to
`requested`, `not_accepted` or `rate_limited` to replay the capacity decision.
The following fields use the `disk.` prefix.

1. **Check the heartbeat.** `evaluated_at` is the time of this runner's decision,
   before the cloud request. `heartbeat_at` is the API's receipt time (`lastChecked`).
   Their difference, `heartbeat_age_ms`, must be between 0 and 60,000 inclusive.
   The same heartbeat must identify the disk and report both capacity and usage.
2. **Check free space.** `free_gib = from_gib - used_gib` uses the filesystem
   capacity and usage from the runner. `usage_percent` is the reported percentage;
   the comparison uses the GiB values directly.
3. **Read the evidence.** `readings` encodes up to five JSON triples:
   `[evaluation minute since Unix epoch, heartbeat epoch milliseconds, used GiB]`.
   Only the first round using a heartbeat counts. Missing rounds, repeated reports,
   a disk or capacity change, and heartbeat gaps outside `(0, 90]` seconds break
   the sequence. The controller reads the preceding five evaluation minutes,
   including the extra minute needed to recognize a repeat at the left edge.
4. **Check `trigger_reason`.** Let `W = max(from_gib × trigger_percent / 100, headroom_floor_gib)`.
   The first matching rule supplies `trigger_threshold_gib`:
   - `critical`: free space is at most `min(W / 2, 20 GiB)`.
   - `deadline`: both latest intervals last at least 30 seconds and usage rises
     in both. Take the slower rate `v` in GiB/min. Free space is at most
     `v × (7 + 1 + heartbeat_age_ms / 60000)`. Seven minutes estimates resize
     latency; one more minute allows for the next evaluation.
   - `sustained`: five consecutive readings span at least 210 seconds, each with
     usage strictly above `from_gib - W`. Defer each round that frees at least 1%
     of capacity. Recovery to the line resets confirmation.
5. **Reproduce the requested device size.** `step_gib = max(headroom_floor_gib, from_gib × step_percent / 100)`.
   Apply the effective cap before rounding: `to_gib = ceil(min(cap_gib, from_gib + step_gib))`.

With defaults on a 200 GiB filesystem, 150 → 161 → 150 GiB used costs nothing.
Five minute readings at 161 GiB request 250 GiB, assuming a cap of at least 250.
At 144 → 150 → 156 GiB, one minute apart, the deadline rule already applies:
44 GiB free covers less than eight minutes at 6 GiB/min. The target is still
250 GiB. A fast burst can still trigger a purchase just before cleanup.

`growth_window_hours` governs the accepted-request budget. The API still validates
`RUNNER_DISK_EXPANSION_SAFETY_FACTOR` for configuration compatibility and ignores
it when deciding whether or how much to buy. Apply migration `1798200000000`
before rolling out the API. A writer that updates `lastChecked` without a matching
`diskMetricsAt` cannot supply evidence. Existing peak samples need no backfill.

Pending attempts, cooldowns, budget and cap checks still allow sampling without
reading history. The round ends after 20 resize requests. Runners beyond that
limit miss a sample, so their next evaluation starts a new sequence. A fresh
critical reading can still trigger immediately.

### Preview resize requests

Set `RUNNER_DISK_EXPANSION_DRY_RUN=true` on every API instance that can run
the job. It defaults to `false`. An older instance or one without the setting
can still resize disks. `RUNNER_DISK_EXPANSION_ENABLED=false` stops the whole job.

Previews keep sampling, scheduling checks, confirmation of existing requests
and read-only performance planning. Even a critical decision only logs the
request. It creates no pending row, sends no resize and consumes no budget or
cooldown. Repeated previews can fill all 20 slots each minute, leaving later
runners unevaluated.

The same `requested` log carries `[DRYRUN]`, `disk.dry_run=true` and
`disk.operation=DRYRUN` in place of a cloud operation name. Exclude
`disk.dry_run=true` when counting actual requests.

### Test the controller with a mounted Linux loop device

Use a disposable Docker host with loop support and a trusted image containing
`losetup`, `mkfs.ext4`, `mount` and `resize2fs`. The container needs privileges
to mount a fresh sparse image. From the repository root, with `DB_HOST`, `DB_PORT`,
`DB_DATABASE`, `DB_USERNAME`, `DB_PASSWORD`, `REDIS_HOST` and `REDIS_PORT` pointing
to isolated test services (the database user needs `CREATEDB`):

```bash
(
  set -eu
  fixture=$(mktemp -d)
  trap 'rm -f "$fixture/loop.test"; rmdir "$fixture"' EXIT
  arch=$(docker version --format '{{.Server.Arch}}')
  (cd apps/runner && CGO_ENABLED=0 GOOS=linux GOARCH="$arch" go test -c -o "$fixture/loop.test" ./internal/diskresize)
  container=$(docker run -d --rm --network none --privileged rust:1-bookworm tail -f /dev/null)
  trap 'docker stop "$container"; rm -f "$fixture/loop.test"; rmdir "$fixture"' EXIT
  docker cp "$fixture/loop.test" "$container:/loop.test"
  docker exec "$container" /loop.test -test.v -test.skip '^TestLoopForAPI$'
  BOXLITE_LOOP_TEST_CONTAINER="$container" NX_SKIP_NX_CACHE=true \
    make test:apps:api TEST_FILES='runner-disk-expansion'
)
```

The API test runs `TestLoopForAPI` over stdin, using a 1 GiB floor for the
2 GiB fixture. Mock GCP grows the device to 3 and then 4 GiB. The test withholds
`resize2fs` for one tick and checks that confirmation waits for mounted ext4 to
grow. Without the container variable, the API suite skips this privileged test.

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
| `user.login`                                        | `LoginEventRecorder`, once per token. PostHog gets [sign-ins only](#sign-ins-and-renewals)                                                                                                                         | success                                                     |
| `org.active`                                        | `OrganizationActivityInterceptor`, best effort on a person's first request in an organization each UTC hour; a process exit or lost Redis acknowledgment after claiming the key can suppress the rest of that hour | success                                                     |
| `org.balance_exhausted`, `org.balance_restored`     | `BoxBillingStateService`, when the blocked-organization list changes                                                                                                                                               | success                                                     |
| `box.create`, `box.start`, `box.stop`, `box.delete` | `BoxService`, the auto-stop and auto-delete crons                                                                                                                                                                  | requested                                                   |
| `box.create`, `box.start`, `box.stop`, `box.delete` | `JobStateHandler`, when the runner job finishes                                                                                                                                                                    | success, exception                                          |
| `box.exec`, `box.file_upload`                       | `BoxliteProxyController`, for `POST …/exec` and `PUT …/files`                                                                                                                                                      | requested, then success or exception by the response status |
| `tunnel.create`                                     | `BoxliteProxyController`, through `recordOutcomes`                                                                                                                                                                 | requested, success, exception                               |
| `api_key.create`                                    | `ApiKeyService`, including platform bootstrap                                                                                                                                                                      | requested, success, exception                               |
| `volume.create`, `volume.delete`                    | `VolumeService` records the request, `VolumeManager` the [result](#volume-results)                                                                                                                                 | requested, success, exception                               |
| `box.open`                                          | Authenticated preview proxy through the last-activity endpoint                                                                                                                                                     | success (sampled anonymous presence)                        |

`org.balance_exhausted` and `org.balance_restored` use the organization ID as `correlation.id` and carry no amount.

- A balance of zero counts as restored, so the event does not prove a payment.
- An organization whose balance cannot be read keeps its last state.
- A crash or Redis timeout right after the list is saved can lose an event.
- The first list ever saved records nothing. An organization already on it gets only the restored event.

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

### Volume results

`VolumeService` records the request. `VolumeManager` records how the work ended, after it saves the volume's new state. Both use the volume ID as `correlation.id`.

| Moment | `event.outcome` | Names the person |
| --- | --- | --- |
| Someone asks to create or delete a volume | `requested` | Yes |
| The API refuses | `exception` | Yes |
| The bucket exists, or the volume is deleted | `success` | No |
| The object store fails | `exception`, with `conflict` for a bucket that still holds files and `internal` for anything else | No |

A Filestore volume needs no bucket. Its creation records `success` with the request and names the person. Its deletion records `success` once the customer no longer has it; the files stay until our team removes them.

If the API stops during the work, the volume stays `creating` or `deleting` and no result is recorded.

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
| `box.cpus`               | Caller-requested CPU count when the create request named one       |
| `box.memory_mib`         | Caller-requested memory in MiB when the create request named it    |
| `box.disk_size_gb`       | Caller-requested disk size in GiB when the create request named it |

For this event family, `correlation.id` identifies the operation; use `box.id` for the resource.
Requested and terminal occurrences have different `event.id` values. A terminal observation is recorded once per invocation.

Create attempts carry the requested dimensions when the request named them. They are read from the raw body before
validation, so a refused request keeps the size the caller asked for, and omitted fields stay absent.
Start and resume attempts carry none.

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

PostHog gets one tunnel event per organization and UTC hour: the first one that passes the consent check. Other features still send every event.

OTLP logs keep every tunnel event. Use PostHog for which organizations used tunnels and when. Use the logs for request counts and the split between `established_connection` and `successful_request`.

Redis key `analytics:tunnel-use:<organization id>:<UTC hour>` marks the hour for 8 days, because an event may be up to 7 days late. A refused delivery deletes the key, so the next tunnel event tries again. If Redis cannot claim the key, nothing goes to PostHog.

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
    Event --> Consent[Check personal and creator choices]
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
Usage events carry `ci.job_created_at`. A creator's saved "off" stops them, including delayed deliveries.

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

`http.status_code` holds the exact code and `duration_ms` the time from admission to the finished response.

| Product                        | Actions measured                                                                                                                                                            |
| ------------------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Boxes, executions, files       | Create, delete, start, stop, recover, request an attach ticket, start/signal/kill an execution, upload/download files                                                       |
| Network, SSH, tunnels          | Update inbound/outbound settings, configure/enable/disable SSH, prepare/revoke a tunnel                                                                                     |
| Checkpoints                    | Request capture, delete, create a Box from a checkpoint (`checkpoint.restore`)                                                                                              |
| Images, registries, volumes    | Add/remove an alias, remove an image, create/update/delete credentials, create/delete a volume                                                                              |
| Domains                        | Claim, bind, unbind; create, verify, prepare, advance or delete a custom domain                                                                                             |
| CI                             | Start/cancel a connection flow, select/complete an installation, update/remove a connection, change CI settings                                                             |
| Onboarding and billing actions | Rename an organization, save onboarding, create/copy a quickstart handoff, submit a coupon claim or cancellation feedback. Only the operation and HTTP result are captured. |
| Organizations                  | Create or leave an organization; change its default region or experimental settings; manage invitations, members and roles                                                  |
| Organization infrastructure    | Create/delete one's own API key, open the webhook portal                                                                                                                    |

For `volume.create`, group by `volume.storage_backend` to distinguish standard object storage (`standard`) from GCP Filestore (`performance`). The field reflects the requested class, including the default `standard` when omitted. Filter on `http.status_class=2xx` for successful requests. An unrecognized or null class leaves the field absent. Historical events without the field have an unknown class.

Both v1 route spellings and the equivalent Console routes use the same action where available. The shared native SDK and CLI report `sdk`, the Dashboard reports `dashboard`, and verified in-process tool delegation reports `mcp`. Client source is descriptive; unmarked or unrecognized clients are `unattributed`.

`client.family` tells unmarked REST clients apart. The API maps the user agent to `boxlite`, `python`, `node`, `go`, `curl`, `browser`, `other` or `none` and never adds the raw value to these events.

The HTTP response must finish after the guards verify the actor's organization membership, [with two exceptions](#one-event-per-request). The request admission time anchors the consent check for the member and the org creator. A full queue, disabled analytics or early disconnect drops the measurement. The listener does no network or database work that the handler must await.

Status polling, terminal resize frames, credential introspection and local-only SDK calls produce no operation rows. File and execution requests contribute at most one row per finished HTTP response, regardless of stream size. Use `cloud.feature.use` for committed checkpoint outcomes, an actual SSH session or tunnel traffic; the HTTP rows measure different stages and should not be summed with click or feature events.

#### One event per request

Each measured request reaches PostHog once, as `cloud.api.operation`, whether it succeeds or fails. Requests from platform staff accounts are not counted. Before adding an event for a new route, check that no existing one answers the question.

For a Box ID, SDK version or requested size, use [`cloud.box.create`](#cloud-readiness-metrics). PostHog receives no Box name, requested username or image name from these requests.

Organization requests add no organization name, invited email address, role or permission. The organization's name goes only on its [profile](#organization-names). Any event can also carry the acting person's [account facts](#account-facts).

Creating an organization and accepting an invitation happen before membership exists. Both take the organization from the successful answer, and their failures name only the person.

Deleting an organization is not measured: the analytics choice of its creator can no longer be looked up.

### Querying Activity in PostHog

The producer uses the existing `POSTHOG_API_KEY`, `POSTHOG_HOST` and `POSTHOG_ENVIRONMENT` settings.
Cloud deployments set `POSTHOG_ENVIRONMENT` to the deployed stage name on both AWS and GCP.
Without the key or host, analytics is disabled while business operations and operational logs continue.

The API sends eligible events to `POST /i/v1/analytics/events` on the regional ingestion host.
For a custom `POSTHOG_HOST`, the proxy must preserve the compressed body, project token in `Authorization`, `PostHog-*` headers and per-event results.
Business events without a user ID set `options.process_person_profile` to `false` to avoid creating a person for a system actor.

Product analytics is on by default; a saved "off" withdraws it.
An organization inherits its recorded creator's choice, so an event is dropped when the member or the creator saved "off".

Events keep their user distinct IDs, so they join the person the Console identifies with the same OIDC subject, including that person's earlier boxlite.ai visits.

Masked [Console recordings](#console-recordings-relay) and redacted errors default to on unless the member or creator disables usage or the corresponding feature.
Signup attribution defaults to on unless either person disables usage or attribution.
An unknown subject or an unavailable decision produces no PostHog event.

Operational logging, metering and functional flag evaluation run independently.

Each event gets an asynchronous consent check and, if eligible, one HTTP attempt. Only ordinary usage events share concurrent reads for the same subject.
Only messages needing a SQL lookup count towards the per-process backlog. Set `POSTHOG_CONSENT_BACKLOG_LIMIT` in the mstage API group to override the default of 1,000. Each excess message increments `posthog_consent_backlog_dropped_total`.
Up to two SQL consent reads run concurrently on a pool of at least three connections, one on a pool of two, and none on a pool of one.
The SQL slot is released after the query. HTTP deliveries have no application-level concurrency limit.
For usage events, Redis caches organization creators and user preferences for 30 seconds. A cache miss reads PostgreSQL before the PostHog transfer.
Saving a choice invalidates that user's cache entry, and linking accounts invalidates the moved organizations' cached creators. An in-flight transfer may finish after withdrawal. A stale cache entry expires within 30 seconds.
The Console reads membership and effective consent together when loading organization preferences. A saturated consent backlog or unavailable Redis, database or transport can lose optional analytics. Retention follows the PostHog project.

An account or organization missing from PostgreSQL is never cached. A signup checks consent before its transaction commits. A cached "missing" answer would also drop the `user.registration` success event sent after the commit.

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
| Sign-in              | `properties['auth.new_sign_in']` on `user.login`: `true`, or absent when unknown         |

Always filter `properties.activity_schema = '1'` and the exact configured producer environment, including
nested queries. `cloud.api.operation` events are not Activity rows.
Organization-scoped events also carry the existing `organization` group. Unknown people use namespaced
anonymous/platform distinct IDs with person profiles disabled; do not treat those IDs as people.
`user.login` has no organization: associate it only with users observed in the requested organization
and time window. Registration has an organization only on success.

For steps, select the fields above, group equal steps per minute, and request the UI limit plus one
to report truncation. Include requested/exception outcomes plus successes for `org.active`, `org.balance_exhausted`, `org.balance_restored`, `box.open`,
`user.login` and `user.registration`; ordinary success records confirm requests already listed.
Only requested outcomes contribute to operation totals. Preview presence remains anonymous and sampled.

### Sign-ins and renewals

Every token the API sees for the first time writes one `user.login` to the log. PostHog receives it only when a person signed in to get that token.

| Token issued after | `auth.new_sign_in` in the log | PostHog |
| --- | --- | --- |
| Signing in to the Console, the CLI or an MCP client | `true` | `user.login` |
| A renewal, or a second Console tab or private port preview [after 15 seconds](../infra/docs/identity-and-mail.md#sign-ins-and-renewals) | `false` | Nothing |
| Any other identity provider, or an older Auth0 policy | Absent | `user.login` |

The [Auth0 login policy](../infra/docs/identity-and-mail.md#sign-ins-and-renewals) decides and puts the answer on the token as `https://boxlite.ai/new_sign_in`. It never affects access.

Keep renewals in the log: [the retention policy](#retention-policy-reads-and-login-activity) reads them as people coming back.

### Account facts

A blocked or lost browser request can leave a PostHog person without a name, and API-only users have no browser.
So one delivered event per user every 24 hours also sets these person properties through `$set`:

| Property | Value |
| --- | --- |
| `email`, `name`, `email_verified` | The BoxLite account's current values; an empty email or name is omitted |
| `signed_up_at` | When the account was created |
| `sign_in_method` | The connection part of the OIDC subject, such as `github` |
| `organization_count`, `owns_organization` | Current memberships, and whether any has the owner role |

The consent check runs first. A member who turned usage analytics off shares no facts, and a creator's refusal covers events tied to the organization.
`user.login` belongs to no organization, so only the member's choice applies.

Redis key `analytics:account-facts:<user id>` marks the window. If the database read or the delivery fails, the API deletes the key and a later event tries again. If Redis cannot claim the key, the event goes out without facts.

A timeout can hide a delivery that PostHog accepted, so a second event can repeat the facts within the window.

Nothing deletes the PostHog person when an account is deleted. Whoever handles the deletion must also find the user ID under **People** in PostHog and delete the person with their events and recordings.

### Organization names

The first approved `org.active` event per organization every 24 hours also sends `$groupidentify`. PostHog then shows names instead of bare IDs.

The group properties are `name`, `created_at`, `is_default_for_creator`, `use_case` and `environment`. They are read from PostgreSQL at that moment, so renames arrive too.

`use_case` is the organization's saved [onboarding answer](#console-onboarding-analytics). It is left out when there is none.

Redis key `analytics:organization-facts:<organization id>` marks the window. If the database read or the delivery fails, the API deletes the key and later activity tries again. If Redis cannot claim the key, no name is sent.

`org.active` needs a member request, so an organization with only tunnel traffic can stay unnamed. `POST /api/organizations` also identifies the new organization right after creating it.

#### Organization plan

With billing configured, the same event also asks Commerce for the organization's plan and sets two more group properties.

| Commerce answers | `plan` | `plan_status` |
| --- | --- | --- |
| No live plan | `none` | `none` |
| `past_due` or `canceled`, also after a failed trial | The plan's name | The same status |
| `active` with a trial that has not converted | The plan's name | `trialing` |
| `active` otherwise | The plan's name | `active` |

- The request has two seconds and holds no database connection.
- Redis key `analytics:organization-plan:<organization id>` marks its own 24-hour window, so a billing failure never delays the name.
- An error or a malformed answer sends nothing and deletes the key. PostHog keeps the earlier value until later activity succeeds.
- An organization that leaves keeps its last plan. Filter a chart to active organizations before comparing plans.

### Console onboarding analytics

Filter `console_onboarding_step` by `action` for Quickstart interactions. Use `selection` to break
down the deployment mode, SDK tab or template. The Quickstart template picker records
`quickstart_template_create_click` when the user clicks Create Box.

The Console's welcome dialog records no clicks. Saving its answer with `PUT /api/organizations/<id>/onboarding` sets `use_case` on the organization group. Break down a chart by that property to compare groups.

- The value is one of the [fixed use cases](../shared/onboarding-use-cases.ts). The free-text note never leaves PostgreSQL.
- Nothing is sent when the saving member or the creator has turned usage analytics off.
- If someone changes an answer during the daily refresh, PostHog can show the old one until the next refresh.

Welcome actions such as `org_name_submit_click`,
`use_case_selected` and `starter_sub_click` appear only in earlier events, which the shared contract
still accepts and queries still return.

`console_control_click` covers a click on a control with a listed [action](../shared/console-analytics.ts), or on a link to another Console page. Other clicks send nothing. To measure a new control, give it a `data-console-action` and add the action to that list.

**Usage analytics** controls Console clicks and pageviews grouped by organization ID in the `organization` group.
After a successful preference write the Console reads the effective decision for the current organization again.
The API checks member and creator preferences before delivery.

### First-party PostHog proxy

`/ingest/*` on the Console origin (for example `https://app.boxlite.ai/ingest`), outside the `/api` prefix, carries the Console's posthog-js traffic to PostHog. It mirrors a reverse proxy, so ad blockers that drop the PostHog host don't drop `$identify`. The name follows PostHog's proxy docs, which advise against paths such as `/ph` or `/posthog` that blockers match.

The Console must call it on its own origin. The public API host prefixes every path with `/api`, so `/ingest` there returns 404. In local development, the dashboard's Vite server forwards `/ingest` to the API, like `/api`.

| Path | Upstream |
| --- | --- |
| `POST /ingest/e`, `/i/v0/e`, `/batch`, `/flags` | The regional ingestion host for `POSTHOG_HOST` |
| `GET /ingest/array/<project key>/config` | The regional asset host, for the configured key only |
| Anything else, including recordings (`/s`) | 404, nothing forwarded |

The proxy needs no credentials. Browsers whose account saved "off" opt out before sending.

Both this proxy and the recordings relay forward `v=4` for typed flag values and `v=2` for older clients.
They discard unknown flag versions.

Before deploying the Console, verify that every serving API forwards both versions on `/ingest/flags/` and `/api/analytics/organizations/<id>/posthog/flags/`.
Rolling back the Console leaves the loaded SDK running in open tabs.
Keep both flag routes on APIs that forward v4 until those tabs reload the reverted Console or close.

It forwards only the body and content type, with an 8 MB cap. It never forwards cookies, authorization or the client address, and it sets `ip=0`, so PostHog records no geolocation. It returns PostHog's status and `Retry-After`, so posthog-js backs off when rate-limited.

### Console recordings relay

The Console sends batches under `/api/analytics/organizations/<id>/posthog/` with the member's JWT.
The relay checks membership and drops ineligible batches with HTTP 204 so posthog-js does not retry them.

| Endpoint | Data | Required decision |
| --- | --- | --- |
| `POST s/` | Masked snapshots | Neither the member nor creator has disabled recording |
| `POST e/`, `POST i/v0/e/` | Redacted browser errors | Neither has disabled reports and the Console declares the redacted format |

posthog-js starts with `e/` and moves to `analytics.endpoint` from PostHog's remote config, which is `/i/v0/e/` today.
Both paths run the same checks and forward to PostHog's `/e/`. An address missing from this list returns 404, and the SDK drops those reports.

After a release, trigger an error in the Console. PostHog should show a `$exception` event whose `$current_url` is a Console page.

Each batch needs a fresh database check, a known creator and usage enabled for both people.
`GET /api/analytics/organizations/<id>/consent` returns the member's own `recording`, `reports` and `signup` choices.
Use `usage`, `recordingEnabled`, `reportsEnabled` and `signupEnabled` for effective organization decisions.

All four features default to on for new and existing accounts without saved refusals. Earlier recording-only withdrawals that deleted the row receive the same defaults.
The table shows effective choices after combining both accounts.

| Usage | Recording allowed | Errors allowed | Signup allowed | Features eligible alongside usage |
| --- | --- | --- | --- | --- |
| Off | Any | Any | Any | None |
| On | No | No | No | None |
| On | No | No | Yes | Signup |
| On | No | Yes | No | Errors |
| On | No | Yes | Yes | Errors, signup |
| On | Yes | No | No | Recording |
| On | Yes | No | Yes | Recording, signup |
| On | Yes | Yes | No | Recording, errors |
| On | Yes | Yes | Yes | Recording, errors, signup |

`PUT /api/analytics/preferences` changes one account switch per request.
For example, `{"setting":"signup","enabled":false,"version":2}` stops signup attribution alone.

| Action | Effect |
| --- | --- |
| Enable `recording` or `reports` with usage on | Enables just that feature. Only an explicit reports grant records a grant time. |
| Repeat an enable or change another switch | Preserves an active error grant's start time |
| Disable `reports` and enable it again | Starts a new error grant at the later decision time |
| Disable `usage` | Stops all four features, preserves individual switches and clears the explicit grant |
| Restore `usage` | Applies each saved switch or its default |

Older Consoles receive `enabledFrom` only when both people explicitly granted reports at the current version and both browser features are eligible. Its value is the later error grant time.
Otherwise the API returns null.

Older Consoles use `PUT /api/analytics/consent` to combine choices. Existing rows do not identify which Console wrote them, so the upgrade protects all of them.
For new rows, the first independent save through `PUT /api/analytics/preferences` turns on the same protection.

| Combined choice | New rows before an independent save | Protected rows |
| --- | --- | --- |
| `false` | Disable usage | Disable usage |
| `null` | Enable usage alone | Keep usage off if disabled. Otherwise disable recording, reports and signup. |
| `true` | Enable usage, recording and reports. Preserve signup. | Keep all saved choices. |

For example, a delayed combined grant cannot undo a creator's independent recording refusal. Use the updated Console to re-enable a protected feature.

#### Rollout and rollback

Use only synthetic accounts and a local collector. Keep these drafts out of real-user releases pending review of consent requirements, notices and eligibility controls.
Keep the [preference schema](../../docs/contributing/architecture/platform/schema.md#console-analytics-preferences) during rollback.

Before enabling collection for real users, review the [proposed notice](../dashboard/console-privacy-notice.md), retention and any required consent controls.
Notify affected users by email or in the Console before the change takes effect, as [section 11](https://boxlite.ai/legal/privacy) requires.
Align `LEGAL_PRIVACY_VERSION` and `LEGAL_PRIVACY_URL` with the published policy before the first upgraded instance accepts traffic.

[Registration consent](#registration-consent) covers new accounts. Updating the version does not prompt existing users again or collect separate permission for replay.

1. **Migration** — Pause both preference write routes and error forwarding. Apply the [grant restriction](src/migrations/pre-deploy/1797868800000-restrict-legacy-grants-migration.ts) after the recording migration, including on databases that already have the recording columns. Neither migration starts collection.
2. **First activation** — The first API instance with the new defaults can accept eligible snapshots, errors and signup claims. Resume writes and error forwarding only on instances enforcing both the grant restriction and the error format.
3. **Mixed versions** — Route scoped reads, both preference routes, both relay paths and signup requests only to upgraded instances. Complete the API rollout before deploying the Console.
4. **Staging** — Verify a sampled synthetic replay on `s/`. Verify redacted errors on the path the remote config selects, `e/` or `i/v0/e/`. Check that old tabs receive 204 for error batches without reaching the collector.
5. **Incompatible rollback** — Revert the Console first. Suspend consent reads and writes, replay and error forwarding, signup intake and dispatch before restoring an incompatible API. Keep them paused until every instance enforces all choices.

During rollback, keep [both flag routes](#first-party-posthog-proxy) compatible with open Console tabs.

#### Relay traffic

The authenticated `e/` and `i/v0/e/` routes require `X-BoxLite-Error-Format: redacted-v1`. Missing or unknown formats get HTTP 204, including other events sharing those routes in older tabs.
The marker identifies Consoles that redact errors before sending them.

The relay streams the body without inspecting its fields and strips the marker before forwarding. A client that falsely declares the format can still send arbitrary fields.

While recording or reporting, posthog-js sends all its traffic to the relay, because its request headers carry the bearer token. `POST …/flags/` therefore forwards flag evaluation for any member without a consent check. `GET …/array/<project-key>/config` forwards the hourly remote-config refresh and accepts only the configured `POSTHOG_API_KEY`.

Forwarding rules:

- **Body:** streamed with its `Content-Type` only. No cookies, `Authorization` or client address reach PostHog. The relay paths skip the global JSON parsers, so the original bytes are forwarded.
- **Query:** rebuilt with `ip=0` plus the known `compression`, `v` and `only_evaluate_survey_feature_flags` values. Anything else the client sends is dropped.
- **Limits:** bodies over 8 MiB get 413, and an upstream failure or 10-second timeout gets 502.
- **Response:** PostHog's status and `Retry-After` come back unchanged, so posthog-js backs off when rate-limited.
- **Hosts:** PostHog Cloud app hosts in `POSTHOG_HOST` map to their regional ingestion and asset hosts, as posthog-js does. A self-hosted host is used as-is. Without `POSTHOG_API_KEY` the routes return 404.

### Signup attribution

The Console keeps the first eligible source in the current tab for up to 24 hours. At a signup entry it checks `utm_source`, `ref`, the hostname forwarded by the website, then the browser’s external HTTP(S) referrer. An untagged link from X can produce `x.com` or `t.co`, depending on the hostname the browser supplies.

Use public campaign labels for `utm_source`, `ref`, `utm_medium`, `utm_campaign` and `utm_content`. Each label may contain 1–64 ASCII letters, digits, underscores or hyphens and must start with a letter or digit. For example, `spring_26` is valid.

The Console and API reject labels with BoxLite API key or tunnel token prefixes. Other identifiers can fit the same format, so keep personal identifiers and secrets out of campaign links. For browser referrers, the Console keeps only the external hostname and skips login callbacks.

Signup attribution has its own switch. After a fresh organization read returns `signupEnabled: true`, the updated Console submits the pending source to `POST /analytics/signup-source`. Older Consoles wait for a combined grant.

The API checks the account's preferences, creation window and creator-owned default organization.

The API accepts one eligible claim per account, including across UTC midnight and concurrent tabs. It inserts or updates a preference row atomically, preserving saved decisions, then submits `signup_attributed` with `signup.source` and `signup.source_type` for best-effort delivery. A delivery failure after the claim can therefore leave the signup unattributed.

Before sending, the API reads each subject from PostgreSQL without reusing cached or pending reads.
This check respects committed withdrawals even when Redis invalidation fails.

```text
Withdrawal first    API saves refusal → dispatch reads refusal → drop signup event
Authorization first Dispatch reads permission → send starts → API saves refusal → transfer can finish
```

Filter the API's info logs by `event.name = signup.attribution`. The `received` outcome lists the
validated source and source type, plus medium and campaign when present. The API emits it after a successful claim and before delivery.

The `skipped` outcome includes a `reason` and `sending` marks the HTTP request start.
The API logs `delivered` with the 2xx `http_status` only after the SDK processes the response successfully.
A dropped event or unreadable result produces a warning even on HTTP 200.

Query visibility depends on subsequent ingestion.

A refusal, account switch or expiry discards the pending source. Earlier page visits and clicks are never replayed.

#### HubSpot visit linking

With marketing consent, boxlite.ai adds its HubSpot visitor token to Console links as `#bl_hs=<32 hex>`. The Console keeps it like a signup source: it binds to the first account and holds while the decision loads. It drops on refusal, sign-out, another account or after 24 hours.

Once `signupEnabled` is true, the Console posts the token once to `POST /analytics/organizations/:organizationId/hubspot-signup`. The API then claims the send in one database statement. The claim succeeds only when all of these hold:

- Usage and signup choices are on for the member and the organization creator.
- The user record has a verified email, and the account is under 24 hours old.
- `product_analytics_consent.hubspot_claimed` is still false for the account. The claim sets it to true.

So an account's email goes to HubSpot at most once, across tabs, organizations and API instances. A refusal saved before the claim starts prevents the send, and a later one can lose the race. A failed send is not retried.

With a claim, the API submits the record email and token to the HubSpot Forms API secure endpoint. HubSpot attaches that browser's earlier boxlite.ai visits to the contact. The browser never supplies the email.

```mermaid
sequenceDiagram
    participant W as boxlite.ai
    participant C as Console (browser tab)
    participant A as API
    participant D as PostgreSQL
    participant H as HubSpot Forms API
    W->>C: Link with #bl_hs=token
    C->>C: Check referrer, keep token, strip it from the URL
    C->>C: Sign-in binds token to the account
    C->>A: GET the organization's consent
    A-->>C: signupEnabled
    alt signupEnabled is true
        C->>A: POST hubspot-signup with token (once)
        A->>D: Claim the send if still allowed, verified, new and unclaimed
        opt HubSpot configured and claim accepted
            A->>H: Submit record email and token (3-second timeout)
        end
        A-->>C: 204
    else Refused
        C->>C: Drop token
    end
```

| Setting | Meaning |
| --- | --- |
| `HUBSPOT_ACCESS_TOKEN` | Secret. A HubSpot service key or private app token with the `forms` scope. mdeploy accepts only a [secret reference](../infra/docs/configuration.md#hubspot-signup-linking) |
| `HUBSPOT_PORTAL_ID` | Numeric portal ID |
| `HUBSPOT_SIGNUP_FORM_ID` | GUID of a HubSpot form with an email field |
| `HUBSPOT_REGION` | Portal region such as `na2`; empty or `na1` uses `api.hsforms.com`, others `api-<region>.hsforms.com` |

Without the token, portal and form, the route answers 204 and sends nothing. A HubSpot error or a 3-second timeout never affects the Console.

Filter info logs by `event.name = hubspot.signup`. Outcomes are `delivered` or `rejected` with `http_status`, or `skipped` with a `reason`: `not_configured`, `invalid_token`, `claim_not_accepted`, `claim_failed` or `unreachable`. Logs never contain the email, token or access token.

Roll out in this order: the Console and API first, then the HubSpot settings, then boxlite.ai starts adding `bl_hs`. An older Console ignores a fragment that doesn't start with `#bl_ph=`. It would leave `bl_hs` in the URL and hide `bl_referrer` from signup attribution.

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

## Organization usage per Box

`GET /api/organizations/{organizationId}/usage/boxes` answers the console's Billing → Usage card
with one organization's archived resource usage over `[from, to)`: organization-wide totals plus a
paginated per-Box breakdown ordered by CPU usage descending. Only organization owners may call it,
like `/concurrency`.

It reads `box_usage_periods_archive` only, so a running Box appears once its period closes (stop,
or the 24-hour rollover) and the archive job moves it. A period counts by the same rule as
`GET /v1/boxes/{boxId}/usage`: it must last longer than zero and pass the usage export's validation
(memory rounded to six decimals). A period Commerce later rejects stays in the archive and is still
counted.

`to` defaults to now and is clamped to now; `from` defaults to 30 days before `to`, and ranges may
span up to 92 days. Callers paginate with `page` (default `1`) and `pageSize` (default `20`,
maximum `100`).

Each total and Box item carries `cpuHours`, `memoryGibHours` and `diskGibHours`, rounded to six
decimals; `total` also includes `boxCount`. The endpoint returns pure metering quantities and does
not call Commerce or compute currency amounts—the dashboard multiplies these quantities by
Commerce's public `GET /usage-prices` list prices to display estimated costs.

Aggregation runs in PostgreSQL under a 5-second `statement_timeout`. More than 200000 periods in
the range answers 422, while per-Box pagination removes any Box-count cap. The query bounds `endAt`
on both ends (`endAt < to + 7 days`) so a historical range scans only nearby periods on the
`("organizationId", "endAt")` index. Periods roll over after 24 hours; a period open longer than
seven days, which needs the rollover job stalled for about six days, would be missed for ranges
ending before its last week.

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
qualifying token-use record as return activity, whatever its `auth.new_sign_in` says.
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

## Runner forwarding connections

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
File transfers and Agent event subscriptions use a second pair of agents with the same
bounds. Long-lived event streams leave the management pool available for submitting
turns and reading their state. A transfer holds its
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

## Speculative commercial admission

`BOX_CREATION_QUOTA_REDIS_ENABLED` and `BOX_CREATION_SPECULATIVE_CREATE_ENABLED` are
independent and default to true; set either to `false` to opt out. Speculative creation
requires both. A fresh create persists `creationAdmission=pending`, dispatches Runner creation, and
resolves Commerce concurrency and per-box limits concurrently with startup. A
warm-pool claim has no startup to overlap: it reserves quota only after every check
that can refuse the request, so a refusal never holds a slot, and persists
`creationAdmission=admitted` directly. A successful response still requires both
`admitted` and `STARTED`; checkpoint creation retains synchronous admission. The
pre-deploy migrations must run before the first deployment that serves traffic with
these defaults, and rolling back to a build without them reintroduces the mixed
fleet windows described below.

A request above a verified per-Box CPU, memory or disk limit returns `400 invalid_argument`.
Reduce the requested size before retrying. Reaching the organization's Box count limit
returns `429 resource_exhausted`. If Commerce cannot verify the requested size, the API
returns `503 upstream_unavailable`.

Only commercial checks move after dispatch. Authentication, organization and data
permissions, suspension, local validation, registry admission, image resolution,
and cold-pull accounting retain their existing boundaries. Proxy execution and
WebSocket attach reject pending/rejected Boxes before activity, resume, audit, or
Runner side effects. External created notifications and webhooks wait for the
separate admitted event; the internal created event still drives Runner dispatch.

`BOX_CREATION_SPECULATIVE_INFLIGHT_LIMIT` defaults to 100 per organization. A Redis
sorted set provides one atomic cross-instance reservation before persistence.
Success, rejection, and failure release the token once. Abandoned tokens are
removed after ten minutes during later admissions. This is a soft quota with a
bounded in-flight burst, not a hard limit on every transient resource.

Redis quota count, Box-ID hash, and readiness marker have no TTL. Atomic INCR and
Box-ID ownership protect the last slot. Definite rollback releases once; duplicate
IDs never release another owner's reservation. Unknown commit outcomes remain
for reconciliation. Reconciliation uses a renewable per-organization distributed
lease, and active observations carry timestamps so an old PG snapshot cannot remove
a Box admitted after that snapshot. Replicas do not repeat the same full repair.

The warm-pool claim releases a reservation only after the failed claim is proven
not to have committed. A lost compare-and-set proves its transaction rolled back,
so the release is unconditional. Any other failure does not, because a connection
lost after `COMMIT` was sent leaves the outcome unknown: the error path therefore
runs one indexed SELECT to confirm the admission, and releases only a reservation
whose admission provably never committed. When the admission had already committed
or the confirmation itself failed, the reservation is kept and the decision is
logged as a warning — a committed admission's slot is held by its real Box, and a
rolled-back claim's stale reservation expires through the five-minute reservation
grace, the same window a keep already costs. Both failure shapes are warned, so
their real frequency stays measurable.

Post-dispatch quota errors preserve their HTTP response but are not marked
`noEffect`, so replay cannot execute the same request as if nothing happened. Once
ADMITTED commits, later observation failures do not release quota or roll back to
REJECTED. Rejection persists before quota release and compensation scheduling.

Compensation coalesces per-Box work, with at most 16 active and 128 queued cleanups
per API process. PG remains the recovery source after queue overflow or process
exit. Any in-flight lifecycle Job blocks cleanup — create, start, checkpoint
restore, stop, destroy. A rejected Box with no such Job is destroyed whatever its
state: an intermediate state without a Job is an orphaned dispatch, not work in
progress. A leased ten-second worker
expires five-minute-old pending admissions, retries rejected work, and reports the
true rejected backlog and oldest age. Permanent Runner loss still has no cleanup
latency guarantee; this mechanism does not claim Runner-local self-destruction.

The admission migration uses a constant existing-row default, a nullable timestamp,
`NOT VALID` followed by `VALIDATE`, and a concurrent partial index. It runs without
an enclosing transaction and supports retry after partial completion. Deploy the
schema and workers before enabling speculative traffic. Rollback must drain or
retain ownership of pending/rejected work.

The first release presets the switches off before anything ships, so no replica boots
with the new defaults while its peers still run the previous release. Through mdeploy,
set the stage environment once, in the `api` group the deploy forwards to the API
process:

```bash
npm run mstage env set -- --stage <stage> \
  BOX_CREATION_QUOTA_REDIS_ENABLED=false \
  BOX_CREATION_SPECULATIVE_CREATE_ENABLED=false \
  RUNNER_DIRECT_CREATE_ENABLED=false \
  API_KEY_VALIDATION_CACHE_TTL_SECONDS=10
```

Then deploy through the mdeploy chain (`mbuild` / `mbuild-release` / `mdeploy-all`),
which delivers these keys with the stack. The legacy `deploy-infra.yml` workflow does
not forward them; do not deploy this rollout with it. Once every replica runs the new
release, remove all four keys with `mstage env del` so the defaults take over. The
10-second validation TTL exists for this rollout: it bounds the cross-version API-key
cache skew described in the migrations README and leaves with the other keys.

Disabling `BOX_CREATION_QUOTA_REDIS_ENABLED` also stops tracking and
reconciliation, and the quota keys carry no TTL. Boxes created or destroyed
meanwhile are not counted, so a re-enable trusts the stored counts until the
per-minute pass rebuilds every ready organization from PostgreSQL. Re-enable
behind a hard ceiling only after flushing `box:quota:*`: the next admission then
initializes from PostgreSQL instead of the stored count. The same window exists
while the fleet runs mixed during a rollout or rollback: replicas with the flag
off admit without touching the counters the enabled replicas enforce, so
oversell is possible until every replica agrees — flip all replicas together or
drain in between.

Run `make test:apps:api TEST_FILES='speculative-create-admission|box-creation|creation-admission|create-exec-defaults|box.service|boxlite-proxy.controller|boxlite-ws-proxy.service|notification.service|webhook-event-handler'`.
Set loopback `DB_*` and `REDIS_*` for the real PostgreSQL/Redis quota and migration
suites. The quota suite takes Redis logical database `2 + (process.pid % 14)` — keeping database 1, which the API's throttler uses, out of the flush — and flushes
it; a pid-stamped run lock on database 0 keyed by that database turns a parallel run's
pid collision into an explicit failure instead of one run flushing the other's quota
state, because the scheduled reconciliation repairs every ready organization in the
database it sees.

## Mutation auditing

Business writes use `@Audit`. By default, the interceptor creates a stable audit UUID and
queues the pending insertion without waiting for PostgreSQL before invoking the handler;
the outcome write uses the same ordered path. This is best-effort auditing: an insertion,
completion, or queued-command failure is logged without changing the business result, and
process termination can lose queued writes. Set `AUDIT_ASYNC_WRITES_ENABLED=false` to
insert the pending row before the handler and refuse the mutation when that insertion fails.
Completion failures after a successful insertion leave a pending row for reconciliation;
audit status is the HTTP outcome, not an execution's exit code.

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

The TypeORM audit list read caps its reported total at 10,000 instead of counting
every matching row first. Totals within the bound stay exact; past the bound the
response sets `hasMore` and the dashboard keeps sequential paging working beyond
the capped page.
Leaving an organization targets that organization; linking or unlinking an account
targets the secondary `provider|userId`. Invalid identity fields leave the target empty.

Proxy operations use response completion: `finish` records the response status;
`close` before completion or a response error records unknown (`0`). Completion is
claimed once before persisting, and its listeners are removed. A client disconnect
while the initial insert is pending prevents forwarding once that insert returns.
`finish` confirms server-side transmission, not client receipt.

Before forwarding, response-completion audits acquire a five-minute database lease,
renewed every minute. In synchronous mode the pending row's INSERT initializes that
lease in PostgreSQL, so no separate lease write precedes the handler. Asynchronous
mode enqueues the initial lease renewal with the batched INSERT, so the lease becomes
effective when that flush lands rather than before the handler runs. Active uploads and
streaming responses remain pending beyond 30 minutes. A failed renewal closes the
response in synchronous mode; asynchronous mode records unknown without destroying the
response. A crashed owner's expired lease allows the usual age-based reconciliation.
Completion stops renewal and conditionally updates only the still-pending, unexpired
row, so a late response cannot overwrite an unknown result or recreate a published
record. In synchronous mode, initial audit insertion and lease acquisition share one
five-second deadline before the handler is called. Later renewals and result writes
each have their own five-second deadline. Pre-handler acquisition failures and database
timeouts return 503 without invoking the handler; unexpected audit failures return 500.
Result-write failures log their cause and preserve the handler's result; in
asynchronous mode so do acquisition failures.
Deploy the additive lease-column migration before the API; all reconcilers must be
upgraded before this protection applies. Remove new API writers before rolling back
the column.

Audit metadata excludes command arguments, including the entire `cmd` and `entrypoint`
fields on Box creation, as well as file contents, SSH secrets, tunnel tokens,
attach tickets, and raw configuration bodies. Terminal resize, file download, metrics,
runner/box/job callbacks, preview readiness and access exchanges, and onboarding helpers
receive no new audit. Webhook callback saves, removals, tests and signing secret
requests record the organization ID. Audit metadata omits callback URLs and secrets.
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
pool, the audit worker and the dedicated migration lock connection. Shared-pool
size remains controlled by `DB_POOL_MAX`.
The driver removes expired queued acquisitions even while every connection is occupied.
The acquisition timer starts when each connection is requested, independently of the
shared HTTP audit deadline: driver cleanup can finish after the caller has timed out.
Late acquisitions are released without executing SQL. Time limits bound waiting duration,
not the number of queued requests under arbitrary load.

For example, 100 synchronous audit requests can reuse a smaller connection pool; requests
wait for available connections within their deadlines. If initial insertion takes four
seconds, about one second of the shared request deadline remains before forwarding must be
refused.

```text
Synchronous:  HTTP request -> audit insert with lease -> handler -> result audit
                              <--- shared five seconds -->          < five seconds >
                                     expiry -> 503, no handler

Asynchronous: HTTP request -> handler -> response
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

## Direct CREATE_BOX dispatch

Direct dispatch defaults to enabled. Set `RUNNER_DIRECT_CREATE_ENABLED=false` to
use long polling for every organization.

A fresh CREATE_BOX can go directly to a READY v2 Runner with an `apiUrl` and
`direct-create-v1` in its latest heartbeat. Extended requests also require
a Runner that supports the requested outbound policy.

The API inserts the job as `IN_PROGRESS` and sends it to the authenticated
`POST /internal/jobs/:jobId/direct-create` endpoint. The Runner registers the
job ID and starts background processing before returning 202. Other eligible
work, including checkpoint recovery, uses `PENDING` insertion, Redis notification
and long polling.

The API sends the direct POST once. A Runner response outside 202, 404, 502, 503 and 504
marks the job FAILED under the same transaction guard as completion.
This frees the Box's incomplete-job slot for a retry.

The sync loop writes the Box error state once. The tenant sees neither internal
identifiers nor the raw AxiosError.

If persisting the FAILED row
itself fails, the job stays
`IN_PROGRESS` and the create call resolves, leaving convergence to the callback or the
stale-job sweep. A failure that provably left no intake behind — a connection that was
never established
(refused, unresolvable, unroutable, failed TLS handshake or certificate verification), or
the runner answering 404 (route missing, e.g. a rolled-back binary) or 503 (stopping, or
direct-create capacity full) — returns the job to `PENDING` with a warn log
(`box.direct_create_fallback`) and the normal Redis notification, so the long-poll chain
takes it over.

A timeout, reset or gateway 502/504 can leave delivery uncertain. The job stays
`IN_PROGRESS` and the Box advances to `CREATING` pending a callback or the stale
job sweep. The Runner uses a bounded process-local cache keyed by job ID to
retry an unconfirmed callback without repeating native creation.

The startup scan runs once and skips jobs marked `directDispatching`. Ordinary
creates clear this flag on acceptance, ambiguous delivery or requeue, and
can adopt an existing Box through `runtime.GetOrCreate` on replay.

Extended creates retain the flag after a direct 202 or ambiguous delivery.
A polled extended create or start also sets the flag on claim. The Runner
must acknowledge execution before the API clears it.

The recovery listing and job detail route check the calling worker's
capabilities. Extended jobs require `extended-outbound`. Applying a native
IPv6 rule also requires current dual-stack support, while exporting a source
archive only preserves the policy.

Workers declaring capabilities must include `checkpoint-migration` for
migration jobs. Older workers that omit the declaration can still retrieve
ordinary jobs. Unacknowledged startups expire through the sweep.

A restarted Runner fails an acknowledged attempt if it cannot confirm the
outcome. See [Extended startup attempts](#extended-startup-attempts).

The replay listing only
excludes flagged rows once every API instance runs this version. During a rolling
deploy, an older API instance still lists direct-dispatched rows to a Runner that
restarts, so a row whose dispatch has not resolved can re-enter the restarted
runner's replay. Deploy all API instances first, then roll the Runner restarts, so
every replay runs against the filtered view.

Turning the switch off affects only new jobs. The job completes through the same
callback as polled work, so completion handling and recovery are unchanged.

## Box creation and readiness

### Idle shutdown for new Boxes

**Breaking change.** New Cloud Boxes keep running when the request omits
`auto_stop` or sets it to zero. Running Boxes may continue to incur charges.

Set `"auto_stop": 900` to restore the 15-minute idle timer. Positive intervals
must be at least 60 seconds. Work inside the guest alone does not refresh the
activity timestamp.

Fresh creates and warm-pool assignments both apply the caller's policy.
Hosted Apps use the same default unless `CLOUD_APP_AUTO_STOP_SECONDS` is configured.

Existing Boxes and checkpoint restores keep their saved intervals. The database
migration changes only the default for future inserts, including on rollback.

A positive `auto_delete` only applies to stopped Boxes. With wake on access
enabled, a preview request can restart a stopped Box. Delete a disposable
preview Box when finished.

### Startup and recovery

`POST /v1/{prefix}/boxes` returns HTTP 201 once the stored Box state reaches `STARTED`.
A request that reaches the [Box startup timeout](#box-startup-timeouts) can use
the returned `boxId` to observe that same Box. The explicit start endpoint also
waits for readiness.

Creation and startup use the same image pull classification for ordinary and
extended outbound policies. If the Runner supplies no error code and the API
can explain a registry refusal or missing image, it records `image_pull_failed`.
A generic startup failure alone cannot identify a failed pull.

The Listener retains the original ID and registers a JIT runner after it observes
`running`.

A Box can finish starting after a timeout, so check its ID before retrying.
If the response was lost, list the organization's Boxes and verify the original
request before adopting a Box by name. Stop or remove unwanted Boxes explicitly.

Ordinary fresh UNKNOWN v2 inserts carry their committed Box and a null checkpoint
snapshot into CREATED reconciliation without a separate lifecycle-manager SELECT.
The CREATE_BOX Job INSERT itself checks the Box lifecycle and committed
`updatedAt` millisecond range; a superseded snapshot inserts no Job and cannot
dispatch either direct or polled work. Secret-credential issuance shares the Job
transaction and rolls back with that conflict. A committed DESTROYED event on a
v2 runner reuses the same snapshot for its DESTROY_BOX Job INSERT under the same
lifecycle check; a v0 runner re-reads the live Box instead and stops when a
checkpoint job is active or the desired state has moved on. v0 fresh creates,
checkpoint recovery, non-UNKNOWN create events, and ARCHIVED or already
DESTROYED boxes retain the fresh checkpoint-state read because they do not have
this INSERT fence.

### Creation quota index

Limited creates use PostgreSQL transaction locks and count committed Boxes in a
separate `READ COMMITTED` statement after locking. Cached Box data cannot admit a request.
Older API instances, warm-pool claims, checkpoint restores, and other callback-based
creates take the original organization lock exclusively. This PostgreSQL lock path runs
only while `BOX_CREATION_QUOTA_REDIS_ENABLED=false`; it does not coordinate with the Redis
quota the replicas running with the flag on enforce, so the two paths must not run mixed
(see the rollout preconditions in the speculative-create section).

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

### Create and exec metadata I/O and cache consistency

Create and readiness responses reuse the Box's committed `updatedAt` as last
activity and skip image-preparation reads when create orchestration already knows
that value. State-notification conversion uses the event's `updatedAt` as well.
These paths must not add an activity or preparation query back into response DTO
conversion.

Cold lookups for the same Box, runner, or image share an in-flight read, and a
read that started before an invalidation cannot repopulate the local cache after
it. Proxy lifecycle admission bypasses cached Box reads, and the post-subscription
readiness gap check reads the cache first, deferring one uncached read behind a
two-second grace period that also fires when the cached entry is stale. Runner snapshots have a three-second local TTL, and invalidation
clears the local snapshot plus the shared entries when the version changes.
`getRunnerApiVersion` keeps a one-hour process-local read-through cache on top of
the shared one-hour query cache. Author tradeoff: invalidation of that layer is
per-writer-instance, so a version change written on another replica can stay
visible to this replica for up to an hour or until its own next cold read —
accepted because apiVersion is read on hot dispatch paths and almost never
changes.

Outside the exec-snapshot fast path, an already STARTED Box returns from
`ensureReady` before acquiring the lifecycle lock or re-reading the Box. Any
remaining resume wait and the full Runner lookup start together. Synchronous exec
uses that same full Runner row for its capability check, so it performs one Runner
lookup rather than separate narrow and full queries.

Runner placement caches the ten highest-scoring candidates for one second per
parameter set, with in-flight misses coalesced. Empty results are not cached;
eligibility writes clear the candidates immediately, while score-only changes
expire by TTL. `BoxStartAction` reads organization start metadata through the
existing `OrganizationAccessCache`. Runner state reports carry the full Box read
used for runner ownership into `updateState`, avoiding a second Box SELECT.
Closing an existing usage period is one indexed conditional UPDATE rather than a
SELECT followed by an entity save.

Lifecycle drift reconciliation runs once per minute by default;
`BOX_SYNC_STATES_CRON` overrides the cron expression. This reduces background
scan pressure but also lengthens the interval before drift is repaired.

Locked Box lookups bypass the shared in-flight read so one lock budget is never
shared across callers.

Digest and tag catalog lookups share one process-local LRU (10,000 entries)
whose entries do not expire by time: LRU eviction or an organization-level
invalidation retires them, and misses are cached like hits so a not-yet-pulled
ref costs one PG query until that organization's cache is invalidated. Local
catalog writes and image-related create failures invalidate the writing
instance's entries and carry the loader generation forward, so an invalidated
in-flight read cannot repopulate the cache; concurrent reads for one key share
a single in-flight load. There is no shared Redis layer and no cross-instance
invalidation broadcast: another replica keeps a stale tag resolution until its
own write/failure invalidation or LRU eviction, and the runner-side pull failure
path refreshes it on the next create. Author tradeoff: a tag resolution can pin
its digest indefinitely on a replica that sees no write or failure, accepted in
exchange for removing both the catalog JOIN and the per-create Redis epoch GET
from the hot path. Registry credential routes cache only the boolean
proxy-routing decision (never credentials) for 60 seconds per
organization/host/repository, coalesced while concurrent reads are in flight;
a credential addition or removal can take up to 60 seconds to affect proxy
routing.
Commerce box-count, resource-limit, and plan-catalog caches retain bounded
30-second windows, and a local entry promoted from a shared hit inherits the
shared record's remaining window; a plan missing from a cached catalog triggers one
coalesced catalog refresh before admission falls back to unlimited. Author
tradeoff: a Commerce-side change can take up to about 60 seconds to reach Box
admission for a subscription entitlement (shared window plus promoted local
window), and up to about 120 seconds for a plan-catalog edit — accepted to halve
the Commerce fetch frequency on warm replicas.

Response-audit INSERT initializes its lease with the PostgreSQL clock, so acquiring
the response lease does not issue a separate UPDATE. API-key `lastUsedAt` and Box
activity use bounded process-local pre-throttles before their existing Redis
coordination; a non-positive throttle TTL disables the pre-throttle entirely, so
every update buffers remotely. A Box-activity window is armed when the remote
attempt completes — including when another replica held the throttle lease, in
which case the window covers only the holder's remaining lease life (Redis
`PTTL`; a missing lease arms nothing) — so cross-replica contention cannot
suppress a write past the holder's expiry, and the next heartbeat after it
retries the remote path. Concurrent callers coalesce through the process
singleflight with an in-loader double-check. Author tradeoff: activity is
approximate telemetry. Failed writes are not cached locally, and a signaled
activity caller never shares another request's cancellation boundary. Runner
attach reuses only a
live, non-recovered execution already held by that runner. Missing, completed, or
recovered executions use the normal box-resolution and attach path; box mismatches
remain errors.

CREATE completion uses one PostgreSQL statement to lock the eligible Box row,
update it to `STARTED`, upsert last activity, and return both the new row and
previous state. Cache invalidation, events, and organization activity run after the
write. A completion that matches no eligible Box re-reads the row cold: a
create-timeout `ERROR` box whose job finished late on the runner is recovered
through the same guarded statement (`recoverFromCreateTimeout`, pinned to the
`Timeout while creating box` reason), and so is an `ERROR` box that a
reconciliation pass marked with the control plane's own words while answering
the runner transiently (`recoverFromReconciliationError`, guarded by the sync
error write's `runnerReported` false marker), and an already-`STARTED` box
only gets a missed `daemonVersion` backfilled; destroy intent, stop intent, and
a box reassigned to another runner keep the plain warn. A failure the runner
itself reported never recovers: the box row carries the runner's words
(`runnerReported` true, its own `recoverable` claim verbatim), and no completion
rewrites a create the runner said failed. The API recognizes a Runner report by
its boolean `recoverable` and string `errorReason`. It ignores any `runnerReported`
field in the report. A report with `code` and `errorReason` alone carries a
diagnostic code without claiming recovery or blocking late completion.
The stale-job monitor stores its plain timeout message so a
late completion remains eligible for recovery. The API classifies that timeout
as `engine_unavailable`.

TypeORM uses Redis key prefix
`typeorm:`; direct Box-cache invalidation must preserve that prefix and delete
every current and previous lookup-key variant, one DEL per key through a
pipeline so the batch stays Redis-Cluster safe.

A runner status callback dispatches its completion handler once per status
transition, judged against the row the status update locked. The exceptions are
the at-least-once terminal callbacks — a `CREATE_BOX` terminal callback
(`COMPLETED` or `FAILED`) and an `EXPORT_CHECKPOINT` terminal callback — which
dispatch on every delivery. Both create handlers' writes are conditional — the
state list narrows
to the create-time states, the job's runner must match, and a box with an
incomplete job for that runner is fenced off — so a repeat is a no-op, or the
retry that rescues a first delivery whose effect write failed, and a late
delivery cannot overwrite a box that has since entered a restart or a newer
attempt on the runner. The checkpoint receiver's writes run inside a
transaction guarded by the checkpoint's pessimistic lock and its
activeJobId/runnerId checks, so a redelivery after the effect landed is a
harmless no-op and a redelivery after a failed effect write is the retry that
un-sticks the box or the checkpoint. Author tradeoff: a `FAILED` delivery whose handler
throws is not retried, as for every other transition-gated job type.
The create handler reports whether its delivery wrote the Box row, and only
such a delivery releases the Box's state-change Redis lock: the create request
holds no lock across its job, so the lock under that key belongs to whichever
lifecycle operation holds it now.

Run `make test:apps:api TEST_FILES='box-activity|box.repository|box.service|box-state-waiter|job-state-handler|job.service.runner-status|runner.service|commerce-box-limit|image-|organization-box-limits|ttl-lru-cache'`.
Set the normal loopback `DB_*` variables to execute the real-PostgreSQL CTE cases;
without `DB_HOST`, that integration suite skips.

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
The shared stage is the exception: mdeploy pins its minimum in code, overriding its declaration.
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

The list probes the [partial index](src/migrations/README.md#hosted-ci-runner-inventory)
separately for the requested BoxLite organization and for untagged markers in the
hosted namespace. Historical rows skew the table-wide null fraction.

Ordering the null branch by `active_scope_organization` lets PostgreSQL seek that
group directly. Every null ties, so `WITH TIES` keeps all untagged markers until
the [Listener fills them](../libs/ci-listener/README.md#conditional-admission-writes).

The read-only list verifies each candidate's original scope
before reading the worker range through the `(namespace, record_key)` primary key.
The fixed `active-worker/%` prefix helps PostgreSQL estimate the number of workers.
The lower and upper bounds select only workers in the verified scope.

The query keeps each worker range tied to its scope and looks up each distinct
ledger Box ID by primary key. This avoids scanning unrelated Boxes when other
organizations have many active workers.

```text
active-scope/<scope> (organization or NULL) → scope/<scope> → check original organization
  → active-worker/<scope>/<worker> → box-native/<worker> → check scope
  → Box by original ID → check current organization and state → filter and page
```

The Box and its ledger entry commit together, so the list can show the Box
before the worker journal records its ID. A reservation alone has no row.

The page query returns the exact total. A page past the end counts the same
active candidates again. Historical ledger entries remain available for recovery.

Before rollout, compare visible Box IDs from the full ledger and the active
memberships in the same snapshot for each organization. Investigate any ID
missing from either set and repeat the check before deploying.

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
     'AddCiWebTarget1794000000000',
     'AddCiActiveScopeOrganizationIndex1798620000000',
     'AddCiActiveScopeOrganizationIndex1798621000000'
   );
   COMMIT;
   ```

3. Before starting the new API, run the complete
   [pre-deploy migration set](src/migrations/README.md#migration-scripts) with the same `DB_*` settings.
   These entries restore the connection tables, Listener journal, web OAuth
   fields, account selection, web target and active-scope index.
   Match exact names, including the dev expression-index migration, to preserve unrelated migrations with the same timestamp.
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

## Lifecycle and execution latency telemetry

The API records dual-track latency telemetry across the seven core lifecycle and execution operations (`box.create`, `box.start`, `box.stop`, `box.delete`, `box.exec`, `box.attach`, and `box.resume`), alongside millisecond stage histograms for creation orchestration, lifecycle acceptance, startup waits, auto-resume, runner proxying, job dispatch and completion, notifications, Commerce, audit writes, and external image/volume/secret boundaries. Each request is measured once with `performance.now()` from Node ingress (`request` or `upgrade`) to response completion (or `101 Switching Protocols` / pre-upgrade termination for `box.attach`), writing both `http.server.request.duration` (seconds, 18 explicit boundaries, with `30`, `60`, `120` and `300 s` above `10 s`) and one structured OpenTelemetry log record (`Body = 'http.request.completed'`, `ScopeName = 'boxlite.api.request'`) via `@opentelemetry/api-logs` into `otel.otel_logs`. Stage histograms use the corresponding 18 millisecond boundaries up to `300,000 ms`. Requests above 300 seconds fall into the overflow bucket. Completion logs for the seven operations retain the full duration. Non-target routes continue to record `http.server.request.duration` without emitting completion logs, and Pino stdout logs and PostHog business-event subscribers remain unchanged.

| Area                            | Histogram names                                                                                                                                                                                                                                                                            |
| ------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| HTTP interfaces                 | `http.server.request.duration` (s), `http.server.pre_route.duration` (s), `box_create_http_duration`, `box_exec_http_duration`                                                                                                                                                             |
| Lifecycle submission            | `box_service_create_duration`, `box_start_submit_duration`, `box_stop_duration`, `box_delete_duration`                                                                                                                                                                                     |
| Create orchestration            | `box_persist_available_runner_duration`, `box_runner_select_duration`, `box_created_event_duration`, `box_start_action_duration`, `box_runner_create_dispatch_duration`                                                                                                                    |
| Exec proxy and readiness        | `box_runner_proxy_setup_duration`, `box_lookup_duration`, `box_activity_update_duration`, `box_auto_resume_duration`, `box_auto_resume_start_duration`, `box_auto_resume_lock_duration`, `box_auto_resume_wait_stopped_duration`, `box_proxy_start_duration`, `box_runner_lookup_duration` |
| Runner HTTP upstream            | `box_runner_proxy_connect_duration`, `box_runner_proxy_ttfb_duration`, `box_runner_proxy_upstream_duration`                                                                                                                                                                                |
| WebSocket attach                | `box_exec_ws_auth_duration`, `box_exec_ws_lookup_duration`, `box_exec_ws_connect_duration`, `box_exec_ws_handshake_duration`                                                                                                                                                               |
| Startup wait                    | `box_state_wait_duration`, `box_state_subscription_duration`, `box_state_wait_dto_duration`                                                                                                                                                                                                |
| Job dispatch and completion     | `box_job_create_duration`, `box_job_notify_duration`, `box_job_status_update_duration`, `box_create_job_completion_duration`, `box_create_job_completion_update_duration`                                                                                                                  |
| State notification              | `box_state_notification_duration`, `box_state_notification_dto_duration`, `box_state_notification_publish_duration`                                                                                                                                                                        |
| Commerce and audit              | `commerce_box_limit_resolve_duration`, `commerce_box_limit_cache_read_duration`, `commerce_box_limit_fetch_duration`, `audit_create_duration`, `audit_update_duration`, `audit_pending_lease_duration`, `audit_pending_lease_complete_duration`                                            |
| Secret and Filestore boundaries | `secret_store_transfer_duration`, `secret_store_auth_duration`, `secret_store_http_duration`, `secret_credential_issue_duration`, `filestore_lookup_duration`                                                                                                                              |
| Image and volume resolution     | `image_admission_duration`, `image_resolve_duration`, `image_curated_pin_duration`, `volume_validate_duration`                                                                                                                                                                             |

The stage histogram labels are `component`, `method`, and `status` (`success`, `error`, or `timeout` where supported), plus low-cardinality attribution labels where stages are shared: `caller` (`create`, `start`, or `resume`) on `box_state_wait_duration`, `entry` (`ensure_ready`, `exec`, or `attach`) on `box_auto_resume*`, and `boxlite.exec.mode` (`sync` or `async`) on `box_exec_http_duration` and the runner proxy stages (`connect`, `ttfb`, `upstream`). On `http.server.request.duration` and `http.request.completed`, `http.operation` normalizes `/api/v1/:prefix/` routes (and pre-routing failures via a canonical-template allowlist) to `box.create` (including `checkpoint_id` creates), `box.start`, `box.stop`, `box.delete`, `box.exec`, `box.attach`, and `box.resume`; `box.exec` records `boxlite.exec.mode` (`sync`, `async`, or `unknown` when failing before body parsing); and `http.request.completed` classifies `outcome` into `success`, `accepted` (`202`), `timeout` (`408`/`504`), `client_error`, `server_error`, or `client_disconnect` while preserving `TraceId`/`SpanId` from the active request span. Box, job, organization, and secret identifiers never become metric labels. Most methods also emit a same-named OpenTelemetry span without the `_duration` suffix. `BoxManager.handleBoxCreatedEvent` and `BoxStartAction.run` retain their existing spans and add only these histograms.

Timing boundaries matter:

- `box.create_http` covers the create controller handler. Middleware and guards remain covered by the existing HTTP/Nest spans; `box.service_create`, persistence, and runner selection are nested below it.
- `box.exec.http` starts when a POST exec enters the controller and ends when the proxied HTTP response finishes, closes, errors, or rejects during setup, tagged with `boxlite.exec.mode` (`async` measures runner acceptance through `execution_id`, whereas `sync` spans command completion through the `200` response; the runner's `box.exec.wait` span measures process lifetime on the runner). `box.runner_proxy_setup` measures only lookup, admission, auto-resume, and runner resolution, ends at the middleware handoff rather than after the proxied response, and is nested below it. Client disconnects before `proxyReq` prevent forwarding or finish upstream timing as errors instead of producing late success samples. Finish/close/event duplication records only once.
- Ordinary exec activity updates are asynchronous and have no separate custom timer; their Redis operations remain visible through automatic instrumentation. `box_activity_update_duration` is retained only for preview-open observation. Commerce box-limit and resource-limit singleflight joins do not duplicate the loader's timer, and best-effort cache writes do not add a histogram. Resource-limit cache reads report `hit` only for validated, unexpired limits; missing, expired, malformed, and Redis-error paths report `miss`. Notification, job wake-up, and preview observation preserve their best-effort behavior while recording internal failures as `error` and preview deadlines as `timeout`.
- `box.runner_proxy_ttfb` starts at `http-proxy-middleware`'s `proxyReq` event and ends at `proxyRes`. `box.runner_proxy_upstream` starts at the same event and ends at the upstream response's `end`, early `close`, request/response `error`, or `timeout`; a client close before response headers finishes both as errors. `box.runner_proxy_connect` is its child and ends at connection establishment or reuse. These are direct upstream measurements, not estimates derived from `box.runner_proxy_setup`. Their histogram status is `success`, `error`, or `timeout`. Connection spans split agent wait, DNS, TCP, and TLS durations where those events occur and record socket reuse.
- `box.exec.ws` covers the actual Node `upgrade` path through client socket close/error. Its `box.exec.ws_auth`, `box.exec.ws_lookup`, and `box.exec.ws_handshake` children measure authentication, box/runner resolution (including auto-resume), and the runner's successful `open` event, non-101 response, exception, or early close. Telemetry has no independent deadline: if `AttachHandshake` terminates the attempt at 120 seconds, the existing error events record the actual elapsed duration as `error`, without a timeout label. `box.exec.ws_connect` is the handshake's child and ends when the upstream connection is ready or reused. Authentication and lookup operations also finish exactly once on early client close or the existing `AttachHandshake` termination. These paths do not pass through the Nest controller. The Runner's `box.exec.ws_resolve` and `box.exec.ws_accept` spans separate execution resolution/adoption from its Upgrade response. The root `box.exec.ws` span has no `box_exec_ws_duration` stage histogram because it spans the full WebSocket session until socket close.
- Only WebSocket upgrades count as `box.attach`. A plain GET to the attach URL records an HTTP 404 metric without an attach sample or completion log. Only `open` (101) records `success`, measured from Node `upgrade`.
- Attach refusals record the status sent to the client. For example, a Runner response of HTTP 200 without an upgrade becomes HTTP 502 with `outcome=server_error`. Timing includes reading the Runner error body and ends at client socket `finish` or early disconnect.
- HTTP `proxyReq` and WS `proxyReqWs` inject W3C `traceparent` from their captured operation contexts. Event callbacks retain those contexts explicitly instead of depending on a later `context.active()`. Span attributes include `box_id` and `execution_id` where known; these identifiers never become histogram labels. No output/data frame creates a span, metric, or additional log.
- `box.state_wait_dto` remains a child of `box.state_wait` when a Redis message or timeout invokes the waiter callback.
- `audit_pending_lease_complete_duration` includes an in-flight renewal wait and the terminal audit write.
- `box_job_status_update_duration` ends after the status update schedules asynchronous completion handling; use the completion histograms for that later work. A batched terminal status flush restores each updated Job's saved W3C `traceContext` around its own completion handler, so Jobs for different Boxes do not share the flush callback's trace. A missing or invalid saved context starts an independent root; batching still uses one conditional PostgreSQL update per flush (at most `JOB_STATUS_BATCH_MAX_SIZE` updates, sliced so a slow flush cannot grow the statement, and starting synchronously once the cap is reached so a burst cannot push the flush timer back) and retains the existing per-Job error handling. Identical status updates from the same runner for one Job share the flushed row and all settle; any other transitions flush sequentially in arrival order — only a contiguous leading prefix of identical updates joins a statement. With `JOB_STATUS_BATCH_FLUSH_ENABLED=false` each update runs its own statement outside the shared queue.
- `box_state_notification_publish_duration` records when the Redis publish Promise settles, although the notification handler does not await it.
- `secret_store_auth_duration` applies only to Google identity acquisition, not a configured development token. Secret Server spans retain operation status but suppress raw exception messages and stack traces.
- `filestore_lookup_duration` covers the actual Filestore lookup, rather than a cache hit.
- `secret_credential_issue_duration` records one issuance once, including when the public method opens its own transaction.

Create entry tracing also covers `auth.api_key_validate`, `auth.organization_access`, `audit.request_prepare`, warm-pool work, `box.repository_insert`, Region lookup, organization Box creation policy lookup, and Commerce resource-limit resolution. `DatabaseTelemetry` exposes PostgreSQL pool counts as `db_pool_connections_total`, `db_pool_connections_idle`, and `db_pool_requests_waiting`, plus `db_pool_connection_wait_duration` for pool acquisition. TypeORM query-cache reads use `typeorm.query_cache_read` and report `hit`, `miss`, or `stale`; these metrics observe the existing main-branch storage behavior without changing transaction or insert boundaries.

With `OTEL_ENABLED=true`, the API starts its SDK before importing Nest and creates one HTTP `SERVER` root before body parsing. It extracts Cloud Trace and W3C context, suppresses duplicate automatic incoming/framework spans, and records the standard `http.server.request.duration` histogram in seconds. Pre-header disconnects omit the response status, 4xx responses leave the server span status unset, and 5xx responses record `error.type`. `db.transaction` spans include TypeORM commit or rollback. Redis spans retain only the command name in `db.statement` and classify cache, state-notification, quota/admission, cleanup, and other operations without exporting keys, arguments, or values. Outbound HTTP instrumentation suppresses only ticketed attach upgrades, so single-use MCP attach tickets are not exported; other outbound requests remain traced. WebSocket attach upgrades start a separate `SERVER` root because they bypass HTTP middleware. A prepend Node HTTP `request` listener captures the earliest application ingress before Express. Each request exports an `http.request_pre_route` span, a `http.request.pre_route.duration_ms` route-span attribute, and the `http.server.pre_route.duration` histogram with the same low-cardinality method/route/status attributes. Joining this span with the Cloud Run request log separates Cloud Run-to-Node waiting, Node-to-route dispatch, and route execution for both create and exec.

`OTEL_SPAN_CI_LISTENER_ENABLE` (default `false`) controls whether the hosted CI Listener background loop exports spans. While `false`, `CiListenerService.start()` runs the controller loop — reconciliation, the compensation scanner and every Postgres or Redis span the instrumentations derive from it — under a context marker that the tracing sampler turns into `NOT_RECORD`, so none of them reach the exporter. Logs emitted inside the loop still carry `trace_id` / `span_id`, but with `trace_flags=00` and no matching exported trace, so they cannot be joined to traces. Webhook `receive()`, HTTP requests and every other service keep their spans. The sampler, rather than a non-recording parent span, is what suppresses the child spans: the `pg` and `ioredis` instrumentations gate on `requireParentSpan`, which only checks whether a parent span exists. Set it to `true` to trace the loop while investigating a scheduling problem; in production the loop's 1 Hz reconciler accounts for roughly 88% of exported spans, almost all read-only Postgres transactions. The hosted stack builds the API container environment from an explicit list in `apps/infra/stack/api.ts`, which does not forward this variable, so a deployed API always runs with the default until that list gains the entry.

Run `make test:apps:api TEST_FILES='create-box-instrumentation|api-timing-traces|proxy-telemetry|attach-handshake-telemetry|boxlite-proxy.controller|boxlite-ws-proxy.service|database-telemetry|cache-metrics|api-request-telemetry|tracing-startup|span-suppression|ci-listener.service|metrics.interceptor|preview.controller|http-telemetry|request-timing'` to verify the real in-memory OpenTelemetry histogram and completion-log contracts, including asynchronous publish, transaction recursion, create/exec parentage, response completion, upstream connection/TTFB/error/timeout, WebSocket 101 handshake truncation and pre-upgrade denial/timeout/disconnect boundaries, trace propagation, client disconnects, stage attribution (`caller`, `entry`, `boxlite.exec.mode`), database pool/cache/transaction behavior, HTTP request roots, and CI Listener span suppression.

The Backoffice OpenAPI reader (`otel_openapi_reader`) is intentionally restricted to `otel.otel_logs`, which allows querying `http.request.completed` completion records for exact percentiles while keeping `otel.otel_traces` and `otel.otel_metrics_histogram` isolated to `otel_reader` / ClickStack. See [the ClickHouse access guide](../infra/docs/clickhouse.md#optional-openapi-log-reader). A `503` from `/v1/telemetry/query` is an external Backoffice capability/configuration issue, not something the API's OTLP exporter can enable.

### Runner selection attribution

To count successful creates per runner, group successful `box.service_create` spans by `box.runner_id`.
This includes warm-pool claims. Count `box.runner_select` separately: it records a selection before
persistence, and a warm-pool hit reuses a runner without selecting one. The `box.persist_available_runner`
and `box.warm_pool_claim` child spans identify the runner involved in each attempt.

`findAvailableRunners` returns up to ten eligible runners ranked by availability score.
Each API replica sorts them by ID and keeps separate round-robin counters for ordinary
and privileged requests. Both start from the same randomized seed, with the privileged
counter one step ahead. Each selection advances only its own counter.

For example, suppose ordinary requests can use four runners and privileged requests can use two.
Even when requests alternate, four ordinary selections visit all four runners and two privileged
selections visit both eligible runners. This holds while each group has a stable candidate set.
Different candidate sets within the same group still share a counter and can skip runners.
The current deployment uses a single region. Revisit counter scope when the multi-region
routing and deployment strategy is defined.

### REST lifecycle submission timing

`box_start_submit_duration`, `box_stop_duration`, and `box_delete_duration` measure only the REST controller's call to `BoxService`. Billing, CI workers, and Cloud Apps can call the same service without contributing samples. A start request that only waits for an existing startup records no submission. Readiness waits and response conversion are outside these three timers.

### ClickStack latency query templates

#### Completion percentiles and duplicate deliveries

The API generates a unique `event_id` for each completion. OTLP retries carry the same ID, while a new request gets a fresh ID even on a replay hit. The optional client `request_id` can repeat.

- Both the request histogram and completion log record the boolean `boxlite.exec.replayed` for exec. A cached response preserves the parsed `sync` or `async` mode and sets `replayed=true` without another Runner dispatch. Keep these hits separate when measuring execution latency.
- Use `outcome` for successful percentiles. A response write error after 200 or 202 headers produces one `server_error` even if a close follows.
- A client disconnect takes precedence over success and error. For ordinary HTTP, the histogram and log retain the status if headers were sent and omit it otherwise.

Group deliveries by nonempty `event_id` before counting samples or computing percentiles. The daily query below reports rows without IDs separately. For low-volume operations such as `box.stop`, try `INTERVAL 7 DAY` and check the sample count alongside p99.

```sql
WITH events AS (
    SELECT
        LogAttributes['event_id'] AS event_id,
        any(LogAttributes['http.operation']) AS operation,
        any(LogAttributes['outcome']) AS outcome,
        any(LogAttributes['boxlite.exec.mode']) AS exec_mode,
        any(LogAttributes['boxlite.exec.replayed']) AS replayed,
        any(toFloat64(LogAttributes['duration_ms'])) AS duration_ms,
        count() AS copies
    FROM otel.otel_logs
    WHERE ScopeName = 'boxlite.api.request' AND Body = 'http.request.completed'
      AND Timestamp >= now() - INTERVAL 24 HOUR AND Timestamp < now()
      AND event_id != ''
    GROUP BY event_id
)
SELECT operation, outcome, exec_mode, replayed,
       count() AS samples, sum(copies - 1) AS duplicates,
       quantilesExact(0.5, 0.9, 0.99)(duration_ms) AS p50_p90_p99_ms
FROM events
GROUP BY operation, outcome, exec_mode, replayed
ORDER BY operation, outcome, exec_mode, replayed;
```

#### Daily request counts, mean duration and missing samples

Run this comparison in ClickStack with access to both tables. It covers the last seven complete UTC days. The API exports cumulative `http.server.request.duration` every 30 seconds.

1. Read retained exports through the window end so each series can use its last pre-window export.
2. Subtract adjacent counts and sums before grouping by export day. A new `StartTimeUnix` starts a separate series, including after a restart.
3. Use zero for a missing predecessor only when the series started inside the window. Otherwise skip that interval, count an unknown baseline and treat the day's totals and mean as partial.

For example, yesterday's final `(Count, Sum in seconds)` was `(100, 100)`. Today the API exports `(103, 115)`, then `(107, 119)`, restarts and exports `(2, 8)`, then `(3, 9)`. That gives 7 + 3 requests and 19 + 9 seconds, averaging **2.8 seconds per request**.

```sql
WITH
    toStartOfDay(now('UTC')) AS until_ts,
    until_ts - INTERVAL 7 DAY AS from_ts,
exports AS (
    SELECT TimeUnix, StartTimeUnix, Attributes, Count, Sum,
           lagInFrame(toNullable(Count)) OVER series AS prev_count,
           lagInFrame(toNullable(Sum)) OVER series AS prev_sum
    FROM otel.otel_metrics_histogram
    WHERE MetricName = 'http.server.request.duration' AND AggregationTemporality = 2
      AND mapContains(Attributes, 'http.operation') AND TimeUnix < until_ts
    WINDOW series AS (
        PARTITION BY ServiceName, ResourceAttributes['service.instance.id'],
                     ScopeName, StartTimeUnix, mapSort(Attributes)
        ORDER BY TimeUnix ROWS BETWEEN 1 PRECEDING AND CURRENT ROW
    )
),
deltas AS (
    SELECT toDate(TimeUnix, 'UTC') AS day,
           Attributes['http.operation'] AS operation,
           Attributes['boxlite.exec.mode'] AS exec_mode,
           Attributes['boxlite.exec.replayed'] AS replayed,
           Attributes['http.response.status_code'] AS status_code,
           StartTimeUnix BETWEEN from_ts AND TimeUnix AS new_series,
           Count - if(new_series, ifNull(prev_count, 0), prev_count) AS n,
           Sum - if(new_series, ifNull(prev_sum, 0), prev_sum) AS seconds
    FROM exports
    WHERE TimeUnix >= from_ts
),
daily AS (
    SELECT day, operation, exec_mode, replayed, status_code,
           countIf(isNull(n)) AS unknown_baselines,
           sumOrNull(n) AS requests,
           round(sum(seconds) / nullIf(sum(n), 0), 4) AS avg_duration_s
    FROM deltas
    GROUP BY day, operation, exec_mode, replayed, status_code
    HAVING requests > 0 OR unknown_baselines > 0
),
logs AS (
    SELECT toDate(Timestamp, 'UTC') AS day,
           LogAttributes['http.operation'] AS operation,
           LogAttributes['boxlite.exec.mode'] AS exec_mode,
           LogAttributes['boxlite.exec.replayed'] AS replayed,
           LogAttributes['http.response.status_code'] AS status_code,
           uniqExactIf(LogAttributes['event_id'], LogAttributes['event_id'] != '') AS samples,
           countIf(LogAttributes['event_id'] = '') AS missing_ids
    FROM otel.otel_logs
    WHERE ScopeName = 'boxlite.api.request' AND Body = 'http.request.completed'
      AND Timestamp >= from_ts AND Timestamp < until_ts
    GROUP BY day, operation, exec_mode, replayed, status_code
)
SELECT day, operation, exec_mode, replayed, status_code,
       requests, avg_duration_s, unknown_baselines, samples, missing_ids,
       if(unknown_baselines = 0, ifNull(requests, 0) - toInt64(samples), NULL) AS sample_gap
FROM daily FULL OUTER JOIN logs USING (day, operation, exec_mode, replayed, status_code)
ORDER BY day DESC, operation, exec_mode, replayed, status_code
SETTINGS join_use_nulls = 0;
```

A positive `sample_gap` flags fewer unique logs than histogram requests. A negative gap flags more logs, and a null gap means the baseline was incomplete. Check `missing_ids` and adjacent days before inferring loss because a midnight export can include completions from the previous day.
