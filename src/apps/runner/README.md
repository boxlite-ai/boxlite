# Runner

## Native Runner

`cp_runner::next::Runner` owns the SQLite journal, lifecycle scheduling,
delivery, capacity reports, heartbeats and recovery. The `cp-runner` binary
uses this implementation. The protocol lives in `cp_contracts::dispatch`.
Use a separate listener and data directory for it. A prototype registration
uses field 13 for a different value.

Set `CP_OTLP_URL` to the Collector's OTLP/HTTP base URL to enable direct
export. Without it the native binary keeps stdout logging only. With it,
stdout remains active and a bounded background task sends a fixed set of
diagnostics without tenant fields, error details or identity proofs. The
shared telemetry client reports outbound registration, capacity and image
digest RPC timings and outcomes, with 1% trace sampling. These calls start
independent traces without an incoming `traceparent`. Guest workloads are
outside this instrumentation. Do not forward the same journal to the Collector.

For submitted operations, the native scheduler uses `tracing` and
`tracing-opentelemetry` with the OpenTelemetry Rust SDK. Each item inherits
its own W3C `traceparent`, including the upstream sampling decision. The
admission and execution spans share the dispatch parent. Wait, create and
start spans belong to execution or to recovery after a restart. A duplicate
records admission and its journal lookup. Missing or invalid parents use local 1% root sampling.
The [native Create API](../api/README.md#trace-a-create-request) supplies a
dispatch parent per item and returns `x-trace-id`. The bridge exports `cp.operation` spans and their `boxlite.boot`
descendants. Background pulls have no operation parent and produce no boot
spans. Diagnostics
inside an active span include its trace and span IDs.

Collector outages and full queues can lose records. They never block dispatch.
Shutdown requests a three-second flush. A successful shutdown does not
guarantee that every record reached the storage backend.

### Reading a Create trace

The API checks user permissions. `runner.op_permission` measures the Runner's
decision to accept a request, including duplicate and capacity checks.
`runner.operation` covers an accepted operation through result persistence.
`runner.journal.lookup` measures the shared history query on the SQLite writer.
For uncontended Create batches the writer also records `runner.journal.accept`
inside the same transaction. A request that had to wait for a Box claim
submits a second job. Its accept span covers that job through caller resumption.
`runner.journal.complete` covers result persistence through caller resumption.

Read the first job's timing attributes on `runner.op_permission`. Separate
accept and completion jobs record their own attributes on the child spans.
`enqueue_us` measures obtaining a queue slot, `queue_us` time to execution,
`execute_us` the job on the writer and `wait_commit_us` the remaining work
before commit. `commit_us` measures the SQLite commit call. `publish_us`
and `resume_us` separate reply delivery from Tokio rescheduling. Check
`slots_used`, `batch_jobs` and `batch_items` for queue and transaction size.
Several requests can report the same job or commit. Count shared time once.

`runner.wait_boot_slot` measures contention for a startup slot. On Create,
`inventory.get_or_create` looks up a Box by name and, for a new Box, allocates
locks and persists its `Configured` state. VM launch happens later.

Create and Start share `runner.boot_box`. Follow the slowest of `box.boot_assets`,
`box.container_rootfs` and `box.guest_rootfs`. They run concurrently.
Registry requests, layer verification and extraction, ext4 preparation
and QCOW2 creation have separate spans. Only the worker that builds a
shared disk records the build; other callers can see `container_disk.wait_build`.

`box.vmm_spawn` covers configuration, network and volume setup, binding
the ready socket and launching the shim. Within it, `vmm.launch_shim`
measures host launch through shim identity verification, including staging,
jail setup, the spawn journal, process creation and the configuration pipe.
The shim runs in another process. `guest.wait_ready` measures the
remaining wait for its guest's ready signal. `guest.connect` and
`guest.bootstrap` then show channel setup and initialization. Port publication
runs alongside guest initialization. After `box.persist_running`, the local
Runtime reads Box state under a read lock and checks the active shim against
its PID file (`runner.read_box_state`). `runner.journal.complete` saves the
result. For a failed Create, look for `runner.cleanup`. Boot spans use fixed
names and omit arguments and error text.

Run the self-contained tests from the repository root:

```sh
make cp-test CRATE=cp-runner CP_TEST_ARGS='--lib next::'
```

For just the four-operation TCP test, select
`--lib next::tests::api::api_mock_tcp_create_stop_start_destroy`.
The [mock API](src/next/tests/api.rs) registers the Runner and drives
Create, Stop, Start and Destroy through the dispatch client. It checks
inventory, capacity events and result confirmation after each operation.
Stop retains the disk; Start reuses the instance with a new run epoch.
Destroy leaves four acknowledged events and no allocated resources.

For the capacity cooldown test, select `--lib cooldown_reports_new_unattached_event`.
The test freezes Tokio time while SQLite records the second Create and again
while Stop releases capacity. This keeps both operations inside their respective
20 ms windows even on a busy host. The clock runs during the three-second wait
for the report. Keep the periodic interval at 300 seconds so a periodic report
cannot hide a missed cooldown report.

### Box operation sequence

Create sends `owner_version = 0` because the Box has no owner yet.
The first local binding uses version 1, including for cleanup after a
failed Create. Stop, Start and Destroy must match the binding and advance
`box_op_seq`. For example, a Stop after the initial Create uses owner
version 1, operation sequence number 2 and run epoch 1.

The [dispatch messages](../crates/contracts/src/dispatch.rs) keep their
protobuf tags. The v3 SQLite journal and the published `RouteRef` contract
store the same number as `box_version`. Keeping those names preserves
the journal format and the existing RPC field assignments.

Start, Stop and Destroy require a positive `run_epoch`. Stop and Destroy
accept values through `MAX_LUA`. Start accepts at most `MAX_LUA - 1` so
the next run fits. Invalid submissions return `Malformed` before duplicate
lookup. A valid retry of an accepted Start returns the original progress,
even after the epoch advances.

For a new Start, Runner compares the requested epoch with the stopped or
exited instance in the admission transaction. For example, if a Box with
`box_op_seq = 4` is stopped at run 2, a Start for sequence number 5 targeting
run 1 returns `VersionMismatch`. A Start targeting run 2 can still use
number 5 and launch run 3.

Before accepting a new Destroy, Runner compares the target epoch with the
local instance or, for residual cleanup, the operation that owns the
remaining resources.
After Stop and Start, a Destroy at `box_op_seq = 4` targeting run 1 returns
`VersionMismatch` if the same instance is running again at epoch 2.
The rejection leaves the journal, VM and capacity unchanged.

Runner reserves the native instance ID in the acceptance transaction.
On recovery it looks up that full ID before it starts a VM. A matching
name alone cannot authorize a start. Older unfinished Creates without an
ID remain pending for verification. Cloud Creates require the jailer;
disabling it in the runtime spec produces `INVALID_INPUT`.

### Startup image prewarm

After accepting registration, Runner reads `curated_image_refs` from the
API reply. An empty or missing list skips the job. Each boot starts at most
one pass, even if registration took several attempts. Recovery and readiness
proceed while it runs.

The job waits less than 45 seconds, using the random process ID to spread
registry traffic across hosts. It pulls images in order through the same
local Runtime cache that Create uses. Each reference gets one attempt and
a ten-minute timeout. Failures and timeouts log the zero-based list index
and leave the next image eligible. Shutdown cancels the task after workers
finish or their drain deadline expires.

For example, if the second image times out, Runner can still cache the
third. A Box can pull missing layers as usual. A concurrent tag refresh can
download the same layers, and unused images occupy space on the data disk.
See [API image configuration](../api/README.md#runner-prewarm-images).

### Synchronous execution

The [API](../api/README.md#synchronous-execution) sends one command at a time
on each dedicated execution connection over the existing private listener.
Only execution replies have a 24 MiB frame limit. The default request and
lifecycle reply limit stays 8 MiB.

[Admission](src/next/exec.rs) checks the Runner process, organisation, Box,
instance, owner version, `box_op_seq` and run epoch. An execution uses the
current binding and creates no lifecycle or capacity event. Runner tracks
active commands for automatic Stop without a per-host or per-Box command
count limit. Commands share a 512 MiB output budget; each reserves
`max_output_bytes * 8 + 256 KiB` until its Runtime call completes.

For example, Stop and Start may reuse the instance ID while advancing
`run_epoch` from 1 to 2. A request for run 1 fails even if its socket path
exists again. [Runtime](../../boxlite/src/litebox/runner_exec.rs) checks
the launch and connects under the lifecycle lock. It sends `ExecStream`
directly over that connection with the remaining start budget in
`sync_start_ms`. A broken connection cannot redial for the same command.

Runtime calls `on_exec_started` before submitting to the guest. Box and
Runtime counters count attempts at the start acknowledgement. Failed starts
increment the error counters. A nonzero exit or timeout after the guest
acknowledges a start leaves those counters unchanged. Runner reports error
categories to the API without forwarding raw guest or host error strings.
Exhausted guest execution slots return 503 `upstream_unavailable`. Runner
output and session budgets and general SDK resource limits return 429 `resource_exhausted`.
The Runner checks each stream against the requested limit. The protobuf
result, including `error_message`, and its encoded copy share the reserved
output memory. A result that exceeds this budget has an unknown outcome;
Runner never returns a partial diagnostic as a complete result.

Once Runner accepts responsibility, disconnecting the RPC only stops the
waiter. The [guest worker](../../guest/src/service/exec/sync.rs) owns
process creation, timeout and output cleanup. Manual Stop can interrupt a
command. Automatic Stop checks activity and, after recovery or an uncertain
exit, requires the guest to confirm that no command or launch is outstanding.
An unreachable guest can therefore delay automatic Stop.

The guest has 32 slots for synchronous commands. If the guest submits a
process creation and loses the reply before learning the PID, it cannot
confirm that the process exited. It holds that slot until VM shutdown.
One such loss can prevent automatic Stop. Restarting the Runner alone
does not release the slot.

### Execution sessions

The [command handler](src/next/exec.rs) admits both execution modes, pins the
same guest launch and waits for `Started`. Synchronous commands collect the
result directly. Asynchronous commands reserve space before launch, then
transfer the stream to the [session registry](src/next/sessions.rs) before
returning an ID. The launch slots become available again at handoff.

The registry keys each execution by organisation, Box, instance, run epoch
and guest execution ID. The main command and its ID share one reader.
The guest can list a command before the Runner receives `Started`. When
recovering an unfamiliar command from that list, the Runner waits for
concurrent launches in the same Box run to register their streams first.
The API can upgrade a reused execution connection on the existing mTLS
listener. Upgrade releases the RPC execution slot and keeps the connection
limit, certificate expiry and shutdown in force.

| Event | Runner behaviour |
| --- | --- |
| WebSocket disconnects | Keep draining the guest and preserve its single stdin writer for reconnection. |
| Reader falls behind | Close the slow socket. Reconnecting starts at the oldest retained byte of each stream. |
| Ordinary command stays detached | Check every 30 seconds. After five minutes send HUP, then TERM and KILL on later checks. Reconnect resets escalation before KILL. |
| Ordinary command reaches 24 hours | Send KILL even with a reader present. |
| Command exits | Release unused buffer reservations. Keep the exit and recent output for five minutes unless explicitly evicted. |
| Box run ends | Cancel its streams and discard its entries. A subsequent Start can reuse the main ID under a different epoch. |

Each asynchronous launch reserves 256 KiB for stdout, 256 KiB for stderr and
4 KiB for the entry. The shared reservation budget is 258 MiB (512 full
reservations). A short exit with no output keeps only its entry charge.
Exhaustion rejects a new reservation with 429 before launching the command.

An attached client and a live command started here prevent automatic Stop.
Disconnect allows five minutes to reconnect. Listing live executions leaves
the idle timer unchanged. After Runner restart, the first lookup consults the
pinned guest for surviving processes. Looking up a live ID reserves 4 KiB
and starts waiting for its exit, so a client can signal it and wait without
opening a WebSocket. The first attach reserves the two output buffers and
opens the guest reader. An unused stdin can still be opened.
Previously consumed stdin, output history and exit records cannot be restored.
The main command and rediscovered sessions are exempt from orphan and lifetime cleanup.

See [REST requests and frames](../api/README.md#asynchronous-execution-and-attach).

#### Local VM execution tests

On Apple Silicon with hardware virtualisation, access to `alpine:latest`
and a configured build environment, run from the repository root:

```sh
make guest PROFILE=debug
make runtime:debug
export BOXLITE_RUNTIME_DIR="$PWD/target/debug/runtime"
RUST_MIN_STACK=33554432 make cp-test CRATE=cp-runner CP_TEST_ARGS='--lib local_vm_sync_exec -- --ignored --nocapture'
```

The extra stack is for this debug test process. A manually staged runtime
also needs the host `mke2fs` and `debugfs` tools alongside the guest tools.

For the [cross-service example](../tests/examples/vm_exec.rs), start Docker
Compose and supply a private IPv4 address on the host. Replace `en0` with
the active interface. Use an unused local project directory and run
`cp-local-down` even if the example fails.

```sh
make cp-local-up CP_GROUP=autoscaler
python3 -B src/apps/local/with_endpoints.py make cp-run CRATE=cp-integration-tests \
  CP_RUN_ARGS="--example vm_exec -- $(ipconfig getifaddr en0)"
make cp-local-down
```

This group supplies PostgreSQL and Valkey through Envoy. The example uses
test identities and a local Runtime adapter. It sends a keyed HTTPS request
twice through the API and private mTLS Runner connection, then uses the Rust
REST SDK to check that `/runs` contains one line before and after restart.
It also checks asynchronous replay, competing main and ID readers, read-only
controls, reconnect, PTY resize, signal, kill and a live command surviving
a Runner restart with the same VM.
For the production Linux Runtime and cgroups, use [Runner on Linux KVM](#runner-on-linux-kvm).

### Nested KVM

On Linux x86_64, include `"nested-virtualization"` in the Runner's
`capabilities` to authorize nested KVM. Each Box must also request
`"advanced": {"nested_virtualization": true}` in its `runtime_spec`.
An ordinary Box on that Runner still has no guest `/dev/kvm`.
The host heartbeat field `nested_virtualization_enabled` grants no access.

Include `"nested-virtualization"` in `required_caps` for early rejection
with `CapabilityMissing` on an unauthorized Runner. Even if omitted, Runtime
rejects the nested Create (`CREATE_FAILED`) and Runner releases the reservation.
Runtime also checks persisted options against the current grants on Start.
After a Runner restart without the grant, Stop can still reconnect to a
running Box and preserve its disk. A subsequent Start fails until the grant
is restored. If recovery rejects a Create before its first launch, Runner
can release the reservation without a cgroup only when launch evidence
proves no process was spawned and the instance directory is gone.

The [host and guest kernel requirements](../../../docs/guides/nested-virtualization.md#supported-hosts)
apply on every nested boot. A failed hardware check fails the launch.
Nested Boxes support cold restarts from disk. Full memory checkpoints
cannot preserve nested CPU state.

### Write and retry rules

Runner commits an operation before calling Runtime. Create, Start, Stop
(including idle stops) and Destroy keep their original identity on replay.
The same reservation covers immediate rollback. Destroy also reserves a
cleanup intent. A failed Create or Start that still needs cleanup records
that intent with its result. A worker claims the intent as `IN_PROGRESS`
before attempting a retry, including during startup recovery.

The scheduler tries to claim every Box in a batch of distinct Creates
without waiting. If it succeeds, the writer checks history and accepts new
operations together. Otherwise it releases partial claims and rechecks
history after acquiring each Box individually. The writer drains queued work
until reaching 128 items or finding the queue empty. It preserves whole
submissions and publishes receipts and resource totals only after commit.
The local load test uses real SQLite and a simulated Guest. Run it alone:

```sh
JOURNAL_ROUNDS=3 make cp-test CRATE=cp-runner CP_TEST_ARGS="--lib next::tests::journal_load::dispatch_load -- --ignored --nocapture --test-threads=1"
JOURNAL_CONFIRM_ROUNDS=4 make cp-test CRATE=cp-runner CP_TEST_ARGS="--lib next::tests::journal_load::dispatch_load -- --ignored --nocapture --test-threads=1"
JOURNAL_EXTRA_ROUNDS=10 make cp-test CRATE=cp-runner CP_TEST_ARGS="--lib next::tests::journal_load::dispatch_load -- --ignored --nocapture --test-threads=1"
```

Native Runner requires a version 3 journal. A fresh volume starts at
`boot_seq = 1`. Opening an existing journal increments the counter durably
before registration. A missing journal on an initialized disk, an unsupported
schema or a different Runner ID stops startup. Preserve the journal for
inspection; Runner does not migrate it or reset the counter.

An interruption during first boot can leave `runner.disk` without a
complete journal. Keep the host out of service and preserve the volume.
Verify its identity and registration history before recovery. If this
was a new host that never registered or accepted work, provision a fresh
volume and identity. Otherwise keep it isolated for reconciliation.
Do not delete the marker to force initialization.

`operation.last_fail_status` stores the
failure code with the result. `cleanup_intent.last_fail_status` records a
failed cleanup attempt. A retry preserves the last failure until the same
row succeeds, then clears it in the business transaction. For example, a
successful cleanup clears the intent's failure and sets `DONE`; the failed
Start result remains available for replay.

Other writes use these replay rules:

| Write | Recovery |
| --- | --- |
| Result delivery and capacity reports | Retry from committed result bytes and events until the corresponding acknowledgment. |
| Image digest report | A running row with a missing digest schedules the next attempt. Only an acknowledged digest completes it. |
| Attempt closure, control versions, acknowledgments and exit observations | Each changes only local state in one transaction. The version, attempt, sequence or run identity guards repeats. |
| Registration and heartbeats | Retry with the same process UUID, startup counter and executable digest. A restart generates a fresh UUID and increments the counter. |
| Startup orphan sweep | Recompute protected IDs from the journal. Runtime skips registered instances; the next startup retries remaining orphans. |

### Delivery limits and reconnects

Each connection reserves one receipt per valid item before dispatch,
including duplicates. `rpc.pending_items` (default 4096) counts both
outstanding reservations and queued receipts. If the batch cannot fit,
`Submit` returns an error before dispatching any item. Poll for receipts
or split the batch and retry. A failed lookup or canceled task returns
unused slots.

Capacity events start at `acked_seq + 1`. Runner fits a contiguous prefix
within the frame, up to 16 events on a poll or 512 on a report. Polls
reserve space for receipts and results first. Two events with 5 MiB
hold IDs need separate reports with the default 8 MiB frame. A Create
whose event exceeds the single-report budget returns `Malformed`.

After a disconnect, a new connection starts with an empty queue. Query
`QueryOperationProgress` for a specific attempt. When heartbeats show
`pending_results`, page through `ListUnconfirmedResults` and confirm
each result after committing it. The [TCP reconnect test](src/next/tests/api.rs)
exercises both paths with one client and one VM launch.

### Testing client loss and recovery

Run the [failure scenarios](src/next/tests/api/scenarios.rs) from the repository root:

```sh
make cp-test CRATE=cp-runner CP_TEST_ARGS='--lib api::scenarios'
```

Each API client has its own loopback connection. To interrupt a Create,
hold the Box claim before admission or block the simulated VM after admission.
Before admission, `CloseAttempt` can persist a fence against a late submission.
After admission it returns `Accepted` and the original work continues.
Use a fresh client to query the journal; polling a new connection cannot
recover the previous connection's receipts.

Keep capacity and result confirmation separate. For example, after event 1
has been acknowledged, a client can disconnect before storing the result.
The next client must still find that result in `ListUnconfirmedResults`.
Conversely, `ConfirmResult` alone leaves the capacity event available for replay.

The [journal tests](src/next/tests/api/scenarios/journal.rs) reopen disposable
SQLite files with the same simulated VM evidence. The [report tests](src/next/tests/api/scenarios/reports.rs)
check the original producer, contiguous replay, snapshot boundaries and retry
timing. They use a controlled clock for retries and a real-time guard for
the SQLite worker. They do not exercise host power loss or API database
transactions. For real API storage, see the [lifecycle integration tests](../api/README.md#synchronous-lifecycle).

### Capacity recovery after Redis promotion

The [failover tests](src/next/tests/api/scenarios/failover.rs) model the
primary and replica positions behind the API. Promotion can lose a successful
write without changing the ledger epoch. For example, the replica contains
occupancy event 1 while only the primary received release event 2.

- If Runner learns the new ledger epoch before receiving the old acknowledgment,
  it retains event 2 for replay under the new epoch.
- If Runner already committed that acknowledgment, or receives it before
  learning the new epoch, its journal can be ahead of the promoted replica.
  Compare `acked_seq` with the ledger's `applied_through` for the same stream.
  When the ledger is behind, keep the host out of scheduling until the API
  reconciles the missing prefix. Retrying a launch cannot recover a deleted event.

`QueryOperationProgress` can still identify a finished operation after
`ConfirmResult` clears its result bytes. `ListInstances` pages can reflect
different points in time. They cannot by themselves establish a consistent
cutoff for applying capacity events.

### Recovering a launch

Create and Start record the run epoch with the reservation. After preparing
the jail, Runtime updates the instance's `box_state` row to `Spawning(epoch)`
before either child creation path. A failed update prevents the spawn.
The existing lifecycle writes record `Started(epoch)` with the PID and
start time, `NotSpawned(epoch)` on a preparation failure, or `Failed(epoch)`
if initialization fails after the spawn marker. A failed launch can leave
processes alive. A missing cgroup file cannot prove exit.

Recovery compares the full ID and epoch. An older completed epoch on an
inactive instance allows the pending launch to proceed. A matching completed
start followed by exit is recorded once, then exit reconciliation returns
compute capacity. A live shim alone, an absent launch history or a spawn
marker without a known outcome leaves the request pending. A failed Start
before spawn releases CPU and memory and preserves the user's disk.
After a spawn failure, Runner checks the matching epoch and requires an
empty `cgroup.procs` before releasing compute. A missing or unreadable file
keeps the allocation and the cleanup intent. When a first Create failed
before any child could start, Runner still verifies directory removal.

Runner still commits acceptance and completion separately. Its SQLite
journal uses WAL and `synchronous=FULL`. The additional update uses
Runtime's shared SQLite connection (WAL, `synchronous=NORMAL`), so concurrent
spawns serialize at this write. This covers process restarts; a host power
loss can roll back recent Runtime commits. Ordinary SDK starts skip the
journal update.

### Cleanup and supervision

A cleanup scan has to match the remaining allocation when it takes
ownership: a concurrent Destroy may already have released CPU and memory.
When only disk remains, the cleanup worker verifies process exit and asks
Runtime to remove the exact directory only if its database record is
absent. The startup sweep
leaves these targets to the worker. Failed Starts retain their disks.

The binary writes its logs to stdout. If an executor panics, the scheduler
checks that operation's journal entry and reconciles any unfinished work.
If the journal writer exits, `cp-runner` returns an error so the service
supervisor can restart it and reconcile unfinished operations.

These tests use temporary SQLite files, two TCP dispatch clients, a reporting
server and a Redis pipeline recorder. Child processes exercise journal
replay and SIGTERM while a create is blocked and a stop is waiting.
The mock API keeps the same ledger across registration, polling and background
reports so a replay cannot invalidate an independent acknowledgment. Tests
that exercise ledger changes set the new epoch explicitly.
On macOS, the local Runtime test exercises inventory,
deferred cleanup, exclusive locking and removal without booting a VM. The
process evidence in this test comes from temporary files.

`ListUnconfirmedResults` returns an `EncodedResultPage`. Its repeated
field 1 holds the original encoded `ExecutionResult` messages, including
fields unknown to this process. Call `into_typed()` to read the recognized
fields. Query and duplicate receipts carry the same bytes in
`OperationProgress.result` at tag 2. Rust callers use `decode_result()`
to read the recognized fields. Forward the original bytes for replay.

### Host integration

The binary targets Linux x86_64 with KVM. Supply a native-capable
`boxlite-shim` and matching guest in `BOXLITE_RUNTIME_DIR`, an absolute path
to the ELF guest kernel in `VMM_KERNEL`, and the Redis endpoint in
`RUNNER_REDIS_URL`. The host controls kernel selection. Runtime creates the
QCOW2 overlay and the native shim opens it through the VMM block backend.
Runner accounts for the reserved disk size, including while stopped.

#### Runner on Linux KVM

Use a Linux x86_64 host with read/write access to `/dev/kvm`, a working
jailer, host `e2fsprogs`, access to `alpine:latest` and writable cgroup v2.
Build [the native runtime](../ci/README.md#native-verification-without-a-private-publisher)
in a fresh checkout. Set `RUNNER_CGROUP_PARENT` to the absolute directory
Runtime uses for Box cgroups. For a non-root systemd user with delegation:

```sh
make cp-native-runtime
export RUNNER_CGROUP_PARENT="/sys/fs/cgroup/user.slice/user-$(id -u).slice/user@$(id -u).service/boxlite"
make cp-runner-kvm
```

For root, use `/sys/fs/cgroup/boxlite`. To reuse a prepared runtime, set
`BOXLITE_RUNTIME_DIR` and `VMM_KERNEL` to matching artifacts. The test
stages the shim, guest and guest tools alongside host `mke2fs` and `debugfs`
in a temporary directory. Installing the host tools on `PATH` alone does
not put them in Runtime's binary search path. Check this separately when
preparing a Runner image.

The mock API sends Create, exec, Stop, Start and Destroy over TCP. Runner uses
the real SQLite journal, LocalRuntime and native shim. The first guest saves
its Linux boot ID to disk. Stop retains a QCOW2 v3 disk. After Start the same
Box must read the saved ID and report a different current boot ID. Destroy
removes the instance directory and returns allocation to zero. All four
capacity changes and operation results must be confirmed. The
[exec checks](src/next/tests/api/exec.rs) cover stdin EOF, separate streams,
truncation, timeout and rejection of a stale run after restart. Redis stays
simulated. The dedicated command fails if the host test is skipped or missing.
It also captures OTLP from a sampled Create and checks parent IDs across
worker threads and startup ordering through journal completion.

For [nested KVM](#nested-kvm), run `make cp-runner-nested-kvm` with the same
artifacts, nested KVM enabled and a C compiler with static libc. This test
builds a local OCI image and needs no registry. It checks rejection without
permission and verifies that an ordinary guest lacks VMX, SVM and `/dev/kvm`.
An opted-in guest must execute `KVM_RUN` and boot a two-vCPU Linux child
both after Create and after Stop and Start.
The test also reopens the same journal and Runtime without the grant to
check Stop, denied restart and cleanup of an interrupted Create.

#### Launcher configuration

The launcher must verify the data volume is mounted and writable before
starting Runner. Pass a private JSON file matching `Config` in `src/main.rs`:

```sh
make cp-run CRATE=cp-runner CP_RUN_ARGS='--bin cp-runner -- /path/to/runner.json'
```

- Use a dedicated absolute `data_dir`. It contains `runner.disk` (the
  expected `disk_identity`), `runner.sqlite`, and the `runtime/` home.
  Never repoint an existing journal at a different home.
- Set `cgroup_parent` to Runtime's BoxLite cgroup v2 directory. Runner
  reads `<cgroup_parent>/<instance_id>/cgroup.procs` and checks the instance
  directory independently. Missing process evidence keeps capacity charged.
- Supply the Runner `image_digest` (`sha256:` followed by 64 lowercase hex
  digits), initial physical capacities, `host` metadata, `identity_proof`
  as a byte array, `capabilities`, `runner_id`, `environment`, and `listen`
  and `api` socket addresses. Both endpoints use private IPv4 addresses.
- Install the [per-VM RPC credentials](../deploy/README.md#native-dispatch)
  before starting Runner. The same identity authenticates the control-plane
  connection and the listener. Runner stops at local certificate expiry.
- The first registration uses the full GCE token provided by the boot
  program. Each retry requests a new token for
  `https://api.{environment}.internal/runner` directly from the metadata
  server. If retrieval fails, Runner backs off without resending a stale
  token. The process ID, boot counter and journal positions survive retries.
- Choose `queue` and independent `results` and `events` budgets, each with
  `items`, `bytes` and `age_seconds`. Hitting a budget pauses creates and
  starts. Confirming a result reclaims the operation input and result
  payloads while retaining its fingerprint and outcome. Capacity events
  remain until the API acknowledges a continuous prefix of the same stream
  in the current ledger. For example, after a switch to ledger 8, an
  acknowledgement for ledger 7 cannot delete events. Replayed events retain
  the producer UUID and carry the sending ledger's epoch.

The native binary shares Tokio workers between admission and execution.
With `TOKIO_WORKER_THREADS=32` the two stages share 32 workers and SQLite
keeps its own writer. Only the local load test creates separate worker pools
for comparison. The thread budget is independent of the limits below.

The following optional top-level JSON fields configure lifecycle concurrency
and timeouts. Omitted fields use these defaults:

| Field | Default | Meaning |
| --- | ---: | --- |
| `admission` | 8192 | Accepted, unfinished Create/Start operations combined |
| `starts` | 2048 | Concurrent Create/Start startup work |
| `processing` | 2048 | Concurrent Stop/Destroy execution and background cleanup |
| `wait_max_seconds` | 120 | Maximum pre-admission wait; Create/Start also respect the request deadline |
| `runtime_timeout_seconds` | 120 | Timeout for each lifecycle Runtime call |
| `drain_wait_seconds` | 60 | Shutdown wait for in-flight operations before cancellation |

Counts must be positive and fit Tokio's semaphore capacity. Pre-admission
waiter capacity is always `starts + processing`: 4096 with the defaults.
The sum must also fit the semaphore; there is no separate `waiters` field.
Timeouts are whole seconds from 0 through 4294967295; zero provides no
waiting budget rather than disabling the timeout.

Running Boxes do not consume startup slots. Stop/Destroy do not consume
`admission`. Accepted work waiting for an execution slot has no separate
slot timeout. `drain_wait_seconds` does not include subsequent cleanup.
Failed-Create cleanup performed directly by the startup path does not
consume `processing`.

The same fields are accepted in the deployment
[`native.profile`](../deploy/README.md#native-runner-inputs) and take effect
when Runner starts.

```mermaid
sequenceDiagram
    participant R as Runner
    participant M as GCE metadata
    participant A as API
    R->>A: Register with launch proof
    A-->>R: Reject expired proof
    R->>M: Request full proof for the same audience
    M-->>R: Return fresh proof
    R->>A: Register the same process and journal
```

### Native resource snapshots

Each `runner_id` belongs to one VM with a fixed CPU and memory configuration.
Replacing the VM requires a new Runner ID and migration of the old Runner's
Boxes. A process restart on the same VM keeps the Runner ID. The data disk
can grow in place.

The Linux sampler reads CPU and memory counters every second. The first CPU
reading establishes a baseline. Samples retain the committed event position
and the total CPU and memory of pending launches at collection time. An
accepted Create contributes its reservation and a Start contributes the
instance specification until completion. This can briefly overestimate load.

Every 15 seconds Runner refreshes host capacity, filesystem usage, pressure
and cgroup overhead, then publishes a full snapshot and idle deadline changes
in one pipeline. An expanded volume contributes capacity after its filesystem
grows. A missing reading cannot extend the previous sample's 60-second lifetime.

The native Runner opens one `cp-valkey` connection to `RUNNER_REDIS_URL`
at startup. It uses the shared client's two connection retries, one-second
permit timeout and two-second connection and response timeouts. The initial
connection has a two-second total budget. Runner also limits the entire
send to five seconds.

Runner raises its own pipeline limit to 259 commands. The first publication
can clear the idle index (`DEL`), apply up to 256 `ZADD` or `ZREM` changes,
write the snapshot (`HSET`) and clear a stale draining reason (`HDEL`).
These writes are ordered but not atomic. If any reply fails or the outcome
is unknown, Runner keeps pending changes for the next heartbeat. It rebuilds
the batch from current state, so a newer deadline can replace an older one.

Consumers check process identity, sample time, sequence and ledger progress
before using a snapshot. A retirement confirmation also requires an applied
control revision newer than the drain request and separate inventory checks.

For upgrades, wait for the old process to exit before launching its replacement.
Registration acquires the Runtime home lock before announcing the new
process. `RuntimeBuilder::build_with_deferred_sweep` returns a one-use
cleanup handle. Recovery reconciles accepted operations and outstanding
cleanup, then protects all bound instances outside `CLEANING`. With a
nonempty protection list the shared shim cache and global socket sweep
are skipped. A journal gap or allocation mismatch leaves starts disabled:
inspect `service_health`, `ListInstances` and `ListUnconfirmedResults`
before attempting repair. On SIGTERM the process drains accepted work;
an unfinished operation remains in the journal for the next process.

## Prototype

Run `make cp-runner` at the repository root. The example creates an isolated
temporary SQLite database and binds ephemeral loopback ports. Its API stand-in
submits A and B in one batch. The simulated runtime starts A and fails B after
300 ms. The test executes a command against A, stops it twice and restarts
the Runner with the same journal. It verifies byte-for-byte result replay and
the contiguous capacity stream before deleting the temporary directory.

Expected output includes `A ACK STARTED, B ACK FAILED` and
`capacity confirmed 4/4, stopped disk retained`. Use `make cp-test CRATE=cp-runner`
for rollback, expiry, conflicting attempts, control versions and disconnects.

## Integration

Call `Runner::open` with a file path and the assigned identity, epochs and control
revision in `Settings`. Every writing connection verifies WAL and FULL before
accepting a request. Set `report_to` to the API capacity receiver for autonomous
retry. A stale or future acknowledgement cannot discard the local event prefix.
Stop the returned RPC server before awaiting `Runner::shutdown`.

The sample runtime echoes execution payloads and injects a launch failure for
the byte string `fail`. It runs no tenant commands. SQLite records accepted
work before launching. A crash after acceptance can leave a pending attempt.
The caller must reconcile that attempt with runtime inventory before proceeding.
The journal does not infer success from acceptance or replay a side effect.

## Local inventory

`Connection::list_inventory(None, 128)` starts a scan. Continue with each
`next_cursor` until it is absent, including after a short or empty page.
Each page scans at most 512 attempts plus a lookahead row. The initial
event position excludes later admissions. Attempt state is read at page time.
Only accepted work pending verification (`ACK`), active instances (`STARTED`)
and stopped instances retaining disk (`STOPPED`) appear. A stopped entry
carries the original reservation. Its CPU and memory are no longer allocated.

Result expiry does not remove inventory. A restarted Runner returns its
current host epoch on the page and the original epoch in each reservation.
A rejected or interrupted scan must be restarted and reconciled before cleanup.
Never infer deletion from absence alone. Run `make cp-test CRATE=cp-runner`
for coverage of stale cursors, restarts, disk retention and privacy.

## Runner client integration

Run these commands from the repository root with Docker Compose available.
Use the same run directory throughout. Run the cleanup command even if a
test fails.

```sh
make cp-local-up CP_GROUP=runner && make cp-integration CP_GROUP=runner
make cp-local-down CP_GROUP=runner
```

The harness supplies the isolated Envoy endpoint to
`tests/clients.rs`. The test starts a simulated Box through tarpc and SQLite,
writes and reads the Runner snapshot and auto-stop deadline, and verifies
that the API's ledger was untouched. It also round-trips an artifact through
a local GCS protocol server. The compatibility field `pending_exec_events` stays zero.
The test needs no cloud credentials.

Run `make cp-telemetry` to verify per-item trace propagation. The Runner
measures SQLite admission, runtime startup through terminal persistence,
and result replay separately. Duplicate admissions do not start a new runtime.

## Heartbeats and idle deadlines

Create one `heartbeat::Heartbeat` per registered Runner process. Register
each verified local run with `start`, then call `activity` with the latest
session state before admitting exec or attach. A refused activity must
not reach the runtime. Set `policy` to `None` to disable auto-stop.
Use `retire` on stop, deletion, migration out or loss of verified ownership.

Call `flush` with the latest RunnerSnapshot on each heartbeat. Only a new
physical sample advances `snapshot_seq`. A failed or unconfirmed write
leaves the latest change per Box and run epoch pending. Recheck registration
after rejection and use a higher heartbeat sequence on retry. After restart
or index loss, reconcile local ownership, last activity and sessions, then
call `rebuild` before publishing. Skip uncertain runs until verified.

The module keeps activity in process memory. `try_stop` checks the local
deadline, identity, policy and session guards together and enters stopping
once. The caller owns the runtime stop and recovery if it fails. The tests
cover local exclusion and real Valkey writes through Envoy. They use a
synthetic registration and physical sample. They do not run a background
API index scanner, an automatic heartbeat timer or a native runtime stop.
