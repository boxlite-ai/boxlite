// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import type { Components, DeployedResource } from './components.ts'
import { sleepSeconds, spawnWith, waitForPolicyReports, type RunCommand } from './upgrade-runners.ts'
import { runnerPolicyBatches, type RunnerBinary, type RunnerSlot } from '../stack/runners.ts'

type Input = {
  app: string
  stage: string
  project: string
  components: Components
  resources: DeployedResource[]
  fleet: RunnerSlot[]
  selected: RunnerBinary
  rollback?: boolean
  sleep?: typeof sleepSeconds
  run?: RunCommand
}

function versionNumber(identity: string) {
  const parts = /^(\d+)\.(\d+)\.(\d+)(?:\+[a-f0-9]{40})?$/.exec(identity)
  if (!parts) throw new Error('Cannot establish the assigned Runner version')
  return parts.slice(1, 4).map((part) => BigInt(part))
}

// A queued workflow may follow an interrupted rollout. Inspect the live
// assignment before changing startup metadata or rolling any API writer.
export function verifyPreviousRollout({
  app,
  stage,
  project,
  components,
  resources,
  fleet,
  selected,
  rollback = false,
  sleep = sleepSeconds,
  run = spawnWith(),
}: Input): void {
  const started = Date.now()
  const prefix = `urn:pulumi:${stage}::${app}::`
  const policies = resources.filter((r) =>
    r.urn.startsWith(prefix + 'gcp:osconfig/osPolicyAssignment:OsPolicyAssignment::RunnerBinary'),
  )
  const machines = resources.filter((r) => r.urn.startsWith(prefix + 'gcp:compute/instance:Instance::Runner'))
  if (!rollback && components === 'api+runner' && !policies.length && !machines.length) return
  if (!policies.length || !machines.length || [...machines, ...policies].some((r) => r.delete))
    throw new Error('Reconcile the previous Runner deployment before Apply')
  const instance = (slot: RunnerSlot) => machines.find((r) => r.urn.endsWith('::' + slot.resourceName))
  const batches = runnerPolicyBatches({ app, stage }, fleet, (slot) => instance(slot)?.inputs?.zone ?? '')
  const pending = new Set(batches)
  if (rollback && (machines.length !== fleet.length || policies.length !== batches.length))
    throw new Error('Reconcile the Runner fleet before API rollback')
  for (const policy of policies) {
    const { name, location, osPolicies } = policy.inputs ?? {}
    const revision = policy.outputs?.revisionId
    if (
      !name ||
      !location ||
      !revision ||
      !osPolicies?.length ||
      ![project, name, location].every((value) => /^[a-z][a-z0-9-]*[a-z0-9]$/.test(value))
    )
      throw new Error('Incomplete Runner assignment in stack state')
    const result = run('gcloud', [
      'compute',
      'os-config',
      'os-policy-assignments',
      'describe',
      name,
      `--project=${project}`,
      `--location=${location}`,
      '--format=json',
    ])
    const live = result.ok && JSON.parse(result.stdout)
    if (
      !live ||
      live.revisionId !== revision ||
      !live.baseline ||
      live.reconciling ||
      live.deleted ||
      live.rolloutState !== 'SUCCEEDED'
    )
      throw new Error('Resolve pending or changed Runner assignments before Apply')
    const swaps = osPolicies
      .flatMap((p) => p.resourceGroups ?? [])
      .flatMap((g) => g.resources ?? [])
      .filter((r) => r.id === 'swap-binary')
    const script = swaps[0]?.exec?.enforce?.script
    const identities = new Set([...(script?.matchAll(/^TARGET="([^"]+)"$/gm) ?? [])].map((m) => m[1]))
    const [identity] = identities
    if (swaps.length !== 1 || !script || identities.size !== 1 || !identity)
      throw new Error('Ambiguous Runner identity in stack state')
    if (components !== 'api' && selected.source === 'release') {
      const previous = versionNumber(identity)
      const next = versionNumber(selected.identity)
      const order = previous.findIndex((part, i) => part !== next[i])
      if (order !== -1 && previous[order] > next[order])
        throw new Error('Runner downgrade refused. Deploy a forward fix.')
    }
    if (components !== 'api' && !rollback) continue
    const batch = batches.find((b) => b.name === name && b.zone === location)
    if (!batch || !pending.delete(batch) || !script.includes('verify_live_runner'))
      throw new Error('Use api+runner to establish Runner proof')
    // Both rollback shapes replace the API before any Runner changes.
    // Require a new evaluation of the installed process on every host.
    const revisionTime = Date.parse(live.revisionCreateTime)
    waitForPolicyReports({
      targets: batch.hosts.map((slot) => instance(slot)?.outputs?.instanceId ?? ''),
      project,
      zone: location,
      assignment: name,
      identity,
      revision,
      osPolicies: osPolicies.map((p) => ({ id: p.id ?? '' })),
      since: rollback ? Math.max(started, revisionTime) : revisionTime,
      deadlineSeconds: rollback ? 900 : 1,
      run,
      sleep,
      log: () => {},
    })
  }
}
