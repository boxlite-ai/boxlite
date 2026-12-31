## TL;DR

Declare the GCP project, bootstrap its prerequisites, load application values, then preview, apply and verify convergence.

# Deploy BoxLite on GCP

[Cloud guide](README.md) · [Infrastructure index](../../README.md)

## Prerequisites

| Provide | Requirement |
| --- | --- |
| Project | A separate project for each stage, with billing enabled and bootstrap permissions |
| Region and zone | GKE, Cloud SQL, Redis and nested-KVM capacity; a supported N4 zone |
| Local tools | Node.js 22+, Git, gh, gcloud and Pulumi CLI |
| Build tools | Docker/buildx when publishing locally |
| DNS and identity | Cloudflare zone/token and an OIDC issuer, SPA client and API audience |

Run `make _ensure-infra-deps` from the repository root, then work from `apps/infra`.
Copy `.mstage.config.example.json` to `.mstage.config.json` and declare `home: "gcp"`,
the exact project, region, zone, protection and resource sizing. See [configuration](../configuration.md).
The manual workflow accepts `dev`, `stage` and `prod`; stage follows dev for commit/PR candidates, while published stable releases run from main.
The example's `dev2` works locally but is not a workflow choice.

## Bootstrap a stage

```bash
npm run mstage login -- --stage dev
npm run mstage aws whoami -- --stage dev
npm run bootstrap -- --stage dev
npm run mstage config put -- --stage dev
```

The historical `mstage aws whoami` command reports the selected cloud's identity, including GCP.
Use `login ... --force` when sign-in is needed; both gcloud CLI and ADC sessions are required.
Bootstrap needs broader privileges than the deployer it creates. A protected stage requires `--confirm`.
Use `--repo owner/name` to select GitHub explicitly; `--reviewers` accepts numeric GitHub user IDs.

| Bootstrap owns | Result |
| --- | --- |
| Cloud prerequisites | Service APIs, state/artifact buckets, Secret Manager bootstrap/key, Artifact Registry and OS Config enablement |
| CI identity | Workload Identity Federation, deployer and image publisher service accounts |
| GitHub Environment | Provider/deployer/publisher variables |

Before a build-to-release switch, the deployer needs [OS Policy Assignment Report Viewer](https://docs.cloud.google.com/iam/docs/roles-permissions/osconfig#osconfig.osPolicyAssignmentReportViewer) to read host compliance. For an existing stage, check the deployer’s roles and rerun bootstrap if that access is missing. A release retains the build grant until every host confirms startup.

Bootstrap does not import application values or create Auth0 identities. Populate required
[manifest](../../mstage.env.json) keys with mstage, including `OIDC_CLIENT_ID` and the `pulumi` group.
Use [secret stdin or protected JSON input](../configuration.md#set-application-values).
Generate a strong `PULUMI_CONFIG_PASSPHRASE` once and preserve it for existing state.

Then certify the imported configuration:

```bash
npm run mstage env set -- --stage dev --digest
npm run mstage env digest -- --stage dev
npm run mstage env list -- --stage dev --select-group deploy
```

Configure OIDC callbacks for the actual dashboard host. See [identity and mail](identity-and-mail.md)
for Auth0 and optional SMTP; use the [shared branding procedure](../identity-and-mail.md#universal-login-branding).
Recheck live GitHub Environment reviewers after bootstrap.
Bootstrap creates prerequisites; it does not deploy application services or prove they are healthy.

## Preview and apply

Follow the shared [GitHub Actions workflow](../deployment.md#deploy-through-github-actions)
or [local preview/apply commands](../deployment.md#deploy-an-existing-stack).
mdeploy uses Pulumi with GCS state. API/dashboard, collector and registry proxy run on Cloud Run,
the proxy runs on GKE Autopilot, and runners use Compute Engine; see [architecture](architecture.md).
Cloudflare credentials come from the encrypted `deploy` group.

The API, collector, registry proxy and both Secret Server services set Service metadata `labels.stage`; the GKE Proxy cluster sets `resourceLabels.stage`.
Both use the deployed stage, for example `dev`, so Backoffice can select matching resources.
Apply these labels before enabling strict inventory filtering; unlabeled resources remain excluded until deployment and Cloud Asset indexing complete.

Every Cloud Run service — the API and its worker, the collector, the registry proxy and both Secret Server roles — declares the second-generation execution environment (`EXECUTION_ENVIRONMENT_GEN2`), which gives the container a full Linux interface rather than the first generation's intercepted syscalls.
Declaring it here keeps a value applied by hand with `gcloud run services update --execution-environment=gen2` from being replaced by the next deploy.
The API and its worker also pin their per-instance concurrency to 80 (`maxInstanceRequestConcurrency`), instead of leaving Cloud Run to derive it from the requested CPU — eighty at a vCPU or more, one below — where sizing the container under a vCPU would silently serialize its traffic.
The collector, registry proxy and Secret Server roles keep that platform default.
Changing a declared value creates a new revision and restarts each service it applies to.

## Cloud SQL machine size

Set `deploy.database.size` to a Cloud SQL tier or an alias in the GCP stage declaration.
For example, `"size": "db-custom-4-15360"` requests 4 vCPUs and 15 GiB of memory.

| Existing alias | Equivalent direct tier |
| --- | --- |
| `small` | `db-f1-micro` |
| `standard` | `db-g1-small` |
| `medium` | `db-custom-2-7680` |

mdeploy passes any other string directly to Cloud SQL. Invalid tiers can fail during deployment even if preview succeeds.

`deploy.database.edition` defaults to `ENTERPRISE` for both aliases and direct tiers.
To select Enterprise Plus, set these fields in the existing GCP `deploy.database` block and keep the other fields unchanged.

```json
{
  "size": "db-perf-optimized-N-4",
  "edition": "ENTERPRISE_PLUS"
}
```

Choose a tier compatible with the selected edition. Check [machine series, storage requirements and regional availability](https://cloud.google.com/sql/docs/postgres/machine-series-overview) before applying.
AWS stages accept aliases only and reject `edition`.

After resizing an instance manually, update the stage declaration to match and refresh the Pulumi checkpoint.
Run a full preview before applying. A stale alias can move the instance back to its previous tier even after a refresh.

## Verify and recover

Run the shared [service checks](../deployment.md#verify-the-result), then inspect
[OS Config reports and runner health](runners.md#verify-and-recover). Pulumi apply returns before
the fleet necessarily converges. Check gcloud and ADC identity separately for credential failures.
Use [networking](networking.md) for private routes/firewalls and [ClickHouse](clickhouse.md) for ingestion failures.
For locks, refresh or removal, follow [shared recovery](../deployment.md#recovery-and-teardown).

New Cloud SQL instances start with `log_connections=on`. Operators manage the full flag list after creation.
Refresh the Pulumi checkpoint before the first update to an existing instance and after changing flags outside Pulumi.

Subsequent updates reuse the flags recorded in that checkpoint.

## Customer domain HTTPS

The GCP deployment automatically supplies the certificate project and the existing proxy certificate map to the API.
These are deployment-owned values, not stage inputs. Customer traffic uses the existing `PROXY_DOMAIN` hostname;
there is no separate custom-domain traffic-host setting. AWS and local deployments without certificate resources leave onboarding disabled.

Customers use a traffic CNAME to this hostname. HTTPS checks resolve the platform hostname's IPv4/IPv6 addresses
and connect with the customer hostname as SNI, requiring certificate validation; no fixed IP list is configured.
The existing edge address, forwarding rule and DNS records retain their resource identities.

The GCP bootstrap enables Certificate Manager and Resource Manager, and the edge attaches its certificate map to the proxy.
The API service account's custom roles are deployed before the API revision.
Resource-name conditions restrict certificate and DNS authorization operations, including creation, to `byo-*` resources;
map-entry operations are restricted to `byo-*` entries in the deployed proxy certificate map.
A separate role grants only project and operation queries; neither role grants certificate-map mutation.
The API also requires its existing Commerce connection for subscription eligibility.
Customer CNAME records must use DNS-only mode; see the [DNS guide](../../../../docs/concepts/networking.md#bring-your-own-domain).

Custom domains set Cloud Run `cpuIdle: false`, incurring CPU costs while an instance exists, without adding a minimum instance count.
In the mstage declaration, `"instance": { "cpu": 2, "memoryMiB": 2048 }` under `deploy.api`
requests 2 vCPU and 2 GiB for each API container. Set both fields together, or omit `instance`
to leave container limits unspecified. CPU and memory must fit the
[Cloud Run service limits](https://cloud.google.com/run/docs/configuring/services/memory-limits).

Set `deploy.api.minInstances` in the mstage declaration to override the service-level minimum (for example, `5`).
An explicit `0` allows scale-to-zero even with hosted CI. When omitted, hosted CI sets a minimum of one; otherwise the minimum is omitted.
The shared stage is the exception: its minimum is pinned in code (`pinnedApiMinInstancesFor` in `apps/infra/mdeploy/stack/providers/gcp/api.ts`),
and while that pin is in place its declaration's `minInstances` has no effect.

Set `deploy.api.maxInstances` to a positive integer (for example, `15`) to cap both the service and its new revision.
The maximum must be at least the configured minimum. Omitting it leaves the maximum unspecified.

The API task runs at startup and every minute, advancing at most three due confirmed setups and one maintenance round.
Startup awaits that work; hostname leases coordinate replicas, and shutdown awaits the active round.
Scale-to-zero pauses progress until the API starts again; no independent Cloud Scheduler or expiration alerts are provisioned.

For upgrades from the earlier custom-domain workflow, drain old API revisions and in-flight leases before applying the migration and enabling new writers.
Mixed old/new writers are unsupported; retain resource identities and use a compatible forward fix for rollback.
Unconfirmed legacy setups require explicit verification, and capped legacy deadlines do not establish certificate expiration.

Maintenance expires unconfirmed, unclaimed drafts after thirty idle days, observes ready TLS/certificates hourly,
and revisits cleaned tombstones daily for late cloud creates. Unbind and subscription suspension retain cloud resources.
Admin `POST /admin/custom-domains/maintain` invokes one bounded maintenance round for recovery.

Before production use, verify issuance, customer SNI, public Box access, suspension, recovery and deletion with a controlled hostname.
Monitor due-work age and cleanup backlog, and configure certificate-expiration alerts with a notification channel.
Cleanup and monitoring during API inactivity require an independent trigger.

Sources: [bootstrap](../../bootstrap/gcp.ts), [Pulumi entrypoint](../../mdeploy/pulumi/program.ts).
