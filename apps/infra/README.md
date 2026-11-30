# BoxLite infrastructure

BoxLite's hosted apps include the API/dashboard, proxy, VM runner fleet and collector.
Each cloud has its own architecture and operational procedures; the shared tools are mstage, mbuild and mdeploy.

## Choose a cloud

| Task | [AWS guide](docs/aws/README.md) | [GCP guide](docs/gcp/README.md) |
| --- | --- | --- |
| Understand the system | [Architecture](docs/aws/architecture.md) | [Architecture](docs/gcp/architecture.md) |
| Bootstrap and deploy | [Deployment](docs/aws/deployment.md) | [Deployment](docs/gcp/deployment.md) |
| Operate runners | [Runner operations](docs/aws/runners.md) | [Runner operations](docs/gcp/runners.md) |
| Trace connectivity | [Networking](docs/aws/networking.md) | [Networking](docs/gcp/networking.md) |
| Inspect access | [Security](docs/aws/security.md) | [Security](docs/gcp/security.md) |
| Operate telemetry | [ClickHouse](docs/aws/clickhouse.md) | [ClickHouse](docs/gcp/clickhouse.md) |
| Configure identity/mail | [Identity and mail](docs/aws/identity-and-mail.md) | [Identity and mail](docs/gcp/identity-and-mail.md) |
| Estimate costs | [Costs](docs/aws/costs.md) | [Costs](docs/gcp/costs.md) |

## Shared references

- [Configuration and secrets](docs/configuration.md), [deployment commands](docs/deployment.md) and [runner artifact commands](docs/runners.md).
- [mstage](mstage/README.md): identity, stage values, CI declarations and state recovery.
- [mbuild](mbuild/README.md): container publication, verification and promotion.
- [mdeploy](mdeploy/README.md): engine selection, inputs, intent and protection.
- [Release runbook](docs/release.md): tag a version, publish its application images and roll it out to prod.
- [Observability configuration](docs/clickhouse.md), [Auth0 login and branding](docs/identity-and-mail.md), and [status page](docs/status-page.md).
- [Stable launchers](scripts/README.md) and [Auth0 assets](auth0/branding/README.md).

## Deploy an existing stack

Follow the selected cloud's deployment guide before the [shared preview/apply workflow](docs/deployment.md#deploy-an-existing-stack).
A successful `npm run bootstrap` does not establish that every runtime prerequisite is present.

## Cloudflare API token

See [DNS credentials](docs/deployment.md#cloudflare-api-token) for token scope and the cloud guides for storage destinations.

## Validate changes

Run from the repository root:

```bash
make test:apps:infra
make coverage:infra
make test:apps:infra-config
```

On macOS, install GNU coreutils and flock (`brew install coreutils flock`) and prepend its
`libexec/gnubin` directory to the command's `PATH` when running these suites.
The Linux runner cleanup tests execute GNU `realpath` and `rm --one-file-system`;
their confinement wrapper uses Homebrew's `grm` on macOS and `/bin/rm` on Linux.

Temporary checkout fixtures clear Git's repository variables for child commands,
keeping setup and verification in the fixture when Git hooks run.

`test:apps:infra` typechecks tooling and runs the infrastructure suites. `coverage:infra` runs those same
checks with c8 and writes repository-relative LCOV to `target/coverage/infra/lcov.info`, including
unloaded production modules at zero coverage. Setup reinstalls dependencies if the c8 executable is
missing, including older installs that already have `node_modules`. CI uploads this report under the `infra` flag;
infrastructure changes cannot use the empty-upload path. The wheel smoke fixture copies Python
sources while omitting native extensions, so unrelated missing modules cannot mask a broken wheel.
`test:apps:infra-config` installs SST's platform and typechecks the full configuration.
Runtime synthesis tests load SST builders through dynamic module paths so tooling-only typechecking
does not require generated SST globals.
Registration synthesis tests execute `deployStack()` through the API service constructor with
recording cloud-resource doubles and real Pulumi secret Outputs. They verify opt-in Turnstile
settings, timeout defaults and enabled stage-secret delivery without contacting cloud providers.
For documentation-only edits, check local links,
anchors, Mermaid rendering and existing documentation contracts; a cloud apply is not validation.

The [wrapper tests](deployment/pulumi-logs.test.ts) for release preflight, state export, repeated termination
and detached-child cancellation use a PID file as the child's readiness signal.
Install signal handlers and finish fixture setup before writing the PID to a sibling temporary file.
Rename it to the polled path so the parent can read the complete PID and interrupt the wrapper immediately.

For local OAuth preparation, `make test:apps:infra:auth0` runs the tooling typecheck and Auth0 bootstrap,
login-policy, email-provider, MCP configuration, and configure-login command tests.
It requires no live tenant or management credentials.
These fixtures verify configuration behavior and rollback; they cannot prove the production Action, clients, or grants are deployed.
