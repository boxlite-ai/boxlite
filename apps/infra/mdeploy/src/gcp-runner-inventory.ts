import { runnerNamePrefix } from '../stack/runners.ts'
import type { readRunnerState } from './components.ts'
import type { RunCommand } from './upgrade-runners.ts'

export class RunnerUpdateError extends Error {
  constructor(message: string) {
    super(message)
    this.name = 'RunnerUpdateError'
  }
}

export const labelsKey = (labels: Record<string, string> = {}) => JSON.stringify(Object.entries(labels).sort())

export const runnerLabelsKey = (stage: string, runner: string) =>
  labelsKey({ 'boxlite-runner': runner, 'boxlite-stage': stage })

export type RunnerFilter = {
  all?: boolean
  inclusionLabels?: { labels: Record<string, string> }[]
  exclusionLabels?: unknown[]
  inventories?: unknown[]
}

export function matchesRunnerFilter(filter: RunnerFilter | undefined, expected: string[]) {
  const actual = filter?.inclusionLabels?.map(entry => labelsKey(entry.labels)).sort()
  return !filter?.all && !filter?.exclusionLabels?.length && !filter?.inventories?.length &&
    JSON.stringify(actual) === JSON.stringify([...expected].sort())
}

export const gcpHosts = ({
  project,
  region,
  run,
  prefix,
  stage,
}: {
  project: string
  region: string
  run: RunCommand
  prefix: string
  stage: string
}) => {
  const listed = run('gcloud', [
    'compute',
    'instances',
    'list',
    `--project=${project}`,
    `--filter=name~^${prefix} AND zone~/${region}-[a-z]$`,
    '--format=json(id,name,labels,zone,status)',
  ])
  if (!listed.ok) throw new RunnerUpdateError(`could not list the fleet: ${listed.stderr || '(no stderr)'}`)
  return (JSON.parse(listed.stdout) as { id: string; name: string; zone: string; status: string; labels?: Record<string, string> }[])
    .map(({ id, name, labels, status, zone: location }) => {
      if (labels?.['boxlite-stage'] !== stage) {
        throw new RunnerUpdateError(`${name} has no matching stage label; reconcile the fleet through mdeploy`)
      }
      if (status !== 'RUNNING') throw new RunnerUpdateError(`${name} must be running before rolling the fleet`)
      const zone = location?.split('/').at(-1)
      if (!zone || zone.slice(0, -2) !== region || !/^[a-z]+-[a-z]+[0-9]+-[a-z]$/.test(zone)) {
        throw new RunnerUpdateError(`Invalid runner location for ${name}`)
      }
      return { id, zone, target: name, label: name, policyLabel: labels['boxlite-runner'] }
    })
}

/** Zone inventory is independent of the VMs: a policy can survive its last host. */
export function verifyAssignmentInventory(
  batches: readonly { name: string; zone: string }[],
  project: string,
  region: string,
  run: RunCommand,
): void {
  const canary = batches[0]?.name
  if (!canary) throw new RunnerUpdateError('Cannot check runner assignments without a canary')
  const inventory = run('gcloud', ['compute', 'regions', 'describe', region, `--project=${project}`, '--format=json(zones)'])
  if (!inventory.ok) throw new RunnerUpdateError(`Could not discover zones in ${region}`)
  const { zones } = JSON.parse(inventory.stdout) as { zones: string[] }
  const expected = new Set(batches.map(batch => `${batch.zone}/${batch.name}`))
  for (const location of zones) {
    const zone = location.split('/').at(-1)
    if (!zone) throw new RunnerUpdateError(`Missing zone name in the ${region} inventory`)
    const listed = run('gcloud', [
      'compute', 'os-config', 'os-policy-assignments', 'list',
      `--project=${project}`, `--location=${zone}`, '--format=json(name)',
    ])
    if (!listed.ok) throw new RunnerUpdateError(`Could not read runner assignments in ${zone}`)
    for (const policy of JSON.parse(listed.stdout) as { name: string }[]) {
      const name = policy.name.split('/').at(-1)
      if (name !== canary && name !== canary + '-fleet') continue
      if (!expected.delete(`${zone}/${name}`)) {
        throw new RunnerUpdateError(`Assignment ${zone}/${name} has no matching runner; reconcile through mdeploy`)
      }
    }
  }
  if (expected.size) throw new RunnerUpdateError(`Missing runner assignments: ${[...expected].join(', ')}; run mdeploy`)
}

export function verifyLiveRunnerInventory(
  { app, stage, batches }: ReturnType<typeof readRunnerState>, project: string, region: string, run: RunCommand,
) {
  const expected = new Map(batches.flatMap(batch => batch.hosts).map(host => [host.name, host]))
  const online = gcpHosts({ project, region, run, prefix: runnerNamePrefix({ app, stage }), stage })
  for (const { target, id, zone, policyLabel } of online) {
    const host = expected.get(target)
    if (!host || !id || host.instanceId !== id || host.zone !== zone || !policyLabel ||
        host.labels !== runnerLabelsKey(stage, policyLabel)) {
      throw new RunnerUpdateError(`Live Runner fleet differs from the checkpoint at ${zone}/${target}`)
    }
    expected.delete(target)
  }
  if (expected.size) throw new RunnerUpdateError(`Missing Runner fleet members: ${[...expected.keys()].join(', ')}`)
  verifyAssignmentInventory(batches, project, region, run)
}
