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

The Runtime validates both lists and gvproxy publishes one compiled policy.
Each new flow uses the filter and dialer from the same snapshot.

```text
Guest → TCP or UDP handler → check original address and port
           ├─ denied → stop
           ├─ TCP → inspect name if required → check each address → selected connector
           └─ UDP → permitted datagram → upstream forwarder
```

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

An extended warm claim assigns the tenant and name with admission pending
and inbound access off. The API sends one policy PUT outside the transaction.
It checks the owner, Runner, timestamp, quota and lifecycle again before
committing both lists and admitting the Box. The rules govern new connections.
Connections established during warmup may continue.

| Starting state | Event | Result |
| --- | --- | --- |
| Unassigned | Quota refused | Leave the Box available. |
| Pending admission | Policy confirmed | Save policy and enable tenant access together. |
| Pending admission | PUT fails or its result is unknown | Reject this claim and retire the Box without returning it to the pool. |
| Pending admission | API stops | Existing compensation rejects claims older than five minutes. |
| Extended direct or polled startup | Runner receives work | Verify ownership and consume one acknowledgement before starting. |
| Missing acknowledgement | Dispatch or poll response lost | Skip execution without confirmation. The sweep can expire stale work after ten minutes. |
| Acknowledged attempt | Runner restarts without a cached result | Report failure without repeating startup or inferring success from a running guest. |
| Cached terminal result | Report is lost | Retry the callback from memory. Recheck the current job, saved policy and guest identity before reporting success. |
| Expired attempt | Box reassigned | Fail the old job only. Leave the new assignment and Box unchanged. |

The Runner compares the native ID and start time across startup under its target lease.
A confirmed new start can finish before the first report.
The API commits the job result and Box transition together, then accepts matching retries without changing a successor.

A timed-out policy update can still arrive after a later update.
Check actual new connections before resubmitting the intended policy.
A successful API read alone cannot prove enforcement.

PostgreSQL stores denials in `outboundDenyNet`. Null preserves historical
allow semantics and an empty list marks port or IPv6 allows without denials.

Eleven plain hostnames without denials use null on both new and historical
rows. Both require a capable v2 Runner by count. Restart and disk transfer
preserve the unmarked interpretation. Unmarked historical ports retain
their original meaning.

Disk checkpoints use tagged version 8 for extended rules. Restore and drain
verify the policy before publishing the target. Checkpoint publication also
checks the operation ID and sequence under a lease. Drain checks policy,
which cannot distinguish two disks with identical rules. Reusing checkpoint
publication would require a transfer record, target binding and cleanup.

Before rolling back, stop Cloud writers and drain jobs. Inspect Box rows,
pending admissions, checkpoint environments, disks and Runner homes for
extended policies. Keep compatible readers and the deny column until those
dependencies are gone.

## Ordinary replacement

Read saved policy through Box details. Cloud reads PostgreSQL through its ID and
name caches. Local SDKs and Serve read SQLite without starting a VM.

For a running Box, send the whole policy via the outbound PUT. Cloud rejects
`If-Match` and `X-Boxlite-Outbound-Revision` before replay lookup, even when an
idempotency key matches an earlier request. Runner, Serve, the reference server
and gvproxy also reject those conditions with HTTP 400.

When Cloud submits a replacement, the Runner invokes the same Runtime code as
Serve and embedded callers. Before sending the PUT, the Runtime transfers the
lifecycle lock and a strong Runtime reference to the writer. On a detached
Box, cancellation during PUT, save or rollback must leave the home locked
until the writer finishes. Process termination can interrupt the operation.

| Decision | Alternative | Reason |
| --- | --- | --- |
| Keep the Runtime alive through the finite write | Keep just the Box lock | Another Runtime could reopen the home with new lock files. Idle watchers retain weak references so shutdown remains possible. |
| Size the largest required representation before writing | Check only the initial PUT | Restoring a policy with omitted denies after a first denial adds 14 bytes for `,"deny_net":[]`. This must fit even when storage omits the field. |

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
        G-->>B: Matching mode and both ordered lists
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
checks the installed mode and both ordered lists once. A mismatch,
unavailable response or failed read stops the update before persistence.

Confirmation requires an explicit allow list. For port or IPv6 rules,
gvproxy reports an empty deny list even if omitted on input. For ordinary
rules, omission and an explicit clear remain distinct on the live connection.

Outbound update preflight and persistence run on blocking workers. Box details
still refresh the saved policy synchronously. After SQLite reports a busy
writer, the Runtime closes that connection.

It reads the committed row independently only with a known PID and a prior
saved override distinct from the request. The run, control evidence and prior
override must all match to confirm that the write did not take effect.

Confirmed non-application or a failure before statement execution permits one
attempt to restore the previous live policy. Startup rules may exceed the
64 KiB write limit or use a spelling outside the write grammar. Reading
installed rules uses a bound derived from trusted startup configuration.

Restoring the prior allow list after a first denial requires explicit empty
denies. Do not replay historical spellings that would grant new permissions.

A failed confirmation or ambiguous execution result can leave live and saved
rules different. A late request or compensation can overwrite another update.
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
