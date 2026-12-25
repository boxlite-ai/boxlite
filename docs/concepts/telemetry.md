# Client usage reporting

CLI and SDK reporting defaults to enabled for local, self-hosted and
Cloud backends. Server-side operations under `boxlite serve` are excluded.
The receiver gets a persistent user UUID, client and runtime versions,
backend, CI classification, daily usage and sampled lifecycle events.
Daily activity includes the client OS, architecture, system time zone
when available and a flag when the uploader detects WSL2.

The hosted receiver can retain full exit IP, country, subdivision, city
and city coordinates without a fixed expiry. Each location describes the
network exit at upload time. A backfill retains its original operation dates.

## Choose the scope

One OS user shares a [telemetry directory](#user-state), UUID, schedule and pending data across
the CLI and all SDKs. Local, self-hosted and Cloud clients use the same settings.
Runtime options such as `--home`, `--config` and `BOXLITE_HOME` do not select a telemetry directory.

```text
CLI preferences ──► config.json ──► client ──► local user state
                        │                          │
                        └────────► uploader ◄──────┘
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

`disable` clears unconfirmed data and keeps the user UUID. `enable` changes only the saved user preference.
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
Disabling it stops new records and upload launches in this process.

Work already started can finish. Other clients can continue to use the
shared queue. Re-enabling checks the schedule on the next record and
skips activities during the pause.

## Choose the receiver

The CLI, local and remote SDKs use the first configured destination in this order.

| Priority | Source | Scope |
| --- | --- | --- |
| 1 | `BOXLITE_TELEMETRY_URL` | Processes with this environment variable |
| 2 | `endpoint` in the user telemetry directory’s `config.json` | All clients sharing that directory |
| 3 | `https://telemetry.boxlite.ai/v1/sdk-usage` | Default when both overrides are absent |

The client checks reporting settings before recording and sending. To change the receiver for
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

The client retains pending counts through idle days. Each frozen count batch
and each sealed journal gets one upload attempt.

A timeout, lost response or non-204 status discards that data. A client that
is offline or blocked from the receiver therefore under-reports.

Storage errors, an
unavailable helper, a full disk or never using the client again can also leave
data unreported. The client does not migrate old SQLite event queues.

## Usage protocol v1

Send `POST /v1/sdk-usage` with the required JSON field `"v": 1`.
The receiver rejects missing, non-integer and unsupported versions with
HTTP 400. The user identifier remains a UUID v4. The event-only endpoint
`POST /v1/events` expects a different body and returns a 202 receipt with
accepted, duplicate and filtered totals. The usage sender requires 204
after commit. Changing the URL alone cannot translate between the two.

```text
first active call  ──► POST active_today ──► 204
counter delta      ──► POST usage_counts ──► 204 ──► acknowledge counters
sampled operations ──► POST events ─────────► 204 ──► remove sealed journal
```

The [feature registry](../../src/boxlite/src/telemetry/usage/features.tsv)
defines 150 shared keys. There are 49 actions, 36 queries and 65 options.
Within a counter layout each line number is permanent. Append new rows
only. A change in slot order requires a distinct file name and layout tag.

Actions (A) and queries (Q) both activate daily usage. Options (O) describe
successful calls and cannot activate a day by themselves.
Registering a key does not enable collection.

A system user shares one random UUID across backends. On each UTC day the
first active call for each client and backend pair triggers its own
`active_today` upload. Python, Node.js, Go, Rust, C and CLI each track
`local`, `self_hosted` and `cloud` independently. A Go call through C
belongs to Go. Processes sharing the user state share the same daily slots.
Changing versions or switching between two self-hosted URLs does not
create another slot. For example, the first successful `box.list` counts
as activity even if that client never creates a Box.

CLI uses `source=cli` and `cli_version`, omitting
SDK fields. The service counts distinct UUIDs in each requested dimension.

Only `active_today` reports the client environment, including for remote
backends. The client supplies the build target OS (`linux`, `macos`,
`windows` or `unknown`) and architecture (`x86_64`, `aarch64` or `unknown`).
The detached uploader adds the system IANA time zone when available and
`wsl2: true` only when it detects WSL2 on Linux. Time zone does not change
the UTC day or determine location.

Daily markers and traces include a CI label to help filter automated runs.
Any defined `CI` variable, including `CI=false`, sets it to `yes`.
An absent variable sets it to `no`.

The label neither disables collection nor changes daily deduplication.

### Backend classification

`backend` describes the runtime used by a successful client API call.
The sender sets it on each daily marker, count row and trace event.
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
`self_hosted`. The sender reports the label only, keeping the URL private.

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

The first-use marker goes out before the helper opens the backlog.
After that attempt the helper checks previous UTC days. Periodic uploads
include the current day. Each nonempty component has its own POST and
acknowledgement, so a rejected count upload still allows trace delivery.
The receiver records each request's trusted ingress location separately.

Each of up to 128 rows in `usage_counts` reports positive increments for
one UTC day and backend. A new `batch_id` identifies
each frozen delta. Store it once per installation and sum batches.

A client sends each batch once. Only an uploader interrupted before the
response sends it again, with the same ID and contents, including the operation day. The first
accepted request fixes each marker or batch's receipt time and location.

Use exactly one of `active_today`, `usage_counts` and `events` per request.
Count rows require a UUID v4 `batch_id`. A replay with changed dimensions,
day, activity flag or counts rejects the whole request with HTTP 400.

The receiver must
accept this format before clients start uploading.

The producer resolves all keys against the shared registry before opening
or updating a counter page. One unknown key skips the entire call.
The uploader validates registered names and positive values.
It sets `has_activity` if any increment in that batch is class A or Q.

Each public operation submits its counters and any sampled events together.
They use the same UTC timestamp and one scheduling decision. A journal
failure does not cancel the counters or daily activity.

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
execution records, durations and exit codes, including when reading pending
journals.
Limit the uncompressed UTF-8 events array including punctuation to
4,194,304 bytes.

Sample whole Box groups within a snapshot using random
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

Each destination stores one 4 KiB mmap file per UTC day and backend.
The files are `local.v3.mmap`, `self_hosted.v3.mmap` and `cloud.v3.mmap`.
Unclassified backends use `unknown.v3.mmap`. The `BLCOUNT3` header and
matching file names such as `local.v3.pending` and `local.v3.ack` keep
counter layouts separate. The HTTP protocol stays at version 1.

For example, Python and CLI each create one Cloud Box.
Both increment `box.create` in the same file, yielding a total of two.
They share one acknowledgement, so generic counts cannot distinguish the clients.

Producers increment registered counters atomically. The sender reads each counter
atomically, so a call that changes several counters can straddle two
snapshots. The next upload covers any increments after each counter was read.

Each producer can reuse its counter mapping for up to one second. Each call
checks the reporting controls, destination and UTC day. Counter writes also
check the mapping's link count.

The periodic deadline expires the cache.
Disabling collection from the CLI unlinks pending files.

The trace journal uses a private random seed to derive a stable Box
reference within a resource namespace. All clients and backends append to one
`active.jsonl` per destination and UTC day. Each line carries its own dimensions.

For each destination, producers share a 4 MiB trace budget per reporting
period. The client reserves one byte for the opening JSON array bracket.
Both the active file and total new lines in a period are limited to
4,194,303 bytes.

The locked `trace.bytes` counter tracks reservations across
processes, midnight and file rotation. A failed write can consume its reservation.

Only a claim that advances the periodic deadline resets the budget, even if
the upload later fails. A daily marker alone or an acknowledgement does not.

Once full, the client drops new trace lines and continues counting and checking
deadlines. Unsent files from earlier periods still count toward the
[user storage budget](#local-limits-and-release-checks).

Each writer locks the file and
checks that it still names the active journal before appending. The sender
seals it as `sealed.jsonl`.

Later writes go to a new active journal while
the sender processes the sealed file. Recovery skips incomplete lines.

At UTC midnight the next write selects a new series. Pending days remain
eligible regardless of time offline. Each `*.mmap` file has a random
identifier that binds its local snapshots to that mapping. The identifier
stays on the client. Only the batch UUID identifies uploaded increments.

The uploader holds `sender.lock` and subtracts each confirmed `.ack` value
from the mapped total. Before POST it saves the difference, batch UUID and
ending snapshot to `.pending`. After the response, whatever its status, it saves that snapshot to `.ack`
before deleting `.pending`. An uploader interrupted before the response reuses the saved batch. If the ack
already matches the saved end, cleanup resumes without resending.

For example, reading 100 with 60 confirmed sends 40. If the live value
reaches 120 before the response, the next delta is 20. An accepted historical upload
can send that remainder immediately in a second request. A settled
historical file with unchanged totals is removed. Upload times can slip
while clients are idle, so deltas describe actual snapshots, not fixed
hourly windows.

First use requests bypass the interval. With a six-hour period, Python
embedded at 09:00, Python Cloud at 09:30 and CLI Cloud at 10:00 each
trigger a request. The next shared snapshot is due at 15:00 UTC.

The uploader claims the daily slot before HTTP. A failed attempt discards
the counts it carried. Later increments go out with the next upload.

A batch with `has_activity` can recover activity for the UUID, UTC day
and backend only. It cannot identify which client missed a marker.

### Shared scheduling

Each client checks whether an upload is due when recording usage. Clients
share a persisted deadline and use short leases to avoid redundant launches.

Each daily slot and receiver deadline stores its launch timestamp in `schedule.json`.
Two Python Cloud processes share the same first-use lease.
On the same UTC day it suppresses repeat launches for ten seconds, even if startup fails.

```text
Time    Python A                Python B                  Uploader
0 s     lock, stamp, unlock
        launch ─────────────────────────────────────────► exits before claim
1 s                             see stamp, skip
10 s                            lock, stamp, unlock
                                launch ─────────────────► claim in schedule.json
                                                          POST active_today
11 s    see attempted slot, skip
```

| Coordination file | What it protects |
| --- | --- |
| `writers.lock`, `state.lock` | Preference changes exclude ordinary writers and uploader bookkeeping during cleanup |
| `init.lock` | Initialize counter files and salt |
| `schedule.lock` | Serialize registration, launch leases, claims and deadline updates |
| `marker.lock`, `sender.lock` | Serialize marker requests separately from count and trace uploads |
| `active.jsonl`, `trace.bytes` | Coordinate appends with sealing and enforce the shared period budget |

A recording call never waits indefinitely for these files. The uploader and
the CLI wait without the limits below.

| File | A recording call waits | On timeout |
| --- | --- | --- |
| `init.lock` | Until 4 ms after the public call began | Creates the counter file or salt itself; the count is kept |
| `active.jsonl`, `trace.bytes` | Until 4 ms after the public call began | Drops the trace line; the count is kept |
| `schedule.lock` | Up to 250 ms, because a missed registration delays a daily marker | Skips registration and does not wait for this lock for 30 seconds |

A `schedule.json` that cannot be parsed is treated as missing and replaced by
the next registration. This can repeat one daily marker.

The interactive CLI publishes its notice marker atomically without a separate lock file.
Creating a runtime adds no timer thread. If a deadline passes during idle
time, delivery waits for the next record, even if the process stays open.

```text
SDKs and CLI ──► mmap counters and JSONL
      │                       │
      └─► schedule.json       │
              │               │
              └─► Uploader ◄──┘
                     │
                     └─► HTTP receiver
```

The schedule keeps a deadline per destination digest, separate from daily
activity. For example, first use at 23:00 UTC sets a 24-hour deadline at
23:00 the following day. Midnight resets only the daily activity slots.

If the deadline coincides with first use, the sender sends the daily marker
first, then includes today's increments in separate data requests.

The next client checks the persisted deadline and catches up once, even
after several idle days. The next period starts when the sender claims it.
Changing the interval recalculates the deadline from the same starting time.

### What happens before a call returns

Each enabled client writes to the local user directory on the calling
thread. Contention and slow storage can affect the call's latency.

Clients
derive a namespace from the local resource directory or the remote URL and
routing prefix. They apply a user-specific salt to the Box reference before
appending it. These paths and routing values stay local.

The client starts a detached sender when needed and uses a short-lived
thread to wait for that child. The calling thread does not wait for HTTP.

Local writes are best effort across a crash. The sender syncs its claim
before HTTP and saves acknowledgements separately.

The sender checks the destination and opt-out again before sending.
Redirects and automatic HTTP retries are disabled.

A timeout, lost
response or non-204 status discards the affected counts or traces.
A refused batch would be refused again and hold back every later one.
An attempted marker consumes its daily slot even on failure.

Build the debug helper with `make build:telemetry`. For releases,
`make build:telemetry PROFILE=release` builds
`target/telemetry/boxlite-telemetry-upload`. Runtime packages and single-file
clients use this size-optimized helper. Its Cargo profile aborts on panic
and applies only to the uploader build. The CLI and SDKs keep their normal
release settings.

A missing helper leaves pending records on disk.
It never re-executes a host Python, Node.js or Go program.
For a client invoked as `./client`, a relative image path must resolve to
the running executable before the launcher can use its absolute directory.
The directory and helper must still pass ownership and permission checks.
A single-file release needs no separate uploader installation. The launcher
prefers a trusted sibling or a helper under `runtime/`, then reuses a
complete VM cache if it contains the matching uploader.

With no usable copy, the client extracts only the embedded uploader into
`boxlite/uploaders/<version-commit-hash>/` under the local data directory.
The client closes its private temporary file before publishing it by atomic
rename. VM discovery uses a separate `boxlite/runtimes/` cache and may
later extract a second copy of the uploader.

Concurrent clients can publish together. Cleanup takes an exclusive lock
and uses the runtime cache expiry rules. If the cleaner still holds the
lock after a 1 ms retry budget, the client leaves the upload pending.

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
compile out normal producers and use explicit temporary writers. Telemetry
integration tests run their clients with isolated user directories and
loopback receivers. When running other tests directly, set
`BOXLITE_TELEMETRY=off` in the test environment.

## Measuring the cost of recording

Run `make test:telemetry:latency` on an idle host. The release test waits
for 100 separate processes to be ready before releasing each group. It
measures elapsed time in the calling thread from constructing the Rust
usage handle through recording one successful execution. The target is
under 5 ms for every sample. It excludes process startup, process exit,
the execution itself and the detached upload.

The test starts with empty user state, moves the first day's files and
schedule back one UTC day, then repeats with an existing daily marker.
A loopback receiver checks the user ID, daily markers, backfill and totals.
Run the test several times. Report the maximum and number over budget
alongside percentiles. Filesystem stalls and OS preemption count toward
the measured latency.

## Local limits and release checks

The client reserves journal space in 256 KiB chunks. It stops allocating
journal chunks at a 64 MiB user budget and reserves another 16 MiB for
counters, frozen batches and acknowledgements. These are admission thresholds. File
system metadata and temporary files can affect actual disk usage. The
uploader gives up after 250 ms of contention on its state lock. Producers
do not acquire that lock. Check `boxlite telemetry status` for a local gap
indicator. Disabling via CLI clears it and the
pending data. It preserves the user identity and attempted daily slots.

Runtime versions supply the version label for bindings
built together. Independent SDK package versions are not detected.

The sender owns the event names and feature registry. Adding or retiring
a name requires no receiver release. Keep existing counter slots in place.
Test an isolated package with a loopback
receiver, verify its uploader is executable and cannot be replaced by
other users, and confirm opt-out before enabling wider rollout.

The client matrix exercises Python, Node.js, Go, Rust, C and CLI tags
against three backend settings. Embedded clients report `local`. REST
clients report `self_hosted` or `cloud` according to the configured origin.
For one user on one UTC day, the matrix expects 18 first-use markers,
three count series and one distinct user. The client test selects origins
without calling a Cloud account.

Run `make test:telemetry:embedded` to check a single-file release without
a sibling helper. It verifies remote reporting, subsequent VM discovery
and reuse of the complete cache. Run `make test:telemetry:embedded:latency`
to include first extraction in the 100-process measurement. The regular
`make test:telemetry:latency` target uses a packaged sibling.

Run `make test:telemetry` for both the client and CLI suites. They use
loopback listeners and require no database or external service. Run
`make test:unit:rust FILTER=telemetry` for the Rust unit tests. Also
check each language distribution on its supported platforms. For rollback
pause collection with `BOXLITE_TELEMETRY=off` and preserve the local queue.
