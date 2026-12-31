# Next-pool releases

Run `make cp-release-test` from the repository root for offline rehearsals.
The Actions jobs below are for private, separately authorized environments.
Build and release have different identities. Pushes and pull requests run
checks without deploying an environment.

## Scheme B operator entry point

Only `ultra` uses the new execution path. Both private workflows and the
management host run the same Python CLI. Use a trusted, clean checkout of the
selected commit, the same Python patch version and the same dependency set.
Run `make cp-ops-bundle` from the repository root. Distribute the approved
SHA-256 independently as protected `CP_OPS_SHA256`. Run `make cp-ops-verify`
before loading credentials. The launcher also checks the archive against the
current checkout on every invocation. Keep the checkout, launcher, interpreter
and PATH read-only to operators. Run from the root with `target/cp-ops` and the
matching `cp-scaler` on PATH. Keep the approved checkout for recovery.

### Install the portable operator

The control-plane workflow runs privacy checks, builds the management
bundle, then runs operator tests and publishes a separate client. The
operator job can finish while API, Runner and runtime tests are still
running. Business releases still require the complete CI evidence.
The client artifact is retained for 30 days. Keep the approved installer
for recovery. Use a trusted private directory outside a Git checkout.

On macOS or Linux use Python 3.11 or later. Get the approved run, commit,
attempt and **installer** SHA-256 from your release administrator. Use a
trusted channel independent of the downloaded file. An already distributed
copy of cpctrl.pyz needs no gh, Git, Make, Rust or local Linux build.

```bash
gh run download "${RUN_ID:?}" -R boxlite-ai/boxlite \
  -n "cpctrl-installer-${TOOL_REV:?}-${ATTEMPT:?}" -D .
printf '%s  cpctrl.pyz\n' "${INSTALLER_SHA256:?}" | shasum -a 256 -c - &&
  python3 -IB cpctrl.pyz
export PATH="$HOME/.local/bin:$PATH"
cpctrl version
```

If the installer recognizes a legacy launcher, use `--keep-legacy` on the
verified installer to keep it as cpctrl-legacy. For subsequent updates,
first finish outstanding requests and verify the new installer digest.

```bash
cpctrl update --package ./cpctrl.pyz --sha256 "${INSTALLER_SHA256:?}"
```

The initial command for a new operator uses a private connection card.
Select the intended gcloud project and personal account. Complete the
first OS Login and IAP connection with an existing verified SSH key.
Obtain the card and its independently approved SHA-256 from the operator
responsible for the environment. The card contains private deployment
identifiers and public trust material. Keep it out of Git and shared logs.

```bash
chmod 600 ultra.json
cpctrl login ultra --card ./ultra.json --sha256 "${CARD_SHA256:?}"
cpctrl login ultra
cpctrl ck query 'SELECT 1 AS ok'
```

An existing digest-addressed private object is also supported with
`--card "gs://$BUCKET/operator-cards/$CARD_SHA256.json"`. The caller needs
read access to that object. Login verifies the personal UID and host key
before saving a new binding. Check any mismatch before using `--replace`.
Login does not grant roles. Follow the [management guide](management/README.md)
for role management and address discovery.

From a verified, already initialized workstation matching the management
build, the maintainer can export a fresh card outside any Git checkout.

```bash
cpctrl login ultra --export-card "$PRIVATE_DIR/ultra.json"
```

By default both endpoints use the same release. For reviewed protocol 1
combinations, add `--for-client "$CLIENT_MANIFEST_SHA256"` to authorize
one other client in the exported card. This is the digest of that client's
management.json. The card binds the server manifest and its actual tool
digest independently. Access administration always requires an exact
match. Changing either endpoint during recovery is not supported.

For ordinary commands, personal SSH sessions can reuse a private control
socket with a 40-second idle timeout. The account, project, host key,
target, versions and local key identity scope the socket. The SDK tunnel,
login and access administration always use separate connections. Queries
show manager time and SSH round trip separately. A failed transport never
causes an automatic replay.

### Source installation and first administrator setup


Use the operator commands below only after the matching management bundle has
been installed. The existing low-level management commands remain available.
Use macOS with Python 3.11+, Git, authenticated `gh`, Google Cloud CLI with a
personal login, and OpenSSH. For publishing, also prepare Docker and registry
access. Get the tool commit and the approved SHA-256 of `management.json`
independently of the downloaded archive. From a trusted checkout run

```sh
make cpctrl-install CP_TOOL_COMMIT="$TOOL_REV" CP_TOOL_MANIFEST="$MANIFEST_SHA256"
export PATH="$HOME/.local/bin:$PATH"
```

Run `make cpctrl-update` with the same two variables for an update. Finish any
open requests first. To preserve a recognized v1 launcher as `cpctrl-legacy`,
pass `CP_KEEP_LEGACY=1`. Installation validates CI evidence, the archive and
its files against a detached source revision before switching the launcher.
The Mac uses the verified Python sources without a local Linux rebuild.

Both Mac launchers search the installer's Python directory, Homebrew,
`/usr/local/bin`, `/usr/bin` and `/bin` first. They then search absolute
directories in the calling terminal's `PATH`, in order. Use trusted directories
only. Empty and relative entries are ignored because cpctrl changes directories.
For a custom Google Cloud SDK install, add its `bin` directory to `PATH` in
the terminal where you run cpctrl. Regenerate an existing launcher once with
`make cpctrl-update` and the approved pins above.

Put exactly four literal exports in `~/.boxlite-cpctrl/ultra.env` (0600)
for `CP_ULTRA_PROJECT`, `CP_ULTRA_RELEASE_BUCKET`, `CP_ULTRA_REGISTRY` and
`CP_MANUAL_PROFILE_SHA256`. Select the project in gcloud. Verify the OS Login
host and key once through IAP. Use the approved ED25519 fingerprint,
the API CA file and its DER SHA-256. Set the data image location to `us` or
`us-east5` according to the approved base.

```sh
cpctrl init ultra --zone "$ZONE" --host-key "$HOST_KEY" --ca "$CA" \
  --ca-sha256 "$CA_HASH" --data-location "$DATA_LOCATION"
cpctrl status ultra
cpctrl doctor ultra --component api
```

After verifying new pins, repeat init with `--replace`. Status reads the pool,
lock and five workloads. Doctor checks the private profile, CI access,
management identity and component prerequisites. For a Runner candidate,
add `--target-tag "$TAG" --target-sha256 "$DIGEST"` to the Runner doctor.
A healthy inventory alone cannot authorize retirement.

### Publish and recover one component

```sh
cpctrl deploy api --commit "$FULL_SOURCE_COMMIT" --plan-only
cpctrl release status
cpctrl release status "$REQUEST_ID"
cpctrl release watch "$REQUEST_ID"
cpctrl release resume "$REQUEST_ID"
cpctrl rollback api --tag "$OLD_TAG" --sha256 "$OLD_DIGEST"
```

To replace native ultra API startup overrides, pass a JSON object of integer
values. For example, to pin four Tokio workers and use the
[default ultra pool sizes](../api/README.md), run

```sh
cpctrl deploy api --commit "$FULL_SOURCE_COMMIT" --api-runtime '{"TOKIO_WORKER_THREADS":4}' --plan-only
```

Omitting the option preserves live overrides. Passing `--api-runtime '{}'`
restores automatic worker selection and the API build's pool defaults.
The plan records the overrides and renders them as environment variables
on the API container only. The change takes effect on Pod replacement.
Image rollback preserves the current overrides. Record the previous values
before changing them. The option does not change CPU, memory or HPA limits.

After deploying an API build that supports the pool variables, the Mac
operator can change only the startup settings. Review the full replacement
object before confirming. Edit a private copy of the
[ultra profile](kubernetes/ultra-api-runtime.json) for other values.

```sh
runtime=$(jq -ce '.options.api_runtime' src/apps/deploy/kubernetes/ultra-api-runtime.json)
cpctrl configure api --api-runtime "$runtime" --plan-only
cpctrl release resume "$REQUEST_ID"
```

For a direct managed plan, use the same profile instead of the Mac command.

```sh
cpctrl --env ultra --output json plan api configure --spec src/apps/deploy/kubernetes/ultra-api-runtime.json
cpctrl --env ultra apply "$PLAN_ID" --digest "$DIGEST" --reason "$REASON"
```

Review the plan and use its ID and digest. This operation reuses the live
image, HPA and sidecars. It rolls the Pods without uploading a candidate.
If the response is lost, inspect that request and resume the original plan.
To revert, submit a new configure plan with the recorded `previous_runtime`
as `options.api_runtime`. Verify the numeric startup log on the new Pods.
Readiness alone cannot prove an older binary understood the settings.

Deploy accepts api, autoscaler, envoy, otel-collector, hyperdx, migrate or
runner. The five service workloads support rollback by exact candidate pin.
Check migration compatibility first. Even with `--plan-only`, confirming
`upload` writes a private candidate and planning persists a plan. Omit the
flag to review and confirm the apply step immediately. Check the component,
base, target, impact and plan digest. Runner and migration require typing
the exact request ID. Only one writer can hold the environment lock.

Update the workstation client, management bundle (including cp-scaler) and
Autoscaler together before using delegated Runner replacement. Run
`cpctrl doctor ultra --component runner` first. Resolve all permission and
connectivity failures for the indicated identities. Doctor cannot grant
permissions. Confirm the peak fleet size, quota and temporary cost before
applying `cpctrl deploy runner --commit "$FULL_SOURCE_COMMIT"`.

In observe or scale_out mode the controller must advertise native replacement.
For one or two original hosts, the controller reserves one candidate per
host. The workstation uses personal IAM for bounded GCE operations while
the management process owns the release lock. Keep the session open.
Two originals temporarily require room for four VMs. Every candidate must
register, match the expected program and accept work before draining starts.
Auto mode still requires separately delivered candidates. Both paths need
real API authorization and retirement evidence. If either is unavailable,
stop and retain the old hosts. A stopped Box still has data dependencies.

For API and Autoscaler rollback across a Runner change, retain the verified
service receipt from this environment generation. The engine checks the
host, runtime, protocol, configuration and applied migrations. Older
releases without this evidence cannot use this path.

If the Autoscaler leader or its control endpoint is unavailable, use
`cpctrl rollback autoscaler --controller-recovery --tag "$OLD_TAG" --sha256 "$OLD_DIGEST"`
only when the previously verified pool configuration already froze automatic
writes in observe mode. Choose the last verified pin or its verified direct
predecessor. The engine checks ownership, outstanding work, replacement
Pod identities, configuration and renewed leadership. Stop on missing proof.

Keep `~/.boxlite-cpctrl/requests` private. Status without an ID lists local
history. With an ID it checks the original management receipt after dispatch.
For ACCEPTED, wait for the prior writer to exit and check the original ID
before resuming. For UNKNOWN, retain the request and reconcile the original
operation. Never submit a second write to diagnose a missing receipt.
Resume uses the same operator, request and plan. It can close an abandoned
claim before dispatch or release a matching lock after a terminal receipt.
If the original write was never dispatched and the request is closed as
FAILED, review the cause before planning a new request. Status and watch
never advance a drain or retry a cloud operation.
Progress and ten-second wait notices go to stderr. Watch follows the
writer on the same workstation until it exits and checks the original
receipt after dispatch. Closing watch does not stop the writer. It cannot
observe another computer's local steps. Stage times, lock wait and recheck
durations are in microseconds.

### Check a personal SDK connection

```sh
cpctrl sdk key create --name smoke
cpctrl sdk key digest --name smoke
cpctrl sdk check
cpctrl sdk check --name smoke --box "$EXISTING_BOX"
cpctrl sdk tunnel
```

Key creation is local. Send only the digest for authorized registration.
Check validates the API TLS identity and configuration. The authenticated
variant also reads one existing Box. Stop the tunnel with Ctrl+C before
another check on the same port. After server revocation, remove the local
copy with `cpctrl sdk key forget --name smoke --sha256 "$KEY_HASH"`.

### Public Linux inputs for manual publication

Each push to `milion-boxes` that triggers Control plane CI automatically
produces full archives and smaller component inputs. The operator fetches
only the required inputs when split artifacts are available. A rerun of
an older workflow uses its original
rules. Keep the approved tool version for compatible source changes. The hosted jobs
build and scan only three service executables, five runtime ELFs and their
public inventories. Artifacts are public for three days. The jobs have no
cloud identity. Never include private inputs in this checkout. Ordinary
validation jobs continue to discard their binaries.

After branch CI succeeds, use a trusted checkout of that exact commit and
a new absolute directory outside Git. Fetch with GitHub CLI read access.
The downloader checks the repository, branch, commit, run, successful jobs,
attempt, artifact digests, exact file lists, architecture and file hashes.
It writes the directory only after both archives pass. Use a fresh directory
for a new attempt. A partial rerun cannot mix files from different attempts.

```bash
set -euo pipefail
umask 077
export CP_MANUAL_DIR="${PRIVATE:?}/linux-$(git rev-parse HEAD)"
make cp-manual-fetch
export CP_NATIVE_RUNTIME_DIR="$CP_MANUAL_DIR/runtime"
API_BIN="$CP_MANUAL_DIR/services/cp-api"
RUNNER_BIN="$CP_MANUAL_DIR/services/cp-runner"
SCALER_BIN="$CP_MANUAL_DIR/services/autoscaler-next"
```

Use `pins.json` from that directory for the private spec's `programs` and
five `native` digests. Keep the approved `native.profile` including the
trust pin. Supply `CP_RUNNER_TRUST_DIR` separately for first enrollment.
The private spec, base image and trust files never go through Actions.

### Automatic inputs for an existing ultra pool

Once per reviewed pool configuration, the maintainer uses the standalone
bundle with the private project, registry, release bucket and trust directory
already selected. Keep the output outside Git. After approval, store the
profile once in the existing private bucket with public access prevention
and uniform bucket-level access. Keep the digest in independent operator
configuration. Never take the expected digest from the download.

```bash
set -euo pipefail
umask 077
PROFILE="$PRIVATE/ultra-profile.json"
PIN=$(cpctrl --env ultra --output json release export-profile \
  --spec "$REVIEWED_SPEC" --profile-file "$PROFILE" | jq -er '.sha256')
gcloud storage cp --if-generation-match=0 "$PROFILE" \
  "gs://$CP_ULTRA_RELEASE_BUCKET/build-profiles/$PIN.json"
```

On each Mac configure the approved project, registry, release bucket and
personal gcloud login. Save the independently reviewed digest once as
`~/.boxlite-cpctrl/ultra-profile.sha256` (owner-only, mode 0600), or set
`CP_MANUAL_PROFILE_SHA256` in private operator settings. Reading the profile
only requires object read access. The tool never lists objects or grants IAM.

Run the following with the verified standalone bundle from the target commit.
The existing `make cp-manual-fetch` entry also fetches the profile automatically
when a pin is configured. Use one entry point per fresh output directory.

```bash
export INPUT="$PRIVATE/linux-$(git rev-parse HEAD)"
cpctrl --env ultra release fetch-inputs --output-dir "$INPUT"
export CP_NATIVE_RUNTIME_DIR="$INPUT/runtime" CP_RUNNER_TRUST_DIR="$INPUT/trust"
```

For offline profile transfer only, set `CP_MANUAL_PROFILE` to the reviewed
file while retaining the same independent pin. No automatic fallback occurs
if GCS access or verification fails. The fetcher checks the profile digest and signed roots, then writes
`spec.json` with this run's three program pins and five runtime digests.
Review the new pins. For a new host image, use the
[management pack job](management/README.md#offline-disk-assembly). A verified cache hit and direct job transfer need no
local raw disk. On a cache miss, stop and have the maintainer seed the
approved base. A standalone build still needs the full verified raw disk.

Only for a reviewed, existing US multi-region data image in the us-east5
pool, pass `--base-data-location us` to full `publish` (including preflight)
and `verify`. The image ID and path must still match. New system disks always
use the registry region. Do not share the full settings directory or CA keys.

### Manual native publication for ultra

Use this path when the private GitHub builder is unavailable. It requires no
GitHub tag, GitHub environment, Actions dispatch or GitHub token. Use a
verified checkout on a trusted Linux x86_64 builder, or assemble disks on
the dedicated work disk of the [management VM](management/README.md)
and publish from the Mac. Publishing never provisions the environment,
changes the stable pointer or starts a rollout.

Use the same [candidate specification](#candidate) and
[Native Runner inputs](#native-runner-inputs) as CI. For this path supply all
three entries under `programs` with keys `api`, `runner` and `autoscaler`.
Each entry requires `commit` (full checkout SHA) and `sha256` (lowercase
hex) from the trusted build record. CLI paths select the input files.
Use the `runtime.json` inventory and five files from `make cp-native-runtime`
at that commit. The base disk must be a clean, qualified raw system disk.
Do not derive trusted pins from unknown input files.

Use private settings outside the repository. Supply `CP_ULTRA_PROJECT`,
`CP_ULTRA_RELEASE_BUCKET`, `CP_ULTRA_REGISTRY` (full repository path),
`CP_BASE_RAW`, `CP_NATIVE_RUNTIME_DIR` and the independently verified
`CP_OPS_SHA256`. Select a GCP IAM identity with access to this ultra
bucket, repository and disk images. Enable the corresponding Docker
credential helper. Read access to project, bucket and repository metadata
is needed to verify destinations. Keep the bucket private and protect
release objects against overwrites and deletion. Never grant the management
host build credentials.

From the repository root, set the shell variables below to the private input
paths. Choose a fresh `manual-vMAJOR.MINOR.PATCH` or
`manual-vMAJOR.MINOR.PATCH-rc.N` for every publication. CI refuses this
namespace. The offline input check also runs on a Mac.

```bash
set -euo pipefail
umask 077
make cp-ops-bundle cp-ops-verify
cli=(target/cp-ops/cpctrl --env ultra --output json release)
publish=(publish --version "${VERSION:?}" --spec "${SPEC:?}"
         --api "${API_BIN:?}" --runner "${RUNNER_BIN:?}" --autoscaler "${SCALER_BIN:?}")
"${cli[@]}" "${publish[@]}" --check-only
# When publishing from the Mac, first complete the offline management
# job and uncomment this line with its directory and independent receipt.
# publish+=(--packed-dir "${PACKED:?}" --pack-sha256 "${PACK_SHA256:?}")
"${cli[@]}" "${publish[@]}" --preflight
```

With a packed directory the publisher verifies the receipt, original inputs
and private copies of both archives (system only if reusing a data image)
before reserving the tag. Keep the original base disk and runtime available.
The preflight checks local tools, Docker, the target project and bucket,
the Docker repository and the optional existing data disk. It makes read-only
requests and cannot guarantee write permissions. Only the following command
writes to GCP. Set `RECEIPT` to a new private directory outside the checkout
with an existing parent and enough working space for the raw disks.

```bash
"${cli[@]}" "${publish[@]}" --output-dir "${RECEIPT:?}"
```

A create-only claim precedes all image writes. The builder publishes both
OCI images, Runner upgrade package and disk references, then the candidate.
It reads back the manifest, both image digests, both disk IDs and the Runner
archive and executable hashes. Only hand off a result with `status=VERIFIED`
and `published=true`. Use the returned `tag` and `sha256` for the
[management deployment](management/README.md#native-release-on-the-management-vm).
Set the management host's `CP_RELEASE_BUCKET` to the same private bucket.
For rollback retain the previous verified tag and checksum.

If a write returns `UNKNOWN` or the process stops, do not repeat publication.
If the local manifest checksum exists, reconcile the remote objects without
writing anything from the same approved checkout.

```bash
"${cli[@]}" verify --version "$VERSION" --sha256 "$(cat "$RECEIPT/release-candidate.sha256")"
```

If the checksum is unavailable or verification fails, keep the previous
stable version. Reconcile the private claim, registry and disk operations
before deciding whether to publish a fresh version. Never reuse a claim.

### Publish one component without disk assembly

Keep the verified tool checkout at its approved commit. Fetch the selected
business commit into local Git and supply its full SHA to the installed CLI.
The CLI compares tool inputs in both revisions and the working tree. If they
differ, install a reviewed matching bundle before making a new plan. Omit
`--source-commit` when both revisions match. Keep the independently approved
private profile digest and personal cloud login on the workstation.

```bash
cli=(target/cp-ops/cpctrl --env ultra --output json release)
export INPUT="${PRIVATE:?}/linux-${SOURCE_COMMIT:?}"
"${cli[@]}" fetch-inputs --source-commit "$SOURCE_COMMIT" --output-dir "$INPUT"
export CP_RUNNER_TRUST_DIR="$INPUT/trust"
one=(publish-runner --runner "$INPUT/services/cp-runner" --spec "$INPUT/spec.json"
     --source-commit "$SOURCE_COMMIT" --version "${VERSION:?}"
     --base-version "${STABLE_TAG:?}" --base-sha256 "${STABLE_SHA256:?}")
"${cli[@]}" "${one[@]}" --preflight
"${cli[@]}" "${one[@]}" --output-dir "$PRIVATE/$VERSION"
```

Use the current stable Runner candidate and raw manifest digest from the
pool. Use a new private output directory and version. Add
`--base-data-location us` only for the reviewed legacy data disk. Keep the
same source SHA for `release verify`. A verified candidate still requires an
independent deployment plan, operator identity and the environment lock.

| Command | Selected input | Effect |
| --- | --- | --- |
| `publish-api` | `--api "$INPUT/services/cp-api"` | Build only the API container |
| `publish-autoscaler` | `--autoscaler "$INPUT/services/autoscaler-next"` | Build only the Autoscaler container |
| `publish-runner` | `--runner "$INPUT/services/cp-runner"` | Upload one package against a compatible host |
| `publish-envoy`, `publish-otel-collector`, `publish-hyperdx` | Pinned upstream image in the spec | Select only the named image and its configuration |
| `publish-migrate` | Append-only migration files in the tool bundle | Publish migration checksums for a separate migration operation |

The publisher preserves the base candidate's unrelated pins. It records the
tool commit, tool digest, source commit and selected build's lockfile hash.
Manage database, cache, storage and node changes through their Infra stacks.

### Migrate an ultra pool to package-based Runner boot

1. Finish any active deployment with its original tool and plan. Install
   compatible management tools and deploy the package-aware Autoscaler
   while the embedded Runner image is still stable.
2. Set `program_source` to `package-v1` in the private build spec, export
   the format 2 profile and distribute its digest independently. Keep the
   format 1 profile and original disk for rollback. Build one system image
   with the verified runtime, bootstrap and trust roots. The image must
   contain neither a Runner binary nor an installed-program receipt.
3. Verify that the Runner identity can read the private package. Test a
   new VM before promotion. The plan fixes the object URI, archive SHA-256
   and executable digest. Boot verifies all three before registration.
   A restart checks the installed version so an upgrade survives reboot.
4. Use `publish-runner` for subsequent binary changes. A full `publish`
   can also use `--base-version` and `--base-sha256` with the verified
   runtime directory. Use `--preflight` for this remote read. Omit all pack
   options. Incompatible host inputs stop publication before the claim.

A base OS, driver, bootstrap, trust root, runtime or journal change can
require a fresh host image. Existing VMs retain their boot disks. Installing
a package on a running fleet still requires stop, replacement and rollback
authorization from the API. An unknown receipt or digest blocks progression.

### Read-only Mac rehearsal

Use a trusted checkout of the reviewed commit on the development branch.
Activate the Infra virtual environment, install Gitleaks 8.30.1, and select the
intended personal login and shared project in gcloud. Supply the project as
`CP_ULTRA_PROJECT` in the local shell only. Never commit the binding or secrets.
Build with `make cp-ops-bundle`, compare with the trusted build digest, and
export that digest as `CP_OPS_SHA256`. Then run the following commands.

```sh
make cp-privacy-install cp-privacy cp-privacy-artifact cp-ops-install-local
~/.local/bin/cpctrl --output json preflight
~/.local/bin/cpctrl --output json plan network apply --options '{"bootstrap":true}'
```

The installer pins the local account fingerprint, scope, interpreter version,
commit and archive digest. Reinstall after a reviewed change. Keep the isolated
virtual environment and checkout private. The launcher uses the active gcloud
session and stores no bearer token. Its commands are restricted to preflight,
capabilities and a non-executable network preview against a disposable local
backend. Exit 3 blocks admission. A successful empty-stack preview cannot
establish live ownership, permission to impersonate providers or capacity.
Never use this preview to authorize a deployment.

The optional worktree hooks require a dedicated hooks directory inside the Git
worktree metadata. They preserve pre-commit, run the [privacy checks](../ci/README.md#commit-privacy)
on each proposed commit and rescan outgoing commits before a fast-forward push.
A CI check runs after publication and cannot retract a public commit.

### Personal IAM for one disposable ultra generation

The writing launcher requires an existing personal IAM binding and a private
local state directory. Before installing, run `make cp-build CRATE=cp-autoscaler`
and `make cp-build CRATE=cp-autoscaler CP_BUILD_ARGS='--example ultra_probe'`.
Verify the archive as above and select `CP_LOCAL_MODE=iam` for installation.
The launcher pins both binaries. Keep the original binaries, operator binding,
checkout and private state for the lifetime of the generation.

Reserve a fresh release UUID and mock-only bucket. Use
`cpctrl env create ultra --module network --rehearsal-release "$RELEASE_ID"`
only after checking the identity, cleanup rights, private connectivity and
cost. After preparing the network, private access and required identities,
run `cpctrl env create ultra --jobs 4`. GKE, AlloyDB, Valkey and Runner
infrastructure can start together. Observability starts as soon as GKE
is verified. Use repeatable `--module` flags to provision a subset. The
private management tunnel uses `CP_ULTRA_KUBE_PROXY_PORT`. Provide
`CP_API_CA_FILE` and the digest-pinned private Redis CLI image in
`CP_CACHE_PROBE_IMAGE`. For mock HyperDX set `CP_HYPERDX_METADATA_IMAGE` to
the SHA-256 pinned `hyperdx-meta` image from the same rehearsal repository.
The single HyperDX replica uses a loopback-only MongoDB on temporary Pod
storage. Pod replacement discards UI session state. Check both its API and
ClickHouse after recovery. Secrets remain local or in the dedicated cluster.
The rehearsal uses a regional database with a reader. Bootstrap the services
in observe mode from one mock candidate. For mock API restart tests set
`CP_MOCK_RECOVERY_ID` in its private environment to a fresh UUID for this
generation and keep it fixed across Recreate deployments. Never clear a
nonempty Runner directory to force startup. A conflicting checkpoint,
different generation or unverified stop blocks recovery. Wait for new
heartbeats and verify the original stop owner. The first verified online operation
closes bootstrap. A stock Linux boot disk must already have the GCE guest
agent, systemd, OS Config, Python and ext4 tooling. Only this profile installs
a verified mock package at first boot.

### Batch checks and capacity plans

The personal launcher holds one environment lock. Set `--jobs` from 1 to 8
on create, test or destroy. The default is 4. Each stack has its own
working directory. The coordinator records each request before dispatch.
If an outcome is unknown, independent work can finish and dependent
steps report `SKIPPED`. Reconcile the same generation before retrying.
An interrupted command cannot continue scheduling while the Mac sleeps.

After bootstrap, use `cpctrl --output json env test ultra` to check the
infrastructure, database writer and reader, migrations, Valkey slots,
ClickHouse tables, regional data through Envoy, deployments, Autoscaler
leader and Runner pool. For a subset, repeat `--check`, for example
`--check api --check autoscaler`. An empty Runner pool cannot prove
readiness. Each result reports start offset and duration in microseconds.

In an initialized mock generation, `cpctrl env test ultra --plan-sizing step`
prepares separate plans for the regional GKE node cap (4 to 3, minimum 3), ClickHouse CPU
(1 to 1.1), AlloyDB read nodes (1 to 2) and Valkey replicas (1 to 2).
Review each plan ID and digest. Apply changes individually under the
normal release lock. After verifying changes, prepare the reverse plans
with `--plan-sizing restore`. A plan alone provides no evidence of a
successful change. Neither test mode applies plans or tears down resources.

Destroy only on explicit instruction. The reverse dependency graph lets
GKE start removal after observability is gone while database and cache
removals continue. Keep the network until private access is detached.

The GKE Autoscaler reads GCP inventory and persists its single-host intent.
Only the Mac can execute a cloud write. Use the plan and request UUIDs of that
exact intent, keeping both unchanged if the result is unknown.

```sh
cpctrl env deliver ultra --plan-id "$PLAN_ID" --request-id "$REQUEST_ID"
```

An acknowledged delivery proves the machine label. Wait for the controller
to confirm registration and the running binary. Never remove local claims
or issue a replacement request for an unconfirmed delivery. Repeat the same
command to read back a completed plan after interruption. A failed insert
releases its reservation only when the controller and cloud agree on the
operation, zero deliveries and zero unknown results. Finish upgrades
and restore the original mock version before cleanup. Return to idle observe
mode. Use the same identifiers for each cleanup query.

```sh
cpctrl env retire-mock ultra --plan-id "$PLAN_ID" --request-id "$REQUEST_ID"
```

This separate cleanup path requires empty database and ledger evidence,
an acknowledged dispatch fence, the original process and disks, and a
confirmed VM stop before deletion. It cannot mark a controller drain complete.
Check all deliveries before `cpctrl env destroy ultra --keep-network`. Revoke
the scoped tunnel grant and detach the management VM before removing the
remaining network with `cpctrl env destroy ultra`. Recheck the resource
inventory and revoke temporary access.

### Execution identity and storage

Use a restricted management account with an authenticated session. The host
supplies `CP_OPS_ACTOR`, `CP_OPS_SESSION`, `CP_OPS_ROLE` (ops, release, infra
or recovery), and `CP_OPS_COST_LIMIT_USD` from protected configuration.
The limit is signed as part of the scope. It does not meter charges. Review
cost and shared quota before approval. Do not expose a shell with arbitrary
credentials or writable configuration. Use separate approvers and runners.
Actions keeps branch restrictions, environment protection and WIF. Set
`CP_SCALER_OPS_TOKEN` for pool operations, `CP_OPS_DATABASE_URL` for the
AlloyDB probe and `REDISCLI_AUTH` for the maintenance probe. The corresponding
manual process gets only its scoped `CP_SCALER_TOKEN` and `CP_DATABASE_URL`.
For a read-only session supply read-only provider credentials.

Set `CP_ENVIRONMENT=ultra`, `CP_REGION`, `CP_GCP_PROJECT=${CP_ULTRA_PROJECT}`,
the matching release or infra identity and the endpoint variables below.
Mount the same protected `$CP_STATE_ROOT/ultra` on all hosts at a canonical
absolute path. Provision a unique UUID in both its `.state-id` and the
administrator-owned `/etc/boxlite/cpctrl/ultra/state-id`. Provision OpenSSH
allowed-signers files named `ROLE.allowed_signers` in that administrator-owned
directory. Each line binds a specific approver principal to an approved public
key. Keep private keys off the executors. Verify shared advisory locks, hard
links, atomic rename and fsync across hosts before rollout. A copied marker
alone cannot prove the mount provides these semantics.

### Preview, approval and execution

```sh
cpctrl --env ultra --region us-east5 status
cpctrl --env ultra --region us-east5 capabilities runner
cpctrl --env ultra --region us-east5 --output json plan runner reserve --count 3 --ttl 30m
cpctrl --env ultra --region us-east5 show "$PLAN_ID"
```

Check the returned plan, digest, identities, targets, cost limit, request ID
and release ID. A plan expires after 30 minutes. A rollback is a new request.
For an interrupted Runner rollout specify the original release ID. After a
finalized upgrade, deploy the previous verified version in a new rollout.
The native ultra API defaults to a CPU HPA with 3–4 replicas and an 80%
utilization target. Deploy and rollback omit the fixed replica count while
the HPA owns scaling. Explicit replica or HPA options override the default.
For an isolated mock API use `--replicas 1`. For service releases provide
`--tag` and `--sha256`, and for Runner provide `--previous-tag` and
`--previous-sha256`. A smoke specification contains the two candidate fields,
both UUIDs and the options object described below. For Infra, `plan network
apply` derives the checkout tree and archive digest. See the
[Infra procedure](../infra/README.md) for sizing and recovery constraints.

On the separate approver host, verify the plan digest independently. Generate
and inspect the exact message before signing. Choose a UTC Unix expiration
within one hour. Use `actions` for a workflow approval or `manual` for the
management host. The actor must match the executor's authenticated operator.
The approver must be independent of both the planner and executor.

```sh
file="$DIGEST.$PHASE.json"
cpctrl --env ultra --region us-east5 approval-message "$PLAN_ID" \
  --digest "$DIGEST" --phase "$PHASE" --actor "$ACTOR" --entry "$ENTRY" \
  --reason "$REASON" --approver "$APPROVER" --expires "$EXPIRES" > "$file"
ssh-keygen -Y sign -f "$APPROVER_KEY" -n boxlite-cpctrl-v1 "$file"
```

Publish the unchanged file and its `.sig` sibling to the protected environment
directory. Use `apply` for a new action and a separate `resume` approval for
reconciliation under the same request, original reason, and release ID.

```sh
cpctrl --env ultra --region us-east5 apply "$PLAN_ID" --digest "$DIGEST" --reason "$REASON"
cpctrl --env ultra --region us-east5 operation get "$REQUEST_ID" --watch
cpctrl --env ultra --region us-east5 release inspect "$RELEASE_ID"
cpctrl --env ultra --region us-east5 resume "$PLAN_ID" --digest "$DIGEST" --reason "$REASON"
```

In Actions leave `plan_ref` and `reason` empty for a preview of the intended
action. Supply the exact target, version, UUIDs and options again with
`PLAN_ID:DIGEST` and the approved reason for execution. Recovery uses
`resume:PLAN_ID:DIGEST`. The ultra compatibility entry requires `CP_PLAN_ID`,
`CP_PLAN_DIGEST` and `CP_REASON` for writes. Other environments use their
existing entry. Never dispatch to clear a lock or to find out whether an
earlier request succeeded.

Exit codes are 0 for a verified result or completed preview, 2 for syntax,
3 for a blocked operation, 4 for a confirmed failure, 5 for an unknown outcome
and 6 for an accepted operation awaiting evidence. A watch timeout leaves the
original operation intact. Preserve all records when the result is unknown.
Resume first checks the original evidence. If no matching remote operation,
safe continuation point or verified receipt can be established, keep the
environment blocked and investigate. No daemon advances an interrupted job.

Run `make cp-ops-bench` to time P0–P2 with offline fixtures. Fresh-process
samples include Python and fixture startup. In-process samples start at CLI
parsing. Neither sample includes real identity checks at the provider,
GitHub scheduling, runner startup or the external package launcher.

## Candidate

Dispatch `control-plane.yml` on a protected branch with an existing release
tag at the selected commit. For incremental builds supply the previous tag
and the SHA-256 of the original manifest bytes. The checks gate the reusable
`cp-build.yml` job. Prepare an isolated Linux x86_64 runner labelled
`cp-build` with Rust, Make, protoc, Python 3.12, gh, gcloud, Docker Buildx,
GNU tar, guestfish and e2fsprogs. Configure the Artifact Registry credential
helper and scope the federated `CP_BUILDER` identity and `CP_WIF` to the
artifact project. Restrict the `cp-build` environment to trusted workflows.

`CP_BUILD_SPEC` is the path to a private JSON document on that runner.
`CP_BASE_RAW` points at the qualified clean system disk, with systemd,
the GCE guest and OS Config agents, bash, curl, tar, flock, Python 3,
e2fsprogs, trusted private CA and runtime prerequisites. The disk must have
no stage credentials or service addresses. The build specification uses the following keys.

| Key | Value |
| --- | --- |
| `registry`, `bucket`, `image_project` | Artifact Registry repository, immutable release bucket and image project |
| `base_raw_sha256`, `template_version` | Exact disk checksum and compatible launch template version |
| `data_image` | Optional verified ext4 image with `path` and numeric string `id`. Omit to build it. |
| `upstream_images` | Digest-pinned references for `envoy`, `otel-collector` and `hyperdx` |
| `runner` | Existing legacy fields including `archive` and `manifest` SHA-256 digests |
| `programs` | The tag workflow builds `cp-api` from source. The manual publisher takes Linux binaries separately and verifies each component's `commit` and `sha256`. |
| `runtime`, `compatibility` | Pinned runtime dependencies and compatibility metadata including `minimum` |
| `native` | Required for non-mock builds. Supply the five file checksums and the host profile described below. |

### Native Runner inputs

Set `CP_NATIVE_RUNTIME_DIR` on the trusted builder to a directory of
qualified Linux x86_64 ELF files. Pin their lowercase SHA-256 values in
`native` using the following mapping. Obtain the pins independently from
the approved runtime build.

| Key | File |
| --- | --- |
| `shim` | `boxlite-shim` |
| `guest` | `boxlite-guest` |
| `kernel` | `vmlinux` (uncompressed) |
| `guest-mke2fs` | `guest-mke2fs` |
| `guest-resize2fs` | `guest-resize2fs` |

Use this shape for `native.profile`. Keep the audience template literal.
Match capabilities, reserves and backlog limits to the pool.

```json
{
  "api_port": 50052, "listen_port": 50051,
  "audience": "https://api.{environment}.internal/runner",
  "capabilities": ["kvm"], "queue": 1024,
  "admission": 8192, "starts": 2048, "processing": 2048,
  "wait_max_seconds": 120, "runtime_timeout_seconds": 120, "drain_wait_seconds": 60,
  "reserved_cpu_milli": 500, "reserved_mem_mib": 512,
  "results": {"items": 4096, "bytes": 67108864, "age_seconds": 120},
  "events": {"items": 8192, "bytes": 67108864, "age_seconds": 120}
}
```

`admission`, `starts`, `processing` and the three `_seconds` fields are
optional. Omitting them uses the defaults shown above. The boot program
validates supplied values and forwards them to Runner's startup JSON.
Waiter capacity is derived as `starts + processing` (4096 by default);
do not add a separate `waiters` key. See
[Runner launcher configuration](../runner/README.md#launcher-configuration)
for each field's scope and valid range.

#### Optional Native Runner environment

Set `native.profile.runner_env` in the private build specification to a JSON
object of single-line strings. The default is empty. To import an existing
`BOXLITE_RUNNER_ENV` string, decode it once with `jq` and inspect the resulting
map before pinning a new private profile. Preserve existing keys unless you
intend to replace them.

```sh
jq --argjson updates "$BOXLITE_RUNNER_ENV" \
  '.native.profile.runner_env = ((.native.profile.runner_env // {}) + $updates)' \
  "$PRIVATE_SPEC" > "$NEW_PRIVATE_SPEC"
```

The image builder validates and pins this map. Changing it requires a new
host image. The boot script writes each variable to the private systemd
`EnvironmentFile` on every launch. A binary-only update retains the pinned
settings. Keep secrets out of this map and any warmup command.

| Allowed key | Accepted value and effect |
| --- | --- |
| `TOKIO_WORKER_THREADS` | Decimal string from `"1"` to `"128"`. Omit for automatic host parallelism. Independent of `starts`. |
| `BOXLITE_VMM_USE_THP` | `"1"` requests Native VMM transparent huge pages, `"0"` disables the request. Host kernel policy still applies. |
| `BOXLITE_APP_SNAPSHOTS` | A JSON **string** with `enabled` and `profiles`. The builder uses the pinned guest kernel, default private template directory and jailer. |
| `BOXLITE_EXPERIMENTAL` | `"nested-virtualization"` only if the host already has that exact capability. Runner grants still come from `capabilities`. |
| `KRUN_USE_THP` | `"0"` or `"1"` for libkrun compatibility. Native VMM uses its own flag. |
| `BOXLITE_SSH_USAGE_ENABLED` | `"true"` or `"false"` for compatibility with Go Runner settings. This does not enable SSH usage metering in Native Runner. |

For example, the following map requests a Node template. Use the approved
image digest and match the Box's effective CPU, memory, disk, vCPU and boot
memory limits, network mode and nested virtualization setting exactly.
Omit optional limits if the request omits them. A mismatched profile cold boots.

```json
{
  "BOXLITE_VMM_USE_THP": "1",
  "BOXLITE_APP_SNAPSHOTS": "{\"enabled\":true,\"profiles\":[{\"image\":\"docker.io/library/node@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\"cpus\":1,\"memory_mib\":128,\"disk_size_gb\":10,\"network_enabled\":true,\"nested_virtualization\":false,\"warmup_cmd\":[\"node\",\"-v\"]}]}"
}
```

On a supported Linux x86_64 runtime the first create prepares templates.
Check Runner logs for `App snapshot template ready` and verify subsequent
restore behavior separately. A successful create can also be a cold boot.

Run `make cp-native-runtime` on a fresh Linux x86_64 KVM builder, then
`make cp-snapshot-kvm`. The smoke test reserves two Alpine Boxes using the
Runner inventory, starts each at epoch 1 and verifies a warmup marker on
guest tmpfs survives both restores. A private write in the first Box must
leave the second marker unchanged. CI runs with THP requested both off and
on. The host kernel determines whether huge pages are available. This
isolated Runtime check uses no jailer, API account or deployed Runner.

The Runner VM needs Python 3.10+ with SSL, SQLite 3.37+, OpenSSL 3,
util-linux, e2fsprogs, KVM, PSI and writable CPU, memory and PID controllers
under cgroup v2. The native shim uses the pinned ELF kernel. Host disk
preparation requires `/usr/sbin/mke2fs` and `/usr/sbin/debugfs` in addition
to the guest helpers. Leave the host tools in the base OS. The startup
script sets `BOXLITE_RUNTIME_DIR=/opt/boxlite/runtime:/usr/sbin`.
Match the profile's capability set to each eligible machine in the
creation plan. Only add `nested-virtualization` for a qualified host
when the Box itself needs nested KVM.

Attach a clean ext4 data disk as `data`. Preserve both volumes on restart.
If the two
binding files or the journal disagree, isolate the VM and inspect both
volumes before recovery. Never regenerate the missing identity by hand.

### Native dispatch

Keep the existing six Pulumi projects. Verify the settings for the same
ultra environment, project and region before making a native candidate live.

| Path | Inputs that must agree |
| --- | --- |
| Runner → API registration and reports | GKE stack `cp:nativeDispatchPort`, exported `native_dispatch_port` and profile `api_port`. The API manifest reads the exported port and rejects an unset value. |
| API → Runner operations | Network stack `cp:rpcPort`, profile `listen_port` and `CP_RUNNER_RPC_PORT` in `ultra-api` |
| HTTPS → API | Port 8443 and `api.{env}.internal`. Keep probes on 8080. |

Provision PEM files under `/etc/boxlite/tls` before startup. The API
mounts Secret `ultra-api-tls` read-only. Each Runner needs its own files.

| Files | Issuance |
| --- | --- |
| `tls.crt`, `tls.key` | API only. HTTPS certificate for `api.{env}.internal` and matching key |
| `rpc-ca.crt` | Dedicated RPC trust roots for this environment |
| `rpc.crt`, `rpc.key` | Certificate chain starting with the leaf and matching key. Allow both client and server use. Use a single DNS SAN of `api.{env}.internal` or `{runner_id}.runner.{env}.internal` for that VM. |

The native ultra Pod references the nine required settings in `ultra-api`
individually and projects only the five PEM files above from `ultra-api-tls`.
Missing keys block the Pod before launch. A successful manifest preview
does not check that the Secrets exist. Populate them before deployment.

Check the [API template](kubernetes/manifests.py) and each expected API Pod
for one required `secretKeyRef` per setting, pointing to the same key in
`ultra-api`. Flag `envFrom`, optional keys and literal overrides.
Preserve the observed order and duplicates so the
[offline check](#offline-pool-readiness) can report zero-based positions.

Check each Autoscaler's own settings, role, ports and read-only mounts separately.

#### First registration on a private ultra VM

For automatic first enrollment, follow the [certificate bootstrap guide](certificates/README.md).
Pin the public trust key in the image profile, enable the private issuer and
apply the database migration before creating Runners. Each VM generates its
own RPC key and retains the same request across retries. Failure to verify
the signed trust bundle or the issuer response blocks startup.

For images without a trust pin, supply credentials separately. To request
a unique RPC certificate, run this command as root on the target VM over
an authorized private management channel. It needs access to GCE metadata.

```sh
umask 077
python3 -I /opt/boxlite/bin/native_boot.py --request-rpc-cert > /run/runner.csr
```

1. Send only the public CSR to the environment's RPC issuer. Independently
   match its single SAN against the VM identity in the approved plan before
   signing. Repeating the command reuses the VM's key.
2. Place the signed leaf and intermediates in `rpc.crt` and the trusted
   RPC root bundle in `rpc-ca.crt` under `/etc/boxlite/tls`. Keep the
   directory root-owned, the private key mode 0600 and all files regular.
   The issuer and certificate delivery channel must be provisioned separately.
3. Start `runner-next.service`. Before binding a new disk, startup checks
   the key pair, exact identity, chain and both TLS purposes. Verify the
   API registration and fresh heartbeat before admitting work.

Replace the files and roll the processes before expiry. They read files at startup.
Expired local credentials stop the service. Keep private keys and GCE
proofs out of build specs, instance attributes and logs. Check the
[API inputs and workload permissions](../api/README.md#prepare-the-pool)
before enabling traffic.

### Offline pool readiness

Run `make cp-pool-readiness` from the repository root with one redacted
JSON document on standard input. The [reader](jobs/readiness.py) compares
the supplied observations with the [local module catalogue](../infra/run.py)
and the supplied approvals. It makes no service calls or changes.

Use synthetic labels for projects, regions, objects, batches and sources,
keeping the mapping outside the report. Never include credentials, certificate
contents, raw manifests or connection strings. This minimal example checks
only the network module and its empty dependency list.

```sh
make cp-pool-readiness <<'JSON'
{
  "batch":"B","phase":"scope","asOf":"2026-01-01T00:00:00Z",
  "scope":{"source":"A","env":"ultra","project":"P","region":"R","modules":["network"]},
  "observed":[{"source":"O","env":"ultra","project":"P","region":"R","module":"network","upstream":[]}],
  "evidence":[
    {"batch":"B","phase":"scope","object":"network","source":"A","mapped":true,
     "at":"2026-01-01T00:00:00Z","until":"2026-01-01T00:01:00Z"},
    {"batch":"B","phase":"scope","object":"network","source":"O","mapped":true,
     "at":"2026-01-01T00:00:00Z","until":"2026-01-01T00:01:00Z"}
  ]
}
JSON
```

Expect `SCOPE_MATCH` for `network` and `OUT_OF_SCOPE` for the five other
modules. Only `scope` permits a subset. Include all dependencies of each
selected module and supply distinct approval and observation sources.

The reader looks for regular `Pulumi.yaml` and `Pulumi.ultra.yaml` files
only in selected projects. It skips other environments and never adds an
unapproved dependency. Release commands still discover the entire catalogue.

A module can report `SCOPE_MATCH` only after every dependency passes.
For example, missing approval for `gke` also leaves `observability`
`UNVERIFIED`. A region conflict on that dependent module still appears
as a separate `MISMATCH`.

The [input schema](jobs/readiness_input.py) accepts UTF-8 up to 8 MiB and
eight nesting levels. Use unique keys, exact fields and no JSON numbers.
Labels start with an ASCII letter and contain up to 64 ASCII letters or digits.

Bind evidence to one batch, phase, object and source. Use whole UTC seconds
with `at <= asOf < until`. Use `true` for confirmed, `false` for contradicted
and `null` for unknown checks.

| Phase | Evidence beyond the scope fields |
| --- | --- |
| `bootstrap` | Supply `expected`, `pool`, `api` and `scalers` for all modules, every API Pod and both Autoscalers. Expect an empty Runner inventory. |
| `bound` | Include the first stable binding and retain evidence that the pool is empty. |
| `updated` | Add the configuration transition and `runners` observations for each expected Runner. |
| `trial` | Include Runners and organisations. Supply `queues` for each organisation, approved version and [slice](../api/README.md#how-the-autoscaler-reads-waiting-requests). |

Give the [inventory](tests/test_readiness.py) its own approval record.
Reusing that source for a slice list or a row naming the pool causes
`MISMATCH` and stops comparisons that depend on the inventory. This
also applies to pool rows submitted under the wrong component.

Supply one queue record per organisation and slice at that organisation's
approved version. A second version for the same slice causes a `MISMATCH`
even when the approved record is complete. If the approved record or its
evidence is missing, the report also marks the slice `UNVERIFIED`.

The reader tracks evidence cited by each authorized object. A wrong
version or a row misplaced under the other Autoscaler still fails the
comparison. Only uncited evidence produces the separate `evidence`
discrepancy.

If scope or inventory binding fails, the reader stops before comparing
downstream objects or inferring unused downstream proofs.

Allow memory for the expanded report as well as the input. A small
inventory with many missing observations can generate one result for
every required check on each missing object.

Use `complete`, `partial` or `unknown` for binding and slice coverage.
Only complete observations establish which entries are missing.

Read standard output as one JSON object per line. Each result has
`batch`, `phase`, `ac`, `object`, `layer`, `owner`, `status`, `reason`,
`sources` and `next`. Verify the final record has `complete` set to `true`,
a matching `batch` and `rows` equal to the number of preceding records.

| Result | Interpretation |
| --- | --- |
| Final `code` 0 | The supplied offline checks agree. Field checks can still be pending. |
| Final `code` 1 | Resolve discrepancies or missing evidence using the affected object's reason and owner. |
| `INPUT_INVALID` or absent final record | Reject the report. Correct the input or retry after resolving the I/O failure. |

Only codes 0 and 1 produce a completed report. The reader pins each
selected directory without following symbolic links. A missing declaration,
a link or a directory in place of a file leaves the scope `UNVERIFIED`
with code 1.

The reader exits 2 for invalid input such as `{}` or an I/O error while
reading the catalogue. A read error takes precedence even when another
selected project has an invalid declaration. The reader emits one `INPUT_INVALID`
row with null batch and phase and omits the completion record.

Read through EOF and check the final newline. Reject duplicate JSON keys,
unexpected fields or types, out-of-order rows and mixed batches or phases.

Require exactly one completion record at the end with only `batch`,
`complete`, `rows` and `code`. Accept a completed result only when the
program exited with the same integer code as that record.

The reader finishes short writes and exits 2 if a write stalls or a write
or flush fails. Discard even an apparently complete report after a failure.

Make can collapse different failures into the same status. To capture
the exact exit code, run the recipe directly in the repository root with
the same redacted input and capture stdout and stderr separately.

```sh
PYTHONPATH=src/apps:src/apps/deploy python3 -B -m jobs.readiness
```

A rerun establishes only its own result.

No offline result authorizes deployment, a configuration change or traffic.

### Native rollout

Follow [initialization and recovery](#environment-selection-and-recovery)
and the [management VM procedure](management/README.md#native-release-on-the-management-vm).
Verify a full native ultra release for the next pool before the first
component and again before [binding](release/dispatch.py).

- Match the tag, raw manifest SHA-256, source, configuration, channel,
  template, bucket, images and program pins to the approved build.
- Check both distinct numeric image IDs and their READY state.
- Reject mock, unknown, API-only (`api_base`) and single-component
  (`component_base`) candidates for either step, including migration-only builds.

Check the same pool and revision in one observation window. An unavailable
probe or a zero in-flight count alone cannot establish an empty pool.

| Check | Required evidence |
| --- | --- |
| Control | `pause_state=active`, `observe` mode, a positive configuration version and valid size bounds |
| Capacity | Verified empty cloud inventory and zero ready, registered and in-flight instances |
| Plans | `unresolved=false` and an empty snapshot of all open plans, including manual floor and takeover plans |
| Stable pointer | Both fields empty |

Authorize `runner bind` separately with empty options. Match its request
and release IDs, the revision increment of one, and the tag and manifest
digest read back from the stable pointer.

A matching pointer calls for checking the original receipt. Stop on drift,
a concurrent writer or uncertain readback. Retain the binding history and
recheck current facts before any separately authorized configuration upgrade.

Compare all eight slice lists independently. The [publisher](jobs/regions.py)
preserves the supplied list, so a single-slice example can compile while
omitting live requests.

```text
Approved list → Compiled settings → Immutable version → Active configuration
                                                       ├─ Replica A  mounted → loaded
                                                       └─ Replica B  mounted → loaded
```

Each list must contain exactly `"00"` through `"15"` once each. Check
`missingSlices`, `extraSlices`, `duplicateSlices` and `invalidIndexes`.
Partial and unknown lists have null differences.

The regional directory carries the pool projection. Its version alone
cannot establish which slices either process loaded.

Set `CP_RELEASE_BUCKET` on release clients to the same private bucket as
the builder. The workflow uploads only the manifest checksum to Actions.
Keep native and mock channels separate. A changed host profile, base
disk, runtime, bootstrap or journal schema requires new hosts. Binary-only
rollouts and rollbacks require matching `native_sha256` on both releases
and on the selected hosts.

CI packages the same executable that it injects into the disk, then reads
it back with guestfish. Keep all referenced packages, manifests and images
for unresolved plans and rollback. Candidate publication never updates a
stable pool pointer. Native Runner hashes the running executable at startup
and supplies that digest on each registration retry. The service owner must
validate the measured digest against trusted registration evidence.

For a restart, release verification requires a new `runner_process_id` and
a larger `boot_seq` on the same Runner and disk. The registration, snapshot
and ledger must agree on the process. A stale sample or an active retirement
blocks rollout. Check [journal requirements](../runner/README.md) before
selecting a rollback binary: Native Runner accepts only schema version 3.

## Environment selection and recovery

Use a private Linux runner labelled `cp-infra` or `cp-release`, plus
`cp-ENV`. Protect each GitHub environment and assign a separate federated
service identity. Install the [infrastructure prerequisites](../infra/README.md)
and the [Runner tools](release/ROLLOUT.md), kubectl with the selected cluster
context, Redis CLI 7+ and psql 16+. The jobs build cp-scaler from the selected
source. Provision `CP_GCP_PROJECT`, `CP_REGION`, `CP_PULUMI_ORG`,
`CP_WIF`, `CP_SCALER_URL`, `PULUMI_ACCESS_TOKEN`, `CP_SCALER_TOKEN`
and an absolute `CP_STATE_ROOT` shared across both runner groups. The
release job also uses `CP_RELEASE_IDENTITY`, `CP_DATABASE_URL`,
`CP_MSTAGE_JSON` and the private API and Valkey settings. Supply secrets
through the protected environment. Never put credentials in job options.

Both workflows use the same write concurrency group (`ultra` or `cp-core-ENV`). The runner
persists the owner, original request and results on restricted storage with
flock, fsync and atomic rename. Use canonical UUIDs. Retry unchanged inputs
with the original request ID. Recovery actions such as rollback use a new
request ID under the same release ID. Inspect the existing receipt before
retrying a disconnected job. Never delete ownership evidence to clear a
pause. Preview is read-only and independent of the writer lock.

### Prepare the environment

An unavailable status probe alone cannot authorize bootstrap. Keep one
release ID through bootstrap, using a distinct request UUID per component.

- For standalone initialization, verify an empty environment. Provision
  a protected `ENV/initializing.json` in the state root containing only
  `environment` and `release_id`.
  The ticket and `{"bootstrap":true}` authorize explicit initialization
  before Autoscaler is online.
- On a management VM, check the [attached generation](management/README.md#native-release-on-the-management-vm)
  and its candidate. Require all six stacks ready and initialization
  still pending.

Use `cp-infra.yml` to preview a module or apply the selected scope.
Review dependency outputs. The runtime rejects destructive previews.

Supply private credentials for the API, Autoscaler, ClickHouse and
HyperDX, TLS material and database access before starting consumers.

### Start the components in order

Use `cp-deploy.yml` with the candidate tag and exact manifest SHA-256.
For native ultra, check [candidate eligibility](#native-rollout) and
follow the [management VM steps](management/README.md#native-release-on-the-management-vm).
Review each plan separately and verify its receipt before proceeding.

1. Bring up observability. Verify that `otel-collector` accepts OTLP logs,
   traces and metrics, each with HTTP 200 and no partial failure.
2. Run `migrate` against the selected primary. Match the entire nonempty
   [SQL set](../migrations/) by sorted filename and SHA-256 of the raw bytes.
   Keep the certificate migration even when enrollment is disabled.
   - This checkout has eight files, including both `0005` files,
     `0006_creation_outcome.sql` and `0007_box_op_seq.sql`.
   - Verify pool initialization in the intended environment and region,
     ledger readback for every file and successful commit.
3. Verify Envoy writes and cross-entry reads in both directions.
4. Confirm an empty directory and no active configuration. Publish
   `regions` with `{"bootstrap":true,"expected_version":0,"config_version":1}`
   in `observe` mode with all 16 approved slices for native ultra.
   Read back the immutable and active configuration and their regional projection.
5. Start API and both Autoscaler replicas. Confirm the version and
   contents loaded by each Pod. `pending_initial_consumers` means that
   verification is still outstanding.

The [sample settings](jobs/mstage.example.json) illustrate `observe` mode
for other environments. They list only `07` and omit the ultra configuration.

Keep the ordered receipts together. Mark a known order violation as
`valid=false` on the affected [offline observation](#offline-pool-readiness)
and unknown timing as `null`. Stop on either.

Inspect the original operation after interruption without repeating
writes to recreate evidence.

### Bind the empty pool

Remove the standalone initialization ticket before the first online
release seals initialization. For managed ultra, retain the generation
and candidate through the [separate binding checks](#native-rollout).

Use Runner action `bind` for the empty pool. On a verified bind, the
[release engine](release/engine.py) marks the managed generation initialized
before writing the receipt. Check that receipt against the approved plan
and read back the pointer and revision.

Wait for complete startup evidence and separate approval before publishing
a higher version to enable the selected mode.

### Recover or upgrade a component

For configuration rollback set `previous_version`, `expected_version`
and a strictly higher `config_version`. Database migrations are forward only.

Deploy services individually using immutable images. To revert a service
select the previous candidate and matching configuration source.

For Runner upgrades use the [rolling procedure](release/ROLLOUT.md).
Keep the roster, release state and prior pointer until every instance
has been verified and admission is restored.

## Isolated ultra tests

Set `CP_ULTRA_PROJECT` independently in protected build, release and infrastructure settings. The target `CP_GCP_PROJECT` must match it. The environment, writer
concurrency group, runner environment label, GKE cluster, namespace, VPC
and subnet are all named `ultra`. Use the normal `cp-release` or `cp-infra`
role label alongside `ultra`. The corresponding federated identities are
`ultra-release` and `ultra-infra` in that project. Provision them with
access to the approved resources only. An ultra build uses the
`ultra-build` environment, runner label and service account. Each identity
needs a private runner and a separately reviewed workload identity binding.

For test doubles, select `ultra_mock` in the manual CI dispatch, use a
`mock-*` tag, and omit the previous candidate and prebuilt data disk.
Set the build spec bucket and registry to dedicated `ultra-mock-*`
resources. Point `CP_RELEASE_BUCKET` on both deploy jobs at the same
bucket. CI compiles the API and Runner from the integration test crate,
embeds the mock version, and publishes the manifest to GCS without
attaching it to a GitHub release. Runner images and the API and Autoscaler
registry references are scoped to the mock channel. A release cannot
replace another channel's API or Autoscaler. Retire test workloads and
remove test credentials under a separate change before switching channels.

Use [the ultra example](jobs/mstage.ultra.example.json) for
`CP_MSTAGE_JSON`. It disables creation, caps the mock pool at four and
starts in observe mode. Add at most one VM per step, after the previous
delivery is ready for 15 seconds and no request is unresolved. Keep the
next step disabled if identity, quota or funding is uncertain. Replace
example evidence before enabling writes.
Only the ultra mock bucket permits `testScaleIn: true`. This uses 60 seconds
of continuous observations, 30 seconds each of readiness and idle time,
and the existing one-minute rate limit. Omit it for ordinary windows.
The example uses a 60-second Runner canary and 15-second follow-up
batches only when both mock packages belong to the same mock bucket.
Keep 300 and 30 seconds for regular releases. Cloud operation budgets
are unchanged. Deploy dependencies on demand. Migration reads only
AlloyDB, Envoy reads GKE and Valkey, and region publication reads GKE,
network, runner-infra and observability. The API and Autoscaler jobs read
GKE and the current pool ConfigMap.

The mock API requires `{"replicas":1}` and the following namespace secrets.

| Secret | Contents |
| --- | --- |
| `ultra-api-tls` | TLS certificate and key for `api.ultra.internal` |
| `ultra-api-ca` | Private CA bundle as `ca.crt` |
| `ultra-mock-api` | `CP_MOCK_TOKEN`, comma-separated Runner digests including `sha256:` in `CP_MOCK_DIGESTS`, optional approved raw hashes in `CP_MOCK_MANIFESTS` |
| `ultra-mock-autoscaler` | Autoscaler runtime settings, including `CP_API_TOKEN` matching the mock token |

The TLS proxy serves API traffic on 8443. Port 8080 exposes only readiness,
health and configuration version. Trust this CA on the private release
runner. Provide the same CA and token in Secret Manager under
`ultra-mock-runner` as JSON fields `ca` and `token`. The token uses
32–256 URL-safe letters, digits, hyphens or underscores. Grant only the
ultra Runner identity read access to this secret and its mock packages.
Set the standard API, Envoy and OTLP metadata URLs to their ultra private
origins even for the single-host test. The mock process retries API
registration while the endpoint is unavailable.

### R5 single-host rehearsal

Before any live controller or business workload, prepare one approved,
empty mock v1 VM and its retained data disk in the isolated network.
Use the normal five Runner labels, including the exact numeric
`boxlite-host` ID. Require `boxlite-channel=mock` on each test VM. The VM name must match `ultra-next-PLAN-NNNN`. Record
both numeric disk IDs, boot first. This job neither creates nor deletes
VMs and never changes a stable pointer.

Dispatch `cp-deploy.yml` with component `runner`, environment `ultra`,
action `mock-smoke`, the mock v2 tag and its manifest digest. Provide
canonical release and request UUIDs. The options object includes
`bootstrap: true`, `instance_id`, `plan_id`, `zone`, `disk_ids` (two
strings), `previous_tag` and `previous_sha256`. A trusted operator must
first store a restricted `CP_STATE_ROOT/ultra/mock-smoke.json` approval
with the following fields.

* `request` is the entire dispatch object, including `options` as an object.
* `isolated_empty_host` is true only after checking that no workload,
  other policy or live controller can use the VM.
* `expires_at` is an explicit Unix timestamp within four hours.

The job checks the exact inventory, private network, service account and
both source images. A validation-only OS policy measures the v1 process
before the upgrade. The v2 and rollback policies check the running
executable via `/proc` and require compliance for the exact revision.
The job waits at least 300 seconds after first verifying v2 and confirms
policy removal before each transition. Review
`CP_STATE_ROOT/ultra/RELEASE_UUID/mock-smoke.json` and the request receipt.
For a lost response, use an approved resume to reconcile the recorded
assignment. Missing evidence blocks progress. Investigate unresolved
assignments before authorizing cleanup of the test host and data disk.
This rehearsal covers OS Config transport and process identity only.
The [full rollout](release/ROLLOUT.md) still requires registered hosts,
admission fencing, state reconciliation and pointer verification.
