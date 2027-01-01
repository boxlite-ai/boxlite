## TL;DR

Keep stage declarations in the ignored config file and application values in the encrypted stage store.

# Configuration and secrets

[Infrastructure index](../README.md) · [Deployment](deployment.md) · [mstage reference](../mstage/README.md)

## Configuration ownership

| Location                                | Owns                                                                                                        | Committed? |
| --------------------------------------- | ----------------------------------------------------------------------------------------------------------- | ---------- |
| [`mstage.env.json`](../mstage.env.json) | App identity, build artifacts, required/optional environment groups, digest policy                          | Yes        |
| `.mstage.config.json`                   | Stage cloud, region/project/zone, login requirements, registry, scan policy, resource sizing and protection | No         |
| Encrypted stage store                   | Domains, feature settings, API keys and application secrets                                                 | No         |
| GitHub Environment variable             | One stage declaration for CI, named `BOXLITE_MSTAGE_BOXLITE_APP_CONFIG`                                     | No         |
| Bootstrap `.env`                        | Input to the retained AWS bootstrap/deployment path                                                         | No         |

There is no separate `mbuild.config.json` or `mdeploy.config.json`. Both tools read the two mstage files.
The loader walks up from the working directory; `MSTAGE_ENV_CONFIG` and `MSTAGE_CONFIG` can name explicit paths.
Use the [checked-in example](../.mstage.config.example.json) as a starting point, not as a live inventory.

## Declare a stage

Copy `.mstage.config.example.json` to `.mstage.config.json` and edit the intended stage.
The example includes AWS `dev`/`prod` and GCP `dev2`; stage names do not select a cloud by themselves.
The manual GitHub workflow accepts `dev` and `prod`, so use one of those names for a stage deployed through it.

| Field             | Meaning                                                                                                                                                                                                                                                                     |
| ----------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `home`            | Required: `gcp` or `aws`                                                                                                                                                                                                                                                    |
| `region`          | Deployment and registry region                                                                                                                                                                                                                                              |
| `project`, `zone` | GCP project and optional VM zone; choose a zone supporting the configured machine family                                                                                                                                                                                    |
| `login`           | Required/optional provider sessions for this stage                                                                                                                                                                                                                          |
| `registry`        | `artifact-registry` on GCP or `ecr` on AWS, repository and tag policy                                                                                                                                                                                                       |
| `scan`            | Blocking severities and timeout for the registry's post-push image scan; `blockOn: "DISABLED"` explicitly disables that gate. mbuild's pre-build `yarn npm audit --severity high` of production dependencies still runs, so a high advisory blocks the build on every stage |
| `protect`         | Requires confirmation for protected operations; mdeploy refuses removal                                                                                                                                                                                                     |
| `promoteFrom`     | Source stage whose artifacts bootstrap grants this stage access to                                                                                                                                                                                                          |
| `roleArn`         | Optional AWS role to assume after resolving ambient credentials                                                                                                                                                                                                             |
| `deploy`          | Database, cache, storage, ClickHouse, runner and alarm settings consumed by mdeploy                                                                                                                                                                                         |

Do not store passwords or API keys in this declaration: CI carries it as a variable, not a secret.
AWS account identity comes from resolved credentials. GCP project identity is declared explicitly.
`promoteFrom` does not copy configuration or promote artifacts during an ordinary deploy.

## First account registration

Turnstile protection is opt-in: an absent or blank `TURNSTILE_SITEKEY` keeps automatic local
registration and requires no widget settings. To enable it, create a Cloudflare Managed widget
for the actual Dashboard hostname. The API must reach `challenges.cloudflare.com`; the site does
not need Cloudflare CDN proxying. Auth0 continues to authenticate Google, GitHub and email users.

| API setting                    | Required/default                                                              | Delivery                                                          |
| ------------------------------ | ----------------------------------------------------------------------------- | ----------------------------------------------------------------- |
| `TURNSTILE_SITEKEY`            | Optional; nonempty enables protection                                         | Ordinary API configuration; public through `/config` when enabled |
| `TURNSTILE_SECRET_KEY`         | Required when enabled                                                         | Server-side secret                                                |
| `TURNSTILE_EXPECTED_HOSTNAMES` | Required when enabled; comma-separated hostnames without scheme, port or path | Ordinary API configuration; private to the API                    |
| `TURNSTILE_TIMEOUT_MS`         | Positive integer milliseconds; `5000`                                         | Optional API configuration                                        |

The API validates enabled widget settings at startup. `/config` exposes only `turnstile.sitekey`
and the fixed `turnstile.action=signup`; hostname allowlists, timeout and secret remain server-side.
When disabled, `/config` omits `turnstile` and the Dashboard uses the ordinary authenticated flow.
Changes take effect after the API restarts, without rebuilding the Dashboard to change the sitekey.

mdeploy declares the widget settings as optional in `env.selectGroup.api` and marks
`TURNSTILE_SECRET_KEY` in `env.selectGroup.secret`. Seed the credential in the target cloud's
secret store, then write its JSON reference with `mstage env set --json` using the
[secret-reference procedure](../mstage/README.md#secret-references). Accepted examples are
`{"address":"arn:aws:secretsmanager:REGION:ACCOUNT:secret:NAME"}` and
`{"address":"projects/PROJECT/secrets/NAME/versions/VERSION"}`. ECS resolves the reference through
its secret channel; Cloud Run uses `secretKeyRef`. The credential must not be a plaintext API
environment value. Confirm runtime access to the referenced secret before rolling out the API.

With no sitekey, mdeploy omits all widget settings and does not inject an unused secret reference.
For the legacy SST path, enabling protection requires the stage-scoped `TURNSTILE_SECRET_KEY` via `sst secret set`, using
stdin for the value. Its ordinary settings belong in the bootstrap `.env`/stage configuration;
the secret does not. Use `.env.example` for the names and defaults.

## Runner sizing

`deploy.runners.size` selects `small`, `medium`, `large`, `xlarge` or `2xlarge`.
The two largest tiers default to `n4-standard-32` and `n4-standard-64` on GCP,
and `c8i.4xlarge` and `c8i.8xlarge` on AWS.

In each stage, optional
`machineTypes` entries override the cloud machine for individual tiers. Choose
machines that support nested virtualization and the runner's disk configuration.
For example, a GCP stage can configure its runners as follows:

```json
{
  "size": "xlarge",
  "machineTypes": {
    "xlarge": "n4d-standard-32",
    "2xlarge": "n4d-standard-64"
  },
  "rootDiskGb": 100,
  "dataDiskGb": 2048
}
```

On GCP, `deploy.runners.runnerZone` optionally selects a zone within the stage region for newly created slots.
Existing hosts and their data disks retain their recorded zones. See [runner placement](gcp/runners.md#runner-placement).

Disk values are whole GiB from 20 through 4000. Omitting `dataDiskGb` keeps the 200 GiB default;
the IOPS and throughput presets still come from `size`. AWS keeps box state on the root disk and
rejects `dataDiskGb`; configure `rootDiskGb` there.

On GCP, sizing applies at creation. Existing hosts retain their recorded machine types and disk sizes,
so a fleet can keep smaller hosts while new runners use `large` and a 2 TiB data disk. Updating these
settings does not resize existing GCP hosts. `RUNNERS` in the encrypted stage store controls the fleet
count; see [scale out](runners.md#scale-out).

Keep the stage declaration and its GitHub Environment copy synchronized with `mstage config put`.
After out-of-band resizing, refresh deployment state before previewing or applying: Pulumi's
[`ignoreChanges`](https://www.pulumi.com/docs/iac/concepts/resources/options/ignorechanges/#how-ignorechanges-works)
uses recorded state, not an automatic live read.

## Set application values

Run commands from `apps/infra` after [bootstrap](deployment.md#bootstrap-a-stage).
Names are safe to inspect; `--values` and `--json` reveal stored values.

```bash
npm run mstage env list -- --stage dev
npm run mstage env list -- --stage dev --select-group deploy
npm run mstage env set -- STACK_DOMAIN=dev.example.com --stage dev --digest
npm run mstage env set -- SMTP_PASSWORD --stage dev < /secure/path/smtp-password.txt
npm run mstage env digest -- --stage dev
```

Use `--confirm` for a protected stage. For a batch, pipe a JSON object into
`mstage env set -- --stage dev`; `--select-group deploy` filters allowed keys. Inspect the
import, then run `env set -- --stage dev --digest` separately to certify it. Serialize edits: the store is a whole-object
read/modify/write operation, so concurrent writers can lose each other's changes.

Groups in `mstage.env.json` define what each consumer may receive:

| Group            | Consumer                                                             |
| ---------------- | -------------------------------------------------------------------- |
| `deploy`         | Resource graph, public hosts, runner fleet and optional integrations |
| `secret`         | Optional marker for JSON secret references delivered to workloads    |
| `pulumi`         | State passphrase input                                               |
| `api`            | API runtime secrets and optional API integrations                    |
| `proxy`          | Proxy authentication and telemetry settings                          |
| `otel-collector` | Collector authentication                                             |
| `runner`         | Runner telemetry overrides                                           |

`CHECKPOINTS_ENABLED` is an optional `api` key. After deploying a compatible runner,
store `CHECKPOINTS_ENABLED=true` and redeploy the API to enable managed checkpoints.
`MEMORY_CHECKPOINTS_ENABLED` is an optional `api` key for full (memory + disk)
checkpoints. Apply the database migrations and deploy memory-capable runners before
storing `MEMORY_CHECKPOINTS_ENABLED=true` and redeploying the API. The API group
forwards both values on AWS and GCP; an omitted key or `false` keeps the corresponding
admission disabled. Changing the stage store alone does not update an existing API revision.

An array group makes every key required. An object distinguishes `required` from `optional`.
Missing required values fail before deployment. Optional values enable features only when supplied.
The exact key list lives in the manifest; avoid maintaining a second list in a runbook.

## API database connection pool

Set `DB_POOL_MAX` in the stage store to limit the number of PostgreSQL connections per API instance.
Redeploy the API to deliver the value, for example `25`, through the optional API environment group.

`DB_POOL_MIN` opts an instance into a warm connection floor; it defaults to `0` (no retained
connections and no boot warmup), which keeps small database tiers safe without configuration.
Stages sized for it set both knobs, for example `DB_POOL_MIN=20` with `DB_POOL_MAX=25`, so
freshly scaled-out instances absorb request bursts without paying a fresh PostgreSQL connection
setup per request. Size the floor against the database's `max_connections` budget (per-instance
floor × maximum instance count, plus the worker, which is always forced to `DB_POOL_MIN=0`).
`DB_POOL_IDLE_TIMEOUT_MS` defaults to 30 seconds and bounds how long an idle connection above
the floor is retained.

`DB_POOL_AGGRESSIVE_WARMUP_ENABLED` goes further: the API holds every connection up to `DB_POOL_MAX`
for the life of the process, not only the floor, so the idle timeout no longer applies. The deploy
decides the default from the stage name, because every deployed stage reports `ENVIRONMENT=production`:
`stage` and `prod` get `true`, every other stage gets `false`, and an explicit value in the stage store
wins; a blank one counts as unset. Size `DB_POOL_MAX` first: the database must cover the API's maximum instance count times
`DB_POOL_MAX`, twice over while a rollout runs two revisions. The worker never runs it; both providers
force `false` for the worker alongside its `DB_POOL_MIN=0`.

Every ten seconds the API proves up to five of the longest-idle connections with `SELECT 1`, cycling
through the whole pool. One that does not answer within two seconds is discarded and replaced.

With the warmup off, keep `DB_POOL_IDLE_TIMEOUT_MS` positive and at or below five minutes on a traffic-bearing
stage: pg-pool installs no eviction timer at `0`. The network forgets an idle flow after 350 seconds on current AWS instance types and after ten
minutes in a GCP VPC; a connection that outlives that stays open on the API but its replies are
dropped, so the next request fails where a fresh connection would have succeeded. The `DB_POOL_MIN`
floor sits outside that timeout — pg-pool retains the floor past `DB_POOL_IDLE_TIMEOUT_MS`, and with
the warmup off its sockets get no TCP keepalive — so a floor connection that outlives the forgetting
window goes stale exactly the same way. Set `DB_POOL_MIN=0` on a stage where every connection must
age out on the timeout.

For example, run this from `apps/infra` to store a warm floor of 20 for prod. While the warmup is on
the floor is `DB_POOL_MAX`, so the command switches it off. The API reads the value on its next
deployment.

```bash
npm run mstage env set -- DB_POOL_MIN=20 DB_POOL_AGGRESSIVE_WARMUP_ENABLED=false --stage prod
```

## PostHog consent backlog

`POSTHOG_CONSENT_BACKLOG_LIMIT` is an optional API setting for AWS and GCP. It defaults to 1,000 messages per API instance and accepts positive whole numbers.
Only events waiting on an analytics consent cache miss use a slot. Cache hits can send immediately. Each excess cold event increments `posthog_consent_backlog_dropped_total`.

For example, run this from `apps/infra` to store a limit of 250 for dev. The API reads the value on its next deployment.

```bash
npm run mstage env set -- POSTHOG_CONSENT_BACKLOG_LIMIT=250 --stage dev
```

## Google Tag Manager

`GOOGLE_TAG_MANAGER_ID` is an optional API setting, such as `GTM-XXXXXXX`. The API returns it from `/config`, and the Console loads that container for users whose usage analytics is on. Leave it empty to load no Google code.

The Console pushes Google Consent Mode defaults before the container. Every consent type starts denied in the EEA, UK, Switzerland, Brazil and the Crown dependencies, and under Global Privacy Control. Configure tags that need consent, such as ad tags, to require `ad_storage` in the container.

The Console sets `page_location` to the route template plus `utm_*` parameters, so resource IDs and tokens stay out of Google. Fire GA4 page views on the `console_page_view` event, and turn off GA4's automatic and browser-history page views.

```bash
npm run mstage env set -- GOOGLE_TAG_MANAGER_ID=GTM-XXXXXXX --stage dev
```

## HubSpot signup linking

`HUBSPOT_PORTAL_ID`, `HUBSPOT_SIGNUP_FORM_ID` and `HUBSPOT_REGION` are optional API settings. `HUBSPOT_ACCESS_TOKEN` is a [secret reference](../mstage/README.md#secret-references), and mdeploy rejects plain text. Without the token, portal and form, the API sends nothing; see [HubSpot visit linking](../../api/README.md#hubspot-visit-linking).

Store the token in the stage's secret store, then write its pinned address:

```bash
npm run mstage env set -- HUBSPOT_PORTAL_ID=12345678 HUBSPOT_REGION=na2 --stage dev
npm run mstage env set -- 'HUBSPOT_ACCESS_TOKEN={"address":"projects/PROJECT/secrets/NAME/versions/1"}' --json --stage dev
```

Set the reference only after deploying a release that lists the key in `env.selectGroup.secret`. An earlier release would pass the address to HubSpot as the token.

## Agents

`AGENT_ACCOUNT_ENCRYPTION_KEYS` turns on [agent accounts](../../api/README.md#agent-accounts). It is a [secret reference](../mstage/README.md#secret-references), and mdeploy rejects plain text. mdeploy then points agents at the API host's [model relay](../../api/README.md#agent-model-relay).

Store a new key in the stage's secret store with `openssl rand -base64 32`, write its pinned address, and redeploy the API:

```bash
npm run mstage env set -- 'AGENT_ACCOUNT_ENCRYPTION_KEYS={"address":"projects/PROJECT/secrets/NAME/versions/1"}' --json --stage dev
npm run mstage env set -- AGENTS_CONSOLE_ENABLED=true --stage dev
```

- **Order:** set the reference only after deploying a release that lists the key in `env.selectGroup.secret`.
- **Replacing the key:** follow the steps under [agent accounts](../../api/README.md#agent-accounts), because losing the old key disconnects every account. For each step, store the listed value as a new secret version, update the pinned address, then redeploy.
- **ChatGPT plans:** `OPENAI_SIGN_IN_CLIENT_ID` is the client ID OpenAI approved. Register `https://<api host>/api/agent-accounts/chatgpt/callback` with it. Without this setting or a one-time code, people can connect API keys only.
- **ChatGPT plans with a one-time code:** `OPENAI_DEVICE_SIGN_IN=true` needs no client ID. Read [the conditions and the rollout](../../api/README.md#chatgpt-with-a-one-time-code) first.
- **More accounts:** `AGENT_ACCOUNT_TYPES=openrouter,grok` offers those types too. The [list and the checks before each](../../api/README.md#keys-for-other-providers) are with the API.
- Set `AGENT_ACCOUNT_PAIRS` only for [verified agent combinations](../../api/README.md#agent-rollout), such as `claude:bedrock` with `bedrock` in `AGENT_ACCOUNT_TYPES`. Omit it to keep new pairs disabled.

## Invitation link lifetime

Set `ORGANIZATION_INVITATION_TTL_SECONDS` in the stage store to change the default
lifetime for new organization invitations, then redeploy the API:

```bash
npm run mstage env set -- ORGANIZATION_INVITATION_TTL_SECONDS=86400 --stage dev
```

The API group delivers this setting on both AWS and GCP. It defaults to `604800`
(seven days); values must be positive whole seconds that produce a valid expiry date.
Invalid values stop API startup. Existing invitations retain their stored deadlines,
and explicit API `expiresAt` / `expires_at` values override the default. Emails show
the exact deadline in UTC. Opening the link joins after sign-in with the invited email.

## Platform subdomain minimum length

Set `PLATFORM_SUBDOMAIN_MIN_LENGTH` in the stage store, then redeploy the API
with mdeploy using the updated manifest. Run from `apps/infra`:

```bash
npm run mstage env set -- PLATFORM_SUBDOMAIN_MIN_LENGTH=1 --stage dev
```

Use `--confirm` when writing a protected stage. Updating the store alone does
not update a running API. The optional API group delivers this value on both
AWS and GCP; unset or blank values keep the API default of `5`.

The value must be an integer from `1` to `63`; invalid values stop API startup.
For example, `1` permits a new single-character name such as `x` beneath the
configured platform domain, subject to the existing format, reserved-name,
availability and organization quota checks. The minimum applies only to new
claims; existing names remain usable if it increases. The dashboard reads the
minimum from the API, so no frontend setting is needed.

## Cloud Apps

Cloud Apps use the platform PostgreSQL database and organization resources. Their application
databases use Neon. The API group declares `NEON_API_KEY`, `NEON_ORG_ID`, `NEON_REGION`,
`NEON_PG_VERSION`, `NEON_DATABASE` and `NEON_ROLE`, plus the `CLOUD_APP_*` settings in
`mstage.env.json`. `CLOUD_APP_SESSION_SECRET`, `CLOUD_APP_IDENTITY_PRIVATE_KEY`,
`CLOUD_APP_OAUTH_CLIENTS` and `NEON_API_KEY` are secret references: store their values in the
cloud secret manager and store `{"address":"projects/<project>/secrets/<name>/versions/<version>"}`
in the GCP stage store. OAuth clients are a provider-keyed JSON object in the referenced secret.
Register `https://<stage-api-host>/api/apps/auth/callback/<provider>` on each managed
OAuth client before deployment. App owners can copy the same URL from the Dashboard's
sign-in settings when configuring their own client.

The OAuth start and callback routes share the API's anonymous rate limit when
`RATE_LIMIT_ANONYMOUS_*` is configured. On GCP, Cloud Armor also applies a threshold
of 120 requests per minute per client IP across those routes and returns HTTP `429`
for excess requests.

Every API and worker revision receives the same pinned secret versions.
The session secret and RSA identity key references are required by the API and secret groups;
preview and apply reject either missing key before creating a revision. Neon credentials remain
optional for Apps that do not use a database.

The deployment injects the stable API address as `CLOUD_APP_PUBLIC_URL`, the stage's user-domain
suffix as `CLOUD_APP_DOMAIN`, and the existing storage bucket as `CLOUD_APP_SOURCE_BUCKET`.
Source objects are stored under `cloud-apps/`; API/worker object permissions cover this prefix.
`CLOUD_APP_SOURCE_BACKEND` selects GCS on GCP and S3 on AWS.

`CloudAppWorker` uses the API image with `CLOUD_APP_PROCESS_ROLE=worker`. On GCP it has one
Cloud Run instance with CPU available between requests and an internal-only endpoint. On AWS
it is an ECS service with one task. The worker starts after the API, shares its database,
cache and secret configuration, and runs with `RUN_MIGRATIONS=false`; the API role applies
schema migrations. Deployment work, schedules and cleanup belong to the worker role.
CPU and memory use the same provider defaults as the API; there is no separate worker sizing.
The worker polls lazily, so both providers force `DB_POOL_MIN=0` and
`DB_POOL_AGGRESSIVE_WARMUP_ENABLED=false` for it after the inherited
stage environment: the API's retained 20-connection floor is sized for the API's request
front segment, and a second retained floor in the worker would double steady-state pool usage
against the same database and exhaust small Cloud SQL tiers.

Publish the API/proxy images with mbuild, inspect the dev mdeploy preview, then apply the
reviewed commit using the shared deployment workflow. The API image includes the CLI,
Supervisor and Agent artifacts; no standalone CP Box deployment is required.

The first App deployment needs a shared random `CLOUD_APP_SESSION_SECRET` and an RSA private
key in `CLOUD_APP_IDENTITY_PRIVATE_KEY` for RS256 end-user identity. Store both as pinned cloud
secret references. A database-backed App also needs the official Neon API key, organization ID
and region; an App OAuth login needs its provider client ID/secret in `CLOUD_APP_OAUTH_CLIENTS`.
These credentials are separate from the dashboard's OIDC client. Source-bucket identity and
permissions are supplied by mdeploy rather than an access key in the stage store.

For a development branch already pushed to the repository, preview its reviewed commit through
the existing federated CI workflow:

```sh
gh workflow run mdeploy-all.yml --ref codex/cloud-app-integration \
  -f stage=dev -f ref=<full-commit-sha> -f components=api -f apply=false
```

CI builds API/proxy artifacts from that commit and uses the dev Environment's cloud identity.
It cannot build an uncommitted local checkout. A local preview instead requires the gcloud CLI,
its signed-in session and application-default credentials, plus the recovered dev stage
declaration. `mstage env list --stage dev` prints configuration names without their values;
use that before deciding which keys need provisioning. An unavailable credential store does
not establish that a key is absent.

## Built-in images

The curated set is the built-in `base`, `python` and `node` plus each `name=ref` entry in
`BOXLITE_SYSTEM_IMAGES`. The dashboard lists all of it under Built-in, and every organization may
start a box from it without admission. Add an entry only for a public image the operator maintains,
hosted off docker.io. Tenants start any other public image by its ref.

To drop the last entry, remove the key and certify the store again. To keep other entries, `env set`
the list without it instead of `env del`.

```bash
npm run mstage env del -- BOXLITE_SYSTEM_IMAGES --stage dev
npm run mstage env set -- --stage dev --digest
npm run mstage env digest -- --stage dev
```

After the next API deploy the name no longer selects the image. It goes through tenant admission like
any other image, read as the Docker Hub ref `docker.io/library/<name>:latest`, and so does the removed
ref. A warm pool row that names either stops filling.

## Fingerprints and versions

`BOXLITE_STAGE_CONFIG_DIGEST` fingerprints the declared `deploy` group. Use `env set --digest`
after an intentional configuration change, then `env digest` to verify it. It detects configuration
mismatches; it does not prove that a live service has rolled out that configuration.

```bash
npm run mstage env versions -- --stage dev
npm run mstage env list -- --stage dev --version '<stored-version-id>'
```

Version availability depends on object retention. A missing requested version is an error; it does
not silently fall back to the latest object. `mstage` does not merge SST `_fallback` values.

## Secret references

mstage can store JSON references to SSM/Secrets Manager on AWS or Secret Manager on GCP.
A reference is an address, not a plaintext secret. Declare reference keys in `env.selectGroup.secret`
and also in a consumer group; the consumer must support resolving them. mdeploy rejects reference
addresses in groups it would spend directly as environment values. See [mstage](../mstage/README.md#secret-references).

## Carry configuration into CI

```bash
npm run mstage config put -- --stage dev
npm run --silent mstage config get -- --stage dev
```

`put` writes that stage's block to the matching GitHub Environment. `get` reads the environment
variable first, then the local file, and emits `{ "dev": { ... } }`. The setup action restores the
ignored file for a job; promotion restores both source and destination declarations.

The AWS bootstrap `.env` and legacy SST manifest belong to the legacy `boxlite` app.
The current manifest names `boxlite-app`; see [AWS compatibility](../bootstrap/aws/README.md#aws-mdeploy-compatibility). Updating an ignored
local file does not update the encrypted stage store or a GitHub Environment until its corresponding
write command runs. Verify each destination after changing it.

Sources: [config loader](../mstage/src/config/load.ts), [environment handlers](../mstage/src/cli/handlers/env.ts),
[deployment configuration](../mdeploy/src/config.ts), [CI setup](../../../.github/actions/setup-infra/action.yml).
