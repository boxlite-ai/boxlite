## TL;DR

Use this index to find CI checks, artifact publication and deployment workflows, with infrastructure procedures linked to their runbook.

# CI/CD workflows

Every GitHub Actions workflow in the repository: the pull-request checks, the SDK build and
publish chain, the cloud deploy path, the local and cloud end-to-end suites, and the box images.

Shared step bundles live one directory over, in [`.github/actions/`](../actions) — GitHub does not
support subdirectories under `.github/workflows/`, so composite actions are where reuse goes.

## Runner placement

When BoxLite CI is paused, a repository maintainer can switch every
`boxlite` and `boxlite-*` job to GitHub-hosted Ubuntu.
Set the repository Actions variable before starting a new run.

```sh
gh variable set BOXLITE_CI_DISABLE --repo boxlite-ai/boxlite --body true
```

Check that the new Linux x64 Clippy job requests `ubuntu-latest` and starts on a GitHub-hosted runner.
ARM64, macOS, the GCP E2E pool and recovery jobs keep their usual runners.
Hosted Ubuntu can have less disk space than the larger BoxLite workers.

Jobs switched from BoxLite use `ubuntu-latest` except for the infrastructure checks.
Those use `ubuntu-24.04` because its GNU `mktemp` accepts the non-UTF-8 paths in the firmware cache tests.
Before upgrading that image, run `make test:unit:scripts` on the candidate image.

On GitHub-hosted Ubuntu, Dashboard Tests sets `LHCI_CHROME_PATH=/usr/bin/google-chrome` for Lighthouse.
Chrome Stable can use the [Ubuntu AppArmor profile](https://chromium.googlesource.com/chromium/src/+/main/docs/security/apparmor-userns-restrictions.md) for sandboxing without a separate setuid helper.
Browser journeys use Playwright's Chromium on both runners. Lighthouse also uses that browser on BoxLite workers.

Only the string `true` (case-insensitive) enables the switch for new runs of workflows that read this variable.
Set it to `false` or delete it to restore the defaults below.
Already queued jobs keep their original labels.

### Default runners

Eligible Ubuntu x64 jobs use ephemeral workers through the
[BoxLite CI connection](../../apps/github-ci-runner/README.md).
The connection needs permission to register workers and quota for the requested
[resources](../../apps/libs/ci-listener/README.md#resource-labels).

| Runner label | Jobs |
| --- | --- |
| `boxlite` | Lightweight lint and setup, Python and Node SDK unit tests, Actions and Python CodeQL, plugin package validation, Go SDK release configuration, product release PR classification, tagging and dispatch, status and runtime distribution staging |
| `boxlite-2vcpu-4gbmem-30gbdisk` | C/C++ CodeQL and Secret Server PostgreSQL integration |
| `boxlite-2vcpu-8gbmem-30gbdisk` | Dashboard tests and API client drift |
| `boxlite-4vcpu-8gbmem-30gbdisk` | Go CodeQL autobuild, the ComputeSDK startup benchmark and the blbench stage load round |
| `boxlite-4vcpu-16gbmem-30gbdisk` | Go SDK release checks, Node SDK release tests and Node release packaging |
| `boxlite-4vcpu-16gbmem-64gbdisk` | JavaScript/TypeScript and Rust CodeQL, Clippy, the shared Linux x64 debug runtime build, REST volume lifecycle E2E, Nix CLI build and boot, Linux x64 C SDK, Node addon, Python wheel and runtime/CLI builds, standalone guest artifacts and the non-publishing multiarch Box image build |
| GitHub-hosted Ubuntu | CodeRabbit admission, API tests, CI Listener tests, Go SDK coverage, Rust coverage, selected-ref C SDK builds, protected publishing and runner recovery |

In `mbuild-release`, release planning, E2E waiver reviews and failure reporting use `boxlite`. The two draft transfer jobs each use `boxlite-2vcpu-4gbmem-30gbdisk`.
Runtime, wheel and Node builds and Runtime packaging load the shared platform matrix on `boxlite`, including scheduled Runtime builds.
C SDK and Runner ref lookups use BoxLite when the release workflow on `main` calls them.
After `resolve` reads the inventory, `reuse` stages Linux x64 and Runner while `reuse-other` stages Linux arm64 and macOS. The ordinary GHCR matrix starts directly from `resolve`. Only missing component platforms enter the native build matrices.

Each Node build packs its platform archive. The Node packaging job collects those archives, and `mbuild-release` attaches the verified release files on GitHub-hosted Ubuntu.

Runtime, wheel and Node jobs load the BoxLite worker setup from the workflow commit before checking out the requested SDK or runtime source.

The C SDK workflow installs the BoxLite worker toolchain before source checkout.
A full `mbuild-release` builds its pinned Linux x64 C SDK on `boxlite-4vcpu-16gbmem-64gbdisk`. Standalone builds pinned to a commit and x64-only Runner recovery use GitHub-hosted Ubuntu.
Linux ARM64 and macOS matrix jobs use their native platforms. Building an ARM64
container image with Buildx exercises a different path from native ARM64 SDK tests.

GitHub starts PostgreSQL and Redis services before checkout. The runner must
provide a working Docker daemon at registration time. Dashboard tests and
API client drift install Node 22 before enabling Corepack for the Yarn cache.
API client drift uses 8 GiB for Yarn linking with public PR validation and limits cold installs to four concurrent downloads.
Dashboard allows eight concurrent downloads on its 8 GiB worker.
[Docker startup contract](../../apps/libs/ci-listener/README.md#docker-startup).

Rust coverage exercises unprivileged user namespaces on hosted Ubuntu.
The Nix and REST jobs enable unprivileged user namespaces on GitHub-hosted Ubuntu.
Both runner types verify namespace access before booting an Alpine box or starting the REST server.

The BoxLite guest can run the SSH suite under its default namespace policy.
AppArmor enforcement requires a guest kernel with the AppArmor interface.

The local E2E workflow uses its GCP runner pool for persistent caches and VM
lifecycle. Deployment recovery uses GitHub-hosted runners. npm publishing uses
GitHub-hosted capacity for its
[provenance requirement](https://docs.npmjs.com/generating-provenance-statements/).

## How they fit together

```text
PULL REQUEST / PUSH                     lint · test · codeql · api-client-drift
                                        e2e-local · build-box-images
RELEASE VERSION PULL REQUEST            release-dependency-audit (title-selected)

BUILD + CACHE (weekly)                  build-runtime

PRODUCT RELEASE (version PR merged)     start-product-release → tag merged commit → create draft → notify #release → dispatch mbuild-release
                                        mbuild-release → verify version → notify #release with run link
                                        ├─ build-runtime · build-wheels · build-node · build-c
                                        │                                              ├─ build-go
                                        │                                              └─ build-runner-binary
                                        └─ publish images to GHCR
                                        Each finished release component ──▶ its draft attachments
                                        All draft attachments + GHCR pins ──▶ release-candidate.json
                                        GHCR pins + Linux x64 runtime, wheels, Node, C ──▶ approved dev apply → dev E2E pass or approved waiver
                                                                                    ├─▶ prod approval + deployment
                                                  all platforms + complete distribution + Go tests ─┴─▶ certify accepted files
                                                       ──▶ PyPI and npm ──▶ publish GitHub Release
                                                                              ├─▶ crates.io
                                                                              └─▶ verify public C SDK downloads → Go tag

PUBLISH API (dispatch from main)         mbuild-release → publish service images to GHCR → dev approval
                                        → mdeploy-all checks production Runner and clients → deploy pair to dev → cloud E2E pass or approved waiver
                                        → prod approval → recheck production Runner → deploy API to prod

SINGLE COMPONENT (dispatch from main)   mbuild-release ──▶ component build + tests ──▶ component publication
                                        repair ──▶ Release files (recover missing files from manifest) ──▶ package registry or Go module tag
                                        build-only ──▶ artifacts from the selected source

BOX IMAGES                              apps/box-images/v* tag ──▶ release-box-images

LEGACY AWS (manual dispatch)            deploy-infra ─┬─▶ build-apps-api-image
                                                      ├─▶ build-c ──▶ build-runner-binary
                                                      └─▶ e2e-cloud
                                        deploy-release   (no builds; consumes published artifacts)
DEPLOY (manual dispatch)                mdeploy-all ─┬─▶ SHA/PR: build selected artifacts ─▶ deployment approval ─▶ prepare mstage ─▶ preview/apply
                                                     └─▶ stable tag: approval ─▶ prepare mstage ─▶ import release digests ─▶ preview/apply

CONFIG                                  ci-config action ◀── lint, test, config workflow
                                        config workflow ◀── build workflows
```

## Workflows

**Callable** marks a workflow used by another workflow. The Triggers column lists each independent entry point.

| Workflow | Triggers | Callable | Purpose |
| --- | --- | --- | --- |
| `config.yml` | `workflow_call` | call-only | Loads `.github/ci-config.json` before build matrices expand |
| `lint.yml` | push, PR, merge_group | — | Format and lint per language and for the `apps/` workspace, plus the installer smoke test. `Lint (conclusion)` is the required check |
| `test.yml` | push, PR, merge_group, weekly, dispatch | — | Drafts report deferred tests. Ready PRs run path-selected SDK tests, combined Rust/CLI coverage, and the standalone benchmark crate's units. Compact routine matrices and full weekly/manual matrices. Codecov requires 90% patch coverage |
| `release-dependency-audit.yml` | PR, merge_group | — | Audits production application dependencies on release version PRs selected by title. Merge groups skip the job |
| [`coderabbit.yml`](coderabbit.yml) | PR (target), merge_group | — | Reads the CodeRabbit App result for ready PR heads using the workflow on main. Merge groups skip the job |
| `codeql.yml` | push, PR, dispatch, weekly | — | CodeQL advanced setup, so fork PRs are scanned |
| `api-client-drift.yml` | PR | — | Regenerates the product API clients with Ubuntu's Java 21 package and checks their committed output. For hosted Apps it installs `rustfmt` to compare the generated Rust CLI bindings, then tests the public methods, paths, permissions and response schemas against the mounted API. |
| `author-review.yml` | PR (target), issue_comment, merge_group | — | Converts unacknowledged PRs to draft, posts author instructions, and publishes `Author reviewed the PR` on the current head. Merge queues carry forward the required PR admission check |
| `build-runtime.yml` | weekly, `workflow_call` | yes | Builds per-platform runtime and CLI archives. |
| `package-runtime.yml` | `workflow_call` | yes | Renders the tagged installer, runs its tagged smoke test, verifies the generated checksums, and stages the runtime distribution. |
| `build-c.yml` | `workflow_call` | yes | Stages the platform C SDK archives, including the static library used by Go and Runner. |
| `build-go.yml` | `workflow_call` | yes | Tests the Go SDK against the matching C archive from this run. |
| `build-node.yml` | `workflow_call` | yes | Builds and tests the Node.js addon and stages packed npm distributions. |
| `build-wheels.yml` | `workflow_call` | yes | Builds and tests Python wheels with cibuildwheel and stages them as Actions Artifacts. |
| `build-runner-binary.yml` | `workflow_call` | yes | Links the Linux amd64 Runner against the selected C library and stages the archive and checksum. |
| `build-apps-api-image.yml` | dispatch, `workflow_call` | yes | The `apps/api` image: build a commit, build a release, or promote one between stages. Retained legacy AWS path |
| `deploy-infra.yml` | dispatch | — | Builds and deploys one commit to a stage. Retained legacy AWS path |
| `deploy-release.yml` | dispatch | — | Deploys already-published artifacts for one `X.Y.Z`. Compiles nothing. Retained legacy AWS path |
| `e2e-cloud.yml` | dispatch, `workflow_call` | yes | End-to-end against a deployed stage: main suite, identity and isolated catalog lanes on `dev`/`stage`, `-m smoke` on `prod`. Run by `deploy-infra` after it applies, or dispatched with a `stage` |
| [`perf-cloud.yml`](perf-cloud.yml) | dispatch | — | [ComputeSDK's 100-box startup test](../../apps/e2e/README.md#computesdk-startup-benchmark) against `dev`, `stage` or `prod`. Queues with cloud E2E for the same stage. Logs and results are public |
| [`perf-blbench.yml`](perf-blbench.yml) | stage TTI run, dispatch | — | [blbench's stage load round](../../benchmark/blbench/README.md#deployed-stage-round-perf-blbenchyml) on the same fixed 4 vCPU worker, stage key and queue as the TTI benchmark; chains immediately after a successful stage TTI run |
| [`auth0-branding.yml`](auth0-branding.yml) | main branding changes, dispatch, published main release | — | [Compares production Auth0 with main](../../apps/infra/docs/identity-and-mail.md#independent-branding-updates). Only changes need a dev browser preview and production approval. |
| [`dashboard-production.yml`](dashboard-production.yml) | Production API deployment, daily, dispatch | yes | [Checks Console sign-in and reports live mobile and desktop measurements](#production-dashboard-checks). |
| `mdeploy-all.yml` | dispatch, `workflow_call` | yes | Dev/stage accept SHA/PR and custom workflow branches. All stages import stable releases by digest. Prod requires main. |
| `mbuild.yml` | `workflow_call` | call-only | Reusable wrapper for the shared stage-image action; mdeploy-all invokes it in its image preparation leg |
| `start-product-release.yml` | merged PR to main | — | Tags the verified merge commit, creates the GitHub draft, notifies #release and dispatches publication. |
| `mbuild-release.yml` | dispatch | — | Owns full release and component publication. [`publish-api`](../../apps/infra/docs/release.md#publish-api) tests service images against the production Runner release before a scoped production deployment. |
| `e2e-local.yml` | push, `pull_request_target`, dispatch | — | VM-based tests on a self-hosted GCP VM runner. Needs `/dev/kvm`; PRs need the `e2e-local` label |
| `build-box-images.yml` | PR, push, dispatch | — | Builds changed flavors for both arches; shared inputs and manual runs build every flavor |
| `release-box-images.yml` | `apps/box-images/v*` tag, dispatch | — | Publishes the curated box image flavors to GHCR |

Longer treatments live with their subject rather than here: [E2E local
runbook](../../docs/contributing/development/e2e-local.md), [deployment](../../apps/infra/docs/deployment.md).

A merged version PR starts publication automatically. For manual recovery, verify the existing tag and check the [release runbook](../../apps/infra/docs/release.md#release-runbook) before dispatching from `main`.

```sh
gh workflow run mbuild-release.yml --ref main -f tag="$TAG"
```

The parent uploads each completed component to the draft and writes the verified manifest once every component is present. **Verify dev E2E acceptance** requires passing tests or an [explicit waiver for that failure](../../apps/infra/docs/release.md#review-a-failed-dev-e2e) before attachment and prod approval. After attachment verification and successful PyPI and npm publication, the parent makes the Release public. For emergency publication from the GitHub UI, follow the [manual draft publication procedure](../../apps/infra/docs/release.md#resume-from-a-complete-draft).

Both full releases and standalone Go publication verify anonymous downloads of the versioned C SDK archives before pushing the Go module tag.

The prod Environment requires reviewers. The optional prod Slack message includes the dev E2E result and the approval link. See the [release runbook](../../apps/infra/docs/release.md) for package publisher setup and retry behavior.

Deployment applies can also notify #dev_deployment for dev or #release for prod before each approval batch. Each button opens the corresponding GitHub run.

A stable tag uses one target Environment approval. For a commit or PR, approve the requested artifact builds first, then review the deployment after those builds succeed. Only the deployment approval lets the callback apply the requested mstage configuration.

When both build legs need review, wait until both appear in the shared Environment before approving them together.

Cloud E2E accepts an optional release-client `tag`; see the
[suite guide](../../apps/e2e/README.md) for downloaded clients and remaining dev driver builds.
Cloud dev E2E also requires the three-profile [identity configuration](../../apps/e2e/README.md#the-cloud-legs-ci).
Its separate identity step verifies cross-organization isolation and same-organization
read-only access; missing or mis-scoped credentials fail setup. The catalog lane uses
p2's independent image quota and requires image read/delete scopes on its key.
Prod keeps its single-key smoke suite.
The p1 dev suite reads `BOXLITE_E2E_DOMAIN` from repository Actions Variables
for [subdomain acceptance](../../apps/e2e/README.md#subdomain-acceptance).

## Routine checks

Lint reports its required conclusion on PRs and merge groups. Test reports its
required conclusion on ready PRs and merge groups. A newer PR commit cancels
superseded lint, test and client-drift runs. Release and deployment jobs keep
their existing sequencing.

Joining a [native GitHub stack](https://docs.github.com/en/pull-requests/tutorials/roll-out-stacked-prs#5-update-your-programmatic-tooling)
emits `pull_request.stacked`, which starts Test with the existing suite and draft filters.
GitHub evaluates native stack PRs against the stack's trunk, so `branches: [main]`
covers upper layers when the trunk is `main`; every layer needs `Test (conclusion)`.
Adding the trigger does not retroactively start missing runs for PRs already in a stack.

On ready PRs that change the runner, the Linux x64 Go job enables KVM and
requires the runner SIGTERM test to execute during hardware qualification.
Other hosts run the process test when they can initialize a native runtime.

Changing only `sdks/python/pyproject.toml` selects the infrastructure checks
for Linux wheel packaging on ready PRs.

Draft PRs skip every Test job, including planning and coverage uploads. GitHub
can display the skipped conclusion's raw name expression in Checks. The ready
run reports the required `Test (conclusion)` under its exact name.

Lint and Format (including Go formatting), CodeQL, and managed Code Quality
still run their own checks on drafts.

API client drift and plugin package validation defer PR jobs until Ready and
run when the changes match their respective path filters.

Workflow and infrastructure changes on ready PRs
run `make coverage:infra` in a separate, path-filtered job whose failures block
`Test (conclusion)`. It preserves tooling typechecks and all infrastructure suites, collects
TypeScript source coverage with c8, and uploads `target/coverage/infra/lcov.info` using OIDC
under the `infra` flag. These changes cannot select the empty-upload path.
The `nix` job builds the CLI in the flake dev shell, with the runner's
environment and Rust homes dropped, and boots `alpine:latest`. It restores the
shared `vmm-kernel-*` cache read-only (building it on the host on a miss) and
forwards `SKIP_VMM_KERNEL_BUILD=1` into the dev shell so the CLI reuses
`target/vmm/boot/x86_64/vmlinux` without recompiling Linux. It runs when the
flake or an input of `make cli` changes (Make recipes, build scripts,
`src/deps/`, `build.rs`, Cargo manifests, the toolchain), or on manual
dispatch; not weekly, because `flake.lock` pins its inputs. It is not yet in
`Test (conclusion)`, so its failures show on the PR without blocking merge; it
becomes required once it has proven stable. It compiles through sccache but
does not cache `/nix/store`. Ubuntu still has `/usr/lib`, so it misses
regressions that break only on NixOS.
Marking a PR **Ready for review** triggers all path-selected Test suites without
requiring another commit. Returning it to draft manually cancels an in-progress
PR Test run and reports deferred tests. The author-review bot uses `GITHUB_TOKEN`;
[GitHub suppresses that token's draft-conversion event](https://docs.github.com/en/actions/how-tos/write-workflows/choose-when-workflows-run/trigger-a-workflow#triggering-a-workflow-from-a-workflow),
so automatic conversion cannot cancel an already-running matrix. Main pushes,
selected merge groups, weekly runs and manual dispatches retain SDK testing.

On ready PRs and main pushes, Python runs all four supported versions on Linux x64 and the latest on macOS and Linux ARM
(six jobs); Node runs all three versions on Linux x64 and the latest on the other platforms
(five jobs). Weekly and manually dispatched tests exercise every platform/version combination
and bypass change filters. Combined Rust and CLI coverage includes non-VM integration tests and Linux guest tests. Linux CI also runs the volume REST lifecycle
against a real `boxlite serve` process. Codecov requires 90% coverage of changed lines
and reports total coverage.

### CodeRabbit admission

**Keep the direct `CodeRabbit` requirement from App `347564` in the [main ruleset](https://github.com/boxlite-ai/boxlite/rules/11274315).**
The `CodeRabbit (PR)` job is informational. The queue can still wait for the App.

GitHub [shares required checks between PRs and merge groups](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/configuring-pull-request-merges/managing-a-merge-queue#configuring-continuous-integration-ci-workflows-for-merge-queues).
The [CodeRabbit App](https://docs.coderabbit.ai/pr-reviews/status-check#github) reviews the PR head.
Its separate queue report can be missing even after the PR check passes.

```text
Protected main ── coderabbit.yml ───┐
Ready PR ─── pull_request_target ───┴──▶ CodeRabbit (PR) ──▶ read App result for PR head SHA
Draft PR or merge group ───────────────▶ CodeRabbit (PR) ──▶ skipped without a runner or lookup
```

[`pull_request_target`](https://docs.github.com/en/actions/reference/security/securely-using-pull_request_target)
loads the workflow from the default branch. The pinned script uses only `checks: read`
and never checks out PR code. It queries `pull_request.head.sha` because the event's
`github.sha` and `github.ref` describe the default branch.

The job reads the latest `CodeRabbit` run from App `347564` every 30 seconds, up to
41 reads with a 22-minute job timeout. Only completed `success`, `neutral` and `skipped`
conclusions pass. An API error, ambiguous result, failed review or timeout fails the job.

GitHub groups runs by workflow, event and PR number. Only the first attempt of a
new PR event requests cancellation of the active wait. Cancellation is asynchronous.

```text
PR 42 event      GitHub Actions               Wait A      Wait B      Draft job
Push A       ──▶ start A                      polling
Push B       ──▶ cancel A and schedule B      stopping    polling
Rerun A      ──▶ queue A behind B             pending     polling
Manual draft ──▶ cancel B and evaluate job    stopped     stopping    skipped
```

A rerun can [replace a pending run](https://docs.github.com/en/actions/how-tos/write-workflows/choose-when-workflows-run/control-workflow-concurrency)
in the same group. Rerun only the current PR head.
Automatic draft conversion by the author-review bot can suppress the event.
Other PRs and merge groups have separate groups. The job cannot cancel the App's review.

Each run records the result it observed. If CodeRabbit finishes after a timeout or you
request another review on the same SHA, rerun `CodeRabbit (PR)` after the review completes.

**Before considering any rule change**, verify ready PRs, forks, stack entry, cancellation
and the named merge-group skip after the workflow lands on main.
Check that rerunning an older workflow leaves the current wait running. During a
same-SHA review, verify that the API returns the active run over a previous success.
[Required status checks](https://docs.github.com/en/rest/repos/rules#update-a-repository-ruleset)
identify a name and App. Multiple workflows can publish that name through GitHub Actions.

Keep the direct rule unless GitHub can enforce the trusted workflow source.
Missing or failing CodeRabbit results must still block entry even if another job with
the same name succeeds.

### macOS tests on pull requests

A macOS test job that runs gates every PR. On an ordinary PR, a macOS job that no runner picks up does not.

| Run | macOS test jobs | Wait for a macOS runner |
| --- | --- | --- |
| Ordinary ready PR | `Rust`, `Go`, `Python` and `Node.js Tests (…, optional)` | Up to the grace period |
| Release PR, its own runs and its queue entry | The regular jobs | Until they finish |
| Main push, weekly and manual runs | The regular jobs | Until they finish |

The `changes` job reads the PR title with the [release classifier](../actions/is-release-pr/action.yml) and sets `macos-optional` for an ordinary PR.
The optional jobs run the same steps as the regular macOS jobs and stay out of the `needs` of `Test (conclusion)`.
Rust and Go skip their regular macOS job; Python and Node drop the macOS rows from their regular matrix.

After its `needs` finish, `Test (conclusion)` reads the optional jobs of the run and decides per job:

| Optional job state | Effect on `Test (conclusion)` |
| --- | --- |
| Succeeded | Passes |
| Failed, timed out, or cancelled after it started | Fails |
| Running | Waits for the result |
| Still queued after the grace period, or cancelled before it started | Passes with a warning |

- The grace period is 10 minutes after the other test jobs finish, unless the variable below changes it.
- A failed `Go Tests (darwin-arm64, optional)` fails `Test (conclusion)`; one still queued 10 minutes later leaves it green.
- A job that starts after the conclusion reported can still fail on the PR without blocking it. The next main push or release PR is then the gate.

Reruns keep an earlier failure:

- The step reads every attempt of the run. If a job failed and its rerun finds no runner, the failure stands.
- A passing rerun clears the failure, and the newest result that ran always decides.
- Rerunning only an optional macOS job does not rerun `Test (conclusion)`. Use **Re-run failed jobs**, or rerun the conclusion as well.

A title edit alone does not rerun Test. A PR retitled as a release keeps its last classification until its next push.
The merge queue classifies the entry again and requires macOS for a release.
macOS Clippy in Lint stays required on every PR.

Two repository variables tune this; both apply to runs that start after the change:

```bash
# Wait for macOS runners without a limit, as before the optional jobs.
gh variable set BOXLITE_CI_MACOS_REQUIRED --repo boxlite-ai/boxlite --body true
# Change the grace period, in minutes. A value that is not a number fails the step.
gh variable set BOXLITE_CI_MACOS_RUNNER_WAIT_MINUTES --repo boxlite-ai/boxlite --body 20
```

### CI sampling in the merge queue

All PRs enter the merge queue. Test and Lint share a [queue CI planner](../actions/plan-merge-queue-ci/action.yml).
It uses the [release classifier](../actions/is-release-pr/action.yml) to read the title of the PR identified
by the `gh-readonly-queue/<base>/pr-<number>-<sha>` ref.

A stable hash of the repository and PR number selects about one in ten ordinary PRs, with the same decision across requeues.

Unselected entries skip the test suites and lint jobs, report both required conclusions, and skip Codecov uploads.
Release entries always run queue CI. PR and post-merge CI use their regular job selection.

A sampled ordinary entry uses the `linux` platform selection for Rust, Python and Node and skips the Go macOS job.
Linux x64 and ARM64 follow the usual path filters.

Rust has separate Linux and macOS jobs that share the same test steps. A release entry always runs the macOS job, even when the Rust path filter skips Linux. Python, Node and Go also run on macOS when their paths select them.
`Test (conclusion)` requires success from the selected release suites. An unreadable PR title or unexpected skip blocks the entry.
If release PR A enters the queue before ordinary PR B, only A requests macOS, even when B's test commit includes both changes.

The Linux Rust jobs enable unprivileged user namespaces on their disposable runners
so SSH guest tests can create private user/mount namespaces. This temporarily disables
Ubuntu's AppArmor user-namespace restriction, as Nix and REST do on GitHub-hosted Ubuntu.
Namespace setup failures remain test errors.

Locally, `make coverage:bindings:external` runs `make test:unit:scripts` before collecting
native SDK profiles. In CI the infra job owns those script tests whenever the scripts or native coverage are selected.
A relative `CARGO_TARGET_DIR` is resolved from the repository
root once, so Python and Node builds share the report's object directory.

Linux x64 also runs the native KVM hardware tests and adds their profiles before
the Rust coverage upload. Missing `/dev/kvm` access fails this qualification.
It also installs `bubblewrap`, enables systemd user cgroup delegation on the
disposable runner, and runs `make coverage:jailer:cgroup` so the ignored
delegated-cgroup no-fork spawn tests contribute to the same coverage report.
When a change matches the `vmm` filter (the VMM and hypervisor crates, the kernel
build and its Make recipes), and on the weekly and manual runs, the job also runs
the VMM's real-kernel boot tests with `make coverage:vmm:boot`. It restores the
pinned `vmlinux` from the Actions cache, keyed on the kernel pins and build
script, or builds it with `make vmm:boot:host` on a miss.
The boot coverage target also builds the static production guest mount test
init with `make vmm:guest-mount-init` and exports `VMM_GUEST_MOUNT_INIT` to
the tests. This keeps the guest mount test in the boot coverage suite rather
than skipping it. The selected Linux x64 job installs the musl Rust target,
musl compiler and gperf, and uses the musl compiler for Rust linking and C
dependencies. The boot step's five-minute budget includes the release build
of this init; its guest execution remains bounded by the test watchdog.

`Dashboard Tests` runs the dashboard's vitest suite on one Linux runner and
uploads v8 coverage under the `dashboard` flag. `@nx/vite` infers the project's
`test` target from the `test` block in `apps/dashboard/vite.config.mts`; without
that block the target does not exist, nothing runs the suite, and a
dashboard-only change reaches Codecov with no report — which the patch status
rejects as a missing report rather than as low coverage. Specs choose their own
environment with a `// @vitest-environment jsdom` pragma.

Those unit tests skip PostCSS. The job's later build steps still load it, so a
broken Tailwind or PostCSS config fails there instead.

`API Tests` exercises the public organization secret list against the Go Secret
Server and a fresh PostgreSQL database. The job checks Jest's results for both
the five-field metadata test and the 101-record pagination test. To run the same
checks locally, set `SECRET_TEST_DATABASE_URL` to a fresh database and run
`make test:apps:secret-server:secret-list-api`.

`API Tests` runs `make typecheck:apps:api` before the API suite. Jest compiles each
API file alone without checking types, so this step is what fails CI on a type error
in a spec. See [API test compilation](../../apps/api/README.md#test-compilation).

`CI Listener Tests` runs the shared CI Listener and standalone host suites beside
`API Tests`. It has its own disposable PostgreSQL service, configured through the
same `DB_*` settings. The API path filter selects both jobs, so changes to either CI
project run them on ready PRs.

The job uploads its LCOV reports under the same `api` flag. Local checks use
`make coverage:ci-listener` and `make coverage:github-ci-runner`. Leaving `DB_HOST`
unset skips the PostgreSQL contracts locally, so that run cannot certify hosted
persistence or rollback behavior.

On a ready PR or a selected merge group with no coverage suites, the
`Codecov (no coverage changes)` job runs a validated `empty-upload`. Codecov
checks the changed files before publishing a passing or failing status; the
workflow never forces a pass. Failed file detection cannot select this path,
and upload errors fail `Test (conclusion)`. Source changes still need reports
and 90% patch coverage; missing reports fail the patch status.

Plugin resources, `scripts/plugins`, `tests/plugins`, and their Make/CI inputs select
the `Plugin package coverage` job on ready PRs. It measures
package tests and real check/dist commands through `make plugin:boxlite:coverage`,
saves the Cobertura XML as the `plugin-coverage` artifact, and uploads it with OIDC
under the `plugins` carryforward flag. Selected plugin source cannot take the
empty-upload path; package or upload failures block `Test (conclusion)`.

The package validator requires onboarding to name a distributed, frontmatter-validated
`skills/<name>/SKILL.md` inventory. Excluded caches and shipped reference files cannot
serve as onboarding skills, even when both manifests name the same existing file or alias.
Each onboarding regression restores original manifest bytes and removes its invalid resource
before the next case, so leftover invalid state cannot mask a later failure.

`Test (conclusion)` is the required test check on `main`. Draft PRs and unsampled
queue entries publish no coverage upload for that run, so the queue cannot
require a separate `codecov/patch` status for every entry.

### Dashboard browser checks

When selected, `Dashboard Tests` runs two browser checks on the same worker after coverage.
Either check can block `Test (conclusion)`.

```text
Dashboard Tests
  |-- Unit tests --> Codecov
  |-- Mock preview (15 min) --> Playwright + axe and Lighthouse
  |                             +-- dashboard-quality artifact (7 days)
  +-- Production build (10 min) --> error page --> Console --> intercepted sign-in
```

The production check runs after a passing or failing mock preview. It skips cancelled runs and skipped previews.

Chromium follows **Return to BoxLite** and verifies the sign-in client ID and return address against a test identity provider.
The check also rejects a production bundle containing `mockServiceWorker.js`.

Playwright checks both themes across the Boxes list, cards and details. It exercises status filters, search, audit events and terminal sizing.

Mobile axe checks cover resource lists, Audit, Applet details, billing, membership and account controls.
The sidebar check exercises short windows, reloads, drawer accessibility and resizing across the 1024px breakpoint.
It checks for a single API Keys link and a single Billing link with the owner's remaining amount on the same row.

Playwright pauses the desktop transition halfway through and checks the heading, toggle and Image column positions.
Closing links leave the tab order immediately. The reduced-motion check expects an instant layout change.

Each device gets five fresh Lighthouse navigations to the populated Boxes page.
Every report must match the route and device, include the rendered worker Box marker and supply all five metrics.
Lighthouse CI checks each metric's median separately per device.

| Metric | Pass | Failure |
| --- | --- | --- |
| Accessibility | 100 | Block |
| Largest Contentful Paint | ≤ 4 seconds | Block |
| Cumulative Layout Shift | ≤ 0.1 | Block |
| Transferred bytes | ≤ 800 KiB | Block |
| Performance | ≥ 90 | Warn |

The optimized mock page measured about 653 KiB in Lighthouse, leaving 147 KiB for variation and growth.
Service worker responses can record zero transferred bytes. This limit covers the reported transfers only.

Use the [local reproduction steps](../../apps/dashboard/README.md#dashboard-quality-checks) to inspect failures.
Review the reports and screenshots before adjusting a budget.

### Production dashboard checks

The [live workflow](dashboard-production.yml) runs at 03:37 UTC daily and accepts manual dispatches on `main` in this repository.
The [deployment workflow](mdeploy-all.yml) also calls it after a successful tagged production apply that includes the API, which packages the Console.

```text
Tagged production API apply in plan ─┐
Daily schedule or manual dispatch ───┴─> mobile and desktop jobs
                                       ├─> Boxes deep link → authorization request
                                       └─> Console shell → three Lighthouse runs
```

Previews, runner-only deployments and other stages skip the call. Both jobs run without production credentials.

Lighthouse opens an unmatched path to measure the deployed Console shell without following the sign-in redirect.
The mock browser checks measure the populated Boxes page.

The jobs run alongside result notification and can extend the deployment workflow by up to 15 minutes of execution.
Live failures and budget misses produce warnings. The mock checks remain mandatory.

Each device gets a separate `dashboard-production-<device>` artifact for seven days.
Inspect completed reports and `summary.json` using the [local reproduction guide](../../apps/dashboard/README.md#production-dashboard-checks).

### Shared test builds

PRs and merge groups build the inputs for the selected suites once per workflow run.

| Artifact | Built on | Consumed by |
| --- | --- | --- |
| Static Linux guest and filesystem tools | Linux x64 or ARM64 | Native runtime builds of the same architecture, including macOS ARM64 |
| Debug runtime with links resolved | Linux x64 | Linux x64 Go tests, Rust file-copy and REST volume tests |
| Symbol-adjusted Go test-support archive | Linux x64 when Go is selected | Linux x64 Go coverage and analyzers |
| CLI and `volumes_rest` nextest archive | Linux x64 when Rust is selected | REST volume lifecycle on a separate runner |

Rust-only changes need the x64 runtime. Go changes build native inputs for Linux x64, Linux ARM64 and macOS ARM64.

Linux ARM64 and macOS ARM64 Go jobs download the same ARM64 guest and build their host runtime and Go archive on the test runner.
Rerunning either Go job rebuilds those local inputs and reuses the guest artifact.

If the x64 guest fails, both ARM64 hosts can still build and test using the shared ARM64 guest.
The required Test conclusion includes each producer and test job. It reads the [optional macOS jobs](#macos-tests-on-pull-requests) of an ordinary PR separately.

When Rust is selected, the unit matrix and the Linux x64 guest build can start together.

```text
Path selection ┬─ Rust Tests (Linux x64, Linux ARM64, macOS ARM64) ──────────→ Codecov (rust-unit)
               └─ Linux x64 guest → Linux x64 runtime → VM file-copy tests → Codecov (rust-unit)
```

Each Rust job compiles its instrumented tests and uploads its own LCOV report.

Script regressions run once in the infrastructure job.

Each producer owns a target-specific artifact name within the run. A failed consumer downloads the successful producer's artifact, retained for seven days.

After expiry, rerun the producers and consumers together. A new merge-group checkout starts a fresh run.

The guest build used by release packages and the staged runner image retries pinned native downloads up to three times.
Concurrent builds sharing `BOXLITE_CACHE` verify firmware in separate temporary files before publishing the archive under its SHA-256.

Linux release containers inherit the workflow's download retry settings for npm, pip and uv.
Go module and Git downloads retry the fetch; extraction, checksums, tests and publication keep their own failure status.

In `build-node.yml`, the Linux x64 build compiles TypeScript once and packs the main npm package.
Each Node/platform smoke job downloads that build's `dist` and imports it beside the matching native addon.
After the matrix passes, the packaging job collects the staged npm tarballs for release.

Linux x64 runs each full Go suite once with the default device permissions. It defers the named native metadata, configured-box SSH usage and runner SIGTERM tests to a KVM step.
That step also runs the Runner checkpoint ownership, cross-Runner disk transfer, Agent mount and rollback tests with `boxlite_integration`.
It reuses the Go build, adds its results to the SDK and runner coverage profiles, and restores the original device permissions.
The native SDK job enables `boxlite_runner` for `make coverage:go:checkpoint` so the restore and mount tests measure the Go bridge and the Rust implementation.
The SSH usage drain must return an empty batch without starting the box.
Go vet and golangci-lint then reuse its native SDK build.
Go module-download caches hash the repository's nested `go.mod` and `go.sum` files;
there is no root `go.sum`, and the SDK needs its `go.mod` included even without a
checksum file. The Go build cache is not restored because it cannot detect changes
to externally linked CGO libraries such as `libboxlite.a`.
Formatting-only jobs disable module caching. Go test jobs initialize
submodules before Rust cache setup and retain build state for both the root Cargo
workspace and vendored libkrun. They retain workspace compilation outputs, while
still invoking `make coverage:go` to rebuild changed code and current Git metadata.
The Go job builds its CGO archive with Cargo’s freshness checks.
The Go lint job retains formatting checks. SDK and API test filters exclude Markdown and select
the Make recipes they execute. When Test plans suites, its changes job parses every Make include with `make -n help`.
Client drift and VM E2E triggers also exclude Markdown-only changes.

Logo kit and CLI artwork edits select dashboard tests that compare the shipped icons with the kit.
Changes to the tenant picture or the invitation PNG select API tests that render the invitation email.

Changes to dashboard Auth0 assets select infrastructure tests that verify every published file and its hash.
The infrastructure suite checks the README banner sizes on banner-only changes.

Client drift checks watch API code, shared libraries, generators and workspace configuration.
Guest artifact qualification runs only weekly or when manually dispatched, retaining all five
platform/profile combinations. PR, push, and merge-queue runs skip that job; use
`make test:guest-artifacts` to check guest build changes locally before merging. Infrastructure
tests run in hosted CI for infrastructure, workflow and relevant Make changes on ready PRs,
and remain available through `make test:apps:infra` and the local pre-push check;
`make test:apps:infra-config` explicitly installs and type-checks the SST configuration.

Infrastructure tests that run Linux-only runner scripts, such as the E2E disk cleanup, skip on
other hosts with a stated reason. Hosted CI runs them on Linux.

## Release dependency preflight

`Release dependency audit` runs on PRs targeting `main` whose title starts with
`chore(release): bump version to `, such as `chore(release): bump version to 0.11.2`.
It includes drafts and reruns on new commits, reopening, or metadata edits, so renaming
a PR re-evaluates selection. Renaming outside that convention excludes the PR.
The separate workflow leaves the existing Test workflow's triggers unchanged.

The job runs `make audit:apps` with Node 22, using the pinned Yarn version without
installing dependencies. It applies the same production, high/critical audit as
[mbuild publication](../../apps/infra/mbuild/README.md#dependency-audit-failures).
Findings and registry/service failures fail the check and retain their diagnostics.
Every PR runs the shared classifier on a Linux runner. Only a matching PR sets up the audit tools
and runs the audit. Merge groups skip this job before runner allocation. Publication retains its
own audit because advisory data can change after the PR check.

After the workflow lands and produces a check run, require `Release dependency audit`
from GitHub Actions in the `main` ruleset. Until enabled, a failure is visible but does
not itself block merging; `Test (conclusion)` does not aggregate this separate workflow.

## Author review gate rollout

Require the commit status `Author reviewed the PR` from GitHub Actions on the target
branch after this workflow is deployed. The handler job `Update author review status`
only reports whether event processing succeeded; it is not the acknowledgment.

Post `/recheck-author-review` as a PR comment to initialize existing PRs or retry a failed
handler.

- Any new non-bot PR comment rechecks live state without acknowledging the diff.
- Comment events run the default-branch workflow; rechecks cannot select a modified branch
  workflow.
- Bot instruction edits and deletions are reconciled too.

Only the human PR author can acknowledge:

- While a reply is needed, the bot comment shows the exact command the author must post.
- After acknowledgment, the comment shows only the result.
- Setting `PR_REVIEW_ALLOWED_ORG` would also accept organization members, for example on
  Dependabot PRs; this workflow leaves it unset.

No fork branch writes, extra GitHub App, or personal token are needed. The workflow runs
only the immutable upstream revision in `AGENT_TOOLING_REV`; update that pin through a
reviewed PR.

Draft conversion requires `contents: write` as well as `pull-requests: write`;
`statuses: write` publishes the acknowledgment. The contents permission authorizes
the GraphQL mutation; the workflow does not push commits or write to fork branches.

Merge queues must require the same PR status before admission. Queue commits carry
that result forward; authors acknowledge their own PR head, not the temporary merge.
Unacknowledged PRs are converted to draft. After the author acknowledgment passes,
click **Ready for review** when reviews are wanted; acknowledgment preserves the draft
state. A new commit or editing/deleting the only acknowledgment returns the PR to draft.

## Composite actions

In [`.github/actions/`](../actions). Each replaces a step bundle that was previously copied into
every consumer.

Deployment composites receive stage configuration and cloud identity settings through explicit inputs.
The calling job binds the target Environment, reads its `vars`, and supplies those values with `with`;
for example, `gcp-deployer: ${{ vars.GCP_DEPLOYER }}` becomes `${{ inputs.gcp-deployer }}` inside the action.
Composite action manifests have a narrower context set than workflows and cannot reference `vars` directly.

The reusable image workflow carries the promotion source declaration separately through `stage-config-from`.

GitHub Runner rejects YAML anchors in composite action manifests. Keep the pinned-version and latest deployment commands in explicit `run` blocks in the mdeploy action. The mdeploy tests check that both blocks invoke the same command.

The mdeploy tests parse composite-step input expressions against the Runner's supported contexts and check every caller's configuration bindings.
Run them with `make test:apps:mdeploy`; workflow lint alone does not exercise loading a local action manifest.

| Action | Sites | Used by |
| --- | --- | --- |
| `mbuild` | 2 | mdeploy-all image preparation and the reusable mbuild workflow |
| `build-staged-runner` | 1 | mdeploy-all Runner preparation |
| `mdeploy` | 2 | mdeploy-all release apply and commit deploy |
| `ci-config` | 3 | config, lint, test |
| `setup-rust` | 14 | api-client-drift, build-c, build-node, build-runtime, build-wheels, codeql, lint ×2, mbuild-release, test ×5 |
| `sccache` | 7 | build-c, build-node, build-runtime, build-wheels, lint, test ×2 |
| `build-guest` | 4 | build-c, build-node, build-runtime, build-wheels |
| `release-candidate` | 5 | e2e-cloud and the release attachment, npm, PyPI and finalization jobs |
| `run-in-manylinux` | 3 | build-c, build-node, build-runtime |
| `setup-go` | 4 | build-go, build-runner-binary, lint, test |
| `setup-python` | 5 | lint ×2, test ×3 |
| `setup-buildx` | 2 | build-box-images, release-box-images |

`setup-infra` saves an exact dependency-cache miss immediately after `npm ci`,
using the key recorded by its restore step. Callers may then change their checkout.
The deployment action saves a generated SST platform after use, before returning to its caller.

Both caches use `v2` namespaces and exact keys; stage state and configuration stay outside their paths.

Two ordering rules, stated in each action's own header: `sccache` runs after `setup-rust`, and
`build-guest` and `run-in-manylinux` run after both. They are separate actions rather than one
because sccache is job-scoped — `run-in-manylinux` mounts the sccache binary and reads the
variables `sccache` exported, long after `build-guest` is done with them.

On Linux x86_64 runners, `build-guest` restores the pinned VMM boot kernel
(`target/vmm/boot/x86_64/vmlinux`) read-only via `actions/cache/restore` using the shared
`vmm-kernel-*` Actions cache key maintained by `test.yml`, builds it on the host inside
the guest build step on a cache miss, stages it at `.cache/vmm/boot/x86_64/vmlinux`, and
removes `target/vmm/boot`.
Both `run-in-manylinux` and Python wheel builds (`sdks/python/pyproject.toml`) restore that
staged file into `target/vmm/boot/x86_64/vmlinux` and export `SKIP_VMM_KERNEL_BUILD=1`.
In `test.yml`, `build-test-runtime` restores or builds the same kernel cache key for
`linux-x64-gnu` before assembling `runtime:debug` with `SKIP_VMM_KERNEL_BUILD=1`.

A `uses: ./...` action is resolved from the **checked-out tree**, not from the ref that defines the
workflow. Jobs that check out a caller-selected commit — `build-c` and `build-runner-binary`, when
`deploy-infra` drives them — therefore need `.github/actions/` to exist in *that* commit. A commit
predating these directories fails with `Can't find 'action.yml'`; select a newer one.
Manual `deploy-infra` runs can restore caches for these builds. They receive read-only
cache access because they run from `main` and can select an open PR for deployment.

## sccache

Jobs invoking [the sccache action](../actions/sccache/action.yml) use sccache 0.17.0 with a
1 GiB local compiler cache, restored and saved as one GitHub Actions archive per job. This
replaces per-compilation remote writes, which were failing across native builds. Restore keys
prefer the same workflow/job and lockfiles, then fall back to the same runner OS/architecture.
Each successful run saves a new snapshot; compiler content hashes still decide whether entries
are reusable. The lockfile hash is captured before compilation, so saving the archive does not
scan private lockfiles created by root containers. A cold cache still requires a full build.

- The action sets `SCCACHE_GHA_ENABLED=false`, `RUSTC_WRAPPER=sccache` and
  `CARGO_INCREMENTAL=0`. Direct preprocessing mode is disabled when reusing archives.
- Host and Linux containers share `$RUNNER_TEMP/sccache` (mounted at `/cache/sccache` in
  manylinux). It stays outside the checkout so cibuildwheel does not copy a large cache with
  the sources. Only one server may use it at a time:
  the host stops before the container starts, and the container flushes its cache before exiting.
  Root-owned container entries return to the runner user before the archive is saved.
- `SCCACHE_BASEDIRS` normalizes source paths: the workspace on the host, `/work` in
  manylinux, and `/project` in cibuildwheel. Different compilers or build flags still produce
  different cache keys.
- cibuildwheel copies the host action's verified binary and accesses its cache through the
  `/host` mount. Standalone builds use an existing binary or PyPI's published 0.16.0 package.
  Its absolute wrapper survives Python-specific PATH changes. A local wheel
  build without a host directory uses a temporary cache inside the container.
- Host setup exports the wrapper only after the server starts. Ordinary jobs warn and compile
  uncached on setup failure; scheduled runtime builds require successful setup. Containers drop
  a missing wrapper (manylinux) or install a pass-through shim (cibuildwheel). A server failure
  inside a container can still fail that build. Host diagnostics go to
  `$RUNNER_TEMP/sccache-error.log`; post steps print statistics before archiving.
- Rust coverage and guest qualification use the target-directory cache provided by
  `setup-rust-toolchain`, rather than this sccache action.
- Linux runtime, C, Node and wheel distribution jobs disable that separate Cargo cache:
  guest staging discards the host toolchain and target directory before container builds.
  Their shared compiler cache remains enabled. macOS and other jobs retain Cargo caching.

Runtime, C, Node and wheel release builds can reuse compiler snapshots for their platform.
They still assemble their own SDK artifacts and perform cold builds when no compatible entry
exists. Runtime builds run weekly and through the release workflow; routine tests and
Clippy continue checking platform-specific code.

## Box image cache

Both box-image workflows export Buildx runtime cache credentials through `setup-buildx`.
`apps/box-images/build.sh` imports and exports a separate GitHub Actions layer cache for each
image flavor. Export failures are tolerated and bounded to three minutes. Local builds without
GitHub credentials do not use the remote cache.

## CodeQL

`codeql.yml` uses CodeQL **advanced** setup rather than default setup, because default setup does
not analyze pull requests from forks — which makes the `code_scanning` ruleset rule ("Require code
scanning results") permanently block fork PRs. Advanced setup runs on `pull_request`, so fork PRs
in this public repo are scanned and the gate is satisfiable without an admin bypass.

Markdown-only pushes and PRs skip CodeQL; any code change retains the full language matrix.
Weekly and manual scans remain unfiltered. The required security ruleset stays in place;
GitHub's separate managed Code Quality analysis is unchanged.

The `analyze` job is a matrix over `actions`, `c-cpp`, `go`, `javascript-typescript`, `python` and
`rust`. All use `build-mode: none` (source only, no compile) except `go`, whose extractor has to
observe a real build and therefore uses `autobuild`.

On a cold runner, `Initialize CodeQL` downloads the official Linux x64 gzip bundle to a temporary file before extracting it.
The log reports download and extraction times separately. Review the CLI version in the `tools` URL when updating the CodeQL Action.

## Manual component builds

Select one of the six component commands in `mbuild-release.yml`. Go uses the matching C SDK matrix and Runner uses only the Linux x64 C archive. The parent runs the selected component’s checks before publishing it.

For example, `publish-wheels` builds wheels for the supported platforms, verifies the files, attaches them to the selected Release and publishes them to PyPI. With `build-only`, a standalone run builds the selected source and stores its artifacts in Actions. See the [component commands and publication destinations](../../apps/infra/docs/release.md#build-and-publish-one-component).

## Adding a stage

Define the stage in `.mstage.config.json`, bootstrap its intended cloud/path, and publish its declaration
with `npm run mstage config put -- --stage <stage>`. The GitHub Environment name must match the stage.

Manual workflow choices are allowlists: mdeploy-all currently exposes `dev`, `stage` and `prod`, with distinct
commit/release policies. A new stage requires reviewing dispatch choices, ref-resolution/promotion
policy and the associated workflow tests, including `apps/infra/deployment/release-safety.test.ts`.
Declaring a stage locally does not make every workflow accept it.

Promotion needs both source and destination declarations. The source job reads its own Environment
and carries the declaration to the destination job; setup-infra restores the needed blocks.
Verify live reviewers and cloud federation trust after bootstrap. For retained legacy workflows,
review their independent `stage`/`source_stage` choices and capability checks as well.

## Deploy configuration

The current [deployment runbook](../../apps/infra/docs/deployment.md) owns setup and apply instructions.
The release callback reads `BACKOFFICE_ADMIN_API_URL` from the deployment GitHub Environment. See [release environment preparation](../../apps/infra/docs/release.md#prepare-the-environment-for-preview-or-apply) for its format and failure policy.

For [publish-api](../../apps/infra/docs/release.md#publish-api), set `PROD_BACKOFFICE_ADMIN_API_URL` only on the dev Environment.
Each approved job checks the production Runner using dev's dedicated variable or prod's own `BACKOFFICE_ADMIN_API_URL`.
Stage declarations travel through `BOXLITE_MSTAGE_BOXLITE_APP_CONFIG` on the matching GitHub Environment;
[setup-infra](../actions/setup-infra/action.yml) restores the ignored `.mstage.config.json` for each job.

| Cloud/path | GitHub inputs established by bootstrap |
| --- | --- |
| GCP | `GCP_WORKLOAD_IDENTITY_PROVIDER`, `GCP_DEPLOYER`, `GCP_IMAGE_PUBLISHER` Environment variables |
| AWS | `AWS_ACCOUNT_ID`, `AWS_REGION` Environment variables for federated credentials |
| Legacy AWS wrapper | `CLOUDFLARE_API_TOKEN`, `CLOUDFLARE_DEFAULT_ACCOUNT_ID` Environment secrets |

mdeploy reads application values from the encrypted stage store through mstage. The retained legacy
AWS wrapper uses its SST manifest and bootstrap credential copies. AWS bootstrap still prepares
legacy `boxlite` resources while mdeploy names `boxlite-app`; read the
[compatibility boundary](../../apps/infra/bootstrap/aws/README.md#aws-mdeploy-compatibility) before switching.

[Configuration](../../apps/infra/docs/configuration.md) explains groups, digests and secret handling;
[security](../../apps/infra/docs/security.md) distinguishes workflow gates from live IAM and Environment settings.

## Publishing secrets

Repository secrets, in Settings → Secrets and variables → Actions:

- `CARGO_REGISTRY_TOKEN` — crates.io, for the Rust crates
- `GH_APP_PRIVATE_KEY` — GitHub App key that registers the self-hosted E2E runner
- `SLACK_WEBHOOK_URL` — optional #release webhook for draft creation, release startup, version or tag creation errors, release and prod approvals, deployment outcomes and release E2E reports
- `SLACK_DEV_DEPLOYMENT_WEBHOOK_URL` — optional #dev_deployment webhook for standalone dev approvals and dev/stage deployment outcomes. An empty secret skips that channel.

The top-level PyPI and npm jobs use trusted publishing. Configure each registry to authorize `mbuild-release.yml` for the packages it publishes.

## Plugin release artifacts

The build workflow validates the Codex and Claude packages and saves five files for previews and publication. [Build workflow](build-plugins.yml)

The publishing workflow verifies the tag from `main` and publishes one versioned GHCR artifact. [Publishing workflow](publish-plugins.yml)

The publisher downloads the exact artifact ID for the validated build attempt. A main-only environment supplies the registry credential.

Same-version runs serialize. An identical digest can resume attestation, and a conflicting digest stops publication.

The [plugin publishing guide](../../scripts/plugins/README.md#publish-versioned-packages-to-ghcr) covers migration, registry access, retries, and downloads.
Run `make test:apps:infra` to exercise the workflow guards with real plugin packages.
