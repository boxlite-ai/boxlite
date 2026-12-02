import { randomUUID } from 'node:crypto'
import { setTimeout } from 'node:timers/promises'
import { publicHostsFor } from '../stack/hosts.ts'
import type { DeployRequest, DeployTarget } from './deploy.ts'

const flag = 'OUTBOUND_PROXY_REGISTRY_ENABLED'
const apiKeyVariable = 'BOXLITE_ROLLOUT_TEST_API_KEY'

const apiOrigin = (environment: Record<string, string>): string => {
  if (!environment.STACK_DOMAIN) throw new Error('Proxy rollout requires the stage API domain')
  const { api } = publicHostsFor({
    domain: environment.STACK_DOMAIN,
    dashboardDomain: environment.DASHBOARD_DOMAIN ?? null,
  })
  return `https://${api}/api/v1`
}

async function readAdmission(origin: string, request: typeof fetch): Promise<boolean> {
  const response = await request(`${origin}/config`, {
    headers: { 'Cache-Control': 'no-cache' },
    redirect: 'error',
    signal: AbortSignal.timeout(10_000),
  })
  if (!response.ok) throw new Error(`Could not read the stage proxy admission flag (HTTP ${response.status})`)
  const payload = (await response.json()) as { capabilities?: { outbound_proxy_registry_enabled?: boolean } }
  const enabled = payload?.capabilities?.outbound_proxy_registry_enabled
  if (!payload?.capabilities || (enabled !== undefined && typeof enabled !== 'boolean')) {
    throw new Error('The stage API did not return a valid proxy capability')
  }
  return enabled === true
}

async function smokeManagedCreate(origin: string, key: string, request: typeof fetch): Promise<void> {
  const name = `rollout-${randomUUID()}`
  const proxy = `/proxies/${name}`
  const send = (method: string, route: string, body?: object) =>
    request(`${origin}${route}`, {
      method,
      headers: { Authorization: `Bearer ${key}`, 'Content-Type': 'application/json' },
      redirect: 'error',
      signal: AbortSignal.timeout(45_000),
      ...(body === undefined ? {} : { body: JSON.stringify(body) }),
    })
  const registered = await send('POST', '/proxies', { name, url: 'https://example.com' })
  if (!registered.ok) throw new Error(`Proxy rollout fixture registration failed (HTTP ${registered.status})`)
  const boxIdFrom = async (response: Response): Promise<string | undefined> => {
    const body = (await response.json()) as { box_id?: string; boxId?: string }
    const id = body.box_id ?? body.boxId
    return typeof id === 'string' && /^[a-z0-9-]{12,36}$/i.test(id) ? id : undefined
  }
  const cleanup = async (boxId?: string) => {
    if (!boxId) {
      const found = await send('GET', `/boxes/${name}`)
      if (found.ok) boxId = await boxIdFrom(found)
      else if (found.status !== 404) throw new Error(`Managed rollout Box readback failed (HTTP ${found.status})`)
    }
    if (boxId) {
      const deleted = await send('DELETE', `/boxes/${boxId}`)
      if (!deleted.ok && deleted.status !== 404)
        throw new Error(`Managed rollout Box cleanup failed (HTTP ${deleted.status})`)
    }
    for (let attempt = 0; attempt < 18; attempt++) {
      const deleted = await send('DELETE', proxy)
      if (deleted.ok || deleted.status === 404) break
      if (deleted.status !== 409 || attempt === 17) {
        throw new Error(`Proxy rollout fixture cleanup failed (HTTP ${deleted.status})`)
      }
      await setTimeout(5_000)
    }
  }

  let boxId: string | undefined
  try {
    const created = await send('POST', '/boxes', {
      name,
      image: 'alpine',
      network: { outbound: { mode: 'enabled', proxy: name } },
    })
    boxId = await boxIdFrom(created)
    if (!created.ok || !boxId)
      throw new Error(`Managed rollout create did not reach readiness (HTTP ${created.status})`)
  } catch (error) {
    await cleanup(boxId).catch((cleanupError: unknown) => {
      throw new AggregateError([error, cleanupError], 'Managed rollout create and cleanup failed')
    })
    throw error
  }
  await cleanup(boxId)
}

export async function deployWithProxyAdmission(
  target: DeployTarget,
  request: DeployRequest,
  testKey: string | undefined,
  fetchWith = fetch,
  verifyCreate = smokeManagedCreate,
): Promise<number> {
  const stageEnvironment = request.stageEnvironment ?? {}
  if (request.intent !== 'deploy' || stageEnvironment[flag] !== 'true') return target.run(request)

  // The workflow passes an empty value when its required stage key is unavailable.
  if (testKey === '')
    throw new Error(`The existing stage E2E key is required as ${apiKeyVariable} for proxy admission checks`)

  const origin = apiOrigin(stageEnvironment)
  if (await readAdmission(origin, fetchWith)) {
    const status = await target.run(request)
    if (status === 0 && testKey) {
      if (!(await readAdmission(origin, fetchWith)))
        throw new Error('The serving API did not keep proxy admission open')
      await verifyCreate(origin, testKey, fetchWith)
    }
    return status
  }
  if (!testKey)
    throw new Error(`The existing stage E2E key is required as ${apiKeyVariable} for first proxy enablement`)
  if (!target.verifyProxyRollout) throw new Error('This deployment target did not provide rollout completion evidence')

  const closed = { ...request, stageEnvironment: { ...stageEnvironment, [flag]: 'false' } }
  request.log('==> deploying the first managed proxy release with admission closed')
  const status = await target.run(closed)
  if (status !== 0) return status
  if (await readAdmission(origin, fetchWith)) throw new Error('The first rollout did not close proxy admission')
  await target.verifyProxyRollout(closed)

  const ready = await fetchWith(`${origin}/proxies/_/rollout-readiness`, {
    headers: { Authorization: `Bearer ${testKey}`, 'Cache-Control': 'no-cache' },
    redirect: 'error',
    signal: AbortSignal.timeout(10_000),
  })
  if (ready.status !== 204) throw new Error(`Could not verify a compatible HTTPS V0 Runner (HTTP ${ready.status})`)

  request.log('==> opening managed proxy admission after rollout verification')
  try {
    const opened = await target.run(request)
    if (opened !== 0) throw new Error(`The proxy admission apply failed (exit ${opened})`)
    if (!(await readAdmission(origin, fetchWith))) throw new Error('The serving API did not open proxy admission')
    await verifyCreate(origin, testKey, fetchWith)
    return 0
  } catch (error) {
    if ((await target.run(closed)) !== 0)
      throw new Error('Could not close admission after a failed proxy rollout', { cause: error })
    throw error
  }
}
