/*
 * What a runner host runs at boot, written once for both clouds.
 *
 * The script is the same shape everywhere, because what it does is the same
 * everywhere: install what a box needs, fetch the runner binary, refuse to
 * install it unless the checksum matches, and hand it to systemd. Five things
 * genuinely differ, and they are the five hooks below — where the host learns
 * its own address, how a private registry credential is fetched, what mounts a
 * volume, which disk box state is kept on, and what has to be done in the guest
 * to reach `/dev/kvm`.
 *
 * The last one is the reason this file is not simply AWS's script with a couple
 * of substitutions. On AWS nested virtualization is an instance attribute and
 * the guest needs nothing; on GCP it also needs the guest's KVM device to be
 * readable by the account the runner runs as, which is what
 * `scripts/deploy/gcp/setup-kvm.sh` has been doing by hand. A shared renderer
 * with an explicit hook is what stops that from being a step someone remembers.
 *
 * One secret is written into this script, deliberately: the registration token.
 *
 * That is a decision and not an oversight, so it is recorded here rather than
 * left for someone to "fix". Everything else a host reads — a private registry
 * credential, anything the store marks as an address — still reaches the unit
 * through the fetch the `startWrapper` hook renders, and must keep doing so.
 *
 * The cost is real and known: this script *is* the instance metadata, so the
 * token is readable by anything running on the host, and what runs on a runner
 * is untrusted code by design. It is readable off the API too, by any caller
 * holding no more than `compute.instances.get` — no login required. Anyone
 * holding it can speak to the control plane as that runner.
 *
 * It was accepted to keep the token out of a secret store: the value has to be
 * the same one the API seeded the row from, and routing it through a per-cloud
 * store adds a resource, a grant and a fetch to the one path that must work on
 * a host nobody can log into. If that trade is ever revisited, the machinery is
 * already here — deliver the token as an address in `RunnerRequest.secrets` and
 * the wrapper fetches it like any other secret.
 */

import { createHash } from 'node:crypto'
import { registrySetup, installedRunnerVersionFile, runnerInstallLock, recordRunnerDigest, recordInstalledRunnerVersion } from './runner-registry.ts'
import { fetchVerifiedRunner, type RunnerArtifact } from './runner-binary.ts'
import { kernelDeployment } from './runner-kernel.ts'
import { renderRunnerEnvironment } from './runner-environment.ts'

/**
 * Where the unit environment lives on a host.
 *
 * Named because two things write it: the boot script here, and the OS policy
 * in `runner-upgrade.ts` that converges it afterwards. A host created before its
 * stage changed domain has no other way to be told — it only ever has the boot
 * script it was created with: `metadataStartupScript` is in `ignoreChanges`.
 */
export const RUNNER_ENV_FILE = '/etc/boxlite/runner.env'
export const RUNNER_ASSIGNMENT = 'boxlite-runner-apply'

// GCE replays startup metadata on every boot. Once the unit exists, only
// the locked updater may change its binary and environment. A partial or
// corrupt install must never fall back to the image from VM creation.
const preserveRunnerInstall = `if [[ -e /etc/systemd/system/boxlite-runner.service ]]; then
  [[ -s /etc/systemd/system/boxlite-runner.service && -s ${RUNNER_ENV_FILE} && -x /usr/local/bin/boxlite-runner ]] ||
    { echo 'Incomplete Runner installation' >&2; exit 1; }
  read -r installed expected extra < ${installedRunnerVersionFile}
  actual=$(sha256sum /usr/local/bin/boxlite-runner)
  [[ -n "$installed" && -z "$extra" && "$expected" == "\${actual%% *}" ]] ||
    { echo 'Invalid Runner installation receipt' >&2; exit 1; }
  exit 0
fi`

const bootHeader = `#!/bin/bash
exec > /var/log/runner-setup.log 2>&1
# Fail fast and loud: a half-finished bootstrap must not leave a runner that
# looks up but silently skipped the binary download or its checksum check.
set -euo pipefail`

export const diskBootPrefix = (mount: string) =>
  [bootHeader, runnerInstallLock, mount, preserveRunnerInstall, ''].join('\n')

/** Move the original install lock and mount ahead of package setup without
 * regenerating the host's identity, environment or artifact selection. */
export function guardRecordedBoot(script: string, mount: string): string {
  const prefix = diskBootPrefix(mount)
  if (script.startsWith(prefix)) return script
  const lock = script.indexOf(runnerInstallLock)
  const home = script.indexOf(mount)
  if (!script.startsWith(bootHeader + '\n') || lock < bootHeader.length || home <= lock ||
      lock !== script.lastIndexOf(runnerInstallLock) || home !== script.lastIndexOf(mount) ||
      !script.slice(lock, home).includes('tar -xzf /tmp/boxlite-runner.tar.gz -C /usr/local/bin/') ||
      !script.slice(home).includes('systemctl enable boxlite-runner')) {
    throw new Error('Unrecognized Runner startup metadata. Inspect the host before updating it.')
  }
  return prefix + script.slice(bootHeader.length).replace(runnerInstallLock, '').replace(mount, '')
}

export const bootGuardMarker = '# Verify the GCE startup installer'

// Only a digest of the public prefix enters the OS policy. The rest of the
// metadata includes the registration token. Drain it without printing it.
export function verifyBootBeforeSwap(prefix: string): string {
  const sha = createHash('sha256').update(prefix).digest('hex')
  return `${bootGuardMarker}
startup=$(systemctl show google-startup-scripts.service -p SubState -p Result -p ExecMainStartTimestamp)
grep -Eq '^SubState=(dead|exited)$' <<< "$startup" &&
  grep -qx 'Result=success' <<< "$startup" &&
  grep -Eq '^ExecMainStartTimestamp=.+' <<< "$startup" ||
  { echo "Runner startup installer has not finished" >&2; exit 1; }
boot_hash=$(curl -fsS --max-time 5 --noproxy '*' -H 'Metadata-Flavor: Google' \\
  http://metadata.google.internal/computeMetadata/v1/instance/attributes/startup-script |
  { head -c ${Buffer.byteLength(prefix)} | sha256sum; cat >/dev/null; })
[[ "\${boot_hash%% *}" == "${sha}" ]] ||
  { echo "Unverified Runner boot metadata" >&2; exit 1; }
[[ /dev/disk/by-id/google-boxlite-data -ef "$(findmnt -rn -M /var/lib/boxlite -o SOURCE)" ]] ||
  { echo "Runner data disk is not mounted" >&2; exit 1; }
`
}

/** Where a host keeps box state: the runner's home, and the mount its unit will not start without. */
export const RUNNER_HOME = '/var/lib/boxlite'

/**
 * The control-plane address as the unit spells it.
 *
 * One rule in one place: the boot script writes it and the policy that keeps it
 * current compares against it. A second derivation is a host that reads as
 * non-compliant forever because the two disagree by a trailing slash.
 */
export const runnerApiUrl = (apiUrl: string): string => `${apiUrl.replace(/\/$/, '')}/api`

/** What one cloud contributes to the boot script. */
export type BootPlatform = {
  /** Shell that sets `HOST_IP` to the address the control plane reaches. */
  hostAddress: string
  /**
   * Shell that installs whatever mounts a volume. Different products, same job:
   * Mountpoint for Amazon S3 on one cloud, gcsfuse on the other.
   * The GCP hook calls `apt_with_lock_retry` with ordinary apt-get arguments.
   * A lock conflict retries that call every 15 seconds for up to 600 seconds
   * of sleeps. Each attempt writes the APT diagnostic to runner-setup.log.
   */
  installVolumeMount: string
  /**
   * Shell that makes `/dev/kvm` usable. Empty where the platform already has.
   * See the note above: this is the hook that exists for GCP's sake.
   */
  prepareKvm: string
  /**
   * Shell that puts `RUNNER_HOME` on a disk of its own, or empty where box state
   * stays on the root disk. Runs before the unit is enabled, and must be safe to
   * run at every boot.
   */
  prepareHome: string
  /**
   * Shell that configures host Transparent Huge Pages before the runner starts,
   * or omitted where the platform does not converge host THP.
   */
  prepareThp?: string
  /**
   * A start wrapper for cloud credentials and host enrollment when required.
   *
   * A wrapper rather than a one-time fetch so a `systemctl restart` picks up a
   * rotated credential, and fail-closed so a host that cannot read one refuses
   * to start rather than running without a secret it was given.
   */
  startWrapper: { script: string; path: string } | null
  /** `Environment=` lines the unit needs and only this cloud can name. */
  unitEnvironment: Record<string, string>
}

export type BootInput = {
  /** Where the host registers itself. The `/api` prefix is added here. */
  apiUrl: string
  /** Where it ships telemetry. */
  otlpUrl: string
  /** Release candidate or per-commit artifact verified before extracting. */
  binary: RunnerArtifact & { identity: string }
  /** The region an `s3://` address is read from. Null for a public one. */
  region?: string | null
  /** The port the runner multiplexes everything onto. */
  port: number
  /** Values the unit carries beyond what this file decides. */
  environment: Record<string, string>
  platform: BootPlatform
  reservedEnvironment?: readonly string[]
}

/**
 * The boot script, base64-encoded the way both clouds want it.
 *
 * `set -euo pipefail` and the log redirect are first and are not decoration: a
 * half-finished bootstrap must not leave a host that looks up and has silently
 * skipped the checksum verification.
 */
export const renderRunnerBoot = (input: BootInput): string => {
  const { platform } = input
  const { BOXLITE_RUNNER_ENV, ...environment } = input.environment
  const customEnvironment = renderRunnerEnvironment(BOXLITE_RUNNER_ENV, [
    ...Object.keys(environment),
    ...Object.keys(platform.unitEnvironment),
    ...(input.reservedEnvironment ?? []),
  ])
  const region = input.region ?? null
  const execStart = platform.startWrapper ? platform.startWrapper.path : '/usr/local/bin/boxlite-runner'
  const unitEnvironment = {
    BOXLITE_API_URL: runnerApiUrl(input.apiUrl),
    API_VERSION: '2',
    API_PORT: String(input.port),
    BOXLITE_HOME_DIR: RUNNER_HOME,
    OTEL_LOGGING_ENABLED: 'true',
    OTEL_TRACING_ENABLED: 'true',
    OTEL_EXPORTER_OTLP_ENDPOINT: input.otlpUrl,
    ...environment,
    ...platform.unitEnvironment,
  }

  if (!/^[0-9]+\.[0-9]+\.[0-9]+(?:\+[a-f0-9]{40})?$/.test(input.binary.identity)) {
    throw new Error('Invalid Runner boot identity')
  }
  const script = `${platform.prepareHome ? diskBootPrefix(platform.prepareHome) : bootHeader}

# Retry the command that lost the lock. Each update or install gets its own
# 600-second sleep budget, including calls made by the GCP volume-mount hook.
apt_with_lock_retry() (
  local errors status waited=0 interval=15 budget=600
  local lock='/var/(lib/apt/lists/lock|cache/apt/archives/lock|lib/dpkg/lock(-frontend)?)'
  local busy='([.] It is held by process [0-9]+( [(].*[)])?| - open [(]11: Resource temporarily unavailable[)])'
  errors=$(mktemp)
  trap 'rm -f -- "$errors"' EXIT
  while true; do
    status=0
    LC_ALL=C apt-get "$@" 2>"$errors" || status=$?
    cat "$errors" >&2
    if (( status != 100 )); then
      return "$status"
    fi
    # APT can follow its lock error with a directory or frontend-lock summary.
    # Any independent fatal diagnostic still needs immediate attention.
    if ! awk -v contention="^E: Could not get lock $lock$busy$" '
      $0 ~ contention { held = 1; next }
      /^E: Unable to (lock directory |acquire the dpkg frontend lock |lock the administration directory )/ { next }
      /^E:/ { other_error = 1 }
      END { exit !(held && !other_error) }
    ' "$errors"; then
      return "$status"
    fi
    if (( waited >= budget )); then
      echo "APT lock wait exhausted after \${waited}s: apt-get $*" >&2
      return "$status"
    fi
    echo "Waiting \${interval}s for APT lock: apt-get $*" >&2
    sleep "$interval"
    waited=$((waited + interval))
  done
)

apt_with_lock_retry update
# nfs-common is the NFSv4.1 client filestore volumes mount with "mount -t nfs";
# the Ubuntu cloud image does not carry it by default, so the boot has to install it.
apt_with_lock_retry install -y curl ca-certificates iproute2 nfs-common

${platform.installVolumeMount}

${platform.prepareKvm}
# A box is a microVM, so a host without /dev/kvm can accept work and fail every
# single request. Refuse to finish the bootstrap instead — an instance that
# never registers is a visible failure; one that registers and cannot start a
# box is a silent one.
[ -e /dev/kvm ] || { echo "FATAL: /dev/kvm is absent; this host cannot run boxes" >&2; exit 1; }

${platform.prepareHome ? '' : runnerInstallLock}
${input.binary.release ? registrySetup(input.binary.release) : ''}
${fetchVerifiedRunner(input.binary, 'boot', region)}
tar -xzf /tmp/boxlite-runner.tar.gz -C /usr/local/bin/
rm -f /tmp/boxlite-runner.tar.gz /tmp/boxlite-runner.sha256
chmod +x /usr/local/bin/boxlite-runner
${input.binary.release ? recordRunnerDigest : `installed_identity='${input.binary.identity}'\n${recordInstalledRunnerVersion}`}

${kernelDeployment().install}

${platform.prepareThp ?? ''}

${platform.hostAddress}
${platform.startWrapper?.script ?? ''}
# The unit's settings live in a file rather than in Environment= lines.
#
# One of them — the host's own address — is not known until this script runs,
# and appending it to the unit would land it after [Install], where systemd
# reads it as part of that section and the runner never sees it. A file is also
# what makes a rotated value a rewrite and a restart rather than a redeploy.
mkdir -p -m 750 /etc/boxlite
cat > ${RUNNER_ENV_FILE} << 'RUNNERENV'
${Object.entries(unitEnvironment)
  .map(([key, value]) => `${key}=${value}`)
  .join('\n')}${customEnvironment.block ? '\n' + customEnvironment.block : ''}
RUNNERENV
printf 'RUNNER_DOMAIN=%s\\n' "$HOST_IP" >> ${RUNNER_ENV_FILE}
chmod 640 ${RUNNER_ENV_FILE}

cat > /etc/systemd/system/boxlite-runner.service << 'UNIT'
[Unit]
Description=BoxLite Runner
After=network.target
# Never on the disk beneath a mount that failed. Where the home is on the root
# filesystem, this names only that mount, which is always there.
RequiresMountsFor=${RUNNER_HOME}

[Service]
Type=simple
ExecStart=${execStart}
EnvironmentFile=${RUNNER_ENV_FILE}
Restart=always
RestartSec=5
# The runner budgets 30s internally to stop its VMs; 60s leaves headroom for
# in-flight handlers and the deferred close.
TimeoutStopSec=60

[Install]
WantedBy=multi-user.target
UNIT

mkdir -p ${RUNNER_HOME}
systemctl daemon-reload
systemctl enable boxlite-runner
systemctl start boxlite-runner

echo "Runner setup complete"
`
  return Buffer.from(script).toString('base64')
}
