# Control-plane checks

Run these commands from the repository root. The runtime REST test requires
the existing guest protocol compiler. The control-plane protocol uses Rust
derives and has no code generation step.

| Stage | Command | Evidence |
| --- | --- | --- |
| CI-1 | `make cp-fmt CP_FMT_ARGS=--check` then `make cp-build cp-lint cp-test` | Format, compile, Clippy and unit tests |
| CI-2 | `make cp-deps` | Eight independent library builds and tests, ClickHouse isolation, transitive dependencies and public REST isolation |
| CI-3 | `CP_BASE_SHA=$(git rev-parse HEAD) make cp-compat cp-peers` | Retained samples, contract tests and [mixed peer versions](peers/README.md) |
| CI-4 | `make cp-local-check` | Isolated local services and failure recovery |

Supply a full base commit ID for historical comparison. The check matches
versioned fixture paths across the move from `apps/control-plane/contracts`
to `src/apps/crates/contracts` and rejects any missing or changed samples.
On the first run without a prior release, `make cp-compat` tests the current fixture suite.
The existing API client drift workflow continues to check external schemas.

## Parallel checks

After `privacy` passes, GitHub Actions runs four jobs in parallel:

| Job | Checks |
| --- | --- |
| `workspace` | CI-1, CI-2, CI-3 fixtures, CI-4, release tests and scanned integration logs |
| `peers` | CI-3 rolling upgrades with separate historical and current builds |
| `pulumi` | All stacks against the offline monitor |
| `scaling` | Lease failover on kind and scaling policy with OR-Tools |

The required `check` job fails if any prerequisite fails, is cancelled or is skipped.
Measure elapsed time from workflow creation to `check` completion. Sum job durations
separately to measure runner use. The three Rust jobs report compiler cache statistics
and can build without a warm cache.

During CI-1, `make cp-local-pull` fetches missing images for CI-4. If the pull fails,
Compose retries missing images at startup. The [local suite](../local/README.md)
still starts and checks each service before running tests.

## Commit privacy

The `milion-boxes` checks accept ordinary Git email addresses for authors,
committers and co-authors. Published commits expose the addresses recorded
by Git. Choose your preferred address before committing.

CI and the [optional hooks](../deploy/README.md#read-only-mac-rehearsal)
check commit identities, messages and patches for private project IDs and
Google service accounts. Gitleaks scans messages, changes and build artifacts.

For pull requests, the event base must be reachable from the merge's first
parent. The scan covers every commit from that base through the checkout,
including temporary merges in stacked pull requests. Run `make cp-release-test`
to exercise these checks with local Git histories.

## Next-pool tests

Run the following targets from the repository root. Each target exits zero
only on success. A missing tool, failed assertion, timeout or failed cleanup
returns nonzero. No cloud credentials or shared database are needed.

| Target | Prerequisites | Scope and cleanup |
| --- | --- | --- |
| `make cp-scaler-ha-test` | Rust, Python 3.11+, local Docker, kind, kubectl | Two processes compete on a real Lease using a private kubeconfig. The test kills the leader and blocks the next database takeover until a lock is released. A temporary PostgreSQL 16 container and a loopback GCE service test handoff, receipt loss and fencing. The harness stops its proxy, container and cluster. Keep the log and sanitized requests in `target/cp-local/scaler-ha-*/`. |
| `make cp-scaler-policy-test` | Rust, Python 3.11 or 3.12 with `ortools==9.14.6206`, Docker Compose v2 | Exercises injected clocks, real GLOP and the [isolated local suite](../local/README.md) for Autoscaler, including PostgreSQL, Valkey and Envoy. It invokes `cp-local-down` on errors too. |
| `make cp-release-test` | Python 3.11+, local files and advisory file locks | Executes the six Pulumi programs against mock providers and tests manifest, database, configuration, service and Runner jobs using injected dependencies. Temporary directories are removed on exit. |

The local `make cp-ultra-test` target combines the release and policy tests
with the standalone [mock processes](../tests/mocks/) and `make cp-ultra-artifacts`.
The latter builds two mock Runner versions for the local CPU and verifies
each running executable against its package, including the return to v1.
Run this target separately from other builds of the debug mock Runner.
### Native verification without a private publisher

On pushes to `milion-boxes`, the hosted Linux workers use read-only checkout
access. The service check builds release binaries, exercises the Runner
archive and starts the API and Autoscaler containers without network access. The
runtime job rebuilds when its inputs change. Neither job needs GCP access.

Each hosted push compares Git tree entries with the latest successful branch
ancestor. Restore only matching service, runtime or cp-scaler inputs from
that run's admitted attempt after checking its artifact digest, inventory and
ELF files. Missing, expired or unverifiable evidence triggers a fresh build.
The job summary records source hashes. Every new upload has a self-contained
inventory for the current commit. The management bundle is always assembled
from the current checkout. Consumers still require all admission jobs.

For a protected native tag, a private build spec can pin `host_base` with
`tag` and `sha256` of a compatible package-v1 candidate. The builder verifies
its host inputs and uploads the new program without disk assembly. Changing
the host requires explicitly removing that pin and reviewing the new disk.
Workflow dispatch cannot supply a previous candidate for reserved tags.

| Command | Inputs and evidence |
| --- | --- |
| `make cp-native-disk-test` | Requires e2fsprogs on PATH. Formats a sparse 10 GiB ext4 file, checks its geometry, label and integrity, then verifies rejection of a truncated file. |
| `make cp-native-linux-test` | Linux x86_64 with Docker Buildx and protoc. Includes the disk test, real Runner package readback and startup guard, tamper rejection, an unprivileged API startup check with missing configuration and an isolated GLOP solve in the Autoscaler image. |
| `make cp-native-runtime` | Fresh Linux x86_64 checkout after `make setup:submodules setup:build` with the VMM kernel toolchain. Builds the shim, guest, two filesystem tools and kernel. Writes verified files and a commit-bound inventory to `target/cp-native-runtime`. Use a fresh target for each build. |

Keep trusted runtime pins separate from the files being checked. The
inventory records what the worker built. A private publisher still needs
independently approved inputs, a qualified system disk and deployment credentials.
These checks do not boot a VM or exercise OS Config.
The policy suite runs
the real scaler reader against their snapshots via Envoy and Valkey. The
`cp-scaler-ha-test` suite separately checks the 60-second and 10-minute
deletion windows using a disposable database. CI invokes the underlying
checks individually. The [ultra configuration](../deploy/jobs/mstage.ultra.example.json)
starts disabled in observe mode. Only an ultra mock bucket can opt in to
accelerated scale-in. Test decisions cannot authorize a real VM deletion.
The mock suite does not certify the production API, Runner, or OS Config.

Keep OR-Tools separate from the Pulumi SDK to avoid conflicting protobuf
versions. The policy target automatically uses the following local environment
when present. Otherwise it uses the Python interpreter on PATH.

```sh
python3.12 -m venv target/cp-tools/ortools
target/cp-tools/ortools/bin/python3 -m pip install ortools==9.14.6206
```

The solver runs in isolated mode. A missing solver fails the
policy test even when the fallback allocator passes.

After an abrupt process termination, identify the exact run name from the
test output. For HA use `docker stop "$RUN_NAME"` and
`kind delete cluster --name "$RUN_NAME" --kubeconfig "$RUN_KUBECONFIG"`
only for that generated `scaler-ha-*` run. For policy tests run
`make cp-local-down CP_RUN_DIR="$RUN_DIR"` with the matching
`target/cp-local/scaler-policy-*` directory. Never prune shared volumes.

On pull requests and pushes, the control-plane workflow runs checks only.
Candidate publication requires a manual trusted ref and an existing tag.
See the [release procedures](../deploy/README.md) and
[private infrastructure prerequisites](../infra/README.md).

## Native ultra tag builds

Only a new protected `ultra-vMAJOR.MINOR.PATCH` or
`ultra-vMAJOR.MINOR.PATCH-rc.N` tag selects the native build. This path
publishes a private candidate. Deployment stays manual through `cpctrl`.

### One-time GitHub setup

An organization administrator with repository admin access runs the following
with GitHub CLI and jq. Review the script at the tested commit before running it.
The operator keeps existing Write access. Create a dedicated, non-secret
team once. If the team exists, review its members, maintainers, child teams and
grants first. Do not add anyone to a team with unrelated privileges.

```bash
gh api --method POST orgs/boxlite-ai/teams -f name=ultra-publishers -f privacy=closed --silent
```

Use Bash and the operator's GitHub login. Confirm organization membership
and existing push access before adding a new member. Skip the membership
write for an existing team member or maintainer.

```bash
set -euo pipefail
read -r -p 'Existing organization member login: ' login
[[ "$login" =~ ^[A-Za-z0-9-]+$ ]]
gh api "orgs/boxlite-ai/members/$login" --silent
gh api "repos/boxlite-ai/boxlite/collaborators/$login/permission" |
  jq -e '.permission == "write" or .permission == "admin"' >/dev/null
team=orgs/boxlite-ai/teams/ultra-publishers
members=$(gh api "$team/members" --paginate --slurp)
if ! jq -e --arg who "$login" 'any(.[][]; (.login|ascii_downcase) == ($who|ascii_downcase))' <<<"$members"; then
  gh api --method PUT "$team/memberships/$login" -f role=member | jq -e '.state == "active"'
fi
bash src/apps/ci/ultra_tag_admin.sh plan
```

Review the complete team list and four proposed requests. Run the following
only for the initial setup. The script stops on existing tag rules, version
tags or a pre-existing environment. If a request fails after a write, inspect
the existing objects and reconcile them before continuing.

```bash
bash src/apps/ci/ultra_tag_admin.sh apply
gh api repos/boxlite-ai/boxlite/rulesets --jq '.[] | select(.target=="tag") | [.name,.enforcement]'
gh api repos/boxlite-ai/boxlite/environments/cp-build/deployment-branch-policies --jq '.branch_policies[] | [.type,.name]'
```

Verify that only the team can create `ultra-v*` tags. A separate ruleset
blocks everyone from moving or deleting them. The new `cp-build` environment
allows only this tag pattern. Existing branch builds of other channels
must use their own approved environment policy.

### Private builder prerequisites

Use an isolated, ephemeral Linux x64 runner with the
[build tools](../deploy/README.md#candidate) and label `cp-build`.
Restrict access to this repository and the reviewed reusable
`.github/workflows/cp-build.yml` at the approved ref. Never expose the
private runner to arbitrary workflows or fork code. If the runner group
cannot enforce this isolation, keep the builder offline.

Limit Google Workload Identity Federation to the numeric repository and
owner IDs, the push event, the protected release tag, the `cp-build`
environment and both the caller `cp-ultra-tag.yml` and reusable
`cp-build.yml` workflow refs for the same tag. Use a dedicated build
identity with only the required private artifact permissions. Keep deployment
roles and user keys off the builder. See the
[private input requirements](../deploy/management/README.md#native-release-on-the-management-vm).
After validating the trust policy, enter the seven values interactively.
The build spec, base disk and runtime directory are paths on the private
runner. Never commit their contents or paths.

```bash
for key in CP_ULTRA_PROJECT CP_ULTRA_BUILDER CP_ULTRA_WIF CP_ULTRA_BUILD_SPEC \
           CP_ULTRA_RELEASE_BUCKET CP_BASE_RAW CP_NATIVE_RUNTIME_DIR; do
  gh secret set "$key" --repo boxlite-ai/boxlite --env cp-build || break
done
gh secret list --repo boxlite-ai/boxlite --env cp-build
```

### Publishing after approval

Wait for the exact tip of `milion-boxes` to pass the branch push jobs
`check`, `native-services`, `native-runtime` and `management`. Push one
lightweight tag pointing to that verified SHA. Example for an authorized
publisher with an unused version and reviewed SHA in shell variables:

```bash
git push origin "${verified_sha:?}:refs/tags/${version:?}"
```

Both the hosted job and the private builder check the checkout, tag, branch
tip and CI evidence. A new tag builds all native components. The builder
creates an immutable claim before publishing images. A failed or ambiguous
build requires reconciling the claim and existing artifacts before choosing
a fresh version. Never move the tag, delete the claim or rerun a publish job.

## Native Runtime

On Linux x86_64 with read and write access to `/dev/kvm`, follow the
[Native VMM setup](../../../src/vmm/README.md), prepare the kernel with
`make vmm:boot`, unset `BOXLITE_DEPS_STUB` and run `make cp-kvm`.
The native M2 harness runs `exec_options::test_working_dir`, which creates
and starts a Box, executes `pwd` under `/tmp`, verifies its output and
stops the Box. Inspect `target/vmm-matrix/` for the selected test and
runtime artifacts. This checks the real Runtime separately from simulated
Runner protocol tests.

Use [Runner on Linux KVM](../runner/README.md#runner-on-linux-kvm) to
exercise dispatch through the native shim. `make cp-runner-kvm` checks
guest command execution and disk persistence across Stop and Start.
