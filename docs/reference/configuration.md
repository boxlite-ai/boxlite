# Configuration

## BoxOptions parameters

Complete reference for box configuration options.

### `image: String`

OCI image URI to use for the box rootfs.

**Format:** `[registry/]repository[:tag]`

**Default:** `"python:slim"` (for Python SDK convenience wrappers)

**Examples:**
```python
# Docker Hub (default registry)
image="python:3.11-slim"
image="alpine:latest"
image="ubuntu:22.04"

# GitHub Container Registry
image="ghcr.io/owner/repo:tag"

# Amazon ECR
image="123456.dkr.ecr.us-east-1.amazonaws.com/repo:tag"

# Google Container Registry
image="gcr.io/project/image:tag"
```

**Notes:**
- Images are pulled on first use and cached in `~/.boxlite/images/`
- Layer-level caching for fast subsequent starts
- Authentication: Use registry-specific auth (Docker credentials, etc.)

### `network`

Structured network configuration for outbound connectivity.

**Default:** omitted, which behaves like:

```json
{
  "mode": "enabled",
  "allow_net": []
}
```

**Shape:**
- `mode`: `"enabled"` or `"disabled"`
- `allow_net` lists destinations to allow when outbound is enabled.
- `deny_net` lists destinations to block.

**Notes:**
- `"enabled"` gives the guest outbound connectivity.
- Creating with `"disabled"` omits the Guest network interface. Disabling a running Box blocks traffic on the existing interface.
- Denials take precedence over grants. Send `deny_net: []` to clear existing denials. A replacement that omits active denials is rejected.
- An empty or omitted `allow_net` leaves the platform restrictions in effect.
- A non-empty `allow_net` restricts both TCP and UDP egress. IP and CIDR rules
  match the destination address and apply to both. Hostname rules are enforced
  by inspecting TLS SNI / HTTP Host, which only TCP carries, so an `allow_net`
  holding **only** hostnames denies all UDP egress — otherwise a guest could
  sidestep the rule by addressing an allowed name's IP directly. QUIC/HTTP3 to
  such a host falls back to TCP; add the IP or CIDR to keep UDP open.

**Dual stack**

Set `BOXLITE_GUEST_DUAL_STACK=1` before starting a local Box on a host with a usable IPv6 route. Running IPv4 Boxes keep their network until restart.

The Guest verifies its IPv6 address and route. Before confirming the link, the host checks source selection with a UDP socket without sending a packet. Disabling outbound access and stopping a Box remain available after route loss.

Both address families use a 90-second UDP idle timeout. Disabling outbound access blocks forwarding while the NIC is disabled. If you turn it back on quickly, a delayed reply from before the change can still arrive.

**Hostname resolution**

A hostname rule authorizes the **name**. After matching SNI or Host, the gateway resolves the name independently of the IP supplied by the guest. Both local and managed links use the host resolver for these connections.

Each dialer caches successful, nonempty lookups for 20 seconds. Dual-stack lookups cache A and AAAA separately under one entry limit. An empty answer or error leaves that family eligible for retry on the next connection.

Each connection checks the resolved address even on a cache hit. For private, loopback and CGNAT IPv4 answers, the result depends on the destination filter.

- A Box with a destination filter needs an explicit IP or CIDR grant covering the address and port.
- Without a destination filter, a Box can reach these addresses by name, including when only `secrets` is configured.

The gateway refuses resolved addresses in the Box subnet. Link-local addresses such as metadata at `169.254.0.0/16` remain blocked for names and direct connections.

Guest DNS at `192.168.127.1` forwards external lookups even for denied destinations. Check whether the connection fails to detect a block. A successful lookup alone does not show that a connection is allowed.

**Internal services and secrets**

- With networking enabled, a `secrets` host can qualify for TLS on port 443 without its own allow rule.
  Address checks still apply. The grant excludes plain HTTP, UDP and other ports.
- The gateway's DNS resolver and DHCP are internal services and stay reachable
  regardless of `allow_net`.
- `host.boxlite.internal` maps to `192.168.127.254` for access to host loopback services.
  A nonempty allowlist must include the address or a covering CIDR.

**Security considerations**

Allowing the local host alias without port restrictions can expose all host loopback services.
Restrict the alias to the services a Box needs.

External DNS queries can carry data even when connections to the requested name are blocked.
Account for DNS traffic separately from connection policy.

Managed dual-stack Guests use the GCP resolver for external AAAA queries. IPv4 retains the host resolver.

**Supported patterns:**
- Exact hostname: `"api.openai.com"`
- Wildcard hostname: `"*.example.com"`
- IPv4 address or prefix, such as `192.168.1.10` or `10.0.0.0/8`
- IPv6 address or prefix, such as `2001:db8::1` or `2001:db8::/32`
- With a destination port, use `example.com:443`, `192.0.2.1:80` or `[2001:db8::1]:443`.

A bare hostname allows HTTP on 80 and TLS on 443. A hostname denial covers
every port unless restricted to one. UDP carries no Host or SNI, so it
cannot pass a hostname denial on that port.

Restarting or importing keeps historical hostname rules intact. Submitting
a new rule with a port restricts it to that port. See
[local destination rules](../guides/networking.md#local-rust-destination-rules).

### `secrets`

Secrets the host proxy writes into a request header on outbound HTTPS requests.
The creator of the box decides which host and header receive a secret; code
inside the box cannot change that.

**Shape:**
- `name`: human-readable secret name
- `value`: real secret value
- `hosts`: required, at least one host; `*.example.com` matches one subdomain level
- `placeholder`: optional dummy value for the guest, defaults to `<BOXLITE_SECRET:{name}>`
- `headers`: required, non-empty map from header names to templates. Each template
  contains exactly one `{value}` and no other braces; all entries use this secret's value.
  Missing, null and empty maps are rejected by every SDK and create API, including
  Go nil/empty maps and C zero entries. No Authorization template is supplied automatically.

**Proxy behavior:**

| Request | Result |
| --- | --- |
| HTTPS to a listed host, with the configured header | Overwrites its value, including an empty value |
| HTTPS to a listed host, without the configured header | No injection |
| Any other host, or plain HTTP | No injection |
| Placeholder in another header, the query, or the body | Sent unchanged |

Header names match case-insensitively on the original request, before outbound
hop-by-hop cleanup. The value need not contain a placeholder.
Each present target header receives its rendered template. Substitution happens
once: braces inside the secret value are not interpreted.

| API | `hosts` | `headers` |
| --- | --- | --- |
| OpenAI | `api.openai.com` | `{"Authorization": "Bearer {value}"}` |
| Anthropic | `api.anthropic.com` | `{"x-api-key": "{value}"}` |
| GitHub | `api.github.com` | `{"Authorization": "Bearer {value}"}` |
| Gemini | `generativelanguage.googleapis.com` | `{"x-goog-api-key": "{value}"}` |
| Discord | `discord.com` | `{"Authorization": "Bot {value}"}` |

Stored header names, templates and rendered values receive the same validation
on creation, activation and import. Legacy host-conflict handling remains
separate. Restart stops a running box first, then starts it. If stored secret
headers are invalid, start rejects the configuration after the VM has stopped;
the stored data remains intact only if stop did not remove the box.

Pick the header the SDK in the box actually sends. If the configured header is
absent, no credential is injected and the upstream may return 401.

**Create rejects:**
- `hosts` empty, or holding an empty entry
- an empty `placeholder`
- a header name that is not a valid HTTP token, or is one of `Host`, `Connection`,
  `Proxy-Connection`, `Proxy-Authenticate`, `Proxy-Authorization`, `Keep-Alive`,
  `TE`, `Trailer`, `Upgrade`,
  `Content-Length`, `Transfer-Encoding`
- duplicate case-insensitive header names within one secret, or two secrets
  writing the same header on the same host; repeated hosts within one secret are deduplicated. Overlap between
  a wildcard and an exact host is not detected; the last secret wins.
- templates missing `{value}`, repeating it, or containing other braces
- ASCII control bytes 0–31 except HTAB (9), and DEL (127), in templates or rendered values; spaces and HTAB are allowed

Creation applies all these rules. Stored configurations remain readable as metadata.
Start of a new VM and import validate stored secret headers before
activation or installation. Running legacy boxes keep running until stopped;
reattaching to stop them does not validate headers.

Restart performs stop first. For boxes not removed on stop, rejected activation
leaves the box stopped with its stored data intact. Missing, null or empty headers
produce `secret "x" has no headers; recreate the box with headers`.
On a local runtime, `auto_delete > 0`, or legacy `auto_remove=true` when
`auto_delete` is unset, removes the box and its data on stop unless clone dependencies prevent deletion.
Restart then reports that the box disappeared without calling start.
Back up data before restarting such legacy boxes.

Other legacy header conflicts retain their existing last-writer behavior and warning.

Recovering a cloud box recreates it, so a stored secret that breaks these rules
fails validation before destroying the old box. Header names, templates, rendered
values, and conflicts are checked first, so invalid stored configuration keeps
the old box intact. Fix the secret, then retry.

**Not supported:**
- APIs that take the key in the query or body
- Automatic credential encoding and request signing such as AWS SigV4

**Migrating from placeholder substitution:** the proxy no longer searches requests
for placeholders. A placeholder in a header other than the configured one, the
query, or the body now reaches the upstream unchanged. Move those keys to a header
and declare it. To use Bearer authentication, explicitly set
`"headers": {"Authorization": "Bearer {value}"}`.
Requests without the configured header remain anonymous; any existing value,
including an empty value, triggers injection on a matching host.

**Notes:**
- The guest holds only the placeholder, exposed as `BOXLITE_SECRET_<NAME>`, so SDKs
  that require a key can start. The proxy never parses it.
- **Do not bind a secret to a host that echoes requests,** such as a debug or echo
  service. An upstream that returns the injected header hands the real value back
  to the box; the proxy does not scrub responses.
- Any process in the box can make authenticated requests to a listed host. The
  value is isolated; the right to use it is not.
- **A secret also grants TLS access on port 443.** A matching host needs no
  separate hostname grant, and a wildcard matches one subdomain level.
  The hostname resolution rules above still apply, including
  private address checks on both local and managed links.
- Injection is HTTPS-only. A plain-HTTP request carries no real value, which is
  the other reason port 80 is not opened here.
- Under `mode` `"disabled"` a secret does nothing: no network backend is
  created, so nothing is injected and no host becomes reachable. The
  placeholder environment variable is still injected into the guest.
- C SDK users pass parallel header-name and template arrays to
  `boxlite_options_add_secret_with_headers()` with at least one entry.
  The old `boxlite_options_add_secret()` symbol remains available for ABI compatibility,
  but its headerless secret is rejected when creating a box.

**Required-headers upgrade notice:** local SDK and `boxlite serve` users must recreate
existing boxes that have secrets, supplying explicit headers. Metadata queries still
work. Restart stops a running legacy box first; if stop retains the box, start rejects missing headers and its stored data remains intact.
Recreation with explicit headers is required.

Back up data before restarting legacy boxes configured for removal on stop.
Local `auto_delete > 0`, or legacy `auto_remove=true` when `auto_delete` is unset,
deletes the box and its data unless clone dependencies prevent deletion.
If deleted, restart reports that the box disappeared instead of starting it.

Import still rejects invalid headers before changing stored-data state.
Running legacy boxes keep running until stopped. The cloud database was confirmed to contain no such boxes;
local SQLite stores were not checked.

The development-only singular `header` field is not migrated. Recreate those
boxes with `headers`, for example `{"X-Key": "{value}"}`. For Bearer authentication,
use `{"Authorization": "Bearer {value}"}`. An unconverted singular field does not
satisfy the required-headers contract.

#### Organization secrets

On a hosted runtime the credential selects the organization. The path prefix
routes Box requests only. Save a secret once with `write:secrets`, bind it by
name when creating a Box, and keep the returned UUID for removal.

- Use bare hostnames such as `api.example.org`. A leading `*.` matches one
  subdomain level. The SDKs and CLI reject URLs, ports and IP addresses on
  hosted secret creation.
- With networking enabled, binding a secret grants access to its hosts on
  HTTPS port 443 even outside `allow_net`. The [address restrictions](#secrets)
  still apply. Any process in the Box can use a credential by sending its
  configured header. Use trusted services that keep those headers private.
- Names contain 1–64 characters. For lookup and uniqueness, BoxLite uppercases
  ASCII letters, keeps ASCII digits and replaces every other character with
  `_`. For example, `api-key`, `api.key` and `API_KEY` select the same secret.
  The guest receives a dummy value in `BOXLITE_SECRET_API_KEY`.

| Outcome | Next step |
| --- | --- |
| Creation returned HTTP 409 | Check for an equivalent name before choosing another. |
| Creation lost its reply | The write may have succeeded. With `read:secrets`, check the list or ask a reader to check before retrying. Metadata cannot confirm which value was saved. |
| Removal returned HTTP 409 | Wait for every referencing Box to finish destruction, including stopped Boxes. Retry with the same UUID. |
| Removal lost its reply | Repeat removal by UUID. Retrying that ID cannot delete a replacement with the same name. |

### `advanced.capabilities`

Linux capability overrides for the container's init and all later exec
processes. Both lists default to empty, preserving BoxLite's Docker-compatible
14-capability baseline.

- Names are case-insensitive and accept either `NET_ADMIN` or `CAP_NET_ADMIN`.
- `ALL` is supported in either list.
- Without `ALL`, drops are applied to the baseline before explicit additions,
  so the same specifically named capability in both lists remains enabled.
- With `add=["ALL"]`, explicit drops win, matching Docker.
- Use `drop=["ALL"]` with explicit additions to construct a minimal set.
- Malformed names are rejected at the API boundary. A well-formed name that the
  bundled guest runtime does not support is rejected during container initialization.
- A remote client and the host both check support before creating a box; a
  custom policy is rejected rather than ignored when either side is too old.
- The resolved set is applied to OCI bounding, effective, and permitted sets.
  Inheritable and ambient capabilities stay unset; they are not implied by `add`.

### `cpus: float`

CPU allocation defaults to `1`. The minimum is `0.125` with increments of `0.001`.
See [CPU configuration](../guides/resource-limits.md#cpu-configuration) for engine limits.
The guest sees `ceil(cpus)` virtual CPUs. The Linux jailer also tries to cap aggregate CPU time for the Box on the host.

```python
cpus=0.5  # 1 guest vCPU, half a CPU of aggregate time
cpus=1.5  # 2 guest vCPUs, 1.5 CPUs of aggregate time
cpus=2    # 2 guest vCPUs, 2 CPUs of aggregate time on Linux
```

The examples show requested CPU budgets. If the host quota write fails, the runtime logs an error and continues startup.
Fractional allocations require Linux with the jailer enabled. Default and integer allocations can run without the jailer and skip the host quota in that case.

Local macOS accepts integers. A macOS REST client can request fractional values from a Linux server.

Information queries return the configured allocation. Set it when creating the Box.
See [CPU configuration](../guides/resource-limits.md#cpu-configuration) for SDK mappings, reuse, REST, and archive behavior.

### `memory_mib: int`

Memory limit in mebibytes (MiB).

**Default:** 512

**Range:** 128 to 65536 (64 GiB)

**Example:**
```python
memory_mib=1024   # 1 GB
memory_mib=2048   # 2 GB
memory_mib=4096   # 4 GB
```

**Notes:**
- 1 MiB = 1024 KiB = 1,048,576 bytes
- Minimum 128 MiB required for most images
- Out of memory kills the box process
- Monitor with `box.metrics().memory_usage_bytes`

### `disk_size_gb: int | None`

Size of the box's container disk, a copy-on-write QCOW2 image. The disk is never smaller than the
image.

**Default:** `None` (the image's size)

**Range:** 1 to 1024 (1 TB)

**Example:**
```python
disk_size_gb=None   # Image size (default)
disk_size_gb=10     # At least 10 GB
disk_size_gb=100    # At least 100 GB
```

**Notes:**
- Disk persists across stop/restart only when the box is kept after stop (`auto_delete=0`)
- Stored at `~/.boxlite/boxes/{box-id}/disks/disk.qcow2`
- Copy-on-write (thin provisioned)
- Deleted when box is removed

### `working_dir: str | None`

Working directory for command execution inside the box.

**Default:** `None`. BoxLite uses the image's `WORKDIR` or `/` if the image specifies none.

**Example:**
```python
working_dir="/app"
working_dir="/home/user/project"
```

**Notes:**
- At container startup, BoxLite creates missing directories as the container user, requesting mode `0755` subject to the umask and filesystem ACLs. Existing permissions and ownership stay unchanged.
- Startup fails if the user cannot enter the directory or create a missing component. For example, a non-root user can typically create `/tmp/project` but cannot create `/workspace` under a root-owned `0755` directory.
- A working directory specified for an individual command must already exist.

### `env: List[Tuple[str, str]]`

Environment variables as (key, value) pairs.

**Default:** `[]` (inherit from image)

**Example:**
```python
env=[
    ("DATABASE_URL", "postgresql://localhost/db"),
    ("API_KEY", "secret"),
    ("DEBUG", "true"),
    ("PATH", "/custom/bin:/usr/bin:/bin"),  # Override PATH
]
```

**Notes:**
- Variables are appended to image environment
- Use to override image defaults (e.g., `PATH`)
- Sensitive values (API keys, passwords) are visible in box metadata

### `volumes: List[Tuple | Dict]`

Volume mounts. A tuple is always a host bind; a dict takes either
`managed_volume` (a volume's id or name) or `host_path`, never both. A managed
dict may add `sub_path` to select a relative directory and uses the typed mount
contract.

**Format:** `(host_path, guest_path[, read_only])` - `read_only` is a bool, default `False`.

**Default:** `[]` (no mounts)

**Example:**
```python
volumes=[
    # Read-only mount (data input)
    ("/host/config", "/etc/app/config", True),

    # Read-write mount (data output)
    ("/host/data", "/mnt/data", False),

    # Home directory mount
    (os.path.expanduser("~/Documents"), "/mnt/docs", True),

    # One directory in a managed volume
    {
        "managed_volume": "workspace",
        "guest_path": "/workspace",
        "read_only": True,
        "sub_path": "team/backend",
    },
]
```

**Notes:**
- Uses virtiofs for high-performance file sharing
- Host path must exist before box creation
- Guest path is created automatically if missing
- Changes to `rw` mounts are visible on host immediately
- `sub_path` is a relative directory inside a managed volume; an empty value is rejected

### `ports: List[Tuple[int, int, str]]`

Port forwarding as (host_port, guest_port, protocol) tuples.

**Format:** `(host_port, guest_port, "tcp")`, or a dictionary with
`guest_port` and no `host_port` to request an automatic host port.

**Default:** `[]` (no port forwarding)

**Example:**
```python
ports=[
    (8080, 80, "tcp"),      # HTTP
    (8443, 443, "tcp"),     # HTTPS
    (5432, 5432, "tcp"),    # PostgreSQL
    (3000, 8000, "tcp"),    # Custom mapping
    {"guest_port": 3000},   # OS-selected host port
]
```

**Notes:**
- Uses gvproxy for NAT port mapping
- Host port must be available (not in use)
- Fixed host ports must be unique and available
- TCP is supported; UDP is rejected
- Port publication is local-only and owns a listener that accepts repeated
  connections. For portable local/remote SDK code, use
  `box.network.tunnel(target, options)`; each returned tunnel is one-shot.
- OCI `EXPOSE` is metadata and does not publish a host port.
- Port mappings are only for host → box traffic.
  Boxes can use `host.boxlite.internal:<port>` for permitted host loopback traffic.

### `auto_delete: int | None`

Seconds after a successful stop before the box is deleted.

**Default:** `None`, which keeps the runtime's default: `auto_remove` on a local runtime, the
server's policy on a REST runtime.

**Example:**
```python
auto_delete=0     # Keep the box after stop
auto_delete=3600  # REST runtime: delete an hour after stop
```

**Notes:**
- `0`: the box persists after stop, and `runtime.get(box_id)` returns it
- Above `0`: a local runtime has no sweeper, so it deletes the box at stop
- Manual cleanup: `await runtime.remove(box_id)`

### `auto_remove: bool`

Deprecated: use `auto_delete`, which takes precedence when set. `True`, the default, removes the box
when it stops on a local runtime; REST runtimes do not send it and keep the server's policy.

## Runtime options

### `home_dir: str`

Base directory for BoxLite runtime data.

**Default:** `~/.boxlite`

**Override:** Set `BOXLITE_HOME` environment variable

**Structure:** see [File formats](file-formats.md#home-directory).

**Example:**
```python
# Custom home directory
runtime = boxlite.Boxlite(boxlite.Options(home_dir="/custom/path"))
```

### `image_registry_proxy`

Proxy for image pulls, with `http_proxy`, `https_proxy`, and `no_proxy` fields. Unset, pulls read the proxy environment variables. Set, it replaces all of them for pulls. Invalid settings fail runtime creation. Available in Rust `BoxliteOptions` and the CLI `--config` file.

**Default:** unset

See [Pull proxy](../guides/image-registry-configuration.md#pull-proxy) for the full behavior.

## Environment variables

### `BOXLITE_HOME`

Override default runtime home directory.

**Default:** `~/.boxlite`

**Example:**
```bash
export BOXLITE_HOME=/custom/boxlite
python script.py
```

### `BOXLITE_APP_SNAPSHOTS`

Internal environment variable enabling lazy template pre-warming on the runtime's first `create()` / `get_or_create()` call (via `tokio::sync::OnceCell`) and read-only fast restore of application-level snapshots for matching Linux x86_64 Native VMM boxes.

The value is a JSON object. Both the top-level object and each entry in `profiles` reject unrecognized keys (`deny_unknown_fields`).

**Default:** unset (disabled)

**Top-level JSON fields:**

| Field | Type | Default | Constraints and description |
| --- | --- | --- | --- |
| `enabled` | `bool` | `true` | Optional when `profiles` is non-empty; explicit `false` disables pre-warming and template matching |
| `dir` | `string \| null` | `null` | Optional absolute directory for published templates; defaults to `{BOXLITE_HOME}/app-snapshots` (`<app_snapshots_dir>`) |
| `kernel` | `string \| null` | `null` | Optional ELF guest kernel override path; when `null`, falls back to trimmed non-empty `BOXLITE_NATIVE_KERNEL_PATH` |
| `security_enabled` | `bool` | `true` | Applies default jailer and security settings to builder boxes; setting `false` disables them (for environments without bubblewrap permissions) |
| `profiles` | `Profile[]` | `[]` | Allowlist of fixed image, resource, and boot-limit profiles; must be non-empty when `enabled` is `true` |

**`profiles[]` JSON fields:**

| Field | Type | Default | Constraints and description |
| --- | --- | --- | --- |
| `image` | `string` | required | Non-empty OCI image reference matched against `RootfsSpec::Image` |
| `cpus` | `float` | required | CPU core count validated as `CpuCount` (millicpu precision); matched strictly against effective `options.cpus.unwrap_or(1.0)` |
| `memory_mib` | `int` | required | Memory allocation in MiB (`>= 1`); matched strictly against effective `options.memory_mib.unwrap_or(1024)` |
| `disk_size_gb` | `int \| null` | `null` | Optional virtual disk capacity in GiB (`> 0` when set); matched strictly against `options.disk_size_gb` (`None` matches only `None`, `Some(v)` matches only `Some(v)`) |
| `max_cpus` | `int \| null` | `null` | Optional CPU reservation ceiling; when set, requires `cpus <= v <= 64` and matches `options.max_cpus` strictly |
| `boot_memory_limit_mib` | `int \| null` | `null` | Optional memory reservation ceiling in MiB; when set, requires `v >= memory_mib` and matches `options.advanced.boot_memory_limit_mib` strictly |
| `network_enabled` | `bool` | `false` | Outbound network enablement matched strictly against `matches!(options.network, NetworkSpec::Enabled { .. })` |
| `nested_virtualization` | `bool` | `false` | Nested virtualization enablement matched strictly against `options.advanced.nested_virtualization`; included in template key hashing so `true` and `false` templates stay strictly isolated |
| `warmup_cmd` | `string[] \| null` | `null` | Pre-warming command run inside the temporary builder box before capture; excluded from matching, included in template key hashing; rejects empty list or blank `cmd[0]` |
| `warmup_timeout_secs` | `int \| null` | `null` (`60`) | Optional timeout in seconds for `warmup_cmd` (defaults to `60`, rejects `0`); excluded from matching and template key hashing |

**Fail-open parsing behavior:**

Parsed synchronously during runtime initialization:

| `BOXLITE_APP_SNAPSHOTS` value | Result | Behavior |
| --- | --- | --- |
| Unset, empty, `0`, `false`, or `off` (trimmed, case-insensitive) | Disabled | Zero overhead; skips pre-warming and template matching |
| Valid JSON with `enabled: false` or empty `profiles` | Disabled | Same as above |
| Valid JSON passing config and directory validation | Enabled | Validated (including template directory path checks) and stored immutably on the runtime without pulling images, booting VMs, building templates, or spawning threads; lazily pre-warms all configured profiles once via `tokio::sync::OnceCell` on the first `create()` / `get_or_create()` call |
| Invalid JSON or field/directory validation failure | Fail-open (disabled) | Logs a structured `tracing::warn!` and continues `BoxliteRuntime::new()` normally |

**Profile matching, uniqueness, and directory checks:**

- Only `RootfsSpec::Image(_)` is eligible; `RootfsSpec::RootfsPath(_)` never matches.
- Exact string and normalized OCI reference matching run first (using the runtime's search registries). When a request references an image by `@sha256:` digest, same-repository `(registry, repository)` candidates pass preflight and are accepted only after the full 32-field template key (including the resolved `image_manifest_digest`) matches an intact on-disk template.
- `max_cpus` and `boot_memory_limit_mib` match strictly, and profile uniqueness includes the tuple `(image, CpuCount(cpus), memory_mib, disk_size_gb, max_cpus, boot_memory_limit_mib, network_enabled, nested_virtualization)`. Multiple profiles with identical base specs and distinct `(max_cpus, boot_memory_limit_mib)` ceilings can coexist in `profiles`.
- Container-level overrides never match a pre-warmed template. Boxes setting any of these 7 fields are excluded:
  1. `options.cmd` (`is_some()`, including `Some(vec![])`)
  2. `options.entrypoint` (`is_some()`, including `Some(vec![])`)
  3. `options.working_dir` (`is_some()`)
  4. `options.user` (`is_some()`)
  5. `options.tty` (`true`)
  6. `options.advanced.privileged` (`true`)
  7. `options.advanced.capabilities` (non-empty)
- `options.env`, plain host `options.volumes` (read-only or read-write, directory or single-file), `outbound_policy` (fresh host-side gvproxy created per restore), and `inbound_network` (metadata field) remain eligible and are excluded from the template key. Dynamic volumes and `env` are applied after restore via `Container.PostRestore` (with merged `env` affecting subsequent `exec` calls, not the already-running PID 1). Mount declarations may contain only plain creation-time host directory or single-file volumes (`Mounts::has_only_plain_creation_volumes()`); managed volumes, `sub_path`, cloud volumes, and runtime mount changes are rejected at preflight and profile matching. Dynamic `PostRestore` mounts do not run cold-boot auto-idmap, and warm restore hits clear `ctx.confirmed` so creation-time volumes require stopping the box before removal. `options.mounts`, `ports`, and `secrets` remain gated.
- Directory overlap checks normalize `..` segments and canonicalize existing ancestor symlinks so that none of `{BOXLITE_HOME}/tmp`, `{BOXLITE_HOME}/boxes`, `{BOXLITE_HOME}/bases`, or `{BOXLITE_HOME}/images` contains or is contained by `dir`.
- Newly created template directories are initialized with mode `0700`; an existing custom directory must already be a real non-symlink directory with private permissions (`mode & 0o077 == 0`) and, on Unix, owned by the current effective UID (`uid == geteuid()`). Shared parent directories such as `/tmp` are exempt from this check.
- Outcomes are emitted via standard `tracing` logs (`tracing::info!` with `image`, `key`, `reused`, and `template_dir` on success; `tracing::warn!` on fail-open failures). No auxiliary status files are written.

**Example:**
```bash
export BOXLITE_APP_SNAPSHOTS='{
  "enabled": true,
  "dir": null,
  "kernel": null,
  "security_enabled": true,
  "profiles": [
    {
      "image": "ghcr.io/boxlite-ai/boxlite-agent-node:v0.1.0",
      "cpus": 1,
      "memory_mib": 256,
      "disk_size_gb": 10,
      "max_cpus": 4,
      "boot_memory_limit_mib": 8192,
      "network_enabled": true,
      "nested_virtualization": false,
      "warmup_cmd": null,
      "warmup_timeout_secs": 60
    }
  ]
}'
```

See [File formats](file-formats.md#application-snapshot-templates) for the on-disk layout and [Native VMM engine](../guides/native-vmm.md#application-level-snapshot-fast-create) for lazy pre-warming, restore, and fallback behavior.

### `BOXLITE_TELEMETRY_URL`

Set the full HTTP or HTTPS URL for [local usage reporting](../concepts/telemetry.md#choose-the-receiver).
The default uses HTTPS. HTTP sends events in cleartext, so use it only for trusted local debugging.
It overrides `endpoint` in the user telemetry directory’s `config.json`. The environment opt-out still applies.

A process reads it once, when it first creates a client. Later changes in that process have no effect.

```bash
export BOXLITE_TELEMETRY_URL=https://reports.example.org/v1/sdk-usage
```

### `RUST_LOG`

Enable debug logging for troubleshooting.

**Levels:** `trace`, `debug`, `info`, `warn`, `error`

**Example:**
```bash
# Debug logging
RUST_LOG=debug python script.py

# Trace logging (very verbose)
RUST_LOG=trace python script.py

# Module-specific logging
RUST_LOG=boxlite::runtime=debug python script.py
```

### `BOXLITE_TMPDIR`

Override temporary directory for BoxLite operations.

**Default:** System temp directory (`/tmp` on Linux/macOS)

**Example:**
```bash
export BOXLITE_TMPDIR=/custom/tmp
python script.py
```

### `BOXLITE_MAX_LAYER_DECOMPRESSED_SIZE`

Cap on total decompressed bytes written while extracting OCI image layers.
A single extractor used for a whole image enforces this as a per-image cap;
per-layer extraction enforces it per layer. Exceeding the cap aborts the
pull with a `resource_exhausted` error (HTTP 429).

**Default:** `21474836480` (20 GiB)

**Example:**
```bash
# Allow larger images (e.g. ML images with huge layers)
export BOXLITE_MAX_LAYER_DECOMPRESSED_SIZE=53687091200
boxlite pull my-image:latest
```
