# BoxLite application API catalog

## Native VMM rollout by organization

System administrators can choose BoxLite's Native virtual machine monitor for
new Cloud Boxes. For this rollout, keep `BOXLITE_VMM` unset or set to `libkrun`
on each Runner so other organizations and warm pool refills use libkrun.
The public Box creation request has no engine selector.

Read the setting with `GET /api/admin/organizations/{organizationId}/native-vmm`.
Send `{"enabled":true}` with PUT to the same URL to enable it, or
`{"enabled":false}` to stop new dispatches from requesting Native.

Both operations accept a system administrator JWT or Admin API key. PUT accepts
only a boolean `enabled`, records the organization, actor and value in the audit
log, and leaves nested virtualization unchanged. Unknown organizations return 404.

| Event | Engine choice |
| --- | --- |
| Shared warm pool refill | Allocate libkrun Boxes regardless of the placeholder organization's Native setting. |
| Create admission | Read both flags together. Either flag bypasses the shared warm pool. |
| V0 HTTP or V2 job dispatch | Read both flags again, including for UNKNOWN reconciliation. Send `nativeVmm: true` only when enabled. |
| Delivery of an already queued job | Use its original payload for a new allocation. |
| Repeated create for an existing Box | Use the saved VMM, even if the organization setting changed. |
| Stop and start | Keep the saved configuration. |

Within one API process, concurrent requests for the same organization share a
PostgreSQL query until it completes. Admission and dispatch use separate queries.
A failed read aborts that stage and the next request can retry.

Admission caches both flags for 60 seconds unless `ENABLE_API_MODULE_CACHE=false`.
Updating either flag evicts the local entry and prevents new local requests from
joining earlier reads. Other replicas can still claim a warm libkrun Box until
their cached admission expires.

Dispatch bypasses the admission cache. If another replica disables nesting while
a dispatch query is in flight, requests joining that query can still receive the
earlier permission. The next independent query sees the change.

### Deployment and rollback

Apply the organization migration first. Upgrade and qualify every eligible
Linux x86_64 Runner on KVM before enabling the switch. Verify a Native Box
starts, executes commands and restarts using the embedded kernel and initramfs
with the ordinary Cloud kernel path configured.

Upgrade the API and workers before selecting an internal organization.
Older Runners can ignore the optional field, and placement does not probe
for Native support.

Compare cold starts and failure rates for similar workloads. Use the
[Runner engine observation](../../../../apps/runner/README.md#native-vmm-selection)
to confirm successful starts. A Native failure is returned without a libkrun
retry.

Disable the setting to end the rollout and keep compatible Runners for
in-flight jobs and existing Native Boxes. This switch provides no additional
checkpoint restore, live snapshot or cross-Runner recovery guarantees.

## Organization nested virtualization allowlist (RC)

System administrators control this Cloud creation rollout through the organization
allowlist. Runner captures `BOXLITE_EXPERIMENTAL` at startup and reports nesting
only when authorized and supported by the host. Local runtime and start behavior
retain main's contract.

| Current organization policy | Current Runner capability | New Box |
| --- | --- | --- |
| Disabled | Any | Nesting off, no nesting capability request |
| Enabled | Confirmed true | Configure nested virtualization at creation |
| Enabled | False, missing, stale, invalid, failed or timed out | Nesting off |

`GET` and `PUT /api/admin/organizations/{organizationId}/nested-virtualization`
read or replace `{ "enabled": true }`. Both require a system administrator JWT
or Admin API key. Organization owners and ordinary organization keys cannot grant
permission. PUT requires a strict boolean and rejects unknown properties.
Unknown organizations return 404; audit records identify the target organization
and administrator. Other organization writers update only their owned fields.

At create dispatch, including UNKNOWN-state creation replay, the API uses the
[shared dispatch query](#native-vmm-rollout-by-organization) and checks the selected
Runner under the health deadline. Failed organization reads remain errors.
Capability discovery failures leave nesting off without affecting the VMM.

V0 reads live `/info`; V2 reads the uncached authenticated heartbeat and requires
READY state with a report at most 60 seconds old. Runner rechecks authorization
and Linux KVM support before selecting new-box options. Guest privilege is independent.

The standard C/Go AdvancedBoxOptions setter configures the existing runtime
`advanced.nested_virtualization` option. Runtime create already persists BoxConfig;
no new persistence interface or Cloud Box column is added. Creation replay adopts
saved configuration without requesting a nesting upgrade; runtime's general reuse
compatibility rules remain unchanged.

Start takes no new options or nesting parameter. It uses the saved Box configuration
without querying organization policy. For example, enabling the organization does
not upgrade an existing ordinary Box on stop/start; disabling it does not downgrade
an existing nested Box. A previously nested Box
may fail to start if its assigned host later cannot provide the saved capability.

The C start ABI, Rust default start, Go Start(ctx), CLI and other SDKs retain their
original behavior. Recovery and migration gain no new nesting guarantee; archive
migration remains incomplete. Deploy organization and Runner capability migrations
before the compatible API and workers, then enable selected organizations.

## Interface inventory

This catalog lists the interfaces registered by the applications in this
directory. It covers HTTP, WebSocket, CONNECT, OTLP, health, static-asset, and
outbound event interfaces; each entry names the owning service and what the
interface does. Route tables are collapsed by default — expand a summary line
to see its routes.

The inventory is implementation-grounded:

- Control-plane product routes come from the controllers under
  [`api/src`](../../../../apps/api/src/), match the generated
  [`openapi.yaml`](../../../../apps/libs/api-client-go/api/openapi.yaml), and are
  listed by their public path under the [hosted base URL](#hosted-base-url).
- Hosted BoxLite-compatible routes come from the controllers in
  [`boxlite-rest`](../../../../apps/api/src/boxlite-rest/). They are excluded from the product
  OpenAPI document because their contracts live in [`openapi/box.openapi.yaml`](../../../../openapi/box.openapi.yaml)
  and, for cloud-only members and invitations, [`openapi/admin.openapi.yaml`](../../../../openapi/admin.openapi.yaml).
- The registry proxy's runner credential lookup is an internal service route.
  It is excluded from the Cloud OpenAPI document and generated customer clients;
  the proxy owns its request and response handling.
- Runner, proxy, and collector routes come from their runtime registration in
  [`server.go`](../../../../apps/runner/pkg/api/server.go),
  [`proxy.go`](../../../../apps/proxy/pkg/proxy/proxy.go), and
  [`config.yaml`](../../../../apps/otel-collector/config.yaml).
- Static asset trees come from the `ServeStaticModule` registrations in
  [`app.module.ts`](../../../../apps/api/src/app.module.ts).
- Outbound and asynchronous interfaces come from
  [`notification.gateway.ts`](../../../../apps/api/src/notification/gateways/notification.gateway.ts),
  [`webhook-events.constants.ts`](../../../../apps/api/src/webhook/constants/webhook-events.constants.ts),
  and [`kafka-exception.filter.ts`](../../../../apps/api/src/filters/kafka-exception.filter.ts).
- Local-stack listeners come from the service specs in
  [`services.py`](../../../../apps/infra-local/compose/services.py) and
  [`native.py`](../../../../apps/infra-local/compose/native.py).

`openapi/box.openapi.yaml` also describes portable capabilities that the hosted
service does not currently register, including clone, binary archive import/export,
and runtime-wide metrics. `GET /v1/config` reports those archive capabilities as
disabled. Checkpoint capture and box creation from a checkpoint are a separate capability:
`checkpoints_enabled` requires both `CHECKPOINTS_ENABLED=true` and a configured
checkpoint archive prefix.

Hosted `GET /v1/config` reports `memory_checkpoints_enabled: true` only when
checkpoints are enabled, storage is configured, and `MEMORY_CHECKPOINTS_ENABLED=true`
(the default is `false`). Full capture and restore also require a runner that
advertises `memory_checkpoint`.

Private tunnels are enabled. Clients check that capability before every private
prepare.

## Services at a glance

| API                                                                       | Service                      | Base path or host                                                                    | Deployed port            |
| ------------------------------------------------------------------------- | ---------------------------- | ------------------------------------------------------------------------------------ | ------------------------ |
| [Control-plane API](#control-plane-api)                                   | `apps/api`                   | `https://api.<domain>`                                                               | `3000`                   |
| [Hosted BoxLite-compatible API](#hosted-boxlite-compatible-api)           | `apps/api`                   | `https://api.<domain>/v1`                                                            | `3000`                   |
| [MCP endpoint](#mcp-endpoint)                                             | `apps/api`                   | `/mcp`                                                                               | `3000`                   |
| [Runner API](#runner-api)                                                 | `apps/runner`                | `/`                                                                                  | `3003`                   |
| [Preview proxy API](#preview-proxy-api)                                   | `apps/proxy`                 | `proxy.<domain>`, `<port>-<box>.proxy.<domain>`                                      | `4000`                   |
| [Registry proxy API](#registry-proxy-api)                                 | `apps/image-service`         | `/v2`                                                                                | `4100`                   |
| [Secret Server write API](#secret-server-write-api)                        | `apps/secret-server`         | `/internal/v1`                                                                       | `PORT`                   |
| [Telemetry collector API](#telemetry-collector-api)                       | `apps/otel-collector`        | OTLP/HTTP and health listeners                                                       | `4318`, `13133`, `13132` |
| [Local development stack](#local-development-stack)                       | `apps/infra-local`           | `http://localhost:28080`                                                             | local host ports only    |
| [Externally served APIs](#externally-served-apis)                         | `apps/dashboard`, `apps/api` | discovered via `GET /config`                                                         | —                        |
| [Services without a first-party API](#services-without-a-first-party-api) | remaining apps               | —                                                                                    | —                        |

Ports are the values used in deployments. Service ports and the collector's
OTLP and HTTP health ports come from
[`settings.ts`](../../../../apps/infra/stack/settings.ts); the collector's gRPC health port
comes from its own [`config.yaml`](../../../../apps/otel-collector/config.yaml). Where an
in-code default differs, the section notes it.

## Hosted base URL

Call a hosted stage at its API host, with no path: `https://api.boxlite.ai` in
production and `https://api.dev.boxlite.ai` on dev. Every control-plane and
hosted BoxLite-compatible path in this catalog is relative to it, so listing
Boxes on dev is `GET https://api.dev.boxlite.ai/v1/boxes`. Bootstrap also names
a new stage's token audience (`OIDC_AUDIENCE`) by this host; dev and prod move
to it under [#2439](https://github.com/boxlite-ai/boxlite/issues/2439).

```
client   GET https://api.dev.boxlite.ai/v1/boxes
           │
balancer   adds /api/        (apiPrefixRouteRules)
           │
apps/api   GET /api/v1/boxes (setGlobalPrefix('api'))
```

The process mounts these routes under `/api`
([`main.ts`](../../../../apps/api/src/main.ts)), and the GCP load balancer, which
serves dev and prod, adds that prefix
([`apiPrefixRouteRules`](../../../../apps/infra/mdeploy/stack/providers/gcp/api.ts)).
Older clients that still send `/api/...` keep working, but new code and docs
use the host alone. The AWS stacks (`apps/infra/stack/` and the AWS provider
under `apps/infra/mdeploy/`) forward the host to the process unchanged, so a
stage they serve is called at `https://api.<domain>/api`. Local stacks have no
load balancer either: see [Local development stack](#local-development-stack).

A Cloud Run request limit (3600 s), a CloudFront origin idle for 60 s between packets,
or an idle ALB target can produce a gateway `504` without an API error code. An upgraded
WebSocket closes when it reaches its limit. See [Cloud request failures](../../../reference/errors.md#cloud-request-failures)
for API responses and the fallback when a Box has no recorded failure code.

## Admin organization metadata

These read-only views require system administrator authorization. Registration filters,
creator semantics and live pagination are documented in [the API README](../../../../apps/api/README.md#admin-organization-metadata).
Existing JWT organization reads and the Admin-key `by-box-id` lookup already return creation
fields; the existing admin routes now add cross-organization date filtering, coverage of
organizations without Boxes, and opt-in sections. Registration fields are always returned;
usage and activation are read only when explicitly included. Upgrade all producers before
enabling consumers of this contract.

| Method | Path | Behavior |
| --- | --- | --- |
| `GET` | `/admin/organizations` | Lists registration metadata, counts and impact without usage reads; `include=memberEmails` adds up to 200 emails per organization. |
| `GET` | `/admin/organizations/{organizationId}` | Flat registration, member, Box and impact detail; `include=usage,activation` selects optional sections. |
| `GET`, `PUT` | `/admin/organizations/{organizationId}/app-hosting-permissions` | A system administrator reads or replaces `appHostingPermissions`. Supply an array of the read, write and delete App scopes. An empty array closes access. Both operations return the saved scopes in read, write, delete order. |

The [removal-release notes](../../../../apps/api/README.md#retired-cloud-operations) list retired operations and their remaining alternatives.

## Control-plane API

### Cloud Apps

The [hosted Apps OpenAPI document](../../../../openapi/apps.openapi.yaml) describes the
organization-scoped HTTP operations, deployment and log event streams, and PostgreSQL
WebSocket used by `boxlite app`. The platform Swagger UI at `/api` lists these
operations under **Applet**, alongside the box and volume operations.
The Rust CLI’s private request builders travel with the
crate. Run `make generate:app-operations` after changing the contract. CI compares the
builders with the document and checks each operation against its mounted API route and
permission. The Dashboard also uses internal projections such as
`GET /apps/{app}/envs/{env}/db/view`.

Cloud Apps share the platform login, selected organization and API-key system. The dashboard
entry is `/dashboard/apps`, in Applications after CI and at the same level. Management requests use
`Authorization: Bearer <platform JWT or API key>` with `read:apps`, `write:apps`, or
`delete:apps` permissions. Organization API keys can manage multiple Apps and other resources
according to their explicit grants. Their issuer must remain an organization member. Each request
requires both the organization's current grant and the caller's permission, including for owners
and administrators. Removing a grant takes effect on the next request or DB connection.
Existing Apps, deployments and stored key grants survive. Restoring a grant restores access
to the same App. Signed-in site visitors follow the site's access policy. An organization
key presented to the site needs effective `read:apps`.

Every organization can open **Applet** in the Dashboard. The Dashboard reads the
invitation from `appHostingPermissions`. When the organization lacks `read:apps`,
the list and detail URLs show the App hosting introduction. **Get early access**
submits the organization's request. Members with effective `read:apps` open the
list or the linked App directly.
The organization member list marks the authenticated administrator's own entry with
`isSystemAdmin: true`, so the Dashboard applies the same ceiling to an administrator
who holds an ordinary member role in that organization.

The Dashboard submits `POST /api/organizations/{organizationId}/experimental-feature-requests`
with its user JWT and a JSON body such as `{"feature":"App Hosting"}`. Any user
with access to the organization can submit a single-line feature name of 1–80
characters. The API resolves the organization and contact email from the authenticated
request. It returns `400` for an invalid body and `422` for a missing account email.
Each accepted request emits one WARN and returns `204 No Content`. Search logs by
`event.name=experimental_feature.requested`. The attributes include `organization.id`,
`user.id`, `user.email`, `feature.name` and the server's UTC `event.timestamp`.
Backoffice grants App scopes through the existing Admin API.

Ordinary Open app and SQL in read mode require `read:apps`. Writing SQL, connecting to
the DB with `?write=1`, opening as a test user, reading the resolved runtime environment,
restoring an App and deleting a preview environment require `write:apps`. Soft deletion
and permanent deletion of the entire App require `delete:apps`.

| Method | Path | Behavior |
| --- | --- | --- |
| `GET`, `POST` | `/v1/{organizationId}/apps` | List or create Apps in the selected organization. Creation returns an App with `url: null` and an initialization prompt. |
| `GET` | `/v1/{organizationId}/apps/{app}/view` | Dashboard projection, including environments, deployment, services, data and configuration. |
| `DELETE` | `/v1/{organizationId}/apps/{app}` | Soft-delete the App and start its seven-day retention period. |
| `GET` | `/v1/{organizationId}/apps/deleted` | List retained Apps and their purge dates. |
| `POST` | `/v1/{organizationId}/apps/deleted/{name}/restore` | Restore a retained App. |
| `DELETE` | `/v1/{organizationId}/apps/deleted/{name}` | Permanently purge a soft-deleted App in this organization. Requires `delete:apps` and returns `204` when resource cleanup completes. |
| `GET` | `/v1/{organizationId}/apps/{app}` | CLI status for an explicitly selected App. |
| `GET` | `/v1/{organizationId}/apps/{app}/handoff` | Initialization instructions without issuing or exposing credentials. |
| `GET` | `/v1/me` | Organization identity for CLI login and `whoami`; App selection is local to the CLI. |
| `POST`, `PUT` | `/v1/{organizationId}/apps/{app}/uploads/...` | Upload a source manifest and missing source objects to platform object storage. |
| `POST` | `/v1/{organizationId}/apps/{app}/envs/{env}/plan` | Compare desired manifest with current environment. |
| `POST` | `/v1/{organizationId}/apps/{app}/envs/{env}/deployments` | Queue `deploy`, `apply` or `rollback` in PostgreSQL for the App worker. |
| `POST` | `/v1/{organizationId}/apps/{app}/envs/{env}/domains` | Bind a platform hostname already held by the organization. |
| `GET` | `/v1/{organizationId}/apps/{app}/envs/{env}/volumes` | List the environment's volume declarations. |
| `GET`, `PUT`, `DELETE` | `/v1/{organizationId}/apps/{app}/envs/{env}/volumes/{name}/files` | List or stream a mounted path with `read:apps`. Upload and delete require `write:apps`. |
| `GET` / WebSocket | `/v1/{organizationId}/apps/{app}/envs/{env}/db/connect` | Opens a read-only PostgreSQL session by default. Writes require `write=1` and write permission. The proxy authenticates to the hosted database over TLS using SCRAM-SHA-256 or password authentication. |
| HTTP / WebSocket | `/internal/apps/ingress/{environmentId}/...` | Proxy-authenticated App ingress. Validates the preview or bound hostname, then applies App access and end-user authentication. A stopped Box is woken once per Box across API replicas (wake records in Redis). Only `GET` and `HEAD` retry for up to 4 s while the app's port opens. Deploy the updated Proxy and Supervisor before the API to preserve startup detection. Older versions can return an unmarked `503`, which the API passes through as an application error. The startup page polls with `HEAD`. Pending starts return `503` with `Retry-After: 3` and `X-BoxLite-Starting: 1`, WebSocket upgrades included. A wake that fails at once is `503` `unavailable` with `Retry-After: 60`. Without wake evidence a tunnel `502` stays `502`; an application's own `403`, `404` and `503` pass through unchanged, and `X-BoxLite-Starting` / `X-BoxLite-Error-Code` set by the application are removed. |
| HTTP | `/internal/apps/sv/v1/...` | Environment-token-authenticated Supervisor callbacks and release data. |
| `GET` | `/api/apps/auth/start` | Starts a hosted App sign-in on the public API origin and redirects the browser to its provider. |
| `GET`, `POST` | `/api/apps/auth/callback/{provider}` | Uses the signed state to select the organization and hands the browser back to the App. Apple returns the authorization code by form POST. |
| `GET` | `/internal/apps/artifacts/{version}/{file}` | Agent instructions and Supervisor binaries bundled with the API image. |

Register the full callback URL for each stage on both platform-managed and App-owned
OAuth clients before switching traffic. For example, a GitHub client for
`https://api.example.com` uses `https://api.example.com/api/apps/auth/callback/github`.
The API scopes its PKCE verifier cookie to `/api/apps/auth/`. The browser completes
sign-in on the App's own origin at `/.boxlite/auth/complete`.

An early purge closes the restore window before resource cleanup starts. If cleanup
fails partway through, retry the same request or let the App worker retry on its
next maintenance pass. The App name stays reserved until cleanup succeeds.

App and environment creation leave the organization's platform-domain allowance available.
The first healthy release publishes a stable BoxLite preview URL outside that allowance.
Before then, the App, environment, and deployment views return `url: null`.

The App gateway uses the preview hostname or a manually bound domain to route requests to the
environment's private Box tunnel. A manually bound domain serves the same release as the preview URL.

Box creation and volume allocation use the platform services and organization limits. App metadata, deployment state,
logs and callback status live in the platform PostgreSQL schema `cloud_app`; source content lives
in the configured GCS/S3 bucket. Neon remains the application database provider, through its official API.

Sleeping an environment stops its running Boxes, including workers. An already sleeping environment
accepts another sleep request. A failed Box from a previous deployment remains available for cleanup.
Volume file operations from the CLI and Console start the Box if it is asleep.
Uploads create files by default. To replace an existing file, send `overwrite=1`.
The Supervisor checks the upload size before publishing the file on a managed S3 volume.

```mermaid
sequenceDiagram
    participant Client as CLI or Console
    participant API as Cloud Apps API
    participant Proxy as Private tunnel Proxy
    participant Preview as Preview API
    participant SV as Box Supervisor
    Client->>API: Request a volume file operation
    API->>API: Check organization and App permissions
    API->>Proxy: Send tunnel token and control credential
    Proxy->>Preview: Submit tunnel token for verification
    Preview-->>Proxy: Grant tunnel access
    Proxy->>SV: Forward with the control credential
    SV->>SV: Verify control credential and access mounted path
```

`boxlite api GET /apps/APP/envs/ENV/volumes` lists the environment’s mounts. To read a directory from
the running Box, use `boxlite api GET "/apps/APP/envs/ENV/volumes/uploads/files?path=/avatars"`.

API replicas only enqueue publications. A separate worker uses renewable Redis environment locks
and persisted PostgreSQL state. Interrupted publications become failed when the next worker recovers
the environment; users can publish again. Schedules and retention cleanup run in the worker.

Deployment configuration and the dev rollout command are documented in
[Cloud Apps configuration](../../../../apps/infra/docs/configuration.md#cloud-apps). Existing prototype data is not imported.

### Existing platform routes

**Service:** `apps/api` · **Base URL:** `https://api.<domain>` · **Port:** `3000` in
deployments (`PORT` environment variable; no in-code default)

This is the hosted product API used by the dashboard, SDKs, CLI, runners, and
internal services. Authentication and authorization vary by route; the health
and configuration discovery routes are public, while resource routes enforce
user, organization, runner, or admin credentials. The static trees this process
serves and the events it emits are catalogued below alongside its routes.

<details>
<summary><b>Discovery and API keys</b> · 7 routes</summary>

| Method   | Path                            | What it does                                                   |
| -------- | ------------------------------- | -------------------------------------------------------------- |
| `GET`    | `/config`                   | Returns browser/client configuration, including OIDC settings. |
| `GET`    | `/api-keys`                 | Lists API keys visible to the caller.                          |
| `POST`   | `/api-keys`                 | Creates an API key.                                            |
| `GET`    | `/api-keys/current`         | Returns details for the API key authenticating the request.    |
| `GET`    | `/api-keys/{name}`          | Gets an API key by name.                                       |
| `DELETE` | `/api-keys/{name}`          | Deletes the caller's API key by name.                          |
| `DELETE` | `/api-keys/{userId}/{name}` | Deletes a named API key belonging to a specified user.         |

Omitting `permissions` requests all standard scopes, including only the App scopes enabled
for the organization. An empty array `[]` creates a key with no permissions. Only a signed-in
owner can explicitly request `write:webhooks` for a key. The default set excludes it.
API keys cannot delegate this scope, and custom roles cannot include it.
The Go constructor `NewCreateApiKey(name, permissions)` omits the field for a nil slice and sends
`[]` for an empty slice.

The issuer must be allowed to grant every requested scope, including when requesting the default
set. An API key may delegate only scopes it holds. Owners and system administrators are also
subject to the organization's App grants. A request exceeding either limit returns 403 before
the key is created. Existing keys retain their stored grants.

Request `read:proxies` or `write:proxies` explicitly in `proxyPermissions`. Both use the
standard API key issuance flow. Each key has its own expiry, even when another key issued it.
Revoking the issuing key leaves the other key valid until its own expiry or revocation.
Proxy operations check the caller's current membership, permissions and key validity.

Both DELETE routes require `write:members` when authenticated with an API key,
including owner/admin keys and revocation of the calling key itself. A
`read:members` key cannot revoke any key. User JWTs retain their existing access:
members can revoke their own keys; owners and admins can also revoke other users'
keys within the selected organization. The scope does not bypass these user or
organization boundaries.

</details>

<details>
<summary><b>Users and authentication</b> · 10 routes</summary>

| Method   | Path                                                     | What it does                                   |
| -------- | -------------------------------------------------------- | ---------------------------------------------- |
| `GET`    | `/users/me`                                          | Returns the authenticated user.                |
| `GET`    | `/users`                                             | Lists users.                                   |
| `POST`   | `/users`                                             | Creates a user.                                |
| `GET`    | `/users/{id}`                                        | Gets a user by ID.                             |
| `GET`    | `/users/account-providers`                           | Lists account providers available for linking. |
| `POST`   | `/users/linked-accounts`                             | Links an external account to the user.         |
| `DELETE` | `/users/linked-accounts/{provider}/{providerUserId}` | Unlinks an external account.                   |
| `GET`    | `/auth/end-session`                                  | Starts OIDC RP-initiated logout.               |
| `POST`   | `/auth/link/adopt`                                   | Moves a linked account's data for the Action.  |
| `GET`    | `/auth/link/status`                                  | Tells the Action whether BoxLite knows a user. |

#### Referral attribution at sign-up

Send `X-BoxLite-Referral-Code` on the first JWT-authenticated request that creates
the account (for example, `GET /api/users/me`). With Turnstile enabled, send it
on `POST /api/auth/register`.

TypeScript callers can use `usersApi.getAuthenticatedUser({ signal, timeout: 10_000 })`
for an ordinary sign-up. For a referred sign-up, include the header on that first request.

```ts
await usersApi.getAuthenticatedUser({
  signal,
  timeout: 10_000,
  headers: { 'X-BoxLite-Referral-Code': code },
})
```

- With Commerce configured, the API resolves the code to the inviting organization's
  ID and writes it to `organization.referredByOrganizationId` on the default
  organization created at sign-up. Other organizations the user creates or joins
  keep their own attribution. Case and surrounding spaces are ignored.
- A malformed or unknown code returns 422 `invalid_referral_code`, and a Commerce
  failure returns 503 `referral_unavailable`. Neither creates the account.
- Existing accounts ignore the header. Attribution requires both `BILLING_API_URL`
  and `USAGE_EXPORT_TOKEN`.

Organization owners can check the referral total in the Dashboard. The API
counts the organizations attributed to the selected organization and returns
only the total. Creating additional organizations or inviting team members
does not increase it.

</details>

<details>
<summary><b>Organizations, membership, and invitations</b> · 24 routes</summary>

| Method   | Path                                                                     | What it does                                             |
| -------- | ------------------------------------------------------------------------ | -------------------------------------------------------- |
| `GET`    | `/organizations`                                                     | Lists organizations available to the caller.             |
| `POST`   | `/organizations`                                                     | Creates an organization.                                 |
| `GET`    | `/organizations/{organizationId}`                                    | Gets an organization by ID.                              |
| `GET`    | `/organizations/{organizationId}/concurrency`                        | Gets a bounded concurrency timeline from usage periods.  |
| `DELETE` | `/organizations/{organizationId}`                                    | Deletes an organization.                                 |
| `PATCH`  | `/organizations/{organizationId}/name`                               | Changes an organization's name.                          |
| `PATCH`  | `/organizations/{organizationId}/default-region`                     | Sets the organization's default region.                  |
| `POST`   | `/organizations/{organizationId}/leave`                              | Removes the caller and revokes their API keys here.      |
| `POST`   | `/organizations/{organizationId}/suspend`                            | Suspends the organization.                               |
| `POST`   | `/organizations/{organizationId}/unsuspend`                          | Restores a suspended organization.                       |
| `GET`    | `/organizations/by-box-id/{boxId}`                                   | Resolves the organization that owns a box.               |
| `POST`   | `/organizations/{organizationId}/box-default-limited-network-egress` | Changes the default limited-egress policy for new boxes. |
| `PUT`    | `/organizations/{organizationId}/experimental-config`                | Replaces the organization's experimental configuration.  |
| `GET`    | `/organizations/{organizationId}/users`                              | Lists organization members.                              |
| `POST`   | `/organizations/{organizationId}/users/{userId}/access`              | Changes access; refuses to demote a default-org creator. |
| `DELETE` | `/organizations/{organizationId}/users/{userId}`                     | Removes a member and revokes their API keys here.        |
| `GET`    | `/organizations/invitations`                                         | Lists invitations addressed to the caller.               |
| `GET`    | `/organizations/invitations/count`                                   | Counts invitations addressed to the caller.              |
| `POST`   | `/organizations/invitations/{invitationId}/accept`                   | Accepts an organization invitation.                      |
| `POST`   | `/organizations/invitations/{invitationId}/decline`                  | Declines an organization invitation.                     |
| `GET`    | `/organizations/{organizationId}/invitations`                        | Lists pending invitations, including expired ones.       |
| `POST`   | `/organizations/{organizationId}/invitations`                        | Creates an organization invitation.                      |
| `PUT`    | `/organizations/{organizationId}/invitations/{invitationId}`         | Changes a pending invitation.                            |
| `POST`   | `/organizations/{organizationId}/invitations/{invitationId}/cancel`  | Cancels a pending invitation, even after expiry.          |

</details>

<details>
<summary><b>Roles and regions</b> · 5 routes</summary>

All four organization-role routes require OWNER membership, subject to the existing
system administrator exemption. Custom-role mutations require the role ID to belong
to the authorized organization; foreign or unknown roles return 404. Global roles
are listed but reject mutations with 403. See [role authorization and tests](../../../../apps/api/README.md#organization-role-authorization)
for metadata precedence and membership-cache timing.

An update or deletion also deletes the API keys of members who
[lose a permission](../../../../apps/api/README.md#permissions-a-member-loses).

| Method   | Path                                                 | What it does                                 |
| -------- | ---------------------------------------------------- | -------------------------------------------- |
| `GET`    | `/organizations/{organizationId}/roles`          | Lists organization roles.                    |
| `POST`   | `/organizations/{organizationId}/roles`          | Creates an organization role.                |
| `PUT`    | `/organizations/{organizationId}/roles/{roleId}` | Updates an organization role.                |
| `DELETE` | `/organizations/{organizationId}/roles/{roleId}` | Deletes an organization role.                |
| `GET`    | `/shared-regions`                                | Lists shared regions.                        |

</details>

<details>
<summary><b>Boxes and preview access</b> · 16 routes</summary>

| Method | Path                                                                    | What it does                                          |
| ------ | ----------------------------------------------------------------------- | ----------------------------------------------------- |
| `GET`  | `/box/paginated`                                                    | Lists boxes with pagination.                          |
| `GET`  | `/box/for-runner`                                                   | Lists boxes assigned to the authenticated runner.     |
| `GET`  | `/box/{boxIdOrName}`                                                | Gets a box by ID or name.                             |
| `GET`  | `/box/{boxId}/secret-bindings`                                      | Lists configured secret names, hosts and request header names for the Console. |
| `POST` | `/box/{boxIdOrName}/recover`                                        | Requests recovery of a box in an error state.         |
| `PUT`  | `/box/{boxId}/state`                                                | Updates the control plane's recorded box state.       |
| `POST` | `/box/{boxId}/last-activity`                                        | Records the box's latest activity time.               |
| `POST` | `/box/{boxIdOrName}/attach-tickets`                                 | Issues a 30-second, single-use ticket for one `/v1` attach upgrade. |
| `GET`  | `/preview/{boxId}/inbound`                                          | Reports a box's inbound mode (`enabled` or `disabled`) to the proxy. |
| `GET`  | `/preview/{boxId}/tunnels/{port}`                                   | Checks an active public tunnel for the proxy.          |
| `POST` | `/preview/{boxId}/tunnels/{port}/access`                            | Proxy-only active tunnel policy, token verification and browser-user revalidation; returns no token verifier. |
| `GET`  | `/preview/{boxId}/tunnels/{port}/session`                            | Checks a user JWT and returns the tunnel grant and user ID for browser login. |
| `POST` | `/preview/tunnel-handoff`                                          | Proxy-only issue or single-use consumption of a 30-second browser login handoff. |
| `GET`  | `/preview/domains/{hostname}`                                       | Resolves a platform or eligible custom hostname to `{boxId, port}` or `{type:"app", environmentId}` for the proxy; `404` when its target cannot route. |
| `POST` | `/preview/{boxId}/ensure-ready`                                     | Wakes a stopped box for the proxy, by auto-resume rules. |
| `GET`  | `/preview/{boxId}/access`                                           | Checks whether the caller may preview a box.          |

On `GET /box/{boxIdOrName}`, authorized readers with the owning organization selected can read the saved `entrypoint` and `cmd` string arrays.
This includes system administrators with that organization selected.

An empty array means no override. An omitted field means the value is unavailable.
The API omits each malformed array independently.

Only this detail read includes the arguments. Lists, notifications, mutation responses and runner reads omit them.
See [Box startup settings](../../../../apps/dashboard/README.md#box-startup-settings) for examples.

The [Console secret bindings route](../../../../apps/api/src/box/controllers/box-secret-bindings.controller.ts) accepts only the Box ID in its owning, active organization.
Members need `read:secrets`. System administrators must select that organization, and every API key needs the same organization and grant.

The route excludes machine identities and stays outside generated clients.
Responses use `Cache-Control: private, no-store` and omit values, header templates, placeholders and storage IDs.

For example, a stopped Box can return this array without starting a guest.

```json
[{"name":"openai","hosts":["api.openai.com"],"headerNames":["Authorization"]}]
```

Each attachment has its own row, even when names repeat. Empty rule lists preserve missing legacy configuration.
Only `[]` confirms that no secrets are attached.

</details>

<details>
<summary><b>Volumes</b> · 4 routes</summary>

| Method   | Path                              | What it does                                       |
| -------- | --------------------------------- | -------------------------------------------------- |
| `GET`    | `/volumes`                    | Lists volumes visible to the caller.               |
| `POST`   | `/volumes`                    | Creates a volume.                                  |
| `GET`    | `/volumes/{volumeId}`         | Gets a volume by ID.                               |
| `DELETE` | `/volumes/{volumeId}`         | Deletes a volume.                                  |

</details>

<details>
<summary><b>Image catalog</b> · 6 routes</summary>

`upstreamMissingAt` records when a pull first found a version missing upstream.
`null` means no pull has recorded that observation; it does not confirm current
registry availability.

List and detail responses expose aliases only for READY versions, matching the
versions a box can resolve. Aliases of non-ready versions remain stored but are
omitted from those responses.

| Method   | Path                               | What it does                                                                                                                |
| -------- | ---------------------------------- | --------------------------------------------------------------------------------------------------------------------------- |
| `GET`    | `/images`                      | Lists the organization's images together with the operator's curated set.                                                   |
| `GET`    | `/images/usage`                | Counts held images against the limit and sums the sizes their versions declared.                                            |
| `GET`    | `/images/{idOrRef}`            | Gets an image, its versions with their aliases, last-use and upstream-missing timestamps, and the last 100 alias events. |
| `POST` | `/images/{idOrRef}/aliases` | Creates an alias for a ready version; existing names return 409, even for the same target. |
| `DELETE` | `/images/{idOrRef}/aliases/{alias}` | Deletes only the alias; versions and existing boxes remain. |
| `DELETE` | `/images/{idOrRef}`            | Removes the catalog entry, not the bytes, unless a box can still boot from it (409 lists the boxes).                        |

</details>

<details>
<summary><b>Registry credentials</b> · 4 routes</summary>

| Method   | Path                   | What it does                                                                          |
| -------- | ---------------------- | ------------------------------------------------------------------------------------- |
| `GET`    | `/images/registries`      | Lists the organization's private registry logins, without passwords.                  |
| `POST`   | `/images/registries`      | Adds a login; the password is stored where the API cannot read it and never returned. |
| `PUT`    | `/images/registries/{id}` | Replaces username/password while preserving scope and dependent Boxes; requires `write:registries`. |
| `DELETE` | `/images/registries/{id}` | Removes a login, unless a box still pulls through it (409 lists the boxes).           |

Update requires both `username` and `password` (or token); host/prefix and other fields are rejected.
The response is the same password-free credential as creation; missing credentials in the authenticated organization return 404.
Concurrent mutations can return 409; retry after the other request finishes.

See [rotation ordering and recovery](../../../../apps/api/README.md#registry-credential-rotation) for secret retirement and cache limits.

</details>

<details>
<summary><b>Runners and jobs</b> · 12 routes</summary>

Platform operators register and manage runners through the administrator API. Runners use the endpoints below to report health and process jobs.

| Method   | Path                                   | What it does                                                   |
| -------- | -------------------------------------- | -------------------------------------------------------------- |
| `GET`    | `/runners/me`                      | Returns the authenticated runner's identity and configuration. |
| `POST`   | `/runners/me/cpu-incidents`         | Internal runner-only CPU incident ingestion; excluded from customer OpenAPI and SDKs. |
| `POST`   | `/runners/me/memory-incidents`      | Internal runner-only top-five memory snapshot ingestion; excluded from customer OpenAPI and SDKs. |
| `POST`   | `/runners/proxy-work`               | Private HTTPS exchange for the assigned V2 Runner to obtain authorization and submit installation or cleanup receipts. |
| `GET`    | `/runners/me/images/registry-credentials` | Internal registry-proxy lookup; excluded from customer OpenAPI and SDKs. |
| `GET`    | `/runners/by-box/{boxId}`          | Resolves the runner assigned to a box.                         |
| `GET`    | `/runners/{id}/full`               | Gets a runner with its full related data.                      |
| `POST`   | `/runners/healthcheck`             | Records or checks runner health; the optional `dataDiskRef` field refreshes the runner's data-disk identity (never cleared when omitted). The answer carries `curatedImageRefs` — the deployment's effective curated set — for the runner's startup image prewarm. |
| `GET`    | `/jobs`                            | Lists jobs assigned to the authenticated runner.               |
| `GET`    | `/jobs/poll`                       | Long-polls for work assigned to the runner.                    |
| `GET`    | `/jobs/{jobId}`                    | Gets a job by ID.                                              |
| `POST`   | `/jobs/{jobId}/status`             | Reports job progress, success, or failure. A completed CREATE_BOX may carry `reportedImage.digest` — the build the runner resolved — which pins that image for the reporting runner so later creations skip the registry manifest check. |

The existing `GET /jobs/poll` can announce proxy work to a capable V2 Runner.
The ticket contains identifiers only. The Runner uses its Bearer token on the private exchange, outside customer OpenAPI and SDKs.

Workers send a comma-separated `capabilities` query on job lists, polls
and individual reads. Jobs with extended outbound rules require
`extended-outbound`. Polling and startup recovery also require
`extended_dual_stack` for native IPv6 rules, except when exporting a Box
or exporting or uploading a checkpoint.

Recovery lists omit direct dispatches that are still awaiting confirmation.
An individual read returns 404 if the worker lacks a required capability
or the extended startup assignment is stale. Status responses for extended
jobs omit the payload.

</details>

<details>
<summary><b>Administration</b> · 7 routes</summary>

| Method   | Path                                 | What it does                                   |
| -------- | ------------------------------------ | ---------------------------------------------- |
| `GET`    | `/admin/runner-cpu-incidents`      | Queries CPU incident evidence by capture completion time range for backoffice operations. |
| `GET`    | `/admin/runner-memory-incidents`   | Queries top-five memory snapshots by host sample time for backoffice operations. |
| `GET`    | `/admin/runners`                 | Lists runners using admin authorization.       |
| `POST`   | `/admin/runners`                 | Registers a runner as an administrator.        |
| `GET`    | `/admin/runners/{id}`            | Gets a runner by ID as an administrator.       |
| `DELETE` | `/admin/runners/{id}`            | Deletes a runner as an administrator.          |
| `PATCH`  | `/admin/runners/{id}/scheduling` | Changes runner scheduling as an administrator. |
| `POST`   | `/admin/box/{boxId}/recover`     | Requests box recovery as an administrator.     |

</details>

<details>
<summary><b>Webhooks and audit</b> · 14 routes</summary>

| Method | Path                                                                         | What it does                                               |
| ------ | ---------------------------------------------------------------------------- | ---------------------------------------------------------- |
| `GET` | `/webhooks/organizations/{organizationId}/callback` | Reads the callback and its synchronization status. |
| `PUT` | `/webhooks/organizations/{organizationId}/callback` | Saves the organization's single callback URL. |
| `DELETE` | `/webhooks/organizations/{organizationId}/callback` | Removes the managed subscription. |
| `POST` | `/webhooks/organizations/{organizationId}/callback/test` | Requests a signed test through Svix. |
| `GET` | `/webhooks/organizations/{organizationId}/callback/tests/{testId}` | Reports the delivery result for that revision. |
| `GET` | `/webhooks/organizations/{organizationId}/callback/signing-secret` | Reveals the endpoint signing secret. |
| `POST` | `/webhooks/organizations/{organizationId}/app-portal-access` | Returns a Svix portal token and URL only to a system administrator API key. |
| `POST` | `/webhooks/organizations/{organizationId}/send`                          | Sends a webhook event to the organization.                 |
| `GET`  | `/webhooks/organizations/{organizationId}/messages/{messageId}/attempts` | Lists delivery attempts for a webhook message.             |
| `GET`  | `/webhooks/status`                                                       | Reports webhook service status.                            |
| `GET`  | `/webhooks/organizations/{organizationId}/initialization-status`         | Finds or creates the Svix app for older SDK clients.       |
| `POST` | `/webhooks/organizations/{organizationId}/initialize`                    | Ensures the Svix app exists for older admin clients.       |
| `GET`  | `/audit`                                                                 | Lists audit records available to the caller.               |
| `GET`  | `/audit/organizations/{organizationId}`                                  | Lists one organization's audit records; `userVisible=true` keeps the console's events; `targetType`, `targetId` and `action` narrow them to one resource type, resource or action. |

With Svix configured, every organization has webhook access by default.
Callback management and initialization status require an owner session, a key from
the organization with `write:webhooks`, or a system administrator key.
The scope allows subscriptions to Box and Volume events without separate read scopes.
The first callback save or event creates the application if needed, using
the organization ID as its UID. Existing subscriptions keep the same UID.
See [webhook access and compatibility](../../../../apps/api/src/webhook/README.md).

</details>

<details>
<summary><b>Box telemetry configuration</b> · 1 route</summary>

| Method | Path                                                           | What it does                                                             |
| ------ | -------------------------------------------------------------- | ------------------------------------------------------------------------ |
| `GET`  | `/organizations/otel-config/by-box-auth-token/{authToken}` | Resolves a box token to its organization telemetry export configuration. |

</details>

<details>
<summary><b>Health and API documentation</b> · 5 routes</summary>

| Method | Path                | What it does                                                  |
| ------ | ------------------- | ------------------------------------------------------------- |
| `GET`  | `/health`       | Reports process liveness.                                     |
| `GET`  | `/health/ready` | Checks authenticated readiness, including Postgres and Redis. |
| `GET`  | `/api`              | Serves the interactive Swagger UI.                            |
| `GET`  | `/api-json`         | Returns the generated product OpenAPI document as JSON.       |
| `GET`  | `/api-yaml`         | Returns the generated product OpenAPI document as YAML.       |

</details>

<details>
<summary><b>Static asset trees</b> · 2 trees</summary>

| Method | Path            | What it does                                                             |
| ------ | --------------- | ------------------------------------------------------------------------ |
| `GET`  | `/runner-amd64` | Serves `runner-amd64` from the deployment root, when that file is there. |
| `GET`  | `/`             | Serves the dashboard single-page app and its hashed `/assets/*` bundles. |

Both trees are registered by `ServeStaticModule` in
[`app.module.ts`](../../../../apps/api/src/app.module.ts) and exclude `/api/{*path}`, so they
never shadow the routes above. The dashboard tree applies a content-addressed
cache policy from [`serve-static-cache.ts`](../../../../apps/api/src/serve-static-cache.ts):
hashed `/assets/*` files are `immutable` for a year, HTML is `no-cache`, and
everything else must revalidate.

The file that route resolves to is the runner binary
[`project.json`](../../../../apps/runner/project.json) builds at `dist/apps/runner-amd64`, so
the path serves something only in a full local build: the deployed image stages
just `dist/apps/api` and `dist/apps/dashboard`
([`Dockerfile`](../../../../apps/api/Dockerfile)). No in-repo client fetches it either — runners
take their binary from the artifact source resolved in
[`source.ts`](../../../../apps/infra/artifacts/source.ts), which defaults to a published
release fetched over HTTPS.

</details>

<details>
<summary><b>Realtime and asynchronous interfaces</b> · Socket.IO, 9 events, 4 webhook events, 2 Kafka topics</summary>

| Protocol                 | Path, topic, or event          | What it does                                                                                                                           |
| ------------------------ | ------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------- |
| Socket.IO over WebSocket | `/socket.io/`              | Authenticates a JWT or API key and joins the user room, plus the organization room for members only; removal ejects the member. |
| Socket.IO event          | `box.created`                  | Notifies an organization that a box was created.                                                                                       |
| Socket.IO event          | `box.state.updated`            | Notifies an organization that a box's observed state changed.                                                                          |
| Socket.IO event          | `box.desired-state.updated`    | Notifies an organization that a box's desired state changed.                                                                           |
| Socket.IO event          | `volume.created`               | Notifies an organization that a volume was created.                                                                                    |
| Socket.IO event          | `volume.state.updated`         | Notifies an organization that a volume's state changed.                                                                                |
| Socket.IO event          | `volume.lastUsedAt.updated`    | Notifies an organization that a volume's last-used time changed.                                                                       |
| Socket.IO event          | `runner.created`               | Notifies an organization that a runner was registered.                                                                                 |
| Socket.IO event          | `runner.state.updated`         | Notifies an organization that a runner's state changed.                                                                                |
| Socket.IO event          | `runner.unschedulable.updated` | Notifies an organization that runner scheduling availability changed.                                                                  |
| Webhook event (Svix)     | `box.created`                  | Delivers a signed box-created event to the organization's subscribed endpoints.                                                        |
| Webhook event (Svix)     | `box.state.updated`            | Delivers a box observed-state change to the organization's subscribed endpoints.                                                       |
| Webhook event (Svix)     | `volume.created`               | Delivers a volume-created event to the organization's subscribed endpoints.                                                            |
| Webhook event (Svix)     | `volume.state.updated`         | Delivers a volume state change to the organization's subscribed endpoints.                                                             |
| Kafka event              | `audit-logs` topic             | When the API worker and Kafka are enabled, consumes audit-log events and persists them, with bounded retries and dead-letter handling. |
| Kafka event              | `audit-logs.dlq` topic         | Receives audit-log events that exhausted their retries, with the failure reason and retry count attached.                              |

Socket.IO and webhook events share four names but not their delivery: Socket.IO
broadcasts to the organization's room over the authenticated WebSocket, while
Svix delivers signed HTTP requests to the callback configured in
Organization Settings. Payload schemas are published
in a `webhooks` block that
[`openapi-webhooks.ts`](../../../../apps/api/src/openapi-webhooks.ts) adds to the generated
`openapi.3.1.0.json` only — not to the checked-in `openapi.yaml` named above.
The `template.*` values remain in the `WebhookEvent` enum but nothing emits
them.

</details>

## Experimental GitHub CI webhook

`POST /api/v1/ci/github/webhook` (Personal App) and
`POST /api/v1/ci/github/webhook/organization` (Organization App) use their respective
GitHub HMAC-SHA256 secrets to authenticate the raw
request body, not platform API-key authentication. Only supported, verified notifications
matching an established installation binding persist a wake hint. Success is 204;
invalid signatures are 401, conflicting delivery bodies 409, unsupported media/compression
415, bodies above 1 MiB 413, and unavailable persistence/capacity 503. See the
[ingress contract and recovery limitations](../../../../apps/api/README.md#github-ci-webhook-ingress-in-development).

## Experimental GitHub CI connect

Registered by `apps/api/src/ci/ci-connect.controller.ts`; excluded from generated
clients while the scheduler integration is in development. The same handlers are
also registered without `{prefix}`, using the authenticated organization.

| Method      | Path                                                               | Behavior                                                                                          |
| ----------- | ------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------- |
| `POST`      | `/api/v1/{prefix}/ci/connect`                                      | Starts GitHub device authorization for an installation binding.                                   |
| `POST`      | `/api/v1/{prefix}/ci/connect/{id}/poll`                            | Polls authorization and atomically establishes verified installation ownership.                   |
| `DELETE`    | `/api/v1/{prefix}/ci/connect/{id}`                                 | Cancels pending authorization; preserves an already completed binding.                            |
| `GET`       | `/api/v1/{prefix}/ci/connect/configuration`                        | Returns the public App installation link and browser-connect availability.                        |
| `POST`      | `/api/v1/{prefix}/ci/connect/web`                                  | Starts five-minute browser authorization with independent state and S256 PKCE.                    |
| `POST`      | `/api/v1/{prefix}/ci/connect/{id}/complete`                        | Validates original actor/state, claims one code exchange and uses the shared binding transaction. |
| `GET`       | `/api/v1/{prefix}/ci/connect/{id}`                                 | Resumes an authenticated browser grant without exchanging its code again.                         |
| `POST`      | `/api/v1/{prefix}/ci/connect/{id}/accounts`                        | Selects a verified owned account; connects or returns the matching CI App install URL.            |
| `GET`       | `/api/v1/{prefix}/ci/connect/{id}/accounts/{account}/repositories` | Reads one authorized installation repository page under the original active owned-account grant.  |
| `POST`      | `/api/v1/{prefix}/ci/connect/{id}/select`                          | Legacy installation selection under an authenticated browser grant; rechecks current ownership.   |
| `POST`      | `/api/v1/{prefix}/ci/connect/{id}/installation`                    | Verifies installation state, original target/App and current ownership before binding.            |
| `GET/PATCH` | `/api/v1/{prefix}/ci/settings`                                     | Reads/updates the account-wide CI maximum; null inherits Commerce and zero pauses new workers.    |

Every operation requires an organization owner or the explicit platform-admin exception;
API keys also need `write:boxes` and `delete:boxes`. A connected binding reports
its durable `listener_status`; authorization success can precede runner setup. See [API behavior and limits](../../../../apps/api/README.md#github-ci-installation-connect-in-development).

## Experimental GitHub CI management

Registered by `ci-management.controller.ts`; these routes also accept the
authenticated-organization form without `{prefix}` and are excluded from generated clients.

| Method   | Path                                                | Behavior                                                                                    |
| -------- | --------------------------------------------------- | ------------------------------------------------------------------------------------------- |
| `GET`    | `/api/v1/{prefix}/ci/runners`                       | Lists original JIT Boxes with name filtering, pagination and organization-wide capacity.    |
| `PATCH`  | `/api/v1/{prefix}/ci/connections/{id}`              | Updates explicit Private-repository consent; installed Public repositories remain eligible. |
| `GET`    | `/api/v1/{prefix}/ci/connections/{id}/repositories` | Reads one authorized installation repository page under the original connected binding.     |
| `DELETE` | `/api/v1/{prefix}/ci/connections/{id}`              | Disables a connection while retaining original worker cleanup identities.                   |

Runner reads use existing organization Box access. Connection operations, including repository metadata reads, require the
current owner and both Box write/delete key scopes. Policy updates retain delivered
jobs; workers awaiting JIT may retire under the new policy. Connection deletion is
separate from cancelling a pending authorization attempt above. Repository reads
default to 25 entries and reject limits above 100. They recheck current ownership
and captured binding generation or grant validity after GitHub responds, before
returning Private metadata. Results include selection mode and the matching existing
GitHub installation settings URL. See
[management contracts](../../../../apps/api/README.md#hosted-ci-management).

## Hosted BoxLite-compatible API

### Secret Server forwarding (staging)

`SECRET_SERVER_ENABLED=true` forwards each new box's nonempty inline secret batch
before inserting the box. The API generates the box ID in memory and sends
`POST {SECRET_SERVER_URL}/internal/v1/boxes/{box_id}/secrets` with `org_id`,
the authenticated caller's `created_by`, and the secret values and access policy.
Omitted placeholders become `<BOXLITE_SECRET:{name}>` before transfer.

Enabled forwarding rejects conflicting secret names with HTTP 400 before
Secret Server authentication or transfer, even when their hosts and headers differ. Names use
the write contract's normalization: ASCII lowercase becomes uppercase, and each
other character outside `[A-Z0-9_]` becomes `_`. For example, `open-ai` conflicts
with `OPEN_AI`. Disabled forwarding preserves the existing name behavior.

Before transfer, enabled forwarding also rejects batches above 64 secrets,
normalized names outside 1–64 characters, and values outside 1–65,536 UTF-8 bytes.
An explicitly empty placeholder is rejected; an omitted placeholder still gets
the default above. These input errors return HTTP 400 naming the invalid field,
without acquiring Secret Server credentials or sending a POST.

Only a complete 200/201 name-to-ID mapping permits insertion. UUID uniqueness is
case-insensitive: differently cased spellings of the same ID are rejected.
The box's `secrets`
then contain `{name, hosts, headers, placeholder, secretId}` without `value`;
persistence callbacks and creation events receive that same representation.
For example, `openai` with an inline value becomes an `openai` reference with the
returned UUID and its original host/header policy. New creations with the flag
off retain the inline representation; empty batches make no transfer call.

Configuration requires `SECRET_SERVER_URL` when enabled. HTTPS is mandatory
outside `ENVIRONMENT=local|dev`; credentials, query strings, and fragments are
refused in the URL. Google identity uses the API service account and the base URL
as audience. `SECRET_SERVER_DEV_TOKEN` selects a static bearer for local/dev only.

A six-second deadline covers identity acquisition, POST, and response parsing.
There are no automatic transfer retries or redirects. Transfer, authentication,
timeout, and invalid-response failures return HTTP 503 with
`code: upstream_unavailable` before any box insertion; plaintext fallback is
never attempted. Logs contain box ID, count, result, and latency, without bodies
or upstream errors.

Use `POST /api/v1/secrets` with the organization's `write:secrets` permission to
save a named credential. Supply `name`, `value`, `hosts`, `headers` and optionally
`placeholder`. The response contains the ID and name. Each entry in the Box create
request's `secrets` array can be an inline secret or a reference such as
`{"secret":"openai"}`. Resolution uses the authenticated organization and saves the
ID and routing policy on the new Box. Multiple Boxes can reference the same row.

Use `GET /api/v1/secrets` with `read:secrets` to list the authenticated
organization's named secrets. Each entry contains `id`, `name`, the stored
`hosts` list, the `headers` templates with their literal `{value}` marker, and
the stored `placeholder`. Listing reads these metadata fields without decrypting
the credential.

Use `pageSize` (1–100, default 100) and pass the returned
`next_page_token` as `pageToken` for the next page.

Use `DELETE /api/v1/secrets/{secret_id}` with `write:secrets` to delete by ID.

| Condition | HTTP result |
| --- | --- |
| A Box still references the ID, including a stopped Box or one awaiting destruction | 409 |
| The ID is unknown, belongs to another organization, or identifies a Box-owned secret | 404 |
| Secret Server confirms removal, or the owning organization repeats a completed deletion | 204 |

Once the last referencing Box is destroyed, the API records the ID and requests removal from Secret Server.
The API retries pending deliveries every 30 seconds. Repeating a deletion preserves any new secret created under the same name.

Deletion reads Box references under `READ COMMITTED` so it sees any Box that committed while it waited for the lock.
For Box writes under a fixed snapshot, the trigger tests the retirement table's unique key, which also detects newer committed deletions.
If a stale binding returns 409, retry Box creation to resolve the name again.

```mermaid
sequenceDiagram
    participant C as Box creator
    participant A as Hosted API
    participant D as API database
    participant S as Secret Server
    alt Box binding commits first
        C->>A: Create Box using the named secret
        A->>D: Lock secret ID and commit Box binding
        A->>D: Delete locks the same ID and finds the Box
        Note over A: Return 409
    else Deletion commits first
        A->>D: Lock ID, verify no Box uses it, commit retirement
        C->>A: Publish a Box with the previously resolved ID
        A->>D: Acquire lock and check retirement
        Note over A: Reject the stale Box binding
        A->>S: Delete by organization and immutable ID
        alt Response received
            S-->>A: Removal confirmed
            A->>D: Record completion
        else Response lost
            A->>D: Keep the pending removal
            A->>S: Retry the same organization and ID
            S-->>A: Removal confirmed
            A->>D: Record completion
        end
    end
```

Python and Node callers can put `{"secret": "openai"}` next to inline secrets in
the existing `secrets` array. Go callers can combine `WithSecretReference("openai")`
and `WithSecret(...)`. The C options builder provides `boxlite_options_add_secret_reference`.

Rust callers pass inline `Secret` values directly in `BoxOptions.secrets`.
For hosted creation, `options.with_secret_reference("openai")` appends a reference
to the saved organization secret. Both `create` and `get_or_create` use the same
ordered entries when creating the Box.

An inline transfer reserves the Box ID in the API database before writing the
encrypted values. Box insertion consumes that reservation in its transaction.
A rolled-back creation leaves a reservation for recovery.

Stop and restart keep the Box's secrets. Confirmed destruction or permanent
deletion of the API Box row queues cleanup in the same transaction, including
when the seven-day error sweep removes a Box.

Each API instance checks for cleanup every 30 seconds and claims
at most one due task per check. Secret Server retires the Box's private records.
The API retries failed deliveries.

Shared organization secrets remain usable by other Boxes.

Enable only on staging after the BUI-1385 credential handoff is deployed in an
all-v2 environment. Flipping this flag does not migrate existing inline boxes or
convert reference-only boxes back to plaintext. Runner adapters own rejection
of unsupported stored representations and v0 dispatch.

Design: [API forwarding](https://github.com/boxlite-ai/boxlite/issues/2736) and
[Secret Server write contract](https://github.com/boxlite-ai/boxlite/issues/2626).

### One-time secret credentials (staging)

With `SECRET_SERVER_ENABLED=true`, v2 CREATE_BOX sends a `secretCredential`
containing a `bxsc_` token and `expiresAt`; its `secrets` array contains metadata
without values. The token uses 32 random bytes and expires 15 minutes after issue.
Boxes without secrets receive no credential. START_BOX reuses runtime state.

The `secret_credential` table stores SHA-256 of the complete token, bound to the
runner, Box, organization, and granted secret IDs. A CREATE_BOX job temporarily
stores the bearer token until a COMPLETED or FAILED update removes it
atomically. Run migration `1794873600000` before deploying the API.

During [Runner drain](#drain-a-runner), only the winning import claim
receives a credential. The stored job contains no token or secret values.

Issuance and redemption check the active job, operation, target sequence,
Box version and assigned Runner. Ending the import, canceling drain or
disabling the target prevents redemption.

`POST /internal/v1/credentials/introspect` accepts `{token, runner_id}`.
One conditional PostgreSQL UPDATE checks the runner, expiry and unused state
while consuming the credential. Success returns `active`, `credential_id`,
`runner_id`, `box_id`, `organization_id`, `grants: [{secret_id}]`, and `expires_at`.
Invalid requests return only `{active:false}`; a wrong runner does not consume
the credential. A second valid request is inactive and logs the credential ID
as a replay warning. Recording logical Box deletion revokes its credentials in
that same transaction, including deletion during checkpoint recovery. Physical
deletion also cascades to credentials. CREATE_BOX issuance locks the Box row and checks its
runner, organization and deletion state, so deletion cannot leave a newly issued
credential behind. Credential insertion and CREATE_BOX job insertion share one
transaction; a rejected duplicate job leaves no extra credential. The `box_id`
index bounds revocation and foreign-key cascade lookups to the target Box.

Transactional job creation writes only to PostgreSQL. CREATE_BOX, checkpoint
export/import, and Box migration callers notify the runner after successful
commit, when its job is visible and Box locks are released. Rollback sends no
notification. Redis notification is best effort; failure or a process crash
between commit and notification leaves a durable job for fallback polling.
Nontransactional job creation notifies after its insert commits.

The route has no caller authentication in this MVP and is excluded from OpenAPI.
GCP's external backend denies decoded internal namespace paths using Cloud Armor; only the
private backend passes the exact root route without adding `/api`.
AWS's public ALB denies internal paths with WAF, including dashboard origin traffic.
Both policies match decoded, lowercase `^(?:/api)?/internal(?:/|$)` paths, preserving
public Box routes such as `/api/v1/boxes/internal/start`. Reconcile the AWS bootstrap
deploy policy before rollout so it can manage the stage's credential ingress ACL.
Local deployments must keep the listener on a private or loopback network.
These policies must deploy before enabling Secret Server.

Before merge, verify public rejection on API and dashboard hosts, including `/api`
aliases, mixed case, encoded paths and spoofed Host headers; verify private
redemption of a fresh token. Local tests do not establish deployed isolation.
Observe staging queue delays before rollout: delays beyond 15 minutes fail creation.

The credential expiry limits redemption, not the lifetime of an already fetched
secret. A token that expires before redemption fails creation; there is no reissue
or fetch retry. START_BOX after stop/resume reuses the existing local runtime
configuration; it does not fetch updated secret values or issue another credential.
This requires successful initial fetch and retained runtime state. This API change
alone does not implement Runner-side fetching. Checkpoint creation rejects Boxes
with secrets, so backup/restore through that API is unsupported for them. V2
recoverBox is also unsupported; these paths must not be described as secret refresh.

V0 creation and recovery reject references,
and reject any secrets while the flag is enabled. V2 rejects inline secrets when
enabled and references when disabled; migrate inline Boxes explicitly before rollout.
Never log bearer tokens, hashes or grants. Caller authentication and expiration
cleanup remain outside this MVP; see [design #2735](https://github.com/boxlite-ai/boxlite/issues/2735).

### Hosted routes

**Service:** `apps/api` · **Base URL:** `https://api.<domain>/v1` · **Port:** `3000` in
deployments (shared with the control-plane API)

Most resource paths accept both an unprefixed form and an organization-prefixed
form. The tables write that as `[/{prefix}]`; clients can discover their prefix
through `GET /v1/me`. Except for configuration discovery, these routes use
combined bearer authentication, then organization authorization.

Box listing filters by the response's public status before taking an ID-ascending
page. REST and MCP share scoped continuation tokens and live-read semantics; see
[hosted Box inventory](../../../../apps/api/README.md#hosted-box-inventory) for
query bounds, transition mappings and consistency limits.

Image and registry management routes also consume the organization's authenticated
request quota, shared with `/images`, `/images/registries`, and other routes using
that quota. Canonical and prefixed SDK paths use the same counter. After the quota
is exhausted, requests return HTTP 429 with `Retry-After-authenticated` before
catalog changes or registry credential operations run; switching API surfaces
does not reset it.

Resource permissions are enforced per route. A box mutation — create, start,
stop, exec, signal, resize, execution kill, file transfer, WebSocket attach, an
attach ticket, and the network routes — requires `write:boxes`; deleting a box requires
`delete:boxes`. Box reads (list, get, head, execution status, metrics) carry no
permission and are reached by any member, because the model has no `read:boxes`.
Volume routes require `read:volumes`, `write:volumes`, or `delete:volumes` to
match, image routes `read:images`, `write:images`, or `delete:images`, and
registry login routes `read:registries`, `write:registries`, or
`delete:registries`. Attaching a managed volume while creating a box is authorized
independently of `write:boxes`: the caller must also hold `read:volumes` and
`write:volumes`, so a box-only credential cannot reach another's volume data
(GHSA-2qqv-7cwv-mj8h). Resource permission checks exempt system administrators,
including their API keys. Organization owners have all organization resource
permissions in an interactive session. API keys issued to ordinary users are
bounded by their stored permissions. The WebSocket `/attach` upgrade enforces
`write:boxes` inline — an upgrade never passes through the organization guard —
using the same administrator and owner exemptions. It resolves the caller's
system role as the HTTP path does. A browser, which cannot set `Authorization`
on a WebSocket, instead sends a
`?ticket=` bought from `POST /box/{boxIdOrName}/attach-tickets`. Spending it
re-checks the ticket's credential the same way:
the API key that bought it, which must still exist and be unexpired, or else
its user. The attach URL may omit `{prefix}`; the ticket already names the organization.
`GET /v1/me` can return `path_prefix: null` for an authenticated user with no
organization membership.

`GET /v1/me` evaluates scopes in the organization resolved by `path_prefix`,
using the same ten-second membership cache and permission policy as the HTTP
resource guards. An ordinary user's API key with `write:boxes` alone receives
`box:read`, `box:write`, `box:exec`, and `me:read`. The Box and volume deletion
scopes are `box:delete` and `volume:delete`, corresponding to `delete:boxes` and
`delete:volumes`. Ordinary users without organization access receive
`me:read` alone.

<details>
<summary><b>Discovery</b> · 2 routes</summary>

| Method | Path             | What it does                                                               |
| ------ | ---------------- | -------------------------------------------------------------------------- |
| `GET`  | `/v1/config` | Reports which optional portable API capabilities are enabled (including `sync_exec_enabled: true`). |
| `GET`  | `/v1/me`     | Returns the calling principal, path prefix, scopes, and credential expiry. |

</details>

[Agent accounts](../../../../apps/api/README.md#agent-accounts) add `/v1/{prefix}/agent-accounts` for the Dashboard. Each
person manages their own accounts. Signed-in owners can also manage [named organization keys](../../../../apps/api/README.md#named-keys-and-recovery)
and allowed models under `/v1/{prefix}/agent-keys`.

Both sets of routes require `write:boxes`.
They are left out of the OpenAPI document and answer 404 unless `AGENTS_CONSOLE_ENABLED=true`.

Only the signed-in launcher with `write:boxes` can inspect or change the payer for the whole Box.
These Dashboard routes reject API keys.

| Method | Path | Result |
| --- | --- | --- |
| `GET` | `/v1/{prefix}/agent-keys/boxes/{boxId}` | Reports the current payer and, after quota exhaustion, the eligible next key's label, scope and revision under `next`. |
| `POST` | `/v1/{prefix}/agent-keys/boxes/{boxId}/switch` | Accepts only `revision` for a started Box. Returns 204 on confirmation or 409 for a stale choice. |

[Confirming a payer](../../../../apps/api/README.md#switch-after-a-quota-report) starts no model request.
The launcher sends a separate follow-up.

The [agent model relay](../../../../apps/api/README.md#agent-model-relay) serves `POST /agent-model/v1/responses`,
`/messages` and `/chat/completions`, and `GET /agent-model/v1/models`, to agents inside Boxes. It accepts only the key of a running
Box, never a user's token or API key.

[Agent starts](../../../../apps/api/README.md#agent-starts) add `POST /v1/{prefix}/agent-starts` and
`GET /v1/{prefix}/agent-starts/{id}` for the Dashboard. They require `write:boxes`, and only the
person who started one can read it.

`POST /v1/{prefix}/agent-starts/terminal` opens a [private terminal](../../../../apps/api/README.md#agents-with-their-own-sign-in).
The person signs in inside the terminal or selects [their connected ChatGPT plan](../../../../apps/api/README.md#codex-cli) for Codex.
Each linked Box has a separate relay key.

Two more routes serve the Dashboard's queue: `POST …/agents/{agent_id}/turns/{turn_id}/promote` sends a waiting
message to the running turn, and `POST …/turns/{turn_id}/remove` [takes it back](../../../../apps/runner/README.md#agent-turns-and-event-streams).
Both require `write:boxes`. Remove also works for an account that may not start new work.

The thirteen [hosted Agent operations](../../../reference/agents.md#hosted-api)
use the same Box lookup and runner credentials. Each requires `write:boxes`.

The API answers `GET …/agents/{agent_id}/models` itself for a Box that runs on an account's key: it asks the Runner,
then keeps [what the account offers](../../../../apps/api/README.md#models-of-a-running-agent).

MCP clients can call twelve operations with an API key.
To subscribe to events, use the REST SSE route `GET /api/v1/{prefix}/boxes/{box_id}/agents/{agent_id}/events`.

The events route streams directly from the runner. Agent POST routes accept one
optional `Idempotency-Key` of 1–256 visible ASCII characters. The runner validates
the key and forwards it to the adapter, which handles deduplication and retention.

### Hosted write request replay

`GET /api/v1/config` advertises `capabilities.idempotency_key_lifetime: "PT24H"`
and `capabilities.idempotency_operations`, generated from registered routes and
the shared replay policy. Check both on the target deployment before retrying.
The shared OpenAPI header does not promise support in `boxlite serve` or the
reference server. Unserved snapshot, clone, export and import operations are
absent from discovery.

The global replay interceptor covers finite JSON and empty-response hosted writes
outside the Agent API, including new writes in that group. Supported writes
include Box lifecycle, execution control, volumes, checkpoints, image aliases,
registry credentials, domains, network updates, tunnel revocation and SSH.

Omitting `Idempotency-Key` preserves ordinary behavior and adds no replay-store
dependency. Clients and SDKs do not add a key or retry automatically.

For example, retry `POST /api/v1/boxes/box-1/exec` with the same UUID and JSON
command to receive the original execution ID. MCP forwards that header to the
same REST route; `wait` and `wait_timeout_seconds` control collection afterward
and are excluded from the delegated business request.

| Outcome | Same-key retry behavior |
| --- | --- |
| Original success recorded | Replays original status, bytes, Content-Type and Location, including empty 204 responses |
| Original execution active | `409 idempotency_in_progress`; no second dispatch |
| Business input changed | `409 idempotency_request_mismatch` |
| Outcome cannot be confirmed | `503 idempotency_outcome_unknown` when a platform failure caused it, `422 idempotency_outcome_unknown` otherwise; never automatically bypass with a new key |
| Proven rejection before effects | Allows another attempt with the same key and input |

`POST /api/v1/boxes/{boxId}/stop` is the reference case. Its `409` refusals (a
change still in progress, a Box that is not started, or a Box that failed on the
way to another state) precede the only write and the only event, so the same key
may be retried once the Box has moved on. A stop of an already stopped Box
succeeds without another job, event or billing period. A stop still running on
the Runner is not proven effect-free: it keeps `409 invalid_state` and a key
whose outcome cannot be confirmed stays fenced.

Every attempt checks current authentication and permissions. Keys are scoped to
organization, user and operation; targets, business query and JSON values bind
the request. File transfers, tunnel preparation and WebSocket upgrades reject
a supplied key before side effects. Reads retain their ordinary behavior, and
organization invitations retain their separate transaction replay contract.
SSH configuration without a key can restart the listener on every call; retry
only with the same input and key when the deployment advertises the operation.

Retention starts at first use and lasts 24 hours without extension. Expiry,
record loss or manual removal ends the deduplication guarantee. Redis must not
evict valid records; this mechanism does not make business effects and Redis
completion one atomic transaction.

For deployment, drain or pause keyed writes, replace every API replica, then
reopen traffic. Preserve the Redis namespace and records. Never mix replicas
that silently ignore newly supported keys with replicas enforcing them.
Rollback must retain the public replay reader and fences, or stop affected
writes; returning to a version that ignores valid keys can duplicate effects.

<details>
<summary><b>Box lifecycle</b> · 8 routes</summary>

| Method   | Path                                     | What it does                                |
| -------- | ---------------------------------------- | ------------------------------------------- |
| `POST`   | `/v1[/{prefix}]/boxes`               | Creates a box and waits for it to start.    |
| `GET`    | `/v1[/{prefix}]/boxes`               | Lists boxes in the organization.            |
| `GET`    | `/v1[/{prefix}]/boxes/{boxId}`       | Gets a box by ID or name.                   |
| `HEAD`   | `/v1[/{prefix}]/boxes/{boxId}`       | Checks whether a box exists.                |
| `GET`    | `/v1[/{prefix}]/boxes/{boxId}/usage` | Gets one box's [usage](#box-usage) by ID.   |
| `DELETE` | `/v1[/{prefix}]/boxes/{boxId}`       | Destroys a box.                             |
| `POST`   | `/v1[/{prefix}]/boxes/{boxId}/start` | Starts a box and waits until it is running. |
| `POST`   | `/v1[/{prefix}]/boxes/{boxId}/stop`  | Stops a box.                                |

`HEAD` looks up a box by ID or name in the caller's organization. It returns
`204` with no body if the box exists and `404` if the lookup finds no match.
Unexpected lookup failures return `500`.

#### Box identity during startup

Start accepts a Box ID or name. Once the API accepts the request, it checks
readiness against the resolved ID.

For example, Box A disappears during startup and Box B is named after A's ID.
The API reports that A disappeared. B's readiness or deletion errors cannot
change that result.

</details>

<details>
<summary><b>Checkpoints</b> · 5 routes</summary>

| Method | Path | What it does |
| ------ | ---- | ------------ |
| `POST` | `/v1[/{prefix}]/checkpoints` | Takes `source_box_id`, optional `name`, and optional `kind` (defaults to `disk`). Returns `201` for accepted capture, `409` with `code: "invalid_state"` for a source state mismatch, or `400` with `code: "unsupported"` when full capture is disabled or the source runner lacks `memory_checkpoint`. |
| `GET` | `/v1[/{prefix}]/checkpoints` | Lists organization checkpoints; accepts `pageToken` or `page_token`, and returns `next_page_token`. |
| `GET` | `/v1[/{prefix}]/checkpoints/{key}` | Gets checkpoint metadata by ID or name, including state, `kind`, `memory_size_bytes` once known for full captures, and optional `error_reason`. |
| `DELETE` | `/v1[/{prefix}]/checkpoints/{key}` | Deletes an unused checkpoint; `force=true` tolerates an already absent checkpoint, but active capture/use returns `409`; returns `204`. |
| `POST` | `/v1[/{prefix}]/boxes` | With `checkpoint_id`, creates a Box from a checkpoint; returns `201`. |

Ordinary Box creation takes the checkpoint: `{"checkpoint_id":"base","name":"child"}`
creates a Box that inherits the saved settings. `checkpoint_id` excludes `image` and
`rootfs_path`, and any field other than `name` returns `400`. There is no
`/boxes/import` route on the hosted service and no way to replace an existing Box
from a checkpoint.

Disk capture requires an idle, stopped source. Full capture requires an idle,
started source on a memory-capable runner. A source state mismatch returns HTTP 409
with `code: "invalid_state"`. The runner checks again under its source-operation
lock before native export. Full restores are routed only to runners with
`memory_checkpoint`. Turning off memory checkpoint admission blocks new full
captures and restores without changing access to retained checkpoint metadata.

When an export or upload job fails, tenant-visible `error_reason` is chosen
from a strict static allowlist of known actionable failures (such as engine or
nested-virtualization limits, active hot mounts, boxes with secrets, pending
memory resize, source state mismatches, insufficient disk space, cancellation,
or timeout). Arbitrary runner or control-plane error text, unknown JSON
payloads, and internal dependency errors are never echoed in `error_reason` and
fall back to `Checkpoint export failed` or `Checkpoint upload failed`. Invalid
archive metadata keeps `Checkpoint job returned invalid archive metadata`.
Redacted summaries (with NUL bytes replaced by spaces and UTF-16-safe
truncation to 240 code units) are written only to server-side
`checkpoint_job_failed` warning logs.

Capture, creation from a checkpoint, and deletion require `write:boxes`; reads require
organization membership. Turning off checkpoint admission leaves reads, deletion, and
already accepted work available. Creation waits for the Box to start; a failure after
admission includes `boxId`, which clients query before considering another create.
See [checkpoint capture and use](../../../../apps/api/README.md#checkpoint-capture)
for storage and lifecycle details.

</details>

<details>
<summary><b>Execution, files, metrics, networking, and SSH</b> · 16 routes</summary>

Cloud checks CPU, memory and disk against the organization's effective per-Box
quota before dispatching a create, including speculative creates. The Box count
check can still overlap startup. Resize checks only dimensions that grow.
At creation and cold start the Runner passes the CPU and memory limits to the
runtime, which determines the hotplug reservation and enforces engine limits.
The reservation does not increase the allocation or its bill. Memory growth
uses 128 MiB steps from boot RAM. Unset limits use the local Native defaults.
After a plan upgrade, a target beyond the running VM's reservation returns
`409 invalid_state`. Stop, resize, then start to pick up the new limits.
A downgrade preserves existing allocations and permits reductions. Growth
above the current plan returns `400 invalid_argument`.

Shared warm-pool Boxes start on libkrun without tenant reservations. On cold
start, a tenant Box uses fresh organization settings. A resize response reports
only allocations confirmed by the Runner. Missing disk capacity makes the
result incomplete (`500`), and the requested sizes are never used for billing.
A stopped handle returns `409` and exhausted host resources return `429`.

| Method   | Path                                                          | What it does                                            |
| -------- | ------------------------------------------------------------- | ------------------------------------------------------- |
| `POST`   | `/v1[/{prefix}]/boxes/{boxId}/resize`                     | Resizes CPU, memory, and/or root disk (or queries current allocation when empty) via a `RESIZE_BOX` runner job. |
| `GET`    | `/v1[/{prefix}]/boxes/{boxId}/mounts`                     | Lists runtime and creation-time volume mounts attached to the box. |
| `POST`   | `/v1[/{prefix}]/boxes/{boxId}/mounts`                     | Attaches a managed volume (with optional `sub_path` and `read_only`) via a `MOUNT_VOLUME` runner job. |
| `GET`    | `/v1[/{prefix}]/boxes/{boxId}/mounts/by-target?target={p}` | Gets a single box mount by container target path. |
| `DELETE` | `/v1[/{prefix}]/boxes/{boxId}/mounts/by-target?target={p}` | Detaches a box mount by container target path via an `UNMOUNT_VOLUME` runner job. |
| `POST`   | `/v1[/{prefix}]/boxes/{boxId}/exec`                       | Starts a command execution through the assigned runner; supports `sync: true` (`200` `SyncExecResponse`, `408` timeout) with a 360s proxy timeout. |
| `GET`    | `/v1[/{prefix}]/boxes/{boxId}/executions`                 | Lists live guest executions, including the main session, without resuming the box or recording activity. |
| `GET`    | `/v1[/{prefix}]/boxes/{boxId}/executions/{execId}`        | Gets execution status and exit information.             |
| `DELETE` | `/v1[/{prefix}]/boxes/{boxId}/executions/{execId}`        | Kills an execution.                                     |
| `WS`     | `/v1[/{prefix}]/boxes/{boxId}/executions/{execId}/attach` | Attaches a bidirectional WebSocket to an execution; a browser authenticates with `?ticket=`. |
| `POST`   | `/v1[/{prefix}]/boxes/{boxId}/executions/{execId}/signal` | Sends a signal to an execution.                         |
| `POST`   | `/v1[/{prefix}]/boxes/{boxId}/executions/{execId}/resize` | Resizes an execution's terminal.                        |
| `PUT`    | `/v1[/{prefix}]/boxes/{boxId}/files?path={path}`          | Uploads a tar stream into a box path.                   |
| `GET`    | `/v1[/{prefix}]/boxes/{boxId}/files?path={path}`          | Downloads a box path as a tar stream.                   |
| `GET`    | `/v1[/{prefix}]/boxes/{boxId}/metrics`                    | Returns metrics for one box without marking it active.  |
| `POST`   | `/v1[/{prefix}]/boxes/{boxId}/network/tunnel?port={port}` | Prepares a tunnel with optional `isPublic` (default true); returns `uri`, `isPublic`, `token`. Private tokens are complete once, then masked. |
| `DELETE` | `/v1[/{prefix}]/boxes/{boxId}/network/tunnel?port={port}` | Revokes either access mode; `204`, idempotent. |
| `GET`    | `/v1[/{prefix}]/domains`                                  | Lists all full hostnames, URLs, typed targets and the platform-only allowance; no short `name` field. |
| `PUT`    | `/v1[/{prefix}]/domains/{domain}/target`                  | Routes an owned full hostname to a Box port or App environment (`{"type":"app","app":"<id-or-name>","environment":"main"}`); does not declare Box ports public. |
| `DELETE` | `/v1[/{prefix}]/domains/{domain}/target`                  | Requires the full held hostname; stops routing it and keeps ownership; `204`, idempotent. |
| `PUT`    | `/v1[/{prefix}]/boxes/{boxId}/network/inbound`            | Enables or disables a box's inbound access.             |
| `POST`   | `/v1[/{prefix}]/boxes/{boxId}/ssh`                        | Replaces guest SSH configuration once; counts as activity and may auto-resume a box. |
| `POST`   | `/v1[/{prefix}]/boxes/{boxId}/ssh/enable`                 | Enables saved SSH configuration on a running box; no auto-resume or activity. |
| `GET`    | `/v1[/{prefix}]/boxes/{boxId}/ssh`                        | Reads guest SSH status without resuming the box or counting as activity. |
| `DELETE` | `/v1[/{prefix}]/boxes/{boxId}/ssh`                        | Disables guest SSH on a running box; otherwise `409`. No auto-resume or activity. |

Execution inventory is an organization-member read, like execution status; it
does not require `write:boxes`. Box lookup remains scoped to that organization.
The response is `{ "executions": [...] }`, with `execution_id`, `argv`,
`started_at` (Unix milliseconds), `tty`, and `is_main_session` on each entry.
Use the returned guest ID with the status, attach, signal, resize, and kill
routes, including for the main session; terminating main can stop the box.
Listing a stopped box returns an empty inventory and never starts it.

The domain list includes `kind: platform | custom` on each entry so clients can
separate managed and custom names without inferring ownership from hostname suffixes.
The collection includes both kinds; only platform entries consume its allowance.
Claim and bind responses keep their hostname, URL and target fields.

Managed domain claims and listings use the organization plan cached in Redis
for up to 60 seconds, bounded by cycle end. Missing subscriptions and failed
lookups retry after 30 seconds. Only active entitlements grant new names.

Rank below 1000 or missing grants zero, 1000–1999 grants one and 2000 or above
grants five. Existing names survive a downgrade. Remaining slots never go negative.

Dashboard uses `DELETE /organizations/{organizationId}/managed-domains/{hostname}`
to release a platform name. The service checks the locked binding against the
caller's App or Box write permission and protects default App addresses.

Success returns 204 and releases ownership. Unbinding alone retains the name.

Custom-domain bind checks persisted readiness and refreshes subscription eligibility through Redis and, when needed, Commerce;
it performs no DNS challenge. Its fields are unchanged, with new failures `403 subscription_required`,
`409 subscription_not_ready` and `409 domain_not_ready`.

Unbind keeps ownership
and remains available after subscription expiry. Custom and managed names use separate quotas.

Dashboard setup is separate from the portable API and requires App or Box write permission in the organization.
Deletion checks write permission for the locked target when a binding exists.

| Method | Path | Result |
| --- | --- | --- |
| GET | `/organizations/{organizationId}/custom-domains` | Saved configurations, effective `subscription`, `used`, `limit` and `remaining` |
| POST | same collection | Checks eligibility, creates or resumes a draft by hostname and prepares all three records |
| GET | `…/custom-domains/{id}` | Read-only progress, DNS records and observations |
| POST | `…/custom-domains/{id}/prepare` | One bounded authorization preparation round; no DNS check or certificate request |
| POST | `…/custom-domains/{id}/verify` | Checks all records, claims ownership and attempts certificate submission; returns progress with 202 |
| POST | `…/custom-domains/{id}/advance` | Continues confirmed setup; never treats an unconfirmed draft as verified |
| DELETE | `…/custom-domains/{id}` | Revokes routing immediately, then attempts a bounded cleanup round |
| POST | `/admin/custom-domains/maintain` | Admin-only awaited maintenance round for one due tombstone or ready observation; also expires abandoned drafts |

An active grant with Commerce `plan.rank >= 2000` allows ten live custom configurations per organization.
An absent or lower rank gives zero and follows the same `subscription_required` path as subscription expiry.
The [subscription transitions](../../../concepts/networking.md#bring-your-own-domain) preserve configurations and targets while verification, new bindings and traffic pause.

Both domain lists report `remaining` as `max(0, limit - used)`. Custom-domain `used` includes live drafts and excludes superseded and deleted configurations.

The creation response contains the configuration. Read the list after creation or deletion for updated counters, as in the [Dashboard sequence](../../../../apps/dashboard/README.md#domains).

With the organization locked, a new hostname at capacity returns
`400 custom_domain_count_limit_reached`. Resuming an existing live hostname uses no extra slot.
The separate creation throttle returns `429 domain_creation_limited` after ten creations in an hour or with five pending cleanups.

Responses expose setup `phase`, `progress`, `ready`, `errorCode`, `confirmed`, `submissionStatus`, `retryAfter`, DNS records/checks and certificate/TLS observation times.
`challengeExpiresAt` is null; the ownership challenge remains stable, and `dnsRecords` is empty until all three records are available.
A 202 response does not establish certificate submission: `accepted` confirms it, while `unknown` requires recovery of the existing operation.

External work has a 25-second budget, SQL statements have two-second timeouts, and execution leases last 45 seconds.
The API task runs at startup and every minute, advancing up to three due confirmed setups alongside one maintenance round.
Hostname leases coordinate requests and replicas; incomplete unconfirmed drafts require explicit verification.

The collection reads the same Redis grant as managed domains and refreshes it on a miss.
Status reads do not advance setup. Explicit HTTPS Retry invokes advance.

Successful verification transfers ownership, clears the old target and supersedes other live applications; the winner's repeated verification preserves its target.
Superseded configurations remain viewable until explicitly deleted and cannot be verified or advanced again.
Deletion hides them while retaining provider identities for cleanup; Ready publication requires current ownership, generation and an unexpired lease.

Subscription grants last at most sixty seconds or the paid-cycle end, whichever comes first; denied/unavailable results last thirty seconds.
Concurrent cache misses wait up to three seconds for the refresh owner's result, including Redis read time;
they never extend an expired grant, and a wait timeout returns unavailable.
Binding rechecks the grant deadline after lock waits; routing rereads ownership and target after subscription refresh.
Setup readiness persists independently of certificate observation deadlines.
See the [DNS guide](../../../concepts/networking.md#bring-your-own-domain) and [deployment requirements](../../../../apps/infra/docs/gcp/deployment.md#customer-domain-https).

The exec, signal, resize, files, and metrics handlers are registered as
catch-all reverse proxies to the box's assigned runner; the methods shown are
the portable contract, which the runner's own route registration enforces.

SSH configuration uses the reported lifecycle state for admission: a stored
`stopped` or `unknown` state with desired state `started` is treated as `starting`
or `creating`, respectively. With auto-resume enabled, configuration waits for
that start, including for boxes with an explicit `cmd` or `entrypoint`. Before
submitting a new start, the API rechecks SSH startup restrictions against the
current box state under its lifecycle lock. The API waits for readiness before
forwarding configuration; the runner checks that the box is running and returns
`409 invalid_state` if that check fails.

</details>

<details>
<summary><b>Volumes</b> · 4 routes</summary>

| Method   | Path                                                    | What it does                                  |
| -------- | ------------------------------------------------------- | --------------------------------------------- |
| `POST`   | `/v1[/{prefix}]/volumes`                            | Creates a volume and waits until it is ready. |
| `GET`    | `/v1[/{prefix}]/volumes`                            | Lists volumes in the organization.            |
| `GET`    | `/v1[/{prefix}]/volumes/{volumeId}`                 | Gets a volume by ID.                          |
| `DELETE` | `/v1[/{prefix}]/volumes/{volumeId}?force={boolean}` | Deletes a volume, optionally forcing removal. |

</details>

<details>
<summary><b>Images</b> · 6 routes</summary>

| Method   | Path                                          | What it does                                                                                           |
| -------- | --------------------------------------------- | ------------------------------------------------------------------------------------------------------ |
| `GET`    | `/v1[/{prefix}]/images`                   | Lists one row per reference the organization can boot from; curated images are left out.               |
| `GET`    | `/v1[/{prefix}]/images/usage`             | Counts held images against the limit and sums the sizes their versions declared.                       |
| `GET`    | `/v1[/{prefix}]/images/{name}`            | Gets an image: its versions with their aliases, last use and upstream state, and the last 100 alias events. |
| `POST` | `/v1[/{prefix}]/images/{name}/aliases` | Creates an alias from `alias` and `digest`; existing names return `already_exists`. |
| `DELETE` | `/v1[/{prefix}]/images/{name}/aliases/{alias}` | Removes only the alias; needs `write:images`. |
| `DELETE` | `/v1[/{prefix}]/images/{name}`            | Removes the catalog entry, not the bytes, unless a box can still boot from it.                         |

The same catalog as `/images`, in the box API's snake_case shapes and with
versions named by digest, for SDK clients.

</details>

<details>
<summary><b>Registries</b> · 3 routes</summary>

| Method   | Path                                 | What it does                                                                     |
| -------- | ------------------------------------ | -------------------------------------------------------------------------------- |
| `GET`    | `/v1[/{prefix}]/images/registries`      | Lists the organization's private registry logins, without passwords.             |
| `POST`   | `/v1[/{prefix}]/images/registries`      | Adds a login; a second one for the same registry and prefix is `already_exists`. |
| `DELETE` | `/v1[/{prefix}]/images/registries/{id}` | Removes a login, unless a box still pulls through it (409 lists the boxes).      |

The same logins as `/images/registries`, in the box API's snake_case shapes, for
SDK clients.

Credential deletion and private-image box persistence coordinate in PostgreSQL.
If they overlap, the contending request returns 409 and can be retried. A box
whose resolved proxy reference has lost its credential is also rejected before
it is saved. Once a dependent box commits, deletion returns 409 with its ID.
The dependency check reads candidate credentials once for the organization and
registry host, then matches each box in memory using the longest repository prefix.

</details>

<details>
<summary><b>Members and invitations</b> · 5 routes</summary>

Contract: [`openapi/admin.openapi.yaml`](../../../../openapi/admin.openapi.yaml). This cloud-only
Admin API manages an organization's users and invitations. Ordinary scoped API keys
and user JWTs can call it; a platform administrator account is not required.
Dedicated Admin SDK methods are not yet available. Existing Cloud API SDK methods
continue to manage organizations and invitations.

| Method | Path | Required API-key scope | Membership rule |
| --- | --- | --- | --- |
| `GET` | `/v1/organizations/users` | `read:members` | Member |
| `DELETE` | `/v1/organizations/users/{user_id}` | `write:members` | Owner |
| `GET` | `/v1/organizations/invites` | `read:members` | Member |
| `POST` | `/v1/organizations/invites` | `write:members` | Owner |
| `DELETE` | `/v1/organizations/invites/{invite_id}` | `write:members` | Owner |

The key selects its organization. JWT callers select an organization with
`X-BoxLite-Organization-ID`, or use their default organization. Read and write
scopes are independent; owner and platform-admin keys still need the declared
scope. For example, create a restricted key through the Cloud API/SDK with
`{"name":"member-reader","permissions":["read:members"]}`. It can list users and
invites but cannot invite users or delegate a key with `write:members`.
Console owner-created keys default to both member scopes.

The unmerged Tenant routes and scope names are replaced directly. Previously
stored tenant grants migrate to the equivalent member grants; keys without those
grants do not gain them. Removing a user revokes their organization keys. The last
owner and a user's personal/default organization membership remain protected.

Both lists accept `pageSize` (1–1000, default 100) and `pageToken`. Responses contain
`users` or `invites`, plus `next_page_token` when more records exist. Treat tokens
as opaque and return them unchanged; they are bound to the organization and
resource and never grant access. Lists use ascending resource IDs.

Users have `type: "user"`, `id` (the same as `/v1/me`'s `sub`), `email`, `name`,
`role`, and `added_at`. Email is `null` when absent or the user record is unavailable.
Invites have `type: "invite"`, `id`, `email`, `role`, `status`, `added_at`, and
`expires_at`. Lists include every state; pending invitations past their deadline
appear as `expired`. Expired pending invitations can be cancelled but not accepted.

Create an invitation with `{"email":"teammate@example.com","role":"owner"}`.
The role is required and currently only `owner` is accepted. Optional `expires_at`
must be in the future on initial creation; omission uses
`ORGANIZATION_INVITATION_TTL_SECONDS`, default seven days. Unknown request fields
are rejected. Clients should tolerate additional response fields.

An optional UUID `Idempotency-Key` makes create-invite retries return the original
201 response for 24 hours, scoped to the organization and acting user. A different
payload with the same key returns 422; a concurrent in-progress request returns
409 and may be retried. Replay works after cancellation or expiry and does not
send another email. This guarantee applies to create-invite only; it does not
change Box `/v1/config` capabilities. The email event is not a transactional outbox:
a process crash after commit can still lose notification delivery.

Admin errors use the shared Box shape, for example
`{"error":{"message":"Forbidden resource","type":"AuthError","code":"permission_denied"}}`.
All operations may return 429; respect `Retry-After` when present. Console Cloud
API errors retain their existing flat shape.

Invitees accept through the JWT-only Console endpoint
`/organizations/invitations/{invitationId}/accept`. Acceptance requires the
invited email and does not require member scopes or prior membership. Email links
resolve `/dashboard/user/invitations` against `DASHBOARD_URL` and accept after
sign-in. See [invitation link lifetime](../../../../apps/infra/docs/configuration.md#invitation-link-lifetime).

</details>

### Box usage

[`BoxUsageService`](../../../../apps/api/src/usage/services/box-usage.service.ts) reads one box's
usage from `box_usage_periods_archive`, the same periods the usage export sends for billing.

1. It reads the archived periods of the box in the caller's organization, oldest `startAt` first.
2. With none, it reads the box row by ID and organization: a row answers an empty list, no row
   answers 404. Archived periods outlive the row, so a deleted box stays readable.
3. It encodes each period as the usage export does and returns `{"periods": [...]}`, one entry
   per period with its start, end and allocation. A box bills full compute while running and disk
   alone once stopped, so a stopped period has `cpu` and `memory_gib` of 0.

| Field | Value |
| --- | --- |
| `start_at`, `end_at` | ISO 8601 UTC, to the millisecond |
| `cpu` | vCPUs, as allocated |
| `memory_gib` | GiB, as the export bills it: rounded half-up to six decimal places, so 0.125 GiB steps are exact |
| `disk_gib` | GiB, as allocated |

Usage in a resource is its value times the seconds from `start_at` to `end_at`, counted to the
millisecond. Billing computes the same product from the same exported values, so totals summed
from the periods match the billed quantities.

Example: a box with 0.125 vCPU, 128 MiB memory and 10 GiB disk runs from 10:00:00 to 10:20:00,
then stops until 11:00:00. The read returns two periods:

```json
{"start_at":"2026-11-30T10:00:00.000Z","end_at":"2026-11-30T10:20:00.000Z","cpu":0.125,"memory_gib":0.125,"disk_gib":10}
{"start_at":"2026-11-30T10:20:00.000Z","end_at":"2026-11-30T11:00:00.000Z","cpu":0,"memory_gib":0,"disk_gib":10}
```

The first period bills 0.125 × 1200 = 150 vCPU-seconds and 0.125 × 1200 = 150 GiB-seconds of
memory.

The same service answers `GET /organizations/{organizationId}/usage/boxes` for the console's
Billing → Usage card. It aggregates the organization's archived periods that overlap `[from, to)`
in PostgreSQL using the same validity and memory-rounding rules as the Box read, returning total
resource-hours (`boxCount`, `cpuHours`, `memoryGibHours`, `diskGibHours`) and a paginated per-Box
list ordered by CPU usage descending without depending on Commerce pricing. Limits, defaults and
failure codes are in the [API README](../../../../apps/api/README.md#organization-usage-per-box).

- A running period is not listed. The roll-over closes a running period after a day, so a box
  that runs without stopping can show no usage for up to a day.
- A closed period is listed once the archive job moves it, within about a minute.
- A period that lasted no time is left out. A period the export refuses as malformed is skipped
  with a warning; it is never billed either.
- The route uses its own `box-usage` throttle, not the `authenticated` one. Set
  `RATE_LIMIT_BOX_USAGE_TTL` (seconds) and `RATE_LIMIT_BOX_USAGE_LIMIT`; with either unset it is
  unlimited. A limited response carries `Retry-After`.
- The index `("boxId", "organizationId", "endAt")` on the archive keeps the read off a scan of the
  organization's history.

### Runner CPU incidents

Backoffice uses `GET /admin/runner-cpu-incidents` with an administrator API key
or JWT. Ordinary users and runner credentials receive 403; absent/invalid credentials
receive 401. Responses use `Cache-Control: private, no-store`.

| Query | Contract |
| --- | --- |
| `from` | Required RFC 3339 timestamp with timezone, at most milliseconds. Inclusive lower bound on `windowEndedAt`. |
| `to` | Required RFC 3339 timestamp with timezone, at most milliseconds. Exclusive upper bound on `windowEndedAt`; must be after `from`. |
| `limit` | Integer 1–200; default 50. First N rows in ID ascending order after per-Box maximum selection. |
| `runnerId` | Optional UUID filter. |

```bash
curl --get "https://api.<domain>/admin/runner-cpu-incidents" \
  --header "Authorization: Bearer $BOXLITE_ADMIN_API_KEY" \
  --data-urlencode "from=2026-10-29T00:00:00Z" \
  --data-urlencode "to=2026-10-30T00:00:00Z" \
  --data-urlencode "limit=100"
```

```json
{
  "items": [
    {
      "id": "42",
      "runnerId": "11111111-1111-4111-8111-111111111111",
      "eventId": "22222222-2222-4222-8222-222222222222",
      "highCpuSince": "2026-10-29T00:00:00.000Z",
      "windowStartedAt": "2026-10-29T00:05:00.000Z",
      "windowEndedAt": "2026-10-29T00:07:00.000Z",
      "runnerCpuPercent": 85,
      "boxId": "example-box",
      "image": "ubuntu:24.04",
      "cpuSeconds": 240,
      "samplingComplete": true,
      "receivedAt": "2026-10-29T00:12:01.000Z"
    }
  ]
}
```

Ranking queries have a five-second database statement timeout, including lock
waits. A timeout fails the request without partial results. Valid time ranges
remain unrestricted; a timed-out query can be retried with a narrower range.
The setting is transaction-local and does not affect ingestion or pooled sessions.

The range is `[from,to)` on capture completion time, not high-load start or server
receipt time. Adjacent ranges therefore do not share boundary rows. After the time
and optional Runner filters, each non-null `boxId` appears once, using the row
with the largest `cpuSeconds`; equal values retain the smaller numeric row ID.
Without a Runner filter, the same Box is deduplicated across Runners. All fields,
including the image and capture timestamps, come from that winning row.
Rows with `boxId=null` remain separate observations. Only after this selection are
results ordered by ID ascending and capped at `limit`; additional selected rows
are not returned. There is no pagination. An empty result is `{"items":[]}`. IDs remain
decimal strings to preserve bigint precision; ID order need not match completion
or commit order. Upload retries can add records to older ranges. Repeating a query
still returns only the first N selected rows; this endpoint is a per-Box maximum
view, not a complete incident history. Consumers must recheck the box's
current state before operations: evidence persists after migration or deletion.
`cpuSeconds / window duration in seconds * 100` gives average box CPU percent
on a one-core scale, which can exceed 100%. `samplingComplete=false` means the
ranking uses incomplete measurements; `boxId=null` means no positive CPU delta
was measurable. `image` is the winner's exact `BoxInfo.Image` string from its last
successful counter sample in the window, retained even if that box subsequently
exits. No winner or an older report without image produces `image=null`; an empty
string is preserved. This is the supplied image reference, not a resolved digest.
There is no acknowledgement or automatic box operation.

Runner ingestion is `POST /runners/me/cpu-incidents`, authenticated by the
runner's existing token. Its body is the example row without `id`, `runnerId`
and `receivedAt`. Valid first uploads and retries return 204. The API derives
`runnerId` from credentials, requires more than 80% CPU and at least five minutes
between `highCpuSince` and `windowStartedAt`, validates the capture and counters, and ignores
duplicate event IDs from the same runner. Malformed bodies/queries return 400.
The optional `image` accepts a string or null; it must be absent/null when `boxId`
is null. It travels in this same report without another runner API query.
This internal route is excluded from customer OpenAPI and generated SDKs;
the admin route is described by Nest Swagger.

Deploy the pre-deploy migration, then the API, then runners. See the
[runner monitoring contract](../../../../apps/runner/README.md#sustained-cpu-incidents) for sampling,
retry and restart limitations and [the table schema](schema.md#runner_cpu_incident)
for persistence guarantees.

### Runner memory incidents

Each minute, a host memory reading strictly above 80% triggers an immediate scan
of running Boxes. The Runner reports the five largest readable memory usages,
or fewer when fewer are available. There is no five-minute qualification or
two-minute capture window. CPU incidents retain their existing policy.

`POST /runners/me/memory-incidents` uses the Runner token and returns 204
for first ingestion and retries. The server derives `runnerId` from credentials;
duplicate `(runnerId,eventId)` reports leave the first snapshot unchanged.
The route is internal and excluded from customer OpenAPI and SDKs.

```json
{
  "eventId": "22222222-2222-4222-8222-222222222222",
  "sampledAt": "2026-11-05T00:01:00.000Z",
  "runnerMemoryPercent": 87.5,
  "boxes": [
    { "boxId": "box-a", "image": "ubuntu:24.04", "memoryBytes": "4294967296" },
    { "boxId": "box-b", "image": "python:3.13", "memoryBytes": "3221225472" }
  ],
  "samplingComplete": true
}
```

`boxes` is required and has at most five distinct business Box IDs, ordered by
bytes descending and then ID ascending. Each item requires a string `image`
(empty is preserved) and canonical decimal-string `memoryBytes` between zero
and 9223372036854775807. JSON numbers are rejected to prevent precision loss.
An empty array means no Box could be measured or no Boxes were running.
`samplingComplete=false` means enumeration or at least one reading failed;
the reported ranking then covers only successful observations. Unknown fields,
invalid nested items, duplicate IDs, incorrect ordering, invalid dates, and host
percentages outside `(80,100]` return 400.

Administrators query `GET /admin/runner-memory-incidents` using an admin API
key or JWT. Ordinary users and Runner credentials receive 403; missing or invalid
credentials receive 401. Responses use `Cache-Control: private, no-store`.

| Query | Contract |
| --- | --- |
| `from` | Required timezone-qualified timestamp, inclusive lower bound on `sampledAt`. |
| `to` | Required timezone-qualified timestamp, exclusive upper bound on `sampledAt`; after `from`. |
| `runnerId` | Optional UUID filter. |
| `limit` | Integer 1–200, default 50; first N snapshots in ID ascending order after per-Box maximum selection. |

Timestamps accept at most millisecond precision. Results are `{"items":[...]}`;
each item adds decimal-string `id`, authenticated `runnerId`, and server
`receivedAt` to the snapshot above. Across the full time range and optional Runner
filter, each `boxId` appears only in the snapshot containing its largest
`memoryBytes`, compared as an exact integer. Equal values retain the smaller
numeric snapshot ID. Without a Runner filter, deduplication spans Runners.
Each returned `boxes` array contains only the winning entries from that snapshot,
in their original order, with their original images and snapshot metadata.
Snapshots losing all entries are omitted; originally empty snapshots remain.
Then snapshots are ordered by ID and capped at `limit`. The limit counts snapshots,
not individual Boxes; one snapshot can still contain up to five Boxes.
Stored reports remain intact. Empty results are `{"items":[]}`.
As with CPU queries, ranking has a five-second transaction-local database statement
timeout, including lock waits. A timeout fails without partial results; retry with
a narrower range if necessary. Ingestion and other pooled queries are unaffected.
There is no pagination; repeated queries with the same limit do not enumerate
additional rows. Late retries retain their original `sampledAt`, so historical
ranges can gain records. Box deletion does not remove evidence.

Deploy the [pre-deploy table migration](schema.md#runner_memory_incident), then
the API, then Runners. See the [sampling and retry contract](../../../../apps/runner/README.md#memory-incident-snapshots)
for accounting scope and delivery limitations.

## MCP endpoint

**Service:** `apps/api` · **Path:** `/mcp` · **Port:** `3000` in deployments
(shared with the control-plane API)

The endpoint and its OAuth metadata sit outside the `api` global prefix
([`MCP_ROOT_ROUTES`](../../../../apps/api/src/mcp/mcp-auth-metadata.ts)), so the URL a client
connects to is also the OAuth resource that RFC 9728 discovery checks. The GCP URL
map passes both paths through unchanged, and `/api/mcp` is not served.

A Model Context Protocol server, served from [`mcp`](../../../../apps/api/src/mcp/) over
Streamable HTTP. It speaks both protocol eras on one endpoint: the 2025
`initialize` handshake, served statelessly, and the session-less 2026-07-28
revision. Every POST is answered with one JSON body; `subscriptions/listen` is
refused with `-32601`. A request that carries an `Origin` header is refused with
`403`, because MCP hosts call from servers and CLIs, not browsers.

```
claude mcp add --transport http boxlite https://<api-host>/mcp \
  --header "Authorization: Bearer $BOXLITE_API_KEY"
```

On a stage with `MCP_RESOURCE_URL` set and its tenant configured
([MCP client sign-in](../../../../apps/infra/docs/identity-and-mail.md#mcp-client-sign-in)), leave
out `--header`: the client opens a browser sign-in instead.

**Credentials.** A user API key, or an OAuth token whose audience is
`MCP_RESOURCE_URL`. Dashboard tokens are refused, as are the API keys of machine
principals (proxy, runner, collectors); without `MCP_RESOURCE_URL` every OAuth token
is refused. A `401` carries
`WWW-Authenticate: Bearer resource_metadata=...` naming the RFC 9728 document at
`/.well-known/oauth-protected-resource/mcp`, which lists the API's OIDC issuer
as the authorization server; it is published only when `MCP_RESOURCE_URL` is set,
and otherwise answers 404 (no `/.well-known/` path falls back to the dashboard page).

**OAuth callers.** [`McpAuthGuard`](../../../../apps/api/src/mcp/mcp-auth.guard.ts) turns an OAuth
token into an API-key-shaped caller, so the REST guards apply their API-key rules
unchanged:

| Property | Value |
| --- | --- |
| Organization | The user's default organization, read on every request; changing the default moves existing tokens with it |
| System role | Always `USER`, so no admin exemption applies to a token |
| Permissions | The token's `scope` limited to [`MCP_OAUTH_SCOPES`](../../../../apps/api/src/mcp/mcp-oauth-policy.ts) (box, volume, image and template permissions), then to what the user's role holds; an owner holds all |

[`McpScopeGuard`](../../../../apps/api/src/mcp/mcp-scope.guard.ts) checks every `tools/call` from
an OAuth caller by tool name before dispatch.

- A name outside `MCP_OAUTH_OPERATIONS` answers `403`. New operations are denied
  until listed, and a spec fails until each v1 operation is classified.
- An operation whose route declares a permission the token lacks
  (`RequiredOrganizationResourcePermissions`, read at startup; an `@All` route such
  as the exec and file proxies decides every verb on its path) answers `403` with
  `WWW-Authenticate: Bearer error="insufficient_scope", scope="<granted> <missing>"`,
  so a client that re-authorizes keeps the scopes it had.

A `401` challenge names no scope, so clients request every scope advertised in
`scopes_supported`. This covers all registered tools when the user grants every
scope. Clients with narrower grants may need to request additional scopes.

Check each client's step-up flow on the dev tenant. API-key callers skip both
OAuth checks and use the key's own REST permissions.

**Tools.** `tools/list` returns 10 tools, each with a display title and complete behavior hints:

| Tools | What they do |
| --- | --- |
| `createBox`, `listBoxes`, `getBox`, `startBox`, `stopBox`, `removeBox` | The box operations of the same `operationId` |
| `startExecution`, `getExecution` | Run a command; with `wait` (default) the result carries `stdout`, `stderr`, `exit_code` and `complete` |
| `uploadFiles`, `downloadFiles` | Tar archives as base64 (`body_base64`), up to 8 MiB; `/mcp` accepts JSON bodies up to 12 MiB for this, read only after the caller is authenticated, so an unauthenticated call gets its `401` (or `403` if it carries an `Origin` header) before any of the body is buffered; every other route keeps the default limit |

Each box tool sets all four MCP tool annotations in
[`DIRECT_TOOLS`](../../../../apps/api/src/mcp/mcp-tools.ts), so hosts can prompt before destructive
calls and keep the read-only ones in a read-only mode:

| Tool | Read-only | Destructive | Idempotent | Open world |
| --- | --- | --- | --- | --- |
| `listBoxes`, `getBox`, `getExecution` | yes | no | yes | no |
| `downloadFiles` | yes | no | yes | yes |
| `createBox` | no | no | no | yes |
| `startBox` | no | no | yes | yes |
| `stopBox`, `removeBox`, `uploadFiles` | no | yes | yes | yes |
| `startExecution` | no | yes | no | yes |

The schema ignores the destructive and idempotent hints on read-only tools. Idempotent
describes the effect on the box, so a repeated `removeBox` counts even though it answers
`404`.

Only entries in `DIRECT_TOOLS` are callable with either credential. The internal
catalog supplies schemas for these tools and the attach ticket operation used by
`startExecution`. Adding a REST route or granting a scope does not register a tool.

The catalog is built at startup from [`openapi/box.openapi.yaml`](../../../../openapi/box.openapi.yaml),
[`openapi/admin.openapi.yaml`](../../../../openapi/admin.openapi.yaml) and the product Swagger
document. Tool names and argument schemas are the operations' own; the v1 specs win
an `operationId` both define. An operation is in the catalog only when this API
registered a route for it, so spec operations only `boxlite serve` implements
(snapshots, clone, export, import, `attachBox`) are left out. A product route must
also sit behind `CombinedAuthGuard` with no runner or proxy guard: runner, proxy,
browser-auth, health and JWT-only routes (organizations, roles, invitations, usage)
are left out.

**How a call runs.** A tool call never re-implements a route. It is sent to the
API's own Express app as the REST request for its operation, so that route's guards,
validation, throttles and audit run unchanged:

```
POST /mcp ─▶ McpOriginGuard, McpAuthGuard ─▶ caller
  tools/call ─▶ McpDispatcher ─▶ METHOD /api/... over a per-process Unix socket
                                 no Authorization, x-boxlite-mcp-delegation: <nonce>,
                                 X-Forwarded-For naming the MCP client
             ─▶ CombinedAuthGuard: mcp-delegation strategy ─▶ same caller ─▶ REST route
```

The caller's token is never forwarded (MCP forbids token passthrough). The nonce is
32 random bytes, valid for 30 seconds, consumed on first use and held only in the
process's memory; the socket lives in a fresh `0700` temporary directory, so a
request never reaches another cluster worker. A delegated call is cut off, and the
tool answers with an error, when its response passes 8 MiB, when it sends nothing
for five minutes, or when the MCP client disconnects.

With `wait` enabled, `startExecution` reads output over a read-only attach WebSocket
on the same Unix socket. A one-time ticket authenticates the connection without
a TLS name or port.

The runner replays earlier output from its 256 KiB per-stream backlog.
A wait that expires returns `complete: false` with the output so far.

### Drain a runner

Before draining, confirm the intended API and Worker versions are ready.
Wait for all older instances to exit and their migration jobs to finish.
Zero HTTP traffic does not stop background timers on a live instance.
Keep the deployment stable until cleanup finishes.

A system administrator can call `PATCH /api/admin/runners/{id}/draining` with
`{"draining": true}`. New scheduling queries exclude the draining Runner. Ordinary placement on
another API replica can use its cached candidates for up to two seconds.
An assignment selected before drain may still finish. Wait for those
writes to settle before deleting the Runner.

`GET /api/admin/runners/{id}/draining` returns its drain flag and the state or
blocking reason for each assigned Box and outstanding migration. This read
bypasses the Runner lookup cache so another API replica sees a committed
drain cancellation. Rejected receipts retain a reason during rollback.

Warm pool claims, top-ups and cleanup check the committed Runner state
visible to their SQL statement. Once drain is visible, the pool skips that
Runner for claims and top-ups. These writes take no additional Runner lock.

A write overlapping a drain change can still see the previous state.
For example, a creation can land during drain, a claim can finish, or
a deletion can proceed during cancellation. A completed claim protects
the tenant Box because cleanup also checks ownership in the delete request.

The two writes below are independent examples on the same timeline.

```text
Time ─────────────────────────────────────────────────────────────────▶

Runner A    Drain begins ────────▶ Drain commits
                                       │
Top-up      Reads eligible ────────────┼─▶ Finishes creation
                                       │   └─ Unassigned → delete on next sweep
Claim       Reads eligible ────────────┼─▶ Transfers ownership
                                       │   └─ Tenant owns Box → keep
New claim                              └─▶ Reads draining → skip A
```

Drain requests deletion of unassigned stock even when the Redis counter
reset fails. The caller still receives the reset error. The minute sweep
picks up stock that finishes creating after the initial pass while the
Runner remains draining. A successful tenant claim prevents deletion.
A Box claimed during the transition follows the tenant's ordinary 72-hour
rule, measured from the tenant's continuous compute usage.

The pool checks each region and specification every ten seconds. It counts
matching stock on other eligible Runners, including pending creations, and
replaces only the deficit. Canceling drain restores eligibility without
reversing a deletion request.

A tenant Box that stops on a draining Runner enters migration immediately, regardless
of uptime. Stop receipts and runtime exits update the Box and its last activity
in one SQL statement. If the source is draining, that statement also registers
the migration using the exact timestamp returned by the Box write. The API
requests export after commit. If drain begins after the statement takes its
snapshot, the minute sweep registers the Box if it remains stopped.

A manual start or proxy wake can restart a stopped Box during drain.
The first committed Box update decides where it starts.

```text
Start wins on A → the Box version advances → A starts, B rolls back its candidate
Handoff wins    → B owns the Box           → B starts, A removes its old disk
```

The migration sweep cancels an unclaimed export or first import when the
Box changes. For a claimed job or a retried import, it checks the result
before cleanup. A late import cannot overwrite the newer start intent.
A Box that starts on A becomes eligible again when it stops. Repeated
starts can extend the drain.

Each minute the API checks stopped Boxes, idle Boxes in `error` and running Boxes.
Only running Boxes need 72 hours of continuous compute usage.

#### Moving a Box in error

Suppose Box X timed out during startup on Runner A. The API still records
that X should start. Neither the error nor `recoverable` proves X stopped.

1. Wait for admission, pending changes, lifecycle jobs, active checkpoints
   and earlier migrations to settle. Only admitted tenant Boxes requesting
   `started` or `stopped` can enter capture. Deletion and warm pool cleanup
   follow their own paths.
2. A checks the same native ID before and after export. It accepts a
   stopped Box or a [verified offline failure](../../../../apps/runner/README.md#same-box-migration).
   A live guest stays up. If A is unreachable or the disk is missing
   or unreadable, repair the source without substituting a blank disk.
3. A failed capture keeps X on A and the reason visible after cleanup.
   Rollback retires the matching export and releases its source restriction.
   A fresh attempt can run five minutes after failure. An unsupported mount
   still needs correction.
4. The API checks X's owner, database timestamp, idle state and export
   receipt before import, secret delivery, credential redemption and the
   ownership switch. The same volume and target checks apply as for a
   stopped Box.

| First event | Next event | Result |
| --- | --- | --- |
| A's late create result recovers X | The API rechecks X before switching to B | Roll back the move. X stays on A under the running policy. |
| The API switches X to B | A reports a late lifecycle result | Ignore A's result. X stays on B in `error`. |

An outbound proxy binding requires a stopped Box. If X is in error with
a binding, it stays on A until the binding and Box are both stopped.

After a switch, B holds the disk stopped. X keeps its ID, failure reason
and code, recovery flags and desired state. Migration opens no usage
period and schedules no start.

#### Running Boxes

The API joins adjacent current and archived usage periods for the same Box
and organization.

The scan ignores inverted intervals and never counts them toward uptime.
Any gap in the last 72 hours prevents a forced stop. Activity, label edits and
the time drain began do not reset this clock.

When drain requests a stop, the API switches to disk usage at the end of
the compute period. The stop job ID identifies that open disk period.
If the Runner confirms it skipped the stop and the Box is still running
on the same Runner, the API restores compute for that period. The next
scan can retry immediately. A completed stop keeps disk billing.

The API requires both Runners to advertise `checkpoint-migration-v2`. It
checks archive storage, active checkpoint and migration work, and target
capacity before forcing a stop.

The source reports its native disk ID, restart image and effective
bindings. Immediately before stopping, it
compares that evidence with the live Box under the lifecycle lease.

```text
72 hours → A checks disk, image and bindings
           ├─ Unverified image or mount → keep running
           ├─ No external preparation ───────────────────┐
           └─ B checks tools, mounts, identity or image  │
              ├─ unavailable → try another target or wait│
              └─ ready ──────────────────────────────────┤
                                                         ▼
                             recheck eligibility → stop → register migration
```

The API matches the target's check to the Box, source job and bindings. A positive
check lasts at most three minutes. A failed check delays that target for
five minutes and gives untested candidates priority.

A failed source check waits five minutes before retrying the same Box
version. A new version needs a fresh check.

Migration can probe eligible Runners beyond the top ten. A pending check
occupies only its Runner's slot, so another target can respond if that
Runner goes offline.

A retry removes older finished checks that it supersedes. An Agent retry
keeps checks for other destinations. Capture, restore and cleanup dispatches
retire obsolete checks for the Box. Pending and running probes and actual
backup jobs are excluded from this pruning.

A blocked running Box stays up.
Checking capacity does not reserve the target. If capacity disappears after
stop, the Box waits on its source.

#### Disk transfer and ownership

The Box keeps its public ID and organization. The source captures
a disk archive under `CHECKPOINT_ARCHIVE_PREFIX`. A compatible v2 Runner in
the same region verifies the archive and restores it under that ID.

A stopped Box goes straight to capture. The source uses its recorded
manifest digest or an immutable image reference.

For an older disk with only a tag, the source can pin the verified local
configuration that a restart would use. This recovers restart settings
without establishing the original build. A tag alone with no trustworthy
local configuration blocks capture.

The private archive carries the flattened disk and any verified image
defaults for the pin. A destination can start that disk offline and reuse
its defaults on another move.

If the source only has a digest, the destination must load that build
before taking ownership. A mutable tag cannot replace a missing recorded
build.

If a tag-only source lacks verified defaults, restore its original cache.
The worker rechecks a missing digest after five minutes and retries an
older protocol's refusal after upgrade.

An unsupported mount requires correcting the source or canceling drain.
Inspect the drain status endpoint for the blocking reason.

The API authorizes the same Box's ready volumes by ID, organization and
app scope. It resolves Filestore instances from the configured inventory
and selects the configured GCS or S3 backend for object storage. The
[Runner checks the native bindings](../../../../apps/runner/README.md#same-box-migration)
and transfers the system disk separately.

Both Runners need access to the same storage. Stop closes guest handles
before capture. Coordinate any other writers to shared volumes separately.

The destination checks managed mounts, Agent tools, secret support and
any required image pull against the actual export. The API assigns a
sequence only after the destination passes the required checks.

Import repeats the checks and verifies the candidate. Changing the
required bindings invalidates the transfer. A retry on the
same target keeps the original operation, platform variables and sequence.

The winning import claim receives the Box's inline values or a fresh
single-use Secret Server credential. Issuance checks the active job, target,
operation, sequence, source ownership and Box version. The stored job and
recovery listing contain neither values nor tokens.

The credential expires after 15 minutes. A lost delivery needs a fresh attempt.

Redemption rechecks the active import, Runner, operation, target sequence
and Box version in the same update that consumes it. Canceling drain,
reassigning the target or finishing the job invalidates any unused grant.

For Box X on Runner A, the API checks the import receipt and the source Box
stamp before switching ownership to Runner B.

```text
A owns X when the API starts the migration
  │
  ├─ EXPORT_BOX ──▶ A uploads the stopped disk to shared storage
  │                 API saves the receipt, then A releases its local archive
  └─ IMPORT_BOX ──▶ B downloads, verifies and restores the disk
                    │
                    ▼
            API checks B's result, eligibility and X's source state
              ├─ Verified success, unchanged source ─▶ Switch X to B
              │  A discards the old disk and archive, even if drain was canceled
              ├─ Missing receipt or transient error ─▶ Retry on B during drain
              ├─ Three consecutive failed restores ──▶ Clean B, then the archive on A
              └─ Invalid receipt, changed source or failure after cancellation
                 └─▶ Preserve the user's source state
                     B removes the candidate, then A removes the archive
```

The API counts consecutive failure receipts for the same operation and
target sequence. A timeout or lost receipt breaks the streak and keeps
the import on B. After three failures, A keeps ownership while B removes
the candidate and A removes the archive.

Only after both cleanups succeed can the next drain cycle start a fresh
operation. It prefers compatible Runners that have not recently rolled back
this Box version. If B is the only candidate, it can be selected again.

Set `MAX_CONCURRENT_MIGRATIONS_PER_RUNNER` to the same positive integer on
every API dispatcher (default 2). Each Runner shares its limit across
pending and in-progress disk exports and imports. With two exports on A,
a third waits in its migration row without a job or a running timeout.
An unassigned import can use another eligible target. A retry waits for its
pinned target. Probes, rollback, discard and ordinary jobs bypass this limit.

Stop events and scheduled scans use the same admission check. Only migration
dispatchers take the per-Runner advisory lock. If busy, they defer the transfer.
The transaction releases the lock before Runner notification. A terminal job
frees capacity even if a timed-out transfer is still doing physical I/O.
Verify all dispatchers have upgraded before relying on the limit.

The migration worker checks pending exports and imports every ten seconds.
It skips retries for one minute when a source cannot start capture, no
compatible target is available, or all target checks are in backoff.
The filter runs before choosing the next 100 rows and looking up candidates.
Concurrent API replicas may still select the same rows. If another replica
has updated the check time, the later writer skips the stale snapshot.
If the source loses capture capability before claiming its job, drain status
reports the reason. The same pending job can resume when capability returns.
A busy Box is skipped for this pass so other transfers can advance.
The next scan retries it. The same rule applies when a scan replays a
completion receipt. Direct completion callbacks wait for the current writer.
Before deleting a Runner, the API checks scheduling, assignments and pending
migration work while holding the existing Runner lock.
If drain is canceled before A claims the export, the worker fails the
pending job and releases the migration. No archive needs cleanup. If a
poll wins, the worker waits for the result and cleans up as usual.

If B loses eligibility before claiming the first import, the worker fails
that pending job and releases B for source cleanup. If a poll wins the
race or a previous attempt could have run, B stays assigned for reconciliation.

The decommission scan expires unclaimed source image and destination readiness
checks on retired or missing Runners and on Runners that have lost the
required capability. This includes checks queued after retirement. Real
captures, restores and claimed checks are excluded from probe expiry.

The transfer works with the tenant checkpoint endpoint disabled and consumes
no checkpoint quota.

Set `draining` to `false` to cancel. If the API already dispatched the import,
it still accepts a verified success. A failed import after cancellation
triggers rollback.

Deleting X or requesting a start on A invalidates a pending switch even if
drain remains enabled. A stop already queued can still finish after cancellation.

Ordinary starts do not look up a migration. If the captured disk is still
protected, the source Runner checks its active start assignment and the
superseded export before releasing that exact capture. The start can
proceed before the archive or candidate is cleaned up. It can still wait
for an in-progress local disk operation to release the same Box.

After a successful switch, A stays available until it reclaims the old disk
and archive.
A missing runtime record cannot complete discard while the old disk directory
still exists. The next cleanup pass checks the captured native ID again.

Before switching protocol versions, cancel active drains, let all migration
jobs and cleanup finish, and stop old migration workers. Upgrade the API,
workers and both Runners before resuming drain. The polling binary and the
binary replaying jobs at startup must both support the protocol.

Configure a shared `gs://bucket/prefix/` and grant both Runners access to
its migration objects.

## Runner API

**Service:** `apps/runner` · **Base path:** `/` · **Port:** `3003` in
deployments (`API_PORT` environment variable; in-code default `8080`)

There is one runner daemon per EC2 instance. `GET /` and the development-only
Swagger UI are public; every other route requires the runner bearer token.
BoxLite is embedded in the runner, so these calls operate on the local BoxLite
runtime and its microVMs.

<details>
<summary><b>Health and introspection</b> · 4 routes</summary>

| Method | Path       | What it does                                          |
| ------ | ---------- | ----------------------------------------------------- |
| `GET`  | `/`        | Reports runner process health.                        |
| `GET`  | `/api/*`   | Serves the runner Swagger UI in development only.     |
| `GET`  | `/metrics` | Exposes Prometheus runner metrics.                    |
| `GET`  | `/info`    | Reports runner health, resource metrics, and version. |

</details>

<details>
<summary><b>Box lifecycle</b> · 8 routes</summary>

| Method | Path                              | What it does                                   |
| ------ | --------------------------------- | ---------------------------------------------- |
| `POST` | `/boxes`                          | Creates a box in the embedded BoxLite runtime. |
| `GET`  | `/boxes/{boxId}`                  | Gets local box information.                    |
| `POST` | `/boxes/{boxId}/destroy`          | Destroys a local box.                          |
| `POST` | `/boxes/{boxId}/start`            | Starts a local box.                            |
| `POST` | `/boxes/{boxId}/stop`             | Stops a local box.                             |
| `POST` | `/boxes/{boxId}/recover`          | Recovers a local box.                          |
| `POST` | `/boxes/{boxId}/is-recoverable`   | Checks whether a local box can be recovered.   |
| `POST` | `/boxes/{boxId}/network-settings` | Changes a local box's network settings.        |

</details>

<details>
<summary><b>Embedded BoxLite operations</b> · 14 routes</summary>

| Method    | Path                                           | What it does                                          |
| --------- | ---------------------------------------------- | ----------------------------------------------------- |
| `POST`    | `/v1/boxes/{boxId}/exec`                       | Starts a command inside the local box.                |
| `GET`     | `/v1/boxes/{boxId}/executions`                 | Lists live guest execution IDs, including main; stopped boxes return an empty list without booting. |
| `GET`     | `/v1/boxes/{boxId}/executions/{execId}`        | Gets local execution status.                          |
| `DELETE`  | `/v1/boxes/{boxId}/executions/{execId}`        | Kills a local execution.                              |
| `WS`      | `/v1/boxes/{boxId}/executions/{execId}/attach` | Attaches a WebSocket to local execution I/O.          |
| `POST`    | `/v1/boxes/{boxId}/executions/{execId}/signal` | Sends a signal to a local execution.                  |
| `POST`    | `/v1/boxes/{boxId}/executions/{execId}/resize` | Resizes a local execution's terminal.                 |
| `PUT`     | `/v1/boxes/{boxId}/files?path={path}`          | Uploads a tar stream into the local box.              |
| `GET`     | `/v1/boxes/{boxId}/files?path={path}`          | Downloads a local box path as a tar stream.           |
| `GET`     | `/v1/boxes/{boxId}/metrics`                    | Returns local box metrics.                            |
| `CONNECT` | `/v1/boxes/{boxId}/network/tunnel?port={port}` | Opens a raw bidirectional TCP tunnel to a guest port; answers `409` with code `box_not_running` for a box that is not running, which the proxy uses to wake the box. |
| `POST`    | `/v1/boxes/{boxId}/ssh`                        | Configures guest SSH once after checking that the box is running; otherwise `409 invalid_state`. |
| `POST`    | `/v1/boxes/{boxId}/ssh/enable`                 | Enables saved SSH configuration only while running; otherwise `409 invalid_state`. |
| `GET`     | `/v1/boxes/{boxId}/ssh`                        | Reads guest SSH status; a stopped box answers disabled status without a handle. |
| `DELETE`  | `/v1/boxes/{boxId}/ssh`                        | Disables guest SSH on a running box; otherwise `409 invalid_state`. Never boots.              |

</details>

The runner Swagger files contain historical routes that are no longer
registered by `server.go`; this catalog follows runtime registration.

## Preview proxy API

**Service:** `apps/proxy` · **Base host:** `proxy.<domain>` and
`<port>-<box>.proxy.<domain>` · **Port:** `4000` in deployments (`PROXY_PORT`
environment variable, required)

The proxy is host-routed: a host whose first label parses as `<port>-<box>`
selects the preview forwarding paths, and any other host serves the base-host
utility routes. The preview-warning acceptance route is handled before host
routing, so it works on every host. How the proxy authenticates these requests
and tunnels them to guest ports is in [`proxy/README.md`](../../../../apps/proxy/README.md).

<details>
<summary><b>Proxy routes</b> · 7 routes</summary>

| Method    | Host and path                                         | What it does                                                                                                      |
| --------- | ----------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------- |
| `GET`     | `proxy.<domain>/health`                               | Reports proxy health and version.                                                                                 |
| `GET`     | `proxy.<domain>/login`                                | Starts OIDC login with a host-only PKCE cookie and signed target state.                                           |
| `GET`     | `proxy.<domain>/callback`                             | Completes the OIDC preview authentication flow.                                                                   |
| `GET`     | `<port>-<box>.proxy.<domain>/__boxlite/auth/callback` | Consumes the login handoff and issues a host-only tunnel session cookie.                                          |
| `POST`    | `<any host>/accept-boxlite-preview-warning`           | Records preview-warning acceptance and redirects to the `redirect` form field (the query form is still accepted). |
| `ANY`     | `<port>-<box>.proxy.<domain>/{path...}`               | Reverse-proxies HTTP and WebSocket traffic to the selected box port after preview access checks.                  |
| `CONNECT` | `<port>-<box>.proxy.<domain>`                         | Opens a TCP stream after inbound and tunnel authorization; SDK/CLI sends its organization bearer.                 |

</details>

## Secret Server write API

The `write` and `all` roles serve these endpoints. Callers authenticate with
an allowlisted Google identity or the development bearer token in local and dev. See the
[Secret Server configuration](../../../../apps/secret-server/README.md#server-skeleton).

| Method | Path | Success response |
| --- | --- | --- |
| `POST` | `/internal/v1/boxes/{box_id}/secrets` | `201` for a new transfer or `200` for a matching retry. Returns `secrets` containing `{name, secret_id}` entries in request order. |
| `GET` | `/internal/v1/secrets/{secret_id}` | `200` with metadata for a UUID. The request has no body. |

The POST body is JSON with `org_id`, `created_by`, and a nonempty `secrets` array.
Each entry requires `name`, `value`, `hosts`, `headers`, and `placeholder`.
The limits are 64 secrets per box, 64 KiB per value, and 1 MiB for the JSON body.

Request field names are case-sensitive. Malformed UTF-8 and unpaired Unicode
surrogate escapes receive `400 malformed_json`.

The GET response contains `secret_id`, `org_id`, `scope`, `box_id`, `name`,
`disabled`, `hosts`, `headers`, `placeholder`, `key_id`, `created_by`, and `created_at`.
Both routes omit plaintext values, ciphertext, and encrypted data keys.

Errors use `application/problem+json` with a `code` and, where applicable, a `field`.

| Status | Code or cause |
| --- | --- |
| `400` | POST `malformed_json` |
| `401` | `unauthorized` |
| `404` | GET `secret_not_found`, or `not_found` for an unregistered route |
| `405` | `method_not_allowed`, with the supported methods in `Allow` |
| `409` | POST `box_org_mismatch`, `box_secrets_exist`, or `secret_conflict` |
| `413`, `415` | POST `payload_too_large` or `unsupported_media_type`, respectively |
| `422` | A POST field fails validation, or GET returns `secret_id_invalid` |
| `500` | `internal_error` |
| `503` | `request_timeout` on either route, or POST `encryption_unavailable` |

GET allows two seconds for pool acquisition and the metadata query. If a POST
times out while PostgreSQL is confirming `COMMIT`, the outcome can be unknown.
Retry the identical payload with the same box ID to recover any committed IDs.

See the [write API design](https://github.com/boxlite-ai/boxlite/issues/2626)
for the complete validation rules and field-level error codes.

## Registry proxy API

**Service:** `apps/image-service` (binary `cmd/registry-proxy`) · **Base path:**
`/v2` · **Port:** `4100` in deployments (`REGISTRY_PROXY_PORT` environment
variable) · **Reached:** from inside the stage's network only, at its own Cloud
Run address over HTTP/2

The pull half of the OCI distribution protocol, served so a runner can fetch an
image whose registry credentials only the platform holds. The organization and
the upstream registry ride in the repository name — `<org>/<host>/<repo…>` —
because one proxy serves every registry and the path is what says which. A
manifest is relayed byte for byte and a blob is streamed, so the digest a client
verifies still covers what the upstream served. How callers are authenticated,
which upstreams are reachable, and how redirects are judged is in
[`image-service/README.md`](../../../../apps/image-service/README.md).

<details>
<summary><b>Registry proxy routes</b> · 4 routes</summary>

| Method       | Path                                               | What it does                                                                              |
| ------------ | -------------------------------------------------- | ----------------------------------------------------------------------------------------- |
| `GET`        | `/health`                                          | Reports registry proxy health and version.                                                |
| `GET` `HEAD` | `/v2/`                                             | The distribution version check; answers an unauthenticated caller with a Basic challenge. |
| `GET` `HEAD` | `/v2/{org}/{host}/{repository...}/manifests/{ref}` | Relays the upstream manifest unmodified, with its digest and media type.                  |
| `GET` `HEAD` | `/v2/{org}/{host}/{repository...}/blobs/{digest}`  | Streams the upstream blob, following a registry's redirect to a permitted address.        |

</details>

## Telemetry collector API

**Service:** `apps/otel-collector` · **OTLP/HTTP port:** `4318` ·
**Health ports:** `13133` and `13132`

These VPC-internal interfaces receive box and host telemetry, resolve each box
token to its organization export configuration, and expose collector health.
Only the OTLP/HTTP receiver is enabled; OTLP gRPC is not configured.

<details>
<summary><b>Collector interfaces</b> · 6 interfaces</summary>

| Protocol         | Path or service         | What it does                                                 |
| ---------------- | ----------------------- | ------------------------------------------------------------ |
| `POST` OTLP/HTTP | `:4318/v1/traces`       | Ingests OTLP trace batches.                                  |
| `POST` OTLP/HTTP | `:4318/v1/metrics`      | Ingests OTLP metric batches.                                 |
| `POST` OTLP/HTTP | `:4318/v1/logs`         | Ingests OTLP log batches.                                    |
| `GET` HTTP       | `:13133/health/status`  | Reports aggregate and component health.                      |
| `GET` HTTP       | `:13133/health/config`  | Returns the health extension's component configuration view. |
| gRPC             | `:13132` health service | Serves gRPC health checks.                                   |

</details>

### Box resource history

The Collector sends a Runner bearer token and up to 128 Box IDs to
`POST /api/runners/me/box-metric-owners`. The API returns the organization
for each assigned Box and excludes unassigned warm pool inventory.
The Dashboard calls `GET /api/box/:boxIdOrName/metrics/history` with
`from` (inclusive) and `to` (exclusive) in epoch milliseconds. This internal
route checks organization access and returns 503 when storage is disabled.
See the [aggregation rules](../../../../apps/infra/docs/clickhouse.md#box-metric-history-contract).

## Local development stack

**Service:** `apps/infra-local` · **Unified entry:** `http://localhost:28080` ·
**Ports:** fixed host ports, local only

`make up` in [`infra-local`](../../../../apps/infra-local/) starts the dependency services as
BoxLite boxes and the application processes on the host. Every listener below is
bound on the developer's machine; the host ports are fixed literals in
[`services.py`](../../../../apps/infra-local/compose/services.py) and
[`native.py`](../../../../apps/infra-local/compose/native.py), not deployment values. From
inside a box the same listeners are reachable as `host.boxlite.internal:<port>`.

<details>
<summary><b>Unified entry point</b> · 10 routes</summary>

| Method | Host and path                                | What it does                                                       |
| ------ | -------------------------------------------- | ------------------------------------------------------------------ |
| `ANY`  | `<digits>-<token>.localhost:28080/{path...}` | Forwards signed port-preview hosts to the preview proxy on `4000`. |
| `ANY`  | `localhost:28080/pgadmin/*`                  | Reverse-proxies the pgAdmin UI.                                    |
| `ANY`  | `localhost:28080/jaeger/*`                   | Reverse-proxies the Jaeger UI.                                     |
| `ANY`  | `localhost:28080/auth/*`                     | Reverse-proxies the Rauthy OIDC provider.                          |
| `ANY`  | `localhost:28080/rustfs/*`                   | Reverse-proxies the RustFS S3 API.                                 |
| `ANY`  | `localhost:28080/rustfs-console/*`           | Reverse-proxies the RustFS console UI.                             |
| `ANY`  | `localhost:28080/registry/*`                 | Reverse-proxies the Docker registry v2 API.                        |
| `ANY`  | `localhost:28080/registry-ui/*`              | Reverse-proxies the registry browser UI.                           |
| `ANY`  | `localhost:28080/maildev/*`                  | Reverse-proxies the MailDev caught-mail UI.                        |
| `ANY`  | `localhost:28080/`                           | Responds with a plain-text index of the routes above.              |

Caddy serves these over plain HTTP with `auto_https off`; host `28443` is
reserved for a future `tls internal` block. Its admin API is on host `12019`
(container `2019`), and `GET :12019/config/` is Caddy's own readiness probe —
each of the other services below carries one of its own.

</details>

<details>
<summary><b>Dependency services</b> · 10 services</summary>

| Service       | Host port to container port                           | Interface                                                                         |
| ------------- | ----------------------------------------------------- | --------------------------------------------------------------------------------- |
| `postgres`    | `25432` → `5432`                                      | PostgreSQL wire protocol; `postgresql://boxlite:boxlite@127.0.0.1:25432/boxlite`. |
| `redis`       | `26379` → `6379`                                      | Redis protocol, backing caches, the Socket.IO adapter, and proxy lookups.         |
| `rustfs`      | `29000` → `9000`, `29001` → `9001`                    | S3-compatible object storage API and console UI; probed at `/health`.             |
| `registry`    | `25000` → `5000`                                      | Docker registry v2 API; probed at `/v2/`.                                         |
| `registry-ui` | `25052` → `80`                                        | Registry browser UI.                                                              |
| `rauthy`      | `25556` → `8080`                                      | OIDC provider; issuer `http://localhost:25556/auth/v1/`.                          |
| `jaeger`      | `26686` → `16686`, `26687` → `4317`                   | Trace UI, plus an OTLP/gRPC receiver fed by the local collector.                  |
| `pgadmin`     | `25051` → `5050`                                      | Postgres administration UI; probed at `/misc/ping`.                               |
| `maildev`     | `25053` → `1080`, `25054` → `1025`                    | Caught-mail UI and the SMTP sink the API sends to; probed at `/healthz`.          |
| `otel`        | `24317` → `4317`, `24318` → `4318`, `23133` → `13133` | OTLP gRPC and HTTP receivers, plus a `health_check` extension at `/`.             |

The local collector is the upstream `otel/opentelemetry-collector` image with an
inline config, not the first-party build described in
[Telemetry collector API](#telemetry-collector-api): it enables OTLP gRPC as
well as HTTP, exports traces to the Jaeger box, and answers health at `/`
instead of `/health/status`.

The Rauthy box runs the shared configuration in
[`apps/rauthy/`](../../../../apps/rauthy/), which the `apps/e2e` local stack also mounts.
It seeds two users, the MCP scopes and one public client, `boxlite`.
That client redirects to the dashboard, the Vite dev server and the CLI callback
`http://127.0.0.1:5555/callback`.

MCP clients register by client ID metadata document or dynamic registration and
receive tokens whose audience is the MCP endpoint. `apps/infra` deploys no
Rauthy service; deployed stacks point `OIDC_ISSUER_BASE_URL` at a hosted provider.

</details>

<details>
<summary><b>Application processes</b> · 5 processes</summary>

| Process          | Host port | Interface                                                                  |
| ---------------- | --------- | -------------------------------------------------------------------------- |
| `api`            | `3001`    | Control-plane and hosted BoxLite-compatible APIs; probed at `/api/health`. |
| `dashboard`      | `3000`    | Vite dev server for the dashboard app.                                     |
| `proxy`          | `4000`    | Preview proxy API (`PROXY_PORT`).                                          |
| `registry-proxy` | `4100`    | Registry proxy API (`REGISTRY_PROXY_PORT`); probed at `/health`.           |
| `runner`         | `3003`    | Runner API (`API_PORT`).                                                   |

The local API listens on `3001` rather than the deployed `3000`, which the
dashboard dev server uses; `BOXLITE_LOCAL_API_PORT` overrides it. This stack
points the API's `SMTP_HOST` at its own MailDev box, so the one email the API
sends — the organization invitation — is caught rather than dropped.

</details>

## Externally served APIs

These interfaces are called from this directory but served by systems outside
it, so no route table above owns them. The analytics and billing clients take
their base URL from `GET /config` and disable the corresponding UI when it
is unset; the same document carries PostHog's key and host to the browser.

<details>
<summary><b>External interfaces</b> · 6 APIs, 2 SaaS integrations</summary>

| Interface     | Client                                                                                  | Base URL source                  | What it covers                                                                                                                                                                                             |
| ------------- | --------------------------------------------------------------------------------------- | -------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Analytics API | [`libs/analytics-api-client`](../../../../apps/libs/analytics-api-client/), generated                  | `analyticsApiUrl`                | 8 routes: per-box and organization usage, aggregates, and charts, plus box logs, metrics, and traces.                                                                                                      |
| Billing API   | [`billingApiClient.ts`](../../../../apps/dashboard/src/billing-api/billingApiClient.ts), hand-written  | `billingApiUrl`                  | 22 routes: wallet and top-ups, signup credit delivery, plans, payment methods, invoices, usage series and prices, coupons, billing emails, portal and checkout URLs.                                                               |
| Box admission | [`commerce-box-limit.service.ts`](../../../../apps/api/src/boxlite-rest/commerce-box-limit.service.ts) | `billingApiUrl`                  | 2 server-side reads on Commerce: `GET /plan` and `GET /organization/{organizationId}/plan`, bearer `USAGE_EXPORT_TOKEN`, used by hosted CREATE BOX.                                                        |
| Usage export  | [`api/src/usage/services`](../../../../apps/api/src/usage/services/), hand-written                     | `usageExport.url`                | 2 routes on the same Commerce service, server-side: `POST /internal/usage-events` and `POST /internal/allocation-snapshot`, bearer `USAGE_EXPORT_TOKEN`, which must equal Commerce's `USAGE_INGEST_TOKEN`. |
| Referral code | [`commerce-internal.client.ts`](../../../../apps/api/src/commerce/commerce-internal.client.ts) | `usageExport.url` | `GET /internal/organization?referral-code=`, authenticated with `USAGE_EXPORT_TOKEN` at account creation. |
| Internal state reads | [`box-billing-state.service.ts`](../../../../apps/api/src/box/services/box-billing-state.service.ts) | `usageExport.url` | `GET /internal/billing-states`, server-side bearer `USAGE_EXPORT_TOKEN`. |
| PostHog              | `posthog-js` in the dashboard; `posthog-node` in the API                                               | `posthog.apiKey`, `posthog.host` | Browser analytics; [Cloud API operations](../../../../apps/api/README.md#cloud-api-product-operations); organization and invitation `api_*` events; shared business and [Cloud readiness events](../../../../apps/api/README.md#cloud-readiness-metrics); organization grouping; feature flags. Shared events also reach OTLP. |
| Pylon         | [`App.tsx`](../../../../apps/dashboard/src/App.tsx) widget, production builds only                     | `pylonAppId`                     | Outbound support-chat widget; it registers no route here.                                                                                                                                                  |

The analytics client is generated from
[`swagger.json`](../../../../apps/libs/analytics-api-client/swagger.json). Its four telemetry
routes duplicate the control plane's own [box telemetry](#control-plane-api)
routes, and the dashboard's box telemetry views call the analytics client only —
they disable themselves when `analyticsApiUrl` is unset rather than falling back.
Nothing in this directory registers the analytics or billing paths.

The browser API and Box admission reads live under `/api/billing`, which
`BILLING_API_URL` already includes; admission authenticates with the shared
service token. When `BILLING_API_URL` is configured, the API validates that URL
and the shared token at startup. A request-time transport or 5xx failure is
logged and temporarily leaves creation unlimited without caching the fallback;
rejected credentials and malformed successful responses still return 503.
Successful per-organization resolutions are cached in Redis for 30 seconds.
Internal reads and usage export share `USAGE_EXPORT_URL`; an explicit value
overrides `BILLING_API_URL`'s origin, including an optional path prefix. The API
resolves that default in [`configuration.ts`](../../../../apps/api/src/config/configuration.ts),
and each client appends its internal route. Without either URL, enabled exporters
require `USAGE_EXPORT_URL` explicitly. `BILLING_API_URL` enables internal reads;
the two export flags independently control their respective delivery jobs.
The internal base and token are validated whenever a consumer is enabled.
Internal reads reject URL userinfo; export-only URLs with userinfo select Basic
auth instead of bearer authentication. Commerce reaches back
in one direction only: it resolves organization ownership against this control
plane using the caller's own token. The `billing` API role and `BILLING_API_KEY`
that widen [organization suspend/unsuspend](#control-plane-api) exist for
Commerce, which does not currently call them.

Admission applies the plan value to the organization's non-finalized Box total.
`STOPPED` and `UNKNOWN` Boxes count, while `ERROR`, `DESTROYING`, `DESTROYED`,
`ARCHIVING`, and `ARCHIVED` do not. The billing client is hand-written rather
than generated, so neither side detects its divergence. Five of its 20 routes —
the billing-email group — have no
implementation in Commerce, of which only `email/verify` has a live caller here
([`EmailVerify.tsx`](../../../../apps/dashboard/src/pages/EmailVerify.tsx)); Commerce in turn
serves card default/delete, `plan/pay-open-charge`, and a credit admission API
that nothing in this repository calls.

</details>

### Organization billing admission

The Cloud API reads Commerce once per collection under a renewable Redis lease.
The request timeout is 10 seconds. The next collection starts 30 seconds after
the request finishes, including after an HTTP failure. Each accepted result
publishes a shared negative-organization set and a separate batch for stopping
running Boxes. The Redis write checks lease ownership.

```text
Commerce snapshot → Redis publication → API memory (5-second refresh)
                                      → stop worker → Box lifecycle
```

A negative balance adds the organization. Zero or positive removes it. A missing,
invalid or errored row keeps the last admission decision for that organization.
An unsuccessful collection keeps the previous successful timestamp and snapshot.
Each process serves its last loaded set during read failures. Every API replica
loads the Redis baseline at startup, including replicas without Commerce
credentials. It uses ordinary admission until a baseline is available.

Box, Checkpoint and Volume creation, Box start, tenant recovery, exec and Box
file transfers use the method-level `BillingAdmissionGuard`. After authentication
and organization permission checks, it checks the selected organization before
resource lookup or idempotency replay. A member of both A and B receives
`403 insufficient_balance` when acting for a blocked A, even for a missing
Box or source Checkpoint. With B's credentials, the same member can use B's
Boxes when B is funded. A Box outside B still returns 404.

WebSocket attach checks the authenticated organization during the upgrade.
A Box-scoped ticket used with a Box name resolves the name to validate the
grant first. Admin recovery and public tunnel traffic obtain the billing
organization from the target Box.

Box creation checks the balance again after runner selection, including creates
with inline secrets, before any secret is written. An exec or file transfer refused after readiness may
already have started the Box, so its `Idempotency-Key` replays the refusal
instead of allowing another attempt.

A Volume create that passes the guard can write its record and finish provisioning,
even if the organization turns negative before either step. When an App deployment
changes the current Box's image, size or volume mounts, the API checks the balance
at submission and saves that decision with the deployment. Its worker can
provision missing volumes, delete the old Box, create the replacement and
activate the release. A subsequent replacement request checks the current
balance. The replacement Box is eligible for the normal billing stop scan.
Initial deployments and CI jobs check again at dispatch.

The Proxy keeps no balance state. Connections that are already open, including
public tunnel traffic, continue until the stop worker stops the Box. Waking it
again goes through the API's balance check, and the Proxy relays the refusal.

Apps service-status views read the last stored Supervisor report while an
organization is blocked. Stored logs and their follow stream remain available.
An explicit `?box=1` log read requires a connection to the Box and returns
the billing refusal before contacting the Supervisor.

The stop worker owns a separate lease and keeps its position by creation time
and Box ID. Each new batch authorizes stops only for organizations it confirms
as negative. The worker submits each normal platform stop within 30 seconds of
the **start** of the Commerce request. An accepted stop can finish later.
For example, an eight-second request leaves 22 seconds for stop submissions.
The next collection begins at second 38 even if a stop is still running.

## Services without a first-party API

<details>
<summary><b>Non-API services and bundled tools</b> · 7 entries</summary>

| Service                     | Role                                                                                                                                                                                                                                                                                                                                                                                     |
| --------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `apps/dashboard`            | Static browser application; it consumes the control-plane API and the [externally served APIs](#externally-served-apis), and registers no server API.                                                                                                                                                                                                                                    |
| `apps/rauthy`               | Development-only configuration for the third-party Rauthy OIDC provider. The endpoints Rauthy serves are its own, not a BoxLite-owned API; its listener is catalogued under [Local development stack](#local-development-stack). |
| `apps/infra`                | Infrastructure-as-code and deployment tooling; it does not run an application API.                                                                                                                                                                                                                                                                                                       |
| `apps/infra-local`          | Local service orchestration; it registers no API of its own, but every listener it starts is catalogued under the [local development stack](#local-development-stack).                                                                                                                                                                                                                   |
| `apps/e2e`                  | End-to-end test client; it calls deployed APIs but does not expose one.                                                                                                                                                                                                                                                                                                                  |
| `apps/box-images`           | Image build inputs; they produce box images and do not run a service.                                                                                                                                                                                                                                                                                                                    |
| `apps/hack`, `apps/scripts` | Development and code-generation utilities; they register no API of their own.                                                                                                                                                                                                  |

RustFS, the registry UI, MailDev, Jaeger, pgAdmin and Caddy run only in the
local development stack. Their interfaces are listed under
[Local development stack](#local-development-stack).

Libraries under `apps/libs` — generated API clients and shared Go packages —
are consumed by the services above; they are not services. A generated client
specification alone is therefore not treated as a live endpoint unless a
runtime application registers the route. Where a client has no in-repo server,
it is listed under [Externally served APIs](#externally-served-apis).

</details>
