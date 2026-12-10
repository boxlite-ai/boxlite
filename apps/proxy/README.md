## TL;DR

The proxy authorizes box access through the control plane and tunnels traffic through the box's runner.

# BoxLite preview proxy

`apps/proxy` is the Go service behind `https://<port>-<box>.proxy.<domain>`. It checks with the
control-plane API that the caller may reach the box, then forwards the request to that port inside
the box through the box's runner. GCP runs two replicas on GKE Autopilot; AWS uses ECS Fargate.
Both expose port 4000 behind a load balancer that terminates public TLS.
See [infrastructure networking](../infra/docs/networking.md) and [architecture](../infra/docs/architecture.md).

- Routes: [service interfaces](../../docs/contributing/architecture/platform/api.md#preview-proxy-api)
- Place in the platform: [hosted platform](../../docs/contributing/architecture/platform/README.md)

## Architecture

```mermaid
flowchart TB
    classDef scope_external fill:#eceff1,stroke:#607d8b,color:#1f2933
    classDef scope_compute fill:#dcfce7,stroke:#16a34a,color:#1f2933
    classDef scope_execution fill:#ffedd5,stroke:#ea580c,color:#1f2933

    subgraph external["External"]
        client(["Browser, SDK, or CLI"])
        idp(["OIDC IdP"])
    end

    subgraph control_plane["Control plane"]
        proxy["Preview proxy<br/>apps/proxy"]
        api["Control-plane API<br/>apps/api"]
    end

    subgraph runner_process["Runner daemon"]
        runner_api["Runner API<br/>apps/runner"]
        subgraph embedded_boxlite["embedded BoxLite runtime"]
            boxlite_core["BoxLite runtime"]
            boxes[["Box microVM<br/>guest port"]]
        end
    end

    client client_to_proxy@-->|"preview host request"| proxy
    proxy proxy_to_api@-->|"access, runner, activity"| api
    proxy proxy_to_runner@-->|"tunnel"| runner_api
    runner_api runner_to_boxlite@-->|"DialGuestPort"| boxlite_core
    boxlite_core boxlite_to_boxes@-->|"guest TCP"| boxes
    client client_to_idp@-.->|"login, private tunnel"| idp
    proxy proxy_to_idp@-.->|"code exchange"| idp

    class external scope_external
    class control_plane scope_compute
    class runner_process scope_execution
```

The proxy asks the API whether the box has inbound access enabled and whether the requested guest
port has an active tunnel and the caller meets its access policy. It resolves the box's runner and records activity before forwarding.

## Preview hosts

The first label of the host is `<port>-<id>`, where `<id>` takes one of two forms:

| `<id>`     | Meaning                                                           | Minted by                                                                           |
| ---------- | ----------------------------------------------------------------- | ----------------------------------------------------------------------------------- |
| `d-<hex>`  | Hex-encoded box ID: box IDs are mixed-case, and hostnames are not | `getNetworkTunnelUrl` in [`box.service.ts`](../api/src/box/services/box.service.ts) |
| `<box ID>` | Raw box ID, still accepted from URLs minted before the encoding   | nothing current                                                                     |

The proxy root host serves the utility routes listed in
[service interfaces](../../docs/contributing/architecture/platform/api.md#preview-proxy-api).

### Platform and customer domains

With `PROXY_APP_DOMAIN` set (the deploy passes the stage's `STACK_USER_DOMAIN`), a Host one label
under it — `demo.apps.example` — is a platform subdomain bound to one box port through
`PUT /api/v1/domains/{domain}/target`. The `appDomainHost` classifier covers both platform and customer domains; domain
source is independent of its binding target. It drops any port and trailing DNS
root dot, lowercases the hostname, then asks `GET /api/preview/domains/{hostname}` on every
request. The API's domain service resolves the stored box-port target; its preview controller
then checks the target's public tunnel, inbound and box state before returning `{boxId, port}`.
For Box targets, private tunnels and other refusals return `404`, and an
API failure is `502` — the proxy never falls back to a stale answer or to the legacy parse. The
lookup is not cached, so a released name stops forwarding at once; the port's access verdict keeps
its 3-second cache. There is no sign-in on Box-target hosts: a box with inbound disabled is a `404`, not
a redirect. `/health`, `/login`, `/callback`, and `/__boxlite/auth/callback` under a platform subdomain belong to the user's service, and
the browser warning applies as on any box host. The app domain's apex itself is not a box host.

An App target resolves to `{type: "app", environmentId}`. The proxy forwards its HTTP requests
and WebSocket upgrades to `/api/internal/apps/ingress/{environmentId}` on the platform API,
preserving the public Host, application Authorization, cookies, query and body. Proxy identity
uses `X-BoxLite-Proxy-Token`; incoming identity and Supervisor control headers are removed.
The AppGateway checks the hostname binding and applies App access and end-user login before
forwarding to its private Box tunnel. Raw CONNECT on an App hostname is refused; it cannot
bypass the AppGateway's HTTP access policy.

Domain ownership and bindings survive tunnel revocation. Binding a name does not
publish its port, and unbinding does not revoke it. Domain lookup itself carries no
access verdict; the preview controller combines lookup and authorization in this
single API request so HTTP, WebSocket and CONNECT retain the same access policy.

Other valid DNS hosts always use the same exact customer-domain lookup.
Only a `<port>-<box>` label beneath `PROXY_DOMAIN` uses the generated parser;
other names beneath that suffix still use exact domain lookup.
`3000-somebox.customer.example` cannot bypass ownership by looking like a generated URL.
Unknown or suspended customer names return 404; an unavailable API returns 502.
Utility paths on customer hosts belong to the Box, while the proxy's own host
continues serving its health/login routes. IP-host `GET /health` also answers
load-balancer and Kubernetes probes; this exception does not expose login or callback paths.
The API requires DNS/HTTPS readiness bounded by subscription eligibility for customer domains.
TLS terminates at the existing GCP
TargetSSLProxy using its Certificate Manager map; this feature does not enable local TLS.

## Request paths

| Request                           | Upstream                                                     | Access rule                                   |
| --------------------------------- | ------------------------------------------------------------ | --------------------------------------------- |
| HTTP or WebSocket to a guest port | Reverse proxy over a runner CONNECT tunnel to the guest port | Inbound enabled and active tunnel declaration |
| Raw `CONNECT` to a guest port     | TCP tunnel through the runner                                | Inbound enabled and active tunnel declaration |

The HTTP path in code:

```text
  StartProxy (— · apps/proxy/pkg/proxy/proxy.go:78) — registers the catch-all route for preview hosts
    └─ NewProxyRequestHandler (— · apps/libs/common-go/pkg/proxy/proxy.go:116) — reverse proxy for one request
      ├─ GetProxyTarget (Proxy · apps/proxy/pkg/proxy/get_box_target.go:49) — choose the upstream
        ├─ appDomainHost / resolveAppDomain (Proxy · apps/proxy/pkg/proxy/app_domain.go) — a platform subdomain: the API names the port and applies every check
        ├─ parseHost (Proxy · apps/proxy/pkg/proxy/get_box_target.go:311) — canonical port plus box ID
        ├─ getBoxInboundEnabled (Proxy · apps/proxy/pkg/proxy/get_box_target.go:224) — ask the API for the inbound mode, cached 3 s
        ├─ authorizeTunnel (Proxy · apps/proxy/pkg/proxy/tunnel_auth.go:140) — check active declaration, credentials and cookie scope before any guest dial
        └─ updateLastActivity (Proxy · apps/proxy/pkg/proxy/get_box_target.go:382) — renew activity every 50 s
      └─ dialGuestPort (Proxy · apps/proxy/pkg/proxy/get_box_target.go:140) — dial each new upstream connection
        └─ dialGuestPortWithWake (Proxy · apps/proxy/pkg/proxy/guest_wake.go:52) — dial, waking a stopped box
          ├─ getBoxRunnerInfo (Proxy · apps/proxy/pkg/proxy/get_box_target.go:182) — runner URL and key, cached 2 min
          ├─ dialRunnerTunnel (— · apps/proxy/pkg/proxy/tunnel.go:113) — CONNECT through the runner to the guest port
          ├─ wakeBox (Proxy · apps/proxy/pkg/proxy/guest_wake.go:174) — POST ensure-ready to the API, once per box
          └─ waitForGuestPort (Proxy · apps/proxy/pkg/proxy/guest_wake.go:125) — poll the woken port, once per port
```

The upstream URL `http://<box ID>:<port>` is only a routing key. `dialGuestPort` is the transport's
`DialContext`: it resolves the box's runner and returns a tunneled connection, so HTTP connection
pooling reuses tunnels per box and port. Raw `CONNECT` requests skip this router and go to
`handleTunnelConnect` in [`tunnel.go`](pkg/proxy/tunnel.go), which dials through the same
`dialGuestPortWithWake`.

Every HTTP/WebSocket request and CONNECT checks `POST /api/preview/{boxId}/tunnels/{port}/access`.
It requires an active declaration, inbound enabled, and a box outside destroying/archiving states.
The endpoint returns only the tunnel ID, box, port, mode and authorization generation; it never
returns token hashes. Token verification happens in the API. The proxy does not cache grants;
the API caches each `boxId:port` lookup in Redis for three seconds, keyed without any token.
The legacy public-only GET endpoint remains for rolling upgrades and never admits private tunnels.
Prepare and revoke evict that entry, so revocation blocks the next request; inbound and box-state
changes take effect within the three-second window. Already-open streams continue until they close. A failed access check never records activity or wakes the box.

## Waking a stopped box

A request to a declared port on a stopped box wakes it. The aim is that the first request succeeds
when the box and its service come up within 30 seconds
([`guest_wake.go`](pkg/proxy/guest_wake.go)):

1. The proxy dials first, so a running box costs no extra API call. A failed dial to a running
   box returns at once, so a port that nothing serves is still a `502`.
2. The runner refuses a box that is not running with `409` and code `box_not_running`. It does
   not boot the box itself, so the API stays the only path that starts one. A box paused for a
   snapshot is refused the same way until it thaws.
3. The proxy calls `POST /api/preview/{boxId}/ensure-ready`. The API takes the same steps as SDK
   auto-resume: it refuses a box with auto-resume off, refuses a box in a state that cannot
   resume (such as archived or resizing), records activity, checks that the organization is not
   suspended, and starts the box under its state-change lock. A box the API records as started and
   meant to stay started, such as one paused for a snapshot, is never refused, whatever its
   auto-resume setting, so the proxy keeps polling until it thaws. Concurrent requests for one box share one call per proxy
   replica, and the API lock turns the calls from all replicas into one start.
4. A resumed box replays its `cmd`, so its service listens a few seconds after the box starts.
   The box's network acks a tunnel only once the guest accepts it, so the runner answers `502`
   until then. The proxy polls the dial every 500 ms, and concurrent requests for one port share
   that poll. The poll closes the connection it gets, then each request dials its own. A request
   that arrives during this window gets `502` on its first dial, not `box_not_running`, so it
   joins the wake in progress for that box rather than failing. The wake lasts as long as the
   shared poll, so it stays joinable even after the request that started it hangs up.
5. If the guest port opens within the budget, the proxy serves the request. If startup is still
   in progress after 30 seconds, the proxy returns `503 BOX_STARTING` with `Retry-After: 3`.
   If the readiness request failed unexpectedly and the port stayed closed, it returns
   `503 upstream_unavailable` with the same retry header.

Only a port that passed the tunnel check reaches this path, so an undeclared port never wakes a
box.

## Authentication

Inbound disabled rejects every caller with 403. An undeclared or revoked port returns 404.
Public tunnels need no credential. Any access token or `X-BoxLite-Authorization` sent to a public
tunnel is stripped without being checked, so even an invalid or repeated one still gets through.
Private tunnels use these sources:

1. `X-BoxLite-Authorization: Bearer <API key or JWT>` for SDK/CLI CONNECT and explicit platform auth.
2. `X-BoxLite-Access-Token` or the `boxlite-access-token` query parameter for external visitors.
3. A valid `__Host-boxlite-tunnel-session` cookie.
4. `Authorization: Bearer ...` as a compatibility fallback when no token or valid platform session
   exists. Otherwise the application's own Authorization header is preserved.

An explicitly supplied invalid platform credential fails; it cannot fall back to a cookie.
Reaching a tunnel needs only membership in the box's organization: API keys must belong to that
organization, with any permissions, and JWT users must be members. Creating or revoking a tunnel
needs `write:boxes`. Accepted credentials, including membership, are revalidated for every request
without a positive cache, so a removed member loses access on the next request. Rejection-cache
keys contain a credential hash, never its plaintext.

The signed session binds tunnel ID, box ID, port, authorization generation, authentication kind,
issue time and expiry. It lasts one hour and is renewed on an authorized HTTP response in its last
fifteen minutes. User sessions recheck membership before renewal and access.
It is host-only (`Secure; HttpOnly; Path=/; SameSite=Lax`, no Domain), including behind TLS termination.
Browser sessions need an HTTPS browser-facing scheme (`PROXY_PROTOCOL=https`). Over plain HTTP the
browser drops the cookie: the token URL authorizes only that document request, so its scripts,
styles, fetches and in-app links fail with 401. SDK/CLI CONNECT and the token header work over
either scheme. Revoke/recreate changes the generation, invalidating old
sessions. Existing legacy cookies expire naturally and cannot authorize a new private tunnel.

The browser keeps a token URL. Before tracing and guest forwarding, the proxy removes the token
query/header and a Referer containing it; private responses use no-store and no-referrer.
All platform cookies, including other boxes' legacy cookies, are removed before reaching the guest.
Guest Set-Cookie values using reserved platform names are discarded; application cookies remain.
Cookie-authenticated cross-origin fetches, writes and WebSocket upgrades are rejected.
Without an `Origin`, a cookie request passes only as a top-level `GET`/`HEAD` document
navigation, with `Sec-Fetch-Site` of `same-origin` or `none`, or with no Fetch Metadata at all.
Safe top-level navigation remains allowed, including the OIDC return redirect.

A long-lived WebSocket has no HTTP responses on which to renew a cookie. It remains connected after
cookie expiry. An idle page also cannot renew silently without a request; reloading its retained
token URL creates a new session. Tokenless background requests after expiry receive 401.

HTML navigation without credentials can sign in with OIDC. The target sets a host-only browser
nonce and sends signed state to `/login` on the base host. That host keeps its own host-only PKCE
cookie, verifies state at `/callback`, and checks organization access. A 30-second, single-use
handoff ticket (stored under its SHA-256 hash in the API's Redis) then returns to the target host.
Only the matching browser and target can exchange it for the tunnel cookie. No parent-domain
platform cookie is issued; neither the JWT nor the persistent tunnel token appears in the handoff.

## Rollout

Apply the additive migration, upgrade **all API replicas**, then the proxies, then SDK/CLI clients.
No switch gates private creation once the API advertises `private_tunnels_enabled`, so create
private tunnels only after all proxies have upgraded. Older proxies use the public-only
endpoint and reject private tunnels. Before every private prepare, new SDKs fetch `GET /v1/config`
live and require `capabilities.private_tunnels_enabled`; an older API omits it, so the client refuses
before its POST handler, which ignores `isPublic`, could publish the port. The check and the POST
may reach different replicas, so do not expose mixed old/new API replicas to private creation. Configure edge/load-balancer logging to redact the token query too; proxy-side sanitization
cannot change logs already written by the edge.

## Failure responses

| Situation                                                                                     | HTTP or WebSocket                                                                                                                                                                                                          | `CONNECT`                                                                                 |
| --------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------- |
| The API refuses the Box owner for a negative balance                                          | `403 insufficient_balance` · `Insufficient balance. Top up your organization to continue.`                                                                                                                                 | Same response                                                                             |
| The preview authority, port, or encoded Box ID is malformed                                   | `400 invalid_argument` · message describes the invalid input                                                                                                                                                               | `400 invalid_argument` · `invalid tunnel host` or `invalid tunnel box ID`                 |
| The Box has inbound access disabled                                                           | `403 permission_denied` · `box inbound access is disabled`                                                                                                                                                                 | Same response                                                                             |
| The Box is missing or hidden from the caller                                                  | `404 not_found` · `box not found` or the API's message                                                                                                                                                                     | Same response                                                                             |
| The domain has no reachable binding or the port has no active tunnel                          | `404 not_found` · `not found: domain not found` or `tunnel not found`                                                                                                                                                      | `404 not_found` · `tunnel not found`                                                      |
| A private tunnel receives no usable credential                                                | `302` to OIDC for HTML navigation when OIDC is configured, otherwise `401 unauthenticated` · `private tunnel requires an API key, JWT, or access token`                                                                    | `401 unauthenticated` · `private tunnel requires an API key, JWT, or access token`        |
| A private tunnel receives an invalid credential or a rechecked session grant has changed      | `401 unauthenticated` · `invalid tunnel token`, `invalid platform credential`, or `tunnel session changed`                                                                                                                 | Same response                                                                             |
| An access token parameter is malformed or the caller supplies conflicting credentials         | `400 invalid_argument` · `invalid tunnel token parameter`, `invalid tunnel token`, or `ambiguous tunnel credentials`                                                                                                       | Same response                                                                             |
| A cookie-authenticated cross-origin request is denied                                         | `403 permission_denied` · `cross-origin tunnel session denied`                                                                                                                                                             | Same response                                                                             |
| The inbound mode lookup is unavailable after retries                                          | `503 upstream_unavailable` · `box inbound mode unavailable` or the API's message                                                                                                                                           | Same response                                                                             |
| The API rejects the proxy's credential during inbound, Runner, or readiness lookup            | `503 upstream_unavailable` · `box inbound mode unavailable`, `runner lookup unavailable`, or `box readiness unavailable`                                                                                                   | Same response                                                                             |
| The inbound lookup returns an unreadable or invalid mode                                      | `502 upstream_unavailable` · `invalid box inbound mode response`, or `504 timeout` with that message on a read deadline                                                                                                    | Same response                                                                             |
| The domain, tunnel access, or bearer validation lookup fails                                  | `502 upstream_unavailable` · the domain lookup error, `tunnel access unavailable`, `invalid tunnel access response`, or `platform authorization unavailable`. A typed deadline returns `504 timeout` with the same message | Same status and code. A domain lookup error uses `tunnel access unavailable`              |
| A readiness request reports a suspended organization                                          | `403 permission_denied` · `Organization is suspended`                                                                                                                                                                      | Same response                                                                             |
| The Box is stopped with auto-resume disabled or is in a state that prevents resume            | `409 invalid_state` or `409 stopped` · the API's message, such as `Box <id> has auto-resume disabled`                                                                                                                      | Same response                                                                             |
| The API reports an engine or internal Box failure                                             | `503 engine_unavailable` for a temporary engine failure or `500 internal` for an internal or unclassified failure · the API's message and `boxId` when supplied                                                            | Same response                                                                             |
| The API reports a customer-attributed Box failure                                             | `400 invalid_argument`, `409 invalid_state`, `422 image_pull_failed`, or `429 resource_exhausted` · the API's message and `boxId` when supplied                                                                            | Same response                                                                             |
| The API reports a non-initializing `UNKNOWN` state                                            | `503 upstream_unavailable` · `Box <id> cannot be resumed (state: unknown)`                                                                                                                                                 | Same response                                                                             |
| The readiness request fails unexpectedly and the port stays closed until the wake budget ends | `503 upstream_unavailable` · `box readiness unavailable`, with `Retry-After: 3`                                                                                                                                            | Same response                                                                             |
| The wake budget ends while startup is still in progress                                       | `503 BOX_STARTING` · `box is starting; retry shortly`, with `Retry-After: 3`                                                                                                                                               | Same response                                                                             |
| The runner or a running Box's port is unreachable                                             | `502 upstream_unavailable` · `box unreachable`                                                                                                                                                                             | Same response                                                                             |
| The proxy times out opening the Runner tunnel                                                 | `504 timeout` · `box unreachable`                                                                                                                                                                                          | Same response                                                                             |
| The proxy times out waiting for guest HTTP response headers                                   | `504 timeout` · `box unreachable`                                                                                                                                                                                          | Guest HTTP headers are carried inside the open tunnel                                     |
| The proxy cannot create or renew a browser tunnel session                                     | `500 internal` · `cannot create tunnel session` or `cannot renew tunnel session`                                                                                                                                           | `CONNECT` does not issue or renew browser sessions                                        |
| The server cannot hand the HTTP connection to the tunnel handler                              | Not applicable                                                                                                                                                                                                             | `500 internal` · `connection hijacking unavailable`                                       |
| Client connection takeover or the opening handshake fails during transport                    | Not applicable                                                                                                                                                                                                             | The connection closes and the proxy logs a transport failure event without an HTTP status |

HTTP and WebSocket refusals and pre-tunnel `CONNECT` refusals carry a JSON body with `message`
and `code`. The `CONNECT` column describes the response before the tunnel opens. Once it opens,
the proxy passes bytes through the tunnel. Inbound and tunnel authorization refusals occur before
the proxy wakes the Box or records activity.

For R025 and R029, the proxy distinguishes ProxyGuard's service-credential rejection from a
suspended organization by matching the API message `Proxy credentials required`.

The browser login routes use the same JSON fields. Invalid login arguments return
`400 invalid_argument`. Browser-state mismatches, rejected authorization codes, and missing or
expired handoff tickets return `401 unauthenticated`. A session lookup or final access check can
return `403 permission_denied` or `404 not_found`. OIDC and handoff dependency failures return
`502 upstream_unavailable`, explicit deadlines return `504 timeout`, and encoding failures
return `500 internal`.

## Organization billing admission

The API decides whether the Box owner has sufficient balance. When tunnel access, Box-domain
lookup, or the readiness request returns `403 insufficient_balance`, the proxy sends that JSON
refusal to the client before forwarding the request or opening the tunnel. An invalid tunnel
credential receives its authentication error.

Traffic to a running Box continues until the Cloud API's billing stop stops the Box; its open WebSockets,
CONNECT tunnels and SSH connections close with it. Waking it again goes through the API's balance check.
An Apps worker signs its private supervisor calls for an admitted Box replacement, so the wake for that
replacement passes the API's check. The App gateway checks visitors after its own access rules and before
waking or reaching the deployment.

For a rolling upgrade, deploy the Cloud API first. The proxy requires the Box owner's `organizationId` in the
tunnel-access and Box-domain lookup responses, and forwards it with activity reports.

## Box activity

Each proxied request and each CONNECT tunnel reports activity to the API at once and then every
50 seconds until the connection closes, so an idle policy does not stop a box that is in use. A
per-box cache drops reports made within the previous 45 seconds.

## Caches

| Cache                     | Key                      | TTL   |
| ------------------------- | ------------------------ | ----- |
| Box inbound mode          | box ID                   | 3 s   |
| Runner URL and API key    | box ID                   | 2 min |
| Rejected credential       | box ID + credential hash | 2 min |
| Activity already reported | box ID                   | 45 s  |

The caches live in Redis when `REDIS_HOST` is set, as in the local stack
([`native.py`](../infra-local/compose/native.py)). Otherwise each process keeps its own caches in
memory. Neither deploy stack in `apps/infra` gives the proxy `REDIS_*` settings, so a hosted proxy
caches in memory unless its stage adds them.

## Other behavior

- **CORS** permits explicit-credential requests; private cookie authentication additionally requires the exact tunnel origin. A request carrying `X-BoxLite-Disable-CORS: true`
  leaves CORS to the app in the box.
- **Preview warning**: with `PREVIEW_WARNING_ENABLED`, browsers see an interstitial page until they
  accept it, which sets a cookie for 1 day. Non-browser clients, WebSockets, and requests
  carrying `X-BoxLite-Skip-Preview-Warning: true` skip it. An access token does not skip it, since
  public tunnels ignore tokens; the page posts the return URL, token included, in its form body,
  and accepting returns the browser to that token URL. The return URL uses the `PROXY_PROTOCOL`
  scheme, so behind a TLS-terminating load balancer (`ENABLE_TLS` unset) it stays `https`.
- **Shutdown** waits up to `SHUTDOWN_TIMEOUT_SEC` (default 1 hour) for open requests and tunnels. A
  second signal forces the exit.
- **Tracing** stamps `boxlite.box_id` on the span of each proxied HTTP request. CONNECT tunnels
  bypass the router and have no span.

## Calls to other services

The preview host format and the reserved paths are the proxy's public contract. Everything below
is internal and changes together with the API and the runner.

| Service | Call                                                                                     | Credential                                                   |
| ------- | ---------------------------------------------------------------------------------------- | ------------------------------------------------------------ |
| API     | `GET /api/config` at startup, for unset OIDC settings                                    | `PROXY_API_KEY`                                              |
| API     | `GET /api/preview/{boxId}/inbound`, `POST /api/preview/{boxId}/tunnels/{port}/access`    | `PROXY_API_KEY`                                              |
| API     | `GET /api/preview/{boxId}/access`                                                        | The caller's bearer token                                    |
| API     | `GET /api/runners/by-box/{boxId}`, `POST /api/box/{boxId}/last-activity`                 | `PROXY_API_KEY`                                              |
| API     | `POST /api/preview/{boxId}/ensure-ready`, when the runner reports the box is not running | `PROXY_API_KEY`                                              |
| Runner  | `CONNECT /v1/boxes/{boxId}/network/tunnel?port={port}`                                   | The runner's key from `by-box`, in `X-BoxLite-Authorization` |

## Configuration

Settings come from the environment. `.env`, then `.env.local`, then `.env.production` in the
working directory override it, but loading stops at the first file that is missing
([`config.go`](cmd/proxy/config/config.go)).

| Variable                                                                                                                   | Purpose                                                                                                            |
| -------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------ |
| `PROXY_PORT`                                                                                                               | Listen port (required)                                                                                             |
| `PROXY_PROTOCOL`                                                                                                           | `http` or `https`, for redirects and `X-Forwarded-Proto` (required)                                                |
| `PROXY_API_KEY`                                                                                                            | Bearer key for API calls; fallback input to purpose-separated session signing (required)                           |
| `PROXY_APP_DOMAIN`                                                                                                         | Platform app-domain root (the stage's `STACK_USER_DOMAIN`); the root itself is excluded from app lookup            |
| `PROXY_DOMAIN`                                                                                                             | Generated-host namespace; if omitted, derived from the API proxy URL template                                      |
| `BOXLITE_API_URL`                                                                                                          | Control-plane API base URL, ending in `/api` (required)                                                            |
| `OIDC_CLIENT_ID`, `OIDC_CLIENT_SECRET`, `OIDC_DOMAIN`, `OIDC_PUBLIC_DOMAIN`, `OIDC_AUDIENCE`                               | Login for private tunnels; an unset client ID, domain, or audience comes from the API's `/config` at startup       |
| `TUNNEL_COOKIE_KEY`                                                                                                        | Optional independent cookie-signing secret, shared by all proxy replicas; rotating it invalidates browser sessions |
| `COOKIE_DOMAIN`                                                                                                            | Legacy setting; platform session and login cookies are always host-only                                            |
| `ENABLE_TLS`, `TLS_CERT_FILE`, `TLS_KEY_FILE`                                                                              | Serve TLS directly; platform auth cookies are always `Secure`                                                      |
| `REDIS_HOST` and the other `REDIS_*` settings                                                                              | Shared caches                                                                                                      |
| `PREVIEW_WARNING_ENABLED`                                                                                                  | Browser warning page                                                                                               |
| `SHUTDOWN_TIMEOUT_SEC`                                                                                                     | Drain limit                                                                                                        |
| `OTEL_LOGGING_ENABLED`, `OTEL_TRACING_ENABLED`, `OTEL_EXPORTER_OTLP_ENDPOINT`, `OTEL_EXPORTER_OTLP_HEADERS`, `ENVIRONMENT` | Telemetry                                                                                                          |

## Build and test

```bash
make test:apps:proxy
make fmt:apps:proxy
```

From `apps/`, the Nx project `proxy` wraps the same commands in its `build`, `serve`, `test`, and
`lint` targets ([`project.json`](project.json)). `make build:apps` and `make test:apps` cover the
whole apps workspace, this service included. `make up` in [`apps/infra-local`](../infra-local/)
runs the proxy on port 4000 with the rest of the local stack.

## Related code

- [`cmd/proxy/main.go`](cmd/proxy/main.go): startup, telemetry, and signal handling
- [`pkg/proxy/proxy.go`](pkg/proxy/proxy.go): router, middleware, caches, and the CONNECT split
- [`pkg/proxy/get_box_target.go`](pkg/proxy/get_box_target.go): host parsing, upstream choice, API
  lookups, and activity
- [`pkg/proxy/tunnel_auth.go`](pkg/proxy/tunnel_auth.go), [`pkg/proxy/tunnel_login.go`](pkg/proxy/tunnel_login.go):
  credentials, session isolation and OIDC login
- [`pkg/proxy/tunnel.go`](pkg/proxy/tunnel.go): CONNECT tunnels to the runner
- [`pkg/proxy/guest_wake.go`](pkg/proxy/guest_wake.go): waking a stopped box and retrying the guest dial
- [`pkg/proxy/warning_page.go`](pkg/proxy/warning_page.go): preview warning page
- [`../libs/common-go/pkg/proxy/`](../libs/common-go/pkg/proxy/): shared reverse proxy and stream relay
- Runner side: [`network_tunnel.go`](../runner/pkg/api/controllers/network_tunnel.go) and
  [`guest_port_tunnel.go`](../runner/pkg/boxlite/guest_port_tunnel.go)

## Cloud feature usage

After successful guest HTTP forwarding (2xx/3xx or 101), or an accepted CONNECT with a Runner connection,
Proxy attempts a nonblocking local enqueue. A separate background worker batches observations using the
existing API URL and Proxy token; no analytics request is awaited by forwarding. A full queue drops evidence.
The reporter has its own HTTP transport, a two-second upload deadline and no retries or redirects.
Invalid reporter configuration disables collection without stopping Proxy.
See [collection and loss boundaries](../api/README.md#cloud-feature-use-evidence).
