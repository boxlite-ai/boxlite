# Local component baseline

Run this harness alone. Wait for other builds, tests and benchmarks to finish first.
It uses a dedicated Compose project with the lifecycle migration installed.

```sh
make cp-local-up CP_GROUP=autoscaler
make cp-bench CP_CONCURRENCY=16 CP_WARMUP=256 CP_COUNT=4096
make cp-local-down
```

The driver selects a new directory in the system temporary directory. To choose another
location set `CP_BENCH_DIR` to a new path outside the worktree. The run records the
commit, dirty paths, toolchain, lockfile, container versions and machine limits.
Each scenario has a CSV with nanosecond timings and a diagnostic log.
`summary.json` reports nearest-rank percentiles, throughput, failed, unconfirmed and
unsent counts. A failed warmup or measurement makes the command fail.

| Pair | Work per request |
| --- | --- |
| http / tower | Hyper echoes 128 bytes, with or without Tower concurrency and timeout layers |
| rpc / rpc-double | One multiplexed tarpc connection carries a 128-byte item with one reply or separate ACK and STARTED reports |
| sql / sql-batch | SQLx commits 1 or 32 lifecycle rows per transaction using a four-connection pool |
| pipeline / lua | Envoy forwards eight increments of one key, in one pipeline or one Lua evaluation |

The harness uses four Tokio worker threads and a fixed number of closed-loop clients.
The simulated runtime adds zero delay. Each pair runs sequentially. The scheduler
queue metric measures the interval from yielding a runnable request until dispatch.
The connection-wait metric includes driver permit acquisition, plus SQLx transaction
acquisition or RPC pool checkout where available. Reqwest internal socket setup and
redis-rs execution remain in total time. Request throughput counts successful batches
per second. Item throughput multiplies that rate by rows or operations per batch.

CPU percentage is process CPU time during measurement divided by wall time, where
100% means one logical CPU. RSS is the process high-water mark including warmup.
The client and local application server share one process without CPU pinning.
Container resource usage is outside these process counters. This baseline does not
reproduce the historical eight-server-core and four-generator-core arrangement or
predict production capacity.
