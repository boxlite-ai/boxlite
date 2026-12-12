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

Local host alias connections use direct NAT when Box and host rules permit them.
Cloud platform filtering denies connections to the alias.
A future remote transport must reject that alias unless it defines an explicit safe mapping; translated loopback is not the proxy server's equivalent destination.

### TCP transport implementation

The bridge's `egressTarget` carries the observed hostname, pre-NAT policy IP, approved connection IP, actual port, and protocol.
Ordinary TCP binds `egressDialer.byAddress`; inspected traffic binds either `byAddress` or `byName`, and MITM retains that bound dialer for its upstream connections.
The selected `connectFunc` receives this target after the applicable checks.
Its error is returned without selecting the direct socket dialer; an unset connector selects the existing direct transport.
Configure resolver and transport seams before installing the forwarder. Policy replacement recompiles the filter and retains the same resolver, socket dialer, and connector. An established flow continues with the dialer captured when it started.

TCP uses this boundary even with an empty Box allowlist. UDP uses checked
admission when extended rules, host-protected ranges, or Cloud platform filtering apply.
Other legacy UDP delegates to the upstream forwarder after the Box policy check.

Address setup and controlled hostname resolution each use a bounded setup context, including candidate retries and MITM redials.
The connector carries the captured policy revision; revisioned publication uses the control resources below.

The guest-stack transport tests consume the shared NAT and hostname examples, relay HTTP/TLS bytes to test-owned listeners, and verify refused targets never enter the connector.
The MITM test uses an isolated test CA in a subprocess so production certificate verification remains active; a wrong upstream certificate must receive no HTTP request.
The MITM reuse tests check the upstream server's protocol and connection identity. Sequential HTTP/1.1 requests reuse one connection, and concurrent HTTP/2 requests share one connection while both upstream handlers are active.
For HTTP/2 fixture concurrency, `http2.Transport` owns connection pooling and stream sharing; each pool dial owns a fresh guest/proxy TLS pipe.

## Configuration boundary

The current policy shape is `{ "mode": "enabled" | "disabled", "allow_net": [...] }`.
An omitted `allow_net` supplies an empty Box allowlist. Host protection
still applies, and disabled mode rejects a nonempty allowlist.

Cloud outbound PUT rejects four-label numeric hostnames such as `*.192.0.2.1` and `1234.0.2.1` before reading Runner status or reserving an update. IPv4 literals and CIDRs are accepted, and saved recovery attempts remain readable.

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

## Extended destination rules

The extended rule policy defines `allow_net` and `deny_net` for backends that support them.
Each list accepts up to 64 entries, counted before normalization or deduplication.
Reject the entire policy if any entry is invalid.

Create and replace use the same rule grammar.
The shared fixtures specify parser, matcher, and request outcomes.
[Extended rule fixtures](../../../tests/fixtures/outbound/policy-rules-v1.json) · [Design and rationale](https://github.com/boxlite-ai/boxlite/issues/2831)

### Rule syntax

| Destination | Any port | One port |
| --- | --- | --- |
| Hostname or wildcard | `api.example.com`, `*.example.com` | `api.example.com:443`, `*.example.com:443` |
| IPv4 address or prefix | `192.0.2.8`, `192.0.2.0/24` | `192.0.2.8:443`, `192.0.2.0/24:443` |
| IPv6 address or prefix | `2001:db8::8`, `2001:db8::/32` | `[2001:db8::8]:443`, `[2001:db8::/32]:443` |

- Trim surrounding whitespace. Reject blank entries, internal whitespace, commas, inline `!` markers, and URLs.
- Hostname labels use 1–63 ASCII letters, digits, or hyphens with alphanumeric endpoints. A hostname is at most 253 bytes, excluding a leading `*.`.
- Rule hostnames omit the root dot. Lowercase both names before comparing and strip one root dot from the observed name. A wildcard matches one or more subdomain labels, excluding its apex.
- Parse addresses and prefix lengths strictly. Reject malformed dotted IPv4, IPv6 zones, and invalid prefix lengths. Mask CIDRs to their network.
- Split the port before classifying four nonempty decimal labels as IPv4. Reject an overlong or out-of-range octet, a leading zero, or a wildcard on that numeric suffix.
- Parse a bare IPv6 address or prefix in full. An IPv6 rule with an explicit port requires brackets. Each explicit port consists of decimal digits in the range 1–65535.
- Convert mapped IPv6 addresses and mapped prefixes of length 96–128 to IPv4 before matching. Reject shorter prefixes written with mapped literals. Native IPv6 prefixes match native IPv6 addresses.

Reject `192.0.2.999:443`, `192.0.02.8`, `192.0.2.1024`, and `*.192.0.2.8`.
`192.0.2.8:443` is an IPv4 rule and `192.api.example:443` is a hostname rule.

### Decision order

Evaluate external destinations against one captured snapshot.

| First applicable condition | Outcome |
| --- | --- |
| Outbound mode is disabled | Deny. |
| Trusted platform policy denies the destination | Deny. |
| A user deny rule matches | Deny. |
| A hostname deny applies to this port and the name is unavailable | Deny. |
| A user allow rule matches, or the existing HTTPS secrets permission applies | Allow subject to applicable candidate checks. |
| The allow list is empty | Allow subject to applicable candidate checks. |
| No rule grants permission | Deny. |

Use the actual transport destination port even when the HTTP Host header includes a port.

Address rules use the pre-NAT policy address for guest-addressed flows.
Check each candidate for platform and user address denies using its own address and the actual destination port.
A candidate matching user deny never reaches the connector, even when the guest address and observed name both match allow.

Skip denied DNS candidates. With one eligible address family, try approved candidates in resolver order.
With both families, try the first IPv6 candidate, the first IPv4 candidate, the remaining IPv6 candidates, and then the remaining IPv4 candidates.

All attempts share the same deadline. If every candidate is denied, fail with zero connector calls.

With `192.0.2.0/24:443` denied, answers `192.0.2.8` and `203.0.113.8` call the connector only for `203.0.113.8:443`.
Answers `192.0.2.8` and `192.0.2.9` call it zero times.

After deny checks, route secrets by checked name first, then IP allow by address, then hostname allow by checked name, then empty allow by address.
For example, an allow for `api.example.com:443` can authorize the name while a deny for `192.0.2.0/24` filters a candidate at `192.0.2.8`.

When a hostname rule affects the decision, identify TLS ClientHello SNI or the first plaintext HTTP Host on any TCP port.
Bound inspection to 16 KiB and the 30-second setup budget, with at most ten simultaneous inspections per Box.

Close excess flows before dialing. Release the slot on completion or failure.
An invalid, conflicting, or hidden name, or expiration of the inspection budget, makes the name unavailable.

```mermaid
sequenceDiagram
    participant A as TCP flow requiring a name
    participant S as Per-Box inspection slots
    participant B as Competing TCP arrival
    A->>S: Acquire the tenth slot before inspection
    B->>S: Attempt acquisition
    S-->>B: All slots occupied
    Note over B: Close before dialing
    alt Observation completes
        A->>S: Release slot
    else Inspection fails or reaches a limit
        A->>S: Release slot
    end
    Note over S: Next eligible arrival can acquire the released slot
```

Name policy covers connection establishment using the first verified TLS SNI or plaintext HTTP Host and its required address association.
Filtering per request, URL path, later Host, or encrypted identity falls outside this boundary.

UDP and QUIC have no supported name observation.

| Address allow matches and name is unavailable | TCP | UDP and QUIC |
| --- | --- | --- |
| Additional hostname allow | Allow by address | Allow by address |
| Hostname deny covers the actual port | Deny | Deny |
| Hostname deny covers a different port | Allow by address | Allow by address |

The table assumes that mode, platform, and address deny checks passed. A hostname rule with no port covers all ports.

An applicable hostname deny requires a usable name even when the flow is otherwise allowed by its address or an empty allow list.
For a guest-addressed flow, controlled resolution must include the external business IP that the connector will dial.
An observed name without that association cannot rule out a hostname deny.

In the extended policy, direct and resolved targets both run mandatory address checks after unmapping IPv4-mapped IPv6.
Link-local, unspecified, IPv4 0/8, multicast, IPv4 limited broadcast, and trusted platform-denied addresses are refused.
Name-resolved candidates also exclude the Box subnet.

Cloud platform filtering denies loopback, private and CGNAT IPv4 destinations.

When IPv4-only admission rejects a native IPv6 rule, Cloud creation returns HTTP 501 with `unsupported`.
The current API names the missing IPv6 capability and reports that no Box was allocated.
Earlier APIs use their general unsupported message with the same status and code.

A Runner qualified for dual-stack can also refuse creation if its shim lacks a required capability.
That capability check returns the general unsupported message.

Cloud native IPv6 egress requires `extended_dual_stack`, a qualified Runner
interface and a public destination. On Local, direct IPv4 access to those
ranges follows Box and host rules. With a nonempty Box allowlist, a resolved
candidate in those ranges requires a matching IP rule for its address and port.

User address rules evaluate the pre-NAT target.
Platform policy also checks the translated dial destination, so Cloud filtering
denies translated loopback even when the pre-NAT address passes.
The Local alias maps to host loopback when Box and host policy allow it.

Trusted UDP admission checks both addresses before endpoint creation and dials the exact approved literal.
See [Extended UDP enforcement](#extended-udp-enforcement).

Platform rollout validates deployment address sets and trusted exceptions.

Enabled mode exempts DNS on the registered gateway TCP/UDP 53 endpoints, DHCP on the registered UDP 67 endpoint, and required ARP/NDP link control.
Other traffic to the gateway or guest IP and forwarded host aliases follows the normal policy.

Disabled mode continues to block forwarding and registered DNS/DHCP delivery.

### Creation and replacement

| Input | Required behavior |
| --- | --- |
| Image create omits `deny_net` | Start with an empty deny list. |
| Create with `checkpoint_id` | Inherit its complete saved policy. Keep existing restrictions on request overrides and reject a selected backend that cannot enforce the inherited policy. |
| Complete replacement omits `deny_net` | Reject if an effective or possibly active snapshot contains denies, including while disabled. Otherwise use an empty list. |
| Complete replacement supplies `deny_net: []` | Clear user denies. Platform constraints still apply. |
| `deny_net: null` | Reject invalid input. |
| Disabled mode supplies supported denies | Store the supplied denies and keep the NIC disabled. A nonempty allow list is invalid. |
| A valid request requires unsupported enforcement | Return unsupported. An explicitly supplied deny list requires support even when empty. |
| An internal Runner snapshot replacement fails its revision precondition | Return 412 before applying the candidate. |
| A public Cloud or Serve replacement supplies `If-Match` | Return 400 before applying the candidate. |

Under update ownership, a confirmed pending candidate becomes the effective policy before checking omission.
For unresolved attempts, check both committed and pending snapshots before normalizing the request.
An explicit replacement uses the existing revision and acknowledgement protocol to fence an older attempt.

Check backend support before reserving pending intent. Recheck support where the dedicated operation applies the snapshot.

Revision support identifies the replacement protocol. Require deny, port, and IPv6 policy enforcement separately when the policy uses them.

| A revision-capable peer lacks | Create | Complete replacement | Restart |
| --- | --- | --- | --- |
| Deny enforcement | Explicit member is unsupported before attach | Explicit member is unsupported before application | Nonempty effective deny is unsupported before attach |
| Destination-port enforcement | Unsupported before attach | Unsupported before application | Unsupported before attach |
| IPv6 policy enforcement | Unsupported before attach | Unsupported before application | Unsupported before attach |

Create and PUT require deny support whenever the request explicitly supplies the member, including `[]`.
Restart checks the reconciled, durably confirmed effective policy.

A peer without deny support can restart a Box with a confirmed empty deny list when it supports every other active rule.
This covers older records that omit deny and policies cleared by a confirmed operation.
Persist no historical presence marker.

Nonempty deny blocks unsupported attachment.
Unresolved active state cannot be treated as confirmed empty.
A refusal leaves committed policy intact.

A definitive refusal before application permits retiring that reservation under its ownership check.
A complete replacement can supersede an older attempt, but reservation alone does not fence it.

Omission checks see the older candidate's possible active denies until confirmation or an applied CAS fences it.
If the new candidate explicitly clears deny and the backend refuses it, retire only that reservation.
The older unresolved evidence remains durable across coordinator restart.

The guard also covers a backend-confirmed candidate whose durable commit failed.
Keep that candidate's denies visible during unresolved restoration, even if the restoration candidate contains no denies.
Matching the previously durable revision alone is insufficient.

Clear that evidence after confirmed restoration or durable reconciliation of the effective policy.
If reconciliation commits the deny, the committed list still blocks omission.

```mermaid
sequenceDiagram
    participant C as API coordinator
    participant S as Durable policy store
    participant B as Outbound backend
    alt Older deny apply is ambiguous
        C->>S: Reserve an explicit clear and retain evidence of the older deny
        C->>B: Try CAS for the complete clear
        alt Backend refuses before apply
            B-->>C: Definitive refusal
            C->>S: Retire the clear reservation and keep the older deny
        else CAS fences the older apply and completes
            B-->>C: Confirm the complete clear
            C->>S: Commit the clear and retire the fenced deny
        end
    else Deny applies but durable commit fails
        B-->>C: Confirm apply of the deny
        C->>S: Reserve restoration and retain the applied deny
        C->>B: Try restoring the previous policy
        alt Restoration remains unresolved
            C->>S: Keep the possibly active deny durable
        else Restoration completes
            B-->>C: Confirm restoration
            C->>S: Reconcile effective policy and retire the extra deny evidence
        end
    end
    C->>S: Reload committed policy and unresolved evidence after restart
    Note over C,S: Reject omission if any confirmed or possibly active deny remains
```

Ambiguous delivery retains pending evidence. Committed policy advances only after confirmed application of the complete candidate.

At create or restart, attach the guest NIC after the launched backend confirms full policy application. A refusal or uncertain startup leaves the guest unattached and preserves stored policy.

After rollout, nested create and outbound PUT accept up to 64 rules per list, including allow-only policies with 11 or 64 rules.
Deprecated flat create retains its 10-rule cap and grammar. An older receiver must decline an extended request before apply, including an allow-only policy above 10.

Nested create and PUT to an extended peer use the expanded grammar.
An old-peer PUT also requires the legacy peer grammar before dispatch.
It rejects malformed four-label numeric literals, including overlong octets, and numeric wildcard suffixes.

The deprecated flat-create API rejects `192.0.2.999`.
It can pass `192.0.2.1024` to the legacy bridge, which rejects the launch.
The mixed-label hostname `192.api.example` is valid on all paths without a port.

Public outbound PUT rejects blank allow entries with both capable and older peers. Legacy internal entry points retain their existing blank normalization.

Previously persisted legacy policies load with their effective allow lists and an empty deny list.
Every replacement obeys the omission check.

IPv4 admission excludes native IPv6 candidates and makes zero connector calls for an AAAA-only response.
Dual-stack admission binds the Guest address, gateway, and NIC to the installed revision. The forwarder considers native IPv6 targets after Guest readiness and applies platform rules to the original destination and the final literal.

Mapped addresses keep their IPv4 normalization. [Full dual-stack plan](https://github.com/boxlite-ai/boxlite/issues/2733)

### Go rule matching

`compileExtendedOutboundPolicy` validates both lists before returning an immutable policy.
The evaluator takes a pre-NAT target and platform facts for the same normalized address.
It returns a decision and selects a route after applying deny precedence.

An address allow can resolve a pending flow immediately when only a hostname allow could also match.
A possible secrets grant or a hostname deny for the actual port instead requests inspection.
The caller evaluates the completed observation against the same policy.

```mermaid
flowchart LR
    T[Typed target and address facts] --> E[Evaluate captured policy]
    E -->|Inspection pending| I[Caller inspects TCP]
    I --> E
    E -->|Address association required| A[Caller verifies name and socket address]
    A -->|Verified| E
    A -->|Unavailable or mismatched| X[Refuse]
    E -->|Name or secrets route| C[Check normalized DNS candidate]
    E -->|Deny or allow miss| X
```

For example, a matching address allow and an applicable hostname deny require the observed name to resolve to the actual socket address.
An association for a different address leaves the decision denied.

`checkCandidate` evaluates one normalized DNS candidate and its classification.
For a restricted local candidate and nonempty allow list, the candidate needs an IP rule covering its actual port.
The caller selects the connector and enforces transport eligibility.

The shared rule fixtures exercise the compiler and matcher. Trusted TCP and UDP snapshots use the shared policy at guest flow setup.
[Design and handoff](https://github.com/boxlite-ai/boxlite/issues/2874)

### Extended TCP enforcement

The bridge's trusted Go controller compiles extended rules into a snapshot shared by TCP and UDP.

Legacy launch selects legacy forwarding. Versioned launch and snapshot replacement carry explicit admission. The bridge advertises extended IPv4 admission, deny rules, destination ports, expanded rule lists, and native IPv6 support independently.

At flow entry, capture the snapshot and the pre-NAT and translated addresses. For example, an IP allow for `192.0.2.254:8080` can admit a local alias to loopback, subject to the platform check on `127.0.0.1:8080`. A Cloud snapshot refuses that translated socket.

The extended forwarder classifies TLS ClientHello or a complete HTTP/1.x header on any TCP port. It preserves all bytes for relay and releases the inspection slot before resolving or dialing. ECH, incomplete headers, and conflicting authorities leave the name unavailable.

The initial 30-second deadline covers observation, required DNS association, candidate dialing, and the first verified MITM upstream TLS connection. The guest TCP handshake uses gVisor's own timer; a late endpoint closes before inspection or dialing. An MITM guest with no first request also closes at the deadline.

```mermaid
sequenceDiagram
    participant G as Guest
    participant F as TCP forwarder
    participant U as Selected upstream
    G->>F: New flow starts 30-second setup budget
    G->>F: Complete gVisor TCP handshake
    alt Setup budget expired
        F-->>G: Close before inspection or dial
    else Budget remaining
        F->>F: Inspect if needed and check destination
        opt Secrets MITM
            G->>F: Send first request within setup budget
        end
        F->>U: Dial approved literal within remaining budget
        opt Secrets MITM
            F->>U: Verify first upstream TLS by the same deadline
        end
        F-->>G: Relay without the setup deadline
        Note over F,U: A later MITM socket has its own budget
    end
```

Plaintext Host can match user rules. Only TLS SNI on actual port 443 can grant secrets MITM. Subsequent MITM sockets re-resolve and check candidates with the captured policy and a fresh setup deadline.

An HTTP/1.1 upgrade keeps its tunnel open for bidirectional traffic. Closing the guest connection releases the per-flow MITM listener, including after an upgrade.

An extended DNS route screens raw answers with the captured policy. Only approved IPv4 literals reach the chosen connector. An address route keeps its translated socket and requires a matching controlled DNS answer when the matcher requests name association.

Trusted replacement publishes through the NIC transition. Both PUT resources return 409 for a valid legacy-shaped write while extended admission is active, including while disabled.

| Requested transition | Before NIC call | On success | On NIC failure |
| --- | --- | --- | --- |
| Disable | Publish candidate with disabled gate and pending status | Confirm disabled candidate | Keep disabled gate and report uncertain status |
| Re-enable | Keep previous disabled gate and publish pending status | Publish and confirm enabled candidate | Keep previous disabled gate and report uncertain status |

When the policy has a legacy view, policy GET returns 503 while either operation is pending or uncertain. Complete status reports the snapshot and its application state.

[TCP design and acceptance](https://github.com/boxlite-ai/boxlite/issues/2880)

### Extended UDP enforcement

Trusted snapshots select extended UDP admission even when both rule lists are empty. IPv4 UDP and QUIC use the original guest address and port for user rules, and platform checks cover both the original and translated addresses. An applicable hostname deny blocks the flow because UDP does not supply verified name evidence.

Legacy wire snapshots continue to check the legacy allow list and delegate NAT and dialing to the [pinned upstream forwarder](https://github.com/containers/gvisor-tap-vsock/blob/v0.8.7/pkg/services/forwarder/udp.go#L15-L41). The global mode gate precedes endpoint demultiplexing in both paths. Registered gateway DNS and DHCP handle packets gVisor delivers to their sockets, and other datagrams enter ordinary admission.

A trusted flow reserves one of 256 per-Box slots after its destination passes. For example, Local can admit `192.0.2.254:8080` and dial its translation `127.0.0.1:8080`, while Cloud refuses that translation before endpoint creation or dialing. The 30-second setup budget covers the first readable guest datagram and the literal UDP dial.

The flow uses one connected guest endpoint and one host socket. Traffic in either direction renews a 90-second idle deadline and preserves datagram boundaries, including empty payloads. Idle expiry, I/O failure, or Box cancellation closes both sides and releases the slot.

One writer per Box drains up to 32 queued trusted UDP replies independently of flow cleanup. When the guest link is backpressured, a full queue drops additional replies and closed flows discard queued replies. Box cancellation also closes the accepted guest link to wake an in-progress write.

```mermaid
sequenceDiagram
    participant G as Guest
    participant A as UDP admission
    participant C as Policy controller
    participant F as Connected UDP flow
    participant W as Box reply writer
    participant B as Box
    G->>A: Datagram misses endpoint demux
    A->>C: Read enabled snapshot A
    A->>F: Register endpoint under snapshot A
    alt Box destroyed during setup
        B-->>F: Cancel first read or dial
        F-->>A: Close resources and release slot
    else Setup succeeds
        C->>C: Publish enabled snapshot B with deny
        G->>F: Established tuple still relays
        F->>W: Queue host reply
        W-->>G: Write guest link
        alt Box destroyed during relay
            B-->>F: Cancel and close both sides
            B-->>W: Close guest link to wake write
        else Endpoint expires while Box runs
            F-->>A: Close both sides and release slot
            G->>A: Next packet for the same tuple
            A->>C: Read snapshot B
            A-->>G: Drop before endpoint creation or dial
        end
    end
```

While egress stays enabled, new tuples and reopened tuples take the latest policy. To verify a new deny, check that an established tuple still delivers and both kinds of new admission produce zero socket dials and no delivery. Disabled mode blocks new guest frames before demux, including frames for existing sockets.

[UDP design and acceptance](https://github.com/boxlite-ai/boxlite/issues/2886)

## Revisions and acknowledgements

A revision is an opaque, Box-scoped token; clients compare for equality rather than ordering tokens or interpreting timestamps.
Existing records receive a documented initial token when revision support is introduced.
Each successful change receives a fresh token, including restoration after a failed persistence attempt.

One trusted coordinator creates the candidate token once and propagates it unchanged through API, Runner, Runtime, and gvproxy.
The complete snapshot includes normalized policy and the selected route identity, including a registration revision when applicable.
Internal metadata does not become an extra field accepted by strict policy decoders.

| Boundary | Contract |
| --- | --- |
| Cloud policy read | Return the committed policy snapshot with its policy type and revision in the body. |
| Standalone Serve policy read | Read the saved policy from Box details. |
| Public Cloud and Serve replacement | Submit a whole-policy PUT. A request with `If-Match` or an internal candidate header receives 400 before application. |
| Runtime conditional replacement | Compare the expected revision with durable policy under the Box operation lock. Require matching, confirmed live and durable snapshots with no unresolved attempt before dispatch. |
| Trusted Runtime recovery | Verify the current boot identity under the Box operation lock. Compare the expected revision with the observed active revision, which may be pending or uncertain. |
| Applied acknowledgement | Identify the exact installed candidate; missing, malformed, stale, or mismatched identity is not success. |
| Live status | Distinguish persisted revision, observed applied revision when available, and an explicit application state. |
| Old backend | Return unsupported when the dedicated snapshot write resource is unavailable. Keep the versioned request off the legacy PUT path, where an old handler may ignore revision metadata. |

Runner status resources expose application metadata.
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

To authorize later compensation, read the confirmed predecessor through the assigned Runner under the dispatch lock immediately before sending the CAS. Use the Runtime boot when the Runner reports it. For revision-only Runners, require a non-initial predecessor that matches the policy and revision committed in Cloud.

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

Policy and status responses use the shapes in the bridge revision protocol below.

The registered-DNS regression fixture binds native gVisor UDP/TCP endpoints on port 5353 and forwards received DNS messages to a test-owned host listener.
It exercises endpoint demultiplexing without replacing the global mode gate, and includes a new query on an established TCP DNS connection.
Controlled NIC pauses separately verify the interval before suspension and the interval after enabling but before policy publication.

### Bridge revision protocol

| Control resource | Contract |
| --- | --- |
| `GET /network/outbound` | Legacy policy JSON and strong ETag, 503 while legacy application is pending or uncertain, or 501 when the policy requires complete status. |
| `PUT /network/outbound` | Legacy policy replacement with optional `If-Match`. The bridge chooses a fresh revision. |
| `PUT /network/outbound/snapshot` | Flat legacy policy or versioned complete replacement. Requires a strong `If-Match` and a fresh `X-Boxlite-Outbound-Revision`. |
| `GET /network/outbound/status` | Legacy policy, revision, application state, and `revision-v1`. Returns 501 when the policy requires complete status. |
| `GET /network/outbound/complete-status` | Complete snapshot with admission, rules, and revision, plus application state and supported outbound capabilities. |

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

### Internal revision-aware REST transport

The Rust REST backend carries `outbound_snapshot`, `outbound_status`, and conditional replacement through the same typed NetworkHandle API.
The policy GET decodes user policy and one strong ETag; the separate status GET retains durable/live comparison and pending evidence.
A response claiming confirmation must contain matching durable and completed live snapshots with no pending attempt.

Both reads accept the installed policy forms understood by gvproxy and return the original rule spelling. For example, an installed `example.com.` survives a snapshot or status read. New writes still require the standard hostname form `example.com`.

Internal replacement uses `PUT /boxes/{id}/network/outbound/snapshot`, one expected token in `If-Match`, and the candidate in `X-Boxlite-Outbound-Revision`.
Only policy enters the JSON request body.
HTTP 200 requires one strong matching ETag and the complete matching policy; 412 remains a distinct rejected-precondition outcome.

Missing, weak, duplicated, malformed, or mismatched acknowledgements cannot establish application.
Unsupported routes never trigger the old policy setter, whose unconditional request shape remains unchanged.
Revision control exchanges have a ten-second total bound, including response reading.

Socket-backed REST tests run requests through NetworkHandle and the real HTTP encoder/decoder.
They cover exact request metadata, matching and rejected acknowledgements, old peers, invalid stored policy, and contradictory confirmed status.

### Internal native revision boundary

Go and Runner share three private native functions for snapshot, status, and replacement.
The C SDK checks their declarations against the Rust signatures and omits them from the public `boxlite.h`.
Build the Go SDK and Runner against the native archive from the same revision.

```mermaid
flowchart LR
  runner["Runner"] -->|calls| go_sdk["Go SDK"]
  go_sdk -->|includes| private_header["Internal outbound header"]
  go_sdk -->|links to| rust_ffi["Rust FFI definitions"]
  private_header -->|checked prototypes| c_build["C SDK build"]
  rust_ffi -->|reference signatures| c_build
  c_build -->|generates| public_header["Public boxlite.h"]
  c_client["C SDK consumer"] -->|includes| public_header
```

The status selector returns ordinary policy state at zero and requests boot-aware status at one.
Read calls initialize the output pointer to NULL and allocate JSON on success.
Release the returned string with `boxlite_free_string`.

Replacement takes separate expected revision, fresh candidate revision, and complete policy JSON strings, borrowed for the blocking call.
Only a NULL boot pointer selects ordinary replacement.
A supplied boot token binds recovery to that boot and must be nonempty and valid.

For example, expected `rev-a`, candidate `rev-b`, and `{"mode":"disabled"}` preserve the same identity through NetworkHandle and its selected local or REST backend.
`Ok` with `out_applied=1` confirms application; `Ok` with `out_applied=0` reports a failed precondition.

Errors also initialize `out_applied` to zero and keep the existing error-code ABI.
Malformed UTF-8, invalid tokens, repeated/reserved candidates, invalid policy, and null required pointers are rejected before dispatch.
These are trusted-coordinator operations; the existing unconditional setters retain their signatures.

The C boundary tests call the actual exported functions through a REST runtime and inspect the resulting HTTP requests.
They free returned strings and check output initialization and rejection without dispatch.

### Go coordinator API

`Network.OutboundSnapshot` reads durable intent; `Network.OutboundStatus` reads the durable/live comparison and pending evidence.
`ReplaceOutboundSnapshot(ctx, expected, candidate)` preserves the coordinator's fresh candidate across the C ABI and selected Runtime backend.
Check both its error and `OutboundReplaceOutcome`: `OutboundPreconditionFailed` with a nil error is a rejected update, not application.

`OutboundPolicy` supplies explicit wire field names without changing the existing `OutboundNetworkSpec` structure or setter request shapes.

Default Go and Rust outbound status APIs expose policy state without an explicit `boot_id`.
Runner builds select the boot-aware bridge, and the private C crate enables it in Rust.
Public lifecycle metadata still includes the PID and start time, so local Rust clients can derive the identifier from those fields.

Revision strings are validated before C-string conversion, including embedded NUL, length, and ASCII-token checks.
Network calls retain a shared lifetime lock; Close takes the exclusive lock before freeing the C handle.
Policy updates remain serialized by Runtime's Box operation lock, while a concurrent status read through the same Go Network handle remains available.

As with the existing blocking setters, context cancellation is checked before entering the native call; it does not cancel an in-flight native update.

Go tests use the actual Go/C/Rust stack against controlled HTTP peers, including a held update with concurrent status read.
They cover precondition failure, malformed ACK, unsupported peers, and invalid or cancelled calls rejected before dispatch.

Durable-control tests use the real Runtime operation lock and SQLite database with controlled backend replies.
They cover lost ACKs, pending readback, late requests, competing writers, failed pending writes, fresh restoration identities, stale compensation, and restoration persistence failure.
These tests exercise the new revision protocol; the existing unversioned setter's compatibility behavior is covered separately.

### Runner control resources

Runner exposes policy GET, status GET, snapshot PUT, and recovery PUT under its existing bearer-authenticated Box network routes.
Reads use request-owned Runtime handles without starting a VM; replacements require a running Box.

The independent network handle retains its native ownership after the temporary Box wrapper closes.
Readback leaves borrowed lifecycle cache entries untouched.

Policy GET returns the policy body and persisted revision as a strong ETag.

Snapshot PUT requires one strong expected revision and one fresh candidate header before acquiring a Runtime handle.
A stale comparison returns 412; only the explicit `applied` outcome returns the matching policy and candidate ETag.

Recovery PUT also requires a valid boot header before acquiring a Runtime handle.
Runner status advertises the recovery capability and omits `boot_id` when no current boot is available.
The Cloud coordinator accepts the status and refuses a boot-bound write before dispatch when the identifier is absent.

Runner tests execute its production bearer and error middleware over HTTP.
Missing, malformed, and wrong credentials cannot reach control lookup.
A separate client test crosses the actual Go/C/Rust transport against a controlled Runtime peer, including stopped-Box reads and refused mutation.

#### Complete outbound preparation and reads

Runner's bearer-authenticated `POST /v1/boxes/{boxId}/network/outbound/complete/prepare-create` takes an outbound policy and an allocated `X-Boxlite-Outbound-Revision` header.
Runtime checks the selected backend and returns the normalized snapshot plus `deny_present` before provisioning a Box.
The field records whether the request explicitly supplied `deny_net`, including an empty list.

For example, revision `rev-b` with `EXAMPLE.com:0443` and `deny_net: []` prepares `example.com:443` at `rev-b` with `deny_present: true`.
A backend missing deny capability refuses that request even when the effective deny list is empty.

The local Runtime bridge can create or adopt a named Box using the prepared snapshot.
Before new creation it validates the snapshot and rechecks capability. Adoption requires the same committed revision, admission mode, and rules with no pending operation.

The complete snapshot and status GETs under `/network/outbound/complete` carry both lists and admission mode.
Snapshot GET returns a strong ETag for the durable revision. Status GET reports durable and live observations separately without starting the Box.

The production Runner server tests authorize and refuse requests to the complete outbound routes over loopback HTTP.
The Go SDK test crosses C and Rust against a shim that advertises no deny capability. On that backend, omission succeeds and explicit empty deny is refused during preparation and creation.

#### Complete create and cancellation on Runner

Cloud Box creation with a complete outbound policy supports inline secrets when Secret Server is disabled. When Secret Server is enabled, a request combining complete outbound and secrets is rejected before the secret transfer.

On the same bearer-authenticated resource, `POST /complete/create` carries the target incarnation, attempt ID, generation, prepared policy and Box configuration.
`POST /complete/cancel-create` carries the same attempt identity and prepared policy.
The prepared policy always carries an explicit `deny_present` boolean.

Runner holds the logical Box lock across both operations, using the same lock as legacy provisioning and checkpoint restore.
It synchronizes a target record independently of the native Box before provisioning. The record binds the generation to the exact prepared policy and contains no Box credentials.

Runtime rechecks the backend while creating the configured Box. Runner mounts volumes and starts the Box after that check succeeds.

Cancellation before provisioning persists a fence and returns `no_effect`. A definitive unsupported refusal from Runtime persists the same fence before returning HTTP 501.

The fence survives Runner restart and a refused attempt keeps its `unsupported` failure code.
Delayed create and repeated cancel return the original attempt's outcome without provisioning.
An incomplete capability response leaves the attempt pending.

After provisioning starts, Runner returns `installed` only for a running Box whose durable and live policy both match the prepared snapshot exactly.
An incomplete observation returns `pending` and leaves the journal in place. A different owner cannot claim the same generation.

Legacy create, legacy recovery, and archive or checkpoint transfer refuse a target owned by a complete create attempt.
The controlled shim test removes deny capability after preparation and checks that Runner creates neither a Box nor a volume probe.

The VM test verifies that create and cancel return the same live snapshot across Rust, C, and Go.

### CLI serve control resources

### Public Serve control

Read the saved outbound policy from `network.outbound` in Box details. Use the public outbound PUT to replace that policy. A response returns the policy body after application, without a policy ETag.

A public PUT rejects `If-Match` and internal candidate headers. Version-aware REST clients report unsupported when pointed at Serve. The same private protocol continues to serve Runner control.

A keyed PUT authorizes the caller and verifies the Box before looking up a replay. Serve records the reservation in its local SQLite file before dispatch.

The configured administrator and its authorized browser sessions share a replay scope. Permissive loopback uses a separate scope.

The same retained key and input replay a completed response. A mismatched request or an active dispatch returns 409. A dispatch with an unknown outcome returns 422 until its key expires.

Expiry is measured from reservation time and cannot replace a still-active generation. Only the generation that reserved a key can store its completion.

### Cloud-to-Runner control adapter

`RunnerOutboundControl` uses the dedicated snapshot and status resources through the assigned Runner's existing control endpoint and bearer credential.
It never retries a versioned operation through the unconditional policy route.

```mermaid
flowchart LR
    C[Cloud coordinator] -->|Expected revision and full candidate| A[RunnerOutboundControl]
    A -->|Authenticated snapshot PUT or status GET| R[Assigned Runner]
    R -->|Revision-aware SDK and FFI| T[Runtime]
    T -->|Snapshot or refusal| R
    R -->|HTTP response| A
    A -->|Verified result or classified failure| C
```

Only HTTP 200 with the exact strong candidate ETag and complete matching policy acknowledges replacement.
HTTP 412 is a distinct precondition outcome; bare 404, 405, or 501 reports unsupported control.

Status requires `revision-v1`, valid complete snapshots, and an explicit application phase.
Runtime confirmation requires matching persisted and observed snapshots, a confirmed observation, and no pending revision or observation error.

For example, a live `rev-b` with unfinished Runtime persistence remains pending or uncertain, even when its policy matches.
This adapter validates Runtime completion; the Cloud coordinator must additionally compare its own durable state.

Every HTTP call has a ten-second deadline including response-body consumption and a 64 KiB response limit.
Redirects are rejected, and public errors omit endpoint credentials and upstream diagnostics.

`make test:apps:api TEST_FILES=runner-adapter/outbound-control.spec` exercises actual loopback HTTP, including stalled bodies and invalid acknowledgements.
The fixture models a Runner control peer; it does not boot a guest VM.

### Cloud durable intent

`OutboundPolicyStore` keeps private control metadata in the Box's nullable `outboundControl` JSONB column.
Apply pre-deploy migration `AddOutboundControl1794888000000` before deploying callers; older records use revision `initial`.
Ordinary entity reads omit the column.

The pending record contains the expected Runtime revision, full candidate policy and revision, and assigned Runner identity.
Policy and persisted revision change together when finalization clears pending.

`OutboundPolicyCoordinator` reserves pending in one transaction before dispatch.
A second transaction reacquires the same organization-scoped Box row lock and verifies that reservation and Runner still own the attempt.
It holds the lock through matching acknowledgement or confirmed Runtime readback and final persistence.

Five seconds bounds database lock acquisition; each Runner request independently has the adapter's ten-second deadline.
The assigned Runner lookup uses the connection holding the Box row lock.

If PostgreSQL ends an idle transaction, Cloud discards the connection and reports a temporary database failure.
During COMMIT, Cloud treats this as an unknown result and verifies it through a fresh primary transaction.

An ambiguous result retains pending evidence. A conclusive refusal of a first dispatch can retire that candidate if readback identifies a different active revision and contains no evidence of the candidate. An unavailable live observation or a refusal during recovery leaves that attempt for reconciliation.

Ordinary reservations are capped at 16. When all ordinary slots are in use, the current acknowledged attempt can reserve one restoration as the seventeenth entry if `BOXLITE_OUTBOUND_RESTORATION_OVERFLOW=true` is set for the API.

Deploy compatible readers to every API replica before enabling this setting. While it is unset, failed publication at capacity keeps the acknowledged candidate in its existing slot for recovery. Disable new overflow writes and settle existing version 2 records with a compatible reader before rolling back to an older API.

See the [application and recovery timing](#application-and-recovery-timing) for dispatch, confirmation and compensation under the row lock.

`OutboundCommitUnknown` distinguishes an unacknowledged commit from an error inside the transaction callback.
Recovery reads through a new primary transaction before deciding whether restoration is allowed.
A matching durable candidate settles the operation. If publication failed, the same Runner must confirm the acknowledged candidate in both its live and persisted snapshots before Cloud reserves restoration. A boot-aware restoration uses the same Runtime boot as its original dispatch.

PostgreSQL sends command completion after execution. TypeORM marks a transaction inactive after it receives the commit response. [PostgreSQL protocol](https://www.postgresql.org/docs/18/protocol-flow.html#PROTOCOL-FLOW-SIMPLE-QUERY) · [TypeORM QueryRunner](https://github.com/typeorm/typeorm/blob/0.3.31/src/driver/postgres/PostgresQueryRunner.ts#L180-L195)

Proven failed persistence may reserve the previous policy with a fresh revision and apply it conditionally against the acknowledged candidate. A conclusive refusal with confirmed readback can retire the restoration reservation while preserving the original candidate. Ambiguous refusal retains both.

After a confirmed restoration and a lost publication response, reread the primary under the Box row lock. Committed restoration returns the original update error. If publication is uncertain, preserve the recovery state so a later update can settle the exact confirmed restoration without dispatching it again.

Box details shows the last committed Cloud policy. During replacement, the coordinator compares Runtime persistence and live backend state before it finalizes a pending candidate.

A later whole-policy replacement can fence unresolved older requests through a fresh internal compare-and-swap.

Cloud retains earlier reservations under the Box row lock. An earlier winner must match both Runner snapshots exactly and have no remaining successor that can apply against its revision. At capacity, Cloud reconciles through that readback, or returns 409 with the unresolved reservations intact.

Migration completion records the target Runner beside the existing reservations. A Box with no control record starts at revision `initial`. While the imported Box is stopped, Box details continues to show the last committed Cloud policy.

After the target starts, the first whole-policy replacement can settle a recognized imported policy at a fresh revision before applying the requested policy. A handoff with all 16 source reservations occupied can reserve one target attempt while retaining the source evidence. Exact target confirmation retires those reservations.

If the target acknowledges import adoption and Cloud publication fails, primary readback determines whether the new revision committed. A failed publication keeps the adopted target policy active and preserves its reservation. A direct replacement during handoff can compensate only to the exact confirmed policy that preceded its dispatch on the target Runner.

Runners that advertise `revision-recovery-v1` report the boot identity for the observed policy. Recovery binds the candidate to that boot and its original expected live revision. A restart may restore the same policy revision, but the old boot's request is refused by Runtime.

```mermaid
sequenceDiagram
    participant M as Migration receiver
    participant DB as Cloud Box row
    participant C as Cloud coordinator
    participant R as Target Runner and Runtime
    M->>DB: Commit target Runner and handoff marker together
    Note over DB: Keep source reservations until target confirmation
    R->>R: Start imported Box with a new boot identity
    C->>R: Read effective policy, revision and boot identity
    C->>DB: Reserve target candidate against observed revision
    C->>R: Recover candidate for the observed boot
    alt The boot still matches the reservation
        R-->>C: Confirm exact live and persistent policy
        C->>DB: Commit target revision and retire source reservations
    else Target restarted again before dispatch
        R-->>C: Refuse the stale boot before applying policy
        Note over C,DB: Retain evidence for reconciliation
    end
```

When a Box returns to a former Runner with 17 reservations, the next replacement recovers in this order.

| Step | Check or state change |
| --- | --- |
| Read target | Read the live and persisted policy, revision, and boot from the authenticated target. Both policy views must confirm the same snapshot. |
| Fence dispatch | An attempt from another Runner or an identified prior boot cannot apply on the current boot. A current or unknown boot on this Runner cannot authorize slot reuse. |
| Reuse the slot | Under the Box row lock, verify the imported policy against retained evidence and replace only the overflow reservation. Bind the new candidate to the current boot and observed revision. |
| Confirm the import | Apply the imported policy at a fresh revision and confirm that exact result before clearing the other reservations. |
| Recover publication | Read the primary after a lost COMMIT response. Preserve the target policy and adoption reservation if the publication failed. |
| Apply the request | Reserve and apply the requested policy against the newly confirmed revision, then commit after confirmation. |

An older `revision-v1` Runner can still apply a replacement against settled state. A recovery that requires an unresolved live revision on such a Runner returns a conflict. Upgrade the Runner pool before enabling Cloud writers that need recovery, and settle retained work before downgrading.

Run `make test:apps:api TEST_FILES=outbound-policy.store.integration` with loopback `DB_HOST`, `DB_PORT`, `DB_USERNAME`, and `DB_DATABASE`.
The suite owns a temporary schema and a PostgreSQL frame proxy that disconnects before forwarding COMMIT or before forwarding its server completion.

It exercises the migration completion receiver with real transactions and a controlled Runner peer. Set `REDIS_HOST` and `REDIS_PORT` to exercise lost hosted replies and fresh keys through the Cloud controller and durable coordinator.

Run `make test:integration:runner FILTER=TestIntegrationOutboundRecoveryAfterReturnMove` to exercise native export, import, and start across two local Runner runtimes. Both boots share the imported policy at revision `initial`, so the stale writer can only be rejected by the boot check.

A real PostgreSQL trigger rejects final publication after the Runner ACK to exercise restoration and failed-restoration intent.
Socket loss and pending/uncertain readback checks distinguish matching revisions from completed application.

#### Cloud policy reads

Apply pre-deploy migration `AddCompleteOutboundControl1795096800000` before deploying complete-policy readers.
The nullable `completeOutboundControl` column carries committed and pending complete policy separately from the legacy projection.
Downgrade locks the Box table and refuses while any complete record remains, including a protected policy with empty lists.

The organization-scoped `GET /v1/{org}/boxes/{boxId}/network/outbound` returns the committed snapshot with its revision in the body.
A pending replacement returns the committed predecessor. A pending first create returns `409 outbound_pending`.

An ordinary Box returns `policy_type: legacy`, its legacy revision, and an empty deny list. During promotion or restoration, the committed type stays legacy until a complete policy commits. Write ownership protects the Box as soon as the complete coordinator reserves an operation.

The companion `GET /network/outbound/status` reports pending intent without sending a Runner request.
Without pending intent, Cloud compares the exact policy and revision from its primary with the Runner's durable and live observations.

An unavailable Runner or a disagreement yields `uncertain`. A reservation or change in owner or snapshot during readback invalidates that observation. Both Cloud reads are private and non-cacheable.

REST Box detail, list, create, start, and stop responses read network metadata from the primary for the authorized organization.
For protected Boxes the default response omits `network`. Requests with `X-BoxLite-Source: dashboard` still receive the inbound setting and show outbound as unavailable.

The Box response varies by that header and is private and non-cacheable. When the primary cannot supply the projection, the response omits network metadata.

For a protected Box response, a keyed create, start, or stop retry must request the same variant. Replayed responses preserve cache directives, the `Vary` header, and any explicit policy ETag when the original replica recorded them.

The original request identity and stored response headers remain compatible during rollout. Cache directives and the protected variant are stored separately as optional response metadata.

#### Cloud V0 dispatch and recovery

Nested outbound create selects the complete path when `deny_net` is present or the allowlist has more than ten rules.
An allow rule with a port, or an address or CIDR written in IPv6 notation, also selects complete creation.

A Runner with a deployed public IPv6 subnet and a verified route on its
interface uses `extended_dual_stack`. Gvproxy confines native egress sockets to
that interface and source, and verifies Guest link confirmation on adoption.
The deployment-scoped checks follow the
[Guest IPv6 deployment design](https://github.com/boxlite-ai/boxlite/issues/3032).

Other supported complete requests use `extended_ipv4`.
Native IPv6 rules require `extended_dual_stack`.

The deprecated flat form still uses the legacy rules and limit.
Legacy creation trims surrounding whitespace in allow rules before storage.
Complete creation bypasses the warm pool and asks the selected Runner to prepare the policy before reserving a Box.

The Rust REST SDK checks the server's complete-policy capability before sending nested create options. It reads the committed snapshot after creation and compares it with the requested policy.

Cloud verifies the placed Runner on the primary before sending the preparation request.
Reservation requires the same Runner lease, endpoint, and credential used for preparation.

Cloud rejects wildcard numeric hosts and malformed dotted IPv4 rules on complete creation and replacement before contacting a Runner.

Reservation takes shared locks on the assigned Runner and its enrollment. It verifies the lease is unexpired and the Runner is ready and schedulable before inserting the Box and its attempt.
A definitive preparation refusal returns HTTP 501 before a Box row is inserted.

```mermaid
sequenceDiagram
    participant C as Cloud API
    participant P as PostgreSQL primary
    participant R as Runner
    C->>P: Verify readiness and the placed Runner's lease
    C->>R: Prepare policy under the verified binding
    R-->>C: Canonical policy receipt
    alt V0
        C->>P: Recheck binding and commit Box intent
        C->>R: Dispatch create or reconcile the same intent
        R-->>C: Exact installation or no-effect receipt
    else V2
        C->>P: Recheck binding and commit Box and job
        R->>C: Claim with current lease
        C->>P: Record claim
        C-->>R: Deliver the claimed job
        R->>C: Submit terminal receipt
        C->>P: Commit receipt
        opt Cloud restarts before publication
            C->>P: Read committed receipt for the same attempt
        end
    end
    C->>P: Publish the matching Box result
```

The Box-created event dispatches a committed V0 reservation through Runner's complete create route.
Cloud checks the response against the stored incarnation, attempt ID, generation and prepared policy, including deny presence.
Legacy lifecycle dispatch skips unresolved complete creates.

Startup and the periodic recovery job page the primary database for V0 reservations using `idx_box_pending_complete_v0_create`.
Recovery gives the initial dispatcher 30 seconds from the Box's creation timestamp, then calls the cancellation route for that exact attempt.
A lost or ambiguous response leaves the reservation pending for a later pass.

Cloud holds the Box row lock when consuming an exact installation or no-effect receipt. It verifies that the assigned Runner and full reservation still match.

An installation commits the snapshot and publishes STARTED. A no-effect receipt closes the reservation and records a terminal failure.

#### Cloud V2 delivery and recovery

The [hosted create sequence](#cloud-v0-dispatch-and-recovery) shows how a protected claim follows reservation.

V2 reserves the Box and its complete-create job in one primary transaction. The reservation and job share the same Box incarnation, Runner, attempt, job ID and claim ID.

Private claim and receipt routes require the current Runner bearer and its release-bound `BOXLITE_COMPLETE_OUTBOUND_LEASE_TOKEN`. The primary enrollment stores the token hash.

The ordinary queue excludes complete jobs from polling, startup replay, status writes and expiry.
The V2 executor handles claims. Direct create refuses V2 claim IDs, and recovery uses the V0 cancellation endpoint.

A claim can be delivered once. After ten minutes it enters reconciliation while its job remains `IN_PROGRESS`.

The reconciler asks the assigned Runner to settle that exact claim under the target lock. Incomplete or mismatched evidence keeps the Box pending.

The protected queue polls independently of the ordinary queue, waiting one second when empty.
Lease rotation can close an undelivered job under the claim lock. A delivered claim keeps its lease until terminal evidence is committed.

The primary commits terminal evidence before Box publication. STARTED reports and periodic recovery prompt readback, including after a restart.

Only the matching reservation can commit the installed snapshot or close with no effect.
The recovery scan uses the partial index `idx_box_pending_complete_v2_create` on Boxes with outstanding V2 reservations.

With loopback PostgreSQL, run `make test:apps:api TEST_FILES=complete-create-job.integration` to verify queue isolation, credentials, claim expiry and receipt recovery.
Protected creates require an eligible, enrolled Runner. Dispatch for existing work uses the lease bound to the original reservation.

#### Checkpoints and drain migration

Capture locks the stopped source and binds its committed policy to the disk.
Restore creates a new Box in the checkpoint region after qualifying a Runner.
The [coordination schema](platform/schema.md#protected-checkpoint-coordination) records the lease and cleanup hold.

```mermaid
sequenceDiagram
    participant A as Cloud API
    participant R as Enrolled Runner
    participant N as Runtime
    participant S as Archive storage
    A->>A: Reserve stopped source and policy
    R->>A: Claim and authorize export under artifact lock
    R->>N: Verify source policy and export v9 archive
    R-->>A: Report committed archive identity
    R->>A: Claim and authorize upload
    R->>S: Upload archive
    R-->>A: Confirm upload for ready checkpoint
    A->>R: Prepare target revision and required forwarding
    A->>A: Reserve the qualified target
    R->>A: Claim and authorize restore under target lock
    R->>S: Download the recorded archive
    R->>N: Import and verify persisted target policy
    R-->>A: Confirm stopped target and exact revision
    A->>A: Commit policy and release target to startup
    opt Failure or lease expiry
        A->>A: Mark job terminal and retain cleanup hold
        R->>R: Fence writers under the same lock and dispose of output
        R-->>A: Acknowledge cleanup
    end
```

Drain migration checks legacy policy under the source lock and validates the legacy archive before acknowledging an existing target.

#### Hosted replacement and rebuild

Send `PUT /api/v1/{org}/boxes/{boxId}/network/outbound` with
`{"policy_version":2,"mode":"enabled","allow_net":["example.com:443"],"deny_net":[]}`
to replace the complete policy. The route requires Box write access and a running Box. Cloud rejects `If-Match` and internal candidate headers before reserving or replaying a write.

The Rust REST SDK reads the typed Cloud snapshot before a versioned write. It preserves omitted, explicitly empty, and populated `deny_net` values in the request.

While an intent or finalization owns the Box, another versioned write returns
`409 outbound_replace_busy` before reservation. The same idempotency key can retry
after ownership clears. Uncertain dispatch or commit fences that key.

```mermaid
sequenceDiagram
    participant A as Cloud API
    participant P as PostgreSQL primary
    participant R as Runner and Runtime
    A->>R: Prepare canonical candidate and check capabilities
    A->>P: Commit predecessor, candidate, owner and generation
    A->>R: Apply that attempt
    R->>R: Journal before dispatch, then persist exact live candidate
    R-->>A: Applied receipt
    A->>P: Publish candidate and record finalization
    A->>R: Finalize the committed snapshot
    R->>R: Retire compensation and preserve the generation floor
```

An omitted `deny_net` and an explicit empty array remain distinct when Runtime replays an
owned apply. The Runtime checks confirmed live policy before publishing an applied receipt,
and stores the exact predecessor alongside the attempt until finalization.

If the API loses a PostgreSQL commit reply, it rereads the primary. A committed candidate
can be finalized, while a retained intent uses its bound cancellation or installation receipt.

When installation won and Cloud did not publish it, Cloud reserves a fresh restoration revision
and Runtime restores the predecessor. Recovery retries the same restoration after an interrupted reply.

V0 recovery checks the durable policy under the Runner target lock and also checks live policy
when the predecessor is running. An exact match can rebuild under the same logical name,
seed the saved policy revision, and return a durable receipt for the resulting native Box.

The rebuild journal makes retry of the same request reuse that Box. The Runtime's generation
floor belongs to the logical name and survives replacement of the native Box ID.

Runtime verifies and pins a private copy of the V0 rebuild backend before Runner can remove the
predecessor. The replacement uses that copy for creation and boot, including after a Runner restart.

Legacy checkpoint recovery keeps the published Box ID as the replacement identity even when its
native name changes. After a complete policy is installed, checkpoint recovery refuses that Box
before downloading or importing another archive.

#### Runner eligibility and rollout

```mermaid
sequenceDiagram
    participant D as Deploy workflow
    participant P as Primary Runner enrollment
    participant A as API
    participant R as Runner
    A->>P: Run startup migrations
    D->>A: Use the normal API rollout
    D->>A: Fence affected Runner slots before the GCP assignment write
    D->>A: Record each slot's compliant assignment revision
    R->>A: Report verified local artifacts and readiness
    A->>R: Verify the running executable and embedded shim
    A->>P: Record this Runner's lease
    A->>P: Lock and verify the selected Runner and lease
    A->>R: Submit work under that lease
```

Hosted placement selects ready Runners with a current, verified enrollment. The API locks the Runner and enrollment before the Box or job and checks for lease changes at reservation. Owned work can still settle while its Runner is draining.

One Runner can accept work while other slots are still qualifying. With zero eligible Runners, a complete operation returns temporary unavailability. Private and public API routes apply the same placement rule.

The release workflow must use the existing API login and deployment identity. Runner startup and compatible upgrades must use the same verified binary and lease, including after reboot. Release acceptance covers initial registration of extra Runners and rollback to the last verified compatible artifact.

GCP Apply and `runner:update` fence all affected slots in the batch before changing its OS Config assignment. The fence excludes other assignment writers until the deployer records a compliant report for that instance and revision. The deployer waits for owned work and cleanup before writing the assignment.

The API stores the expected installation on the Runner row. A current health report can complete qualification after CI has recorded the assignment result, including when the Runner becomes healthy later. The API measures the running executable and embedded shim over the private Runner endpoint and clears only the matching fence.

The deploy engine records the rollout ID before it fences any Runner, so retrying the same Apply can continue draining and verifying the assignment. After an interrupted `runner:update` process exits, repeat the same command with its logged `--resume-fence` value. A resumed update reads the current assignment for a settled batch and leaves its revision in place.

API startup and the migration CLI use the same exclusive PostgreSQL session advisory lock.
Apply and revert check for superseded admission schema and journal entries before DDL when their migration set includes `1795096806000`.

Restore a superseded migration baseline with its matching release. An incompatible downgrade requires drained writers and exclusive checks for protected policy, generation floors, unfinished jobs, and current leases.

### Public Cloud control resources

Policy GET returns a typed snapshot with allow and deny lists, revision, and forwarding admission.
The legacy SDK reader accepts the revision in a typed Cloud snapshot when its policy type is `legacy`. It reads a strong ETag for a flat standalone policy response.

An unversioned PUT keeps the legacy mode and allowlist response for legacy Boxes.
For a protected Box, Cloud returns HTTP 409 with `complete_policy_required` before requesting legacy Runner status.
Numeric `policy_version: 2` selects complete replacement and returns the committed snapshot.

The PUT waits for the bounded Redis invalidation attempt before returning. An earlier candidate confirmed during reconciliation also invalidates the cache if a later replacement fails.

```mermaid
sequenceDiagram
    participant U as Caller
    participant A as Cloud API
    participant P as PostgreSQL
    participant C as Redis
    A->>P: Commit the confirmed policy
    P-->>A: COMMIT acknowledged
    Note over A,P: Release the database connection
    A->>C: Invalidate the Box lookup cache
    Note over A,C: Wait for deletion or the Redis deadline
    A-->>U: Return the confirmed policy
```

The preliminary Runner status read runs before taking the Box write lock. Cloud checks the assigned Runner, saved policy and complete reservation record under the lock. Settlement or pruning of unresolved work requires a fresh, bounded Runner readback.

If a COMMIT acknowledgement is lost, Cloud checks the primary database through a fresh transaction before authorizing restoration. When the transaction attempted to publish a confirmed policy, Cloud invalidates the lookup cache after releasing the original connection and again after rechecking the primary. A lookup already in progress can refill the previous value until its cache entry expires.

`PUT /v1/boxes/{id}/network/outbound` replaces the entire policy and returns the confirmed policy body without a policy ETag. Cloud rejects `If-Match` and caller-supplied internal candidate headers on this operation.

When two callers read `[a.example]`, a successful replacement with `[a.example, c.example]` after a successful replacement with `[a.example, b.example]` leaves `[a.example, c.example]`. Internal revision checks fence delayed Runner writes against the observed runtime snapshot.

For a disabled legacy Box, Cloud reads the effective policy as disabled with an empty `allow_net`, even if the stored row has old rules. New writes reject a nonempty list in disabled mode.

The outbound PUT idempotency fingerprint includes its policy body. A matching retained response replays the body with no new application. A retained key with different input or a different fingerprint version returns 409.

Replay records expire 24 hours after reservation. A retained unknown outcome returns `422 idempotency_outcome_unknown`; after expiry the same key starts a new replacement. To deliberately converge on a desired policy, submit a new PUT with a fresh key and use that write's result.

```mermaid
sequenceDiagram
    participant U as Caller
    participant A as Cloud API
    participant R as Runner
    U->>A: PUT policy A with key K
    A->>R: Apply policy A
    R-->>A: Application completes
    Note over U,A: Reply is lost and outcome is recorded as unknown
    U->>A: Retry policy A with retained K
    A-->>U: Return 422
    U->>A: PUT policy B with a fresh key
    A->>R: Confirm and replace with policy B
    Note over A: Replay record K expires
    U->>A: PUT policy A with expired K
    A->>R: Process a new replacement with policy A
```

Reads require organization membership; writes also require the existing Box write permission.
MCP access to outbound replacement requires an API key under its OAuth default-deny policy.

The HTTP authorization suite runs actual API-key and signed-JWT strategies and organization guards with controlled credential, membership, Redis, and Box storage.
It checks canonical, organization-prefixed, and legacy paths; it does not boot the production Cloud application or guest VMs.

At the handoff limit of 17 reservations, a verified import can reuse the overflow slot, including a slot previously held by a restoration on the source Runner. After reboot, the coordinator requires exact agreement between the imported policy, live state, and Runtime persistence.

The replacement uses the observed revision as its expected value, including a revision assigned during Runtime compensation. Inconclusive readback leaves the reservation history intact.

When a Box returns to a former Runner, reservations for a verified earlier boot can still identify the imported policy. The coordinator keeps their evidence and reuses the overflow slot only if every prior dispatch is fenced. A reservation for the current Runner with a current or unknown boot identity blocks slot reuse.

### Runtime readback and coordinator recovery

`NetworkHandle::outbound_status` compares a durable snapshot with the backend's observed snapshot and installation phase.
It reports `persisted`, optional `observed`, overall `application_state`, optional `pending_revision`, and optional `observation_error` outside user policy JSON.
The durable policy, revision, pending attempts, and VM identity come from one SQLite row version.
Neither this status call nor `outbound_snapshot` acquires the mutating Box operation lock, so reads remain available during a pending update.
Both calls leave pending records and policy unchanged.

Both calls read committed state through a separate SQLite connection. Status discards a backend reply when its VM run changed or the watcher observed its exit, including before the stop state commits.

Complete status also checks the watched VM run and the durable policy after receiving the backend reply. If the saved policy or pending attempt changed during observation, return the current durable state without confirming the stale reply.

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

Legacy SDK writes report a payload over the write limit as invalid. A payload that fits and contains more than ten rules requires the complete policy interface.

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

#### Complete policy in the local Runtime

Use `BoxliteRuntime::create_with_outbound_policy` or `get_or_create_with_outbound_policy` to configure a complete local IPv4 policy without changing existing `BoxOptions` literals. An explicit complete policy selects extended forwarding even when both rule lists are empty. A Box created through `NetworkSpec` uses legacy forwarding.

For example, a complete policy with `mode: enabled`, an empty `allow_net`, and `deny_net: ["192.0.2.0/24:443"]` denies that prefix only on port 443. The Runtime validates the rules and checks the selected shim's capabilities before creating a row. The versioned launch sends the committed policy, revision, admission mode, and the union of capabilities required by any unresolved attempt.

`NetworkHandle::update_outbound_policy` and `replace_outbound_policy` evolve the complete policy under the Box operation lock. `complete_outbound_snapshot` reads durable policy and `complete_outbound_status` compares it with backend observation. An explicit `deny_net: []` requires deny capability for the request and clears user denies without erasing the installed admission mode.

Complete replacements, clones, and exports acquire disk admission before the operation lock. This keeps the copy's policy eligibility valid through publication.

```mermaid
sequenceDiagram
    participant E as Export
    participant W as Archive writer
    participant P as Complete policy replacement
    E->>E: Acquire disk admission and read copy options
    E->>W: Start archive write with disk admission
    Note over E,W: Caller cancels, writer retains disk admission
    P->>P: Wait for disk admission
    W->>W: Finish archive write and release admission
    P->>P: Acquire disk admission, then the operation lock
```

The versioned request uses canonical deny rules and preserves whether the caller supplied the field. Its body budget includes framing for an existing policy accepted by the 64 KiB legacy endpoint. Recovery preserves that policy's original allow strings and historical rule count.

An unresolved attempt survives restart as uncertainty. The shim installs the committed snapshot only, and a read never replays the attempt. The Runtime records restoration with its fresh revision before dispatch so a later mutation can confirm the exact restored identity if publication was interrupted.

If storing an applied candidate fails, the local Runtime reports failures to record or commit restoration as database errors. The diagnostic includes both write failures and identifies the recovery step. A missing Box still returns `NotFound`.

If recording restoration fails, status shows the committed predecessor and the pending candidate, with the applied candidate visible in the live observation. If committing a confirmed restoration fails, the pending and live revisions instead identify the restoration. Both outcomes remain uncertain until reconciliation.

```mermaid
sequenceDiagram
    participant R as Runtime
    participant D as SQLite
    participant G as gvproxy
    R->>D: Reserve the candidate and preserve earlier evidence
    R->>G: Apply by revision
    G-->>R: Confirm the complete candidate
    alt Durable publication succeeds
        R->>D: Publish policy and revision
    else Durable publication fails
        R->>D: Record restoration with a fresh revision
        R->>G: Restore the predecessor by revision
        G-->>R: Confirm the restoration
        Note over R,D: If publication is interrupted, retain both attempts
    end
```

Legacy policy interfaces return `Unsupported` for protected snapshots. General Box metadata uses one durable row for the outbound policy and its visibility, even when the Box handle is cached. Metadata omits the network view when it cannot express the policy.

Box listings use one database snapshot for all entries.

`NetworkHandle::published_ports` and Go `Network.PublishedPorts` report the independent lifecycle-verified bindings. A port lookup does not start a VM or repair listeners.

Runtime records with protected policy require a compatible Runtime. A rollback needs a legacy-compatible store with no unresolved extended requirements. Clone, export, and import refuse policy they cannot represent before provisioning or writing the resulting archive.

#### Legacy revision bootstrap

New and restarted VMs receive the persisted revision alongside their persisted policy.
Records without control metadata use `initial`.

Startup seeds the backend with the committed policy and revision. The Runtime keeps an unresolved candidate for reconciliation and preserves a surviving backend's live identity on reattach.

The stdin launch message carries the legacy revision in a private field. The shim passes the revision to gvproxy through private JSON.
`InstanceSpec`, `NetworkBackendSpec`, `GvproxyConfig`, and `BoxState` keep their public fields.

The explicit revision constructor restores a coordinator-owned identity. The shim validates an optional token before startup and uses the legacy launch contract when metadata is absent.

The shared `bootstrap-v1.json` example passes through the production launch encoder, shim parser, and gvproxy JSON encoder.
Real-library tests create gvproxy with a restored revision, verify live readback and conditional replacement, reject a stale replacement, and repeat after backend restart.
These checks exercise the Rust/Go control boundary without requiring a guest VM.

Run the bootstrap checks with real dependencies, because stub mode cannot link the shim or gvproxy FFI:

```sh
make test:unit:rust FILTER=outbound_bootstrap RUST_UNIT_CORE_ARGS='-p boxlite-shim --bin boxlite-shim'
make test:unit:rust FILTER=outbound_bootstrap RUST_UNIT_CORE_ARGS='-p boxlite --all-features --lib'
```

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
                else Failed publication with matching Runner and confirmed predecessor
                    C->>R: Confirm the acknowledged candidate in both snapshots
                    C->>D: Commit fresh restoration intent and retain predecessor evidence
                    C->>D: Reacquire row lock and verify restoration and Runner
                    Note over C,D: Retain the lock through restore, readback, and persistence
                    C->>R: Restore using the acknowledged revision and boot when supported
                    R->>T: Apply restoration through Runtime control
                    T->>S: Compare and apply restoration
                    C->>D: Finalize after exact restoration confirmation
                    opt Publication response is lost
                        C->>D: Read the primary before settling the restoration
                        Note over C,D: Preserve pending intent if publication remains uncertain
                    end
                else Ownership, predecessor, or candidate proof is missing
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
