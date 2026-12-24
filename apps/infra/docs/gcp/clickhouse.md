## TL;DR

GCP hosts optional ClickHouse on Compute Engine with retained Hyperdisk and exposes ClickStack through Private Service Connect.

# GCP observability and ClickHouse

[Cloud guide](README.md) · [Infrastructure index](../../README.md)

Follow the shared [backend configuration](../clickhouse.md#select-a-backend)
and [ingestion checks](../clickhouse.md#verify-ingestion-and-queries).
Platform stdout/stderr, load-balancer health and cloud logs remain in Cloud Logging.

## Managed credentials

The shared `_PASSWORD_SECRET_ARN` keys use `projects/<project>/secrets/<secret>` in the stage's project,
optionally followed by `/versions/<version>`; omission selects `latest`. A pinned version makes rotation
an explicit deployment input. Check runtime grants and restart/rollout behavior for either form.

## Self-hosted lifecycle

| Concern | Behavior |
| --- | --- |
| Hosting | New VMs use the configured N4 size, a boot disk and a separate retained Hyperdisk Balanced data disk. After an external resize, refresh the stack so updates preserve the new machine type. |
| Setup | Startup mounts the disk, installs ClickHouse and applies schema/users |
| Rotation/schema | Requires the appropriate startup/reconciliation cycle; apply alone is insufficient evidence |
| Queries | API and collector use Direct VPC egress to TCP 8123 |

## ClickStack publication

Self-hosted GCP ClickHouse also creates an internal passthrough load balancer and PSC service
attachment. The consumer endpoint and ClickStack UI belong to the separate Backoffice stack.
The current producer accepts endpoints from its own project. Connection acceptance and
reader-secret access are distinct: `CLICKSTACK_CONSUMER_ACCOUNT` grants
the named service account reader-secret access; it does not itself create a consumer endpoint.
See [publication source](../../mdeploy/stack/providers/gcp/clickstack.ts) and the full [data-path graph](architecture.md#gcp-runtime-and-data-paths).

A changed startup script recreates the VM under the same name, and Compute Engine removes
the deleted VM from the balancer's unmanaged instance group. The `ClickStackMembership`
command, keyed on the VM's id, adds the new VM back in the same deploy; a VM already listed
is left alone. It runs `gcloud`, so the deploy needs `gcloud` authenticated as the deployer.

## Verify the result

Check tables, collector insertion and the API's distinct reader path. A healthy VM is insufficient.
Verify ingestion and queries after each deployment. After a VM replacement, also confirm that
`gcloud compute backend-services get-health <app>-<stage>-clickstack --region <region>`
lists the VM as `HEALTHY`; a result listing no instance means the group lost it.
See [retained data precautions](../clickhouse.md#retained-data) before changing backend mode or removing disks.

Sources: [ClickHouse provider](../../mdeploy/stack/providers/gcp/clickhouse.ts),
[ClickStack publication](../../mdeploy/stack/providers/gcp/clickstack.ts).

## Runtime and shim diagnostics

Runtime and shim collection is off by default. Set `RUNNER_INTERNAL_LOGS_ENABLED=true`
in the stage's `runner` environment group and deploy the Runner policies. Only
the exact value `true` with an active ClickHouse writer enables the GCP reader.
The stage name has no effect. From `apps/infra`, for example:

```sh
npm run mstage env set -- --stage dev RUNNER_INTERNAL_LOGS_ENABLED=true
```

New hosts install `boxlite-runner-logs.service` after Runner startup. Set the
flag to `false` and redeploy to stop and disable that service through OS Config.
This stops file collection, gvproxy field extraction and forwarding from the
reader. Runner SDK logging, local log writers, central routing and tables stay
in place. The binary, offsets and disk queue remain on the host. In-flight
requests can still arrive and pending data can be sent after re-enabling.
The installer verifies the pinned Linux amd64 Collector archive. Allow HTTPS access to GitHub
release downloads. Check `systemctl status boxlite-runner-logs` and
`journalctl -u boxlite-runner-logs` independently of the Runner.

Before activating a managed backend, provision `otel.otel_internal_logs` with the
`otel.otel_logs` schema and retention. GCP self-hosted startup creates the table and
OS Config reconciles its TTL. Review database-wide grants and keep this table out of
tenant roles. The internal marker selects a route and does not authenticate a caller.
Deploy the central image and verify the internal route before installing readers.

In ClickStack, add an internal log source for `otel.otel_internal_logs`. Find the
Runner event mapping the public Box ID to its runtime ID. Narrow the time window
and use the Runner name to include runtime events with no Box association.

```sql
SELECT Timestamp, ServiceName, SeverityText, LogAttributes['runtime_id'], Body
FROM otel.otel_internal_logs
WHERE Timestamp > now() - INTERVAL 15 MINUTE
  AND ResourceAttributes['host.name'] = {runner:String}
  AND (ServiceName = 'boxlite-runtime' OR LogAttributes['runtime_id'] = {runtime_id:String})
ORDER BY Timestamp
```

The reader skips existing bytes on first discovery at startup. It follows new daily
files and saves offsets under `/var/lib/boxlite-runner-logs`.

The 256 MiB queue bound counts serialized requests. Database overhead and
offsets need extra disk space. A full queue pauses reading.

Rotation can delete unread data and a restart can replay an entry.
Stopping the service preserves state. Keep the state directory across
upgrades.

A receiver with no saved file offsets starts at the end of existing
files, so it can skip logs written while it was stopped. Disable reconciliation
before a manual rollback and stop readers before reverting central routing.

Treat the queue and table as sensitive. The reader masks credential values and
recognized diagnostic excerpts. On guest readiness timeout, the runtime logs
the console path and byte count and leaves guest output in the local console file.

Upgrade the runtime on each Runner. Older runtimes can copy guest output into
diagnostics, where a timestamp and severity can make the reader treat a guest
line as a separate record. Updating the reader alone cannot prevent this.

Inspect the local fallback count at `127.0.0.1:9464/metrics` and compare real
multiline records with the original files before expanding a rollout.

### Inspect gvproxy memory and activity

Each network-enabled shim running gvproxy can emit an INFO sample every 30 seconds.
The reader keeps the sanitized body and copies five decimal values into
`LogAttributes` on the same row. A missing or malformed value stays absent.
Short-lived shims can exit before their first sample.

```sql
SELECT Timestamp,
       toUInt64OrNull(LogAttributes['gvproxy.heap_alloc_mb']) AS heap_mib,
       toUInt64OrNull(LogAttributes['gvproxy.sys_mb']) AS sys_mib,
       toUInt64OrNull(LogAttributes['gvproxy.goroutines']) AS goroutines,
       toUInt64OrNull(LogAttributes['gvproxy.num_gc']) AS gc_total,
       toUInt64OrNull(LogAttributes['gvproxy.cgo_calls']) AS cgo_total
FROM otel.otel_internal_logs
WHERE Timestamp > now() - INTERVAL 1 HOUR
  AND ServiceName = 'boxlite-shim'
  AND ResourceAttributes['host.name'] = {runner:String}
  AND LogAttributes['runtime_id'] = {runtime_id:String}
  AND mapContains(LogAttributes, 'gvproxy.heap_alloc_mb')
ORDER BY Timestamp
```

Memory values describe the embedded Go runtime in whole MiB. GC and cgo counts
are cumulative within a process and can reset when the shim restarts.
These fields stay in the internal log table and produce no OTLP metrics.

### Run the diagnostic log E2E tests

Run `make test:e2e:runner-logs` on a Linux development host with writable
`/dev/kvm`, a systemd user session, Node.js 22 and npm. Put these executables
on `PATH` using absolute directories.

- `boxlite-runner` with its bundled runtime and shim (tested with v0.17.0)
- `otelcol-contrib` v0.144.0 and `clickhouse` 25.8
- `boxlite-otel-collector` built from this checkout using
  `apps/otel-collector/builder-config.yaml`

The tests pull `docker.io/library/alpine:3.21`. To use a mirror, set
`RUNNER_LOG_IMAGE` to a tagged Alpine image and, for a local HTTP registry,
set `INSECURE_REGISTRIES` to its host and port. The mirror must reject unknown
tags so the failed pull produces a real runtime error.

The first case starts a Box and checks its metrics, then requests a missing tag.
It compares local timestamps and severities against the internal table and checks
the ordinary table separately. It enables networking and waits for a real
gvproxy sample to check all five attributes against the shim log.
The second case keeps the central Collector
offline, waits for queue admission, kills the reader and moves the source files
out of its globs. Only the persistent queue can supply the records after restart.

Both Box cases start the reader before Runner and allow the initial scan to finish.
Records written before that scan can be skipped by `start_at: end`. These tests
use temporary local services and do not check cloud rollout ordering, tenant
credentials or ClickStack permissions.

Three more cases exercise the log pipeline without a VM.

- With the central Collector offline, check the persisted queue for masked
  authorization, cookie, URL and stderr records. Hide the files and verify
  replay into ClickHouse without any of the synthetic secret values.
- Run the disable policy with a test-only service controller that stops the
  child reader. Check ordinary OTLP delivery while it is stopped and internal
  delivery after restart. Saved offsets may allow catch-up after restart.
- Give the real BoxLite exporter a loopback configuration API and OTLP sink.
  Send ordinary, internal and ordinary requests with one test token. Check
  both ordinary deliveries and verify that the internal marker appears only
  in the internal table and never at the sink.
