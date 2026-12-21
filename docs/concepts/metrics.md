# Metrics

BoxLite provides metrics at both runtime and per-Box levels.

## Architecture

```text
RuntimeMetrics (host-side atomic counters)
  - boxes_created_total
  - boxes_failed_total
  - boxes_stopped_total
  - num_running_boxes
  - total_commands_executed
  - total_exec_errors

BoxMetrics (per-Box live snapshot)
  ├─ Guest GetMetrics RPC (vsock:2695, 2s timeout)
  │    ├─ cpu_percent          ← container cgroup v2 cpu.stat delta ÷ effective CPU quota
  │    ├─ memory_bytes         ← guest /proc/meminfo (MemTotal - MemAvailable)
  │    ├─ memory_total_bytes   ← guest /proc/meminfo (MemTotal)
  │    └─ disk_{used,total}_bytes ← statvfs on shared_rootfs (Disk strategy only)
  ├─ Host gvproxy GET /stats (2s timeout)
  │    ├─ network_bytes_sent       (host → guest; Box RX)
  │    ├─ network_bytes_received   (guest → host; Box TX)
  │    ├─ network_tcp_connections  (ESTABLISHED)
  │    └─ network_tcp_errors       (failed connection attempts)
  └─ Execution & boot timing metadata (host-side storage)
```

## Collection semantics

- **Read-only, never wakes boxes**: `metrics()` attaches only to a box whose status is `Running` (via `existing_live_state()`). Querying a `Configured`, `Stopped`, or `Paused` box returns `InvalidState` (`409 Conflict` over HTTP) without starting or resuming the VM.
- **CPU percentage**: The guest keeps one previous valid sample per container. Each request reads `cpu.stat` and the guest monotonic clock without sleeping. The guest divides CPU time used by the time available under `cpu.max`, falling back to the configured quota (including `max_cpu_time`) and then the online CPU count. Single-shot `boxlite stats` samples twice (~250 ms apart) to show instantaneous CPU%; `boxlite stats -s` uses its 1-second refresh interval. Missing cgroup v2 controllers leave `cpu_percent` absent (`N/A`) rather than falling back to guest-wide `/proc/stat`.
- **Memory**: Measured inside the guest from `/proc/meminfo` as `memory_bytes = MemTotal - MemAvailable` and `memory_total_bytes = MemTotal`, excluding reclaimable page cache while accounting for guest kernel and container memory.
- **Disk**: Measured via `statvfs` on the container's `shared_rootfs` mount only for the `Disk` rootfs strategy. Non-`Disk` strategies leave `disk_used_bytes` and `disk_total_bytes` absent (`N/A`).
- **Network direction**: `network_bytes_sent` preserves host-to-guest semantics (Box RX), and `network_bytes_received` preserves guest-to-host semantics (Box TX). CLI `boxlite stats` displays them as `Net RX` and `Net TX`.
- **Nullability and legacy guest degradation**: Missing metrics (`None` / JSON `null` / `N/A`) are strictly distinguished from genuine `0` readings across Rust, C (`boxlite_box_metrics_v2` / `CBoxMetricsV2.valid_mask`), Go (`BoxMetrics.*Valid` and nullable disk pointers), Python, Node.js, `boxlite serve`, and Runner HTTP responses. Legacy guests that return `UNIMPLEMENTED` for `GetMetrics` degrade CPU, memory, and disk to `N/A` while keeping host network metrics available.

## How a read works

The host checks that the Box is running before contacting either source.
It collects both snapshots concurrently so a slow network query does not
delay the start of guest sampling.

```mermaid
flowchart LR
    read["metrics()"] --> state{"Running?"}
    state -->|No| reject["HTTP 409"]
    state -->|Yes| guest["Guest.GetMetrics"]
    state -->|Yes| net["gvproxy /stats"]
    guest -->|CPU percentage, memory, disk| result["BoxMetrics"]
    net -->|Network| result
    host["Host counters and timings"] --> result
```

The host sends a sampling window ID with each read and changes it before
resuming the VM or when attaching a new live handle. The guest returns no
percentage on the first valid read in a window. The host ignores CPU results
from a previous window. If a guest returns only raw counters, CPU remains
unavailable while memory and disk readings still work.

For example, 62.5 ms of CPU time in 250 ms with a 0.5-core
quota uses 50% of the available 125 ms. A missing sample leaves the last
valid baseline intact. A counter reset or VM resume starts a fresh window.

## Verifying live metrics

The [REST integration tests](../../apps/e2e/cases/test_box_metrics.py) compare
each running Box's baseline with readings taken under load or after a transfer.
Each sample travels through the Python SDK, API and Runner. Execution counters
alone cannot detect a missing Guest RPC because the host maintains them.

| Source | Workload | Expected change |
| --- | --- | --- |
| Container CPU | Hash a buffer continuously after the guest signals readiness | At least one sampling window reports CPU above 0% and at most 100% |
| Guest memory | Keep 64 MiB of touched memory alive | Used memory grows by at least 32 MiB |
| Disk rootfs | Write and sync a 16 MiB temporary file under `/workspace` | Used space grows by at least 8 MiB |
| gvproxy | Complete an outbound HTTP request from a separate Box | Both byte counters increase |

The guest signals readiness after writing and syncing the file. The test
then starts a fresh sampling interval and checks up to four times, 250 ms
apart, to allow for scheduling delays. It releases the workload over stdin
after sampling. The memory and disk thresholds allow for background changes.
Both capacities must stay constant, and usage must stay within each capacity.

Run on the [local E2E stack](../../apps/e2e/README.md) with the current SDK,
Runner and Guest, cgroup v2 CPU accounting, disk-backed storage and outbound
access to the suite's `BOXLITE_E2E_EGRESS_ALLOWED_URL` probe.

```sh
make test:e2e E2E_ARGS=cases/test_box_metrics.py
```

## Guest boot duration

The per-box `guest_boot_duration_ms` metric measures how long it takes to connect
to the guest during a cold boot. It measures the connection step, not the full
box startup, and is omitted when reattaching to an already running box.
