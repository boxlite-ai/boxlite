# Client usage reporting

CLI and SDK reporting defaults to enabled for local, self-hosted and
Cloud backends. Server-side operations under `boxlite serve` are excluded.
The receiver gets a persistent user UUID, client and runtime versions,
backend, CI classification, daily usage and sampled lifecycle events.
Daily activity includes the client OS, architecture, system time zone
when available and a flag when the client detects WSL2.

The hosted receiver can retain full exit IP, country, subdivision, city
and city coordinates without a fixed expiry. Each location describes the
network exit at upload time. A backfill retains its original operation dates.

## Choose the scope

One OS user shares a [telemetry directory](#user-state), UUID, upload mark and pending data across
the CLI and all SDKs. Local, self-hosted and Cloud clients use the same settings.
Runtime options such as `--home`, `--config` and `BOXLITE_HOME` do not select a telemetry directory.

```text
CLI preferences ──► config.json ──► client memory ──► local user state ──► receiver
                        │                 flush              upload
                        └── checked again at each flush and upload
```

Reporting requires all three controls to allow it.

| Control | How to disable | Scope |
| --- | --- | --- |
| Environment | `BOXLITE_TELEMETRY=off` or `DO_NOT_TRACK=1` | Processes inheriting the variable |
| User | `boxlite telemetry disable` | All clients sharing this user directory |
| SDK | The process switch below | Existing and future runtimes in this process |

A process reads `BOXLITE_TELEMETRY`, `DO_NOT_TRACK`, `BOXLITE_TELEMETRY_URL` and
`BOXLITE_TELEMETRY_INTERVAL` once, when it first creates a client or checks its settings.
Changing them later in the same process has no effect. Use the SDK switch to stop reporting in a running process.

The commands work offline without opening a runtime, reading runtime configuration or taking the runtime lock.

```sh
boxlite telemetry status
boxlite telemetry disable
boxlite telemetry enable
```

`status` prints the effective state, any disable reason, the user directory, receiver URL and source, and interval.

`disable` deletes data not yet uploaded and keeps the user UUID. `enable` changes only the saved user preference.
Neither command saves environment overrides.

The CLI updates `config.json` atomically. Missing fields and a missing file use the defaults below.
An unreadable or malformed configuration pauses reporting, and `status` returns an error.

Use only these three fields.

```json
{
  "enabled": true,
  "endpoint": "https://telemetry.boxlite.ai/v1/sdk-usage",
  "interval": "24h"
}
```

`BOXLITE_TELEMETRY_INTERVAL` overrides `interval`. Use whole hours from `1h` to `24h`.

An invalid environment interval falls back to `24h`. An invalid saved interval pauses reporting.

Each SDK also has a synchronous switch for the current process. It applies to existing and future
runtimes, including the default runtime used by `SimpleBox`.

| SDK | Disable | Enable |
| --- | --- | --- |
| Python | `boxlite.set_telemetry_enabled(False)` | `boxlite.set_telemetry_enabled(True)` |
| Node.js | `setTelemetryEnabled(false)` | `setTelemetryEnabled(true)` |
| Go | `boxlite.SetTelemetryEnabled(false)` | `boxlite.SetTelemetryEnabled(true)` |
| Rust | `boxlite::set_telemetry_enabled(false)` | `boxlite::set_telemetry_enabled(true)` |
| C | `boxlite_set_telemetry_enabled(0)` | `boxlite_set_telemetry_enabled(1)` |

The SDK switch defaults to enabled and never writes a preference.
Disabling it stops new records in this process and discards calls not yet flushed.

An upload already started can finish. Other processes continue to use the
shared files. Re-enabling records from the next call and skips activities
during the pause.

## Choose the receiver

The CLI, local and remote SDKs use the first configured destination in this order.

| Priority | Source | Scope |
| --- | --- | --- |
| 1 | `BOXLITE_TELEMETRY_URL` | Processes with this environment variable |
| 2 | `endpoint` in the user telemetry directory’s `config.json` | All clients sharing that directory |
| 3 | `https://telemetry.boxlite.ai/v1/sdk-usage` | Default when both overrides are absent |

The client checks reporting settings before each flush and each upload. To change the receiver for
one shell session, run the following before creating a runtime.

```sh
export BOXLITE_TELEMETRY_URL=https://reports.example.org/v1/sdk-usage
boxlite telemetry status
```

The output includes `Endpoint: https://reports.example.org/v1/sdk-usage (BOXLITE_TELEMETRY_URL)`.

For a persistent setting, edit `config.json` in the directory printed by `boxlite telemetry status`.

```json
{
  "enabled": true,
  "endpoint": "https://reports.example.org/v1/sdk-usage"
}
```

Use a full HTTP or HTTPS URL, including the path. BoxLite posts to that path directly.
It never follows redirects or switches to HTTP when HTTPS fails. Credentials, query strings
and fragments are unsupported. An empty or invalid override pauses reporting until corrected.

The default receiver uses HTTPS. Use HTTP only for trusted local debugging. Anyone on the
network path can read the event data and identifiers or change the response. A saved HTTP
URL takes effect when reporting is enabled and there is no environment override.

This example selects a local HTTP receiver and checks the setting offline.

```sh
export BOXLITE_TELEMETRY_URL=http://127.0.0.1:4318/v1/sdk-usage
boxlite telemetry status
```

Run `unset BOXLITE_TELEMETRY_URL` to use the saved user setting. Remove the
`endpoint` field to restore the default receiver for the user.

An endpoint alone leaves reporting enabled by default. `enable` and `disable` preserve the saved
URL. Both reporting switches still apply. `BOXLITE_REST_URL` only selects a REST server.

Pending data is partitioned by a digest of the receiver URL. Switching
receivers leaves existing data queued for the original destination.
Switching from HTTPS to HTTP also changes the destination.

## Delivery and retention

Flushed counts and events wait in the user directory through idle days.
Each upload attempt takes everything flushed so far and is made once.

A timeout, lost response or non-204 status discards that data. A client that
is offline or blocked from the receiver therefore under-reports.

Calls still in memory are lost when a process is killed or crashes, up to one
minute of them. Storage errors, a full disk or never using the client again
can also leave data unreported. The client does not migrate old SQLite event queues.

## Usage protocol v1

Send `POST /v1/sdk-usage` with the required JSON field `"v": 1`.
The receiver rejects missing, non-integer and unsupported versions with
HTTP 400. The user identifier remains a UUID v4. The event-only endpoint
`POST /v1/events` expects a different body and returns a 202 receipt with
accepted, duplicate and filtered totals. The usage client expects 204
after commit. Changing the URL alone cannot translate between the two.

```text
active clients     ──► POST active_today ──► 204
summed counts      ──► POST usage_counts ──► 204
sampled operations ──► POST events ─────────► 204
```

The [feature registry](../../src/boxlite/src/telemetry/usage/features.tsv)
defines 150 shared keys. There are 49 actions, 36 queries and 65 options.
Counts are stored and sent by name, so the order of rows carries no meaning.

Actions (A) and queries (Q) both activate daily usage. Options (O) describe
successful calls and cannot activate a day by themselves.
Registering a key does not enable collection.

A system user shares one random UUID across backends. On each UTC day each
client and backend pair with an active call gets its own
`active_today` request, sent with the next upload. Python, Node.js, Go, Rust, C and CLI each track
`local`, `self_hosted` and `cloud` independently. A Go call through C
belongs to Go. Processes sharing the user state share the same daily markers.
Changing versions or switching between two self-hosted URLs does not
create another marker. For example, the first successful `box.list` counts
as activity even if that client never creates a Box.

CLI uses `source=cli` and `cli_version`, omitting
SDK fields. The service counts distinct UUIDs in each requested dimension.

Only `active_today` reports the client environment, including for remote
backends. The client supplies the build target OS (`linux`, `macos`,
`windows` or `unknown`) and architecture (`x86_64`, `aarch64` or `unknown`).
The uploading process adds the system IANA time zone when available and
`wsl2: true` only when it detects WSL2 on Linux. Time zone does not change
the UTC day or determine location.

Daily markers and traces include a CI label to help filter automated runs.
Any defined `CI` variable, including `CI=false`, sets it to `yes`.
An absent variable sets it to `no`.

The label neither disables collection nor changes daily deduplication.

### Backend classification

`backend` describes the runtime used by a successful client API call.
The client sets it on each daily marker, count row and trace event.
The telemetry destination, client language and network location do not
determine this value.

| Value | How the client runs | Example |
| --- | --- | --- |
| `local` | Embedded runtime with no REST endpoint | Python creates a Box in process |
| `self_hosted` | HTTP(S) REST endpoint outside the Cloud origin | `http://127.0.0.1:8080` or a custom domain |
| `cloud` | REST origin matches `https://api.boxlite.ai` | `https://api.boxlite.ai:443/v1` |
| `unknown` | Fallback for an unparseable or non-HTTP(S) endpoint | Unclassified input to the telemetry classifier |

The CLI default REST URL and the Cloud classifier share `CLOUD_API_ORIGIN`.
The Cloud check compares scheme, host and effective port. Paths do not
affect it.

A local `boxlite serve` reached over HTTP counts as
`self_hosted`. The client reports the label only, keeping the URL private.

One user lists boxes once through Python and once through the CLI on the same backend and UTC day.
These first calls produce two daily markers and a combined `box.list` total of two.

A count row carries no client, version or CI
breakdown. Separate uploads on the same day can contain different deltas.

Each array element below is a separate POST to the same URL. The first
reports Python Cloud activity. Two more requests deliver earlier local data.

```json
[{
  "v": 1,
  "installation_id": "919b7c32fa584bfeb3ed90f5cf3f07ee",
  "active_today": {
    "day": "2026-01-02",
    "source": "sdk", "sdk": "python", "sdk_version": "0.17",
    "runtime_version": "0.17", "backend": "cloud", "ci": "no",
    "os": "linux", "arch": "x86_64", "timezone": "Asia/Shanghai", "wsl2": true
  }
}, {
  "v": 1,
  "installation_id": "919b7c32fa584bfeb3ed90f5cf3f07ee",
  "usage_counts": [
    {
      "day": "2026-01-01",
      "batch_id": "bc7896a249eb413993deb4535af0e5fc",
      "backend": "local",
      "has_activity": true,
      "counts": {
        "box.create": 1, "opt.create.bind": 1,
        "execution.start": 5, "opt.exec.async": 5,
        "file.upload": 1, "snapshot.create": 1,
        "execution.wait": 2, "box.list": 3
      }
    }
  ]
}, {
  "v": 1,
  "installation_id": "919b7c32fa584bfeb3ed90f5cf3f07ee",
  "events": [
    {
      "event_id": "0c4ef770-74c3-418a-b33f-c08a48c54d82",
      "event": "box.create",
      "timestamp": "2026-01-01T12:05:00.000Z",
      "source": "sdk", "sdk": "python", "sdk_version": "0.17",
      "runtime_version": "0.17", "backend": "local", "ci": "no",
      "box_ref": "3c6c0bc4-8ddd-419a-966d-850a7e836dda",
      "success": true
    }
  ]
}]
```

One upload sends its requests together: a marker per client and backend
not yet reported that day, one count request and one event request.
Each nonempty component has its own POST and acknowledgement, so a rejected
count upload still allows trace delivery.
The receiver records each request's trusted ingress location separately.

Each row in `usage_counts` reports positive increments for
one UTC day and backend. A new `batch_id` identifies
each row. Store it once per installation and sum batches.

A client sends each batch once and never repeats it. The first
accepted request fixes each marker or batch's receipt time and location.

Use exactly one of `active_today`, `usage_counts` and `events` per request.
Count rows require a UUID v4 `batch_id`. A replay with changed dimensions,
day, activity flag or counts rejects the whole request with HTTP 400.

The receiver must
accept this format before clients start uploading.

A call resolves all keys against the shared registry before recording any
of them. One unknown key skips the entire call.

The upload validates registered names and positive values again.
It sets `has_activity` if any increment in that batch is class A or Q.

Each public operation submits its counters and any sampled events together.
They use the same UTC timestamp. A failure to store events
does not cancel the counters or daily activity.

Events never activate a user. Deduplicate them by UUID and event ID.

Only successful public calls produce events. Runtime-internal auto-start,
cleanup, recovery and shutdown do not emit events. A wrapper calling the
public start or stop API still counts those calls.

Only `box.create`, `box.start`, `box.stop`, `box.remove`, `box.snapshot.create`,
`box.checkpoint.create` and `box.clone` can produce traces.

Deletion accepts a name or an ID. Each runtime remembers up to 256 distinct
Box ID digests from its most recent recorded operations. A delete call
always counts on success. It produces a trace only if its argument matches
a remembered ID. Deletion consumes that digest. Names and IDs outside this
window, including those from a previous process, usually yield counts only.

Checkpoint creation records REST acceptance, including a response in the
`creating` state. The client derives the Box reference from the returned
source Box ID. It skips the trace if that ID is invalid.

Command execution contributes counters
such as `execution.start` and `execution.wait`. The client omits individual
execution records, durations and exit codes.
Limit the uncompressed UTF-8 events array including punctuation to
4,194,304 bytes.

Sample whole Box groups within an upload using random
local references. Omit oversized groups. Count successful calls regardless
of sampling.

Never send resource IDs, arguments, file contents or credentials.

### User state

Linux uses `$XDG_STATE_HOME/boxlite/telemetry` (default
`~/.local/state/boxlite/telemetry`). macOS uses
`~/Library/Application Support/BoxLite/telemetry`. Use a private directory
on a local filesystem with working locks.

Keep this directory across SDK upgrades. Exclude it from machine images
to avoid copying one user's UUID to other machines.

The directory holds these files.

| File | Content | Written by |
| --- | --- | --- |
| `config.json` | The saved preference, receiver and interval | The CLI |
| `identity.json` | `installation_id`, the user UUID that is sent, and `salt`, the private seed for Box references that is never sent | The first flush or upload |
| `spool/<receiver>/pending/counts.json` | One JSON object: summed counts per UTC day and backend, and that day's active clients | Every flush |
| `spool/<receiver>/pending/trace.jsonl` | One Box event per line, at most 4 MiB | Every flush with events |
| `spool/<receiver>/sending/` | The data one upload attempt claimed | The uploading process |
| `upload.json` | Per receiver: the next upload time and the daily markers already sent | The uploading process |
| `spool.lock`, `upload.lock` | Lock files, see [Sharing between processes](#sharing-between-processes) | Flushes and uploads |
| `notice.json` | The CLI notice was shown | The interactive CLI |

`<receiver>` is a digest of the receiver URL. `counts.json` looks like this.

```json
{
  "counts": [
    {"day": "2026-12-25", "backend": "cloud", "counts": {"box.create": 2, "box.list": 5}}
  ],
  "active": [
    {"day": "2026-12-25", "source": "sdk", "sdk": "python", "sdk_version": "0.17",
     "runtime_version": "0.17", "backend": "cloud", "ci": "no", "os": "linux", "arch": "x86_64"}
  ]
}
```

For example, Python and CLI each create one Cloud Box.
Both add to `box.create` in the same row, yielding a total of two.
Generic counts cannot distinguish the clients.

A Box event carries a reference derived from the private seed, the client's
resource namespace and the Box ID. The namespace comes from the local
resource directory, or the remote URL and routing prefix. These values and
the raw ID stay on the machine.

### Recording, flushing and uploading

A recording call only adds to memory under a mutex. It reads no file, takes
no file lock and makes no network request.

```text
 process A                         process B
 caller threads                    caller threads
   │ count / operation               │
   ▼ memory only                     ▼
 ┌───────────┐                     ┌───────────┐
 │ recorder  │                     │ recorder  │
 └─────┬─────┘                     └─────┬─────┘
       │ flush thread: 60 s, full queue, close, exit
       ▼                                 ▼
   spool.lock ─► check opt-out, merge counts.json, append trace.jsonl
                              │
                 upload due?  │  upload.lock: one winner
                              ▼
   1  rename pending/ to sending/, deleting an older sending/
   2  write upload.json
   3  check opt-out, send all requests together, 8 s in total
   4  delete sending/, accepted or not
```

Each process has one recorder per telemetry directory, shared by all its
runtimes and resource handles. The first recorded call starts one thread
named `boxlite-telemetry`. Creating a runtime starts none.

The thread flushes memory to the spool when one of these happens.

| Trigger | Detail |
| --- | --- |
| Timer | Every 60 seconds |
| Full queue | Queued events reach 4 MiB. Events that do not fit are dropped; their counts are kept |
| Close | The last runtime or handle of the process using this recorder is dropped |
| Exit | A process exit hook runs. Go programs skip such hooks, so close the runtime |

A flush merges its counts into `counts.json` with a temporary file and a
rename, so the file is always one complete JSON object. An unreadable
`counts.json` is replaced by the new increments. Event lines are appended only while
`trace.jsonl` stays within 4 MiB, and the rest are dropped.

After each flush the thread uploads if `upload.json` has no entry for the
receiver or its next time has passed. A new installation therefore uploads at
its first flush. The default interval is 24 hours.

The upload writes `upload.json` before any network request. A failed,
timed-out or interrupted upload is therefore not repeated, and its data is deleted.
The data left by an interrupted upload is deleted unsent by the next one.

Each request has a 3-second timeout and the whole upload has 8 seconds.
Redirects and automatic HTTP retries are disabled.
The upload checks the destination and opt-out again before sending.

A client or backend first used after that day's upload gets its marker
with the next upload, carrying its own UTC day. Its counts carry
`has_activity` for that day. A batch with `has_activity` can recover activity
for the UUID, UTC day and backend only.

A closing client and an exiting process wait for the thread, for at most 10
seconds. The wait is a few milliseconds unless an upload is due. With an
unreachable receiver it is about 3 seconds, once per interval.

A forked child inherits the parent's memory but not its thread. Handles
inherited from the parent record nothing in the child, and the child's exit
does not wait. A runtime created in the child records normally.

### Sharing between processes

| Lock file | Held by | For how long |
| --- | --- | --- |
| `spool.lock` | A flush, an upload's rename, and `boxlite telemetry disable` | One local file update |
| `upload.lock` | The one uploading thread on the machine | One upload, at most 8 seconds |

No recording call takes either lock. A flush waits for `spool.lock`, and
a thread that finds `upload.lock` taken skips the upload.

`boxlite telemetry disable` saves the preference, then deletes `spool/`
under `spool.lock`. A flush reads the preference under the same lock, so
nothing is written afterwards. A request already in flight is not recalled.

The interactive CLI publishes its notice marker atomically without a lock file.

### What a call counts

A streamed download counts once when the backend returns a stream.
Failure to open it does not count. Dropping the stream or encountering
a later read error does not change the count. An accepted execution counts
once even when the guest command later exits with a nonzero code.

Runtime and Box factories pass the originating usage handle into resource
constructors. Boxes returned by a backend acquire that handle at the public
API boundary. Parameter counters use the fixed keys in `usage/options.rs`. Opening an event stream
counts one subscription. Reading messages does not increment it.

SDK wrappers and CLI commands contribute the common Rust operations they
invoke. For example, a CLI list and a Python list add two to `box.list` on
the same backend. Each client still has its own daily marker. A command
that bypasses those APIs, such as listing local profiles, does not count.

Option keys describe input presence, selected modes and enabled policies.
Several bindings materialize defaults before calling Rust. These counters
cannot distinguish explicit defaults from identical implicit values.
Repeated mounts of the same kind increment a single counter per create.

## Test isolation

Make test and coverage targets export `BOXLITE_TELEMETRY=off`. CLI fixtures
that clear the environment restore this opt-out.

Rust library unit tests
compile out normal producers and uploads, and use explicit temporary directories. Telemetry
integration tests run their clients with isolated user directories and
loopback receivers. When running other tests directly, set
`BOXLITE_TELEMETRY=off` in the test environment.

## Measuring the cost of recording

Run `make test:telemetry:latency` on an idle host. The release test starts
5 processes with 20 threads each and releases them together. Each thread
records 50 calls and measures every call in the calling thread.

The target is a 99th percentile under 1 ms. The test also checks that
every one of the 5,000 counts reaches `counts.json`. It excludes process
startup, the flush and the upload.

Run the test several times and report the maximum alongside percentiles.
OS preemption counts toward the measured latency.

## Local limits and release checks

One process queues at most 4 MiB of events between flushes. One user stores
at most 4 MiB of events per receiver between uploads, and one upload sends
at most 4 MiB. Counts are not limited: they are one small object per receiver.

Disabling via CLI deletes the pending data. It preserves the user identity
and the upload mark.

Runtime versions supply the version label for bindings
built together. Independent SDK package versions are not detected.

The client owns the event names and feature registry. Adding or retiring
a name requires no receiver release.
Test an isolated package with a loopback
receiver and confirm opt-out before enabling wider rollout.

The client matrix exercises Python, Node.js, Go, Rust, C and CLI tags
against three backend settings. Embedded clients report `local`. REST
clients report `self_hosted` or `cloud` according to the configured origin.
For one user on one UTC day, the matrix expects 18 daily markers,
three count rows per upload and one distinct user. The client test selects origins
without calling a Cloud account.

Run `make test:telemetry` for both the client and CLI suites. They use
loopback listeners and require no database or external service. Run
`make test:unit:rust FILTER=telemetry` for the Rust unit tests. Also
check each language distribution on its supported platforms. For rollback
pause collection with `BOXLITE_TELEMETRY=off` and preserve the local files.
