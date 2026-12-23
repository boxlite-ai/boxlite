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

## Open-loop capacity probes

Run `make cp-load-test` for the offline example tests and `make cp-load-build` for
the release binaries. The commands below run from the repository root. Use a
dedicated machine with a local disk and run one scenario at a time. These
examples create synthetic records and can saturate a small system.

The default scenario offers one million items in 60 seconds. A batch of 100
items is one HTTP request where the protocol supports it. The HTTP create
and object metadata cases issue one request per item. Record the offered
count, successes by the deadline, later completions, errors, admission
rejections and unsent work separately. Latency is measured from the scheduled
arrival of successful work. Never use a low latency percentile to excuse drops.

`CP_OFFER_MS=59000` schedules the whole volume in 59 seconds and leaves one
second inside the same deadline for replies. Record this setting with every
comparison. The RPC transport probe uses the full window. The Collector probe
defaults to 59000. Build once before launching multiple processes. Align
their start times and report the slowest process along with the total. Separate
processes here run separate backends and use separate SQLite databases.

| Make invocation | What runs |
| --- | --- |
| `make cp-load CP_LOAD=rpc_load` | Ten pools and four loopback tarpc peers, 32 orders per submission, synthetic ACK and STARTED |
| `make cp-load CP_LOAD=http_load` | Individual authenticated requests to Hyper, an in-memory create handler and response checks |
| `make cp-load CP_LOAD=runner_load` | One local SQLite WAL with full synchronization, zero simulated startup delay, capacity receipts and reopen checks |
| `make cp-load CP_LOAD=commerce_load CP_LOAD_ARGS='usage 5000 1 32'` | Commerce usage or `snapshot` batches |
| `make cp-load CP_LOAD=clickhouse_load CP_LOAD_ARGS='5000 1 32'` | Read synthetic RowBinary rows for a trace with the official ClickHouse client |
| `make cp-load CP_LOAD=telemetry_load CP_LOAD_ARGS='5000 1 32'` | Export logs, spans and gauges to an in-process recorder |
| `make cp-load CP_LOAD=http_batch_load CP_LOAD_ARGS='5000 1 32'` | Send batches of synthetic JSON items |
| `make cp-load CP_LOAD=storage_load CP_LOAD_ARGS='5000 1 64'` | Read single-object metadata |
| `make cp-demand-load` | One complete million-row backlog in memory with a fixed clock, no cloud provisioning |

Set `CP_HTTP_ITEMS` for `http_load` or `CP_RUNNER_ITEMS` for `runner_load` per process. The
supported counts are 1000000, 500000, 250000, 125000, 62500, 31250, 25000 and 15625.
Use `TMPDIR` on a real disk when comparing Runner durability.
`CP_RUNNER_INFLIGHT` limits concurrent batches per process. The default is
eight batches. The product of this limit and batch size cannot exceed 512
starts. Report both settings when comparing different process counts.

The five examples from `commerce_load` through `storage_load` use in-process
receivers. Their optional numbers specify items, seconds and concurrency.
Commerce takes a required first argument, either `usage` or `snapshot`.
The first four examples in that group require multiples of 100 items.
`http_batch_load` posts a JSON array to its recorder. Use `http_load` to test
the API's individual Box creation requests.

### Dedicated services

For `alloydb_load` and `valkey_load`, `CP_LOAD_INFLIGHT` bounds outstanding
requests across the driver. It defaults to 4096 and accepts 1 through 16384.
Each lifecycle writer also uses this bound for its admission queue. Changing
it can absorb temporary stalls at the cost of memory and tail latency.

Never point a probe at shared infrastructure or an existing business database.
The commands do not provision or remove cloud infrastructure. Supply secrets
through the environment of the test process, keep them out of shell history
and remove the disposable services after the test.

- For `alloydb_pool` and `alloydb_load`, forward a private PostgreSQL 16 primary
  to 127.0.0.1 port 15439. Set `CP_DATABASE_URL` with a user, a database named
  `cp_probe_` followed by 8 to 32 lowercase hex characters, and only the
  query `sslmode=require`. This requires encryption but does not verify server
  identity. The pool test holds two connections and waits ten seconds for a
  third. The load test creates and drops its own schema. Use
  `ALLOY_SECONDS=3 make cp-load CP_LOAD=alloydb_load` for 50000 requests.
  The full run defaults to ten writers and up to 512 rows per transaction.
  `ALLOY_WRITERS` accepts 10 or 15. Each writer has one SQLx connection.
- For `valkey_load`, set `CP_VALKEY_URL=redis://127.0.0.1:6379` to a dedicated
  Envoy listener. Use `CACHE_SECONDS=3` for the short check. Select
  `CACHE_MODE=pipeline` or `CACHE_MODE=lua`. The latter reserves and compensates
  within the same slot. Each run checks its counters, ledger and cleanup.
- For `otel_load`, supply `CP_CLICKHOUSE_PASSWORD` for the disposable
  `cp_test` user. The default loopback ports are 4318 for the Collector and 8123
  for the dedicated ClickHouse `otel` database. To use an isolated local project
  with dynamic ports, start `make cp-local-up CP_GROUP=clickhouse` and run
  `python3 -B src/apps/local/with_endpoints.py make cp-load CP_LOAD=otel_load CP_LOAD_ARGS=2`.
  This sets `CP_OTLP_CLICKHOUSE_URL` and `CP_CLICKHOUSE_URL` on loopback.
  Stop the project with `make cp-local-down` after the measurement. Run
  `make cp-load CP_LOAD=otel_load CP_LOAD_ARGS=2` for two exporter workers.
  Use `CP_LOAD_ARGS='8 create'` for one audit and seven fully sampled stages per
  operation, or `CP_LOAD_ARGS='8 peak'` for five synthetic request audits and seven
  stages. Each worker models an API exporter and, for these two profiles, a
  Runner exporter. All send to the same Collector. The default profile produces
  one stage and no audit. The `mixed` profile adds one audit to that baseline.
  The generator offers one million operations over 59 seconds. At 60 seconds
  the probe checks row deltas, then rechecks after drain and verifies exact
  event and operation counts for this run. No VMs are started by the generator.
  Compare the changes in row counts for all three signals. No other process
  may write during the measurement. The probe reads back one correlated
  trace, and leaves all records for inspection until the service is removed.
- The separate `cloud_roundtrip` smoke check accesses real endpoints only
  with explicit opt-in and short-lived credentials. See
  [its entry point](examples/cloud_roundtrip.rs) for the required fresh
  GCS bucket. Run it once, then remove the object and bucket.

A passing component probe establishes only that boundary. It cannot establish
the rate of a combined control plane, a real VMM, managed failover or the
minimum hardware for production.

### Multi-host Runner load

Run `make cp-load-build` first. On each test host choose two writable directories
on dedicated local disks. The following command runs one host's share of the
million-item test. Set `START` to the same future Unix second on each host.
Use synchronized clocks. For three hosts use 14, 13 and 13 processes. For two
hosts use 20 each. For a single host omit `--start $START` and use 40 processes.

```sh
make -s cp-runner-load CP_RUNNER_ARGS="--processes 14 --start $START /mnt/disk0 /mnt/disk1"
```

The launcher alternates disks and gives each process two Tokio workers,
25,000 items, 10 items per RPC, 32 outstanding batches and a 59-second
offering interval. Each process starts its 60-second timer after initialization.
The JSON records launch timestamps, exit codes and individual reports. Check
the launch spread across hosts. Require all hosts to pass and the sum of
`on_time_items` to reach one million. Each process owns a separate SQLite
database and capacity receiver, with no cross-host dispatch or real VM startup.
