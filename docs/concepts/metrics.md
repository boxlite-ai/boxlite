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
  ├─ Host CPU accounting → cpu_percent
  ├─ Guest GetMetrics RPC (vsock:2695, 2s timeout)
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
- **CPU percentage** measures the CPU time charged to the Box on the host between two valid reads, divided by elapsed time and effective cores, capped at 100%. Single-shot `boxlite stats` retries after about 250 ms when the first read has no percentage.
- **Memory**: Measured inside the guest from `/proc/meminfo` as `memory_bytes = MemTotal - MemAvailable` and `memory_total_bytes = MemTotal`, excluding reclaimable page cache while accounting for guest kernel and container memory.
- **Disk**: Measured via `statvfs` on the container's `shared_rootfs` mount only for the `Disk` rootfs strategy. Non-`Disk` strategies leave `disk_used_bytes` and `disk_total_bytes` absent (`N/A`).
- **Network direction**: `network_bytes_sent` preserves host-to-guest semantics (Box RX), and `network_bytes_received` preserves guest-to-host semantics (Box TX). CLI `boxlite stats` displays them as `Net RX` and `Net TX`.
- **Missing values** appear as `None`, JSON `null` or `N/A` depending on the interface. C callers can use `CBoxMetricsV2.valid_mask` to distinguish missing values from zero.
- **Go** keeps existing numeric fields at zero when unavailable. `MemoryTotalBytes`, `DiskUsedBytes` and `DiskTotalBytes` are nil when unavailable. Runner preserves JSON `null` for missing resource readings.
- **Legacy guests** that return `UNIMPLEMENTED` for `GetMetrics` leave memory and disk unavailable. Host CPU and network metrics can still be collected.

## How a read works

The host checks that the Box is running, then reads CPU time, guest resources and network statistics concurrently.

```mermaid
flowchart LR
    read["metrics()"] --> state{"Running?"}
    state -->|No| reject["HTTP 409"]
    state -->|Yes| guest["Guest.GetMetrics"]
    state -->|Yes| net["gvproxy /stats"]
    guest -->|Memory, disk| result["BoxMetrics"]
    state -->|Yes| cpu["Host CPU time"]
    cpu -->|CPU percentage| result
    net -->|Network| result
    host["Host counters and timings"] --> result
```

On Linux, the host checks that the recorded PID belongs to the Box cgroup
and reads its cumulative `cpu.stat` usage. This includes vCPU execution and
work charged to shim and device threads in that group. I/O wait and work
charged elsewhere do not count. The denominator uses `cpu.max` when finite
and the configured CPU count otherwise. Missing Box accounting yields `N/A`.
On macOS, the host reads the shim process's user and system CPU time and
uses the configured CPU count.

Each live Box shares a baseline across callers. The first read after start,
reattachment or resume establishes the baseline and returns no percentage.
The host discards late samples from earlier windows. Idle intervals report
0%. A change in effective cores also starts a new interval.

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
| Host Box CPU | Hash a buffer continuously after the guest signals readiness | At least one sampling window reports CPU above 0% and at most 100% |
| Guest memory | Keep 64 MiB of touched memory alive | Used memory grows by at least 32 MiB |
| Disk rootfs | Write and sync a 16 MiB temporary file under `/workspace` | Used space grows by at least 8 MiB |
| gvproxy | Complete an outbound HTTP request from a separate Box | Both byte counters increase |

The guest signals readiness after writing and syncing the file. The test
then starts a fresh sampling interval and checks up to four times, 250 ms
apart, to allow for scheduling delays. It releases the workload over stdin
after sampling. The memory and disk thresholds allow for background changes.
Both capacities must stay constant, and usage must stay within each capacity.

Run on the [local E2E stack](../../apps/e2e/README.md) with the current SDK,
Runner and Guest, host Box CPU accounting, disk-backed storage and outbound
access to the suite's `BOXLITE_E2E_EGRESS_ALLOWED_URL` probe.

```sh
make test:e2e E2E_ARGS=cases/test_box_metrics.py
```

## Guest boot duration

The per-box `guest_boot_duration_ms` metric measures how long it takes to connect
to the guest during a cold boot. It measures the connection step, not the full
box startup, and is omitted when reattaching to an already running box.
