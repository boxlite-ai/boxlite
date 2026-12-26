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
- `allow_net`: optional outbound allowlist used only when `mode="enabled"`

**Notes:**
- `"enabled"` gives the guest outbound connectivity.
- `"disabled"` removes the guest network interface entirely.
- Empty or omitted `allow_net` means full outbound access.
- A non-empty `allow_net` restricts both TCP and UDP egress. IP and CIDR rules
  match the destination address and apply to both. Hostname rules are enforced
  by inspecting TLS SNI / HTTP Host, which only TCP carries, so an `allow_net`
  holding **only** hostnames denies all UDP egress — otherwise a guest could
  sidestep the rule by addressing an allowed name's IP directly. QUIC/HTTP3 to
  such a host falls back to TCP; add the IP or CIDR to keep UDP open.
- A hostname rule authorizes the **name**, not an address. Once the SNI / Host
  matches, the gateway resolves the name itself through the host resolver and
  connects to its resolved address; the address the guest connected to is
  ignored. Successful, non-empty lookups are cached per dialer for 20 seconds
  (errors and empty answers are never cached), so a host that changes IP while
  the box runs is reached at its new address within that 20-second window. Each
  subdomain under a wildcard resolves to its own address, and a guest that
  hard-codes another IP with an allowed SNI still reaches the allowed host.
  Every connection — cached or fresh — still checks the resolved address: a
  name that resolves to a private, loopback or CGNAT address is not connected
  to unless an IP or CIDR rule also lists that range. Link-local (metadata,
  `169.254.0.0/16`) is refused outright on both paths: no rule re-admits it,
  by name or by address. The box's own subnet is refused only as a resolved
  candidate, so that a name can never route back into the virtual network — a
  guest that addresses `192.168.127.254` itself still reaches it under an IP
  or CIDR rule covering it, as `host.boxlite.internal` below describes.
- **DNS inside the box is not restricted.** `allow_net` is a connection-layer
  control: `/etc/resolv.conf` points at the gateway `192.168.127.1`, which
  forwards every query, listed name or not, to the host's resolver. A denied
  destination therefore resolves to its real address and fails when the guest
  **connects**, not when it looks the name up. A denied name previously
  resolved to `0.0.0.0`, so code that detected the block by inspecting a
  lookup result must check for a failed connection instead.
- A host named by `secrets` below is reachable on port 443 without an
  `allow_net` rule of its own. Injection runs in front of the allowlist, and
  the connection is dialed by name like any hostname rule, so the guest cannot
  steer it elsewhere by choosing an address. Under a non-empty `allow_net` that
  dial also refuses an answer in a private, loopback or CGNAT range unless an
  IP or CIDR rule covers it; the link-local and box-subnet refusals above apply
  either way. Only 443 is covered: plain HTTP, any other port, and UDP to that
  same host still need a rule. Under `"disabled"` a secret grants nothing,
  since the guest has no network interface at all.
- The gateway's DNS resolver and DHCP are internal services and stay reachable
  regardless of `allow_net`.
- `host.boxlite.internal` is a built-in hostname that resolves to
  `192.168.127.254` and reaches host loopback services. The DNS record is
  always served, but egress to that address is governed by `allow_net`: add
  `"192.168.127.254"`, or a CIDR covering it, to reach it under a non-empty
  allowlist.
- Security: `allow_net` is not the only egress gate — declaring a secret for a
  host opens port 443 to it, as above. With an empty or omitted `allow_net`,
  any service bound to host loopback is reachable from inside the box via
  `host.boxlite.internal` or `192.168.127.254`; allowing that address opens all
  of them. And `allow_net` bounds where the guest can **connect**, not what it
  can look up: every query it makes reaches the host's resolver, denied names
  included, so a query name is a channel out of the box. Earlier versions
  answered denied names `0.0.0.0` locally, which narrowed that channel for A
  queries but never closed it, since other record types were forwarded
  regardless. Treat `allow_net` as a routing control, not a containment
  boundary.

**Supported patterns:**
- Exact hostname: `"api.openai.com"`
- Wildcard hostname: `"*.example.com"`
- Exact IPv4: `"192.168.1.10"`
- IPv4 CIDR range: `"10.0.0.0/8"`

Create and runtime updates reject any other rule, such as `"example.com:443"`.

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
- **A secret is an egress grant as well as a credential.** Every host this
  matches becomes reachable on port 443 without a rule of its own — declaring
  that a credential is used at a host already says the host must be reachable.
  A wildcard entry grants its subdomains the same way it matches them, one
  level deep. The grant is a by-name dial, so under a non-empty `allow_net` a
  host answering with a private, loopback or CGNAT address is refused unless an
  IP or CIDR rule covers that range. Nothing else opens: those hosts on port
  80, on any other port, or over UDP are still governed by `allow_net` alone.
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

CPU allocation, default `1`, from `0.125` to `16` with the bundled kernel, in increments of `0.001`.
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
- Port mappings are only for host → box traffic. Use
  `host.boxlite.internal:<port>` for box → host loopback traffic.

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

### `app_snapshots`

Optional pre-configuration enabling explicit template preparation and read-only fast restore of application-level snapshots for matching Linux x86_64 Native VMM boxes. Available on Rust `BoxliteOptions` (`Option<AppSnapshotConfig>`), in the CLI `--config` file, and via [`BOXLITE_APP_SNAPSHOT_CONFIG`](#boxlite_app_snapshot_config).

Re-exported Rust symbols at the crate root (`boxlite::`):
- `AppSnapshotConfig`
- `AppSnapshotProfile`
- `PrepareAppSnapshotsOptions`
- `PreparedAppSnapshot`
- `DEFAULT_WARMUP_TIMEOUT_SECS` (`60`)

**Default:** `None` (omitted when serializing `BoxliteOptions`; falls back to `BOXLITE_APP_SNAPSHOT_CONFIG` when set)

Both `AppSnapshotConfig` and `AppSnapshotProfile` use `#[serde(deny_unknown_fields)]`, so unrecognized keys fail validation with `BoxliteError::Config`.

**`AppSnapshotConfig` fields:**

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `enabled` | `bool` | `false` | Enables explicit preparation via `prepare_app_snapshots*()` and read-only restore for matching business boxes |
| `dir` | `PathBuf \| null` | `null` | Optional absolute directory for published templates; defaults to `{BOXLITE_HOME}/app-snapshots` (`FilesystemLayout::app_snapshots_dir()`) |
| `profiles` | `AppSnapshotProfile[]` | `[]` | Allowlist of fixed image and resource profiles; must be non-empty when `enabled` is `true` |

**`AppSnapshotProfile` fields:**

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `image` | `String` | required | Non-empty OCI image reference matched against `RootfsSpec::Image` |
| `cpus` | `float` | required | CPU core count validated as `CpuCount` (millicpu precision); matched strictly against effective `options.cpus.unwrap_or(1.0)` |
| `memory_mib` | `int` | required | Memory allocation in MiB (`> 0`); matched strictly against effective `options.memory_mib.unwrap_or(1024)` |
| `disk_size_gb` | `int \| null` | `null` | Optional virtual disk capacity in GiB (`> 0` when set); matched strictly against `options.disk_size_gb` (`None` matches only `None`, `Some(v)` matches only `Some(v)`) |
| `network_enabled` | `bool` | `false` | Outbound network enablement matched strictly against `matches!(options.network, NetworkSpec::Enabled { .. })` |
| `warmup_cmd` | `String[] \| null` | `null` | Preparation-only command run inside the temporary builder box before capture; excluded from matching, included in template key hashing; rejects empty list or blank program name (`cmd[0].trim().is_empty()`) |
| `warmup_timeout_secs` | `int \| null` | `null` (`60`) | Optional timeout in seconds for `warmup_cmd` (defaults to `DEFAULT_WARMUP_TIMEOUT_SECS = 60`, rejects `0`); excluded from matching and template key hashing |

**Profile matching and uniqueness rules:**
- `enabled` must be `true` and the box must use `RootfsSpec::Image(_)`; `RootfsSpec::RootfsPath(_)` never matches.
- Each profile represents one fixed specification (no omitted-field matching). `image` matches first by trimmed exact string, then by normalized OCI reference candidates produced from the runtime's configured search registries (`ImageRegistry.search = true`, deduplicated from `BoxliteOptions.image_registries`). With no custom search registries, `"alpine"`, `"alpine:latest"`, and `"docker.io/library/alpine:latest"` match each other; when custom search registries are configured, unqualified names resolve strictly against those hosts.
- `AppSnapshotConfig::validate_unique_profiles` runs during `RuntimeImpl::initialize` (before `layout.prepare()`) and rejects duplicate profiles sharing the same normalized `(image, CpuCount(cpus), memory_mib, disk_size_gb, network_enabled)` tuple so each matching box maps 1:1 to a single profile and `warmup_cmd`.
- Container-level overrides never match a pre-warmed template. Both `AppSnapshotConfig::find_matching_profile` / `matches_box` and `match_eligible_app_snapshot_profile_core` reject any box setting any of the following 8 fields:
  1. `options.cmd` (`is_some()`, including `Some(vec![])`)
  2. `options.entrypoint` (`is_some()`, including `Some(vec![])`)
  3. `options.env` (non-empty)
  4. `options.working_dir` (`is_some()`)
  5. `options.user` (`is_some()`)
  6. `options.tty` (`true`)
  7. `options.advanced.privileged` (`true`)
  8. `options.advanced.capabilities` (non-empty)
- Validation failures (relative `dir`, `dir` overlapping `{BOXLITE_HOME}/tmp` or `{BOXLITE_HOME}/boxes`, empty `profiles` when `enabled = true`, empty `image`, invalid `cpus`, zero `memory_mib` / `disk_size_gb` / `warmup_timeout_secs`, empty or blank `warmup_cmd`, or duplicate profiles) return `BoxliteError::Config` before the runtime creates directories under `home_dir`.
- `app_snapshots.dir` overlap checks normalize `..` segments and canonicalize existing ancestor symlinks so that neither `layout.temp_dir()` (`{BOXLITE_HOME}/tmp`) nor `layout.boxes_dir()` (`{BOXLITE_HOME}/boxes`) contains or is contained by `dir`.
- Newly created `app_snapshots.dir` directories are initialized with mode `0700`; an existing custom directory must already have private `0700` permissions (no group or other access), as its permissions are rejected rather than rewritten.

**Example (`BoxliteOptions` / CLI `--config` JSON):**
```json
{
  "home_dir": "/var/lib/boxlite",
  "app_snapshots": {
    "enabled": true,
    "dir": "/var/cache/boxlite/app-snapshots",
    "profiles": [
      {
        "image": "alpine:latest",
        "cpus": 1,
        "memory_mib": 1024
      },
      {
        "image": "python:3.12-slim",
        "cpus": 1.5,
        "memory_mib": 1024,
        "disk_size_gb": 10,
        "network_enabled": false,
        "warmup_cmd": ["python3", "-c", "import json"],
        "warmup_timeout_secs": 30
      }
    ]
  }
}
```

For the standalone `AppSnapshotConfig` JSON schema accepted by `BOXLITE_APP_SNAPSHOT_CONFIG`, omit the outer `app_snapshots` wrapper; see [BOXLITE_APP_SNAPSHOT_CONFIG](#boxlite_app_snapshot_config) below.

See [File formats](file-formats.md#application-snapshot-templates) for the on-disk layout and [Native VMM engine](../guides/native-vmm.md#application-level-snapshot-fast-create) for explicit preparation, restore, and fallback behavior.

## Environment variables

### `BOXLITE_HOME`

Override default runtime home directory.

**Default:** `~/.boxlite`

**Example:**
```bash
export BOXLITE_HOME=/custom/boxlite
python script.py
```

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

### `BOXLITE_APP_SNAPSHOT_CONFIG`

Configures [`BoxliteOptions.app_snapshots`](#app_snapshots) from the environment when `options.app_snapshots` is `None`.

**Accepted values:**
- **Unset or blank**: leaves application snapshots disabled.
- **Inline JSON** (trimmed value starting with `{`): parsed directly as `AppSnapshotConfig`.
- **JSON file path**: reads the file and parses its contents as `AppSnapshotConfig`.

**Precedence:** an explicit `BoxliteOptions.app_snapshots = Some(...)` always takes priority and skips reading `BOXLITE_APP_SNAPSHOT_CONFIG`. Invalid UTF-8, unreadable paths, malformed JSON, unknown fields, `dir` overlapping `{BOXLITE_HOME}/tmp` or `{BOXLITE_HOME}/boxes`, or invalid field values fail runtime initialization with `BoxliteError::Config`.

**Examples (`AppSnapshotConfig` JSON):**
```bash
# Inline JSON
export BOXLITE_APP_SNAPSHOT_CONFIG='{"enabled":true,"profiles":[{"image":"alpine:latest","cpus":1,"memory_mib":1024}]}'

# JSON file path (contents use the AppSnapshotConfig object directly, without BoxliteOptions)
export BOXLITE_APP_SNAPSHOT_CONFIG=/etc/boxlite/app-snapshots.json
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
