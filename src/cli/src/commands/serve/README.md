# boxlite serve — REST API Server

`boxlite serve` starts a long-running HTTP server that exposes the full BoxLite runtime over a REST
API. SDK clients connect to it via `Boxlite.rest()` — the server holds a single `BoxliteRuntime` and
translates HTTP requests into runtime calls, WebSocket connections into bidirectional attach
sessions.

## Quick Start

```bash
boxlite serve                      # listen on 127.0.0.1:8100 (permissive)
boxlite serve --port 9090          # custom port
boxlite serve --api-key dev-key    # require Bearer dev-key (else 401)
boxlite serve --host 0.0.0.0 --api-key "$KEY"  # expose on the network (key required)
```

Ctrl-C triggers graceful shutdown (`runtime.shutdown` with a 10 s timeout).

Connect from an SDK:

```rust
let rt = BoxliteRuntime::rest(BoxliteRestOptions::new("http://localhost:8100"))?;
```

## Startup Call Graph

```
execute(ServeArgs, GlobalFlags)
  │
  ├─ GlobalFlags::resolve_runtime_options() — resolve local runtime settings
  ├─ GlobalFlags::create_runtime_with_options()
  │                                          — build local BoxliteRuntime
  │
  ├─ Arc::new(AppState { runtime, boxes, executions,
  │                      api_key, lifecycle, last_activity })
  │                                          — shared state for all handlers
  ├─ tokio::spawn(reaper_loop(state))       — orphan reaper + lifecycle sweep
  │                                            (30 s tick)
  │
  ├─ build_router(state)                    — register the REST routes on axum::Router
  │
  ├─ TcpListener::bind(host:port)           — bind TCP socket
  │
  └─ axum::serve(listener, app)             — start serving requests
       └─ .with_graceful_shutdown(ctrl_c)
            └─ runtime.shutdown(Some(10))   — stop all boxes on exit
```

## Architecture

```
┌───────────────────────────────────────────────────────┐
│                    SDK Clients                         │
│   (Boxlite.rest() → ApiClient → reqwest / WebSocket)  │
└────────────────────────┬──────────────────────────────┘
                         │ HTTP / WebSocket
                         ▼
┌───────────────────────────────────────────────────────┐
│                boxlite serve  (axum)                   │
│                                                        │
│  ┌──────────────────────────────────────────────────┐  │
│  │                AppState (Arc)                     │  │
│  │                                                   │  │
│  │  ┌─────────────────┐                              │  │
│  │  │ BoxliteRuntime  │    core runtime              │  │
│  │  └─────────────────┘                              │  │
│  │  ┌──────────────────────────────────────────┐     │  │
│  │  │ boxes: RwLock<HashMap<String, Arc<LiteBox>>>   │  │
│  │  └──────────────────────────────────────────┘     │  │
│  │  ┌──────────────────────────────────────────────┐ │  │
│  │  │ executions: RwLock<HashMap<String,           │ │  │
│  │  │                     Arc<ActiveExecution>>>    │ │  │
│  │  └──────────────────────────────────────────────┘ │  │
│  └──────────────────────────────────────────────────┘  │
│                                                        │
│  Handlers:  config · boxes · executions                │
│             files · metrics · snapshots · ssh          │
│             advanced                                    │
│                                                        │
│  Background:  reaper_loop  (orphans + lifecycle sweep)  │
└───────────────────────────────────────────────────────┘
                         │
                         ▼
┌───────────────────────────────────────────────────────┐
│               BoxliteRuntime  (core)                   │
│     LiteBox → ShimController → Guest VM                │
└───────────────────────────────────────────────────────┘
```

`AppState.boxes` is a lazy cache — `get_or_fetch_box()` populates it from `runtime.get()` on first
access. `AppState.executions` maps execution IDs to `Arc<ActiveExecution>` for the active-session
registry. `AppState.lifecycle` holds the AutoStop/AutoDelete deadlines the sweep acts on — the
engine accepts neither on a local runtime — and `AppState.last_activity` is the idle clock, stamped
by the request middleware and by client data frames on an attach.

## Handler Reference

| Module       | File                     | Purpose                                                       |
|--------------|--------------------------|---------------------------------------------------------------|
| `config`     | `handlers/config.rs`     | Capability discovery (snapshots, clone, export, import)       |
| `me`         | `handlers/me.rs`         | Identity of the calling credential (`GET /v1/me`)             |
| `boxes`      | `handlers/boxes.rs`      | Box CRUD and lifecycle                                        |
| `executions` | `handlers/executions.rs` | Lifecycle: start, status, signal, kill, resize, attach        |
| `files`      | `handlers/files.rs`      | Tar-based file upload / download into / from boxes            |
| `metrics`    | `handlers/metrics.rs`    | Runtime-level and per-box metrics                             |
| `snapshots`  | `handlers/snapshots.rs`  | Snapshot CRUD + restore                                       |
| `ssh`        | `handlers/ssh.rs`        | Guest SSH configure / enable / status / disable                    |
| `advanced`   | `handlers/advanced.rs`   | Clone, export, import                                         |

## Route Reference

All paths are relative to the server root (e.g. `http://localhost:8100`).

### Auth & Config

| Method | Path                 | Handler               | Description                        |
|--------|----------------------|-----------------------|------------------------------------|
| GET    | `/v1/config`         | `config::get_config`  | Capability discovery (always public) |
| GET    | `/v1/me`             | `me::get_me`          | Identity of the calling credential |

**Auth.** With `--api-key <KEY>` (or `$BOXLITE_SERVE_API_KEY`) set, every
route except `GET /v1/config` requires `Authorization: Bearer <KEY>`
(constant-time match) and returns `401` otherwise. Without it the server is
permissive (accepts any/no bearer) — the zero-config local-dev default. A
permissive server only binds to loopback: `serve` refuses to start on any
other `--host` (e.g. `0.0.0.0`) unless an API key is set.

**Browser guard.** Before auth, every route, WebSocket upgrades included,
passes `BrowserGuard` (`browser_guard.rs`), which answers `403` to:

| Request | Refused when | Attack it stops |
|---------|--------------|-----------------|
| `Host` header | The server is bound to loopback and the name is not `localhost`, `127.0.0.1`, `[::1]` or an `--allowed-host` value | DNS rebinding: a web page re-resolves its own domain to 127.0.0.1 |
| `Origin` header | Present and its `host:port` differs from `Host` | Cross-site POSTs and WebSocket upgrades, which browsers send without a CORS preflight |

SDK, CLI and curl requests send a loopback `Host` and no `Origin`, so they
pass. A reverse proxy that forwards its own name to a loopback-bound server
needs `--allowed-host <name>`.

### Web Console

`GET /` serves a browser console over the same `/v1` routes the SDKs call
(`web_console.rs`). Its files live in `src/cli/web/` and are compiled into the
binary with `include_bytes!`, so the console needs no build step or network.

| Method | Path | Purpose |
|--------|------|---------|
| GET | `/`, `/ui/{file}` | The page, script, styles, logo and vendored xterm.js; public, with a same-origin `Content-Security-Policy` |
| GET | `/ui/session` | `{key_required, signed_in}`, so the page knows whether to show sign-in |
| POST | `/ui/session` | `{"token": "<api key>"}` returns `Set-Cookie: boxlite_session=…; HttpOnly; SameSite=Strict` |
| DELETE | `/ui/session` | Sign out |

A browser cannot attach a Bearer header to a WebSocket upgrade or a file
download. So with `--api-key` it signs in once, and the auth middleware
accepts the session cookie in place of the header.

Sessions live in memory, so restarting `serve` signs every browser out.
Without a key the console opens directly, like the API itself.

| Page | Routes it calls |
|------|-----------------|
| Boxes | `GET /v1/boxes`, `POST …/start`, `POST …/stop` |
| New box | `GET /v1/images`, `POST /v1/boxes`, then `POST …/start` |
| Box overview | `GET /v1/boxes/{id}`, `GET …/metrics` |
| Box logs | WebSocket `…/attach?stdin=0`, opened only while the box runs |
| Box shell | `POST …/exec` with `tty`, WebSocket `…/executions/{id}/attach`, `DELETE …/executions/{id}` on leave |
| Box files | `GET …/files?path=` (tar download), `PUT …/files?path=` (one-file tar upload) |
| Box snapshots | `GET`/`POST …/snapshots`, `POST …/snapshots/{name}/restore`, `DELETE …/snapshots/{name}` |
| Box network | `PUT …/network/outbound`, `PUT …/network/inbound` |
| Box actions | `POST …/clone`, `DELETE /v1/boxes/{id}` |
| Images | `GET /v1/images`, `DELETE /v1/images/{name}`; boxes per image are counted from `GET /v1/boxes` |
| Volumes | `GET`/`POST /v1/volumes`, `DELETE /v1/volumes/{id}` |
| Access | `GET /ui/session`, `DELETE /ui/session` |

### Box CRUD & Lifecycle

| Method | Path                                  | Handler             | Description                    |
|--------|---------------------------------------|----------------------|-------------------------------|
| POST   | `/v1/boxes`                   | `boxes::create_box`  | Create a new box              |
| GET    | `/v1/boxes`                   | `boxes::list_boxes`  | List all boxes                |
| GET    | `/v1/boxes/{box_id}`          | `boxes::get_box`     | Get box info                  |
| HEAD   | `/v1/boxes/{box_id}`          | `boxes::head_box`    | Check box exists (204 / 404)  |
| DELETE | `/v1/boxes/{box_id}`          | `boxes::remove_box`  | Remove box (`?force=true`)    |
| POST   | `/v1/boxes/{box_id}/start`    | `boxes::start_box`   | Start a stopped box           |
| POST   | `/v1/boxes/{box_id}/stop`     | `boxes::stop_box`    | Stop a running box            |

### Runtime directory mounts

On Linux x86_64, enable `BOXLITE_EXPERIMENTAL=native-vmm`:

```sh
BOXLITE_EXPERIMENTAL=native-vmm boxlite serve
```

| Method | Path under `/v1/boxes/{box_id}` | Result |
| --- | --- | --- |
| POST | `/mounts` | `201` with mount details |
| GET | `/mounts` | `200 {"mounts": [...]}` |
| GET | `/mounts/by-target?target=...` | `200` with details or `null` |
| DELETE | `/mounts/by-target?target=...` | `204`; an absent target is `404` |

POST accepts `type`, `source`, and `target`, with optional `read_only` (default `false`):

```json
{"type":"bind","source":"/srv/projects/demo","target":"/workspace","read_only":true}
```

```json
{"type":"volume","source":"my-data","target":"/data"}
```

`bind` selects a server host directory; `volume` selects a server-local managed
volume by ID or name. Without `type`, the existing host `source` or
`managed_volume` input remains accepted, for example `{"target":"/data","managed_volume":"my-data"}`.
With an explicit `type`, `managed_volume` conflicts, the type must be `bind` or
`volume`, and `source` must be nonempty; violations return `400` before resolving the box.

Details and listings retain the existing fields: volumes have an empty `source`
and their ID in `managed_volume`. A creation-time volume can also carry `sub_path`;
runtime additions reject it. Both legacy sources, neither source, or a malformed
volume ID/name return `400`; a well-formed missing volume returns `404`.
All routes use the server's authentication and browser guard, never start a box, and
answer `unsupported` until the feature is enabled. `GET /v1/config` then advertises
`runtime_mounts_enabled`. A missing box returns `404`; a malformed body or target
returns `400`. Mount states and lazy removal follow the [CLI contract](../../../../../docs/reference/cli/README.md#boxlite-mount).

The server passes the supplied host path or volume to `MountHandle`, so callers must be
trusted to choose host directories readable by the server process and to name its local
volumes. Saved declarations reopen their source on each start; a missing host directory
reports its container target, and a missing volume reports the volume. A cancelled wait does
not undo an accepted change.

### Guest SSH

| Method | Path                       | Handler              | Description                                  |
|--------|----------------------------|----------------------|----------------------------------------------|
| POST   | `/v1/boxes/{box_id}/ssh`   | `ssh::configure_ssh` | Replace SSH configuration; returns status    |
| POST   | `/v1/boxes/{box_id}/ssh/enable` | `ssh::enable_ssh` | Enable saved configuration on a running box |
| GET    | `/v1/boxes/{box_id}/ssh`   | `ssh::status_ssh`    | Read SSH status without starting the box     |
| DELETE | `/v1/boxes/{box_id}/ssh`   | `ssh::disable_ssh`   | Disable SSH idempotently on a running box; otherwise `409 invalid_state`; never starts it |

`POST /ssh` takes the direct `SshConfig` JSON body (not a wrapper) with
`Content-Type: application/json` and answers with `SshStatus`; every accepted
configure fully restarts the guest listener, so neither server nor client
retries it. A wrong content type, malformed JSON, a missing required field, or an
unknown field at any level — configuration, account, or CA — is rejected with the
fixed sanitized `400 invalid_argument` message before box resolution. `POST /ssh`
resolves through the resume resolver (like exec); `GET` and
`DELETE` and `POST /ssh/enable` resolve through the fetch resolver and never start the box. Only
`POST /ssh` stamps the idle clock: after authentication succeeds, the common
middleware records box activity before the body is parsed, so a rejected
configure still counts. The
[SSH guide](../../../../../docs/guides/ssh.md) owns the full contract.

### Command Execution

| Method | Path                                                            | Handler                       | Description                 |
|--------|-----------------------------------------------------------------|-------------------------------|-----------------------------|
| GET    | `/v1/boxes/{box_id}/attach`                             | `executions::attach_box`      | WebSocket attach to init    |
| POST   | `/v1/boxes/{box_id}/exec`                               | `executions::start_execution` | Start a new command         |
| GET    | `/v1/boxes/{box_id}/executions/{id}`                    | `executions::get_execution`   | Get status + exit code      |
| DELETE | `/v1/boxes/{box_id}/executions/{id}`                    | `executions::kill_execution`  | SIGKILL + evict             |
| GET    | `/v1/boxes/{box_id}/executions/{id}/attach`             | `executions::attach_execution`| WebSocket attach (bidi)     |
| POST   | `/v1/boxes/{box_id}/executions/{id}/signal`             | `executions::send_signal`     | Send cooperative signal     |
| POST   | `/v1/boxes/{box_id}/executions/{id}/resize`             | `executions::resize_tty`      | Resize PTY                  |

`/attach` is the box's **main command session** — the container's init, which
`run IMAGE COMMAND` replaces with COMMAND (docker semantics). It mirrors
docker's `POST /containers/{id}/attach`, distinct from exec-attach: the client
has no id for init, because init's execution id is the container id. The first
attach opens that session and registers it alongside tenant execs; the upgrade
response returns its id in `X-Boxlite-Execution-Id`, so signal/resize/kill and
reconnect then go through the `/executions/{id}/…` routes above. A second
client on an attached main session gets 409, same as for an exec.

### Files

| Method | Path                                 | Handler                | Description                       |
|--------|--------------------------------------|------------------------|-----------------------------------|
| PUT    | `/v1/boxes/{box_id}/files`   | `files::upload_files`  | Upload tar, extract into box      |
| GET    | `/v1/boxes/{box_id}/files`   | `files::download_files`| Download path as tar              |

Both directions stream tar chunks between HTTP and the box backend, with
backpressure and no intermediate archive or extraction directory on the server:

```text
PUT body -> copy_in_stream -> guest extraction
GET body <- copy_out_stream <- guest packing
```

The archive's first entry determines upload landing, matching the runner.
For example, `tree/a.txt` with a leading `tree/` directory entry becomes
`/dst/a.txt` when `/dst` is missing, or `/dst/tree/a.txt` when `/dst` is a directory.
A `./` root places the contents directly inside the destination; an empty tar
does not change existing files or their ownership.

Missing sources and refused paths return an HTTP error before response headers.
A failure after headers terminates the body, so clients must read to
EOF and check transport errors even after receiving a valid tar end marker.
Dropping a transfer releases its source; blocking extraction exits when its
bounded input channel closes.

Copies are not transactional: files written before a failure remain. Guest
ownership adjustment happens after successful extraction, so a failed upload
can leave files owned by root. Payload buffering is bounded by chunks; extraction
metadata still grows with the number of entries, and older peers may buffer.

Downloads preserve symbolic links as link entries rather than reading their
targets. A guest chooses the target, so dereferencing it on the host could read
host files into the response; clients extracting the downloaded tar must apply
the usual safeguards for untrusted archives.

### Metrics

| Method | Path                                        | Handler                  | Description               |
|--------|---------------------------------------------|--------------------------|---------------------------|
| GET    | `/v1/metrics`                       | `metrics::runtime_metrics`| Runtime-wide counters     |
| GET    | `/v1/boxes/{box_id}/metrics`        | `metrics::box_metrics`   | Per-box metrics + boot timing |

Serving per-box metrics boots a box that is not running, and a scrape is not
counted as use — so on a box with an AutoStop deadline it would only be stopped
again on the next tick. `box_metrics` answers 409 rather than start that cycle.
A box with no deadline still boots on scrape, as it always has.

### Snapshots

| Method | Path                                                        | Handler                       | Description          |
|--------|-------------------------------------------------------------|-------------------------------|----------------------|
| POST   | `/v1/boxes/{box_id}/snapshots`                      | `snapshots::create_snapshot`  | Create snapshot      |
| GET    | `/v1/boxes/{box_id}/snapshots`                      | `snapshots::list_snapshots`   | List snapshots       |
| GET    | `/v1/boxes/{box_id}/snapshots/{name}`               | `snapshots::get_snapshot`     | Get snapshot info    |
| DELETE | `/v1/boxes/{box_id}/snapshots/{name}`               | `snapshots::delete_snapshot`  | Delete snapshot      |
| POST   | `/v1/boxes/{box_id}/snapshots/{name}/restore`       | `snapshots::restore_snapshot` | Restore snapshot     |

### Advanced (Clone, Export, Import)

| Method | Path                                        | Handler               | Description                    |
|--------|---------------------------------------------|-----------------------|--------------------------------|
| POST   | `/v1/boxes/{box_id}/clone`          | `advanced::clone_box` | Clone a box                    |
| POST   | `/v1/boxes/{box_id}/export`         | `advanced::export_box`| Export box as archive          |
| POST   | `/v1/boxes/import`                  | `advanced::import_box`| Import box from archive body   |

## Execution Lifecycle

### Start

```
POST /v1/boxes/{box_id}/exec
  │
  ├─ get_or_resume_box(state, box_id)         — resolve LiteBox; 409 if the box
  │                                             is down and AutoResume is off
  ├─ build_box_command(req)                    — JSON body → BoxCommand
  ├─ litebox.run(cmd)                          — start command (returns Execution)
  │
  ├─ execution.stdin()                         — take stdin handle
  │    └─ if req.stdin is Some:
  │         stdin.write_all(data) + close       — write inline stdin, discard handle
  │
  └─ ActiveExecution::new(box_id, execution, stdin)  — wrap in server-side state
       │
       ├─ execution.stdout() / .stderr()       — take single-consumer stream halves
       │
       ├─ BacklogBroadcast::new(256, 256 KiB)  — stdout_bus + stderr_bus
       │
       ├─ tokio::spawn(stdout pump)            — Stream → bus.send()
       ├─ tokio::spawn(stderr pump)            — Stream → bus.send()
       │
       └─ tokio::spawn(wait task)
            ├─ execution.wait()                — block until process exits
            ├─ stdout_handle.await             — barrier: wait for pump completion
            ├─ stderr_handle.await             — ensures all output is broadcast
            ├─ done.store(true)
            └─ done_tx.send(true)              — notify all observers
```

### BacklogBroadcast

`BacklogBroadcast` wraps `tokio::sync::broadcast` with a byte-capped `VecDeque` backlog (256 KiB).
When a new subscriber calls `subscribe()`, it receives the full backlog snapshot first, then
switches to live broadcast — no gap, no interleaving. Both the backlog append and the broadcast
`send()` happen under the same `Mutex`, preventing duplicates. This mirrors the Go runner's
`streamBus` pattern for late-attach replay.

### Attach (WebSocket)

```
GET /v1/boxes/{box_id}/executions/{id}/attach
  │
  ├─ AttachQuery::policy()                     — stdin=0|false → Refuse, absent|1|true → Allow,
  │                                              anything else → 400 (never falls open)
  ├─ mark_connected()                          — claim single-attach slot (409 if taken)
  ├─ WebSocketUpgrade → on_upgrade             — HTTP → WS handshake
  │    └─ on_failed_upgrade: mark_disconnected()
  │
  └─ run_attach_session(socket, active, state, stdin_policy)
       │
       ├─ stdout_bus.subscribe()               — BacklogReceiver (replay + live)
       ├─ stderr_bus.subscribe()
       ├─ done_rx = active.done_rx()
       ├─ socket.split() → (sink, stream)
       │
       ├─ tokio::spawn(reader)                 — client → server
       │    ├─ Binary frames  → Refuse: error frame + Close 1008; else stdin.write_all()
       │    ├─ Text {"type":"resize"}  → Refuse: error frame; else execution.resize_tty()
       │    ├─ Text {"type":"signal"}  → Refuse: error frame; else execution.signal()
       │    └─ Text {"type":"stdin_eof"}  → Refuse: error frame; else stdin.close() + drop
       │       (Refuse answers each kind once; the reader keeps draining so the
       │        writer can flush its close, and past that close until the peer
       │        answers it.)
       │
       ├─ tokio::spawn(writer)                 — server → client
       │    ├─ if already done → drain backlog only (fast path)
       │    ├─ select! loop:
       │    │    stdout_rx.recv() → Binary [0x01 | data]
       │    │    stderr_rx.recv() → Binary [0x02 | data]
       │    │    ctrl_rx.recv()   → Text (error frames), or Text + Close 1008
       │    │    ping_interval    → Ping (every 15 s)
       │    │    done_rx.changed()→ drain remaining, break
       │    └─ if done: Text {"type":"exit","exit_code":N} + Close
       │
       └─ select!(reader, writer)
            ├─ reader first → abort writer
            ├─ writer first, Close sent → wait up to ATTACH_PEER_CLOSE_WAIT
            │                 (5 s) for the reader to see the peer's, and abort
            │                 it only if that elapses. Cutting the reader off
            │                 here leaves the client's in-flight stdin unread,
            │                 and closing a socket with unread data sends RST —
            │                 which discards the exit frame.
            ├─ writer first, no Close (a send failed) → abort at once; there is
            │                 no handshake open to wait for.
            └─ mark_disconnected()
```

### Attach Wire Format

```
Client                       WebSocket                        Server
  │                                                              │
  │── Binary(raw bytes) ───────────────────────────────────────▶│ stdin
  │── Text({"type":"resize","rows":N,"cols":N}) ──────────────▶│ resize_tty
  │── Text({"type":"signal","sig":N}) ─────────────────────────▶│ signal
  │── Text({"type":"stdin_eof"}) ──────────────────────────────▶│ close stdin
  │                                                              │
  │◀────── Binary([0x01 | stdout data]) ─────────────────────────│ stdout
  │◀────── Binary([0x02 | stderr data]) ─────────────────────────│ stderr
  │◀────── Text({"type":"exit","exit_code":N}) ──────────────────│ completion
  │◀────── Text({"type":"error","message":"..."}) ───────────────│ error
  │◀────── Ping ─────────────────────────────────────────────────│ keepalive
  │                                                              │
```

Only one WebSocket client may be attached to an execution at a time. `mark_connected()` returns
`false` (HTTP 409) if another client is already attached or the reaper has claimed a kill. On
reconnect, escalation flags reset — a fresh disconnect starts a fresh reap clock.

## Orphan Reaper

A background task (`tokio::spawn`) that ticks every 30 s, cleaning up executions whose attach
client disconnected and never came back.

### Escalation Timeline

```
Client disconnects
──────┬────────────────────────────────────────────────────────────
      │
      ├── 5 min (BOXLITE_RECONNECT_GRACE) ───────▶ SIGHUP
      │                                              │
      ├── + 30 s (BOXLITE_SHUTDOWN_GRACE) ─────────▶ SIGTERM
      │                                              │
      ├── + 30 s (BOXLITE_SHUTDOWN_GRACE) ─────────▶ SIGKILL + evict
      │
──────┴────────────────────────────────────────────────────────────

Hard cap:  24 h (BOXLITE_MAX_SESSION_LIFETIME) → immediate SIGKILL
Completed: 5 min after exit → evict from map
```

### Reaper Call Graph

```
reaper_loop(state)
  │
  ├─ resolve_duration("BOXLITE_RECONNECT_GRACE", 300 s)
  ├─ resolve_duration("BOXLITE_SHUTDOWN_GRACE",   30 s)
  ├─ resolve_duration("BOXLITE_MAX_SESSION_LIFETIME", 86400 s)
  │
  └─ loop { ticker.tick(); run_reap_once(...); run_lifecycle_once(...) }

run_reap_once(state, now, ...)
  │
  ├─ snapshot candidates from executions map  (read lock, then drop)
  │
  └─ for each (id, active):
       │
       ├─ is_done() + !should_retain(now)  → evict from map
       │
       ├─ lifetime > max_lifetime          → mark_reaping_kill + try_kill_and_evict
       │
       ├─ already reaping_kill             → try_kill_and_evict  (retry from prior tick)
       │
       ├─ try_escalate_hup()               — SIGHUP if reconnect_grace expired
       │    ├─ signal OK  → finish_escalation()
       │    └─ signal fail → escalation_failed_mark_doomed + try_kill_and_evict
       │
       ├─ try_escalate_term()              — SIGTERM if shutdown_grace expired after HUP
       │    ├─ signal OK  → finish_escalation()
       │    └─ signal fail → escalation_failed_mark_doomed + try_kill_and_evict
       │
       └─ try_escalate_kill()              — SIGKILL if shutdown_grace expired after TERM
            └─ try_kill_and_evict

try_kill_and_evict(state, id, active)
  ├─ timeout(10 s, execution.kill())
  ├─ success → executions.write().remove(id)
  └─ failure → leave in map (reaping_kill=true), retry next tick
```

### AttachState Machine

```
                mark_connected()                  mark_disconnected()
┌──────────┐ ──────────────────▶ ┌────────────┐ ──────────────────────┐
│   Idle   │                     │  Connected  │                       │
│  (disc.) │ ◀──────────────────────────────────────────────────────────┘
└──────────┘
     │
     │ reconnect_grace expired
     ▼
┌──────────┐  shutdown_grace    ┌────────────┐  shutdown_grace
│  HUP'd   │ ────────────────▶ │   TERM'd   │ ────────────────┐
└──────────┘                    └────────────┘                  │
                                                                ▼
                                                         ┌────────────┐
                                                         │   KILL'd   │
                                                         │  (doomed)  │
                                                         └────────────┘
```

TOCTOU safety: the `escalating` flag blocks `mark_connected()` during signal delivery so a late
attach cannot race the kill. `escalation_failed_mark_doomed()` atomically clears `escalating` and
sets `reaping_kill` under one lock acquisition.

## Configuration Reference

### Environment Variables

| Variable                        | Default  | Format    | Description                                         |
|---------------------------------|----------|-----------|-----------------------------------------------------|
| `BOXLITE_RECONNECT_GRACE`      | `300s`   | `Ns/Nm/Nh`| Grace period before SIGHUP after disconnect          |
| `BOXLITE_SHUTDOWN_GRACE`       | `30s`    | `Ns/Nm/Nh`| Grace between SIGHUP→SIGTERM and SIGTERM→SIGKILL    |
| `BOXLITE_MAX_SESSION_LIFETIME` | `86400s` | `Ns/Nm/Nh`| Hard cap: SIGKILL after this lifetime                |

### CLI Flags

| Flag     | Default   | Description              |
|----------|-----------|--------------------------|
| `--port` | `8100`    | TCP port to listen on    |
| `--host` | `127.0.0.1` | Address to bind; non-loopback requires `--api-key` |
| `--allowed-host` | none | Extra `Host` name accepted on a loopback bind (repeatable); see the browser guard |

### Internal Constants

| Constant                    | Value   | Description                                |
|-----------------------------|---------|--------------------------------------------|
| `REAPER_TICK`               | 30 s    | Reaper check interval                      |
| `REAPER_SIGNAL_TIMEOUT`     | 10 s    | Timeout for signal / kill delivery         |
| `COMPLETED_RETENTION_GRACE` | 5 min   | How long completed runs stay in map        |
| `ATTACH_BROADCAST_CAPACITY` | 256     | Broadcast channel buffer (chunks)          |
| `BACKLOG_BYTE_CAP`          | 256 KiB | Max backlog retained for late replay       |
| `ATTACH_KEEPALIVE_INTERVAL` | 15 s    | WebSocket ping interval                    |
| `ATTACH_WRITE_TIMEOUT`      | 20 s    | WebSocket write timeout                    |
| `ALLOWED_SIGNALS`           | 1, 2, 3, 6, 10, 12, 15, 28 | Cooperative signal whitelist |

## Error Handling

All handlers use `error_response(StatusCode, message, error_type)` to return a consistent JSON
shape:

```json
{
  "error": {
    "message": "box not found: abc123",
    "type": "NotFoundError",
    "code": 404
  }
}
```

`classify_boxlite_error()` maps `BoxliteError` to HTTP status:

| Error message contains | Status | Type               |
|------------------------|--------|--------------------|
| `"not found"`          | 404    | `NotFoundError`    |
| `"already"` / `"conflict"` | 409 | `ConflictError`   |
| `"unsupported"`        | 400    | `UnsupportedError` |
| anything else          | 500    | `InternalError`    |

## See Also

- [CLI Development Guide](../../../../../docs/contributing/development/cli.md) — building and testing the CLI
- [Architecture](../../../../../docs/contributing/architecture/README.md) — core runtime architecture
- [Rust Style Guide](../../../../../docs/contributing/development/rust-style.md) — coding standards
