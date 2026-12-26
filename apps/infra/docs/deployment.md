## TL;DR

Prepare the selected cloud first, then use the shared preview, apply, verification and recovery workflow.

# Shared deployment workflow

[Infrastructure index](../README.md)

## Architecture

Choose the [GCP architecture](gcp/architecture.md) or [AWS architecture](aws/architecture.md).
These shared commands assume the corresponding cloud prerequisites have been prepared.

## Prerequisites

Follow the [GCP prerequisites](gcp/deployment.md#prerequisites) or
[AWS prerequisites](aws/deployment.md#prerequisites) before cloud-writing commands.
Stage names do not select a cloud; the ignored declaration's `home` field does.

## Bootstrap a stage

Use the separate [GCP bootstrap procedure](gcp/deployment.md#bootstrap-a-stage) or
[AWS bootstrap and compatibility check](aws/deployment.md#bootstrap-and-choose-the-deployment-path).
`npm run bootstrap` prepares prerequisites; it does not prove application readiness.
Required application values include `OIDC_CLIENT_ID`; set and verify them using [configuration](configuration.md).

## Deploy through GitHub Actions

For a stage with verified mdeploy prerequisites, the entrypoint is [mdeploy-all.yml](../../../.github/workflows/mdeploy-all.yml).
It defaults to a preview. Example: preview an open PR's merge result in `dev`:

```bash
gh workflow run mdeploy-all.yml --ref main   -f stage=dev -f ref='#123' -f components=api+runner -f apply=false
```

GitHub fixes the workflow commit at dispatch. All local action definitions, including nested composites, come from that checkout. Each job reads the pinned candidate from a separate directory.

| Ref | Infrastructure and mstage declaration | Images and Runner |
| --- | --- | --- |
| Empty or `HEAD` | Workflow commit | Build or reuse that commit |
| Full SHA | Specified commit | Build or reuse that commit |
| Open, mergeable PR into `main` | Merge SHA verified at resolve | Build or reuse that merge SHA |
| Stable `vX.Y.Z` | Workflow commit | Import the published tag and commit’s verified digests |

Dev and stage admit custom workflow branches for preview and apply. Prod verifies that the workflow runs from `main` and the stable tag's commit belongs to `main` before requesting production approval. Recheck the resolved SHA when starting a new run for a PR.

The release manifest supplies the digests. API-only imports the API image and pins that same digest for the targeted API and CloudAppWorker services. A full deployment requires every image selected by its current declaration.

For example, `v0.16.1` includes the API and Runner but predates the Secret Server image. A missing required image digest stops preview or apply before Backoffice can write mstage.

Example stage preview after its prerequisites and artifacts are prepared:

```bash
gh workflow run mdeploy-all.yml --ref main -f stage=stage -f ref='<full-main-sha>' -f components=api+runner -f apply=false
gh workflow run mdeploy-all.yml --ref main -f stage=stage -f ref='#123' -f components=api+runner -f apply=false
```

Run a preview of the chosen ref first. On GCP, `components=api` deploys the API image and environment
to both the API and App Worker Cloud Run services; `components=runner` converges the binary and Runner environment through OS Policies.
Both include the workload's required read grants and leave unrelated infrastructure outside the targets.
The default `api+runner` retains full-stack deployment; AWS/SST supports only that selection for now.
Individual selection requires existing workloads; Runner fleet changes require a full deployment.
The first Cloud Apps deployment requires `api+runner` to create its worker and source-storage grants.
Existing stage protection, configuration checks and per-stage queuing still apply; do not cancel a healthy apply to start another.

Use the same public workflow for individual previews, after preparing the stage declaration:

```bash
gh workflow run mdeploy-all.yml --ref main -f stage=dev -f ref='<full-main-sha>' -f components=api -f apply=false
gh workflow run mdeploy-all.yml --ref main -f stage=dev -f ref='<full-main-sha>' -f components=runner -f apply=false
```

For environment changes alone, reuse the deployed component's ref; its existing env group remains the configuration source.
Single-component runs pass `--components api` or `--components runner` to the deployment CLI. Full deployments use the CLI default, including when selecting a historical infrastructure SHA. AWS rejects single-component requests before the Backoffice callback.

Image releases are published to GHCR through [mbuild-release](../../../.github/workflows/mbuild-release.yml).
Release deployment imports these existing images into the target stage's AR/ECR repository,
verifies manifest digests and enforces the target scan policy. It never starts a release build.
Missing GHCR images stop planning and print the manual publication command; authentication and
network failures remain registry errors. See the [release runbook](release.md).


### Approval rounds

When the target Environment has required reviewers:

| Path | Protected work | Approval rounds |
| --- | --- | --- |
| Commit or PR to dev/stage | Approve the selected builds, then approve the final deployment job | 2 |
| Published release to any admitted stage | Verify release artifacts, prepare the environment, import and deploy in one job | 1 |

Ref validation runs before either protected path.
Both paths retain stage concurrency, image verification, scan policy, configuration fingerprint and protected-stage confirmation.
The shared deployment action owns the apply checks; the shared image action also backs the reusable `mbuild` workflow.

1. **Approve the builds.** Image and Runner builds use separate jobs in the target Environment. When both are selected, wait for both to appear in **Review deployments** to approve them together.
2. **Approve deployment.** After all selected builds succeed, the final job requests its own Environment approval. Once approved, it calls Backoffice to prepare mstage, then runs preview or apply.

If a build fails or the final approval is rejected or cancelled, the mstage callback never runs. A stable tag uses one protected deployment job and one target Environment approval.

The matrix permits two concurrent legs with separate artifact locks and keeps a successful sibling running when another fails.
Deploy waits for the complete preparation matrix to succeed; commit routes do not depend on matrix output ordering.
Rerunning a preparation leg repeats its checks and reuses existing artifacts.
A failed import or build stops deployment.
Apply is never automatically retried; inspect failed applies and any retained state lock before rerunning.
Release dev deployments keep the stage lock through cloud E2E. The result and both Environment approvals appear in the release run.
Standalone dev/stage apply results go to dev Slack. Release and prod apply results go to #release. Each result links to the run.

### Caller attribution

Leave `requested_by` blank on the manual dispatch form. Backoffice can send this optional
string through the same workflow dispatch API. Supply only a public username without `@`.
Validate it before dispatch because GitHub renders the title before any job runs.
Use 1–39 ASCII letters, digits, dots, underscores, plus signs or hyphens, starting with a
letter or digit. Omit the input if no public username is available. Never send email
addresses, credentials or internal identifiers.

Slack approval and result messages show the complete GitHub title in **Run**.
For a dev deployment of `#123`, the initial GitHub actor determines which name appears.

| Initial actor | `requested_by` | GitHub title and Slack Run | Slack actor field |
| --- | --- | --- | --- |
| `boxlite-backoffice-deployments[bot]` | `demo` | `deploy dev · #123 · api · @demo` | **Backoffice actor** with `demo` |
| Same App | Omitted or empty | `deploy dev · #123 · api` | **GitHub actor** with the App login |
| Any other account | Any value | `deploy dev · #123 · api` | **GitHub actor** with the account login |

Previews use the same suffix rule. Reusable release jobs keep the caller's title and actor.
Notification summaries stay unchanged.
Attribution is plain text. It grants no permissions and leaves `apply`, `confirm` and
Environment approvals unchanged.

## Retained legacy AWS deployment

The [AWS deployment guide](aws/deployment.md#retained-legacy-aws-deployment) owns the retained SST path
and its compatibility boundary. Its [runner update launcher](../scripts/runner-update-binary.mjs)
is separate from current mdeploy orchestration.

## Deploy an existing stack

Local deployment uses the same stage configuration and artifact identities. Prepare images first
with [mbuild](../mbuild/README.md), and prepare the selected [runner artifact](runners.md).
The following example assumes release images `vX.Y.Z-<sha>` and runner release `X.Y.Z` already exist:

```bash
export BOXLITE_IMAGE_TAG='vX.Y.Z-<full-commit-sha>'
export VERSION='X.Y.Z'
npm run mstage login -- --stage dev
npm run mstage env digest -- --stage dev
npm run mbuild import-release -- --tag <full-commit-sha> --version vX.Y.Z --ghcr boxlite-ai/boxlite --stage dev
npm run mbuild verify -- --tag <full-commit-sha> --version vX.Y.Z --stage dev
npm run mdeploy -- --stage dev --diff
npm run mdeploy -- --stage dev
```

Substitute real values and inspect the preview before the last command. Add `--confirm` for a
protected stage. For a commit runner build, use the selectors in the [runner runbook](runners.md).
`mdeploy --local-env` bypasses store loading and is an explicit diagnostic option, not the default.

## Fractional CPU upgrade

Apply the CPU-column migration first.
Upgrade every Runner, including migration destinations, with its matching Runtime/C ABI before deploying the API that accepts fractions, then deploy the dashboard.
See the [fractional CPU data contract](../../../docs/contributing/architecture/platform/schema.md#fractional-cpu-allocations) for storage and metering behavior.

Migration lock acquisition times out after five seconds; retry in a maintenance window if needed.
Rollback to integer columns refuses fractional or out-of-range rows rather than rounding allocations.
After fractional Boxes exist, retain compatible API and Runner versions; disabling new fractional creation alone does not make older binaries safe.

## Secrets & credentials

[Configuration](configuration.md) owns the file/store/CI boundaries, and
[security](security.md) explains runtime identity and protection. Inspect names with
`npm run mstage env list -- --stage dev`; value exports belong in a secure destination.

### Cloudflare API token

Provide an account-owned token with **Zone:Read** and **DNS:Edit**, restricted to the zone used by
`STACK_DOMAIN` and `PROXY_DOMAIN`, plus the user domain's zone when the stage sets one (below). Set `CLOUDFLARE_DEFAULT_ACCOUNT_ID` and `CLOUDFLARE_ZONE_ID`
to the intended account/zone. Both are required by the current deployment group, alongside the token.
Users' named apps (`demo.<STACK_USER_DOMAIN>`) live under a registrable domain of their own, so a
named app is never same-site with the dashboard and a blocklisted one does not take the platform's
domain with it. Generated box URLs still sit under `PROXY_DOMAIN`; moving them is separate work. A stage that sets `STACK_USER_DOMAIN` also sets `CLOUDFLARE_USER_ZONE_ID`, the zone
holding that domain. On GCP the edge writes
`*.<STACK_USER_DOMAIN>` into that zone and issues its certificate through its own DNS authorization;
the apex is not used. The API and the proxy learn the domain as `PROXY_APP_DOMAIN`. Unset, the stage
offers no named apps. The deploy refuses a user domain under the same registrable domain as
`STACK_DOMAIN` or an overridden `DASHBOARD_DOMAIN` (a sibling such as `apps.boxlite.ai` beside `dev.boxlite.ai` included), and refuses one
on AWS, whose edge serves none.
The token is created in Cloudflare's dashboard; a provider login does not generate it.

Follow the selected cloud’s [deployment guide](#bootstrap-a-stage) for credential storage and rotation destinations.

## Verify the result

| Check | Evidence to inspect |
| --- | --- |
| Intended deployment | Resolved stage, cloud/project/account, commit and artifact identities |
| Infrastructure | Successful apply with no unexpected replacement or deletion |
| API and dashboard | Public HTTPS, `/api/health`, dashboard load and OIDC login |
| Proxy | Healthy load-balancer backends and an actual box preview/tunnel |
| Runners | Fleet registration, target health identity, box create/exec/stop |
| Persistent volumes | Create/mount/write/read using a test volume if enabled |
| Telemetry | A new test event reaches the configured destination and is queryable |

Use the [runner](runners.md#verify-and-recover), [network](networking.md), and
[ClickHouse](clickhouse.md) guides to locate the failing boundary.
The legacy wrapper's automatic checks do not imply that mdeploy performs the same checks.

## Recovery and teardown

| Symptom | Next check |
| --- | --- |
| Stage/config not found | Ignored declaration and CI environment variable; [configuration](configuration.md) |
| Missing required key or digest mismatch | Correct the stage store, review values, then certify the intended group |
| Missing image or runner artifact | Verify the exact commit/release in the correct stage; do not treat permission failure as absence |
| Credential failure | Check identity using the selected cloud’s deployment guide |
| Service cannot reach a runner | [Private routes, firewall source ranges and DNS](networking.md) |
| Apply succeeded but runner is old | [Cloud rollout reports and live health](runners.md#verify-and-recover) |
| Locked or interrupted deployment | Confirm no writer is running, then follow [state recovery](../mstage/README.md#state-recovery) |
| Login, invitation or email failure | [Identity and mail](identity-and-mail.md) |

Do not clear a live deployment's lock or restart a healthy service merely because an apply is slow.
An apply can partially succeed before failing; inspect cloud and state before retrying or rolling back.

Refresh reconciles the checkpoint; it does not apply a new desired resource graph:

```bash
npm run mdeploy -- --stage dev --refresh
npm run mdeploy -- --stage dev --diff
```

For intentional removal of an unprotected disposable stage, the command is
`npm run mdeploy -- --stage <stage> --remove --confirm`. Protected stages are refused.
Independent resource protection and retained data can also prevent or outlive removal; inventory them
before calling teardown complete. Bootstrap identities, registries and artifact/state buckets have
separate ownership and are not implicitly erased by removing application resources.

## Scaling and cost

Use [runner operations](runners.md#scale-out) to add capacity. Resource sizes, database availability,
backups and ClickHouse mode come from the stage's `deploy` block.
Use the separate [GCP cost catalog](gcp/costs.md) or [AWS inventory](aws/costs.md).
Estimate from the selected region, configuration and traffic rather than a fixed monthly total.

## Reference

[Architecture](architecture.md) · [mdeploy](../mdeploy/README.md) · [mstage](../mstage/README.md) ·
[mbuild](../mbuild/README.md) · [ClickHouse](clickhouse.md) · [Status page](status-page.md)
