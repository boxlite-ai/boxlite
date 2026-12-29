# Rust API reference

Complete API reference for the BoxLite Rust SDK.

## Overview

The Rust SDK is the core implementation of BoxLite. It provides async-first APIs built on Tokio for creating and managing isolated VM environments.

**Crate**: `boxlite`
**Repository**: [github.com/boxlite-ai/boxlite](https://github.com/boxlite-ai/boxlite)

---

## Table of contents

- [Runtime Management](#runtime-management)
  - [BoxliteRuntime](#boxliteruntime)
  - [ImageHandle](#imagehandle)
  - [SecretHandle](#secrethandle)
  - [RegistryHandle](#registryhandle)
  - [CheckpointHandle](#checkpointhandle)
  - [CheckpointOptions](#checkpointoptions)
  - [CheckpointKind](#checkpointkind)
  - [CheckpointInfo](#checkpointinfo)
  - [BoxliteOptions](#boxliteoptions)
- [Box Handle](#box-handle)
  - [LiteBox](#litebox)
  - [BoxInfo](#boxinfo)
  - [BoxStatus](#boxstatus)
  - [BoxState](#boxstate)
- [Network Tunnels](#network-tunnels)
- [Agent API](../agents.md) — Box-owned agents, turns, events and interaction.
- [Command Execution](#command-execution)
  - [Runtime logs](#runtime-logs)
  - [BoxCommand](#boxcommand)
  - [Execution](#execution)
  - [ExecStdin](#execstdin)
  - [ExecStdout / ExecStderr](#execstdout--execstderr)
  - [ExecResult](#execresult)
- [Box Configuration](#box-configuration)
  - [BoxOptions](#boxoptions)
  - [AdvancedBoxOptions](#advancedboxoptions)
  - [RootfsSpec](#rootfsspec)
  - [VolumeSpec](#volumespec)
  - [MountSpec](#mountspec)
  - [NetworkSpec](#networkspec)
  - [NetworkRateLimit](#networkratelimit)
  - [PortSpec](#portspec)
- [Security](#security)
  - [SecurityOptions](#securityoptions)
  - [SecurityOptionsBuilder](#securityoptionsbuilder)
  - [ResourceLimits](#resourcelimits)
- [Metrics](#metrics)
  - [RuntimeMetrics](#runtimemetrics)
  - [BoxMetrics](#boxmetrics)
- [Type Utilities](#type-utilities)
  - [Bytes](#bytes)
  - [Seconds](#seconds)
  - [BoxID](#boxid)
  - [ContainerID](#containerid)
- [Error Types](#error-types)
  - [BoxliteError](#boxliteerror)
  - [BoxliteResult](#boxliteresult)

---

## Runtime management

### BoxliteRuntime

Main entry point for creating and managing boxes.

```rust
use boxlite::runtime::{BoxliteRuntime, BoxliteOptions, BoxOptions};
use boxlite::ImageRegistry;

// Create with default options
let runtime = BoxliteRuntime::with_defaults()?;

// Create with custom options
let options = BoxliteOptions {
    home_dir: PathBuf::from("/custom/boxlite"),
    image_registries: vec![
        ImageRegistry::https("ghcr.io/myorg").with_search(true),
        ImageRegistry::https("registry.example.com").with_basic_auth("user", "password"),
    ],
    ..Default::default()
};
let runtime = BoxliteRuntime::new(options)?;

// Use global default runtime
let runtime = BoxliteRuntime::default_runtime();
```

#### Methods

| Method | Signature | Description |
|--------|-----------|-------------|
| `new` | `fn new(options: BoxliteOptions) -> BoxliteResult<Self>` | Create runtime with options |
| `with_defaults` | `fn with_defaults() -> BoxliteResult<Self>` | Create with default options |
| `default_runtime` | `fn default_runtime() -> &'static Self` | Get/create global singleton |
| `try_default_runtime` | `fn try_default_runtime() -> Option<&'static Self>` | Get global if initialized |
| `init_default_runtime` | `fn init_default_runtime(options: BoxliteOptions) -> BoxliteResult<()>` | Initialize global with options |
| `create` | `async fn create(&self, options: CreateBoxOptions<impl Into<SecretBindings>>, name: Option<String>) -> BoxliteResult<LiteBox>` | Create a new box |
| `get` | `async fn get(&self, id_or_name: &str) -> BoxliteResult<Option<LiteBox>>` | Get box by ID or name |
| `get_info` | `async fn get_info(&self, id_or_name: &str) -> BoxliteResult<Option<BoxInfo>>` | Get box info without handle |
| `list_info` | `async fn list_info(&self) -> BoxliteResult<Vec<BoxInfo>>` | List all boxes |
| `exists` | `async fn exists(&self, id_or_name: &str) -> BoxliteResult<bool>` | Check if box exists |
| `metrics` | `async fn metrics(&self) -> RuntimeMetrics` | Get runtime-wide metrics |
| `remove` | `async fn remove(&self, id_or_name: &str, force: bool) -> BoxliteResult<()>` | Remove box completely |
| `images` | `fn images(&self) -> BoxliteResult<ImageHandle>` | The images this runtime can boot from; never fails |
| `secrets` | `fn secrets(&self) -> BoxliteResult<SecretHandle>` | Manage [organization secrets](#secrethandle) on a hosted runtime |
| `checkpoints` | `fn checkpoints(&self) -> CheckpointHandle` | Get the handle for managed checkpoints |

Box names match exactly. If a box ID starts with `c4`, you can still create or
clone a box named `c4`. `get_or_create` reuses only the box named `c4`.
Local `get` accepts an unambiguous ID prefix when no exact ID or name matches.

Local `remove()` returns `InvalidState` while a disk operation is busy or the disk
lock file is missing. Retry busy removal after the operation finishes. For a
missing lock, restore it or restart the runtime for recovery before retrying.

On a REST runtime, `list_info()` follows every continuation page and returns the
combined boxes in server order. It sends each `next_page_token` as the next
request's `pageToken`; an absent, null, or empty token ends the list. A repeated
token or a failed page returns an error instead of a partial list. Servers that
return all boxes in one response remain supported.

#### Example

```rust
use boxlite::runtime::{BoxliteRuntime, BoxOptions};
use boxlite::BoxCommand;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let runtime = BoxliteRuntime::with_defaults()?;

    // Create a box
    let options = BoxOptions::default();
    let litebox = runtime.create(options, Some("my-box".to_string())).await?;

    // Run a command
    let mut run = litebox.run(BoxCommand::new("echo").arg("Hello")).await?;
    let result = run.wait().await?;

    println!("Exit code: {}", result.exit_code);

    // Stop the box
    litebox.stop().await?;

    Ok(())
}
```

### ImageHandle

The images a runtime can boot from: the local cache on an embedded runtime,
the server catalog on a REST runtime. Registry credentials are accessed through
`runtime.images()?.registries()?`.

| Operation | Embedded runtime | REST runtime |
|-----------|------------------|--------------|
| `pull` | Pulls into the cache | Unsupported; creating a box pulls |
| `list` | One row per cached reference | Catalog alias and digest references |
| `get` | Cached versions under the name | Catalog versions, aliases and history |
| `remove` | Forgets the name; layers stay | Removes the entry; refused while a box can boot from it |
| `usage` | Unsupported | Image count, allowance and known bytes |
| `create_alias` | Unsupported | Creates a new alias for a ready digest; existing names conflict |
| `delete_alias` | Unsupported | Removes only the named alias; absent names return NotFound |

`get` and `remove` take an image name, without a tag or digest, such as
`quay.io/acme/app`. Alias names use OCI tag syntax; creation takes the
`sha256:` digest of a ready version recorded for that image.

A registry tag belongs to the upstream registry. A BoxLite alias belongs to
the runtime catalog and selects a recorded digest independently. A successful
pull seeds an alias from the registry tag; it never overwrites an existing
binding. Creating an alias never pushes a registry tag or pulls image bytes.

Alias creation refuses every existing name, even for the same digest, with
`AlreadyExists`. Delete the alias explicitly before creating it again. Deletion
removes only the binding: versions and existing boxes keep their digests.
Creation history remains available; deletion is recorded by the server audit log.

Image details and versions expose `aliases`. Their `history` contains
`ImageAliasEvent` records with `alias`, optional `from_digest`, `to_digest`,
optional `actor` and `recorded_at`. A local cache mirrors its cached registry
tags in `aliases`, leaves history empty and refuses alias writes.

```rust
let images = runtime.images()?;
let detail = images.get("quay.io/acme/app").await?;
images.create_alias(&detail.name, "verified", &detail.versions[0].digest).await?;
images.delete_alias(&detail.name, "verified").await?;
let logins = images.registries()?.list().await?;
```

### SecretHandle

Use `runtime.secrets()?` on an authenticated hosted runtime. The handle uses
the credential's organization. An embedded runtime returns `Unsupported`.
Use HTTPS for the REST endpoint. Only loopback tests can use HTTP.

```rust
use boxlite::{BoxOptions, Secret};

let secrets = runtime.secrets()?;
let saved = secrets.create(&Secret {
    name: "service".into(),
    value: std::env::var("SERVICE_TOKEN")?,
    hosts: vec!["api.example.org".into()],
    headers: Some([("Authorization".into(), "Bearer {value}".into())].into()),
    placeholder: "<BOXLITE_SECRET:service>".into(),
}).await?;
let _policies = secrets.list().await?;
let options = BoxOptions::default().with_secret_reference(saved.name);
let worker = runtime.create(options, None).await?;
```

- `create(&Secret)` requires `write:secrets` and returns a `SecretIdentity` with the immutable ID and name. A duplicate name returns `AlreadyExists`.
- `list()` requires `read:secrets` and returns `Vec<SecretMetadata>` in server order. Each entry includes ID, name, hosts, header templates and placeholder. Neither result includes the value.
- `secrets.remove(&saved.id).await?` requires `write:secrets` and a hyphenated UUID. A stopped Box retains its reference, so removal returns `InvalidState` until all consumers are destroyed.

If the credential cannot form a valid authorization header, all three operations
return `BoxliteError::Config` before sending a request. Correct the credential
and try again. If the connection drops after a create request, check the
organization's secret list before retrying because the store may have saved it.

Each request has a 30-second timeout and a 16 MiB response limit. Listing
fails without partial results if a cursor repeats or the operation exceeds
1,000 pages, 64 MiB of JSON or five minutes.

Use bare hostnames or a wildcard such as `*.example.org`. With networking
enabled, a binding also grants HTTPS access to matching hosts outside
`allow_net`. Names such as `api-key` and `API_KEY` select the same credential.
See [organization secrets](../configuration.md#organization-secrets) for
address restrictions, uncertain writes and retries after Box destruction.

Binding by name needs no list request. Only bind
[trusted hosts](../configuration.md#secrets) that keep injected headers private.

### RegistryHandle

The logins a REST server presents when it pulls a private image for a box.
Obtained with `runtime.images()?.registries()?`, which an embedded runtime refuses with
`Unsupported`: it pulls with the logins in `BoxliteOptions::image_registries`.

| Method | Signature | Description |
|--------|-----------|-------------|
| `list` | `async fn list(&self) -> BoxliteResult<Vec<RegistryCredential>>` | Every login the organization holds, oldest first |
| `create` | `async fn create(&self, credential: &NewRegistryCredential) -> BoxliteResult<RegistryCredential>` | Add a login; `AlreadyExists` while one is held for the same registry and prefix |
| `remove` | `async fn remove(&self, id: &str) -> BoxliteResult<()>` | Remove a login; `InvalidState`, naming the boxes, while a box still pulls through it; `NotFound` for an unknown id |

The password goes up once, in the create. `RegistryCredential` has no
password field, and `NewRegistryCredential`'s `Debug` prints it as
`[redacted]`. A prefix is whole path segments ending in `/`: pass `None` in
`NewRegistryCredential::repository_prefix` for the whole registry, which a
returned `RegistryCredential` reports as an empty string. `remove` refuses an
id that is not a UUID with `InvalidArgument` before sending a request.

```rust
use boxlite::runtime::NewRegistryCredential;

let registries = runtime.images()?.registries()?;
let login = registries
    .create(&NewRegistryCredential {
        registry_host: "ghcr.io".into(),
        repository_prefix: Some("acme/".into()),
        username: "acme-bot".into(),
        password: std::env::var("GHCR_TOKEN")?,
    })
    .await?;
for login in registries.list().await? {
    println!("{}/{} as {}", login.registry_host, login.repository_prefix, login.username);
}
registries.remove(&login.id).await?;
```

### CheckpointHandle

Use `runtime.checkpoints()` to manage checkpoint archives. On a local runtime,
operations with valid arguments return `Unsupported`. A REST runtime sends the
same capture request for default and explicit `Disk` options. `Disk` requires a
stopped source box. `Full` requires a running source box and checks
`memory_checkpoints_enabled` with a live `GET /v1/config` before each
`POST /checkpoints`. If the capability is missing or disabled, the client returns
`Unsupported` before the POST. The client verifies that the HTTP 201 response
echoes `kind: "full"`, even while the checkpoint is creating. If the response
does not confirm full capture, `Unsupported` includes the returned checkpoint ID.

| Method | Signature | Description |
|--------|-----------|-------------|
| `create` | `async fn create(&self, source: &str, name: Option<String>) -> BoxliteResult<CheckpointInfo>` | Create a disk checkpoint from a stopped box by ID or name |
| `create_with_options` | `async fn create_with_options(&self, source: &str, name: Option<String>, options: CheckpointOptions) -> BoxliteResult<CheckpointInfo>` | Create a checkpoint with the requested kind |
| `list` | `async fn list(&self) -> BoxliteResult<Vec<CheckpointInfo>>` | List managed checkpoints across all pages |
| `get` | `async fn get(&self, key: &str) -> BoxliteResult<CheckpointInfo>` | Get checkpoint metadata by ID or name |
| `remove` | `async fn remove(&self, key: &str, force: bool) -> BoxliteResult<()>` | Remove a checkpoint by ID or name. `force` suppresses `NotFound` only |

```rust
use boxlite::{CheckpointKind, CheckpointOptions};

let checkpoints = runtime.checkpoints();
let checkpoint = checkpoints
    .create_with_options(
        "source-box",
        Some("backup".into()),
        CheckpointOptions { kind: Some(CheckpointKind::Disk) },
    )
    .await?;
```

### CheckpointOptions

The `kind: Option<CheckpointKind>` field defaults to `None`, which selects disk
capture. REST sends the same request for `None` and `Some(CheckpointKind::Disk)`.

### CheckpointKind

| Variant | Meaning |
|---------|---------|
| `Disk` | Disk data only. The default kind |
| `Full` | Disk data, guest memory, and VM state |
| `Unknown` | An unrecognized kind reported by a server. Creation returns `InvalidArgument` for this variant |

### CheckpointInfo

Checkpoint metadata includes the ID, name, source box ID, creation time, archive
size, state, and optional error reason. In JSON, an omitted `kind` decodes to
`Disk`.

`memory_size_bytes: Option<u64>` reports the archived guest memory size when
available. An omitted size decodes to `None` and a reported zero to `Some(0)`.
Serialization omits `kind` for `Disk` and `memory_size_bytes` for `None`.

### BoxliteOptions

Runtime configuration options.

```rust
pub struct BoxliteOptions {
    /// Home directory for runtime data (~/.boxlite by default)
    pub home_dir: PathBuf,

    /// Registry transport, TLS, search, and auth configuration
    pub image_registries: Vec<ImageRegistry>,

    /// Proxy for image pulls; `None` reads the proxy environment variables
    pub image_registry_proxy: Option<ImageRegistryProxy>,
}

pub struct ImageRegistryProxy {
    /// Proxy URL for `RegistryTransport::Http` registries.
    pub http_proxy: Option<String>,
    /// Proxy URL for `RegistryTransport::Https` registries.
    pub https_proxy: Option<String>,
    /// Comma-separated hosts, domains, IPs, or CIDRs that bypass the proxy.
    pub no_proxy: Option<String>,
}

pub struct ImageRegistry {
    /// Registry host name, optionally including a port. Do not include a URL scheme.
    pub host: String,
    /// `Https` by default; use `Http` for plain HTTP registries.
    pub transport: RegistryTransport,
    /// Disable TLS certificate and hostname verification for HTTPS registries.
    pub skip_verify: bool,
    /// Include this host when resolving unqualified image references.
    pub search: bool,
    /// Anonymous, basic, or bearer token authentication.
    pub auth: ImageRegistryAuth,
}
```

#### Example

```rust
use boxlite::{BoxliteOptions, ImageRegistry, ImageRegistryProxy};
use std::path::PathBuf;

let options = BoxliteOptions {
    home_dir: PathBuf::from("/var/lib/boxlite"),
    image_registries: vec![
        ImageRegistry::https("ghcr.io/myorg").with_search(true),
        ImageRegistry::https("docker.io").with_search(true),
        ImageRegistry::http("registry.local:5000").with_search(true),
        ImageRegistry::https("registry.example.com")
            .with_skip_verify(true)
            .with_basic_auth("user", "password"),
    ],
    image_registry_proxy: Some(ImageRegistryProxy {
        https_proxy: Some("http://proxy.corp.example:3128".into()),
        ..Default::default()
    }),
};
// "alpine" tries ghcr.io/myorg/alpine, then docker.io/alpine,
// then registry.local:5000/library/alpine.
```

---

## Box handle

### LiteBox

Handle to a box instance. Thin wrapper providing access to box operations.

```rust
pub struct LiteBox {
    // ... internal fields
}
```

#### SSH control

`LiteBox::ssh()` returns an owned, cloneable `SshHandle` without starting the box.
It works for local boxes and for REST-backed boxes whose server implements SSH
control, as the local `boxlite serve` does. `enable()` sends a bodyless
`POST /ssh/enable` on REST-backed handles. `configure()` uses the
implicit-start guard of exec, metrics, and file copying. `Configured` and
`Stopped` boxes using image defaults can start implicitly. With an explicit
`BoxOptions.cmd` or `entrypoint`, configuration returns `InvalidState` in these
states; call `start()` first; on a REST server a stopped box with
`auto_resume=false` is refused instead of resumed. `status()`, `enable()` and
`disable()` never start the VM or main command. On valid `Configured` and
`Stopped` local handles, status returns generation zero and empty address and
host identity fields; enable/disable return `InvalidState` without changing saved
state. Running handles use the existing guest, including after attach before
start or runtime recovery. Other lifecycle states return `InvalidState`. These
observations do not prevent concurrent configuration. Deployments without SSH
control answer `NotFound` or `Unsupported`; there is no capability negotiation.

| Method | Signature |
|--------|-----------|
| Configure | `async fn configure(&self, config: SshConfig) -> BoxliteResult<SshStatus>` |
| Enable | `async fn enable(&self) -> BoxliteResult<SshStatus>` |
| Query | `async fn status(&self) -> BoxliteResult<SshStatus>` |
| Disable | `async fn disable(&self) -> BoxliteResult<SshStatus>` |

These types are exported directly from `boxlite`, independently of protobuf:

| Type | Public fields |
|------|---------------|
| `SshConfig` | `listen_address: String`, `host_private_key: String`, `accounts: Vec<SshAccount>` |
| `SshAccount` | `login: String`, `authorized_keys: Vec<String>`, `ca: Option<SshCaConfig>` |
| `SshCaConfig` | `public_key: String`, `principal: String` |
| `SshStatus` | `enabled: bool`, `generation: u64`, `listen_address: String`, `host_public_key: String`, `host_key_fingerprint: String` |

Complete configuration fields are explicit. Configure enables SSH and disconnects
existing clients. Enable uses saved credentials, errors when none exist, and
preserves healthy connections. Automatic key generation is a CLI-only convenience;
the Rust SDK has no setup method.
The guest persists credentials on the container disk; port forwarding is separate. All types are
`Clone + Debug + Send + Sync`;
configuration Debug output redacts credentials, and status supports `PartialEq + Eq`.
The configuration types implement `Deserialize` but not `Serialize`;
`SshStatus` implements `Serialize` + `Deserialize`. Unknown fields are refused in
the configuration, account, and CA objects (not in `SshStatus`), and the
[OpenAPI schema](../../../openapi/box.openapi.yaml) owns the wire shape.

For a local box, after VM and container startup each operation has a total
15-second budget: the guest's 10-second cleanup limit plus 5 seconds for
communication and scheduling. Obtaining the SSH interface, connection setup,
queueing, and the RPC consume this same budget, so delays can leave less than
10 seconds for guest cleanup. Local runtime shutdown rejects new operations
and cancels interface acquisition, container startup, and RPCs. For detached
boxes, in-progress VM initialization finishes publishing `Running` before
cancellation is returned, preserving recovery; non-detached auto-started boots
are cancelled and rolled back.
Operations are not retried. Cancellation/timeout cannot guarantee
rollback. Invalidated handles return `Stopped`; drop all references to the old box
and obtain a fresh handle with `runtime.get()`. After a single-box `stop()`,
call `runtime.get()` on the same runtime; after `runtime.shutdown()`, once any
in-progress initialization finishes, drop the old `BoxliteRuntime` along with
all of its clones, box handles, and SSH handles to release the home directory
lock, then open a new `BoxliteRuntime` on the same home directory before calling
`runtime.get()` to recover a detached box (handles from the shut-down runtime
inherit its cancelled token). `BoxliteRuntime::default_runtime()` returns a
`'static` singleton that retains the home directory lock until process exit, so
reopening that home after `runtime.shutdown()` requires a new process; for
same-process recovery, use an owned runtime from `BoxliteRuntime::new()` or
`BoxliteRuntime::with_defaults()`. Recovered stopped boxes with an explicit main
command still require `start()` before `configure()`. Guest
`InvalidArgument`, `FailedPrecondition`, and `Unimplemented` map to `InvalidArgument`, `InvalidState`, and `Unsupported`; other RPC failures,
including guest `DeadlineExceeded`, map to `BoxliteError::Rpc` and retain operation
and gRPC status context. Missing response status is `Internal`.

A REST-backed `SshHandle` sends `POST`, `GET`, and `DELETE` to
`/v1/boxes/{box_id}/ssh` (`/{prefix}/boxes/{box_id}/ssh` with a path prefix
set), plus a bodyless `POST` to the corresponding `/ssh/enable` route.
Each call is one request — every accepted configure restarts the guest
listener, so neither layer retries it — and errors cross the standard
`BoxliteError::http()` envelope (for example an upstream guest failure comes
back as `503 upstream_unavailable`, which the client reports as `Portal`).

See the [SSH guide](../../guides/ssh.md) for an implicit-start example, the
HTTP contract, reconfiguration, disable, and generation semantics.

#### Methods

| Method | Signature | Description |
|--------|-----------|-------------|
| `id` | `fn id(&self) -> &BoxID` | Get box ID |
| `name` | `fn name(&self) -> Option<&str>` | Get optional box name |
| `info` | `async fn info(&self) -> Result<BoxInfo>` | Get box info (no VM init) |
| `ssh` | `fn ssh(&self) -> SshHandle` | Control SSH (local or REST-backed); only configure may implicitly start or resume the box |
| `network` | `fn network(&self) -> NetworkHandle` | Get box-scoped policy and tunnel operations |
| `start` | `async fn start(&self) -> BoxliteResult<()>` | Start the box |
| `resize` | `async fn resize(&self, options: ResizeOptions) -> BoxliteResult<BoxResources>` | Query resources, grow the root disk, or adjust CPU or memory |
| `run` | `async fn run(&self, command: BoxCommand) -> BoxliteResult<Execution>` | Run command |
| `metrics` | `async fn metrics(&self) -> BoxliteResult<BoxMetrics>` | Get box metrics |
| `stop` | `async fn stop(&self) -> BoxliteResult<()>` | Stop the box |
| `executions` | `fn executions(&self) -> ExecutionsHandle` | Live session inventory and control recovery; never boots a box |
| `mount` | `fn mount(&self) -> MountHandle` | Manage persistent mounts of host directories and managed volumes on a local native box |
| `attach` | `async fn attach(&self, options: AttachOptions) -> BoxliteResult<Execution>` | Attach to init or a named live session; only one output reader is allowed |

#### Synchronous exec

`LiteBox::exec_sync(command)` waits for the command to finish and returns its
exit code and bounded stdout/stderr. Use `exec_sync_with_limit(command, bytes)`
to change the capture limit per stream (default 1 MiB). The timeout defaults to
30 seconds and must be between 0.1 and 300 seconds inclusive. The same deadline
covers starting the command, waiting for exit, and collecting output. Each
stream's `*_truncated` flag reports bytes lost to either the capture limit or
the guest output buffer. Sync exec does not support TTY or stdin input: the
command receives EOF on stdin. Over HTTP, an out-of-range timeout or non-null
inline `stdin` returns `400`.

For REST boxes, the SDK requires `capabilities.sync_exec_enabled: true` from
`GET /v1/config` and caches that configuration per API client. If the flag or
capabilities object is absent, or the flag is false, the SDK returns
`BoxliteError::Unsupported` without sending the exec request. A command that
specifies a `user` still checks `exec_user_enabled` against the live server.
If the server unexpectedly returns `201 Created`, it started an asynchronous
execution. The SDK reports its execution ID when available; do not blindly
retry the command.

#### Online CPU resize

On local Linux x86_64 with the Native VMM and a hotplug-capable
kernel, set `BoxOptions.max_cpus` at creation to reserve capacity up to 64.
When omitted, Native Linux x86_64 reserves `max(initial_vcpus, min(host_cpus, 8))`
so boxes can scale CPU online without extra creation flags. Larger reservations
increase startup and snapshot costs.

Omit `max_cpus` for remote boxes. The Rust REST runtime rejects an explicit
value with `Unsupported` before `create` or `get_or_create` sends a request.

[Full checkpoints](#exportoptions) preserve the CPU grant and reserved capacity.

For example, a box with `cpus: Some(1.5)` and `max_cpus: Some(4)` starts with
two online vCPUs. A single `resize()` call can combine `cpus`, `memory_mib`,
and `disk_size_gb` on a running or stopped/configured box; dimensions execute
sequentially in the order `memory → CPU → root disk`, persisting each completed
dimension immediately so partial progress stays truthful if a later step fails.
On stopped or configured boxes, CPU and memory overrides persist for the next
boot and root disk growth expands `disk.qcow2` offline (expanded inside the
guest on next `start()`).

`start()` can return while the container is still starting. Wait for a
successful guest operation such as `exec()` before the first CPU resize.

```rust,no_run
use boxlite::ResizeOptions;

# async fn example(bx: &boxlite::LiteBox) -> boxlite::BoxliteResult<()> {
let result = bx.resize(ResizeOptions {
    cpus: Some(3.5),
    ..Default::default()
}).await?;
assert_eq!(result.cpus.unwrap().cores(), 3.5);
assert_eq!(result.max_cpus, 4);
# Ok(())
# }
```

BoxLite rounds up the online count and sets the guest and jailer CPU time
budgets in increments of 0.001 cores, with a minimum of 0.125.
A 3.5-core request gives four online vCPUs and 350000 µs per 100000 µs
period, subject to the existing `max_cpu_time` cap.

With the jailer enabled, the host must delegate the cgroup v2 CPU controller
and allow the shim to join the box cgroup. Without the jailer only whole
cores are supported. Privileged containers and workloads with `SYS_ADMIN`
cannot resize CPUs.

```text
Grow   → grant vCPUs → set guest quota and online CPUs → set host quota → save
Shrink → set guest quota and online CPUs → retire vCPUs → set host quota → save
```

The SDK sends one guest request and skips the VMM resize when the rounded
target matches the live vCPU count. The host quota applies only with the jailer enabled.

Use `bx.resize(ResizeOptions::default())` to read the last saved CPU allocation.
Restart and disk copies use that allocation and preserve the original ceiling.
Cancelling the caller's wait leaves the operation running.

A failed or timed-out resize can leave the live CPU count or quotas different
from the saved allocation. For example, the guest may have four CPUs online
while the saved count is still two if persistence failed.

Each CPU resize asks the VMM how many vCPUs currently have workers.
In this example, a request for three cores takes the fourth CPU offline
in the guest before the VMM retires its worker.

The query does not cancel timed-out operations. If an earlier operation
may still be running, restart the box to restore its saved allocation.

#### Online disk growth

`ResizeOptions::disk_size_gb` is an absolute capacity in binary GiB, from 1 through 1024.
On Linux x86_64, the default Rust build supports this operation for boxes running on the native VMM.
Shrinking is rejected.

Its kernel needs `CONFIG_BLK_DEV_WRITE_MOUNTED=y` for the guest's `resize2fs`; the [native kernel build](../../../src/vmm/boot/README.md#how-it-works) includes it.

```rust,no_run
use boxlite::ResizeOptions;

# async fn example(bx: &boxlite::LiteBox) -> boxlite::BoxliteResult<()> {
let current = bx.resize(ResizeOptions::default()).await?;
let grown = bx.resize(ResizeOptions { disk_size_gb: Some(20), ..Default::default() }).await?;
assert_eq!(grown.disk_size_gb, 20);
# Ok(())
# }
```

An empty request reads the current virtual capacity from the image.
For an explicit request, the shim confirms the requested capacity and the guest runs `resize2fs`.
The guest reaps the resize command alongside other executions, so their exit results remain available during filesystem growth.

The runtime saves the target in box state after both steps succeed. The creation option keeps its original value.

The operation continues in the runtime if the caller drops its waiting future.

Resize serializes with stop and disk-copy operations; a handle from an earlier VM run is rejected.

If the device reply is lost or times out, the result is unknown and the previously saved target is retained. Retry the same absolute target or query the current image capacity.

After shim confirmation, a filesystem or state write failure reports partial completion and retains the prior saved target.
Retrying the same target repeats device confirmation and filesystem growth before saving the target.
An older guest without the RPC returns `Unsupported` with the partial-completion context.

Restarting with an existing root disk preserves its filesystem and saved target.
Retry an interrupted grow with the same target after the box is running.

A fresh overlay uses the larger of the effective target and the base image capacity.
The effective target is the saved resize target when present, or the creation option otherwise.

Clone options and export manifests carry the latest saved disk target.
Their copied images retain the virtual capacity captured by each operation.

The shim's configured or inherited `RLIMIT_FSIZE` soft limit can restrict growth.

Other engines and remote backends return `Unsupported`; this API is not exposed through REST, CLI or other SDKs.

#### ExportOptions

`ExportOptions::default()` exports disks only. Set `include_memory: true` or
use `ExportOptions::full()` to request a full checkpoint. Local full export
requires a running Native Linux x86_64 box and the original VM launch handle.

For example, shrink a four-CPU box to two CPUs and export it. The restored
box starts with two workers and can grow back to four. Linux retains the
online CPU set it had at export, which may be smaller than the worker grant.

Checkpoints with parked CPUs use Native state V4. Older runtimes can import
the archive but fail when starting the box.

To use an older runtime, grant
all reserved CPUs on the source and export again. Full grants keep the V2
format without virtio-mem and V3 with virtio-mem.

REST full export returns `Unsupported` without sending a request.

`ArchiveManifest` is the disk-only manifest type (it does not carry a
`memory_checkpoint` field). `FullCheckpointManifest`
(`FullCheckpointManifest::FORMAT_VERSION = 1`) and `MemoryCheckpointMetadata`
(carrying `memory_size_bytes`, `engine` (`"native"`), `platform`,
`container_id`, `state_checksum` using `sha256:`, `state_size_bytes`,
`memory_checksum` using `sparse-sha256:`, optional `guest_rootfs_checksum`
(omitted for initramfs native checkpoints), and optional
`outbound_disabled`) are separate types for full memory checkpoint manifests;
all three are exported at the crate root.
Disk-only import rejects `format: "full"`
manifests, as well as legacy draft `version: 8` or legacy manifests with
non-null `memory_checkpoint`, with `Unsupported` during preflight (`format:
"disk"` manifests with any `memory_checkpoint`, including `null`, are rejected
as invalid format); disk-only archives are supported through v7. See
[Box archive formats](../../concepts/storage.md#box-archive-formats).

Rust source migration: replace `ExportOptions {}` with `ExportOptions::default()`
for disk-only export.

#### Online memory resize

Local Linux x86_64 native Boxes enable online memory resize automatically with an internal default ceiling of `min(boot_mib * 8, 32768)` MiB, rounded down to 128 MiB increments from boot RAM (for example, 512 MiB → 4096 MiB, 1024 MiB → 8192 MiB).
When less than 128 MiB remains below the local ceiling, the Box keeps its boot RAM until the next cold start.
Use the [qualified BoxLite ELF kernel](../../../src/vmm/boot/README.md) and a guest agent with memory observation and container cgroup limit update support.

A custom kernel without automatic memory onlining can still boot normally when there is no prior completed resize target to restore; calling `resize` with a `memory_mib` target returns `Unsupported`.

Targets below 128 MiB and misaligned online increments return `InvalidArgument`.
For a valid target outside the running VM's range, `InvalidState` indicates that you can stop the Box, resize it, then start it again.

This example uses a Box that boots with 512 MiB (default ceiling 4096 MiB).

```rust,no_run
use boxlite::ResizeOptions;

# async fn example(bx: &boxlite::LiteBox) -> boxlite::BoxliteResult<()> {
let resources = bx.resize(ResizeOptions {
    memory_mib: Some(1024),
    ..Default::default()
}).await?;
assert_eq!(resources.memory_mib, Some(1024));
assert_eq!(resources.plugged_hotplug_memory_mib, Some(512));
# Ok(())
# }
```

The container's cgroup `memory.max` starts at `memory_mib`, updates automatically when an online grow or shrink converges, and is set to the restored target on restart.
Usable guest memory also depends on current VM capacity and kernel overhead.

Host address-space limits apply as the VMM maps memory for each grow.
If a mapping fails, the grow can remain incomplete and the last completed target is retained.
Host cgroup limits also apply when guest workloads touch the newly mapped memory.

An empty request reports the current disk capacity (`disk_size_gb`), and when online memory resize is enabled, the last completed memory total (`memory_mib`), requested target (`requested_memory_mib`), plugged hotplug memory (`plugged_hotplug_memory_mib`), and pending target (`pending_memory_mib`).
A shrink can remain incomplete while the guest uses too much memory or KVM retains an empty mapping.

If the 60-second operation times out, query progress and retry the same target.
The guest may wait longer than one API deadline between unplug attempts.
A different target is rejected while an earlier target remains incomplete.

A fresh VM restores only the last completed target before starting the workload.
Directories added through [MountHandle](#mounthandle) are also restored at startup.

| Event | Durable state | Next action |
|---|---|---|
| Target accepted | The runtime saves the pending target before sending it to the VMM. | Wait for the VMM and guest to agree. |
| Deadline expires | The pending target and last completed target are retained. | Query progress or retry the same target. |
| Memory converges | After the VMM, guest, and container cgroup `memory.max` all converge, the runtime saves the completed target and clears pending (a cgroup limit failure retains `pending_memory_mib` for idempotent retry of the same target). | Request another target if needed. |
| Fresh VM starts | The runtime reads the last completed target from the prior run. | Restore it before starting the workload. |

Use `..Default::default()` in `BoxOptions` and `ResizeOptions` literals that omit optional fields.
Use `..` when destructuring only part of a resource result.

#### ExecutionsHandle

`LiteBox::executions()` returns an owned, cloneable `ExecutionsHandle` without
starting the box.

| Method | Signature | Description |
|--------|-----------|-------------|
| `list` | `async fn list(&self) -> BoxliteResult<Vec<ExecutionInfo>>` | Snapshot live guest sessions, including init; never boots a box |
| `get` | `async fn get(&self, execution_id: &str) -> BoxliteResult<Execution>` | Recover control and wait for a known session without taking its output reader |

`executions().list()` is a live-process inventory, not history: sessions disappear
once the guest reaper records their exit, before registry cleanup. Existing wait
status/output may remain available in bounded guest retention after a session
disappears from the list. Calling it on a created or stopped box returns an
empty vector and does not start or restart the box. A paused box returns an
invalid-state error instead of claiming its sessions disappeared.
`ExecutionInfo` carries the canonical guest execution ID, argv, Unix-millisecond
spawn time, PTY flag, and `is_main_session`.

`executions().get(id)` returns a control-only handle (no stdin/stdout/stderr).
The local runtime verifies the ID against the live guest inventory; a
REST-backed runtime asks the server's by-id endpoint, so a retained terminal
session can still be recovered after it leaves the inventory. Its `wait`,
`kill`, `signal`, and PTY resize methods remain usable while another handle
owns output.
To recover streams after a client process exits, call
`attach(AttachOptions::execution(id))`; an existing reader is reported as a
conflict rather than silently returning no output.

#### MountHandle

`LiteBox::mount()` returns an owned, cloneable `MountHandle`. Mounts of host
directories and of the local runtime's managed volumes require the local Linux
x86_64 native engine and a container configured without `CAP_SYS_ADMIN`.

REST runtimes expose the same four methods against a local `boxlite serve`
with `runtime_mounts_enabled`: `source` names a directory on the server host,
and `managed_volume` a managed volume of the server's local runtime, by id or
name, with `source` omitted.
See the [local REST contract](../../../src/cli/src/commands/serve/README.md#runtime-directory-mounts).
JSON mount details use lowercase state names, while SQLite keeps its existing
state representation.

| Method | Signature | Description |
|--------|-----------|-------------|
| `add` | `async fn add(&self, options: MountOptions) -> BoxliteResult<MountInfo>` | Save a host directory, a managed volume, or one directory of a managed volume, and deliver it immediately if the container is running |
| `remove` | `async fn remove(&self, target: impl AsRef<Path>) -> BoxliteResult<()>` | Remove a declaration and lazily detach its live mount |
| `list` | `async fn list(&self) -> BoxliteResult<Vec<MountInfo>>` | Read saved mounts and current delivery progress |
| `get` | `async fn get(&self, target: impl AsRef<Path>) -> BoxliteResult<Option<MountInfo>>` | Read one entry by normalized container path, or `None` if absent |

`MountOptions` names exactly one source: an absolute host directory in
`source`, or a managed volume of the local runtime in `managed_volume`, by id
or by name. With both or neither it returns `InvalidArgument`. With a
managed volume, `sub_path` selects one existing directory inside it instead
of the whole volume; with a host directory, an empty `sub_path`, or one that
is absolute or contains `..`, it returns `InvalidArgument`. A `sub_path`
directory that does not exist returns `NotFound`; one that passes through a
symbolic link or a non-directory returns `InvalidArgument`. A volume
that is neither an existing id nor a name returns `NotFound`, and the entry
`add` returns names the volume by its id and keeps `sub_path` as given.
Either way it takes a UTF-8 target below `/` and
`read_only`, using the same `Options` naming as snapshot, clone, and export.
The target may omit intermediate directories and must exclude
`..`. A directory added at runtime, and a saved one at its next start, lands
on a target the guest creates when missing; a target with entries, or one
reached through a symbolic link, is refused. Adding at an occupied target
returns `InvalidState`, and so does a target with another mount below it: the
new mount would cover that one. A target below an existing mount is allowed.
A target at, below or above `/proc`, `/dev`, `/sys` or `/tmp` returns
`InvalidArgument`: the container mounts those itself. A source that is, holds
or lies inside a delivered directory returns `InvalidState`, and so does a
volume the box already mounts, in either creation format or through `add`,
whatever `sub_path` either mount uses: the
next start delivers each declaration as its own share, refuses overlapping
ones, and mounts a volume once. The error names the target the volume is
mounted at.

A managed volume stays protected from deletion while a box declares it or the
current VM has delivery or cleanup in progress. Adding a volume establishes
that reference atomically with respect to deletion: if deletion wins first,
the add returns `NotFound`. Pending progress releases its reference after
cleanup or when that VM run ends.

On a stopped or newly created box, `add` returns `Configured` and leaves the
box idle. The next start delivers each saved mount before the first user
process runs. A delivery failure identifies the target, and so does a start
that finds a saved directory which would cover a mount applied before it or
which a mount applied after it would cover, or which shares a mount with
another directory through an image link or two spellings of one target. You
can remove its declaration even if the host directory has disappeared; the
target is then free for good. Directory binds and managed volumes from either
creation format, `BoxOptions.volumes` or `BoxOptions.mounts`, belong to the
same declarations: `list` and `get` report a volume by its id and its
`sub_path`, and `remove` takes it like
any other mount. A declared volume or `sub_path` directory that no longer
exists is reported by the
next start, which names the volume; the declaration stays until removed. A
clone or an export carries every committed `add` and `remove`.

A box created with `BoxOptions.volumes` keeps that persisted format. When a
saved `sub_path` mount would otherwise lose its directory at the next start,
that start delivers the box's volumes as typed mounts instead; nothing on disk
changes. A cloud volume mount cannot become a typed mount. While the box
keeps one, the next start, clone or export returns `InvalidState` and names
it. Remove it or the saved `sub_path` mount to boot again.

A guest agent or kernel that cannot record mounts still starts a box whose
mounts were all created with it: they are delivered without a record, so
`remove` asks for a stop. A box with a mount added at runtime does not start
there until that declaration is removed while the box is stopped.

On a running box, `add` returns `Mounted` after guest confirmation and the
SQLite commit. `remove` returns `()` after the guest detaches the mount, the
shim retires its export and the runtime commits the removal. Open file and
directory descriptors stay usable. Remove nested mounts deepest first: while
one sits below the target, `remove` returns `InvalidState` and the entry is
again what the removal found: `Mounted`, or `Preparing` for an interrupted
add. A mount the box was created with below the target, such as a file bind,
keeps the directory mounted until the box stops. After success `get(target)`
returns `None` and a second `remove(target)` returns `NotFound`.

`list` and `get` read the last SQLite commit while delivery is in flight.
`Preparing` identifies a pending add and `Detaching` identifies pending cleanup.
You can retry incomplete cleanup by target while the same VM is running.

An admitted running change finishes independently of its caller's wait.
Dropping its future neither undoes a commit nor proves that an unconfirmed
guest operation was cancelled.

Once that VM stops, only committed declarations determine the next boot. If a
reply was lost, a fresh handle's `get` returns `Configured` for a committed
add or an uncommitted removal. It returns `None` for an uncommitted add or a
committed removal. Each new VM confirms the mounts it actually delivered.

A running change starts the container first, as any live operation does. A
paused box returns `InvalidState` on a change.

#### Example

With an existing host directory `/srv/project` and a newly created native box
configured with `auto_delete: Some(0)`, save a read-only workspace and start it.

```rust
let mounts = litebox.mount();
let info = mounts
    .add(MountOptions {
        source: "/srv/project".into(),
        target: "/workspace".into(),
        read_only: true,
        managed_volume: None,
        sub_path: None,
    })
    .await?;
assert_eq!(info.state, MountState::Configured);
litebox.start().await?;
assert_eq!(mounts.get("/workspace").await?.unwrap().state, MountState::Mounted);
mounts.remove("/workspace").await?;
assert!(mounts.get("/workspace").await?.is_none());

// A managed volume, by name, while the box runs.
let volume = runtime.volumes()?.create(Some("data")).await?;
let info = mounts
    .add(MountOptions {
        source: "".into(),
        target: "/data".into(),
        read_only: false,
        managed_volume: Some("data".into()),
        sub_path: None,
    })
    .await?;
assert_eq!(info.managed_volume.as_deref(), Some(volume.id.as_str()));
assert_eq!(info.state, MountState::Mounted);
// A `sub_path` directory must already exist: create this one through the
// whole-volume mount before removing it.
let mut mkdir = litebox
    .run(boxlite::BoxCommand::new("mkdir").arg("-p").arg("/data/team/backend"))
    .await?;
mkdir.wait().await?;
mounts.remove("/data").await?;

// One directory of the volume.
let info = mounts
    .add(MountOptions {
        source: "".into(),
        target: "/work".into(),
        read_only: false,
        managed_volume: Some("data".into()),
        sub_path: Some("team/backend".into()),
    })
    .await?;
assert_eq!(info.sub_path.as_deref(), Some("team/backend"));
assert_eq!(info.state, MountState::Mounted);
```

#### Lifecycle

- `start()` initializes VM for `Configured` or `Stopped` boxes
- Idempotent: calling on `Running` box is a no-op
- `run()` implicitly calls `start()` if needed
- `stop()` terminates the VM. With default options a local runtime then removes the box;
  `auto_delete: Some(0)` keeps it

#### Example

```rust
let litebox = runtime.create(BoxOptions::default(), None).await?;

// Start explicitly (optional, run does this automatically)
litebox.start().await?;

// Check metrics
let metrics = litebox.metrics().await?;
println!("CPU: {:?}%", metrics.cpu_percent());

// Stop when done
litebox.stop().await?;
```

### BoxInfo

Public metadata about a box (returned by list operations).

```rust
pub struct BoxInfo {
    /// Unique box identifier (ULID)
    pub id: BoxID,

    /// User-defined name (optional)
    pub name: Option<String>,

    /// Current lifecycle status
    pub status: BoxStatus,

    /// Creation timestamp (UTC)
    pub created_at: DateTime<Utc>,

    /// Last state change timestamp (UTC)
    pub last_updated: DateTime<Utc>,

    /// Process ID of VMM subprocess (None if not running)
    pub pid: Option<u32>,

    /// Image reference or rootfs path
    pub image: String,

    /// Allocated CPU count
    pub cpus: f64,

    /// Allocated memory in MiB
    pub memory_mib: u32,

    /// VMM running this box (`Some(...)` locally; `None` over REST)
    pub vmm: Option<VmmKind>,

    /// Current network configuration and resolved local publications
    pub network: Option<NetworkInfo>,

    /// User-defined labels
    pub labels: HashMap<String, String>,
}

pub struct OutboundNetworkInfo {
// (InboundNetworkInfo has the same shape)
    pub mode: NetworkMode,
    pub allow_net: Vec<String>,
}

pub struct NetworkInfo {
    pub outbound: OutboundNetworkInfo,
    pub inbound: InboundNetworkInfo,
    pub published_ports: Option<Vec<PublishedPort>>,
    // Deprecated mirrors of `outbound`, kept so pre-split readers keep
    // compiling. Build with `NetworkInfo::new` so they cannot disagree.
    pub mode: NetworkMode,
    pub allow_net: Vec<String>,
}

pub struct PublishedPort {
    pub guest_port: u16,
    pub host_ip: String,
    pub host_port: u16,
    pub protocol: PortProtocol,
}
```

`network: None` means network information is unavailable, such as metadata from
a REST server that predates the `network` field. A current server reports both
directions for a remote box, so `info().network` carries the cloud box's
outbound and inbound policy. Within `NetworkInfo`, `published_ports: None`
means the current handle does not know the lifecycle's publications, which is
always the case over REST: host bindings never travel on the wire.
`Some(vec![])` means there are no active publications, and a populated vector
contains concrete active local bindings. `PortSpec` remains the request type;
resolved output uses `PublishedPort` so every reported host port is concrete.

`LiteBox::info()` has no synchronous snapshot variant. Local metadata reads report
bindings captured when this handle started or reattached the box; REST metadata
reads fetch the current server record. A newly loaded local running box has no
live binding data yet, so `info()`, `get_info()`, or `list_info()` may report
`published_ports: None` until an operation requiring live state reattaches it.

### BoxStatus

Lifecycle status of a box.

```rust
pub enum BoxStatus {
    /// Cannot determine state (error recovery)
    Unknown,

    /// Created and persisted, VM not started
    Configured,

    /// Running and accepting commands
    Running,

    /// Shutting down gracefully (transient)
    Stopping,

    /// Not running, can be restarted
    Stopped,
}
```

#### Methods

| Method | Signature | Description |
|--------|-----------|-------------|
| `is_active` | `fn is_active(&self) -> bool` | True if VM process running |
| `is_running` | `fn is_running(&self) -> bool` | True if Running |
| `is_configured` | `fn is_configured(&self) -> bool` | True if Configured |
| `is_stopped` | `fn is_stopped(&self) -> bool` | True if Stopped |
| `is_transient` | `fn is_transient(&self) -> bool` | True if Stopping |
| `can_start` | `fn can_start(&self) -> bool` | True if Configured or Stopped |
| `can_stop` | `fn can_stop(&self) -> bool` | True if Running |
| `can_remove` | `fn can_remove(&self) -> bool` | True if Configured, Stopped, or Unknown |
| `can_run` | `fn can_run(&self) -> bool` | True if Configured, Running, or Stopped |

#### State machine

```text
create() → Configured (persisted to DB, no VM)
start()  → Running (VM initialized)
stop()   → Stopped (VM terminated); a local runtime removes it unless auto_delete is Some(0)
```

### BoxState

Dynamic box state (changes during lifecycle).

```rust
pub struct BoxState {
    /// Current lifecycle status
    pub status: BoxStatus,

    /// Process ID (None if not running)
    pub pid: Option<u32>,

    /// Container ID (64-char hex)
    pub container_id: Option<ContainerID>,

    /// Last state change timestamp (UTC)
    pub last_updated: DateTime<Utc>,

    /// Lock ID for multiprocess-safe locking
    pub lock_id: Option<LockId>,
}
```

---

## Network tunnels

| Operation | Signature | Description |
|-----------|-----------|-------------|
| Get handle | `LiteBox::network(&self) -> NetworkHandle` | Get box-scoped network operations |
| Update inbound | `NetworkHandle::update_inbound(InboundNetworkConfig).await -> BoxliteResult<()>` | Replace inbound mode; cloud only |
| Update outbound | `NetworkHandle::update_outbound(OutboundNetworkConfig).await -> BoxliteResult<()>` | Replace outbound mode and allowlist |
| Tunnel | `async fn tunnel(&self, target: SocketAddr, options: TunnelOptions) -> BoxliteResult<BoxTunnel>` | Prepare a one-shot tunnel to a TCP service; `target` must be localhost (`127.0.0.1:3000`) or the guest IP for now. `TunnelOptions::default()` is public, `TunnelOptions { is_public: false }` requests a private cloud tunnel |
| Token | `BoxTunnel::token(&self) -> Option<&str>` | Full on creation, masked on later preparations; `is_public()` reports the mode |
| Revoke | `async fn revoke_tunnel(&self, port: u16) -> BoxliteResult<()>` | Withdraw the port's tunnel; a no-op on a local box |
| Domains | `BoxliteRuntime::domains(&self) -> BoxliteResult<DomainHandle>` | `list().await -> DomainList` returns full `hostname` values, no short `name`, and quota fields (`limit`/`used`/`remaining`/`min_length`). `target` is `None` while unbound. `bind(domain, &DomainTarget::Box { box_ref, port }).await` requires an owned full hostname; request new names in Dashboard > Domains first; `unbind(hostname).await` requires the full hostname and retains ownership. `DomainTarget::App { app_ref }` binds the App’s `main` environment; the REST target also accepts an explicit `environment`. REST only; see [Domains](../../concepts/networking.md#domains). |
| Forward | `async fn BoxTunnel::forward(self, listen: SocketAddress) -> BoxliteResult<TunnelForwarder>` | Consume the tunnel into a TCP or Unix listener |
| Inspect | `BoxTunnel::uri(&self) -> Option<&str>` | Read the prepared public URL; `None` for a local box |
| Descriptor | `BoxConnection::raw_fd(&self) -> Option<RawFd>` | Borrowed fd; `None` for a remotely served connection |
| Take fd | `BoxConnection::into_fd(self) -> BoxliteResult<OwnedFd>` | Consume the connection and own its descriptor |
| Connect | `async fn BoxTunnel::connect(self) -> BoxliteResult<BoxConnection>` | Consume the prepared tunnel into its byte stream |
| Split | `BoxConnection::into_split(self) -> (BoxReader, BoxWriter)` | Halves that read and write concurrently |
| Half-close | `BoxWriter::shutdown(&mut self) -> BoxliteResult<()>` | Signal EOF; a peer that already hung up is success, not an error |

`BoxTunnel` remains one-shot: choose either `connect()` or `forward()`. A
forwarder opens fresh connections against the prepared declaration and never
prepares again, so connecting cannot reopen a revoked tunnel.
This differs from `BoxOptions.ports`, which publishes a local port for
the lifetime of the box.

`TunnelForwarder::local_addr()` reports the canonical bound address, while
repeatable `wait()` and `close()` share the listener's cached terminal result.
Dropping the final handle requests cancellation.

---

## Command execution

### Runtime logs

Call `LiteBox::configure_runtime_logs(true)` on a fresh local handle before starting it.
The call arms one receiver for the next boot through that handle, including implicit
boot by `exec`. It does not start the VM. Passing `false` cancels a pending subscription
and returns `None`. Logging defaults to off.

For example, given a configured box whose main command prints a message and exits,
count its stdout bytes without attaching.

```rust
use boxlite::litebox::logs::{LogOutput, LogRecord};

let mut logs = handle.configure_runtime_logs(true).await?.unwrap();
handle.start().await?;
let mut bytes = 0;
while let Some(frame) = logs.recv().await {
    let frame = frame?;
    if frame.main
        && let Some(LogRecord::Output(output)) = frame.event
        && let Some(LogOutput::Stdout(chunk)) = output.event
    {
        bytes += chunk.data.len();
    }
}
println!("Received {bytes} stdout bytes");
```

The receiver includes non-TTY main, ordinary exec and SSH command output.
PTYs, SSH shells, SFTP and Unix socket forwarding are excluded.
The stream omits argument and environment metadata. Treat output as sensitive.

- Track byte offsets separately for each execution ID and stream. A jump from 4 to 12 indicates eight missing bytes.
- When output capture succeeds, each open stream ends with an empty frame carrying `total_bytes`. Check this value even when no data arrived; if `Exit.output_failed` is set, treat missing totals as incomplete.
- `Exit` reports shell status, elapsed milliseconds and read failure. `Skipped` counts executions omitted at the concurrent reader limit.

Each cursor reads the existing 1 MiB execution ring and feeds a shared bounded drop-oldest local queue (64-frame soft cap for data frames, 256-frame hard cap for control frames). A noisy execution or stalled consumer can lose old data frames without blocking shutdown; if control or exit frames exceed the hard cap, the next `recv()` returns an error reporting the drop count.
After a process exits, the guest waits up to 500 ms for open inherited pipes to reach EOF before reporting `output_failed = true`, and waits up to two seconds for the host to accept the final frames during shutdown.
A successful handoff means local queue delivery. Persist data separately if needed.

A second pending subscription or configuration after boot returns an error.
Memory checkpoint restore returns `Unsupported` because the resumed guest skips `Container.Init`; disk restore supports reconfiguration before boot.
An unsupported guest reports an error through the receiver and boot continues.
Dropping the receiver stops observation. Reconfigure on a fresh handle for each restart,
disk restore or clone. A live snapshot leaves the source receiver intact.

### BoxCommand

Command builder for running programs in a box.

```rust
use boxlite::BoxCommand;
use std::time::Duration;

let cmd = BoxCommand::new("python3")
    .args(["-c", "print('hello')"])
    .env("PYTHONPATH", "/app")
    .timeout(Duration::from_secs(30))
    .working_dir("/workspace")
    .user("nobody")
    .tty(true);
```

#### Builder methods

| Method | Signature | Description |
|--------|-----------|-------------|
| `new` | `fn new(command: impl Into<String>) -> Self` | Create command |
| `arg` | `fn arg(self, arg: impl Into<String>) -> Self` | Add single argument |
| `args` | `fn args<I, S>(self, args: I) -> Self` | Add multiple arguments |
| `env` | `fn env(self, key: impl Into<String>, val: impl Into<String>) -> Self` | Set env var |
| `timeout` | `fn timeout(self, timeout: Duration) -> Self` | Set run timeout |
| `working_dir` | `fn working_dir(self, dir: impl Into<String>) -> Self` | Set working directory |
| `user` | `fn user(self, user: impl Into<String>) -> Self` | Set execution user (e.g., `"nobody"`, `"1000:1000"`) |
| `tty` | `fn tty(self, enable: bool) -> Self` | Enable pseudo-terminal |

An unknown user or group fails the exec with `BoxliteError::InvalidArgument`
(HTTP 400 over REST) and the command does not run. Over REST, a command with a
`user` first re-reads `exec_user_enabled` from `GET /v1/config` (uncached); a
server that does not advertise it gets `BoxliteError::Unsupported` and no exec
request, because it would otherwise run the command as the box default user.

### Execution

Handle to a running command.

```rust
use boxlite::BoxCommand;
use futures::StreamExt;

let mut run_handle = litebox.run(BoxCommand::new("ls").arg("-la")).await?;

// Read stdout as stream
let mut stdout = run_handle.stdout().unwrap();
while let Some(line) = stdout.next().await {
    println!("{}", line);
}

// Wait for completion
let status = run_handle.wait().await?;
println!("Exit code: {}", status.exit_code);
```

#### Methods

| Method | Signature | Description |
|--------|-----------|-------------|
| `id` | `fn id(&self) -> &ExecutionId` | Get run ID |
| `stdin` | `fn stdin(&mut self) -> Option<ExecStdin>` | Take stdin stream (once) |
| `stdout` | `fn stdout(&mut self) -> Option<ExecStdout>` | Take stdout stream (once) |
| `stderr` | `fn stderr(&mut self) -> Option<ExecStderr>` | Take stderr stream (once) |
| `wait` | `async fn wait(&mut self) -> BoxliteResult<ExecResult>` | Wait for completion |
| `kill` | `async fn kill(&mut self) -> BoxliteResult<()>` | Send SIGKILL |
| `signal` | `async fn signal(&self, signal: i32) -> BoxliteResult<()>` | Send signal |
| `resize_tty` | `async fn resize_tty(&self, rows: u32, cols: u32) -> BoxliteResult<()>` | Resize PTY |

### ExecStdin

Standard input stream (write-only).

```rust
pub struct ExecStdin {
    // ...
}

impl ExecStdin {
    /// Write data to stdin
    pub async fn write(&mut self, data: &[u8]) -> BoxliteResult<()>;

    /// Write all data to stdin
    pub async fn write_all(&mut self, data: &[u8]) -> BoxliteResult<()>;
}
```

#### Example

```rust
let mut run_handle = litebox.run(BoxCommand::new("cat")).await?;

// Get stdin handle
let mut stdin = run_handle.stdin().unwrap();

// Write data
stdin.write(b"Hello from stdin!\n").await?;
stdin.write_all(b"More data\n").await?;

// Drop stdin to close (signals EOF to process)
drop(stdin);

let result = run_handle.wait().await?;
```

### ExecStdout / ExecStderr

Standard output/error streams (read-only). Implements `futures::Stream<Item = String>`.

```rust
use futures::StreamExt;

let mut run_handle = litebox.run(BoxCommand::new("ls")).await?;

// Read stdout
let mut stdout = run_handle.stdout().unwrap();
while let Some(line) = stdout.next().await {
    println!("stdout: {}", line);
}

// Read stderr
let mut stderr = run_handle.stderr().unwrap();
while let Some(line) = stderr.next().await {
    eprintln!("stderr: {}", line);
}
```

#### Concurrent reading

```rust
use futures::StreamExt;
use tokio::select;

let mut run_handle = litebox.run(BoxCommand::new("my-command")).await?;
let mut stdout = run_handle.stdout().unwrap();
let mut stderr = run_handle.stderr().unwrap();

loop {
    select! {
        Some(line) = stdout.next() => println!("stdout: {}", line),
        Some(line) = stderr.next() => eprintln!("stderr: {}", line),
        else => break,
    }
}
```

### ExecResult

Exit status of a process.

```rust
pub struct ExecResult {
    /// Exit code (0 = success, negative = signal number)
    pub exit_code: i32,
}

impl ExecResult {
    /// Returns true if exit code was 0
    pub fn success(&self) -> bool;

    /// Get exit code
    pub fn code(&self) -> i32;
}
```

---

## Box configuration

### BoxOptions

Options for constructing a box.

```rust
pub struct BoxOptions {
    /// CPU allocation (default: 1); fractions require a Linux execution host
    pub cpus: Option<f64>,

    /// Optional local Native vCPU ceiling. The default reserves up to eight host CPUs or the initial count, whichever is larger.
    pub max_cpus: Option<u8>,

    /// Memory in MiB (default: 1024)
    pub memory_mib: Option<u32>,

    /// Requested virtual root disk capacity in GiB at creation.
    /// The copy-on-write disk is sparsely allocated.
    pub disk_size_gb: Option<u64>,

    /// Working directory inside box
    pub working_dir: Option<String>,

    /// Environment variables
    pub env: Vec<(String, String)>,

    /// Root filesystem source
    pub rootfs: RootfsSpec,

    /// Volume mounts
    pub volumes: Vec<VolumeSpec>,

    /// Typed mounts, beside `volumes`
    pub mounts: Vec<MountSpec>,

    /// Network policy, per direction
    pub network: NetworkSpec,

    /// Inbound reachability of exposed services
    pub inbound_network: NetworkSpec,

    /// Inline secret values
    pub secrets: Vec<Secret>,

    /// Port mappings
    pub ports: Vec<PortSpec>,

    /// Idle seconds. None uses the server default, off in Cloud.
    /// Some(900) enables a 15-minute timer. Some(0) disables it.
    pub auto_stop: Option<u32>,

    /// Seconds after stop before the box is deleted: `Some(0)` keeps it, and a
    /// local runtime deletes at stop for any other value. `None` (default) falls
    /// back to `auto_remove` locally and to the server's policy on REST.
    pub auto_delete: Option<u32>,

    /// Deprecated: use `auto_delete`. Remove the box when it stops (default: true)
    pub auto_remove: bool,

    /// Run independently of parent process (default: false)
    pub detach: bool,

    /// Advanced options for expert users (capabilities, security, mount isolation).
    pub advanced: AdvancedBoxOptions,
}
```

`BoxOptions.secrets` accepts inline `Secret` values directly. On a hosted
runtime, call `with_secret_reference(name)` once for each saved
[organization secret](#secrethandle). Both `create` and `get_or_create` accept the result. Each call appends
a reference in order and the SDK sends the entries together when creating the Box.

```rust
let options = boxlite::BoxOptions {
    secrets: vec![inline_secret],
    ..Default::default()
};
let options = options.with_secret_reference("openai");
let worker = runtime.create(options, Some("worker".into())).await?;
```

#### Example

```rust
use boxlite::{AdvancedBoxOptions, ContainerCapabilities};
use boxlite::runtime::options::{BoxOptions, RootfsSpec, VolumeSpec, PortSpec};

let options = BoxOptions {
    cpus: Some(4.0),
    memory_mib: Some(2048),
    rootfs: RootfsSpec::Image("python:3.11".to_string()),
    env: vec![
        ("PYTHONPATH".to_string(), "/app".to_string()),
    ],
    volumes: vec![
        VolumeSpec::bind_mount("/home/user/project", "/app"),
    ],
    ports: vec![
        PortSpec {
            host_port: Some(8080),
            guest_port: 80,
            ..Default::default()
        },
    ],
    advanced: AdvancedBoxOptions {
        capabilities: ContainerCapabilities {
            add: vec!["SYS_ADMIN".to_string()],
            drop: vec!["NET_RAW".to_string()],
        },
        ..Default::default()
    },
    auto_delete: Some(0),  // Keep box after stop
    detach: true,          // Run independently
    ..Default::default()
};
```

### AdvancedBoxOptions

Advanced options for expert users. Most users can ignore this — defaults enable
the isolation protections supported by the host platform.

```rust
pub struct AdvancedBoxOptions {
    pub capabilities: ContainerCapabilities,
    pub security: SecurityOptions,
    pub isolate_mounts: bool,
    pub health_check: Option<HealthCheckOptions>,
    pub network_rate_limit: NetworkRateLimit,
    pub vmm: Option<VmmKind>,
    pub privileged: bool,
}
```

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `capabilities` | `ContainerCapabilities` | Empty add/drop lists | Linux capability delta policy for init and exec processes |
| `security` | `SecurityOptions` | `SecurityOptions::default()` (fully enabled profile; jailer enabled) | Security isolation options (jailer, seccomp, namespaces) |
| `isolate_mounts` | `bool` | `false` | Enable bind mount isolation (requires CAP_SYS_ADMIN on Linux) |
| `health_check` | `Option<HealthCheckOptions>` | `None` | Optional guest-agent health monitoring |
| `network_rate_limit` | `NetworkRateLimit` | Unlimited | Per-direction rate limit for the box's interface, in kilobits/sec. Local runtime only; see [NetworkRateLimit](#networkratelimit) |
| `vmm` | `Option<VmmKind>` | `None` (`VmmKind::Libkrun`) | Select the VMM (`VmmKind::Libkrun` or `VmmKind::Native`). Local runtime only (`RestRuntime` rejects it with `Unsupported`). Persisted with the box; `get_or_create` refuses cross-VMM reuse. Serializes lowercase (`"libkrun"`, `"native"`), accepts legacy `"engine"` JSON key on deserialize, and is omitted when `None` |
| `privileged` | `bool` | `false` | Full guest capabilities and writable guest kernel mounts; host sandbox policy is unchanged |

#### VmmKind

Re-exported at crate root as `boxlite::VmmKind`.

```rust
use boxlite::{AdvancedBoxOptions, BoxOptions, VmmKind};

let options = BoxOptions {
    advanced: AdvancedBoxOptions {
        vmm: Some(VmmKind::Libkrun),
        ..Default::default()
    },
    ..Default::default()
};
```

`VmmKind::as_str()` and `Display` emit lowercase `"libkrun"`, `"native"`, or `"firecracker"`. Deserialization accepts lowercase values and legacy PascalCase spellings (`"Libkrun"`, `"Native"`, `"Firecracker"`). `VmmKind::Firecracker` is unimplemented and rejected at box creation with `BoxliteError::Unsupported`. Passing a custom kernel in `advanced.kernel` requires `ExperimentalFeature::CustomKernel`.

### RootfsSpec

How to populate the box root filesystem.

```rust
pub enum RootfsSpec {
    /// Pull/resolve this registry image reference
    Image(String),

    /// Use already prepared rootfs at host path
    RootfsPath(String),
}

impl Default for RootfsSpec {
    fn default() -> Self {
        Self::Image("alpine:latest".into())
    }
}
```

### VolumeSpec

Filesystem mount specification. A mount has exactly one origin: a managed
volume, or a host bind path.

```rust
pub struct VolumeSpec {
    /// Managed volume, by server-assigned id or by name.
    pub managed_volume: Option<String>,

    /// Path on host. Empty when `managed_volume` is set.
    pub host_path: String,

    /// Path inside guest
    pub guest_path: String,

    /// Mount as read-only
    pub read_only: bool,
}
```

The constructor names the operation; the `host_path` field names what it holds.
The field keeps its name because it is persisted box config: boxes on disk carry
a `host_path` key, so renaming the field would strand every box written before
such a rename. Renaming the constructor, as here, does not touch what is stored.

Build one with a constructor rather than by hand:

```rust
use boxlite::runtime::options::VolumeSpec;

// Managed volume, addressed by name — `"vol_01K2EXAMPLE"` works the same way.
let by_name = VolumeSpec::managed_volume("my-data", "/data");

// Host bind mount, read-only.
let bind = VolumeSpec {
    read_only: true,
    ..VolumeSpec::bind_mount("/tmp/data", "/data")
};
```

The reference is taken verbatim and reaches the wire unchanged — nothing
decorates or narrows it.

The two origins are not interchangeable across runtimes:

| Origin | Local runtime | REST runtime |
| --- | --- | --- |
| `VolumeSpec::managed_volume` | mounted | mounted |
| `VolumeSpec::bind_mount` | mounted | rejected — the path is the server's, not yours |

### MountSpec

A typed mount for `BoxOptions::mounts`. Where a `VolumeSpec` infers its origin
from which field is set, a `MountSpec` states it in `mount_type`.

```rust
pub struct MountSpec {
    /// `MountType::Volume` or `MountType::Bind`; serialized as `"type"`.
    pub mount_type: MountType,

    /// A volume id or name for `Volume`, a host path for `Bind`; required by both.
    pub source: Option<String>,

    /// Mount point inside the box; an absolute path.
    pub target: String,

    /// Mount as read-only
    pub read_only: bool,

    /// `Volume` only: a prefix to mount instead of the whole volume.
    pub sub_path: Option<String>,
}
```

```rust
use boxlite::runtime::options::MountSpec;

let prefix = MountSpec {
    read_only: true,
    sub_path: Some("foo/bar".to_string()),
    ..MountSpec::volume_mount("run42", "/workspace")
};
let bind = MountSpec::bind_mount("/tmp/data", "/data");
```

`MountType` parses from and displays as `"volume"` and `"bind"` exactly. The CLI
and REST create-box request carry a typed volume `mount`; other SDKs are phased
in separately.
`MountSpec::validate` refuses a relative `target`, a missing `source`,
`sub_path` on a `Bind`, and an empty `sub_path`; create runs it for every mount.
Local runtimes require a `volume` `sub_path` to exist. Cloud read-write mounts
may create it inside the volume; cloud read-only mounts fail without writing.
A runtime refuses the mounts it does not take rather than dropping them; use
`volumes` where it takes none:

- Importing an archive that carries mounts is not supported yet.

Named REST `get_or_create` preserves name-based reuse for legacy read-write `volumes`; it does not
verify the requested mount configuration against the existing box. Typed `mounts` and read-only
mounts require verifiable mount metadata, so the current box response rejects their reuse. Use a
different name or recreate the box for those requests. Creation and reuse without mounts are
unaffected.

### NetworkSpec

Guest egress policy — unchanged by the outbound/inbound split.

```rust
pub enum NetworkSpec {
    Enabled {
        allow_net: Vec<String>, // empty = full access
    },
    Disabled,                   // no guest network interface at all
}
```

`allow_net` supports exact hosts, wildcard hosts, IPv4 addresses, and IPv4 CIDRs; create and `update_outbound` reject anything else. It restricts both TCP and UDP egress. Hostname rules rely on TLS SNI / HTTP Host inspection, which only TCP carries, so an `allow_net` holding only hostnames denies all UDP egress — add the IP or CIDR to keep UDP open. A host matched by a configured `Secret` is additionally reachable on port 443 without a rule of its own, so `allow_net` is not the only egress gate. The connection is dialed by name, and under a non-empty allowlist an answer in a private, loopback or CGNAT range is refused unless an IP or CIDR rule covers it. `Disabled` removes the guest network interface entirely.

The inbound direction — whether services the box exposes are reachable from
outside it — is the sibling field `BoxOptions::inbound_network`, which reuses
this same type: `Enabled` = reachable, `Disabled` = unreachable (the default,
`NetworkSpec::disabled()`). The two directions are independent, so a
box may refuse egress while the services it exposes stay reachable, or the
reverse.

```rust
let opts = BoxOptions {
    network: NetworkSpec::Disabled,                                  // no egress
    inbound_network: NetworkSpec::Enabled { allow_net: vec![] },     // reachable
    ..Default::default()
};
```

`inbound_network`'s `allow_net` must be empty — no layer enforces an inbound
allowlist yet, so a non-empty value is rejected at create. Inbound is
controlled by enabled/disabled alone.

Pre-split code needs no change: `network` keeps its name, type and meaning,
and box configs persisted without `inbound_network` load with it `Disabled`.

### NetworkRateLimit

Per-direction rate limit for the box's network interface, in kilobits per
second. Set through `BoxOptions::advanced`.

```rust
pub struct NetworkRateLimit {
    pub tx_kbps: Option<u64>,   // guest -> internet
    pub rx_kbps: Option<u64>,   // internet -> guest
}
```

Directions are named from the box's point of view, matching Firecracker's net
device: `tx` is what the box sends, `rx` is what reaches it. Which side opened
the connection does not matter — traffic arriving over an inbound port forward
is charged to `rx` exactly like a reply to an outbound request. The cap is on
the interface, not on a connection's direction.

Shaping happens below IP in the gvproxy bridge, so one budget per direction
covers TCP, UDP, ICMP and ARP together; there is no per-protocol split.

`None` or `0` in a direction leaves that direction uncapped, the convention
Firecracker, Kata and Cloud Hypervisor share.

```rust
use boxlite::{AdvancedBoxOptions, BoxOptions, NetworkRateLimit};

let mut advanced = AdvancedBoxOptions::default();
advanced.network_rate_limit = NetworkRateLimit {
    tx_kbps: Some(10_000),   // 10 Mbit/s up
    rx_kbps: Some(100_000),  // 100 Mbit/s down
};
let opts = BoxOptions {
    advanced,
    ..Default::default()
};
```

Local runtime only. A remote server owns its own network policy, so the REST
wire types carry no field for this and a remote create rejects it. Setting a cap
while `network` is `Disabled` is also rejected — there is no interface to shape.

**Platform support.** The cap is verified on Linux, where the guest link is a
SOCK_STREAM socket and declining to read it applies backpressure all the way to
the guest's virtio queue. macOS uses a SOCK_DGRAM link whose sender behaviour
under a full receive buffer is not yet verified, so `tx_kbps` there may drop
frames rather than slow the guest down. `rx_kbps` is paced the same way on both.

### Secret

Secret rendered into configured headers on outbound HTTPS requests to `hosts`.

```rust
pub struct Secret {
    pub name: String,
    pub hosts: Vec<String>,
    pub placeholder: String, // dummy guest value; default: <BOXLITE_SECRET:{name}>
    pub value: String,
    pub headers: Option<std::collections::BTreeMap<String, String>>,
}
```

Creation requires `Some` with a non-empty map. `None` is retained only to decode legacy metadata; activation rejects it.
Each template contains exactly one `{value}`; only headers already present in
the original request are replaced. See the [validation rules](../configuration.md#secrets).

### PortSpec

Port mapping specification (host → guest).

```rust
pub struct PortSpec {
    /// Host port (None/0 = dynamically assigned)
    pub host_port: Option<u16>,

    /// Guest port to expose
    pub guest_port: u16,

    /// Protocol (TCP; UDP is currently rejected)
    pub protocol: PortProtocol,

    /// Bind IP (None = 0.0.0.0)
    pub host_ip: Option<String>,
}

pub enum PortProtocol {
    Tcp,  // default
    Udp,
}
```

---

## Security

### SecurityOptions

Security isolation options for a box.

```rust
pub struct SecurityOptions {
    /// Enable jailer isolation (Linux: seccomp/namespaces, macOS: sandbox-exec)
    pub jailer_enabled: bool,

    /// Enable seccomp syscall filtering (Linux only)
    pub seccomp_enabled: bool,

    /// UID to drop to (Linux only). None = auto-allocate
    pub uid: Option<u32>,

    /// GID to drop to (Linux only). None = auto-allocate
    pub gid: Option<u32>,

    /// Create new PID namespace (Linux only)
    pub new_pid_ns: bool,

    /// Create new network namespace (Linux only)
    pub new_net_ns: bool,

    /// Base directory for chroot jails (Linux)
    pub chroot_base: PathBuf,

    /// Enable chroot isolation (Linux only)
    pub chroot_enabled: bool,

    /// Close inherited file descriptors
    pub close_fds: bool,

    /// Sanitize environment variables
    pub sanitize_env: bool,

    /// Environment variables to preserve
    pub env_allowlist: Vec<String>,

    /// Resource limits
    pub resource_limits: ResourceLimits,

    /// Custom sandbox profile (macOS only)
    pub sandbox_profile: Option<PathBuf>,

    /// Network grants of the host-side sandbox (seatbelt on macOS, Landlock on Linux);
    /// does not disable guest networking
    pub network_enabled: bool,
}
```

#### Settings

Security is a two-state switch — **enable** (the default) or **disable**.

```rust
// Enabled (the default): full host isolation.
let on = SecurityOptions::enabled(); // == SecurityOptions::default()
// - jailer_enabled: true
// - seccomp_enabled, new_pid_ns, chroot_enabled: true (Linux)
// - uid/gid: 65534 (nobody/nogroup)
// - close_fds, sanitize_env: true; resource limits applied

// Disabled: master switch off, every sub-protection off (debugging / unsandboxable envs).
let off = SecurityOptions::disabled();
// - jailer_enabled: false
// - all sub-protections off
```

### SecurityOptionsBuilder

Fluent builder for security options.

```rust
use boxlite::runtime::options::{SecurityOptions, SecurityOptionsBuilder};

let security = SecurityOptionsBuilder::enabled()
    .max_open_files(2048)
    .max_file_size_bytes(1024 * 1024 * 512)  // 512 MiB
    .max_processes(100)
    .allow_env("MY_VAR")
    .build();

// Or via SecurityOptions::builder()
let security = SecurityOptions::builder()
    .seccomp_enabled(false)
    .build();
```

#### Builder methods

| Method | Description |
|--------|-------------|
| `new()` | Start from defaults |
| `development()` | Start from dev preset |
| `standard()` | Start from standard preset |
| `maximum()` | Start from max preset |
| `jailer_enabled(bool)` | Enable/disable jailer |
| `seccomp_enabled(bool)` | Enable/disable seccomp |
| `uid(u32)` | Set drop-to UID |
| `gid(u32)` | Set drop-to GID |
| `new_pid_ns(bool)` | Enable PID namespace |
| `new_net_ns(bool)` | Enable network namespace |
| `chroot_base(path)` | Set chroot base dir |
| `chroot_enabled(bool)` | Enable chroot |
| `close_fds(bool)` | Close inherited FDs |
| `sanitize_env(bool)` | Sanitize environment |
| `env_allowlist(vec)` | Set env allowlist |
| `allow_env(var)` | Add to env allowlist |
| `resource_limits(limits)` | Set all limits |
| `max_open_files(n)` | RLIMIT_NOFILE |
| `max_file_size_bytes(n)` | RLIMIT_FSIZE |
| `max_processes(n)` | RLIMIT_NPROC |
| `max_memory_bytes(n)` | RLIMIT_AS |
| `max_cpu_time_seconds(n)` | RLIMIT_CPU |
| `sandbox_profile(path)` | macOS sandbox profile |
| `network_enabled(bool)` | Host sandbox network grants, not guest networking |
| `build()` | Build SecurityOptions |

### ResourceLimits

Resource limits for the jailed process.

```rust
pub struct ResourceLimits {
    /// Max open file descriptors (RLIMIT_NOFILE)
    pub max_open_files: Option<u64>,

    /// Max file size in bytes (RLIMIT_FSIZE)
    pub max_file_size: Option<u64>,

    /// Max number of processes (RLIMIT_NPROC)
    pub max_processes: Option<u64>,

    /// Max virtual memory in bytes (RLIMIT_AS)
    pub max_memory: Option<u64>,

    /// Max CPU time in seconds (RLIMIT_CPU)
    pub max_cpu_time: Option<u64>,
}
```

When `max_file_size` is `None`, the shim inherits the host launcher's
`RLIMIT_FSIZE` soft and hard limits.
See [resource-limit enforcement](../../../src/boxlite/src/jailer/README.md#layer-3-resource-limits).

---

## Metrics

### RuntimeMetrics

Runtime-wide metrics (aggregate across all boxes).

```rust
let metrics = runtime.metrics().await;
println!("Boxes created: {}", metrics.boxes_created_total());
println!("Commands run: {}", metrics.total_commands_run());
```

#### Methods

| Method | Return | Description |
|--------|--------|-------------|
| `boxes_created_total()` | `u64` | Total boxes created |
| `boxes_failed_total()` | `u64` | Total boxes that failed to start |
| `num_running_boxes()` | `u64` | Currently running boxes |
| `total_commands_run()` | `u64` | Total run() calls |
| `total_run_errors()` | `u64` | Total run errors |

### BoxMetrics

Per-box metrics (individual LiteBox statistics).

```rust
let metrics = litebox.metrics().await?;
println!("Boot time: {:?}ms", metrics.guest_boot_duration_ms());
println!("CPU: {:?}%", metrics.cpu_percent());
println!("Memory: {:?} bytes", metrics.memory_bytes());
```

#### Fields

| Field | Type | Description |
|-------|------|-------------|
| `commands_run_total` | `u64` | Commands on this box |
| `run_errors_total` | `u64` | Run errors on this box |
| `bytes_sent_total` | `u64` | Bytes sent (stdin) |
| `bytes_received_total` | `u64` | Bytes received (stdout/stderr) |
| `total_create_duration_ms` | `Option<u128>` | Total init time |
| `guest_boot_duration_ms` | `Option<u128>` | Guest boot time |
| `cpu_percent` | `Option<f32>` | Box CPU usage on the host (0–100) |
| `memory_bytes` | `Option<u64>` | Guest memory usage (`MemTotal - MemAvailable`) |
| `memory_total_bytes` | `Option<u64>` | Guest total memory (`MemTotal`) |
| `disk_used_bytes` | `Option<u64>` | Container root disk usage (Disk strategy only) |
| `disk_total_bytes` | `Option<u64>` | Container root disk total bytes (Disk strategy only) |
| `network_bytes_sent` | `Option<u64>` | Network bytes sent (host → guest; Box RX) |
| `network_bytes_received` | `Option<u64>` | Network bytes received (guest → host; Box TX) |
| `network_tcp_connections` | `Option<u64>` | Active TCP connections |
| `network_tcp_errors` | `Option<u64>` | TCP connection errors |

#### Stage timing

| Field | Description |
|-------|-------------|
| `stage_filesystem_setup_ms` | Stage 1: Directory setup |
| `stage_image_prepare_ms` | Stage 2: Image pull/extract |
| `stage_guest_rootfs_ms` | Stage 3: Guest rootfs bootstrap |
| `stage_box_config_ms` | Stage 4: Box config build |
| `stage_box_spawn_ms` | Stage 5: Subprocess spawn |
| `stage_container_init_ms` | Stage 6: Container init |

---

## Type utilities

### Bytes

Semantic newtype for byte sizes.

```rust
use boxlite::runtime::types::Bytes;

// Constructors
let size = Bytes::from_bytes(1_000_000);
let size = Bytes::from_kib(512);   // 512 * 1024
let size = Bytes::from_mib(128);   // 128 * 1024²
let size = Bytes::from_gib(2);     // 2 * 1024³

// Accessors
let bytes = size.as_bytes();
let kib = size.as_kib();
let mib = size.as_mib();

// Display
println!("{}", Bytes::from_mib(512));  // "512 MiB"
```

### Seconds

Semantic newtype for durations.

```rust
use boxlite::runtime::types::Seconds;

// Constructors
let duration = Seconds::from_seconds(30);
let duration = Seconds::from_minutes(5);   // 300 seconds
let duration = Seconds::from_hours(1);     // 3600 seconds

// Accessors
let secs = duration.as_seconds();
let mins = duration.as_minutes();

// Display
println!("{}", Seconds::from_minutes(30));  // "30 minutes"
```

### BoxID

Box identifier in Base62 format (12 characters, ~71 bits of entropy).

```rust
use boxlite::runtime::id::{BoxID, BoxIDMint};

let id = BoxIDMint::mint();
println!("Full: {}", id.as_str());   // "aB3cD4eF5gH6"
println!("Short: {}", id.short());    // "aB3cD4eF"

// Validation (accepts 12-char Base62 and 26-char legacy ULID)
let valid = BoxID::parse("aB3cD4eF5gH6");
let invalid = BoxID::parse("too-short");  // None
```

### ContainerID

Container identifier (64-char lowercase hex, OCI format).

```rust
use boxlite::runtime::types::ContainerID;

let id = ContainerID::new();
println!("Full: {}", id.as_str());   // 64 hex chars
println!("Short: {}", id.short());    // 12 hex chars

// Validation
let valid = ContainerID::is_valid("a".repeat(64).as_str());  // true
```

---

## Error types

### BoxliteError

Central error enum for all BoxLite operations.

```rust
pub enum BoxliteError {
    /// Unsupported engine kind
    UnsupportedEngine,

    /// Engine reported an error
    Engine(String),

    /// Configuration error
    Config(String),

    /// Storage/filesystem error
    Storage(String),

    /// Image pull/resolve error
    Image(String),

    /// Host-guest communication error
    Portal(String),

    /// Network error
    Network(String),

    /// gRPC error
    Rpc(String),

    /// gRPC transport error
    RpcTransport(String),

    /// Internal error
    Internal(String),

    /// Command run error
    Run(String),

    /// Unsupported operation
    Unsupported(String),

    /// The named box, image, volume or snapshot does not exist
    NotFound(String),

    /// Resource already exists
    AlreadyExists(String),

    /// Invalid state for operation
    InvalidState(String),

    /// Database error
    Database(String),

    /// Metadata parsing error
    MetadataError(String),

    /// Invalid argument
    InvalidArgument(String),
}
```

### BoxliteResult

Result type alias for BoxLite operations.

```rust
pub type BoxliteResult<T> = Result<T, BoxliteError>;
```

#### Error handling example

```rust
use boxlite::BoxliteError;

match runtime.create(options, None).await {
    Ok(litebox) => println!("Created box: {}", litebox.id()),
    Err(BoxliteError::Image(msg)) => eprintln!("Image error: {}", msg),
    Err(BoxliteError::Config(msg)) => eprintln!("Config error: {}", msg),
    Err(e) => eprintln!("Other error: {}", e),
}
```

---

## Complete example

```rust
use boxlite::runtime::{BoxliteRuntime, BoxOptions};
use boxlite::runtime::options::{AdvancedBoxOptions, RootfsSpec, SecurityOptions, VolumeSpec};
use boxlite::BoxCommand;
use futures::StreamExt;
use std::time::Duration;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Initialize runtime
    let runtime = BoxliteRuntime::with_defaults()?;

    // Configure box
    let options = BoxOptions {
        cpus: Some(2.0),
        memory_mib: Some(1024),
        rootfs: RootfsSpec::Image("python:3.11-slim".to_string()),
        volumes: vec![
            VolumeSpec {
                read_only: true,
                ..VolumeSpec::bind_mount("/home/user/code", "/app")
            },
        ],
        advanced: AdvancedBoxOptions {
            security: SecurityOptions::enabled(),
            ..Default::default()
        },
        ..Default::default()
    };

    // Create and name the box
    let litebox = runtime.create(options, Some("python-sandbox".to_string())).await?;
    println!("Created box: {}", litebox.id());

    // Run Python code
    let cmd = BoxCommand::new("python3")
        .args(["-c", "import sys; print(f'Python {sys.version}')"])
        .timeout(Duration::from_secs(30))
        .working_dir("/app");

    let mut run_handle = litebox.run(cmd).await?;

    // Stream output
    if let Some(mut stdout) = run_handle.stdout() {
        while let Some(line) = stdout.next().await {
            println!("{}", line);
        }
    }

    // Check result
    let result = run_handle.wait().await?;
    if !result.success() {
        eprintln!("Command failed with exit code: {}", result.exit_code);
    }

    // Check metrics
    let metrics = litebox.metrics().await?;
    if let Some(boot_ms) = metrics.guest_boot_duration_ms() {
        println!("Boot time: {}ms", boot_ms);
    }

    // Cleanup
    litebox.stop().await?;

    Ok(())
}
```

---

## Thread safety

All public types are `Send + Sync`:

- `BoxliteRuntime` - safely shareable across threads
- `LiteBox` - safely shareable across threads
- `Execution` - Clone + shareable

```rust
use std::sync::Arc;
use tokio::task;

let runtime = Arc::new(BoxliteRuntime::with_defaults()?);

let handles: Vec<_> = (0..4).map(|i| {
    let rt = runtime.clone();
    task::spawn(async move {
        let box_opts = BoxOptions::default();
        let litebox = rt.create(box_opts, None).await?;
        // Each task has its own box
        Ok::<_, BoxliteError>(litebox.id().clone())
    })
}).collect();

for handle in handles {
    let id = handle.await??;
    println!("Created: {}", id);
}
```

---

## See also

- [Getting Started Guide](../../getting-started/README.md)
- [Concepts](../../concepts/README.md)
- [Configuration Reference](../configuration.md)
- [Python SDK Reference](../python/README.md)
- [Node.js SDK Reference](../nodejs/README.md)
