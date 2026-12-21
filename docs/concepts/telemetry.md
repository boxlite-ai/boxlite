# Local usage reporting

Local BoxLite runtimes report usage by default to help the project measure adoption and identify
operations that often fail. To turn reporting off before your first box, run `boxlite telemetry disable`
or call the SDK function below before creating a runtime.

## Choose the scope

Set `BOXLITE_TELEMETRY=off` or `DO_NOT_TRACK=1` before starting the process
to disable reporting, including retries. Neither the CLI nor an SDK can
override these variables by enabling reporting.

For v4, `BOXLITE_TELEMETRY_INTERVAL` overrides the `interval` setting. Use
whole hours from `1h` to `24h`. Invalid values fall back to `24h`.

The [CLI](../reference/cli/README.md#boxlite-telemetry) stores a preference per BoxLite home.
It applies to the CLI, SDKs and `boxlite serve` using that home. These commands work offline,
even when another process holds the runtime lock.

```sh
boxlite telemetry status
boxlite telemetry preview
boxlite telemetry disable
boxlite telemetry enable
```

`status` shows the home, switch, effective URL and their sources. `preview` prints a fixed
example. Both commands work without creating a runtime. If `telemetry.json` is missing, the home
allows reporting. An unreadable or invalid file pauses reporting. Running processes refresh the
file at least every five seconds and check again before sending.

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
and never writes a preference. Disabling stops collection, retries and final uploads. Requests
already sent cannot be recalled. Re-enabling can resume previously queued events that are still
valid. Activities during the pause are skipped.

## Choose the receiver

The CLI, local SDKs and `boxlite serve` use the first configured destination in this order.

| Priority | Source | Scope |
| --- | --- | --- |
| 1 | `BOXLITE_TELEMETRY_URL` | Processes with this environment variable |
| 2 | `endpoint` in `<home>/telemetry.json` | All processes using that BoxLite home |
| 3 | `https://opensource.telemetry.boxlite.ai/v1/events` | Default when both overrides are absent |

Each local runtime reads the environment variable when it starts. To change the receiver for
one shell session, run the following before creating a runtime.

```sh
export BOXLITE_TELEMETRY_URL=https://reports.example.org/v1/events
boxlite telemetry status
```

The output includes `Endpoint: https://reports.example.org/v1/events (BOXLITE_TELEMETRY_URL)`.

For a persistent setting, edit `telemetry.json` in the home printed by `boxlite telemetry status`.

```json
{
  "enabled": true,
  "endpoint": "https://reports.example.org/v1/events"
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
export BOXLITE_TELEMETRY_URL=http://127.0.0.1:4318/v1/events
boxlite telemetry status
```

Run `unset BOXLITE_TELEMETRY_URL` to use the home setting in new runtimes. Remove the
`endpoint` field to restore the default receiver for the home.

An endpoint alone leaves reporting enabled by default. `enable` and `disable` preserve the saved
URL. Both reporting switches still apply. `BOXLITE_REST_URL` only selects a REST server.

The local queue stores the custom receiver URL alongside pending events. After a change, new
events go to the selected receiver. Events queued for another URL wait until you select it again
or they expire. Switching from HTTPS to HTTP keeps pending HTTPS events queued even if the
host, port and path stay the same. The queue limit and retry delay still apply to the whole home.

## What leaves the machine

The runtime sends JSON using the selected URL's protocol. The URL stays out of the payload.
For a local `boxlite serve` instance, the server process records the operation once. REST
clients and hosted runners do not report these events.

Each batch contains a random installation ID, BoxLite version, entry point, OS, CPU architecture
and, when available, the host's IANA time zone. WSL2 reports Linux with a WSL2 indicator. The
receiver can infer the country from the connection IP. A VPN or proxy can change the apparent
country.

Each event has a random ID, UTC timestamp, operation and success flag. A random box reference
links events for a known box. The installation ID is shared by all local runtimes using the same
home. These identifiers and precise timestamps allow activity to be linked across sessions.

| Event | What counts |
| --- | --- |
| `box.create` | A new box. Reusing a box with `get_or_create` adds no event. |
| `box.start` | An explicit or implicit VM boot. Reconnecting to a running VM adds no start. |
| `box.exec` | The guest accepts an execution. Running a box's main command adds no separate execution. |
| `box.exec.completed` | The first observed exit, with its matching event ID, duration in milliseconds and exit code. A signal has a negative code. |
| `box.stop` | An active VM stops by request, exit, runtime shutdown or forced removal. |
| `box.remove` | A box is removed by request or automatically. |
| `box.snapshot.create` | A snapshot is created. |
| `box.clone` | One event for each new copy, with the copy's own reference. |

A failed operation can report `success: false` without the error text. An accepted command that
exits with code 2 produces a successful `box.exec` and a failed `box.exec.completed`. A cancelled
wait alone cannot establish the exit code.

Commands, arguments, input, output, command environment variables, file paths, image names,
original resource IDs, account names and diagnostic text stay out of the payload and event queue.
The local mapping from box IDs to random references is separate and is cleared on removal.

## Delivery and retention

An idle sender immediately sends even one event. Each home has at most one request in flight.
A batch contains up to 50 events and 64 KiB of JSON with the same original context. After a
temporary failure, eligible events can join the retry. Event IDs stay the same across retries,
batch splits and restarts so the receiver can identify duplicates.

The runtime keeps a local queue in `telemetry.sqlite3` under the home. Pending events expire after
24 hours or five delivery attempts. Expired records are cleaned up while running and on the next
startup. The queue holds up to 2,048 events. The installation ID persists across restarts and
preference changes. The proposed receiver retention period for event details is 30 days. The
receiver controls that policy.

Disk writes and network requests proceed independently. Each batch gets one write attempt.
Normal shutdown waits up to **100 ms total** for both, including any requests already in flight.
A full queue, a forced exit or an unconfirmed upload combined with a failed write can leave gaps.
Use local audit records when a complete history is required.

## Usage protocol v4

The replacement protocol uses a separate endpoint, `POST /v1/sdk-usage`.
The existing event sender and its 202 receipt are incompatible with this
contract. Do not redirect old queues to the new endpoint.

```text
successful public call ──► daily counts ──► periodic snapshot ─┐
first active call ───────► active_today + older backlog ─────┼─► 204 after commit
Box lifecycle ───────────► sampled events ───────────────────┘
```

The [feature registry](../../src/boxlite/src/telemetry/usage/features.tsv)
assigns each client feature a permanent one-based line number. Append new
rows only.

A activates daily usage, Q counts a query, and O counts an explicit
option of a successful call. Registering a key does not enable collection.

A system user shares one random UUID across backends. Each of CLI, Python,
Node.js, Go, Rust and C can send one first-use marker per UTC day. A Go call
through C belongs to Go.

CLI uses `source=cli` and `cli_version`, omitting
SDK fields. The service counts distinct UUIDs in each requested dimension.
The following example combines Python Cloud activity with earlier local use.

```json
{
  "v": 4,
  "installation_id": "919b7c32fa584bfeb3ed90f5cf3f07ee",
  "active_today": {
    "day": "2026-12-26",
    "source": "sdk", "sdk": "python", "sdk_version": "0.17",
    "runtime_version": "0.17", "backend": "cloud", "ci": "no"
  },
  "pending_days": [
    {
      "day": "2026-12-22",
      "series_id": "bc7896a249eb413993deb4535af0e5fc",
      "source": "sdk", "sdk": "python", "sdk_version": "0.17",
      "runtime_version": "0.17", "backend": "local", "ci": "no",
      "counts": {
        "box.create": 1, "opt.create.bind": 1,
        "execution.start": 5, "opt.exec.async": 5,
        "file.upload": 1, "snapshot.create": 1,
        "sdk.codebox.run_script": 2, "box.list": 3
      }
    }
  ],
  "events": [
    {
      "event_id": "0c4ef770-74c3-418a-b33f-c08a48c54d82",
      "event": "box.exec",
      "timestamp": "2026-12-22T12:05:00.000Z",
      "source": "sdk", "sdk": "python", "sdk_version": "0.17",
      "runtime_version": "0.17", "backend": "local", "ci": "no",
      "box_ref": "3c6c0bc4-8ddd-419a-966d-850a7e836dda",
      "success": true
    }
  ]
}
```

Periodic uploads omit `active_today`. A series belongs to one day and set
of dimensions. Merge cumulative counts by maximum per UUID, day, series and
key.

Historical A counts can recover a missed active day. Events never
activate a user. Deduplicate them by UUID and event ID.

Only box.create, box.start, box.exec, box.exec.completed, box.stop,
box.remove, box.snapshot.create and box.clone can produce traces.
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

A counter file stores one UTC day's totals for one series. Each update
checks the registered key, takes the user lock, and maps a fixed-size
file. Independent destinations use separate queues.

The trace journal uses a private random seed to derive a stable Box
reference within a resource namespace. Incomplete JSONL lines are skipped
during recovery. The client caps each active segment at 16 MiB.

At UTC midnight the next write selects a new series. Pending days remain
eligible regardless of time offline. Acknowledging a snapshot of 100
while the live count reaches 120 leaves 120 eligible for the next upload.

First use requests bypass the interval. With a six-hour period, Python
at 09:00 and CLI at 10:00 each trigger a first-use request. The next
shared snapshot is due at 15:00 UTC.

The sender checks the destination and opt-out again before sending.
Redirects and automatic HTTP retries are disabled. A timeout, lost
response or non-204 status leaves the snapshot pending.

Build the helper with `make build:telemetry`. Release runtimes include
`boxlite-telemetry-upload`. A missing helper leaves pending records on disk.
It never re-executes a host Python, Node.js or Go program.
