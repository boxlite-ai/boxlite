import { publicHostsFor } from '../stack/hosts.ts'
import type { DeployRequest, DeployTarget } from './deploy.ts'

const flag = 'OUTBOUND_PROXY_REGISTRY_ENABLED'
const keyring = 'OUTBOUND_PROXY_REGISTRY_KEYS'

const apiOrigin = (environment: Record<string, string>): string => {
  if (!environment.STACK_DOMAIN) throw new Error('Proxy rollout requires the stage API domain')
  const { api } = publicHostsFor({
    domain: environment.STACK_DOMAIN,
    dashboardDomain: environment.DASHBOARD_DOMAIN ?? null,
  })
  return `https://${api}/api/v1`
}

async function readAdmission(origin: string, request: typeof fetch) {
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
  return { enabled: enabled === true, queueV1: response.headers.get('x-boxlite-protected-job-protocol') === 'v1' }
}

export async function deployWithProxyAdmission(
  target: DeployTarget,
  request: DeployRequest,
  fetchWith = fetch,
): Promise<number> {
  const stageEnvironment = request.stageEnvironment ?? {}
  if (request.intent !== 'deploy') return target.run(request)
  const enable = stageEnvironment[flag]?.trim() ?? (stageEnvironment[keyring]?.trim() ? 'true' : 'false')
  if (enable !== 'true') return target.run(request)
  const open = { ...request, stageEnvironment: { ...stageEnvironment, [flag]: 'true' } }

  const origin = apiOrigin(stageEnvironment)
  const initial = await readAdmission(origin, fetchWith)
  if (initial.enabled && initial.queueV1) {
    const status = await target.run(open)
    if (status === 0) {
      const serving = await readAdmission(origin, fetchWith)
      if (!serving.enabled || !serving.queueV1) throw new Error('The serving API did not keep proxy admission open')
    }
    return status
  }
  if (!target.verifyProxyRollout) throw new Error('This deployment target did not provide rollout completion evidence')

  const closed = { ...request, stageEnvironment: { ...stageEnvironment, [flag]: 'false' } }
  request.log('==> deploying the first managed proxy release with admission closed')
  const status = await target.run(closed)
  if (status !== 0) return status
  const compatible = await readAdmission(origin, fetchWith)
  if (compatible.enabled || !compatible.queueV1)
    throw new Error('The first rollout did not install the compatible API closed')
  const expected = await target.verifyProxyRollout(closed)
  if (expected?.length) await proveV2Fleet(origin, stageEnvironment.ADMIN_API_KEY, expected, fetchWith)

  request.log('==> opening managed proxy admission after rollout verification')
  try {
    const opened = await target.run(open)
    if (opened !== 0) throw new Error(`The proxy admission apply failed (exit ${opened})`)
    const serving = await readAdmission(origin, fetchWith)
    if (!serving.enabled || !serving.queueV1) throw new Error('The serving API did not open proxy admission')
    return 0
  } catch (error) {
    if ((await target.run(closed)) !== 0 || (await readAdmission(origin, fetchWith)).enabled)
      throw new Error('Could not close admission after a failed proxy rollout', { cause: error })
    throw error
  }
}

async function proveV2Fleet(
  origin: string,
  adminKey: string | undefined,
  names: readonly string[],
  request: typeof fetch,
): Promise<void> {
  if (!adminKey) throw new Error('The stage admin key is required for V2 Runner rollout verification')
  const response = await request(new URL('/api/admin/runners/proxy-rollout-readiness', origin), {
    method: 'POST',
    headers: { Authorization: `Bearer ${adminKey}`, 'Content-Type': 'application/json' },
    body: JSON.stringify({ runners: names }),
    redirect: 'error',
    signal: AbortSignal.timeout(30_000),
  })
  if (!response.ok) throw new Error(`Could not verify V2 Runner queue readiness (HTTP ${response.status})`)
  const { runners } = (await response.json()) as {
    runners?: Array<{ name: string; runner_id: string; process: string }>
  }
  if (
    !Array.isArray(runners) ||
    runners.length !== names.length ||
    new Set(runners.map(({ runner_id }) => runner_id)).size !== names.length
  )
    throw new Error('Runner queue proof did not cover the expected V2 fleet')
  const seen = new Set(runners.map(({ name }) => name))
  if (names.some((name) => !seen.has(name))) throw new Error('Runner queue proof did not match the expected V2 fleet')
}
