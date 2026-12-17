import type { DeployedResource } from '../../../src/components.ts'
import { runnerArtifactFor, runnerSelectorFromIdentity, type ResolvedRunnerBinary } from '../../runner-binary.ts'
import { renderRunnerBootInstaller } from '../../runner-boot.ts'
import { runnerInstallLock } from '../../runner-registry.ts'

export type RunnerPhase = 'api' | 'adopt' | 'policy' | 'boot' | 'confirm-startup' | 'retire-grant' | 'full-policy' | 'full'
export type ManualPolicy = {
  resourceName: string
  osPolicies: import('@pulumi/gcp/types/input.js').osconfig.OsPolicyAssignmentOsPolicy[]
}

// Manual updates replace only the binary. Managed agents still need their staged archives on repair.
export const usesStagedAgent = ({ osPolicies }: ManualPolicy) =>
  osPolicies.some(policy => policy.id === 'runner-opencode' || policy.id === 'runner-codex')

export type StartupContext = {
  phase: RunnerPhase
  resources: DeployedResource[]
  preview?: boolean
  preserveStartup?: ReadonlySet<string>
  manualBoot?: { needsAgentGrant: boolean; scripts: ReadonlyMap<string, string> }
  manualPolicy?: ManualPolicy
}

export const grantUrn = (app: string, stage: string) =>
  `urn:pulumi:${stage}::${app}::gcp:storage/bucketIAMMember:BucketIAMMember::RunnerArtifactsRead`

export function runnerInstances(app: string, stage: string, resources: DeployedResource[]) {
  const type = 'gcp:compute/instance:Instance'
  const prefix = `urn:pulumi:${stage}::${app}::${type}::`
  return resources.filter(r => !r.delete && r.type === type && r.urn.startsWith(prefix) &&
    /^Runner(?:-runner-[0-9]+)?$/.test(r.urn.slice(prefix.length)))
}

// Automation exports secrets as JSON encoded in SecretV1.plaintext. Never include the value in diagnostics.
export function checkpointValue(value: unknown, field: string): unknown {
  if (!value || typeof value !== 'object' || !('4dabf18193072939515e22adb298388d' in value)) return value
  if (value['4dabf18193072939515e22adb298388d'] === '1b47061264138c4ac30d75fd1eb44270' &&
      'plaintext' in value && typeof value.plaintext === 'string') {
    try { return JSON.parse(value.plaintext) } catch { /* Report the field without the script. */ }
  }
  throw new Error(`Cannot read protected ${field} from the checkpoint`)
}

function recordedMetadata(vm: DeployedResource): Record<string, unknown> {
  const metadata = checkpointValue(vm.inputs?.metadata, `${vm.urn} metadata`) ?? {}
  if (typeof metadata !== 'object' || Array.isArray(metadata)) throw new Error('Invalid Runner instance metadata')
  return metadata as Record<string, unknown>
}

function recordedStartup(vm: DeployedResource): string {
  const script = checkpointValue(vm.inputs?.metadataStartupScript ?? recordedMetadata(vm)['startup-script'], `${vm.urn} startup script`)
  if (typeof script !== 'string' || !script) throw new Error(`Missing recorded startup script for ${vm.urn}`)
  return script
}

/** Verify the old installer against the renderer before replacing any bytes from a VM checkpoint. */
export function manualRunnerBoot(vm: DeployedResource, binary: ResolvedRunnerBinary): string {
  const recorded = recordedStartup(vm)
  const unsupported = () => new Error(`Unrecognized startup installer for ${vm.urn}; publish the Runner configuration with mdeploy first`)
  const lock = '\n' + runnerInstallLock + '\n'
  const lockAt = recorded.indexOf(lock)
  const kernels = [...recorded.matchAll(/^KERNEL_PATH='[^'\n]+'\nKERNEL_ENV='\/etc\/boxlite\/kernel\.env'$/gm)]
  const end = kernels[0]?.index
  const start = lockAt + lock.length
  if (lockAt < 0 || lockAt !== recorded.lastIndexOf(lock) || kernels.length !== 1 || end === undefined || end <= start) {
    throw unsupported()
  }
  const installer = recorded.slice(start, end)
  const tag = /^RUNNER_TAG='v([0-9.]+)'$/m.exec(installer)?.[1]
  const identity = tag ?? /^installed_identity='([0-9.]+\+[a-f0-9]{40})'$/m.exec(installer)?.[1]
  const selector = identity && runnerSelectorFromIdentity(identity)
  if (!selector) throw unsupported()
  const pins = /^RUNNER_MANIFEST='(sha256:[a-f0-9]{64})'\nRUNNER_ARCHIVE='(sha256:[a-f0-9]{64})'\nRUNNER_REVISION='([a-f0-9]{40})'$/m.exec(installer)
  const bucket = /^gcloud storage cp "gs:\/\/([a-z0-9.-]+)\/runner\//m.exec(installer)?.[1]
  if (selector.kind === 'build' && !bucket) throw unsupported()
  const metadata = pins && tag
    ? JSON.stringify({ tag: 'v' + tag, sha: pins[3], runner: { manifest: pins[1], archive: pins[2] } })
    : undefined
  let expected: string
  try {
    const prior = runnerArtifactFor({ selector, staging: bucket ? { cloud: 'gcp', bucket } : undefined, metadata })
    expected = renderRunnerBootInstaller({ ...prior, identity })
  } catch {
    throw unsupported()
  }
  if (installer.trim() !== expected.trim()) throw unsupported()
  return recorded.slice(0, start) + renderRunnerBootInstaller(binary) + '\n\n' + recorded.slice(end)
}

export function startupScript(vm: DeployedResource | undefined, context: StartupContext,
  candidate: () => $util.Output<string>): $util.Output<string> {
  if (!vm) return $util.secret(candidate())
  if (context.preserveStartup?.has(vm.urn)) return $util.secret(recordedStartup(vm))
  const legacy = vm.inputs?.metadataStartupScript
  const publishing = context.phase === 'boot' || context.phase === 'full'
  if (publishing && legacy === undefined) {
    if (!context.manualBoot) return $util.secret(candidate())
    const script = context.manualBoot.scripts.get(vm.urn)
    if (!script) throw new Error(`Missing manual startup target for ${vm.urn}`)
    return $util.secret(script)
  }
  if (publishing && !context.preview) throw new Error('Runner startup field still needs adoption; retry the deployment')
  return $util.secret(recordedStartup(vm))
}

/** A scoped VM target may change only the startup key, including during field adoption. */
export function ignoreInstanceChanges(vm: DeployedResource | undefined, phase: RunnerPhase,
  args: { metadata: Record<string, unknown> }): string[] {
  if (!vm || phase === 'full' || phase === 'full-policy') return ['machineType', 'bootDisk', 'attachedDisks']
  const fields = new Set([...Object.keys(vm.inputs ?? {}), ...Object.keys(args)])
  const metadata = new Set([...Object.keys(recordedMetadata(vm)), ...Object.keys(args.metadata)])
  return [
    ...[...fields].filter(k => !k.startsWith('__') && k !== 'metadata' && k !== 'metadataStartupScript'),
    ...[...metadata].filter(k => k !== 'startup-script').map(k => `metadata[${JSON.stringify(k)}]`),
  ]
}
