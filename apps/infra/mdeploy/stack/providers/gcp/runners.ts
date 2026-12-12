/*
 * The runner fleet on Compute Engine, with nested virtualization.
 *
 * This is the module BoxLite exists for, and the one where GCP asks for things
 * AWS asks for none of. Getting any of them wrong produces a host that boots,
 * registers, and fails every box with no `/dev/kvm` — so each is named here
 * rather than assumed:
 *
 *   1. A machine family that can nest. E2 cannot, and the cheapest machine on
 *      this cloud is an E2; neither can the memory-optimised families, nor the
 *      AMD-based ones other than N4D. `MACHINE` below is N4 for that reason —
 *      Intel, current, and the counterpart of the EC2 sizes the AWS side names.
 *   2. `advancedMachineFeatures.enableNestedVirtualization`, explicitly. The
 *      family being capable is not the same as the device being present.
 *   3. The boot disk N4 actually takes, which is Hyperdisk and not Persistent
 *      Disk. `DISK_TYPE` says why.
 *
 * `scripts/deploy/gcp/create-instance.sh` has been doing this by hand for a
 * developer's own box host. This module is that script's content, made part of
 * a deploy, so the fleet a stage runs is described in the same place as
 * everything else it runs — with the machine family moved forward to N4, which
 * has one CPU platform and therefore needs no `--min-cpu-platform` floor.
 *
 * The other thing that script does is `setup-kvm.sh`: on GCP the guest's
 * `/dev/kvm` is owned by `root:kvm` and the account the runner runs as is not
 * in that group, so it has to be added. That is the `prepareKvm` hook, and it
 * is the reason `stack/runner-boot.ts` has one at all.
 *
 * `deletionProtection` and `protect` are the counterparts of the AWS side's
 * `protect`: a runner holds state nothing else does, and a teardown that took
 * one with it would take every box running on it.
 */

import { createHash, randomUUID } from 'node:crypto'
import {
  checkSecretFetchEnrollment,
  ENROLLED_RUNNER_POLICY,
  SECRET_FETCH_INSTANCE_ID,
} from '../../runner-enrollment.ts'
import type { Placement } from '../../network.ts'
import type { RunnerProvider, RunnerRequest, Runners } from '../../runners.ts'
import { RUNNER_PORT, RUNNER_TOKEN_VARIABLE, runnerDataDiskNameFor, runnerPolicyBatches } from '../../runners.ts'
import { RUNNER_HOME, renderRunnerBoot, type BootPlatform } from '../../runner-boot.ts'
import {
  REGISTER_RUNNERS_COMMAND,
  extraRunnersOf,
  registrationDir,
  registrationPayload,
} from '../../runner-registration.ts'
import { renderPolicyScripts, renderUnitEnvironmentPolicyScripts } from '../../runner-upgrade.ts'
import { thpDeployment } from '../../runner-thp.ts'
import { REGISTRY_PROXY_HOST_VARIABLE } from '../../registry-proxy.ts'
import { splitSecretRef } from './secret-env.ts'
import { volumeConditionFor } from './storage.ts'

const OUTBOUND_INSTALLATION_COMMAND = 'node scripts/runner-outbound-installation.mjs'

/**
 * What each requested size answers to.
 *
 * N4, which is this cloud's counterpart of the EC2 instances the AWS side runs:
 * the current general-purpose family, on Emerald Rapids. Every one of these can
 * nest — the families that cannot are E2, the memory-optimised ones, and the
 * AMD-based ones other than N4D, and a host on one of those accepts work and
 * fails every box.
 */
export const MACHINE = {
  small: 'n4-standard-4',
  medium: 'n4-standard-8',
  large: 'n4-standard-16',
  xlarge: 'n4-standard-32',
  '2xlarge': 'n4-standard-64',
} as const

/**
 * The only disk type N4 takes.
 *
 * Not a preference: the family does not attach Persistent Disk at all, so the
 * `pd-balanced` an earlier N2 fleet used is refused at create time rather than
 * silently downgraded. It is also why no `minCpuPlatform` is set below — N4 has
 * exactly one platform, and naming an older one (the `Intel Haswell` that N2
 * needed to be held above its floor) is rejected rather than treated as a
 * minimum that is already met.
 */
export const DISK_TYPE = 'hyperdisk-balanced'

/**
 * The disk each host keeps box state on, by size, so the boot disk holds only
 * the OS and the runner.
 *
 * The default capacity is twice the 100 GB boot disk that held it before, at the
 * performance GCP's defaults gave that disk (6 IOPS per GiB over 3,000; 1.5 MiB/s
 * per GiB over 140). Throughput is held to what an n4-*-4 can draw from all its
 * Hyperdisk: more is billed and never reached. Stated rather than defaulted,
 * because a default is computed once at create and a disk grown later keeps it.
 * Overriding capacity does not change these performance presets.
 */
const standardDataDisk = { sizeGb: 200, iops: 3_600, throughputMiBps: 290 } as const
export const DATA_DISK = {
  small: { sizeGb: 200, iops: 3_600, throughputMiBps: 240 },
  medium: standardDataDisk,
  large: standardDataDisk,
  xlarge: standardDataDisk,
  '2xlarge': standardDataDisk,
} as const

/** What the data disk is attached as, so a host finds it at `/dev/disk/by-id/google-<this>`. */
export const DATA_DISK_DEVICE = 'boxlite-data'

/**
 * Puts the runner's home on the data disk: formats it once, records it in fstab,
 * mounts it.
 *
 * GCE reruns the boot script at every boot, so each step is one a second run
 * leaves alone, and it stops rather than format a disk that is not blank or mount
 * over a home that already holds state. `blkid` also answers 2 for a disk it
 * cannot read, so a blank disk must read as zeros too. `nofail` keeps a host
 * whose disk is missing bootable and reachable; the unit's `RequiresMountsFor`
 * keeps the runner off it. A function of its paths so a test can run it on files.
 */
export const renderDataDiskMount = ({
  device,
  mountPoint,
  fstab,
}: {
  device: string
  mountPoint: string
  fstab: string
}): string => `# The disk box state lives on: formatted only when blank, never mounted over state.
DATA_DEVICE='${device}'
DATA_HOME='${mountPoint}'
DATA_FSTAB='${fstab}'
[ -e "$DATA_DEVICE" ] || udevadm settle --timeout=60 || true
[ -e "$DATA_DEVICE" ] || { echo "FATAL: $DATA_DEVICE is not attached; box state will not go on the boot disk" >&2; exit 1; }
if ! mountpoint -q "$DATA_HOME"; then
  if [ -n "$(ls -A "$DATA_HOME" 2>/dev/null)" ]; then
    echo "FATAL: $DATA_HOME holds state and is not a mount; refusing to hide it beneath the data disk" >&2
    exit 1
  fi
  probe=0
  blkid -p "$DATA_DEVICE" >/dev/null 2>&1 || probe=$?
  if [ "$probe" -eq 2 ] && cmp -s -n 1048576 "$DATA_DEVICE" /dev/zero; then
    mkfs.ext4 -m 0 -E lazy_itable_init=0,lazy_journal_init=0,discard "$DATA_DEVICE" </dev/null
  elif [ "$probe" -ne 0 ]; then
    echo "FATAL: $DATA_DEVICE is neither blank nor a filesystem (blkid answered $probe); refusing to format it" >&2
    exit 1
  fi
fi
awk -v home="$DATA_HOME" '$1 !~ /^#/ && $2 == home { found = 1 } END { exit !found }' "$DATA_FSTAB" ||
  echo "$DATA_DEVICE $DATA_HOME ext4 discard,defaults,nofail 0 2" >> "$DATA_FSTAB"
mkdir -p "$DATA_HOME"
systemctl daemon-reload
mountpoint -q "$DATA_HOME" || mount --fstab "$DATA_FSTAB" "$DATA_HOME"`

/** The data disk mount as a host runs it. */
export const PREPARE_HOME = renderDataDiskMount({
  device: `/dev/disk/by-id/google-${DATA_DISK_DEVICE}`,
  mountPoint: RUNNER_HOME,
  fstab: '/etc/fstab',
})

const IMAGE = 'ubuntu-os-cloud/ubuntu-2404-lts-amd64'

/**
 * The label that says which host is which, and the one rule that spells it.
 *
 * Two readers: the instance carries it, and the OS policy selects on it. A
 * second spelling would be an assignment that matches nothing, which is a
 * fleet that silently never upgrades.
 */
const RUNNER_LABEL = 'boxlite-runner'
export const runnerLabelValue = (controlPlaneRunnerName: string): string =>
  controlPlaneRunnerName.toLowerCase().replace(/[^a-z0-9_-]/g, '-')

/**
 * The wrapper that fetches every secret this host reads, on every start.
 *
 * Fail-closed and retried, exactly as on AWS and for the same reason: at first
 * boot the service account's grants may not have propagated, and a host that
 * gave up would run without the credentials it needs rather than not run.
 */
const startWrapper = (
  secrets: { name: string; secret: string; version: string }[],
  requireEnrollment: boolean,
): BootPlatform['startWrapper'] =>
  secrets.length === 0 && !requireEnrollment
    ? null
    : {
        path: '/usr/local/bin/boxlite-runner-start.sh',
        script: `
cat > /usr/local/bin/boxlite-runner-start.sh << 'STARTWRAP'
#!/bin/bash
# Re-fetch every secret on each start, so a rotation needs a restart rather
# than a redeploy. Fail-closed: a host that cannot read one does not start.
set -o pipefail
${requireEnrollment ? checkSecretFetchEnrollment : ''}
fetch() {
  local name="$1" secret="$2" version="$3" value=""
  for attempt in 1 2 3 4 5; do
    value=$(gcloud secrets versions access "$version" --secret="$secret" --format='get(payload.data)' 2>/dev/null | base64 -d)
    [ -n "$value" ] && break
    echo "fetch of $name attempt $attempt failed; retrying in $((attempt * 5))s" >&2
    sleep $((attempt * 5))
  done
  if [ -z "$value" ]; then
    echo "FATAL: could not read $name from $secret; refusing to start without it" >&2
    exit 1
  fi
  export "$name=$value"
}
${secrets.map(({ name, secret, version }) => `fetch ${name} ${secret} ${version}`).join('\n')}
exec /usr/local/bin/boxlite-runner
STARTWRAP
chmod +x /usr/local/bin/boxlite-runner-start.sh
`,
      }

/**
 * What a box volume is mounted from on these hosts.
 *
 * One constant because two things write it and they have to agree: the boot
 * script, and the OS policy that converges a host created before this key
 * existed. A second spelling is a fleet that reads as non-compliant
 * forever, which is the shape `runnerApiUrl` was extracted to prevent.
 *
 * `gcs` and not a stage's setting: `installVolumeMount` puts gcsfuse on these
 * hosts and no mount-s3, so the machine decides this, not an operator.
 */
const VOLUME_BACKEND = 'gcs'

/** Only `"1"` enables `KRUN_USE_THP` in `bwrap.rs`; keep step ordering consistent with runtime opt-in. */
const isThpOptInEnabled = (raw?: string): boolean => {
  if (raw === undefined || raw === '') return false
  if (typeof raw !== 'string') {
    throw new Error('BOXLITE_RUNNER_ENV must be a JSON object of strings')
  }
  let parsed: unknown
  try {
    parsed = JSON.parse(raw)
  } catch {
    throw new Error('BOXLITE_RUNNER_ENV must be a JSON object of strings')
  }
  if (!parsed || Array.isArray(parsed) || typeof parsed !== 'object') {
    throw new Error('BOXLITE_RUNNER_ENV must be a JSON object of strings')
  }
  const value = (parsed as Record<string, unknown>).KRUN_USE_THP
  if (value !== undefined && typeof value !== 'string') {
    throw new Error('BOXLITE_RUNNER_ENV requires valid environment names and single-line string values')
  }
  return value === '1'
}

export const gcpRunnerProvider =
  ({
    project,
    zone: stageZone,
    runnerZones,
    legacyFleetZone,
    placement,
    artifactsBucket,
    runnerPolicyRetries,
    stoppedRunnerSlots,
    volumePrefix,
    adminApiKey,
    regionId,
    dependsOn,
  }: {
    project: string
    /** A zone. An instance is zonal even where its subnet is not. */
    zone: string
    runnerZones?: ReadonlyMap<string, string>
    legacyFleetZone?: string
    placement: Extract<Placement, { cloud: 'gcp' }>
    /** Where a build-mode binary is staged. Read-only, and only under `runner/`. */
    artifactsBucket: string
    runnerPolicyRetries?: ReadonlyMap<string, string>
    stoppedRunnerSlots?: ReadonlySet<string>
    /** What a volume bucket is named, which is all a host may reach. */
    volumePrefix: string
    /** What registers the hosts the API does not seed. See `runner-registration.ts`. */
    adminApiKey: $util.Input<string>
    /** The region those rows go in — the same one the API seeded its own into. */
    regionId: string
    dependsOn: any[]
  }): RunnerProvider =>
  (request: RunnerRequest): Runners => {
    const labels = request.fleet.map(({ slot }) => runnerLabelValue(slot.controlPlaneRunnerName))
    if (new Set(labels).size !== labels.length) {
      throw new Error(
        'GCP runner labels must be unique; DEFAULT_RUNNER_NAME overlaps another runner after normalization',
      )
    }
    const thp = thpDeployment()
    const platform: BootPlatform = {
      // Google's metadata server. `Metadata-Flavor` is what distinguishes a
      // real request from a browser that wandered onto the address.
      hostAddress: `HOST_IP=$(curl -s -H "Metadata-Flavor: Google" http://metadata.google.internal/computeMetadata/v1/instance/network-interfaces/0/ip)`,
      installVolumeMount: `# gcsfuse, which is what mounts a box volume here.
curl -fsSL https://packages.cloud.google.com/apt/doc/apt-key.gpg | gpg --dearmor -o /usr/share/keyrings/cloud.google.gpg
echo "deb [signed-by=/usr/share/keyrings/cloud.google.gpg] https://packages.cloud.google.com/apt gcsfuse-noble main" > /etc/apt/sources.list.d/gcsfuse.list
apt_with_lock_retry update
apt_with_lock_retry install -y gcsfuse`,
      /*
       * What `scripts/deploy/gcp/setup-kvm.sh` does, made part of the boot.
       *
       * The device exists as soon as nested virtualization is on, but it is
       * owned by `root:kvm` and the account the runner runs as is not in that
       * group. Without this the runner starts, accepts work, and fails every
       * box on a permission error against a device that is plainly there.
       */
      prepareKvm: `# The KVM device is present but not readable by the runner's account.
# This is scripts/deploy/gcp/setup-kvm.sh, applied at boot rather than by hand.
groupadd -f kvm
usermod -aG kvm root
cat > /etc/udev/rules.d/65-kvm.rules << 'KVMRULE'
KERNEL=="kvm", GROUP="kvm", MODE="0660"
KVMRULE
udevadm control --reload-rules
udevadm trigger --name-match=kvm || true`,
      // Box state on a disk of its own: see `renderDataDiskMount`.
      prepareHome: PREPARE_HOME,
      prepareThp: thp.install,
      startWrapper: null,
      unitEnvironment: {
        /*
         * The project `gcloud` resolves a bare secret id against.
         *
         * The start wrapper above fetches every secret with `gcloud secrets
         * versions access --secret=<id>`, and an id names no project. gcloud on
         * GCE falls back to the metadata server's project, which is why the
         * hosts created before this key existed still start — but the fallback
         * is the platform's, not this stack's, and naming it is what keeps the
         * wrapper working off that fallback.
         */
        CLOUDSDK_CORE_PROJECT: project,
        /*
         * Mount volumes with gcsfuse rather than mount-s3: `installVolumeMount`
         * above puts gcsfuse on these hosts and no mount-s3, so a host that
         * reached for the other tool would fail on a missing binary.
         *
         * The runner that reads this is not on this branch. The backend switch
         * and the gcsfuse mount path are #1468 — here `apps/runner/pkg/boxlite/
         * volumes.go` still execs mount-s3 unconditionally — so until that
         * lands the variable is inert rather than wrong: the config field does
         * not exist, and a runner ignores what it cannot parse. The two ship
         * together in any case, because the API creates the buckets mounted
         * here and has to name the same backend.
         *
         * gcsfuse takes no credential of its own there: it resolves Application
         * Default Credentials from the instance service account, the same way
         * the AWS hosts fall through to their instance role. That is what the
         * grants below are for.
         */
        VOLUME_STORAGE_BACKEND: VOLUME_BACKEND,
        // Each host's disk name and zone are set when rendering its boot script.
        GCP_PROJECT_ID: project,
      },
    }

    /*
     * The staged binary, readable by the hosts and by nothing else of theirs.
     *
     * Only when this deploy installs one: a release comes over public HTTPS and
     * needs no grant, and a stage that has never staged an object has no bucket
     * for a binding to attach to — which fails the apply rather than the
     * download. The condition is the GCS answer to the AWS policy's
     * `arn:…:::<bucket>/runner/*`: object viewer on this bucket, under that one
     * prefix.
     */
    const staged =
      request.binary.transport === 'gcs'
        ? [
            new gcp.storage.BucketIAMMember('RunnerArtifactsRead', {
              bucket: artifactsBucket,
              role: 'roles/storage.objectViewer',
              member: placement.serviceAccount.apply((email: string) => `serviceAccount:${email}`),
              condition: {
                title: 'runner-artifacts-only',
                description: 'Only the staged runner binaries, not the rest of the bucket',
                expression: `resource.name.startsWith("projects/_/buckets/${artifactsBucket}/objects/runner/")`,
              },
            }),
          ]
        : []

    /*
     * What gcsfuse mounts a volume with.
     *
     * The mirror of the AWS provider's `RunnerVolumeS3Policy`, and it goes to
     * the same kind of identity for the same reason: a host mounts as itself on
     * both clouds — mount-s3 falls through to the instance role, gcsfuse
     * resolves Application Default Credentials — so the grant belongs to the
     * runner's service account. The vending account in `storage.ts` is the
     * API's to mint from and reaches no host.
     *
     * Two roles because neither alone is enough, and the pair is not the
     * obvious one. `objectUser` is the object CRUD, answering the AWS policy's
     * GetObject/PutObject/DeleteObject and its bucket-level ListBucket. The
     * second is here for one permission: `storage.buckets.get`, which gcsfuse
     * calls once per mount for GetStorageLayout. No object role carries it —
     * not `objectUser`, not `objectViewer`, not `objectAdmin` — so a grant of
     * object access alone fails the mount before it reads a byte.
     * `objectViewer` in particular adds nothing here: its permissions are a
     * subset of `objectUser`'s, and it is the read-only half of a pair that
     * still would not mount.
     *
     * `bucketViewer` for that second role, and the tighter-looking answer is
     * not available. `legacyBucketReader` carries exactly `storage.buckets.get`
     * beside `objectUser` and is what `storage.ts` hands the API — but a legacy
     * role is grantable at a resource and not at a project, so the same string
     * here is refused outright: `Role roles/storage.legacyBucketReader is not
     * supported for this resource`, a 400 that fails the whole apply rather
     * than this one binding. It works there because the API's grant names one
     * bucket; a volume bucket is created per volume, so there is nothing to
     * name here and the grant has to be the project plus the condition.
     *
     * The cost is `storage.buckets.list`, which `bucketViewer` adds and the
     * condition below cannot bound: a list names no resource for CEL to match,
     * so it evaluates false and the permission is not reached in practice. What
     * it would expose if it were is bucket *names* — reading one still needs
     * the object grant above, which the prefix does bound.
     *
     * Bucket lifecycle stays the API's, exactly as on AWS: a compromised runner
     * must not be able to delete the volume it is serving.
     *
     * Bounded by the volume prefix, and that bound is not decoration. Google
     * grants a role at the project or at one named resource and offers no
     * wildcard between them, so the unbounded form of this reaches every bucket
     * the project holds — including the artifacts bucket fifteen lines above,
     * where `RunnerArtifactsRead` deliberately confines these same hosts to
     * reading one prefix. Project-wide `objectUser` would subsume that binding
     * and hand a compromised runner write and delete over the staged binary
     * every other host installs. The AWS policy forecloses it by naming
     * `arn:…:::boxlite-volume-*`; the CEL below is how this cloud says the same
     * sentence, and it is the one `storage.ts` bounds the API with.
     *
     * Constructed and not held, as `ProxyRegistryReader` and the AWS policy
     * are: nothing sequences on these. A host needs them to serve a volume, not
     * to boot, and the grant on the staged binary above is the one a boot
     * script would race.
     */
    new gcp.projects.IAMMember('RunnerVolumeObjects', {
      project,
      role: 'roles/storage.objectUser',
      member: placement.serviceAccount.apply((email: string) => `serviceAccount:${email}`),
      condition: volumeConditionFor(volumePrefix),
    })
    new gcp.projects.IAMMember('RunnerVolumeBuckets', {
      project,
      role: 'roles/storage.bucketViewer',
      member: placement.serviceAccount.apply((email: string) => `serviceAccount:${email}`),
      condition: volumeConditionFor(volumePrefix),
    })

    /*
     * Checkpoint archives: a host uploads one on export and downloads one on
     * restore, resolving Application Default Credentials as gcsfuse does. A
     * binding on the one bucket, so it needs no condition, and object access
     * only — `objectUser`, not admin. It includes delete, which a redelivered
     * export needs to overwrite the archive it wrote before.
     */
    if (request.checkpointBucket) {
      new gcp.storage.BucketIAMMember('RunnerCheckpointObjects', {
        bucket: request.checkpointBucket,
        role: 'roles/storage.objectUser',
        member: placement.serviceAccount.apply((email: string) => `serviceAccount:${email}`),
      })
    }

    const assignments = request.fleet.map(assignment => ({
      ...assignment, zone: runnerZones?.get(assignment.slot.resourceName) ?? stageZone,
    }))

    const workDiskIds = new Map<string, any>()
    const instances = assignments.map(({ slot, token, zone }) => {
      const userData = $resolve([
        request.apiUrl,
        request.otlpUrl,
        $resolve(Object.values(request.secrets)),
        // Resolved, not cast. See the note in `renderRunnerBoot`: these values
        // are `Input<string>` and the composition root sets
        // `OTEL_EXPORTER_OTLP_ENDPOINT` from the collector's own URL, so an
        // unresolved one is rendered as Pulumi's `[toString]` refusal text and
        // the host ships telemetry to that instead of to the collector.
        $resolve(Object.values(request.environment)),
        token,
        request.registryProxyHost ?? '',
        placement.cloudScope,
      ]).apply(([apiUrl, otlpUrl, references, resolved, hostToken, proxyHost, cloudScope]) => {
        const secrets = Object.keys(request.secrets).map((name, index) => ({
          name,
          ...splitSecretRef((references as string[])[index] as string),
        }))
        return renderRunnerBoot({
          apiUrl: apiUrl as string,
          otlpUrl: otlpUrl as string,
          reservedEnvironment: request.deploySecretFetch ? ['SECRET_SERVER_URL', SECRET_FETCH_INSTANCE_ID] : [],
          // Plain strings: the binary comes from the checkout, not from another
          // resource, so there is nothing here to resolve.
          binary: request.binary,
          port: RUNNER_PORT,
          environment: {
            ...Object.fromEntries(
              Object.keys(request.environment).map((name, index) => [name, String((resolved as string[])[index])]),
            ),
            BOXLITE_RUNNER_NAME: slot.controlPlaneRunnerName,
            BOXLITE_CLOUD_STAGE: $app.stage,
            BOXLITE_CLOUD_SCOPE: cloudScope as string,
            /*
             * This host's own data disk, by the same rule the disk resource
             * above creates it under. The control plane grows the disk the
             * environment names; a host reading another row would hand it a
             * different host's identity, which is why the name is derived
             * here rather than spelled.
             */
            RUNNER_DATA_DISK_NAME: runnerDataDiskNameFor({ app: $app.name, stage: $app.stage, host: slot.nameTag }),
            // Derived from the disk the stack provisions, never spelled: the
            // API's expandable-type set keys on this exact value, so a rename
            // here flows through instead of silently mismatching.
            RUNNER_DATA_DISK_TYPE: DISK_TYPE.replace(/-/g, '_'),
            // Where this host presents its own key to pull a private image.
            // Converged below as well, for the hosts booted before it existed.
            ...(proxyHost ? { [REGISTRY_PROXY_HOST_VARIABLE]: proxyHost as string } : {}),
            // Last, so this host's own token wins over the fleet-wide one the
            // store delivered. Every host but the first has its own.
            [RUNNER_TOKEN_VARIABLE]: hostToken as string,
          },
          platform: {
            ...platform,
            unitEnvironment: { ...platform.unitEnvironment, GCP_ZONE: zone },
            startWrapper: startWrapper(secrets, Boolean(request.deploySecretFetch)),
          },
        })
      })

      /*
       * The disk this host keeps box state on. Size and performance are set at
       * create and never again by a deploy: the disk is grown online, outside a
       * deploy, and the provider replaces a disk whose size went down, which is
       * how a grown disk reads against the size here. `protect` turns any such
       * replacement into an error rather than an empty disk.
       */
      const dataDisk = new gcp.compute.Disk(
        slot.resourceName.replace('Runner', 'RunnerData'),
        {
          name: runnerDataDiskNameFor({ app: $app.name, stage: $app.stage, host: slot.nameTag }),
          project,
          zone,
          type: DISK_TYPE,
          size: request.dataDiskGb ?? DATA_DISK[request.size].sizeGb,
          provisionedIops: DATA_DISK[request.size].iops,
          provisionedThroughput: DATA_DISK[request.size].throughputMiBps,
        },
        { ignoreChanges: ['size', 'provisionedIops', 'provisionedThroughput'], protect: true },
      )

      workDiskIds.set(slot.controlPlaneRunnerName, dataDisk.diskId)
      return new gcp.compute.Instance(
        slot.resourceName,
        {
          name: slot.nameTag,
          project,
          zone,
          machineType: request.machineTypes?.[request.size] ?? MACHINE[request.size],
          // Explicitly, or the device is absent on a machine that can host it.
          advancedMachineFeatures: { enableNestedVirtualization: request.nestedVirtualization },
          bootDisk: {
            initializeParams: { image: IMAGE, size: request.rootDiskGb, type: DISK_TYPE },
          },
          // Attached at create only: see `ignoreChanges` below.
          attachedDisks: [{ source: dataDisk.id, deviceName: DATA_DISK_DEVICE }],
          networkInterfaces: [
            {
              subnetwork: placement.subnetwork,
              ...(placement.runnerExternalIpv6 && {
                stackType: 'IPV4_IPV6',
                ipv6AccessConfigs: [{ networkTier: 'PREMIUM' }],
              }),
              /*
               * No external IPv4 address, so IPv4 image pulls go out through Cloud
               * NAT rather than each host's own.
               *
               * The AWS side gives a runner a public address because it pulls
               * box images constantly and a shared NAT is a shared throughput
               * ceiling. That reasoning does not survive contact with
               * `constraints/compute.vmExternalIpAccess`: an organization that
               * forbids external addresses refuses the instance outright —
               * `Constraint … violated`, at create — so the choice is Cloud NAT
               * or no fleet. Cloud NAT it is, and if the ceiling ever bites,
               * the fix is more NAT addresses rather than a policy exemption
               * per host.
               */
            },
          ],
          serviceAccount: { email: placement.serviceAccount, scopes: ['cloud-platform'] },
          /*
           * OS Login, explicitly, because the in-place binary upgrade signs in.
           *
           * Without it gcloud falls back to writing an SSH key into project-wide
           * metadata, which grants that key every instance in the project and
           * outlives the deploy that wrote it. With it, access is an IAM
           * question — `roles/compute.osAdminLogin`, which `bootstrap/gcp.ts`
           * grants the deployer alone — and the key gcloud mints is scoped to
           * that identity and expires.
           */
          metadata: {
            'enable-oslogin': 'TRUE',
            /*
             * The OS Config agent, asked for by the host itself.
             *
             * A project may carry `enable-osconfig=PER-VM`, which is VM
             * Manager's own default when it is turned on for a project — and it
             * means exactly this: nothing runs unless the instance says so. A
             * fleet that relied on the project-wide `TRUE` would look configured
             * and report no inventory at all, which is also what an upgrade
             * policy that never reaches a host looks like.
             *
             * Metadata is an in-place update, so this lands on hosts that
             * already exist — the only channel that does, for a machine whose
             * boot script is frozen and which is never replaced.
             */
            'enable-osconfig': 'TRUE',
          },
          // The boot script is base64 on AWS and plain text here, which is the
          // one place the two clouds want the same value differently.
          metadataStartupScript: userData.apply((encoded: string) => Buffer.from(encoded, 'base64').toString('utf8')),
          labels: { [RUNNER_LABEL]: runnerLabelValue(slot.controlPlaneRunnerName), 'boxlite-stage': $app.stage },
          // A host holds boxes. A teardown that took one with it would take
          // every box running on it.
          deletionProtection: true,
        },
        {
          // The boot script is the one written at create, and a newer image or a
          // version bump must not replace a machine with running boxes on it: both
          // are landed on a live host out of band, one at a time. The data disk is
          // fixed at create too, because the provider applies any edit to an
          // attachment by detaching the disk from the running host. A host created
          // before it existed never gets it until it is destroyed and recreated.
          // Machine sizing applies at creation; existing hosts retain their CPU and memory.
          ignoreChanges: ['machineType', 'bootDisk', 'metadataStartupScript', 'attachedDisks'],
          protect: true,
          // The read grant among them: a host whose boot script fetches the
          // staged object before the binding exists downloads nothing, and
          // nothing retries that boot until the host restarts.
          dependsOn: [...dependsOn, ...staged],
        },
      )
    })

    /*
     * The rows the API will not seed.
     *
     * Only when there are any: a single-host fleet is complete the moment the
     * API is up, and creating a command for it would run a script that has
     * nothing to do on every deploy. `triggers` is what keeps this from
     * re-running otherwise — the API's address and the payload are the only two
     * inputs that change the answer.
     */
    const extras = extraRunnersOf(assignments)
    const registered = [...instances, ...dependsOn]
    if (extras.length > 0) {
      const payload = $resolve(extras.map((extra) => extra.token)).apply((tokens) =>
        registrationPayload({ runners: extras, tokens: tokens as string[] }),
      )
      const registration = new command.local.Command(
        'RegisterExtraRunners',
        {
          // A local command runs from the engine's own cwd, so the directory
          // has to be given. Derived rather than read from `$cli`, which only
          // SST defines — see `runner-registration.ts`.
          dir: registrationDir(),
          create: REGISTER_RUNNERS_COMMAND,
          update: REGISTER_RUNNERS_COMMAND,
          environment: {
            REGISTRATION_CLOUD: 'gcp',
            API_URL: request.apiUrl,
            // Sealed in state rather than handed over plain. `local.Command`
            // marks nothing on this resource secret, so an admin-scoped
            // control-plane key would otherwise be readable in the checkpoint
            // by anyone who can read the stage's state bucket.
            ADMIN_API_KEY: $util.secret(adminApiKey),
            REGION_ID: regionId,
            RUNNERS: payload,
          },
          // Every input that changes the answer, and nothing secret: the
          // payload carries the tokens, so it is named here by the ids of the
          // resources that mint them rather than by its own value.
          triggers: [request.apiUrl, extras.map((extra) => extra.slot.controlPlaneRunnerName).join(',')],
        },
        // After the hosts exist and after the API answers: the script waits on
        // /api/health, but a row created before its host is a row nothing holds.
        { dependsOn: [...instances, ...dependsOn] },
      )
      registered.push(registration)
    }

    let fetchUrl = request.environment.SECRET_SERVER_URL
    let enrolledIds: $util.Output<string[]> | undefined
    if (request.deploySecretFetch) {
      // Full apply reads both live identities: a same-name VM or its API row may have been replaced.
      // A managed command keeps API calls out of previews and untargeted component updates.
      const lookup = 'node scripts/resolve-gcp-runner-registry.mjs'
      const identities = assignments.map(({ slot, token, zone }) => ({
        zone,
        name: slot.controlPlaneRunnerName,
        token,
        vmName: slot.nameTag,
      }))
      const registry = new command.local.Command(
        'SecretServerRunnerRegistry',
        {
          dir: registrationDir(),
          create: lookup,
          update: lookup,
          triggers: [randomUUID()],
          logging: 'none',
          addPreviousOutputInEnv: false,
          environment: { API_URL: request.apiUrl, GCP_PROJECT: project, GCP_ZONE: stageZone },
          stdin: $util.secret($jsonStringify(identities)),
        },
        { dependsOn: registered },
      )
      const fetch = request.deploySecretFetch(registry.stdout)
      fetchUrl = fetch.url
      enrolledIds = fetch.enrolledInstanceIds
    }

    /*
     * How a new binary reaches the hosts above, which the boot script cannot.
     *
     * `metadataStartupScript` is fixed at create and the instance
     * is protected, so a deploy that changes the binary changes nothing on a
     * host that already exists — "at boot" means "never" here.
     *
     * Declared as a desired state rather than pushed as a command: the OS
     * Config agent on each host evaluates `validate` and runs `enforce` only
     * when it answers 101. What that buys is the permission: an assignment is
     * project IAM (`osconfig.osPolicyAssignmentAdmin`), where the tunnelled ssh
     * it replaces needed OS Login — a POSIX identity granted per person, which
     * an account outside the instance's organization cannot be given at all.
     *
     * Observe one canary before the parallel fleet; allow time for convergence.
     */
    // Both addresses are Outputs, so the rendered pair is one too — and each
    // field has to be unwrapped on its own before it can be handed to a script
    // slot. Resolved together and not cast, for the reason the boot script above
    // records: an unresolved Output renders as Pulumi's `[toString]` refusal
    // text, and this one would converge the whole fleet onto it.
    const environmentFor = (zone: string, hosts: string[]) => {
      const unitEnvPolicy = $resolve([
        request.apiUrl,
        request.otlpUrl,
        request.registryProxyHost ?? '',
        request.environment.BOXLITE_RUNNER_ENV ?? '',
        placement.cloudScope,
        fetchUrl ?? null,
        enrolledIds ?? null,
      ]).apply(([apiUrl, otlpUrl, proxyHost, runnerEnv, cloudScope, secretServerUrl, secretFetchInstanceIds]) =>
        renderUnitEnvironmentPolicyScripts({
          apiUrl: apiUrl as string,
          otlpUrl: otlpUrl as string,
          volumeBackend: VOLUME_BACKEND,
          registryProxyHost: (proxyHost as string) || null,
          runnerEnv: runnerEnv as string,
          cloudScope: cloudScope as string,
          secretServerUrl,
          secretFetchInstanceIds,
          // The disks the control plane grows online are named here and
          // nowhere else: the policy derives each host's from the same
          // function the disk resource below creates under, so a grant or a
          // report spelling the name a second time cannot drift from it.
          dataDiskIdentity: {
            app: $app.name,
            stage: $app.stage,
            project,
            zone,
            hosts,
          },
        }),
      )
      const unitEnvScripts = {
        validate: unitEnvPolicy.apply((rendered: { validate: string }) => rendered.validate),
        enforce: unitEnvPolicy.apply((rendered: { enforce: string }) => rendered.enforce),
      }
      return {
        id: 'converge-unit-environment',
        exec: {
          validate: { interpreter: 'NONE', script: unitEnvScripts.validate },
          enforce: { interpreter: 'NONE', script: unitEnvScripts.enforce },
        },
      }
    }
    const scripts = renderPolicyScripts({
      identity: request.binary.identity,
      binary: request.binary,
      port: RUNNER_PORT,
      requireServingVersion: Boolean(request.deploySecretFetch),
    })
    const binaryPolicyId = request.deploySecretFetch ? ENROLLED_RUNNER_POLICY : 'runner-binary'
    const thpStep = {
      id: 'configure-thp',
      exec: {
        validate: { interpreter: 'NONE', script: thp.policyScripts.validate },
        enforce: { interpreter: 'NONE', script: thp.policyScripts.enforce },
      },
    }
    const swapBinaryStep = {
      id: 'swap-binary',
      exec: {
        validate: { interpreter: 'NONE', script: scripts.validate },
        enforce: { interpreter: 'NONE', script: scripts.enforce },
      },
    }
    const thpOptIn = $resolve([request.environment.BOXLITE_RUNNER_ENV ?? '']).apply(([runnerEnv]) =>
      isThpOptInEnabled(runnerEnv as string | undefined),
    )
    // Gate KRUN_USE_THP=1 activation on host THP convergence. When disabled,
    // opt-out, unrelated environment updates, and swap-binary complete
    // before configure-thp on the current host, while a configure-thp failure
    // still leaves that policy non-compliant: runner:update polls canary
    // compliance for 900s and stops before the fleet assignment until repaired,
    // whereas mdeploy only awaits the canary assignment rollout LRO.
    const resourcesByZone = new Map(Array.from(new Set(assignments.map(host => host.zone)), zone => {
      const hosts = assignments.filter(host => host.zone === zone).map(({ slot }) => slot.nameTag)
      const environmentStep = environmentFor(zone, hosts)
      const binaryResources = thpOptIn.apply((optIn: boolean) =>
        optIn ? [thpStep, environmentStep, swapBinaryStep] : [environmentStep, swapBinaryStep, thpStep],
      )
      return [zone, { binaryResources, environmentStep }] as const
    }))
    let previousBatch: any
    let previousQualifications: any[] = []
    const qualifiedSlots: any[] = []
    const workflowAttempt = process.env.GITHUB_RUN_ID
      ? [`${process.env.GITHUB_RUN_ID}:${process.env.GITHUB_RUN_ATTEMPT ?? '1'}`]
      : []
    const adminEnvironment = {
      API_URL: request.apiUrl,
      ADMIN_API_KEY: $util.secret(adminApiKey),
      REGION_ID: regionId,
    }
    const isStopped = ({ slot }: (typeof assignments)[number]) => stoppedRunnerSlots?.has(slot.resourceName) === true
    const stopped = assignments.filter(isStopped).map(({ slot }) => ({ name: slot.controlPlaneRunnerName }))
    const paused = stopped.length
      ? new command.local.Command(
          'PauseStoppedRunnerScheduling',
          {
            dir: registrationDir(),
            create: `${OUTBOUND_INSTALLATION_COMMAND} pause`,
            update: `${OUTBOUND_INSTALLATION_COMMAND} pause`,
            environment: { ...adminEnvironment, RUNNER_SLOTS: JSON.stringify(stopped) },
            triggers: [request.apiUrl, ...stopped.map(({ name }) => name), ...workflowAttempt],
          },
          { dependsOn: registered },
        )
      : undefined
    const active = assignments.filter((assignment) => !isStopped(assignment))
    for (const batch of runnerPolicyBatches({ app: $app.name, stage: $app.stage }, assignments, host => host.zone)) {
      const { zone } = batch
      const { binaryResources, environmentStep } = resourcesByZone.get(zone)!
      const hosts = batch.hosts.filter((assignment) => !isStopped(assignment))
      if (hosts.length === 0) continue
      const retry = runnerPolicyRetries?.get(batch.resourceName)
      const names = hosts.map(({ slot }) => ({ name: slot.controlPlaneRunnerName }))
      const trigger = [
        request.binary.identity,
        request.apiUrl,
        environmentStep.exec.validate.script,
        environmentStep.exec.enforce.script,
        scripts.validate,
        scripts.enforce,
        JSON.stringify(batch.rollout),
        ...names.map(({ name }) => name),
      ]
      const identity = new command.local.Command(`${batch.resourceName}OutboundRolloutId`, {
        dir: registrationDir(),
        create: `${OUTBOUND_INSTALLATION_COMMAND} identity`,
        update: `${OUTBOUND_INSTALLATION_COMMAND} identity`,
        triggers: trigger,
      })
      const fenceId = retry
        ? identity.stdout.apply((value: string) => {
            // A failed recheck must leave the original rollout identity available for recovery.
            const bytes = createHash('sha256').update(value.trim()).update(':').update(retry).digest()
            bytes[6] = (bytes[6] & 0x0f) | 0x80
            bytes[8] = (bytes[8] & 0x3f) | 0x80
            const hex = bytes.subarray(0, 16).toString('hex')
            return [hex.slice(0, 8), hex.slice(8, 12), hex.slice(12, 16), hex.slice(16, 20), hex.slice(20)].join('-')
          })
        : identity.stdout
      const fence = new command.local.Command(
        `${batch.resourceName}FenceOutbound`,
        {
          dir: registrationDir(),
          create: `${OUTBOUND_INSTALLATION_COMMAND} fence`,
          update: `${OUTBOUND_INSTALLATION_COMMAND} fence`,
          environment: { ...adminEnvironment, RUNNER_SLOTS: JSON.stringify(names), RUNNER_FENCE: fenceId },
          triggers: [fenceId, ...(retry ? [retry] : [])],
        },
        {
          dependsOn: [
            ...registered,
            ...(paused ? [paused] : []),
            ...(previousBatch ? [previousBatch] : []),
            ...previousQualifications,
          ],
        },
      )
      previousBatch = new gcp.osconfig.OsPolicyAssignment(
        batch.resourceName,
        {
          name: batch.name,
          project,
          // Zonal, like the hosts it selects.
          location: batch.zone,
          description: `BoxLite runner binary ${request.binary.identity}`,
          instanceFilter: {
            // AND stage and runner within each entry; entries themselves are ORed.
            // Dev and stage may share a project and logical runner names.
            inclusionLabels: hosts.map(({ slot }) => ({
              labels: { [RUNNER_LABEL]: runnerLabelValue(slot.controlPlaneRunnerName), 'boxlite-stage': $app.stage },
            })),
          },
          osPolicies: [
            {
              id: binaryPolicyId,
              mode: 'ENFORCEMENT',
              // Changing a policy triggers a fresh agent evaluation of the existing scripts.
              ...(retry ? { description: `BoxLite installation recheck ${retry}` } : {}),
              resourceGroups: [
                {
                  // Converge the deployment scope before the binary can start.
                  resources: binaryResources,
                },
              ],
            },
            {
              id: 'runner-nfs-client',
              mode: 'ENFORCEMENT',
              resourceGroups: [
                {
                  resources: [
                    {
                      id: 'install-nfs-common',
                      pkg: { desiredState: 'INSTALLED', apt: { name: 'nfs-common' } },
                    },
                  ],
                },
              ],
            },
          ],
          rollout: batch.rollout,
          skipAwaitRollout: false,
        },
        {
          aliases: batch.zone === legacyFleetZone && batch.resourceName !== 'RunnerBinary' ? [{ name: 'RunnerBinaryFleet' }] : [],
          // Scoped updates skip the VM resources, so artifact access is also a direct prerequisite.
          dependsOn: [...instances, ...dependsOn, ...staged, fence, ...(previousBatch ? [previousBatch] : [])],
          customTimeouts: { create: '40m', update: '40m' },
        },
      )
      const policy = previousBatch
      const assignment = policy.revisionId.apply((revision: string) =>
        JSON.stringify({ name: batch.name, revision, project, zone, binaryPolicyId }),
      )
      previousQualifications = []
      for (const { slot } of hosts) {
        const instance =
          instances[assignments.findIndex((entry) => entry.slot.controlPlaneRunnerName === slot.controlPlaneRunnerName)]
        const payload = $resolve([
          instance.networkInterfaces.apply((interfaces: { networkIp: string }[]) => interfaces[0]?.networkIp),
          instance.instanceId,
          workDiskIds.get(slot.controlPlaneRunnerName),
        ]).apply(([host, instanceId, diskId]) =>
          JSON.stringify([
            {
              name: slot.controlPlaneRunnerName,
              instanceName: slot.nameTag,
              instanceId,
              host,
              workDiskIds: [diskId],
              project,
              zone,
            },
          ]),
        )
        previousQualifications.push(
          new command.local.Command(
            `${slot.resourceName}QualifyOutbound`,
            {
              dir: registrationDir(),
              create: `${OUTBOUND_INSTALLATION_COMMAND} qualify`,
              update: `${OUTBOUND_INSTALLATION_COMMAND} qualify`,
              environment: {
                ...adminEnvironment,
                RUNNER_TARGET: request.binary.identity,
                RUNNER_SLOTS: payload,
                RUNNER_FENCE: fence.stdout,
                RUNNER_ASSIGNMENT: assignment,
              },
              triggers: [assignment, fence.stdout, payload, ...workflowAttempt],
            },
            { dependsOn: [policy, fence], customTimeouts: { create: '22m', update: '22m' } },
          ),
        )
      }
      qualifiedSlots.push(...previousQualifications)
    }

    new command.local.Command(
      'VerifyCompleteOutboundReady',
      {
        dir: registrationDir(),
        create: `${OUTBOUND_INSTALLATION_COMMAND} verify`,
        update: `${OUTBOUND_INSTALLATION_COMMAND} verify`,
        environment: {
          ...adminEnvironment,
          RUNNER_SLOTS: JSON.stringify(active.map(({ slot }) => ({ name: slot.controlPlaneRunnerName }))),
        },
        triggers: [...qualifiedSlots.map((slot) => slot.stdout), ...workflowAttempt],
      },
      { dependsOn: qualifiedSlots },
    )
    return { ids: instances.map((instance) => instance.id), ready: instances }
  }
