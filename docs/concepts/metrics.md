# Metrics

BoxLite provides comprehensive metrics at runtime and per-Box levels.

## Architecture

```text
┌─────────────────────────────────────────┐
│            RuntimeMetrics               │
│  ┌─────────────────────────────────┐   │
│  │  AtomicU64 counters & gauges    │   │
│  │  - boxes_created_total          │   │
│  │  - boxes_failed_total           │   │
│  │  - boxes_stopped_total          │   │
│  │  - total_commands_executed      │   │
│  │  - total_exec_errors            │   │
│  │  - warm_pool_hits_total         │   │
│  │  - warm_pool_misses_total       │   │
│  │  - warm_pool_fallbacks_total    │   │
│  │  - warm_pool_size (gauge)       │   │
│  │  - warm_pool_evictions_total    │   │
│  └─────────────────────────────────┘   │
└─────────────────────────────────────────┘
           │
           ▼
┌─────────────────────────────────────────┐
│            BoxMetrics (per-Box)         │
│  - cpu_time_ms                          │
│  - memory_usage_bytes                   │
│  - exec_count                           │
│  - network_bytes_sent                   │
│  - network_bytes_received               │
└─────────────────────────────────────────┘
```

## Warm pool metrics

When `BoxliteOptions::warm_pool` is enabled, `RuntimeMetrics` exposes five read-only
`AtomicU64` accessors (all stay `0` when the warm pool is disabled):

| Method | Kind | Meaning |
| --- | --- | --- |
| `warm_pool_hits_total()` | Monotonic counter | Claimed warm VMs admitted to Stage 2 container initialization |
| `warm_pool_misses_total()` | Monotonic counter | Eligible starts that fell back to cold boot (uncached image, empty pool, or failed probe) |
| `warm_pool_fallbacks_total()` | Monotonic counter | Ineligible starts that bypassed the warm pool while enabled (including stopped-box restarts, local image cache lookup errors, and spec key construction failures) |
| `warm_pool_size()` | Instantaneous gauge | Current number of idle warm VMs across all spec keys (may increase or decrease) |
| `warm_pool_evictions_total()` | Monotonic counter | Idle warm VMs evicted by TTL expiry, failed health probes, LRU capacity limits, `mark_claimed` failures, or shutdown draining |

## Guest boot duration

The per-box `guest_boot_duration_ms` metric measures how long it takes to connect
to the guest during a cold boot. It measures the connection step, not the full
box startup, and is omitted when reattaching to an already running box.

## Design principles

- **Lock-free**: Uses `AtomicU64` for concurrent updates without synchronization
- **Low overhead**: Metrics collection doesn't impact Box performance
- **Hierarchical**: Runtime-wide aggregates + per-Box details
