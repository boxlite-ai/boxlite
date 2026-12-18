# Outbound connection and replacement contract

This is the shared implementation contract for destination policy, upstream transport, and complete outbound replacement.
It does not advertise proxy, deny-rule, IPv6, or revision support before the corresponding backend implements and reports that capability.

The [design rationale](https://github.com/boxlite-ai/boxlite/issues/2715) explains the foundation.
[Shared examples](../../../tests/fixtures/outbound/contract-v1.json) supply inputs for each implementation layer.

The Cloud sections describe the contract implemented in [Cloud control #2825](https://github.com/boxlite-ai/boxlite/pull/2825). At the Runtime layer the hosted outbound PUT still forwards an unversioned request to Runner.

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
| Policy revision | Identity of the captured complete policy, when the revision protocol is supported. |
| Registration revision | Separate identity of the selected proxy registration, when proxy routing is supported; never a credential. |

Ordinary TCP, hostname-inspected TCP, and secrets MITM must use the same selected transport after their applicable checks.
Reuse the existing `resolveFunc`, `dialFunc`, `upstreamDial`, and `egressDialer` seams.
Retries check candidates individually and share one bounded setup deadline; cancellation releases unfinished setup resources.

Transport failure does not select a different route implicitly.

The local host alias keeps its existing direct NAT behavior.
A future remote transport must reject that alias unless it defines an explicit safe mapping; translated loopback is not the proxy server's equivalent destination.

### TCP transport implementation

The bridge's `egressTarget` carries the observed hostname, pre-NAT policy IP, approved connection IP, actual port, and protocol.
Ordinary TCP binds `egressDialer.byAddress`; inspected traffic binds either `byAddress` or `byName`, and MITM retains that bound dialer for its upstream connections.
The selected `connectFunc` receives this target after the applicable checks.
Its error is returned without selecting the direct socket dialer; an unset connector selects the existing direct transport.
Configure resolver and transport seams before installing the forwarder. Policy replacement recompiles the filter and retains the same resolver, socket dialer, and connector. An established flow continues with the dialer captured when it started.

Initial unrestricted TCP also installs this boundary; unrestricted UDP delegates to the upstream forwarder.
Address setup and controlled hostname resolution each use a bounded setup context, including candidate retries and MITM redials.
The connector carries the captured policy revision; revisioned publication uses the control resources below.

The guest-stack transport tests consume the shared NAT and hostname examples, relay HTTP/TLS bytes to test-owned listeners, and verify refused targets never enter the connector.
The MITM test uses an isolated test CA in a subprocess so production certificate verification remains active; a wrong upstream certificate must receive no HTTP request.
The MITM reuse tests check the upstream server's protocol and connection identity. Sequential HTTP/1.1 requests reuse one connection, and concurrent HTTP/2 requests share one connection while both upstream handlers are active.
For HTTP/2 fixture concurrency, `http2.Transport` owns connection pooling and stream sharing; each pool dial owns a fresh guest/proxy TLS pipe.

### Managed proxy routes

A revisioned Box starts with gateway DNS and reply ownership checks in place before
the guest joins the network. With no proxy selected, permitted connections go
directly to their destinations and the Runner needs no proxy credentials.

This lets a running Box bind its first proxy without restarting. A Box started
without these checks must restart on a compatible Runner before first binding.
Inspection checks the running process, network generation and current rules
before reserving a change.

The trusted host supplies the route separately from the guest configuration to `gvproxy_create_managed`.
With a route, HTTP CONNECT, HTTPS CONNECT and SOCKS5 CONNECT receive the checked literal address and port.

Keep the hostname for policy checks and TLS. A failed tunnel never falls back to a direct socket.

The host resolver may look up the registered proxy itself. The bridge answers local DNS names locally
and sends other queries through the selected proxy to a pinned DNS-over-HTTPS endpoint.
It selects a route for each question, even on a persistent TCP connection to the gateway.

A new binding blocks external UDP by default. With enabled networking and
`udp: proxy`, the bridge uses CONNECT-UDP or SOCKS5 UDP ASSOCIATE. DHCP and
gateway DNS remain independent of this setting.

During live replacement the bridge installs a closed UDP generation. Runtime
persists the route and the API commits its matching pin and release request in
one database transaction. The Runner releases only that epoch, generation,
policy revision and binding.

A lost reply leaves the release pending for retry. Rollback must report the
failed attempt and the durably restored predecessor with a fresh revision.
Datagrams from retired generations cannot cross the guest delivery boundary.

Managed UDP requires the [pinned network patches](../../../src/deps/libgvproxy-sys/gvproxy-bridge/with-patched-deps.sh).
gVisor copies the endpoint owner onto every IPv4 and IPv6 fragment. The tap
passes that owner to `WriteGuestFrame` even on retry.

With or without rate limiting, the final write checks the owner's generation.
Sealing waits for admitted writes and drops queued fragments from the old route.
Run `make test:unit:gvproxy FILTER=TestManagedLink` when updating either dependency.

TCP and UDP DNS replies carry a route generation even when the route blocks external UDP.
The pacer checks that generation at the final guest write. A persistent TCP DNS session can
switch generations only after the guest acknowledges pending bytes.

If data remains unacknowledged when the next route answers, the DNS client must reconnect.
An established business TCP tunnel can
continue carrying data, but its dialer cannot authenticate a new connection with retired credentials.

| Route change | Bridge | Guest link |
| --- | --- | --- |
| Begin | Mark the route pending, seal the old UDP relay and cancel old lookups. | Seal queued DNS replies on both transports. |
| Drain | Wait for retired proxy handshakes and admitted lookups. | Drop sealed replies and finish writes already in progress. |
| Confirm | Assign the UDP socket owner before publishing the new route. | Only the new generation can start a managed DNS or UDP write. |
| Drain timeout or partial write | Report an uncertain change and withhold confirmation. | Keep the old generation sealed. |

Recovery closes ingress and stops UDP replies before waiting for DNS work.
If the wait fails, the gate stays closed and the status remains uncertain.
Only a matching seal retry can finish the drain and report the gate as sealed.

The guest link carries relay ownership through IPv4 fragmentation and the final frame write.
Use `make test:unit:gvproxy` to exercise the same dependency patches as the Rust build.
See the [address cases](../../../tests/fixtures/outbound/proxy-contract-v1.json) for proxy and destination checks.

### Ordering Cloud rule writes and proxy changes

The ordinary setter locks the Box row before looking for proxy references. It uses the row's
millisecond timestamp for both the Runner request and any compensating request. Clients cannot
choose that timestamp or supply a conditional revision on the outbound PUT.

A proxy reservation reads the committed rules under the same lock and advances the timestamp.
The pending reference owns the attempt, its deadline and the pinned revision. Authorization and
confirmation each reacquire the lock and check the assignment and both pins.

Runtime records the reservation's minimum timestamp with the pending route before installation.
After unbinding it rejects a missing or older stamp even if the ordinary request was already queued.
For example, a request stamped 41 cannot overwrite a route reserved at 42.

Two ordinary requests with the same timestamp have no relative order. A timeout
on either request leaves its outcome uncertain until the installed rules are
verified. Only a later reservation advances the minimum accepted timestamp.

During unbinding the bridge blocks new direct TCP connections, DNS queries and
UDP datagrams. It restores permitted traffic only after Cloud commits the change
and Runtime verifies the boot, attempt and installed revision.

An already admitted bridge without an explicit recovery gate keeps its
binding epoch and receives a fresh generation. Runtime can read that open
state for a previously confirmed boot with the same owner and binding.

Every managed proxy route requires a registration ID, registration revision
and epoch. A direct boot supplies no route.

An acknowledgement must match the attempt, installed and durable routes, Runner and epoch.
A missing reply keeps the pending pin. When switching revisions, keep the predecessor until the
bridge can no longer use its credentials, including for a later dial on a surviving connection.

## Configuration boundary

The current policy shape is `{ "mode": "enabled" | "disabled", "allow_net": [...] }`.
An omitted `allow_net` has the existing empty-list meaning; disabled mode rejects a nonempty allowlist.
This foundation preserves the current rule grammar and does not increase rule limits or enable IPv6 forwarding.

Configuration contains user policy only.
Revisions, application status, platform constraints, and proxy authentication material belong outside the public policy object.
The future public proxy reference belongs at `network.outbound.proxy`; a Box selects at most one registration.
Proxy credentials use a separate host-only channel and do not enter Guest configuration, ordinary Box options, or exports.

| Replacement input | Required behavior |
| --- | --- |
| Public Cloud mode/allowlist update | Submit the whole policy, subject to pending-attempt recovery. |
| Internal versioned request | Use a dedicated snapshot write resource with an expected revision. An unsupported peer rejects the request before application. |
| Unsupported deny, proxy, or IPv6 input | Reject before application; parsing or retaining a field is not capability delivery. |
| Omitted future protection while it is active | Reject the incomplete replacement rather than clearing the protection. |
| Explicit empty deny list | Clears user denies once that feature is supported; does not clear platform constraints. |
| Explicit null proxy | Clears the user binding once supported; does not bypass destination policy. |

Future disabled configurations may retain supported deny or proxy settings, but those settings cannot enable traffic.
Their omission and clearing rules remain effective while the NIC is disabled.

## Revisions and acknowledgements

A revision is an opaque, Box-scoped token; clients compare for equality rather than ordering tokens or interpreting timestamps.
Existing records receive a documented initial token when revision support is introduced.
Each successful change receives a fresh token, including restoration after a failed persistence attempt.

One trusted coordinator creates the candidate token once and propagates it unchanged through API, Runner, Runtime, and gvproxy.
The complete snapshot includes normalized policy and the selected route identity, including a registration revision when applicable.
Internal metadata does not become an extra field accepted by strict policy decoders.

| Boundary | Contract |
| --- | --- |
| Public Cloud policy read | Read the saved policy from Box details. |
| Public Cloud replacement | Submit a whole-policy PUT. A request with `If-Match` or an internal candidate header receives 400 before application. |
| Runtime conditional replacement | Compare the expected revision with durable policy under the Box operation lock. Require matching, confirmed live and durable snapshots with no unresolved attempt before dispatch. |
| Trusted Runtime recovery | Verify the current boot identity under the Box operation lock. Compare the expected revision with the observed active revision, which may be pending or uncertain. |
| Applied acknowledgement | Identify the exact installed candidate; missing, malformed, stale, or mismatched identity is not success. |
| Live status | Distinguish persisted revision, observed applied revision when available, and an explicit application state. |
| Old backend | Return unsupported when the dedicated snapshot write resource is unavailable. Keep the versioned request off the legacy PUT path, where an old handler may ignore revision metadata. |

The conditional cases in this shared contract describe callers that supply an expected revision.

Where a status resource is exposed, use it for application metadata.
A stored policy or a successful HTTP status alone does not prove that the matching snapshot is live.
Confirmed application describes the control-plane snapshot; it is not an Internet-connectivity probe.

Example: connection A captures `rev-a`, which permits `api.example.com` through direct transport.
A conditional replacement installs `rev-b`, which permits only `updates.example.com`.
Later `api.example.com` connections are rejected before dialing, while A retains its original snapshot.

Once `rev-b` is settled, an internal Runner snapshot request with expected revision `rev-a` receives 412 before application.

## Application and recovery

Reuse the Runtime Box operation lock and the Cloud Box row lock. Before dispatch, persist the complete pending candidate, its expected revision and its ownership separately from the last committed policy.

Only the active reservation authorizes dispatch or initiates restoration. Retain superseded reservations as recovery evidence until exact completion or a fence establishes their outcome.

Cloud commits the reservation before reacquiring the Box row lock in a second transaction. Under that lock, verify the exact reservation and assigned Runner before dispatch. Hold the lock through the remote CAS, any readback used to confirm application, and the transaction that writes the policy and revision.

To authorize compensation, read the live predecessor through the assigned Runner under the dispatch lock before sending the CAS. Read the boot identity when the Runner reports it. Missing proof leaves compensation unavailable.

Runtime can admit a trusted recovery write while the observed active snapshot is pending or uncertain. It passes the same expected revision to gvproxy for comparison under the backend lock. Confirm the outcome only after the exact candidate is live and durable.

When Runtime reattaches a surviving gvproxy, observe its active snapshot without reseeding it. When Runtime starts a fresh gvproxy, seed it from Runtime's committed policy and revision. Retain unresolved intent in both cases and reject requests carrying a previous boot identity.

Validate and compile the entire candidate before publishing it for new flows.

### Bridge snapshot publication

The bridge installs its TCP and UDP handlers once, before attaching the guest.
An atomic pointer publishes the complete immutable policy, filter, dialer, and application state; a TCP flow keeps the snapshot captured at entry, including while resolution is paused.
The gVisor IPv4 input/forward gate reads the same snapshot before registered endpoint delivery.
Enabled traffic continues through the existing filter-table chains, including the embedded DNS service.

Disabling publishes a rejecting snapshot before NIC suspension; enabling retains that gate until the NIC has enabled successfully.
NIC errors retain the disabled gate and mark application uncertain.
An enabled-to-enabled replacement publishes the compiled snapshot once in confirmed state.
Policy GET returns 503 while application is pending or uncertain, and successful GET/PUT retain the existing policy JSON shape.
The separate status resource reports the observed snapshot identity and application state without changing the policy body.

The registered-DNS regression fixture binds native gVisor UDP/TCP endpoints on port 5353 and forwards received DNS messages to a test-owned host listener.
It exercises endpoint demultiplexing without replacing the global mode gate, and includes a new query on an established TCP DNS connection.
Controlled NIC pauses separately verify the interval before suspension and the interval after enabling but before policy publication.

### Bridge revision protocol

| Control resource | Contract |
| --- | --- |
| `GET /network/outbound` | Existing policy JSON plus a strong ETag; 503 while application is pending or uncertain. |
| `PUT /network/outbound` | Existing complete policy replacement, optional HTTP `If-Match`; the bridge chooses a fresh revision. |
| `PUT /network/outbound/snapshot` | Version-required internal replacement; one strong expected revision in `If-Match` and a fresh candidate in `X-Boxlite-Outbound-Revision`. |
| `GET /network/outbound/status` | Policy, observed `revision`, `application_state`, and capabilities including `revision-v1`; no persistence or Internet-connectivity claim. |

Version-aware clients use the dedicated snapshot resource and never fall back to legacy PUT.
An old handler may ignore extra headers on its existing resource; a new resource makes unsupported peers reject the operation before application, including after a capability-probe/backend-restart race.
Coordinator headers on the legacy resource are rejected rather than silently ignored.

For a snapshot initialized as `initial`, this request returns policy JSON with `ETag: "rev-b"` only after NIC suspension succeeds:

```http
PUT /network/outbound/snapshot
If-Match: "initial"
X-Boxlite-Outbound-Revision: rev-b
Content-Type: application/json

{"mode":"disabled"}
```

A stale expected revision returns 412 without application.
Candidate metadata requires a single strong expected token; missing, empty, ambiguous, oversized, reserved, or current candidate identities are rejected.
Trusted coordinators allocate fresh candidate IDs once and propagate them unchanged; the bridge does not keep a historical ID registry.
Legacy conditional requests use HTTP strong comparison, including tag lists and wildcard matching.

Startup wire metadata may supply `outbound_revision` to restore an existing identity.
Without a seed, the bridge generates a fresh 128-bit token for that startup, avoiding an initial-token reset across unseeded restarts.
Internal identities use 1–128 ASCII letters, digits, hyphens, or underscores; clients treat them as opaque values.
The public Rust `GvproxyConfig` shape remains unchanged; restoring Runtime-owned revisions belongs to its private bootstrap metadata path.

A matching status revision is not an acknowledgement while `application_state` is `pending` or `uncertain`.
This capability describes the gvproxy control boundary; Runtime persistence and Cloud/Runner propagation require their own completed implementation and verification.

### Runtime control client

`NetworkBackend::outbound_snapshot` reads the backend's policy identity and installation phase.
It requires the `revision-v1` capability and rejects invalid tokens, policies, or phases.
An observed `pending` or `uncertain` phase remains visible to the caller; an identity match alone does not establish completion.

`replace_outbound_snapshot` sends an `OutboundReplacement` to the dedicated snapshot resource.
The validated operation keeps expected and candidate revisions separate from user policy JSON.
It returns `Applied` only for HTTP 200 with exactly one matching strong ETag and the complete matching policy response.
Missing, weak, duplicate, or different acknowledgements produce an error with an uncertain application outcome.
HTTP 412 returns `PreconditionFailed`, a must-use outcome that does not represent successful application.
Unsupported backends return an explicit error; the versioned operation never falls back to the existing unconditional setter.

The existing setters and public configuration structs retain their signatures and wire shapes.
Backends inherit unsupported defaults for the added methods, so an existing custom implementation still compiles.
These methods verify the Runtime-to-gvproxy control boundary, independently of durable recovery or Cloud/Runner propagation.

### Runtime pending attempts and persistence

Runtime replacement uses the existing Box operation lock, including its disk refresh and VM-handle identity checks.
Control metadata lives under `outbound_control` in the stored state JSON; public `BoxState` and user policy structs keep their existing fields.
Records without control metadata use the initial token `initial`.
Lifecycle state writes preserve both the latest policy and its control metadata, including when a handle holds an older state copy.

Before contacting the backend, Runtime durably records the expected live revision and the complete candidate.
Only a matching ACK or a matching `confirmed` readback permits policy and revision to be committed together.
For example, after an ambiguous attempt from `rev-a` to `rev-b`, observing `rev-a` does not clear the pending attempt.
Observing `rev-b` while pending does not confirm completion either.
A later mutating operation may finish persistence once `rev-b` and its policy are confirmed; a persisted-policy read performs no such reconciliation.

If Runtime cannot persist an applied candidate supplied by a trusted coordinator, it retains the candidate for reconciliation and reports uncertainty.

Runtime can restore a standalone replacement only after confirming exact application and then failing to persist the candidate locally. The confirmed live predecessor must match the durable snapshot before dispatch. If a capacity fence advances only the revision, its confirmed effective policy and applicable route must still match that predecessor.

Under the Runtime operation lock, compare against the acknowledged candidate revision and restore the predecessor with a fresh revision.

```mermaid
flowchart LR
    A[Confirmed application and failed SQLite write] --> B{Standalone write with a matching confirmed predecessor?}
    B -->|Yes, with policy preserved| C{Can SQLite durably reserve restoration?}
    C -->|Yes| E[Conditionally apply restoration]
    C -->|Writer busy| D
    B -->|Trusted write or missing proof| D[Retain pending intent and report uncertainty]
```

Runtime checks write syntax and size before reserving a restoration. If it cannot send the previous policy, it keeps the applied candidate's recovery record.

After restoration to `rev-c`, an internal request carrying `If-Match: "rev-a"` still fails its precondition.
A rejected restoration or failed restoration persistence leaves explicit uncertainty and the durable pending evidence.

An ambiguous timeout never causes an unchecked replay or compensation.
A newly requested unconditional complete replacement may use the observed revision for a fresh CAS, fencing a queued older request once acknowledged.

`NetworkHandle::outbound_snapshot` reads persisted policy and identity without claiming live confirmation.
`replace_outbound_snapshot` applies a trusted coordinator's validated candidate and returns the explicit precondition outcome.
The existing unconditional setter retains its old-backend path only while no versioned control metadata exists.
A versioned call, or a Box already using versioned state, cannot silently fall back to that path.

Durable-control tests use the real Runtime operation lock and SQLite database with controlled backend replies.
They cover lost ACKs, pending readback, late requests, competing writers, failed pending writes, fresh restoration identities, stale compensation, and restoration persistence failure.
These tests exercise the new revision protocol; the existing unversioned setter's compatibility behavior is covered separately.

### Runtime readback and coordinator recovery

`NetworkHandle::outbound_status` compares a durable snapshot with the backend's observed snapshot and installation phase.
It reports `persisted`, optional `observed`, overall `application_state`, optional `pending_revision`, and optional `observation_error` outside user policy JSON.
The durable policy, revision, pending attempts, and VM identity come from one SQLite row version.
Neither this status call nor `outbound_snapshot` acquires the mutating Box operation lock, so reads remain available during a pending update.
Both calls leave pending records and policy unchanged.

Both calls read committed state through a separate SQLite connection. Status discards a backend reply when its VM run changed or the watcher observed its exit, including before the stop state commits.

```mermaid
sequenceDiagram
    participant R as Runtime status
    participant S as SQLite
    participant G as gvproxy
    participant W as Exit watcher
    R->>S: Read committed policy and run A
    R->>G: Read live policy
    W->>W: Record exit of run A
    G-->>R: Return observation
    R->>W: Check run A under watcher lock
    W-->>R: Exit known even if stop write is pending
    Note over R,S: Return uncertain without the live observation
```

Revisioned outbound persistence uses short asynchronous retries for SQLite writer contention, with a 100 ms budget per ledger or policy write. The Box operation lock remains held, and cancellation during the wait preserves the last committed record.

Budget expiry before dispatch rejects an update whose reservation could not be stored. After acknowledgement, a failed policy write follows the existing recovery path, preserving the last durable intent if restoration cannot be reserved. Legacy unversioned writes still handle persistence errors immediately.

On a recovered running Box, outbound replacement uses the VM's existing network control socket without attaching the guest lifecycle.

Overall `confirmed` requires an exact policy/revision match, a confirmed backend phase, and no durable pending attempt.
A pending backend phase remains `pending`; any mismatch or unresolved attempt is `uncertain`.

Backend observation has a ten-second bound. The response limit is the larger of 256 KiB and the encoded size bound of the startup allowlist.

Failed observations preserve durable intent and include a diagnostic.
An unsupported backend returns an explicit unsupported error.

A stopped Box returns uncertainty without starting a VM; a handle from an older VM epoch cannot query through its cached backend.
A newly acquired running handle can read the existing control socket without booting or attaching the guest.

After coordinator loss, a surviving backend can report an earlier confirmed candidate even if a newer update is unresolved. Status reports the latest pending revision.

Recovery verifies that queued successors cannot apply to the earlier candidate. It then settles that candidate and evaluates the caller's precondition.

On a verified fresh VM run, the coordinator drops requests bound to the previous VM and retains untagged records until exact readback resolves them.

At 16 outstanding writes, a complete update can reserve one extra revision carrying the current effective policy. Readback of that revision proves earlier requests against its predecessor cannot apply. The requested update can then proceed.

Some installed allowlists exceed the 64 KiB gvproxy write limit. In that case the extra revision carries the caller's valid complete policy, allowing the coordinator to replace the large snapshot without sending it back.

A retry keeps the reserved revision and checks its own expected revision and ownership before dispatch. Its normalized effective payload, including any applicable route and registration revision, must match the observed or requested payload. Preserve mismatched or stale records until readback or a verified fence establishes their outcome.

gvproxy admits one versioned write per candidate revision at a time, including queued writes.

Status preserves stored hostname spellings accepted by the startup matcher, including a trailing root dot or a host/port rule. New writes still use the strict replacement grammar. For example, an installed `api.example.com.:443` can be read unchanged and replaced with a valid policy.

An active recovery record may contain multiple candidates or VM metadata. Before downgrading the Runtime, quiesce updates and use the compatible Runtime to settle all pending records.

Recovery acceptance uses real SQLite storage and a real gvproxy instance over its Unix control socket.
A test-only cancellation point stops the coordinator after a matching backend ACK and before durable commit, then reacquires the Box handle with the backend surviving or restarting.
The VM and guest session remain test fixtures; this checks the control and persistence boundary, rather than an operating-system process crash or guest-VM boot.
Run these checks with real dependencies:

```sh
make test:unit:rust FILTER=outbound_recovery RUST_UNIT_CORE_ARGS='-p boxlite --all-features --lib'
```

### Runtime bootstrap identity

New and restarted VMs receive the persisted revision alongside their persisted policy.
Records without control metadata use `initial`.
An unresolved pending candidate is not replayed at startup: the committed policy and revision seed the backend, and the pending record remains available for reconciliation.
Reattaching to a surviving backend does not replace its live identity.

The revision travels in a private field of the existing stdin launch message, then in the private JSON object passed to gvproxy.
`InstanceSpec`, `NetworkBackendSpec`, `GvproxyConfig`, and `BoxState` keep their public fields.
The existing `GvproxyInstance::from_config` constructor remains available; the explicit revision constructor restores a coordinator-owned identity.
The shim validates the optional token before starting the backend; absent metadata preserves the legacy launch contract.

The shared `bootstrap-v1.json` example passes through the production launch encoder, shim parser, and gvproxy JSON encoder.
Real-library tests create gvproxy with a restored revision, verify live readback and conditional replacement, reject a stale replacement, and repeat after backend restart.
These checks exercise the Rust/Go control boundary without requiring a guest VM.

Run the bootstrap checks with real dependencies, because stub mode cannot link the shim or gvproxy FFI:

```sh
make test:unit:rust FILTER=outbound_bootstrap RUST_UNIT_CORE_ARGS='-p boxlite-shim --bin boxlite-shim'
make test:unit:rust FILTER=outbound_bootstrap RUST_UNIT_CORE_ARGS='-p boxlite --all-features --lib'
```

### Proxy authority at issuance and use

The issuer locks the user, membership, role assignments, roles and parent
key in that order. It checks parent expiry against the database clock after
acquiring the locks. The locks cover insertion and commit.

| First transaction | Concurrent transaction | Child key after both commits |
| --- | --- | --- |
| The issuer locks current grants and inserts the child | A role change waits, then removes a grant | The key survives. The next request loses that grant unless another role supplies it. |
| A role edit or deletion removes the last grant | The issuer reads the remaining grants | The requested scope fails and the issuer inserts nothing. |
| The issuer commits first | Membership removal revokes the member's keys | The child is revoked, including on a replica with cached credentials. |
| Membership removal commits first | The issuer finds no membership | The issuer inserts nothing. |

The API checks current grants and key scopes before a proxy operation reaches
the replay cache. Regranting a permission restores it on a still-valid key.
Owner sessions can grant explicit proxy permissions to the first scoped key.

### Runner proxy boot and recovery

Cloud schedules proxy work on ready V2 Runners that advertise
`outbound-proxy-v1` and satisfy the Box's other requirements. A live probe
must also confirm the operations needed for this request. A V0 Box keeps
its ordinary network behavior and rejects a proxy binding in place.

The Runner polls over HTTPS with its existing Bearer token. The API
rechecks the token, assignment and committed attempt when delivering work,
authorizing it and accepting its receipt. The API releases database locks
before it waits for a Runner.

Redis carries short-lived sealed messages between API instances. The
Runner gets proxy credentials only in the authorization response under its
local lease. Treat the registration token as sensitive and keep instance
metadata inaccessible to guests.

The token remains valid until rotation or revocation. Cache expiry does not
expire a token. Check the stored token even for authenticated callers.

Redis can lose a request, grant marker or reply independently of HTTP replay.
PostgreSQL owns the attempt and records the grant before the API releases
credentials. Losing a marker cannot authorize a second start.

Only a committed STARTED transition can publish its update. A crash before
publication can lose the notification. If acknowledgement is lost after
publication, another API replica reads the committed state without publishing again.

Recover the same attempt using the Runner's receipt and lease. Without an
exact receipt, retain the pin until expiry and verified retirement. Polling
SQL directly would still require that evidence and would store delivery state
alongside durable ownership.

A new Box builds its system disk from the selected image, with or without a
proxy. It needs neither a previous disk nor a checkpoint. A proxy changes
network authorization independently of how the Box obtains its disk.

For a protected checkpoint restore, the Runner verifies the imported disk
and its recorded identity before first boot and retry. If either check fails,
the restore stops so a fresh image cannot mask missing guest data.

Only the stopped allocation with matching Runner, native Box ID, boot attempt
and retired epoch can produce a protected disk checkpoint. The archive carries
guest files, while the importing Runner supplies a new allocation identity.
If the Runner loses the import reply, it checks the native allocation under
the target lease before downloading again.

The API keeps the outbound rules, UDP mode, organization, registration ID
and revision in private checkpoint metadata. A checkpoint holds its revision
even after the source Box is deleted. To retire that revision, remove the
checkpoint and release any Box bindings that still use it.

Capture and restore use the authenticated V2 poll. Only the completed disk
artifact enters the ordinary upload queue.

Restore checks ownership before download and again before importing the
verified disk. It starts the new Box with a fresh epoch and the saved proxy revision.

Use a stopped Box without volumes or secrets. Memory checkpoints cannot
preserve a proxy binding. An unavailable revision or incompatible Runner
blocks the operation.

A Runner drain moves a stopped proxy-bound Box through the existing
[Box migration manager](../../../apps/api/src/box/managers/box-migration.manager.ts).
The Box keeps its ID, rules, UDP setting and pinned proxy revision.

The scheduler excludes the source and selects a ready V2 advertising
`outbound-proxy-v1`. A live poll must confirm disk migration support before assignment.
A Box with proxied UDP also requires `proxy-udp-v1` on that target.

The [migration receiver](../../../apps/api/src/box/services/box-migration-job-receiver.service.ts)
switches the Box and its proxy reference in one transaction. A lost import
reply retries the same target and disk.

If the target pauses during import,
rollback removes that attempt's copy before releasing the archive. The
source remains assigned until commit and stays available for disk cleanup.

A migrated disk stays offline until the next authorized start. If another
drain occurs first, the Runner checks the imported disk's allocation marker
and native identity before exporting it again. The first start on the target
gets a fresh epoch and the original proxy revision.

For that first restart, the Runner supplies the migration attempt from its
local record alongside the new boot request. Runtime checks the import marker
and disk checksum metadata before accepting the new attempt. A fresh image
reservation cannot use this path.

After commit, discard only the source allocation. Until the target boots,
destroying its copy requires the exact allocation, `allocationClosed` and
`noSpawn` without an epoch. The previous epoch identifies the source and
cannot prove target execution or cleanup.

The Runner reserves a local Box with networking disabled under the checkpoint target lease.
The allocation marker binds the local Box to one preparation attempt. An ordinary start cannot
activate that allocation, including through its native ID.

The assigned Runner requests authorization for that attempt before launching the shim.
On the detached command path the child establishes its own process group before
closing inherited descriptors. This lets the parent verify the group as soon as
spawn returns, before it sends any proxy configuration.

The host sends the selected route through the shim's stdin pipe. The durable boot record
contains the binding identity, policy, epoch and process owner, excluding the proxy password.

Each new protected boot requires an explicit recovery generation. The bridge
keeps traffic closed until the API commits the opening and the Runner releases
the matching epoch and generation.

Before recording a launch, the Runner matches the authorization to the Box,
Runner and attempt in the native request. The proxy scheme, host, port and
credentials must match the grant. A restart cannot claim an unused reservation
for a newly created Box.

Recovery checks the process identity and the live bridge before confirming a boot.
If a start reply is lost, look up the same attempt before releasing its proxy reference.
An unknown result leaves the reference pinned.

The Runner records the boot attempt before native start. It cannot certify that
the same attempt never started from an absent API claim alone. Closing an unused
reservation keeps its native ID for retries until the receipt is durable.

When the API knows the boot epoch, Runtime checks it under the lifecycle lock
before sealing traffic, stopping the owner or returning a saved receipt.

After the exact owner has stopped, removing its Box and saving its retirement receipt
share one SQLite transaction. The additive `protected_boot_retirement` table keeps the
receipt available across Runner restart while the local database stays at schema version 10.

```mermaid
sequenceDiagram
    participant A as API
    participant R as Runner
    participant T as Runtime
    participant D as SQLite
    participant S as Shim
    participant G as gvproxy
    R->>T: Reserve offline Box under the target lease
    R->>A: Request authorization for this attempt
    A-->>R: Authorize the assigned Runner
    R->>T: Start the authorized attempt
    T->>D: Record attempt and epoch
    T->>S: Deliver the route through stdin
    S->>G: Install the route with traffic closed
    T->>G: Check live binding and policy against the owner
    T->>D: Confirm the matching boot
    opt Start reply lost
        R->>T: Read the same attempt
        T->>G: Recheck the live route and process identity
        T-->>R: Return exact evidence or keep the outcome unknown
    end
    R->>A: Report the confirmed closed boot
    A-->>R: Commit opening and authorize release
    R->>T: Release this epoch and generation
    T->>G: Open only the matching gate
    Note over R,D: Keep the reference until the exact owner stops and cleanup is proven
    R->>T: Remove the retired allocation
    T->>D: Delete Box and record receipt in one transaction
    T-->>R: Return the durable receipt, including on retry
```

### Bridge traffic gates

Install stable TCP and UDP entry points before guest traffic starts, with one shared snapshot reference.
Enabled-to-enabled replacement publishes that reference once; delayed setup, retries, and MITM upstream sockets retain their flow's captured snapshot.

Disabled mode rejects new flows independently of the empty allowlist.
A mode gate before IP endpoint demultiplexing also covers registered services such as DNS, which bypass default transport handlers.
This gate uses the same snapshot and leaves enabled-mode DNS behavior unchanged.
Packets arriving under disabled mode cannot start new DNS forwarding; work accepted before publication retains established-work semantics.

To disable, publish the candidate with the disabled gate and mark it `pending` before suspending the NIC.
To enable, keep the previous disabled snapshot and its revision while the NIC enables.

On failure, keep the disabled snapshot and report its revision as `uncertain`. The internal recovery CAS checks that active revision under the backend lock.

Only an exact snapshot and revision with application state `confirmed` can substitute for a matching acknowledgement.
Compilation failure before publication preserves the previous confirmed snapshot.
An acknowledgement timeout needs bounded readback because the original request can still apply after an observation of its expected revision.

Cloud reconciles pending work with bounded readback before evaluating a new write. Finalize a confirmed candidate and clear its history only when no unfenced successor can still apply against its revision.

An unresolved attempt blocks conditional reconciliation. If there is no safe dispatch, Cloud returns a conflict. Internal Runner dispatch uses its own expected revision.

An unconditional complete replacement may reserve a fresh candidate against a usable observed live revision even when an unfenced successor blocks settlement. Preserve unresolved earlier reservations, including their full candidates and ownership. Reject the request when restoration needs reconciliation, attempt capacity is exhausted, or live observation is unusable.

A timed-out dispatch can finish after its Cloud row lock has been released. Keep its reservation until exact confirmation or a fence proves it can no longer apply.

A verified replacement boot fences requests scoped to the previous boot.

A different live revision fences a revision-only request only if the expected revision cannot become active again. A surviving backend must retain the successor, and fresh startup must load its confirmed durable snapshot. If the successor exists only in the live backend, fresh startup can restore the previous committed revision.

| Order after Cloud observes `rev-a` and reserves `rev-c` | Required result |
| --- | --- |
| `rev-c` wins the CAS against `rev-a` | Confirm and persist `rev-c`. A delayed `rev-b` CAS against `rev-a` is stale. |
| Delayed `rev-b` wins first | The `rev-c` CAS fails and Cloud returns a conflict without publishing `rev-c`. If `rev-c` meets the fresh-refusal rule below, retire it and retain `rev-b` for reconciliation. |

Cloud can retire a candidate on an explicit comparison refusal only on the first dispatch of a reservation made by that invocation. Under the Box row lock, the coordinator must have verified the reservation and assigned Runner. Require a readable live observation, with neither snapshot nor any pending record identifying the candidate.

Keep the reservation if a previously dispatched candidate is refused or readback is unavailable. Also keep it if status identifies the candidate as persisted, observed, or pending. Retain every earlier attempt that can still apply.

To recover a Cloud publication failure, exit the failed transaction before taking a new primary transaction and row lock. If the COMMIT result is unknown, use a bounded durable read before deciding whether to restore. Keep an already committed candidate.

For revisioned writes, compare the full applicable snapshot: revision, normalized effective policy, and selected route identity with its registration revision when represented. The existing unversioned backend path keeps its policy-only behavior.

| Restoration authority | Required confirmation immediately before dispatch |
| --- | --- |
| Standalone Runtime | The confirmed live backend matches Runtime's committed snapshot. |
| Cloud with a revision-only Runner | Runner's durable and confirmed live snapshots both match Cloud's saved, non-initial predecessor. |
| Cloud with a boot-aware Runner | Runner's durable and confirmed live snapshots match each other at the expected revision in the required boot. That snapshot supplies the restoration payload. |

Before recording restoration, Cloud verifies separately that its saved predecessor, pending owner, and assigned Runner are unchanged. Commit the restoration intent with a fresh revision and the acknowledged candidate as its expected revision. Retain the acknowledged candidate's reservation and any unfenced successor.

For example, Cloud has saved `rev-a` and its boot-aware Runner confirms `rev-b` immediately before applying `rev-c`. If Cloud still holds `rev-a` under the same reservation after publication fails, restore the payload of `rev-b` using `rev-c` as the expected revision. After exact confirmation and publication, Cloud and Runner hold that payload at the fresh restoration revision.

Reacquire the Box row lock and verify the restoration reservation and assigned Runner before dispatch. Hold the lock through the restore CAS, any confirmation readback, and final persistence. Unavailable durable state, changed ownership, or unconfirmed restoration leaves the result uncertain.

If a timed-out successor wins the CAS against the acknowledged revision, keep its evidence and the acknowledged reservation after the restoration is refused. If the restoration wins, retain the competing record until it is fenced, then settle the restoration with exact live and durable confirmation.

See [Runtime pending attempts and persistence](#runtime-pending-attempts-and-persistence) for local restoration and [Runtime readback](#runtime-readback-and-coordinator-recovery) for retries at capacity.

The crash check covers both a surviving gvproxy and a backend restarted from the prior committed policy.

## Application and recovery timing

The coordinator records durable intent before dispatch. The backend marks NIC transitions pending and publishes an enabled-to-enabled replacement once in confirmed state.
This sequence follows a Cloud replacement from the coordinator through gvproxy.

```mermaid
sequenceDiagram
    participant C as Coordinator
    participant R as Assigned Runner
    participant T as Runtime
    participant S as gvproxy
    participant N as Guest NIC
    participant D as Persistence
    C->>C: Validate complete candidate
    C->>D: Commit expected revision, complete candidate and owner
    C->>D: Reacquire Box row lock and verify reservation and Runner
    Note over C,D: Retain the lock through CAS, readback, and final persistence
    C->>R: Read predecessor under the dispatch lock
    R->>T: Read outbound status
    T->>S: Read active snapshot and application state
    S-->>T: Observed backend status
    T-->>R: Persisted and observed policy with boot identity when available
    R-->>C: Pre-dispatch status
    Note over C,R: Missing confirmation rules out compensation
    C->>R: Request replacement with expected revision and boot identity when supported
    R->>T: Apply through Runtime control
    T->>S: Compare and replace active snapshot
    S->>S: Check revision and compile candidate
    alt Disable
        S->>S: Publish disabled snapshot as pending
        S->>N: Suspend NIC
    else Enable
        S->>S: Mark NIC transition pending
        Note over S,N: Keep disabled snapshot during NIC enabling
        S->>N: Enable NIC
    else Enabled-to-enabled replacement
        S->>S: Publish candidate once in confirmed state
    end
    alt Mode transition fails
        Note over C,N: Keep the disabled gate and report its revision as uncertain
    else Publication or transition succeeds
        opt Enabling
            S->>S: Publish enabled candidate after NIC enabling succeeds
        end
        alt Exact candidate application confirmed
            S-->>T: Exact acknowledgement or matching confirmed readback
            T-->>R: Confirmed application and Runtime persistence
            R-->>C: Confirmed candidate
            C->>D: Persist candidate
            alt Persistence succeeds
                Note over C,D: Application and persistence confirmed
            else Publication fails or COMMIT reply is lost
                C->>D: Read durable state under a fresh primary transaction and lock
                alt Candidate already committed
                    Note over C,D: Keep committed candidate
                else Failed publication with matching owner and confirmed predecessor
                    Note over C,R: Require the predecessor evidence for this Runner protocol
                    C->>D: Commit fresh restoration intent and retain predecessor evidence
                    C->>D: Reacquire row lock and verify restoration and Runner
                    Note over C,D: Retain the lock through restore, readback, and persistence
                    C->>R: Restore against the acknowledged revision, with boot identity when supported
                    R->>T: Apply restoration through Runtime control
                    T->>S: Compare and apply restoration
                    C->>D: Finalize after exact restoration confirmation
                else Required restoration proof is missing
                    Note over C,D: Preserve uncertainty
                end
            end
        else Application unresolved
            C->>R: Bounded status read after acknowledgement timeout
            R-->>C: Expected revision observed through Runtime; application may still be running
            Note over C,R: Old-revision readback cannot prove rejection while request can still apply
            Note over C,R: Remain uncertain until request completion or fencing is established
            Note over C,D: Preserve uncertainty; no blind replay or compensation
        end
    end
```

## Shared examples and evidence

`tests/fixtures/outbound/contract-v1.json` separates current policy examples from versioned replacement and connection-boundary examples.
The versioned cases are implementation targets; the fixture file does not enable a backend capability.
Runtime, Runner, Cloud, and forwarding tests should consume the applicable cases through their real production boundaries.

| Boundary | Required evidence |
| --- | --- |
| Destination and transport | Allowed ordinary, hostname, and MITM flows reach the selected connector; rejected targets never reach it. |
| NAT and controlled DNS | Pre-NAT checks, approved literal dialing, candidate changes, cancellation, and setup budgets retain their contract. |
| Replacement | Exercise both orders of competing CAS operations and reject a stale restoration. |
| Cloud ownership | Exercise owner changes before dispatch and a concurrent writer during CAS, readback, and persistence. |
| Mode transitions | TCP/UDP and registered DNS stay gated during paused NIC transitions and after injected NIC failures; enabled controls still succeed. |
| Acknowledgement | Missing or mismatched acknowledgement cannot appear as confirmed success. |
| Recovery | Exercise conditional and trusted recovery admission, delayed application, and both gvproxy restart paths. Compare applicable routes even when rule lists match. |
| Attempt ownership | Exercise refusal after a first dispatch and after a retry, persistence failure for each owner, and replay of saved capacity attempts with current and stale preconditions. |
| Compatibility | Existing mode/allowlist clients retain their documented behavior; unsupported extensions and old backends fail explicitly. |
