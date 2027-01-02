# Control-plane HTTP API

## TL;DR

`Boxes` waits for the typed Runner result, capacity evidence and PostgreSQL commit before returning a running Box.

## Synchronous lifecycle

Run from the repository root with Docker and Compose.

```sh
make cp-local-check CP_GROUP=api  # API integration tests
make cp-local-check               # Both Valkey and Redis through Envoy
```

The [lifecycle tests](../tests/tests/box_lifecycle.rs) run the REST SDK,
HTTP service, typed TCP sessions, real Runner and its SQLite journal.
The harness uses an [in-memory runtime and fixed host samples](../tests/tests/support/runner.rs)
and [test identities, Runner inventory and loopback Commerce](../tests/tests/support/mod.rs).
To verify the same HTTP operations against a native VM and its QCOW2 disk,
run the separate [HTTP lifecycle on Linux KVM](../tests/README.md#http-lifecycle-on-linux-kvm).

| Request | Success | Effect |
| --- | --- | --- |
| `POST /v1/boxes` | 201 | Place, launch and persist an image-based Box |
| `GET /v1/boxes/{id-or-name}` | 200 | Read the current committed state in the caller's organisation |
| `POST /v1/boxes/{id}/exec` | 200 or 201 | [Wait for a result](#synchronous-execution) with `"sync":true` or [start a session](#asynchronous-execution-and-attach) by default |
| `GET /v1/boxes/{id}/attach` | 101 | Attach to the Box's main command over WebSocket |
| `POST /v1/boxes/{id}/stop` | 200 | Release CPU and memory and retain the disk |
| `POST /v1/boxes/{id}/start` | 200 | Reuse the instance and advance its run epoch |
| `DELETE /v1/boxes/{id}` | 204 | Destroy the instance. A running Box requires `?force=true` |

Send a bearer token on every request. This example shows the default
resource values for Create.

```json
{"image":"alpine","cpus":1,"memory_mib":1024,"disk_size_gb":10}
```

CPU accepts multiples of 0.001 in the range 0.125 to 255.
The [image mapper](src/app/spec.rs) rejects host paths, mounts, secrets,
guest privilege and unsupported network options.

[Commerce admission](COMMERCE.md#admission)
checks the effective per-Box limits and organisation grant.

For keyed writes, reuse the same UUID in `Idempotency-Key` and the same
payload on retry. A successful Create replays the original 201 and body
even after Stop or Delete. Distinct unkeyed calls create separate Boxes.

| Response | Meaning |
| --- | --- |
| 403 `insufficient_balance` | A negative billing state prevents new compute. Stop and Delete remain available |
| 409 `idempotency_request_mismatch` | Same operation key, different parameters |
| 409 `idempotency_in_progress` | The first request is still in progress |
| 409 `stale_box_op_seq` | Another request claimed the target sequence number. The same key replays this terminal conflict |
| 422 `idempotency_outcome_unknown` | A write or a dispatched result is unconfirmed. Keep the key while recovery checks the original operation |
| 429 `resource_exhausted` | The Box exceeds its effective specification or consumes more than the available organisation grant |
| 429 `queue_full` | No candidate accepted the request and the organisation's queue grant for this slice is full |
| 502 `runner_operation_failed` | The Runner reported failure. Replaying that key returns the failure even if cleanup later succeeds |
| 503 `scheduler_unavailable` | The API could not reach a scheduling dependency or finish an unbound lifecycle change |
| 503 `commerce_unavailable` | The API could not verify a new grant |
| 503 `no_capacity` | Waiting is unavailable, its budget ran out, or the Runner durably closed the attempt |
| 503 `startup_failed` | Launch failed. Actual RELEASE events determine the refund |

On a cache miss, Start, Stop and Delete [read the committed reply and
current owner](src/store/lifecycle.rs) in one PostgreSQL statement. A
matching reply wins even after deletion. Reusing the key for another
Box still returns 409.

### Box operation sequence

`box_op_seq` orders lifecycle operations on one Box. Create starts at 1,
Stop advances to 2 and Start advances to 3. Exec checks the current number
without advancing it. `owner_version` identifies the ownership binding;
`run_epoch` identifies the run. Neither counts lifecycle operations.

The [API](src/app/boxes.rs) sets `op.box_op_seq` to the number it wants to
commit. PostgreSQL stores the claim as `target_box_op_seq` and the committed
number as `box_op_seq`. The [update](src/store/lifecycle/change.sql)
requires the current number to be exactly one less than the target.
Cancelling a pending claim frees its number for another operation.

Drain API processes using the old column names before applying
[0007_box_op_seq.sql](../migrations/0007_box_op_seq.sql). The migration
renames both columns in place. Start the matching API before resuming
traffic. Clients matching `stale_box_version` must switch to
`stale_box_op_seq`; the HTTP status stays 409. Redis operation records
accept `version` on read, and old route entries refill on a cache miss.

For a new change, the API registers the operation before writing its target
sequence number to PostgreSQL. If acquiring a connection fails, the API records
`scheduler_unavailable` immediately. [Other APIs replay the rejection](../tests/tests/box_lifecycle/intent.rs)
after the pool recovers, so use a new key to retry a confirmed rejection.

If the terminal save is unconfirmed, the caller gets 422. If only the
initial record remains, a peer fences any late intent at the deadline
before recording `scheduler_unavailable`. Once SQL has been sent, a
missing reply alone cannot prove that the write failed.

When a Stop claim is visible to the creation INSERT, the launch result
determines both replies. Stop or Delete overlapping an unfinished Create
has no guaranteed order or outcome; wait for Create to finish when ordering matters.

| Runner outcome | Create | Waiting Stop |
| --- | --- | --- |
| Started, then stopped | 409 `stale_box_op_seq` | 200 with the stopped Box |
| Startup failed | 503 `startup_failed` | 404 and release the pending claim |

If the Create reply expires before the [waiting operation resumes](../tests/tests/box_lifecycle/intent.rs),
the API checks PostgreSQL for a failed launch of that same Box and Create.
A missing owner alone cannot settle the waiting operation.

### Box names

Omit `name` on `POST /v1/boxes` to get a name like `cozy-otter-k72mp4x`.
The native API also generates a name for JSON `null`. It preserves valid
explicit names and rejects an empty string with `400 invalid_argument`.

The [generator](src/app/spec/name.rs) encodes the Box ID across the two
words and seven suffix characters. Distinct IDs generate distinct names
without a lookup.

Create saves the name with its response, so a retry with the same
idempotency key and payload returns the original name. Keep the payload
identical, including whether `name` was present.

An explicit name can match another Box's name. If the name matches multiple
Boxes in your organisation and region, GET and command dispatch return
`409 invalid_state`. Use `box_id` to select the intended Box.

### When Create becomes final

The [batch writer](src/backend/lifecycle/writer.rs) sends one SQL command
per normal batch: `INSERT ... RETURNING`. PostgreSQL commits the whole
statement in an implicit transaction. The API waits for the complete reply
before using the returned rows. A disconnect or client timeout during the
write requires primary verification, even if all rows arrived. Only a
confirmed constraint failure lets the writer retry the batch row by row.

Create takes no advisory lock. [Early Stop/Delete claims and cancellations](src/store/lifecycle.rs)
still share their per-Box transaction lock, but it does not order them against Create.

The INSERT records whether its SQL snapshot sees a Stop or forced Delete
holding sequence number 2. A cancellation visible to that snapshot releases the claim.
Later changes leave the stored creation decision intact, even while its client waits
for a reply. For example, Stop after a successful Create commit preserves the original
201. Use GET for the current state.

The typed queue keeps the optional name alongside the serialized full creation proof,
without a separate full JSON response copy. The non-typed persistence interface retains
its full response because it returns that body to callers.

For a confirmed new success, the API proceeds directly to quota settlement
and reply storage in Redis. Conflicts, duplicate candidates and ambiguous
commits still require [primary evidence](src/store/lifecycle/creation.rs).

`ON CONFLICT DO NOTHING` handles both Box ID and operation-key conflicts.
Concurrent identical Creates recover the same proof. A Box ID collision with
another operation also requires recovery; absent matching proof, it returns 422
instead of the 503 produced by a rejected INSERT. No existing row is overwritten.

This retains the [fresh-insert design's](https://github.com/boxlite-ai/boxlite/issues/4113)
durable decision and targeted readback. Unordered operations during unfinished Create
do not require its proposed shared lock.

Apply [0006_creation_outcome.sql](../migrations/0006_creation_outcome.sql)
before starting the API. Rows with a null decision retain intent-based recovery.

### Trace a Create request

Native Create returns `x-trace-id` even on rejection. Find the same ID in
the [request audit](AUDIT.md). For sampled requests, filter `cp-api` and
`cp-runner` spans by `TraceId` in `otel.otel_traces`. A single valid W3C
version 00 `traceparent` supplies the trace ID and sampling bit. A missing,
malformed or repeated header starts a fresh trace with 100% sampling.

`api.create` covers HTTP admission through response preparation. Compare
its four direct children on a successful dispatch:

| Span | Time included |
| --- | --- |
| `api.authenticate` | Check this replica's credential cache, then Valkey, then PostgreSQL on a miss |
| `api.schedule` | Select a Runner, check quota, wait for capacity and save the reservation |
| `api.runner_rpc` | Submit through the shared session and poll for the result, including [Runner admission and execution](../runner/README.md#reading-a-create-trace) |
| `api.commit_result` | Reconcile capacity, commit the creation in PostgreSQL and save the reply in Redis |

If a stage is slow, inspect its children. Their durations are already
included in the parent, including Runner time under `api.runner_rpc`.

| Parent | Child | Time included |
| --- | --- | --- |
| `api.schedule` | `api.select_candidates` | Read the scheduler's local view and rank eligible Runners |
| | `api.quota` | Check quota and persist the operation or resolve a replay in Redis |
| | `api.bind_runner` | Reserve Runner capacity, validate the lease and save dispatch state in Redis |
| | `api.replica_refresh` | Wait for the local Runner view to refresh before a second selection pass |
| | `api.queue_wait` | Wait for a view change or the next queue check |
| `api.quota` | `api.box_limits` | Read the organisation's per-Box limits, including any PostgreSQL fallback |
| | `api.entitlement` | Resolve plan limits, including cache contention and Commerce calls |
| | `api.check_balance` | Check the local balance view, waiting for its first snapshot if necessary |
| | `api.quota_transition` | Attempt one operation and quota update in Redis, including replay detection |
| | `api.quota_allocate` | Check exhaustion, redistribute grants or wait for a [shared round](COMMERCE.md#changing-the-grant) |
| | `api.quota_repair` | Repair a slice when the operation script reports inconsistent receipts |
| `api.bind_runner` | `api.capacity_bind` | Check capacity, reserve resources and return the route on a fresh Create |
| | `api.capacity_notify` | Queue a Runner ID, including synchronous publication if the queue is full or closed |
| | `api.read_host` | Read registration, heartbeat and ledger on reservation replay or when the returned lease cannot cover dispatch |
| | `api.renew_route` | Extend the lease when the read finds a newer heartbeat |
| | `api.save_dispatched` | Persist dispatch authorisation in Redis |
| `api.commit_result` | `api.sync_capacity` | Apply capacity events and wait for Redis to confirm them, including poll delays |
| | `api.pg_write` | Wait for the batched PostgreSQL writer, including queue time |
| | `api.pg_recheck` | Read the stored result after a failed launch, conflict or uncertain commit. [Confirmed new successes](#when-create-becomes-final) skip this read |
| | `api.save_reply` | Save the reply and settle quota in Redis |

Only executed steps appear. Group repeated spans by `ParentSpanId`: two
`api.quota_transition` spans around `api.quota_allocate` show a retry
within one quota check. Another candidate gets a separate `api.quota`.
Replays can skip dispatch entirely. `api.capacity_notify` ends at enqueue
on the normal path. Background publication failures appear in API logs.

For a short local session without ClickHouse, start the loopback receiver
from the repository root with a new file name:

```sh
make cp-run CRATE=cp-common CP_RUN_ARGS='--example trace_file -- target/create.jsonl'
```

Point the API's `OTEL_EXPORTER_OTLP_ENDPOINT` and Runner's `CP_OTLP_URL`
at `http://127.0.0.1:4318` in the same network namespace. This receiver
discards logs, audits and metrics. Use it only with isolated services.
To sample one Create, add the printed header to the request:

```sh
id=$(openssl rand -hex 16)
printf 'traceparent: 00-%s-%s-01\n' "$id" "$(openssl rand -hex 8)"
```

After the exporters flush, list the API timings in milliseconds:

```sh
jq -sr --arg id "$id" 'map(select(.traceId == $id and .service == "cp-api"))
  | sort_by(.startTimeUnixNano)[] | [.name, .durationMs] | @tsv' target/create.jsonl
```

If the RPC dominates, repeat with `cp-runner` to inspect startup.
Stop the receiver with Ctrl-C. The file has no rotation.

### Synchronous execution

Apply [the Box name migration](../migrations/0005_box_names.sql) before
serving traffic. `GET /v1/config` is public and advertises `sync_exec_enabled`
and `exec_user_enabled` to SDKs. The API sends each command directly to
the [assigned Runner](../runner/README.md#synchronous-execution).

For a running Alpine Box, set `API` to the HTTPS origin, `KEY` to an API key
with `write:boxes` and `BOX` to its ID:

```sh
curl -sS "$API/v1/boxes/$BOX/exec" \
  -H "Authorization: Bearer $KEY" -H 'Content-Type: application/json' \
  -d '{"command":"pwd","working_dir":"/tmp","sync":true}'
```

```json
{"exit_code":0,"stdout":"/tmp\n","stderr":"","stdout_truncated":false,"stderr_truncated":false}
```

Box GET and exec accept an optional `/api` before `/v1` and `default` or
an authorised organisation UUID before `/boxes`. Exact IDs take precedence
over names. For GET or command dispatch, a name like `build.test` must
identify exactly one Box. GET reports the actual `auto_stop` in seconds,
including zero.

For an ordinary member's API key, an unkeyed exec by exact ID can use
[shared access records](src/store/lifecycle/lookup.rs). With warm local
hints, the API sends one read-only Valkey pipeline: `GET` the credential
and `HMGET` the Box route, Runner registration and ledger. Each API keeps
up to 16,384 organisation hints and 16,384 Runner hints in its environment
and region. They only select keys to read. The returned organisation,
region, Box and Runner must agree before dispatch.

On a credential or Box miss, one primary query checks the key, membership,
permissions and assignment together. A cold API can also read a shared
credential first, then the route, then the Runner. A missing or short lease
requires a full Runner lookup including the heartbeat. The lease must cover
the remaining acceptance window. If the API cannot confirm the Runner, it
returns 503. Concurrent requests on one API can share a matching lookup;
each command keeps its own deadline and submission.

If both records are missing and the API has no organisation hint, it can
only fill the credential on the first request. It learns the route key too
late to compare generations safely. The next request reads that generation
before querying the primary and can fill the route.

Names, cross-organisation requests and requests with an
`Idempotency-Key` use the primary. System administrators can select another
active organisation. GET can reuse the credential but reads the full Box
response from the primary. A stopped Box requires `auto_resume`; otherwise
exec returns 409. After Start, the API rechecks access, the original Box and
the new run on the primary.

The [route](src/store/lifecycle/route.rs) is valid for at most ten seconds
from the primary read. Only a running Box with no pending transition or
deletion and a committed allocation for that run qualifies. The API still
checks the organisation's balance. Exec consumes no additional Box grant.
Only a confirmed new Create can warm an empty route generation. The ten
seconds start before the write enters the batch queue. A delayed fill
cannot overwrite a generation left by a later change.
Lifecycle changes invalidate it asynchronously after intent, cancellation,
completion and state correction. A late fill must match the generation
observed before the primary read.

Between a Stop or Delete intent committing and the Runner accepting it,
an exec can still succeed if invalidation has not reached Valkey. The
Runner blocks new commands when it accepts the change and checks the
instance, owner, `box_op_seq` and run epoch on each command. The API never
resubmits a command to repair a stale route.

The Runner must accept the command within five seconds of the API receiving
the headers. Reading the body, authorising the caller and waking the Box
share that time. A slow wake can start the Box without running the command.
The command timeout starts at the Runner. From receipt of the headers, the
RPC deadline is the command timeout plus 15 seconds. The HTTP write deadline
allows another 10 seconds.

Each API process has a [dedicated exec pool](src/app/boxes/exec.rs). Its
[RPC connection limit](../crates/rpc/src/lib.rs) defaults to 2,500 across
all Runners, counting connections being opened, in use and idle. Lifecycle
sessions have a separate budget. Each connection carries one command at a
time so an interrupted reply only closes that command's connection.

The API reuses up to four idle connections per Runner route for up to
120 seconds. When the pool is full, a new route can replace an idle
connection. The API still limits execution to 256 concurrent requests
and reserves output space from a 512 MiB budget.

| Input | Behaviour |
| --- | --- |
| `command`, `args`, `env` | Run the executable directly with stdin closed. Supply `sh` and `["-c", "..."]` for shell syntax. A `null` argument or environment value becomes an empty string. |
| `working_dir`, `user` | Empty strings inherit the Box defaults. An unknown user or group returns 400. |
| `env.BOXLITE_EXECUTOR` | Ignored for dispatch. Even an invalid selector runs in this Box's container. Its original value still affects the request fingerprint. |
| `timeout_seconds` | 0.1–300 seconds, default 30. A command timeout returns 408. Side effects may have occurred. |
| `max_output_bytes` | 1,024–10,485,760 bytes per stream, default 1,048,576. Check each truncation flag. |
| Omitted, `null` or false `sync` | [Start an asynchronous command](#asynchronous-execution-and-attach) and return 201 with its execution ID. |
| `tty:true` or non-null `stdin` (including `""`) | 400 `invalid_argument` on a synchronous command. Optional fields set to `null` use their defaults. |

HTTP 200 includes nonzero exits, signals (negative numbers) and shell-style
126/127 results. The API sends one JSON object, which can span HTTP chunks.
The optional `error_message` is part of the result and shares its memory
budget. The API streams it in chunks like stdout and stderr.
A partial reply, 502 or 504 can leave the outcome unknown. Never automatically
repeat a command after losing the response.

Command validation and Runner errors return `error`, `message` and `code`.
Field type errors identify the field and expected type without quoting
arguments or environment values. An empty environment name or a name
containing `=` retains the guest's 500 `internal` spawn error. The API
rejects it before dispatch. A NUL in a name or value returns 400.
API errors also include `path`, `statusCode`
and a UTC `timestamp`. A pending transition returns 409 `invalid_state` with
the resolved `boxId`. A failed creation or wake adds `recoverable` when the
failure is known. Use `code` to distinguish failures; the API withholds
internal paths, credentials and raw guest errors.
An instance lookup deadline returns 504 `timeout`; a command timeout returns
408 `timeout`. A connection failure returns 502 `upstream_unavailable`.
Only 503 responses for `upstream_unavailable`, `engine_unavailable`,
`database_error` and `idempotency_storage_unavailable` include `Retry-After: 5`.
This header describes the outage and cannot establish whether the command ran.

For replay, send a UUID in `Idempotency-Key` **on the first request**.
The [replay store](src/store/replay.lua) retains the original target and
fingerprint for 24 hours from registration. Reuse the same caller,
organisation, path identifier, query and JSON. A changed input returns
409. Each retry must pass authentication, write permission and balance
checks again.

For a stored 200 or 201 response the API returns the original bytes without waking
a Box or running the command again. This works during and after deletion,
even if several Boxes share the name or another Box has taken it. If the
API rejected an earlier attempt before dispatch and marked it `retryable`,
the path must still resolve to the original Box to run the command.

For a 200 reply, replay requires a complete result up to 783,360 encoded JSON bytes.
Larger results still reach the first caller if they fit the
Runner's output budget and RPC frame limit. An expired heartbeat cannot
transfer execution rights. An unknown result returns 422, or 503 for a
platform failure or corrupt record. For example, after a 501 the same key
and input return 503 `idempotency_outcome_unknown` without `Retry-After`
or a second dispatch. A lost or expired record ends this protection.

Set `maxmemory-policy` to `noeviction` on all replay storage nodes.
On each keyed request the existing claim script checks `INFO memory` on
the primary serving that key. This adds work on that node without another
network round trip. If the policy differs or cannot be read, the API
returns 503 `idempotency_storage_unavailable` before wake or dispatch.
Unkeyed requests skip replay storage. The check cannot recover records
lost during failover or a policy change.

[Memorystore for Valkey](https://docs.cloud.google.com/memorystore/docs/valkey/supported-instance-configurations)
defaults to `volatile-lru`. The [instance definition](../infra/valkey/__main__.py)
leaves this setting to the service. With that default, keyed exec requests
return 503. A policy change on a shared instance affects every writer.

The [request audit](AUDIT.md) includes the execution stage, elapsed time,
output byte count, response write result and any error code.
A valid `traceparent` supplies the trace ID for
the audit and follows a wake and execution to the Runner. The operation ID
for a keyed request is a digest. The audit excludes the key, command, arguments,
environment, output and diagnostic text.

See the [cross-service tests](../tests/tests/box_lifecycle/exec.rs) and
[real VM commands](../runner/README.md#local-vm-execution-tests).

### Asynchronous execution and attach

Start `cat` in a running Box. Both execution modes share the API key check,
Box lookup, optional wake and Runner launch. Use a bearer API key with
`write:boxes` for launch, attach (including read-only attach) and controls.

```sh
curl -sS "$API/v1/boxes/$BOX/exec" \
  -H "Authorization: Bearer $KEY" -H 'Content-Type: application/json' \
  -d '{"command":"cat","sync":false}'
```

HTTP 201 means the guest acknowledged a start and the Runner registered the
session. Save the returned `execution_id`. Omitting `sync` or sending `null`
selects the same mode. Set `tty:true` on exec for a terminal, or on Create
for a terminal on the main command.

| Request under `/v1/boxes/{id}` | Result |
| --- | --- |
| `GET /executions` | Live guest sessions, oldest first. Polling leaves the idle timer unchanged. A stopped Box returns `{"executions":[]}`. |
| `GET /executions/{exec_id}` | `running` or `completed` with `exit_code` for a retained exit |
| `GET /attach` | WebSocket for the main command. The 101 reply includes `X-BoxLite-Execution-Id`. |
| `GET /executions/{exec_id}/attach` | WebSocket for a specific session, including a retained exit |
| `POST /executions/{exec_id}/signal` | Send e.g. `{"signal":15}`. Allowed signals: 1, 2, 3, 6, 10, 12, 15, 28. |
| `POST /executions/{exec_id}/resize` | Change the terminal size, e.g. `{"rows":38,"cols":127}`. |
| `DELETE /executions/{exec_id}` | Send SIGKILL and evict the session. An existing reader can still receive the exit. |

The three HTTP controls return 204. Each accepts an optional `Idempotency-Key`
under the same replay policy as exec. Replaying 201 returns the original
ID even after the command, its output or the Box is gone.
If you need the exit code from `DELETE`, connect before sending the request.
After eviction, new status and attach requests for that command return 404.

Open a WebSocket with the same bearer header. A second reader gets 409
before upgrade, even when one client uses the main route and the other uses
its ID. Upgrade refusals repeat the JSON `code` in `X-BoxLite-Error-Code`.

For `cat`, send `hello\n` as binary. Read the channel byte (`01` for stdout,
`02` for stderr) followed by the output. Send `{"type":"stdin_eof"}` as
text to finish. Expect `{"type":"exit","exit_code":0}` and a normal close.
See the [v1 protocol](../../../openapi/box.openapi.yaml) for signal and resize frames.

Use `?stdin=0` or `?stdin=false` for a read-only socket. It rejects each
kind of control once and closes with 1008 on binary input. Disconnecting
leaves stdin open. Reconnect to the same ID; the [Runner](../runner/README.md#execution-sessions)
can repeat recent output and discard older bytes.

Positive `timeout_seconds` sets an asynchronous command timeout. An absent
or non-positive value leaves it unset. Send input over the WebSocket.
The `stdin` string supplies no initial input and `max_output_bytes` only
limits synchronous results.

Warm exact-ID requests use the same credential and route pipeline as
synchronous exec. After upgrade the API relays bytes on the accepted
Runner connection. Frames require no PostgreSQL or Valkey requests.

### Recover a guest exit or a failed Start or Stop

When the guest shuts down on its own, Runner releases CPU and memory against
the launch. GET reads the last committed state and can lag this report.

1. The [ledger](src/store/events.lua) records the release and its pending
   check in the same host slot. The capacity acknowledgement can advance
   immediately. A peer discovers unfinished checks during replica refresh.
2. The [API](src/app/observation.rs) asks the original Runner for one Box.
   It checks the journal, instance, run, last accepted attempt and resource
   balance. An empty page, a conflicting run or pending cleanup leaves the
   check open.
3. A [conditional update](src/store/lifecycle/observation.rs) marks that run
   stopped and preserves the disk and original reply. A late observation
   cannot overwrite a newer command. Only Start advances the run epoch.

| Request | Recovery |
| --- | --- |
| New Start while the primary still says running | Check one inventory entry on the original Runner against the launch and allocation. A confirmed live run returns 200 without rewriting the lifecycle row. A confirmed exit and release let Start launch the next run. |
| [Stop](src/store/terminal.lua) during verification | Accept a prior release only for the same owner, launch and run. |
| Forced Delete | Wait for disk release even if compute was already returned. |
| Start or Stop fails with an uncertain instance state | Preserve the 502 for replay. Another API can resume the pending check after result confirmation. The Box keeps its quota until deletion succeeds. |

An unreported exit or conflicting evidence returns `503 scheduler_unavailable`
before dispatch. Retry with the same idempotency key after the reports agree.
A concurrent operation can still return 409.

For a live Box the API reads replay and ownership together. It releases the
connection for one `ListInstances` call with a Box cursor and a limit of one.
The second read verifies the owner, `box_op_seq` and last attempt together.

Replays, ordinary Create and Stop, and Start of a stopped Box skip this
check. Only Create checks spare capacity.

### Recover a failed forced Delete

If Delete Y fails at `box_op_seq = 2`, PostgreSQL retains the failure and marks the
Box for deletion. The pending Box blocks retirement.

Before confirming Y, the [API](src/app/cleanup.rs) records Destroy Z at
`box_op_seq = 3`. Every retry targets the original creation, owner, Runner,
instance and run.

| Runner observation | API check | PostgreSQL outcome |
| --- | --- | --- |
| Z succeeds | Match the result, release and absence of the target | Store Z's result and set `DESTROYED` |
| Local cleanup finishes first and Z returns `VersionMismatch` | Close Z as unaccepted, verify [Y's full release](src/store/deletion.lua) on the same journal and check the inventory | Store an API verification record for Z and set `DESTROYED` |
| Evidence is incomplete or the owner changes | Keep checking and alert at the operation deadline | Leave the target pending |
| Z also fails | Record the failure and alert for investigation | Keep `PENDING_VERIFY` |

The [inventory query](src/runner/client.rs) requests one entry starting
immediately before the Box ID. Any instance or cleanup at that ID blocks
completion, even if display names repeat. A successful first Delete skips
this query.

After a lost reply a peer [reads both operations](src/store/lifecycle/cleanup.rs)
before retrying. The [recovery tests](../tests/tests/box_lifecycle/cleanup.rs)
cover both orders and the original key's 502 after cache expiry.

## Run the native API

Build with `make cp-build CRATE=cp-api CP_BUILD_ARGS='--release --bin cp-api'`.
The [entry point](src/service.rs) starts one scheduler per Pod. HTTPS
requests and Runner reports share the same `Boxes`, database pool, cache
client and Commerce client. The Pod UID owns waiting requests. A retry on
another Pod still looks up the same organisation, caller and operation key.

```mermaid
flowchart LR
    Client -->|HTTPS| H
    R[Native Runner] -->|mTLS reports| T
    subgraph Pod
        H[8443] --> B[Boxes]
        T[RPC] --> B
        B --> C[Shared clients]
        P[8080 probes] --> D[Regional directory]
        B --> D
    end
    B -->|mTLS dispatch| R
    C --> DB[PostgreSQL]
    C --> KV[Envoy to Valkey]
    C --> Commerce
```

| Listener | Traffic |
| --- | --- |
| 8080 | `GET /live` checks the process. `/ready` and `/config-version` return 503 until the scheduler has the regional directory and during shutdown. Both return its decimal `config_version` when ready. Probes read memory. |
| 8443 | HTTPS Box lifecycle routes with bearer authentication |
| `CP_NATIVE_DISPATCH_PORT` | [Mutually authenticated Runner registration and reports](../crates/rpc/README.md#native-dispatch) |

### Runner prewarm images

At startup, the API reads public image references for the
[Runner's background pull](../runner/README.md#startup-image-prewarm).
Each verified native registration receives the list in its existing reply.
Create still requires an explicit image reference.

| API environment variable | Default reference |
| --- | --- |
| `BOXLITE_SYSTEM_BASE_IMAGE` | `ghcr.io/boxlite-ai/boxlite-agent-base:v0.1.0` |
| `BOXLITE_SYSTEM_PYTHON_IMAGE` | `ghcr.io/boxlite-ai/boxlite-agent-python:v0.1.0` |
| `BOXLITE_SYSTEM_NODE_IMAGE` | `ghcr.io/boxlite-ai/boxlite-agent-node:v0.1.0` |

Empty overrides keep the defaults. `BOXLITE_SYSTEM_IMAGES` appends
comma-separated pairs, for example `tools=example.org/tools:v2,cli=example.org/cli:v1`.
Names label entries only; they do not create aliases for Box requests.
Malformed pairs, invalid image syntax or a list exceeding the 32 KiB budget
(reference bytes plus three bytes per entry) produce a warning and an empty
list. Registration still succeeds. Changes take effect on the next Runner
registration against an API started with the updated environment.

### Prepare the pool

For initial native ultra setup follow the [pool initialization sequence](../deploy/README.md#environment-selection-and-recovery).
Verify all three OTLP signals before migrating the primary and both Envoy
entries before publishing the directory. The following checks cover the
API's prerequisites within that sequence.

The [service](src/service/config.rs) gives the account reader and the Box
lifecycle store the same primary database pool and cache client. Check both
data sets through the API's database role and schema search path.

1. Verify the [full migration set](../migrations/) and ledger on the API
   primary, including both `0005` files, the nullable creation outcome
   and the [operation sequence columns](#box-operation-sequence).
   Supply the [account tables](src/store/accounts.rs) separately. Verify
   access to `api_key`, `user`, `organization_user` and `organization`,
   including per-Box CPU, memory and disk limits.
2. Publish the regional directory and allocation settings for this pool.
3. Set up the [private dispatch ports and certificates](../deploy/README.md#native-dispatch).
   The API workload needs access to Google signing keys, the GKE metadata
   server and Compute Engine `instances.get` for the Runner project.
4. Supply the [startup inputs](src/service/config.rs). The native ultra
   manifest sets `CP_ENV`, `CP_GCP_PROJECT`, `CP_REGION`, `POD_UID`
   from Pod metadata, `CP_NATIVE_DISPATCH_PORT`, `CP_VALKEY_URL` and
   `OTEL_EXPORTER_OTLP_ENDPOINT`. Provide the remaining values in `ultra-api`.
5. Check each Pod's loaded version before admitting work.

| Secret keys | Value |
| --- | --- |
| `CP_DATABASE_URL` | PostgreSQL URL for the shared API primary |
| `CP_COMMERCE_PUBLIC_URL`, `CP_COMMERCE_INTERNAL_URL`, `CP_COMMERCE_TOKEN` | [Commerce bases](../crates/clients/commerce/README.md) and bearer credential |
| `CP_RUNNER_RPC_PORT` | Private Runner listen port |
| `CP_LEDGER_EPOCH` | Positive ledger epoch shared by all Pods |
| `CP_CPU_BPS`, `CP_MEMORY_BPS` | Positive commitment multipliers in basis points. 10000 means 1× |
| `CP_REQUIRED_CAPABILITIES` | JSON list of required Runner capabilities, for example `["kvm"]` |

The native API shares one PostgreSQL pool and one Valkey client per process.
For `CP_ENV=ultra`, the following startup settings apply. Other environments
keep the client defaults (1/4 PostgreSQL, 1 × 8 Valkey). The startup log
reports the effective pools and Tokio worker count.

| Environment variable | ultra default | Accepted values |
| --- | --- | --- |
| `CP_API_PG_MIN_CONNECTIONS` | 8 | 1–8, at most the maximum |
| `CP_API_PG_MAX_CONNECTIONS` | 16 | 1–16 |
| `CP_API_VALKEY_CONNECTIONS` | 4 | 1–4 independent TCP connections to Envoy |
| `CP_API_VALKEY_PIPELINES_PER_CONNECTION` | 32 | 1–32 in-flight pipelines per connection |
| `TOKIO_WORKER_THREADS` | Available parallelism | cpctrl accepts 1–32 |

The Tokio setting sizes each of two worker groups. With a value of four,
four workers run requests, scheduling and shared RPC transport. Four more
run operation recovery, capacity settlement, result confirmation, exit
observation and Commerce delivery. Both groups share the same PostgreSQL
and Valkey pools, CPU budget and shutdown signal. HTTP accept, blocking work and
exporters may use additional threads. A CPU request alone does not cap
parallelism. Size PostgreSQL for peak replicas including rollout surge,
terminating Pods and other clients. With four replicas and one surge Pod,
the five active pools allow up to 80 connections in total.

Every ten seconds with new observations, ultra logs cumulative samples,
total microseconds and waits over 1 ms per pool. These counters cover
client acquisition events only. PostgreSQL transaction acquisition includes
the BEGIN round trip and direct SQLx pool calls are outside this count.
Valkey measures permit acquisition for dispatched pipelines. Do not treat
these process counters as per-request spans or timeout counts.

Successful foreground Creates can return 201 while the Runner's capacity
event is still pending. The API first records the terminal proof, commits the
owner and result to PostgreSQL, and persists the replayable response. The
host's reservation continues to count until its occupancy is applied. The
reconciler checks the individual proof against the committed result before
confirming it to the Runner. A host-wide ACK alone cannot release the result.
Stop, Delete and exit preserve pending proof until confirmation.

All API replicas that read the same operation records must understand
`RecordingCapacity` and `AwaitingCapacity`. Before reverting to an older
build, stop admitting new Creates and drain both states with the current
build. Keep it running for recovery if any evidence is missing.

`CP_CAPACITY_POLL_INTERVAL_MS` optionally sets the delay between capacity
confirmation checks. It accepts positive whole milliseconds represented by a
`u64`, provided adding the duration to the timer's current instant does not
overflow. Omitting it uses exactly 25ms. Zero, empty, fractional and unrepresentable
values fail startup. A shorter interval can issue more Redis checks while confirmation
is pending; a longer one can delay the reply. The operation deadline and
whether the caller may wait still control confirmation.

Embedded callers set `Settings::capacity_poll_interval` to a positive duration
that passes the same timer-overflow check. The interval can exceed
`Settings::operation_timeout`; `execute` bounds confirmation by the operation's
remaining deadline budget, even during a longer polling sleep. Recovery callers
using `wait=false` return without sleeping when capacity is still unconfirmed.

The dispatch tests exercise these paths with paused Tokio time, the real capacity
Lua script, isolated PostgreSQL/Redis endpoints, and a loopback Runner RPC server.
Run them against disposable local services:

```bash
CP_DATABASE_URL=postgres://USER@127.0.0.1:PG_PORT/DATABASE \
CP_VALKEY_URL=redis://127.0.0.1:REDIS_PORT \
make cp-test CRATE=cp-api \
  CP_TEST_ARGS='--lib app::dispatch::tests -- --ignored --test-threads=1'
```

### Authenticate callers and Runners

For Box requests, the API hashes the bearer with SHA-256. The primary must
confirm an unexpired key, membership and an active organisation. Members
may read their organisation's Boxes.

Create, Start, Stop and exec require `write:boxes`. Delete requires
`delete:boxes`. Administrators retain both permissions.

For Create, Start, Stop and Delete, each API replica keeps up to 16,384
verified identities by key digest, including administrators.
A local hit skips Valkey and PostgreSQL. The two-minute deadline starts
before the primary query. Reading a shared entry or hitting the local cache
preserves that deadline. A key's own expiry always takes precedence.
An unavailable primary on a miss fails closed.

Valkey uses the same 120-second deadline for home-organisation credentials.
Per-Box limits retain their 30-second TTL; routes retain their 10-second TTL.
GET and exec keep their joint credential and Box lookup.
They can populate the shared entry for Create.
An administrator selecting another organisation always goes to the primary.

This API reads the account tables. The service that changes a key, role,
membership or organisation must call `Boxes::invalidate_api_key` after
commit for each affected SHA-256 digest. Capture the digests before deleting
the keys. The call evicts the local identity and replaces the shared value
with a version marker. Generation checks prevent an in-flight read from
refilling the invalidated local cache. The call does not broadcast to peers.
A replica missing invalidation can honour previous permissions, including
administrator permissions, until the original two-minute deadline.
The API checks the embedded deadline even if the physical key lives longer.

A cache hit keeps its original expiry, so wait until then to check a
changed permission or limit. A successful cached read alone cannot
establish that the primary can answer a fresh lookup.
The [local HTTPS tests](src/service/tests/accounts.rs) exercise both paths.

At registration the API matches the certificate identity to the Runner ID
and [verifies the signed GCE identity](src/service/gce.rs). It checks the
live VM, disk, network and resources against the [creation plan](src/store/inventory.rs).
Re-registration preserves the accepted binary digest and drain decision.
Subsequent requests use the registered private address and pooled RPC
connection. They do not query Compute Engine.

On SIGTERM or local certificate expiry, the API withdraws readiness and
stops accepting HTTPS. It allows the HTTP timeout of 30 seconds for
in-flight work, with reports still enabled while credentials remain valid.
It then closes RPC, stops workers, closes shared clients and stops probes.
An interrupted dispatch follows [normal recovery](#retrying-create-after-the-response-expires).

```mermaid
sequenceDiagram
    participant K as Kubernetes
    participant A as API Pod
    participant R as Runner
    A->>R: Submit Create
    K->>A: SIGTERM
    A-->>K: Readiness returns 503
    A->>A: Stop HTTPS admission
    R-->>A: Return result and capacity evidence
    A->>A: Persist the result and finish the request
    A->>A: Close RPC, workers, shared clients and probes
```

## Embed the service

For an initial native ultra installation, use the
[pool procedure](#prepare-the-pool) before embedding the API.

1. Verify that the [control-plane migrations](../migrations) have been
   applied in order. Create one
   `cp_database::Database` and one shared `Arc<cp_valkey::Valkey>` per process.
2. Implement [`Access`](src/app/boxes.rs) for authentication, permissions
   and inventory. Read administrator limits from the verified organisation
   in `box_limits`. Keep the local control listener and cache private.
3. In `verify_runner`, validate the VM proof, approved plan, image digest,
   disk, address, hardware and capabilities. Return the verified project,
   zone, instance ID, disk reference, expected executable digest
   (`binary_digest`) and control decision.
4. Configure [Commerce](COMMERCE.md#embed-the-api) and construct
   `Boxes::new(settings, pod_uid, db, cache, access, commerce)`. Pass the
   Pod's `metadata.uid` as a nonzero UUID. The [Autoscaler](../autoscaler/src/valkey_source.rs)
   lists queues by this UID.
5. Use a distinct environment for the typed pool. Match the region,
   required capabilities, commitment multipliers and ledger epoch across
   Pods. Populate [`Key::Regions`](../crates/contracts/src/config/mod.rs)
   with the region publisher's `PoolConfig::fields()`.
6. Set `RunnerLinks::Private` for authenticated dispatch, then pass
   the shared backend and HTTPS configuration to `service::Listeners::bind`.
   Isolated tests can use `Boxes::listen` with `RunnerLinks::Loopback`
   and `HttpServer::bind_with_otlp` on local addresses.
   Give the HTTP timeout room for the operation budget and response delivery.
7. Stop both listeners, call `Boxes::shutdown` and then close the shared
   clients. See the [isolated setup](../tests/tests/support/mod.rs).

### Runner records in the typed pool

| Hash | Writer | What to check |
| --- | --- | --- |
| [Registration](src/store/runner/registration.rs) | API | `runner_id` derives from the environment, project, zone and VM instance ID. Each process binds its boot counter, disk, digests, wire formats, route and control revision. The proof stays out of Redis. |
| [Snapshot](../runner/src/next/heartbeat.rs) | Runner | `sampled_through` identifies the load measurement. `event_seq` identifies the allocation reading. `acked_seq` is the last acknowledgement the Runner has seen. |
| [Ledger](src/store/events.lua) | API | `applied_through` tracks contiguous events. `applied_snapshot_seq` and `sampled_through` identify the last accepted physical sample, when available. |

The [Native records](../crates/contracts/src/redis/native.rs) require
`dispatch-v1`, `prost-v1` and an approved binary digest. Retries keep
the same boot counter.

A new process on the same VM and disk must have a higher `boot_seq`.
It inherits the contiguous journal position and control fence and
supplies its own first sample.

Only a newer heartbeat from the registered process and epochs can
[renew the route](src/store/route.lua). The heartbeat and snapshot share
one sequence, sampling time and deadline, at most 60 seconds after sampling.
After expiry the host needs identity verification and a fresh heartbeat.

The reservation script rechecks the selected host and can adopt a newer
eligible sample in the same slot. A missing control acknowledgement, a
sample ahead of the ledger or an expired route blocks Create and Start.

The [regional catalog](src/store/catalog.rs) checks the published config
version every ten seconds with staggered starts. A malformed or older
update leaves the last valid version in place. A cold API without a policy
cannot place Create or Start. Stop and Delete can still release resources.
Each binding records its policy version. The [host script](src/store/bind.lua)
rejects stale policy and control versions.

### Stop, resume and retire

#### Private Runner requests

The built-in [service authority](src/service.rs) denies administrative
operations. A Box API key grants no Runner control.

An embedding must verify a current executor independently in
`Access::runner_authority`. Bind the caller, audience, action, pool,
request and expiry to the same grant.
The six release actions remain unavailable.

The [drain handler](src/app/boxes/operations.rs) accepts JSON over HTTPS
at `POST /internal/runner/drain/{action}`. Send the original
[Target](../crates/contracts/src/runner/drain.rs) for the current phase.
Keep its `operation_id` field null.

The primary supplies the original policy, current plan, writer term and
revisions. Inspecting a decision never refreshes a route or sends a
control message.

When a drain expires or a pool starts pausing, the API rejects new stops
and retirements.
A current executor can still finish cancellation or check an existing
deletion. Plan expiry never extends the executor's grant.

If delivery failed, the current executor can retry a published stop
during cancellation, after expiry or while the pool is pausing.
The original process must confirm the stop before the API can resume it.

| Action | Required observation | Result |
| --- | --- | --- |
| `stop` | The primary has entered draining with the original target. The Runner accepts work. | Publish the stop before delivery. A later heartbeat confirms application. |
| `inspect` | The plan owns the observed revision and the process matches. | Return the decision and current acceptance state. |
| `resume` | Cancellation has begun, migration has settled and no deletion or other stop is pending. | Supersede the original stop or prevent a late stop. A fresh heartbeat must confirm Create and Start. |
| `retire` | A stopped Box retains a disk, other work remains or continuous protection is missing. | Reject retirement. This handler cannot authorize deletion. |
| `removed` | The original operation and instance disappearance are verified. | Return the verified operation ID and separate disk and revocation results without contacting the absent Runner. |

If the control RPC fails after publication, the same process may keep
reporting the preceding revision. A fresh, consistent heartbeat at that
revision permits an authorized retry of the saved decision.

The same mount may report a different size while delivery is pending.
The process, disk identity, CPU and memory must still match. The ledger
accepts the new capacity only after the process reports the published
revision.

The API checks the plan owner, direction, registration, heartbeat and
ledger again before delivery. A retry preserves the revision and ledger.
Inspection stays read-only and returns 503 until the evidence matches.

```mermaid
sequenceDiagram
    participant S as Autoscaler
    participant A as API
    participant K as Redis or Valkey
    participant R as Runner
    S->>A: stop at 1
    A->>K: close admission at 2
    A->>R: deliver 2
    R->>K: heartbeat at 2, admission closed
    S->>A: inspect after a lost reply
    A->>K: read the drain owner and heartbeat
    A-->>S: same plan, revision 2
    S->>A: resume after cancellation starts
    A->>K: publish 3
    A->>R: deliver 3
    R->>K: heartbeat at 3, accepting Create and Start
    S->>A: inspect at 3
    A->>K: read the control version and heartbeat
    A-->>S: admission open
```

| HTTP status | Reason |
| --- | --- |
| 401 | The request lacks credentials or repeats them. |
| 403 | The executor lacks authority. |
| 409 | The plan or Runner process changed. |
| 503 | Required evidence is unavailable. |

Keep an uncertain plan open. On `removed`, compare the response's top-level
`operation_id` with the operation found by Compute for the deletion UUID.

#### Direct library controls

1. Implement `Access::authorize_drain` to verify the plan and VM. Resume
   requires cancellation of the original plan and no unresolved deletion.
2. Pass the plan, current process and expected revision to
   [`Boxes::set_draining`](src/app/boxes.rs). The [decision](src/store/control.lua)
   blocks new bindings before the API delivers it to the Runner. Retry the
   same change after an interrupted delivery.
3. Treat the returned revision as publication. Only the Runner can confirm
   application through a matching `applied_control_rev`.
4. Implement `Access::verify_retirement` using the plan's verified inventory,
   session and usage records. Reject missing evidence.
5. Pass the plan and confirmed stop revision to
   [`Boxes::retire_runner`](src/app/boxes/retirement.rs). Retain that revision
   on retries. The first successful call publishes a higher revision and
   returns `None`.
6. Retry until a fresh `retired` sample matches that decision. The receipt
   identifies the process, plan and sample checked. The Autoscaler owns
   the separate cloud deletion decision.

The API checks the primary for owners and pending intents, queries the
Runner for instances, cleanup and unconfirmed results, and checks the
final capacity prefix. A stopped Box with a retained disk blocks retirement.

### Account for samples

Only CPU and memory consume logical capacity. The ledger's disk counters
stay zero. A per-Box balance proves disk retention across Stop and Start
and validates the final release.

For ranking, divide measured usage by
physical capacity. A fresh sample can update the mounted disk size without
changing VM identity or compute capacity.

The [sample calculation](src/store/sample.lua) keeps open Create holds and
live compute allocations accepted after the sample cut. For example, if
events 1 and 2 allocate one and two cores, a sample through 1 leaves two
cores in `held_estimate`. The event acknowledgement stays at 2. A sample
ahead of the ledger waits for contiguous events. A new process must supply
its own sample before the API publishes estimates again.

Registration, Submit, Poll and capacity replies bind each acknowledgement
to `ledger_epoch` and `stream_epoch`. Heartbeats never advance this prefix.

The [Native integration tests](../tests/tests/box_lifecycle/native.rs) send
old acknowledgements over TCP, check SQLite journal retention and run the
[Autoscaler reader](../autoscaler/src/valkey_source.rs) against the API and
Runner hashes. The [ledger tests](../tests/tests/box_lifecycle/ledger.rs)
inject controlled cutoffs, invalid samples and disk growth.

## Scheduling and recovery

```mermaid
sequenceDiagram
    participant S as SDK
    participant A as API
    participant V as Valkey
    participant R as Runner
    participant P as PostgreSQL
    S->>A: Create
    A->>A: Rank up to three candidates
    A->>V: Check replay and hold a grant for the selected candidate
    opt No available candidate and no pending hold
        A->>A: Refresh and rank again
        opt Still no capacity
            A->>V: Request a queue position within the original deadline
            break Queue full
                A-->>S: 429
            end
            V-->>A: Capacity change
            A->>V: Recheck eligibility and take a grant on promotion
        end
    end
    V-->>A: One attempt bound and compute reserved
    A->>R: Submit
    R-->>A: Queued
    alt Result available
        A->>R: PollRunner
        R-->>A: SQLite receipt, result and capacity events
    else Lost session
        A->>P: Check original commit
        break Matching commit already exists
            A->>R: Confirm the stored result
        end
        A->>R: Query original attempt
        R-->>A: Recover the journaled outcome
    end
    A->>V: Match result and apply contiguous events
    par Capacity reporting
        R->>A: ReportCapacityEvents
        A-->>R: ACK through applied sequence
    and Successful creation
        A->>P: Commit owner, result and allocation start
        P-->>A: Committed
        A->>V: Convert this creation's grant from held to used
        A-->>S: 201 if still current and connected
        A->>V: Check contiguous ACK and this operation's capacity proof
        A->>R: ConfirmResult or ConfirmResults asynchronously
    end
```

- The [reconciler](src/worker/reconcile.rs) rotates across 16 buckets,
  claiming up to 32 items per call with at most 64 jobs per replica. It
  drains work continuously, sleeps 20 ms per poll after a full empty sweep
  and backs off on store errors. A successful deferred check persists
  Confirming and queues result confirmation in the same job. A peer can retry
  the saved revision after the 1.5 s lease if the worker fails.
- The [confirmation queue](src/runner/confirmations.rs) drains pending
  requests for one Runner session without a timer. A single request uses
  `ConfirmResult`. Larger groups use `ConfirmResults` with at most 128 items
  and a 32 KiB payload, subject to the frame limit. Actual batches depend on
  concurrent callers. Only an explicit unknown-method reply enables the
  single-item fallback. An ambiguous reply leaves the durable intent pending.
- For Create, the [scheduler](src/scheduler.rs) ranks up to three candidates using
  samples from the last 60 seconds. Disk pressure affects ranking. Host
  CPU and memory must each exceed the request, while available commitments
  can match it exactly.
- Each API [tracks regional changes](src/scheduler/replica.rs) independently.
  A refresh reads through its starting sequence, fetches each changed host
  once and replies to the waiting requests. Other requests wake on a
  changed view or after at most 500 ms.
- The [operation bucket](src/store/operation.lua) checks replay before
  admitting either a candidate or a waiter. Waiting takes only a queue
  position. A candidate keeps one [organisation grant](COMMERCE.md#admission)
  across host attempts.
- The [host slot](src/store/bind.lua) rechecks the snapshot and holds CPU
  and memory for Create. Start uses the original Runner without a hold or
  a Create queue position.
- Concurrent Create calls can [share a script](src/store/create_batch.rs)
  within one API replica. Admission and Dispatched writes use separate
  queues per operation bucket. Reservations group by Runner. A lone request
  goes straight to Valkey. A flush takes up to 32 ready rows with at most
  32 KiB of keys and arguments, without a timer. Every row checks its own
  preconditions against the preceding writes. If a script fails partway,
  the affected row and remaining rows need reconciliation.
- The [Valkey client](../crates/clients/valkey/src/command.rs) sends
  `EVALSHA` first. Only a native `NOSCRIPT` miss triggers one `EVAL`
  with the same keys and arguments. A lost reply leaves the write outcome
  unknown. Scripts must never manufacture the server's cache-miss reply.
- A fresh Create keeps the ledger prefix acknowledged at reservation so
  recovery can distinguish earlier admissions from the new hold. The API
  reuses the verified process and control revision only when the address
  passes API policy and the lease covers the operation deadline. Otherwise
  it reads the host again, keeping the prefix even if the address is missing.
  A restart after binding can surface at submission: the RPC targets the
  original process and the API reconciles uncertain outcomes.
- Each scheduler queues up to 1,024 reservation hints. Its worker merges
  duplicate Runner IDs within batches of up to 64 and drains on shutdown.
  Delayed hints can leave rankings stale until publication or a version
  check. The host slot checks capacity on every new reservation.
  Registration, control changes and releases still publish synchronously.

#### From Runner acceptance to settlement

- [RunnerSession](src/runner/session.rs) fetches at most 32 submissions per
  round and splits Submit frames by encoded size. With pending work, it sends
  one PollRunner per round: `wait_ms=0` if this round fetched any
  submissions, otherwise `wait_ms=25`. Fetch means taking submissions from
  the API queue, including locally rejected items; Poll receipts and results
  do not select the wait. For example, 33 queued items take rounds of 32 and
  1, each followed by a zero-wait Poll while work remains pending.
  Empty rounds with pending work allow up to 25ms of Runner waiting; without
  pending work, the session waits for its input queue. Busy rounds can run
  more frequently, with the same RPC count per round. An empty zero-wait
  reply can require another Poll for the same operation.
  A malformed item leaves queued neighbours intact. The API
  matches receipts and results by organisation, operation and attempt.
- The [ledger](src/store/events.lua) applies only contiguous events.
  A Create OCCUPY waits for its result. A RELEASE must match the allocation's
  owner and run epoch so retries cannot free a later run.
- [LifecycleStore](src/store/lifecycle.rs) batches creation writes and assigns
  a unique target sequence number to each pending change. A Stop or forced Delete
  visible to the creation INSERT can preempt success; concurrent Create and changes
  have no guaranteed order. Cancellation releases the number and retains the
  operation ID to reject late inserts.
- [Usage delivery](COMMERCE.md#usage-and-recovery) runs in the background.
  Stop retains the organisation grant and starts a disk-only period.
  Confirmed Delete closes the last period and returns the grant.
- The [reconciler](src/worker/reconcile.rs) checks the primary and original
  journal after lost replies. A timeout or missing journal entry cannot release
  a hold. Capacity ACKs progress separately from post-commit result confirmation.

Pending attempts do not expire. Completed responses remain for 24 hours.

### How a Pod learns about capacity

1. On startup or after losing its replica, the Pod reads the regional
   sequence before loading the Runner directory. A hole in the stream or
   a sequence rollback invalidates the local view until it can be rebuilt.
2. [Registration](src/store/runner/registration.rs) publishes the Runner ID before
   acknowledging success. Reservations, releases and capacity reports
   publish to the same stream. Each Pod reads bounded pages with `XRANGE`
   through Envoy and advances its cursor after applying the batch.
3. Runner heartbeats go directly to Redis. Every 100 ms the API checks
   process IDs, heartbeat sequences and ledger revisions for up to 64
   hosts. This finds first samples and detects missed capacity updates.
4. The [host script](src/store/bind.lua) rechecks the current record even
   when its version advanced. A replaced process, expired sample or unhealthy
   host blocks Create and Start. Only Create needs enough available CPU
   and memory and a [score](src/store/score.lua) that meets the
   [local ranking](src/scheduler/score.rs) threshold.

### Waiting for a Runner

Create tries up to three hosts. If none accepts a reservation and no write
is uncertain, the API [refreshes and ranks up to three again](../tests/tests/box_lifecycle/refresh.rs)
in the same HTTP request. Queue grants are independent of Commerce.

1. The control plane supplies `limit_version` and `queue_granted` per
   organisation and slice in the [QueueLimit hash](../crates/contracts/src/redis/mod.rs).
2. The [queue script](src/store/operation.lua) updates the shared `queued_count`
   and the waiting Pod's index together. Retries reuse the original position.
   The [waiting Pod](src/scheduler/queue.rs) batches reads of queued
   operations before reselection and checks the owner, state, revision and
   original deadline.
3. The API reserves time for execution and caps queueing at 120 seconds.
   The queue script checks the deadline against both the request timestamp
   and the slot's clock at execution.
4. A late admission creates no queue record, and a late promotion
   returns `503 no_capacity` without reserving a host. If a peer already
   expired the waiter, the stale write conflicts and the API replays
   the saved result. Check the [script reply and durable state](../local/README.md#delayed-queue-writes)
   independently of the HTTP status.
5. Trying another candidate preserves the deadline. If the Pod exits,
   [a peer removes the expired waiter](../tests/tests/box_lifecycle/queue.rs)
   without dispatching it.

When the slice has no queue configuration, the API returns `503 no_capacity`
after both selections fail. An eligible host can still serve Create directly.

| Retry with the same key and payload | Result |
| --- | --- |
| The API never recorded an attempt | Selection can run again once capacity is available |
| A recorded attempt ended with `no_capacity` | The API replays 503. Use a new key for a new Create |
| A [peer expires a waiter](../tests/tests/box_lifecycle/queue.rs) before the owner finishes cancelling it | The owner verifies the same cancellation or its immediate result and returns it without decrementing the queue twice |
| An attempt is still uncertain | Keep the original key while the API checks the journal |
| The response expired and the queue is unavailable or full | The API checks PostgreSQL for the original result before rejecting the retry |

### How the Autoscaler reads waiting requests

The [API script](src/store/operation.lua) publishes [CreateOperation](../crates/contracts/src/scheduling/mod.rs)
at the same revision as the recovery record, Pod index and queue count.
The [Autoscaler](../autoscaler/src/valkey_source.rs) reads these records
through Envoy and [checks the remaining quota](../autoscaler/src/lib.rs).

| Transition | API writes | Autoscaler counts |
| --- | --- | --- |
| Enter the queue | Pod UID, deadline, resources, region and index entry | One live request if quota remains |
| Retry the same key | Keeps the original entry | The same request once |
| Lose a reservation and requeue | Clears the host and hold, advances the round and retains the deadline | One request until the original deadline |
| Bind or cancel | Clears waiting fields, removes the index entry and decrements the count | Zero |

The [reader tests](../tests/tests/box_lifecycle/native.rs) supply Pod UIDs
and exercise the API's published entitlements and grants. Missing quota data or conflicting queue
owners make the reading incomplete.

For a native pool, configure [Autoscaler slices](../autoscaler/src/service.rs)
with all 16 strings from `"00"` through `"15"`. The reader scans only the
listed names. Redis treats `"7"` and `"07"` as distinct keys.

The [API](src/store/operation.rs) maps the first hex digit of each
operation ID to a decimal slice. For an ID starting with `b`, the operation,
Pod queue, quota, queue limit and [recovery checks](src/worker/reconcile.rs)
share the `{o:11}` hash tag.

Keep the same mapping across Pods and retries. Renaming slices in a
populated pool would hide pending operations.

For example, an eligible Create whose operation ID starts with `d` waits
on slice `"13"`. Scanning only `["07"]` returns zero for this request.
Scanning all 16 slices at the same instant counts the same queue entry once.

Verify the [loaded list on each replica](../deploy/README.md#native-rollout)
separately from queue grants. For each organisation and grant version,
check all 16 slices against the approved grant, receipts, actual queue
entries and total. Repeat the comparison if the evidence changes during
the read.

An eligible request needs spare quota, an allowed region, the owning Pod
and a future deadline. It holds neither host capacity nor an organisation
grant. A lower quota can reduce effective demand to zero while the entry
is still present.

The API rechecks quota when capacity becomes available.
At the deadline the request stops counting even before cleanup finishes.

### Recovery across retries and restarts

| Interruption | Required evidence |
| --- | --- |
| A candidate loses capacity | Try the remaining candidates first. A [failed queue write](../tests/tests/box_lifecycle/queue.rs) retains the last binding for recovery. |
| An [old admission](../tests/tests/box_lifecycle/expiry.rs) outlives the response cache | Compare its event sequence with the contiguous prefix returned at reservation. The local candidate can lag behind the ledger. |
| The owner loses the reservation reply before it saves dispatch authorization | A peer checks the original result and journal. Only for an expired, unauthorized binding can it fence the old revision and record a later prefix before releasing the duplicate hold. |
| A accepts, B finishes, C replays | Check the [current sender, original attempt and registered producer](src/store/terminal.lua) against the same Runner journal. |

The [restart test](../tests/tests/box_lifecycle/recovery.rs) runs three
successive Runner instances on one SQLite file. The API keeps the ACK at
zero while B's registration evidence is missing. After that evidence
returns, C can replay the result and the ACK advances to one.

### CPU and memory on each Runner

Both factors in [`Settings::overcommit`](src/app/boxes.rs) default to
10,000 basis points (1×) for the default tag. For Create,
[ranking](src/scheduler/candidates.rs) and the [reservation script](src/store/bind.lua)
compute each dimension independently.

```text
net       = max(0, physical − host overhead − fixed reserve)
available = floor(net × basis points / 10000) − allocated − held
```

| Resource | Net capacity | Setting | Maximum commitment |
| --- | --- | --- | --- |
| CPU | 16 cores | `cpu_bps: 20_000` (2×) | 32 cores |
| Memory | 32 GiB | `memory_bps: 15_000` (1.5×) | 48 GiB |

Start looks up the original Runner by ID. It checks the route and the
Runner's readiness to accept Start, skips scoring and free-capacity checks,
and sends the retained instance ID and run epoch. It can proceed even
when another API [holds the last slot](../tests/tests/box_lifecycle/refresh.rs).

The [ledger](src/store/events.lua) charges the actual CPU and memory once
on the Runner's Start acceptance event. Usage can exceed the Create budget
after a Start or a [limit reduction](../tests/tests/box_lifecycle/overcommit.rs).
Stop and Delete can free capacity for further Creates.

### Retrying Create after the response expires

A retry may launch on another host after the 24-hour replay window. The
original creation row still determines the public response and request hash.
The API [checks the primary](src/store/lifecycle/creation.rs) on a write
conflict, a journal conflict or exhausted capacity, keeping fresh requests
free of a pre-dispatch lookup.

| Evidence | [Recovery action](src/app/collision.rs) |
| --- | --- |
| Original result and binding match | Confirm the existing result |
| Same journal already finished a different Box for this operation | Verify its admission predates the retry hold, even after result pruning, then return only that hold |
| Same request launched a second instance | Hide it, check the primary owner and journal again, then target that instance and run with Destroy |
| Fingerprint conflict or changed ownership | Keep the candidate isolated and retain its capacity and evidence for review |

1. The worker retries unresolved candidates and warns at the operation deadline.
2. The API checks ownership before sending Destroy and verifies the returned
   instance, `box_op_seq` and run epoch against the target.
3. The ledger returns resources on a contiguous RELEASE. The worker saves
   both result versions before acknowledging either journal result.

The [expiry tests](../tests/tests/box_lifecycle/expiry.rs) shorten only the
completed operation's TTL and keep the primary, journals and ledger intact.

## HTTP and prototype fixtures

Run `make cp-test CRATE=cp-api` from the repository root for the existing
Rust REST client and loopback tests. The tests bind ephemeral ports, use a
test-only bearer verifier and shut down the listener and WebSocket tunnels.
The client creates a Box, runs a synchronous command and stops the Box. Other
tests reject duplicate idempotency headers, check the legacy request fingerprint,
enforce request limits and relay binary and control frames over an upgraded socket.

For isolated dependencies, use `make cp-local-up`, `make cp-api`, then
`make cp-local-down` with the same local run directory. The admission test
uses distinct synthetic Runner and organisation IDs in the local environment.
Do not point it at existing data.

## Service boundary

Implement `Backend` and bind it with `HttpServer::bind`. Authentication receives
a bearer token. Authorise each operation and check the current Box owner before
opening a session. The attach hook must return the upstream socket after a successful
WebSocket upgrade. The default hook denies access. The HTTP layer enforces
bounded request bodies and concurrency, adds a request ID and limits shutdown time.

Each [HTTP listener](src/http/server.rs) accepts sockets on a dedicated
thread. The caller's Tokio workers run HTTP handlers and WebSocket tunnels.
Shutdown uses one `Limits::drain` budget for all three waits below.

```mermaid
sequenceDiagram
    participant S as HttpServer
    participant A as Accept thread
    participant W as Tokio workers
    participant L as Audit writer
    A->>A: Accept a socket in a free slot
    A->>W: Spawn the HTTP connection task
    Note over A,W: Keep accepting while workers run
    S->>S: Cancel the shared stop token
    par Listener sees cancellation
        A->>A: Drop the listener and close the tunnel tracker
    and Connections see cancellation
        W->>W: Begin graceful HTTP shutdown
    end
    Note over A,L: Start one drain deadline after closing the tracker
    alt All three waits finish in time
        A->>A: Join the HTTP tasks
        A->>A: Wait for tunnels, then drop the service state
        L-->>A: Signal that audit output has drained
        A-->>S: Shutdown complete
    else A wait fails or times out
        A-->>S: Return the error
    end
```

The listener asks the kernel to queue up to `Limits::connections` pending
connections (1,024 by default). The kernel can impose a smaller limit.
At the active connection limit the listener pauses until a slot opens.

The Linux queue test requires `net.core.somaxconn` of at least 400
and a file descriptor limit of at least 1,280.

```sh
make cp-test CRATE=cp-api CP_TEST_ARGS="--test http -- --include-ignored"
```

The prototype accepts single-scope paths and an optional organisation ID prefix.
The backend receives the generated create operation ID and the request fingerprint
separately. A failed write can outlive its HTTP caller. Reconcile against the
primary and the original Runner before deciding how to finish it.

## Prototype admission and capacity

`backend::admission` uses the local environment and quota slice 07. The Lua
scripts expect version 1 quota grants and valid timestamps. Enqueue when no
candidate is available. Only the owning pod with the current operation revision
may dequeue or cancel. `reserve_candidates` keeps the organisation hold when a
candidate definitively closes the old attempt before dispatch. A communication
error stops the loop and preserves evidence for reconciliation.

Use `apply` for both piggybacked events and independent reports. A gap ends
the contiguous prefix. An invalid binding prevents the pending prefix from
being published. Only call `settle` after the primary has confirmed the matching
terminal result. Failure also requires evidence that resources were released.

## Prototype service wiring

Follow [the end-to-end test](../tests/tests/sdk_runner_flow.rs) for initialization and shutdown.
The verifier in `backend::registration::register` supplies the trusted VM,
disk, placement, epochs and control revision. The test uses a local proof.
An older retry cannot reopen a draining host. Retry the same registration
to repair a missing regional index entry. Establish a verified ledger before
enabling dispatch.

Reuse [Commerce](COMMERCE.md) and verify caller permissions even on a cache
hit. This example has one region, quota slice 07 and grant version 1.
Call `requeue` only after confirming the host attempt closed and its quota
hold was returned. The new queue position preserves the original deadline.
Call `alignment::adopt` when a new physical sample arrives. A sample ahead
of the contiguous ledger must wait for capacity reports. More than 4096
uncovered accepts can require an up-to-date sample. Reconcile a lagging
legacy ledger with no estimate index before reopening dispatch.

Share one `lifecycle::Writer` per process. A solitary creation goes straight
to PostgreSQL. Queued items can share a bounded transaction. An ambiguous
commit requires primary verification. Drain the writer before closing the
database. Send [request audit records](AUDIT.md) and operational telemetry to the
same internal OpenTelemetry Collector over OTLP. The API does not connect to ClickHouse.
