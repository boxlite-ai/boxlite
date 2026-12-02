import { setTimeout } from 'node:timers/promises'
import { instanceFor } from 'naming'
import { runnerPolicyBatches } from '../stack/runners.ts'
import { runnerFleetFrom } from './stack-env.ts'
import type { RunCommand } from './upgrade-runners.ts'

export const GCP_ROLLOUT_COMMAND_TIMEOUT_MS = 30_000
// Idle instances can stay alive for 15 minutes. Sampling and visibility add up to three minutes.
const GCP_ROLLOUT_TIMEOUT_MS = 18 * 60_000

type TrafficTarget = { revisionName?: string; percent?: number; tag?: string }
type CloudRunService = {
  status?: {
    latestReadyRevisionName?: string
    latestCreatedRevisionName?: string
    traffic?: TrafficTarget[]
    conditions?: Array<{ type: string; status: string }>
  }
}
type InstanceSeries = {
  metric?: { labels?: { state?: 'active' | 'idle' } }
  resource?: { labels?: { revision_name?: string } }
  points?: Array<{ interval?: { endTime?: string }; value?: { int64Value?: string } }>
}
type CloudRunRevision = {
  metadata?: { name?: string; labels?: Record<string, string> }
  spec?: { containers?: Array<{ image?: string }> }
  status?: { conditions?: Array<{ status?: string; reason?: string }> }
}

function readCommand<T>(run: RunCommand, operation: string[], label: string): T {
  const result = run('gcloud', [...operation, '--format=json'])
  if (!result.ok) throw new Error(`Could not read ${label}`)
  return JSON.parse(result.stdout) as T
}

export const proxyReleaseLabel = 'boxlite-proxy-release'

export function readServingRevision(run: RunCommand, service: string, coordinates: string[]) {
  const { status } = readCommand<CloudRunService>(
    run,
    ['run', 'services', 'describe', service, ...coordinates],
    'API rollout',
  )
  const ready = status?.latestReadyRevisionName
  if (
    !ready ||
    ready !== status?.latestCreatedRevisionName ||
    !status.conditions?.some(({ type, status }) => type === 'Ready' && status === 'True') ||
    !status.traffic?.length ||
    status.traffic.some(({ revisionName, percent, tag }) => revisionName !== ready && ((percent ?? 0) > 0 || !!tag)) ||
    status.traffic.reduce((sum, route) => sum + (route.percent ?? 0), 0) !== 100
  ) {
    throw new Error(
      'The current API revision must be ready and own all Cloud Run traffic before opening proxy admission',
    )
  }
  return ready
}

export function readProxyRevision(run: RunCommand, service: string, coordinates: string[]) {
  const revision = readServingRevision(run, service, coordinates)
  const detail = readCommand<CloudRunRevision>(
    run,
    ['run', 'revisions', 'describe', revision, ...coordinates],
    'serving API revision',
  )
  return {
    revision,
    marker: detail.metadata?.labels?.[proxyReleaseLabel],
    apiImage: detail.spec?.containers?.[0]?.image,
  }
}

function readRunnerPolicies(
  run: RunCommand,
  {
    app,
    stage,
    environment,
    stoppedRunnerSlots,
    apiOnly = false,
  }: {
    app: string
    stage: string
    environment: Record<string, string>
    stoppedRunnerSlots: ReadonlySet<string>
    apiOnly?: boolean
  },
  coordinates: string[],
) {
  const batches = (apiOnly ? [] : runnerPolicyBatches({ app, stage }, runnerFleetFrom({ app, stage, environment })))
    .map((batch) => ({
      ...batch,
      hosts: batch.hosts.filter(({ resourceName }) => !stoppedRunnerSlots.has(resourceName)),
    }))
    .filter(({ hosts }) => hosts.length > 0)
  if (!apiOnly && !batches.length) throw new Error('GCP proxy rollout requires at least one Runner')
  return batches.map((batch) => {
    const assignment = readCommand<{ revisionId?: string }>(
      run,
      ['compute', 'os-config', 'os-policy-assignments', 'describe', batch.name, ...coordinates],
      batch.name,
    )
    if (!assignment.revisionId) throw new Error(`No rollout revision for ${batch.name}`)
    return { ...batch, revisionId: assignment.revisionId }
  })
}

export function readProxyFleet(
  run: RunCommand,
  rollout: Parameters<typeof readRunnerPolicies>[1],
  coordinates: string[],
): string {
  return JSON.stringify(
    readRunnerPolicies(run, rollout, coordinates).map(({ name, revisionId, hosts }) => [
      name,
      revisionId,
      hosts.map(({ resourceName }) => resourceName),
    ]),
  )
}

async function readInstanceCounts(
  project: string,
  region: string,
  service: string,
  start: number,
  run: RunCommand,
  remaining: () => number,
): Promise<InstanceSeries[]> {
  const token = run('gcloud', ['auth', 'application-default', 'print-access-token'])
  if (!token.ok || !token.stdout) throw new Error('Could not authenticate the Cloud Run rollout check')
  const url = new URL(`https://monitoring.googleapis.com/v3/projects/${encodeURIComponent(project)}/timeSeries`)
  url.searchParams.set(
    'filter',
    [
      'metric.type="run.googleapis.com/container/instance_count"',
      'resource.type="cloud_run_revision"',
      `resource.labels.project_id=${JSON.stringify(project)}`,
      `resource.labels.service_name=${JSON.stringify(service)}`,
      `resource.labels.location=${JSON.stringify(region)}`,
    ].join(' AND '),
  )
  url.searchParams.set('interval.startTime', new Date(start).toISOString())
  url.searchParams.set('interval.endTime', new Date().toISOString())
  const series: InstanceSeries[] = []
  const signal = AbortSignal.timeout(Math.min(15_000, remaining()))
  let pageToken: string | undefined
  do {
    if (pageToken !== undefined) url.searchParams.set('pageToken', pageToken)
    const response = await fetch(url, {
      headers: { Authorization: `Bearer ${token.stdout}` },
      signal,
      redirect: 'error',
    })
    if (!response.ok) throw new Error(`Could not read Cloud Run instance counts (HTTP ${response.status})`)
    const page = (await response.json()) as {
      timeSeries?: InstanceSeries[]
      nextPageToken?: string
      executionErrors?: unknown[]
    }
    if (page.executionErrors?.length) throw new Error('Cloud Run instance counts were incomplete')
    series.push(...(page.timeSeries ?? []))
    pageToken = page.nextPageToken
  } while (pageToken)
  return series
}

export async function verifyGcpProxyRollout({
  app,
  stage,
  project,
  region,
  zone,
  environment,
  stoppedRunnerSlots = new Set(),
  apiOnly = false,
  run: runCommand,
  log,
  clock = Date.now,
  sleep = setTimeout,
  instanceCounts = readInstanceCounts,
}: {
  app: string
  stage: string
  project: string
  region: string
  zone: string
  environment: Record<string, string>
  stoppedRunnerSlots?: ReadonlySet<string>
  apiOnly?: boolean
  run: RunCommand
  log: (line: string) => void
  clock?: () => number
  sleep?: (milliseconds: number) => Promise<void>
  instanceCounts?: typeof readInstanceCounts
}): Promise<{ runners: string[]; deployment: string }> {
  const deadline = clock() + GCP_ROLLOUT_TIMEOUT_MS
  const remaining = () => {
    const milliseconds = deadline - clock()
    if (milliseconds <= 0) throw new Error('API retirement or Runner rollout was not verified before proxy admission')
    return milliseconds
  }
  const run: RunCommand = (file, args) => runCommand(file, args, Math.min(GCP_ROLLOUT_COMMAND_TIMEOUT_MS, remaining()))
  const service = instanceFor({ app, stage, artifact: 'api' })
  const coordinates = [`--project=${project}`, `--region=${region}`]
  const activeRevision = () => readServingRevision(run, service, coordinates)
  const current = activeRevision()
  const since = clock()
  const osCoordinates = [`--project=${project}`, `--location=${zone}`]
  const expected = readRunnerPolicies(run, { app, stage, environment, stoppedRunnerSlots, apiOnly }, osCoordinates)
  for (;;) {
    const now = clock()
    if (activeRevision() !== current) throw new Error('The serving API changed during proxy rollout verification')

    const runnersReady = expected.every((batch) =>
      batch.hosts.every(({ nameTag }) => {
        const report = run('gcloud', [
          'compute',
          'os-config',
          'os-policy-assignment-reports',
          'describe',
          batch.name,
          ...osCoordinates,
          `--instance=${nameTag}`,
          '--format=json',
        ])
        if (!report.ok) {
          if (
            /PERMISSION_DENIED|does not have permission|\b403\b|osPolicyAssignmentReports\.get/i.test(report.stderr)
          ) {
            throw new Error(
              'The GCP deployer needs roles/osconfig.osPolicyAssignmentReportViewer to verify Runner rollout',
            )
          }
          return false
        }
        const observed = JSON.parse(report.stdout) as {
          osPolicyAssignment?: string
          osPolicyCompliances?: Array<{ osPolicyId: string; complianceState: string }>
        }
        return (
          observed.osPolicyAssignment?.endsWith(`/${batch.name}@${batch.revisionId}`) &&
          ['runner-binary', 'runner-unit-env'].every((id) =>
            observed.osPolicyCompliances?.some(
              (policy) => policy.osPolicyId === id && policy.complianceState === 'COMPLIANT',
            ),
          )
        )
      }),
    )

    // Cloud Run instance counts are sampled every minute and may arrive two minutes late.
    // Evaluate complete data after the traffic handoff, including idle old instances.
    if (runnersReady && now - since >= 4 * 60_000) {
      const revisions = readCommand<CloudRunRevision[]>(
        run,
        ['run', 'revisions', 'list', `--service=${service}`, ...coordinates],
        'API revisions',
      )
      const counts = await instanceCounts(project, region, service, since, run, remaining)
      remaining()
      const settledAt = now - 2 * 60_000
      const observed = counts.flatMap((series) =>
        (series.points ?? [])
          .filter((point) => {
            const timestamp = Date.parse(point.interval?.endTime ?? '')
            return timestamp >= settledAt - 60_000 && timestamp <= settledAt
          })
          .map((point) => ({
            revision: series.resource?.labels?.revision_name,
            state: series.metric?.labels?.state,
            count: point.value?.int64Value,
          })),
      )
      if (
        revisions.some((revision) => revision.metadata?.name === current) &&
        observed.some(({ revision, count }) => revision === current && Number(count) > 0) &&
        observed.every(({ revision, count }) => revision === current || count === '0') &&
        revisions.every(({ metadata, status }) => {
          const name = metadata?.name
          return (
            !!name &&
            (name === current ||
              status?.conditions?.some(
                ({ status, reason }) => status === 'False' && reason?.toLowerCase() === 'retired',
              ) ||
              ['active', 'idle'].every((state) =>
                observed.some((sample) => sample.revision === name && sample.state === state && sample.count === '0'),
              ))
          )
        })
      ) {
        log(
          apiOnly
            ? '==> previous API instances have drained'
            : '==> the serving API and Runner policy revisions are verified and previous API instances have drained',
        )
        return {
          runners: expected.flatMap(({ hosts }) => hosts.map(({ controlPlaneRunnerName }) => controlPlaneRunnerName)),
          deployment: JSON.stringify([current, expected.map(({ revisionId }) => revisionId)]),
        }
      }
    }
    await sleep(Math.min(30_000, remaining()))
  }
}
