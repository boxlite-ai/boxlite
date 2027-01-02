## TL;DR

One runner service manages many BoxLite VMs and exposes their lifecycle, execution, files and telemetry.

# BoxLite Runner

## Extended outbound startup and shutdown

A v2 Runner checks ownership and acknowledges an extended CREATE or START
before entering the runtime. A duplicate delivery joins the active attempt or
retries its cached result. Each success report checks the native ID, start time
and saved policy again, even if the guest has already exited.

START accepts a stopped Box or a configured Box awaiting its first start.
Full memory imports enter the configured state. Both paths require the
saved policy to match the assigned job before starting the Box.

The delivery timestamp bounds the claim. A successful acknowledgement
supplies the reporting timestamp, while execution uses the validated job
payload. A missing or malformed acknowledgement time keeps the delivery
deadline, including for cached failures.

Both windows allow ten minutes less five seconds for clock skew. Without a
valid delivery time the Runner skips the claim. A repeated delivery cannot
extend a cached result's deadline.

Before execution, an assignment read can retry once after a transport error,
HTTP 429 or a server error. During reporting the same errors use the existing
report backoff until the original deadline. Each attempt verifies ownership
and the saved instance before sending success, without repeating CREATE or START.

The Runner checks live IPv6 readiness before launch. To report an observed
startup, it reads the assignment with the capabilities used to claim it.
Losing the route after launch still permits reporting that result.

A local database error permits one more read. A changed assignment, replaced
instance or expired deadline prevents a stale success report.

A restart loses the in-memory evidence. Recovery reports `extended startup failed`
for an acknowledged attempt whose outcome it cannot prove, even with a full
job cache. Inspect the Box before retrying because a failed job can leave a
running guest.

On startup the Runner sends its current capabilities with every job page
and detail read. A Runner with extended outbound support can still read its
assigned checkpoint imports while the IPv6 route is down. It checks the
route again before native restore and reports failure if IPv6 is still
unavailable. New IPv6 imports require a live dual-stack advertisement.

Operators can disable outbound after route loss, including when the saved
deny list contains IPv6 rules.

The Runner uses its regular shutdown sequence. A policy read holds the Go
runtime handle until native submission returns and releases it before waiting
for the callback. A read after closure returns an error.

## Agent turns and event streams

Create an agent with an authenticated `POST /v1/boxes/{boxId}/agents` and
`{"agent":"opencode"}`. The runner returns 201 with the adapter's agent ID
and a `Location` header. GET that location to read the resource before sending
a turn. OpenCode returns `state: null` while its state query is unsupported.

Under that resource, POST to `close` to close the agent. Under a turn, POST to
`steer` with steering input or to `interrupt` to request interruption. An
accepted close or interrupt returns 204 with an empty body.

Send a turn with `POST /v1/boxes/{boxId}/agents/{agentId}/turns` and a body such
as `{"text":"Review the change"}`. OpenCode uses queue mode. On success the
runner returns 201 with the turn snapshot. Follow its `Location` with GET to
read the turn under the same Box and agent.

`options.model` and `options.reasoning` switch the agent's model and effort. An
empty or non-string value returns 400.

Four GET routes read from the agent's own store:

- `state`, under the agent, returns its status and active turn now.
- `items`, under the agent, returns messages and tool calls newest first.
- `models`, under the agent, returns the models it can [switch to](../../docs/reference/agents.md#models-and-effort).
- `GET /v1/boxes/{boxId}/agents?agent={implementation}` lists the Box's conversations.

`items` and the list accept `pageSize` (1 to 100) and `pageToken`. An unknown,
repeated or empty parameter returns 400 before the Box lookup.

These routes answer 409 with `invalid_state` unless the Box is running. The other
Agent routes start a stopped one.

Agent POST routes accept up to 2 MiB of JSON, including whitespace.
Requests that exceed the limit return HTTP 413 with `resource_exhausted`.
When authentication or input validation rejects an HTTP/1 request with a
body, the runner sends the error and closes the connection even if the upload
is still in progress.
Encode identifiers as URL path segments. The runner decodes each segment once,
preserving a literal `+` and keeping an encoded slash within the identifier.
Legacy Box routes match the fully decoded URL path, including encoded letters
in static route names such as `%65xecutions`.

For a pending request, POST to `requests/{requestId}/respond` under the agent.
Use `{"response":{"type":"answer","text":"yes"}}` to answer a question, or
`{"response":{"type":"permission","approved":false}}` to deny permission.
A supported response returns 200 with the resulting turn snapshot. Adapters
that lack this operation return 400 with the error code `unsupported`.

Send and respond forward an optional `Idempotency-Key` to the adapter. If a
mutation succeeds but its snapshot cannot be read, the client receives an error.
The runner submits each mutation once.

Open `GET /v1/boxes/{boxId}/agents/{agentId}/events` before sending a turn
to observe its first event. The GET request must have an empty body.
The runner waits for the Go SDK subscription to
open, then flushes `: connected` as the first SSE comment. If the flush
fails, the runner releases the subscription before reading any events.
With request logging enabled (`API_LOG_REQUESTS=true`), the same deadlines apply.
An idle stream receives a comment every 20 seconds. Use `?turn_id={turnId}` to subscribe
to a single turn under the agent. An explicitly empty `turn_id` still requests
a turn lookup. OpenCode returns 404 before the stream opens.

When resuming a subscription, `Last-Event-ID` takes precedence over `?after=`.
An explicitly empty header overrides a nonempty query value. In outgoing
events, a null cursor omits the SSE id line, and an empty id resets the client's cursor.
Supply each of `turn_id` and `after` at most once. A repeated selector or malformed
query encoding returns 400 before the runner looks up the Box. The resume header
accepts printable ASCII and horizontal tabs, matching the Rust REST endpoint.
Replay support depends on the adapter. An unsupported cursor returns a JSON
error before the stream opens. If a read fails after the stream opens, the
runner writes an `error` event when the client is connected and the writer
can still flush. If the Go SDK event buffer fills, the runner forwards the
queued events in order, sends `resource_exhausted` in the terminal error
event, then closes the stream. If the SDK runtime closes during a live
subscription, the terminal error code is `upstream_unavailable`.

Disconnecting an observer releases its subscription. The agent can continue
processing the turn. Runner shutdown signals active streams to exit, and each
write and flush has a deadline.

To verify observer release on a real VM, set `BOXLITE_TEST_OPENCODE_BINARY`
to the OpenCode 2.2.2 glibc Linux executable for the VM architecture and run
`make test:integration:runner:agents`. The test opens an SSE subscription,
sends a turn, disconnects while the model is answering, then reads the
completed turn through the runner. Use `FILTER=TestAgentVMQuietStreamAndShutdown`
to keep a subscription open across an idle heartbeat, observe a new turn on
the same connection, then signal runner shutdown while the model is answering.
The client receives the terminal error and the turn can still finish.

Use `FILTER=TestAgentVMResourceOwnership` to verify turn lookup across two
OpenCode sessions in one Box. The owner reads its turn. The second agent
receives a JSON 404 for the same turn ID.

The latency test measures the SDK's `Agents.Get` and the runner's
`POST /turns` on a warm OpenCode service.
It reports p50 and p95 across 20 calls at each concurrency level (1 and 4)
and checks that all accepted turns complete. Use
`FILTER=TestAgentVMResolutionCost` to run just the latency test.

The close and interrupt routes resolve the requested agent under its Box, and
interrupt also resolves its turn under that agent. They return 204 only when
the SDK confirms the operation; an unsupported control remains an error. Steer
returns the adapter's receipt, which does not itself prove the model applied it.

The Dashboard uses two more routes for a message that waits in OpenCode's queue.
Both answer 409 for a message that no longer waits.

- `POST /turns/:turnId/promote` sends it to the running turn.
- `POST /turns/:turnId/remove` takes it back. Unlike interrupt, it never stops a turn.

## Memory quotas

Create and recovery `memoryQuota` values are GiB numbers, including exact fractions:
`0.29296875` maps to 300 MiB in the runtime's `WithMemory` option.
The conversion rejects non-integral MiB, non-finite values, values below 128 MiB,
and values beyond the runtime option's unsigned 32-bit MiB range before runtime side effects.
Backend and host limits still apply. Internal callers that omit memory retain the
historical 128 MiB default; HTTP requests must supply at least `0.125` GiB.
Cloud enforces the same 128 MiB minimum and its organization quotas.
Upgrade Runners before Cloud starts sending fractional-GiB quotas; older Runners
decode this field as an integer and reject them.

## Managed OpenCode

On [provisioned Runners](../infra/docs/runners.md#managed-opencode-on-gcp),
creation reserves `/opt/boxlite/agents` for a single read-only mount of the
Runner's installation directory. The Runner checks ownership and permissions
on the export root, its ancestors and each top-level package directory. It
rejects loose files, symlinks and hidden entries at the export root except
for the `.bundles` directory. That directory must pass the same ownership
and permission checks. New Boxes can read its snapshots through the bind.
Deployment verifies package contents. User volumes cannot overlap the reserved path.
Boxes created without managed agents retain that choice after transfer.

The hosted routes call SDK Create and Get directly for OpenCode. Its Rust
adapter checks the service and starts it as needed.

## Managed Codex

Runner deployments in every GCP stage prepare the pinned Linux amd64 release from
`apps/infra/mdeploy/runner-codex/codex.json`. The OS policy verifies the
archive, package tree, executable, scripts and notices before installation.
Package upgrades can change the file list without a Runner rebuild.

The Runner adds a normal read-only directory bind with the same source and
target path. The saved volume configuration supplies that path on restart and
disk import. Both ordinary and privileged Boxes use the standard mount
lifecycle. A privileged process can change its own mount view after startup.

Disk and full checkpoint restores and migrations recognize the source host's
Agent paths: the old read-only local bind from
`/opt/boxlite/agents/.bundles/<64 lowercase hex digits>` to
`/opt/boxlite/agents`, or the split pair of versioned
`/opt/boxlite/agents/codex` and `/opt/boxlite/agents/opencode` directories.
The Runner validates the destination installation. Disk restores use one
read-only bind of the destination's `/opt/boxlite/agents`. Full restores keep
both split mounts in their saved positions and update only their host paths
so the VM can reopen each filesystem export. The split layout requires
both tools on the destination. Other volumes keep their original
settings. A local restart still needs the directory recorded when the Box was
created.

Before importing a checkpoint, the Runner checks that each local bind source
exists on this host, including writable directories. A missing source stops
the import before it creates a candidate Box. Provision the directory and
retry the same operation.

A restore or migration can assign a new Box ID. Provision the same
Agent directories on the destination Runner. Authorize the caller against
the destination Box, then look up the saved thread there by its original
agent ID. Disk copies include conversation history and other home directory
data, including any stored provider credentials.

A Runner process holds at most 2,048 live Codex sessions. Session admission and
the in-flight semaphore enforce the same cap; an idle sweep reclaims a session
600 seconds after its client goes away.

The SDK reads `$CODEX_HOME/boxlite.token` through a symlink to
`/dev/shm/boxlite-codex/boxlite.token`. The disk copy preserves the link.
On first use after boot, setup generates a fresh service token in memory.
If the SDK path already holds a regular file or a link to another target,
setup stops without overwriting it. This check leaves thread history intact.

For example, `box.agents.create("codex")` on a fresh Box follows this path.

```text
SDK → API → Runner (authorized Box lookup)
             ├─ Box.Exec → setup.sh → start.sh only if stopped
             └─ Rust adapter → authenticated Box tunnel → Codex thread/start
SDK ← API ← Runner ← thread ID exposed as codex_<uuid>
```

After Box lookup, Create with `codex` and lookups of `codex_<uuid>` share
in-flight preparation by Box and implementation. The Runner uses Box.Exec
for setup and conditional startup. The SDK authenticates over the internal
tunnel to port 47098. Never publish this port. Keep `CODEX_HOME` private
to the Box, including conversation history and provider credentials.
See [the SDK contract](../../docs/reference/agents.md#codex-on-a-provisioned-runner).

## Native VMM selection

The [organization rollout](../../docs/contributing/architecture/platform/api.md#native-vmm-rollout-by-organization)
sets the internal create field `nativeVmm` for a new Native Box. This selects
the kernel and initramfs embedded in the Linux x86_64 shim by default and
ignores `BOXLITE_KERNEL_PATH`; if `BOXLITE_NATIVE_KERNEL_PATH` is configured,
new Native Boxes use that override kernel instead.

Without that request, new Boxes use the Runner's `BOXLITE_VMM` setting
(default `libkrun`) and its effective kernel path (`BOXLITE_KERNEL_PATH` on
`libkrun`, or the embedded kernel / `BOXLITE_NATIVE_KERNEL_PATH` on
`native`). Keep the Runner default at `libkrun` for an organization rollout.

Nested virtualization and guest privilege remain independent of engine selection.

Under the target lease the Runner checks for an existing Box before choosing
the engine for `GetOrCreate`. A previous allocation keeps its saved engine
even when the organization policy or Runner default changes.

Lookup errors other than confirmed absence stop creation. If a public name
matches another Box by runtime ID or prefix, the Runner rejects the ambiguous
lookup. A replay requiring an existing Box cannot create a replacement.

For a checkpoint replacement, the Runner verifies the recorded identity first.
A new allocation through `RunnerCreate` uses the requested engine and saves
the replacement key. Redelivery can recover the same Box and engine even if
the Runner stopped before publishing the replacement ID.

After a successful start during creation, the `started box` log records
`boxId` and the observed `vmm` from the runtime when Box information is
available. Failure to read this information does not fail the operation.

## Nested virtualization capability

Cloud requests nesting when creating a Box. Runner captures its process
`BOXLITE_EXPERIMENTAL` at startup and combines authorization with current Linux
Intel/AMD KVM nested settings. Missing permission or unsupported hosts select a
Box without nesting. Guest privilege remains independent.

V0 `/info` reports `nestedVirtualizationEnabled`; Cloud carries the report through
its authenticated V2 heartbeat. Actual creation uses the standard Go
`AdvancedBoxOptions.SetNestedVirtualization` binding. Runtime create saves this
existing option in BoxConfig. No Cloud per-box database field is added.

Start uses ordinary `Box.Start(ctx)` and the saved configuration. Organization
allowlist changes affect future creates, never upgrade or downgrade an existing
Box on stop/start. Creation replay adopts the existing choice. Local runtime
compatibility checks, kernel and privileged settings retain their main behavior.
A nested Box can fail to start if its host later cannot provide that capability.

Nested virtualization uses the ordinary Go SDK start options.
Runner tests cover creation/replay and optional fallback without booting VMs;
real VM/L2 and cross-Runner reconstruction require separate qualification.

Cloud stages deliver process settings through
[`BOXLITE_RUNNER_ENV`](../infra/mdeploy/README.md#runner-process-environment).

---

## SSH authentication evidence

Runner builds use the Go build tag `boxlite_runner` to subscribe to accepted SSH authentications through a private native bridge. Each observation carries a stable event ID and timestamp. Collection uses an existing guest session and never boots a box.

## Regenerating the runner client

With Java 11 or newer available, run `make generate:runner-client` from the
repository root after updating the committed runner Swagger schema. This generates the TypeScript client without
starting the control-plane API or requiring its database configuration.

## Secret recovery safety

Secret `headers` maps survive creation and recovery. Recovery validates all
header names, templates, control bytes and host/header conflicts before
destroying the existing Box; invalid saved configuration leaves its identity
and stored state intact. Direct creation uses the same check, including rejecting
missing, null and empty maps, with an error asking the caller to recreate the box with headers.

Upgrade every eligible runner before upgrading the API or enabling custom
`headers` requests. Old runners silently ignore the map and use the default
Authorization template; there is no capability gate to prevent mixed-version
dispatch. Creation and recovery with custom headers must remain on upgraded
runners, including during rollback.
See the [secret contract](../../docs/reference/configuration.md#secrets).

## What this README covers

- The runner's overall process model — what the HTTP server handles, what the
  background goroutines do, and how they share the embedded BoxLite runtime.
- Every major workflow the runner exposes:
  - **Box lifecycle** — create / start / stop / destroy / resize /
    recover / network-settings / info / backup
  - **Artifact management** — async pull, async build, log streaming,
    info-or-error, removal, tag, registry inspect
  - **Execution + attach** — the long-lived stdio bridge (in depth, with
    wire protocol and reaping policy)
  - **File I/O** — tar-framed upload and download
  - **Per-box metrics** — CPU / memory / net / exec counters
  - **Runner info** — host CPU / memory / disk + service health
- The background services spawned at startup — box state sync,
  metrics collector, v2 job poller, v2 healthcheck.
- The complete REST surface (one consolidated table).

If you want the SDK side, see
[`src/boxlite/src/rest/litebox.rs`](../../src/boxlite/src/rest/litebox.rs).
If you want the formal API schema, see
[`openapi/box.openapi.yaml`](../../openapi/box.openapi.yaml).

---

## Architecture

```
┌──────────────────────────────────────────────────────────────────────────┐
│                              CLIENT SIDE                                  │
│                                                                          │
│   Python / Node / Rust SDKs            NestJS API (control plane)        │
│   • interactive boxes                  • issues jobs by v2 poll/direct │
│   • /attach WebSockets                   and the direct-create route   │
│   • file I/O, artifact ops, metrics    • collects healthchecks          │
└─────────────────────┬───────────────────────────────────┬────────────────┘
                      │                                   │
        HTTPS / WS    │                                   │ HTTP polling
        ──────────────┼───────────────────────────────────┼─────────────────
                      ▼                                   ▼
┌──────────────────────────────────────────────────────────────────────────┐
│                       RUNNER (this crate, Go)                            │
│                                                                          │
│  cmd/runner/main.go boots:                                               │
│    • api.ApiServer            HTTP/WS listener on :3003                  │
│    • BoxSyncService       every 10s, reconcile local→remote state    │
│    • metrics.Collector        rolling CPU + allocation snapshots         │
│    • v2.poller / executor     long-poll API for jobs (if ApiVersion==2)  │
│    • v2.healthcheck           push health+metrics (if ApiVersion==2)     │
│                                                                          │
│  pkg/api/controllers/ (HTTP layer)                                       │
│    box.go    Create, Start, Stop, Destroy, Resize, Recover, ...      │
│    artifact.go   PullArtifact, BuildArtifact, RemoveArtifact, ...        │
│    boxlite_exec.go         POST /exec, GET /executions/:id, ...          │
│    boxlite_exec_attach.go  GET /attach (WebSocket)                       │
│    boxlite_files.go        PUT/GET /files                                │
│    boxlite_metrics.go      GET /metrics                                  │
│    info.go, health.go      /info, /                                      │
│                                                                          │
│  pkg/services/           BoxService, BoxSyncService              │
│  pkg/boxlite/            Client (FFI wrapper), ExecManager, registry     │
│  pkg/cache/              BackupInfoCache, ArtifactErrorCache             │
│  pkg/runner/v2/          poller, executor, healthcheck                   │
│  internal/metrics/       host + per-box metrics collection               │
└───────────────────────────────────┬──────────────────────────────────────┘
                                    │ Go SDK FFI (sdks/go/)
                                    ▼
┌──────────────────────────────────────────────────────────────────────────┐
│   RUST RUNTIME (linked in-process via cgo)                               │
│                                                                          │
│   BoxliteRuntime → libkrun → VM (KVM / Hypervisor.framework)             │
│                              │                                           │
│                              ▼                                           │
│                          Guest agent over vsock                          │
│                              │                                           │
│                              ▼                                           │
│                          User process (e.g. /bin/sh)                     │
└──────────────────────────────────────────────────────────────────────────┘
```

The HTTP server and every background service share **one** `boxlite.Client`
instance (FFI wrapper around the Rust runtime). State that needs to survive
request boundaries — backup progress, artifact build/pull errors — lives in
the in-process TTL caches under `pkg/cache/`.

---

## Process model

`cmd/runner/main.go` brings up the process in this order:

1. **BoxLite runtime** is initialized via `boxlite.NewClient(...)`. This
   loads the Rust core, opens the BoxLite home, and is the single shared
   handle to the VM hypervisor. The client resolves the home the way
   boxlite-core would — `BOXLITE_HOME_DIR`, else `$BOXLITE_HOME`, else
   `.boxlite` under `$HOME` (or the passwd home when `$HOME` is unset) —
   passes it to core explicitly, and exposes it as `HomeDir()`, so the
   rest of the runner (checkpoint staging under `<home>/work/checkpoints`) reads the
   same directory as the runtime.
2. **Service singletons** are constructed and stashed on the
   `runner.GetInstance(...)` global: `BoxService`, `BackupInfoCache`,
   `ArtifactErrorCache`, `metrics.Collector`. Controllers later read them
   via `runner.GetInstance(nil)`.
3. **Background goroutines** are spawned (each one inherits the root
   context, so SIGTERM unwinds them cleanly):
   - `BoxSyncService.StartSyncProcess` — every 10 s, list local
     boxes, ask the API for boxes marked `started` (`skipReconcilingBoxes=true`)
     as well as `creating,starting,error` (`skipReconcilingBoxes=false`),
     and push eligible state mismatches to the API. One-way: **local state is
     authoritative**, the API is the replica being corrected, with explicit
     `canReport` guards:
     - A box the API already shows `STARTED` is never told `creating` — a
       configured-but-never-booted local record folds into Creating, and
       reporting it stale would walk the box backwards and raise a false
       pending that blocks destroy. Real runtime exits (`stopped`, `error`)
       still push through.
     - A box the API shows as `ERROR` is reconciled only when the local runtime
       proves `started` (with a recorded `StartedAt`) or `stopped`; `stopping`,
       `creating` (`Configured`), `error` (`Failed`), and `unknown` stay silent.
       If an older API rejects `PUT /box/:id/state` for an `ERROR` box with
       HTTP `400` during a mixed-version rollout or rollback, the runner logs a
       warning instead of an error and continues syncing remaining boxes.
   - `metrics.Collector.Start` — periodic CPU and allocation sampling
     for the `/info` and `/metrics` endpoints (see _Metrics_).
   - `healthcheck.Service.Start` and `poller.Service.Start` — only if
     `BOXLITE_API_VERSION=2`. These push health and pull jobs from the
     control plane.
4. **`api.ApiServer.Start`** registers routes and binds the HTTP
   listener. Synchronous; blocks the main goroutine until SIGTERM.

On `SIGTERM` or interrupt, the runner stops v2 job intake and status reporting, requests a
graceful VM shutdown and gives the HTTP server 5 s to drain. The outstanding
job poll can finish during that shutdown. At process exit the root context is
canceled and the BoxLite client closes the runtime.

---

## Workflows

### 1. Box lifecycle

Path prefix: `/boxes`. Every endpoint here is a thin controller that
calls into `r.Boxlite` (the Go SDK / Rust core). State transitions and
crash handling live in the runtime, not the runner.

| Method | Path                          | Controller              | Purpose                                                          |
| ------ | ----------------------------- | ----------------------- | ---------------------------------------------------------------- |
| `POST` | `/boxes`                      | `Create`                | Allocate box, pull/use artifact, return runtime version          |
| `POST` | `/boxes/:id/start`            | `Start`                 | Boot a stopped box (optional auth token + metadata)              |
| `POST` | `/boxes/:id/stop`             | `Stop`                  | Graceful or `force` shutdown                                     |
| `POST` | `/boxes/:id/destroy`          | `Destroy`               | Tear down completely                                             |
| `POST` | `/boxes/:id/recover`          | `Recover`               | Bring an `error` box back via a named strategy                   |
| `POST` | `/boxes/:id/is-recoverable`   | `IsRecoverable`         | Static check against `common.IsRecoverable(reason)`              |
| `POST` | `/boxes/:id/network-settings` | `UpdateNetworkSettings` | Set the outbound policy (`outboundEnabled` / `outboundAllowNet`) |
| `POST` | `/boxes/:id/backup`           | `CreateBackup`          | Kick off async backup; updates `BackupInfoCache`                 |
| `GET`  | `/boxes/:id`                  | `Info`                  | Combined state + backup state + runtime version                  |

`Create` and `Recover` take the outbound network policy as
`outboundEnabled` and an `outboundAllowNet` entry list. `outboundEnabled` is
required: a body without it, such as a job queued by an API that predates it,
is rejected as an invalid argument before the runner mounts volumes, creates
a box, or (for `Recover`) destroys the old one
(`networkSpec` in [`pkg/boxlite/client.go`](pkg/boxlite/client.go)).

`Info` is the only endpoint that fans out: it pulls live state from the
runtime _and_ backup state from `BackupInfoCache`, then fetches the
runtime version only when the box is `STARTED`. See
[`pkg/services/box.go`](pkg/services/box.go).

`CreateBackup` is fire-and-forget — the runtime starts the snapshot
upload asynchronously and the controller returns `201`. Failures detected
synchronously (e.g. the runtime rejected the request outright) write
`BackupStateFailed` into `BackupInfoCache` so that subsequent `Info`
calls surface the error reason. Per-stage progress comes from the
runtime side and is also reflected in the cache.

### 2. Artifact management

Path prefix: `/artifacts`. Runtime artifacts are OCI images cached at
`~/.boxlite/images/`. Pull and build are **async with an error-cache
sidecar**: the controller returns `202`, a goroutine runs the operation,
and the result is recorded in `ArtifactErrorCache` keyed by artifact ref
(or destination ref if pull is mirroring).

| Method | Path                 | Controller                  | Purpose                                                     |
| ------ | -------------------- | --------------------------- | ----------------------------------------------------------- |
| `POST` | `/artifacts/pull`    | `PullArtifact`              | Mirror image; optional push to destination registry         |
| `POST` | `/artifacts/build`   | `BuildArtifact`             | Build from Dockerfile + context hashes                      |
| `GET`  | `/artifacts/exists`  | `ArtifactExists`            | Yes/no local cache check                                    |
| `GET`  | `/artifacts/info`    | `GetArtifactInfo`           | Size, entrypoint, hash — `422` if error cached              |
| `POST` | `/artifacts/remove`  | `RemoveArtifact`            | Delete local image + clear error cache                      |
| `POST` | `/artifacts/tag`     | `TagImage`                  | Re-tag existing local image (deprecated)                    |
| `POST` | `/artifacts/inspect` | `InspectArtifactInRegistry` | Remote digest + size lookup                                 |
| `GET`  | `/artifacts/logs`    | `GetBuildLogs`              | Tail build log file; `follow=true` polls until image exists |

**Why a separate error cache.** Pull/build are decoupled from the
request, so clients can't see failures via the HTTP response. They poll
`/artifacts/info`, which returns `422 Unprocessable Entity` with the
error text when `ArtifactErrorCache.GetError(ref)` is set. `200` means
the image is ready; `404` means neither image nor cached error exists
(the operation is still in flight or was never started).

`GetBuildLogs` with `follow=true` streams the build log file and
**polls `ImageExists()` every 250 ms** to detect completion, then
gives the file 1 s of grace to flush before returning. There's no
explicit "build done" signal from the runtime — the image appearing in
the local store _is_ the signal.

### 3. Execution + attach

Path prefix: `/v1/boxes/:boxId/`. This is the runner's flagship workflow:
a long-lived bidirectional stdio channel between an SDK client and a
process inside a VM. The endpoints below split create / status / kill
(REST, idempotent) from stdio (`/attach` WebSocket, stateful).

| Method   | Path                    | Controller              | Purpose                                                         |
| -------- | ----------------------- | ----------------------- | --------------------------------------------------------------- |
| `POST`   | `exec`                  | `BoxliteExec`           | Async execution (`201 {execution_id}`) or synchronous (`sync: true` → `200 SyncExecResponse`) |
| `GET`    | `executions`            | `BoxliteListExecutions` | Live guest inventory, including main; never boots a stopped box |
| `GET`    | `attach`                | `BoxliteBoxAttach`      | Connect to the running main process                            |
| `GET`    | `executions/:id/attach` | `BoxliteExecAttach`     | WebSocket upgrade; bidirectional stdio + control                |
| `GET`    | `executions/:id`        | `BoxliteGetExecution`   | Status (`running` / `completed`, `exit_code` when done)         |
| `POST`   | `executions/:id/signal` | `BoxliteExecSignal`     | Send a cooperative signal (whitelist)                           |
| `POST`   | `executions/:id/resize` | `BoxliteExecResize`     | Resize TTY (cols, rows) — TTY-only                              |
| `DELETE` | `executions/:id`        | `BoxliteExecKill`       | Atomic kill + evict                                             |

#### Runner error responses

See [Cloud request failures](../../docs/reference/errors.md#cloud-request-failures) for
shared codes and recovery steps. Before a WebSocket upgrade, attach refusals include
`X-BoxLite-Error-Code`. The shared Go HTTP error middleware (`apps/libs/common-go/pkg/errors`)
logs `4xx` responses at `WARN` and `5xx` responses at `ERROR`, including `code` and `box_id`
fields. The following distinctions matter when tracing a Runner response.

| Situation | Runner behavior |
| --- | --- |
| Start or stop encounters an unfinished checkpoint | `409 invalid_state` |
| A lifecycle operation hits a runtime limit | `429 resource_exhausted`. Only disk exhaustion sets `recoverable: true`. |
| A lifecycle operation hits a temporary host or engine failure | `503 upstream_unavailable` with `Retry-After` |
| A Box is missing | Start, stop and individual execution status probes return `404 not_found`. This ends SDK reconnects. Exec creation, listing, control and attach return `502 upstream_unavailable` for a missing assigned Box. |
| The Runner rejects the platform credential | `401 unauthenticated` with `X-BoxLite-Error-Code: upstream_unavailable`. The hosted API reports `502 upstream_unavailable`. |
| Invalid signal or non-TTY resize | `400 invalid_argument` |
| A command reaches its synchronous execution limit | `408 timeout`. An upstream deadline returns `504 timeout`. |
| The runtime reports a stopped Box | `409 stopped` |
| An attach slot is occupied | `409 invalid_state` for a live client, `503 upstream_unavailable` while a lost transport still holds the slot |
| The runtime closes or the host runs out of capacity | `503 upstream_unavailable` with `Retry-After` for confirmed host capacity failures |

Background jobs send `errorReason` and `code` for classified failures. Only the
storage recovery patterns add `recoverable: true`. A host write returning ENOSPC keeps
that marker and reports `engine_unavailable`. A registry rate limit reports
`resource_exhausted` without a storage recovery marker. The API uses the marker
independently of the code when reconciling a late creation result.

Inventory returns the guest's real `execution_id`, `argv`, `started_at` (Unix
milliseconds), `tty`, and `is_main_session`. Status, signal, resize, kill, and
attach can recover an execution absent from the runner's local manager using
that ID. Recovery keeps the API's box identifier as the ownership boundary;
it does not substitute the runtime's internal box UUID.

Control recovery does not acquire guest output. The first attach claims the
single SDK output reader and reconnects reuse the same bounded broadcaster;
an existing reader is never stolen. A completed execution's status remains
available during retention. Main uses the container ID across box restarts,
so a closed cached main is replaced only when the live guest inventory reports
that ID again, without reusing the old output backlog.

#### Call graph

Layered view: HTTP route → controller → `ExecManager` registry → SDK
handle. Indentation = "calls".

```
pkg/api/controllers/boxlite_exec.go
├─ BoxliteExec(ctx)                           POST /exec
│  ├─ (sync: false / default)                 ExecManager.Start(ctx, bx, ...) → 201 {execution_id}
│  └─ (sync: true)                            validateSyncExec → Go SDK Cmd{Sync: true}.Exec → 200 SyncExecResponse (bypasses ExecManager)
├─ BoxliteGetExecution(ctx)                   GET /executions/:id (status)
│  └─ ExecManager.Resolve(ctx, bx, id, boxID)  recover control; select on Done
├─ BoxliteExecKill(ctx)                       DELETE /executions/:id
│  └─ ExecManager.Kill(id)                    atomic kill + evict
├─ BoxliteExecSignal(ctx)                     POST /signal (whitelist enforced)
│  └─ ExecManager.Signal(id, sig)             execHandle.Signal
├─ BoxliteExecResize(ctx)                     POST /resize
│  └─ ExecManager.ResizeTTY(id, rows, cols)   TTY-only; 400 otherwise
pkg/api/controllers/boxlite_exec_attach.go
└─ BoxliteExecAttach(ctx)                     GET /attach   (WebSocket upgrade)
   ├─ ManagedExec.MarkConnected()             409 on occupied slot, 503 on confirmed transport loss during cleanup
   └─ runAttachLoop(parentCtx, conn, exec, boxId, execId)  4 goroutines, fail-fast cancel
      ├─ conn.SetReadDeadline(now + 45s)      45s = 3 × Ping interval; trips ReadMessage on dead peer
      ├─ conn.SetPongHandler(reset deadline)  each Pong pushes it out — until the loop is cancelled
      ├─ attachOutput.pump() × {1,2}          stdout 0x01 / stderr 0x02 frames (subscribed to ManagedExec broadcaster)
      ├─ readClientFrames()                   binary → stdin; text JSON → control; drains past cancel
      │  └─ handleControlFrame()              resize | signal (whitelist) | stdin_eof
      ├─ runKeepalive()                       WS Ping every 15s
      ├─ (on exec.Done) writeJSONFrame()      sends {"type":"exit",...} + Close
      ├─ awaitPeerClose(conn, readerDone)     RFC 6455 §5.5.1: hold TCP for the peer's Close, ≤ 5 s
      └─ logAttachSessionEnd()                one line per session + exec_attach_sessions_total

pkg/boxlite/exec_manager.go
├─ ExecManager (struct)                       map[id]*ManagedExec + cleanupLoop
│  ├─ Start(ctx, bx, ...)                     io.Pipe pair, bx.StartExecution
│  │  └─ go func() { handle.Wait(); ... }     records ExitCode/Err, closes Done
│  ├─ Get / WriteStdin / Signal / ResizeTTY / Kill
│  └─ cleanupLoop(30s)
│     └─ runCleanupOnce(now)                  snapshot map under RLock
│        └─ evaluateExec(e, ...)              4-stage reap policy
│           ├─ age > maxLifetime   → killAndEvict   (hard 24h cap)
│           ├─ Done && age > 5m    → evictExited    (no signal)
│           ├─ idle > reconnectGrace → escalate(SIGHUP)
│           ├─ idle > shutdownGrace  → escalate(SIGTERM)
│           └─ idle > shutdownGrace  → killAndEvict (SIGKILL)
├─ ManagedExec (struct)                       per-exec state; attachMu guards attach fields
│  ├─ MarkConnected / MarkDisconnected        single-attach slot
│  └─ AttachStdin / AttachResize / AttachSignal / AttachCloseStdin
├─ execHandle (interface)                     Signal | Kill | ResizeTTY | Wait | Close
└─ sdkExec (struct)                           adapter → *boxlite.Execution (FFI to Rust)
```

When `POST /exec` sets `"sync": true`, `BoxliteExec` bypasses `ExecManager` and
stream broadcasters altogether: it validates `command` (non-empty), `tty: false`,
`stdin == nil`, `timeout_seconds` (`0.1`–`300.0`, default `30s`), and
`max_output_bytes` (`1024`–`10485760`, default `1048576`) up front (`400`
`InvalidArgumentError`), then executes `bx.Command(...)` with `Cmd{Sync: true}`
directly via `Cmd.Exec(ctx)`. Completed runs, including non-zero and negative
exit codes, return `200 SyncExecResponse`. See [Runner error responses](#runner-error-responses)
for command timeouts and dependency failures.

#### Timing spans

The runner emits OpenTelemetry spans at the real job and SDK seams, without adding
success-path logs or per-output-frame telemetry:

| Span | Start → end | Attributes |
| --- | --- | --- |
| `job` | Accepted job execution → completion report returns | `job.id`, `job.type`, `box_id` for box jobs |
| `job.wait` | Job `createdAt` → runner `Execute` starts; invalid/future timestamps are skipped | Inherited job context |
| `job.prepare` | CREATE_BOX payload decoding start → backend create begins | `box_id` |
| `box.create_prepare` | `Client.Create` validation/options/volume preparation → native lookup begins | `box_id` |
| `box.plan_agent_mounts` | Child of `box.create_prepare` covering installation and volume conflict checks. Recovery reuses its preflight plan and skips this step. | `box_id` |
| `box.get_or_create` | Immediately around `Runtime.GetOrCreate` | `box_id` |
| `box.start` | Immediately around `Box.Start`; includes image pull and total VM startup | `box_id` |
| `update_job_status` | Job status report → API response/retry outcome | `job.id`, `job.status` |
| `box.exec.start_execution` | Immediately around `Box.StartExecution`, not map registration | `box_id`, `execution_id` |
| `box.exec.ws_resolve` | Attach execution lookup/adoption → resolution outcome | `box_id`, `execution_id` |
| `box.exec.ws_accept` | Single-attach claim and WebSocket Upgrade → 101 or rejection | `box_id`, `execution_id` |
| `box.exec.attach_output` | Immediately around the SDK output-reader attach | `box_id`, `execution_id` |
| `box.exec.wait` | Execution `Wait` start → process exit/error | `box_id`, `execution_id`, `exit_code` |
| `box.exec.exit_frame` | Exit JSON write start → WebSocket write outcome | `box_id`, `execution_id`, `exit_code` |

`job` is the parent of job execution and `update_job_status`. `backend.Create` remains under `execute_CREATE_BOX`; only secret resolution uses the shorter `job.prepare` context. The `Wait` goroutine uses a
context explicitly captured from `StartExecution`, so returning the execution ID does not
detach its lifetime from the trace. `box.exec.wait` measures process completion; the API's
`box.exec.http` histogram measures execution acceptance through the API response finishing,
not command completion. Job execution failures set span error status without copying runner error text into attributes
or events; the existing log and status report retain the detail, with the trace ID available for correlation. No Rust/VMM change
or new metric reader is required: durations come from the existing tracing pipeline and
are stored in `otel_traces` when the collector exports to ClickHouse.

#### Execution lifecycle

An execution moves through four phases. The diagram below shows every
transition and which entry point triggers each.

```
                 ┌─────────────────────────────────────┐
                 │ 1. CREATE                           │
                 │    POST /exec  →  execution_id      │
                 │    server spawns process in VM      │
                 │    ManagedExec inserted into map    │
                 └──────────────┬──────────────────────┘
                                │
                                ▼
                 ┌─────────────────────────────────────┐
                 │ 2. ATTACH                           │
                 │    GET /attach (WebSocket upgrade)  │
                 │    MarkConnected: claim slot      │
                 │    bidirectional pump runs          │
                 └─────┬─────────────────────────┬─────┘
                       │                         │
                       │ process exits           │ WS dies
                       ▼                         ▼
          ┌──────────────────────┐    ┌──────────────────────────┐
          │ 3a. CLEAN EXIT       │    │ 3b. DETACH               │
          │  Done fires          │    │  MarkDisconnected fires  │
          │  exit frame sent     │    │  attach slot released    │
          │  WS Close (normal)   │    │  process keeps running   │
          │  evict after 5m      │    │  reap clock starts       │
          └──────────────────────┘    └────────┬─────────────────┘
                                               │
                            ┌──────────────────┼──────────────────┐
                            │ within 5 min     │ past 5 min       │
                            ▼                  ▼                  │
                 ┌─────────────────┐   ┌──────────────────────┐   │
                 │ 4a. REATTACH    │   │ 4b. REAP             │   │
                 │  GET /attach    │   │  SIGHUP → 30s        │   │
                 │  reuse same id  │   │  SIGTERM → 30s       │   │
                 │  flags reset    │   │  SIGKILL + evict     │   │
                 │  back to (2)    │   │  (or 24h hard cap)   │   │
                 └─────────────────┘   └──────────────────────┘   │
                                                                  │
                          after 5m + escalation, exec is gone ────┘
```

##### Why this shape

- **Single-attach** keeps PTY semantics intact. Two clients reading from
  one PTY would race on stdin and split stdout output unpredictably.
- **Detach without kill** lets a client survive transient connection
  drops (LB idle timeout, network blip) without losing the running
  process. Matches the E2B model.
- **Reap escalation (SIGHUP → SIGTERM → SIGKILL)** mirrors the standard
  Unix shutdown sequence used by systemd, Kubernetes, and Docker.
  Cooperative processes (`bash`, `python -i`, `psql`) clean up on SIGHUP.
- **24 h hard cap** prevents a forgotten session from holding resources
  forever. Configurable.

#### `/attach` wire protocol

`GET /v1/boxes/{box_id}/executions/{exec_id}/attach` upgrades to a
WebSocket carrying stdin, stdout, stderr, and control on one connection.

`GET /v1/boxes/{box_id}/attach` selects the running main command and returns
its `x-boxlite-execution-id` on upgrade. Both routes share one output reader
and one client slot. A missing main session returns 404. A second client gets 409.

On either route, `stdin=0` or `stdin=false` makes just that socket read-only.
The first signal, resize and stdin EOF of each kind receive `read_only_attach`.
Binary input receives that error followed by close code 1008. Omit `stdin` or
use `1` or `true` for a writable connection. Other or repeated values return 400.

```
Client → Server                       Server → Client
─────────────────                     ─────────────────
Binary [stdin bytes]                  Binary [0x01 | stdout bytes]
                                      Binary [0x02 | stderr bytes]   (non-TTY only)
Text JSON {"type":"resize","cols","rows"}
Text JSON {"type":"signal","sig":N}   Text JSON {"type":"exit","exit_code":N}
Text JSON {"type":"stdin_eof"}        Text JSON {"type":"error","message":"..."}
                                      WS Ping every 15 s           ← keepalive
WS Pong (auto)                        WS Close on normal exit
WS Close (the answer to it)
```

Notable properties:

- **No SSE base64 bloat.** Stdout/stderr are raw bytes; the only
  framing overhead is the 1-byte channel prefix (~0.025% on 4 KB
  chunks).
- **No per-keystroke HTTPS round trip.** Stdin rides the same persistent
  connection — latency is one local-to-server WS frame, not one HTTP
  POST with auth handshake.
- **TTY mode merges stdout/stderr** in the kernel; the server only
  emits the `0x01` channel. Non-TTY mode emits both.
- **Server-driven keepalive.** Even with no application I/O, the server
  sends a WS Ping every 15 seconds, well under any reasonable
  intermediary's idle timeout (CloudFront default 30 s, ALB 60 s,
  Heroku 55 s).
- **The close is a handshake.** RFC 6455 §5.5.1 lets an endpoint drop the
  TCP connection only once a Close has been both sent _and received_, so
  after its own the server waits for the client's — or for the client to
  drop the socket — bounded at 5 s. Dropping it unilaterally strands any
  intermediary still relaying the `101`, which an external load balancer
  reports as a failed upgrade rather than as the clean exit it was.
- **Single-attach.** An occupied slot returns 409 `invalid_state` before
  upgrade. If the runner has confirmed transport loss and is still freeing
  the slot, it returns 503 `upstream_unavailable`. The slot can remain held
  after the exit frame until the close handshake finishes. The runner
  detects a silent client when its Pings go unanswered for 45 seconds.

#### Attach session logs and metrics

Every attach session leaves exactly one log line when it ends, and every
refused attach one more. They are what lets two sides of a disconnect be
matched: the SDK logs its side of the same event (see the Rust SDK's
`attach_ws_pump`), and the timestamps and reasons line up. Only byte
counts are logged — never headers, the request URL, stdin or output.

| Line | Level | When |
| --- | --- | --- |
| `boxlite exec attach session ended` | INFO for `exec_done` and `client_close`, WARN otherwise, ERROR for `panic` | Every session, once |
| `boxlite exec attach refused` | WARN | Invalid query, failed Box or execution lookup, or refused slot claim |
| `boxlite exec attach upgrade failed` | WARN | Upgrade rejected after the slot was claimed |

For handshake failures, match `trace_id` (when present) to the API trace.
`stage`, `status` and `reason` distinguish a busy slot (`claim`, 409,
`slot_occupied`) from an execution lookup failure (`resolve`, 404, `not_found`).
Once the guest identifies the main execution, `execId` stays in the refusal log
even if the Runner cannot open its output reader.

The session-end line carries `boxId`, `execId`, `reason`, the first
error's text, the client's Close status code when there was one, how long
the socket was up, per-stream replayed / sent / dropped bytes, whether the
exit frame was sent, whether the exec had finished, and how many sessions
the exec has had. On `exec_done`, a normal peer Close (1000) paired with a
successfully sent exit frame produces no `firstError` or `clientCloseCode`.
A client Close that ends a running exec still includes its close details.

`reason` is one of:

| Reason | Meaning |
| --- | --- |
| `exec_done` | The exec finished; the exit frame was sent (or its drain timed out). |
| `client_close` | The client sent a WebSocket Close frame. |
| `read_only_attach` | The client sent binary input to a read-only connection (1008). |
| `pong_timeout` | No frame from the client for 45 s (3 × keepalive). On a still-running exec this means the client stopped reading. |
| `read_error` | Any other read failure: a dropped socket, a reset, a killed client process. These cannot be told apart from a network cut. |
| `write_failed` | An output frame or a keepalive Ping could not be written. |
| `upgrade_failed` | The WebSocket upgrade itself failed. |
| `panic` | A goroutine of the attach loop panicked. The slot is still released. |
| `server_shutdown` | The server shut the connection down with no error reported and the exec still running. |

The `/metrics` endpoint exposes these events under `exec_attach_sessions_total{reason}`
and `exec_attach_refusals_total{reason}`. Slot refusal reasons are `slot_occupied`,
`reaping`, and `transport_lost`.

#### Exec lifecycle logs

Every async exec started through `POST /exec` leaves one line when the runner
accepts it and one when it ends. A start the handler refuses leaves one line
saying why. With the attach lines above, a query can count per `execId` how
many execs reached a terminal state.

A request with `sync: true` bypasses `ExecManager` and leaves neither line.
It leaves a refusal line only when its body fails to decode, which is checked
before the sync and async paths split.

| Line | Level | When |
| --- | --- | --- |
| `boxlite exec accepted` | INFO | The SDK returns the execution ID |
| `boxlite exec finished` | INFO | The process has exited and its output is drained |
| `boxlite exec start refused` | WARN | The handler refuses a start |

`accepted` carries `boxId`, `execId`, `tty` and `timeoutMs` (`0` is
unbounded). `finished` carries `boxId`, `execId`, `exitCode` and
`durationMs`, plus what applies:

- `termination`: who ended the exec when the runner did. `client_kill` is
  `DELETE /executions/{id}`; `reaper` is a signal or kill from the cleanup
  loop. It is absent when the process exited on its own and when a client
  signal sent through `POST /signal` ended it. `client_kill` outranks
  `reaper` whichever came first: a client kill that the cleanup loop
  finishes stays a `client_kill`.
  A reattach drops a pending `reaper` signal with the escalation clock it
  resets, so a signal the process ignored is not held against it.
- `error`: `Wait` failed, for example because the box stopped. That exit is
  not confirmed: count as an exit only a line without `error`.
- `recovered=true`: the runner process did not start the exec; the manager
  found it on the box, so it has no `durationMs`.

`boxlite exec start refused` carries `boxId`, `stage`, `status` and a fixed
`reason` per the table below. From `box_lookup` on they are the status and
error code of the response the client gets, so any other SDK error class
appears as the client sees it. It carries no error text at any status: a
start failure reports what the guest said, which can quote an environment
value or container init output.

| `stage` | `status` | `reason` |
| --- | --- | --- |
| `runner` | 500 | `internal` |
| `decode` | 400 | `invalid_request` |
| `box_lookup` | 502 | `upstream_unavailable` |
| `start` | 409 | `stopped`, `invalid_state` |
| `start` | 400 | `invalid_argument` |
| `start` | 500 | `internal` |

Nothing from the request is logged: no command, arguments, environment,
user or working directory, and no stdin or output.

#### Reaping policy

The background `cleanupLoop` ticks every 30 s and applies the policy
below to executions started through the manager. Recovered guest sessions,
including main, are not subject to its orphan or maximum-lifetime policy;
discovery must not turn observation into a decision to kill a guest workload.
Completed recovered sessions still use the same retention period. All three
timers for manager-started executions are independently configurable via
environment variables.

| Trigger                              | Action              | Default | Env var                        |
| ------------------------------------ | ------------------- | ------- | ------------------------------ |
| Age since `created` > cap            | atomic kill + evict | 24 h    | `BOXLITE_MAX_SESSION_LIFETIME` |
| `Done` fired ≥ 5 min ago             | evict (no signal)   | 5 min   | (not configurable)             |
| `!Connected` and idle > grace        | SIGHUP              | 5 min   | `BOXLITE_RECONNECT_GRACE`      |
| After SIGHUP, idle > shutdown grace  | SIGTERM             | 30 s    | `BOXLITE_SHUTDOWN_GRACE`       |
| After SIGTERM, idle > shutdown grace | SIGKILL + evict     | 30 s    | `BOXLITE_SHUTDOWN_GRACE`       |

Reattaching inside the reconnect grace resets `SignaledHUP` and
`SignaledTERM` so a subsequent disconnect starts a fresh clock.
Durations accept Go's `time.ParseDuration` syntax (e.g. `5m`, `30s`,
`24h`, `90s`).

If the underlying SDK can't deliver arbitrary POSIX signals,
`sdkExec.Signal` returns `ErrSignalUnsupported`; the reaper logs a
warning and falls through to `Kill()` immediately. Exercised in
[`exec_manager_test.go::TestExecManagerSignalUnsupportedFallsThroughToKill`](pkg/boxlite/exec_manager_test.go).

#### Signal whitelist

`POST /signal` accepts only cooperative signals. SIGKILL goes through
`DELETE /executions/:id` instead; the signal endpoint _needs_ the
atomic kill+evict that DELETE provides.

| Allowed                                                                           | Rejected with 400                                            |
| --------------------------------------------------------------------------------- | ------------------------------------------------------------ |
| 1 (HUP), 2 (INT), 3 (QUIT), 6 (ABRT), 10 (USR1), 12 (USR2), 15 (TERM), 28 (WINCH) | 9 (KILL), 17/19/23 (STOP variants), 18 (CONT), anything else |

STOP/CONT are rejected because they bypass PTY line discipline (so a
PTY-aware program won't notice them) and because a stopped process
holds RAM forever while looking idle to the reaper — a footgun, not
a feature.

### 4. File I/O

| Method | Path | Controller | Purpose |
| --- | --- | --- | --- |
| `PUT` | `/v1/boxes/:boxId/files?path=<dest>&overwrite=false` | `BoxliteFileUpload` | Stream tar through Go/C to guest extraction |
| `GET` | `/v1/boxes/:boxId/files?path=<src>` | `BoxliteFileDownload` | Stream guest tar as `application/x-tar` |
| `POST` | `/v1/boxes/:boxId/file-uploads` | `FileUploadSessions` | Create a chunked upload session for a running box |
| `GET` | `/v1/boxes/:boxId/file-uploads/:uploadId` | `FileUploadSessions` | Query session offset, state, and terminal error |
| `HEAD` | `/v1/boxes/:boxId/file-uploads/:uploadId` | `FileUploadSessions` | Return `Cache-Control: no-store` and `Upload-Offset` without a body |
| `PATCH` | `/v1/boxes/:boxId/file-uploads/:uploadId` | `FileUploadSessions` | Append one ordered binary chunk at `Upload-Offset` |
| `POST` | `/v1/boxes/:boxId/file-uploads/:uploadId/complete` | `FileUploadSessions` | Finalize an upload session with `total_bytes` |
| `DELETE` | `/v1/boxes/:boxId/file-uploads/:uploadId` | `FileUploadSessions` | Cancel an active upload session |

Uploads default to `overwrite=true`. With `overwrite=false`, existing directories
can receive new files, but an occupied file, symlink or incompatible directory
entry fails with HTTP 409 (`already_exists`) without replacing existing contents.
New entries written before a conflict can remain; uploads do not roll back.
Malformed boolean values return 400. For example, an archive containing `new.txt`
then an existing `keep.txt` can leave `new.txt` behind when `keep.txt` conflicts.

Uploads stream to the guest and land according to the archive's first entry,
with or without a `source_is_dir` hint. The guest ignores that hint. REST SDK
`copy_into(overwrite=false)` refuses safely when remote support is unknown,
since older runners ignore the query parameter.

#### Per-box upload cancellation

[`Client.PrepareFileUpload`](pkg/boxlite/upload.go) rejects admissions once the
runner is closing, serializes chunked upload preparation with checkpoint and
lifecycle operations on the target box, verifies the box is running from
persisted runtime state before resolving the current box handle, and returns a
per-box upload `context.Context`.

The upload context is canceled when that box is explicitly stopped, evicted,
forgotten, replaced by import, removed by checkpoint recovery, or when the
runner shuts down or closes. `PrepareFileUpload` also cancels an existing
upload context when persisted runtime state is neither `Running` nor `Paused`,
while `Paused` rejects new admissions and preserves the existing context.

[`PrepareBoxliteFileUpload`](pkg/api/controllers/boxlite_files.go) pairs the
upload context with a live identity check on `State`, `PID`, and `StartedAt`,
and [`file_upload_errors.go`](pkg/api/controllers/file_upload_errors.go) maps
upload session errors and retained failure messages to canonical HTTP error
envelopes.

#### Upload session state machine and backpressure

[`fileUploadSession`](pkg/api/controllers/file_upload_sessions.go) streams
ordered chunks into a single guest copy worker through an `io.Reader` backed by
a bounded `4 × 1 MiB` queue (`fileUploadSlots = 4`, `fileUploadChunkBytes = 1 MiB`).

- **Ordered single-writer intake:** `beginAppend` verifies the expected byte
  offset and reserves a single in-flight append slot (`errUploadAppendBusy` on
  concurrent append). When all four queue slots are occupied, `beginAppend`
  blocks until the extractor finishes consuming a queued chunk or the request
  or session context ends. `finishAppend` releases the append reservation,
  ignores zero-byte releases without advancing the offset, rejects chunks larger
  than `1 MiB`, appends the chunk, and lazily starts the background copy worker
  on the first non-empty chunk.
- **State transitions and completion:** Sessions start in `receiving` (which
  can transition to `completing`, `cancelled`, or `failed`), and `completing`
  (entered on `complete` with `total == offset > 0` and no active append)
  transitions to `completed` or `failed`. Once `completing` drains the
  queue, `Read` returns `io.EOF` so the guest extractor can finalize; repeated
  `complete` calls during `completing` return `errUploadFinishing`, and terminal
  results (including bounded retained errors) replay on subsequent checks.
  Terminal sessions release the queue and references to the upload target, so
  replaying a result does not touch the box target.
  `abort` transitions `receiving` to `cancelled` and is idempotent on
  `cancelled`.
- **Timeouts and slow-consumer progress:** A session tracks a 1-minute idle
  window during `receiving`, a 2-minute finalizing window during `completing`,
  a 15-minute hard lifetime cap (`hardExpiry`), and a 10-minute terminal
  retention window. Each non-empty `Read` from the queue refreshes `nextExpiry`
  for the active state (`+1m` while `receiving`, `+2m` while `completing`),
  always capped at `hardExpiry`, so a slow guest extractor draining queued
  chunks does not trigger a false idle timeout while the uploader waits on
  backpressure.
- **Per-box cancellation and liveness:** `bindTarget` links the session to
  the box's `lifetime` upload context. Canceling `lifetime` or a failed
  `checkBox` identity check cancels a `receiving` session or fails a
  `completing` session with `errUploadBoxStopped`.

#### Upload session handlers

[`NewFileUploadSessions`](pkg/api/controllers/boxlite_file_upload_sessions.go)
registers the chunked upload routes on the authenticated `/v1/boxes` group
in [`server.go`](pkg/api/server.go) using `PrepareBoxliteFileUpload`. When
request logging is enabled, `PreserveFileUploadReadWriter` runs before
`sloggin.New` so the underlying `gin.ResponseWriter` stays accessible for
`http.ResponseController.SetReadDeadline` to interrupt blocked body reads when
a session is canceled or expires.

- **Headers and request bodies:** `POST /v1/boxes/:boxId/file-uploads` requires
  `X-Boxlite-Upload-Organization` and `X-Boxlite-Upload-Principal` headers and
  a single JSON metadata object (`<= 8 KiB`) with a non-empty `path` (no NUL
  bytes) and optional boolean `overwrite` (default `true`). `PATCH` requires
  one canonical `Upload-Offset` header, `Content-Type: application/octet-stream`,
  at most one `Content-Encoding` header (`identity` only if present), and a
  positive `Content-Length` without `Transfer-Encoding` (`<= 1 MiB`, otherwise
  HTTP `413` `upload_chunk_too_large`), returning `204` with the updated
  `Upload-Offset`. A `PATCH` body read interrupted by a deadline returns `504`
  (`upload_timeout`), by session cancellation or box stop returns `409`
  (`upload_state_conflict`), and by a truncated body returns `400`
  (`incomplete_upload_chunk`). `POST .../complete` accepts a single JSON object (`<= 8 KiB`)
  with positive `total_bytes`. Successful `GET` status responses include `Cache-Control: no-store`, `HEAD` returns `Cache-Control: no-store` and `Upload-Offset` with an empty body, and `429` (`upload_capacity`) responses include `Retry-After: 5`.
- **Quota pre-reservation:** Before calling `PrepareBoxliteFileUpload` to lock
  the box or probe the guest, `create` acquires `FileUploadSessions.mu` and
  counts in-flight reservations (`pendingAll`, `pendingOrg`) together with
  existing sessions against the global (`16` active / `1024` records) and
  per-organization (`4` active / `256` records) limits. Exceeding any limit
  returns `429` (`upload_capacity`, `Retry-After: 5`) without calling `prepare`.
  If `prepare` fails or panics, a deferred cleanup releases the reservation.
  After `prepare` succeeds, `create` releases the reservation and checks both
  the request and the box upload context under the same lock. If either has been
  canceled, it publishes no session. Published sessions outlive the request.

Run the focused handler tests with
`make test:apps:runner FILTER=TestFileUpload RACE=1`
(add `BOXLITE_DEPS_STUB=1 SETUP_DONE=1` when using stubbed deps).

### 5. Per-box metrics

`GET /v1/boxes/:boxId/metrics` returns the JSON shape in
[`pkg/api/controllers/boxlite_metrics.go`](pkg/api/controllers/boxlite_metrics.go):
CPU %, memory and root disk usage and totals, exec counts (`commands_executed_total`,
`exec_errors_total`), bytes shipped over `/attach`, VM create + boot
durations, and network counters. Unavailable readings are reported as `0`; all
resource and network counter keys are always emitted in JSON (including `0`) so
REST clients can read zero baselines without treating them as `null`/`None`,
while `create_duration_ms` and `boot_duration_ms` are omitted when zero.
A Box that is not running returns `409`. All values come from
`r.Boxlite.BoxMetrics(ctx, boxId)` and are not aggregated by the runner.

With `BOX_METRICS_ENDPOINT` set, the Runner also samples running Boxes every
30 seconds and sends resource readings to the trusted Collector. See the
[history contract](../infra/docs/clickhouse.md#box-metric-history-contract)
for credentials, retries, storage and verification.

### 6. Runner info + Prometheus

| Method | Path       | Controller    | Purpose                                 |
| ------ | ---------- | ------------- | --------------------------------------- |
| `GET`  | `/`        | `HealthCheck` | Liveness + version (public)             |
| `GET`  | `/info`    | `RunnerInfo`  | Host metrics + service health + version |
| `GET`  | `/metrics` | promhttp      | Prometheus scrape endpoint              |

`/info` combines:

- A snapshot from `metrics.Collector.Collect(ctx)` — host CPU load
  average, CPU/mem %, summed allocated CPU/RAM across running boxes,
  disk usage of the BoxLite home's filesystem, artifact count, started
  box count.
- `runner.InspectRunnerServices(ctx)` — pings the BoxLite runtime with
  a 2 s timeout and reports `boxlite: healthy|<err>`.

The Prometheus endpoint is the standard `promhttp.Handler()` and exposes
the counters maintained in `pkg/common/` (operation counts, etc.).

### 7. Guest SSH

| Method   | Path                          | Controller            | Purpose                                                                          |
| -------- | ----------------------------- | --------------------- | -------------------------------------------------------------------------------- |
| `POST`   | `/v1/boxes/:boxId/ssh`        | `BoxliteSSHConfigure` | Strict `SshConfig` parse → one `SSH().Configure` on a running box                |
| `POST`   | `/v1/boxes/:boxId/ssh/enable` | `BoxliteSSHEnable`    | Enable saved configuration on a running box; otherwise `409`                     |
| `GET`    | `/v1/boxes/:boxId/ssh`        | `BoxliteSSHStatus`    | `SshStatus`; stopped boxes answer disabled from persisted state                  |
| `DELETE` | `/v1/boxes/:boxId/ssh`        | `BoxliteSSHDisable`   | Disable on a running box; otherwise `409`. Repeatable while running; never boots |

- **Running-state checks.** Configure on a box observed as not running answers
  `409 invalid_state`; the API resumes a box first when its policy allows. The
  runner checks before and after taking the handle, as for the guest tunnel.
  The shared helper retains the tunnel's known race: after a runner restart,
  a fresh handle can still boot a box that exits after these checks. Preventing
  that race requires a runtime operation that cannot implicitly start a box.
- **No handle churn.** Status reads a stopped or never-started box's state
  and returns the zero disabled status without fetching a handle (see `evictBox`).
  Enable and disable instead return `409 invalid_state`; they never claim a
  saved-state change succeeded on an idle box. Other states, such as paused,
  also answer `409`. The SDK prevents these mutations from starting a box even
  if it stops after the runner's checks.
- **Strict body.** The parser matches member names exactly and rejects unknown,
  case-variant, duplicate, missing, and `null` members (`ca` may be `null`).
  Every rejection is the fixed `400 invalid SSH configuration`, so private key
  material is never echoed.
- **Once.** The guest restarts its listener on every accepted configure, so
  nothing retries it.

---

## GCP Filestore volumes

A box mounts a **Filestore volume** — a Volume row whose data directory lives
on a Filestore NFS instance, created through the volume API with
`storageBackend: "performance"` and an optional `instance` field. It is mounted
by the same `managed_volume` selector as bucket-backed volumes. The reference
carries the instance's **logical name**; the API resolves the address from GCP
Filestore and dispatches it to the runner with the mount, so recreating an
instance under the same name reuses the same logical identity without a change
to historical boxes.

### Instance configuration (API side)

For local testing, start [standalone NFS](../infra-local/README.md#standalone-nfs)
on the Linux runner host. Start the API with `NODE_ENV=development FILESTORE_LOCAL_MOCK=true`
and create a volume with `{"name":"scratch","storageBackend":"performance"}`.
The API selects `local-ganesha` and sends `127.0.0.1:/boxlite` to the runner
without calling GCP. The switch requires development or test mode and empty
or unset `FILESTORE_INSTANCES`. It does not emulate cloud IAM or provisioning.

`FILESTORE_INSTANCES` is an environment variable of the **API** deployment —
a JSON object list declaring which GCP Filestore instances a create may
auto-assign to or a mount dispatch may resolve to:

```bash
FILESTORE_INSTANCES='[{"instance":"boxlite-filestore-stage","project_id":"boxlite-dev-project","zone":"us-east4-a"}]'
```

Validation runs when the API starts: invalid JSON, a duplicate instance, a name
outside `^[a-z](?:[a-z0-9-]{0,61}[a-z0-9])?$`, or invalid project/zone values refuse to
start the API. Without the local mock, an unset or empty value disables
Filestore. A volume create naming an instance outside the
list fails loudly; the runner configures no instances of its own and mounts the
resolved target the dispatch carries.

`instance` is the logical mount identity, while `server` and `export` identify
the NFS target. The runner validates all three on every reference before
per-call mount deduplication, requires one target per instance within a request,
and passes `subpath` and `readOnly` through for each Box mount. A first
read-only mount cannot create the volume directory.

### How it mounts

- One NFSv4.1 mount per instance is shared by every box referencing it. The
  runner creates it on demand and reclaims it when no box record references it.
  An existing mount is reused only after `findmnt` confirms NFSv4 and the exact
  `server:export` source; a different target fails with a mount mismatch.
- A box binds to `/mnt/boxlite-filestore-<instance>/<volume_id>`. The directory
  is named by volume ID, so boxes sharing a volume share data. It is created
  with `chmod 0777` — NFS permissions are real, unlike the FUSE backends'
  faked ones.
- Per-instance mutexes serialize mount, record, and reclaim decisions. Create
  rolls back records written before a later volume or final record write fails.
  After a successful record rollback, it immediately reclaims any resulting
  unreferenced Filestore mounts, independently of scheduled cleanup and its
  dry-run mode. A record rollback failure skips reclaim because references
  cannot be verified. New mounts create the empty record directory before
  starting the mount command. If Create exits while mounting or directory
  preparation is still running, completion triggers reference-aware reclaim
  after the pending marker clears. Rollback reclaim uses a bounded context
  detached from caller cancellation. Existing mounts with no records retain the
  missing-records guard. Reclaim rechecks references and pending operations
  under the instance lock instead of stating a potentially unreachable NFS root
  for a recency check; start replay retains existing entries until replacements
  are durable.
- Prepare failures return `FILESTORE_VOLUME_PREPARE_FAILED` with box, volume,
  and instance IDs plus the mount error. Logs do not include box environment
  variables, secrets, authorization headers, or job payloads.
- Destroy unbinds only: the data directory and its data survive, exactly as a
  bucket survives a destroy — reachable again through the volume id. A stopped
  Filestore Box waiting for a restart can be deleted without resolving its
  configured instance; deletion cancels the waiting start intent and proceeds
  with runner cleanup without removing the NFS data.
- Volume removal follows the same async path as bucket volumes — in-use
  refusal, then PENDING_DELETE until the manager lands the row DELETED (the
  name is released by the same `name-deleted` rename). The NFS data
  directory itself is left in place for ops cleanup.
- Mount records are the reclaim's only ownership proof, so a record whose Box
  no longer exists would wedge the instance's reclaim forever. Startup removes
  that state once, before the runner can dispatch anything: records naming no
  local Box are pruned and the orphan cleanup that follows reclaims the mounts
  they kept mounted, honoring the cleanup's dry-run mode. A checkpoint keeps
  its native candidate name. The Runner also retains the public Box ID's
  record while the published native ID exists in the runtime or on disk.
  If the runtime listing or checkpoint journal is unreadable, the Runner
  skips pruning. Pruning only runs before dispatch.

### Runner/API version skew

The runner declares `capabilities: ["filestore"]` in its healthcheck; the API
persists the declaration on the runner row and refuses (loudly, at dispatch)
to hand a filestore volume to a v2 runner that has not declared it. A runner
binary predating capability reporting declares nothing, so during a rolling
upgrade a filestore volume can only land on an upgraded runner. Upgrade order
that keeps filestore creates working: runners first, API second — an upgraded
runner with the old API is idle for filestore (the old API never creates
filestore volumes), while the reverse order would put filestore creates on
runners the API does not yet trust. Before replaying start metadata, an upgraded
runner also checks the Box's persisted mount record. If an old API replica omits
the Filestore reference, Start fails with `FILESTORE_VOLUME_REFERENCE_MISSING`
before trying the object-storage fallback or starting the Box. An unreadable
mount record fails with `FILESTORE_VOLUME_RECORD_UNREADABLE` instead of guessing
that the Box has no Filestore mounts. This guard uses only the local record, not
a GCP lookup or a rollout feature flag. Rolling back
the runner to a binary without Filestore support remains unsupported while
Filestore Boxes exist. The dispatch check re-reads the runner row instead of
trusting an API replica's lookup cache. A rejection logs the Box ID,
runner ID, runner version, declared capabilities and
`FILESTORE_CAPABILITY_MISSING`. The Dashboard displays the HTTP status,
recorded failure code, reason and Box ID. The reason also reports whether the runner row exists, its state,
protocol and binary versions, observed capabilities, last healthcheck time and
age, and confirms that no create job was dispatched. A runner-side prepare
failure adds `FILESTORE_VOLUME_PREPARE_FAILED`,
Box/Volume/instance IDs and, when available, the mount process exit code. API
job-insert failures similarly log `job.create.failed` with the job, runner,
resource and database error code. Final reconciliation failures log
`box.sync.failed` with the Box ID, error name and database code. Both events
omit the raw database error, so logs do not include Box environment variables,
secrets, authorization headers, SQL parameters or job payloads.

### Troubleshooting

Start returns Filestore preparation errors, including target mismatches, before
starting the box, and the `START_BOX` job reports that failure. For an
object-storage-only Box that has never migrated, mount replay failures are logged and
Start proceeds, so a box started while object storage is unreachable can show an
empty guest directory; stop it, restore connectivity, and start it again. NFS
`hard` mounts block I/O while the network is down.

If a later request resolves the same logical instance to another server or
export, the runner rejects the target mismatch instead of binding the old share.
Unmount the stale path or reboot the host before retrying.

### Ops prerequisites

- Filestore instance: zonal, NFSv4.1, 1 TiB minimum, same VPC as the runner,
  port 2049 open. Capacity exhaustion shows up in the box as ENOSPC.
- Host: NFS client package (`nfs-utils` on RHEL-family, `nfs-common` on
  Debian-family) and util-linux for `mountpoint` and `findmnt`. No autofs; the
  runner mounts explicitly. The cloud boot script
  ([`runner-boot.ts`](../infra/mdeploy/stack/runner-boot.ts)) installs
  `nfs-common` on fresh hosts automatically. GCP deployments also declare the
  package through OS Config, so existing runner hosts converge without SSH or
  a rerun of the boot script.
- **Deploy order: runners before the API.** The capability check refuses an
  old runner before dispatch. An API older than its runners simply dispatches
  no filestore volumes at all, which is harmless.

## Background services

### Box state sync

[`pkg/services/sandbox_sync.go`](pkg/services/sandbox_sync.go). Runs every
10 s (configurable in `main.go`). For each local box, fetches the
authoritative state from BoxLite, then asks the control-plane API for
all boxes currently `STARTED` and not under reconciliation, and
calls `UpdateBoxState` whenever the two disagree. One-way: local
state wins.

Boxes that don't appear in the remote `STARTED` list are skipped — the
runner does not push state for boxes the API isn't tracking.

### Metrics collector

[`internal/metrics/collector.go`](internal/metrics/collector.go) runs independent
sampling and logging loops:

- **CPU usage snapshot** every `CPUUsageSnapshotInterval` (default five seconds),
  including the first reading after startup, regardless of host load. The ring
  retains the last `WindowSize` samples (default 60, about five minutes) for the
  CPU average returned by `/info` and healthchecks.
- **Allocated resources snapshot** every
  `AllocatedResourcesSnapshotInterval` — queries `Boxlite.ListInfo()`
  and sums the CPU/RAM allocations across running boxes.
- **Resource log** every minute — emits `event=runner.resource.usage` with
  `cpuPercent` (the maximum successful CPU sample from the last minute), current `memoryPercent`,
  `diskPercent`, `diskUsedGiB` and `diskTotalGiB`. Failed collection emits a warning.
- **Runtime counters** every 15 seconds — refreshes aggregate runtime metrics.

For example, CPU readings of 40% and 80% within the minute produce `cpuPercent=80`
in the resource log; `/info` still returns the mean of its retained history.
Each CPU reading covers a counter interval, so this is the largest sampled
interval, not an instantaneous peak. The minute cutoff is inclusive. If no CPU
sample falls within it, collection logs a warning instead of using older data.

`Collect(ctx)` reads the current values with a short timeout and is
called from both `/info` and the v2 healthcheck. Disk numbers come from
one statfs of the filesystem holding the BoxLite home (`HomeDir()`),
which is where boxes, images and bases live: `TotalDiskGiB` is its size,
`DiskUsagePercentage` its use (`df`'s Use%), and `AllocatedDiskGiB` its
used space (`df`'s Used) — not a sum of the boxes' requested sizes. A
filesystem reporting zero capacity is an error, so the API never
receives a `diskGiB` of 0.

### Sustained CPU incidents

[`internal/cpumonitor`](internal/cpumonitor/) observes the same raw host CPU samples.
Strictly more than 80% for five continuous minutes starts two-minute capture
windows. Each window emits `event=runner.cpu.high` with a fresh event ID,
threshold, latest host percentage and high-load start. While observations remain
high, the next window starts immediately after the previous one finishes: minutes
5–7, 7–9, 9–11, and so on. Capture work can extend a window slightly; windows
never overlap and missed windows are not replayed.

A reading at or below 80%, an invalid sample, or a gap of twice the configured
sampling interval resets continuity. The active capture finishes, but another
window requires a fresh five-minute high-load interval. A worker rechecks sample
freshness before each window, so stopped host sampling cannot keep captures
running. The healthcheck's smoothed average does not trigger incidents.

A separate worker samples running boxes every five seconds for the next two
minutes, even after host CPU recovers. Linux uses each box's cgroup v2
`cpu.stat/usage_usec` to include the VM beneath the sandbox launcher. The cgroup
must match the local runtime ID. macOS uses process user+system time. No guest
exec is needed. Linux without a readable matching cgroup reports incomplete
attribution instead of measuring only the launcher.

The largest cumulative CPU consumer is retained, using its business box ID
(`ListInfo.Name`); ties choose the lexically first ID. For example, 240 CPU-seconds
in a 120-second window means two cores on average (200% on the one-core scale).
Counter replacement, restarts, exits and failed reads mark `samplingComplete=false`;
observed totals are then lower bounds. No positive consumption produces `boxId=null`.
The winning box's `ListInfo.Image` string is included in the same report. The
window retains the last successful sample's image even if the box exits; no
winner produces `image=null`, and an empty image string stays empty. Reading the
image needs no additional API query, registry lookup or guest command.

The runner posts to the [internal ingestion route](../../docs/contributing/architecture/platform/api.md#runner-cpu-incidents)
when `BOXLITE_API_URL` and `BOXLITE_RUNNER_TOKEN` are configured. Up to 32 completed
reports wait in memory. Network errors, 429 and 5xx retry every 30 seconds with a
ten-second timeout; other failures and queue overflow are logged and dropped.
Restart loses pending captures/reports. Deploy the migration and API before runners.
This feature records evidence only; it does not stop boxes or change scheduling.

### Memory incident snapshots

[`internal/memorymonitor`](internal/memorymonitor/) uses the existing minute
resource sampler. Every valid host memory reading strictly above 80% immediately
scans running Boxes and reports up to five, ordered by current memory bytes
descending and business Box ID ascending for ties. Consecutive high minutes
produce separate events. At or below 80%, or on an invalid host reading, no scan
occurs. CPU's five-minute qualification and two-minute windows are unchanged.

Host admission uses the same raw `gopsutil.VirtualMemory.UsedPercent` reading as
the resource log, before rounding for health metrics. CPU/disk collection failures
do not suppress that memory observation. `/info` and healthchecks do not trigger
additional scans. Linux uses `memory.current` from the matching Box cgroup v2,
including VM descendants and charged cache; swap is separate. macOS uses process
RSS only when the process was created no later than `BoxInfo.StartedAt` and its
identity remains unchanged across the read. Missing start times are unreadable.
These accounting scopes differ, and Box totals need
not sum to the host's used-memory value. This is evidence of large consumers,
not proof of the cause of host pressure.

Each item carries `boxId`, the snapshot's `image`, and decimal-string
`memoryBytes`. Fewer than five readable Boxes produce a shorter array, and no
readable Boxes produce `boxes=[]`. Zero-byte readings are retained. Failed
enumeration, unreadable or mismatched cgroups, process identity changes, or an
expired scan mark `samplingComplete=false`; successful observations still report.
Reads are sequential rather than an atomic host-wide snapshot. One-minute
sampling can miss short memory spikes.

When API URL and Runner token are configured, completed snapshots enter a separate
32-report queue for [internal ingestion](../../docs/contributing/architecture/platform/api.md#runner-memory-incidents).
Scans have a ten-second context deadline and do not wait for network uploads.
Cancellation releases the sampler even if a Linux kernel read is blocked. At most
one such read remains in flight; later scans wait for its slot within their own
deadline, reporting incomplete observations if it has not finished.
Requests time out after ten seconds; network errors, 429, and 5xx retry after
30 seconds with the original payload and event ID. Other failures and queue
overflow are logged and dropped. Missed ticks are not replayed, and process
restart loses queued reports. Deploy the migration and API before Runners.

### Data disk resize

[`internal/diskresize/ticker.go`](internal/diskresize/ticker.go). The
control plane can grow a GCP runner's Hyperdisk data disk online
(disks.update); the filesystem must still be resized to use the extra
capacity, and that is this runner's job. Every 10 seconds the ticker
reads the block device's size from sysfs via the stable
`/dev/disk/by-id/google-boxlite-data` symlink and compares it with the
last observed size:

- unchanged: nothing happens (steady state costs one sysfs read);
- larger: runs `resize2fs` on the device, which grows the mounted ext4
  filesystem online; the baseline moves only on success, so a failed
  resize retries next round;
- smaller: not skipped — a smaller device still runs resize2fs, which fails and retries each round (disks cannot shrink via GCP; a disk swap is caught by the API-side stale-ref alert);
- missing (AWS, local, or non-Linux hosts): skip, logged once at debug;
  disk resize is a GCP-only behavior.

The first round always runs resize2fs once: the nil baseline forces an
idempotent no-op that also repairs an earlier failed resize after a
runner restart. Failures log `event=runner.disk.resize` at warn and
increment an in-process failure counter; successes log the same event
at info. The disk trigger is the device size, deliberately not statfs:
the ext4 metadata overhead makes statfs total permanently smaller than
the device, so statfs comparison would fire resize2fs every round.
`RUNNER_DATA_DISK_DEVICE` overrides the device path for tests and local
runs; infra never injects that key.

### v2 job poller + executor

Only spawned when `BOXLITE_API_VERSION=2`. The poller
([`pkg/runner/v2/poller/poller.go`](pkg/runner/v2/poller/poller.go))
first drains anything left in `IN_PROGRESS` from a previous run, then
long-polls `JobsAPI.PollJobs` with `(timeout, limit)`. HTTP `408`
returns are treated as "no work yet" (normal long-poll behavior); any
other error backs off 5 s and retries.

A long poll commits a claim before returning its response. During an orderly
restart, the retiring runner lets an outstanding poll finish and leaves any
batch received after intake closed in `IN_PROGRESS` for the replacement's
startup scan. Jobs already running can finish locally, but the runner stops
sending both `COMPLETED` and `FAILED` and cancels status requests and retries.
The API keeps any result it already accepted. A job still in `IN_PROGRESS`
can run again, even if its earlier attempt completed the local operation.

With the default 30 s poll, an idle restart may wait for the remainder of that
poll. The wait ends 45 s after the stop signal and overlaps VM and HTTP shutdown.
A forced kill, transport error or expired deadline can still leave a late claim.

Each job is dispatched to a goroutine and handled in
[`pkg/runner/v2/executor/executor.go`](pkg/runner/v2/executor/executor.go).
Supported job types:

```
CREATE_BOX, START_BOX, STOP_BOX, DESTROY_BOX,
EXPORT_BOX, IMPORT_BOX,
ROLLBACK_EXPORT_BOX, ROLLBACK_IMPORT_BOX, DISCARD_EXPORTED_BOX
EXPORT_CHECKPOINT, UPLOAD_CHECKPOINT, IMPORT_CHECKPOINT
```

After the handler returns, `updateJobStatus` reports `COMPLETED` or
`FAILED` to `POST /api/jobs/{jobId}/status`. HTTP 429, network errors and
server failures are retried; other 4xx responses end delivery. Retries send
the same result without executing the local operation again.

A valid `Retry-After` specifies the minimum wait, in seconds or as an HTTP
date. Otherwise nominal waits double from 1 s to a 30 s cap, with each wait
chosen randomly between half and all of that interval. Zero or past
`Retry-After` values use this positive backoff too.

Delivery ends five seconds before the claimed job's `updatedAt` plus the
API's ten-minute stale threshold. Execution and request time consume this
same budget; completion does not restart it. Each request has at most ten
seconds and respects any earlier reporting deadline. A server-directed wait
that cannot fit ends delivery instead of triggering an early request.
Missing or invalid `updatedAt` allows one bounded request without retries.
Shutdown cancels requests and waits. Checkpoint upload acknowledgement
follows successful delivery.

The five-second margin assumes synchronized API and Runner clocks; it does
not establish a server lease. Delivery after an API timeout and recovery of
existing ERROR boxes require separate handling. An accepted result whose
response is lost can be delivered again, including API completion handling.

W3C trace context is extracted from the job's `traceContext` map so the
runner's spans chain under the API-side trace.

This is the production path. The HTTP routes under `/boxes/` and
`/artifacts/` exist for direct/SDK use; v2 executes their work through jobs.

#### Direct CREATE_BOX dispatch

A v2 runner also declares `direct-create-v1`. When the API's `RUNNER_DIRECT_CREATE_ENABLED`
is on, it can send a fresh `IN_PROGRESS` CREATE_BOX job to the authenticated internal
`POST /internal/jobs/:jobId/direct-create` route. The route accepts only a CREATE_BOX whose
body ID matches the path, atomically registers the job ID, and returns 202 without waiting
for native Create or Start. Execution uses the same Executor, per-box lock, payload decoding,
trace extraction and terminal callback as polled work. The accepted context is detached from
request cancellation with `context.WithoutCancel`, so returning 202 does not cancel preparation.

The direct job cache defaults to a 300-second TTL and 2,048 entries; set
`DIRECT_CREATE_JOB_CACHE_CAPACITY` (1–2048) to override the capacity. Registration is atomic
under concurrency, running work never expires, and completed entries are evicted under TTL or
capacity pressure. A full cache with no evictable completed entry rejects new direct work with 503.

The Runner ignores duplicates of running jobs and completed jobs with confirmed callbacks.
If confirmation failed, it retries only the saved status/result/error callback.
The process-local cache retains neither the job nor its secret payload.

At startup the HTTP listener binds before job recovery begins. Both paths
register through the same cache. On each `GET /jobs` page the Runner declares
its current capabilities. The API returns resize jobs only to Runners with
`box-resize` and mount jobs only to those with `runtime-mounts`.

Ordinary creates can replay through
`runtime.GetOrCreate` after a restart.

[Extended startups](#extended-outbound-startup-and-shutdown) require a fresh
acknowledgement to execute and fail on recovery without a cached result.
The route returns 503 when intake stops, even while the listener is still up.

#### Secret credentials on CREATE_BOX

When a v2 job carries `secretCredential: {token, expiresAt}`, its secret
definitions must omit `value` entirely. The runner obtains a GCP instance
identity token with `format=full` and audience equal to `SECRET_SERVER_URL`,
then posts the credential to `/internal/v1/secrets/fetch` using the identity token
in both `Authorization: Bearer` and `X-Boxlite-Runner-Identity`.
`BOXLITE_RUNNER_ATTESTOR` defaults to `gcp_iit`; other modes are unsupported.

The response must match the box ID and exactly the requested secret names.
Its values, hosts, headers and placeholders replace the job's definitions.
The runner reads at most 8 MiB of response JSON plus one byte to detect
oversize responses, matching the Secret Server's 8 MiB success limit.
Metadata retrieval and fetch share a five-second deadline. A freshly polled
job makes at most one fetch request, without redirects or retries. A lost
response may have consumed the credential. Retrieval and subsequent create
failures are non-recoverable, and this MVP has no credential reissue.

On startup, an in-progress credential job can only reopen an existing local
box, skipping identity and secret retrieval. If the box is absent, the runner
reports failure and asks the caller to submit a new create request. This
also applies if the previous process exited before dispatch. If the target
disappears before the runner opens it, the job fails without creating a
replacement. The original create job's `skipStart` option controls whether
the existing box is started. Replay uses the box's persisted runtime configuration
without comparing its privilege mode to the job payload.

Deploy the Jobs API with `afterId` support before upgrading the Runner.
Startup scans `GET /jobs?status=IN_PROGRESS` in ascending UUID order,
starting with the nil UUID and continuing after the last ID in each batch.
A timeout that removes an earlier job cannot shift the next batch. After
collecting the IDs, Runner reads each job again and dispatches it only if it
still exists and is in progress. Transient read errors retry until shutdown.
The status read and execution are separate operations. A timeout that occurs
after the final read can still race with execution.

Jobs without credentials retain inline values, and START_BOX continues using
runtime-local secrets. Direct HTTP create/recover still require inline values.

Credential-free v2 jobs pass inline secrets to backend validation without extra
name or value restrictions. Empty names, duplicate names and empty values retain
their existing semantics; host and header validation remains in the backend.
Credential-bearing jobs require unique, nonempty names to match fetched secrets.
If the replay lookup confirms the box is absent, the runner removes the volume
ownership record written during preparation and reclaims Filestore mounts only
after checking under the instance lock that no other box references them. Other lookup errors preserve
the record because the box may still exist. The backend error wraps the lookup cause;
credential job status retains its sanitized error. For a fetch that returns HTTP
503, job status preserves the Secret Server code `store_unavailable` for storage
failures and `attestation_unavailable` for identity verifier outages.

Configure an HTTPS `SECRET_SERVER_URL`; HTTP is accepted only for loopback test
services. Credentials, identity tokens and returned secret content stay out of
errors, job status and logs. The runner releases its job payload after execution;
API terminal-state credential cleanup is owned by the API credential lifecycle.
This releases references and does not promise memory zeroization.

`make test:apps:runner FILTER='Secret|Credential|RequireExisting'` exercises fake
metadata/Secret Server boundaries and the existing-box lookup through the Go SDK without a VM.
The credential tests also verify that missing lookup capability, missing fetch
configuration, empty instance identity and unsupported configured attestors stop
creation before dispatching a credential. Collect runner coverage with
`make test:apps:runner GOTEST_FILTER='-covermode=atomic -coverpkg=./... -coverprofile=/tmp/runner-coverage.out'`.

### Portable archive storage

The [checkpoint design](https://github.com/boxlite-ai/boxlite/issues/2367)
defines the capture, transfer and recovery contracts; the transfer helper alone
does not provide target recovery ownership.

`EXPORT_CHECKPOINT` accepts an optional `kind`: `disk` (the default when omitted)
requires a stopped source, and `full` requires a running source and native support
for exporting memory. The runner checks the state under the source operation
lease; it does not start or stop the source to make it eligible.

Each healthcheck reports host `cpuModel` and `cpuFingerprint` when detected
(omitting empty fields so the control plane fails closed for full checkpoint
restores). The runner advertises the `memory_checkpoint` capability when the
host is `linux/amd64`, both `cpuModel` and `cpuFingerprint` are valid and
non-empty, and either `BOXLITE_VMM=native` or a `libkrun` runner has
`BOXLITE_KERNEL_PATH` configured. Restoring a full memory checkpoint selects the
native VMM automatically from the archive manifest. When restoring an archive
that records a custom kernel, import preserves and validates that original
kernel path (it must exist and be readable on the target runner) and does not
override it with `BOXLITE_NATIVE_KERNEL_PATH` or `BOXLITE_KERNEL_PATH`. Those
environment variables (or an explicit `BOXLITE_EXPERIMENTAL=custom-kernel`)
enable the runtime's `custom-kernel` opt-in required to restore custom-kernel
archives and run existing custom-kernel boxes. Non-`linux/amd64` hosts, hosts
with missing CPU identity, or `libkrun` runners without `BOXLITE_KERNEL_PATH`
keep the capability list equal to `CompiledCapabilities()`.

Select the [default VMM for new Boxes](#native-vmm-selection) with `BOXLITE_VMM`.
When `BOXLITE_KERNEL_PATH` is set on `libkrun`, it must be a readable absolute
regular file, applies to newly created `libkrun` boxes, and enables
`custom-kernel` runtime support. On `native` (and for per-box `nativeVmm`
requests on `libkrun`), newly created native boxes use the embedded
`boxlite-shim` kernel by default unless `BOXLITE_NATIVE_KERNEL_PATH` is set to
a readable absolute regular file, which overrides the kernel for newly created
native boxes and enables `custom-kernel` runtime support. A legacy
`BOXLITE_KERNEL_PATH` on `native` is ignored for newly created boxes (logged
while keeping the process environment variable intact for host health checks),
but still keeps `custom-kernel` runtime support enabled to stay compatible with
existing custom-kernel archives and boxes. Invalid `BOXLITE_VMM` values, invalid
`BOXLITE_KERNEL_PATH` values on `libkrun`, and invalid
`BOXLITE_NATIVE_KERNEL_PATH` values fail fast before runtime startup.

Checkpoint capture separates native export from upload. `EXPORT_CHECKPOINT`
owns the source `BOX` job slot; it reports an immutable archive record and never
uploads. The API then releases the source and submits `UPLOAD_CHECKPOINT` in
the checkpoint's own job slot. An upload does not hold the source's executor
operation lease, so a later source start can proceed independently.

Each capture uses `<BOXLITE_HOME_DIR>/work/checkpoints/<checkpoint-id>/<export-job-id>/`.
Its record pins the image digest that built the source disk, archive size,
SHA-256 and object URI. The result carries `kind` when supplied, and for `full`
it also carries `memorySizeBytes` from the archive manifest (a nonnegative
integer, including zero). Disk results omit `memorySizeBytes`. Pass the export
result unchanged to `UPLOAD_CHECKPOINT`; upload returns the same metadata.
Redelivery reuses that capture; it never substitutes a
fresh source export if the published file is missing or corrupt. Fixed lock
files serialize duplicate deliveries across processes sharing the work directory.

The accepted checkpoint job continues waiting for native export after caller
cancellation. An upload retains its archive until the API acknowledges its
terminal job status; a rejected callback leaves it for replay. Cleanup removes
the large archive while retaining a small record that prevents a late export
job from capturing the changed source again.

#### Same Box migration

Both Runners advertise `checkpoint-migration-v2` on heartbeat and poll.
Startup replay sends the binary's capabilities on the job list and the
individual job read. A replacement Runner needs the same migration protocol,
mount options and outbound networking support as the job requires.

A running Box first receives an `EXPORT_BOX` check with `checkImageAt`.
The eventual drain stop rechecks the native disk ID, pin, mounts and target
check expiry. Stopped Boxes go directly to export.

When the [API reports an error](../../docs/contributing/architecture/platform/api.md#moving-a-box-in-error),
the Runner checks the same native ID before and after capture. Drain
reports the native state and the blocking condition separately from the
API diagnosis. A missing disk blocks the move. A live guest stays up.

- Accept `Stopped` or an offline `Failed` Box with no recorded PID or pending
  memory or App Snapshot restore. For `Failed`, require an absent `shim.pid` and an empty
  jailed cgroup where available.
- A failed Box needs an initialized root filesystem. Reject an explicit
  incomplete marker. If the marker is absent, check the recorded start
  time or resolved image.
- If all three are absent, match the local image cache to the direct
  ext4 backing. Recreate an empty overlay of the expected capacity in
  temporary storage. An unwritten disk must match it byte for byte.
- For a larger overlay, verify the BoxLite qcow2 v3 header, mapping and
  reference counts read-only. This check supports 64 KiB clusters, one
  L1 cluster and one 16-bit refcount block. Cluster zero of the guest
  must map to the overlay. Require valid ext4 superblock checksums,
  matching nonzero UUIDs, a later mount time, a higher mount count
  and growth from the backing size to the expected capacity.

Keep the source when evidence is missing, the layout is unsupported or
the checks fail. Never boot or repair a disk to establish eligibility.
These checks establish prior initialization. They cannot certify every
guest file or predict whether the application will start.

The runtime refreshes local state before reading the disk. It saves the
migration and export job IDs in that native Box's state before releasing
lifecycle admission. This blocks both delayed starts and implicit boots,
including after a Runner restart. Upload checks the same IDs even when
reusing an archive.

Only an explicit START_BOX that encounters this restriction can supersede
the capture. The Runner rechecks that job with the `migration-start`
capability on GetJob. The API verifies the source owner, live job and newer
start intent against the original migration version. It returns the transfer
identity for that request only. The Runner must match both IDs before
releasing the restriction. Implicit boots and stale jobs cannot release it.

Rollback releases only the matching source after retiring the export.
After handoff, the source stays offline until the Runner verifies shutdown
again and removes that native ID. Retry interrupted cleanup on a Runner
that enforces this restriction. Public checkpoints keep their state rules.

| Source evidence | Runner action |
| --- | --- |
| Pending App Snapshot restore | Keep the source even if its disk is marked initialized. Complete recovery before retrying migration |
| Recorded image digest or pinned reference | Keep the original pin even if the local tag points to a different build |
| Tag and verified local restart configuration | Pin the cached build without looking up the tag remotely |
| Pin without local configuration | Probe the destination for that exact build and require it before import |
| Unresolved tag or unrecognized bind | Retain the source and report the block |
| GCS, S3 or Filestore binding | Match the configured backend, local root, volume ID, guest path, subpath and write access |
| Secret binding | Check the expected names locally. Deliver values separately on the winning import claim |
| Platform tools | Require the destination's own Agent directory |

An immutable reference can name a multi-platform OCI index. The Runner
keeps that pin and checks that the index selects the cached manifest for
its Linux architecture. The destination uses the same check during
preflight and import when it must obtain the image.

For a writable GCS or S3 subpath, an older source may bind the subdirectory
directly. The source matches the full path against its own volume root and
the authorized subpath. The destination always binds its own volume root
and supplies the subpath separately.

An `IMPORT_BOX` probe with `checkAgentsFor` names the source check or
export job. It tests requested prerequisites and returns `agentsReady`.
It receives no secret values or credentials and imports no disk.

The flattened `disk.qcow2` includes the base filesystem and the Box's
changes. The private migration manifest carries verified image defaults
for the entrypoint, arguments, user, working directory, environment and
exposed ports. If the source lacks those defaults, `requiresImage` tells
the destination to obtain them from the pinned image.

After checking the archive checksum and pinned image, native import stages
`runner-restart.json` beside the disk directory. An ordinary archive
import ignores the private defaults.

Restart reads those defaults and applies the Box's own settings. The
next migration can carry them again, even with an empty image cache and
an unreachable registry.

Offline restart applies to the moved Box. A native clone gets a new home
without these settings. Its first start needs access to the pinned image
when the destination image cache is empty.

After stop, `EXPORT_BOX` checks the actual source again. Native export
omits host mounts and secret bindings before writing the manifest.
The receipt identifies the native disk and any Agent or restart-image
requirements.

`IMPORT_BOX` reconstructs mounts under the destination's root and injects
secrets through the private native restore call. The restore journal
records the authorized bindings and operation identity. Only the local
runtime receives the secret values.

Import and replay check the original bindings. On start and subsequent
migrations, the Runner compares the API's current volume list with the
native disk's committed mounts, including directories added after creation.
For example, after removing the last volume the API omits the list. The
Runner rejects that omission if the disk still declares a volume.

Start checks the volume roots, permissions and subpaths, including for
object storage. The API can refresh the server address of the same
Filestore instance. Mount changes leave the original import journal intact.

Failure retains the disk for retry. Rollback and source discard
release the matching Box's mount
record only after confirming disk removal. Shared roots follow normal
reference-based reclamation.

The [drain procedure](../../docs/contributing/architecture/platform/api.md#drain-a-runner)
covers rollout, retries, ownership and cleanup.

Provision both OpenCode and Codex on the destination. Drain accepts the
direct read-only bind of `/opt/boxlite/agents` and older read-only snapshots
under `.bundles/<64 lowercase hex digits>`. The other supported layout
uses both of the following read-only local mounts, in either order.

| Host path relative to `/opt/boxlite/agents/` | Guest directory under the same root |
| --- | --- |
| `codex/0.177.4/linux-amd64-<64 lowercase hex digits>` | `codex` |
| `opencode/2.2.2/linux-amd64` | `opencode` |

All three layouts use a single read-only bind from the destination's
`/opt/boxlite/agents` to the same guest path. Only the import copy changes.
An ordinary disk checkpoint can rebind a snapshot, but keeps separate
mounts unchanged. Keep old source paths available to Boxes that still
reference them locally.

```text
Check the installation → bind the local directory → import → verify → publish
```

A retry checks the operation key, native ID and saved mount configuration
before publishing an interrupted import. An Agent candidate must already
use the destination directory and pass the installation checks again.
Boxes without Agent mounts skip those checks.

Cleanup removes only the verified native disk. The shared Agent directory
stays available for other Boxes.

If runtime removal leaves a disk directory, cleanup retries against the
captured native ID. A different Box reusing the name keeps its own disk.

Once the API confirms the completed export job, the source releases the
local archive and keeps the capture record. A failed callback leaves the
sealed bytes available for replay.

The remote archive stays available until rollback or source cleanup.
Rollback blocks late exports and imports before removing their artifacts.

Source cleanup checks the captured native ID before removing the disk.
A name match alone cannot authorize deletion. If the native row disappears
but its directory remains, discard stays pending until the directory is gone.

Target rollback records the native ID and cancellation together before
removal. During an interrupted import the temporary name only locates a
candidate. The target checks the native SQLite row against the public
Box ID, operation and sequence before accepting or reclaiming it.

Canceling before import leaves any same-named Box untouched. If the runtime
drops its row first, a retry reclaims only the recorded ID's directory.
A newer disk for the same public Box remains intact.

Run `make test:integration:runner FILTER=TestMigrationNativeDiskAcrossIndependentRunners`
from the repository root on a host that supports the native runtime. The test
compares disk digests across two Runner homes, replays the import, then checks
source cleanup and target rollback without starting a guest.

On a virtualization host, run the migration suite.

```sh
BOXLITE_TEST_MIGRATION_VM=1 make test:integration:runner \
  GOTEST_FILTER="-run 'Test(Drain|Migration|Checkpoint|LegacyAgent)' -v"
```

The [local test registry](../../src/boxlite/tests/README.md#test_registries--the-local-registry)
records Alpine on first use.

The tests boot guests in separate Runner homes.
They use temporary directories and mount probes in place of live cloud storage
to check subpath isolation, read-only access and persistent writes.
`TestMigrationWrittenLegacy` needs the `sqlite3` CLI with `json_remove`.
It clears initialization history in a closed test runtime, checks damaged
overlays for refusal and migrates the original twice without registry access.

Checkpoint downloads stay under the fixed
`<BOXLITE_HOME_DIR>/work/checkpoints/<checkpoint-id>/` root, in a private
`.download-<import-job-id>-*` directory per import attempt, including
duplicate deliveries of the same job. Transfer failures, unexpected lengths,
SHA-256 mismatches and link destinations are rejected and staging is removed.
Runner owns these cloud metadata checks and the pinned-image/platform-identity
policy; native runtime has no checkpoint-specific archive preparer.

`IMPORT_CHECKPOINT` downloads and verifies SHA-256, imports a candidate under an
operation-specific native name, publishes its public-to-native identity mapping,
and only then removes the predecessor. The candidate must be `stopped` with PID
zero; recovery requires a `stopped` or `failed` predecessor with PID zero.
Import failures retain the original Box. The request's `archive` carries the
upload result, including `kind` and `memorySizeBytes` for a full checkpoint. An
optional request-level `kind` must match `archive.kind` (which defaults to `disk`
when omitted).

Runner streams the archive to a temporary plain tar, changing only the first
manifest member's pinned image and six platform environment keys. It copies
the remaining tar bytes unchanged, preserving GNU sparse members and full
checkpoint memory data. The manifest's `memory_checkpoint` metadata is retained.
Runner performs no separate disk validation or startup preflight; the existing
native import owns archive extraction and validation. This adds one stream read
and temporary write, without extracting disk files or recompressing them.

The download and adapted tar stay owned until native import finishes. The
request carries a stable operation and monotonically increasing target sequence,
independently of job attempts. The existing journal under
`<BOXLITE_HOME_DIR>/work/checkpoint-operations/` publishes the identity mapping
with an atomic file replacement and directory synchronization. All runner
lookups and BoxSync use that mapping, including after process restart; candidates
and obsolete predecessors are hidden from public inventory.

#### Checkpoint restore ownership

Runner supplies the target Box ID, operation UUID and target sequence to
the local runtime separately from the archive. The runtime records this
key with the new native ID in the same SQLite transaction. The key stays
in the host configuration and never enters an exported archive.

The Go bridge requires the `boxlite_runner` build tag. The C library enables
the Rust `runner-internal` feature and keeps these symbols out of the public
C header. Ordinary Rust and Go builds omit the Runner methods.

```text
importing → SQLite stores B1 and its restore key → publish P → B1
                    │
                    └─ lost reply → find temporary name
                                    ├─ key matches → reuse B1
                                    └─ missing or different → keep both disks
```

P is the public Box ID. Only the native Box B1 with the expected key can
resume this import. An interrupted restore from an older Runner may lack
the key. If ownership cannot be verified, preserve both disks and inspect
the Runner journal before retrying. Already published mappings remain valid.

An empty key cannot establish ownership. Until publication, an interrupted
create hides the public name from lookup, start and inventory. A failed
ordinary import or create gives deletion no right to a same-name disk.

A replacement first reclaims any verified unpublished candidate. A failed
download can leave the same ID in both journal fields. This is one live
Box. If the published disk is gone but a distinct predecessor remains,
retry deletion before creating or importing a replacement. Explicit deletion removes verified
disks and reports any conflicting candidate for inspection.

For a target with restore history, both create and import commit a
replacement key derived from the superseded restore in the same SQLite
write as the native ID. If Runner misses the reply, retry or deletion
verifies that key before publishing or removing the exact ID. A competing
same-name Box cannot satisfy a replacement create. For a Box without restore
history, Runner creates and deletes by public name. Deletion calls
`ForceRemove` directly. For recorded native IDs, Runner first verifies the
exact ID so a different Box using a stale ID as its name survives.

Publication failure retains the old Box. Cleanup retries remove the
predecessor without another download or import. Accepted work keeps
the target lease after caller cancellation.

Ordinary create invalidates the previous checkpoint operation before changing
the target. Explicit destroy durably retires the public target before native
destruction, even when no import has arrived yet; all delayed checkpoint imports
are then refused. Missing native targets count as successfully destroyed.
Migration cleanup invalidates its previous operation while keeping the public
target reusable. An accepted import can be
replayed after the box starts without replacing it or reading the object again.
The lease covers runner lifecycle entry points; callers directly using native
runtime handles do not participate in this runner coordination.

The runner shares `ArchiveStore` between archive producers and consumers.
The control plane chooses each object's location: `gs://bucket/key` uses GCS,
`s3://bucket/key` uses S3, and a bare key uses `AWS_DEFAULT_BUCKET`.
Malformed locations and unsupported schemes fail before export begins.

GCS uses Application Default Credentials and initializes its client on first
use. Missing credentials can be retried on a later operation. S3 configuration
is independent: an absent `AWS_DEFAULT_BUCKET` disables S3 transfers without
preventing GCS transfers or runner startup. Operators must grant the runner's
credentials access to the buckets selected by the control plane.

A GCS upload succeeds only after its writer commits; a failed local read
cancels the upload. GCS downloads use a unique, owner-only temporary file next
to the destination, then rename the complete file into place. Download or
rename failures preserve the prior destination and remove the staging file.
Deleting an absent object is idempotent; permission failures remain errors.

S3 retains MinIO's existing download/resume behavior. Callers must provide
different local destinations for concurrent S3 downloads; close or rename
failures may leave MinIO staging files. The GCS staging guarantees do not
extend to S3. Callers own local archive retention and object removal.

### v2 healthcheck

[`pkg/runner/v2/healthcheck/healthcheck.go`](pkg/runner/v2/healthcheck/healthcheck.go).
Periodic `POST RunnerHealthcheck` to the API with runner version,
domain, API + proxy URLs, BoxLite ping result, and the current metrics
snapshot. Failures are logged but never crash the runner — this is the
control plane's view of the runner's liveness, not a self-test.

GCP runners also carry the data disk identity: when infra injects all
three `GCP_PROJECT_ID`, `GCP_ZONE` and `RUNNER_DATA_DISK_NAME` env
keys, every healthcheck includes `dataDiskRef` with provider, project,
zone and disk name; any missing key omits the whole field, so AWS and
local runners never send a partial identity. The API's disk-expansion
controller uses this ref to address the right disk. Infra also injects
`RUNNER_DATA_DISK_TYPE` (derived from the provisioned disk type, e.g.
`hyperdisk_balanced`); the ref carries it as `diskType` so the API can
tell expandable block disks from backends with a different resize path
(e.g. Filestore). The key is optional — binaries predating it, and
hosts whose infra predates it, are treated as `hyperdisk_balanced` by
the API, which matches everything infra provisions today.

---

## Complete REST surface

All routes are gated by `Bearer <BOXLITE_RUNNER_TOKEN>` except `/` and
the Swagger UI (development only).

| Method   | Path                                         | Purpose                                                                             |
| -------- | -------------------------------------------- | ----------------------------------------------------------------------------------- |
| `GET`    | `/`                                          | Health check (public)                                                               |
| `GET`    | `/info`                                      | Runner metrics + service health                                                     |
| `GET`    | `/metrics`                                   | Prometheus scrape                                                                   |
| `POST`   | `/boxes`                                     | Create box                                                                          |
| `GET`    | `/boxes/:id`                                 | Box info (state + backup state + runtime version)                                   |
| `POST`   | `/boxes/:id/start`                           | Start                                                                               |
| `POST`   | `/boxes/:id/stop`                            | Stop (graceful or `force`)                                                          |
| `POST`   | `/boxes/:id/destroy`                         | Destroy                                                                             |
| `POST`   | `/boxes/:id/backup`                          | Async backup                                                                        |
| `POST`   | `/boxes/:id/recover`                         | Recover from error state                                                            |
| `POST`   | `/boxes/:id/is-recoverable`                  | Check whether an error reason is recoverable                                        |
| `POST`   | `/boxes/:id/network-settings`                | Update the outbound policy                                                          |
| `POST`   | `/artifacts/pull`                            | Async pull (mirror + optional push)                                                 |
| `POST`   | `/artifacts/build`                           | Async build                                                                         |
| `GET`    | `/artifacts/exists`                          | Local existence check                                                               |
| `GET`    | `/artifacts/info`                            | Image info; `422` if cached error                                                   |
| `POST`   | `/artifacts/remove`                          | Delete image + clear error cache                                                    |
| `POST`   | `/artifacts/tag`                             | Re-tag (deprecated)                                                                 |
| `POST`   | `/artifacts/inspect`                         | Remote digest + size                                                                |
| `GET`    | `/artifacts/logs`                            | Stream build log (`follow=true` polls until image exists)                           |
| `POST`   | `/v1/boxes/:boxId/exec`                      | Create async execution (`201`) or run synchronous execution with `sync: true` (`200`) |
| `GET`    | `/v1/boxes/:boxId/executions`                | Live guest inventory (including main), without booting                              |
| `GET`    | `/v1/boxes/:boxId/executions/:execId`        | Execution status                                                                    |
| `DELETE` | `/v1/boxes/:boxId/executions/:execId`        | Kill + evict                                                                        |
| `GET`    | `/v1/boxes/:boxId/executions/:execId/attach` | WebSocket stdio + control                                                           |
| `POST`   | `/v1/boxes/:boxId/executions/:execId/signal` | Cooperative signal (whitelist)                                                      |
| `POST`   | `/v1/boxes/:boxId/executions/:execId/resize` | Resize TTY                                                                          |
| `PUT`    | `/v1/boxes/:boxId/files?path=<dest>`         | Upload tar                                                                          |
| `GET`    | `/v1/boxes/:boxId/files?path=<src>`          | Download tar                                                                        |
| `POST`   | `/v1/boxes/:boxId/file-uploads`              | Create chunked upload session for a running box                                     |
| `GET`    | `/v1/boxes/:boxId/file-uploads/:uploadId`    | Query upload session offset, state, and terminal error                              |
| `HEAD`   | `/v1/boxes/:boxId/file-uploads/:uploadId`    | Return `Cache-Control: no-store` and `Upload-Offset` without a body                 |
| `PATCH`  | `/v1/boxes/:boxId/file-uploads/:uploadId`    | Append ordered binary chunk at `Upload-Offset`                                      |
| `POST`   | `/v1/boxes/:boxId/file-uploads/:uploadId/complete` | Finalize upload session with `total_bytes`                                    |
| `DELETE` | `/v1/boxes/:boxId/file-uploads/:uploadId`    | Cancel active upload session                                                        |
| `GET`    | `/v1/boxes/:boxId/metrics`                   | Per-box metrics                                                                     |
| `POST`   | `/v1/boxes/:boxId/ssh`                       | Configure guest SSH once; running boxes only                                        |
| `POST`   | `/v1/boxes/:boxId/ssh/enable`                | Enable saved guest SSH configuration on a running box; otherwise `409`; never boots |
| `GET`    | `/v1/boxes/:boxId/ssh`                       | Guest SSH status; never boots                                                       |
| `DELETE` | `/v1/boxes/:boxId/ssh`                       | Disable guest SSH on a running box; otherwise `409`; never boots                    |
| `POST`   | `/internal/jobs/:jobId/direct-create`         | Register an `IN_PROGRESS` CREATE_BOX and return 202 before native execution (v2 only) |

---

## Building and running

```bash
# Build
make -C apps/runner build

# Run (uses BOXLITE_HOME_DIR for VM state)
BOXLITE_API_URL=http://localhost:3000/api \
BOXLITE_RUNNER_TOKEN=dev-secret \
API_PORT=3003 \
RUNNER_DOMAIN=localhost \
BOXLITE_HOME_DIR=/var/lib/boxlite \
  ./bin/boxlite-runner
```

Optional features are toggled by env vars:

- `BOXLITE_API_VERSION=2` — spawn the long-poll + healthcheck loops.
- `BOXLITE_MAX_SESSION_LIFETIME`, `BOXLITE_RECONNECT_GRACE`,
  `BOXLITE_SHUTDOWN_GRACE` — exec reaping timers.
- `REGISTRY_PROXY_HOST`, `REGISTRY_PROXY_USERNAME`, `REGISTRY_PROXY_PASSWORD` —
  pull an image whose registry credentials only the platform holds through the
  [registry proxy](../image-service/README.md). The password is this runner's own
  API key, so with a host set it defaults to `BOXLITE_RUNNER_TOKEN`, and the
  username to `runner`. A proxy host also listed in `INSECURE_REGISTRIES` is
  reached over HTTP.

Cloud hosts use the [shared runner boot logic](../infra/mdeploy/stack/runner-boot.ts)
with cloud-specific providers; the retained AWS stack has its own bootstrap path. For local
development against the Rust SDK directly, see `boxlite serve` at
[`src/cli/src/commands/serve/`](../../src/cli/src/commands/serve/)
(Rust REST server with parity coverage).

---

## Tests

Run `make test:apps:runner FILTER=TestIntegrationBoxLifecycleHTTP` on a host
with virtualization to exercise the HTTP handlers against a real Box. The
test checks that a rejected recovery leaves the Box running, an asynchronous
command reports its exit code, and a tunnel request cannot restart a stopped Box.
Use `make test:apps:runner GOTEST_FILTER='-shuffle=on'` to check test isolation.
To replay a failure, replace `on` with the seed printed after `-test.shuffle`.

Linux x64 CI defers tests that need a local runtime until KVM is available.
These include Box lifecycle and upload handlers, the backend adapter, startup
with an empty inventory, service health and heartbeats. Configuration and
telemetry validation still run in the ordinary pass. The KVM pass requires a
working runtime; elsewhere these tests skip only on `ErrUnsupported` at setup.
When adding a deferred test, include both its name and package in
`make/coverage.mk` and check the selection in `tests/scripts/test_go_coverage.py`.

Lifecycle test clients use test-owned temporary homes for checkpoint state.
Shared fixtures allocate `t.TempDir()`; standalone runtime probes use a separate
temporary home from clients whose persistence is under test.

Checkpoint lock files persist after lease release so waiters share the same
inode. Go test cleanup removes each temporary home after its test and subtests
finish. Tests that inspect relative writes run serially in an isolated working
directory.

SSH control boundary tests run without a VM using
`make test:apps:runner FILTER=TestSSHControlLifecycle`. They verify that enable
and disable reject idle boxes before fetching a handle, send one bodyless
request per running-box call, and preserve every returned status field.
`make test:apps:runner FILTER=TestIntegrationSSHServesTheRealClient` additionally
requires a working VM runtime and OpenSSH: it reconnects after enable using the
original trusted host key and account key. HTTP fixtures alone do not verify
that the guest listener restarts.

Startup order is guarded at one gate:
`make test:apps:runner FILTER=TestStartAfterIntakeReady` fails if `startAfterIntakeReady`
can run the healthcheck loop or the job poller before the runner's HTTP listener is
bound — the order a direct CREATE_BOX dispatch relies on. It covers that gate, not
`run()`'s wiring, so both services must keep starting through the call. It needs no
VM runtime.

```bash
# All runner tests
make test:apps:runner

# Just the attach + exec_manager suites
make test:apps:runner FILTER='Attach|ExecManager'

# With race detector (recommended; cleanupLoop ticker + attach goroutines)
make test:apps:runner GOTEST_FILTER='-race'
```

These make targets configure `boxlite_dev` to link the local C library.
Runner uses the standard Go SDK start operation without a separate build tag.

If you hit "libboxlite.a not found" or unresolved-symbol errors:

```bash
git submodule update --init --recursive
cargo build -p boxlite-c
scripts/build/fix-go-symbols.sh target/debug/libboxlite.a
```

---

## Related code

- **HTTP layer**:
  - [`pkg/api/server.go`](pkg/api/server.go) — route registration, middleware
  - [`pkg/api/controllers/box.go`](pkg/api/controllers/box.go) — lifecycle
  - [`pkg/api/controllers/artifact.go`](pkg/api/controllers/artifact.go) — pull/build/inspect
  - [`pkg/api/controllers/boxlite_exec.go`](pkg/api/controllers/boxlite_exec.go) — exec create / signal / resize / status / legacy I/O
  - [`pkg/api/controllers/boxlite_exec_attach.go`](pkg/api/controllers/boxlite_exec_attach.go) — `/attach` WebSocket
  - [`pkg/api/controllers/boxlite_files.go`](pkg/api/controllers/boxlite_files.go), [`boxlite_metrics.go`](pkg/api/controllers/boxlite_metrics.go), [`info.go`](pkg/api/controllers/info.go)

- **Services / state**:
  - [`pkg/services/box.go`](pkg/services/box.go), [`sandbox_sync.go`](pkg/services/sandbox_sync.go)
  - [`pkg/boxlite/client.go`](pkg/boxlite/client.go) — Go SDK wrapper
  - [`pkg/boxlite/exec_manager.go`](pkg/boxlite/exec_manager.go) — `ManagedExec`, reaping
  - [`pkg/cache/`](pkg/cache/) — backup info and artifact error caches
  - [`internal/metrics/collector.go`](internal/metrics/collector.go)

- **Background loops**:
  - [`pkg/runner/v2/poller/poller.go`](pkg/runner/v2/poller/poller.go)
  - [`pkg/runner/v2/executor/executor.go`](pkg/runner/v2/executor/executor.go)
  - [`pkg/runner/v2/healthcheck/healthcheck.go`](pkg/runner/v2/healthcheck/healthcheck.go)

- **Client side (Rust SDK)**:
  - [`src/boxlite/src/rest/litebox.rs::attach_ws_pump`](../../src/boxlite/src/rest/litebox.rs) — bidirectional WS pump
  - [`src/boxlite/src/rest/client.rs::connect_ws`](../../src/boxlite/src/rest/client.rs) — WS upgrade with OAuth2 Bearer + typed HTTP error mapping
  - [`src/boxlite/src/litebox/exec.rs::Execution`](../../src/boxlite/src/litebox/exec.rs) — public handle

- **Tests**:
  - [`pkg/api/controllers/boxlite_exec_attach_test.go`](pkg/api/controllers/boxlite_exec_attach_test.go) — WS protocol roundtrip
  - [`pkg/boxlite/exec_manager_test.go`](pkg/boxlite/exec_manager_test.go) — reaper escalation timeline
  - `src/boxlite/src/rest/litebox.rs::tests::ws_*` — SDK WS pump

- **Spec**:
  - [`openapi/box.openapi.yaml`](../../openapi/box.openapi.yaml) — formal API schema

## CPU allocations

Create and recovery requests accept `cpuQuota` as a number of cores of at least `0.125`, in increments of `0.001`. The Runner sets no upper bound; the organization quota and the runtime's technical ceiling apply.
Omission retains the one-core default; explicit zero, non-finite values, and excess precision are rejected.
The HTTP and v2 job paths preserve the number through the Go SDK; recovery validates it before destroying the old Box.
On Linux the runtime attempts to cap total host CPU time on each launch, including the one-core default. Fractional allocations round up the guest vCPU count.
Use the Runner's `created box` log to map `boxId` to the runtime `id`. Look for that `box_id` in `logs/boxlite.log.*` under the Runner's runtime home.
The Runner uses the first nonempty value of `BOXLITE_HOME_DIR` and `BOXLITE_HOME`, then falls back to `$HOME/.boxlite`. If `HOME` is empty or unset, it uses `.boxlite` under the user's home directory from the passwd entry.
`CPU quota written` records `quota_us` and `period_us`. `Process joined cgroup` records the PID when `clone3` creates the process in the target group. The command fallback cannot confirm membership. Neither event verifies continuing enforcement.
With the jailer disabled, integer and default allocations log `CPU quota skipped`. Fractional allocations require the jailer.
The Runner's Go OTLP logger exports its own events when enabled. It does not read the Rust log files.

Upgrade all Runners and matching native libraries before enabling fractional creation in the API, including migration destinations.

## Cloud feature usage

SSH usage collection is disabled by default. Set `BOXLITE_SSH_USAGE_ENABLED=true` to enable
collection and reporting at Runner startup. The setting applies only to usage telemetry.

The Go adapter is built with the `boxlite_runner` tag. Its private C reader calls
the hidden Rust method `SshHandle::runner_watch_usage()` and receives a stream of `SshUsageBatch` values.

BoxSync supplies its initial local inventory and subsequent successful snapshots. Runner opens one gRPC subscription per running Cloud box, using its public name for reporting. Repeated snapshots reuse the stream while the native ID, PID and start time match.

The guest first sends buffered authentications and then wakes the stream when new evidence arrives. For example, with 64 idle boxes, 64 subscriptions wait without timed SSH reads. Guest memory holds up to 128 pending events; overflow, contention, a disconnected drain or guest exit can lose evidence.

Subscriptions reconnect with bounded exponential backoff. A guest that lacks the streaming RPC is skipped for that run. The local SDK never uploads analytics automatically.

Runner cancels streams on inventory removal, run replacement and shutdown.
If a native ID reappears while its reader is closing, the replacement waits for that reader to return.
Runner accepts a final batch from the retiring reader when the latest snapshot identifies the same run.

The shared reporter uses the existing API URL and Runner token. It enqueues locally without waiting,
then sends batches over its own HTTP transport. Full queues drop observations; shutdown cancels collection
before closing the native client. Invalid reporter configuration disables telemetry without stopping Runner.
See [collection, loss boundaries and query semantics](../api/README.md#cloud-feature-use-evidence).
