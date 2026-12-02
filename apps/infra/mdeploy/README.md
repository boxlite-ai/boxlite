## TL;DR

mdeploy selects the stage's cloud engine, validates its inputs, and applies one shared BoxLite resource model.

# mdeploy reference

[Infrastructure index](../README.md) · [Deployment walkthrough](../docs/deployment.md) · [Architecture](../docs/architecture.md)

mdeploy derives API runtime IAM from explicit capabilities. Read
[API runtime IAM capabilities](../docs/api-runtime-iam.md) before adding an API permission,
diagnosing Filestore lookup permissions, or deciding whether deployment grants a role
automatically.

## Execution path

```text
mstage: stage declaration + identity + encrypted environment
  → mdeploy: intent and protection checks
    → GCP: Pulumi → GCP providers → GCS state
    → AWS: SST → AWS providers → SST state
```

The current command is `npm run mdeploy -- --stage <stage>` from `apps/infra`.
The retained `npm run deploy` command uses `deployment/sst.ts` and the legacy `stack/` tree;
its flags, state assumptions and post-deploy checks are not interchangeable with mdeploy's.
AWS bootstrap and mdeploy currently use different app names; read the
[AWS compatibility boundary](../bootstrap/aws/README.md#aws-mdeploy-compatibility) before a transition.

## Inputs

| Input                                               | Owner                                                               |
| --------------------------------------------------- | ------------------------------------------------------------------- |
| App identity, build artifacts, environment groups   | Committed `mstage.env.json`                                         |
| Cloud, region/project, registry and resource sizing | Ignored `.mstage.config.json`                                       |
| Domains, fleet count, secrets and feature settings  | Encrypted stage environment                                         |
| Container identity                                  | Invocation's `BOXLITE_IMAGE_TAG`                                    |
| Runner release                                      | Workspace `Cargo.toml`, or invocation's `VERSION`                   |
| Runner commit build                                 | `RUNNER_ARTIFACT_SOURCE=build` and `RUNNER_ARTIFACT_REF=<full-sha>` |

See [configuration](../docs/configuration.md) for writing and verifying each input.
`BOXLITE_IMAGE_TAG` accepts a full lowercase SHA or `vX.Y.Z-<sha>` for release images.
The environment describes the desired deployment; setting a tag does not build an artifact.
Use [mbuild](../mbuild/README.md) and the [runner runbook](../docs/runners.md) to prepare it first.

## First managed proxy release

Configure `OUTBOUND_PROXY_REGISTRY_KEYS` as a fixed-version secret reference.
The first V2 release applies the selected API and Runner artifacts with
admission closed, including when the stage previously enabled V0 proxies.
It verifies rollout completion and sends a fresh queue challenge to every
expected V2 Runner using the existing stage admin key.

GCP keeps stopped Runner instances and holds their placement in the stage's
control-plane region. The hold uses the Runner's existing disabled state, so
disk recovery can clear its own pause without returning the Runner to placement.
Stopped secondary Runners stay outside the OS Config batch and V2 readiness challenge.

A stopped primary Runner must start before Apply so it can serve as canary.
A preview can still show the plan.

```mermaid
sequenceDiagram
    participant Deploy as Deploy job
    participant Admission as Admission job
    participant Stack as Pulumi stack
    participant API as Stage API
    participant Runner as Selected Runners
    Deploy->>Stack: Apply and acquire the stack lock
    Stack->>API: Deploy the closed API and hold stopped Runners
    Stack->>Runner: Update the selected OS Config batches
    Stack-->>Deploy: Finish Apply and return the deployment record
    Deploy-->>Admission: Retain the original artifacts and configuration
    Admission->>API: Check retirement of earlier revisions
    Admission->>Runner: Verify OS Config and V2 readiness
    Note over Admission: After a timeout, rerun this job with the same deployment record
    Admission->>Stack: Begin the opening Apply and acquire the lock
    Stack->>API: Recheck deployment and regional Runner process identities
    Stack->>API: Open V2 admission only if the evidence still matches
```

Start a held Runner before a later rollout so OS Config can update it. After
verifying compliance, read `GET /api/admin/runners/{id}/proxy-rollout-hold` and
review the Runner's scheduling history.

Send the reviewed revision and `held=false` to
`PATCH /api/admin/runners/{id}/proxy-rollout-hold`. A newer scheduling write
requires a fresh review. The Runner needs a fresh heartbeat, and any independent
scheduling hold still applies.

On the first full GCP CI release, the deploy job reports **Artifacts deployed**
after its closed Apply. An API-only or Runner-only deploy keeps the current
admission state. The following admission job verifies retirement and readiness
before opening admission. If the wait ends with admission pending, use
**Re-run failed jobs** on that run to continue from the admission check.

The admission job uses the original API image, Runner archive and stage configuration
generation. It also checks the deployment declaration restored from the GitHub
Environment against the fingerprint from the deploy job. A changed deployment or
configuration requires a new release.

If a failed opening owns the serving revision, mdeploy closes admission under
the stage lock. It uses the same artifacts and verifies the result. An unresolved
or locked state requires the existing state recovery procedure.

AWS and manual deployments open admission in the same invocation and verify the
serving configuration. Subsequent releases keep V2 admission open.

After deploying dev, run [managed outbound acceptance](../../e2e/README.md#managed-outbound-proxy-acceptance)
with its controlled proxy fixture. The release itself uses deployment credentials
and completes without creating a test registration or Box.

On GCP, the existing deployment service account reads Runner compliance
reports through the OS Policy Assignment Report Viewer role provisioned by
bootstrap.
GCP rollout verification has an 18-minute deadline. Each cloud command has
up to 30 seconds within that window, and a timeout stops the Apply before
admission can open.

On AWS, mdeploy checks the selected ECS task definition and waits for prior
tasks and load balancer targets to retire before it challenges the V2 fleet.

For rollback, set `OUTBOUND_PROXY_REGISTRY_ENABLED=false` and keep the keyring reference.
The current API continues exact retirement and pin reconciliation while closed.
Finish reconciliation for protected V2 Jobs and for live and stopped Boxes
before replacing these binaries with a release that uses the ordinary queue
without protected commands.
With admission closed, the existing admin identity can verify the downgrade
through `GET /api/admin/runners/proxy-downgrade-readiness`. It returns 204
when protected V2 work and ownership have cleared, including references whose
Runner registration disappeared.

On GCP, use mdeploy for an older API or Runner artifact. Apply verifies the API
image digest and the Runner archive checksum independently. Keep the proxy keyring
configured and admission explicitly closed for this rollback.

If either source predates the rollout contract, Apply acquires the stack lock
before checking API retirement and ownership in the primary database. The
scheduling handoff also runs under that lock before installing the old artifacts.

```mermaid
sequenceDiagram
    participant Apply as Apply holding the stack lock
    participant Compatible as Compatible API
    participant Serving as API serving after cutover
    Apply->>Apply: Verify pinned artifacts and retirement of earlier API revisions
    Apply->>Compatible: Recheck closed admission and retained ownership
    alt Admission is closed and ownership is settled
        Apply->>Compatible: Transfer stopped Runner holds and record their IDs
        Apply->>Serving: Install the selected artifacts
        Apply->>Serving: Verify the same Runner IDs remain paused
    else Ownership is still retained
        Apply->>Apply: Stop before resources are updated
    end
```

The compatible API records an ordinary scheduling pause on each stopped Runner.
The deployment checks the exact registrations and their pauses again after the
old API takes over. The ordinary pause survives legacy heartbeat and disk
recovery, blocks new placement and remains under operator control.

A Box with an existing Runner keeps its ordinary assigned work and ownership rules.

[Styx](https://doi.org/10.1007/s00778-026-00971-x) replays outcomes within a
controlled state and output pipeline. A Runner's VM, volume and proxy effects
have their own persistence boundary. The downgrade check therefore requires exact
settlement from the existing owner before switching artifacts.

## Hosted GitHub CI Listener

Personal and Organization Apps use separate credentials and webhook URLs. Add
`CI_GITHUB_ORG_APP_CLIENT_ID` and `CI_GITHUB_ORG_APP_SLUG` as ordinary settings
for the Organization App. Its `CI_GITHUB_ORG_APP_PRIVATE_KEY`,
`CI_GITHUB_ORG_WEBHOOK_SECRET` and optional `CI_GITHUB_ORG_APP_CLIENT_SECRET`
use secret refs in both the `api` and `secret` groups, as the Personal App does.
An Organization App requires the Personal App storage anchor and a distinct
client ID. The deployment validates this configuration before infrastructure
changes; configuring both Apps still creates one hosted Listener and one account quota.

The API imports the shared TypeScript Listener. Configure its App identity and slug
as ordinary mstage API settings. Configure `CI_GITHUB_APP_PRIVATE_KEY`,
`CI_GITHUB_WEBHOOK_SECRET` and `CI_SECRET_ENCRYPTION_KEY` as secret references.
The committed catalog already places the credentials in both the optional `api`
consumer group and the optional `secret` marker group; no additional enable flag is needed.
A partial CI configuration or plaintext credential channel stops deployment.
Dashboard browser connect additionally uses optional `CI_GITHUB_OAUTH_CLIENT_ID`
and a separate `CI_GITHUB_OAUTH_CLIENT_SECRET` reference. The identity OAuth App
requests only profile and organization-membership reads; the CI Apps keep their
runner permissions. Device Flow and the scheduler do not require identity OAuth.

For a GCP stage, store reference documents rather than secret values:

```bash
npm run mstage env set -- --stage dev CI_GITHUB_APP_CLIENT_ID=YOUR_CLIENT_ID CI_GITHUB_APP_SLUG=YOUR_APP_SLUG CI_GITHUB_OAUTH_CLIENT_ID=YOUR_IDENTITY_OAUTH_CLIENT_ID
npm run mstage env set -- --stage dev --json \
  'CI_GITHUB_APP_PRIVATE_KEY={"address":"projects/PROJECT/secrets/ci-app-private-key/versions/1"}' \
  'CI_GITHUB_WEBHOOK_SECRET={"address":"projects/PROJECT/secrets/ci-webhook/versions/1"}' \
  'CI_SECRET_ENCRYPTION_KEY={"address":"projects/PROJECT/secrets/ci-connect-encryption/versions/1"}' \
  'CI_GITHUB_OAUTH_CLIENT_SECRET={"address":"projects/PROJECT/secrets/ci-identity-oauth-client-secret/versions/1"}'
npm run mstage env list -- --stage dev --select-group api
```

Run these commands from `apps/infra`, replacing the placeholders with existing
secrets. The final command prints configured names. mdeploy grants the API identity
read access to the referenced secrets and emits Cloud Run `secretKeyRef` entries;
the PEM/HMAC/encryption values are not copied into revision configuration or passed
to runner hosts and JIT Boxes. The encryption secret holds base64 for exactly 32
bytes. Keep it stable across replicas while connect attempts are pending.

For browser connect, add the exact `${DASHBOARD_URL}/settings/ci/callback` URL
to the GitHub App; leave wildcard matching and OAuth-during-installation disabled.
Apply the additive CI web-connect migration. For GCP, the API image bundles both
API and Dashboard artifacts; one Cloud Run revision updates both surfaces.
The Dashboard's CI tab starts authorization; merely installing the App does not
establish BoxLite account ownership. Keep the current standalone Listener and its
webhook active until a coordinated hosted cutover can avoid duplicate providers.

Pin secret versions and deploy a new revision when rotating them. The API receives
the resolved values at instance startup; it does not fetch Secret Manager itself.
The GCP API retains `cpuIdle: false` for custom-domain background work.
Set `deploy.api.minInstances` in the mstage declaration to configure the Cloud Run service minimum, including zero.
When omitted, hosted CI sets a minimum of one; otherwise the service minimum is omitted.
Continuous CPU applies only while an instance exists and incurs idle instance costs.
Multiple replicas use the PostgreSQL lease to select one CI scheduler.

See the [API configuration contract](../../api/README.md#hosted-configuration-and-deployment)
and [Cloud Run secret delivery](https://docs.cloud.google.com/run/docs/configuring/services/secrets).
Provider-input tests do not replace a deployed App/CI acceptance run.

### Scheduler deployment generation

mdeploy passes the invocation's `CI_SCHEDULER_GENERATION`, or `GITHUB_RUN_ID`
when no override is supplied, into the API environment on both clouds.
The value must be a positive safe integer in canonical decimal form.
This is per-deployment metadata, like `BOXLITE_IMAGE_TAG`; do not store it in
mstage groups. Invocations without either value retain local lease behavior.

A newer generation takes over scheduling after its API listens and the current
database transaction finishes. Older deployments cannot renew or reacquire ownership.
Retrying the same workflow run preserves its generation. To roll back an image,
dispatch a new workflow run so the rollback receives a higher generation.
Manual invocations must supply a generation greater than the last active deployment.

To test this PR's deployment program, dispatch the workflow with
`--ref fix/ci-label-capacity`; the deploy program comes from the dispatch ref.

## Runner convergence

Runner hosts retain local box state and are protected against replacement. Boot-image, startup and
attached-disk changes are ignored for existing hosts; binary and unit-environment updates have a separate path.

Updates verify artifact checksums and readiness. Already-converged hosts need no restart;
release downgrade requires the explicit operator command. Follow [GCP runner convergence](../docs/gcp/runners.md)
or [AWS runner convergence](../docs/aws/runners.md) for the update mechanism and its completion boundary.

### Runner process environment

`BOXLITE_RUNNER_ENV` is an optional JSON object in mstage's `runner` environment
group. From `apps/infra`, for example:

```sh
npm run mstage env set -- --stage dev --json 'BOXLITE_RUNNER_ENV={"BOXLITE_EXPERIMENTAL":"nested-virtualization"}'
```

Apply the stage with mdeploy after changing the value. New hosts receive the map
at boot; existing GCP hosts converge through OS Config and AWS hosts through the
existing update payload. Changes restart the Runner process, without rebooting
or replacing the instance. Running boxes are affected by that process restart.
An unchanged map, including reordered keys, causes no environment-driven restart.

Values must be single-line strings; JSON trailing commas are invalid. The map
adds process settings, not guest environment or secret references. Deployment-owned
identity, API, storage, kernel and telemetry keys, direct runner-group settings,
secret names/address keys, and `PATH` cannot be overridden here. The cloud secret
wrappers need the deployment's tool search path. Use the existing
configuration channels. Map values appear in deployment state and host configuration;
use the secret channel for credentials.

Removing a map entry removes its previously managed value; `{}` or removing the
wrapper clears all managed entries. Unrelated settings and file permissions are
preserved. A previously injected duplicate of a newly managed key is replaced
when adopted and does not return after removal. The map grants no capabilities
itself; a setting's effect depends on the deployed Runner's configuration support.

## Cloud implementations

Each stage declares `home`; that field selects credentials, store backend, engine and provider bundle.
There is no repository-wide cloud default. Read the separate [GCP](../docs/gcp/architecture.md) or
[AWS](../docs/aws/architecture.md) architecture and operations guides for resource mappings and network paths.

For the GCP `stage` environment, API, Collector and Registry Proxy declare the Service-level label `stage=stage`.
Backoffice uses this label to scope discovery within the shared dev project; labels do not provide IAM isolation.
These declarations leave revision labels and all other environments unchanged. Service discovery requires deployment and Cloud Asset indexing.

GCP workload service accounts keep the `<appShort>-<stage>-<artifact>-run` identity format and the 30-character limit.
For `stage`, two artifact segments use shorter names:

| Workload       | Service account ID          | Characters |
| -------------- | --------------------------- | ---------- |
| Collector      | `bl-app-stage-otel-run`     | 21         |
| Registry Proxy | `bl-app-stage-registry-run` | 25         |

Other roles and environments retain their existing IDs. Logical resource names, workload roles and IAM references remain attached to the same account resources.
Do not rename existing dev/prod accounts: changing an account ID replaces the identity.

For the pinned GCP provider, Cloud Run container `ports` is a single `{ name, containerPort }` object;
the Proxy and ClickStack backend `healthChecks` fields take the health-check resource's ID directly.
These fields are not arrays, despite their plural names. Kubernetes, firewall and forwarding-rule port lists retain their separate array contracts.
The provider-shape regressions inspect actual constructor inputs; a successful preview must also be checked for type warnings before apply.

## CI orchestration

[mdeploy-all.yml](../../../.github/workflows/mdeploy-all.yml) resolves the requested ref, ensures
its artifacts exist, checks the stage digest, then previews or applies. Release images must already
exist in GHCR; the workflow imports their digests into the target stage's AR/ECR repository and
enforces that stage's scan policy before deployment. Missing GHCR images stop the run and print
a manual `mbuild-release` dispatch command. Deployment never starts a release build.
GCP imports and scans use `GCP_IMAGE_PUBLISHER`; the job restores `GCP_DEPLOYER` before image verification and apply.
It is the public rollout entrypoint; the internal CLI receives the same `components` selection for preview and apply.

| Selection | GCP deployment scope |
| --- | --- |
| `api` | Existing Cloud Run `Api` service and API Secret Manager read grants; image/env changes create a new revision |
| `runner` | Existing Runner OS Policy assignments and artifact-read grant; retains canary-before-fleet rollout and waits |
| `api+runner` (default) | Full infrastructure graph, including shared resources and topology changes |

AWS/SST supports only `api+runner`; individual API/Runner selection fails before artifact preparation.
GCP scoped updates require an existing workload and do not bootstrap a new stack.
Runner selection refuses changed host counts, labels or policy membership; reconcile those through a full deployment.
Component routing handles each selection explicitly and checks exhaustiveness at compile time.
Adding a scoped component requires its own target mapping; unknown runtime selections are rejected.
VMs, disks, proxy, database and other shared resources are outside the individual component targets.
The API and Runner keep their existing environment groups and assembly; changing a store value alone does not update a running workload.
For a configuration-only change, select its component and reuse the deployed artifact ref.

Pulumi still evaluates the full inline program and validates its inputs, using recorded outputs for untargeted dependencies.
New API secret references and a Runner release-to-build transition include their required read grants, even when absent from old state.
Shared infrastructure changes require a full deployment; scoped updates skip the unrelated DNS/certificate preflight.
Runner-only runs skip container-image verification; API-only release runs require a published release but not Runner attachments.
Local provider/target tests do not prove live Cloud Run health or OS Config host compliance.

A commit or open PR merge commit is accepted for `dev` and `stage`; both may use candidate workflow branches.
`prod` requires a published release; release dispatches run from `main`.
Stage resolves stable tags to their commits and uses SHA-tagged images and a commit Runner build.
Dev/prod release deployments import the existing version-qualified images from GHCR.
Commit images and Runner artifacts each have a parallel plan/build matrix leg with isolated checkout and cloud credentials.
Review both pending preparation jobs as one target Environment batch; commit deployment requires a separate approval.
Published releases verify, import and deploy within one protected job, requiring one approval.
The shared image and deployment actions preserve the same artifact and apply checks. Check actual environment reviewers and branch protections separately: source
configuration is not evidence of the live GitHub settings.

Use the [deployment walkthrough](../docs/deployment.md#deploy-through-github-actions) for commands and the
[workflow reference](../../../.github/workflows/README.md) for the wider CI graph.

## Commands and protection

```bash
npm run mdeploy -- --help
npm run mdeploy -- --stage dev --diff
npm run mdeploy -- --stage dev
npm run mdeploy -- --stage prod --confirm
npm run mdeploy -- --stage dev --refresh
```

| Intent               | Effect                                                                          |
| -------------------- | ------------------------------------------------------------------------------- |
| Default              | Apply the resource graph; protected stages require `--confirm`                  |
| `--diff`             | Preview resource changes                                                        |
| `--refresh`          | Reconcile deployment state with the cloud; protected stages require `--confirm` |
| `--remove --confirm` | Remove an unprotected stage; always refused for a protected stage               |
| `--local-env`        | Read ambient environment instead of the encrypted stage store                   |
| `--components`       | Internal workflow selection: `api+runner` by default; GCP `api`/`runner` accept preview/apply only |

`--diff`, `--refresh`, and `--remove` are mutually exclusive. All intents check the selected
stage's login requirements. `--local-env` is an explicit diagnostic override, not the ordinary
configuration path; the caller must supply the required inputs.

## Checkpoint archive bucket

GCP creates a dedicated `Checkpoints` resource named `<app>-<stage>-checkpoints`.
Archives use `gs://<bucket>/checkpoints/`; the stack passes this location to the
API as `CHECKPOINT_ARCHIVE_PREFIX` and the same bucket to runner object grants.
The API and runners receive `roles/storage.objectUser` on this bucket alone.
Uniform access and public access prevention are enabled; versioning and soft
delete retention are disabled for this archive bucket.

This bucket is separate from application storage, per-volume buckets and the
infrastructure engine's state/checkpoint bucket. AWS does not enable this archive
capability. Deploy the checkpoint database migration and compatible API/runners
with this storage configuration before enabling capture. The REST API and
capture/import orchestration use this archive path; see the
[API checkpoint contract](../../api/README.md#checkpoint-capture).

## Implementation and validation

- [`src/run.ts`](src/run.ts): input parsing, login and protected-stage guards.
- [`src/deploy.ts`](src/deploy.ts): the cloud-specific engine/backend bundle.
- [`src/config.ts`](src/config.ts): deployment sizing schema.
- [`src/stack-env.ts`](src/stack-env.ts): values supplied to both cloud engines.
- [`stack/index.ts`](stack/index.ts): resource composition.
- [`sst.config.ts`](sst.config.ts) / [`pulumi/program.ts`](pulumi/program.ts): engine entrypoints.

[`stack/clickhouse-retention.ts`](stack/clickhouse-retention.ts) owns the shared retention default
and hour validation for both clouds. The legacy deployment path imports it through
`mdeploy/clickhouse-retention`; mdeploy's own modules use relative imports within the package.
This keeps one retention rule without a dependency from mdeploy back into its enclosing infra project.
The lint configuration permits eager imports of this entrypoint, which has no dependencies,
while keeping mdeploy's CLI entrypoints lazy.
The legacy key-policy contract scans this exported configuration reader alongside the legacy source roots,
so moving the helper preserves its check against the shared store's allowlist.

Run `make test:apps:infra` from the repository root for tooling checks. A passing local test or
preview is not live rollout proof; follow the [deployment verification](../docs/deployment.md#verify-the-result).
