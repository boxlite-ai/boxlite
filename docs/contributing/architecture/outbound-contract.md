# Outbound connection and replacement contract

This is the shared implementation contract for destination policy, upstream transport, and complete outbound replacement.
It does not advertise proxy, deny-rule or IPv6 support before the corresponding backend implements and reports that capability.

The [design rationale](https://github.com/boxlite-ai/boxlite/issues/2715) explains the foundation.
[Shared examples](../../../tests/fixtures/outbound/contract-v1.json) supply inputs for each implementation layer.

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

The guest-stack transport tests consume the shared NAT and hostname examples, relay HTTP/TLS bytes to test-owned listeners, and verify refused targets never enter the connector.
The MITM test uses an isolated test CA in a subprocess so production certificate verification remains active; a wrong upstream certificate must receive no HTTP request.
The MITM reuse tests check the upstream server's protocol and connection identity. Sequential HTTP/1.1 requests reuse one connection, and concurrent HTTP/2 requests share one connection while both upstream handlers are active.
For HTTP/2 fixture concurrency, `http2.Transport` owns connection pooling and stream sharing; each pool dial owns a fresh guest/proxy TLS pipe.

## Configuration boundary

Local Rust accepts `mode`, `allow_net` and optional `deny_net`. Creation defaults both lists to empty.

Each new list accepts at most 64 rules before deduplication. Disabled mode rejects nonempty allows and keeps any denies.

A replacement omitting denies fails if saved or live rules have denies or the NIC state is uncertain.
The Runtime checks under the Box lock. The controller checks again under its own lock so a delayed request cannot erase an intervening denial.

Only an explicit empty deny list clears exclusions.

### Local storage and compatibility

The SQLite options and latest replacement use the existing JSON columns.
A saved port or IPv6 allow carries `deny_net: []` even without exclusions.
Older rows lacking that field retain their original startup interpretation, including hostnames whose port suffix the legacy parser discarded.

The private startup wire carries an array for ordinary or historical rules.
Extended policies carry an object with both lists in the same slot, so an array-only decoder fails before starting the network.
Replacement keeps omission visible until the controller accepts the update.

Custom Rust backends use `StartupRules` for the `allow_net` field of `NetworkBackendConfig` and `NetworkBackendSpec`.
Convert an existing allow vector with `.into()` and reject unsupported extended input before opening the network.

Disk copies use the latest saved rules. Extended exports require `format: "disk"`, `format_version: 8` and complete network options.

Versions 1–7 keep the ordinary encoding. Bare version 8 is reserved and full memory archives cannot represent extended rules.

Do not downgrade the executable over a Box home containing extended policies.
An older executable can ignore new JSON fields in that home.
See [local Rust rules](../../guides/networking.md#local-rust-destination-rules) for matching and clearing behavior.

Configuration contains user policy only.
Application status, platform constraints, and proxy authentication material belong outside the public policy object.

The future public proxy reference belongs at `network.outbound.proxy`; a Box selects at most one registration.
Proxy credentials use a separate host-only channel and do not enter Guest configuration, ordinary Box options, or exports.

## Cloud placement and recovery

Roll out compatible v2 Runners before sending extended policies. Keep the
existing installer and scheduler.

The API checks `extended-outbound` at
placement and job delivery. A v0 Runner handles ordinary traffic only.

A warm candidate stays unassigned while the API records a timestamp and
sends one outbound PUT after quota admission. The ownership update matches
that timestamp and Runner and clears the reservation together with the policy write.
The sweeper retires abandoned reservations after one minute.

With a Box limit, the ownership transaction checks quota and waits up to ten
seconds for the Runner response.
The PostgreSQL quota path holds the organization's admission lock during this wait.
Retrying a generated name after a collision reuses the acknowledged policy.

For extended create and start jobs, the Runner saves the outcome under
its home directory before reporting it. On restart it can finish a
recorded handoff or retry a verified terminal report. Investigate missing
or interrupted execution evidence before retrying, since starting again
could duplicate work.

The reservation timestamp identifies the only warm Box the claim can transfer.
The startup record distinguishes a lost report from an interrupted execution.

| Starting state | Event | Result |
| --- | --- | --- |
| Warm Box, unassigned | API reserves the row | Commit the timestamp before the policy PUT. Exclude the Box from other claims. |
| Reserved | Quota refused before dispatch | Clear the matching reservation. Leave the running Box available for another claim. |
| Reserved | Runner acknowledges the PUT | Recheck the Runner, timestamp and lifecycle. Transfer ownership and policy together before returning access. |
| Reserved | PUT fails or reservation expires | Retire only the matching unassigned row. A completed transfer survives cleanup. |
| Extended direct create | Runner accepts the request | Save an unexecuted record before acknowledging the job. An unacknowledged dispatch can expire after ten minutes. |
| Recorded handoff | Worker restarts | Verify assignment and policy, then persist the executing state before starting. |
| Executing or missing evidence | Worker restarts | Stop for investigation without repeating startup. |
| Saved success or failure | Report is lost | Recheck ownership and the successful guest identity, then resend the saved result. |

PostgreSQL stores denials in `outboundDenyNet`. Null preserves historical
allow semantics and an empty list marks port or IPv6 allows without denials.

Disk checkpoints use tagged version 8 for extended rules. Restore and drain
verify the policy before publishing the target.

Before rolling back, stop Cloud writers and drain jobs. Inspect Box rows,
warm reservations, checkpoint environments, disks and Runner homes for
extended policies. Keep compatible readers and the new columns until those
dependencies are gone.

## Ordinary replacement

Read saved policy through Box details. Cloud reads PostgreSQL through its ID and
name caches. Local SDKs and Serve read SQLite without starting a VM.

For a running Box, send the whole policy via the outbound PUT. Cloud rejects
`If-Match` and `X-Boxlite-Outbound-Revision` before replay lookup, even when an
idempotency key matches an earlier request. Runner, Serve, the reference server
and gvproxy also reject those conditions with HTTP 400.

When Cloud submits a replacement, the Runner invokes the same Runtime code as
Serve and embedded callers. The Runtime owns the local write even if its caller
disconnects.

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
    G-->>B: Applied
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

A definite failure before local statement execution permits one attempt to
restore a representable live predecessor. Restoring a previous allow list after the first denial sends explicit empty denies.

The predecessor may exceed the 64 KiB
write limit or use a startup spelling outside the write grammar.
Reading installed rules uses a bound derived from trusted startup configuration.

A lost reply or an ambiguous execution result can leave live and saved rules
different. A late request or compensation can overwrite another update.
Do not infer rollback from a timeout or replay a pending write on restart.

Cloud invalidates lookup keys after success or an unknown commit. Only confirmed
rows supply timestamps for admission cache updates. A failed cache delete can
leave old details visible until the 10-second cache entry expires.

### Traffic during a change

The bridge publishes immutable policy, filter and dialer state together. The
input and forward gates cover established traffic and registered DNS sockets.
Disable closes the gate before suspending the NIC and enable opens it only
after the NIC is ready.

While a change is pending or uncertain, GET returns 503. Only the exact
`outbound policy application is uncertain` response after a NIC failure
permits a fresh replacement without a known predecessor. The gate stays
closed until a successful enable.

## Backend migration

Rust 0.16.4 callers must migrate to [ordinary updates](../../guides/networking.md#migrating-rust-callers-from-0164).
Implement `BoxNetworkBackend::update_outbound` and the lower-level
`NetworkBackend::outbound` and `set_outbound` hooks. Remove implementations
of the snapshot, status, recovery-status and conditional replacement methods.

Use the ordinary gvproxy constructors without a revision seed. Replace
`OutboundRevision`, `OutboundSnapshot`, `OutboundReplacement` and their status
and outcome types with policy configuration and ordinary operation results.

Drain older writers before changing binaries. Settled SQLite metadata is
retired with the next successful save. A reattached Box with pending attempts
allows inspection and stop but blocks replacement.

A cold start may clear pending evidence only when all attempts identify
the same valid process and that PID is absent. Unknown or conflicting
identities, damaged records and live or reused PIDs block the operation.
Preserve the database and journal files and restore only a verified matching
backup offline if the record cannot be reconciled.
