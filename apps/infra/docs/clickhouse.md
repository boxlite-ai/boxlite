## TL;DR

Select the telemetry backend with shared inputs, then use the chosen cloud’s lifecycle and access procedures.

# Shared observability configuration

[Infrastructure index](../README.md)

| Cloud | Guide |
| --- | --- |
| AWS | [CloudWatch, EBS and private UI access](aws/clickhouse.md) |
| GCP | [Cloud Logging, Hyperdisk and ClickStack PSC](gcp/clickhouse.md) |

## Two telemetry paths

Application OTLP travels through `apps/otel-collector`, which supports BoxLite organization export
and optional ClickHouse export. Platform stdout/stderr, load-balancer health and cloud logs remain
in the selected cloud’s logging service. Disabling ClickHouse does not disable platform logging
or organization-configured OTLP destinations.

## Select a backend

Set `stages.<stage>.deploy.clickhouse.mode` in `.mstage.config.json` for mdeploy.

| Mode | Resources owned by this stack | Operator responsibility |
| --- | --- | --- |
| `self-hosted` | VM, boot/data disks, credentials and private endpoint | Capacity, retention, recovery and schema lifecycle |
| `managed` | Runtime references to an existing endpoint and credentials | Provision compatible schema/users and network reachability |
| `disabled` | No ClickHouse backend/exporter | Use other telemetry destinations as needed |

Self-hosted size and disk capacity come from `deploy.clickhouse.instanceSize` and `dataGb`.
`CLICKHOUSE_RETENTION_HOURS` (stage environment, positive integer hours, default `720`) sets
the TTL of the seven telemetry tables. It is rejected unless the ClickHouse mode is `self-hosted`.

| Cloud | How a changed value reaches existing tables |
| --- | --- |
| AWS | The SSM readiness command re-runs and alters every table TTL during the deploy. |
| GCP | An OS Config policy alters the TTLs on the host's next agent cycle, without a restart or VM replacement. Check the `clickhouse-retention` compliance report before treating the change as applied. |

Both clouds judge compliance by the `toIntervalHour(N)` marker in each table's `create_table_query`.
New GCP tables are bootstrapped at the default TTL and converge to the configured value afterwards.
Expiry runs in the background; raising retention cannot recover rows already deleted.
Moving a GCP host off the former 72-hour bootstrap schema replaces its VM once; the data disk is kept.
Keep database/user settings aligned with the bundled schema and boot scripts;
`otel`, `otel_writer` and `otel_reader` are the example's supported baseline.

## Optional OpenAPI log reader

Enable the dedicated account with the optional mstage deploy flag:

```bash
npm run mstage env set -- --stage dev --digest OTEL_OPENAPI_ENABLED=true
```

Add `--confirm` for protected stages. Missing, blank or `false` disables provisioning;
only `true` enables it. Other values fail. The feature requires self-hosted `otel`.

The SQL username is fixed at `otel_openapi_reader`. Secret naming follows each
cloud's existing `otel_reader` factory; neither the username nor naming rule is configurable.

| Cloud | Secret name | Credential reference |
| --- | --- | --- |
| GCP | `<app>-<stage>-clickhouse-openapi-reader` | `projects/<project>/secrets/<name>/versions/<version>` |
| AWS | `<app>-<stage>-clickhouse-openapi-reader-<generated-suffix>` | The resource's actual Secrets Manager ARN |

For example, AWS uses the prefix `boxlite-app-dev-clickhouse-openapi-reader-`.
The unique suffix avoids reusing a name still in the seven-day deletion recovery window.
No credential or secret address belongs in mstage.

Like `otel_reader`, the account uses the stack's RandomPassword, Secret and
SecretVersion resources. Deployment state preserves the generated password on an
unchanged redeploy, including the AWS secret name; each stage has its own credential.
Manually created secrets are not automatically imported or overwritten. An existing
GCP exact-name secret blocks creation; AWS creates a separate uniquely named secret.
Do not pre-create secrets under these names or prefixes: extra AWS matches make
consumer discovery ambiguous. State recovery/import requires an explicit ownership plan.

The GCP startup script or AWS SSM readiness command preserves the SQL user's identity
and reapplies the [policy](../clickhouse/openapi-log-reader.sql), removing inherited
roles and old grants. Only SELECT and SHOW COLUMNS on `otel.otel_logs` remain.
The `otel_openapi_reader_limits` profile replaces settings with all 18 immutable
limits. Access data survives on the retained disk. GCP reconciles at boot; AWS
reconciles when deployment inputs, policy SQL or managed credential versions change.
Disabling the flag removes the optional credential resources according to the stack's
normal removal policy; it does not revoke a SQL account already stored on disk.
Review the resource deletion plan before disabling or removing a stage.

Backoffice connects over the private ClickHouse endpoint as `otel_openapi_reader`.
Grant its runtime identity access to this one secret and inject the password through
its platform's secret mechanism. Host IAM is provisioned by this stack; consumer IAM
and application configuration are separate. Keep passwords out of URLs, code and logs.
On AWS, resolve the actual ARN instead of treating the prefix as a complete name.
If discovering by prefix, exclude secrets scheduled for deletion and require exactly
one active match. Refresh consumer references and IAM when a secret is recreated.

Rotate through the existing deployment engine by replacing only the account's
RandomPassword resource, then applying the resulting SecretVersion and host changes.
Inspect the plan first; replacing a secret container or hand-writing a new version
bypasses the managed credential flow. Coordinate Backoffice's credential refresh
with the host change. Keep the previous version until the new login is verified;
rollback must reconcile both the SQL password and consumer credential through the
same deployment state, rather than only moving a cloud version label.

For migration from a separately managed reader, deploy this account and secret,
verify access, then switch the consumer. Old users and external secrets require
explicit cleanup; removing their obsolete stage keys does not delete them.

If an earlier deployment used an exact AWS OpenAPI secret name, preview its replacement
with the generated name before applying. The RandomPassword resource keeps its identity
and inputs, preserving its state-managed value unless separately replaced. Coordinate
the new ARN and consumer IAM/reference updates; the existing readiness step restarts
ClickHouse. This naming migration does not alter GCP resources.

Review rollout impact first: GCP startup changes replace the VM, which
[rejoins its ClickStack backend](gcp/clickhouse.md#clickstack-publication) in the same
deploy; AWS readiness restarts ClickHouse. The data disk is retained, but rollout can interrupt queries.
Check authentication, denied writes/tables/settings and persistence after restart.
Run `BOXLITE_CLICKHOUSE_INTEGRATION=1 make test:apps:infra` with Docker for a
disposable local check. Full stack typechecking uses `make test:apps:infra-config`.

## Managed endpoint

Supply these three values together in the encrypted stage store:

| Key | Value |
| --- | --- |
| `CLICKHOUSE_URL` | HTTPS origin of the managed service |
| `CLICKHOUSE_WRITER_PASSWORD_SECRET_ARN` | Writer credential reference for the stage's cloud |
| `CLICKHOUSE_READER_PASSWORD_SECRET_ARN` | Distinct reader credential reference for the stage's cloud |

The historical `_ARN` suffix remains part of the shared input contract. The selected cloud’s guide
defines its credential-address format and rotation behavior. Keep passwords out of the URL.
Provision the [telemetry schema](../clickhouse/otel-schema-v0.144.0.sql), the
[Box history table](../clickhouse/box-metric.sql), the
[Box runtime logs table](../clickhouse/box-log.sql) and appropriate reader/writer
grants (verifying `INSERT` on `otel.box_log` for the writer role) before deploying;
the collector does not create tables automatically.

## Retained data

Retained disks can outlive the instance or a switch to another backend mode. Take a verified backup
before intentional deletion or migration, and inventory detached disks during teardown.
A healthy VM does not prove tables exist or that the collector can insert into them.

## Verify ingestion and queries

1. Emit a uniquely identified test log/trace from a test box or service.
2. Check collector export errors and backend reachability.
3. Confirm the event exists using the reader path available to the API.
4. Verify timestamps and retention, then check any organization OTLP destination separately.

Inspect platform logs and application telemetry independently.

## Box runtime logs storage and ingestion

Box runtime logs (`main` and non-TTY `exec` / SSH command output) are stored in
`otel.box_log` and ingested through the existing `otel-collector` service:

- **Schema**: [box-log.sql](../clickhouse/box-log.sql) creates `otel.box_log`
  (`MergeTree`, 7 columns: `organization_id`, `box_id`, `timestamp` as monotonic
  `DateTime64(9, 'UTC')`, `source`, `stream`, `execution_id`, `body`;
  `PARTITION BY toDate(timestamp)`, `ORDER BY (organization_id, box_id, timestamp)`,
  `TTL toDateTime(timestamp) + INTERVAL 3 DAY DELETE`, `ttl_only_drop_parts = 1`).
  Each Box stamps lines with strictly monotonic nanosecond timestamps so multi-line
  bursts within the same millisecond preserve exact emission order.
- **Collector processor**: `apps/otel-collector/config.yaml` attaches the `boxlogs`
  processor to the standard OTLP/HTTP (`4318`) `logs` pipeline. ClickHouse-enabled
  stacks explicitly set `BOXLITE_RUNTIME_LOGS_COLLECTOR_URL` on the Runner to the
  trusted internal Collector base URL (never falling back to
  `OTEL_EXPORTER_OTLP_ENDPOINT`, because the Runner sends its bearer credential).
  Requests without `X-BoxLite-Logs: v1` pass straight through to `boxlite_exporter`.
  Runner runtime-log batches (capped at 128 distinct boxes, 256 records, and 256 KiB)
  are verified in bulk via `POST /api/runners/me/box-log-owners` (forwarding the
  Runner bearer token), filtered to owned boxes in allowlisted organizations, written
  synchronously via `async_insert=1&wait_for_async_insert=1` to `otel.box_log`, and
  terminated before customer telemetry fan-out.
- **Organization allowlist**: `organization.runtime_logs_enabled` defaults to `false`
  and is managed exclusively by platform admins via
  `GET/PUT /api/admin/organizations/{organizationId}/runtime-logs`. Enabled organizations
  bypass the warm pool so log subscriptions arm before VM boot (including post-restore
  reattachment on memory checkpoint restores); boxes already running when the flag is
  enabled begin collecting on their next restart or restore.
- **Query API**: `GET /api/box/:boxIdOrName/logs` ([box-log.controller.ts](../../api/src/box/controllers/box-log.controller.ts),
  [box-runtime-logs.sql](../../api/src/assets/box-runtime-logs.sql)) serves the Dashboard
  **Logs** tab. It authenticates the organization member, checks ClickHouse availability
  (`503` if disabled) and organization allowlist (`403` if not enabled), resolves the
  canonical Box ID within the caller's organization, validates query parameters
  (`from`/`to` epoch ms up to 3 days, optional `source` `main|exec`, `stream`
  `stdout|stderr`, `executionId` ≤ 128 chars, `limit` `1..500`), and returns up to `limit`
  newest matching lines in chronological order with `{ items, hasMore }`.

Sources: [shared contract](../mdeploy/stack/clickhouse.ts), [schema renderer](../mdeploy/stack/clickhouse-host.ts), [collector](../../otel-collector/config.yaml).

## Box metric history contract

Open **Metrics** on the Box details page to inspect the last hour or select
a range up to seven days. The default range advances every 30 seconds.
The live Box metrics endpoint still works without a history backend.

```text
Runner (running Boxes every 30 s)
  → Collector /v1/metrics → API verifies Runner and resolves Box ownership
  → otel.box_metric ← organization-scoped API query ← Dashboard
```

ClickHouse-enabled stacks set `BOX_METRICS_ENDPOINT` on the Runner to the
trusted Collector base URL. For manual deployments apply the
[schema](../clickhouse/box-metric.sql), configure the API reader and Collector
writer, then enable the Runner. The Collector needs `BOXLITE_API_URL` including
the API prefix. Use TLS or an isolated, trusted network for the Collector.
The Runner sends its bearer credential to this endpoint. Never point it at
a customer exporter. Unset the variable to disable collection.

Each round reads up to 16 Boxes concurrently. The Runner batches up to 128
samples per OTLP/HTTP Protobuf request with no extra compression. It queues
eight batches in memory and retries transient errors twice. Full queues,
shutdown and prolonged outages can leave gaps. The Collector handles requests
marked `X-BoxLite-Metrics: v1` separately from customer telemetry. It writes
only Boxes assigned to the authenticated Runner, using the organization's
ID from the control plane. The ClickHouse insert waits for async flush.

The table uses the existing `otel` reader and writer grants. Each row contains
organization, Box, UTC sample time, host CPU budget utilization, Guest memory
used and total, Guest root disk used and total, and two cumulative network
byte counters. The Runner writes unavailable readings as `0`. A live CPU query can shorten
the next sample's window. Treat these measurements as monitoring data.

The [history query](../../api/src/assets/box-metric-history.sql) excludes
expired rows even before TTL merges. It collapses identical retries and
derives rates before grouping. A 60-byte increase in host `network_bytes_sent`
over 30 seconds means 2 bytes/s received by the Box. A missing counter,
rollback or gap over 60 seconds breaks that direction's rate. A quick
restart with higher counters can go undetected. Windows up to six hours
return individual samples. Longer windows use five-minute buckets up to
one day and 30-minute buckets beyond that. The API returns CPU and memory
means and peaks, last known capacities and disk use, and mean network rates.

### Verification

Run `make test:apps:box-metric` with ClickHouse Local on PATH and
`make test:apps:box-metric-collector`. For the transport test, build with
`make build:box-metric-collector`, apply the schema to a disposable local
ClickHouse with the default user and empty password, and run
`BOX_METRIC_TEST_CLICKHOUSE_PORT=8123 make test:apps:runner FILTER=TestBoxMetric`.
It sends a synthetic reading through the built Collector, mocks ownership
resolution and checks all seven stored values. The test leaves a row in
that disposable database.
