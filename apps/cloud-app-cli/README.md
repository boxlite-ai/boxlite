# Cloud App CLI

`boxlite-app` deploys and operates an App through the platform API. The handoff prompt provides
the organization API URL, CLI package URL, App name, and environment. Use an existing
organization API key with Apps permissions. `boxlite-app login` saves the key by
`BOXLITE_API_URL`. An explicit `BOXLITE_API_KEY` takes precedence over the saved credential.

Select the App with `--app <name>`, an existing `.boxlite/link.json`, or `BOXLITE_APP`.
`boxlite-app init --app <name>` links the directory for later `check`, `plan`, `apply`, and
`deploy` commands. `boxlite-app --app <name> app pull` also links the directory to
the selected App and environment, so the next plan or deploy uses the pulled spec version.
`boxlite-app docs` includes the Agent guide and command reference offline.

Plans, applies and deployments track the selected environment’s spec version. Switching
environments with `--env` preserves the linked environment’s version.

## Platform sessions

Use `boxlite --context team app whoami` to check the organization and selected App.
An OIDC login refreshes through the platform credential store. To use another
organization you belong to, pass `--path-prefix <organization-id>` before `app`.
In a linked directory, the selected server and organization must match the project.
`boxlite app curl` exchanges an OIDC session for an environment-specific access cookie.

`whoami` and `doctor` report the published App engine version. Upgrade the native
CLI through your original BoxLite installation method. Standalone `boxlite-app`
prints the npm command for the published package.

## Operating one App

Select the App once with `--app` or a project link. Environment commands use
`--env`, then the linked environment, and default to `main` in an unlinked directory.

```sh
boxlite-app --app shop app view --env staging --json
boxlite-app --app shop app activity --limit 10
boxlite-app --app shop app export --env staging --spec-version 3
```

| Operation | Command after selecting the App |
| --- | --- |
| Create one App, then link its project directory | `boxlite-app --app shop app create`, then `boxlite-app init --app shop` |
| Move the App to the recycle bin, restore it, or purge it after deletion | `app delete`, `app restore`, `app delete --permanent` |
| List environments and inspect the selected environment | `app env list`, `app env list --dashboard`, `app env show` |
| Read or refresh the environment screenshot | `app preview -o preview.jpg`, `app preview --refresh` |
| Read the handoff prompt, put an environment to sleep, check a specific path | `app handoff`, `app sleep`, `app probe /health` |
| Read HTTP request history or the supervisor log buffer | `app logs --dashboard`, `app logs --box` |
| Read release details, save source, resume deployment events | `app deployment 3 --details`, `--source source.tar.gz`, `--events --after 12` |
| Inspect database backups or search rows with column types and total count | `app db view`, `app db rows orders --search cart` |
| Configure the App's own OAuth client | `app auth provider github --client-id <id> --secret-stdin` |

App lifecycle commands also accept a positional App name. For example,
`boxlite-app app delete shop --yes` selects `shop` in an unlinked directory.

In scripts, pass `--yes` to confirm deletion. `app delete --permanent` accepts an App
already in the recycle bin. `app restore` addresses that App by name.

`app vars set`, `unset`, `import` and `app secrets ref` edit the local manifest
by default. Pass `--online` to submit an apply directly against the selected
environment. `app vars copy main` replaces its variables and references with
those from the same App's main environment. `app secrets unref MAIL` removes
the environment's reference. `app secrets rm mail` deletes the App-wide value.

Automation can pass a prepared REST payload to `plan --request plan.json` or
`app submit deployment.json --idempotency-key build-42`. The latter returns the
queued deployment and accepts `snapshot_id`, `base_version` and the manifest.
`app upload start`, `put` and `complete` prepare the source snapshot separately.
`deploy --snapshot <id>` can reuse it with a local manifest. The complete option
list and JSON outputs are in the [CLI reference](docs/cli-reference.md).

## Standalone npm package

Existing scripts can continue using `boxlite-app`. Project commands keep the form
`boxlite-app deploy`, and resource commands keep the form `boxlite-app app logs`.
`boxlite-app login` saves an organization key for its API URL and `BOXLITE_API_KEY`
overrides the saved key. Run `boxlite-app docs reference` for standalone syntax.

The matching entries in the unified CLI are `boxlite app login --stdin`,
`boxlite app whoami --json`, and `boxlite app logout`. App login and logout use
the standalone key store. Online App commands use the selected platform context
when configured and fall back to the standalone credentials in an unconfigured
default context. A project linked to another platform or organization requires
its matching context.

## Development

Build and test from the repository root:

```sh
make build:apps:cloud-app-artifacts
make test:apps:cloud-app-cli
make test:apps:cloud-app-supervisor
```

The artifacts are placed in `apps/dist/apps/cloud-app-artifacts/`: the dependency-free npm
package, Agent guide and handoff template, and Linux Supervisor binaries for amd64 and arm64.
The API image contains the same directory. `CLOUD_APP_ARTIFACT_URL` and
`CLOUD_APP_ARTIFACT_VERSION` identify its public release; API organization paths do not identify
artifact URLs.

The Supervisor build accepts `RELEASE_KEY` for Ed25519 release signing. The API Docker build
accepts the BuildKit secret `cloud_app_release_key`; the key remains in the build stage's secret
mount. With no key, development artifacts are unsigned.
