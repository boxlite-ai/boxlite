import type { RunnerSlot } from '../stack/runners.ts'
import type { RunCommand } from './upgrade-runners.ts'

export function readStoppedRunnerSlots({
  fleet,
  project,
  zone,
  run,
}: {
  fleet: readonly RunnerSlot[]
  project: string
  zone: string
  run: RunCommand
}): ReadonlySet<string> {
  const listing = run('gcloud', [
    'compute',
    'instances',
    'list',
    `--project=${project}`,
    `--zones=${zone}`,
    '--format=json(name,status)',
  ])
  if (!listing.ok) throw new Error(`Could not read GCP Runner power states in ${project}/${zone}`)
  const states = new Map(
    (JSON.parse(listing.stdout) as { name: string; status: string }[]).map(({ name, status }) => [name, status]),
  )
  return new Set(
    fleet.filter(({ nameTag }) => states.get(nameTag) === 'TERMINATED').map(({ resourceName }) => resourceName),
  )
}

export async function pauseStoppedGcpRunners({
  names,
  apiUrl,
  adminKey,
  regionId: configuredRegionId,
  log,
  request = fetch,
  legacy = false,
  legacyHoldIds,
}: {
  names: readonly string[]
  apiUrl: string
  adminKey: string
  regionId: string
  log: (line: string) => void
  request?: typeof fetch
  legacy?: boolean
  legacyHoldIds?: Record<string, string>
}): Promise<Record<string, string>> {
  if (!names.length) return {}
  const regionId = configuredRegionId.trim() || 'us'
  const origin = new URL('/api/admin/runners', apiUrl).href
  const headers = { authorization: `Bearer ${adminKey}`, 'content-type': 'application/json' }
  const send = (url: string, options: RequestInit = {}) =>
    request(url, { ...options, headers, redirect: 'error', signal: AbortSignal.timeout(10_000) })
  const response = await send(`${origin}?${new URLSearchParams({ regionId })}`)
  if (!response.ok) throw new Error(`Could not read Runner scheduling status (HTTP ${response.status})`)
  const registrations = (await response.json()) as { id: string; name: string; unschedulable?: boolean }[]
  const holds = new Map<string, string>()
  for (const name of names) {
    const matches = registrations.filter((runner) => runner.name === name)
    if (matches.length !== 1 || !matches[0]?.id)
      throw new Error(`Could not identify the registration for stopped GCP Runner ${name}`)
    const runner = matches[0]
    holds.set(name, runner.id)
    if (legacyHoldIds) {
      if (legacyHoldIds[name] !== runner.id || runner.unschedulable !== true) {
        throw new Error(`Legacy API did not retain the scheduling pause for ${regionId}/${name}`)
      }
      continue
    }
    const paused = await send(`${origin}/${encodeURIComponent(runner.id)}/proxy-rollout-hold`, {
      method: 'PATCH',
      body: JSON.stringify({ held: true, ...(legacy ? { legacy: true } : {}) }),
    })
    if (!paused.ok) throw new Error(`Could not pause stopped GCP Runner ${name} (HTTP ${paused.status})`)
    const { changed } = (await paused.json()) as { changed?: boolean }
    if (typeof changed !== 'boolean') throw new Error(`Invalid rollout hold response for GCP Runner ${name}`)
    if (changed) log(`==> held stopped GCP Runner ${regionId}/${name} (${runner.id}) for the rollout`)
  }
  return Object.fromEntries(holds)
}
