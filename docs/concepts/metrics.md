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
  ├─ Guest GetMetrics RPC (vsock:2695, stateless, 2s timeout)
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
- **CPU percentage**: The guest RPC is stateless and never sleeps. `BoxImpl` retains the previous valid `(usage_usec, collected_at_monotonic_ns)` sample per live VM run and computes `cpu_percent` normalized by effective fractional CPU quota (`cpu.max` or configured `cpus` / `max_cpu_time`). Quiesce/pause (`SIGSTOP`/`SIGCONT`) resets the baseline on resume so rates are never computed across a pause window. Single-shot `boxlite stats` samples twice (~250 ms apart) to show instantaneous CPU%; `boxlite stats -s` uses its 1-second refresh interval. Missing cgroup v2 controllers leave `cpu_percent` absent (`N/A`) rather than falling back to guest-wide `/proc/stat`.
- **Memory**: Measured inside the guest from `/proc/meminfo` as `memory_bytes = MemTotal - MemAvailable` and `memory_total_bytes = MemTotal`, excluding reclaimable page cache while accounting for guest kernel and container memory.
- **Disk**: Measured via `statvfs` on the container's `shared_rootfs` mount only for the `Disk` rootfs strategy. Non-`Disk` strategies leave `disk_used_bytes` and `disk_total_bytes` absent (`N/A`).
- **Network direction**: `network_bytes_sent` preserves host-to-guest semantics (Box RX), and `network_bytes_received` preserves guest-to-host semantics (Box TX). CLI `boxlite stats` displays them as `Net RX` and `Net TX`.
- **Nullability and legacy guest degradation**: Missing metrics (`None` / JSON `null` / `N/A`) are strictly distinguished from genuine `0` readings across Rust, C (`boxlite_box_metrics_v2` / `CBoxMetricsV2.valid_mask`), Go (`BoxMetrics.*Valid` and nullable disk pointers), Python, Node.js, `boxlite serve`, and Runner HTTP responses. Legacy guests that return `UNIMPLEMENTED` for `GetMetrics` degrade CPU, memory, and disk to `N/A` while keeping host network metrics available.

## Guest boot duration

The per-box `guest_boot_duration_ms` metric measures how long it takes to connect
to the guest during a cold boot. It measures the connection step, not the full
box startup, and is omitted when reattaching to an already running box.
