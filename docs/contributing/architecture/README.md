# Architecture

How BoxLite's code fits together, for contributors: the runtime, and the hosted platform under
`apps/`. The user-level picture is in [Concepts](../../concepts/README.md).

## Design documents

- [Outbound connection and replacement contract](outbound-contract.md): shared target ownership,
  transport selection, ordinary replacement, and persistence failures.
- [Hosted platform](platform/README.md): how the `apps/` services fit together, their
  [interfaces](platform/api.md), and their [data model](platform/schema.md).
- [VMM](vmm/README.md): BoxLite's own VMM, which is replacing libkrun.
- [Jailer network permissions](jailer-network-permissions.md): guest networking, host IP grants,
  and the AF_UNIX control plane.
- [Container capabilities](container-capabilities.md): the Linux capability API.
- [Guest SSH](../../../src/guest/src/service/ssh/README.md): russh APIs, authentication,
  container workloads, forwarding, and shutdown ownership.
- [Jailer threat model](../../../src/boxlite/src/jailer/README.md).

## Source map

| Subsystem   | Code                                            | User-level explanation                        |
| ----------- | ----------------------------------------------- | --------------------------------------------- |
| Runtime     | `src/boxlite/src/runtime/`                      | [Concepts](../../concepts/README.md)          |
| Box handle  | `src/boxlite/src/litebox/`                      | [Concepts](../../concepts/README.md)          |
| Images      | `src/boxlite/src/images/`                       | [Images](../../concepts/images.md)            |
| Storage     | `src/boxlite/src/rootfs/`, `src/boxlite/src/volumes/` | [Storage](../../concepts/storage.md)    |
| Networking  | `src/boxlite/src/net/`                          | [Networking](../../concepts/networking.md)    |
| Jailer      | `src/boxlite/src/jailer/`                       | [Security](../../concepts/security.md)        |
| Metrics     | `src/boxlite/src/metrics/`                      | [Metrics](../../concepts/metrics.md)          |
| Agents      | `src/boxlite/src/agents/`                       | [Agents](../../reference/agents.md)           |
| VMM         | `src/boxlite/src/vmm/`                          | —                                             |
| Shared      | `src/shared/`                                   | —                                             |

## Core components

### BoxliteRuntime

The main entry point for creating and managing Boxes. Holds all runtime state protected by a single
`RwLock`.

**Source:** `src/boxlite/src/runtime/`

**Key responsibilities:**

- Box lifecycle management (create, list, get, remove)
- Image management (pull, cache)
- Runtime-wide metrics collection
- Filesystem layout management

**State architecture:**

```text
RuntimeInnerImpl
├── sync_state (RwLock)
│   ├── BoxManager      # Tracks all Boxes and their states (Source: src/boxlite/src/litebox/manager.rs)
│   └── ImageManager    # OCI image cache and management (Source: src/boxlite/src/images/manager.rs)
└── non_sync_state (immutable)
    ├── FilesystemLayout  # Directory structure (~/.boxlite)

    ├── InitRootfs        # Shared init rootfs for guests
    └── RuntimeMetrics    # Atomic counters (lock-free)
```

### LiteBox

Individual Box handle providing execution capabilities. Supports lazy initialization - heavy work (
image pulling, Box startup) is deferred until first use.

**Source:** `src/boxlite/src/litebox/`

**Key responsibilities:**

- Command execution (`exec`)
- Metrics collection
- Graceful shutdown

**Lazy initialization flow:**

1. `runtime.create()` returns immediately with handle
2. First API call triggers initialization pipeline
3. Pipeline: filesystem layout → boot assets + rootfs prep → Box spawn → guest ready
4. Checkpoint restore pipeline (`pending_memory_restore`): `Filesystem` → `VmmSpawn` (validates `checkpoint/{state,memory}` — and `checkpoint/guest-rootfs.ext4` when present or on non-native engines — as regular non-symlink files, sets `InstanceSpec::checkpoint_restore` to the dual `CheckpointFiles` pair, and skips rootfs resizing without recomputing content hashes at startup) → `GuestConnect` (polls `Guest.Ping` over `box.sock`, skipping `ready.sock`) → `PortPublish`. `LaunchDisks::pin` pins the disks (including `vdb` only when a disk-backed guest rootfs is attached) and checkpoint files before launch; on a direct child with a writable config pipe, the `BeforeWrite` callback rechecks `shim.pid` and file inodes, atomically commits `BoxStore::consume_memory_restore` (`pending_memory_restore = false`, `pid = Some(shim_pid)`), arms `CleanupGuard`, and immediately proceeds to `stdin.write_all` with no await point in between. On failure before `BeforeWrite` commits, `CleanupGuard` persists `Failed(pid = None, pending = true)` and preserves `checkpoint/` for retry. On failure after `BeforeWrite` commits, `CleanupGuard` rolls back the VM: if `shim.pid` confirms exit it persists `Failed(pid = None, pending = false)` and deletes `checkpoint/` and `shim.pid`; if the shim remains live or exit cannot be proven it persists `Paused(pending = false)` and preserves `checkpoint/` and `shim.pid`.

On start or restart, `VmmSpawn` binds the host Ready socket before launching the
VM, so an early one-shot connection queues on the same listener that
`GuestConnect` accepts from. Reattaching to a running Box skips this handshake.

Custom kernels are an [RC feature](../../guides/custom-kernel.md). They are
prepared by the initialization pipeline, not by the VMM controller. The pipeline
copies the kernel and optional initramfs into an immutable per-box generation,
verifies their checksums, and atomically publishes the generation before
`VmmSpawn`. Restarting a stopped or failed Box reuses the published generation,
so the caller-owned source files are only required when a generation must first
be created. Reattaching to a running Box skips preparation.

Nested virtualization is also an
[RC feature](../../guides/nested-virtualization.md). Its opt-in is persisted
with the box and rechecked on every local start. The VMM exposes virtualization
extensions to the guest, then the guest agent grants only its `/dev/kvm` device
to the OCI workload.

### Guest agent runtime

The guest starts the container zygote before creating Tokio threads. With one
schedulable vCPU, the guest uses Tokio's `current_thread` runtime; with more
than one, it uses the multithreaded runtime. On a 1-vCPU guest, blocking the
runtime thread stalls all async tasks, including RPCs and the child reaper.
Use `tokio::task::spawn_blocking` for blocking work in async guest paths,
including synchronous storage I/O, process waits, and PTY handshakes. Do not
use `block_in_place`, which requires the multithreaded runtime.

The guest completes boot preparation (sysctl hardening, loopback configuration,
and guest layout preparation) before binding its RPC listener. After bind,
`serve_after_bind` initiates the host notification and immediately enters
`serve.await` so RPCs can be accepted without delay.

### Runtime log collection (`runner-internal`)

`boxlite::litebox::logs` (`LiteBox::configure_runtime_logs`, gated behind the internal
`runner-internal` Cargo feature) lets the Runner observe non-TTY `main`, ordinary
`exec`, and `SshWorkload::Exec` stdout/stderr without taking the single `Attach`
consumer lease. PTY sessions, SSH shells, SFTP, and streamlocal forwarding are
marked ineligible at `ExecutionState` construction and excluded on both cold boot
and post-restore reattachment.

- **Subscription modes**: Cold boots open `Execution.SubscribeLogs` over an
  independent gRPC channel (`replace = false`) before `Guest.Init` / `Container.Init`
  so short-lived workloads lose no leading bytes. Memory checkpoint restores
  (`pending_memory_restore`) and warm app-snapshot restores (`skip_guest_init`)
  open `SubscribeLogs` with `replace = true` right after guest readiness, cancelling
  any frozen pre-snapshot observer and attaching tail cursors (`log_stream_from_tail`)
  to live eligible executions so pre-snapshot ring bytes are not replayed.
- **Offsets and bounded queues**: Each guest reader maintains an independent cursor on
  `OutputManager`'s 1 MiB ring. `offset` is the starting byte position of each chunk;
  track `expected_next = offset + data.len()` per `(execution_id, stream)` and detect
  overwritten bytes via `offset - expected_next` (plus final `total_bytes` on the
  empty EOF marker when `Exit.output_failed` is false). The host buffers up to 64 data
  frames (256 hard cap for control frames, 2 MiB total, 64 KiB max frame) with
  drop-oldest eviction for data frames, and acknowledges `Drained(true)` within a 2 s
  shutdown handoff budget after `sync()`.

### Reader/writer locks

`LockGuard::new_async` and `ReadLockGuard::new_async` first await a shared per-ID
Tokio reader/writer gate within their manager, then retry nonblocking kernel
acquisition every 10ms with Tokio sleep. Local waiters queue fairly and wake on
gate release; fairness does not extend across managers or processes. Cancelling a
pending waiter releases only its own admission, not the current owner's lock.
Dropping an acquired guard releases its lock; process exit also releases file
locks when the last owning descriptor closes.

Each lock file is only a flock carrier: it is empty, the kernel keeps the lock
state, and startup recovery deletes every lock file and rebuilds both sets from
the database, so the files need no disk. Where the host offers a tmpfs, both of
the runtime's managers are `TmpFileLockManager`s that keep the files in memory
and create each one outside the allocation lock; elsewhere they are plain
`FileLockManager`s under `<home>/locks` with the original allocation order.
`FilesystemLayout::lock_manager` makes that choice for each namespace. The
placement uses `/dev/shm` only when `statfs` confirms it is a tmpfs this user
can write into (so a read-only mount is refused), a 0700
directory chain owned by the current user can be created under it, and the
`locks` directory takes this user's entries (`access(W_OK | X_OK)`); the files then live at
`/dev/shm/boxlite-<uid>/<sha256 of the home path>/locks`. A squatted, unwritable
or read-only root falls back to the home, and so does a `TmpFileLockManager`
that fails to build there. `/dev/shm` is the only in-memory root: `/tmp` is aged
by systemd-tmpfiles, which could delete the lock files of an idle box while the
runtime is up, and hosts without systemd often use it as `XDG_RUNTIME_DIR`.
Allocation reserves the ID under the allocation lock and creates the file
outside it, undoing the reservation if creation fails, so a slow lock-file
creation queues no concurrent create.

Run `BOXLITE_DEPS_STUB=1 make test:unit:rust FILTER=lock::` for the lock contract
checks. Blocking tests acknowledge a failed acquisition before checking that the
waiter cannot acquire until release. Cancellation checks probe read and write
exclusion before releasing the owner. Reexecuted child processes independently
open the manager and verify shared readers, writer exclusion, and exit release;
control messages and deadlines bound the scenario, and cleanup kills/reaps children.

The errno fixtures exercise real fatal kernel errors. Separate child-process tests
interrupt blocking read/write acquisition with handled signals without `SA_RESTART`,
verify that waiters remain excluded, then release the owner and verify acquisition.
This covers blocking `EINTR` retries, not nonblocking `EINTR` injection: no
deterministic local-filesystem trigger for the latter is established on macOS or
Linux.
See the [Linux error contract](https://man7.org/linux/man-pages/man2/flock.2.html#ERRORS)
and [Darwin blocking semantics](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/man/man2/flock.2).

### Per-box lifecycle ownership

At startup, the native runtime attaches its existing exit watcher to each live
shim it adopts. A client can observe the terminal state and guest exit code
through `list_info()` without opening a box handle.

`BoxImpl::with_operation` acquires the box's lifecycle write lock and refreshes
persisted state before start/stop, implicit boot/adoption, outbound updates, resize,
and health reports. Internal boot and attach helpers reuse that admission; they never
acquire a second lifecycle lock. An initialized handle cannot attach its old live
resources to a different PID or `started_at`.

Guards acquire the manager's per-ID local gate before `flock` and release `flock`
before the gate; existing handles retain their gate even if removal frees the ID.
Synchronous removal/shutdown use nonblocking `try_*` admission: a busy local gate
or kernel lock returns `None`, so removal requests a retry and shutdown defers cleanup.
The blocking constructors wait on the kernel lock alone, so they never queue behind
the local gate.

Implicit operations recheck whether booting may run a user-specified command after
this refresh, under the same admission as boot. For example, `metrics()` waiting
behind a stop must not restart a job whose command already ran. Explicit `start()`
still permits a restart; attach-before-start still permits preparing a fresh box.

Box details reflect saved outbound rules. Before replacing a live policy the
Runtime reads the installed rules, including rules outside the current write
grammar.

The Runtime can restore a writable predecessor after a definite save failure.
If the outcome is unknown, inspect both the saved policy and actual traffic.

Recovery preserves the shim's OS start-time fingerprint when the PID file provides one.
If the PID is reused, the watcher observes the original shim's exit and leaves the replacement process alone.

Each native runtime registers one watcher per box ID, shim PID and run start time.
A disconnected SSH usage subscription can release its SDK handle while the
same watcher continues observing the shim.

The first watched run
starts one Tokio worker thread for that native runtime. All its watchers share the
thread until runtime shutdown, even if the SDK caller's Tokio runtime exits.

Fresh boot registers its health probe when it publishes Running. The probe opens
and reuses its own gRPC channel on the watcher thread. Dropping the boot caller's
Tokio runtime leaves both the shim observer and the health connection running.

The startup guard (`CleanupGuard`) owns the VM controller, mount handles
(`BindMountHandle` on Linux), and the caller's `OwnedLockGuard` until
registration succeeds (`disarm()`), so a registration error or
failed/cancelled initialization rolls back cleanly without blocking Tokio worker
threads. Async rollback (`cleanup()` / `cleanup_with_resources()`) uses a
two-phase non-blocking stop:
`request_graceful_stop()` sends `SIGTERM`, an async loop polls `poll_stopped()`
without blocking a worker, and a single `spawn_blocking` call runs
`finish_stop()` (or `stop()` when two-phase stop is unsupported), and persists
`Failed` (preserving any `resolved_image` recorded when a fresh rootfs disk was
created) while syncing the in-memory `BoxImpl.state`. Explicit rollback via
`cleanup_with_resources()` on an armed
guard attaches remaining pipeline or `BuiltBox` resources to `CleanupPayload`
and drops them (alongside guard-owned mount handles) inside the blocking tail
after VM stop and `Failed` persistence before releasing `OwnedLockGuard`,
preventing cancellation after `spawn_blocking` finishes from releasing
`OwnedLockGuard` early. When `cleanup_with_resources()` is called on an
already-disarmed Running-adoption guard (which still holds `OwnedLockGuard`),
it leaves the adopted VM running and synchronously drops any remaining
resources before releasing `OwnedLockGuard`. When
`CleanupGuard` is dropped armed (such as on task cancellation), `Drop` spawns
async rollback on a multi-thread Tokio runtime, offloads directly to
`spawn_blocking` on a `CurrentThread` runtime, or runs synchronously outside
Tokio; if runtime shutdown drops an uncompleted cleanup future,
`CleanupPayload::drop` hands remaining resources (including any attached
`post_stop_drop` resources) off to a dedicated `"boxlite-cleanup"` OS thread so
stop, `Failed` persistence, resource teardown, and
`OwnedLockGuard` release still complete in order. Retrying a `Failed`
box reuses its existing rootfs disk and pinned image provenance when the disk
already exists (still resizing on the first successful boot if `started_at` is
unset), and clears `error_reason` when transitioning back to `Running`. Under
`runtime.shutdown()`, non-detached `Guest.Bootstrap(auto_start=true)` boots are
cancelled and rolled back by `CleanupGuard` — and `runtime.shutdown()` waits for any
in-flight async/background `CleanupGuard` rollbacks to finish within `timeout`
(returning an error if they time out) — whereas detached boots finish
publishing `Running` so, after dropping the old runtime and its handles (to
release the home directory lock), a new `BoxliteRuntime` on the same home
directory can recover them via `runtime.get()` while follow-up handle operations
(such as `ssh.configure()` or `exec()`) return `Stopped`. Each `RuntimeImpl`
registers a weak reference to its `RollbackTracker` in a process-wide registry
(pruning dead weak references on registration and drain). Before exiting, the
CLI calls `BoxliteRuntime::drain_pending_rollbacks(None)` to wait within a
bounded timeout for all in-flight async rollbacks across default and non-default
runtimes (even after a `BoxliteRuntime` handle is dropped, `PendingRollbackGuard`
keeps its `RollbackTracker` alive until rollback completes), while the first
`CleanupGuard` rollback still registers a process-wide bounded `atexit` waiter
(`10s`, best-effort) as a fallback.

An explicit stop cancels handle operations immediately and, after persisting the
stop, synchronously notifies the watcher via `begin_cancel()`, performs any
auto-remove cleanup before any further `.await`, and then waits via
`WatcherExit::wait()` for the watcher task to exit (dropping any queued
lifecycle-lock waiter) before releasing its lifecycle lock guard, preventing a
race with an immediate `remove()` while preserving `shutdown_sync()` reaping
semantics. If the stop future is dropped or the write fails before persistence
succeeds, the watcher can still record the shim's exit under lifecycle
admission.

Polling uses `waitid(WNOWAIT)` to keep a child shim's PID reserved while stop
holds admission and may signal it. A host that ignores `SIGCHLD` automatically reaps children.
The original handler then accepts `ECHILD` only after confirming the PID is absent.

At registration, the watcher opens the lifecycle lock for its run and keeps the handle.
After observing an exit, it acquires that lock before reserving the child or reading the database.
It holds the lock through the run identity check, terminal write and child reaping.

Database retries release the lock during backoff and reacquire it using the same handle.
A read-only lock file therefore still allows the watcher to record `Stopped` and reap its child.

On natural exit the watcher persists the terminal state and then reaps the child.
When a database read or write fails, the runtime retains the reservation during retries.
Retries start after 250 ms and back off to 5 s.

Shutdown can reap the reserved child while SQLite is unavailable.
If another lifecycle operation still holds the lock, the exit report waits for that operation to finish before releasing the PID.

Later stops for that run skip signalling its released PID. Recovery can
reconcile the persisted state when the database is writable again.

```text
Watcher (holds box lock)             Runtime shutdown         Later stop (same run)
Acquire lock → reserve observed child
Read state or write Stopped → database error
Release box lock → wait to retry
                                     Cancel watcher
                                     Reap reserved child
                                                             Acquire box lock
                                                             Skip shim signal
                                                             Retry terminal write
```

After SIGKILL, a reattached handler waits for child reaping before reporting success.
For a shim owned by another parent, it waits for process exit.

The watcher observes processes and probes health without holding admission. It reports
events through `RuntimeImpl::apply_box_observation` using a weak runtime reference;
resolving an event does not arm another watcher.

Successful observation resolution
reuses the in-process handle cache without reading config/state; a cache miss loads them.
For cached lookup failures, `None` confirms the box row is gone; other lookup errors
remain retryable by health reporting.

In particular, a missing entity lock while
the row still exists leaves health probing enabled; a later tick can persist its
report after the lock is restored. A missing row stops health reporting instead.

Each observation uses the persisted state under lifecycle admission to identify the run by PID and `started_at`.
Health reports acquire admission in `BoxImpl::apply_observation`.
Exit reports carry the guard acquired by the watcher through facade lookup and stop finalization.

Successful automatic removal is recorded on that handle, so a later `stop()` remains
idempotent even after its row and lock are gone. Unrelated missing state is not
treated as completed automatic removal.

While waiting for lifecycle admission or retrying a failed exit write, the watcher
holds a weak runtime reference, allowing the last SDK owner to release the runtime home.
Once final teardown completes, the watcher can reap an observed child even if a lock handle survives.
Exit writes use a short-lived SQLite connection with a zero busy timeout so metadata
queries remain available while another writer holds a transaction.

After `BoxImpl::commit_built_box` confirms the pinned restore generation and
checks that the durable DB row matches the current shim PID with
`pending_memory_restore` cleared, it persists `Running`, arms the watcher,
disarms the cleanup guard, and calls `finish_checkpoint_restore`.
`finish_checkpoint_restore` sets the `container_start` latch to skip
`Container.Start`, emits `on_box_started`, and deletes `checkpoint/state` and
`checkpoint/memory` while keeping `checkpoint/guest-rootfs.ext4` (if present) until `stop()`.
If runtime shutdown cancels a non-detached checkpoint restore before disarm,
`commit_built_box` aborts while the cleanup guard is still armed so the restored
VM is stopped instead of committed `Running`. If initialization fails, `BoxImpl`
reloads the persisted `BoxState` after guard cleanup so the handle reflects any
latch or fencing transition.

Stopping or force-removing a `Paused` restore box classifies `shim.pid` via
`PidFileReader`: a verified live shim is stopped through `VmHandle`, a record
with a `start_time` that no longer matches a live process (dead, zombie, or
reused PID) proceeds directly to cleanup without signalling the unrelated
process, and a missing or corrupt `shim.pid` alongside a live recorded PID is
refused before mutating tokens, caches, or `checkpoint/`. `finish_stop` clears
`pending_memory_restore` and deletes the entire `checkpoint/` directory on a
non-`Configured` stop after persisting the DB state; a box that stays
`Configured` keeps its staged checkpoint. When `finish_stop` receives an
explicit stop request on a `Failed` box with no `started_at`, it transitions
the box to `Stopped` only when an initialized `disk.qcow2` exists to reuse
(`rootfs_initialized.unwrap_or(true)`) and there is no pending uncommitted
app-snapshot or memory restore; otherwise it keeps the box `Failed`.

After committing `Stopped`, the watcher releases the lifecycle lock. For automatic
removal, cleanup takes the disk lock, then reacquires the lifecycle lock using the
same handle. Other operations holding that lock delay deletion until they release it.

Under both locks, cleanup rechecks the persisted stopped status, absent PID,
remove-on-stop policy, incomplete removal, and matching lock IDs before deletion.

The watcher ignores `NotFound` and
`Stopped` cleanup errors and warns on other errors, without retries.

Cleanup runs
in the exit callback's future.

If the native runtime shuts down during cleanup,
startup `recover_boxes` handles the remaining work.

Explicit start keeps `Container.Start` background and cancellable. Outbound updates
use the host network backend without awaiting that RPC: a pending container start
cannot hold lifecycle admission and prevent stop. Returning live resources releases
admission before subsequent executions, streams, or tunnels; metadata reads retain
their short state lock.

Explicit removal uses nonblocking lifecycle and disk write attempts and returns
`InvalidState` when either is busy; callers can retry `remove()` after the operation
finishes. If automatic removal during `stop()` fails, a subsequent `stop()` or
`remove()` can complete deletion. A missing disk lock returns `InvalidState`;
restore the lock or restart the runtime for recovery before retrying removal.
`stop()` treats `NotFound` as completed cleanup only after confirming that the box
row is absent. Force removal (`force = true`) evicts the box cache and cancels the
box's execution shutdown token after passing admission gates—before force-stop
teardown for an active box, or upon confirmed removal for an inactive box—even
after all `LiteBox` handles are dropped.

This cancellation makes in-flight execution waits terminate immediately rather than
exhausting the Unix socket reconnect budget. Non-force removals (including
natural-exit auto-removal) drop the token entry without cancelling so buffered
output and exit status can drain. Pre-teardown failures (busy lifecycle or disk
locks, non-force active boxes, or clone dependencies) leave the execution
shutdown token uncancelled.

Synchronous shutdown skips detached boxes and defers busy cleanup or lock-retrieval
failures, including a missing lock file. A missing box row is already gone; a missing
lock is not proof of completed cleanup. Async shutdown marks cleanup pending before
awaiting stops and clears it only after every stop succeeds. Timeout, failure, or
cancellation leaves a later synchronous shutdown or runtime Drop able to retry.

Disk APIs use the runtime's shared lock manager with persisted box lock IDs in
an independent `disk/` namespace beneath the lifecycle lock directory (see
[Reader/writer locks](#readerwriter-locks) for where that directory lives),
serializing operations across handles.
Blocking acquisition follows disk → lifecycle → short state guard order, with
box existence rechecked after disk admission and before disk side effects.

Export, snapshot mutations, and online resize use `with_disk_admission` to acquire
the lock and recheck box existence. Clone acquires the same lock with an owned guard
and rechecks box existence. The provisioning worker holds a reference to that guard
while it records the clone's base disk dependency.

Resize holds disk and lifecycle admission through device confirmation, guest
filesystem growth, and the final update to the disk target in box state. Its owned
task keeps both guards when the caller stops waiting.

If a batch clone fails after staging begins, every unprovisioned staging
directory is cleaned up, while successfully provisioned clones are retained.
Snapshot restore queues for disk → lifecycle admission, rechecks that the box is
inactive after the lifecycle state refresh, and holds both admissions through disk
replacement.
The quiesce bracket holds lifecycle write admission through freeze, pause, disk
work, resume, and thaw.

Explicit stop/removal already holding lifecycle admission only tries disk admission
and returns `InvalidState` when busy, allowing retry without a deadlock. Natural-exit
cleanup instead waits in disk → lifecycle order, then uses the shared removal core
with both admissions held.
Final archive writing releases lifecycle admission but retains disk exclusion
while its caller awaits it.

QCOW2 [`flatten()`](../../../src/boxlite/src/disk/qcow2.rs) treats an L2
zero-cluster entry as explicit zeros before considering backing-file fallback.
It sets `QCOW2_OFLAG_COPIED` on allocated output L1 and L2 entries. If an allocated
input cluster starts before EOF but extends past it, the unread tail is zero-filled.
It rejects QCOW2 layers with `extended_l2` (subcluster bitmaps) enabled and QCOW2
backing chains with mismatched `cluster_size` across layers before creating the output
image. [`read_backing_chain()`](../../../src/boxlite/src/disk/qcow2.rs) fails closed
and propagates I/O errors (such as `EMFILE`) or missing backing-file errors rather
than returning a partial chain, preventing the jailer from omitting read-only
backing mounts and preventing base-disk GC or snapshot cleanup from deleting
referenced images.

Snapshot, clone, and export run in the caller's future. Cancellation while awaiting
a guest freeze or thaw can interrupt cleanup. Export's blocking worker can continue
after the caller drops its guards.

Lifecycle-read/disk-write composition is not provided.

Run `BOXLITE_DEPS_STUB=1 make test:unit:rust FILTER=operation_lock` for host
admission and cleanup checks. Stand-in processes and loopback guest RPCs are not
VM evidence. For real boot/stop races and implicit-job restart prevention, leave
dependency stubs unset and run `make test:integration:lifecycle-race` with
`BOXLITE_REPRO_ROOTFS` pointing to a local OCI image layout, not an unpacked rootfs.
The image must provide `/bin/sh` and `/bin/sleep`, which both VM test suites invoke.
This target explicitly runs the ignored tests. The implicit-operation regression
counts guest-written markers before cleanup and checks that explicit restart still
works.


### ShimController

Universal subprocess-based Box controller. Spawns `boxlite-shim` binary in a subprocess to isolate
Box process takeover from the host application.

**Source:** `src/boxlite/src/vmm/controller/shim.rs`, `src/shim/src/main.rs`

**Why subprocess isolation:**

- libkrun performs process takeover (`krun_start_enter` never returns)
- Subprocess ensures host application continues running
- Clean process tree management
- Enables jailer to sandbox the shim process

Binary lookup via `find_binary` (`src/boxlite/src/util/binary_finder.rs`) uses a process-wide,
env-keyed `BinaryPathCache` to avoid rescanning runtime directories on every launch. Cache hits
re-verify `exists()`, and lookup errors are never cached (evicting any stale entry).

### Jailer (security isolation)

Defense-in-depth sandbox around the shim process. The layers, platforms, and configuration are
described in [Security](../../concepts/security.md). On Linux 5.7+ (`x86_64`/`aarch64`),
`ShimSpawner` spawns the shim via a no-fork `clone3(CLONE_VM | CLONE_VFORK | CLONE_INTO_CGROUP)`
path with atomic cgroup v2 placement and pre-`execve` setup; see the
[Jailer threat model](../../../src/boxlite/src/jailer/README.md#no-fork-linux-spawn-and-atomic-cgroup-placement)
for fallback conditions and contracts.

On Linux, `bwrap` user-namespace capability probing (`src/boxlite/src/jailer/bwrap.rs`) uses a
double-checked lock to singleflight concurrent cold starts, caching only successful probes so
failed probes remain retryable. Each probe runs in its own process group with a 5-second timeout;
on timeout, the process group is killed and the direct child is reaped before releasing the lock
with a retryable error so waiting callers can re-probe.

**Source:** `src/boxlite/src/jailer/`

On Linux (`bwrap`), `BwrapSandbox::apply` calls `canonicalize` once per `PathAccess` and shares
successful results between `BwrapCommand::with_system_dirs_resolved` (falling back to
`resolve_destination` on failures, with per-destination deduplication; `shim_plan.ro_binds` passes
`None` for on-demand resolution) and `bind_mounts_resolved`, and omits `/etc/resolv.conf`,
`/etc/hosts`, `/etc/nsswitch.conf`, and `/dev/net/tun` mounts when `network_enabled` is `false`.

### Portal (host-guest communication)

gRPC-based communication layer between host and guest.

**Components:**

- `GuestSession`: High-level facade for service interfaces
- `Connection`: Lazy gRPC channel management
- Service interfaces: `GuestInterface`, `ContainerInterface`, `ExecutionInterface`

Guest-ready confirms the guest agent's listener, while libkrun initializes the
host Unix listener asynchronously. The portal attempts to connect immediately,
then retries missing or refused sockets with asynchronous exponential backoff
starting at 1 ms and doubling up to 100 ms, bounded by the 30-second connection
timeout. Starting at 1 ms avoids a coarse initial wait when the host listener
appears within a few milliseconds of guest-ready.

Other connection errors return immediately. A socket that never becomes
connectable reaches the timeout; the retry covers connection establishment and
does not replay RPCs. `Connection::preconnect` (exposed via
`GuestSession::preconnect`) warms the gRPC channel in a background task so
transport setup overlaps with subsequent initialization work; concurrent calls
while a preconnect is in flight or after a channel is cached are no-ops. The
first `channel()` call reuses the in-flight preconnect result (including failure,
so connection timeouts do not stack), and subsequent calls retry normally.
`GuestSession::reset` or dropping the last `Connection` handle aborts any
in-flight `preconnect` task, and `reset` clears the shared `Connection` channel
cache so the next service interface lookup lazily establishes a fresh transport
connection (for example, after a VM restore invalidates the previous channel).
Existing interface handles keep their channel and in-flight RPCs are not
replayed; when no channel is cached and no connect or preconnect is in flight,
`reset` is an immediate no-op.

The guest connection, the gvproxy control client, and the VMM resize socket client
(`request_resize` in `src/boxlite/src/vmm/vmm_socket.rs`) write through
`NoSigpipeUnixStream` (`src/boxlite/src/util/unix_stream.rs`). The Box tunnel
(`BoxInternalTunnel` in `src/boxlite/src/net/mod.rs`) keeps its `UnixStream`,
because an SDK receives that socket's fd, and sends through the same helper.
A vectored write on a Unix socket is a `writev`, which raises `SIGPIPE` once the
peer has closed, and a host that embeds `libboxlite` behind a Go or CGO runtime
keeps that signal lethal on threads it does not own: the process ends with no
panic. On Linux each write is instead a `sendmsg` with `MSG_NOSIGNAL`; on macOS
the socket carries `SO_NOSIGPIPE`. A closed peer is therefore an `EPIPE` error on
the writing task.

Run `BOXLITE_DEPS_STUB=1 make test:unit:rust FILTER=closed_peer` for the
closed-peer regressions of the guest connection and the Box tunnel, and
`BOXLITE_DEPS_STUB=1 make test:unit:rust FILTER=portal::connection` for
delayed-listener, timeout, preconnect, channel-reset, and permanent-error
regressions.

### Guest agent

Runs inside the Box, receives commands from host via gRPC.

**Source:** `src/guest/` (crate: `boxlite-guest`)

**Services:**

- `Guest`: Environment initialization (mounts, rootfs, network)
- `Container`: OCI container lifecycle management through BoxLite's lightweight guest runner. `Mount`
  binds a folder of the container's share (`source`, a folder name, never a path)
  read-only at `destination` in the running container: the agent clones a child
  with exit signal 0 and a pidfd, which closes every other descriptor, joins the
  container's mount namespace and moves an `open_tree` clone there
  (`storage/attach.rs`). The agent lets it mount only within 30 s and kills it
  otherwise. It refuses a destination that already has entries or is reached
  through a link, so no image content is hidden. File copies into the container
  wait for a `Mount` in progress.
- `Execution`: Command execution with streaming I/O
- `Files`: Copies in and out as tar streams. An upload streams straight into extraction, landed
  by the archive's first entry (see `tar` under [Shared library](#shared-library)); an entry
  that would land under a container mount is refused before it is written, and the entries
  before it stay. Successful uploads hand only written files and newly created directories
  to the container user. An empty archive preserves existing destination contents and
  ownership, even with overwrite disabled; it creates no destination or parent directories.
  An archive containing an empty directory can create a destination directory, which is
  handed to the container user.

**Guest-side modules:**

- `container/`: Builds launch plans and connects process I/O and exit status to guest services.
- `container/runner/`: Runs inside the single-threaded zygote. Each init or exec takes one successful `clone3` on supported kernels, without an intermediate process. The runner tracks init handles, namespaces, and lifecycle state in memory and manages cgroup v2 placement, resource limits, and teardown. Exec joins init's existing mount namespace without rebuilding its mounts. When `HOME` is missing or empty, `Command::prepare` populates `HOME` for both init and exec from the container's `/etc/passwd` for the target UID after entering the container rootfs, falling back to `/`. The guest reaper collects exit status.
- `storage/`: Filesystem mounts and overlayfs management. Writable container
  rootfs COW ext4 disks mount with `commit=60,data=writeback` and fall
  back to default options on `EINVAL`; user block device volumes keep default
  ext4 durability options.
- `network.rs`: Brings up loopback and the virtual NIC and applies the configured
  IPv4 address, netmask, and default route using Linux socket ioctls. It leaves
  the device MTU unchanged and needs neither `rtnetlink` nor the `ip` command.

The guest reads process stats and mount information directly from `/proc` and
uses same-filesystem atomic replacements for CA trust and SSH state files.
`procfs` and `tempfile` are development dependencies only, for the boot probe
and tests respectively. The unused parallel layer-copy code was removed along
with the guest's direct dependency on `rayon`.

See [Container init creation via the zygote](../investigations/init-build-via-zygote.md) for the launch and reaping contracts.

## Image store

```text
ImageManager
├── ImageStore         # OCI blob storage and retrieval
├── ImageStorage       # Layer extraction and caching
└── Archive handlers   # TAR archive processing
```

## Network backend interface

```rust
pub trait NetworkBackend: Send + Sync {
    fn start(&mut self) -> BoxliteResult<NetworkConfig>;
    fn stop(&mut self) -> BoxliteResult<()>;
    fn metrics(&self) -> NetworkMetrics;
}
```

## Vmm abstraction

BoxLite uses a pluggable Vmm (Virtual Machine Monitor) architecture for Box execution.

**Location:** `src/boxlite/src/vmm/`

### Vmm trait

```rust
pub trait Vmm {
    fn create(&mut self, config: InstanceSpec) -> BoxliteResult<VmmInstance>;
}
```

### VmmInstance

Represents a configured Box ready to execute:

```rust
pub struct VmmInstance {
    run: VmRun,
}

impl VmmInstance {
    /// Transfer control to the Box (may never return)
    pub fn enter(self) -> BoxliteResult<()>;

    /// Stop request for the shim's signal thread; `true` once accepted
    pub fn stop_callback(&self) -> impl Fn() -> bool + Send + 'static + use<>;
}
```

`VmRun` holds the instance of one run and its control listener. Engines whose
VM registers a control object accept Stop through it; the others report no
control and the shim keeps its signal path.

### libkrun (Krun Vmm)

Current production Vmm implementation using libkrun hypervisor.

**Features:**

- Hardware virtualization (macOS Hypervisor.framework, Linux KVM)
- virtio-fs for filesystem sharing
- virtio-blk for disk images
- vsock for host-guest communication
- Process takeover model (`krun_start_enter`)

**Configuration flow:**

1. Create libkrun context
2. Set Box resources (CPUs, memory)
3. Configure network (TSI or gvproxy)
4. Mount virtiofs shares
5. Attach disk images
6. Configure vsock ports
7. Set guest entrypoint
8. Return `VmmInstance`

### Adding new Vmm implementations

To add a new Vmm implementation:

1. Implement `VmInstance` for the instance type and submit its `VmRegistration`
2. Implement `Vmm` trait; `create` returns `VmmInstance::new(VmRun::create(spec)?)`
3. Register in `VmmFactory`
4. Add `VmmKind` variant

## Agent adapters

```text
Agents / Agent / AgentTurn        agents/mod.rs: public facade, turn.wait polling
        │ Arc<dyn AgentBackend>
        ▼
opencode::Session                 agents/opencode/: OpenCode 2.2 protocol over a Box tunnel
```

The facade forwards every operation to the private `AgentBackend` trait. Each
agent implementation is one module whose agent type implements it. Operations
the native interface lacks keep the trait's defaults, which return `Unsupported`
naming the adapter before anything reaches the Box.

### Adding an agent implementation

1. Add a module under `src/boxlite/src/agents/` and implement `AgentBackend`
   for its agent type: `adapter`, `config`, `capabilities`, `send`, `turn` and
   `events`, plus any optional operation it supports.
2. List every supported operation in its `capabilities`.
3. Add a match arm for its implementation name in `Agents::create`.
4. Before release, decide how `Agents::get` routes an agent ID to it. Today the
   OpenCode `ses_` prefix picks the adapter, and a second adapter's IDs could
   share that shape.

### Installed agents

`agents/install/` delivers an agent binary into an unchanged image
([design #2322](https://github.com/boxlite-ai/boxlite/issues/2322)):

```text
host file ──sha256──► mounts_dir/containers/<id>/volumes/agents/<agent>/<sha256>/<agent>  (0555)
          └─record──► <box>/agents.json  {"<agent>": "<sha256>"}  (outside the share)
first agents call of a VM run ──Container.Mount──► /opt/boxlite/agents (read-only)
OpenCode commands run with /opt/boxlite/agents/opencode/<sha256> first on PATH
```

- **Placement.** The guest can write the share, so `AgentShare::place` opens
  each folder below the share root from its parent with `O_NOFOLLOW` and refuses
  a link at any level. It copies into a staging folder and renames it to the
  digest; a folder already named by the digest is kept.
- **Mount.** `LiveState` holds a once-per-VM-run cell. `AgentInstaller::installed`
  mounts the folder when the record names the agent, so a restart mounts again
  on the next `agents.create` or `agents.get`, not in the start path. A failed
  mount fails that call, never the start, and the next call retries it.
- **Source.** Only tests install today, through `Agents::install_from_host`
  under the `test-support` feature; the agent catalog of #2322 will be the first
  public source. Without an install, OpenCode runs from the image's `PATH`.

## Host-guest communication

Communication uses gRPC over transport channels, bridged via libkrun's vsock support.

### Transport flow

```text
Host Application
      │
      │ Unix Socket (boxes/{id}/sockets/box.sock)
      ▼
┌─────────────────┐
│  libkrun vsock  │  (Unix socket ↔ vsock bridge)
│     bridge      │
└─────────────────┘
      │
      │ Vsock (port 2695)
      ▼
Guest Agent (gRPC Server)
```

### Protocol definition

Defined in `src/shared/proto/boxlite/v1/service.proto`:

```protobuf
service Guest {
  rpc Bootstrap(GuestBootstrapRequest) returns (GuestBootstrapResponse);
  rpc Init(GuestInitRequest) returns (GuestInitResponse);
  rpc Ping(PingRequest) returns (PingResponse);
  rpc Shutdown(ShutdownRequest) returns (ShutdownResponse);
}

service Container {
  rpc Init(ContainerInitRequest) returns (ContainerInitResponse);
}

service Execution {
  rpc Exec(ExecRequest) returns (ExecResponse);
  rpc ExecStream(ExecRequest) returns (stream ExecStreamResponse);
  rpc Attach(AttachRequest) returns (stream ExecOutput);
  rpc SendInput(stream ExecStdin) returns (SendInputAck);
  rpc Wait(WaitRequest) returns (WaitResponse);
  rpc Kill(KillRequest) returns (KillResponse);
  rpc ResizeTty(ResizeTtyRequest) returns (ResizeTtyResponse);
}
```

### Execution streams and init exit status

New command executions use the server-streaming `ExecStream` RPC so start,
stdout/stderr output, and exit status share a single gRPC stream:

1. `started` (`ExecResponse`) is always the first frame; if `started.error` is
   set, the stream ends immediately without an `exit` frame.
2. `output` (`ExecOutput`) carries stdout/stderr chunks; `output_finished`
   (`ExecStreamOutputFinished`) closes both output channels independently of
   process exit and may carry a non-empty `diagnostic` if output attachment or
   streaming failed.
3. `process_exited` (`WaitResponse`) is emitted as soon as the leader process
   exits while output pipes remain open (for example, held by descendants),
   delivering the exit status without waiting for pipe EOF.
4. `exit` (`WaitResponse`) is the final frame once output has finished.

If the guest returns `Code::Unimplemented` in response headers or before the
`started` frame, the host falls back to `Exec` + `Attach` + `Wait` for legacy
guests; if the stream ends at EOF or fails with any other error before
`started`, `exec()` fails directly without replaying `Exec` or calling `Wait`.
Once `started` arrives with an `execution_id`, `Exec` is never replayed and
unknown `oneof` frames are ignored for forward compatibility; if the stream then
ends at EOF or fails with a non-`Code::Unimplemented` transport error before an
exit status is received, the host recovers the exit status via `Wait` by
`execution_id`. Existing sessions (`Attach` / `Wait`) and dropping both output
receivers on `ExecStream` release the single guest output reader lease while
keeping `Wait` active.

The host opens the `SendInput` stream only when stdin first receives data or its
sender closes. Closing stdin without writing still sends an explicit EOF frame.
Read-only attaches never open `SendInput`. The host drives stdin alongside
`ExecStream` (or `Wait` on fallback/existing sessions) in one task: an
already-open `SendInput` stream keeps forwarding to descendants holding stdin
after the leader process exits (neither `ProcessExited` nor `Wait` stops it),
whereas once output also closes and the guest moves the session to `Retained`, a
lazily opened `SendInput` stream is rejected.

Before starting a container command, the guest checks the init process's exit
slot in memory. The reaper fills that slot before the exit action writes the
shared exit file, so `Exec` can reject a stopped container with its init exit
code without touching virtiofs. The shared exit file remains a durable record
for the host.

### Initialization sequence

```text
Host                              Guest (Box)
  │                                 │
  │──── spawn Box subprocess ──────▶│
  │                                 │
  │◀─── ready notification ─────────│ (vsock connect to port 2696)
  │                                 │
  │──── Guest.Bootstrap ───────────▶│ (volumes, network, OCI container setup)
  │◀─── GuestBootstrapResponse ─────│ (container result, guest info, started flag)
  │                                 │
  │──── Execution.ExecStream ──────▶│ (run commands)
  │◀─── started / output / exit ────│
  │                                 │
```

`Guest.Bootstrap` combines `Guest.Init` and `Container.Init` in one RPC. On the
guest, boot hardening, loopback configuration, and layout preparation finish
before binding the RPC listener; `serve_after_bind` then initiates the host
ready notification synchronously via `futures::poll!`, spawns it only if
`Pending`, and immediately enters `serve.await`. On the host, for non-reattach
boots, `GuestConnectTask` calls `GuestSession::preconnect()` upon receiving the
ready notification to warm the gRPC channel early (reattach skips preconnect).
`GuestInitTask` then uses `tokio::try_join!` to consume that preconnected
channel concurrently with `prepare_bootstrap` before issuing `Guest.Bootstrap`,
calling `GuestSession::reset()` to abort any in-flight preconnect immediately
if startup is cancelled early or bootstrap preparation fails. `Guest.Bootstrap` can also start
init for a fresh boot with no user main command or published ports
(`auto_start=true`). Under `runtime.shutdown()`, non-detached auto-started boots
are cancelled and rolled back by `CleanupGuard` (persisting `Failed` and syncing
`BoxImpl.state`), and `runtime.shutdown()` waits for any in-flight async/background
`CleanupGuard` rollbacks to finish within `timeout` before returning; detached boots finish publishing `Running` so, after
dropping the old runtime and its handles (to release the home directory lock), a
new `BoxliteRuntime` on the same home directory can recover them via
`runtime.get()` while follow-up handle operations (such as `ssh.configure()` or
`exec()`) return `Stopped`.
Attach-before-start leaves init staged for a later `Container.Start`. The host
falls back to the separate `Guest.Init` and `Container.Init` RPCs (calling
`Container.Start` in that bootstrap fallback only when `auto_start=true` and
`detach=true`; non-detached boots return `started=false` so the post-init
cancellable worker runs `Container.Start`) only when `Guest.Bootstrap` returns
`Unimplemented`; it uses `Ping` on that path only if it needs to check a guest
version or capability. Other bootstrap errors are reported without replaying
initialization.

## SDK architecture

BoxLite provides language-specific SDKs built on the core Rust library.

```text
┌─────────────────────────────────────────┐
│           Host Application              │
└─────────────────────────────────────────┘
                    │
                    ▼
┌─────────────────────────────────────────┐
│     Language SDK (Python, Node, C)      │
│         (Native bindings)               │
└─────────────────────────────────────────┘
                    │
                    ▼
┌─────────────────────────────────────────┐
│         BoxLite Core (Rust)             │
└─────────────────────────────────────────┘
```

| SDK         | Technology     | Status      | Location       |
|-------------|----------------|-------------|----------------|
| **Python**  | PyO3 + maturin | Available   | `sdks/python/` |
| **Node.js** | napi-rs        | In Progress | `sdks/node/`   |
| **C**       | FFI + cbindgen | Available   | `sdks/c/`      |

## Shared library

The `boxlite-shared` crate contains data types, error definitions, and constants shared between the
host runtime, the shim, and the guest agent.

**Location:** `src/shared/`

**Key Components:**

- `BoxliteError`: Centralized error type.
- `Constants`: Shared constants (e.g. socket paths, default ports).
- `Transport`: gRPC transport utilities.
- `tar`: Packs and unpacks the archives that copies carry between host and guest. Extraction
  decides where each entry lands and writes it there with tar-rs's `Entry::unpack`, or creates the
  hard link itself. tar-rs's `unpack_in` would take the place from the entry's own name, so
  extraction repeats its checks: missing parents are created only inside the destination, a parent
  that resolves outside it is refused, and a hard link's target is looked up in the destination.
  The archive's first entry decides where a copy lands, as `docker cp` lands it, so no side channel
  has to say whether the source was a directory:

  | Destination | First entry | Lands |
  | --- | --- | --- |
  | An existing directory | anything | every entry inside it, under its own name |
  | Missing, with or without a trailing `/` | directory `X/` | `X` as the destination: `X/a` lands as `a` (`./` roots nothing) |
  | An existing non-directory | directory | nothing: the copy is refused |
  | Missing, or an existing directory, with a trailing `/` | file or symlink | inside it, under its own name |
  | Missing, or an existing non-directory, without a trailing `/` | file or symlink with a one-part name | that entry as the destination |
  | Missing | file with a nested name (`app/main.py`) | every entry inside it, under its own name |

  An existing non-directory destination fails the copy when the path ends in `/` or the
  archive's leading file has a nested name. Records about other entries (PAX headers, GNU
  long names) never decide. Entries are written as
  they are read, so an entry the first one rules out fails the copy as the caller's error, keeping
  what was written: one outside `X/`, anything after a file that became the destination, or a hard
  link leading the archive. An empty archive lands nothing.

  After upload, the guest transfers ownership of copied files and newly created paths to the
  container user. A new destination symlink is handed over as the link itself, without selecting
  children through its target. An existing directory symlink remains a valid copy destination;
  only the copied children are handed over.

## Concurrency model

### Thread safety

- `BoxliteRuntime`: `Send + Sync`, safely shareable across threads
- `LiteBox`: `Send + Sync`, handles can be passed between threads
- Single `RwLock` protects all mutable runtime state
- Metrics use `AtomicU64` for lock-free updates

### Runtime state lock

BoxLite uses an `RwLock` for shared runtime state:

- Eliminates nested locking complexity
- Simplifies reasoning about concurrency
- Filesystem lock prevents multiple runtimes using same `BOXLITE_HOME`

### Per-entity reader/writer locks

`src/boxlite/src/lock/` provides locks identified by persisted `LockId` values.
`FileLockManager` uses shared/exclusive `flock` locks across processes;
`InMemoryLockManager` supplies the same read/write compatibility for tests within
one process. Different lock IDs are independent.

| Mode | Manual acquisition/release | RAII guard | Compatibility |
| --- | --- | --- | --- |
| Read | `read_lock` / `read_unlock`; `try_read_lock` | `ReadLockGuard` | Multiple readers may coexist. |
| Write | `lock` / `unlock`; `try_lock` | `LockGuard` | Excludes readers and other writers. |

Retrieve a separate handle for every concurrent acquisition, even for the same
ID: cloning an `Arc<dyn Locker>` shares the file descriptor and lock ownership.
For example, retrieve two handles to hold two read guards; dropping either guard
then leaves the other reader protected. Nested acquisition and read-to-write
upgrades are unsupported. Blocking guard acquisition is synchronous and waits on
the kernel lock alone; it bypasses the local gate, as do the manual `Locker`
methods. FIFO fairness covers queued async acquisitions on the manager-local
per-ID gate, not kernel contention. Try acquisition takes no queue position: it
respects existing admission reservations and fails fast while a queued async writer
owns the gate.

Blocking and nonblocking file-lock acquisition retry interrupted calls (`EINTR`)
without changing the requested mode. Nonblocking acquisition returns `false` only
for contention (`EWOULDBLOCK`/`EAGAIN`); other OS errors panic with their details.
Async guards propagate those failures instead of treating them as a reason to keep
polling.

Existing boot and outbound-policy changes still acquire exclusive guards. Shared
read support alone does not coordinate lifecycle and disk operations that use
other locks. Custom `Locker` implementations inherit exclusive fallback read
methods unless they implement shared reads themselves.

### Async design

- All I/O operations are async (Tokio runtime)
- Streaming operations use `futures::Stream`
- gRPC uses tonic's async support

## Error handling

Centralized error type: `BoxliteError`

```rust
pub enum BoxliteError {
    UnsupportedEngine,
    Engine(String),
    Storage(String),
    Image(String),
    Portal(String),
    Network(String),
    Rpc(String),
    RpcTransport(String),
    Internal(String),
    Execution(String),
}
```

All public APIs return `BoxliteResult<T>` = `Result<T, BoxliteError>`.
