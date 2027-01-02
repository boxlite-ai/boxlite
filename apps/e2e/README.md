# End-to-end test suite

These tests exercise the **full production path**:

```
Python SDK (boxlite.Boxlite.rest) → HTTP → NestJS API → HTTP → boxlite-runner → libkrun VM
```

Cloud runs accept an optional `tag` in the **E2E cloud** workflow, including
reusable calls. For example, `tag=v0.13.1` downloads that release's Python wheel,
Node SDK/native addon and CLI instead of compiling them. Leave `tag` blank to
build clients from the selected checkout, as before. Only stable `vX.Y.Z` tags
are accepted; unavailable artifacts fail the run without falling back to source.

```bash
gh workflow run e2e-cloud.yml -f stage=dev -f tag=v0.13.1
```

Tests still come from the selected checkout and target the selected deployed
stage. On dev, the C domain driver and both Go drivers (`domain-go` and `box-go`)
link the released C library. Go SDK source comes from the release tag.
Cargo builds `domain-rust` and `exists-rust` against the tagged Rust SDK.
When adding a driver, update the release build and the command and output
checks in `tests/scripts/test_e2e_release.py` together. All driver source programs
come from the test checkout, preserving current acceptance coverage. A release
that lacks APIs required by current tests fails those tests or driver builds.
Prod retains its Python-only smoke selection. This input changes client versions;
it does not deploy or change the cloud stack.

The Node release installer removes SDK development/workspace metadata before
adding the test tools, while retaining runtime dependencies. npm resolves peer
dependencies before applying `--omit=dev`; resolving the published SDK's build
metadata can otherwise abort installation with an `edgesOut` error.
To exercise the real npm resolver and TypeScript tools in a temporary checkout,
run `E2E_RELEASE_REAL_NPM=1 make test:unit:scripts` with the workflow's Node/npm
versions. This opt-in check downloads test tools from the npm registry.

Existing `make test:integration:*` tests use the local PyO3 / FFI path
(`Boxlite.default()`) and bypass both the API and the runner — so a bug that
only surfaces on the REST → API → runner chain (e.g. #563's exec-stdout drop,
#627's attach re-drain) will pass those tests and reach production. This suite
exists to catch those.

It sits under `apps/` because the stack it drives — `apps/api`, `apps/runner`,
`apps/proxy` — does. It is **not** an Nx project: there is no `project.json` or
Jest config for Nx to infer, and pytest invokes its polyglot SDK drivers. It is
**not** driven by npm scripts: it runs through the `make test:e2e*` targets.

The wider REST API test flow, from the contract inventory and this suite to the
CLI matrix and both authentication modes, is in
[REST API testing](../../docs/contributing/development/rest-api-testing.md).

## What the suite verifies

### Provider cases

Run `make test:e2e FILTER=provider_` from the repository root to exercise
scenarios adapted from E2B, Daytona, OpenSandbox and Modal. The tests use
BoxLite's REST fixtures and require no provider credentials.

Each test checks the behavior exposed by BoxLite. For example, closing an
HTTP archive early exercises transport cleanup. Raw SDK file streaming
remains untested.

Run `make test:e2e FILTER=provider_stream_completion` to check command output.
The 48-row case requires both streams to arrive intact. For 512-row bursts,
the Runner keeps the last 256 KiB of each stream before the client attaches.
A late attachment can therefore miss a prefix, even part of a row.

The test accepts a missing prefix only if at least 256 KiB arrived on that
stream. The guest's shared 1 MiB buffer can also overflow. The test checks
the retained bytes in order and accounts for each complete `[boxlite]`
drop notice, even when the replay starts inside an earlier notice.

Both UTF-8 tails and the exit code must match. This gives partial coverage
of OpenSandbox's lossless stream test.

### Managed volume subpath failures

`cases/test_volumes.py` checks that Box creation returns HTTP 400 for
two invalid volume subpaths. Each case remounts the volume root after
rejection to check the stored data.

A read-only mount requires an existing directory. The guest classifies a
missing subpath as `invalid_argument` and keeps the specific diagnostic in
the error message.

| Subpath | Required diagnostic | Check after remount |
| --- | --- | --- |
| Missing directory on a read-only mount | `VOLUME_SUBPATH_NOT_FOUND` | The missing path and its parent remain absent. |
| Regular file | `VOLUME_SUBPATH_INVALID` | The file still contains the original data. |

### Managed checkpoints

`cases/test_checkpoints.py` exercises stopped-source export and upload, source deletion and
creating a Box from the checkpoint through the SDK and actual guests.
Guest reads verify immutable disk contents and inherited environment values.
Deleting the checkpoint must leave the created Box usable.

Stop requests are asynchronous: the case waits for the source to report `stopped`
before capture. Source deletion and teardown wait for absence by stable Box ID,
since deletion admission renames a Box before destruction finishes. Cleanup retries
only the state-change conflict, bounds each Box removal to 30 seconds, and reports
other errors while continuing the remaining cleanup.

Checkpoint creates leave lifecycle options unset instead of receiving the harness
defaults again. The source receives the suite's 300-second `auto_stop` and
600-second `auto_delete` policy before capture; the restored Box must inherit both,
which the case verifies through the API-backed SDK metadata.

Run against an API/runner built from this branch with checkpoint storage enabled:

```bash
make test:e2e E2E_ARGS=cases/test_checkpoints.py
```

The managed local stack provides this storage. `local.py` runs a `fake-gcs-server`
Compose service (`gcs`, bound to `127.0.0.1:34444` and kept in the `gcs` volume),
creates its `boxlite-e2e-checkpoints` bucket, and configures the API and runner as a
deployed stage: `CHECKPOINTS_ENABLED=true`,
`CHECKPOINT_ARCHIVE_PREFIX=gs://boxlite-e2e-checkpoints/checkpoints/`, and
`STORAGE_EMULATOR_HOST` pointing at that service. The case then runs real guests
against emulated object storage.

Use the existing environment/profile authentication described below. The case
requires `capabilities.checkpoints_enabled=true`; absence fails before creating
a Box. It uses unique `e2e-` resource names, retains the suite's bounded Box
lifetimes, and reports cleanup failures. It is outside the production smoke
selection because it uses checkpoint storage and multiple guest lifecycles. Loopback, mock-storage and
native stub checks do not satisfy this real VM/storage acceptance case.

#### Full memory checkpoints

`test_full_memory_checkpoint_preserves_live_state_on_restore` captures a live
`started` Box with `CheckpointOptions(kind="full")`, deletes the source Box,
and restores a new Box from the independent archive. It checks `kind == "full"`,
positive `memory_size_bytes`, inventory visibility, inherited `auto_stop` /
`auto_delete` policy, a tmpfs marker under `/dev/shm`, a running background
process matching the captured PID and `/proc/<pid>/cmdline`, a disk marker
under `/workspace`, and post-restore command execution.

Server and Runner prerequisites:

- API: `CHECKPOINTS_ENABLED=true`, `MEMORY_CHECKPOINTS_ENABLED=true`, and
  checkpoint archive storage (`CHECKPOINT_ARCHIVE_PREFIX`, etc.).
- Runner: a Linux `x86_64` KVM host with valid host CPU identity that
  advertises `memory_checkpoint`. Native runners (`BOXLITE_VMM=native`) use the
  embedded kernel by default and advertise `memory_checkpoint` without
  `BOXLITE_KERNEL_PATH` (set `BOXLITE_NATIVE_KERNEL_PATH` to override the
  native kernel); `libkrun` runners advertise `memory_checkpoint` when
  `BOXLITE_KERNEL_PATH` is configured for `custom-kernel` support. Creating a
  new native source box for capture uses `BOXLITE_VMM=native`.

By default, the test skips when `capabilities.memory_checkpoints_enabled` is
not `true` (a non-200 `/v1/config` response still fails). Set
`BOXLITE_E2E_REQUIRE_FULL_CHECKPOINT=1` to assert that both
`capabilities.checkpoints_enabled` and `capabilities.memory_checkpoints_enabled`
are `true` instead of skipping:

```bash
BOXLITE_E2E_REQUIRE_FULL_CHECKPOINT=1 \
  make test:e2e E2E_ARGS='cases/test_checkpoints.py -k full_memory_checkpoint'
```

Against a remote REST API:

```bash
BOXLITE_E2E_REQUIRE_FULL_CHECKPOINT=1 BOXLITE_E2E_SKIP_PATH_VERIFY=1 \
  make test:rest:e2e AUTH=api-key FILTER=full_memory_checkpoint
```

### Native VMM features (box resize and runtime mounts)

`cases/test_resize.py::test_online_and_offline_box_resize` and
`cases/test_volumes.py::test_runtime_mount_and_unmount_managed_volume` require a
Native Linux `x86_64` VMM (`VmmKind::Native`). Both share `lib/native_vmm.py`:

- On remote stages (`STAGE_IS_REMOTE`), they skip by default **only** when the
  Runner returns a structured `UnsupportedError` matching the verified
  non-native VMM rejection contract (`CPU resize requires Native Linux x86_64`,
  `resize requires the native Linux VMM`, or
  `runtime directory mounts need the native VMM; box <id> runs <non-Native>`).
- Generic errors (such as `"server does not support box resize"`), `CAP_SYS_ADMIN`
  refusals, broken Native builds (`runs Native`), 404s, and 500s always fail.
- Local stacks (`not STAGE_IS_REMOTE`) never skip.
- Set `BOXLITE_E2E_REQUIRE_NATIVE_VMM=1` on Native-VMM-enabled remote stages so
  a non-native VMM rejection fails loudly instead of skipping:

```bash
BOXLITE_E2E_REQUIRE_NATIVE_VMM=1 BOXLITE_E2E_SKIP_PATH_VERIFY=1 \
  make test:rest:e2e AUTH=api-key FILTER='test_online_and_offline_box_resize or test_runtime_mount_and_unmount_managed_volume'
```

### Agents console rollout

Use a hosted profile with Box write access. Set the expected value independently
of the running API so a missing deployment setting cannot silently pass.

```bash
BOXLITE_E2E_PROFILE=p2 BOXLITE_E2E_SKIP_PATH_VERIFY=1 \
  BOXLITE_E2E_EXPECT_AGENTS_CONSOLE=true \
  make test:rest:e2e AUTH=api-key FILTER=agents_console_rollout
```

The test reads the public dashboard config and the authenticated organization
Agents list without creating a Box or using model credentials.

| Expected value | Dashboard flag | Organization Agents list |
| --- | --- | --- |
| `true` | Enabled | HTTP 200 with an `items` array, which may be empty |
| `false` | Disabled | HTTP 404 |
| Unset | Test skipped | Test skipped |

### Named secret lifecycle

The Cloud identity step on dev and stage runs `test_named_secret_cloud` with
`p2` as the owner and `p1` as the foreign organization. Both keys need
`write:boxes`, `delete:boxes`, and `read:secrets`. The owner also needs
`write:secrets`. Configure both profiles for the same HTTPS API with Secret
Server write and fetch roles, a registered Runner, and HTTPS Preview access.

With the Python SDK installed and the two Cloud profiles configured, run:

```bash
BOXLITE_E2E_PROFILE=p2 BOXLITE_E2E_FOREIGN_PROFILE=p1 \
  BOXLITE_E2E_SKIP_PATH_VERIFY=1 make test:rest:e2e AUTH=api-key FILTER=named_secret_cloud
```

| Lifecycle | Cloud assertion |
| --- | --- |
| Save and list the named secret | The create response contains only ID and name. The list preserves all five metadata fields, including the literal template and custom placeholder. Page size 101 returns 400. |
| Use the foreign profile | Its list excludes the secret, and creating a Box with the same reference returns 404. |
| A starts | The HTTPS verifier returns 204 with the inline header and 403 without it. A creates a child with 201 and reads it with 200. Omitting Authorization returns 401. |
| The child starts with `secrets: []` | Its environment contains neither Secret placeholders nor original values. The same inline test header gets the verifier's empty 403 response, while A gets 204. |
| A stops before B exists | The stopped Box alone blocks deletion of the shared secret with 409. |
| B starts, then A restarts | B reads the same child, and A can use both credentials again. The environments of A, B, and restarted A contain their placeholders and neither original value. |
| A is destroyed | A returns 404. B still reads the same child and blocks deletion with 409. |
| B disappears from the Box API | Wait up to 30 seconds for secret deletion to return 204, retrying only 409. Repeat deletion returns 204, and the old ID is absent from the list. |
| The shared secret is gone | The same child can still run a command and keeps its environment free of Secret placeholders and original values. |

The verifier, child, and referring Boxes have unique names and bounded
lifetimes. The service fixture alone deletes the verifier. If creation fails
before returning an ID, it looks up the unique name unless creation reported
a name conflict. Teardown waits for the referring Boxes to disappear before
retiring the named secret. Direct REST cleanup allows 45 seconds per Box.
GET requests retry one transport failure. Guest output and response bodies
stay out of assertion messages.

For direct private-row checks, run `test_named_secret_lifecycle` on a disposable
deployment. Set `BOXLITE_E2E_SECRET_PGSERVICE` to a libpq service with read access
to the Secret Server's `secret` table. That case verifies the private row
survives stop and disappears after A is destroyed.

### Dashboard Quickstart

Every dev run renders and executes the Dashboard's **Copy full example**
program for Python, Node, Go, Rust, C, CLI and REST using the Cloud API-key
fixture. A tagged run uses that release's clients and SDK sources. A build or
test failure is reported against the selected version.

After each program exits, the test checks the command result and reads the page
from the printed preview URL.

The test removes the Box using the ID printed by the example.

### Existing coverage

CLI cases invoke detached workloads as `boxlite run -d IMAGE sleep 300`.
The image begins the CLI's trailing argument vector, so an extra `--` after
IMAGE becomes the guest executable; it is not a command separator. Keep
`boxlite exec BOX -- COMMAND` for exec, which uses a separate command argument.

The CLI cases share `lib/cli_process.py` to include stdout, stderr and exit
status in checked-command failures. Exit-code tests use `check=False` and
inspect the returned result. Named-box creation failures fail the test; a
unique suite name allows cleanup even when creation returns no Box ID.

`tests/scripts/test_e2e_cli.py` drives these callers through the actual CLI and
a loopback HTTP endpoint. Run it via `make test:unit:scripts` with the E2E
Python dependencies installed and `BOXLITE_E2E_CLI` pointing to the built CLI.
These checks verify request arguments and diagnostics; real cloud E2E remains
necessary to verify the API, Runner and VM path together.

Product acceptance cases use the REST-mode runtime built by `conftest.py::rt`.
`test_network_harness.py` separately checks probe failures and framing without
creating a box; those checks are not counted as product E2E evidence.

The Node tunnel driver waits for every created box's removal before closing its runtime.
A failed removal fails the case after the other removals settle; the runtime closes even when cleanup fails.

`cases/test_path_verification.py` is the meta-test: it spawns one box, runs
one exec, and asserts that **both** `:3000` (API) and `:8080` (runner)
received the corresponding HTTP requests by tailing `/var/log/boxlite-api.log`
and `journalctl -u boxlite-runner`. If that meta-test passes, every other
case in this suite is using the same fixtures and the same path.

## Managed local E2E (preferred)

`make test:e2e:setup` starts the dependency services with Docker Compose and runs the current-source API/Runner/proxies as host processes; fixtures and a real guest smoke follow. State lives in `target/e2e/`; no sudo or system services are used.

Initialize submodules once (`git submodule update --init --recursive`, or `make setup`), then:

```bash
nix develop -c make test:e2e:doctor
nix develop -c make test:e2e:setup
make test:e2e FILTER=exec_working_dir
make test:e2e:down
```

`make test:e2e:down` also terminates `bwrap`/`boxlite-shim` processes left in this checkout's runtime home by an interrupted run, removes their box directories, and fails if any process survives. The jailer starts every shim with `setsid()`, so signalling the runner's process group never reaches them.

The fixed host ports support one managed stack at a time on a host, including across users; coordinate shared hosts and run stacks sequentially. `status` takes the lifecycle lock without reserving an unused stack. Lifecycle commands share a user-wide lock and persist the owning checkout and state directory until a successful `down`. Another checkout or `E2E_STATE_DIR` fails before changing resources; stop the owner using its original checkout and state directory first. Compose projects and runtime homes include the user, checkout and state identity and cannot be overridden by inherited Compose settings. Switching state after teardown therefore does not reuse volumes encrypted with another state's keys. PID records are published atomically.

Runtime roots and the coordination directory are opened without following symlinks,
checked for the current user's ownership, and made private. Foreign-owned or
group/other-writable runtime parents are refused rather than repaired. Safe owned
0755 parents from older launchers are tightened to 0700. Inside that private root,
owned Runner-created box directories are tightened to 0700, including directories
from earlier runs with umask 002; foreign owners and symlinks remain rejected.
Host services inherit umask 077. Teardown also verifies
the `boxes` directory and its children before recursively removing anything.

Before replacing the Runner, startup reaps owned box process trees only when
their `shim.pid` cannot identify a live process. PID/start-time verification and
legacy PID handling follow runtime recovery; recoverable guests are preserved.
This does not replace the runtime's database reconciliation or VM adoption.

`E2E_PYTHON` accepts absolute paths, bare interpreter names found on `PATH`, or paths relative to the repository root. An existing interpreter must belong to a virtual environment; a bare system `python3` is not accepted. The same resolved interpreter is used for dependency sync, SDK installation, fixtures and pytest, including recursive Make invocations. A command-line `E2E_STATE_DIR` overrides an inherited `BOXLITE_E2E_STATE_DIR`; relative state paths are anchored at the repository root.

An existing virtual environment created with `--without-pip` is supported:
dependency setup bootstraps pip through that interpreter's bundled `ensurepip`
before installing the pinned uv version. To select another Python version, create
its virtual environment first and point `E2E_PYTHON` at its existing interpreter;
unsupported executable names are rejected before creating a new environment.

The source-run API reads the repository's `openapi/` through `BOXLITE_OPENAPI_DIR`; packaged deployments retain the bundled-assets default. This avoids requiring generated copies beneath `apps/api/src/assets` for local startup.

Host API, Runner and proxy listeners bind to loopback through `BOXLITE_LISTEN_HOST=127.0.0.1`. Other deployments retain their existing all-interface default when this variable is unset. Credentials and encryption keys are generated once in `target/e2e/credentials.json` (mode 0600); preserve this file with the stack's data. Initial `POSTGRES_PASSWORD` and `RUSTFS_PASSWORD` overrides are persisted and later environment changes do not rotate existing credentials. Generated Compose `.env` files contain no passwords.

`setup`, `up` and `test:e2e` reuse an unchanged healthy stack. The launcher hashes tracked and non-ignored untracked working-tree inputs, including submodule sources, and the launch environment/interpreter. Test directories and Markdown documentation are excluded; changing pytest cases, `FILTER` or `E2E_ARGS` therefore does not reinstall dependencies or restart services. Product or configuration changes conservatively rebuild components and restart all host services. Dependency manifests have a separate fingerprint, so source-only changes skip dependency installation when the Python environment and package directories still exist.

Reuse also requires the expected build artifacts, matching host PID/start-time records, responsive dependency and HTTP health checks, and a ready registered Runner. Missing records, artifacts or unhealthy services trigger preparation. Successful startup and fixture setup publish the reuse record; a failed preparation invalidates it. Delete `target/e2e/stack-inputs.json` to force preparation, or also delete `dependencies-inputs.json` to force dependency sync after manually altering installed packages. This cache assumes installed packages and generated artifacts have not been manually replaced; it does not fingerprint toolchain installations or external data.

The Runner build fingerprints `target/debug/libboxlite.a` and forces Go recompilation when its content changes, because Go's cache does not track external CGO archives. A failed build never advances that fingerprint.

This invalidation follows [Go's documented external C-library cache limitation](https://pkg.go.dev/cmd/go#hdr-Build_and_test_caching). Compose isolation follows its [project-name boundary](https://docs.docker.com/compose/how-tos/project-name/); a separate user-wide owner reservation is still needed because project names do not isolate host ports.

Startup failure or interruption stops newly started host services and box processes, preserves pre-existing guest process identities, removes newly created dependency containers, and preserves existing dependency containers, volumes and logs. Build failures occur before stopping existing services. A restart intentionally replaces the old host processes; failed replacements are stopped rather than left half-running. Failed startup retains ownership so recovery or teardown uses the same checkout/state.

Each dependency-readiness subprocess shares its check's remaining deadline, so
a connected but unresponsive Redis or PostgreSQL cannot block startup forever.
`status` fails if any required API/Runner/proxy PID record is missing or stale,
including before startup and after teardown.

Explicit paths supplied through `E2E_ARGS` suppress default whole-suite selection,
just like paths passed directly to `run.sh`:

```bash
make test:e2e E2E_ARGS='cases/test_lifecycle.py -x'
```

Stacks created before checkout-specific Compose projects used the shared `boxlite-e2e` project and fixed encryption keys. Stop those stacks with the old launcher before upgrading. Their volumes are not adopted or deleted automatically; keep their original state and keys if data must be migrated. The new launcher creates a separate project and must not be used to clean up an old project's resources.

Compose uses the configured Docker connection; Podman users must explicitly set
`DOCKER_HOST=unix:///path/to/podman.sock`. Only one engine is needed: a `docker`
command supplied by Podman does not imply a Docker daemon at `/var/run/docker.sock`.
For rootless Podman, use `DOCKER_HOST=unix://$XDG_RUNTIME_DIR/podman/podman.sock`
with its API socket running. The launcher saves Docker connection environment
variables in `target/e2e/compose-engine.json` after the first successful Compose
command and reuses them for all lifecycle commands. Failed initial connections
leave no selection, so correcting `DOCKER_HOST` and retrying works. Keep the
selected Docker context unchanged until teardown;
a newly available Podman socket never changes the selected engine automatically.

The launcher script tests keep real `/proc` process checks Linux-only and mock process discovery in platform-independent lifecycle tests. Each simulated shim signals readiness before startup cleanup inspects its Linux process identity. Runtime process tests resolve `sleep` through `PATH`, preserving its executable name for multicall coreutils on NixOS; neither `/bin/sleep` nor a renamed sleep applet is required.

Nix is optional: install the same tools with the distro and run the same commands. Host prerequisites remain Docker with Compose v2, `/dev/kvm`, and (for volumes) `/dev/fuse`, `mount-s3` and `user_allow_other` in `/etc/fuse.conf`. The devshell includes `docker-compose`; Ubuntu can use `docker-compose-v2`. On hosts whose default primary group is not GID 1000, such as NixOS `isNormalUser = true` accounts that use `users` (GID 100), run volume E2E tests with primary GID 1000 so unprivileged libkrun virtio-fs permits guest writes. The bootstrap instructions below are the legacy Ubuntu system-service path and are no longer used by `make test:e2e:setup`.

## Prereqs

`BOXLITE_E2E_CATALOG_IMAGE` accepts tagged, digest-pinned, and untagged
references, including registry ports such as `registry.local:5000/acme/app`.
The catalog tests retain the port when deriving the repository name and the
deliberately unpullable test image.

Set up via the bootstrap script (one-time per machine):

```bash
apps/e2e/bootstrap.sh
```

This installs / starts:

- Postgres + Redis (apt)
- Node.js 22 + yarn (corepack)
- Docker registry on `:5000`
- Rust toolchain (rustup) + Go toolchain (release tarball)
- `boxlite-runner.service` on `:8080` — **built from the working tree**, not from a release pin. The runner CGOs into `libboxlite.a` so any change under `sdks/c/`, `src/boxlite/`, or `apps/runner/` shows up after the next `make test:e2e:setup`. Release-pinned binaries would test stale code instead of the PR.
- `boxlite-api.service` on `:3000` (ts-node, reads `/etc/boxlite-api.env`)

First run is slow (~5–10 min, mostly the Rust release build). Subsequent runs are incremental.

Tear down with `apps/e2e/teardown.sh` (basic), `--wipe-data`
(also drops the DB and `/var/lib/boxlite`), or `--full` (also drops
the persistent secrets file so the next bootstrap mints fresh keys).
Postgres + Redis + Node are kept around — they're cheap to leave and
likely shared with other things on the host.

Bootstrap stores the random `ADMIN_API_KEY`, `ENCRYPTION_KEY`, and
runner / proxy tokens in `/etc/boxlite-secrets.env`
(mode 600, owned by the bootstrap user). It's read back on every
re-run, so the API env file can be regenerated whenever a PR adds a
new variable without losing access to data encrypted under the old
keys. If you ever need to rotate, run `teardown.sh --full`.

Then run the fixture setup (idempotent — re-running is safe):

```bash
python3 apps/e2e/fixture_setup.py
```

This:

- Registers `alpine:3.23` snapshot via the API admin endpoint
- Waits for the snapshot to reach `active` state (runner pulls + pushes to local registry)
- Sets reasonable per-box quotas on the admin org
- Adds a `[profiles.p1]` entry in `~/.boxlite/credentials.toml` pointing at the local API

## Running against a remote API (dev / staging)

No bootstrap or fixture_setup needed — just set environment variables:

```bash
# Required:
export BOXLITE_E2E_API_URL=https://api.dev.boxlite.ai
export BOXLITE_E2E_API_KEY=blk_live_...        # your API key for the remote env
export BOXLITE_E2E_AUTH=api-key

# Optional (auto-discovered from /v1/me if omitted):
export BOXLITE_E2E_PREFIX=<org-path-prefix>

# Image must exist on the remote runner. run.sh otherwise derives this from
# apps/box-images/VERSION, so a local run needs no override:
export BOXLITE_E2E_IMAGE=ghcr.io/boxlite-ai/boxlite-agent-base:v0.1.0

# Skip local-only checks (journalctl, runner log):
export BOXLITE_E2E_SKIP_PATH_VERIFY=1

# Or keep path verification on a runner started by hand (a local stack on
# macOS has no systemd journal): read its log file instead of journalctl.
export BOXLITE_E2E_RUNNER_LOG=/path/to/runner.log

# Image the catalog case boots, which must be on a host the API's allowlist
# admits. Defaults to a small public one on quay.io, so a run needs no override:
export BOXLITE_E2E_CATALOG_IMAGE=quay.io/libpod/alpine:latest

# Two tags of one repository with different digests, the repository spelled
# the same in both, which the tag case pulls and moves a tag between. Defaults
# to two alpine releases on Docker Hub, so a run needs no override. Moving a
# tag takes the write:images scope, which an API key made before that scope
# existed does not have:
export BOXLITE_E2E_TAG_IMAGE_OLD=docker.io/library/alpine:3.19
export BOXLITE_E2E_TAG_IMAGE_NEW=docker.io/library/alpine:3.20

# Only for a stack that predates the image catalog: skip that case instead of
# failing. Without it a 404 on /images is treated as the regression it is:
export BOXLITE_E2E_ALLOW_MISSING_CATALOG=1

# On a remote stage whose organization runs Native VMM, turn non-native VMM
# rejections in box resize and runtime-mount cases into hard failures instead
# of skips:
export BOXLITE_E2E_REQUIRE_NATIVE_VMM=1

# The live disk-expansion case (test_disk_expansion.py) runs only with both
# set, after an operator has already grown the runner's data disk in GCP —
# the test polls admin REST until the healthcheck-reported filesystem size
# catches up (0.975 × target: the API's confirm tolerance, since ext4 keeps
# the filesystem ~2% below the device), and never calls the GCP API itself.
# Needs an admin-role API key. Set TARGET to the post-resize device size,
# meaningfully larger than the pre-resize one. Mind the per-test pytest
# timeout: propagation takes minutes (hyperdisk allows 2 resizes per
# disk per 4h window):
export BOXLITE_E2E_EXPANDED_DISK_RUNNER_ID=<runner-id>
export BOXLITE_E2E_EXPANDED_DISK_TARGET_GIB=<new-size-in-gib>

# The filestore case normally asks the API to auto-assign one of its
# configured instances; exporting this pins one name for an API
# compatibility check (see the Filestore section):
# export FILESTORE_E2E_INSTANCE=other-instance-name

# The private image case runs only with a real private image and its login,
# written with its host and a tag or digest. The prefix defaults to the
# image's namespace. It adds its own login and refuses to start while the
# organization already has one for that registry and prefix:
export BOXLITE_E2E_PRIVATE_IMAGE=ghcr.io/acme/private-app:1
export BOXLITE_E2E_PRIVATE_USERNAME=acme-bot
export BOXLITE_E2E_PRIVATE_PASSWORD=...        # a token with read access only
export BOXLITE_E2E_PRIVATE_PREFIX=acme/

# CLI tests need a profile pointing at the remote API:
export BOXLITE_E2E_PROFILE=p1
export BOXLITE_E2E_CLI=/path/to/boxlite   # CLI binary built with REST support
```

Private-image cleanup keeps its login record until deletion succeeds. If the
removal step fails, teardown retries that login; a transient failure must not
leave an untracked credential that prevents the next run.

Then run the profile into `~/.boxlite/credentials.toml` so the CLI
picks it up (one-time per machine):

```bash
mkdir -p ~/.boxlite
cat > ~/.boxlite/credentials.toml << 'EOF'
[profiles.p1]
url = "https://api.dev.boxlite.ai"
api_key = "blk_live_..."
auth_method = "api_key"
path_prefix = ""
EOF
```

The `path_prefix` is auto-discovered at runtime from `/v1/me` — leave
it empty or set `BOXLITE_E2E_PREFIX` explicitly if discovery fails.

Run:

```bash
pytest apps/e2e/cases/ -v --timeout=120
```

For CI, use the stage-specific secrets below. No local bootstrap, Postgres,
or runner services are needed — the remote stack provides everything.

## Subdomain acceptance

`cases/test_subdomain.py` exercises Python async/sync, Node, Go, C, Rust and
the CLI through the deployed API and proxy. It checks full-hostname bind/list/
unbind, full-hostname rebind to a second guest port, rejected short names and
port-suffixed hostnames, retained quota, HTTPS guest responses, and independent tunnel access.
Python unbind success is the empty tuple `()` in both APIs; failures raise.
A separate case verifies that binding does not publish a port: the domain
needs a public tunnel and becomes unavailable after revocation or private prepare.

Set `BOXLITE_E2E_DOMAIN` in GitHub **Settings → Secrets and variables → Actions → Variables**
as a repository variable containing the dedicated full hostname for dev.
The workflow reads it for the **p1 main suite** (`BOXLITE_DEV_API_KEY`);
the p2 identity step does not bind it. There is no hostname default in code.
Missing configuration fails cloud dev setup; local runs without it skip these
cases. They are not marked `smoke` and do not run on prod.

For a local run, build the SDKs/CLI from the checkout, then the native drivers:

```bash
BOXLITE_DEPS_STUB=1 make build:e2e:drivers SETUP_DONE=1
export BOXLITE_E2E_DOMAIN="$(gh variable get BOXLITE_E2E_DOMAIN --repo boxlite-ai/boxlite)"
BOXLITE_E2E_PROFILE=p1 BOXLITE_E2E_SKIP_PATH_VERIFY=1 \
make test:rest:e2e AUTH=api-key FILTER=subdomain
```

The Python environment needs `greenlet` for the sync SDK. `BOXLITE_E2E_CLI`
selects a CLI binary; otherwise the tests use `boxlite` on PATH, then
`target/debug/boxlite`. C/Go/Rust drivers are built by the command above.
The Rust driver is the non-published `boxlite-e2e-rust` workspace package in
`sdks/rust/`; its executable is `target/debug/domain-rust` at the repository root.
`make test:e2e:drivers` checks the driver's argument handling without a cloud or VM;
malformed invocations print usage and exit with an error.
Configured cases fail if a required client is missing. Public HTTPS probes
honor standard proxy environment variables, verify certificates, and reject redirects.

All cases reuse this one hostname and run serially. A hostname-specific file
lock prevents overlapping local processes; CI retains its stage concurrency
group. Do not run the same hostname simultaneously from different machines or
with pytest-xdist. The API key determines the organization: a local environment
override can select a different organization even when the profile is named p1.
Check that organization's held domains before choosing a local override.

Request the short test name in Dashboard > Domains first, then configure its
full hostname. Setup refuses an unowned hostname or one already bound to a target. It never deletes a reservation or changes quota. Teardown
unbinds only the case's own Box and removes that Box, retaining the hostname and
its slot. A killed process can skip teardown: automatic Box deletion does not
clear its domain binding. Inspect `boxlite domain ls` under the same profile;
after confirming that the target is from the interrupted test, recover with
`boxlite domain unbind "$BOXLITE_E2E_DOMAIN"` before rerunning. A binding that
moves to another target during the test is left intact and reported as a failure.

## Filestore volume cases

### Local NFS-Ganesha

Start [standalone NFS](../infra-local/README.md#standalone-nfs) on the Linux
runner host first. The runner must be able to mount as root. Leave
`FILESTORE_INSTANCES` empty or unset, then run:

```bash
FILESTORE_LOCAL_MOCK=true make test:e2e E2E_ARGS='cases/test_filestore.py cases/test_volumes.py -k filestore'
make test:e2e:down
```

`-k filestore` selects five lifecycle cases and twenty volume cases, including
eleven shared with object storage. The mixed-backend case needs the local S3
service too. Tests verify binary content and numeric ownership across Boxes,
isolation of same-named files on distinct mounts, read-only mount flags,
symlink rejection, stopped Box references, and retry after a second mount fails.
The missing-subpath case first provisions the root with a writable mount, so a
missing root cannot satisfy the same diagnostic. With the local mock enabled,
missing Filestore configuration or a different instance fails the test.
E2E does not stop Ganesha. Release all mounts before stopping it separately.
A killed stack leaves the runner's NFS mount and its mount records in place;
the next startup prunes records naming no local Box, and the cleanup that
follows reclaims their mounts only when `VOLUME_CLEANUP_DRY_RUN=false` — the
CI workflow sets it, while the local default `true` logs the proposed
reclamation and keeps the mount mounted. Stale records self-heal under either
setting, so a killed stack needs no manual record cleanup.

### Instance selection and coverage

`cases/test_filestore.py` covers **Filestore volumes** — Volume rows whose
data directory lives on a Filestore NFS instance, created through
`POST /volumes` with `storageBackend: "performance"` and an optional
`instance` field. They mount by box volume references that carry only
`managed_volume`, exactly like bucket-backed volumes. Instances themselves are
**ops-provisioned API env config** (`FILESTORE_INSTANCES`, a JSON object list
of GCP instances the API resolves through Filestore), not API objects the suite
can create.

A module gate probes for an instance ONCE before any test runs (the config
is deployment env with no listing API, so one volume create attempt is the
only honest probe). The gate's outcome decides the whole file:

- **Configured instance** → the probe box and volume are deleted and
  five cases run: a reused name must get fresh storage, the unknown-instance refusal is pinned, the happy path
  (write → stop → start → read back) runs on the proven instance, two boxes
  prove data sharing (write in one, read in the other, read again after the
  first is destroyed), and the lifecycle rules are pinned (in-use refusal →
  409, free removal → 204, force re-delete → 204).
- **No configured cloud instance**: the module skips with the API refusal.
- **Filestore disabled in the cloud**: lifecycle and mount cases skip only for
  the API's Filestore-specific `501 unsupported` response. Other 501 responses
  and local 501 responses fail. The probe deletes a Box only if it attempted
  creation, including when the API persisted a Box but returned an error.

An explicitly exported `FILESTORE_E2E_INSTANCE` only pins which name the
gate probes; a missing or unknown instance skips the module the same way —
the test instance can be recycled at any time, so its absence is never a
broken run.

Only unprovisioned-environment refusals skip: an instance that IS configured
but unusable ("is not ready") fails the gate loudly instead, because that is a
defect signal, not a precondition — keep the two classes apart when touching
the gate's skip conditions.

All cases skip when the API key cannot attach volumes (403 without
READ_VOLUMES + WRITE_VOLUMES), like the managed-volume cases. None is marked
`smoke` because a working NFS instance and mount are deployment dependencies, not
unit-test fixtures.

The gate normally omits `instance` and lets the API hash-assign one of its
configured names; set `FILESTORE_E2E_INSTANCE` only when a run must exercise
one particular instance name.

## The cloud legs (CI)

`.github/workflows/e2e-cloud.yml` runs this suite against a deployed stage
on dispatch or when called by a deployment workflow.

Manual runs fail on test errors and still upload available JUnit reports.
Only a `dev` release call with `allow_e2e_override` set to `true` and both
`candidate_id` and `deployment_attempt` set can continue to classify a failure.

| Stage | Target | Selection | Sweep |
| --- | --- | --- | --- |
| `dev` | `api.dev.boxlite.ai` | everything | yes |
| `stage` | `api.stage.boxlite.ai` | main, identity and catalog suites | no |
| `prod` | `api.boxlite.ai` | `-m smoke` | no |

The cloud smoke suite opens the configured API homepage anonymously in Chrome
on dev, stage and prod. It checks that the default Swagger page displays the
box, volumes and Applet groups, opens without fetching a separate definition,
and publishes every Applet operation from `openapi/apps.openapi.yaml`. To run
just this case with Google Chrome, pytest, Playwright and PyYAML installed:

```bash
API_URL=https://api.stage.boxlite.ai python -m pytest apps/e2e/cloud/test_swagger.py
```

The workflow writes the selected stage's credentials to
`~/.boxlite/credentials.toml` with mode `0600`. The workflow discovers each key's
organization through `/v1/me` and reads its stored permission names through
`/api-keys/current`.

| Stage | Repository secret | Profile | Role |
| --- | --- | --- | --- |
| dev | `BOXLITE_DEV_API_KEY` | `p1` | Existing main suite and sweep; foreign identity for p2 boxes |
| dev | `BOXLITE_DEV_P2_API_KEY` | `p2` | Owns identity and catalog boxes in a different organization from p1 |
| dev | `BOXLITE_DEV_P2_READONLY_API_KEY` | `p2_readonly` | Reads p2's private previews; cannot manage their network |
| prod | `BOXLITE_PROD_API_KEY` | `p1` | Smoke suite; also the [startup benchmark](#computesdk-startup-benchmark) |

Both dev owner keys need `write:boxes` and `delete:boxes`; p2 also needs
`read:images` and `delete:images` for catalog inspection and cleanup. The readonly key
may carry only `read:*` permissions or none. Configuration fails before box
creation if any required key is missing/invalid, if p1 and p2 share an
organization, or if p2_readonly belongs to a different organization from p2.
`deploy-infra.yml` explicitly forwards all three dev secrets to the reusable
workflow. Prod neither receives nor requires dev keys.

The dev identity step reuses the SDK builds and runs
`test_preview_private_identity_permissions` with p2 as primary, p2_readonly
as same-org reader, and p1 as foreign identity. It sets
`BOXLITE_E2E_REQUIRE_IDENTITIES=1`, so missing profiles fail instead of skip.
The p1 main suite deselects this case; the identity result is uploaded alongside
the main result as `pytest-identities.xml`. These cases exercise API-key scopes,
not different users, member removal, or OIDC roles.

The dev and stage catalog lane runs `test_images_catalog.py` in a separate
pytest process using p2, reusing the SDK builds. The p1 main suite excludes
this module so its image usage cannot exhaust the catalog lane's quota.
Its result is uploaded as `pytest-catalog.xml` alongside the other reports.

Before the nonexistent-image case, the module removes only its successful
test image and checks `usage.count < usage.limit`. For example, 20 used slots
including that image become 19 before the registry pull; 20 unrelated entries
fail the capacity precondition without deleting them or attempting a create.
Removal retries for up to 25 seconds while earlier Boxes finish destruction.
The failed create has a unique `e2e-catalog-failed-` name, so teardown finds
and removes its Box even if create raises before returning a handle, then waits
up to 60 seconds for it to disappear. The full report-window assertion still
rejects any catalog entry for the failed pull. Module cleanup attempts both
owned image entries and reports failures. `make test:unit:scripts` exercises
this orchestration with stateful fakes; it does not verify the cloud API,
Runner or VM path, which still requires a real cloud E2E run.

Run the catalog lane with an independently provisioned p2 profile:

```bash
unset BOXLITE_E2E_API_URL BOXLITE_E2E_API_KEY BOXLITE_E2E_PREFIX
BOXLITE_E2E_PROFILE=p2 BOXLITE_E2E_SKIP_PATH_VERIFY=1 \
make test:rest:e2e AUTH=api-key FILTER=images_catalog
```

Run the same identity pair locally with three profiles targeting one API:

```bash
unset BOXLITE_E2E_API_URL BOXLITE_E2E_API_KEY BOXLITE_E2E_PREFIX
BOXLITE_E2E_PROFILE=p2 BOXLITE_E2E_READONLY_PROFILE=p2_readonly \
BOXLITE_E2E_FOREIGN_PROFILE=p1 BOXLITE_E2E_REQUIRE_IDENTITIES=1 \
BOXLITE_E2E_SKIP_PATH_VERIFY=1 \
make test:rest:e2e AUTH=api-key FILTER=preview_private_identity_permissions
```

Use ordinary user-owned API keys: a system administrator can bypass resource
permission checks even when its key declares only read scopes. The actual
denied-write assertions must pass; credential metadata alone is not acceptance.

`smoke` marks the cases that are safe against a paying stage — one box at a
time, no quota probing, no deliberate error storms. Mark a new case
`@pytest.mark.smoke` only if it stays inside that budget.

### Box API coverage on dev and stage

Run focused cases from the repository root with the E2E Python environment
active and an isolated dev profile configured as described above.

```bash
BOXLITE_E2E_SKIP_PATH_VERIFY=1 make test:rest:e2e AUTH=api-key FILTER='test_box_observations or test_reattach_live_execution or test_checkpoint_inventory_tracks_archive'
```

The tests create and remove real Boxes. Keep them outside the production
smoke selection. The path verification flag skips the local runner journal
check when the runner is remote.

| Case | What the test observes |
| --- | --- |
| `test_box_exists_by_id_and_name` | HEAD returns 204 by ID and name, then 404 after deletion. A successful GET cannot satisfy this check. |
| `test_archived_box_usage_survives_delete` | The guest starts in the requested directory. The test waits up to 135 seconds for the minute-based archive job and compares allocations before and after deletion. |
| `test_live_execution_inventory_and_status` | Two commands wait on stdin while the test compares the live list with individual execution status and exit codes. Listing a stopped Box must leave it stopped. |
| `test_reattach_live_execution` | The first WebSocket closes while the command waits. A new SDK attachment receives the subsequent output and exit status. |
| `test_checkpoint_inventory_tracks_archive` | The SDK lists a ready archive exactly once and omits it after removal. The separate restore test verifies the contents of a copy. |

The CLI cases use the same organization as the REST fixture. Set
`BOXLITE_E2E_CLI` to the absolute path of the CLI if it is outside PATH.
Login and logout run in a temporary credential home.

The dev workflow builds the Go and Rust Box drivers alongside the domain clients.
Run it against an isolated dev profile with API-key authentication.

```bash
BOXLITE_DEPS_STUB=1 make build:e2e:drivers SETUP_DONE=1
BOXLITE_E2E_GO_BOX=1 BOXLITE_E2E_RUST_EXISTS=1 BOXLITE_E2E_SKIP_PATH_VERIFY=1 make test:rest:e2e AUTH=api-key FILTER='test_go_box_api or test_rust_box_exists or test_sdk_execution_inventory or test_checkpoint_inventory'
```

The Go driver checks command output, nonzero exits, interrupted uploads
and byte-for-byte recovery of a streamed tar member. The Python fixture
owns Box creation and cleanup. Stage runs omit both native Box drivers.

The Rust driver calls `BoxliteRuntime::exists` by ID and name while a Box
is running, stopped and deleted. The SDK accepts both 200 and 204 for
an existing Box. Keep the separate HTTP assertion for the required 204.

The Python SDK inventory test recovers live and completed executions.
It checks the original output reader and the recovered exit code while
a second session stays live. The checkpoint inventory test compares
archive sizes and checks that deleting the source preserves the archive.

The fractional CPU check compares the requested quota with the REST
response after a restart and the guest's visible processor count.
Host cgroup enforcement requires the separate local acceptance test.
CodeBox uses its Python image because it invokes `/usr/local/bin/python`.
A ready disk checkpoint verifies capture. Restoring a copy also requires
the source's mounted agent bundle on the destination Runner.

The SSH cases need OpenSSH and ssh-keygen. They generate temporary keys,
configure a listener and check the saved host identity after re-enabling it.
CLI controls are checked against SDK status. Both the default launcher
and an explicit ProxyCommand must return guest output and exit code 7.

On Ubuntu dev CI, `BOXLITE_E2E_SSH_INSTALL=1` enables the alias login test.
It uses libnss-wrapper to give the installer and OpenSSH the same temporary
account home. The test checks that the alias works and a handwritten Host
entry survives. Without the wrapper, the separate rejection case checks
that a mismatched HOME fails before writing SSH configuration.

The Exec wake tests write a marker, stop the Box and wait for the stopped
state. They send one or three simultaneous synchronous HTTP Exec requests
without an explicit start. Each response must carry the persisted marker,
its own request tag and a zero guest exit code. Both cases check the final
running state and remove the Box.

Run `test_domain_first_claim` serially in an isolated organization with a
free platform slot. Reserve `test-65535.<domain_suffix>` for this case.
It skips an already held name. After a successful claim it checks that the
domain is unbound and consumes one slot. Teardown checks ownership and
binding again before calling
`DELETE /organizations/{organizationId}/managed-domains/{hostname}`
relative to the API base. A lost claim response, HTTP 408 or server error
triggers inventory checks for a late claim. The original claim still fails
and the test never repeats the POST.

Cleanup makes up to six inventory checks within 45 seconds. It retries
transport failures, HTTP 408, 429 and 5xx responses. Each delete attempt
requires a fresh listing of the exact unbound platform name. After a 204
or 404, the test only reads until the name disappears and quota returns
to baseline. If interrupted or cleanup times out, inspect the reserved
name before rerunning.

The separate reclaim test reuses the dedicated, already held
`BOXLITE_E2E_DOMAIN`. It checks ownership and the platform suffix before
repeating the claim. Never supply a customer hostname.

Agent control error cases need no model credential. For live OpenCode
controls, set `BOXLITE_E2E_AGENT_SECRET` to the **name** of an organization
secret supplying OPENAI_API_KEY. This opts into billable model calls.
The test answers a free-text question, checks the resulting file, sends
steering input, interrupts a running turn and starts another turn.
A steering receipt confirms acceptance only. Inspect skipped cases in
the JUnit report separately from successful calls.

### What a green run does not cover

Two limits worth knowing before reading a green dev run as proof:

- The volume cases skip unless the stage's key carries volume permission —
  `POST /v1/volumes` answers 403 without it, and dev's key did on 2026-09-22.
  That takes the read-only-mount refusal with it, so that contract is pinned
  but unexercised.
- Short-exec stdout is dropped intermittently on a stage running without
  #1569: the runner writes Close and drops TCP while the balancer is still
  relaying the `101`, so a command that finishes before the client attaches
  can return nothing with exit 0. `test_p0_6_exec_stdout_race.py` reports it.
  Cases that grade a *negative* on stdout — "the secret is not in this dump" —
  carry a sentinel so an empty stream fails instead of passing.

### Repeated stops and tunnel responses

After a Box reaches `stopped`, repeating the stop returns the same Box without starting another job.
A stop still in progress can return 409.

| Completed stop | Expected response |
| --- | --- |
| [Hosted endpoint](../api/src/boxlite-rest/boxlite-box.controller.ts) | The cloud test checks 201, the same Box ID and `stopped` |
| Local [`boxlite serve`](../../src/cli/src/commands/serve/handlers/boxes.rs) | 200 as specified by [OpenAPI](../../openapi/box.openapi.yaml) |

The Python and Node tunnel probes check the entire response body, including the marker and 2 MiB of payload on `/large` and `/slow`.

For example, `GET /slow: declared=2097176 received=8192` means 8,192 body bytes arrived before the read failed.
Headers are excluded from that count. Until the header terminator arrives, the probes report `declared=unknown received=0`.

### Known-broken on a cloud stage

Tunnel HTTP exchanges read the complete Content-Length response. Only the
separate Python/Node TLS-shutdown cases carry the remote-only strict xfail
for #1950, and only a missing TLS close_notify **after a complete response**
qualifies. Setup, status, payload and WebSocket failures stay failures.
The independent half-close cases accept only the specific lost-response
failure after a healthy tunnel has been demonstrated. Their strict marks
must be removed when the underlying defect is fixed.

The preview, private-session, revocation and dynamic-policy matrix, including
infra-local and browser setup, is in [network-coverage.md](network-coverage.md).
A stage running an older server can fail this matrix; validate against the
current infra-local source and record the deployed revision separately.

`test_cli_run_foreground_streams_command_output` carries an unconditional
`strict=True` `xfail` with stage-specific reasons. Foreground `boxlite run
<image> <cmd>` (without `-d`) executes create → WS `/boxes/{id}/attach` →
`POST /start`, whereas every other CLI case detaches. Unlike `boxlite serve`,
which leaves created boxes `Configured` and prepares the container for
pre-start main attach, the managed stack fails this sequence in both modes:

- On a remote cloud stage, the load balancing in front of the API refuses the
  WS `/boxes/{id}/attach` upgrade with a bare 503 (`upstream connect error or
  disconnect/reset before headers`), an envelope the API never writes.
- On the local managed stack (`boxlite-api` on `:3000`, with no API load
  balancer), `POST /boxes` auto-starts the box before WS `/boxes/{id}/attach`
  arrives; `apps/runner`'s `AttachMain` only attaches to a live main session
  in guest inventory and returns 404 (`execution not found`) for a short
  command that already exited.

Because `POST /boxes` succeeds before attach fails in both environments, the
case names its box and removes it by name in `finally` — the ID is never
printed.

### Boxes must not outlive their run

`auto_remove=True` is a no-op over REST and the API defaults `auto_delete` to
disabled, so a box whose teardown never ran stays in the org for good. That is
what killed the last dev run before this was fixed — run 30787280531: 53
failures, every one `Organization quota exceeded: disk limit exceeded (max
512GB)`.

Use `box_cleanup.remove_box(rt, key)` for teardown. It resolves an owned name
to an ID, requests forced deletion and checks that the ID disappears. Cleanup
retries DELETE for a pending state change (409, or 400 on older deployments).
When the API accepts deletion or explicitly reports that this Box is already
being deleted, cleanup only polls for absence. Other conflicts fail immediately.
The default limits are three transient errors and 30 seconds. SimpleBox and CodeBox
cases choose a random name before startup so a partial start can be cleaned
up even when the SDK cannot expose the ID. A name conflict leaves the existing
Box alone.

Two safeguards also cover interrupted runs:

- `conftest.bound_box_lifetime` fills in `auto_stop` / `auto_delete` on every
  box created through the SDK, and `conftest.with_bounded_lifetime` names and
  bounds the cases that hand-build a REST body, so the stage reclaims a
  stranded box within minutes. They differ in one respect: the SDK door
  applies the pair or neither, because the SDK rejects `auto_delete` that does
  not exceed `auto_stop`; a hand-built body never meets that rule, and the API
  checks only the floors, so each window is filled on its own there.
- `apps/e2e/sweep.py` clears what earlier runs left behind — boxes named
  `e2e-<random>`, which both doors produce (`conftest.e2e_box_name`):

  ```bash
  python3 apps/e2e/sweep.py                     # report only
  python3 apps/e2e/sweep.py --apply             # delete what it reports
  python3 apps/e2e/sweep.py --idle-minutes 120  # narrower window
  python3 apps/e2e/sweep.py --any-name          # ignore the name prefix
  ```

  It only sees the organization its credential belongs to, only considers
  boxes idle for a day, and only ones carrying that prefix. The prefix is what
  makes it safe to run unattended: a report against dev on 2026-09-21 listed
  `pol599-repro` and four siblings — someone's investigation, idle for a day,
  indistinguishable from a stranded box by age alone.

  Some older polyglot drivers (`apps/e2e/sdks/`) and CLI cases still create
  boxes without the prefix or lifetime, so the CI sweep cannot reclaim them.
  The Node tunnel driver now supplies both and disables auto-resume for its
  stopped-box scenario. The older Node and CLI cases remove their box in a
  `finally`, so this bites when a run is killed mid-driver; the old Go and C
  drivers exit past their own cleanup, and both legs `--ignore` those cases.
  Subdomain clients in every language share the bounded Python service-box
  fixture, which also removes the Box if a client operation fails.
  Clearing anything left behind means `--any-name`, by a human who has read
  the report first — which is why CI never passes it.

### A removed box stays listed until the runner destroys it

A cloud `rt.remove(...)` returns once the destroy is queued. The runner
destroys the box afterwards, and `list_info()` keeps listing it until then:
1–4 seconds on dev, longer on a loaded stage.

A case that checks a removed box is gone must not read the list once. Use
`conftest.wait_until_unlisted(rt, ids)` instead. It polls `list_info()` for up
to 60 seconds and returns the IDs still listed, so a real leak still fails:

```python
leaked = await wait_until_unlisted(rt, created_ids)
assert not leaked, f"leaked boxes: {leaked}"
```

A `list_info()` error fails the case; it is never read as "unlisted". The
design is in [#2663](https://github.com/boxlite-ai/boxlite/issues/2663).

## Running against local stack

```bash
# Everything (after bootstrap + fixture_setup):
apps/e2e/run.sh

# Or via pytest directly:
pytest apps/e2e/cases/

# Just one case:
pytest apps/e2e/cases/test_p0_6_exec_stdout_race.py -v

# Two-sided (proves the suite detects the bug and the PR fixes it):
PR_REF=<branch>  apps/e2e/two_sided.sh
```

The reusable REST auth matrix entry is:

```bash
make test:rest:e2e AUTH=api-key
make test:rest:e2e AUTH=oidc
```

`AUTH=api-key` reads `BOXLITE_E2E_API_KEY` or profile `api_key`.
`AUTH=oidc` reads `BOXLITE_E2E_OIDC_TOKEN` or profile `access_token`.
Both modes call `/v1/me` to refresh the route `path_prefix`; set
`BOXLITE_E2E_PREFIX` only when you need to override that discovery.

The C, Go, and Node SDK entry-point cases currently skip under `AUTH=oidc`
because those SDK smoke drivers still expose only API-key credential types.
The Python SDK REST path does run under both auth modes because its
`ApiKeyCredential` is the generic bearer-token slot on the wire.

## Layout

```
apps/e2e/
├── README.md
├── bootstrap.sh             # Install services (local stack only)
├── fixture_setup.py         # Register snapshots / quota / profile (local stack only)
├── run.sh                   # bootstrap + fixture_setup + pytest
├── sweep.py                 # Reclaim boxes earlier runs stranded (cloud)
├── computesdk/tti.mjs       # ComputeSDK's startup case for perf-cloud.yml, without its packages
├── computesdk/http2.mjs     # ComputeSDK's provider HTTP/2 transport, copied by sync-http2.sh
├── computesdk/sync-http2.sh # Regenerate http2.mjs from a ComputeSDK commit
├── two_sided.sh             # Validates that test catches bug + PR fixes it
├── pytest.ini
├── lib/
│   ├── catalog_boxes.py     # Boxes against the catalog: pull budget, report window
│   ├── e2e_auth.py          # Auth context: API-key / OIDC, env vars / profile
│   ├── images.py            # Curated ref derived from apps/box-images/VERSION
│   ├── native_vmm.py        # Remote non-native VMM skip gate (BOXLITE_E2E_REQUIRE_NATIVE_VMM)
│   └── path_verification.py # Helpers that prove SDK→API→Runner was the route
├── sdks/
│   ├── node/                # TypeScript drivers (fallback: scripts/test/image.js)
│   ├── go/                  # Go drivers + e2e_image.go fallback for direct runs
│   ├── c/                   # C drivers + e2e_image.h fallback for direct runs
│   └── rust/                # Rust acceptance drivers (private Cargo package)
└── cases/
    ├── conftest.py                  # rt / image / box fixtures (REST-only)
    ├── test_path_verification.py    # Meta-test: prove SDK→API→Runner path
    ├── test_cloud_smoke.py          # /v1/me + /v1/config: the smoke core
    ├── test_lifecycle.py            # Box create / get_info / remove
    ├── test_box_lifecycle_policy.py # auto_stop / auto_delete reaping
    ├── test_box_metrics.py          # Per-box metrics through the runner
    ├── test_volumes.py              # Managed volumes: CRUD + data reuse
    ├── test_filestore.py            # Filestore volumes: loud refusal, data across stop/start, cross-box sharing, lifecycle
    ├── test_network_egress.py       # Outbound policy: block-all, allow_net
    ├── test_exec_*.py               # Exec stdout, attach, timeout
    ├── test_copy_roundtrip.py       # Copy in/out
    ├── test_cli_entry.py            # CLI smoke (run, exec, whoami)
    ├── test_cli_detach_recovery.py  # CLI detach + reattach
    ├── test_node_entry.py           # Node SDK smoke
    ├── test_node_coverage.py        # Node SDK exec, copy, errors
    ├── test_go_entry.py             # Go SDK smoke
    ├── test_go_coverage.py          # Go SDK exec options, copy, errors
    ├── test_images_catalog.py       # Image catalog via rt.images: booting records it, remove drops it, admission refuses bad hosts
    ├── test_images_private.py       # Private image through a login added with rt.images.registries
    ├── test_images_aliases.py       # Alias creation refuses overwrite; explicit replacement affects new boxes
    ├── test_c_entry.py              # C SDK smoke
    └── test_c_coverage.py           # C SDK exec, errors
```

## Adding a case

1. Drop a `test_*.py` into `cases/`
2. Take fixtures from `conftest.py` — at minimum `rt` (already REST-bound)
3. Reference the issue / PR in the docstring so it survives the regression
4. Run `pytest cases/test_yours.py -v` locally first

## Linux CPU quota acceptance

`make test:e2e E2E_ARGS=cases/fractional_cpus_acceptance.py` exercises SDK → Cloud API → Runner → VM creation and restart with `1`, `2`, `0.125`, `0.5`, and `1.5` CPUs.
It uses the Runner's local SQLite metadata to verify the shim belongs to its own Box cgroup, then checks `cpu.max`, guest topology, and API values.
The suite also calls the Runner v0 create/recover endpoints and verifies that rejected CPU values leave the running VM intact.

Run this file explicitly against the managed local stack; remote-stage suites do not collect it by default.
These tests require `BOXLITE_HOME_DIR` and the managed Runner URL/token; a missing or unreadable cgroup fails acceptance rather than silently skipping enforcement.

Use `make test:fractional-cpus:acceptance` for local Runtime quota/lifecycle tests and `BOXLITE_REST_PATH_PREFIX= make test:integration:cli FILTER=fractional_cpus` for the real serve HTTP path and server restart.

## Stage cloud acceptance

Run the existing `e2e-cloud` workflow with `stage=stage`. The API defaults to
`https://api.stage.boxlite.ai`; the optional `BOXLITE_STAGE_API_URL` variable or
`api_url` dispatch input overrides it, with the same precedence as dev. Provide independent
`BOXLITE_STAGE_API_KEY`, `BOXLITE_STAGE_P2_API_KEY`, and
`BOXLITE_STAGE_P2_READONLY_API_KEY` secrets. The p1 and p2 keys must belong to
different organizations; p2_readonly must share p2's organization and have only
read permissions. The p2 key also needs `read:images` and `delete:images`.
Missing stage settings never fall back to dev credentials.

The existing profile helper checks HTTPS, organization membership and key permissions
before writing the test profiles. Stage runs the main suite, identity lane and
isolated catalog lane, without dev's automatic sweep or
shared-subdomain fixture. Production still runs the single-profile smoke suite.

### ComputeSDK startup benchmark

`.github/workflows/perf-cloud.yml` runs ComputeSDK's sandbox TTI case against `dev`,
`stage` or `prod`. It creates 100 boxes at once and times each from the create request until
`node -v` succeeds. The run fails unless all 100 succeed.

```bash
gh workflow run perf-cloud.yml --ref main -f stage=stage -f deployed_sha=<full-sha>
```

`stage` defaults to `dev`. `deployed_sha` is optional and only labels the report.

The summary shows the ready count, median, p95, p99 and slowest box. The raw JSON is
kept as an artifact.
**Logs and results are public**, because this repository is public.

The job runs on a BoxLite CI worker with 4 vCPU and 8 GiB, `boxlite-4vcpu-8gbmem-30gbdisk`,
or on hosted Ubuntu while `BOXLITE_CI_DISABLE` pauses BoxLite CI. The load generator's machine
and network are part of every measured time, so compare runs on the same runner.

As specified in the [benchmark design update](https://github.com/boxlite-ai/boxlite/issues/3900#issuecomment-8090201315),
`computesdk/tti.mjs` reproduces the
[ComputeSDK case](https://github.com/computesdk/benchmarks/blob/f011b92f914a71e3c7b048484b92b164d6fcc434/benchmarks/sandbox/tti.bench.ts)
with Node alone, so no third-party package runs with the stage's key. It keeps:

- the box: `node:22-alpine`, 1 vCPU and 128 MiB
- the timing: from the create request until `node -v` succeeds, without the delete
- the limits: 120 seconds to create, 30 for the command and 15 to delete
- the statistics: successful boxes only, with 5% dropped from each end

The case sends every request through `computesdk/http2.mjs`, ComputeSDK's own provider transport
([computesdk/computesdk#1592](https://github.com/computesdk/computesdk/pull/1592)) with its types
stripped: for an HTTPS API, a pool of `node:http2` sessions, so the 100 creates leave the runner
on one connection. `fetch` opens one TCP connection per concurrent request, and each connection
pays DNS, TCP and TLS before its request reaches the API. In the [first Stage run with `fetch`](https://github.com/boxlite-ai/boxlite/actions/runs/52625931125)
the per-box times spread from 618 to 1793 ms, while a local run of the same case shows `fetch`
opening 100 connections for 100 requests where the pool opens one. An API that does not negotiate
HTTP/2, or a plain `http://` URL, goes through `fetch` as before. Each limit below is the
request's inactivity bound; a request whose session died before it was sent, or that the server
refused before processing it, is sent once more, and one that may have reached the API is never
replayed.

The file is generated, not edited. After an upstream change, run
`apps/e2e/computesdk/sync-http2.sh <computesdk commit>` and commit the result. See
[Client transport](../../docs/reference/README.md#client-transport).

If ComputeSDK changes its case, update the script and the commit linked here and in it by hand.

Each run gets only the key and URL of its stage, under the names cloud E2E uses:

| `stage` | Repository secret | Default API |
| --- | --- | --- |
| `dev` | `BOXLITE_DEV_API_KEY` | `api.dev.boxlite.ai` |
| `stage` | `BOXLITE_STAGE_API_KEY` | `api.stage.boxlite.ai` |
| `prod` | `BOXLITE_PROD_API_KEY` | `api.boxlite.ai` |

A missing key stops the run before it creates a box. The key's organization must
allow 100 more boxes. Runs queue with cloud E2E for the same stage.

The workflow checks the selected API URL before any step receives the key.
Use an HTTPS base URL without credentials, query or fragment. The benchmark
and cleanup requests reject redirects.

A `prod` run is a deliberate exception to the rule that prod gets one box at a time
and no sweep. Its burst competes with customers for capacity.
Prefer a prod key from an organization that holds only benchmark boxes, because the sweep
deletes every box there whose name starts with `perf-cloud-`.

Boxes are named `perf-cloud-<uuid>`. The workflow sweeps that prefix before each run.
After the benchmark, cleanup fails unless two consecutive passes succeed within
four attempts.

The benchmark requests deletion after each measurement. Each sweep checks
visible boxes idle for at least one minute and waits for HTTP 404 on the
deletions it submitted. A new pass starts from the current list.

**A leftover box may keep running and incur charges.** A failed deletion
can disappear from the list before a later sweep sees it.

If cleanup fails, check the unconfirmed IDs in the log directly
with `GET /v1/<prefix>/boxes/<id>` using the same organization. Escalate persistent
errors with the IDs. An empty list alone cannot confirm deletion.

If a job was interrupted, check that no benchmark is active, then sweep visible
boxes with the same prefix.

```bash
BOXLITE_E2E_API_URL=<selected-api-url> BOXLITE_E2E_API_KEY=<selected-api-key> \
  python3 apps/e2e/sweep.py --name-prefix perf-cloud- --idle-minutes 1 --apply
```

### Cross-Runner checkpoint restore

Use a Dev profile with checkpoint storage and at least two eligible Runners in
the same region and class, both provisioned with Codex and OpenCode.

```bash
BOXLITE_E2E_CROSS_RUNNER=1 make test:rest:e2e FILTER=cross_runner_checkpoint
```

The case deletes the source Box and checks the restored disk marker, read-only
Agent mount and executable paths. It compares API Runner IDs and retries only
successful same-Runner restores. After five successful restores on the source
Runner, pytest reports a skip with the Runner ID. Restore errors and failed
disk or mount checks fail immediately. No model credentials are needed.

### Restore a pre-upgrade Agent checkpoint

On a bundle-based Dev Runner, create an ordinary Box with managed Agents, write
`legacy-agent-checkpoint` to `/workspace/probe`, stop the Box and save a disk
checkpoint. Keep its ID. Run against upgraded Runners that lack the source
bundle to exercise recovery without the old host directory.

```bash
BOXLITE_E2E_LEGACY_AGENT_CHECKPOINT="$checkpoint_id" make test:rest:e2e FILTER=legacy_agent_checkpoint
```

The test checks the restored Box ID, disk marker, read-only mount and both
executables on first start and after restart. It removes only its temporary
copy and verifies the supplied checkpoint remains ready.

### Agent lifecycle fixtures

Use a disposable two-Runner environment with matching region and class.
Set the following variables to IDs owned by the test organization. Each Box
must be running and have the specified text in `/workspace/probe`. Keep
original bundle directories until the pre-upgrade Box has restarted.

| Variable | Fixture | Probe text |
| --- | --- | --- |
| `BOXLITE_E2E_LEGACY_AGENT_BOX` | Bundle-based Box without user volumes | `legacy-agent-checkpoint` |
| `BOXLITE_E2E_NO_AGENT_CHECKPOINT` | Disk checkpoint captured without Agent mounts | `no-agent-checkpoint` |
| `BOXLITE_E2E_MIGRATE_LEGACY_BOX` | Bundle-based Box for migration | `e2e-migrate-legacy` |
| `BOXLITE_E2E_MIGRATE_DIRECT_BOX` | Current managed Box | `e2e-migrate-direct` |
| `BOXLITE_E2E_MIGRATE_VOLUME_BOX` | Managed Box with a writable user volume at `/data` | `e2e-migrate-volume` |

Run `make test:rest:e2e FILTER=test_checkpoints` with the fixture IDs and
cross-Runner flag above. The two-transfer case restarts the original Box on
its Runner, captures it, restores elsewhere, restarts the copy and repeats
capture and restore to a different Runner. Both hops check actual placement.
The original Box and the legacy migration fixture must have the old Codex
service scripts and a free port 47098. The tests start Codex using
`/workspace/.e2e-codex`, check the old token file before transfer, then check
the runtime link and service readiness after transfer. No model call is made.

Run migrations last on dedicated Runners. The test stops each marked Box.
Arrange a source Runner drain when the test prints its Runner ID. The worker
has ten minutes to move the stopped Box. The test starts the same Box on the
destination, checks the Agent mount and marker, and verifies user volume
identity, data and write access for the volume case. The suite leaves supplied
Boxes and checkpoints in place. The environment owner handles drain and cleanup.
