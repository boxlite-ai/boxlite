# Networking

## TL;DR

BoxLite provides isolated networking with optional outbound secret header injection.

BoxLite supports pluggable network backends for Box connectivity. During network
setup, the guest leaves the virtual network device's MTU unchanged instead of
forcing it to 1500 bytes. The guest and its containers use the MTU already set
on the device.

## Available backends

### gvproxy (default)

User-mode networking based on gVisor's network stack.

```text
Box                    gvproxy                  Internet
┌──────┐              ┌───────┐              ┌──────────┐
│ eth0 │◄────vsock───▶│       │◄────TCP/UDP─▶│          │
└──────┘              │ NAT   │              │ External │
                      │ DHCP  │              │ Services │
                      │ DNS   │              └──────────┘
                      └───────┘
```

**Features:**

- Outbound TCP and UDP with Box rules and host protection
- Local port publication (TCP)
- Local one-shot service tunnels
- Built-in DHCP and DNS
- Network metrics (bytes sent/received)

### IPv6 on the gvproxy virtual link

The internal gvproxy link configuration supports an IPv6 gateway on the same
virtual NIC as IPv4. With this option, gvproxy assigns a local ULA with a
`/64` prefix and a link-local address. The vfkit and QEMU links carry Neighbor
Discovery and ICMPv6 echo for those addresses.

The switch checks the published outbound mode before admitting IPv6 control
frames in either direction. When receive shaping queues a reply, the pacer
checks that mode again before writing it to the guest connection.

```mermaid
sequenceDiagram
    participant Peer as Guest link
    participant Switch as Ethernet switch
    participant Stack as IPv6 stack
    participant Pacer as Receive pacer
    Peer->>Switch: IPv6 control frame
    Switch->>Stack: Deliver after the ingress check
    Stack->>Switch: Local reply
    alt Direct write
        Switch->>Peer: Check outbound mode, then write if allowed
    else Paced write
        Switch->>Pacer: Queue after the switch check
        Pacer->>Pacer: Wait for receive capacity
        Pacer->>Peer: Check outbound mode again, then write if allowed
    end
```

New Local Boxes use IPv4 by default. Set `BOXLITE_GUEST_DUAL_STACK=1` in the host
Runtime environment before creating a Box to provision a Guest ULA and gateway on
`eth0`. The Runtime persists the addresses with the Box's outbound revision and
uses that plan on later starts.

Native IPv6 TCP and UDP use the same outbound rules as IPv4. The Guest checks
for duplicate addresses and verifies the default route. The IPv4 gateway serves
AAAA queries after Guest confirmation.

Disabling outbound traffic closes the link, and an enable update requires fresh
Guest confirmation.

Complete outbound status reports `extended_dual_stack` and the installed link
plan. Use the complete policy interface for native IPv6 CIDRs and literals.
With IPv4-only admission, the Runtime rejects native IPv6 rules.

### Host-protected IPv4 destinations

Set `BOXLITE_PLATFORM_PROTECTED_CIDRS` in the host Runtime process environment
to a comma-separated list of IPv4 CIDRs for newly started gvproxy backends.
These ranges apply to TCP and UDP forwarding in both admission modes. The
bridge checks the guest destination and the socket address selected by NAT or
DNS.

For example, a host-supplied `192.0.2.0/24` entry also denies its IPv4-mapped
form and takes precedence over a Box allow rule. Invalid entries and shims
without this capability fail startup. Box policy replacement leaves the
installed host ranges in force.

Restart the backend to pick up changes to the host list. A backend with these
ranges applies the 256-flow UDP limit in legacy admission as well.

### Cloud platform destination filtering

A managed Cloud Runner gets protected ranges from the stage's GCP resources.
It adds the host's interface addresses at launch.

gvproxy checks the original, translated and resolved destination in both
outbound modes. Platform protections take precedence over Box allow rules
after policy updates and backend restarts.

The guest gateway supplies DNS and DHCP. It sends upstream DNS queries only to
the GCP resolver. TCP and UDP connections from guest workloads to the resolver
address are subject to the platform address filter.

Runner startup verifies the network scope for detached backends against the
current deployment. It stops any backend that cannot prove its scope and
withholds readiness when it cannot confirm the stop.

See [GCP Runner network scope](../../apps/infra/docs/gcp/runners.md#cloud-network-scope).

Cloud complete-policy creation selects dual-stack when the deployed Runner
network declares public IPv6 and the kernel selects a usable source and route
on that interface. Restart and rebuild recheck this capability and reuse the
persisted Guest interface, address and gateway.

Reattaching a disabled dual-stack Box requires the running backend to confirm
that the Guest acknowledged its saved link. Re-enabling the Box requires a
fresh acknowledgement for the current policy revision.

### Secret injection certificates

Each box uses a persisted, ten-year MITM CA whose private key stays on the host.
Host certificates last at most 24 hours and renew on demand within the CA validity.
On a full stop/start, CAs with at most 30 days remaining renew using the same key;
container initialization replaces their old guest trust entries before startup.
This migrates the original 24-hour CAs. Upgrading the host runtime and guest binary
and fully restarting existing boxes is required; reattaching or resuming a running
proxy does not renew its CA or reload application trust stores.

### libslirp (alternative)

QEMU's user-mode networking stack.

**Use case:** Environments where gvproxy isn't available.

## Service access across runtimes

The box network tunnel API is portable across local and REST runtimes, but its
transport is backend-specific. On both runtimes `tunnel()` only prepares: it
checks that the box can carry the tunnel and, on a REST runtime, mints its public
URI, but opens no connection. `uri()` inspects that URI. `connect()`, or each
client of `forward()`, opens the connection, so it fails while nothing in the box
listens on the port. Both `connect()` and every forwarded client reuse the
prepared URI; forwarding never declares or restores a revoked tunnel.
For a remote box with inbound access enabled, preparing the tunnel registers
that guest port as public by default. Setting `isPublic=false` creates a private
cloud tunnel with its own persistent token. It does not wake a stopped box with auto-resume on;
the `CONNECT` does. A box whose auto-resume is off, or whose state cannot
resume, is refused at once.
`revoke_tunnel(port)` withdraws that declaration, for one port: new requests
and `CONNECT`s to its URI get `404` within 3 seconds, while connections already
open run until they close. It is safe to repeat, needs neither inbound access
nor a running box, and preparing the port again reopens it at the same URI.
On a local runtime nothing is published, so it does nothing.

### Domains

A hosted deployment can give a box port a name of its own instead of the
generated `<port>-<box>` hostname. Domains are the organization's, not a
box's, so they live under `/v1/domains` and route to a Box port or an App environment:

```bash
boxlite domain bind demo1.apps.example --type box --box web-a --port 3000   # PUT /v1/domains/demo1.apps.example/target
boxlite domain bind shop.apps.example --type app --app shop --env staging
boxlite domain ls                                             # GET /v1/domains
boxlite domain unbind demo1.apps.example                      # DELETE /v1/domains/demo1.apps.example/target
```

The SDKs expose the same three calls as `runtime.domains`: `list()`,
`bind(domain, target)` and `unbind(domain)`. A target is
`{"type": "box", "box": <id or name>, "port": 3000}` for a Box port.
The CLI uses `--type box --box BOX --port PORT` for a Box and
`--type app --app NAME --env ENV` for a hosted App environment. Bind and unbind require
an owned full hostname, such as `demo1.apps.example`; short labels and URLs are
rejected. Request names separately in **Dashboard → Domains**, alongside Images
and Volumes: enter a short name (`demo1`), preview its full hostname, then submit.
The page lists every acquired hostname and its Box/port, App reference, or unbound
state. App targets bind an environment selected by id or name, defaulting to `main`.

`POST /v1/domains` with `{"name":"demo1"}` acquires the full hostname without a
binding. Repeating a request for your own name preserves its target. Binding
never acquires a name: a missing or foreign hostname returns `404 domain_not_owned`
and directs the caller to Dashboard → Domains. List returns full hostnames.
Each stage serves named apps under its own user domain, a registrable domain separate from the
platform's (see [Deployment](../../apps/infra/docs/deployment.md#cloudflare-api-token));
`apps.example` stands in for it here.

Binding records which box port a name routes to and returns the domain's
URL. It does not declare the port public: the name answers once the tunnel
API has prepared the port in its default public mode and the box has inbound
access enabled, in either order. It returns `404` for private tunnels, revoked
ports, or disabled inbound access. A private tunnel remains accessible through
its generated URL using its token or an authorized platform credential.

For a public tunnel, HTTP, WebSocket and `CONNECT` work through the name as on
the generated hostname, including waking a stopped box. The proxy resolves the
name on every request and applies the same
declaration, inbound and box-state checks, so a domain never forwards to a
port the generated hostname would refuse. Preparing a tunnel always
returns the port's generated URL; `domain ls` shows the names bound to it.

A name belongs to the organization that claimed it. Binding it to another
box port moves it there at once, with no window in which it answers nothing.
A port can have several names: binding a new one leaves the others in place.
`unbind` stops routing a name: requests that start afterwards get
`404`, connections already open run until they close, and the port's
generated URL stays public until the tunnel is revoked. An unbound name is
still the organization's; platform names still count against the platform allowance,
and the same organization can bind it
again to any of its box ports. Destroying the box, including later cleanup of its
database row, preserves the binding: `domain ls` still shows the original Box ID
and port until explicit unbind or rebind. A destroy request first changes the
desired Box state; routing follows the actual-state checks and existing three-second
access cache. Once those checks observe a destroyed or missing Box, the name answers
`404`. Revoking the tunnel also preserves the binding: the name answers `404` while
the port is revoked, and serves again once the port is prepared as public again.
New bindings reject a Box whose destruction has already been requested or completed,
or whose database row has been removed. Deleting the owning organization releases
its names; another organization can then request them. If organization deletion
fails, ownership and bindings remain intact.

`domain ls` lists every full hostname the organization holds with what it routes to.
The default table adds the platform allowance (`limit`, `used`, `remaining`) and `min_length`,
the shortest new platform name allowed, in its footer. Custom domains appear in
the same list without using that allowance. JSON and YAML output contain only
the domain rows as an array; quiet output contains only hostnames.
The REST list includes the allowance and also provides `domain_suffix` for the request
preview, or null when requests are unavailable.
A new name must be lowercase letters, digits and hyphens,
not start or end with a hyphen, not look like `<digits>-…`, and not be one of
the platform's own names or the API's collection names (`boxes`, `images`,
`volumes`, `domains`, `apps`); names held before `min_length` rose stay bindable.
A box in a region served by its own proxy cannot take a named domain
(`region_not_supported`): named-domain traffic is served by the default proxy.

#### Bring your own domain

On an enabled GCP deployment, an organization with an active subscription can add one hostname in
**Dashboard → Domains → Custom domains**. Live drafts occupy this separate allowance; delete an existing configuration before adding another hostname.
Repeating the same hostname resumes its configuration. Custom domains do not consume platform-domain quota.

1. Enter a public ASCII/Punycode subdomain such as `app.example.com` and click **Get DNS configuration**; apex domains and wildcards are unsupported.
2. Add all three records: traffic CNAME, configuration-specific ownership TXT, and certificate authorization CNAME.
3. Click **Configured, verify**; correct failed records and retry. A DNS timeout means the check was unavailable.
4. After confirmation, the API continues HTTPS setup. Return when **Ready** to bind a Box port with a public tunnel and inbound access enabled.

Use the platform hostname as the traffic CNAME target; no fixed IP is required, and admission has no suffix blacklist.
In Cloudflare, use **DNS only** for both CNAME records. Keep the certificate authorization name distinct from the traffic name.
If your DNS editor appends the zone suffix, enter relative names and verify the resulting full names.
Keep the records after setup for routing and managed renewal.

Preparation resumes automatically after creating a draft; preparation errors allow explicit retry without changing the ownership TXT.
DNS verification requires confirmation. The page reads incomplete status every minute while visible; reads do not advance setup.
The API task advances confirmed setups at startup and every minute while it runs, independently of the page.
HTTPS errors offer **Retry**; certificate submission, issuance and map deployment may still be pending after DNS succeeds.
**Setup completed** indicates completed HTTPS setup without confirmed active subscription eligibility; **Ready** also requires active eligibility.

A newer application that verifies DNS transfers ownership and clears the previous Box binding; the old configuration becomes **Replaced**.
Failed verification leaves the current owner unchanged. Repeated verification of the winner preserves its target.
The new owner must complete HTTPS setup and bind its target before receiving traffic.

Bind and route requests check subscription eligibility, cached for at most sixty seconds and never beyond the paid cycle.
Suspension can take up to sixty seconds to affect new requests; existing connections are not forcibly disconnected.
**Unbind** retains ownership and resources, though later DNS verification can transfer ownership.
**Delete configuration** releases ownership and stops new requests before recoverable cloud cleanup; remove its DNS records afterward.
Unconfirmed, unclaimed drafts expire after thirty idle days. See [deployment and maintenance](../../apps/infra/docs/gcp/deployment.md#customer-domain-https) for background execution requirements.

Domain responses expose `hostname`, `url` and `target`; there is no short `name`
field. CLI lists use `HOSTNAME`, including full-hostname output with `ls -q`.
Unbind selects the exact held hostname within the organization, independently of
the configured platform suffix. For example, `demo.apps.example` cannot be confused
with `demo.other.example`; case and a single trailing root dot are normalized.

An App target is `{"type":"app","app":"<id or name>","environment":"staging"}`.
The environment defaults to `main`; responses carry stable App and environment IDs.
The organization must hold the hostname, and the App and environment must belong
there. App bindings require `write:apps`; Box bindings require `write:boxes`.
Moving a name from one target kind to the other also requires permission for its
existing target. Organization domain lists accept App read/write or Box write
permission.

The first healthy deployment publishes a stable preview URL for the environment.
The preview hostname consumes no platform-domain slot. To serve another hostname,
request it in Domains and bind it to the environment. Platform wildcard DNS
serves platform hostnames without a TXT check. Removing an alias retains its
ownership and quota slot. Default App hostnames are managed by their environment
and cannot be moved or unbound (`400 app_domain_managed`). Deleting an environment
releases its generated default name; user-requested aliases become unbound and
remain held by the organization. App traffic reaches the App gateway, which applies App
access and end-user sign-in before forwarding through its private Box tunnel.
Deleted or missing App environments do not route; their held names remain owned.
See the [target storage contract](../contributing/architecture/platform/schema.md#domain). Removing `name` and
extending the C target structure changes the unmerged domain API/ABI; rebuild
C consumers and update SDK callers together.

The proxy accepts HTTP/WebSocket previews, including token URLs, and raw CONNECT
only when the box has inbound access enabled and the port has an active
declaration. Getting a preview URL alone does not declare the port. A box with
inbound access disabled cannot expose guest service ports through previews,
even with a credential. The dashboard's web terminal does not use previews: it
runs a TTY execution over the `/v1` attach WebSocket, signing the upgrade with a
one-time ticket because a browser cannot send `Authorization` on a WebSocket.
Each terminal session is a new shell, ended when the terminal closes in the
dashboard; a shell left by a closed page is ended once it has had no client
for 5 minutes.
An authorized request to a declared port on a stopped box with auto-resume on wakes the box.
It succeeds if the box's `cmd` serves the port within 30 seconds; otherwise the
proxy answers `503` with `Retry-After`.

### Private cloud tunnels

Each private tunnel owns a random token. The API stores its SHA-256 hash and a
masked display value; only its first creation returns the full token. Repeated
preparation returns `{uri, isPublic, token}` with the mask. Stop/resume and
inbound toggles preserve the token. Revoke followed by explicit preparation
rotates it; changing an active tunnel's mode requires revoke first.

SDK/CLI connections use the runtime's API key or JWT. The token is for visitors
outside the organization, through `X-BoxLite-Access-Token` or
`?boxlite-access-token=...`. They do not need an SDK or API key. The browser keeps
that URL; the proxy strips the secret before forwarding to the application.
Its host-only session cookie lasts an hour and renews during its final fifteen
minutes on HTTP responses. Idle pages and established WebSockets have no response
on which to renew; reloading the token URL restores an expired browser session.
See [proxy authentication](../../apps/proxy/README.md#authentication) for isolation and rollout.

Every SDK takes the service's address as seen from the box plus tunnel options.
The address replaces the bare port argument; visibility belongs in
`TunnelOptions` rather than a separate boolean. C exposes a single
`boxlite_network_tunnel` entry point with system socket storage and typed options.
For now the IP must be loopback or the guest IP; both reach the box's
guest address, so the service must listen on all interfaces or the guest IP.

```python
tunnel = await box.network.tunnel(
    ("127.0.0.1", 3000), boxlite.TunnelOptions(is_public=False)
)
print(tunnel.uri(), tunnel.is_public(), tunnel.token())  # Save the first token securely.
forwarder = await tunnel.forward(boxlite.SocketAddress.tcp(port=8080))
await forwarder.wait()
```

```typescript
import { SocketAddress } from "node:net";

const tunnel = await box.network.tunnel(
  new SocketAddress({ address: "127.0.0.1", port: 3000 }),
  { isPublic: false },
);
console.log({ uri: tunnel.uri(), isPublic: tunnel.isPublic(), token: tunnel.token() });
const forwarder = await tunnel.forward({ type: "tcp", host: "127.0.0.1", port: 8080 });
await forwarder.wait();
```

Go uses `network.Tunnel(ctx, &net.TCPAddr{IP: net.IPv4(127, 0, 0, 1), Port: 3000},
boxlite.TunnelOptions{IsPublic: false})` and `tunnel.Descriptor()`; Rust uses
`network.tunnel("127.0.0.1:3000".parse()?, TunnelOptions { is_public: false })`.
C's `boxlite_network_tunnel` takes a system `sockaddr_storage` initialized with
`boxlite_socket_address_parse()` and typed `BoxliteTunnelOptions { .is_public = false }`;
`boxlite_tunnel_descriptor` returns the JSON result.
Omitted options are public in Python, Node and C; Go's `DefaultTunnelOptions()`
and Rust's `TunnelOptions::default()` are public.
Private mode is rejected by local runtimes.

Explicit host port publication is a separate local-runtime feature that owns a
TCP listener and accepts repeated connections.

## Network configuration

Boxes receive network configuration via DHCP:

- IP address from virtual subnet
- Default gateway
- Gateway DNS endpoint

The Local gateway uses the host resolver. On GCP, the managed Cloud gateway
uses the provider's DNS endpoint.
