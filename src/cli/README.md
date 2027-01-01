# BoxLite CLI

Command-line interface for BoxLite — use BoxLite without writing code, with a familiar Docker/Podman-like experience.


For CLI development (build, test, adding commands), see [CLI Development Guide](../../docs/contributing/development/cli.md).


**Platforms:** macOS (Apple Silicon), Linux (x86_64, ARM64)

**Upgrade notice:** existing local boxes with secrets must be recreated with explicit
`headers`, including boxes managed by `boxlite serve`. See the
[required-headers migration notes](../../docs/reference/configuration.md#secrets).

## Overview

The BoxLite CLI (`boxlite`) lets you create, run, and manage BoxLite boxes from the terminal. It targets quick testing, shell scripting and automation, debugging, and demos.


### Key Features

- **Run** — Create a box from an image or prepared rootfs and run a command (interactive, TTY, or detached); supports `-p` (publish ports) and `-v` (volumes)
- **Create** — Create a box from an image or prepared rootfs without running; supports `-p` and `-v`
- **Lifecycle** — Start, stop, restart, remove boxes
- **Inspect** — Show detailed box info (JSON, YAML, or Go template)
- **Exec** — Run commands in a running or safely resumable box
- **Images** — Pull and list OCI images

- **Executions** — List live guest processes with `boxlite top BOX`; reattach with `boxlite attach BOX EXECUTION_ID`, or recover control with `boxlite kill BOX EXECUTION_ID` / `boxlite signal BOX EXECUTION_ID SIGNAL`.
- **Copy** — Copy files between host and box (`boxlite cp`)
- **Output formats** — Table, JSON, or YAML for list/images
- **Shell completion** — Bash, Zsh, Fish

The `boxlite agent` namespace groups eleven commands for agents and turns,
including steering. BOX is positional; `create` and `ls` use `--agent IMPLEMENTATION`.
Other commands use `--agent ID` and `--turn TURN` to select existing work.

See the [agent CLI reference](../../docs/reference/cli/README.md#boxlite-agent)
for commands, grouped options and error behavior.

## Hosted Apps

`boxlite app` deploys a project and manages its hosted environments. These commands ship in the
[BoxLite CLI](#installation).

```sh
boxlite auth login
boxlite app list
boxlite app init shop --create
boxlite app deploy --check
boxlite app deploy -m "Publish storefront"
boxlite app logs --follow
```

In CI, pass an organization key to `boxlite auth login --api-key-stdin` on
stdin. Use `boxlite --context NAME app …` to select a platform login.
`boxlite auth whoami` checks that credential. `boxlite app status --json` shows
the selected environment, its URL and the App’s available sign-in providers.
The App’s **Authentication** tab manages site sign-in providers and visitors.
For example, `boxlite api GET /apps/shop/envs/main/auth` reads their configuration.
See the [App command reference](../../docs/reference/cli/app.md).

## GitHub CI connect (in development)

`boxlite --context dev ci connect GITHUB_ACCOUNT` binds a GitHub App installation
using the selected remote BoxLite context and a browser device authorization.
Public repositories are enabled by default. Use `--allow-private-repositories` to include private repositories, and `--no-browser`
to print the authorization URL without opening it. The account may be a personal
GitHub account or organization.

The command requires BoxLite organization ownership and GitHub installation ownership.
An API key needs `write:boxes` and `delete:boxes`. Current and future App-selected
repositories follow the binding. A conflicting binding is rejected rather than replaced.

The authorization poll is a POST without a body, so the CLI declares `Content-Length: 0` on it.
Some gateways answer a POST without a length with HTTP 411 before it reaches the API.

After connecting, use `runs-on: boxlite` for the configured worker defaults or
`runs-on: boxlite-2vcpu-4gbmem-10gbdisk` for 2 vCPU, 4 GiB RAM and 10 GiB disk.
Both hosted and standalone execution enforce the backend's resource and quota
checks. See [resource labels](../../apps/libs/ci-listener/README.md#resource-labels)
for accepted quantities and conflicting-label rules.

The current API reports `provisioning` after binding; runner capacity is not ready yet.
The API deployment also needs the CI Login OAuth App credentials for authenticated GitHub account-type lookup; user authorization still uses the matching Personal or Organization CI App.

See the [Listener README](../../apps/github-ci-runner/README.md#hosted-connect)
for deployment status and authentication requirements. CI logs and results remain in GitHub
Actions; running jobs use ordinary Box management commands.

## Installation

**Usage reporting is on by default across local and remote clients.**
Set `BOXLITE_TELEMETRY=off` before use to opt out. The service receives
a persistent user UUID, counts and sampled Box operations.
Daily activity includes client OS, architecture, the system time zone
when available and a flag when BoxLite detects WSL2.

The default receiver at `telemetry.boxlite.ai` can retain the full exit
IP and city-level location without automatic expiry.
[Reporting controls and fields](../../docs/concepts/telemetry.md).

### One-line install (Linux & macOS Apple Silicon)

```bash
curl -fsSL https://sh.boxlite.ai | sh
```

Installs to `$HOME/.local/bin/boxlite`. For version pinning, a custom
install dir, and release-artifact verification (sigstore, `SHA256SUMS`,
`gh attestation verify`), see the [CLI Reference's Installation & Verification section](../../docs/reference/cli/README.md#installation--verification).

### cargo install (from source)

```bash
cargo install boxlite-cli
```

### cargo binstall (prebuilt binary)

```bash
cargo binstall boxlite-cli
```

### Homebrew

Coming soon

### Build from Source

```bash
# From repository root
git clone https://github.com/boxlite-ai/boxlite.git
cd boxlite

# Initialize submodules (required)
git submodule update --init --recursive

# Build the CLI
cargo build --release -p boxlite-cli

# Binary: target/release/boxlite
```

### System Requirements

| Platform       | Architecture          | Status           |
|----------------|-----------------------|------------------|
| macOS          | Apple Silicon (ARM64) | ✅ Supported     |
| Linux          | x86_64                | ✅ Supported     |
| Linux          | ARM64                 | ✅ Supported     |
| Windows (WSL2) | x86_64                | ✅ Supported     |
| macOS          | Intel (x86_64)        | ❌ Not supported |


## Quick Start

### Run a one-off command

```bash
boxlite run python:slim python -c 'print("Hello from BoxLite!")'
```

### Run interactively with a TTY

```bash
boxlite run -it alpine:latest /bin/sh
```

### Create a box and run in the background

```bash
# Create and start (prints box ID)
boxlite run -d --name mybox alpine:latest sleep 3600

# Run a command in the box
boxlite exec mybox echo "Hello"

# List boxes
boxlite list -a

# Stop and remove
boxlite stop mybox
boxlite rm mybox
```

### Pull an image and list images

```bash
boxlite pull alpine:latest
boxlite images
```

## Checkpoint management

Only `--name` may accompany `create --checkpoint` among creation flags.
Explicit defaults such as `--auto-delete 0` and `--network enabled` also reject;
global connection options remain available.

Checkpoints are managed by the selected REST server. Local runtimes return
an unsupported-operation error. Checkpoints capture disk and execution
configuration, survive source deletion, and can create multiple boxes.

`checkpoint create --kind <disk|full>` selects the capture type. `disk` is the
default and requires a stopped, idle box. `full` also captures guest memory and
VM state and requires a running box. Before requesting a full capture, the CLI
checks that `GET /v1/config` reports `memory_checkpoints_enabled: true`.

```bash
# Use a REST context, or pass --url with the selected server.
boxlite --url https://api.example.com stop source
# Wait until ready before creating boxes from the checkpoint:
boxlite --url https://api.example.com checkpoint create source --name dev-base --wait --timeout 600
# Or return immediately (prints ID; stderr hints if state is creating):
# boxlite --url https://api.example.com checkpoint create source --name dev-base
boxlite --url https://api.example.com checkpoint list
boxlite --url https://api.example.com checkpoint inspect dev-base

# Saved execution settings are inherited; only --name may accompany --checkpoint.
boxlite --url https://api.example.com create --checkpoint dev-base --name worker
boxlite --url https://api.example.com checkpoint delete dev-base
```

A capture can initially report `creating`; wait for `ready` before use. Without
`--wait`, `checkpoint create` still prints only the checkpoint ID to stdout and,
when the returned state is `creating`, writes a short hint to stderr pointing to
`boxlite checkpoint inspect <id>` or `--wait`. If the initial state is `failed`,
the command exits non-zero with the ID and `error_reason`.

Pass `--wait` to poll until the checkpoint reaches a terminal state (`ready`
prints the ID and exits 0; `failed`, unexpected states, timeouts, or Ctrl-C exit
non-zero without printing an ID to stdout). `--timeout SECONDS` (default `300`,
range `1..=86400`) requires `--wait`.

`checkpoint list` shows checkpoints in all states by default, including
`creating` and `failed`. In table output, `creating` and `failed` rows with
`size_bytes == 0` render `SIZE` as `-`. When any listed row is `failed` or has a
non-empty `error_reason`, the table adds an `ERROR` column with collapsed
whitespace truncated to 60 characters (`-` for healthy rows); `--format json`,
`--format yaml`, and `-q`/`--quiet` are unchanged. Use `checkpoint inspect <id>`
(alias for `get`) to view the full `error_reason`.

Capture never automatically stops a Box. `create --checkpoint` refuses an image,
`--rootfs` and every other create option before sending a request. Deleting a
checkpoint leaves boxes created from it intact; `--force` tolerates absence and
never bypasses active use.

A checkpoint is a rootfs source for `create`, beside an image or `--rootfs`, so
the `checkpoint` subcommands only manage checkpoints. The CLI and SDKs do not
replace an existing box from a checkpoint; remove the box and create a new one.

Storage and capture coordination belong to the server.
The SDK's `CheckpointHandle` only validates inputs and sends REST requests.
Local `serve` reports `checkpoints_enabled: false` and
`memory_checkpoints_enabled: false` and exposes no checkpoint management routes.
Use `import ARCHIVE` to import a binary archive.
The cloud runner verifies the downloaded artifact SHA before ordinary native
import, which owns archive validation; this creates no local
checkpoint catalog or recovery records.

## Connecting to a remote server

To target a remote BoxLite REST server instead of the local runtime, sign in
with `boxlite auth login`. Three login methods are supported:

| Method      | When to use                                            | Token type           |
|-------------|--------------------------------------------------------|----------------------|
| `api-key`   | CI / automation, or a server-minted long-lived key     | Opaque `blk_…` key   |
| `browser`   | Local developer machine with a desktop browser         | OIDC access token    |
| `device`    | SSH session / headless container with no browser       | OIDC access token    |

After browser sign-in, return to your terminal to confirm the result. The local
callback page receives the response before the CLI exchanges it for tokens.
It loads no remote resources and displays no authentication parameters.

Create a named context with `auth login`, then select it once with
`boxlite context use NAME`. Subsequent commands use that context automatically.
`BOXLITE_API_KEY` overrides the selected context's bearer credential; its URL and
tenant path remain in effect.

```bash
# Browser OIDC against a control plane (default for `auth login` on a TTY).
# Requires the IdP admin to have registered `http://127.0.0.1:5555/callback`
# in the SPA application's Allowed Callback URLs — see apps/infra/README.md
# "Callback URL mismatch" for the one-time setup.
boxlite --context cloud auth login --url https://<your-control-plane>/api
boxlite context use cloud
boxlite list

# Same target, headless (SSH / no browser): prints a code + URL to type into
# any browser on another device.
boxlite --context cloud auth login --url https://<your-control-plane>/api --no-browser

# Local boxlite serve with a static API key (unchanged from the original behavior).
boxlite --context local auth login --url http://localhost:8100  # interactive paste
echo "$KEY" | boxlite --context local auth login --url http://localhost:8100 --api-key-stdin

# CI via env vars only — no `auth login` call needed.
BOXLITE_API_KEY=$KEY BOXLITE_REST_URL=https://<your-server> boxlite list
```

Credentials are stored at `<BOXLITE_HOME>/credentials.toml` (default
`~/.boxlite/credentials.toml`, perms `0600`). OIDC
sessions auto-refresh on use when within 5 minutes of expiry; if the refresh
token is rejected (`invalid_grant`) the CLI prompts you to re-run `auth login`.

`boxlite context ls` marks the effective context with `*`; `boxlite context show`
prints its name. `--context NAME` or `BOXLITE_CONTEXT=NAME` overrides the saved
selection without changing it. The old `--profile` and `BOXLITE_PROFILE` spellings
remain supported. Login saves credentials but does not change the current context.

`boxlite context use default` restores the pre-context configuration: a URL
override or existing `default` credentials select REST; otherwise commands use
the embedded runtime. `boxlite context use embedded` always selects the embedded
runtime, including after a `default` login; `auth login` cannot store
credentials under that name. Context selection is stored separately in
`<BOXLITE_HOME>/cli.toml`. See [context selection and precedence](../../docs/reference/cli/README.md#boxlite-context)
for URL overrides and missing contexts.

## Commands Reference

> For an exhaustive man-page-style reference (shared flag groups, volume/port grammar,
> exit codes, configuration file format), see the
> [CLI Reference](../../docs/reference/cli/README.md).

### Global flags

Place these options before the top-level command or after the complete command
path. A parent command accepts only options shared by all of its children, so
write `boxlite auth status --url URL` (or `boxlite --url URL auth status`), not
`boxlite auth --url URL status`. Each command's help shows only options it can
use. Executing invocations reject unsupported options; Clap's `--help` and
`--version` display actions remain terminal.

| Flag | Scope | Description |
|------|-------|-------------|
| `--debug` | all commands except `completion` | Enable debug output. Precedence: `--debug` > `RUST_LOG` env > default (`warn`). |
| `--home PATH` | local runtime + credentials + contexts | Absolute BoxLite home directory (default: `~/.boxlite`). `BOXLITE_HOME` is the env spelling. |
| `--registry REGISTRY` | `run`, `create`, `pull`, `serve` | Image registry (repeatable; prepended to config). |
| `--config PATH` | local-capable commands | JSON config file path (e.g. for `home_dir` and `image_registries`). |
| `--url URL` | REST-capable commands | Connect to a remote BoxLite REST server instead of the local runtime. Env: `BOXLITE_REST_URL`. |
| `--context NAME` | REST-capable commands + `auth` + `context` | Override the saved current context. Env: `BOXLITE_CONTEXT`. Legacy aliases: `--profile`, `BOXLITE_PROFILE`. |
| `--path-prefix VALUE` | REST box/volume commands | Routing-slot value for `/v1/<prefix>/...`; overrides the selected context. `--path-prefix=''` clears it. Env: `BOXLITE_REST_PATH_PREFIX` (empty also clears). |

### Network policy updates

```bash
boxlite network inbound mybox enabled
boxlite network outbound mybox enabled --allow-net '*.example.com'
boxlite network outbound mybox enabled --deny-net 'private.example.com:443'
boxlite network outbound mybox enabled --clear-deny-net
boxlite network outbound mybox disabled
boxlite inspect mybox
```

Each command replaces one direction. Repeat `--allow-net` and `--deny-net` for multiple outbound rules.
Omitting `--allow-net` clears the allowlist.

Include the denials to retain, or specify `--clear-deny-net` to remove them all.
Inbound accepts no list and disabled outbound accepts no `--allow-net`. See [networking](../../docs/guides/networking.md#updating-a-running-box)
for runtime support, connection lifetime and persistence.

### Resource resize

Resize CPU, memory, and/or root disk on a Linux x86_64 native Box (running or stopped), or across `boxlite serve` and Cloud REST:

```bash
boxlite resize mybox --cpus 4 --memory 2048 --disk-size 20
boxlite resize mybox --format json        # query current allocation
boxlite volume create data --backend performance
```

Flags can be combined in one call (applied in order: memory → CPU → root disk). Disk resize is grow-only.

### Managed outbound proxies

Use a Cloud context with an HTTPS API endpoint. A proxy administrator can register
an organization endpoint with `write:proxies`.

The optional credential file contains
a JSON object with `username` and `password`. Redirect it from a private file.

```bash
REGISTRATION_ID=$(boxlite outbound-proxy create corp https://proxy.example --credential-stdin < login.json)
boxlite outbound-proxy list
boxlite outbound-proxy get corp
```

Save the ID printed by `create` for updates and deletion, including retries.
If you have read permission, `get` also returns the current `registration_id`.
If the name points to a different registration, inspect it before proceeding.

When replacing a login, also supply the intended endpoint URL.

```bash
boxlite outbound-proxy update corp --registration-id "$REGISTRATION_ID" \
  --endpoint "$ENDPOINT" --credential-stdin < replacement.json
boxlite outbound-proxy update corp --registration-id "$REGISTRATION_ID" --clear-credential
```

Listing and inspecting endpoints require `read:proxies`. Creating, updating
and deleting proxies require `write:proxies`.

HTTP and SOCKS5 can expose the login in plaintext between
the Runner and the proxy. Use HTTPS for that hop when the login is sensitive.

With `write:boxes`, use a name without reading the registry. A running Box needs
a proxy-capable V2 Runner and a network initialized for live binding. Restart a
Box created on an older Runner before its first binding.

```bash
boxlite create --name mybox --outbound-proxy corp --outbound-udp proxy alpine
boxlite outbound-proxy status mybox
```

For an existing unbound Box, use `boxlite outbound-proxy bind mybox corp`.
Binding changes send only the proxy name or an explicit null and preserve the current rules.
Rule updates keep the binding, even if the update fails.

Status reads the saved name and UDP preference from Box details.
First binding blocks external UDP by default. Use `--outbound-udp proxy` on
`create` or `run` to enable forwarding through a compatible proxy.

To change UDP routing on a bound Box, include the full policy when replacing rules.
Include any existing denials you want to retain.

UDP datagrams carry no hostname, so a domain rule alone cannot allow them.
Allow the destination IP or CIDR and port. Replace the example address below
with your target's public IP to forward UDP on port 443 through the bound proxy.

```bash
boxlite network outbound mybox enabled --allow-net 192.0.2.1:443 --udp proxy
```

Use `--udp blocked` to block external datagrams or omit the flag to keep the current setting.

If creation times out or the server cannot confirm fractional CPUs, inspect
the returned Box ID before creating another Box. If you received no ID, run
`boxlite list -a` and look for the name you supplied (`mybox` here) before retrying.

Check the saved binding after an uncertain update. A missing acknowledgement
does not establish that the request failed.

Unbind before deleting the registration. Delete it only when no other Box
or checkpoint needs it.

```bash
boxlite outbound-proxy unbind mybox
boxlite outbound-proxy delete corp --registration-id "$REGISTRATION_ID"
```

### Runtime directory mounts

Manage host directory and local volume mounts on a Linux x86_64 native Box.
Enable `custom-kernel` when reopening a Box that uses a custom kernel:

```bash
export BOXLITE_EXPERIMENTAL=custom-kernel
boxlite mount add dev --type bind --source /srv/projects/demo --box-path /workspace --read-only
boxlite mount add dev --type volume --source data --target /data
boxlite mount ls dev
boxlite mount inspect dev --box-path /workspace --format json
boxlite mount rm dev --box-path /workspace
```

None of these commands starts a stopped Box. `--type volume` takes a local volume by id or name in `--source`,
and `--sub-path` mounts one existing directory of it instead of the whole volume, for
example `boxlite mount add dev --type volume --source data --sub-path team/backend --target /work`.
A volume mounts at one target of a Box, so remove the mount at `/data` first.
With `--url`, `--type bind` names a directory on the server host and `--type volume` a
volume in the server's local volume store.
See the [CLI reference](../../docs/reference/cli/README.md#boxlite-mount) for flags,
mount states and errors.

### Guest SSH

```bash
boxlite run -d --name dev alpine:latest tail -f /dev/null
boxlite ssh dev
```

With no operation flag, `boxlite ssh dev` prepares CLI-managed Ed25519 keys and
logs in as `box` using system OpenSSH. Both `ssh` and `ssh-keygen` must be on PATH.
Saved keys are reused; healthy SSH with a matching host identity is not
reconfigured. Changed host identities are rejected rather than overwritten.
Choose one operation with `--install-ssh-config`, `--configure`, `--status`,
`--enable`, `--disable`, `--tunnel`, or `--proxy`; all support local and remote boxes.
`--configure` retains full configuration control and prints status JSON.

To connect later with plain OpenSSH, install an alias once:

```bash
boxlite ssh dev --install-ssh-config
ssh dev
boxlite --context cloud ssh dev --install-ssh-config --alias dev-cloud
ssh dev-cloud
```

Installation prepares SSH and exits without logging in. The default alias is the
resolved box name, or its full ID for unnamed boxes. Reinstalling the same target
updates its entry; a different target requires `--alias NAME` or `--overwrite`.
Overwrite replaces only BoxLite-managed entries, never handwritten Host blocks.
The CLI adds one Include to `~/.ssh/config` and keeps its entries separately in
`~/.boxlite/ssh/config`. Installed aliases pin home, backend, endpoint, context and
routing, while credentials remain in the existing store. User and system SSH
settings still participate, including personal identities and Match conditions;
installation does not guarantee complete configuration isolation. See the
[installation guide](../../docs/guides/ssh.md#managed-openssh-aliases) for safety
checks and lifecycle behavior.

`--proxy` forwards only stdin/stdout; `--tunnel` remains available for a local TCP
listener. Both require enabled SSH. `--enable` restores saved SSH configuration;
`--disable` stops SSH while retaining credentials. Both require a running box.
All SSH operations accept cloud contexts, for example
`boxlite --context cloud ssh dev`. Default login uses the resolved context,
authentication, endpoint and routing prefix for its entire session.
It pins the local managed host key in a private `known_hosts` file and ignores
user OpenSSH configuration without modifying it.
Cloud login requires SSH control, tunnel support and inbound access;
`boxlite serve` supports explicit controls but has no tunnel endpoint.
A local login, proxy or tunnel holds the runtime home lock until it ends.
The default command returns the SSH exit code; non-detached boxes remain alive
until the session ends, then stop when the CLI exits.
See [`boxlite ssh`](../../docs/reference/cli/README.md#boxlite-ssh) for flags and the
[SSH guide](../../docs/guides/ssh.md#cli) for lifecycle rules.

### `boxlite auth login`

Log in to a BoxLite REST server. Supports three flows that all save to
`<BOXLITE_HOME>/credentials.toml` (default `~/.boxlite/credentials.toml`,
perms `0600`):

- **API key** — paste or stdin. Long-lived, org-scoped. Good for CI, SDK
  integrations, `boxlite serve` setups.
- **Browser OIDC** — Authorization Code + PKCE against the IdP that
  `apps/api` is configured for (Auth0, Dex, Okta, etc.). Opens the system
  browser; the CLI listens on `127.0.0.1:5555` for the callback. Mints an
  access token + refresh token; the latter is used to silently refresh
  within 5 minutes of expiry.
- **Device code OIDC** — RFC 8628. Headless / SSH-friendly: prints a short
  code + URL to enter on any browser on another device. Same token type
  and refresh behavior as the browser flow.

On a BoxLite Auth0 deployment, an existing unverified database account must
complete the hosted verification Form through browser login:

```bash
boxlite --context cloud auth login --url https://<your-control-plane>/api --method browser
```

Auth0 Forms cannot run inside refresh-token, device-code, or other
non-interactive exchanges. An SSH user should finish verification through the
BoxLite dashboard in a separate browser, then retry the device login.

When `--method` is unset, the CLI infers it: piped stdin → `api-key` (CI-safe),
while a TTY opens the interactive picker. If Browser is selected from that
picker in a detected headless/SSH environment, the CLI falls back to `device`.

**Usage:** `boxlite auth login [OPTIONS]`

| Option | Description |
|--------|-------------|
| `--url URL` | Server URL (precedence: flag, `BOXLITE_REST_URL`, selected context URL, then `https://api.boxlite.ai`). Self-hosted deployments may require a base path such as `/api`. |
| `--method <api-key\|browser\|device>` | Explicit flow choice. Overrides inference. |
| `--api-key-stdin` | Read the API key from stdin (one line). The flag takes no value, so the secret never appears on argv. Selects API-key login and conflicts with explicit browser/device methods. |
| `--no-browser` | Use device code when no method is explicit; conflicts with API-key stdin and explicit API-key/browser methods. |
| `--callback-port <PORT>` | Local port for the browser-flow callback (default `5555`). **Must match an entry in the IdP's allow-list byte-for-byte** — a different port produces "Callback URL mismatch" exactly like no entry at all. |
| `--issuer URL` | OIDC issuer URL. Overrides what `GET /api/config` returns. Useful for self-hosted Dex tenants where the discovery is wrong. |
| `--client-id ID` | OIDC client_id. Overrides `/api/config`. |
| `--audience VAL` | OIDC audience. Auth0 requires it; Dex tolerates `None`. |

`--context NAME` selects the context to create or update; when omitted, login
uses the effective current context. Login accepts both `--context` and `--url`
because the URL configures that context. `--home PATH` selects the credential and
context preference directory. Login does not switch the saved current context.

**Examples:**

```bash
# Cloud control plane via browser (most common; opens system browser).
boxlite --context cloud auth login --url https://<your-control-plane>/api

# Same target, headless: prints a code + URL.
boxlite --context cloud auth login --url https://<your-control-plane>/api --no-browser

# Local boxlite serve with paste-API-key (interactive).
boxlite --context local auth login --url http://localhost:8100

# CI: API key from stdin (nothing on argv).
echo "$KEY" | boxlite --context local auth login --url http://localhost:8100 --api-key-stdin
```

**Deployment-side setup (one-time, by the IdP admin):**

Browser PKCE login needs the loopback callback `http://127.0.0.1:5555/callback`
registered in the client's **Allowed Callback URLs**. Device login does not use
that callback. It uses the provider's discovered `device_authorization_endpoint`;
older Dex deployments without this field retain the `/device/code` fallback.

For Auth0, configure a public **Native** CLI application with the **Device Code**
grant enabled. Enable **Refresh Token** for the client and **Allow Offline Access**
for the target API to issue renewable sessions. Pass its public ID with
`--client-id` if `/api/config` advertises the dashboard SPA application. Flags
win over server values; `OIDC_CLIENT_ID` is a fallback, not an override for
`/api/config`. Do not provide a client secret. An `unauthorized_client` error
can mean an unknown/wrong client or a disabled grant: check the CLI client ID
and issuer, then ask the IdP administrator to verify the Device Code grant.
The local Rauthy client in `apps/rauthy/bootstrap/clients.json` enables it.

Device login prints the verification URL and one-time user code on stderr.
Complete authorization in a browser while the CLI polls. Ctrl-C cancels polling;
denied, expired, and cancelled attempts do not save a partial session. Retry
`auth login` to obtain a new code. Server response descriptions and bodies are
excluded from device-login errors to avoid exposing credentials.

### `boxlite auth logout`

Remove the selected context from `<BOXLITE_HOME>/credentials.toml` (default
`~/.boxlite/credentials.toml`). Prompts for confirmation unless `--yes` is given.
The current context stays selected; commands fail if its credentials are missing.
Log in again or run `boxlite context use default` to switch back explicitly.

**Usage:** `boxlite auth logout [OPTIONS]`

| Option | Short | Description |
|--------|-------|-------------|
| `--yes` | `-y` | Skip the confirmation prompt |

### `boxlite auth status`

Print the current authentication state: the logged-in URL, the source
(stored file vs env var), the credential type (API key vs OIDC), and for
OIDC sessions the access token's expiry. Offline — no network calls,
no secret material printed. With only `BOXLITE_API_KEY` set, it reports
`https://api.boxlite.ai`.

**Usage:** `boxlite auth status [--url URL | --context NAME]`

**Example output (API key):**

```
Context:         local (from saved context)
Logged in to:    http://localhost:8100
Credential:      API key (from <BOXLITE_HOME>/credentials.toml [local])
```

**Example output (OIDC session):**

```
Context:         cloud (from saved context)
Logged in to:    https://api.boxlite.ai
Credential:      OIDC bearer token (from <BOXLITE_HOME>/credentials.toml [cloud])
Expires:         2026-05-21T15:42:00+00:00
```

### `boxlite auth whoami`

Confirm the active credential's identity by making one authenticated
request to `GET /v1/me`. Unlike `auth status` (offline, only reports where
the credential came from), `whoami` shows the server-resolved principal,
path prefix, and scopes. Triggers a silent OIDC refresh if the access
token is within 5 minutes of expiry.

**Usage:** `boxlite auth whoami [--url URL | --context NAME]`

**Example output:**

```
Logged in as:    dev@acme.test
Name:            Dev McAcme
Principal:       auth0|abc123 (user)
Path prefix:     acme
Server:          https://api.boxlite.ai
Scopes:          box:read, box:write, box:exec, image:read, snapshot:read
```

### `boxlite run`

Create a box from an image (or a prepared rootfs via `--rootfs`) and run a
command, with docker's semantics: `COMMAND` replaces the image's `CMD`, the
image's `ENTRYPOINT` is prepended, and the result **is** the container's init
(PID 1). Omit it and the image's own default runs.

The box lives exactly as long as that command. When it exits, the box stops and
takes its exit code — `boxlite inspect -f '{{.State.ExitCode}}' NAME` reads it
back. `exec` against a box whose command has finished is refused rather than
silently restarting it, because restarting would run the command a second time.

If the init command is missing or non-executable, startup fails: the CLI prints
`Error: ...` to stderr and exits `1`. Only `exec` reports these startup refusals
as completed executions with status `126` or `127`.

**Usage:**

- `boxlite run [OPTIONS] IMAGE [COMMAND]...`
- `boxlite run [OPTIONS] --rootfs PATH [COMMAND]...`

| Option | Short | Description |
|--------|-------|-------------|
| `--rootfs PATH` | | Use a prepared rootfs path instead of pulling/resolving an image |
| `--interactive` | `-i` | Keep STDIN open; conflicts with `--detach` |
| `--tty` | `-t` | Allocate a pseudo-TTY; requires TTY-attached stdin, even with `--detach` |
| `--env KEY[=VALUE]` | `-e` | Set environment variables; a bare key inherits its host value (repeatable) |
| `--workdir PATH` | `-w` | Working directory in the box |
| `--user NAME[:GROUP]` | `-u` | Run as a name/uid and optional group/gid |
| `--entrypoint EXEC` | | Override the image entrypoint |
| `--publish PORT` | `-p` | Publish a TCP box port locally (`80` = automatic host port, `8080:80` = fixed) |
| `--volume VOLUME` | `-v` | Mount a volume: `name:/box` for a managed volume, `./path:/box` for a host bind, `/box` for anonymous |
| `--mount type=volume,source=NAME,target=PATH[,readonly][,sub_path=DIR]` | | Typed managed-volume mount; mutually exclusive with `-v` |
| `--cpus N` | | CPU allocation, e.g. `2` or `0.5`; fractional values require a Linux execution host |
| `--memory MiB` | | Memory limit (MiB) |
| `--disk-size GB` | | Sparse rootfs disk size; smaller values than the base image are ignored |
| `--cap-add CAPABILITY` | | Add a Linux capability (repeatable; accepts `CAP_` prefix or `ALL`) |
| `--cap-drop CAPABILITY` | | Drop a Linux capability (repeatable; accepts `CAP_` prefix or `ALL`) |
| `--network <enabled\|disabled>` | | Outbound network mode (default `enabled`) |
| `--allow-net RULE` | | Allow a hostname, wildcard subdomain, IP or CIDR with an optional port. Repeat for multiple rules. |
| `--deny-net RULE` | | Deny a destination, overriding grants. Name denials also block UDP and unnamed TCP on matching ports. |
| `--inbound <enabled\|disabled>` | | Inbound network mode (default `disabled`) |
| `--net-tx-kbps KBPS` | | Cap what the box sends, in kilobits/sec; `0` or unset is uncapped. Local runtime only; verified on Linux |
| `--net-rx-kbps KBPS` | | Cap what reaches the box, in kilobits/sec; `0` or unset is uncapped. Local runtime only; verified on Linux |
| `--name NAME` | | Name the box |
| `--detach` | `-d` | Run in background, print box ID |
| `--rm` | | Remove the box when it stops; conflicts with lifecycle deadlines and is ignored with `--detach` |
| `--auto-stop DURATION` | | Stop the box after this much inactivity; `0` disables |
| `--auto-delete DURATION` | | Delete the box this long after it stops; `0` disables |
| `--no-auto-resume` | | Ask a REST server to refuse implicit resume after a box has run; first boot is unaffected, and the embedded runtime records but does not enforce it |
| `--vmm <libkrun\|native>` | | Select the VMM (`libkrun` default, or `native` for BoxLite's own VMM); local runtime only |
| `--security <enable\|disable>` | | Embedded-runtime sandbox security (default `enable`; env `BOXLITE_SECURITY`); REST servers own this policy |

`-p` is explicit local publication. Remote REST contexts reject it and direct
the caller to `boxlite network tunnel`.

`DURATION` is seconds when bare, or suffixed: `30s`, `15m`, `2h`, `7d`. The two
deadlines are swept by a server — `boxlite serve` or the cloud — so against the
embedded runtime they are refused rather than silently reinterpreted. See the
[CLI reference](../../docs/reference/cli/README.md) for the sweep's granularity
and how `--rm` differs between the two.

**Examples:**

```bash
boxlite run alpine:latest echo "Hello"
boxlite run -it --rm alpine:latest /bin/sh
boxlite run -d --name openclaw -p 18789:18789 ghcr.io/openclaw/openclaw:main
boxlite run -v /host/data:/app/data alpine:latest cat /app/data/hello.txt
boxlite run --rootfs /path/to/rootfs /bin/sh
boxlite run --cap-drop ALL --cap-add NET_BIND_SERVICE nginx:alpine
boxlite run --vmm libkrun alpine:latest echo "Explicit libkrun"
```

### `boxlite create`

Create a box without starting it.

`COMMAND` is stored, not run — it becomes the box's main command when the box is
next started, exactly as under `run`. A box created *with* one is a job, and
`exec`/`cp` will not start it implicitly (that would run the command); start it
deliberately with `boxlite start`. A box created *without* one boots the image's
default, and `exec` still starts it on demand.

**Usage:**

- `boxlite create [OPTIONS] IMAGE [COMMAND]...`
- `boxlite create [OPTIONS] --rootfs PATH [COMMAND]...`

| Option | Short | Description |
|--------|-------|-------------|
| `--rootfs PATH` | | Use a prepared rootfs path instead of pulling/resolving an image |
| `--name NAME` | | Name the box |
| `--env KEY[=VALUE]` | `-e` | Environment variables; a bare key inherits its host value |
| `--workdir PATH` | `-w` | Working directory |
| `--entrypoint EXEC` | | Override the image entrypoint |
| `--publish PORT` | `-p` | Publish a TCP box port locally (`80` = automatic host port, `8080:80` = fixed) |
| `--volume VOLUME` | `-v` | Mount a volume: `name:/box` for a managed volume, `./path:/box` for a host bind, `/box` for anonymous |
| `--mount type=volume,source=NAME,target=PATH[,readonly][,sub_path=DIR]` | | Typed managed-volume mount; mutually exclusive with `-v` |
| `--cpus N` | | CPU allocation, e.g. `2` or `0.5`; fractional values require a Linux execution host |
| `--memory MiB` | | Memory limit (MiB) |
| `--disk-size GB` | | Sparse rootfs disk size; smaller values than the base image are ignored |
| `--cap-add CAPABILITY` | | Add a Linux capability (repeatable; accepts `CAP_` prefix or `ALL`) |
| `--cap-drop CAPABILITY` | | Drop a Linux capability (repeatable; accepts `CAP_` prefix or `ALL`) |
| `--network <enabled\|disabled>` | | Outbound network mode (default `enabled`) |
| `--allow-net RULE` | | Allow a hostname, wildcard subdomain, IP or CIDR with an optional port. Repeat for multiple rules. |
| `--deny-net RULE` | | Deny a destination, overriding grants. Name denials also block UDP and unnamed TCP on matching ports. |
| `--inbound <enabled\|disabled>` | | Inbound network mode (default `disabled`) |
| `--net-tx-kbps KBPS` | | Cap what the box sends, in kilobits/sec; `0` or unset is uncapped. Local runtime only; verified on Linux |
| `--net-rx-kbps KBPS` | | Cap what reaches the box, in kilobits/sec; `0` or unset is uncapped. Local runtime only; verified on Linux |
| `--auto-stop DURATION` | | Stop the box after this much inactivity; `0` disables; requires a REST server |
| `--auto-delete DURATION` | | Delete the box this long after it stops; `0` disables; requires a REST server |
| `--no-auto-resume` | | Ask a REST server to refuse implicit resume after a box has run; first boot is unaffected, and the embedded runtime records but does not enforce it |
| `--vmm <libkrun\|native>` | | Select the VMM (`libkrun` default, or `native` for BoxLite's own VMM); local runtime only |
| `--security <enable\|disable>` | | Embedded-runtime sandbox security (default `enable`; env `BOXLITE_SECURITY`); REST servers own this policy |

`-p` is explicit local publication. Remote REST contexts reject it and direct
the caller to `boxlite network tunnel`.

**Examples:**

```bash
boxlite create --name mybox alpine:latest
boxlite create -p 18789:18789 -v /data:/app/data --name openclaw ghcr.io/openclaw/openclaw:main
boxlite create --rootfs /path/to/rootfs --name local-rootfs
boxlite create --cap-drop NET_RAW --name hardened alpine:latest
boxlite create --vmm libkrun --name dev alpine:latest
boxlite start mybox
boxlite start openclaw
```

### `boxlite exec`

Run a command in a box. A safely resumable stopped box starts implicitly; a
job box whose start would run or re-run its user-selected main command is
refused, so start that box deliberately with `boxlite start` first.

**Usage:** `boxlite exec [OPTIONS] BOX -- COMMAND [ARGS]...`

| Option | Short | Description |
|--------|-------|-------------|
| `--interactive` | `-i` | Keep STDIN open; conflicts with `--detach` |
| `--tty` | `-t` | Allocate a TTY; foreground mode requires TTY-attached stdin, while detached mode attaches no stdin |
| `--env KEY[=VALUE]` | `-e` | Environment variables; a bare key inherits its host value |
| `--workdir PATH` | `-w` | Working directory |
| `--user NAME[:GROUP]` | `-u` | Run as a name/uid and optional group/gid |
| `--detach` | `-d` | Run in background (don’t wait) |

**Example:**

```bash
boxlite exec -it mybox -- /bin/sh
```

For `exec`, a command the guest refuses to start is a completed execution:
foreground `boxlite exec` exits `127` when the executable is not found and
`126` when it exists but is not executable. The guest's diagnostic goes to
stderr without a TTY, or to merged stdout with `--tty`. The same execution
statuses and streams come back through `boxlite serve` over REST. Rejection of
the box's init command during `run` remains a CLI error with exit code `1`.

`126`/`127` are the special codes for an `exec` startup refusal; every other
value keeps its usual meaning.

### `boxlite list` (alias: `ls`, `ps`)

List boxes.

**Usage:** `boxlite list [OPTIONS]`

| Option | Short | Description |
|--------|-------|-------------|
| `--all` | `-a` | Show all boxes (default: running only) |
| `--quiet` | `-q` | Show only IDs; conflicts with `--format` |
| `--format FMT` | | Output format: `table`, `json`, `yaml`; conflicts with `--quiet` (default: `table`) |

### `boxlite start`

Start one or more stopped boxes.

**Usage:** `boxlite start BOX [BOX ...]`

### `boxlite stop`

Stop one or more running boxes.

**Usage:** `boxlite stop BOX [BOX ...]`

### `boxlite restart`

Restart one or more boxes.

**Usage:** `boxlite restart BOX [BOX ...]`

### `boxlite rm`

Remove one or more boxes.

**Usage:** `boxlite rm [OPTIONS] BOX [BOX ...]` or `boxlite rm [OPTIONS] --all`

| Option | Short | Description |
|--------|-------|-------------|
| `--force` | `-f` | Force remove (e.g. running box) |
| `--all` | `-a` | Remove all boxes (prompts unless `--force`) |

### `boxlite pull`

Pull an image from a registry.

**Usage:** `boxlite pull [OPTIONS] IMAGE`

| Option | Short | Description |
|--------|-------|-------------|
| `--quiet` | `-q` | Only print digest |

### `boxlite inspect`

Display detailed information on one or more boxes (JSON, YAML, or Go-style template).

**Usage:** `boxlite inspect [OPTIONS] [BOX ...]` or `boxlite inspect --latest`

| Option | Short | Description |
|--------|-------|-------------|
| `--latest` | `-l` | Inspect the most recently created box (cannot be used with BOX) |
| `--format FMT` | `-f` | Output: `json`, `yaml`, or a Go template (e.g. `{{.State.Status}}`, `{{.Id}}`). Default: `json`. Table format is not supported. |

`Network` holds both directions of the box's policy, `Outbound` and `Inbound`,
each with `Mode` (`enabled` or `disabled`) and `AllowNet`. It is `null` when the
runtime does not know the policy, such as a REST server that predates it.
`Vmm` reports the box's VMM (`libkrun` or `native`) for local boxes, or `null`
for REST boxes.

**Examples:**

```bash
boxlite inspect mybox
boxlite inspect -f '{{.State.Status}}' mybox
boxlite inspect -f '{{.Vmm}}' mybox
boxlite inspect -f '{{.Network.Inbound.Mode}}' mybox
boxlite inspect --latest -f yaml
boxlite inspect box1 box2 -f json
```

### `boxlite images`

List cached images.

**Usage:** `boxlite images [OPTIONS]`

| Option | Short | Description |
|--------|-------|-------------|
| `--quiet` | `-q` | Show only image IDs; conflicts with `--format` |
| `--format FMT` | | Output format: `table`, `json`, `yaml`; conflicts with `--quiet` |

### `boxlite cp`

Native copies stream tar chunks while packing or extracting, without staging a
complete archive. Transfers can leave partial destination files on failure;
failed uploads can also leave root-owned files because ownership is adjusted
after successful extraction. Older remote peers may buffer transfers.

Copy files or directories between host and box.

**Usage:** `boxlite cp [OPTIONS] SRC DST`

- **SRC / DST:** host path or `BOX:PATH` (e.g. `mybox:/app/data`). A directory `SRC` lands as
  `docker cp` lands it: it becomes a `DST` that does not exist, and lands under its own name in
  one that does. End `SRC` with `/.` to copy its contents either way.

| Option | Description |
|--------|-------------|
| `--follow-symlinks` | Follow symlinks when copying (local runtime only) |
| `--no-overwrite` | Do not overwrite existing files (host-to-box over REST requires server chunked-upload support; box-to-host is local runtime only) |

**Examples:**

```bash
boxlite cp ./local.txt mybox:/workspace/
boxlite cp mybox:/app/out ./output
boxlite cp ./dist/. mybox:/srv            # the contents of ./dist, not dist/ itself
```

Paths at or under a mount inside the box are refused in both directions — `/tmp`,
`/dev/shm`, volumes, and the `/etc/hosts`, `/etc/hostname`, `/etc/resolv.conf` binds.
`cp` works on the rootfs layer from outside the box's mount namespace, so such a
copy would write where nothing in the box can see it, or read back the image's file
rather than the one the box has.

A directory that merely *contains* a mount differs by direction: copying one **out** is
refused (`boxlite cp box:/etc ./etc`), while copying **in** is allowed and refused only
if a file would land on a mount — so `boxlite cp ./x box:/etc` works.

Copy a path outside the mount, or pipe a tar through
`boxlite exec`. Files copied in are owned by the box's exec user.

### `boxlite info`

Display system-wide runtime information (version, paths, host/virtualization, box and image counts). Default output is YAML.

**Usage:** `boxlite info [OPTIONS]`

| Option | Description |
|--------|-------------|
| `--format FMT` | Output format: `yaml`, `json` (default: `yaml`). Table format is not supported. |

**Output fields:** `version`, `homeDir`, `virtualization`, `os`, `arch`, `boxesTotal`, `boxesRunning`, `boxesStopped`, `boxesConfigured`, `imagesCount`.

**Examples:**

```bash
boxlite info
boxlite info --format json
```

## Shell completion

Generate completion scripts for your shell:

```bash
# Bash
boxlite completion bash > /etc/bash_completion.d/boxlite
# or for current user
boxlite completion bash > ~/.local/share/bash-completion/completions/boxlite

# Zsh
boxlite completion zsh > "${fpath[1]}/_boxlite"

# Fish
boxlite completion fish > ~/.config/fish/completions/boxlite.fish
```

Then reload your shell or source the file.

## Environment variables

| Variable | Description |
|----------|-------------|
| `BOXLITE_HOME` | Runtime, credential, and context preference directory (default: `~/.boxlite`). Overridden by `--home`. |
| `BOXLITE_REST_URL` | REST server endpoint; equivalent to `--url`. |
| `BOXLITE_API_KEY` | Long-lived API key sent as `Authorization: Bearer`. Overrides any stored credentials. |
| `BOXLITE_CONTEXT` | Override the saved current context; explicit `--context` takes precedence. |
| `BOXLITE_PROFILE` | Legacy fallback when `BOXLITE_CONTEXT` is unset or empty. |
| `BOXLITE_REST_PATH_PREFIX` | REST routing path segment; equivalent to `--path-prefix`. |
| `BOXLITE_SECURITY` | `run`/`create` sandbox preset; equivalent to `--security`. |
| `BOXLITE_SERVE_API_KEY` | Expected bearer key for `serve`; equivalent to `serve --api-key`. |
| `OIDC_ISSUER`, `OIDC_CLIENT_ID`, `OIDC_AUDIENCE` | OIDC login fallbacks after flags and server discovery. |
| `BOXLITE_LOG_FILE` | Explicit JSON log-file path for any command; `serve` otherwise defaults to `<BOXLITE_HOME>/logs/serve.log`. |
| `BOXLITE_EXPERIMENTAL` | Comma-separated RC features: `custom-kernel`, `nested-virtualization`. |
| `BOXLITE_RECONNECT_GRACE` | `serve` reconnect grace (default `5m`). |
| `BOXLITE_SHUTDOWN_GRACE` | `serve` shutdown-stage grace (default `30s`). |
| `BOXLITE_MAX_SESSION_LIFETIME` | `serve` session hard cap (default `24h`). |
| `SSH_CONNECTION` | `auth login` headless detection; choosing Browser from the TTY picker falls back to device flow when set. |
| `RUST_LOG` | Log level: `trace`, `debug`, `info`, `warn`, `error`. Use `RUST_LOG=debug` for troubleshooting. |

## Configuration file

Use `--config PATH` to load a JSON config file. Useful for default registries and other options. See [Image registry configuration](../../docs/guides/image-registry-configuration.md) for details.

## Troubleshooting

### Image pull fails
- Check network and registry access.
- For private registries, see [Image registry configuration](../../docs/guides/image-registry-configuration.md) for details.
- **"Failed to pull manifest"** or **"error sending request for url"** (e.g. to `index.docker.io`): often network-related or Docker Hub rate limit/access in some regions. Retry later, use a mirror, or configure registries via `--registry` / `--config`. See [issue #190](https://github.com/boxlite-ai/boxlite/issues/190) for discussion.
- Enable debug output: `boxlite --debug pull IMAGE` or `RUST_LOG=debug boxlite pull IMAGE`.

### Box fails to start
- Enable debug output: `boxlite --debug run IMAGE [COMMAND]...` or `RUST_LOG=debug boxlite run IMAGE [COMMAND]...`.



## Further documentation

- [BoxLite README](../../README.md) — Project overview and SDK quick starts
- [Getting started](../../docs/getting-started/README.md) — Prerequisites and platform setup
- [Reference](../../docs/reference/README.md) — Python, Node, Rust, C API reference


## License

Licensed under the Apache License, Version 2.0. See [LICENSE](../../LICENSE) for details.
