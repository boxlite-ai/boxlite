/*
 * How a new runner binary reaches a host that already exists.
 *
 * GCP publishes mutable startup metadata for the next boot. Existing processes
 * need a live update on both clouds. Verify the systemd executable against the
 * selected release and replace it in place when necessary, keeping the VM up.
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

import { RUNNER_ENV_FILE, runnerApiUrl } from './runner-boot.ts'
import { enrolledInstanceEnvironment, SECRET_FETCH_INSTANCE_ID } from './runner-enrollment.ts'
import { CLOUD_RUNNER_KERNEL, kernelDeployment } from './runner-kernel.ts'
import { renderRunnerEnvironment, RUNNER_ENV_BEGIN, RUNNER_ENV_END } from './runner-environment.ts'
import { dirname } from 'node:path'
import { fileURLToPath } from 'node:url'
import { verifiedInstalledVersion, liveIsNewer, registrySetup, runnerInstallLock, recordRunnerDigest, runnerDigestFile, installedRunnerVersionFile, recordInstalledRunnerVersion, writeInstalledRunnerVersion } from './runner-registry.ts'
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
   * Absent for two kinds of caller, and for different reasons. The OS-policy
   * renderers describe the binary alone, because GCP converges the environment
   * through a resource of its own. `runner:update` rolls a release by hand and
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
  boxMetricsEnabled?: boolean
  /** Force an older binary over a newer one. A real rollback, asked for. */
  allowDowngrade?: boolean
  /** Confirm previously fetched GCE startup scripts have finished before retiring their grant. */
  waitForStartup?: boolean
  /** The preceding policy step can restart the unit before its health endpoint is ready. */
  requireServingVersion?: boolean
}

/**
 * A manifest change triggers an upgrade even when the reported version stays
 * the same. Commit builds use their commit-specific archive name.
 *
 * The instance id is added by the provider, because a replaced host is also due
 * an upgrade.
 */
export const upgradeTrigger = (
  target: Pick<UpgradeTarget, 'identity' | 'kernel'> & { binary: Pick<RunnerBinary, 'tarballName' | 'release'> },
): string => `${target.identity}:${target.binary.release?.pins?.manifest ?? target.binary.tarballName}:${(target.kernel ?? CLOUD_RUNNER_KERNEL).sha256}`

/**
 * Never move a host backwards by accident.
 *
 * Ordering only means something between releases: two commits of one checkout
 * version are neither older nor newer than each other, so in build mode "install
 * this commit" can only mean install it. Boot can replace the executable while
 * the old process is still serving. Protect both the live version and the
 * version verified against the file under the installation lock.
 *
 * `sort -V` orders release cores correctly (0.9.10 above 0.9.9) but gets
 * prereleases backwards, so semver's "a prerelease precedes its release" is
 * applied by hand. The target is always a stable X.Y.Z. Ignore build metadata
 * so a release can replace a dev build of the same version.
 */
const downgradeGuard = (source: RunnerBinary['source'], refused = 'exit 0'): string =>
  source === 'build'
    ? '# Build mode: no ordering to guard, the requested commit is the requested commit.\n'
    : `${liveIsNewer}

if [ "\${ALLOW_DOWNGRADE:-}" != "1" ]; then
  if live_is_newer; then
    echo "WARNING: live $CURRENT is newer than target $TARGET; refusing to downgrade (set ALLOW_DOWNGRADE=1 to force)"
    ${refused}
  fi
  if installed=$(read_installed_version) && CURRENT="$installed" live_is_newer; then
    echo "WARNING: installed $installed is newer than target $TARGET; refusing to downgrade (set ALLOW_DOWNGRADE=1 to force)"
    ${refused}
  fi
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

const matchesRelease = (hash: string) =>
  `[[ "$(cat ${runnerDigestFile} 2>/dev/null)" == "$RUNNER_MANIFEST $RUNNER_ARCHIVE ${hash}" ]]`

/** Missing unit files and systemctl errors do not prove that the Runner is stopped. */
function confirmInactiveInstallation(target: UpgradeTarget): string {
  return `if [[ ! -x /usr/local/bin/boxlite-runner ]] || ! record=$(read_installed_record) || [[ "\${record%% *}" != "$TARGET" ]]; then
    echo "Cannot verify the requested Runner $TARGET on disk for an inactive or uninitialized service" >&2
    exit 1
  fi
  state=$(systemctl show --property=ActiveState,UnitFileState boxlite-runner) || exit 1
  if [[ ! -f /etc/systemd/system/boxlite-runner.service ]] ||
     ! grep -qx 'ActiveState=inactive' <<< "$state" || ! grep -qx 'UnitFileState=disabled' <<< "$state"; then
    echo "Cannot confirm that the Runner is disabled and inactive" >&2
    exit 1
  fi
  ${target.binary.release ? `${registrySetup(target.binary.release)}
  if ! ${matchesRelease('${record#* }')}; then
    echo "Cannot verify the requested Runner release digests on disk for $TARGET" >&2
    exit 1
  fi` : ''}
  echo "Verified installed Runner $TARGET on disk"`
}

// Bind the executable hash to the same MainPID across the health probe.
const readServingExecutable = `read_serving_executable() {
  local pid
  pid=$(systemctl show --property=MainPID --value boxlite-runner) || return 1
  [[ "$pid" =~ ^[1-9][0-9]*$ ]] || { echo 'Cannot verify Runner MainPID' >&2; return 1; }
  executable="/proc/$pid/exe"
  binary_sha=$(sha256sum "$executable") || return 1
  if [[ "$(probe_identity || true)" != "$TARGET" || "$(systemctl show --property=MainPID --value boxlite-runner)" != "$pid" ]]; then
    echo 'Runner identity changed while verifying the running executable' >&2
    return 1
  fi
}`

// The installation lock covers the verified archive, the on-disk check and the record write.
function repairServingRecord(target: UpgradeTarget, enrolled: boolean): string {
  // The selected pins plus a damaged receipt authorize repair only on the verified installed file.
  const selected = `"$(cat ${runnerDigestFile} 2>/dev/null)" == "$RUNNER_MANIFEST $RUNNER_ARCHIVE "*`
  const reject = 'echo "Cannot verify the serving Runner executable for installation record" >&2; exit 1'
  const checkInode = enrolled ? `if [[ ${target.binary.release ? selected + ' && ' : ''}! "$executable" -ef /usr/local/bin/boxlite-runner ]]; then
      ${reject}
    fi` : ''
  const rejectDrift = target.binary.release ? `if [[ "\${disk_sha%% *}" != "\${expected_sha%% *}" && ${selected} ]]; then
  ${reject}
fi` : reject
  return `expected_sha=$(sha256sum "$WORK/boxlite-runner")
disk_sha=$(sha256sum /usr/local/bin/boxlite-runner)
if [[ "\${disk_sha%% *}" == "\${expected_sha%% *}" ]]; then
  read_serving_executable
  if [[ "\${binary_sha%% *}" == "\${expected_sha%% *}" ]]; then
    ${checkInode}
    installed_identity="$TARGET"
    ${target.binary.release ? recordRunnerDigest : writeInstalledRunnerVersion}
    exit 0
  fi
fi
${enrolled ? rejectDrift : ''}
echo "Runner executable differs from verified release; replacing it"`
}

type PolicyPhase = 'validate' | 'enforce'

function servingVersion(target: UpgradeTarget): string {
  if (!target.requireServingVersion || target.binary.source !== 'release' || target.allowDowngrade) return ''
  return `for attempt in {1..12}; do
  [ -z "$CURRENT" ] || break
  sleep 5
  CURRENT=$(probe_identity || true)
done
if [ -z "$CURRENT" ]; then
  # A saved version authorizes only a forward repair of the exact installed bytes.
  if installed=$(read_installed_version) &&
     [[ "\${installed%%+*}" != "$TARGET" && "$(printf '%s\\n' "\${installed%%+*}" "$TARGET" | sort -V | tail -1)" == "$TARGET" ]]; then
    CURRENT="$installed"
  else
    echo "Cannot confirm the running Runner version or verify a forward repair; refusing to replace its binary" >&2
    exit 1
  fi
fi
`
}

/** A satisfied payload exits 0, validation exits 100, and combined convergence continues with the unit. */
function guards(target: UpgradeTarget, satisfied: string, policy?: PolicyPhase): string {
  const rollback = Boolean(policy && target.allowDowngrade)
  const confirmStartup = rollback || Boolean(policy && target.waitForStartup)
  const verifyProcess = rollback || Boolean(target.binary.release)
  const enrolled = target.requireServingVersion && !rollback
  const matches = ['[ "$CURRENT" = "$TARGET" ]']
  if (rollback) {
    matches.push('record=$(read_installed_record)', '[[ "${record%% *}" == "$TARGET" ]]', 'installed_binary_hash="${record#* }"')
  } else if (enrolled || target.binary.release) {
    matches.push('installed_binary_hash=$(sha256sum /usr/local/bin/boxlite-runner)')
  }
  if (enrolled) matches.push(`[[ -f ${installedRunnerVersionFile} && "$(cat ${installedRunnerVersionFile} 2>/dev/null)" == "$CURRENT \${installed_binary_hash%% *}" ]]`)
  if (target.binary.release) matches.push(matchesRelease('${installed_binary_hash%% *}'))
  if (policy === 'validate') matches.push('runner_kernel_matches')
  const done = `echo "already serving $TARGET; leaving the unit untouched"
    ${satisfied}`
  const activeWithoutUnit = policy && target.binary.release ? `if systemctl is-active --quiet boxlite-runner ||
     [[ "$(systemctl show --property=MainPID --value boxlite-runner)" =~ ^[1-9][0-9]*$ ]]; then
    echo 'Cannot verify active Runner without its installed binary and service unit' >&2
    exit 1
  fi
  ` : ''
  const inactive = confirmStartup ? confirmInactiveInstallation(target) :
    activeWithoutUnit + 'echo "still bootstrapping (binary or unit missing, or neither enabled nor active); the boot script installs $TARGET itself — nothing to do"'

  const readRecord = confirmStartup || (target.binary.source === 'release' && (enrolled || policy !== 'validate'))
  return `${verifyProcess || enrolled ? readServingExecutable + '\n' : ''}${readRecord ? verifiedInstalledVersion + '\n' : ''}if [ ! -x /usr/local/bin/boxlite-runner ] ||
  [ ! -f /etc/systemd/system/boxlite-runner.service ] ||
  { ! systemctl is-enabled --quiet boxlite-runner 2>/dev/null &&
    ! systemctl is-active --quiet boxlite-runner; }; then
  ${inactive}
  ${satisfied}
fi

${target.binary.release ? registrySetup(target.binary.release) : ''}
CURRENT=$(probe_identity || true)
${servingVersion(target)}echo "current identity: \${CURRENT:-<not serving>}"
if ${matches.join(' && ')}; then
  ${verifyProcess ? `read_serving_executable
  if [[ "\${binary_sha%% *}" == "\${installed_binary_hash%% *}" ]]; then
    ${done}
  fi` : done}
fi

`
}

/** Steps 3 to 5, in the shell's own grading: fall off the end, or exit 1. */
const swapSequence = (target: UpgradeTarget, refused = 'exit 0', policy?: 'enforce'): string => {
  const region = target.region ?? null
  const rollback = policy && target.allowDowngrade
  const enrolled = Boolean(target.requireServingVersion && !rollback)
  const verifyProcess = target.binary.release || rollback
  return `${downgradeGuard(target.binary.source, refused)}
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
${fetchVerifiedRunner(target.binary, 'upgrade', region)}
tar -xzf "$WORK/runner.tar.gz" -C "$WORK"
${verifyProcess || enrolled ? `if [[ "$CURRENT" == "$TARGET" ]]; then
  ${repairServingRecord(target, enrolled)}
fi
` : ''}test -x "$WORK/boxlite-runner" || { echo "FATAL: the tarball has no boxlite-runner binary" >&2; exit 1; }

# Back up the live binary so a failed swap or start can roll back.
HAD_PREVIOUS=false
if [ -x /usr/local/bin/boxlite-runner ]; then
  cp -a /usr/local/bin/boxlite-runner /usr/local/bin/boxlite-runner.bak
  HAD_PREVIOUS=true
fi
rm -f ${runnerDigestFile}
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
  && wait_for_target${verifyProcess ? ` \\
  && read_serving_executable \\
  && expected_sha=$(sha256sum "$WORK/boxlite-runner") \\
  && [[ "\${binary_sha%% *}" == "\${expected_sha%% *}" ]]` : ''}; then
  ${target.binary.release ? recordRunnerDigest : `installed_identity="$TARGET"\n${recordInstalledRunnerVersion}`}
  if [ "$HAD_PREVIOUS" = true ]; then rm -f /usr/local/bin/boxlite-runner.bak; fi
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

export const renderUpgradePayload = (target: UpgradeTarget, policy?: 'enforce'): string => {
  assertUpgradeTarget(target)
  return `set -euo pipefail
(
${runnerInstallLock}
${preamble(target)}${guards(target, 'exit 0', policy)}${swapSequence(target, 'exit 0', policy)}
)
${kernelDeployment(target.kernel, target.port).enforce}`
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

// A fetched script can wait in APT before it acquires the installation lock.
const waitForGcpStartup = `wait_for_gcp_startup() {
  local waited status field value load kind result active sub exited
  for ((waited=0; waited<=600; waited+=5)); do
    status=$(systemctl show --property=LoadState,Type,ActiveState,SubState,Result,ExecMainExitTimestampMonotonic google-startup-scripts.service) || break
    load= kind= result= active= sub= exited=
    while IFS='=' read -r field value; do
      case "$field" in
        LoadState) load=$value ;;
        Type) kind=$value ;;
        Result) result=$value ;;
        ActiveState) active=$value ;;
        SubState) sub=$value ;;
        ExecMainExitTimestampMonotonic) exited=$value ;;
      esac
    done <<< "$status"
    [[ $load == loaded && $kind == oneshot && $result == success ]] || break
    case "$active/$sub" in
      inactive/dead|active/exited)
        # Before the first run this boot, systemd reports success with no recorded exit.
        if [[ $exited =~ ^[1-9][0-9]*$ ]]; then return 0; fi
        [[ $exited == 0 ]] || break
        ;;
      activating/*) ;;
      *) break ;;
    esac
    if (( waited == 600 )); then break; fi
    sleep 5 || break
  done
  echo 'Cannot confirm google-startup-scripts.service finished before Runner verification' >&2
  return 1
}
wait_for_gcp_startup || exit 1
`

export const renderPolicyScripts = (target: UpgradeTarget): UpgradePolicyScripts => {
  assertUpgradeTarget(target)
  const startup = target.allowDowngrade || target.waitForStartup ? waitForGcpStartup : ''
  return {
    validate: `${SHEBANG}${startup}${startup || target.binary.release ? runnerInstallLock + '\n' : ''}${preamble(target)}${kernelDeployment(target.kernel, target.port).setup}${guards(target, 'exit 100', 'validate')}echo "runner binary or kernel needs updating"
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
    enforce: `${SHEBANG}${startup}set -u
bash <<'BOXLITE_RUNNER_UPGRADE'
${renderUpgradePayload(target, 'enforce')}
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
 * Boot writes the initial API, collector and registry addresses. The policy
 * converges the running unit when those addresses change between boots.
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
  cloudScope,
  boxMetricsEnabled,
  dataDiskIdentity = null,
  secretFetchInstanceIds,
}: Pick<UpgradeTarget, 'otlpUrl' | 'secretServerUrl' | 'volumeBackend' | 'registryProxyHost' | 'runnerEnv' | 'boxMetricsEnabled'> & {
  apiUrl: string
  cloudScope?: string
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
  if (cloudScope !== undefined && !/^[A-Za-z0-9_-]+$/.test(cloudScope)) throw new RunnerUpgradeError('Invalid GCP network scope')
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
    ...(boxMetricsEnabled && otlpUrl
      ? [`'BOX_METRICS_ENDPOINT=${otlpUrl}'`, `'BOXLITE_RUNTIME_LOGS_COLLECTOR_URL=${otlpUrl}'`]
      : []),
    ...(secretServerUrl && !enrollment ? [`'SECRET_SERVER_URL=${secretServerUrl}'`] : []),
    ...(volumeBackend ? [`'VOLUME_STORAGE_BACKEND=${volumeBackend}'`] : []),
    ...(registryProxyHost ? [`'REGISTRY_PROXY_HOST=${registryProxyHost}'`] : []),
    ...(cloudScope ? [`'BOXLITE_GCP_NETWORK=${cloudScope}'`] : []),
    ...(dataDiskIdentity ? [`'GCP_PROJECT_ID=${dataDiskIdentity.project}'`, `'GCP_ZONE=${dataDiskIdentity.zone}'`] : []),
  ].join(' ')
  const absent =
    boxMetricsEnabled === false || (boxMetricsEnabled && !otlpUrl)
      ? ["'BOX_METRICS_ENDPOINT'", "'BOXLITE_RUNTIME_LOGS_COLLECTOR_URL'"]
      : []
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
UNIT_ENV_ABSENT=(${absent.join(' ')})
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
  local line key current
  for line in "\${UNIT_ENV_EXPECTED[@]}"; do
    grep -qxF "$line" "$UNIT_ENV_FILE" || return 1
  done
  for key in \${UNIT_ENV_ABSENT[@]+"\${UNIT_ENV_ABSENT[@]}"}; do
    grep -qE "^\${key}=.+" "$UNIT_ENV_FILE" && return 1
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
  for key in \${UNIT_ENV_ABSENT[@]+"\${UNIT_ENV_ABSENT[@]}"}; do
    if ! (umask 077; awk -v key="$key" '
      $0 ~ "^" key "=" { next }
      { print }
    ' "$UNIT_ENV_FILE" > "$next"); then
      rm -f "$next"
      return 1
    fi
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
        boxMetricsEnabled: target.boxMetricsEnabled,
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
