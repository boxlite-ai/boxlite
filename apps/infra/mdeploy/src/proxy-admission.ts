import { publicHostsFor } from '../stack/hosts.ts'
import type { DeployRequest, DeployTarget, ProxyReleaseArtifacts, ProxyReleaseState } from './deploy.ts'

const flag = 'OUTBOUND_PROXY_REGISTRY_ENABLED'
const keyring = 'OUTBOUND_PROXY_REGISTRY_KEYS'

export type ProxyAdmissionCI = {
  prefix: string
  attempt: string
  handoff?: ProxyReleaseState
  configurationChanged: () => Promise<{ applied: string; pending: string | null } | undefined>
  publish: (release: ProxyReleaseState) => Promise<void>
}

const sameArtifacts = (left: ProxyReleaseArtifacts, right: ProxyReleaseArtifacts) =>
  left.apiImage === right.apiImage && left.runner === right.runner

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

async function reportPendingConfiguration(ci: ProxyAdmissionCI | undefined, log: DeployRequest['log']) {
  if (!ci) return
  let configuration
  try {
    configuration = await ci.configurationChanged()
  } catch {
    log('==> proxy admission verified open; could not compare the latest stage configuration')
    return
  }
  if (configuration)
    log(
      `==> staged generation ${configuration.pending ?? '(missing)'} differs from applied generation ${configuration.applied}`,
    )
}

export async function deployWithProxyAdmission(
  target: DeployTarget,
  request: DeployRequest,
  fetchWith = fetch,
  ci?: ProxyAdmissionCI,
): Promise<number> {
  const stageEnvironment = request.stageEnvironment ?? {}
  if (request.intent !== 'deploy') return target.run(request)
  const enable = stageEnvironment[flag]?.trim() ?? (stageEnvironment[keyring]?.trim() ? 'true' : 'false')
  if (enable !== 'true') {
    if (ci?.handoff) throw new Error('This release does not request proxy admission')
    return target.run(
      stageEnvironment[flag]?.trim() === 'false' ? { ...request, legacyRollbackRequested: true } : request,
    )
  }
  const open = { ...request, stageEnvironment: { ...stageEnvironment, [flag]: 'true' } }
  const closed: DeployRequest = { ...request, stageEnvironment: { ...stageEnvironment, [flag]: 'false' } }

  const origin = apiOrigin(stageEnvironment)
  const initial = ci?.handoff ? undefined : await readAdmission(origin, fetchWith)
  if (initial?.enabled && initial.queueV1) {
    const status = await target.run(open)
    if (status === 0) {
      const serving = await readAdmission(origin, fetchWith)
      if (!serving.enabled || !serving.queueV1) throw new Error('The serving API did not keep proxy admission open')
    }
    return status
  }
  if (request.components && request.components !== 'api+runner') {
    request.log('==> proxy admission remains closed until an API and Runner deployment')
    return target.run(closed)
  }
  const verifyRollout = target.verifyProxyRollout?.bind(target)
  if (!verifyRollout) throw new Error('This deployment target did not provide rollout completion evidence')

  const marker = (phase: 'closed' | 'open' | 'rollback') => `${ci?.prefix}-${ci?.attempt}-${phase}`
  const readRelease = target.readProxyRelease?.bind(target)
  if (ci && !readRelease) throw new Error('This target does not support resuming proxy admission')
  if (!ci?.handoff) {
    if (ci)
      closed.proxyRelease = {
        marker: marker('closed'),
        record: async (release) => {
          if (release.marker !== marker('closed')) throw new Error('The closed Apply did not record this CI release')
          await ci.publish(release)
        },
      }
    request.log('==> deploying the first managed proxy release with admission closed')
    const status = await target.run(closed)
    if (status !== 0) return status
    if (ci) {
      request.log('==> artifacts deployed; proxy admission pending')
      return 0
    }
  }
  const saved = ci && (await readRelease!(closed))
  const compatible = await readAdmission(origin, fetchWith)
  if (ci?.handoff) {
    if (!saved || !sameArtifacts(saved, ci.handoff) || saved.fleet !== ci.handoff.fleet)
      throw new Error('The deployed artifacts or Runner fleet changed; start a new release')
    const phase = saved.marker.startsWith(`${ci.prefix}-`) && saved.marker.split('-').at(-1)
    if (phase === 'open' && compatible.enabled && compatible.queueV1) {
      request.log('==> proxy admission already open for this CI release')
      await reportPendingConfiguration(ci, request.log)
      return 0
    }
    if (
      compatible.enabled ||
      !compatible.queueV1 ||
      !((saved.marker === ci.handoff.marker && saved.revision === ci.handoff.revision) || phase === 'rollback')
    )
      throw new Error('The serving deployment does not belong to this pending proxy release')
  }
  if (compatible.enabled || !compatible.queueV1)
    throw new Error('The first rollout did not install the compatible API closed')
  if (saved) request.log('==> artifacts deployed; checking pending proxy admission')
  const assertSnapshot = async (artifacts: ProxyReleaseArtifacts, expected: ProxyReleaseState) => {
    const current = await readRelease!(closed, true)
    if (
      !sameArtifacts(artifacts, expected) ||
      current.marker !== expected.marker ||
      current.revision !== expected.revision ||
      current.fleet !== expected.fleet ||
      !sameArtifacts(current, expected)
    )
      throw new Error('The deployment changed under the Pulumi lock')
  }
  const gcp = target.cloud === 'gcp'
  const regionId = gcp ? stageEnvironment.DEFAULT_REGION_ID?.trim() || 'us' : undefined
  const verify = async () => {
    const evidence = await verifyRollout(closed)
    if (gcp && (!evidence?.deployment || !evidence.runners.length)) {
      throw new Error('GCP proxy rollout did not provide a deployment and Runner cohort')
    }
    const runners = evidence?.runners.length
      ? await proveV2Fleet(origin, stageEnvironment.ADMIN_API_KEY, evidence.runners, fetchWith, regionId)
      : []
    return JSON.stringify({ deployment: evidence?.deployment, runners })
  }
  if (ci && (await ci.configurationChanged())) throw new Error('Stage configuration changed; start a new release')
  const firstProof = await verify()
  let authorized = !gcp
  const beforeProxyOpen = gcp
    ? async () => {
        const active = await readAdmission(origin, fetchWith)
        if (active.enabled || !active.queueV1 || (await verify()) !== firstProof) {
          throw new Error('Runner queue proof changed before the opening Apply')
        }
        if (ci && (await ci.configurationChanged())) throw new Error('Stage configuration changed; start a new release')
        authorized = true
      }
    : undefined

  request.log('==> opening managed proxy admission after rollout verification')
  try {
    const proxyRelease = saved
      ? {
          marker: marker('open'),
          check: (artifacts: ProxyReleaseArtifacts) => assertSnapshot(artifacts, saved),
        }
      : undefined
    const opened = await target.run({ ...open, beforeProxyOpen, proxyRelease })
    if (opened !== 0) throw new Error(`The proxy admission apply failed (exit ${opened})`)
    if (!authorized) throw new Error('The opening Apply did not verify GCP readiness under its lock')
    const serving = await readAdmission(origin, fetchWith)
    if (!serving.enabled || !serving.queueV1) throw new Error('The serving API did not open proxy admission')
    if (saved) {
      const current = await readRelease!(closed)
      if (current.marker !== marker('open') || !sameArtifacts(current, saved) || current.fleet !== saved.fleet)
        throw new Error('The newly serving deployment is not this opening Apply')
    }
  } catch (error) {
    if (!authorized) throw error
    if (saved) {
      const current = await readRelease!(closed)
      if (current.marker === saved.marker && current.revision === saved.revision) throw error
      if (current.marker !== marker('open') || !sameArtifacts(current, saved))
        throw new Error('This attempt no longer owns the serving deployment; inspect admission before retrying', {
          cause: error,
        })
      // The failed opening owns this revision. Use its pinned configuration even if mstage has a newer version.
      closed.proxyRelease = { marker: marker('rollback'), check: (artifacts) => assertSnapshot(artifacts, current) }
    }
    if ((await target.run(closed)) !== 0 || (await readAdmission(origin, fetchWith)).enabled)
      throw new Error('Could not close admission after a failed proxy rollout', { cause: error })
    if (saved) request.log('==> artifacts deployed; proxy admission restored closed')
    throw error
  }
  await reportPendingConfiguration(ci, request.log)
  return 0
}

async function proveV2Fleet(
  origin: string,
  adminKey: string | undefined,
  names: readonly string[],
  request: typeof fetch,
  regionId?: string,
): Promise<{ name: string; runner_id: string; process: string }[]> {
  if (!adminKey) throw new Error('The stage admin key is required for V2 Runner rollout verification')
  const response = await request(new URL('/api/admin/runners/proxy-rollout-readiness', origin), {
    method: 'POST',
    headers: { Authorization: `Bearer ${adminKey}`, 'Content-Type': 'application/json' },
    body: JSON.stringify({ runners: names, regionId }),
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
    runners.some(({ name, runner_id, process }) => !name || !runner_id || !process) ||
    new Set(runners.map(({ runner_id }) => runner_id)).size !== names.length
  )
    throw new Error('Runner queue proof did not cover the expected V2 fleet')
  const seen = new Set(runners.map(({ name }) => name))
  if (names.some((name) => !seen.has(name))) throw new Error('Runner queue proof did not match the expected V2 fleet')
  return runners
    .map(({ name, runner_id, process }) => ({ name, runner_id, process }))
    .sort((left, right) => left.name.localeCompare(right.name))
}
