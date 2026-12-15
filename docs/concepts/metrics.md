# Metrics

BoxLite provides comprehensive metrics at runtime and per-Box levels.

## Architecture

```text
┌─────────────────────────────────────────┐
│            RuntimeMetrics               │
│  ┌─────────────────────────────────┐   │
│  │  AtomicU64 counters (lock-free) │   │
│  │  - boxes_created                │   │
│  │  - boxes_destroyed              │   │
│  │  - total_exec_calls             │   │
│  │  - total_bytes_transferred      │   │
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

## Guest boot duration

The per-box `guest_boot_duration_ms` metric measures how long it takes to connect
to the guest during a cold boot. It measures the connection step, not the full
box startup, and is omitted when reattaching to an already running box.

## Design principles

- **Lock-free**: Uses `AtomicU64` for concurrent updates without synchronization
- **Low overhead**: Metrics collection doesn't impact Box performance
- **Hierarchical**: Runtime-wide aggregates + per-Box details
