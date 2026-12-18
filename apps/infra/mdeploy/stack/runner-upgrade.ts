/*
 * How a new runner binary reaches a host that already exists.
 *
 * Both providers create a runner with the boot script and the image in
 * `ignoreChanges`, because a host holds state nothing else in the stack does —
 * `/var/lib/boxlite` and the libkrun VMs in its memory. That is the right call
 * and it has one consequence: a deploy that changes which binary the fleet
 * should run changes nothing at all. A host only ever has the boot script it was
 * created with, and a `protect: true` instance is never replaced, so "installed
 * at boot" means "never" for every host that already exists.
 *
 * So the version is landed in place instead: the binary under
 * `/usr/local/bin/boxlite-runner` is replaced and the unit restarted, and the
 * machine is not touched. This module is the half that is the same on both
 * clouds — what the host is asked to do, and how a run is keyed — while each
 * provider builds the command resource and supplies the transport, because
 * constructing resources is a provider's job.
 *
 * AWS chains one command per host. GCP observes the first host for five minutes
 * before applying the same policies to the remaining hosts in parallel.
 * The providers own that sequencing; this module renders one host's payload.
 *
 * The host is *not* drained first: boxes on the host being upgraded take the
 * restart. Cordoning through the admin API needs a control-plane runner id, an
 * operator key and the organization-infrastructure flag, none of which a deploy
 * has — the same trade the incumbent path made, recorded rather than implied.
 *
 * The health route identifies the running version. For release installs the
 * verified OCI digests distinguish two builds that report the same version.
 */

import { RUNNER_ASSIGNMENT, RUNNER_ENV_FILE, runnerApiUrl, verifyBootBeforeSwap } from './runner-boot.ts'
import { enrolledInstanceEnvironment, SECRET_FETCH_INSTANCE_ID } from './runner-enrollment.ts'
import { CLOUD_RUNNER_KERNEL, kernelDeployment } from './runner-kernel.ts'
import { renderRunnerEnvironment, RUNNER_ENV_BEGIN, RUNNER_ENV_END } from './runner-environment.ts'
import { dirname } from 'node:path'
import { fileURLToPath } from 'node:url'
import { registrySetup, runnerInstallLock, recordRunnerDigest, runnerDigestFile, installedRunnerVersionFile, recordInstalledRunnerVersion, writeInstalledRunnerVersion } from './runner-registry.ts'
import { fetchVerifiedRunner } from './runner-binary.ts'
import { runnerDataDiskNameFor, type RunnerBinary, type RunnerSlot } from './runners.ts'

/** Stable X.Y.Z, optionally carrying the commit a build was produced from. */
const BINARY_IDENTITY = /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(\+[0-9a-f]{40})?$/
const TARBALL_NAME = /^[A-Za-z0-9._-]+\.tar\.gz$/
/**
 * An origin the unit environment is converged onto, as tight as the places it
 * is interpolated.
 *
 * The control plane's and the collector's, which are checked by one rule
 * because they run the same risk: each lands inside a single-quoted assignment
 * and inside the `awk` invocation that rewrites the file, both in a script that
 * runs as root — so a quote or a pipe in one is not a malformed URL but a
 * command. An allowlist rather than an escape, for the reason the other two
 * here are.
 */
const UNIT_ENV_URL = /^https?:\/\/[A-Za-z0-9.-]+(:\d{1,5})?\/?$/
/** The object store a host mounts a volume from, as this module will spell it. */
const VOLUME_BACKEND = /^[a-z0-9]+$/
/** A registry proxy's host, a name and perhaps a port, as this module will spell it. */
const REGISTRY_PROXY_HOST = /^[a-z0-9.-]+(:\d{1,5})?$/
/** A GCP project id, as the unit environment will spell it. */
const GCP_PROJECT = /^[a-z][a-z0-9-]{4,28}[a-z0-9]$/
/** A zone: a region and its letter, as the unit environment will spell it. */
const GCP_ZONE = /^[a-z]+-[a-z]+[0-9]+-[a-z]$/
/**
 * An instance or disk name, in GCE's own charset: lowercase letters, digits and
 * hyphens, beginning with a letter and ending with a letter or digit — nothing
 * a shell reads as anything but itself, and no glob character a `case` pattern
 * would read as a wildcard rather than a name.
 */
const GCE_NAME = /^[a-z]([a-z0-9-]{0,61}[a-z0-9])?$/

export class RunnerUpgradeError extends Error {
  constructor(message: string) {
    super(message)
    this.name = 'RunnerUpgradeError'
  }
}

/**
 * The launcher, and the directory it is relative to.
 *
 * Both derived exactly as `runner-registration.ts` derives its own, and for the
 * same two reasons: a local command runs from the engine's own cwd so the
 * directory has to be given, and `$cli` is a name only SST defines — a GCP
 * deploy that reached for it died on `$cli is not defined`. The `.mjs` shim's
 * path is recorded in the engine's state, so it stays stable while the
 * implementation moves.
 */
export const upgradeDir = (): string =>
  // stack/ → mdeploy/ → apps/infra, which is where `scripts/` lives.
  dirname(dirname(dirname(fileURLToPath(import.meta.url))))

export const UPGRADE_RUNNER_COMMAND = 'node scripts/upgrade-runner-binary.mjs'

/**
 * The payload's first line, and the only way to know it ran at all.
 *
 * An exit code cannot tell "the payload refused" from "nothing ever reached the
 * host": both come back as a small non-zero number. `gcloud compute ssh` exits
 * 255 for its own transport failures — but not for all of them, and the one
 * that proved it is worth recording: an external-organization identity is
 * refused OS Login before any session opens, and gcloud exits **1**, which read
 * as the payload's own refusal and sent a reader to look at a host the run had
 * never touched.
 *
 * So the payload announces itself instead. Present in the output means the
 * exit code is a verdict about the runner; absent means it is a verdict about
 * the channel, and the CLI's stderr is the diagnosis.
 */
export const ON_HOST = 'boxlite-runner-upgrade: running on the host'

/**
 * One host's upgrade, named after the host it upgrades.
 *
 * Derived from the slot's resource name rather than from the control-plane name,
 * and the difference matters: the control-plane name of the first host is
 * `DEFAULT_RUNNER_NAME`, which a stage may set to anything, so a resource keyed
 * on it would be replaced — a create and a delete — the day someone renamed a
 * runner. `resourceName` is the stable half, which is why `stack-env.ts` keeps
 * the two apart in the first place. The prefix swap also keeps the first host's
 * command at one fixed name, so the fleet's upgrades sit in the graph under it.
 */
export const upgradeResourceName = (slot: RunnerSlot): string =>
  slot.resourceName.replace(/^Runner/, 'UpgradeRunnerBinary')

/**
 * What a host is asked to end up running.
 *
 * `identity` rather than `version` because that is what it is compared against:
 * a build's is `X.Y.Z+<commit>`, and two builds of one checkout are otherwise
 * indistinguishable on the wire — an upgrade that could not tell them apart
 * would skip every dev deploy after the first.
 */
export type UpgradeTarget = {
  kernel?: typeof CLOUD_RUNNER_KERNEL
  identity: string
  /** The same pair the boot script installs from. See `runner-binary.ts`. */
  binary: RunnerBinary
  /** The port the health route answers on. */
  port: number
  /** The region an `s3://` object is read from. Null for a public asset. */
  region?: string | null
  /**
   * Where the control plane answers, so a host that predates a domain move can
   * be told.
   *
   * GCP converges the environment separately. Only its guarded binary
   * policy verifies the selected API. `runner:update` rolls a release by hand and
   * never reads the stage's environment, so it has no address to enforce —
   * inventing one there would rewrite a host from a value nobody supplied.
   */
  apiUrl?: string | null
  /**
   * Where the collector accepts OTLP, so a host whose boot script wrote an
   * empty one can be told.
   *
   * Absent for the same two callers `apiUrl` is absent for, and for the same
   * reasons. Never empty: see `assertUnitEnvironment`.
   */
  otlpUrl?: string | null
  /** The fetch role's published HTTPS endpoint, when the stage deploys Secret Server. */
  secretServerUrl?: string | null
  /**
   * Which object store a volume is mounted from, or null where the boot script
   * writes no such key. The cloud's answer: only the GCP hosts carry gcsfuse,
   * and an AWS host that were handed one would disagree with its own boot
   * script forever.
   */
  volumeBackend?: string | null
  /**
   * The registry proxy's host, or null where the stage runs none. A host that
   * lacks it pulls a private image with no key for the proxy and is refused.
   */
  registryProxyHost?: string | null
  /** JSON map of additional Runner process settings, owned by stage configuration. */
  runnerEnv?: string
  /** Force an older binary over a newer one. A real rollback, asked for. */
  allowDowngrade?: boolean
  /** The preceding policy step can restart the unit before its health endpoint is ready. */
  requireServingVersion?: boolean
  /** Public portion of the GCE installer, ending before any host settings. */
  bootPrefix?: string
  /** Verified workflow run. Repeated OS Config evaluations share this identity. */
  proxyApplyRun?: string
}

/**
 * A manifest change triggers an upgrade even when the reported version stays
 * the same. Commit builds use their commit-specific archive name.
 *
 * The instance id is added by the provider, because a replaced host is also due
 * an upgrade.
 */
export const upgradeTrigger = (
  target: Pick<UpgradeTarget, 'identity' | 'kernel'> & { binary: Pick<RunnerBinary, 'tarballName' | 'release' | 'archiveSha'> },
): string => `${target.identity}:${target.binary.release?.pins?.manifest ?? target.binary.archiveSha ?? target.binary.tarballName}:${(target.kernel ?? CLOUD_RUNNER_KERNEL).sha256}`

/**
 * Never move a host backwards by accident.
 *
 * Ordering only means something between releases: two commits of one checkout
 * version are neither older nor newer than each other, so in build mode "install
 * this commit" can only mean install it. A host serving something newer than the
 * target is usually a deliberate hand-install, and silently reverting it during
 * an unrelated deploy is a nasty surprise — so it is refused, not reverted.
 *
 * `sort -V` orders release cores correctly (0.9.10 above 0.9.9) but gets
 * prereleases backwards, so semver's "a prerelease precedes its release" is
 * applied by hand. The target is always a stable X.Y.Z, so only the live side
 * can carry a suffix; build metadata is stripped because semver ignores it for
 * precedence — otherwise a release deploy would read `0.9.7+abc` as newer than
 * `0.9.7` and refuse to replace a dev build.
 */
const downgradeGuard = (source: RunnerBinary['source'], refused = 'exit 0'): string =>
  source === 'build'
    ? '# Build mode: no ordering to guard, the requested commit is the requested commit.\n'
    : `live_is_newer() {
  cur_core=\${CURRENT%%-*}
  cur_core=\${cur_core%%+*}
  tgt_core=\${TARGET%%-*}
  if [ "$cur_core" != "$tgt_core" ]; then
    [ "$(printf '%s\\n%s\\n' "$cur_core" "$tgt_core" | sort -V | tail -1)" = "$cur_core" ]
    return $?
  fi
  # Same core, so live is a prerelease or a build of the target — both of which
  # semver puts first, meaning they are due this upgrade.
  return 1
}

if [ "\${ALLOW_DOWNGRADE:-}" != "1" ] && live_is_newer; then
  echo "WARNING: live $CURRENT is newer than target $TARGET; refusing to downgrade (set ALLOW_DOWNGRADE=1 to force)"
  ${refused}
fi
`

/**
 * The script one host runs, as root, over whichever channel its cloud offers.
 *
 * Every value interpolated below is validated first, here rather than only at
 * the resolver: this text runs as root on a host that runs untrusted code, so
 * the module that emits it is the one that has to be sure.
 *
 * The order is the whole design and each step earns its place:
 *
 *   1. Bail out if the host is still bootstrapping. A freshly created instance
 *      reports `running` — all the engine waits for — long before cloud-init has
 *      installed the binary and written the unit, and its boot script installs
 *      this very identity. Swapping against a missing unit would fail and roll
 *      back a host that was coming up fine. Enabled or already active means
 *      the unit is managed; disabling autostart does not exempt a live runner
 *      from updates.
 *   2. Converge, don't reinstall. A host already serving the target is left
 *      completely alone, which is what makes running this on every deploy free
 *      of gratuitous restarts. Past step 1, an unreachable probe means
 *      installed-but-unhealthy — not skipped, because a swap is what repairs it.
 *   3. Download and verify BEFORE stopping the unit, so a failed or corrupt
 *      fetch never takes a runner down.
 *   4. Swap, start, and wait for the health route to report the target. The
 *      caller must not move to the next host until this one is actually serving
 *      the new binary, so process-alive is not a sufficient signal.
 *   5. Roll back on any failure in step 4 — the whole sequence is one guarded
 *      condition, because `set -e` exempts if-conditions and would otherwise
 *      abort before the rollback could run.
 */
const assertUpgradeTarget = (target: UpgradeTarget): void => {
  if (!BINARY_IDENTITY.test(target.identity)) {
    throw new RunnerUpgradeError(
      `the target identity must be X.Y.Z or X.Y.Z+<commit>; got ${JSON.stringify(target.identity)}`,
    )
  }
  if (!TARBALL_NAME.test(target.binary.tarballName)) {
    throw new RunnerUpgradeError(
      `the tarball name reaches an awk pattern and a shell; got ${JSON.stringify(target.binary.tarballName)}`,
    )
  }
  if (!Number.isInteger(target.port) || target.port < 1 || target.port > 65_535) {
    throw new RunnerUpgradeError(`the health port must be a whole number from 1 to 65535; got ${target.port}`)
  }
  assertUnitEnvironment(target)
}

/**
 * The values the unit environment is converged onto, checked wherever they are
 * given.
 *
 * All three reach a single-quoted assignment and an awk invocation that run as
 * root, which is the rule every other interpolated value in this module follows.
 *
 * Absent and empty are deliberately not one answer. Absent means a caller with
 * nothing to enforce — `runner:update`, which reads no stage environment — and
 * the key is then left out of the expected set entirely, so the host keeps
 * whatever it holds. Empty means the stage composed nothing, which is the very
 * state this convergence exists to repair: a host converged onto
 * `OTEL_EXPORTER_OTLP_ENDPOINT=` would be restarted onto the one value the
 * runner reads as "do not export" — the policy enforcing the bug. So an empty
 * value is refused here rather than shipped to a fleet.
 */
const assertUnitEnvironment = ({
  apiUrl,
  otlpUrl,
  secretServerUrl,
  volumeBackend,
  registryProxyHost,
}: Pick<UpgradeTarget, 'apiUrl' | 'otlpUrl' | 'secretServerUrl' | 'volumeBackend' | 'registryProxyHost'>): void => {
  if (apiUrl != null && !UNIT_ENV_URL.test(apiUrl)) {
    throw new RunnerUpgradeError(
      `the control plane's URL reaches a single-quoted assignment and an awk invocation that run as root, ` +
        `so it is checked here even though the stack composed it; got ${JSON.stringify(apiUrl)}`,
    )
  }
  if (otlpUrl != null && !UNIT_ENV_URL.test(otlpUrl)) {
    throw new RunnerUpgradeError(
      `the collector's URL reaches the same two places, and an empty one would converge the fleet onto ` +
        `the value that silences its exporter; got ${JSON.stringify(otlpUrl)}`,
    )
  }
  if (secretServerUrl != null && (!secretServerUrl.startsWith('https://') || !UNIT_ENV_URL.test(secretServerUrl))) {
    throw new RunnerUpgradeError('the Secret Server fetch URL must be an HTTPS endpoint')
  }
  if (volumeBackend != null && !VOLUME_BACKEND.test(volumeBackend)) {
    throw new RunnerUpgradeError(`the volume backend reaches the same two places; got ${JSON.stringify(volumeBackend)}`)
  }
  if (registryProxyHost != null && !REGISTRY_PROXY_HOST.test(registryProxyHost)) {
    throw new RunnerUpgradeError(
      `the registry proxy's host reaches the same two places; got ${JSON.stringify(registryProxyHost)}`,
    )
  }
}

/**
 * The identity of the fleet's data disks, as the control plane's online resize
 * needs it named on the host: the project and zone the disks live in, and every
 * host of the fleet — from which each host's own disk name follows by the one
 * rule the disks were created under, `runnerDataDiskNameFor`, so the pairing
 * between a host and a disk cannot be spelled a second time here.
 *
 * Carried as one object because the runner reports the three as one
 * `dataDiskRef` and omits the whole field when any part is missing: a host is
 * handed the identity in full or not at all, and never half of one.
 */
export type RunnerDataDiskIdentity = {
  project: string
  zone: string
  /** The stack's own names, which the disk-naming rule is derived from. */
  app: string
  stage: string
  /** Every host of the fleet, by its instance name. */
  hosts: readonly string[]
}

/**
 * The data-disk identity, checked wherever it is given.
 *
 * The project, the zone and every disk name reach the same two places the
 * addresses do — a single-quoted assignment and an awk invocation that run as
 * root — and the host names reach a `case` pattern as well, where a glob
 * character would not be a name that never matches but a pattern that matches
 * more than its own row.
 */
const assertDataDiskIdentity = ({ project, zone, hosts }: RunnerDataDiskIdentity): void => {
  if (!GCP_PROJECT.test(project)) {
    throw new RunnerUpgradeError(
      `the data disks' project reaches a single-quoted assignment and an awk invocation that run as root; ` +
        `got ${JSON.stringify(project)}`,
    )
  }
  if (!GCP_ZONE.test(zone)) {
    throw new RunnerUpgradeError(`the data disks' zone reaches the same two places; got ${JSON.stringify(zone)}`)
  }
  if (hosts.length === 0) {
    throw new RunnerUpgradeError('the data-disk identity names no hosts; a fleet runs at least one runner')
  }
  const seen = new Set<string>()
  for (const host of hosts) {
    if (!GCE_NAME.test(host)) {
      throw new RunnerUpgradeError(`a runner host reaches a case pattern a root shell runs; got ${JSON.stringify(host)}`)
    }
    if (seen.has(host)) {
      throw new RunnerUpgradeError(`${host} names two hosts of the fleet; a case cannot tell them apart`)
    }
    seen.add(host)
  }
}

/** What the host is and how to ask what it is serving. Both scripts open with it. */
const preamble = (target: UpgradeTarget): string => `set -euo pipefail
echo "${ON_HOST}"

TARGET="${target.identity}"
HEALTH="http://127.0.0.1:${target.port}/"
ALLOW_DOWNGRADE="${target.allowDowngrade ? '1' : ''}"

# The binary parses no CLI arguments, so there is no --version to ask. Of the
# places that do report one, this health route is the only one reachable here
# without a token: /info is auth-gated and the healthcheck service only pushes
# to the control plane. Empty output means the runner is not serving.
probe_identity() {
  curl -fsS --max-time 3 "$HEALTH" | sed -n 's/.*"version"[[:space:]]*:[[:space:]]*"\\([^"]*\\)".*/\\1/p'
}

`

// Record executable hashes only from a verified archive. Reuse the proof on
// periodic checks, but always rehash the serving process across readiness.
function servingProof(run: string, archive: string): string {
  if (!/^[1-9]\d*(?:\.[1-9]\d*)?$/.test(run) || !/^[a-f0-9]{64}$/.test(archive)) throw new Error('Invalid Runner Apply identity')
  return `PROOF=/usr/local/bin/boxlite-runner.verified
PENDING="$PROOF.pending-${run}-${archive}"
ARCHIVE_SHA=${archive}
[[ ! -e "$PENDING" ]] || { echo "Earlier swap failed or was interrupted in this Apply" >&2; exit 1; }
verify_live_runner() {
  local pid live
  pid=$(systemctl show --property=MainPID --value boxlite-runner) || return 1
  [[ "$pid" =~ ^[1-9][0-9]*$ && "$1" =~ ^[a-f0-9]{64}$ ]] || return 1
  live=$(sha256sum "/proc/$pid/exe") || return 1
  [[ "\${live%% *}" == "$1" && "/proc/$pid/exe" -ef /usr/local/bin/boxlite-runner &&
     "$(probe_identity)" == "$TARGET" && "$(systemctl show --property=MainPID --value boxlite-runner)" == "$pid" ]]
}
record_live_runner() {
  printf '%s %s\\n' "$ARCHIVE_SHA" "$1" > "$PROOF.new"
  mv -f "$PROOF.new" "$PROOF"
}
`
}

function guardedProof(target: UpgradeTarget) {
  if (!target.proxyApplyRun) return ''
  if (!target.apiUrl?.startsWith('https://')) throw new Error('Missing trusted Runner API address')
  const api = runnerApiUrl(target.apiUrl)
  const proof = servingProof(target.proxyApplyRun, target.binary.release?.pins?.archive.slice(7) ?? target.binary.archiveSha ?? '')
  // Assignment and environment can change during the archive download.
  // A keyless API still advertises the capability with a boolean false.
  return proof + `check_assignment() {
  local active
  active=$(curl -fsS --max-time 5 --noproxy '*' -H 'Metadata-Flavor: Google' http://metadata.google.internal/computeMetadata/v1/instance/attributes/${RUNNER_ASSIGNMENT})
  [[ "$active" == '${target.proxyApplyRun}' && "$(grep '^BOXLITE_API_URL=' ${RUNNER_ENV_FILE})" == 'BOXLITE_API_URL=${api}' ]] || exit 1
  curl -fsS --max-time 10 --noproxy '*' '${api}/v1/config' |
    python3 -c 'import json,sys; sys.exit(type(json.load(sys.stdin)["capabilities"]["outbound_proxy_registry_enabled"]) is not bool)'
}
check_assignment
`
}

/**
 * Steps 1 and 2: the two checks that mean there is nothing to do, ended however
 * the caller grades that.
 *
 * Three gradings share them, and each reads "nothing to do" as *in the desired
 * state*: a payload exits 0, an OS policy's `validate` exits 100 — which is what
 * keeps `enforce` off a host that is still bootstrapping or already serving the
 * target — and the binary half of a combined payload returns, so the unit
 * environment after it still runs. Passing the statement rather than a code is
 * what keeps one copy of the checks.
 */
const guards = (target: UpgradeTarget, satisfied: string, validatePolicy = false): string => `${target.bootPrefix ? verifyBootBeforeSwap(target.bootPrefix) : ''}${guardedProof(target)}if [ ! -x /usr/local/bin/boxlite-runner ] ||
  [ ! -f /etc/systemd/system/boxlite-runner.service ] ||
  { ! systemctl is-enabled --quiet boxlite-runner 2>/dev/null &&
    ! systemctl is-active --quiet boxlite-runner; }; then
  echo "still bootstrapping (binary or unit missing, or neither enabled nor active); the boot script installs $TARGET itself — nothing to do"
  ${target.proxyApplyRun ? 'exit 1' : satisfied}
fi

${target.binary.release ? registrySetup(target.binary.release) : ''}
CURRENT=$(probe_identity || true)
${target.requireServingVersion && target.binary.source === 'release' && !target.allowDowngrade ? `for attempt in {1..12}; do
  [ -z "$CURRENT" ] || break
  sleep 5
  CURRENT=$(probe_identity || true)
done
if [ -z "$CURRENT" ]; then
  # A saved version authorizes only a forward repair of the exact installed bytes.
  if [[ -f ${installedRunnerVersionFile} ]] &&
     read -r installed checksum < ${installedRunnerVersionFile} &&
     [[ "$installed" =~ ^[0-9]+\\.[0-9]+\\.[0-9]+(\\+[a-f0-9]{40})?$ && "$checksum" =~ ^[a-f0-9]{64}$ ]] &&
     actual=$(sha256sum /usr/local/bin/boxlite-runner) && [[ "\${actual%% *}" == "$checksum" ]] &&
     [[ "\${installed%%+*}" != "$TARGET" && "$(printf '%s\\n' "\${installed%%+*}" "$TARGET" | sort -V | tail -1)" == "$TARGET" ]]; then
    CURRENT="$installed"
  else
    echo "Cannot confirm the running Runner version or verify a forward repair; refusing to replace its binary" >&2
    exit 1
  fi
fi
` : ''}echo "current identity: \${CURRENT:-<not serving>}"
if [ "$CURRENT" = "$TARGET" ]${target.binary.release ? ` && [ "$(cat ${runnerDigestFile} 2>/dev/null)" = "$RUNNER_MANIFEST $RUNNER_ARCHIVE" ]` : ''}${validatePolicy ? ' && runner_kernel_matches' : ''}; then
  ${target.proxyApplyRun ? `if [[ ! -f "$PROOF" ]] || ! read -r archive expected < "$PROOF" ||
     [[ "$archive" != "$ARCHIVE_SHA" ]] || ! verify_live_runner "$expected"; then
    ${validatePolicy ? 'exit 101' : `WORK=$(mktemp -d)
    trap 'rm -rf "$WORK"' EXIT
    ${fetchVerifiedRunner(target.binary, 'upgrade', target.region)}
    tar -xzf "$WORK/runner.tar.gz" -C "$WORK"
    expected=$(sha256sum "$WORK/boxlite-runner")
    verify_live_runner "\${expected%% *}" || exit 1
    record_live_runner "\${expected%% *}"`}
  fi` : target.requireServingVersion ? `if [[ ! -f ${installedRunnerVersionFile} ]] ||
     ! installed_binary_hash=$(sha256sum /usr/local/bin/boxlite-runner) ||
     [[ "$(cat ${installedRunnerVersionFile} 2>/dev/null)" != "$CURRENT \${installed_binary_hash%% *}" ]]; then
    ${validatePolicy ? 'exit 101' : `(
    WORK=$(mktemp -d)
    trap 'rm -rf "$WORK"' EXIT
    ${fetchVerifiedRunner(target.binary, 'upgrade', target.region)}
    tar -xzf "$WORK/runner.tar.gz" -C "$WORK"
    expected_sha=$(sha256sum "$WORK/boxlite-runner")
    # Bind the verified archive bytes to the same live MainPID throughout the health check.
    pid=$(systemctl show --property=MainPID --value boxlite-runner)
    [[ "$pid" =~ ^[1-9][0-9]*$ ]] || exit 1
    executable="/proc/$pid/exe"
    binary_sha=$(sha256sum "$executable")
    if [[ "\${binary_sha%% *}" != "\${expected_sha%% *}" || "$(probe_identity || true)" != "$TARGET" || "$(systemctl show --property=MainPID --value boxlite-runner)" != "$pid" ||
          ! "$executable" -ef /usr/local/bin/boxlite-runner ]]; then
      echo "Cannot verify the serving Runner executable for installation record" >&2
      exit 1
    fi
    installed_identity="$TARGET"
    ${writeInstalledRunnerVersion}
    )`}
  fi` : ''}
  echo "already serving $TARGET; leaving the unit untouched"
  ${satisfied}
fi

`

/** Steps 3 to 5, in the shell's own grading: fall off the end, or exit 1. */
const swapSequence = (target: UpgradeTarget, refused = 'exit 0'): string => {
  const region = target.region ?? null
  return `${downgradeGuard(target.binary.source, target.proxyApplyRun ? 'exit 1' : refused)}
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
${fetchVerifiedRunner(target.binary, 'upgrade', region)}
tar -xzf "$WORK/runner.tar.gz" -C "$WORK"
test -x "$WORK/boxlite-runner" || { echo "FATAL: the tarball has no boxlite-runner binary" >&2; exit 1; }

${target.bootPrefix ? verifyBootBeforeSwap(target.bootPrefix) : ''}${target.proxyApplyRun ? 'check_assignment\n' : ''}# Back up the live binary so a failed swap or start can roll back.
HAD_PREVIOUS=false
if [ -x /usr/local/bin/boxlite-runner ]; then
  cp -a /usr/local/bin/boxlite-runner /usr/local/bin/boxlite-runner.bak
  HAD_PREVIOUS=true
fi
${target.proxyApplyRun ? `expected=$(sha256sum "$WORK/boxlite-runner")
# Only verified success clears the attempt. OS Config may retry before CI polls.
mkdir "$PENDING"
sync -f "$PENDING"
` : ''}rm -f ${runnerDigestFile}
systemctl stop boxlite-runner || true

wait_for_target() {
  for _ in $(seq 1 30); do
    [ "$(probe_identity || true)" = "$TARGET" ] && return 0
    sleep 2
  done
  return 1
}

if install -m 0755 "$WORK/boxlite-runner" /usr/local/bin/boxlite-runner \\
  && systemctl daemon-reload \\
  && systemctl start boxlite-runner \\
  && systemctl is-active --quiet boxlite-runner \\
  && wait_for_target${target.proxyApplyRun ? ' && verify_live_runner "${expected%% *}"' : ''}; then
  ${target.binary.release ? recordRunnerDigest : `installed_identity="$TARGET"\n${recordInstalledRunnerVersion}`}
  ${target.proxyApplyRun ? `record_live_runner "\${expected%% *}"
  rmdir "$PENDING"
` : ''}if [ "$HAD_PREVIOUS" = true ]; then rm -f /usr/local/bin/boxlite-runner.bak; fi
  echo "systemd unit: active"
  echo "new identity: $(probe_identity)"
else
  echo "upgrade failed; rolling back" >&2
  if [ "$HAD_PREVIOUS" = true ]; then
    mv -f /usr/local/bin/boxlite-runner.bak /usr/local/bin/boxlite-runner
    systemctl restart boxlite-runner || true
  fi
  journalctl -u boxlite-runner --no-pager -n 50 || true
  exit 1
fi
`
}

// Kernel convergence can restart the service after a successful binary swap.
function afterKernel(target: UpgradeTarget): string {
  if (!target.proxyApplyRun) return ''
  return `
(
${runnerInstallLock}
${preamble(target)}${guardedProof(target)}
read -r archive expected < "$PROOF"
[[ "$archive" == "$ARCHIVE_SHA" ]]
verify_live_runner "$expected"
)
`
}

export const renderUpgradePayload = (target: UpgradeTarget): string => {
  assertUpgradeTarget(target)
  return `set -euo pipefail
(
${runnerInstallLock}
${preamble(target)}${guards(target, 'exit 0')}${swapSequence(target)}
)
${kernelDeployment(target.kernel, target.port).enforce}${afterKernel(target)}`
}

/**
 * The same work as an OS policy's two scripts, graded by exit code.
 *
 * `validate` checks bootstrap readiness, runner identity and the kernel pin.
 * 100 means no work is due; 101 asks the agent to run `enforce`. Enforcement
 * rechecks the host before applying either the binary or kernel update.
 */
export type UpgradePolicyScripts = { validate: string; enforce: string }

/**
 * The interpreter, spelled in the file rather than named in the resource.
 *
 * `interpreter: SHELL` is `/bin/sh`, which on Ubuntu is dash: the very first
 * line of this payload — `set -euo pipefail` — is a bashism there, and dash
 * answers `Illegal option -o pipefail` with exit 2. To the agent that is
 * neither 100 nor 101 but an execution error, so the host reports UNKNOWN and
 * nothing is ever attempted. `NONE` runs the file itself, which is what makes
 * this line the one that chooses the shell.
 */
const SHEBANG = '#!/bin/bash\n'

export const renderPolicyScripts = (target: UpgradeTarget): UpgradePolicyScripts => {
  assertUpgradeTarget(target)
  return {
    validate: `${SHEBANG}${preamble(target)}${target.proxyApplyRun ? runnerInstallLock + '\n' : ''}${kernelDeployment(target.kernel, target.port).setup}${guards(target, 'exit 100', true)}echo "runner binary or kernel needs updating"
exit 101
`,
    /*
     * The payload verbatim, in its own shell, with only its final status
     * translated.
     *
     * Re-grading it line by line would mean teaching `verifyAgainstManifest`
     * and the downgrade guard — both shared with the boot script, where 0 and 1
     * are exactly right — a second vocabulary. A heredoc keeps one copy of the
     * work and one place where 0 becomes 100.
     */
    enforce: `${SHEBANG}set -u
bash <<'BOXLITE_RUNNER_UPGRADE'
${renderUpgradePayload(target)}
BOXLITE_RUNNER_UPGRADE
status=$?
if [ "$status" -eq 0 ]; then exit 100; fi
exit 101
`,
  }
}

/**
 * The unit environment a host must converge on, for the keys a deploy moves.
 *
 * `BOXLITE_API_URL` and `OTEL_EXPORTER_OTLP_ENDPOINT` are written by the boot
 * script from `api.address` and the collector's own URL, and nothing changes
 * them afterwards: the script that wrote them is in `ignoreChanges` on
 * both clouds — `userDataBase64` on AWS, `metadataStartupScript` on GCP — and a
 * `protect: true` instance is never replaced. So a stage that changes its
 * domain leaves every existing host calling a name that no longer resolves, and
 * a stage whose hosts were created before it had a collector leaves them with
 * an empty endpoint, which the runner reads as "do not export" and which no
 * redeploy can reach.
 *
 * `REGISTRY_PROXY_HOST` is here for the same reason: a host booted before the
 * stage ran a registry proxy has no key for it, and nothing else would give it
 * one.
 *
 * The work is here, once, because two transports and one desired-state engine
 * all need it and none of them may disagree about what "converged" means. The
 * restart is the cost and it is not hidden: boxes on the host take it, which is
 * why nothing runs until the two checks above say the file actually disagrees.
 */
export const unitEnvironmentBlock = ({
  apiUrl,
  otlpUrl,
  secretServerUrl,
  volumeBackend,
  registryProxyHost,
  runnerEnv,
  dataDiskIdentity = null,
  secretFetchInstanceIds,
}: Pick<UpgradeTarget, 'otlpUrl' | 'secretServerUrl' | 'volumeBackend' | 'registryProxyHost' | 'runnerEnv'> & {
  apiUrl: string
  /**
   * The fleet's data-disk identity, or null where the cloud's runners keep box
   * state on the root disk and have no disk to name. Only the GCP policy names
   * one: the transports that carry a whole host payload read no stage
   * environment, so a host payload has nothing to select the row with.
   */
  dataDiskIdentity?: RunnerDataDiskIdentity | null
  secretFetchInstanceIds?: readonly string[] | null
}): string => {
  assertUnitEnvironment({ apiUrl, otlpUrl, secretServerUrl, volumeBackend, registryProxyHost })
  if (dataDiskIdentity) assertDataDiskIdentity(dataDiskIdentity)
  if (secretFetchInstanceIds && !secretServerUrl) throw new RunnerUpgradeError('Runner enrollment requires a fetch URL')
  const enrollment = secretFetchInstanceIds && secretServerUrl
    ? enrolledInstanceEnvironment(secretFetchInstanceIds, secretServerUrl)
    : ''
  const reserved = secretServerUrl ? ['SECRET_SERVER_URL'] : []
  if (secretFetchInstanceIds) reserved.push(SECRET_FETCH_INSTANCE_ID)
  const custom = renderRunnerEnvironment(runnerEnv, reserved)
  // An array, so an optional key is absent rather than empty: an AWS host's
  // boot script writes no backend, a caller that supplied no collector has no
  // endpoint to enforce, and a stage without a registry proxy has no host to
  // pin. Pinning any of them as a blank line would leave every such host
  // disagreeing with itself forever, or restart it onto nothing.
  // Verbatim, unlike the address: the boot script writes these as they stand.
  const expected = [
    `'BOXLITE_API_URL=${runnerApiUrl(apiUrl)}'`,
    ...(otlpUrl ? [`'OTEL_EXPORTER_OTLP_ENDPOINT=${otlpUrl}'`] : []),
    ...(secretServerUrl && !enrollment ? [`'SECRET_SERVER_URL=${secretServerUrl}'`] : []),
    ...(volumeBackend ? [`'VOLUME_STORAGE_BACKEND=${volumeBackend}'`] : []),
    ...(registryProxyHost ? [`'REGISTRY_PROXY_HOST=${registryProxyHost}'`] : []),
    ...(dataDiskIdentity ? [`'GCP_PROJECT_ID=${dataDiskIdentity.project}'`, `'GCP_ZONE=${dataDiskIdentity.zone}'`] : []),
  ].join(' ')
  /*
   * Prefixed names, because this block is concatenated after the binary half,
   * whose own `EXPECTED` holds the manifest digest — two meanings under one
   * name in one script is a payload that reads correctly and converges the
   * wrong thing.
   *
   * The path takes an override so the rewrite can be executed by a test rather
   * than only matched as text: the shell is what runs on the host, and a
   * pattern asserted against it proves nothing about what it does. Nothing sets
   * that variable anywhere — an OS policy and an SSM command each start from a
   * clean environment, so the default is what every host uses.
   */
  /*
   * This host's own data disk, named by the one rule the disks were created
   * under. Selected by the host's own name — the metadata server's, overridable
   * so a test can be a host — because one policy serves a batch and the table
   * below holds the whole fleet: the row a host reads is the row that says
   * which disk it may report, and a host reading another row would point the
   * control plane at another host's disk. A name the table does not hold is
   * refused rather than defaulted, so the policy reports it instead of a
   * runner quietly reporting no disk at all.
   */
  const dataDisk = dataDiskIdentity
    ? `
UNIT_HOST_NAME="\${BOXLITE_RUNNER_HOST_NAME:-$(curl -fsS -H "Metadata-Flavor: Google" --max-time 5 http://metadata.google.internal/computeMetadata/v1/instance/name)}"
case "$UNIT_HOST_NAME" in
${dataDiskIdentity.hosts
  .map(
    (host) =>
      `  ${host}) runner_data_disk='${runnerDataDiskNameFor({ app: dataDiskIdentity.app, stage: dataDiskIdentity.stage, host })}' ;;`,
  )
  .join('\n')}
  *)
    echo "FATAL: $UNIT_HOST_NAME is not one of this stage's runner hosts; refusing to name a data disk" >&2
    exit 1
    ;;
esac
UNIT_ENV_EXPECTED+=("RUNNER_DATA_DISK_NAME=$runner_data_disk")
`
    : ''
  return `UNIT_ENV_FILE="\${BOXLITE_RUNNER_ENV_FILE:-${RUNNER_ENV_FILE}}"
UNIT_ENV_EXPECTED=(${expected})
${enrollment}
${dataDisk}
UNIT_ENV_CUSTOM="$(printf '%s' '${Buffer.from(custom.block).toString('base64')}' | base64 -d)"
UNIT_ENV_KEYS='${custom.keys.join(' ')}'

# Extract the managed block or its complement. Invalid boundaries fail closed;
# newly managed names outside the block are migrated, never left to resurface.
custom_unit_environment() {
  awk -v mode="$1" -v keys="$UNIT_ENV_KEYS" -v begin='${RUNNER_ENV_BEGIN}' -v end='${RUNNER_ENV_END}' '
    BEGIN { count = split(keys, names, " "); for (i = 1; i <= count; i++) owned[names[i]] = 1 }
    $0 == begin { if (inside || seen++) exit 2; inside = 1; if (mode == "block") print; next }
    $0 == end { if (!inside) exit 2; inside = 0; if (mode == "block") print; next }
    inside { if (mode == "block") print; next }
    {
      key = $0; sub(/=.*/, "", key); gsub(/^[ \\t]+|[ \\t]+$/, "", key)
      if (key in owned) { if (mode == "block") exit 2; next }
      if (mode == "rest") print
    }
    END { if (inside) exit 2 }
  ' "$UNIT_ENV_FILE"
}

unit_environment_matches() {
  local line current
  for line in "\${UNIT_ENV_EXPECTED[@]}"; do
    grep -qxF "$line" "$UNIT_ENV_FILE" || return 1
  done
  current="$(custom_unit_environment block)" || return 1
  [ "$current" = "$UNIT_ENV_CUSTOM" ]
}

# Bail out as settled while a host is still bootstrapping: the boot script
# writes this file itself, and enforcing against a file that does not exist yet
# would restart a unit that has not started once. A disabled but active runner
# still needs its environment converged.
unit_bootstrapping() {
  [ ! -f "$UNIT_ENV_FILE" ] ||
    { ! systemctl is-enabled --quiet boxlite-runner 2>/dev/null &&
      ! systemctl is-active --quiet boxlite-runner; }
}

unit_environment_settled() {
  ${enrollment ? 'enrollment_matches && [ ! -e "$FETCH_FILE.pending" ] || return 1' : ''}
  if unit_bootstrapping; then
    echo "still bootstrapping; the boot script writes $UNIT_ENV_FILE itself — nothing to do"
    return 0
  fi
  if unit_environment_matches; then
    echo "already pointed at the current control plane, with the keys this cloud writes"
    return 0
  fi
  return 1
}

# Rewrite each key the file names, in place, and append the ones it does not.
# One awk pass per key does both and keeps the order, and the value travels as a
# variable rather than inside the program — an address carrying a pipe or an
# ampersand would be a sed expression that rewrote something else. Called from a
# condition, so a failure returns here rather than ending the script with the
# backup still on disk.
rewrite_unit_environment() {
  local line key next
  next="$UNIT_ENV_FILE.next"
  for line in "\${UNIT_ENV_EXPECTED[@]}"; do
    key="\${line%%=*}"
    # In a subshell with a tight umask: this file holds the whole environment,
    # token included, for as long as the rewrite takes — at the default umask
    # that is a world-readable copy of it, however briefly.
    if ! (umask 077; awk -v key="$key" -v line="$line" '
      $0 ~ "^" key "=" { print line; found = 1; next }
      { print }
      END { if (!found) print line }
    ' "$UNIT_ENV_FILE" > "$next"); then
      rm -f "$next"
      return 1
    fi
    # Written back into the file rather than renamed over it. The boot script
    # ends with chmod 640 because this carries BOXLITE_RUNNER_TOKEN, and a
    # rename would put the umask's mode on it instead — 644 under the default,
    # which is the token readable by every account on the host. Truncating the
    # original keeps its mode, its owner and its inode.
    if ! cat "$next" > "$UNIT_ENV_FILE"; then
      rm -f "$next"
      return 1
    fi
    rm -f "$next"
  done
  if ! (umask 077; custom_unit_environment rest > "$next"); then
    rm -f "$next"
    return 1
  fi
  if [ -n "$UNIT_ENV_CUSTOM" ]; then
    if ! printf '%s\\n' "$UNIT_ENV_CUSTOM" >> "$next"; then rm -f "$next"; return 1; fi
  fi
  if ! cat "$next" > "$UNIT_ENV_FILE"; then rm -f "$next"; return 1; fi
  rm -f "$next"
}

converge_unit_environment() {
  if unit_environment_settled; then return 0; fi
  ${enrollment ? `install_enrollment
  if unit_bootstrapping || { [[ "$(cat "$FETCH_FILE.pending")" = reload ]] &&
    unit_environment_matches && running_with_fetch_url; }; then
    rm -f "$FETCH_FILE.pending"
    return 0
  fi
  # A retry must finish activating any changes made to runner.env below.
  printf 'restart\\n' > "$FETCH_FILE.pending"` : ''}
  # The copy carries BOXLITE_RUNNER_TOKEN, so it is removed on every path out.
  cp -a "$UNIT_ENV_FILE" "$UNIT_ENV_FILE.bak"
  if ! rewrite_unit_environment || ! unit_environment_matches; then
    echo "rewrite did not take; restoring" >&2
    mv "$UNIT_ENV_FILE.bak" "$UNIT_ENV_FILE"
    return 1
  fi
  rm -f "$UNIT_ENV_FILE.bak"
  echo "the unit environment named something this stage no longer serves; rewritten"
  systemctl restart boxlite-runner
  ${enrollment ? 'rm -f "$FETCH_FILE.pending"' : ''}
}
`
}

/**
 * The same convergence, as the two scripts an OS policy grades by exit code.
 *
 * GCP's half. Declared as desired state for the same reason the binary is, and
 * carried by the same assignment so one host moves at a time: an OS policy is
 * project IAM, where ssh would need a POSIX identity an account outside the
 * instance's organization cannot be granted. What it converges, and why a host
 * cannot be told any other way, is above `unitEnvironmentBlock`.
 */
export const renderUnitEnvironmentPolicyScripts = (
  target: Parameters<typeof unitEnvironmentBlock>[0],
): UpgradePolicyScripts => {
  const block = `set -euo pipefail
${unitEnvironmentBlock(target)}`
  return {
    validate: `${SHEBANG}${block}
if unit_environment_settled; then exit 100; fi
echo "the unit environment names something this stage no longer serves"
exit 101
`,
    /*
     * The same block, in its own shell, with only its final status translated —
     * the shape the binary's `enforce` already uses, and for the same reason: a
     * second grading of the same work is a second place for the two to drift.
     */
    enforce: `${SHEBANG}set -u
bash <<'BOXLITE_RUNNER_UNIT_ENV'
${block}
converge_unit_environment
BOXLITE_RUNNER_UNIT_ENV
status=$?
if [ "$status" -eq 0 ]; then exit 100; fi
exit 101
`,
  }
}

/**
 * Everything one command has to do to a host, for the transports that send one.
 *
 * SSM and ssh converge the binary, optional unit environment and kernel in one
 * command per host, keeping restarts on the host whose turn it is. The binary
 * guard returns from its function so an unchanged identity still lets the
 * environment and kernel converge.
 */
export const renderHostConvergence = (target: UpgradeTarget): string => {
  assertUpgradeTarget(target)
  const binary = `upgrade_binary() (
${runnerInstallLock}
${guards(target, 'return 0')}${swapSequence(target, 'return 0')})
`
  const environment = target.apiUrl
    ? `${unitEnvironmentBlock({
        apiUrl: target.apiUrl,
        otlpUrl: target.otlpUrl,
        secretServerUrl: target.secretServerUrl,
        volumeBackend: target.volumeBackend,
        registryProxyHost: target.registryProxyHost,
        runnerEnv: target.runnerEnv,
      })}
converge_unit_environment
`
    : ''
  return `${preamble(target)}${binary}upgrade_binary
${environment}
${kernelDeployment(target.kernel, target.port).enforce}`
}

/**
 * The payload as the launcher receives it: base64, so it is one shell token.
 *
 * Handed over encoded rather than quote-escaped because both transports put it
 * inside another command line — SSM's `commands=[...]` shorthand and ssh's
 * remote command — and a multi-line script with shell metacharacters in it does
 * not survive either intact.
 */
export const encodeUpgradePayload = (target: UpgradeTarget): string =>
  Buffer.from(renderHostConvergence(target)).toString('base64')
