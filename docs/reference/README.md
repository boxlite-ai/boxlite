# Reference

Exact facts about BoxLite: every API, flag, option, error, and file it reads or writes. For
step-by-step tasks, see [Guides](../guides/README.md).

## Pages

- [Agent API](agents.md): agents, turns, interaction and error handling across SDKs.
- [Configuration](configuration.md): `BoxOptions` parameters, runtime options, and environment variables.
- [Error codes and handling](errors.md): error types and patterns for handling them.
- [File formats](file-formats.md): the `~/.boxlite` home directory, QCOW2 and ext4 disk images, the OCI image cache, and the SQLite database.
- [API changelog](#api-changelog): unreleased interface changes and migration notes.

## SDK API references

Complete API documentation for each SDK:

| SDK | Documentation | Description |
|-----|---------------|-------------|
| **Python** | [Python API Reference](python/README.md) | Async/sync API, box types, metrics |
| **Node.js** | [Node.js API Reference](nodejs/README.md) | TypeScript definitions, box types, CDP endpoints |
| **Rust** | [Rust API Reference](rust/README.md) | Core runtime, stream APIs, security options |
| **C** | [C API Reference](c/README.md) | FFI bindings, typed options, callback streaming |
| **Blood** | [Blood SDK](../../sdks/blood/README.md#run-commands) | Experimental local and REST Boxes, bounded synchronous execution |

## CLI reference

| Surface | Documentation | Description |
|---------|---------------|-------------|
| **`boxlite`** | [CLI Reference](cli/README.md) | All subcommands, global flags, volume/port grammar, installation & verification, exit codes |
| **`boxlite app`** | [Hosted App commands](cli/app.md) | Project setup, deployments, environments, databases and site authentication |

## HTTP API reference

| Surface | Documentation | Description |
|---------|---------------|-------------|
| **Box API** | [`openapi/box.openapi.yaml`](../../openapi/box.openapi.yaml) | The portable REST contract. Groups: configuration & discovery, authentication, volumes, boxes, box lifecycle, snapshot/portability, execution, files, network, metrics, images, registries |
| **Agent REST design** | [Agents and turns](../contributing/investigations/2026-10-28-agent-rest-api-design.md) | Nine proposed HTTP operations covering the agent SDK API; no server routes or OpenAPI paths are added yet |
| **Admin API** | [`openapi/admin.openapi.yaml`](../../openapi/admin.openapi.yaml) | Cloud-only contract for organization members and invitations, 4 paths, meant for the CLI and SDKs, which do not call it yet. Shares the Box API's host and credentials, but uses the hosted service's flat error response; local servers do not serve it |
| **Reference server** | [`openapi/reference-server/`](../../openapi/reference-server/README.md) | A partial implementation used as a client test fixture, not a conformance target |

The spec is the contract, not an inventory of any one server, and no
implementation currently serves all 50 paths:

| Server | Serves | Does not serve |
|--------|--------|----------------|
| `boxlite serve` | boxes, lifecycle, exec, files, snapshots, clone/export/import, metrics, config, me, images (from its local image cache) | registries, box usage, `network/tunnel`, `network/inbound`. Volume routes are registered but every operation answers `400 UnsupportedError`, as do `images/usage` and both alias write routes |
| reference server | boxes, lifecycle, exec, files, snapshots, clone/export/import, metrics, config, me | volumes, images, registries, box usage, `network/tunnel`, `network/inbound`, attach, and `DELETE …/executions/{exec_id}` (kill) |

Use `POST /{prefix}/boxes/{box_id}/exec` with `"sync": true` (`sync` defaults
to `false`) for a non-interactive command that should return its exit code and
bounded stdout/stderr in one HTTP response. First check that `GET /v1/config`
advertises `capabilities.sync_exec_enabled: true`; if the flag is missing or
false, don't send a synchronous request. Sync exec needs no WebSocket and
sends EOF on stdin. Non-null inline `stdin` (including an empty string) and
`tty: true` return HTTP `400`. `timeout_seconds` defaults to 30 and must be
between 0.1 and 300 seconds inclusive; an out-of-range value returns `400`,
while an execution that exceeds its deadline returns `408`. For streaming or
TTY, omit `sync` (or set `"sync": false`) and use WebSocket `/attach` on servers
that support attachment.

Read each server's routes rather than either README — both under-report.
`GET /config` does not close this gap: its feature flags (`tty_enabled`,
`streaming_enabled`, `snapshots_enabled`, `clone_enabled`, `export_enabled`,
`import_enabled`, `inbound_update_enabled`, `exec_user_enabled`,
`sync_exec_enabled`) cover only some routes. There is no
flag at all for volumes, images or tunnel, and a flag can disagree with the
routes — the reference server advertises `streaming_enabled: true` while
serving no attach route.

`{prefix}` is a deployment-defined routing slot, opaque to the client, published
by a server as `Principal.path_prefix`. A single-tenant server may omit the
segment entirely — that is the contract's null-prefix case, and what `boxlite
serve` does, so its `/v1/boxes/…` routes are conformant. The field name is not:
both servers serialize it as `prefix` (`serve/handlers/me.rs`,
`reference-server/server.py`) where the contract says `path_prefix`. The Rust
client sidesteps discovery altogether and takes `path_prefix` from its own
options. Treat the segment as server-supplied configuration; never hardcode one.

### Client transport

The hosted API negotiates HTTP/2 (ALPN `h2`) on HTTPS and answers HTTP/1.1 too. A client that
sends many requests at once — a burst of creates, one exec per box, polling — should keep one
pooled connection and multiplex over it:

- **Reuse connections.** A new connection pays DNS, TCP and TLS before its first byte. One
  connection per request turns a burst into a queue of handshakes, and the server then receives
  the requests spread out over seconds; a per-request timer reports that spread as latency.
- **Multiplex over HTTP/2.** One session carries concurrent streams up to the server's
  `SETTINGS_MAX_CONCURRENT_STREAMS`; dial another session only when that is full. Send the first
  request, such as `GET /v1/me`, on the session the burst will use, so its handshake is done
  before the burst starts.
- **Node.js:** use `node:http2` with a session pool, not `fetch` (undici), which speaks HTTP/1.1
  and opens one connection per concurrent request.
  [`apps/e2e/computesdk/http2.mjs`](../../apps/e2e/computesdk/http2.mjs) is a copy of ComputeSDK's
  provider transport to take as is: sessions dial on demand with Happy Eyeballs and take the
  smallest stream limit any SETTINGS announced, idle sessions are destroyed, a stream that
  receives nothing for the given bound (310 s by default) is cancelled, redirects are returned
  rather than followed, and only a request that provably never reached the server is sent again.
  Python's `httpx` with `http2=True` and a shared `AsyncClient`, and Go's `net/http` with a shared
  `Transport`, pool and multiplex by default.
- **Bound each request with a deadline above the server's own.** `sync` exec accepts up to 300 s;
  a client timeout below that fails requests the server would have answered. A create that times
  out may still have succeeded: read the box list before retrying it.
- **Never replay a request that may have reached the server.** A replayed create makes a second
  box and a replayed exec runs the command twice. Retry only when the connection failed before
  the request was written.

A deployed BoxLite platform also runs services of its own — control plane,
runner, preview proxy, telemetry collector — catalogued separately in
[service interfaces](../contributing/architecture/platform/api.md). Those are deployment internals, not part of
the portable contract above.

## API changelog

### Unreleased: `exec_sync` replaced by a sync option (breaking change)

Existing `exec` calls need no change: they keep their arguments, defaults and
streaming result. Only callers of the removed functions below must migrate. The
HTTP API and Go's `Cmd.Sync` are unchanged.

| SDK | Removed | Replacement |
|-----|---------|-------------|
| Rust | `litebox.exec_sync(cmd)` | `cmd.sync().run(&litebox)` |
| Rust | `litebox.exec_sync_with_limit(cmd, n)` | `cmd.sync().max_output_bytes(n).run(&litebox)` |
| Python `Box`, `SyncBox` | `box.exec_sync(cmd, args, env, ...)` | `box.exec(cmd, args, env, ..., sync=True)` |
| Node `JsBox` | `box.execSync(cmd, args, env, user, timeout, cwd, max)` | `box.exec(cmd, args, env, false, user, timeout, cwd, true, max)` |
| C | `boxlite_box_exec_sync(box, &cmd, max, cb, data, &err)` | `boxlite_box_exec_with_options` with `CExecOptions{.sync = 1, .max_output_bytes = max}`, then `boxlite_execution_on_result(execution, cb, data, &err)` and `boxlite_execution_free(execution)` |

**Positional arguments shift in Python and Node.** `exec` takes `tty` before
`user`; the removed functions had no `tty`. In Python, pass everything after
`env` by name:

```python
# Before
await box.exec_sync("ls", ["-l"], None, "nobody", 10.0)
# After
await box.exec("ls", ["-l"], None, user="nobody", timeout_secs=10.0, sync=True)
```

**The first argument of `SyncBox` is named `cmd`.** Replace
`box.exec_sync(command="ls")` with `box.exec(cmd="ls", sync=True)`, or pass it
by position. The async `Box` keeps `command`.

Limits, defaults, results and error codes stay the same. See
[C synchronous execution](c/README.md#synchronous-execution) for the C handle's
rules.

### Unreleased: fractional CPU allocation (breaking change)

`Box.cpus` responses now use `number` instead of `integer` and may
contain fractional values such as `0.5`.
Older clients expecting integers can fail to decode individual Boxes
or an entire list containing a fractional allocation.

Before creating fractional Boxes, upgrade affected SDKs and regenerate
clients from the updated OpenAPI schema.
This also applies to clients that only create integer allocations but
list Boxes created by other clients.
Until affected clients are upgraded, keep shared environments on
integer CPU allocations.

The C ABI now uses `double` for CPU allocation fields and parameters.
Rebuild C and Go consumers against matching headers and libraries.
Existing integer Boxes retain their saved CPU allocations.

### Unreleased: exec command rejections

For `exec`, missing executables now complete with exit status `127`;
non-executable files complete with `126`. The guest diagnostic arrives on
stderr without a TTY, or on merged stdout with a TTY, through the normal
execution streams instead of a nested internal error or HTTP 500. This applies
to local and REST `exec` executions with either executor; other nonzero
process exit codes are unchanged. `126` and `127` are the special cases for an
`exec` startup refusal; every other value keeps its usual meaning.
Rejection of the box's init command during `start()` remains an error, so
`boxlite run` prints an error and exits `1`. See
[execution error handling](errors.md#executionstring).

### Unreleased: execution inventory (POL-485, additive)

Boxes expose live executions through the SDK `executions` namespace
(`box.executions().list()` in Python, Node, and Rust; `box.Executions().List(ctx)`
in Go; `boxlite_box_executions_list(box, cb, user_data, &error)` in C), CLI
`boxlite top BOX`, and REST `GET /{prefix}/boxes/{box_id}/executions`. The main
command is included.
Discovered IDs work with attach and control operations; listing never starts
a box and retains no completed-session history. Existing status schemas and
request defaults are unchanged.

REST main-session attachment accepts a box name or ID. Session ownership uses
the canonical box ID, so status queries work with either spelling.

See [recovering a lost handle](../guides/ai-agent-integration.md#recovering-control-after-losing-the-handle)
for usage and the bounded exit-status/output retention policy.

### Image API migration (breaking change)

The image catalog replaces the old pull and digest-ID image operations. Regenerate
clients from the current OpenAPI specification before upgrading servers.

| Previous operation | Replacement |
|--------------------|-------------|
| `POST /{prefix}/images/pull` | Create a box with an image reference; there is no standalone REST pull operation |
| `GET /{prefix}/images/{image_id}` | `GET /{prefix}/images/{image_name}` returns `ImageDetail`, including its versions, instead of a single `ImageInfo` |
| `HEAD /{prefix}/images/{image_id}` | Get the image by name and inspect `versions[].digest`; a missing image returns 404 |

`image_name` is the registry and repository, without a tag or digest, URL-encoded
as one segment: `quay.io/acme/app` becomes `quay.io%2Facme%2Fapp`. An old digest ID
is not an image name. `DELETE /{prefix}/images/{image_name}` removes the name and
its aliases, subject to dependency checks; it is part of the current API.

The REST SDK maps malformed image recording times, alias-event times and registry
creation times to `1970-01-01T00:00:00Z`, so repeated reads do not invent newer
timestamps. Valid RFC 3339 timestamps retain their instant.

Catalog `tags` fields are now `aliases`; history uses `ImageAliasEvent` with
`alias` and `recorded_at`. Create a binding with `POST …/images/{name}/aliases`
using `{alias, digest}`; an existing name returns `409 already_exists`, even
for the same digest. Replace one only by explicitly deleting
`…/images/{name}/aliases/{alias}` before creating it again. There is no move API.
Registry tags and existing boxes remain unchanged.

Registry routes also move under images:

| Surface | Current path |
|---------|--------------|
| Product API | `/api/images/registries` |
| Box API | `/api/v1[/{prefix}]/images/registries` |
| Internal proxy lookup | `/api/runners/me/images/registry-credentials` |

SDK registry handles move from the runtime root to `runtime.images.registries`
(Python/Node), `runtime.images()?.registries()?` (Rust), `images.Registries()`
(Go) and `boxlite_image_registries()` (C). Existing image methods stay on the
image handle. The internal lookup stays excluded from customer OpenAPI and SDKs.

### Nullable response fields

The Box API uses OpenAPI 3.1.1 and JSON Schema type unions such as
`type: [string, "null"]` and `type: [integer, "null"]`. A field's presence is
controlled separately by `required`: an optional nullable field may be omitted
or explicitly null, while a required identifier must still be present and non-null.

Image versions may have null sizes, last-use times or upstream-missing times.
Alias history may have a null prior digest or actor; registry credentials may have
a null creator. `ImageInfo.size_bytes` and image-list `next_page_token` also allow
null; those two contracts predate the image catalog stack.

Regenerate clients derived from the Box specification and verify their nullable
types. The correction changes the schema, not server JSON or core SDK behavior.
The separately generated product API clients use an OpenAPI 3.0 contract, where
`nullable: true` remains valid.

---

## Quick reference

### Python API

For complete Python API documentation, see **[Python API Reference](python/README.md)**.

**Key Classes:**

| Class | Description |
|-------|-------------|
| `Boxlite` | Main runtime for creating and managing boxes |
| `Box` | Handle to a running or stopped box |
| `SimpleBox` | Context manager for basic execution |
| `CodeBox` | Specialized box for Python code execution |
| `BrowserBox` | Box configured for browser automation |
| `ComputerBox` | Box with desktop automation capabilities |
| `InteractiveBox` | Box for interactive shell sessions |

### Node.js API

For complete Node.js API documentation, see **[Node.js API Reference](nodejs/README.md)**.

**Key Classes:**

| Class | Description |
|-------|-------------|
| `SimpleBox` | Basic container for command execution |
| `CodeBox` | Python code execution sandbox |
| `BrowserBox` | Browser automation with CDP endpoint |
| `ComputerBox` | Desktop automation (14 methods) |
| `InteractiveBox` | PTY terminal sessions |

### Rust API

For complete Rust API documentation, see **[Rust API Reference](rust/README.md)**.

**Core Types:**

```rust
use boxlite::{
    BoxliteRuntime,  // Main runtime
    BoxOptions,       // Box configuration
    LiteBox,          // Box handle
    BoxCommand,       // Command builder
    RootfsSpec,       // Rootfs specification
    VolumeSpec,       // Volume mount specification
    PortSpec,         // Port forwarding specification
};
```

### C API

For complete C API documentation, see **[C API Reference](c/README.md)**.

**Functions:**

| Function | Description |
|----------|-------------|
| `boxlite_runtime_new` | Create runtime instance |
| `boxlite_create_box` | Create a new box |
| `boxlite_execute` | Run command with streaming |
| `boxlite_stop_box` | Stop and free box |

### CLI

For the complete CLI reference, see **[CLI Reference](cli/README.md)**.

**Common subcommands:**

| Command | Description |
|---------|-------------|
| `boxlite run` | Create a box from an image and run a command |
| `boxlite exec` | Run a command inside a running box |
| `boxlite list` | List boxes (aliases: `ls`, `ps`) |
| `boxlite cp` | Copy files between host and box |
| `boxlite inspect` | Show detailed box info (JSON, YAML, or Go template) |
| `boxlite serve` | Start the long-running REST API server |
