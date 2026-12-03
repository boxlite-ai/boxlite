# Outbound proxy contract

**Status:** Proposed capability. This contract and its fixture scenarios define the behavior
that later changes will implement and verify.

The host enforces a Box's selected proxy through the existing
[outbound snapshot](outbound-contract.md#connection-ownership). Destination policy checks
the business target first. The captured transport then connects to the approved literal IP
and port, preserving the hostname for origin TLS and HTTP.

The proposed paths use the same captured route for approved TCP and external DNS queries.

```mermaid
flowchart LR
    guest[Guest]
    subgraph host[BoxLite host]
        snapshot[Outbound snapshot]
        target[Destination checks]
        dns[Gateway and host resolvers]
    end
    guest -->|TCP| target
    guest -->|DNS| dns
    snapshot -.->|Captured route| target
    snapshot -.->|Captured route| dns
    target -->|Approved IP and port| proxy[Registered proxy]
    dns -->|Pinned DoH endpoint| proxy
    proxy --> business[Business target]
    proxy --> doh[DoH service]
```

## Registration and binding

An organization can register named proxies, each with one public endpoint URL. A Box selects
at most one registration by name in `network.outbound.proxy`. Names are immutable and unique
within the organization, matching `^[a-z0-9][a-z0-9-]{0,62}$`.

Under the existing organization prefix, `/proxies` accepts `POST` and `GET`, and
`/proxies/{name}` accepts `GET`, `PATCH`, and `DELETE`.

Members may read. Dedicated organization permissions govern mutation, and Box writers may
bind within their organization.
Missing and foreign names both return HTTP `404`.

The optional `credential` is a write-only object with `username` and `password` strings.
Omitting it on `PATCH` preserves it, and explicit `null` clears it. A change in scheme or
authority for a credentialed registration requires an explicit credential choice.

Registry readbacks expose the name, canonical URL, registration revision, and
`credential_configured`. Credential material travels only through authenticated host
control. Registry and outbound readbacks, Guest inputs, ordinary Box options, logs, and
exports omit it.

### Cloud registry

The registry uses the current organization from the Box API authentication context.
Members can list and read registrations. Creating or updating one requires
`write:proxies`, and deleting one requires `delete:proxies`.

Credential submission uses JSON over the REST API. The MCP operation catalog excludes
credential writes.

API key and organization role requests and responses carry outbound proxy grants in
the optional `proxyPermissions` array. For example, use `permissions: ["write:boxes"]`
and `proxyPermissions: ["write:proxies"]` to grant both capabilities. The existing
`permissions` field retains its published values.

When updating a role, omit `proxyPermissions` to keep its current proxy grants or send
`[]` to clear them. A role must have at least one permission across both fields.

Cloud stores each accepted revision with its own authenticated credential envelope.
For example, a successful `PATCH` that returns revision 2 reports what the registry
accepted. A Box may still hold revision 1.

An active or pending reference protects its exact revision and blocks deletion with `409`.

The API enables the registry with `OUTBOUND_PROXY_REGISTRY_ENABLED=true`.
Operators supply `OUTBOUND_PROXY_REGISTRY_KEYS` as a deployment secret containing a JSON
map from key IDs to Base64-encoded 32-byte keys. The API checks that its configured ring
can read every retained key ID before starting with the registry enabled.

Provision dedicated, unique key material and keep older keys for persisted envelopes and backups.
Provision the next key to every reader before activation.
Activate the initial key before submitting credentials to a new registry.

The registry store can activate a key and re-encrypt a revision while preserving
its identity. It can retire an inactive key after its last envelope is gone.

Enable the feature only on a deployment qualified to fence the previous database
generation during cutover. Runner credential dispatch and recovery also require
exact-epoch validation.

| Box input | Required behavior |
| --- | --- |
| Create with `proxy` omitted or `null` | Leave the Box unbound. |
| Create or replace with a registration name | Resolve it in the Box's organization. |
| Complete replacement omits `proxy` on a bound Box | Reject the incomplete replacement, including while outbound is disabled. |
| Complete replacement specifies `proxy: null` | Request explicit unbind through revisioned control. Destination policy still applies. |
| Disabled mode includes a binding | Retain the binding and block new egress. |

For example, `{"mode":"enabled","allow_net":["packages.example.com"],"proxy":"build-egress"}`
selects `build-egress` for allowed traffic. Failure to use the proxy ends the attempt.

A proxy binding requires either an HTTPS V0 Runner with protected bootstrap and
readback or an authenticated V2 Runner with fresh protected queue readiness.
Bound create skips the warm pool. Ineligible placements fail before dispatch or
credential delivery.

A protected Box can unbind only if its assigned Runner can attest the exact unbound state.
If the Runner cannot do so, refuse before reservation or dispatch and retain the existing
binding and references.

## Protocols and DNS

Set `network.outbound.udp` to `proxy` together with an enabled policy and a
registered proxy name to forward guest datagrams. SOCKS5 uses UDP ASSOCIATE.
HTTP and HTTPS use HTTP/1.1 CONNECT-UDP capsules.

A new binding blocks external UDP when `udp` is omitted or explicitly set to
`blocked`. A policy replacement that omits `udp` retains the preference while
the Box stays bound. Unbind clears the preference and restores the ordinary UDP
policy.

The Runner installs each opted-in UDP revision closed. Cloud commits the
release generation after the Runtime confirms that the installed and durable
revisions match and that the attempt has cleared. A carrier negotiation failure
drops the attempted UDP flow.

Cloud holds superseded credential references until the matching generation is
confirmed open or the owning Runtime epoch is sealed and terminated. A replacement
request received during release leaves the existing generation pending.

```mermaid
sequenceDiagram
    participant C as Cloud API
    participant R as Runner Runtime
    participant B as gvproxy
    C->>R: Apply the bound revision
    R->>B: Install the revision with UDP closed
    B-->>R: Report the installed revision and generation
    R->>R: Persist the matching revision and clear the attempt
    R-->>C: Report the installed and durable evidence
    C->>C: Commit the exact UDP release generation
    C->>R: Release or retry the same revision and generation
    R->>B: Open the matching generation once
    B-->>R: Confirm the open generation
    R-->>C: Report the exact open evidence
    C->>C: Retire superseded credential references
```

| Scheme | Default port | Tunnel and authentication |
| --- | --- | --- |
| `http` | 80 | HTTP/1.1 CONNECT, unauthenticated or Basic over plaintext TCP. |
| `https` | 443 | HTTP/1.1 CONNECT inside TLS, unauthenticated or Basic with verified endpoint identity. |
| `socks5` | 1080 | SOCKS5 CONNECT, unauthenticated or RFC 1929 username/password over plaintext TCP. |

Canonicalize the URL host and reject userinfo, query, fragment, non-root paths, invalid ports,
and unsupported schemes. Each credential field has 1–255 printable ASCII bytes, and a Basic
username cannot contain a colon.

Reject redirects and authentication downgrade. SOCKS uses CONNECT for TCP and
UDP ASSOCIATE for opted-in datagrams. Use HTTPS for first-hop credential
confidentiality.

Normalize mapped IPs before candidate checks. Refuse private, deployment-protected, and
non-public special addresses, including the host alias.

Check both pre-NAT and approved connection addresses for business TCP. Ordinary TCP,
inspected TCP, and secrets MITM use the same selected route.

Setup, including resolution and candidate retries, has a 30-second budget or the shorter
caller deadline. Direct bootstrap DNS resolves only registered proxy endpoint names.

Gateway DNS serves local records. With a binding, both gateway listeners and the host business
resolver send external lookups to a deployment-pinned DoH endpoint through the captured proxy.
An unbound route uses its configured system resolver.

Proxy or DoH failure ends the operation. A proxy-capable bridge limits external DNS to 64
concurrent lookups and accepts up to 32 gateway TCP DNS sessions in either mode.

The lookup budget is five seconds. The bridge closes a session after a ten-second message read or write deadline.

A managed outbound policy replacement closes the previous UDP relay before acknowledgement,
including when the proxy name stays the same. External UDP, including UDP DNS and QUIC, follows
the Box's UDP mode. The bridge discards old replies queued for the guest-link writer and waits
for admitted writes to complete a full frame.

Guest reads can occur after acknowledgement for frames completely written before it. A partial
stream frame leaves the link unusable for confirmation until framing is re-established. Shutdown closes
the guest-link socket to release blocked writes before joining delivery work.

Gateway DNS and DHCP remain available. Unbind restores ordinary policy for new direct endpoints.

The trusted host startup call selects a proxy-capable bridge. It supplies an optional binding
separately from the ordinary bridge configuration.

The host-only snapshot PUT carries the next route and its revision. A null route explicitly unbinds.
The services socket exposes the same zone store as the two managed DNS listeners.

```text
Bound DNS lookup → captured proxy → pinned DoH
Old UDP reply → IP fragments retain the generation → tap → guest-link writer drops sealed fragments
```

The UDP relay marks replies with their generation. The bridge applies two version-pinned dependency
patches to preserve that marker through IPv4 and IPv6 fragmentation and the tap frame writer.

The native archive build, bridge unit tests, coverage, and vet use the same patch script. It runs
`git apply` on temporary copies, so the module cache and any local vendor tree keep their upstream sources.

Dependency upgrades must rebase both patches and pass the real-tap IPv4 and IPv6 fragment tests.

### Bridge proxy connector

The registered connector verifies the proxy address and both business addresses before opening a
socket. The standalone bridge forwards IPv4 guest targets. HTTPS verifies the endpoint certificate
chain and registered name before negotiating either carrier.

The connector caps the HTTP response headers at 32 KiB, including interim replies to a TCP CONNECT.
For TCP, a final 2xx starts raw tunnel data at the end of the headers. For UDP, an HTTP/1.1 101
with CONNECT-UDP and Capsule Protocol confirmation starts the capsule stream.

SOCKS5 offers exactly one authentication method and validates the complete reply before returning.

One deadline covers dial, TLS and proxy negotiation, and the connector releases the socket on failure.
The by-name dialer can advance past a refused connection IP or a well-formed SOCKS5 host-unreachable or
connection-refused reply. Proxy failures stop the operation, and combined setup remains bounded
by the original deadline.

```mermaid
sequenceDiagram
    participant D as TCP dialer
    participant C as Proxy connector
    participant P as Selected proxy
    D->>C: Approved target and setup deadline
    C->>C: Check proxy and business addresses
    opt Addresses pass the checks
        C->>P: Dial and negotiate within the deadline
        P-->>C: Proxy reply
    end
    alt Successful setup
        C->>C: Clear deadline and finish cancellation handoff
        C-->>D: Tunnel with buffered bytes
    else Candidate-specific refusal
        C->>C: Close any setup socket
        C-->>D: Refusal allows another candidate
        opt Budget remains
            D->>C: Try the next approved address
        end
    else Proxy failure or budget expiry
        C->>C: Close any setup socket
        C-->>D: End setup with a redacted error
    end
```

The bridge pins its public address tables in [proxy_address_ranges.csv](../../../src/deps/libgvproxy-sys/gvproxy-bridge/proxy_address_ranges.csv).
Deployment deny prefixes override registry results.

The longest special-purpose match must be globally reachable. Native IPv6 proxy addresses
also require an allocated unicast range.

| IANA XML snapshot | Updated | SHA-256 |
| --- | --- | --- |
| [IPv4 special-purpose](https://www.iana.org/assignments/iana-ipv4-special-registry/iana-ipv4-special-registry.xml) | 2025-10-09 | `37f334466c842387a8aee8d1ae7a6d5b2208ef27eb8964072538b73ee2f5b21d` |
| [IPv6 special-purpose](https://www.iana.org/assignments/iana-ipv6-special-registry/iana-ipv6-special-registry.xml) | 2025-10-09 | `660acf0201b462b8d820605ba1cb20c4ed216acd883ee4a55a17453d73d4c3aa` |
| [IPv6 unicast allocations](https://www.iana.org/assignments/ipv6-unicast-address-assignments/ipv6-unicast-address-assignments.xml) | 2025-10-10 | `22f9a545e020ea6b9adea9ea0276f3157e32c838682459a45bfe7760de0aefc3` |

On refresh, split each special-purpose address list into one row per prefix and keep only
`True` as `allow`. Keep `ALLOCATED` as `allow` for the IPv6 allocation rows and `deny` for
every other value in either table. Review the diff and run `make test:unit:gvproxy`.

## Revisions and failure behavior

The [shared revision contract](outbound-contract.md#revisions-and-acknowledgements) owns
the update precondition, complete snapshot, and common acknowledgement format. The
registration revision identifies the proxy version independently of the Box policy revision.
A stale public `If-Match` returns `412` before mutation or Runner dispatch.

Bind acknowledges publication after the host has stopped external UDP relays and settled writes
to the guest-link socket.

```mermaid
sequenceDiagram
    participant Cloud
    participant Runner
    participant Host as Runtime and gvproxy
    Cloud->>Runner: Conditional bind for the assigned epoch
    Runner->>Host: Apply the complete candidate
    Note over Host: Close external UDP endpoints and fence guest-link writes
    Note over Host: Install and persist the new snapshot
    Host-->>Runner: Report installed route and epoch
    Runner-->>Cloud: Return authenticated application evidence
    alt Exact evidence
        Note over Cloud: Confirm the candidate
    else Evidence is missing or mismatched
        Note over Cloud: Preserve pending references and reconcile
    end
```

Confirm a proxy update only with authenticated application evidence matching the Box,
assigned Runner, runtime epoch, policy, and exact registration revision or explicit unbound
state. Exact same-epoch readback of the durable, installed candidate can settle a lost
acknowledgement. An old read or a pending attempt leaves the outcome uncertain.

While an update is uncertain, retain the committed and pending references and return `409`
to conflicting writes. Deleting a referenced registration or retiring a referenced version
returns `409`.

New flows capture the installed route, and established TCP keeps its captured route. Rotation
does not immediately revoke established tunnels.

After reassignment, keep new egress closed until the old runtime epoch is confirmed terminated
and durable state is reconciled. Ordinary Box deletion retains evidence and references while
the old instance or its application state is unresolved. A generic Runner `404` alone does
not establish that the exact epoch terminated.

A policy-only legacy write refuses a bound or unresolved Box before mutation. Legacy
destructive recovery likewise refuses before destruction unless the exact assignment and
epoch are clear of binding and recovery state. Clear unbound Boxes use the existing controls.

The outbound status resource separates desired, committed, pending, and installed identities.
For the current confirmed installation, `proxy.diagnostic.code` can report the last
terminal business TCP proxy failure as `proxy_unreachable`, `proxy_auth_failed`,
`proxy_handshake_failed`, or `proxy_timeout`.

DNS-only failures and locally refused destinations leave the sample intact.
A replacement starts with an empty sample.
If state is changing or the Box row cannot be read without waiting, ordinary status
remains available and omits the diagnostic.

When every placement candidate is known incompatible, a bound create returns HTTP 503
with `code: outbound_create_rejected` and no Box ID. Its `diagnostic.code` is
`runner_proxy_tls_unsupported` if an HTTP V0 candidate exists and
`runner_proxy_unsupported` otherwise. Inconclusive capability checks retain the
generic capacity response.

A stopped bound V2 Box can restart on its owning Runner after it proves
readiness. A legacy V2 Runner or a different owner returns the unsupported
diagnostic before writing start intent. Proxy-triggered auto-resume uses the
same guard.

## Protected Runner bootstrap

Register a service-managed V0 Runner using its ordinary HTTPS API URL, such as
`https://runner-2.example.com:3003/`, and its unique Runner token. Configure the
service with `API_VERSION=0`, `ENABLE_TLS=true`, `TLS_CERT_FILE`, and `TLS_KEY_FILE`.
Cloud uses its normal trust store and verifies the registered hostname.

Use the same registration and TLS configuration after upgrading the Runner.
Verify health and authenticated bootstrap capability on the registered URL.
Default and extra `mdeploy` slots use ordinary V2 configuration and registration.

```mermaid
flowchart LR
    operator[Operator]
    cloud[Cloud Runner adapter]
    runner[V0 Runner HTTPS listener]
    operator -->|Register HTTPS URL and unique token| cloud
    operator -->|Configure normal server TLS| runner
    cloud -->|Verified HTTPS and Bearer token| runner
    runner -->|Exact attempt authorization over HTTPS| cloud
```

Cloud reserves the exact attempt before sending its preparation and launch requests.
The Runner checks TLS and Bearer authentication, then authorizes each request with
Cloud under the Box's local admission lease. Cloud checks the assigned Runner,
attempt and request fingerprint against the primary Box record.

The initial create has a 120-second launch budget. Cloud repeats the same
preparation at most four times after a connection reset before the response.
The public 30-second wait can return the admitted Box ID while the attempt is
still active.

Cloud records launch confirmation using a deadline comparison on the primary
in the conditional write for that attempt. A write admitted before the cutoff
can commit later. Cloud waits for the exact committed row before releasing the
gate.

A receipt from an attempt that missed the cutoff only identifies what to
retire. Cloud keeps the proxy reference until the Runner proves closure, native
absence, and removal of that attempt's volume records.

Preparation persists the allocation owner before creating the native Box with
startup and networking disabled. Runtime rejects ordinary or implicit startup
of that Box until the exact protected launch is authorized. Runtime sends the
route and effective policy to the shim through a versioned, single-use stdin record.

On Linux, the Runner needs a cgroup v2 that can contain the shim and its namespace descendants. Runtime checks membership before sending credentials and keeps the attempt unresolved until it can establish that the exact child and its process tree have exited. A delayed request for a retired attempt is refused even after the Runner reopens the Box.

Protected bootstrap requires automatic removal to be disabled. A managed
launch publishes `STARTED` only after exact release of its held generation.
Cloud emits the normal state notification after the transaction commits.

The API can queue a stop by setting `desiredState` to `STOPPED` and marking it
pending. A bootstrap record blocks ordinary non-`STARTED` state updates and
Runner reassignment. The stored generation blocks ordinary `STARTED` writes
after retirement.

The original Runner writes the retired receipt outside the native Box row before
removing the exact allocation and its volume records. It verifies absence before
reporting closure. A restart can resume cleanup and return the original evidence.

Runtime gives the private pipe five seconds to transmit the launch record. A timeout or cancellation closes stdin and signals the pending shim to terminate.

The protected receipt requires Guest readiness and exact installed policy, registration, and epoch evidence from gvproxy. Until an authorized bootstrap settles, policy-only changes and legacy recovery cannot replace the protected route. Cloud registry transactions and live rotation use their respective [registry and runtime-update slices](#acceptance-and-ownership).

An authorized recovery launch supplies a gate generation. The bridge closes Guest egress before attaching the NIC and retains the gate across policy replacement. The assigned Runner can release the gate only with matching boot attempt, epoch, generation, policy revision, and route evidence.

Release and seal return a retryable error when another Runner operation holds the target lease. The API then releases the Box row lock so the in-flight authorization callback can finish.

Compatible V0 Runners advertise nonblocking epoch control. Release, seal, and managed-route requests require a try-only lease, which older Runners reject before acquiring a lease. The API keeps managed work due until a compatible Runner can handle it.

Sealing records a durable release fence, closes ingress, and waits for admitted UDP writes. If the shim has already exited, Runtime verifies termination of the exact process tree before recording the same release fence. Cloud holds the reference until it can settle the exact retirement.

For a running gated epoch, complete route updates reserve the predecessor and candidate under the Runtime Box lock. A successful unbind records a durable marker alongside its new revision. Both policy-only writes remain blocked until Cloud commits the exact unbound state and Runtime confirms release of the marker.

If Runtime cannot persist a live candidate, it can restore the same predecessor route under a fresh revision. Cloud requires matching installed and durable readback, the exact failed attempt and predecessor, and cleared Runtime pending state before adopting that revision. The database transaction keeps the predecessor pin and removes only the abandoned candidate pin.

If Cloud cannot finalize a confirmed update, it reacquires the Box lock and reads primary state. When the exact candidate remains installed and Cloud still owns the original pending attempt, it reserves one restoration to the pinned predecessor. Cloud retains the failed candidate's pin until restoration is confirmed or the epoch is sealed and terminated.

Cloud reserves a named binding with the Box before first boot. The managed launch request carries the reference, and the assigned Runner receives the pinned route in its one-time authorization response. After a lost boot reply, Cloud keeps the pin until it confirms the launch or the Runner completes retirement.

Runtime can report retirement before Runner finishes allocation cleanup. Cloud retries exact retirement, then settles the pending attempt after Runner confirms completion. A failed first launch requires allocation closure, while an in-place restart keeps its allocation.

Once a launch enters retirement, a late installation receipt can only identify the epoch to seal and retire. A fresh attempt must produce its own release proof before Cloud can publish readiness.

After reassignment, Cloud fences the previous launch before looking up its receipt. It seals an installed epoch and closes the old allocation before transferring an unconfirmed launch's pending pin to the replacement. The replacement alone can authorize that revision even if the registration rotated while cleanup was pending.

A failed restart can prove that it never spawned while the preceding attempt still owns the allocation. Cloud retains that attempt's committed pin and completes its cleanup before allowing the replacement to start.

Cloud admits up to sixteen Boxes per reconciliation tick. Pending settlements and registry rollouts each get up to eight slots when both have due work. Either can use unused slots from the other.

An eligible unbound Box uses the same managed bridge with an explicit unbound route. For a running Box on an older bridge, stop it and request a start before binding. Once it has started, send a complete outbound replacement naming the registration.

The rollout worker scans due work every 30 seconds. A tick claims up to 16 Boxes, checks up to 16 registry markers, and backs off unreachable Boxes by desired version. Registry PATCH returns the new registry revision while the committed and installed Box versions may still reflect the prior route.

For stop, deletion, or reassignment, Cloud saves proof that egress is fenced before settling termination. Planned stop retains the native Box and its volumes, while deletion and reassignment wait for exact closure. The existing PR06 retirement journal persists evidence so a lost removal reply can be retried.

For V2, the API commits each retirement command before waiting, and the Runner
result commits in an independent transaction. Reconciliation uses exact evidence
from each completed command to authorize the next step.

```mermaid
sequenceDiagram
    participant W as API retirement waiter
    participant DB as Box and Job transactions
    participant R as V2 Runner and Runtime
    W->>DB: Commit the seal Job
    Note over W: Wait without holding the Box lock
    R->>DB: Claim Job and commit exact seal receipt through result API
    W->>DB: Record seal evidence and commit the termination Job
    R->>DB: Commit exact termination receipt through result API
    W->>DB: Settle termination and queue removal for delete or reassignment
    R->>DB: Commit exact removal receipt through result API
```

[Controller-runtime](https://pkg.go.dev/sigs.k8s.io/controller-runtime/pkg/controller)
also uses per-key workqueue reconciliation. BoxLite uses durable Jobs and a
Runner-local journal to recover exact effects on VMs and volumes after a lost reply.

Read `GET /boxes/{box_id}/network/outbound/status` for the desired, committed, pending, and installed proxy identities. An unknown readback leaves the installed identity empty, and the policy fields retain Cloud's last committed view. With the Rust REST SDK, use `create_with_outbound_proxy` or `update_outbound_proxy` for a name or explicit unbind.

```mermaid
sequenceDiagram
    participant Cloud
    participant Runner as V0 Runner
    participant Runtime
    participant Shim as Shim and gvproxy
    Cloud->>Runner: Prepare Box with startup and network disabled
    Cloud->>Runner: Send attempt and proxy reference over registered HTTPS
    Runner->>Cloud: Claim exact attempt under the Runner lease
    Cloud-->>Runner: Grant the pinned route
    Runner->>Runtime: Admit attempt under Box lock
    Runtime->>Runtime: Store attempt and epoch
    opt Preparation succeeds
        Runtime->>Runtime: Record potential child before spawn
        Runtime->>Shim: Spawn and verify child identity and containment
        Runtime->>Shim: Write launch record with a five-second deadline
        alt Write completes within the deadline
            Runtime->>Shim: Close stdin for the shim to decode the record
        else Pipe times out or caller cancels
            Runtime->>Shim: Close stdin and signal the child to terminate
            Runtime->>Runtime: Retain attempt until termination is proved
        end
    end
    alt Guest ready and installed route matches
        Shim-->>Runtime: Confirm policy, registration and epoch
        Runtime-->>Runner: Exact confirmed receipt
        Runner-->>Cloud: Authenticated confirmed receipt
        Cloud->>Runner: Release exact epoch and gate generation
        Runner-->>Cloud: Return exact release evidence
        Cloud->>Cloud: Commit STARTED and publish the state notification
    else Uncertain or failed launch
        Cloud->>Runner: Request exact attempt retirement
        Runner->>Runtime: Serialize retirement with startup
        alt No child was created or exact termination is proved
            Runtime-->>Runner: Persist and return retired receipt
            Runner->>Runner: Journal receipt and verify allocation cleanup
            Runner-->>Cloud: Authenticated retired and closed receipt
        else Child termination is unconfirmed
            Runtime-->>Runner: Leave attempt unresolved
        end
    end
```

```mermaid
sequenceDiagram
    participant Cloud
    participant Old as Previous Runner
    participant New as Assigned Runner
    participant Bridge as New Runtime and gvproxy
    Cloud->>Old: Seal exact old epoch and drain admitted writes
    Old-->>Cloud: Return sealed durable and pending evidence
    Cloud->>Cloud: Persist evidence and keep previous ownership
    Cloud->>Old: Terminate exact old attempt
    alt Exact termination confirmed
        Old-->>Cloud: Return terminal receipt
        Cloud->>Cloud: Resolve references and retire previous assignment
        Cloud->>New: Start with pinned route and fresh gate generation
        New->>Bridge: Close egress before connecting Guest network
        New-->>Cloud: Attest fresh epoch and installed route
        Cloud->>Cloud: Confirm fresh epoch and pinned route
        Cloud->>New: Release exact attested gate
        New->>Bridge: Open egress under confirmed policy
    else Termination still uncertain
        Cloud->>Cloud: Retain old evidence and withhold new gate release
    end
```

The Registry integration pins the exact registration revision to the Box, assigned Runner, and attempt before dispatch. The pending reference can omit the epoch until Runtime allocates it. An exact successful receipt promotes the reference and records that epoch atomically.

Once known, the epoch also has to match readback or retirement evidence. An exact retirement receipt can omit the epoch when Runtime retired the attempt before allocation. Any uncertain result keeps the pending reference in place.

The Runner keeps SQLite's core schema at v10. On database open it ensures the
retirement receipt table and index exist in the same `boxlite.db`. Box deletion
and its receipt commit together, so exact cleanup evidence can be replayed after
reopening the database.

A prior v10 Runner can reopen the same database during binary rollback. A
database stamped v11 by an earlier build requires a separate verified recovery
before the v10 Runner can reopen it.

On a disposable Linux KVM host, add loopback aliases `11.23.0.1` through `11.23.0.5` as `/32` addresses. Set `BOXLITE_TEST_PROTECTED_BOOT_TLS` to the directory containing `host.pem` and `host.key`. Trust the certificate issuer on the host and include `cloudflare-dns.com`, `protected.test`, and the IP SAN `127.0.0.1` in the fixture certificate.

Run `make test:integration:runner FILTER=TestIntegrationProtectedBootTCPPaths`. The fixture proxy forwards the pinned DoH CONNECT to the local fixture resolver.

The test runs `curl --noproxy '*'` in the Guest and verifies CONNECT requests and application traffic.
It checks that a held generation blocks outbound traffic until the exact HTTPS release.

It terminates the fixture shim and reopens the Runner to retire the allocation.
A fresh Runner process replays the same startup epoch after cleanup.

On SIGTERM, the Runner signals cancellation of pending protected preparation
before calling native shutdown. A creation already admitted by Runtime retains
its target lease until the native operation returns.

```mermaid
sequenceDiagram
    participant Service as systemd
    participant Runner
    participant Preparation as Protected preparation
    participant Runtime
    Service->>Runner: Send SIGTERM
    Runner->>Preparation: Signal cancellation
    par Native shutdown
        Runner->>Runtime: Call Shutdown
        Runtime->>Runtime: Stop active non-detached Boxes
        Runtime-->>Runner: Return shutdown result
    and Native creation already admitted
        Runtime-->>Preparation: Return from native creation
        Preparation->>Preparation: Release target lease
    end
    Runner->>Runtime: Close native handle
```

With a loopback PostgreSQL test database and the native Runner test tools,
set `BOXLITE_TEST_REAL_RUNNER=1 NX_SKIP_NX_CACHE=true` for `outbound-policy.store.integration.spec.ts`.
The HTTPS controller test then follows the adapter through Runner preparation and
exact cleanup when the Box's desired state changes before start.

On a disposable Linux/KVM host, `BOXLITE_TEST_PREVIOUS_RUNNER_ROOT` selects
the separately built previous Runner checkout with the same test listener.
The fixture reuses its registered endpoint and data directory, then starts and retires
a proxy-bound Guest through the upgraded Runner.

## Acceptance and ownership

[Fixture scenarios](../../../tests/fixtures/outbound/proxy-contract-v1.json) record proposed
inputs and expected evidence. They cover stale `If-Match` and zero business DNS fallback during
outages. They also require retaining references when old termination or durable evidence is
missing.

| Slice | Production acceptance it owns |
| --- | --- |
| 01 Contract | Public fields, support matrix, visible errors, and fixture scenarios. |
| 02 Connector | Controlled tunneling, authentication, address checks, timeouts, cancellation, socket cleanup, and zero direct fallback. |
| 03 DNS and UDP | Both gateway listeners, host business resolution, bootstrap exceptions, and UDP cutover during bind and unbind. |
| 04 Runtime and Runner | Ordinary V0 HTTPS, exact startup and cleanup evidence, host-only credential delivery, and a common route for ordinary, inspected, and MITM TCP. |
| 05 Registry | Organization authorization, authenticated encryption and key retention, redaction, and reference protection in deletion races. |
| 06 Runtime update | Complete snapshots and route evidence, stale writes, rotation, loss of acknowledgement, exact-epoch recovery, and deletion or legacy control safety. |
| 07 SDK and CLI | OpenAPI parity, actual requests, and write-only credential handling. |
| 08 Cloud acceptance | Controlled proxy and target, observed traffic and failures, DNS latency, and combinations with BUI-209 in the joint acceptance. |

The [PR01 design](https://github.com/boxlite-ai/boxlite/issues/2861) describes these boundaries.
The [overall design](https://github.com/boxlite-ai/boxlite/issues/2734) tracks dependencies and
the [detailed proposal](https://github.com/boxlite-ai/boxlite/issues/2832) records the planned
recovery and credential mechanisms.

## V2 Runner queue

V2 Runners receive versioned proxy commands on their existing control-plane
connection. The protected partition uses the existing Job rows and authenticates
the assigned Runner using its existing Bearer identity. Current and newly
registered V2 Runners become eligible after reporting the supported protocol,
a responsive native Runtime and a successful resolver TLS check.

An ordinary V2 poll wakes protected dispatch after the API commits a Job.
The independent recovery scan reads in-progress commands every five seconds.
Only a poll that can claim a pending protected command locks the Runner row.

The API commits each start or update claim before a Runner can retrieve pinned
proxy credentials. The queue carries identifiers and redacted results. Prepare
completion records the native allocation and queues start in the same transaction.

If the API waiter exits, reconciliation follows the launch Job ID stored with
the Box attempt. The Runner replays exact Runtime evidence after a loss of
contact, and the API retains ownership and proxy pins until settlement.

A volume-backed restart gets a new epoch. The egress gate remains closed until
the API commits confirmation for that epoch. A late receipt for an expired
attempt can inform retirement of that allocation and its owned volumes.

```mermaid
sequenceDiagram
    participant API as Control plane
    participant DB as Box and Job store
    participant Runner as V2 Runner
    participant Runtime as Local Runtime
    API->>DB: Commit restart reservation and Job
    Runner->>API: Finish ordinary poll, then claim protected Job
    Runner->>API: Authorize exact restart under the local lease
    API->>DB: Commit launch claim
    API-->>Runner: Return pinned credentials
    Runner->>Runtime: Restart with the existing volume and sealed egress
    Runtime-->>Runner: Return new epoch and exact receipt
    Runner->>API: Submit receipt
    API->>DB: Commit confirmation and queue release
    Runner->>Runtime: Release egress for the confirmed epoch
```

```mermaid
sequenceDiagram
    participant API as Update coordinator
    participant DB as Box and Job store
    participant Runner as V2 Runner
    participant Runtime as Local Runtime
    API->>DB: Commit update claim, revision pins and Apply Job
    Runner->>API: Poll for the protected command
    Runner->>API: Request exact versions
    API->>DB: Recheck claim and load pinned revisions under the Box lock
    API-->>Runner: Return candidate and predecessor
    Runner->>Runtime: Apply candidate or restore predecessor
    Runner->>API: Submit installed route evidence
    API->>DB: Settle the Job and binding in one transaction
```
