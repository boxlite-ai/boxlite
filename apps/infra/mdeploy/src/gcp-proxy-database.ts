// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { randomUUID } from 'node:crypto'
import { setTimeout as sleep } from 'node:timers/promises'
import { isDeepStrictEqual } from 'node:util'
import { instanceFor } from 'naming'
import { splitSecretRef } from '../stack/providers/gcp/secret-env.ts'
import { PROXY_KEYS } from './env.ts'
import type { Components, DeployedResource } from './components.ts'

type Variable = { name: string; value?: string; valueSource?: { secretKeyRef?: { secret: string; version: string } } }
type Service = {
  latestReadyRevision: string
  latestCreatedRevision: string
  reconciling?: boolean
  trafficStatuses: { revision: string; percent: number }[]
  terminalCondition: { state: string }
  template: {
    serviceAccount: string
    vpcAccess: { egress: string; networkInterfaces: { subnetwork: string; network?: string }[] }
    containers: { image: string; env: Variable[] }[]
  }
}
type Operation = {
  name: string
  done?: boolean
  error?: unknown
  response?: { etag?: string; succeededCount?: number; completionTime?: string }
}
export type Request = (path: string, method: 'GET' | 'POST' | 'DELETE', data?: unknown) => Promise<unknown>
export type Writers = { app: string; stage: string; project: string; region: string; image: string; checkImage?: string }
const rejected = () => new Error('Cannot verify the deployed API and worker for the proxy database operation')

// The two bits come from the immutable source checkout, API then Runner.
// A missing protocol on a selected component is never a request to disable it.
export function databaseCheck(protocol: string | undefined, components: Components, keyed: boolean) {
  if (!protocol || !/^[01]{2}$/.test(protocol)) throw rejected()
  if (components !== 'api' && protocol[1] !== '1') throw new Error('Runner lacks the required V2 proxy protocol')
  if (components !== 'runner' && protocol[0] !== '1') {
    if (keyed) throw new Error('API lacks the required V2 proxy protocol')
    return '--check-proxy-rollback'
  }
  return '--check-proxy-state'
}

export function recordedWriters(resources: DeployedResource[], stack: Omit<Writers, 'image'>): Writers {
  const images = ['Api', 'CloudAppWorker'].map((name) => {
    const urn = `urn:pulumi:${stack.stage}::${stack.app}::gcp:cloudrunv2/service:Service::${name}`
    const found = resources.filter((r) => r.urn === urn)
    const containers = found[0]?.inputs?.template?.containers
    if (found.length !== 1 || found[0].delete || containers?.length !== 1) throw rejected()
    return containers[0].image
  })
  if (!images[0] || images[0] !== images[1]) throw rejected()
  return { ...stack, image: images[0] }
}

async function client(): Promise<Request> {
  const module = 'google-auth-library'
  const { GoogleAuth } = await import(module)
  const auth = new GoogleAuth({ scopes: ['https://www.googleapis.com/auth/cloud-platform'] })
  return async (path, method, data) => {
    try {
      return (
        await auth.request({
          url: 'https://run.googleapis.com/v2/' + path,
          method,
          data,
          maxRedirects: 0,
          retry: false,
          timeout: 30000,
        })
      ).data
    } catch {
      // The error may include the service template and authentication headers.
      throw new Error('Cloud Run proxy database operation failed')
    }
  }
}

const db = ['DB_HOST', 'DB_PORT', 'DB_USERNAME', 'DB_DATABASE', 'DB_PASSWORD', 'DB_TLS_ENABLED']
function databaseTask(service: Service, image: string) {
  const { latestReadyRevision, latestCreatedRevision, trafficStatuses, template } = service
  const revision = latestReadyRevision?.split('/').pop()
  if (
    !revision ||
    latestReadyRevision !== latestCreatedRevision ||
    service.reconciling ||
    service.terminalCondition?.state !== 'CONDITION_SUCCEEDED' ||
    trafficStatuses?.length !== 1 ||
    trafficStatuses[0].percent !== 100 ||
    trafficStatuses[0].revision?.split('/').pop() !== revision ||
    !template?.serviceAccount ||
    template.containers?.length !== 1 ||
    template.containers[0].image !== image
  )
    throw rejected()
  const inputs = template.containers[0].env
  const env = [...db, PROXY_KEYS].flatMap<Variable>((name) => {
    const entries = inputs.filter((e) => e.name === name)
    if (entries.length === 0 && name === PROXY_KEYS) return []
    if (entries.length !== 1) throw rejected()
    const { value, valueSource } = entries[0]
    if (name === 'DB_PASSWORD' || name === PROXY_KEYS) {
      const ref = valueSource?.secretKeyRef
      if (!ref?.secret || !ref.version || value || (name === PROXY_KEYS && !/^[1-9]\d*$/.test(ref.version)))
        throw rejected()
      return [{ name, valueSource: { secretKeyRef: ref } }]
    }
    if (!value || valueSource) throw rejected()
    return [{ name, value }]
  })
  const host = env.find((e) => e.name === 'DB_HOST')?.value
  if (!host?.match(/^\/cloudsql\/[a-z0-9-]+:[a-z0-9-]+:[a-z0-9-]+$/)) throw rejected()
  const vpcAccess = template.vpcAccess
  if (
    vpcAccess?.egress !== 'PRIVATE_RANGES_ONLY' ||
    vpcAccess.networkInterfaces?.length !== 1 ||
    !vpcAccess.networkInterfaces[0].subnetwork
  )
    throw rejected()
  return { env, serviceAccount: template.serviceAccount, vpcAccess, instance: host.slice('/cloudsql/'.length) }
}

// Keep the verified API identity and Cloud SQL socket even when a keyless
// rollout needs a newer image to understand the database check.
export async function runDatabaseCommand(
  writers: Writers,
  command: '--check-proxy-state' | '--check-proxy-rollback' | '--activate-proxy-key',
  expectedRing?: string,
  transport?: Request,
): Promise<void> {
  const { app, stage, project, region, image } = writers
  if (![project, region].every((s) => /^[a-z][a-z0-9-]+$/.test(s)) || !/@sha256:[a-f0-9]{64}$/.test(image))
    throw rejected()
  const request = transport ?? (await client())
  const scope = `projects/${project}/locations/${region}`
  const [api, worker] = await Promise.all(
    (['api', 'app-worker'] as const).map(async (artifact) => {
      const name = instanceFor({ app, stage, artifact })
      return databaseTask((await request(`${scope}/services/${name}`, 'GET')) as Service, image)
    }),
  )
  if (!isDeepStrictEqual(api, worker)) throw rejected()
  const ring = api.env.find((v) => v.name === PROXY_KEYS)?.valueSource?.secretKeyRef
  if (
    (command === '--activate-proxy-key' && !expectedRing) ||
    (command === '--check-proxy-rollback' && ring) ||
    (expectedRing && !isDeepStrictEqual(ring, splitSecretRef(expectedRing)))
  )
    throw rejected()

  let taskImage = image
  if (!ring && command === '--check-proxy-state' && writers.checkImage !== undefined) {
    // Releases record the digest, commit builds the full pinned address.
    const repository = image.slice(0, image.lastIndexOf('@') + 1)
    const pin = writers.checkImage
    const digest = pin.startsWith(repository) ? pin.slice(repository.length) : pin
    if (!/^sha256:[a-f0-9]{64}$/.test(digest)) throw rejected()
    taskImage = repository + digest
  }
  const job = 'proxy-db-' + randomUUID()
  const path = `${scope}/jobs/${job}`
  const finish = async (initial: unknown) => {
    let op = initial as Operation
    for (let n = 0; !op.done && n < 90; n++) {
      if (!/^projects\/[a-z0-9-]+\/locations\/[a-z0-9-]+\/operations\/[A-Za-z0-9_-]+$/.test(op.name)) throw rejected()
      await sleep(2000)
      op = (await request(op.name, 'GET')) as Operation
    }
    if (!op.done || op.error || !op.response) throw new Error('Unconfirmed Cloud Run task ' + job)
    return op.response
  }
  const created = await finish(
    await request(`${scope}/jobs?jobId=${job}`, 'POST', {
      template: {
        taskCount: 1,
        template: {
          serviceAccount: api.serviceAccount,
          vpcAccess: api.vpcAccess,
          timeout: '120s',
          maxRetries: 0,
          volumes: [{ name: 'cloudsql', cloudSqlInstance: { instances: [api.instance] } }],
          containers: [
            {
              image: taskImage,
              command: ['node', 'dist/apps/api/main.js'],
              args: [command],
              env: api.env,
              volumeMounts: [{ name: 'cloudsql', mountPath: '/cloudsql' }],
            },
          ],
        },
      },
    }),
  )
  if (!created.etag) throw new Error('Missing Cloud Run task identity ' + job)
  try {
    const execution = await finish(await request(path + ':run', 'POST', { etag: created.etag }))
    if (!execution.completionTime || execution.succeededCount !== 1) throw new Error('Failed proxy database check')
  } finally {
    // The execution changes Job status and can invalidate the creation etag.
    await finish(await request(path, 'DELETE'))
  }
}
