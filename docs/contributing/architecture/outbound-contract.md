# Outbound connection and replacement contract

This is the shared implementation contract for destination policy, upstream transport, and complete outbound replacement.
It does not advertise proxy, deny-rule, IPv6, or revision support before the corresponding backend implements and reports that capability.
The [design](../investigations/2026-11-16-egress-foundation.md) records the rationale; [shared examples](../../../tests/fixtures/outbound/contract-v1.json) supply inputs for each implementation layer.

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
| Public policy read | Return the existing policy shape and a strong ETag identifying its persisted revision. |
| Cloud conditional replacement | Reconcile pending work under the Box row lock. An unresolved attempt returns 409. On a settled revision, a false `If-Match` returns 412 before application. |
| Internal replacement | Compare the expected current revision under the existing ownership lock, then apply the complete candidate snapshot. |
| Applied acknowledgement | Identify the exact installed candidate; missing, malformed, stale, or mismatched identity is not success. |
| Live status | Distinguish persisted revision, observed applied revision when available, and an explicit application state. |
| Old backend | Return unsupported when the dedicated snapshot write resource is unavailable. Keep the versioned request off the legacy PUT path, where an old handler may ignore revision metadata. |

Expose application metadata through a separate outbound status resource.
A stored policy or a successful HTTP status alone does not prove that the matching snapshot is live.
Confirmed application describes the control-plane snapshot; it is not an Internet-connectivity probe.

Example: connection A captures `rev-a`, which permits `api.example.com` through direct transport.
A conditional replacement installs `rev-b`, which permits only `updates.example.com`.
Later `api.example.com` connections are rejected before dialing, while A retains its original snapshot.

Once `rev-b` is settled, an update carrying `If-Match: "rev-a"` receives 412 without application.

## Application and recovery

Reuse the Runtime Box operation lock and the Cloud Box row lock.
Before dispatch, persist the complete pending candidate, its expected revision and its ownership separately from the last committed policy.

On Cloud, commit the reservation before reacquiring the row lock in a second transaction.
Verify the exact reservation and assigned Runner before applying and finalizing the candidate.

On restart, Runtime seeds gvproxy with the committed policy and revision while preserving unresolved pending work.
Matching old committed and observed revisions after both processes restart still leaves the candidate unresolved.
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

Cloud reconciles any pending attempt with bounded readback before evaluating a new public PUT.
If the pending candidate is confirmed, finalize it before evaluating `If-Match` against the resulting committed revision.
While an attempt remains unresolved, a conditional PUT returns 409.

An unconditional complete replacement may reserve a fresh candidate and use the observed live revision as its expected revision.
Without a usable live observation, reject the request or propagate the readback error.
Successful application of the new CAS fences the older write.

To recover a Cloud publication failure, exit the failed transaction before taking a new primary transaction and row lock.
If the COMMIT result is unknown, read the durable state first. Keep an already committed candidate.

Cloud confirms failed publication by reading the unchanged durable predecessor under the same pending owner and assigned Runner.
It persists the restoration intent with a fresh revision before issuing the conditional restore against the acknowledged candidate.
Unavailable durable state, changed ownership or unconfirmed restoration keeps the result uncertain.

Runtime restores by CAS with a fresh revision under its operation lock after confirmed application and a local persistence failure.

The crash check covers both a surviving gvproxy and a backend restarted from the prior committed policy.

## Application and recovery timing

The coordinator records durable intent before dispatch. The backend marks application pending before publication or a NIC transition.
This sequence follows a Cloud replacement from the coordinator through gvproxy.

```mermaid
sequenceDiagram
    participant C as Coordinator
    participant S as gvproxy
    participant N as Guest NIC
    participant D as Persistence
    C->>C: Validate complete candidate
    C->>D: Commit expected revision, complete candidate and owner
    C->>D: Recheck reservation ownership under the application lock
    C->>S: Request replacement with expected revision
    S->>S: Check revision and compile candidate
    S->>S: Mark application pending
    alt Disable
        S->>S: Publish disabled snapshot as pending
        S->>N: Suspend NIC
    else Enable
        Note over S,N: Keep disabled snapshot during NIC enabling
        S->>N: Enable NIC
    else Enabled-to-enabled replacement
        S->>S: Publish candidate once
    end
    alt Mode transition fails
        Note over C,N: Keep the disabled gate and report its revision as uncertain
    else Publication or transition succeeds
        opt Enabling
            S->>S: Publish enabled candidate after NIC enabling succeeds
        end
        alt Exact candidate application confirmed
            S-->>C: Exact acknowledgement or matching confirmed readback
            C->>D: Persist candidate
            alt Persistence succeeds
                Note over C,D: Application and persistence confirmed
            else Publication fails or COMMIT reply is lost
                C->>D: Read durable state under a fresh primary transaction and lock
                alt Candidate already committed
                    Note over C,D: Keep committed candidate
                else Failed publication proven and original attempt still owns the durable predecessor
                    C->>D: Commit restoration intent with a fresh revision
                    C->>S: Restore using the acknowledged revision as expected
                    C->>D: Finalize after exact restoration confirmation
                else Recovery preconditions cannot be established
                    Note over C,D: Preserve uncertainty
                end
            end
        else Application unresolved
            C->>S: Bounded readback after acknowledgement timeout
            S-->>C: Expected revision observed; application may still be running
            Note over C,S: Old-revision readback cannot prove rejection while request can still apply
            Note over C,S: Remain uncertain until request completion or fencing is established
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
| Replacement | Stale writes and stale compensation lose under controlled interleavings. |
| Mode transitions | TCP/UDP and registered DNS stay gated during paused NIC transitions and after injected NIC failures; enabled controls still succeed. |
| Acknowledgement | Missing or mismatched acknowledgement cannot appear as confirmed success. |
| Recovery | Persistence errors, delayed application after old-revision readback, and the specified crash windows retain explicit uncertainty. |
| Compatibility | Existing mode/allowlist clients retain their documented behavior; unsupported extensions and old backends fail explicitly. |
