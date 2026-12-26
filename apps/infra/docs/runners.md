## TL;DR

Build and select runner artifacts with shared commands, then follow the selected cloud’s rollout procedure.

# Shared runner operations

[Infrastructure index](../README.md)

| Cloud | Guide |
| --- | --- |
| AWS | [Serial SSM updates and host selection](aws/runners.md) |
| GCP | [OS Config policies and fleet convergence](gcp/runners.md) |

## Identity and lifecycle

Runners contain the Go service, Go SDK/FFI, Rust BoxLite runtime and nested-KVM box VMs.
Image caches and local box state live in `/var/lib/boxlite`: on the root disk on AWS, on a per-host
[data disk](gcp/runners.md#data-disk) on GCP. Hosts are protected resources;
changing the boot image or startup script does not replace an existing runner during ordinary deployment.

| Artifact | Identity | Location |
| --- | --- | --- |
| Published release | `X.Y.Z`, from workspace version or `VERSION` override | GitHub Release tarball and checksum |
| Development build | Version plus full commit SHA | Stage artifact bucket under `runner/<sha>/` |
| Container images | Commit SHA or `vX.Y.Z-<sha>` | Stage container registry; independent of runner binary |

Use new image tags or digests when box-image bytes change; a runner can retain an already-cached ref.

## Managed OpenCode on GCP

In every configured GCP stage, a deployment that includes the Runner prepares OpenCode 2.2.2
even if that commit's Runner package is already in the bucket. CI downloads and
checks the [pinned upstream archive](../mdeploy/runner-opencode/opencode.json),
then stages it once in the existing Runner artifact bucket under `runner/opencode/<version>/<archive-sha256>.tar.gz`.

```text
CI → checked archive in the stage bucket → OS Config on each Runner → read-only share at Box start
```

The deployment also stages the [guest dependencies](../mdeploy/stack/guest-tools.ts)
under `runner/guest/`. These include OpenCode for musl, the Alpine C++ and GCC
runtime libraries, and static BusyBox for the Codex readiness check. When
updating a dependency, verify both the archive digest and the extracted
file digest. Drain running Boxes before replacing the installation.

The stage deployment identity writes the objects and each Runner reads them
with its existing service account. OS Config checks the archive and executable
digests before installing the program and license under
`/opt/boxlite/agents/opencode/`. Pause placement and drain Boxes before
changing either agent installation on a Runner.
See [OS Config policies](https://docs.cloud.google.com/compute/vm-manager/docs/os-policies)
and [Cloud Storage write preconditions](https://docs.cloud.google.com/storage/docs/request-preconditions).

Staging failure stops the deployment. Check both agent policies on every host before accepting rollout. Check the boxlite-opencode journal tag for
installation errors. OS Config retries on a later policy check.

The Runner exports the entire root-owned directory at `/opt/boxlite/agents`.
Keep staging files and administrative data outside that directory.
Publish only directories intended for every Box. Deployment must verify each
package before placement. The Runner checks the export path and top-level
directories without scanning package contents. Never put credentials in a
package directory, even in a nested file.
The mount is independent of user volume accounting.

Before enabling placement, verify that each managed Runner has both OpenCode
and Codex at the fixed paths. A successful directory mount alone cannot tell
you whether a particular CLI is installed.

Existing Boxes can keep their saved `.bundles/<hash>` mounts on the same
Runner. Preserve each referenced path while its Box exists, even when stopped.
New Boxes mount the entire directory read-only and can read these snapshots.
Keep only public Agent files in them. The fixed installation and the snapshots
can coexist. During migration and disk checkpoint restore, the destination
Runner replaces the old read-only Agent bind in its local import copy with
its validated installation root. The stored archive retains the original
path. Provision both Agents on every destination before allowing imports.

```text
Runner OS policy → verified CLI, license and scripts
Go Runner → WithBindMountReadOnly → normal Box volume setup
Hosted Create/Get → Go Runner → SDK → OpenCode adapter → service check and session
```

A cold start resolves the saved bind path on the current Runner.
Provision the same path on every migration target. Boxes created without this bind
need to be recreated to receive it. An invalid bind fails like other volumes.
Privileged processes can change the mount view in their own Box. The host
export remains read-only. Configuration, session data and credentials stay
outside the shared directory.

The hosted OpenCode routes enter the SDK directly. The Rust adapter reads
the password, starts the service when needed and checks its version.
The Runner integration test also exercises `PrepareOpenCode` explicitly.

Run `make test:apps:runner FILTER=OpenCode` for the preparation checks.
Run `make test:integration:runner FILTER=TestManagedAgentMountsVM` on a VM-capable
host to check both agents in one read-only mount alongside a writable volume at first boot and restart with fixture files.
This check needs no installed agent or model credentials.
On a provisioned Linux x64 host run
`BOXLITE_TEST_RUNNER_OPENCODE=1 make test:integration:runner FILTER=TestManagedOpenCode`
to check the bind, service and SDK session creation before and after a cold start.

## Managed Codex on GCP

The same deployment stages the complete Linux amd64 musl package pinned in
[`codex.json`](../mdeploy/runner-codex/codex.json). The `runner-codex`
OS policy extracts files as root and verifies ownership, package contents,
scripts and notices before installing under `/opt/boxlite/agents/codex`.
A managed Box uses the destination Runner's installation on each boot.
Before retiring the source, verify that the destination can open a saved
thread after migration or disk restore. Check for other Boxes that still
depend on the source installation.
Never infer a mount from a file in the guest. The Runner invokes setup
and conditional startup over Box.Exec. The Rust adapter connects over
the private tunnel without publishing port 47098.

Run `make test:apps:infra:mdeploy` with GNU coreutils and
`BOXLITE_TEST_CODEX_ARCHIVE` set to the pinned archive to test publication
and offline reuse. Run `make test:integration:codex` with
`BOXLITE_TEST_CODEX_BINARY` pointing at `bin/codex` in the unpacked package
for the local VM architecture to test the protocol without model charges.
With Codex CLI 0.177.4 on PATH, run `make test:unit:codex-schema` to
check captured adapter requests against the CLI's generated v2 schemas.

After deploying the Runner and its policies, run
`make test:integration:codex-cloud` with the dev endpoint, organization
prefix and API key in `BOXLITE_E2E_URL`, `BOXLITE_E2E_PREFIX` and
`BOXLITE_E2E_API_KEY`. This creates a temporary Box with the curated
Python image. It checks the read-only mount before Agent creation, then
exercises streaming, final results, restart, steering and interruption
through the REST SDK. The test uses a loopback Responses fixture in the
Box. It does not verify external provider credentials or billing.

## Verify or roll back managed agents

Commit builds use GCS for the Runner. Releases use GHCR for the Runner and the same stage GCS bucket for agents.
The deployer verifies cached archives and creates missing objects with generation zero. A digest mismatch stops apply.
Investigate corrupt objects before restoring verified bytes. Never replace a live host directory in place.

1. Record the infrastructure SHA, Runner identity, image and both agent versions. Check the stage deployer can list, create and read the pinned objects.
2. Check each zone’s current OS Config revision and both agent compliance reports on existing and newly provisioned hosts. Verify the Runner service account can read the objects under `runner/`.
3. Check `codex-package.json`, `bin/`, `codex-path/rg` and `codex-resources/bwrap` under `codex/`. A successful version check alone cannot prove that Codex can run commands.
4. Verify the read-only mount and both adapters on a fresh Box and after a restart. Boxes with the fixed bind pick up the local files on the next boot. Recreate only Boxes that lack the bind and need managed agents.

With the cloud E2E environment configured, set `BOXLITE_E2E_AGENT_SECRET` to an organization secret that supplies `OPENAI_API_KEY` for api.openai.com.
Run `make test:rest:e2e PYTEST_FILTER="-k managed_agent_tools"` with the public Python SDK. This opt-in check incurs model charges.
It checks file contents, working directory, streamed events and restart. Codex additionally exercises patching and search.
Keep credentials, prompts and session logs out of rollout evidence.

Before enabling the full package, confirm the selected Runner supports `bin/codex`.
Pause placement and drain Boxes using the package before downgrading. Restore the matching
installation layout and policy together with the older Runner before resuming placement.

Release selection uses infrastructure from the workflow commit. Restore approved pins, scripts and policy renderers through main, then run the approved Runner rollout.
Verify policy revisions and the installed files before reopening placement.
Removing policies alone leaves installed files. Remove a snapshot only after
checking that no Box or retained checkpoint needs its path.

## Build and promote

Run from `apps/infra`. The checkout, including submodules, must be clean for a build.
Use the repository Make targets for ordinary runner development; these commands publish deployment artifacts.

```bash
npm run runner:build -- --stage dev --check --tag <full-commit-sha>
npm run runner:build -- --stage dev
npm run runner:promote -- --tag <full-commit-sha> --from dev --to prod
```

Build creates Linux AMD64 bytes and stages them in the selected cloud’s artifact bucket. Publication is write-once;
a modified binary needs a new commit identity. Promotion copies staged bytes between compatible stages.
The current production workflow still requires a release ref; staging a commit does not bypass that rule.

The development artifact Dockerfile copies Rust workspace members explicitly, including
`apps/e2e/sdks/rust`. When adding a workspace member, update
[`dev-artifact.Dockerfile`](../../runner/packaging/dev-artifact.Dockerfile) as needed:
Cargo loads every member's manifest even when building only the guest or runtime.

To select a staged runner in a local deployment, set `RUNNER_ARTIFACT_SOURCE=build` and
`RUNNER_ARTIFACT_REF=<full-sha>` alongside a valid `BOXLITE_IMAGE_TAG`, then preview with mdeploy.
The [one-dispatch workflow](deployment.md#deploy-through-github-actions) prepares these values for you.

## Cloud kernel

Cloud deployment installs the standalone
[`v5.4.0` DinD x86_64 kernel](https://github.com/boxlite-ai/libkrunfw/releases/tag/v5.4.0)
independently of the runner package. Its URL and expected SHA256 are declared in
[`mdeploy/stack/runner-kernel.ts`](../mdeploy/stack/runner-kernel.ts). Package builds
retain their ordinary firmware.

The host downloads and verifies the kernel before selecting it through
`BOXLITE_KERNEL_PATH` in `/etc/boxlite/kernel.env`. A systemd drop-in loads this file.
AWS updates and GCP policy enforcement also compare the kernel pin, so changing only
the kernel triggers convergence even when the runner identity is unchanged.

An unchanged healthy installation does not restart the runner. After a restart,
activation waits for the runner's loopback HTTP health endpoint to return its version
and `custom_kernel: "supported"`. Older binaries without this capability fail
kernel readiness even when their version is newer than the selected package.
The listening process must match the systemd unit's main process, so another service
on the same port cannot satisfy readiness. Boot installs `iproute2` for this check.
Convergence checks the complete environment file and the main process's startup
`BOXLITE_KERNEL_PATH`. Conflicting assignments or a process still using an older
path trigger a restart, even when the files already select the intended kernel.
The configured health port must be an integer from 1 to 65535; invalid ports fail
before script generation.

An installed runner remains eligible for convergence when it is active but disabled
for automatic startup. Kernel installation and convergence share a host lock;
an overlapping kernel operation fails without changing kernel configuration and
can be retried after the current operation finishes.

Kernel downloads retry transient failures up to five times, with a two-second retry
delay and a 120-second deadline across the complete download. Exhausted retries
leave configuration untouched. Failed initial backup copying removes its temporary
backup and leaves the running service and configuration untouched. Failed activation
attempts both configuration restores, a systemd reload and a restart, even if an earlier recovery
step fails. Incomplete recovery retains the backups and reports their location;
activation failure always reports failure to the rollout.

Before replacing a release, the installer checks both the running version and
the installed version under the installation lock. It trusts the installed
version only when its recorded SHA-256 matches the executable on disk.

If boot installs `1.3.0` while the process still serves `1.2.3`, an ordinary
update to `1.2.3` preserves the newer file and its installation records.
Only `--allow-downgrade` permits replacing a newer release.
Environment and kernel convergence can still proceed when the installer refuses a downgrade.

Runner environment convergence retains the target stage settings once their rewrite
is verified. A restart failure reports failure and requires service-log diagnosis;
it does not restore previous endpoints that may no longer serve the stage.

New Boxes using the Runner default inherit this kernel, including unprivileged
Boxes. [Organization-selected Native Boxes](../../runner/README.md#native-vmm-selection)
boot the kernel and initramfs embedded in the shim. Docker requires the separate
guest privilege option.

Each Box retains its prepared kernel across stops and starts. Changing the runner
setting affects subsequent creations using the Runner default. Runtime
construction validates that the configured kernel is an absolute readable file.

For a self-hosted runner, set `BOXLITE_KERNEL_PATH` to an installed compatible kernel
before starting the service. Leaving it unset keeps the bundled libkrun firmware default.
Keep it configured while managing existing custom-kernel Boxes so their runtime
retains the feature opt-in required to restart them.
Custom-kernel selection is a local runtime capability; REST clients cannot supply
host kernel paths. See the [custom-kernel guide](../../../docs/guides/custom-kernel.md)
for SDK opt-in and kernel persistence.

## Runner networking

GCP Runners default to private IPv4 and Cloud NAT. The deployment generates
`BOXLITE_GCP_NETWORK` from the stage and Runner subnet prefixes for both
new hosts and OS Config upgrades.

Do not set it through Runner overrides.
Use this scope for managed v2 Runners even for IPv4-only operation.

Keep `deploy.runners.externalIpv6` off until the stage permits public IPv6
and the pinned kernel and Guest have passed dev validation. For a dev trial,
enable it on an isolated fleet.

Check the preview for unexpected replacements,
disk changes and effects on other workloads.

The opt-in adds a deny-all IPv6 ingress rule at priority 65534 before
enabling the subnet and Premium IPv6 on Runner interfaces. Check higher
priority exceptions, unsolicited inbound traffic, return traffic and path
MTU.

Verify both allowed and denied TCP and UDP traffic on the pinned kernel.

The Runner advertises `extended_dual_stack` only after it detects the expected
kernel, an assigned source in the managed /64 and a live route on its interface.
The retained Box kernel is checked separately. Rebuild incompatible warm Boxes
before returning hosts to service.

For existing hosts, verify that both service startup and upgrades supply
the generated network scope. An old startup script can drop the settings
on reboot even when the current service is healthy. Check the scope after
a restart before admitting that host.

On fleets that require the full set of service subnets, run `runner:update`
with unchanged IPv4 settings first. Verify that every batch accepts both
formats before applying compact settings or adding `runner_ipv6`.

Reacquire a running IPv4 Box after opt-in. Verify that an IPv4 update,
disable and stop still work, and that a native IPv6 rule fails without
changing the live or saved policy. Repeat disable after route loss.

Before downgrading, pause launches and restore full settings. Keep the
compatible readers until all running shims match the older reader's
format and Runner prefixes. Drain incompatible shims first.

The network scope selects the native IPv6 uplink. It does not isolate
destinations on the Runner or other deployment subnets. Review firewall
rules and Box policies before enabling connectivity.

Both address families use UDPProxy with a 90-second idle timeout. Monitor
host socket counts and memory under sustained traffic. Active flows can
consume host resources outside the Guest memory limit.

On a Linux test host with iproute2 and permission to create network
namespaces and veth pairs, run `make test:integration:gvproxy`. It checks
TCP and UDP peer addresses, device binding, loss of the source or route,
and reconnection in isolated namespaces. Repeat the traffic checks on dev
before enabling IPv6 elsewhere.

For an incompatible upgrade or rollback, isolate the hosts from placement,
direct work, background restarts and pool replenishment. Check pending jobs,
startup receipts, saved Boxes and running shims before proceeding. Keep hosts
isolated through health checks and verify the binary and configuration
together after any rollback.

Existing hosts retain the startup script from their creation. After a reboot
it can run an older binary or restore stale settings before OS Config
converges. This rollout does not close that window.

## Host THP

GCP cloud deployment configures Linux Transparent Huge Pages on runner hosts with
`enabled=madvise` and `defrag=defer` in
[`mdeploy/stack/runner-thp.ts`](../mdeploy/stack/runner-thp.ts). First boot and
GCP OS Config (`configure-thp`, grouped with `converge-unit-environment` in
`runner-unit-env`, or in `runner-enrolled-binary` alongside `swap-binary` when
Secret Server enrollment is enabled) write `/etc/tmpfiles.d/boxlite-thp.conf`
(`0644`, replacing any symlink at that path and failing explicitly if a real
directory exists there) for reboot persistence and apply
`/sys/kernel/mm/transparent_hugepage/{enabled,defrag}` immediately without
restarting `boxlite-runner`.

Step order follows the desired `KRUN_USE_THP` setting in `BOXLITE_RUNNER_ENV`:
when `KRUN_USE_THP` is `"1"`, `configure-thp` runs before
`converge-unit-environment` so `KRUN_USE_THP=1` is never applied if host THP
fails; when `KRUN_USE_THP` is unset, removed, or any value other than `"1"`,
`converge-unit-environment` (and `swap-binary` in `runner-enrolled-binary`) runs
before `configure-thp` so removing `KRUN_USE_THP=1` during recovery, updating
unrelated environment keys, and swapping the binary on the current host can
still finish if host THP fails afterward. However, because `configure-thp`
remains in the same policy (`runner-unit-env`, or `runner-enrolled-binary` when
enrolled), its failure still leaves that policy non-compliant on the host:
during `runner:update`, the updater polls every policy on the canary for
`COMPLIANT` up to its 900-second deadline and stops at the canary without
submitting `<app>-<stage>-runner-binary-fleet` even when the canary binary swap
completed; operators must repair the canary's THP failure before retrying
`runner:update`. By contrast, `mdeploy` waits only for the canary assignment's
OS Config rollout LRO rather than verifying policy compliance reports, so
inspect the assignment compliance reports after `mdeploy`. On an
existing host where `boxlite-runner` is both disabled and inactive, OS Config
skips writing THP configuration and reports compliant; the next convergence
after the service is enabled or active applies it.

`KRUN_USE_THP` is not enabled by default. `BOXLITE_RUNNER_ENV` replaces the entire
managed runner environment map, so edit the stage's current `BOXLITE_RUNNER_ENV`
JSON object in `mstage` to add, update, or remove only `KRUN_USE_THP` while
preserving all existing keys (such as `BOXLITE_EXPERIMENTAL`) instead of
overwriting the map with a single-key example such as
`BOXLITE_RUNNER_ENV='{"KRUN_USE_THP":"1"}'` or `BOXLITE_RUNNER_ENV='{"KRUN_USE_THP":"0"}'`.

## Upgrade or roll back a release

```bash
npm run runner:update -- --stage dev --version <X.Y.Z>
npm run runner:update -- --stage prod --version <X.Y.Z> --confirm
npm run runner:update -- --stage dev --version <X.Y.Z> --allow-downgrade
```

Omitting `--version` selects the checkout's version. The release downgrade guard requires
`--allow-downgrade` for an intentional rollback. Commit builds are installed through deployment.
Read each host's outcome; a skipped or bootstrapping host is not proof it serves the target version.

When you specify only a version for a GCP rollback, `runner:update` reads `release-candidate.json`
once from the GitHub release. It checks the commit against the release tag and validates the
Runner manifest and archive digests before writing any policy. Missing or inconsistent release
data stops the rollback before Pulumi starts.

Every batch and the boot script use the same commit and digests. The final policy lets
[`publish-api` verify the fleet](release.md#verify-the-gcp-runner-fleet) without repeating the rollback.

## Scale out

`RUNNERS` controls the declared fleet count. Set it in the encrypted stage store, update the digest,
and preview the same artifact selection you intend to deploy:

```bash
npm run mstage env set -- RUNNERS=2 --stage dev --digest
```

Review that the diff creates the additional host without replacing existing hosts. Then apply and
check registration, target version, capacity and a test box on the new host. Extra runners have
individual registration tokens.

Machine size and root disk size come from `deploy.runners` in the stage declaration.

On GCP, `runnerZone` sets the zone for new slots, and `dataDiskGb` sets their data disk capacity.
Existing hosts retain their placement, machine types and disk sizes. See [runner placement](gcp/runners.md#runner-placement) and [sizing defaults](configuration.md#runner-sizing).

Scale-in is a separate retirement operation: reducing a count attempts to delete a protected host,
and on GCP its protected data disk.
Drain or migrate boxes and preserve required local data before designing a reviewed retirement.
Do not disable protection merely to make an unexpected diff pass.

## Verify and recover

1. Confirm each expected instance is running and registered with the control plane.
2. Inspect rollout results using the [GCP](gcp/runners.md#verify-and-recover) or [AWS](aws/runners.md#verify-and-recover) procedure.
3. Check runner health identity, then create, execute in and stop a test box.
4. Verify a preview/tunnel and any persistent-volume mount used by the stage.

A checksum/readiness failure differs from a registration failure. Use [state recovery](../mstage/README.md#state-recovery)
for locks or pending checkpoint operations. Infrastructure success, rollout results and working boxes are separate checks.

Sources: [binary identity](../mdeploy/stack/runner-binary.ts), [fleet](../mdeploy/stack/runners.ts),
[build](../mdeploy/src/runner-build.ts), [promotion](../mdeploy/src/runner-promote.ts),
[operator update](../mdeploy/src/runner-update.ts).
