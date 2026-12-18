import { setTimeout as sleep } from 'node:timers/promises'
import { DATA_DISK_DEVICE, PREPARE_HOME, runnerLabelValue } from '../stack/providers/gcp/runners.ts'
import { bootGuardMarker, guardRecordedBoot, RUNNER_ASSIGNMENT } from '../stack/runner-boot.ts'
import { runnerDataDiskNameFor, type RunnerSlot } from '../stack/runners.ts'
import type { DeployedResource } from './components.ts'
import { PROXY_KEYS } from './env.ts'

// An API-only key removal can leave the previous Runner assignment in place.
// Retain its startup protection even after the old secret grant disappears.
export function hasRecordedBootGuard(resources: DeployedResource[]) {
  return resources.some(
    ({ type, urn, inputs }) =>
      (type === 'gcp:secretmanager/secretIamMember:SecretIamMember' &&
        urn.endsWith('::ApiSecretAccess-' + PROXY_KEYS)) ||
      (type === 'gcp:osconfig/osPolicyAssignment:OsPolicyAssignment' &&
        inputs?.osPolicies?.some((policy) =>
          policy.resourceGroups?.some((group) =>
            group.resources?.some(
              (resource) => resource.id === 'swap-binary' && resource.exec?.enforce?.script?.includes(bootGuardMarker),
            ),
          ),
        )),
  )
}

type Entry = { key: string; value: string }
type Metadata = { fingerprint: string; items: Entry[] }
type Instance = {
  id: string
  status?: string
  labels: Record<string, string>
  disks: { deviceName: string; source: string }[]
  metadata: Metadata
}
type Operation = { name: string; status: string; error?: unknown }
export type ComputeRequest = <T>(url: string, metadata?: Metadata) => Promise<T>

async function compute(): Promise<ComputeRequest> {
  const module = 'google-auth-library'
  const { GoogleAuth } = await import(module)
  const auth = new GoogleAuth({ scopes: ['https://www.googleapis.com/auth/cloud-platform'] })
  return async (url, metadata) => {
    try {
      const response = await auth.request({
        url,
        timeout: 30_000,
        maxRedirects: 0,
        retry: false,
        ...(metadata ? { method: 'POST', data: metadata } : {}),
      })
      return response.data
    } catch {
      // Request bodies include the startup script and Runner registration token.
      throw new Error('Cannot verify or update Runner boot metadata. Check permissions and concurrent changes.')
    }
  }
}

type Fleet = {
  app: string
  stage: string
  project: string
  zones: Map<string, string>
  fleet: RunnerSlot[]
  resources: DeployedResource[]
  update: boolean
  rollback?: boolean
  proxyApplyRun?: string
  request?: ComputeRequest
}

// Pulumi treats metadataStartupScript changes as VM replacements. Preserve
// every other metadata item and use the instance fingerprint for an in-place
// compare-and-set. Only a combined Apply can migrate an existing launcher.
export async function verifyRunnerBoot({ app, stage, project, zones, fleet, resources, update, request, proxyApplyRun, rollback }: Fleet) {
  const changes: (() => Promise<void>)[] = []
  for (const slot of fleet) {
    const urn = `urn:pulumi:${stage}::${app}::gcp:compute/instance:Instance::${slot.resourceName}`
    const matches = resources.filter((resource) => resource.urn === urn)
    if (!matches.length && update && !rollback) continue // A new VM receives the guarded script at creation.
    const id = matches[0]?.outputs?.instanceId
    const zone = zones.get(slot.resourceName)
    const host = slot.nameTag
    if (
      matches.length !== 1 ||
      matches[0]?.delete ||
      !id ||
      !/^\d+$/.test(id) ||
      !zone ||
      ![project, zone, host].every((value) => /^[a-z][a-z0-9-]*[a-z0-9]$/.test(value))
    ) {
      throw new Error(`Cannot establish Runner placement for ${slot.resourceName}`)
    }
    const call: ComputeRequest = (request ??= await compute())
    const base = `https://compute.googleapis.com/compute/v1/projects/${project}/zones/${zone}`
    const url = `${base}/instances/${host}`
    const disk = runnerDataDiskNameFor({ app, stage, host })
    const read = async () => {
      const vm = await call<Instance>(url)
      const data = vm.disks.filter((d) => d.deviceName === DATA_DISK_DEVICE)
      const { fingerprint, items } = vm.metadata
      const scripts = items.filter((item) => item.key === 'startup-script')
      const script = scripts[0]?.value
      if (
        vm.id !== id ||
        (rollback && vm.status !== 'RUNNING') ||
        vm.labels['boxlite-stage'] !== stage ||
        vm.labels['boxlite-runner'] !== runnerLabelValue(slot.controlPlaneRunnerName) ||
        data.length !== 1 ||
        !data[0]?.source.endsWith(`/projects/${project}/zones/${zone}/disks/${disk}`) ||
        !fingerprint ||
        !script ||
        scripts.length !== 1 ||
        items.some((item) => item.key === 'startup-script-url')
      ) {
        throw new Error(`Runner identity, disk or startup metadata changed on ${host}`)
      }
      return { script, fingerprint, items }
    }
    const { script, fingerprint, items } = await read()
    const guarded = guardRecordedBoot(script, PREPARE_HOME)
    if (script !== guarded && !update) throw new Error(`Run a combined Apply to upgrade Runner startup metadata on ${host}`)
    // A Runner-only Apply skips the Pulumi VM resource. Pin the permitted
    // installer in the same compare-and-set as the guarded startup script.
    const assigned = (entries: Entry[]) =>
      !proxyApplyRun || entries.find((item) => item.key === RUNNER_ASSIGNMENT)?.value === proxyApplyRun
    if (script === guarded && assigned(items)) continue
    const next = items.map((item) => (item.key === 'startup-script' ? { ...item, value: guarded } : item))
    if (proxyApplyRun) {
      const marker = next.find((item) => item.key === RUNNER_ASSIGNMENT)
      if (marker) marker.value = proxyApplyRun
      else next.push({ key: RUNNER_ASSIGNMENT, value: proxyApplyRun })
    }
    changes.push(async () => {
      let op = await call<Operation>(url + '/setMetadata', {
        fingerprint,
        items: next,
      })
      for (let poll = 0; op.status !== 'DONE' && poll < 60; poll++) {
        if (!/^operation-[a-zA-Z0-9-]+$/.test(op.name) || op.error) break
        await sleep(1000)
        op = await call<Operation>(`${base}/operations/${op.name}`)
      }
      const confirmed = await read()
      if (op.status !== 'DONE' || op.error || confirmed.script !== guarded || !assigned(confirmed.items)) {
        throw new Error(`Cannot confirm guarded Runner boot on ${host}`)
      }
    })
  }
  for (const change of changes) await change()
}
