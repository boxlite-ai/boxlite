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
