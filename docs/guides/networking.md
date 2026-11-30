## TL;DR

Create boxes with a network policy, then replace either direction through `box.network` or the CLI.

## Details

### Complete outbound policy

Opt in to complete outbound policy to use deny lists, port-specific rules, or up to 64 rules per list. Host protection and inbound settings continue to apply. The policy file accepts `mode`, `allow_net`, and `deny_net`.

Complete policy normalizes IPv4-mapped addresses and CIDRs to IPv4. Cloud creation selects extended admission for this rule syntax.

```json
{"mode":"enabled","allow_net":["api.example.com:443"],"deny_net":["blocked.example.com"]}
```

Save the JSON as `policy.json` and use it on create, run, or replacement.

```bash
boxlite create --outbound-policy policy.json --name worker alpine:latest
boxlite start worker
boxlite inspect --outbound-policy worker
boxlite network replace-outbound worker --policy policy.json --expected-revision REVISION
```

Use `--outbound-policy` independently of `--network` and `--allow-net`. Replace rejects omitted deny rules when denies may still be active. Use `"deny_net": []` to clear them explicitly on a capable runtime.

The Cloud SDK reads the revision from `GET /network/outbound` on the Box resource. It checks an explicit `--expected-revision` against that read before sending a version-2 PUT to the same resource. A successful Cloud PUT can replace a concurrent commit whether the caller supplies an expected revision or omits it.

In this example, the SDK passes the check for `r1` and replaces a policy that committed in the meantime.

```mermaid
sequenceDiagram
    participant SDK
    participant Cloud
    participant Writer as Concurrent writer
    SDK->>Cloud: Read committed policy
    Cloud-->>SDK: Committed revision r1
    Note over SDK: Compare expected revision with r1
    Writer->>Cloud: Replace policy and commit r2
    SDK->>Cloud: Send version-2 replacement
    Cloud-->>SDK: Committed revision r3
```

Native replacement checks the revision atomically, using the current revision when the caller omits it.

Cloud status reads use `GET /network/outbound/status`. The SDK requires a typed policy response from the policy GET before it sends version 2.

| SDK | Create | Replace and read |
| --- | --- | --- |
| Rust | `create_with_complete_outbound_policy` | `replace_verified_outbound_policy`, `outbound_policy_status` |
| Python | `create_with_outbound_policy` | `replace_outbound_policy`, `outbound_policy_status` |
| Node | `createWithOutboundPolicy` | `replaceOutboundPolicy`, `outboundPolicyStatus` |
| Go | `CreateWithOutboundPolicy` | `ReplaceOutboundPolicy`, `OutboundPolicyStatus` |
| C | `boxlite_create_box_with_outbound_policy` | `boxlite_network_replace_outbound_policy`, `boxlite_network_outbound_policy_status` |

Python accepts a policy dictionary in both its async and sync APIs. Node uses `allowNet` and `denyNet`, and Go uses nil and non-nil slices for omission and presence. Use an empty non-nil slice for an explicit clear.

Cloud creation requires a current capability advertisement and verifies the committed policy by Box ID after success. A create error with a known Box ID lets you inspect that Box. An uncertain outcome calls for inspection before any further write.

Rust, Python and Go expose effect, HTTP status, code and Box ID on complete request errors. Node reads those fields with `outboundPolicyFailure(error)`. C uses the `OutboundPolicy` error code and a JSON message with the same fields.

Replacement reports a committed snapshot and a separate status read. `application_verified` is true only when the confirmed live snapshot matches that write's full identity. A newer confirmed revision describes current state and leaves the earlier write unverified.

Complete control supports the usual start, stop, restart, inspection and removal operations. A direct local SDK clone inherits the source's committed rules and forwarding mode. Local export saves them in a v9 `.boxlite` archive for a compatible SDK or local `boxlite import`.

The destination stores the policy before first start and uses its own policy revision. Archives that require Guest IPv6 need a destination with Guest IPv6 enabled and a compatible backend. HTTP clone and archive endpoints and drain migration accept legacy outbound policy.

A Cloud disk checkpoint on a qualified Runner captures the latest committed complete policy with the stopped Box. Creating a new Box from that checkpoint installs the captured policy before startup, including after the original Box is deleted. A pending policy transition or incompatible Runner prevents the checkpoint operation.

### Updating a running box with legacy policy

Each `update_*` method replaces one complete direction; it never patches. The other direction is unchanged.
Enabled outbound with an empty allowlist removes Box-level restrictions.
Host protection, including the [Cloud platform destination filtering](../concepts/networking.md#cloud-platform-destination-filtering), still applies.
Disabled stops network traffic and clears the Box allowlist.

Omitted outbound rules use the default empty list. Each update takes only the supplied rules.
An inbound allowlist is unsupported.

```python
await box.network.update_inbound(boxlite.InboundNetworkSpec(mode="enabled"))
await box.network.update_outbound(
    boxlite.OutboundNetworkSpec(mode="enabled", allow_net=["*.example.com"])
)
await box.network.update_outbound(boxlite.OutboundNetworkSpec(mode="enabled"))  # default empty list
```

Python's synchronous API uses the same methods without `await`. Node uses
`box.network.updateInbound(spec)` and `updateOutbound(spec)`, with `allowNet`.
Rust uses `box.network().update_outbound(OutboundNetworkConfig { ... }).await`.

| SDK | Inbound parameter | Outbound parameter | Empty outbound list |
| --- | --- | --- | --- |
| Python | `InboundNetworkSpec` | `OutboundNetworkSpec` | Omit `allow_net` or pass `[]` |
| Node | `InboundNetworkSpec` | `OutboundNetworkSpec` | Omit `allowNet` or pass `[]` |
| Rust | `InboundNetworkConfig` | `OutboundNetworkConfig` | `allow_net: vec![]` |
| Go | `InboundNetworkSpec` | `OutboundNetworkSpec` | `AllowNet: nil` or `[]string{}` |
| C/REST | JSON direction object | JSON direction object | Omit `allow_net` or pass `[]` |

Rust keeps `allow_net: Vec<String>` in `OutboundNetworkConfig`.
To re-enable with restrictions, supply the complete desired list again:

```rust
box_handle.network().update_outbound(OutboundNetworkConfig {
    mode: NetworkMode::Enabled,
    allow_net: vec!["example.com".into()],
}).await?;
```

```go
network, err := box.Network()
if err != nil { return err }
defer network.Close()
err = network.UpdateOutbound(ctx, boxlite.OutboundNetworkSpec{
    Mode: boxlite.NetworkModeEnabled, AllowNet: []string{"example.com"},
})
```

The C SDK exposes blocking `boxlite_network_update_inbound` and
`boxlite_network_update_outbound` on `CBoxNetworkHandle`. Pass a JSON direction
object such as `{"mode":"enabled","allow_net":["example.com"]}`.

```bash
boxlite network inbound mybox enabled
boxlite network outbound mybox enabled --allow-net '*.example.com' --allow-net 10.0.0.0/8
boxlite network outbound mybox enabled  # clears the Box allowlist
boxlite network outbound mybox disabled
boxlite inspect mybox
```

| Contract | Behavior |
| --- | --- |
| Replacement | No implicit append; repeat `--allow-net` once per rule. |
| Default list | Omit `--allow-net` to replace with an empty list. |
| Rules | Exact hostname, wildcard hostname, IPv4 or IPv4 CIDR; no CSV. |
| Invalid combinations | Reject inbound allowlists, disabled outbound with any `--allow-net`, and empty rules such as `''`. |
| Local/serve outbound | Requires a running box created with networking enabled. |
| Local inbound | Unsupported; inbound visibility is enforced by the cloud proxy. |
| No NIC, old backend | Explicit error; no implicit start, restart or hot-plug. |
| Allowlist changes | New TCP/UDP flows use the new policy; existing flows retain theirs. |
| Runtime disabled | Suspends the NIC, including DNS and inbound traffic; control and exec remain available. |
| Re-enable | Uses the supplied complete policy on the existing NIC. Existing connections may have timed out. |
| Persistence | Successful outbound updates survive reattachment and normal stop/start. |
| Clone/export | Local SDK copies inherit the latest persisted outbound policy. |
| Inbound timing | Cloud proxy cache expiry governs new connections; existing connections stay open. |

REST creation and outbound replacement share the same combination check:
`{"mode":"disabled","allow_net":["example.com"]}` returns HTTP 400.
Creation rejects it before allocating a box, including the deprecated flat
network shape. Disabled mode accepts an omitted allowlist or `[]`; rules are
never silently discarded. Internal creation also checks the effective mode
after applying the organization's default. Runner create, recovery and update
requests enforce the same rule. Recovery rejects contradictory old policy
before destroying the existing box; it does not rewrite stored rules.

An update returns after application and persistence. On persistence failure,
BoxLite attempts to restore the previous policy. A timeout, lost response, or
failed rollback can leave live and stored state different: retry the complete
policy. `inspect` reports the last persisted policy, not an independent traffic probe.

Re-enabling the NIC does not finish guest ARP resolution that was pending while
traffic was disabled. A new request may wait for the guest's next ARP retry, so
an immediate one-second probe can time out even after the update succeeds.
Allow a recovery budget for successful traffic checks; the policy integration
test uses five seconds for allowed requests and one second for denied requests.

Persisting the replacement does not retain a separate list for later re-enabling.
Normal restart uses the latest saved policy. Defaults here mean an empty outbound
allowlist, not a lookup of earlier, organization, or system configuration.

### Creating with an allowlist

Creation uses the same repeated-rule syntax:

```bash
boxlite create --name mybox --allow-net '10.0.0.0/16' --allow-net 'openai.com' alpine:latest
boxlite start mybox
```

`--allow-net` implies enabled networking. Creation defaults remain enabled
outbound with an empty list and disabled inbound. Creation with `--network
disabled` cannot include rules because it provisions no NIC.

Legacy creation and updates accept hostnames, `*.` wildcard hostnames, IPv4
addresses and IPv4 CIDRs after trimming surrounding spaces. Inputs such as
`''`, `example.com:443` and `a.com,b.com` are invalid, so the same valid list
can be sent on creation and updates.

Lists saved by older releases keep working on start and import. Replace such a
list with a valid one before updating it.

### Update paths

| Path | Application and persistence |
| --- | --- |
| Local outbound | SDK/CLI → Rust validation → BoxImpl → gvproxy control socket → network handlers/NIC → local persistence |
| Serve outbound | REST PUT → local outbound path |
| Cloud outbound | REST PUT → authorization and row lock → runner → Go/C/Rust local path → cloud persistence |
| Cloud inbound | REST PUT → saved inbound mode → proxy access checks |

The previous policy is read for rollback if persistence fails; it is not merged
into the requested replacement.

Existing secret-host exceptions and DNS behavior under an enabled allowlist
remain unchanged. Hostname rules inspect HTTP Host/TLS SNI; UDP needs an IP/CIDR rule.

## Network modes

Enabled networking uses gvproxy for NAT and DNS. A box created with outbound
`disabled` has no NIC or gvproxy. While that box is running, setting outbound to
`enabled` returns `Unsupported`.

Only boxes created with a NIC can restore traffic after runtime disabling.
Runtime `disabled` pauses the existing NIC without removing it.

## Port publication

Explicitly publish guest ports when ordinary host applications need a local TCP
listener. The local runtime owns the listener for the lifetime of the running
box and accepts repeated connections.

**Basic Port Publication:**

```python
import boxlite

options = boxlite.BoxOptions(
    image="python:slim",
    ports=[
        (8080, 80, "tcp"),      # Host 8080 → Guest 80 (HTTP)
        (8443, 443, "tcp"),     # Host 8443 → Guest 443 (HTTPS)
    ]
)

runtime = boxlite.Boxlite.default()
box = await runtime.create(options)
```

**Multiple Ports:**

```python
ports=[
    (8080, 80, "tcp"),      # HTTP
    (8443, 443, "tcp"),     # HTTPS
    (5432, 5432, "tcp"),    # PostgreSQL
    (6379, 6379, "tcp"),    # Redis
    {"guest_port": 3000},   # Automatic host port
]
```

**Custom Port Mapping:**

```python
# Map host port 3000 to guest port 8000
ports=[(3000, 8000, "tcp")]
```

Port publication is available only with the local runtime and supports TCP. It
is appropriate for browsers, database clients, and other programs that expect a
normal host address.

For SDK code that must work with local and remote runtimes, use
`box.network.tunnel(target, options)` and open byte streams with `connect()`. A tunnel
can be consumed by `connect()` or by `forward()` to bind a local listener.
Remote CLI users can run `boxlite network tunnel BOX PORT` to obtain the
service URL. Inbound access is disabled by default; enable it with
`--inbound enabled` at create time, or later through
`PUT /{prefix}/boxes/{box_id}/network/inbound` or the **Inbound access** switch
in the dashboard's box network section. `boxlite inspect BOX`,
`box.info().network`, and the dashboard's `outbound` and `inbound` rows report
both directions of a remote box's policy. With inbound access enabled, the
dashboard's **get url** returns the same URL as `boxlite network tunnel`.

Image `EXPOSE` declarations are metadata only and never create host listeners.

## Testing connectivity

**From Host to Box:**

```python
import asyncio
import boxlite
import requests

async def test_connectivity():
    runtime = boxlite.Boxlite.default()
    box = await runtime.create(boxlite.BoxOptions(
        image="python:slim",
        ports=[(8080, 8000, "tcp")],
    ))
    # Box.exec returns while the server keeps running
    server = await box.exec("python", ["-u", "-m", "http.server", "8000"])
    async for line in server.stdout():  # wait until it is listening
        if "Serving HTTP" in line:
            break

    # Test from host
    response = requests.get("http://localhost:8080")
    print(f"Status: {response.status_code}")

    await server.kill()
    await box.stop()

asyncio.run(test_connectivity())
```

**From Box to Internet:**

```python
async with boxlite.SimpleBox(image="alpine:latest") as box:
    # Test DNS
    result = await box.exec("nslookup", "google.com")
    print(result.stdout)

    # Test HTTP
    result = await box.exec("wget", "-O-", "https://api.github.com/zen")
    print(result.stdout)
```

**From a Local Box to host loopback**

```bash
# On the host, start a service bound to loopback
python3 -m http.server 8081 --bind 127.0.0.1
```

```python
async with boxlite.SimpleBox(image="alpine:latest") as box:
    result = await box.exec(
        "wget",
        "-O-",
        "http://host.boxlite.internal:8081",
    )
    print(result.stdout)
```

On Local, `host.boxlite.internal` reaches host loopback when the host rules
permit the alias. A non-empty `allow_net` must also cover `"192.168.127.254"`
with an IP or CIDR rule. Managed Cloud Runners deny connections to the alias.

## Network metrics

Monitor network usage:

```python
box = await runtime.create(boxlite.BoxOptions(image="alpine"))
metrics = await box.metrics()

print(f"Bytes sent: {metrics.network_bytes_sent}")
print(f"Bytes received: {metrics.network_bytes_received}")
```

## Troubleshooting networking

**Problem:** Port forward not working

**Solutions:**
```bash
# Check if port is in use
lsof -i :8080

# Stop conflicting process or use different port
```

**Problem:** Cannot access internet from box

**Solutions:**
```bash
# gvproxy runs inside each box's shim process; verify the shim is running
ps aux | grep boxlite-shim

# Check DNS resolution
# (run inside box)
nslookup google.com
```
