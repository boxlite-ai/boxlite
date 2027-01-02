## TL;DR

Use the version PR for a full product release or choose [publish-api](#publish-api) to test and promote API changes with the production Runner.

## Release runbook

Merge a PR titled `chore(release): bump version to X.Y.Z` into `main`. **Start product release** compares the full title suffix with the stable workspace version in the merged commit’s `Cargo.toml`. It creates `vX.Y.Z` at that commit and opens a GitHub Release draft with generated notes.

The merger posts the tag and draft link to `#release`, then dispatches `mbuild-release` on `main` with the tag. Automatic and manual full releases for the same tag share one queue.

A failed tag write stops before draft creation and dispatch. The `#release` alert includes the tag, the expected merge commit and a **View run logs** button. Check the remote tag and the merged PR before recovery, since a failed response can follow a successful write.

Before repairing the tag or manually dispatching, wait for every [Start product release](https://github.com/boxlite-ai/boxlite/actions/workflows/start-product-release.yml) attempt for this version to finish. A failed attempt can alert while another attempt is still preparing its dispatch.

Inspect **Start publication on main** in each attempt and check the [release runs](https://github.com/boxlite-ai/boxlite/actions/workflows/mbuild-release.yml) for `publish vX.Y.Z`. After a successful dispatch, wait for its run to appear and follow it, including when queued. If a response was lost, verify whether GitHub accepted the dispatch before issuing another request.

| Remote tag | Recovery |
|---|---|
| Missing | Verify the merged PR's commit SHA and Cargo version. Use authorized release credentials to create the tag at that exact SHA, then follow the matching-tag checks below. |
| Points to the expected commit | Follow any existing publication run. Dispatch manually only after confirming that the version is unpublished and no startup attempt or operator submitted a publication request. |
| Points to another commit | Stop and investigate the conflicting tag before publishing. |

A manual dispatch can create a missing draft or reuse an existing one. Both entry points parse `workspace.package.version` as TOML at the pinned commit. Runtime, CLI, C SDK and Runner use the verified value for their archive names.

Standalone Runtime packaging gets the CLI version from Cargo.

For dev deployment, the explicit release version selects the Runner and its candidate digests. Source-only deployments read `workspace.package.version` from the infrastructure checkout.

```bash
TAG=v0.15.0
gh workflow run mbuild-release.yml --ref main -f tag="$TAG"
```

After checking the tag, its commit on main and the Cargo workspace version, `mbuild-release` posts a **View run** button to `#release`. A version check failure in either workflow stops publication and sends a link to its logs. Slack delivery failures leave the release jobs free to continue.

Configure the package trusted publisher for PyPI and each npm package with `mbuild-release.yml` as the workflow filename. The prod GitHub Environment needs required reviewers.

### What runs in a full release

| Stage | Outputs and checks |
| --- | --- |
| Build | Runtime and CLI, wheels, npm packages and C SDK archives build in parallel and enter Actions Artifacts. Go tests and the Linux Runner build link the C archives from this run. |
| Fill the draft | Each completed Runtime, wheels, Node, C or Runner component uploads its verified assets to the draft. The complete distribution job checks all asset digests and writes `release-candidate.json` last. |
| Prepare dev | `mbuild publish` pushes the declared images to GHCR. The Runner job uploads the original tarball as an OCI layer. Once the GHCR producers and Linux x64 Runtime, C, wheel and Node jobs finish, dev preparation verifies the image and Runner digests, saves the deployment candidate and requests approval. A failed prerequisite stops dev before it acquires the stage lock. |
| Dev approval and E2E | Approve the dev Environment in the run. The cloud suite starts once the release plan succeeds and records a successful dev apply in this run. It reads only the Linux x64 CLI, Python wheel, C SDK and two npm tarballs from this run. It records their checksums with the accepted deployment digests. |
| Publish | **Verify dev E2E acceptance** checks for passing tests or a recorded [waiver](#review-a-failed-dev-e2e) before prod approval. In parallel, publication waits for this check, the complete distribution and Go tests, compares the tested client bytes against the draft and records the accepted candidate. The top-level PyPI and npm jobs publish the accepted packages. |
| Release and prod | When those publishers succeed, the workflow marks the draft public. Rust crates can then publish, and the Go job verifies the public C SDK downloads before tagging the tested commit. Approved prod deployment uses the same GHCR digests and can finish while the release is still a draft. |

The [Auth0 check](identity-and-mail.md#independent-branding-updates) compares live production settings with main after each successful GitHub release publication.
Only differences need approval. Publication stays independent even when branding assets are still pending.

Releases whose artifact declaration includes `secret-server` publish its image to GHCR. GCP dev, stage and prod deploy it alongside the API.

The C SDK and Runner workflows each load CI configuration and validate the build commit in one preparation job. Full publication verifies the acceptance receipt produced within its own workflow run. Once its own attachments succeed, npm and PyPI can start. Finalization requires both to succeed.

The Runner package at `ghcr.io/boxlite-ai/boxlite/runner` must allow anonymous pulls from hosts. First boot and in-place upgrade verify the OCI manifest against the release tag, source commit and archive digest before extracting the binary. Dev and prod receive those pins from the candidate. A version-only manual rollout reads the same pins from the published `release-candidate.json`.

### Check release versions before merge

Compare the PR title suffix with the [release fields](../../../docs/contributing/development/building.md#release-version-alignment).
For example, `chore(release): bump version to 0.17.4` requires the following values.

| File | Check | Example |
| --- | --- | --- |
| `Cargo.toml` | `workspace.package.version` and each local `workspace.dependencies` version | `0.17.4` |
| `Cargo.lock` | Local packages inheriting the workspace version, selected by name | `0.17.4` |
| `sdks/python/pyproject.toml` | `project.version` | `0.17.4` |
| `sdks/node/package.json` | `version` of `@boxlite-ai/boxlite` | `0.17.4` |
| `sdks/node/package-lock.json` | Top-level `version` and `packages[""].version` | `0.17.4` |
| `package.json` | `dependencies["@boxlite-ai/boxlite"]`, keeping the caret | `^0.17.4` |

Leave registry packages and the independently versioned `boxlite-test-utils` and `boxlite-e2e-rust` unchanged.

### Preview an API-only production rollout on GCP

The [full release](../../../.github/workflows/mbuild-release.yml) requests `api+runner`.
Use both components when an API change depends on a new Runner capability.
For [Claude subscription chat](../../api/README.md#managed-claude-subscriptions), verify the Runner
version across the fleet before enabling `claude-plan` on the API and App Worker.
For an API-only rollout, decline that production request and wait for the stage lock to clear.
Use the [manual workflow](../../../.github/workflows/mdeploy-all.yml) once the stable release and its `release-candidate.json` are public.

For example, after publication of `v0.17.4`, request this preview from the repository root.

```sh
gh workflow run mdeploy-all.yml --ref main -f stage=prod -f ref=v0.17.4 \
  -f components=api -f apply=false -f confirm=true
```

1. Open `preview prod · v0.17.4 · api` on `main`. In **Review deployments**, check that the environment is `prod`.
   Approval can write the [stage configuration](#prepare-the-environment-for-preview-or-apply) and import images.
2. Verify the [plan](deployment.md#deploy-through-github-actions) targets only the API, App Worker and required secret access.
   Stop if it includes Runner changes.
3. Check the [Console analytics rollout prerequisites](../../api/README.md#rollout-and-rollback).
   The API runs pending migrations at startup and [serves the Console from the same image](../../api/Dockerfile).
   Hold the rollout until you can pause preference writes and error forwarding and verify the upgraded API before activating the Console.

An apply requires a separate run with `apply=true` and a separate approval for `deploy prod · v0.17.4 · api`.
Recheck the release digest, workflow commit and prepared configuration against the preview.

### Publish API

To prepare a new API tag, align the [release versions](#check-release-versions-before-merge) in a PR.
Use a title such as `chore(release): prepare 0.17.4 for API-only deployment`.
The [release classifier](../../../.github/actions/is-release-pr/action.yml) starts full publication when the title begins with `chore(release): bump version to` followed by a space.

After merge, verify the intended changes and create the unused stable tag at that merge commit on main.

Before dispatch, check that the installed production Runner has a **published** stable GitHub release with its manifest and Linux clients.
Production can receive a Runner while its release is still a draft.
In that case, [Runner verification](../scripts/release-candidate.mjs) blocks dev acceptance until publication completes.

In **mbuild-release**, select `main`, choose `command=publish-api`, and enter an existing stable tag whose commit is on main and matches its Cargo workspace version.
Leave `source-ref` blank and `build-only` unchecked.
The automatic version PR workflow still selects `publish` and requests both production components.

For example, if the API tag is `v0.17.4` and production reports Runner `0.17.3`, the run follows this path.

```text
Build missing v0.17.4 service images in GHCR
  → dev approval → look up Runner v0.17.3 and verify its Linux clients
  → deploy API v0.17.4 + Runner v0.17.3 to dev → cloud E2E using v0.17.3 clients
  → prod approval → recheck the pair → update API v0.17.4 and retain the installed Runner
```

The command skips tag creation, GitHub drafts and releases, package publication, and Runner, CLI and SDK builds.
Cloud E2E compiles its test drivers against the selected SDK sources.
On GCP, the production API deployment includes the bundled Console, App Worker and pending API migrations.

#### Prerequisites and failure handling

Configure required reviewers on both the dev and prod GitHub Environments.
Set `PROD_BACKOFFICE_ADMIN_API_URL` only on dev to the same HTTPS base as prod's `BACKOFFICE_ADMIN_API_URL`, including `/api/admin`.
Keep dev's own `BACKOFFICE_ADMIN_API_URL` pointed at its deployment callback.

1. After dev approval, `mdeploy-all` calls `GET /v1/release/runner-version` on the production admin base.
   It sends a GitHub OIDC bearer with audience `urn:boxlite:backoffice:prod:runner-version`.
2. The service must verify the main `mbuild-release.yml` caller, including its local `mdeploy-all.yml` job, and return a single recent production version.
   A valid response looks like `{"stage":"prod","runnerVersion":"0.17.3"}`. Missing, mixed or stale production evidence must fail the lookup.
3. Before preparing dev, the job verifies the public Runner release manifest, tag commit, GHCR archive and uploaded Linux x64 clients.
   These comprise the CLI, C SDK, CPython 3.12 wheel and both Node tarballs. E2E verifies downloaded bytes against their recorded SHA-256 digests.
4. Dev records both stable tags and their digests for E2E and production.
   Missing releases or clients stop deployment before the environment callback. The service images may already exist in GHCR.
5. The dev deployment, cloud E2E and acceptance receipt must share one run attempt.
   A completed test failure requires a [reviewed waiver](#review-a-failed-dev-e2e) for the tested API and Runner pair.
   To repeat E2E, rerun the dev deployment and its dependent jobs together.
6. A production-only retry can reuse a matching receipt.
   After each production approval, `mdeploy-all` uses prod's `BACKOFFICE_ADMIN_API_URL` to check the accepted `runner_version` again.
   A version or digest mismatch stops the API deployment.

#### Verify the GCP Runner fleet

The deployer checks the fleet after dev apply, before writing production stack configuration and again when the production API program starts.
It needs read access to GCE instances, regional zones, OS Config assignments and per-instance reports.

The inventory check stops if the checkpoint lacks a canary assignment or GCE lists a zone without a name.
Running instance names, IDs, zones, Runner labels, assignment filters and live revisions must match the Pulumi checkpoint.

Each batch can use a different kernel and health port. The deployer checks that the validation and enforcement scripts agree on both settings.
It uses the verified settings to reconstruct and compare the complete validator for that batch.

Each assignment must use a recognized validator that checks the running executable at `/proc/<pid>/exe` against the installed binary digest and the pinned release.
The check accepts the final validator from a [manual GCP rollback](runners.md#upgrade-or-roll-back-a-release) when its commit and both digests match the selected Runner.
It rejects interim policies and validators that resolve a version at runtime.

After all batches converge, the deployer reads every report again. Each must show compliance with the selected revision and be at most 90 minutes old at the final check.

If a host is ahead or its policy cannot verify the running binary, reconcile the fleet separately.
If the Runner version changes, start a fresh run for the new pair. This path never requests a forced downgrade.

### Prepare the environment for preview or apply

Both entry points prepare the selected GitHub Environment while holding the stage lock. A preview can write the approved mstage configuration. Confirm a protected stage before requesting preview or apply.

For a commit or PR, the selected image and Runner builds must succeed before the final deployment job requests Environment approval. That job prepares mstage after approval. If a build fails or the final approval is rejected or cancelled, the callback never starts.

A stable tag checks the release manifest against the images selected for the stage, cloud and component scope before calling Backoffice. The same protected job imports those images and deploys with the workflow commit’s CLI.

For a GCP single-component request, the workflow checks the resolved CLI with the requested component and preview/apply flags before the callback. The check stops before cloud target creation.

Set the Actions variable `BACKOFFICE_ADMIN_API_URL` on each deployment GitHub Environment to its Backoffice console’s HTTPS admin API base, including `/api/admin`. The callback appends `/v1/environment/release`. If the variable is missing or invalid, the job skips token issuance, sends the usual Slack advisory and continues with latest.

The callback job name records the stage, canonical selector and pinned infrastructure SHA. It uses the workflow checkout to obtain a stage-scoped OIDC token and sends an empty POST to Backoffice. An independent deployment selects the most recently approved exact-name application in that stage. A Backoffice dispatch can acknowledge its prepared version with `already_set`.

The deploy process reads the receipt’s `mstageVersion` once. It verifies the candidate’s declared digest and selects the deploy and service groups from that same in-memory snapshot. A concurrent change to latest cannot change those inputs.

A request timeout before a status arrives, a timeout reading a success receipt, or HTTP 504 permits up to three retries with the same bearer. Once a terminal error status such as 404 or 409 arrives, a stalled error body only omits the optional Backoffice error code. A terminal callback failure sends one Slack advisory with the HTTP status when available, identifies an uncertain write, and continues with latest.

An unreadable pinned version or latest-only tool also sends one advisory and reads latest once. A digest mismatch, missing required group value or unreadable latest blocks the engine. Slack delivery failure does not block deployment.

### Review a failed dev E2E

For `publish` and `publish-api` on `main`, all three dev test lanes must produce JUnit results. If an assertion fails, the release webhook sends **View failed E2E logs** and **Review E2E waiver** to Release Slack. A deployment failure, missing client, missing report, pytest setup error or cancellation stops the release.

1. Inspect the failed attempt, then open **Review deployments → release-e2e-override** in the same run.
2. Check the tag, commit, attempt, evidence and logs before approving with a reason. Production still requires separate approval. Only a full release resumes package publication.
3. The release summary records **dev E2E 失败，已人工豁免 (dev E2E failed, manually waived)**. The acceptance receipt retains the candidate ID and digest, tag, SHA, attempt, failed artifact ID, GitHub review ID, reviewer and reason.

Before the protected job becomes eligible, its prerequisite binds the run and attempt to the candidate and immutable evidence artifact. It records every existing waiver review ID. After approval the job verifies the same binding and requires exactly one new approved review by a user configured as a required reviewer, with a nonblank reason. Rejection, ambiguity or incomplete GitHub history blocks the release.

**Verify dev E2E acceptance** runs after the optional review. A green **E2E suite (dev)** job can mean the suite successfully recorded a test failure. A blank approval reason leaves that failure without a valid waiver.

Verification blocks both **Attach verified release files** and production approval when acceptance is missing. See the verification error and job summary for recovery steps. **Re-run failed jobs** alone can reuse the failed test result without opening a fresh review.

Before retrying E2E for a full release, confirm that shared dev still serves the candidate and will do so throughout the test.
If dev has changed or its identity is uncertain, reapply the candidate first. The pipeline cannot detect a replacement on shared dev.

For a full release, re-run **E2E suite (dev)** in the same release run. A new failure needs a fresh review.

For `publish-api`, re-run the dev deployment and its dependent cloud tests together.
A waiver for API `v0.17.4` with Runner `v0.17.3` requires the exact Linux client hashes from `v0.17.3`.
A change to the production Runner or the tested artifacts still blocks rollout.

The waiver Environment is restricted to `main`. The dev stage lock is free while reviewers decide.

### Release workflow verification

The [read-only Actions check](https://github.com/boxlite-ai/boxlite/actions/runs/47512699539) retrieved three distinct waiver review IDs from the historical release run using the same token permissions as the waiver jobs. The cross-attempt regression reuses the tag and SHA and requires a new approval for the second evidence artifact.

Linux `make coverage:infra` ran `make test:apps:infra` with 2,283 passing tests and two skips. Local HTTP tests verify the callback bytes and retry count. All 12 snapshot tests also passed against the `v0.16.1` deployment code with a simulated cloud store and Pulumi engine. The same workflow arguments exercised the full preview and apply paths on the historical `v0.13.1` checkout. The snapshot tests check that a receipt for V2 still supplies V2 to preview and apply after latest advances to V3, and that an invalid digest results in zero Pulumi calls.

### Retries

A new full **Run workflow** and **Re-run all jobs** can reuse the draft for the requested tag and source SHA. The planner and manual draft opener resolve `refs/tags/vX.Y.Z` to a commit and compare it with the SHA pinned by `resolve`. GitHub can return `main` as the draft’s `target_commitish` even when the release tag points to an earlier commit.

The planner skips reuse if tag lookup fails, the tag moves during the run, or the draft specifies a conflicting full SHA. These conditions also block opening a required draft manually.

Keep the tag fixed across retries. Asset digests verify the downloaded bytes but cannot establish which commit produced them if someone moved the tag before the run.

A component and platform group is eligible when the draft has every expected filename in the uploaded state with a positive size. Each downloaded input must match its GitHub release asset SHA-256 before extraction or upload. A missing or invalid group tries this run’s Actions Cache when available, then builds.

The planner and both transfer jobs use a token with push access to see drafts. Only a successful release listing can establish that a tag needs a new draft. Draft reuse works before the release candidate manifest is written. If checkout or Node setup for an existing draft fails, native builds proceed. A tag-only release must open its draft successfully before it can proceed.

After `resolve` reads the inventory, `reuse` downloads Linux x64 and Runner groups by asset ID while `reuse-other` handles Linux arm64 and macOS. A transfer marks its platform ready after uploading all its standard Actions artifacts. Failed transfers schedule the affected producer.

The ordinary GHCR matrix can start as soon as `resolve` finishes. Linux x64 builds and dev acceptance can proceed while `reuse-other` is still downloading. For a manual full release started with a tag alone, `reuse` opens the draft before the component upload jobs use it.

A first release with no draft files and a single-component publication skip transfer. Native builds run for missing units, while Node smoke tests, Go tests and dev E2E still run for reused artifacts. A targeted rerun executes the selected build with a fresh attempt.

A GHCR publisher resolves the version-and-source tag while holding the component’s publication lock. A live tag supplies its manifest digest for this run, even if the earlier run or its Actions Cache is unavailable. If the image is missing or lookup fails, the publisher builds and pushes it.

A reused draft group or image writes a producer record for this run and attempt. A new run builds its own candidate, requests dev acceptance and follows the usual approvals.

Native build cache entries are specific to the run and the successful job. A later failed targeted rebuild supersedes an older cache receipt. The draft continues to supply the currently uploaded files until a successful publication replaces them.

Each Runtime matrix job uploads the original tarball from the build directory after verifying that exactly one Runtime archive exists and matches its platform. The host runner needs only read access to the container-built archive.

The C SDK upload stages the exact archive and its `producer.json` together. A missing file fails the job before upload, including on a cache hit.

A partial rerun can copy an earlier job’s execution timeline under a new check ID. The planner keeps the original receipt, while a later build or failure supersedes it.

When restoring a draft Runner, `reuse` compares the downloaded archive’s SHA-256 with the digest GitHub recorded for that release asset. A match regenerates the `.sha256` file and stages both files as `runner-linux-amd64` for the draft upload, GHCR check and release candidate. A missing or mismatched digest leaves the Runner on its normal build path while other components can still be reused.

The Runner publisher checks the OCI artifact type, version, source revision, and single gzip layer against the host installer contract. It reuses the manifest only when the layer digest also matches the local archive SHA-256. A repacked archive with different bytes is pushed under the component lock. When the Runner build restores its own Actions Cache, it checks the input C library digest. Before uploading Runner pins, it resolves the tag anonymously, reads the manifest, and downloads and hashes the blob against this run’s archive. Packaging, draft attachment and dev acceptance use the current attempt's uploads even when every platform reused its build.

Draft components for the same release tag and source SHA can be reused independently. Rebuilding the Linux x64 C SDK at that SHA leaves the existing Runner eligible for reuse. To ship a Runner linked against the rebuilt library, also rebuild the Runner.

One successful Node smoke test per platform records the SHA-256 of its JavaScript loader. Before assembling the npm distribution, packaging verifies that every platform tested the loader shipped in the final main package.

**Re-run a specific build job** uses the previous attempt's selection and rebuilds the selected producer. Selecting an individual API image rebuilds and replaces that version's API tag. A standalone component publication builds fresh outputs. A new full release can reuse files and images by name and source SHA.

For a failed production job, use **Re-run failed jobs** in the original release run. Before requesting approval and after approval, production checks the saved dev acceptance against the run ID, accepted attempt, candidate artifact ID, manifest digest, tag and source commit. A different candidate needs its own dev E2E.

If finalization loses the GitHub response after publishing, retry the failed job. It verifies the published files and their digests without modifying them.

A same-version Runner rebuild changes the pinned manifest. Hosts record the installed manifest and archive digests and reapply when either changes.

Each Runtime or CLI tarball sidecar and the installer sidecar `install.sh.sha256` occupies one entry in the release inventory. During a full release, the attachment job checks all existing selected files before uploading missing files. If a digest conflicts, the job stops before its first upload so the operator can inspect the originating run.

External publishers first look up the exact npm or crate version, PyPI wheel filename, or Go module tag. Only missing items are published. npm publishes missing platform packages before the main package and finishes each upload when npm accepts the tarball. Until npm indexes the matching platform package, a fresh install of the main package can temporarily lack its native binding.

For an existing item the run compares npm tarball SHA-512 integrity, wheel or crate SHA-256, or the Go tag's target commit. An exact match is silent.

A difference adds the item and both digests or commits to the job summary. If a comparison cannot finish, the summary marks the item as skipped and unverified. Both outcomes allow publication of missing items to continue.

A failed existence lookup or an unsuccessful upload still fails its job.

### Roll back to a release that predates the manifest

A version-only installation requires a published `release-candidate.json`. For a historical release missing the file, complete this one-time backfill before selecting the version for installation or rollback.

1. Resolve the product tag to its original commit and download the original Linux AMD64 Runner tarball and its checksum from that GitHub Release. Verify the exact filename and SHA-256 against the recorded checksum and the GitHub asset digest. Stop if the original bytes or independent evidence cannot be verified.
2. With approval to update that version, publish those verified bytes as the single `application/gzip` layer to `ghcr.io/boxlite-ai/boxlite/runner`. Use the same OCI artifact type and source, revision and version annotations as the **Push the exact Runner archive** step. Check the manifest and blob by digest with anonymous credentials.
3. Record the original `tag`, resolved commit in `sha`, OCI digest in `runner.manifest` and archive digest in `runner.archive`. For an `mdeploy-all` rollout, also populate `images` with the original verified manifest digest of each application image. Abort if a digest cannot be tied to the historical release.
4. Attach the verified metadata as `release-candidate.json` to that version and check its downloaded SHA-256. Preserve any existing manifest and investigate conflicting bytes. A rollback can then select the version and use the usual downgrade approval.

The host fetches its Runner bytes from GHCR by digest. This backfill records installation pins only.

Component repair can use files already on the Release. Restoring a missing file requires its digest and producer Artifact ID. A later component publication records these for the files it replaces.

### Build and publish one component

Run `mbuild-release.yml` from `main` and select an existing product Release tag. Each command builds its own files, runs the component checks and publishes within this run. Standalone runs skip cloud deployment, dev E2E, prod approval and draft promotion.

| Command | Builds and publishes |
| --- | --- |
| `publish-runtime` | Runtime, CLI, installer and checksums → GitHub Release. An already public Release also permits crates.io publication. |
| `publish-wheels` | Platform wheels → GitHub Release and PyPI. |
| `publish-node` | Platform packages and main npm package → GitHub Release and npm. |
| `publish-c` | Platform C SDK archives → GitHub Release. |
| `publish-go` | Builds the C SDK matrix, tests Go, then tags `sdks/go/vX.Y.Z` only after downloading every versioned C SDK archive anonymously from the public Release and verifying its GitHub asset digest. |
| `publish-runner` | Builds the Linux x64 C SDK and Runner, pushes the Runner to GHCR and attaches its archive and checksum to GitHub Release. |

Single-component publication replaces the selected component's same-name Release attachments, including on a public Release. PyPI skips existing wheel files and npm skips existing package versions.

The reusable Runtime, wheel, Node, C and Go workflows accept `spec_platform` values `linux-x64`, `except-linux-x64` and `all` (default). In a full release, both groups run concurrently. Dev needs the Linux x64 clients and GHCR pins. The Runtime installer and the npm distribution wait for both groups. Package publication and the Go module tag wait for all required platform tests.

For example, `gh workflow run mbuild-release.yml --ref main -f command=publish-wheels -f tag=v1.2.3` selects fresh wheel publication. Set `build-only=true` to keep a standalone build in Actions. Use `source-ref` to build a branch or commit. A complete `publish` with `build-only=true` stages the GHCR images and Runner.

A standalone build can restore existing GitHub Actions caches and upload its artifacts. GitHub grants it read-only cache access because its source can be a PR branch even when the dispatch runs on `main`. A tagged full release can save verified outputs for another attempt of that run.

Component builds can overlap while a full release waits for prod approval. Jobs writing the same Release assets take a per-tag lock. Package publishers take a lock per registry and version. GitHub allows up to 100 pending jobs per group with `queue: max`.

On a full release retry, a rebuilt macOS wheel changes the distribution manifest. The run verifies all files again. It can reuse successful dev E2E if every tested Linux client hash and every deployment digest still matches the receipt.

During a full publication, attachment reads the effective Go tests and dev E2E from the current run attempt. The successful E2E step records its producing attempt, deployment manifest digest and immutable artifact IDs. A waived failure also needs the successful protected review for that failure artifact.

**Attach verified release files** reads GitHub Actions jobs in pages of 20. HTTP 502, 503 or 504 during this lookup triggers up to two retries of the complete read, after one and two seconds. Each read has a 90-second limit.

If GitHub remains unavailable, re-run **Attach verified release files** after recovery. A lookup error means the workflow could not retrieve the test evidence. For HTTP 403, check Actions read access before retrying.

For example, when runtime packaging succeeds on retry, the publisher can use the earlier acceptance for the same tested clients, images and Runner. It downloads the recorded artifacts and verifies their contents before publishing. Missing test records, expired artifacts or changed tested bytes fail the attachment job and identify the check that needs attention.

### Resume from a complete draft

A partial draft contains the components that finished. Sealing and final publication both compare the live managed attachments with the candidate. If a rebuild drops or renames a distribution file, the workflow stops and lists the extra filenames for a maintainer to review and remove before retrying.

Maintainer attachments such as release notes can stay alongside the distribution. When a rebuild changes draft bytes, the workflow removes the old manifest before replacing its first changed attachment.

1. Stop new publications for the tag. In Actions, cancel every queued or running full release, component publication and repair for that tag, including runs waiting for approval.
2. Wait until all of those runs show **Completed**. A cancellation request can leave an attachment upload in progress. The GitHub Release page operates outside the workflow's concurrency group.
3. Check the draft assets against the complete `release-candidate.json` and confirm the intended dev acceptance before clicking **Publish release**. A partial draft can lack the manifest or a component even if other assets are visible.
4. After publication, use the component repair commands below for missing attachments. A manual production deployment still requires its own approval.

Dispatch `mdeploy-all` on `main` with the public tag and `stage=prod` to deploy its pinned artifacts through prod approval. Check PyPI, npm, crates.io and the Go module separately because publishing through the GitHub UI leaves their status unchanged.

### Manually republish a component

On **Actions → mbuild-release → Run workflow**, select `main`, enter the public Release tag and leave **build-only** off. Run one command for each destination.

| Command | Result |
| --- | --- |
| `repair-wheels` | Publish the Release wheels to PyPI. |
| `repair-node` | Publish the Release's native npm packages, followed by its main npm package. |
| `repair-runtime` | Restore missing Runtime attachments and publish crates.io packages from the tagged source. |
| `repair-c` | Restore missing public C SDK archives. |
| `repair-go` | Skip an existing module tag and report a differing target commit. For a missing tag, verify the public C SDK downloads and recheck the remote product commit immediately before pushing the module tag. |

For example, `gh workflow run mbuild-release.yml --ref main -f command=repair-node -f tag=v0.16.1` takes the npm packages already present on the Release. A complete set works without a candidate manifest or a dev receipt.

For a missing file, repair reads the producer Artifact ID from the tag's `release-candidate.json`, verifies the recovered file against its recorded digest and uploads it back to the Release before registry publication. When the manifest or source artifact is unavailable, the job identifies the missing file. Existing Release attachments take precedence over the historical manifest. If an interrupted upload leaves an empty attachment, repair verifies all replacement files, rechecks the empty attachment by ID and then replaces it.

### Approvals and notifications

Approve each cloud Environment in the parent run. The dev deployment and E2E share the dev stage concurrency lock. Prod uses the separate prod lock.

| Event | Slack destination |
| --- | --- |
| Release dev deployment, acceptance failure, prod approval and rollout results | Release Slack |
| Standalone dev and stage rollout results | Dev Slack |
| Standalone prod approval and rollout result | Release Slack |

A release failure alert names the failed job, or a cancelled job if none failed. For draft recovery, the alert identifies **Restore Linux x64 and Runner** or **Restore Linux arm64 and macOS**. Skipped builds remain visible in the run summary.

Deployment results include a button to the originating run. The prod approval message shows whether dev E2E passed or a reviewer waived the failure. For standalone deployments, use the [deployment runbook](deployment.md#deploy-through-github-actions).
