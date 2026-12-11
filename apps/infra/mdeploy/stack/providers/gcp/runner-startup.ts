import type { DeployedResource } from '../../../src/components.ts'

export type RunnerPhase = 'api' | 'adopt' | 'policy' | 'boot' | 'full-policy' | 'full'
export type ManualPolicy = {
  resourceName: string
  osPolicies: import('@pulumi/gcp/types/input.js').osconfig.OsPolicyAssignmentOsPolicy[]
}
export type StartupContext = {
  phase: RunnerPhase
  resources: DeployedResource[]
  preview?: boolean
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
function checkpointValue(value: unknown): unknown {
  if (!value || typeof value !== 'object' || !('4dabf18193072939515e22adb298388d' in value)) return value
  if (value['4dabf18193072939515e22adb298388d'] === '1b47061264138c4ac30d75fd1eb44270' &&
      'plaintext' in value && typeof value.plaintext === 'string') {
    try { return JSON.parse(value.plaintext) } catch { /* Report the field without the script. */ }
  }
  throw new Error('Cannot read the protected Runner startup input from the checkpoint')
}

function recordedMetadata(vm: DeployedResource): Record<string, unknown> {
  const metadata = checkpointValue(vm.inputs?.metadata) ?? {}
  if (typeof metadata !== 'object' || Array.isArray(metadata)) throw new Error('Invalid Runner instance metadata')
  return metadata as Record<string, unknown>
}

export function startupScript(vm: DeployedResource | undefined, context: StartupContext,
  candidate: $util.Output<string>): $util.Output<string> {
  if (!vm) return $util.secret(candidate)
  const legacy = vm.inputs?.metadataStartupScript
  const publishing = context.phase === 'boot' || context.phase === 'full'
  if (publishing && legacy === undefined) return $util.secret(candidate)
  if (publishing && !context.preview) throw new Error('Runner startup field still needs adoption; retry the deployment')
  const script = checkpointValue(legacy ?? recordedMetadata(vm)['startup-script'])
  if (typeof script !== 'string' || !script) throw new Error(`Missing recorded startup script for ${vm.urn}`)
  return $util.secret(script)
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
