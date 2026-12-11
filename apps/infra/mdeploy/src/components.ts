import type { Cloud } from 'mstage/config'
import type { Intent } from './deploy.ts'
import { runnerFleetFrom } from './stack-env.ts'
import { runnerSelectorFromIdentity, type RunnerBinarySelector } from '../stack/runner-binary.ts'
import { runnerPolicyBatches } from '../stack/runners.ts'
import { grantUrn, runnerInstances } from '../stack/providers/gcp/runner-startup.ts'
import { runnerLabelValue } from '../stack/providers/gcp/runners.ts'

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

export function runnerStartupTargets({ app, stage, resources }: ScopedStage): string[] {
  const vms = runnerInstances(app, stage, resources).map(vm => vm.urn).sort()
  return [...vms, grantUrn(app, stage) + '*']
}

/** Require an existing workload; permission patterns also cover grants first declared by this update. */
export const componentTargets = ({
  components,
  app,
  stage,
  resources,
  environment,
}: ScopedStage & { components: Exclude<Components, 'api+runner'> }): string[] => {
  const prefix = `urn:pulumi:${stage}::${app}::`
  const existing = (type: string, name: string) =>
    resources.find(
      (resource) => !resource.delete && resource.type === type && resource.urn === `${prefix}${type}::${name}`,
    )
  const fullDeployment = () =>
    new Error(
      `${components} resources or fleet do not match the existing stage; run a full --components api+runner deployment first`,
    )
  switch (components) {
    case 'api': {
      const api = existing(API, 'Api')
      const worker = existing(API, 'CloudAppWorker')
      if (!api || !worker) throw fullDeployment()
      return [api.urn, worker.urn, `${prefix}gcp:secretmanager/secretIamMember:SecretIamMember::ApiSecretAccess-*`]
    }
    case 'runner': {
      const fleet = runnerFleetFrom({ environment, app, stage })
      const instances = runnerInstances(app, stage, resources)
      if (instances.length !== fleet.length) throw fullDeployment()
      for (const slot of fleet) {
        const instance = existing(INSTANCE, slot.resourceName)
        if (
          !instance?.inputs?.zone ||
          labelsKey(instance.inputs?.labels) !==
            labelsKey({ 'boxlite-runner': runnerLabelValue(slot.controlPlaneRunnerName), 'boxlite-stage': stage })
        )
          throw fullDeployment()
      }
      const batches = runnerPolicyBatches({ app, stage }, fleet, slot => existing(INSTANCE, slot.resourceName)!.inputs!.zone!)
      const targets = batches.map((batch) => {
        const policy = existing(POLICY, batch.resourceName)
        const filter = policy?.inputs?.instanceFilter
        const expected = batch.hosts
          .map((slot) =>
            labelsKey({ 'boxlite-runner': runnerLabelValue(slot.controlPlaneRunnerName), 'boxlite-stage': stage }),
          )
          .sort()
        const recorded = filter?.inclusionLabels?.map(({ labels }) => labelsKey(labels)).sort()
        if (
          !policy ||
          policy.inputs?.location !== batch.zone ||
          filter?.all ||
          filter?.exclusionLabels?.length ||
          filter?.inventories?.length ||
          JSON.stringify(recorded) !== JSON.stringify(expected)
        )
          throw fullDeployment()
        return policy.urn
      })
      // A release-to-build transition needs this grant even when it was absent from the old state.
      return [...targets, `${prefix}gcp:storage/bucketIAMMember:BucketIAMMember::RunnerArtifactsRead*`]
    }
    default: {
      const unsupported: never = components
      throw new Error(`Unsupported deployment component: ${unsupported}`)
    }
  }
}

export type LookupPolicyRevision = (name: string, location: string) => string

/** A manual runner:update writes OS Config directly, outside Pulumi history. */
export function verifyRunnerPolicyRevisions(input: ScopedStage, lookup: LookupPolicyRevision): void {
  const targets = new Set(componentTargets({ ...input, components: 'runner' }))
  for (const policy of input.resources.filter(r => !r.delete && r.type === POLICY && targets.has(r.urn))) {
    const { name, location, revisionId } = policy.outputs ?? {}
    if (!name || !location || !revisionId || lookup(name, location) !== revisionId) {
      throw new Error(`Cannot confirm the live OS Config revision for ${policy.urn}; reconcile the policy before publishing Runner boot metadata`)
    }
  }
}

/** API rollouts must declare the artifact grant used by the installed Runner fleet. */
export function installedRunnerSelector(input: ScopedStage): RunnerBinarySelector {
  const { app, stage, resources } = input
  const prefix = `urn:pulumi:${stage}::${app}::`
  const targets = componentTargets({ ...input, components: 'runner' })
  const policyUrn = `${prefix}${POLICY}::RunnerBinary`
  const recordedPolicies = resources.filter(({ urn, type, delete: removed }) =>
    !removed && type === POLICY && (urn === policyUrn || urn === policyUrn + 'Fleet' || urn.startsWith(policyUrn + 'Fleet-')),
  )
  const policyTargets = targets.filter(urn => urn.startsWith(`${prefix}${POLICY}::`))
  const consistentPolicies = recordedPolicies.length === policyTargets.length &&
    policyTargets.every(urn => recordedPolicies.some(policy => policy.urn === urn))
  const descriptions = new Set(recordedPolicies.map(policy => policy.inputs?.description))
  const [description] = descriptions
  const identity = typeof description === 'string' && /^BoxLite runner binary (\S+)$/.exec(description)?.[1]
  const selector = identity && runnerSelectorFromIdentity(identity)
  const artifactGrant = grantUrn(app, stage)
  const hasGrant = resources.some(resource => !resource.delete && resource.urn === artifactGrant)
  if (!consistentPolicies || descriptions.size !== 1 || !selector || (selector.kind === 'build' && !hasGrant)) {
    throw new Error('Cannot establish the installed Runner artifact and its read grant; use --components api+runner')
  }
  return selector
}
