import type { Cloud } from 'mstage/config'
import type { Intent } from './deploy.ts'
import { runnerFleetFrom } from './stack-env.ts'
import { runnerSelectorFromIdentity, type RunnerBinarySelector } from '../stack/runner-binary.ts'
import { runnerDataDiskNameFor, runnerPolicyBatches } from '../stack/runners.ts'
import { checkpointValue, grantUrn, runnerInstances } from '../stack/providers/gcp/runner-startup.ts'
import { DATA_DISK_DEVICE, runnerLabelValue } from '../stack/providers/gcp/runners.ts'

export type Components = 'api+runner' | 'api' | 'runner'

/** Shared by CLI and adapters: unsupported scopes must never become full deployments. */
export const deploymentComponents = ({
  value = 'api+runner',
  home,
  intent = 'deploy',
}: {
  value?: unknown
  home: Cloud
  intent?: Intent
}): Components => {
  if (value !== 'api+runner' && value !== 'api' && value !== 'runner')
    throw new Error('--components must be api+runner, api, or runner')
  if (value !== 'api+runner') {
    if (home !== 'gcp')
      throw new Error('AWS/SST does not support independent API/Runner deployment; use --components api+runner')
    if (intent !== 'deploy' && intent !== 'diff')
      throw new Error('--components api or runner supports deploy and --diff only')
  }
  return value
}

export type DeployedResource = {
  urn: string
  type: string
  delete?: boolean
  dependencies?: string[]
  outputs?: { name?: string; location?: string; revisionId?: string; attachedDisks?: unknown }
  inputs?: {
    attachedDisks?: unknown
    machineType?: string
    metadata?: unknown
    metadataStartupScript?: unknown
    zone?: string
    location?: string
    description?: string
    labels?: Record<string, string>
    instanceFilter?: {
      all?: boolean
      inclusionLabels?: { labels: Record<string, string> }[]
      exclusionLabels?: unknown[]
      inventories?: unknown[]
    }
  }
}

type ScopedStage = {
  app: string
  stage: string
  resources: DeployedResource[]
  environment: NodeJS.ProcessEnv
}

const API = 'gcp:cloudrunv2/service:Service'
const POLICY = 'gcp:osconfig/osPolicyAssignment:OsPolicyAssignment'
const INSTANCE = 'gcp:compute/instance:Instance'
const labelsKey = (labels: Record<string, string> = {}) => JSON.stringify(Object.entries(labels).sort())

const fullDeployment = (components: Components) =>
  new Error(`${components} resources or fleet do not match the existing stage; run a full --components api+runner deployment first`)

/** Use the same VM-to-slot mapping for policy membership and the disk identity published at boot. */
export function runnerInventory({ app, stage, environment, resources }: ScopedStage) {
  const prefix = `urn:pulumi:${stage}::${app}::${INSTANCE}::`
  const fleet = runnerFleetFrom({ app, stage, environment })
  const slots = new Map(fleet.map(slot => [prefix + slot.resourceName, slot]))
  return { app, stage, slots, instances: runnerInstances(app, stage, resources) }
}

/** A missing list cannot vouch for the mount. A conflicting record must still stop publication. */
function verifyDataDisk(vm: DeployedResource, project: string, name: string, log: (line: string) => void) {
  const { urn, inputs } = vm
  const zone = inputs?.zone
  if (typeof zone !== 'string' || !/^[a-z0-9-]+$/.test(zone)) throw new Error(`Missing or invalid VM zone for ${urn}`)
  const expected = `projects/${project}/zones/${zone}/disks/${name}`
  const sources = [
    expected,
    `https://www.googleapis.com/compute/v1/${expected}`,
    `https://compute.googleapis.com/compute/v1/${expected}`,
  ]
  const missing: string[] = []
  for (const field of ['inputs', 'outputs'] as const) {
    const location = `${urn} ${field}.attachedDisks`
    const disks = checkpointValue(vm[field]?.attachedDisks, location)
    if (disks === undefined || (Array.isArray(disks) && !disks.length)) {
      missing.push(field + '.attachedDisks')
      continue
    }
    const matches = Array.isArray(disks) ? disks.filter(disk => disk?.deviceName === DATA_DISK_DEVICE) : []
    if (matches.length !== 1 || !sources.includes(matches[0].source)) {
      throw new Error(`${location} requires exactly one ${DATA_DISK_DEVICE} pointing to ${expected}. Verify the attachment and migrate data before retrying.`)
    }
  }
  if (!missing.length) return true
  log(`Warning: ${urn} lacks ${DATA_DISK_DEVICE} in ${missing.join(' and ')}. Keeping the recorded startup script. Verify the mount before resizing.`)
  return false
}

/** Installer-only updates keep the recorded mount and resize configuration. */
export function runnerStartupPlan(
  { app, stage, slots, instances }: ReturnType<typeof runnerInventory>,
  script: { project: string } | 'installer-only',
  log: (line: string) => void,
) {
  const preserveStartup = new Set<string>()
  const legacy: string[] = []
  let hasExisting = false
  for (const vm of instances) {
    const slot = slots.get(vm.urn)
    if (!slot) continue
    hasExisting = true
    if (script !== 'installer-only') {
      const disk = runnerDataDiskNameFor({ app, stage, host: slot.nameTag })
      if (!verifyDataDisk(vm, script.project, disk, log)) preserveStartup.add(vm.urn)
    }
    if (vm.inputs?.metadataStartupScript !== undefined) legacy.push(vm.urn)
  }
  return { preserveStartup, legacy: legacy.sort(), desiredVMs: [...slots.keys()].sort(), hasExisting }
}

/** Resolve membership independently of artifact identity so a partial policy rollout can be retried. */
export function readRunnerState(input: ScopedStage) {
  const { app, stage, resources } = input
  const prefix = `urn:pulumi:${stage}::${app}::`
  const inventory = runnerInventory(input)
  const { slots, instances } = inventory
  if (instances.length !== slots.size) throw fullDeployment('runner')
  const byUrn = new Map(instances.map(vm => [vm.urn, vm]))
  const hosts = Array.from(slots, ([urn, slot]) => {
    const vm = byUrn.get(urn)
    const labels = labelsKey({ 'boxlite-runner': runnerLabelValue(slot.controlPlaneRunnerName), 'boxlite-stage': stage })
    if (!vm?.inputs?.zone || labelsKey(vm.inputs.labels) !== labels) throw fullDeployment('runner')
    return { zone: vm.inputs.zone, labels, name: slot.nameTag }
  })

  const base = `${prefix}${POLICY}::RunnerBinary`
  const recorded = resources.filter(({ urn, type, delete: removed }) =>
    !removed && type === POLICY && (urn === base || urn === base + 'Fleet' || urn.startsWith(base + 'Fleet-')),
  )
  const batches = runnerPolicyBatches({ app, stage }, hosts, host => host.zone)
  if (recorded.length !== batches.length) throw fullDeployment('runner')
  const policies = batches.map(batch => {
    const policy = recorded.find(r => r.urn === `${prefix}${POLICY}::${batch.resourceName}`)
    const filter = policy?.inputs?.instanceFilter
    const expected = batch.hosts.map(host => host.labels).sort()
    const actual = filter?.inclusionLabels?.map(entry => labelsKey(entry.labels)).sort()
    if (!policy || policy.inputs?.location !== batch.zone || filter?.all || filter?.exclusionLabels?.length ||
        filter?.inventories?.length || JSON.stringify(actual) !== JSON.stringify(expected)) {
      throw fullDeployment('runner')
    }
    return policy
  })
  const grant = grantUrn(app, stage)
  return {
    ...inventory, policies, grant, batches,
    hasGrant: resources.some(r => !r.delete && r.urn === grant),
    // A release-to-build transition may create the grant for the first time.
    policyTargets: [...policies.map(p => p.urn), grant + '*'],
    bootTargets: [...instances.map(vm => vm.urn).sort(), grant + '*'],
  }
}

type RunnerState = ReturnType<typeof readRunnerState>

export function componentTargets(input: ScopedStage & { components: Exclude<Components, 'api+runner'> }): string[] {
  const { components, app, stage, resources } = input
  switch (components) {
    case 'api': {
      const prefix = `urn:pulumi:${stage}::${app}::`
      const targets = ['Api', 'CloudAppWorker'].map(name => `${prefix}${API}::${name}`)
      if (targets.some(urn => !resources.some(r => !r.delete && r.type === API && r.urn === urn))) {
        throw fullDeployment('api')
      }
      return [...targets, `${prefix}gcp:secretmanager/secretIamMember:SecretIamMember::ApiSecretAccess-*`]
    }
    case 'runner':
      return readRunnerState(input).policyTargets
    default: {
      const unsupported: never = components
      throw new Error(`Unsupported deployment component: ${unsupported}`)
    }
  }
}

export type LookupPolicyRevision = (name: string, location: string) => string

/** Check for OS Config changes made outside the stage stack. */
export function verifyRunnerPolicyRevisions({ policies }: RunnerState, lookup: LookupPolicyRevision): void {
  for (const policy of policies) {
    const { name, location, revisionId } = policy.outputs ?? {}
    if (!name || !location || !revisionId || lookup(name, location) !== revisionId) {
      throw new Error(`Cannot confirm the live OS Config revision for ${policy.urn}; reconcile the policy before publishing Runner boot metadata`)
    }
  }
}

export function installedRunnerSelector({ policies, hasGrant }: RunnerState): RunnerBinarySelector {
  const descriptions = new Set(policies.map(policy => policy.inputs?.description))
  const [description] = descriptions
  const identity = typeof description === 'string' && /^BoxLite runner binary (\S+)$/.exec(description)?.[1]
  const selector = identity && runnerSelectorFromIdentity(identity)
  if (descriptions.size !== 1 || !selector || (selector.kind === 'build' && !hasGrant)) {
    throw new Error('Cannot establish the installed Runner artifact and its read grant; use --components api+runner')
  }
  return selector
}
