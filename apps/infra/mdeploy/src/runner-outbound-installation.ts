// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0-only

import { setTimeout } from 'node:timers/promises'
import { spawnWith, type RunCommand } from './upgrade-runners.ts'
import { ENROLLED_RUNNER_POLICY } from '../stack/runner-enrollment.ts'

export type ControlPlaneAccess = { apiUrl?: string; adminKey?: string; regionId?: string; httpFetch?: typeof fetch }
export type RunnerSlot = {
  name: string
  host: string
  instanceName: string
  instanceId: string
  workDiskIds: string[]
  project: string
  zone: string
}
export type Assignment = {
  name: string
  revision: string
  project: string
  zone: string
  binaryPolicyId?: string
}

const timeoutMs = 8_000
export const runnerFenceId = /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i

export class RunnerQualificationPending extends Error {}

export function runnerPolicyCompliant(
  run: RunCommand,
  instanceName: string,
  assignment: Assignment,
): boolean | undefined {
  const binaryPolicyId = assignment.binaryPolicyId ?? 'runner-binary'
  if (binaryPolicyId !== 'runner-binary' && binaryPolicyId !== ENROLLED_RUNNER_POLICY)
    throw new Error('Invalid Runner binary policy identity')
  const report = run('gcloud', [
    'compute',
    'os-config',
    'os-policy-assignment-reports',
    'describe',
    assignment.name,
    `--project=${assignment.project}`,
    `--location=${assignment.zone}`,
    `--instance=${instanceName}`,
    '--format=json',
  ])
  if (!report.ok) {
    if (
      /PERMISSION_DENIED|does not have permission|forbidden|UNAUTHENTICATED|(?:^|\D)403(?:\D|$)/i.test(report.stderr)
    ) {
      throw new Error(
        `Cannot read OS Config report for ${instanceName} and ${assignment.name}: check osconfig.osPolicyAssignmentReports.get`,
      )
    }
    return undefined
  }
  const evidence = JSON.parse(report.stdout) as {
    osPolicyAssignment?: string
    osPolicyCompliances?: { osPolicyId: string; complianceState: string }[]
  }
  const policies = evidence.osPolicyCompliances
  if (
    !evidence.osPolicyAssignment?.endsWith(`/${assignment.name}@${assignment.revision}`) ||
    !Array.isArray(policies) ||
    ![binaryPolicyId, 'runner-nfs-client'].every((id) => policies.some(({ osPolicyId }) => osPolicyId === id))
  ) {
    return undefined
  }
  if (policies.some(({ complianceState }) => complianceState === 'NON_COMPLIANT')) return false
  return policies.every(({ complianceState }) => complianceState === 'COMPLIANT') ? true : undefined
}

async function request(access: ControlPlaneAccess, path: string, init: RequestInit = {}) {
  if (!access.apiUrl || !access.adminKey) throw new Error('Runner qualification requires the stage API and admin key')
  const api = new URL(access.apiUrl)
  if (api.protocol !== 'https:' || api.username || api.password || api.search || api.hash) {
    throw new Error('Runner qualification requires the stage HTTPS API origin')
  }
  return (access.httpFetch ?? fetch)(new URL(`/api/admin/runners${path}`, api), {
    ...init,
    headers: { authorization: `Bearer ${access.adminKey}`, 'content-type': 'application/json' },
    redirect: 'error',
    signal: AbortSignal.timeout(timeoutMs),
  })
}

async function registeredRunners(access: ControlPlaneAccess): Promise<Map<string, string>> {
  const response = await request(access, access.regionId ? `?regionId=${encodeURIComponent(access.regionId)}` : '')
  if (!response.ok) {
    await response.body?.cancel()
    throw new Error(`Runner registration lookup returned HTTP ${response.status}`)
  }
  const runners: { id: string; name: string }[] = await response.json()
  if (!Array.isArray(runners) || runners.some(({ id, name }) => !runnerFenceId.test(id) || typeof name !== 'string')) {
    throw new Error('Runner registration lookup returned invalid rows')
  }
  const names = new Map(runners.map(({ id, name }) => [name, id]))
  if (names.size !== runners.length) throw new Error('Runner registration names are ambiguous')
  return names
}

export async function pauseRunnerScheduling(access: ControlPlaneAccess, slots: { name: string }[]) {
  const registered = await registeredRunners(access)
  for (const { name } of slots) {
    const id = registered.get(name)
    if (!id) throw new Error(`Runner slot ${name} is not registered`)
    const response = await request(access, `/${id}/scheduling`, {
      method: 'PATCH',
      body: JSON.stringify({ unschedulable: true }),
    })
    await response.body?.cancel()
    if (!response.ok) throw new Error(`Pausing Runner ${name} scheduling returned HTTP ${response.status}`)
  }
}

export async function resolveRunnerNames(access: ControlPlaneAccess, labels: string[]) {
  const registered = await registeredRunners(access)
  return labels.map((label) => {
    const matches = [...registered.keys()].filter((name) => name.toLowerCase().replace(/[^a-z0-9_-]/g, '-') === label)
    if (matches.length !== 1) throw new Error(`Runner label ${label} does not identify one registration`)
    return matches[0]
  })
}

export function readRunnerSlot(
  run: RunCommand,
  name: string,
  instanceName: string,
  project: string,
  zone: string,
  stage: string,
): RunnerSlot {
  const observed = run('gcloud', [
    'compute',
    'instances',
    'describe',
    instanceName,
    `--project=${project}`,
    `--zone=${zone}`,
    '--format=json',
  ])
  if (!observed.ok) throw new Error(`Could not read GCP Runner instance ${instanceName}`)
  const instance = JSON.parse(observed.stdout)
  const workDisk: string | undefined = instance.disks?.find(
    (disk: { deviceName: string }) => disk.deviceName === 'boxlite-data',
  )?.source
  const prefix = `/projects/${project}/zones/${zone}/disks/`
  const diskName = workDisk?.split(prefix)[1]
  const host = instance.networkInterfaces?.[0]?.networkIP
  if (
    instance.labels?.['boxlite-stage'] !== stage ||
    typeof instance.id !== 'string' ||
    typeof host !== 'string' ||
    !diskName ||
    !/^[a-z0-9-]+$/.test(diskName)
  ) {
    throw new Error(`GCP Runner ${instanceName} is missing its instance, address or work disk identity`)
  }
  const disk = run('gcloud', [
    'compute',
    'disks',
    'describe',
    diskName,
    `--project=${project}`,
    `--zone=${zone}`,
    '--format=json',
  ])
  if (!disk.ok) throw new Error(`Could not read the work disk for Runner ${instanceName}`)
  const { id } = JSON.parse(disk.stdout)
  if (typeof id !== 'string' || !/^\d{1,20}$/.test(id))
    throw new Error(`GCP Runner ${instanceName} has an invalid work disk ID`)
  return { name, host, instanceId: instance.id, instanceName, workDiskIds: [id], project, zone }
}

export async function writeRunnerFences(access: ControlPlaneAccess, slots: { name: string }[], fence: string) {
  if (!runnerFenceId.test(fence)) throw new Error('Invalid Runner installation fence')
  const registered = await registeredRunners(access)
  const runnerIds = slots.map(({ name }) => {
    const id = registered.get(name)
    if (!id) throw new Error(`Runner slot ${name} is not registered`)
    return id
  })
  const response = await request(access, `/complete-outbound/fence/${fence}`, {
    method: 'PUT',
    body: JSON.stringify({ runnerIds }),
  })
  if (response.status !== 200) {
    await response.body?.cancel()
    throw new Error(`Runner installation fence rejected (HTTP ${response.status})`)
  }
  const { settled } = await response.json()
  if (typeof settled !== 'boolean') throw new Error('Invalid Runner installation fence state')
  if (settled) return { settled }
  await Promise.all(
    runnerIds.map(async (id, index) => {
      const name = slots[index].name
      for (let attempt = 0; attempt < 60; attempt += 1) {
        const status = await runnerInstallationStatus(access, id)
        if (status.fence !== fence) throw new Error(`Runner fence changed for ${name}`)
        if (!status.busy) return
        await setTimeout(5_000)
      }
      throw new Error(`Runner ${name} still owns outbound work after draining`)
    }),
  )
  return { settled }
}

async function runnerInstallationStatus(access: ControlPlaneAccess, id: string) {
  const response = await request(access, `/${id}/complete-outbound/installation`)
  if (!response.ok) {
    await response.body?.cancel()
    throw new Error(`Runner installation readback returned HTTP ${response.status}`)
  }
  const status = await response.json()
  if (
    (status.fence !== null && !runnerFenceId.test(status.fence)) ||
    typeof status.ready !== 'boolean' ||
    typeof status.busy !== 'boolean'
  ) {
    throw new Error('Runner installation readback has invalid state')
  }
  return status as { fence: string | null; ready: boolean; busy: boolean }
}

export async function verifyAvailableRunner(access: ControlPlaneAccess, slots: { name: string }[]) {
  const registered = await registeredRunners(access)
  const ids = slots.flatMap(({ name }) => {
    const id = registered.get(name)
    return id ? [id] : []
  })
  for (let attempt = 0; attempt < 13 && ids.length > 0; attempt += 1) {
    const states = await Promise.all(ids.map((id) => runnerInstallationStatus(access, id)))
    if (states.some(({ ready }) => ready)) return
    if (attempt < 12) await setTimeout(5_000)
  }
  throw new Error('No managed Runner is ready to accept a complete outbound Box')
}

export async function qualifyRunnerSlot(
  access: ControlPlaneAccess,
  slot: RunnerSlot,
  version: string,
  fence: string,
  assignment: Assignment,
  run: RunCommand = spawnWith(process.env),
) {
  if (
    !runnerFenceId.test(fence) ||
    !assignment.revision ||
    assignment.project !== slot.project ||
    assignment.zone !== slot.zone
  ) {
    throw new Error('Runner qualification requires the fence and current OS Config revision')
  }
  const id = (await registeredRunners(access)).get(slot.name)
  if (!id) throw new Error(`Runner slot ${slot.name} is not registered`)
  for (let attempt = 0; attempt < 80; attempt += 1) {
    if (runnerPolicyCompliant(run, slot.instanceName, assignment)) {
      const response = await request(access, `/${id}/complete-outbound/installation`, {
        method: 'PUT',
        body: JSON.stringify({
          fence,
          host: slot.host,
          version,
          writer: {
            provider: 'gcp',
            project: slot.project,
            zone: slot.zone,
            instanceId: slot.instanceId,
            workDiskIds: slot.workDiskIds,
          },
        }),
      })
      await response.body?.cancel()
      if (response.status === 204) return
      if (response.status < 500) {
        throw new Error(`Runner installation rejected for ${slot.name} (HTTP ${response.status})`)
      }
    }
    await setTimeout(15_000)
  }
  throw new RunnerQualificationPending(
    `Runner slot ${slot.name} has not confirmed the expected installation; its fence remains in place`,
  )
}
