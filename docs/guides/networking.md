## TL;DR

Create boxes with a network policy, then replace either direction through `box.network` or the CLI.

## Details

### Updating a running box

Each `update_*` method replaces one complete direction; it never patches. The other direction is unchanged.
Enabled outbound with no rules permits ordinary egress. Disabled mode blocks traffic and requires an empty allowlist.
An inbound allowlist is unsupported.

An omitted allowlist means an empty list. Send the denials you want to keep on each replacement.
If denials are active or saved, omitting the deny list can cause the update to fail.

Use an explicit empty deny list to clear all denials. Python `None` and Node `undefined` omit the field.

```python
await box.network.update_inbound(boxlite.InboundNetworkSpec(mode="enabled"))
await box.network.update_outbound(
    boxlite.OutboundNetworkSpec(
        mode="enabled", allow_net=["*.example.com"], deny_net=["private.example.com:443"]
    )
)
await box.network.update_outbound(boxlite.OutboundNetworkSpec(mode="enabled", deny_net=[]))
```

Python's synchronous API uses the same methods without `await`. Node uses
`box.network.updateInbound(spec)` and `updateOutbound(spec)`, with `allowNet` and `denyNet`.
Rust uses `box.network().update_outbound(OutboundNetworkConfig { ... }).await`.

| SDK | Inbound parameter | Outbound parameter | Empty allowlist |
| --- | --- | --- | --- |
| Python | `InboundNetworkSpec` | `OutboundNetworkSpec` | Omit `allow_net` or pass `[]` |
| Node | `InboundNetworkSpec` | `OutboundNetworkSpec` | Omit `allowNet` or pass `[]` |
| Rust | `InboundNetworkConfig` | `OutboundNetworkConfig` | `allow_net: vec![]` |
| Go | `InboundNetworkSpec` | `OutboundNetworkSpec` | `AllowNet: nil` or `[]string{}` |
| C/REST | JSON direction object | JSON direction object | Omit `allow_net` or pass `[]` |

Rust keeps `allow_net: Vec<String>` in `OutboundNetworkConfig`.
To re-enable a suspended Box, supply the intended allows and preserve its saved exclusions.

```rust
let saved = box_handle.info().await?.network.ok_or("missing network policy")?;
box_handle.network().update_outbound(OutboundNetworkConfig {
    mode: NetworkMode::Enabled,
    allow_net: vec!["example.com".into()],
    deny_net: saved.outbound.deny_net,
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
boxlite network outbound mybox enabled --allow-net '*.example.com' --deny-net 'private.example.com:443'
boxlite network outbound mybox enabled --clear-deny-net
boxlite network outbound mybox disabled
boxlite inspect mybox
```

| Contract | Behavior |
| --- | --- |
| Replacement | Repeat `--allow-net` and `--deny-net` once per rule. Use `--clear-deny-net` alone for the deny list on updates. |
| Default list | Omit `--allow-net` to replace with an empty list. |
| Rules | Up to 64 entries per list, including duplicates. Use hostnames, wildcard subdomains, IP addresses or CIDRs, optionally with a port. |
| Invalid combinations | Reject inbound allowlists, disabled outbound with any `--allow-net`, and empty rules such as `''`. |
| Local/serve outbound | Requires a running box created with networking enabled. |
| Local inbound | Unsupported; inbound visibility is enforced by the cloud proxy. |
| No NIC, old backend | Explicit error; no implicit start, restart or hot-plug. |
| Allowlist changes | New TCP/UDP flows use the new policy; existing flows retain theirs. |
| Runtime disabled | Suspends the NIC, including DNS and inbound traffic; control and exec remain available. |
| Re-enable | Uses the supplied complete policy on the existing NIC. Existing connections may have timed out. |
| Persistence | Successful outbound updates survive reattachment and normal stop/start. |
| Clone/export | Copies inherit the latest persisted outbound policy. |
| Inbound timing | Cloud proxy cache expiry governs new connections; existing connections stay open. |

REST creation and outbound replacement share the same combination check:
`{"mode":"disabled","allow_net":["example.com"]}` returns HTTP 400.
Creation rejects it before allocating a box, including the deprecated flat
network shape. Disabled mode accepts an omitted allowlist or `[]`; rules are
never silently discarded. Internal creation also checks the effective mode
after applying the organization's default. Runner create, recovery and update
requests enforce the same rule. Recovery rejects contradictory old policy
before destroying the existing box; it does not rewrite stored rules.

Send the whole policy without conditional headers. An unsupported condition returns HTTP 400.

An update succeeds after application and persistence.
After a timeout, an earlier request can still arrive and overwrite a later update.

If saving fails before execution, the Runtime tries to restore the live rules
when they can be written. An unknown commit result does not trigger a rollback.

Check the saved policy with `inspect` and verify live traffic before retrying.
Cloud details may briefly show a cached value if invalidation times out.

### Migrating Rust callers from 0.16.4

This is a source-breaking change. Replace `NetworkHandle::outbound_snapshot`
and `outbound_status` with `box_handle.info().await?.network.map(|n| n.outbound)`
for the saved policy. Replace `replace_outbound_snapshot` with
`box_handle.network().update_outbound(policy).await?`.

These operations do not report live application status or check a revision.
Serialize edits in the caller if overwrites are unacceptable. See the
[backend migration notes](../contributing/architecture/outbound-contract.md#backend-migration)
for custom implementations.

Re-enabling the NIC does not finish guest ARP resolution that was pending while
traffic was disabled. A new request may wait for the guest's next ARP retry, so
an immediate one-second probe can time out even after the update succeeds.
Allow a recovery budget for successful traffic checks; the policy integration
test uses five seconds for allowed requests and one second for denied requests.

Persisting the replacement does not retain a separate list for later re-enabling.
Normal restart uses the latest saved policy. Defaults here mean an empty outbound
allowlist, not a lookup of earlier, organization, or system configuration.

### Creating with outbound rules

Creation uses the same repeated-rule syntax:

```bash
boxlite create --name mybox --allow-net '10.0.0.0/16' --allow-net 'openai.com' --deny-net '10.0.0.5:443' alpine:latest
boxlite start mybox
```

Both `boxlite create` and `boxlite run` accept repeated rules. With no network flags, outbound is enabled and inbound is disabled.
A Box created with `--network disabled` has no NIC and cannot use an allowlist.

Local creation and replacement accept [destination rules](#local-rust-destination-rules)
such as `example.com:443`. Empty strings and comma-separated entries are invalid.
Surrounding spaces count toward the size limit but are ignored when matching.

Restart and import preserve historical rules. For example, an older saved
`api.example.com:8443` can still mean a bare hostname. Resubmitting it as a
new rule grants access on 8443 instead.

Cloud requires a v2 Runner advertising `extended-outbound` for denies,
ports, IPv6 rules or more than ten allows. When a warm Box is assigned,
the Runner applies the policy before delivery. Connections already
established during warmup can continue.

Native IPv6 in either list also requires `extended_dual_stack`. A mapped
address such as `::ffff:192.0.2.1` follows IPv4 policy.

If a warm Box cannot apply a native rule, the API retires that candidate
and tries direct placement on a compatible Runner. If none is available,
creation fails. Updating an existing IPv4-only Box with a native IPv6
rule fails and keeps the previous policy.

A temporary loss of the host IPv6 route blocks new native connections.
The Guest can keep using IPv4. A stopped Box that requires IPv6 waits
for an eligible Runner before starting.

Exporting a stopped disk and uploading its archive need no live Guest
route. Import and restore still check the destination Runner. For
example, you can export an IPv6 Box from a host that lost its route,
but cannot start the restored Box on an IPv4-only host.

Full memory restores use the saved outbound rules. IPv4 resumes after the
usual Guest readiness check. Native IPv6 remains unavailable until the Guest
confirms its IPv6 address and default route.

An older Guest can continue
using IPv4 without that confirmation.

Gateway DNS remains available. See [Runner networking](../../apps/infra/docs/runners.md#runner-networking).

Use `network.outbound.deny_net` on REST creation and `deny_net` alongside
`mode` and `allow_net` on PUT. Read the current lists from Box details.
Send `[]` to clear denials explicitly.

### Reading and editing rules

Cloud Dashboard shows saved outbound rules in a read-only section under **Box details → Network**.
Use the CLI, SDK or REST API to change the policy.
In `boxlite inspect`, `DenyNet` appears under outbound when present.

In the local Serve console, enter comma-separated destinations on the Network page.
Select **Clear all denials on apply** to remove the last denial.

If outbound saves but inbound fails, retry only inbound. The saved clear stays in effect.
If outbound fails, check the current rules before selecting clear again.

Some historical rules include a port that startup ignored.
Serve displays those rules separately until you choose **Replace outbound rules**.
Re-entering the same text applies the specified port, so check the intended destinations first.

When creating a Box, set Python `network.outbound.deny_net` or Node `network.outbound.denyNet`.
The reference server rejects extended rules.

### Reusing a named Box

The local runtime and REST client check a named Box before reuse for
explicit `deny_net` (including `[]`), ports, IPv6 rules or more than ten allows.
The local runtime checks the saved policy. REST checks the policy returned
in Box details and verifies the name and Box ID.

The reported mode and ordered rules must match. For example, a response
showing unrestricted access fails a request for only `api.example.com:443`.

Cloud caches Box details for 10 seconds. If eviction fails after a denial
is cleared, the SDK can accept a Box that lacks the requested denial or
reject a request for an empty list. Reuse never changes the running policy.

An empty denial list can be omitted for plain rules. A saved port or IPv6
rule needs the explicit marker to distinguish it from historical rules.
If verification fails, `get_or_create` returns an error and leaves the Box unchanged.

Older Dashboard or SDK versions that show only the allowlist can hide
denials. Check the REST response before editing with those clients.

### Update paths

| Path | Application and persistence |
| --- | --- |
| Local outbound | SDK/CLI → Rust validation → BoxImpl → gvproxy control socket → network handlers/NIC → local persistence |
| Serve outbound | REST PUT → local outbound path |
| Cloud outbound | REST PUT → authorization and row lock → runner → Go/C/Rust local path → cloud persistence |
| Cloud inbound | REST PUT → saved inbound mode → proxy access checks |

The previous policy is read for rollback if persistence fails; it is not merged
into the requested replacement.

### Local Rust destination rules

On creation set `BoxOptions.network` and its sibling `BoxOptions.deny_net`.
Read the saved lists through `box_handle.info().await?.network`. To allow a subnet except for one destination port, replace both lists together.

```rust
box_handle.network().update_outbound(OutboundNetworkConfig {
    mode: NetworkMode::Enabled,
    allow_net: vec!["192.0.2.0/24".into()],
    deny_net: Some(vec!["192.0.2.8:443".into()]),
}).await?;
```

This blocks fresh TCP and UDP flows to port 443 at that address, while permitting port 8443. Existing flows keep their original route.
With an empty allowlist the deny list still applies.

Use `Some(vec![])` to clear denies. Omitting the field during an update fails if saved or live denies exist or the network state is uncertain.
When constructing Rust structs explicitly, use `None` for omitted creation or update denies and handle both `None` and `Some(vec![])` when reading `OutboundNetworkInfo.deny_net`.

Rust details return `Option<Vec<String>>`. A port or IPv6 allow saved without
denials has `Some(vec![])`, while historical entries omit the field.

On Serve, send `network.outbound.deny_net` on creation and `deny_net` on
the outbound PUT. Read saved rules in Box details or `Network.Outbound.DenyNet`
in CLI inspect. An ordinary explicit clear can return `[]` on PUT and omit
the field in saved details.

The replacement and its rollback each have a 65,536-byte JSON limit.
A policy omitting the deny list must fit in 65,522 bytes to leave room
for an explicit clear on rollback.

Each list accepts up to 64 entries, counting duplicates. Specify an address, CIDR, ASCII hostname or subdomain wildcard such as `*.example.org`.
An optional port ranges from 1 to 65535.

Bracket IPv6 when adding a port, as in `[2001:db8::/32]:443`. Parsing IPv6 rules does not enable guest IPv6.

For local development set `BOXLITE_GUEST_DUAL_STACK=1` in the host environment
before starting BoxLite. Use a kernel with IPv6 enabled and the matching
Guest and shim.

Startup checks the Guest address and default route before
creating the container. Native outbound connections require public IPv6
destinations and a working host IPv6 route.

A successful DNS response
with no AAAA records leaves the A records usable. A failed lookup is
distinct from a successful empty answer.

Disabling outbound invalidates queued frames, including frames waiting
for bandwidth. A write already admitted to the link can finish. Enabling
outbound again cannot revive discarded frames.

| Time | Action | Delivery |
| --- | --- | --- |
| 1 | The link admits write A while reply B waits in a queue. | A can finish. |
| 2 | Outbound is disabled. | B loses permission to reach the Guest. |
| 3 | Outbound is enabled and reply C arrives. | C can reach the Guest. B stays blocked. |

Changing rules while outbound stays enabled preserves the current
delivery interval, so B can still reach the Guest.

A bare name grants HTTP on 80 and TLS on 443. A name with a port grants either protocol on that destination port.

A wildcard excludes the apex. Matching uses the initial HTTP Host or TLS SNI, so later requests and encrypted inner names are outside this check.

A bare name denial applies on every port. Where a name denial applies, missing or ambiguous names block TCP and UDP cannot pass, including QUIC.
An IP grant in that case also requires the observed name to resolve to the actual address.

A configured secret grants its TLS route on port 443 unless denied. Under filtering, resolving a name to a private address requires an explicit address grant for the same port.
Enabled networking keeps the gateway DNS and DHCP services available.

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

**From Box to Host Loopback:**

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

`host.boxlite.internal` is a built-in BoxLite hostname that resolves to the
host loopback proxy address. It is not a Docker compatibility alias.
Security note: with both lists empty, any service bound to host loopback is
reachable from inside the box. A non-empty `allow_net` must list
`"192.168.127.254"`, or a CIDR covering it, for the alias to be reachable.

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
