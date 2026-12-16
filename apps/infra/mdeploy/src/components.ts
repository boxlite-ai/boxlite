import type { Cloud } from 'mstage/config'
import type { Intent } from './deploy.ts'
import { runnerFleetFrom } from './stack-env.ts'
import { runnerSelectorFromIdentity, type RunnerBinarySelector } from '../stack/runner-binary.ts'
import { runnerPolicyBatches } from '../stack/runners.ts'
import { grantUrn, runnerInstances } from '../stack/providers/gcp/runner-startup.ts'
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
  outputs?: { name?: string; location?: string; revisionId?: string }
  inputs?: {
    attachedDisks?: unknown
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

/** Verify each retained VM can boot the selected script before planning field adoption. */
export function startupAdoptionTargets(instances: DeployedResource[], script: 'generated' | 'installer-only'): string[] {
  const targets: string[] = []
  for (const { urn, inputs } of instances) {
    // Pulumi preserves the recorded attachment. An installer-only edit preserves the recorded mount steps too.
    const disks = inputs?.attachedDisks
    const attached = Array.isArray(disks) && disks.some(disk => disk?.deviceName === DATA_DISK_DEVICE)
    if (script === 'generated' && !attached) {
      throw new Error(`${urn} needs an attached ${DATA_DISK_DEVICE} disk. Migrate the VM before deploying its startup script.`)
    }
    if (inputs?.metadataStartupScript !== undefined) targets.push(urn)
  }
  return targets.sort()
}

/** Resolve membership independently of artifact identity so a partial policy rollout can be retried. */
export function readRunnerState({ app, stage, resources, environment }: ScopedStage) {
  const prefix = `urn:pulumi:${stage}::${app}::`
  const fleet = runnerFleetFrom({ environment, app, stage })
  const instances = runnerInstances(app, stage, resources)
  if (instances.length !== fleet.length) throw fullDeployment('runner')
  const byUrn = new Map(instances.map(vm => [vm.urn, vm]))
  const hosts = fleet.map(slot => {
    const vm = byUrn.get(`${prefix}${INSTANCE}::${slot.resourceName}`)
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
    instances, policies, grant, batches,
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
