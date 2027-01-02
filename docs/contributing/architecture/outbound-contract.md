# Outbound connection and replacement contract

This is the shared implementation contract for destination policy, upstream transport, and complete outbound replacement.
It does not advertise proxy, deny-rule or IPv6 support before the corresponding backend implements and reports that capability.

The [design rationale](https://github.com/boxlite-ai/boxlite/issues/2715) explains the foundation.
[Shared examples](../../../tests/fixtures/outbound/contract-v1.json) supply inputs for each implementation layer.

## Cloud placement and recovery

Ordinary Boxes keep their existing placement and warm pool paths. The
[nullable deny list](platform/schema.md) lets the scheduler identify policies
that require an extended v2 Runner. Native IPv6 also requires dual stack.

An extended warm claim assigns the tenant with admission pending and inbound
access disabled. The API sends the policy outside the database transaction,
then checks ownership, the Runner, the claim timestamp and lifecycle before
admission. A failed or unconfirmed update retires the Box.

An extended startup must be acknowledged before execution. A lost dispatch
response leaves unacknowledged work eligible for expiry. When expiring a job,
the API checks whether the Box still belongs to that attempt.

```mermaid
flowchart TD
    W[Assign warm Box to tenant] --> P[Pending admission with inbound off]
    P --> U{Runner confirms policy?}
    U -->|No or unknown| R[Retire claim]
    U -->|Yes| C{Still owned by this claim?}
    C -->|Yes| A[Save policy and admit]
    C -->|No| S[Leave current owner untouched]
    D[Dispatch startup] --> K{Execution acknowledged?}
    K -->|Yes| E[Execute admitted attempt]
    K -->|No or lost| T[Wait for expiry]
    T --> O{Same assignment?}
    O -->|Yes| F[Expire stale startup]
    O -->|No| S
```

An ordinary speculative create can refresh startup state by ID and organization
before admission completes. The request still waits for the admission decision.
Other clients cannot read a pending Box through public lookup.

Runner shutdown stops intake and uses the normal VM shutdown budget.
An assigned recovery job still requires a capable worker. The Runner checks
migration support before recovery, including rollback. Drain active migrations
before downgrading to binaries without this check.

When a terminal startup report is settling, competing reports for the same
Box may receive HTTP 503. Retry the report within its original deadline
without running the operation again. Ordinary reports share the initial SQL
batch, but need not wait for the later startup transaction.

A local outbound writer retains the Runtime and Box lock through SQLite
persistence and any compensation, even when the caller stops waiting.
The Runtime uses the existing SQLite migration from v10 to v11 for old Box states.

## Connection ownership

Capture one immutable policy and route snapshot when a new guest flow enters the forwarding boundary, before resolution or dialing.
All setup attempts and upstream sockets belonging to that flow use the captured snapshot.
Publishing a replacement changes later flows; it does not switch an established flow to another policy or transport.

Disabling outbound networking continues to suspend the guest NIC rather than promising to terminate every established connection.

```mermaid
flowchart LR
    A[Guest flow] --> B[Capture snapshot]
    B --> C[Identify and check destination]
    C --> D[Controlled resolution if needed]
    D --> E[Check each candidate]
    E --> F[Selected transport]
```

Policy decides whether the real destination is permitted; transport decides how an approved destination is reached.
The proxy endpoint is not the business destination and cannot substitute for it in policy checks.

| Connection value | Meaning and owner |
| --- | --- |
| Original hostname | Canonical observed or authorized name, when available; retained for SNI, HTTP Host, and certificate verification. |
| Policy address | Guest destination before NAT; address rules must see this value. |
| Approved candidate | Literal IP that passed candidate checks; a connector must not resolve the business hostname again. |
| Connection address | Literal socket destination after the applicable NAT mapping; distinct from the policy address. |
| Port and protocol | Actual business destination port and transport protocol, independent of an upstream proxy's listening port. |
| Registration ID | Stable organization proxy identity, independent of installed credentials and boot identity. |

Ordinary TCP, hostname-inspected TCP, and secrets MITM must use the same selected transport after their applicable checks.
Reuse the existing `resolveFunc`, `dialFunc`, `upstreamDial`, and `egressDialer` seams.
Retries check candidates individually and share one bounded setup deadline; cancellation releases unfinished setup resources.

Transport failure does not select a different route implicitly.

An unbound Box keeps the local host alias and its direct NAT mapping.
A bound Box rejects TCP and UDP to that alias before forwarding.
Loopback on a remote proxy would reach a different host.

### TCP transport implementation

The bridge's `egressTarget` carries the observed hostname, pre-NAT policy IP, approved connection IP, actual port, and protocol.
Ordinary TCP binds `egressDialer.byAddress`; inspected traffic binds either `byAddress` or `byName`, and MITM retains that bound dialer for its upstream connections.
The selected `connectFunc` receives this target after the applicable checks.
Its error is returned without selecting the direct socket dialer; an unset connector selects the existing direct transport.
Configure resolver and transport seams before installing the forwarder. Policy replacement recompiles the filter and retains the same resolver, socket dialer, and connector. An established flow continues with the dialer captured when it started.

Initial unrestricted TCP also installs this boundary.

Both families use UDPProxy after policy checks. IPv4 uses the upstream forwarder and IPv6 supplies a connected endpoint with source and peer checks. Idle flows expire after 90 seconds.

There is no per-Box UDP flow quota or shared reply queue. Each active flow uses host memory and a socket. A failed dial drops that datagram and a later datagram can retry.

The switch checks the current NIC state before each write and retry, including paced writes. A disable cannot recall a write already handed to the device. A delayed reply can reach the Guest after a quick disable and re-enable.

IPv6 route probes run outside the shared writer lock. An unpaced device write that holds the lock can delay both address families until the device accepts the frame or disconnects.

Address setup and controlled hostname resolution each use a bounded setup context, including candidate retries and MITM redials.

The guest-stack transport tests consume the shared NAT and hostname examples, relay HTTP/TLS bytes to test-owned listeners, and verify refused targets never enter the connector.
The MITM test uses an isolated test CA in a subprocess so production certificate verification remains active; a wrong upstream certificate must receive no HTTP request.
The MITM reuse tests check the upstream server's protocol and connection identity. Sequential HTTP/1.1 requests reuse one connection, and concurrent HTTP/2 requests share one connection while both upstream handlers are active.
For HTTP/2 fixture concurrency, `http2.Transport` owns connection pooling and stream sharing; each pool dial owns a fresh guest/proxy TLS pipe.

### Bridge rule matching

Denying `example.org:443` blocks UDP on port 443 even to other destinations, because UDP supplies no hostname.
It also blocks TCP on that port when inspection cannot establish a name.

On replacement, gvproxy checks denials before grants, including the port when specified.
TCP can use TLS SNI or an HTTP Host header as evidence for a hostname rule.
UDP has no such evidence, so a hostname denial blocks UDP on every port it covers.

When an unmarked startup list contains `api_internal.example`, the bridge matches that spelling in HTTP Host on 80 and TLS SNI on 443.
New rules reject underscores. IP literals in either header cannot satisfy a hostname rule.

An unmarked startup list retains the historical interpretation of `example.com:443` as a bare name on HTTP port 80 and TLS port 443.
An explicit `deny_net` list, even an empty one, marks strict startup rules. A replacement also parses the port strictly, so the same rule cannot grant port 80.

### Guest dual stack

The host supplies the network scope to the shim. For a pending dual-stack
link, the runtime waits for Guest network setup and link confirmation
before initializing the container.

```mermaid
sequenceDiagram
    participant Host
    participant Shim
    participant Runtime
    participant Guest
    Host->>Shim: Supply managed network scope
    Runtime->>Shim: Inspect the pending link
    Shim-->>Runtime: Return IPv6 configuration
    Runtime->>Guest: Initialize with IPv6 address and route
    Guest-->>Runtime: Report successful setup
    Runtime->>Shim: Confirm the link
    Shim-->>Runtime: Acknowledge confirmation
    Runtime->>Guest: Initialize the container
```

Stop uses the recorded process identity without requiring network access.
A recovered managed update verifies process identity, Box ID, scope version,
stage and Runner prefixes under the Box lock. Disable checks ownership
without requiring a working IPv6 route.

If a host gains IPv6, an existing IPv4 shim without a pending or confirmed
native link can still accept IPv4 updates and disable requests. It rejects
enabled policies containing native IPv6 prefixes. A new dual-stack launch
requires matching prefixes and Guest confirmation.

A memory restore uses the ordinary readiness ping for IPv4. On dual-stack
hosts a separate Guest challenge checks the installed IPv6 address and route.
The check runs within the restored session.

Missing, stale or late replies
leave native IPv6 closed. This check does not attest the source kernel.

After a restore without Guest confirmation, a recovered handle can
still replace IPv4 rules, disable networking and re-enable IPv4. The bridge
checks the active policy and its replacement under the same lock.

When IPv6 routing is unavailable, disable networking before replacing an
active native policy. To re-enable with IPv4 only, send the IPv4 rules and
explicitly clear any retained denials with `deny_net: []`. The Runner still
needs extended policy support for that request.

If SQLite confirms a failed save, the Runtime attempts to restore the prior
policy once. A private pre-apply IPv6 rejection during that replay allows
one local disable while holding the lock. The update still fails and the
saved policy remains unchanged.

An unavailable IPv6 route can leave an IPv4-only Guest usable. The host
probe alone cannot authorize policy placement. Check the Runner's advertised
capabilities and the Guest link separately.

## Managed proxy routes

The host can start a proxy-capable bridge with a separate private route.
Install DNS handlers and packet ownership checks before attaching the guest.
An unbound bridge uses the ordinary policy and direct transport.

A proxy change uses the host control socket's outbound PUT.
It includes the boot identity, previous proxy attempt, fresh attempt and explicit route.
An omitted route is invalid. A null route stages an unbind.

The bridge cancels unfinished lookups and dials when the route changes.
An upstream tunnel alone does not establish a guest TCP stream.
The bridge checks the route after the guest handshake and closes both endpoints if the old route has retired.

Established TCP streams keep their original transport. A new flow uses the replacement.
An application can retry an interrupted connection, but the bridge never retries directly after a proxy failure.

Each upstream dial needs fresh permission, even through a callback retained by an established stream.
If a managed interface change fails, the bridge blocks input and forwarding until recovery succeeds.
This also applies when both the requested and previous policies enabled networking.

### Destinations and authentication

Check the business address and port against the active rules before opening a tunnel.
Only a confirmed dual-stack link can forward native IPv6 destinations.
Validate the Runner's actual socket against the selected proxy or relay address.

Resolve proxy hostnames separately on each new connection.
Filter every result and dial a permitted public literal while retaining the registered TLS name.
The [address examples](../../../tests/fixtures/outbound/proxy-contract-v1.json) cover special ranges and protected networks.

Use HTTPS when sending credentials.
HTTP CONNECT and SOCKS5 username/password authentication expose recoverable credentials on the connection from the host to the proxy.

Keep decrypted proxy credentials in host memory only. Never persist them in
Runner or Runtime state, guest storage, checkpoints, logs or traces.

The host returns only route identity, policy, gate state and bounded diagnostics in its receipt.

### DNS and UDP

The tap service binds the gateway's UDP and TCP port 53 sockets once.
On managed launches it hands both sockets to the bridge before starting any readers.
The tap service owns the local zone table and serves its add and list endpoints in both modes.

```mermaid
flowchart LR
    Tap[Tap DNS service] -->|Bind once| Sockets[UDP and TCP port 53]
    Sockets -->|Ordinary launch| Ordinary[Tap readers]
    Sockets -->|Managed launch| Managed[Bridge readers]
    Ordinary --> Matcher[Tap zone matcher]
    Managed --> Matcher
    Matcher -->|Read| Zones[Tap zone table]
    Control[Tap add and list handlers] -->|Update or read| Zones
```

The first matching local zone handles A and AAAA queries for the zone itself and its descendants.
The root zone matches every name.
An IPv4 record or default address yields an empty successful AAAA answer, while a missing name without a default yields NXDOMAIN.

Direct IPv4 and IPv6 queries each hold a slot in the instance's lookup limit.
One answer can reach the caller while the other query is still stopping.
Retirement waits for both workers to return and discards canceled answers.

Each DNS message keeps its route through the reply write, including local answers and temporary failures during a switch.
Retirement cancels unfinished lookups and waits for admitted writes before transferring the shared socket to the next route.

For example, a direct lookup can return IPv4 while its IPv6 worker is stopping.

```mermaid
sequenceDiagram
    participant Caller as Direct lookup
    participant A as IPv4 worker
    participant B as IPv6 worker
    participant Route as Route controller
    Caller->>A: Start with one slot
    Caller->>B: Start with one slot
    A-->>Caller: Release slot and return address
    Caller->>B: Cancel at family deadline
    Note over Caller,B: Caller returns IPv4 while IPv6 still holds its slot
    Route->>Route: Stop admitting old work and cancel unfinished lookups
    alt Workers and writers drain in time
        B-->>Route: Discard late result, release slot and leave old route
        Route->>Route: Finish other checks, transfer UDP ownership and confirm
    else Drain fails
        Route->>Route: Keep old owner and block traffic
    end
```

For external names, an unbound Cloud Box uses the Runner’s configured resolver.
Bound external DNS uses DNS over HTTPS through the selected proxy.
Failure never falls back to a direct query.

Omit `outbound_udp` for an unbound launch to keep UDP direct.
An explicit mode requires a proxy binding.
A bound bridge blocks external UDP by default.

Explicit proxy UDP uses SOCKS5 UDP ASSOCIATE or CONNECT-UDP.
A matching host release opens the relay after persistence.

Managed traffic shares the ordinary UDP forwarder and its 90-second idle timeout.
The relay marks replies with their original route before fragmentation.
The guest writer rejects sealed routes even when a queued datagram has the same addresses and ports as the new route.

Direct access after unbind also requires explicit confirmation.
A matching `settle_unbind` clears only the unbind requirement.
If boot recovery is still active, traffic stays blocked until a matching `release`.

A stale release cannot open a successor's gate.
The bridge discards queued old replies, including fragments, up to the guest socket write.
The guest may read a frame already handed to the socket before the switch.

The Go build, tests and vet share the same pinned packet ownership patches.
Run `make test:unit:gvproxy` after changing either dependency.
Check that both IP families preserve ownership through fragmentation and that queued frames cannot cross a switch.

## Configuration boundary

Use `mode`, `allow_net` and `deny_net` for [outbound policies](../../guides/networking.md#reading-and-editing-rules).
An omitted allowlist means empty, and disabled mode rejects nonempty allows.

Node callers must supply arrays when setting `allowNet` or `denyNet`. Passing
`null` is invalid. Go rejects embedded NUL bytes and invalid UTF-8 in either
list before converting creation options to C strings.

An update that omits `deny_net` requires confirmation that neither installed nor saved policy has active denials.
Send an explicit empty list to clear denials. Persist that marker for port or IPv6 allows so startup can distinguish them from historical rules.

Configuration contains user policy only.
Application status, platform constraints, and proxy authentication material belong outside the public policy object.

Set `network.outbound.proxy` to one organization proxy name when creating a Cloud Box.
To change only the binding, send `{"proxy":"corp"}` or `{"proxy":null}` to the Box outbound PUT.
Omit the rules to preserve concurrent policy changes.

Proxy credentials use a separate host-only channel and do not enter Guest configuration, ordinary Box options, or exports.

## Ordinary replacement

Read saved policy through Box details. Cloud reads PostgreSQL through its ID and
name caches. Local SDKs and Serve read SQLite without starting a VM.

For a running Box, send the whole policy via the outbound PUT. Cloud rejects
`If-Match` and `X-Boxlite-Outbound-Revision` before replay lookup, even when an
idempotency key matches an earlier request. Runner, Serve, the reference server
and gvproxy also reject those conditions with HTTP 400.

When Cloud submits a replacement, the Runner invokes the same Runtime code as
Serve and embedded callers. Before sending the PUT, the Runtime transfers the
lifecycle lock to a task that finishes the local write even if its caller
disconnects. This guarantee lasts only while the Runtime is running.

Handles recovered from a running Box retain the original PID, Box start time
and any process fingerprint in the shim PID file. Before contacting the proxy,
the Runtime compares the Box run with SQLite and checks the live process.

A missing or mismatched original PID cannot be repaired by refreshing a handle.
Release stale handles before looking up a restarted Box again.

The [PID decoder](https://github.com/boxlite-ai/boxlite/pull/590) treats a
missing, blank or nonnumeric fingerprint as absent, including a blank line
before a capability. Without an original fingerprint, a live matching PID
and unchanged Box start time cannot exclude PID reuse.

As in [exit observation](https://github.com/boxlite-ai/boxlite/pull/3314),
an original fingerprint must still match the OS even if the PID file changes.
The watcher can recognize an exit while a replacement lives. Outbound updates
reject a changed process before reading or writing its policy.

Updating a recovered Box uses its network socket directly. It preserves
the guest's health status and consecutive failure count.

```mermaid
sequenceDiagram
    participant C as Cloud API
    participant R as Runner
    participant B as Runtime
    participant G as gvproxy
    participant S as SQLite
    C->>C: Lock Box row in PostgreSQL
    C->>R: Replace policy
    R->>B: update_outbound
    activate B
    B->>B: Lock lifecycle and check running Box
    B->>G: Read installed policy
    B->>G: Apply replacement
    alt Applied
        G-->>B: Success
    else Missing reply after dispatch
        B->>G: Read installed policy once
        G-->>B: Matching mode and both ordered rule lists
    end
    B->>S: One autocommit UPDATE
    alt Save confirmed
        S-->>B: Saved
    else Save definitely failed and prior rules are writable
        B->>G: Attempt one restoration
    else Result unknown
        B->>B: Report uncertainty without rollback
    end
    B->>B: Release lifecycle lock
    B-->>R: Result
    deactivate B
    R-->>C: Result
    opt Runner confirmed success
        C->>C: Update Box row
        alt Statement failed
            C->>R: Attempt to restore prior saved policy
        else Statement succeeded
            C->>C: Commit and invalidate lookups
        end
    end
```

An explicit proxy rejection ends the update. After a lost PUT reply, the client
checks the installed mode and both ordered rule lists once. A mismatch,
unavailable response or failed read stops the update before persistence.

Outbound update preflight and persistence run on blocking workers. Box details
still refresh the saved policy synchronously. After SQLite reports a busy
writer, the Runtime closes that connection.

It reads the committed row independently only with a known PID and a prior
saved override distinct from the request. The run, control evidence and prior
override must all match to confirm that the write did not take effect.

Confirmed non-application or a failure before statement execution permits one
attempt to restore the previous live policy. An installed policy that cannot
be replayed can still be replaced or disabled. If persistence fails after
such a change, report the live policy as uncertain.

A failed confirmation or ambiguous execution result can leave live and saved
rules different. A late request or compensation can overwrite another update.
Do not infer rollback from a timeout or replay a pending write on restart.

Cloud invalidates lookup keys after success or an unknown commit. Only confirmed
rows supply timestamps for admission cache updates. A failed cache delete can
leave old details visible until the 10-second cache entry expires.

On named reuse, REST clients check the returned policy for explicit
`deny_net` (including `[]`), port or IPv6 rules, or more than ten allows.
Both ID and name lookups use the same cache settings as other detail requests.
The check does not lock the Box against a concurrent edit.

```text
Stale entry   cache denial → clear commits → eviction fails → GET reports denial → reuse accepts denial
After expiry  GET reports empty list → reuse rejects denial and accepts an empty list
Racing edit   GET reports denial → clear commits → eviction succeeds → reuse checks the earlier response
```

### Checkpoint and migration

The Runtime validates the archive and reads its Box options during import.
A full checkpoint requires a memory-capable Runner. Version 1 stores ordinary
or extended rules in `BoxOptions` and restores the saved outbound disable flag.

Restore full checkpoints with extended rules only on upgraded Runtimes.
An older reader can accept version 1 and ignore `deny_net`, allowing traffic
the saved policy denied.

The Runner records the imported native ID before removing the predecessor.
If the import reply is lost, the Runner looks up the candidate by name and
checks its native ID and persisted restore key. The candidate must be stopped,
have no PID and have a different ID from the predecessor.

This retry reuses the completed import without independently comparing its
effective outbound policy with the source policy.

```mermaid
sequenceDiagram
    participant R as Runner
    participant B as Runtime
    participant J as Restore journal
    R->>B: Import checkpoint
    B--xR: Import reply lost
    R->>B: Look up candidate by name on retry
    B-->>R: Native ID, restore key match, state and PID
    R->>R: Verify identity, stopped state and no PID
    R->>J: Publish the verified candidate ID
    R->>B: Confirm the target resolves to that ID
    opt Predecessor still matches its recorded ID
        R->>B: Remove predecessor
    end
```

### Traffic during a change

The bridge publishes immutable policy, filter and dialer state together. The
input and forward gates cover established traffic and registered DNS sockets.
Disable closes the gate before suspending the NIC and enable opens it only
after the NIC is ready.

While a change is pending or uncertain, GET returns 503. Only the exact
`outbound policy application is uncertain` response after a NIC failure
permits a fresh replacement without a known predecessor. The gate stays
closed until a successful enable.

An older Runtime can retry a failed NIC change without sending `deny_net` only when both the previous and attempted policies omitted it.
If either supplied a list, even `[]`, the bridge requires an explicit list on retry.

An unbound managed Box follows the same retry rule after an ordinary NIC failure.
A cancelled application, failed drain or failed proxy change cannot grant this retry.
An ordinary PUT cannot bypass an active binding, a pending unbind or a closed recovery gate.

## Backend migration

Rust 0.16.4 callers must migrate to [ordinary updates](../../guides/networking.md#migrating-rust-callers-from-0164).
Implement `BoxNetworkBackend::update_outbound` and the lower-level
`NetworkBackend::outbound` and `set_outbound` hooks. Remove implementations
of the snapshot, status, recovery-status and conditional replacement methods.

Use the ordinary gvproxy constructors without a revision seed. Replace
`OutboundRevision`, `OutboundSnapshot`, `OutboundReplacement` and their status
and outcome types with policy configuration and ordinary operation results.

Pause updates before upgrading. Use the revision-aware Runtime to reconcile
pending attempts against the intended policy. Confirm an installed candidate
only if recognized and no successor can still take effect.

Verify the saved policy and absence of pending attempts, then drain old
writers before changing binaries. The next successful save retires settled
metadata. A reattached Box with pending attempts allows inspection and stop
but blocks replacement.

If reconciliation fails, keep the evidence intact. Only proceed with a cold
start if the last saved policy is acceptable and the old writer has exited.
The worker can retire pending attempts only when they all identify the same
valid process and that PID is absent.

Unknown or conflicting identities, damaged records and live or reused PIDs
block the operation. Preserve the database and journal files and restore
only a verified matching backup offline if the record cannot be reconciled.

```mermaid
sequenceDiagram
    participant S as Startup task
    participant W as Blocking worker
    participant R as Retry
    S->>W: Hand off armed context and share of lifecycle lock
    W->>W: Check pending evidence in SQLite
    alt Preflight failed
        W->>W: Record cause and clean up before releasing worker share
        W-->>S: Return original error
    else Caller receives ready result
        W-->>S: Take context while still holding caller share
        S->>S: Initialize VM and persist state
        S->>S: Disarm guard only after success
    else Caller cancels before receipt
        W-->>S: Ready result retains context and worker share
        S->>W: Queue discarded result for blocking cleanup
        Note over W,R: Worker share prevents retry during cleanup
        W->>W: Save Failed and refresh cache only on success
        W-->>R: Release last share after cleanup
    end
```

## SDK proxy selection

Use an organization registration name when creating a Cloud Box with outbound
networking enabled. For example, Python and Node request UDP forwarding through
the same registration in a single creation request.

```python
box = await runtime.create(options, proxy="office", udp="proxy")
await box.network.update_outbound(proxy=None)
```

```ts
const box = await runtime.create({ image: "alpine", proxy: "office", udp: "proxy" });
await box.network.updateOutbound({ proxy: null });
```

Omitting the proxy preserves the ordinary create path. Explicit null selects
managed creation without a binding.

Supplying UDP requires a name. Use
`blocked` to keep non-DNS datagrams off the proxy.

A timeout can carry a Box ID. Check admission and inspect that ID before
retrying. Rust uses `create_with_proxy_preference`, Python raises
`ManagedCreateError` and Node rejects with an Error carrying `admission`,
`httpStatus` and `boxId` when available.

Ordinary inspection reads the binding when present. To distinguish a missing
capability from an unbound Box, request `box.info(verify_proxy=True)` in async
Python or `box.info(true)` in Node.

The SDK checks server capabilities first
and reads the Box once. Only a separate binding update can unbind the Box.

Use the matching native module for Python and Node. For memory ownership and
cancellation see the [C](../../../sdks/c/README.md#organization-outbound-proxies)
and [Go](../../../sdks/go/README.md#organization-outbound-proxies) examples.

## Organization proxy storage

Each organization proxy has a stable registration ID and one current endpoint.
Replacing credentials requires both the ID and the intended URL.
Recreating a name gives it a different ID, so a stale credential write fails.

Changing an authenticated endpoint requires a new credential or explicit clearing.
Public records expose only a credential presence flag.
A running Box keeps its installed configuration until rebind or restart.

The [storage schema](platform/schema.md#outbound_proxy_registration-and-outbound_proxy_key) binds each Box to a registration in its own organization.
A bound Box, unfinished proxy Job or retained checkpoint prevents deletion of that registration.

Hold a shared lock on the registration through checkpoint insertion.
The bridge checks registration ID and boot identity independently of password changes.

### Concurrent credential edits

On proxy creation, an omitted or null `credential` registers an endpoint without a login.
SDKs omit the field for either input. On PATCH, an explicit null clears the login.

Each replacement supplies a registration ID, endpoint and login.
An authenticated endpoint change requires an explicit replacement or clear.

Use the original `registration_id` in every PATCH body and DELETE query, including credential clears and URL-only edits.
Keep that ID when retrying an uncertain write.

Changes with a stale ID return 409. A PATCH with only the ID returns 204 without looking up the registration.

```mermaid
sequenceDiagram
    participant A as Editor with old ID
    participant D as PostgreSQL
    participant B as Second editor
    A->>D: Begin transaction
    B->>D: Delete old registration and commit
    B->>D: Recreate name with new ID and commit
    A->>D: Lock registration by organization and name
    D-->>A: New ID
    A->>D: Roll back before encryption (409)
    B->>D: Begin, lock and check new ID
    B->>D: Share-lock active writer
    B->>B: Encrypt for this ID and endpoint
    B->>D: Save endpoint and envelope together, commit
```

If the first editor locks the row first, deletion waits for that transaction.
Edits to the same identity commit in lock order.
A rejected replacement leaves the new registration untouched.

### Database upgrades

Use the [migration checklist](../../../apps/api/src/migrations/README.md#organization-proxies) before deploying to a database with preview artifacts.

Listing requires `read:proxies`.
Creating, editing and deleting require `write:proxies`.
The migration grants neither permission to existing principals.

### Credential rotation

Initialize an empty registry with one writer. Keep it configured even after deleting every registration.
Distribute one fresh key and ID to every replica before switching writers.

The switch verifies the previous writer and waits for saves holding its row lock.
Whenever a save finds no active row, it repeats the lookup once in the same transaction before encrypting.
This retry also applies when the lookup did not wait for a lock.

A second empty result or a missing active key on the API replica fails the save with HTTP 503.
The stored credential stays intact. Retry on a replica that has the current key ring.

| Step | Key rotation | Credential save |
| --- | --- | --- |
| 1 | Deactivate A and insert B in one transaction. | |
| 2 | Hold the uncommitted change. | Request a shared lock on A and wait. |
| 3 | Commit B as the active writer. | Skip inactive A. The first lookup cannot see B. |
| 4 | | Repeat the lookup in the same transaction and lock B. |
| 5 | | Encrypt once with B, save and commit. |

Keep both keys available until re-encryption and the rollback window are complete.
Retire only inactive, unreferenced keys.

When writes are paused, keep all unretired keys available for reads and bound Box restarts.
To resume, check that the only unretired key matches the expected predecessor and supply a fresh key ID.
If two keys remain after an interrupted rotation, keep writes paused until operators verify which key can be retired.

Platform key rotation leaves installed routes and upstream passwords unchanged.
Running Boxes need no restart.
Never reuse retired key material under another ID, since the registry cannot detect reuse after removal.

### Rotation budget

For random nonces, cap encryption at [2³² invocations per key across all instances](https://nvlpubs.nist.gov/nistpubs/Legacy/SP/nistspecialpublication800-38d.pdf#page=29).
Operators must verify the aggregate limit before enabling credential writes.
The application holds no usage counter.

Include every replica during rollout, retries, failed commits, duplicate creates and administrative re-encryption.
Budget prior use, bursts and in-flight calls separately.
A per-organization request limit cannot establish the total.

Choose a rotation date that keeps the worst-case total below the cap through the maximum cutover delay.
If the bound is unknown or rotation may run late, operators must pause credential writes and re-encryption while keeping readers available.

### Proxy Job ownership

The Box stores the confirmed registration ID and UDP choice.
An internal Job reserves one operation on the assigned V2 Runner.
Ordinary Job listings, callbacks and retries cannot read or settle that work.

When a V2 Runner supports resize, the API resolves the organization's CPU and
memory limits for each create or restart. Both direct and proxy launches use
the same limits to reserve capacity without changing the Box allocation.

Lock the Box before checking the Job and registration.
Keep the previous installation receipt until its replacement or verified teardown.
The pending Job protects the new target during a switch and the old registration while an unbind awaits proof.

The API commits the binding and policy before authorizing direct traffic or a new UDP relay.
If the response is lost, the assigned Runner retries the same operation against the primary database.
The API checks the boot, registration, operation, policy and relay before accepting the receipt.

Before the Runner receives an unbind grant, direct traffic stays blocked.
If the acknowledgement is lost after release, the Runner checks the open direct route against the committed policy.
It can repair a late direct update only on the same boot and attempt, under the Box lock.

If the guest has exited, the Runtime restores the committed rules only when the saved release receipt matches the operation and policy.
The next boot clears that receipt.

During a UDP switch, both registrations remain reserved until the new relay is confirmed open.
Repeated deliveries of one ticket occupy one polling slot while the operation runs.

For a live update, the API keeps the registration reserved until it can
account for the grant. The proxy job store and Runtime alone cannot reconcile
expired grants. The [V2 Runner integration](https://github.com/boxlite-ai/boxlite/pull/4055)
connects them through the job poller.

With that integration, the assigned Runner holds the Box lock from authorization
through execution and confirmation. While draining, it can reconcile an expired
grant but cannot receive fresh credentials.

| Update at expiry | Runner and Runtime action | API release condition |
| --- | --- | --- |
| Reserved without a grant | No route change authorized | Recheck the reservation under the Box lock |
| Granted but undelivered | Inspect the running Box without changing its route | Match the previous attempt, boot and full policy |
| Granted but undelivered before a bound Box exited | Preserve the installed route and UDP relay record, then save the abort receipt | Verify exit, the exact predecessor and the stored policy. A retry must match the receipt |
| Granted and installed | Stop the matching Box and restore its previous binding and policy | Verify the stop receipt for the exact attempt and predecessor |

If the stop receipt is lost, the Runtime can confirm the same abort again.
Saving a stopped Box's directory mounts preserves that receipt.
Replacing the proxy pin clears it.

The Runtime restores the previous local binding if gvproxy rejects the request
before changing routes. A lost reply leaves the operation pending for inspection.
An explicit empty deny list clears previous denials on the wire, while the
receipt and SQLite use the same stored policy representation.

```mermaid
sequenceDiagram
    participant R as V2 Runner
    participant A as API
    participant D as PostgreSQL
    R->>A: Report removal with direct traffic held
    A->>D: Commit unbind and retain the pending Job
    A--xR: Settlement reply lost
    R->>A: Retry the same ticket
    A->>D: Check assignment and committed phase
    A-->>R: Authorize direct traffic
    R->>A: Confirm settlement
    A->>D: Release the old reference
```

The existing timeout sweep also runs when the Runner stops polling.
It cancels ungranted reservations and retains granted boots for verified cleanup.
A failed restart keeps the stopped disk and its registration.

Each fresh proxy allocation records its owner with the disk so cleanup can recover from a missing Runner journal.
Recovery requires the same Box, Runner, boot and attempt, a configured disk and no running process.

An exit report alone cannot release a binding. The assigned Runner verifies the stopped or failed boot before the API accepts the exit.

If the Runner misses the API's boot acknowledgement, it confirms that boot in the journal before returning the exit receipt.
This also applies when an aborted update provides the only proof of exit.
The next start can then claim the same disk with a new boot identity.

If a restart grant never arrives, the Runner can prove that the previous boot is still stopped.
For an imported disk, the native ID and restore key must both match.
Stop deliveries share the Job retry delay so a missing receipt does not monopolize the Runner.

If a caller loses access before live confirmation, the assigned Runner receives only cleanup instructions.
It proves the original route is unchanged or stops the affected boot and restores the previous binding and rules.

The disk keeps the exact abort or direct release receipt across a stop, without credentials.
The next boot or proxy change invalidates that receipt.

### Application templates on V2

Both direct and proxy-bound starts use the [Native template eligibility rules](../../guides/native-vmm.md#prerequisites-and-eligibility).
The template supplies guest state. With networking enabled, each new shim starts gvproxy with the current settings before the guest runs.

A direct start with a managed bridge carries no proxy credentials and supports a later live bind.
With networking disabled, a direct Box starts without a bridge and cannot bind a proxy.

For a bound start, the assigned Runner keeps traffic blocked until the API authorizes release.
The shim lane below represents the current child. A [permitted cold retry](../../guides/native-vmm.md#hit-restore-fallback) starts a new child.

```mermaid
sequenceDiagram
    participant A as API
    participant R as V2 Runner
    participant H as Host Runtime
    participant S as Shim
    A->>R: Authorize bound boot
    R->>H: Start with current binding
    H->>H: Record restore, then pin child PID
    H->>S: Deliver route with traffic blocked
    opt Restore fails after launch and retry is safe
        H->>S: Stop restore child
        H->>H: Verify exit and jailed cgroup drain
        H->>H: Replace exact pending pin with new child PID
        H->>S: Deliver same blocked route for cold boot
    end
    H-->>R: Return binding proof
    R->>A: Confirm boot and request release
    A-->>R: Authorize release
    R->>H: Open the matching traffic gate
```

This applies to fresh Boxes created from application templates. A bound Box cannot resume from a user memory checkpoint.

### Stopped disks

Capture a bound Box only as a stopped disk.
Store the organization, registration ID and UDP preference in trusted checkpoint metadata.
At startup, resolve current credentials by ID in the original organization.

Migration preserves the public Box ID.
Commit placement with the imported disk identity, then match the native ID and restore key on the destination before boot.
