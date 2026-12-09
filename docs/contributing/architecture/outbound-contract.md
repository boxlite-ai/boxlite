# Outbound connection and replacement contract

This is the shared implementation contract for destination policy, upstream transport, and complete outbound replacement.
It does not advertise proxy, deny-rule, IPv6, or revision support before the corresponding backend implements and reports that capability.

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

Initial unrestricted TCP also installs this boundary; initial unrestricted UDP retains its upstream handler.
Address setup and controlled hostname resolution each use a bounded setup context, including candidate retries and MITM redials.
The typed connector does not implement proxy registration or a proxy protocol, and this step does not implement revisioned snapshot publication.

The guest-stack transport tests consume the shared NAT and hostname examples, relay HTTP/TLS bytes to test-owned listeners, and verify refused targets never enter the connector.
The MITM test uses an isolated test CA in a subprocess so production certificate verification remains active; a wrong upstream certificate must receive no HTTP request.
The MITM reuse tests check the upstream server's protocol and connection identity. Sequential HTTP/1.1 requests reuse one connection, and concurrent HTTP/2 requests share one connection while both upstream handlers are active.
For HTTP/2 fixture concurrency, `http2.Transport` owns connection pooling and stream sharing; each pool dial owns a fresh guest/proxy TLS pipe.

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
| Current mode/allowlist request without a precondition | Preserve its unconditional public operation, subject to pending-attempt recovery. |
| Versioned request | Use a dedicated snapshot write resource with an expected revision. An unsupported peer rejects the request before application. |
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
| Versioned public policy read, where supported | Return the policy shape and a strong ETag identifying its persisted revision. |
| Cloud conditional replacement | Reconcile pending work under the Box row lock. An unresolved attempt returns 409. On a settled revision, a false `If-Match` returns 412 before application. |
| Runtime conditional replacement | Compare the expected revision with durable policy under the Box operation lock. Require matching, confirmed live and durable snapshots with no unresolved attempt before dispatch. |
| Trusted Runtime recovery | Verify the current boot identity under the Box operation lock. Compare the expected revision with the observed active revision, which may be pending or uncertain. |
| Applied acknowledgement | Identify the exact installed candidate; missing, malformed, stale, or mismatched identity is not success. |
| Live status | Distinguish persisted revision, observed applied revision when available, and an explicit application state. |
| Old backend | Return unsupported when the dedicated snapshot write resource is unavailable. Keep the versioned request off the legacy PUT path, where an old handler may ignore revision metadata. |

The conditional cases in this shared contract describe callers that supply an expected revision. The hosted `PUT /v1/boxes/{id}/network/outbound` accepts whole-policy replacement and rejects a public `If-Match` before dispatch. Its internal Runner request still carries the expected revision.

Where a status resource is exposed, use it for application metadata.
A stored policy or a successful HTTP status alone does not prove that the matching snapshot is live.
Confirmed application describes the control-plane snapshot; it is not an Internet-connectivity probe.

Example: connection A captures `rev-a`, which permits `api.example.com` through direct transport.
A conditional replacement installs `rev-b`, which permits only `updates.example.com`.
Later `api.example.com` connections are rejected before dialing, while A retains its original snapshot.

Once `rev-b` is settled, an update carrying `If-Match: "rev-a"` receives 412 without application.

## Application and recovery

Reuse the Runtime Box operation lock and the Cloud Box row lock. Before dispatch, persist the complete pending candidate, its expected revision and its ownership separately from the last committed policy.

Only the active reservation authorizes dispatch or initiates restoration. Retain superseded reservations as recovery evidence until exact completion or a fence establishes their outcome.

Cloud commits the reservation before reacquiring the Box row lock in a second transaction. Under that lock, verify the exact reservation and assigned Runner before dispatch. Hold the lock through the remote CAS, any readback used to confirm application, and the transaction that writes the policy and revision.

To authorize compensation, read the live predecessor through the assigned Runner under the dispatch lock before sending the CAS. Read the boot identity when the Runner reports it. Missing proof leaves compensation unavailable.

Runtime can admit a trusted recovery write while the observed active snapshot is pending or uncertain. It passes the same expected revision to gvproxy for comparison under the backend lock. Confirm the outcome only after the exact candidate is live and durable.

When Runtime reattaches a surviving gvproxy, observe its active snapshot without reseeding it. When Runtime starts a fresh gvproxy, seed it from Runtime's committed policy and revision. Retain unresolved intent in both cases and reject requests carrying a previous boot identity.

Validate and compile the entire candidate before publishing it for new flows.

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

A conditional write returns 409 while an attempt remains unresolved. After settlement, a stale `If-Match` returns 412 before dispatch.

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

If Runtime cannot persist an applied upstream-owned candidate, it keeps the pending record and reports uncertainty so that Cloud can reconcile the same candidate.

Runtime can restore a standalone replacement only after confirming exact application and then failing to persist the candidate locally. If a capacity fence advanced the revision before dispatch, the confirmed effective policy and applicable route must still match the original predecessor.

Under the Runtime operation lock, compare against the acknowledged candidate revision and restore the predecessor with a fresh revision.

A saved attempt to reclaim capacity can be resent at its reserved revision only if its expected revision and ownership still authorize dispatch. Its normalized effective payload must match the observed or requested payload, including the applicable route and registration revision. Preserve mismatched or stale attempts for readback and reconciliation until their outcome is established.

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
