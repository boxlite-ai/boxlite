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

Set `BOXLITE_TELEMETRY=off` or `DO_NOT_TRACK=1` before starting the process
to disable reporting, including retries. Neither the CLI nor an SDK can
override these variables by enabling reporting.

`BOXLITE_TELEMETRY_INTERVAL` overrides the `interval` setting. Use
whole hours from `1h` to `24h`. Invalid values fall back to `24h`.

The CLI writes a shared user preference and updates the selected home.
Disabling clears unconfirmed usage. These commands work offline,
even when another process holds the runtime lock.

```sh
boxlite telemetry status
boxlite telemetry disable
boxlite telemetry enable
```

`status` shows the reporting interval and whether reporting is enabled. If an
environment variable disables reporting, it names that variable. Otherwise it
also shows the home and effective receiver URL. See [Usage protocol v1](#usage-protocol-v1)
for example requests.

If `telemetry.json` is missing, the home allows reporting. An unreadable or
invalid file pauses reporting. The sender checks configuration again before transfer.

Each SDK also has a synchronous switch for the current process. It applies to existing and future
local runtimes, including the default runtime used by `SimpleBox`.

| SDK | Disable | Enable |
| --- | --- | --- |
| Python | `boxlite.set_telemetry_enabled(False)` | `boxlite.set_telemetry_enabled(True)` |
| Node.js | `setTelemetryEnabled(false)` | `setTelemetryEnabled(true)` |
| Go | `boxlite.SetTelemetryEnabled(false)` | `boxlite.SetTelemetryEnabled(true)` |
| Rust | `boxlite::set_telemetry_enabled(false)` | `boxlite::set_telemetry_enabled(true)` |
| C | `boxlite_set_telemetry_enabled(0)` | `boxlite_set_telemetry_enabled(1)` |

Both settings must allow reporting. The SDK switch defaults to enabled when the process starts
and never writes a preference. The process switch stops new collection and launches. A detached sender
already running can finish its request. Re-enabling can resume previously queued events that are still
valid. Activities during the pause are skipped.

## Choose the receiver

The CLI, local and remote SDKs use the first configured destination in this order.

| Priority | Source | Scope |
| --- | --- | --- |
| 1 | `BOXLITE_TELEMETRY_URL` | Processes with this environment variable |
| 2 | `endpoint` in `<home>/telemetry.json` | All processes using that BoxLite home |
| 3 | `https://telemetry.boxlite.ai/v1/sdk-usage` | Default when both overrides are absent |

The client checks reporting settings before recording and sending. To change the receiver for
one shell session, run the following before creating a runtime.

```sh
export BOXLITE_TELEMETRY_URL=https://reports.example.org/v1/sdk-usage
boxlite telemetry status
```

The output includes `Endpoint: https://reports.example.org/v1/sdk-usage (BOXLITE_TELEMETRY_URL)`.

For a persistent setting, edit `telemetry.json` in the home printed by `boxlite telemetry status`.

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

Run `unset BOXLITE_TELEMETRY_URL` to use the home setting in new runtimes. Remove the
`endpoint` field to restore the default receiver for the home.

An endpoint alone leaves reporting enabled by default. `enable` and `disable` preserve the saved
URL. Both reporting switches still apply. `BOXLITE_REST_URL` only selects a REST server.

Pending data is partitioned by a digest of the receiver URL. Switching
receivers leaves existing data queued for the original destination.
Switching from HTTPS to HTTP also changes the destination.

## Delivery and retention

The client retains pending counts through idle days. Storage errors, an
unavailable helper, a full disk or never using the client again can leave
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
counter delta      ──► POST pending_days ──► 204 ──► acknowledge counters
sampled operations ──► POST events ─────────► 204 ──► remove sealed journal
```

The [feature registry](../../src/boxlite/src/telemetry/usage/features.tsv)
assigns each client feature a permanent one-based line number. Append new
rows only.

A activates daily usage, Q counts a query, and O counts an observed
option of a successful call. Registering a key does not enable collection.

A system user shares one random UUID across backends. On each UTC day the
first active call for each client and backend pair triggers its own
`active_today` upload. Python, Node.js, Go, Rust, C and CLI each track
`local`, `self_hosted` and `cloud` independently. A Go call through C
belongs to Go. Processes sharing the user state share the same daily slots.
Changing versions or switching between two self-hosted URLs does not
create another slot. Query-only calls do not activate a pair.

CLI uses `source=cli` and `cli_version`, omitting
SDK fields. The service counts distinct UUIDs in each requested dimension.

Only `active_today` reports the client environment, including for remote
backends. The client supplies the build target OS (`linux`, `macos`,
`windows` or `unknown`) and architecture (`x86_64`, `aarch64` or `unknown`).
The detached uploader adds the system IANA time zone when available and
`wsl2: true` only when it detects WSL2 on Linux. Time zone does not change
the UTC day or determine location.

These fields do not affect daily deduplication. If only counts arrive for
a day, the receiver can recover activity but leaves its environment unknown.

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
  "pending_days": [
    {
      "day": "2026-01-01",
      "batch_id": "bc7896a249eb413993deb4535af0e5fc",
      "source": "sdk", "sdk": "python", "sdk_version": "0.17",
      "runtime_version": "0.17", "backend": "local", "ci": "no",
      "has_activity": true,
      "counts": {
        "box.create": 1, "opt.create.bind": 1,
        "execution.start": 5, "opt.exec.async": 5,
        "file.upload": 1, "snapshot.create": 1,
        "sdk.codebox.run_script": 2, "box.list": 3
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

Each of up to 128 rows in `pending_days` reports positive increments for
one UTC day and one set of client dimensions. A new `batch_id` identifies
each frozen delta. Store it once per installation and sum batches. A retry
reuses the same ID and contents, including the operation day. The first
accepted request fixes each marker or batch's receipt time and location.

Use exactly one of `active_today`, `pending_days` and `events` per request.
Count rows require a UUID v4 `batch_id`. A replay with changed dimensions,
day, activity flag or counts rejects the whole request with HTTP 400. The receiver must
accept this format before clients start uploading.

The sender validates names and client-specific keys before upload. It sets
`has_activity` on each count batch if any increment in that batch is class A.
This lets the receiver recover a missed active day from counts alone. A
query-only batch stays inactive even after an earlier active batch that day.
Events never activate a user. Deduplicate them by UUID and event ID.

Only `box.create`, `box.start`, `box.stop`, `box.remove`, `box.snapshot.create`
and `box.clone` can produce traces. Command execution contributes counters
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

Each series uses a fixed-size mmap file for one UTC day. Producers
increment registered counters atomically. The sender reads each counter
atomically, so a call that changes several counters can straddle two
snapshots. The next upload covers any increments after each counter was read.

A client can reuse a mapping for up to one second. Each call checks
preferences, the receiver, the user state directory, the UTC day and
whether the mapped file still exists. The periodic deadline also expires
the cache. Disabling collection unlinks the mapped files.

The trace journal uses a private random seed to derive a stable Box
reference within a resource namespace. Incomplete JSONL lines are skipped
during recovery. The client caps each active segment at 16 MiB.

At UTC midnight the next write selects a new series. Pending days remain
eligible regardless of time offline. Each `delta-*.mmap` file has a random
identifier that binds its local snapshots to that mapping. The identifier
stays on the client. Only the batch UUID identifies uploaded increments.

The uploader holds `sender.lock` and subtracts each confirmed `.ack` value
from the mapped total. Before POST it saves the difference, batch UUID and
ending snapshot to `.pending`. After 204 it saves that snapshot to `.ack`
before deleting `.pending`. A retry reuses the saved batch. If the ack
already matches the saved end, cleanup resumes without resending.

For example, reading 100 with 60 confirmed sends 40. If the live value
reaches 120 before the response, the next delta is 20. A historical retry
can send that remainder immediately in a second request. An acknowledged
historical file with unchanged totals is removed. Upload times can slip
while clients are idle, so deltas describe actual snapshots, not fixed
hourly windows.

First use requests bypass the interval. With a six-hour period, Python
embedded at 09:00, Python Cloud at 09:30 and CLI Cloud at 10:00 each
trigger a request. The next shared snapshot is due at 15:00 UTC.
The uploader claims the daily slot before HTTP. A failed attempt leaves
the counts available for later delivery. The receiver can recover the
pair's activity from these counts.

### What happens before a call returns

Each enabled client checks its reporting settings and writes a bounded
record to a local Unix socket. One detached collector serves concurrent
clients with the same user state, destination and interval. The socket
lives inside the private user directory. Clients lock the open directory
briefly to elect one process to bind the socket. A separate `writers.lock`
lets a preference change pause local writes independently of startup.
The BoxLite home path stays local and lets the collector recheck settings.

The collector drains complete records even after clients exit. It uses
the caller's UTC timestamp, updates mmap counters, appends JSONL and
starts the HTTP sender. After the last connection closes it waits briefly
for new clients, then removes the socket and exits. A successful local
write does not guarantee persistence if the collector or machine crashes.

If the local connection fails, the client tries to record directly.
This can take longer on a busy or slow filesystem. The sender syncs
its claim before HTTP and saves acknowledgements separately.

The sender checks the destination and opt-out again before sending.
Redirects and automatic HTTP retries are disabled. A timeout, lost
response or non-204 status leaves the affected counts or traces pending.
An attempted marker consumes its daily slot even on failure.

Build the helper with `make build:telemetry`. Release runtimes include
`boxlite-telemetry-upload`. A missing helper leaves pending records on disk.
It never re-executes a host Python, Node.js or Go program.
For a client invoked as `./client`, a relative image path must resolve to
the running executable before the launcher can use its absolute directory.
The directory and helper must still pass ownership and permission checks.
The launcher checks for a sibling or a helper under `runtime/` before
looking in the embedded runtime. Ship the matching helper alongside the
client to avoid extracting the full runtime on a remote client's first call.

The official HTTPS API origin is classified as Cloud. Other HTTP(S)
origins are classified as self-hosted. Custom Cloud domains require a
trusted mapping before they can be classified as Cloud.

A streamed download counts once at clean EOF. Dropping the stream early
or observing an error prevents counting. An accepted execution counts
once even when the guest command later exits with a nonzero code.

Resource handles retain the originating client. Opening an event stream
counts one subscription. Reading messages does not increment it.

Python and Node.js count a successful outer wrapper call separately
from native work. For example, run_script delegates to run but only
increments the script wrapper. Orchestration uses the underlying client
once a managed box has supplied one.

CLI command counts include direct App and API requests. Aliases resolve
to the canonical command. Help, completion and reporting preferences do
not count as activity.

Option keys describe input presence, selected modes and enabled policies.
Several bindings materialize defaults before calling Rust. These counters
cannot distinguish explicit defaults from identical implicit values.
Repeated mounts of the same kind increment a single counter per create.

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

A remote delete by name cannot supply a stable Box ID. It contributes
to counts only. Runtime versions supply the version label for bindings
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
18 count series and one distinct user. The client test selects origins
without calling a Cloud account.

Run `make test:telemetry` for both the client and CLI suites. They use
loopback listeners and require no database or external service. Run
`make test:unit:rust FILTER=telemetry` for the Rust unit tests. Also
check each language distribution on its supported platforms. For rollback
pause collection with `BOXLITE_TELEMETRY=off` and preserve the local queue.
