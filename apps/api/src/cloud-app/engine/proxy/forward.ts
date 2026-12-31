import { billingAdmission } from '../../../box/services/billing-admission'
import { balanceError } from '../billing'
/** Forwarding to the env's supervisor gateway: waking a stopped Box, header and cookie filtering both ways, Location rewriting. */
import type { AppRow, EnvRow } from '../db'
import type { Ctx } from '../ctx'
import { forwardHeaders } from '../supervisor'
import { setTimeout as sleep } from 'node:timers/promises'
import { badGatewayPage, notDeployedPage, notRunningPage, startingPage, timeoutPage } from './pages'
import { PUBLIC_HOST_HEADER, publicHostProof } from './public-host'

/**
 * Forwarding one request to the env's supervisor gateway through the Box tunnel, waking a stopped
 * Box first, and the header rules both ways: platform headers and cookies never reach the app, an
 * app may not set platform cookies, and a Location pointing at the Box tunnel is mapped back.
 */

/** A redirect from the app to its own Box tunnel URL is mapped to the env's public origin. */
export function rewriteLocation(loc: string, boxUrl: string, appUrl: string): string {
  const box = boxUrl.replace(/\/+$/, '')
  if (loc === box || loc.startsWith(box + '/') || loc.startsWith(box + '?')) {
    const rest = loc.slice(box.length)
    return appUrl + (rest.startsWith('/') ? rest : '/' + rest)
  }
  return loc
}

/**
 * Security review F9: an app may not set a platform cookie (`bxl_*`, also behind `__Host-`/`__Secure-`)
 * nor a cookie with a `Domain` attribute, which would reach sibling origins. Returns null to drop it.
 */
export function filterSetCookie(cookie: string): string | null {
  const name = cookie
    .slice(0, Math.max(cookie.indexOf('='), 0))
    .trim()
    .replace(/^__(host|secure)-/i, '')
  if (!name || /^bxl_/i.test(name)) return null
  if (
    cookie
      .split(';')
      .slice(1)
      .some((attr) => /^\s*domain\s*(=|$)/i.test(attr))
  )
    return null
  return cookie
}

export const HOP_BY_HOP = new Set([
  'connection',
  'keep-alive',
  'proxy-authenticate',
  'proxy-authorization',
  'proxy-connection',
  'te',
  'trailer',
  'transfer-encoding',
  'upgrade',
  'host',
  'content-length',
])

/**
 * Incoming headers that only the CP may set towards the gateway: the two gateway secrets, the
 * signed-in user's identity, and X-Forwarded-*. Dropped from every request (HTTP and WebSocket)
 * before the CP adds its own.
 */
export function isPlatformHeader(key: string): boolean {
  return (
    key === 'x-boxlite-proxy-token' ||
    key === 'x-boxlite-access-token' ||
    key === 'x-boxlite-gateway' ||
    key === 'x-boxlite-control' ||
    key === 'x-boxlite-identity' ||
    key === PUBLIC_HOST_HEADER ||
    key.startsWith('x-boxlite-user-') ||
    key.startsWith('x-forwarded-')
  )
}

/**
 * Platform cookies on an app origin are all `bxl_*`, `__Host-bxl_*` on https (apps cannot set such
 * names); none reaches the app.
 */
export function appCookies(header: string): string | null {
  const kept = header
    .split(';')
    .map((s) => s.trim())
    .filter((s) => s && !/^(__(host|secure)-)?bxl_/i.test(s))
  return kept.length ? kept.join('; ') : null
}

// ---- forwarding ----------------------------------------------------------------------

export function insufficientBalanceResponse(): Response {
  const error = balanceError()
  return Response.json(error.toBody(), {
    status: error.status,
    headers: { 'X-BoxLite-Error-Code': error.code },
  })
}

/** Wakes a Box the status cache or the tunnel reports stopped; null once it is starting and the request may go on. */
async function wakeStopped(ctx: Ctx, app: AppRow, env: EnvRow, req: ForwardRequest): Promise<Response | null> {
  if (billingAdmission.isBlocked(app.org_id)) return insufficientBalanceResponse()
  const outcome = await ctx.resources.wake(env.active_box_id)
  if (outcome === 'insufficient_balance') return insufficientBalanceResponse()
  // A wake that failed at once is told now; the next request after 30 s tries again.
  if (outcome === 'failed') return notRunningPage(ctx, app, env, 'wake_failed', req.headers)
  return null
}

export interface ForwardRequest {
  method: string
  /** Request path with query string, always starting with `/`, exactly as the app sees it. */
  path: string
  headers: Headers
  body: ReadableStream | null
  /** X-Forwarded-Host/Proto; default: the env's origin. */
  publicHost?: string
  publicProto?: string
  clientIp?: string
  /** X-BoxLite-User-* / X-BoxLite-Identity for a signed-in end user (enduser/app-origin.ts). */
  identity?: Record<string, string>
  /** How long the app may take to start answering (response headers); default RESPONSE_TIMEOUT_MS. */
  timeoutMs?: number
  /** How long a bodyless request that just woke the app retries while its port opens; default READY_WINDOW_MS. */
  readyMs?: number
}

/**
 * The app must start its response within this; the body may then stream for as long as it likes
 * (downloads, SSE). Without it a hung app held the request for undici's 300 s.
 */
const RESPONSE_TIMEOUT_MS = 100_000

/** A request that woke the app waits this long for its port, so the usual cold start answers with the app itself. */
const READY_WINDOW_MS = 4_000
const READY_RETRY_MS = 400

const STARTUP_BODY_LIMIT = 4096
const STARTUP_PROBE_MS = 250

/** Inspect only complete, small proxy errors. The original stream still belongs to the caller. */
export async function startupCode(res: Response): Promise<unknown> {
  if (Number(res.headers.get('content-length')) > STARTUP_BODY_LIMIT) return undefined
  const reader = res.clone().body?.getReader()
  if (!reader) return undefined
  // Cancellation of one tee branch can wait for the other branch to drain.
  const cancel = () => {
    void reader.cancel().catch(() => undefined)
  }
  let expired = false
  const timer = setTimeout(() => {
    expired = true
    cancel()
  }, STARTUP_PROBE_MS)
  try {
    const decoder = new TextDecoder('utf-8', { fatal: true })
    let text = ''
    let size = 0
    for (;;) {
      const { done, value } = await reader.read()
      if (expired) return undefined
      if (done) break
      size += value.byteLength
      if (size > STARTUP_BODY_LIMIT) {
        cancel()
        return undefined
      }
      text += decoder.decode(value, { stream: true })
    }
    const body = (text + decoder.decode()).trim()
    if (!body.startsWith('{')) return body
    const { code, error } = JSON.parse(body)
    if (error === 'service_unavailable' && res.headers.get('retry-after') === '3') return 'box_starting'
    return code
  } catch {
    cancel()
    return undefined
  } finally {
    clearTimeout(timer)
  }
}

/** What the tunnel's own status says: the Box stopped, the app's port not open yet (only its trusted marker says so), or nothing. */
export async function startupSignal(
  res: Response,
  status: string,
): Promise<'stopped' | 'port_closed' | 'unreachable' | 'none'> {
  if (res.status === 409 && res.headers.get('X-BoxLite-Error-Code') === 'stopped') return 'stopped'
  if (res.status !== 502 && res.status !== 503 && res.status !== 504) return 'none'
  const code = res.status === 503 ? await startupCode(res) : undefined
  if (code === 'BOX_STOPPED') return 'stopped'
  if (code === 'box_starting' || code === 'BOX_STARTING') return 'port_closed'
  // An application's own 503 is its answer, not a startup page.
  if (res.status === 503 || status === 'running') return 'none'
  return 'unreachable'
}

/**
 * Sends one request to the env's supervisor gateway through the Box tunnel. Also used by the
 * scheduler and the CLI probe, so they wake a sleeping Box the same way a visitor does.
 */
export async function forward(ctx: Ctx, app: AppRow, env: EnvRow, req: ForwardRequest): Promise<Response> {
  if (!env.public_url || !env.active_box_id || !env.box_url || !env.live_deployment) {
    return notDeployedPage(ctx, app, env, req.headers)
  }
  if (billingAdmission.isBlocked(app.org_id)) return insufficientBalanceResponse()
  const boxId = env.active_box_id
  let status = 'unknown'
  try {
    status = await ctx.resources.boxStatus(boxId)
  } catch (err) {
    console.error(`[proxy] box status ${boxId}: ${(err as Error).message}`)
  }
  // Neither waits for anything: say so, instead of a "Starting…" page that never ends.
  if (status === 'missing') return notRunningPage(ctx, app, env, 'box_missing', req.headers)
  const woken = status === 'stopped'
  const safe = req.method === 'GET' || req.method === 'HEAD'
  if (woken) {
    const answer = await wakeStopped(ctx, app, env, req)
    if (answer) return answer
    if (!safe) return startingPage(app, env, req.headers)
  }

  const appUrl = await ctx.resources.appUrl(app.name, env.name)
  const origin = new URL(appUrl)
  const publicHost = req.publicHost ?? origin.host
  const headers = new Headers()
  req.headers.forEach((v, k) => {
    const key = k.toLowerCase()
    if (HOP_BY_HOP.has(key) || isPlatformHeader(key)) return
    if (key === 'cookie') {
      const kept = appCookies(v)
      if (kept) headers.set('cookie', kept)
      return
    }
    headers.set(k, v)
  })
  for (const [k, v] of Object.entries((await ctx.tunnelHeaders?.(env.box_url)) ?? {})) headers.set(k, v)
  for (const [k, v] of Object.entries(forwardHeaders(env))) headers.set(k, v)
  for (const [k, v] of Object.entries(req.identity ?? {})) headers.set(k, v)
  headers.set('x-forwarded-host', publicHost)
  headers.set('x-forwarded-proto', req.publicProto ?? origin.protocol.replace(':', ''))
  const proof = publicHostProof(publicHost, ctx.config?.proxyApiKey)
  if (proof) headers.set(PUBLIC_HOST_HEADER, proof)
  const xff = req.headers.get('x-forwarded-for')
  if (req.clientIp) headers.set('x-forwarded-for', xff ? `${xff}, ${req.clientIp}` : req.clientIp)
  else if (xff) headers.set('x-forwarded-for', xff)

  const hasBody = req.method !== 'GET' && req.method !== 'HEAD' && req.body !== null
  const windowMs = req.readyMs ?? READY_WINDOW_MS
  let readyUntil = woken ? Date.now() + windowMs : 0
  const mayRetry = () => safe && Date.now() < readyUntil
  const stillBooting = async () => woken || (await ctx.resources.recentlyWoken(boxId))
  const deadline = new AbortController()
  const timeoutMs = req.timeoutMs ?? RESPONSE_TIMEOUT_MS
  for (;;) {
    if (billingAdmission.isBlocked(app.org_id)) return insufficientBalanceResponse()
    const timer = setTimeout(() => deadline.abort(), timeoutMs)
    let res: Response
    try {
      res = await fetch(env.box_url + req.path, {
        method: req.method,
        headers,
        body: hasBody ? req.body : undefined,
        redirect: 'manual',
        signal: deadline.signal,
        // Node's fetch needs this to stream a request body.
        ...(hasBody ? { duplex: 'half' } : {}),
      } as RequestInit)
    } catch (err) {
      if (deadline.signal.aborted) {
        clearTimeout(timer)
        return timeoutPage(ctx, app, env, Math.round(timeoutMs / 1000), req.headers)
      }
      clearTimeout(timer)
      if (mayRetry()) {
        await sleep(READY_RETRY_MS)
        continue
      }
      if (await stillBooting()) return startingPage(app, env, req.headers)
      return badGatewayPage(ctx, app, env, (err as Error).message, req.headers)
    }
    clearTimeout(timer)
    const signal = await startupSignal(res, status)
    if (signal === 'none')
      return new Response(req.method === 'HEAD' ? null : res.body, {
        status: res.status,
        statusText: res.statusText,
        headers: responseHeaders(res, env.box_url, appUrl),
      })
    await res.body?.cancel().catch(() => undefined)
    if (signal === 'stopped' && !readyUntil) {
      const answer = await wakeStopped(ctx, app, env, req)
      if (answer) return answer
      readyUntil = Date.now() + windowMs
    }
    if (signal === 'port_closed') readyUntil ||= Date.now() + windowMs
    if (mayRetry()) {
      await sleep(READY_RETRY_MS)
      continue
    }
    if (signal !== 'unreachable' || (await stillBooting())) return startingPage(app, env, req.headers)
    return badGatewayPage(ctx, app, env, `${res.status} ${res.statusText}`, req.headers)
  }
}

/** The platform's own response markers: set by this CP only, never relayed from an application. */
const FORGED_PLATFORM_HEADERS = new Set(['x-boxlite-starting', 'x-boxlite-error-code', 'x-boxlite-proxy-token'])

function responseHeaders(res: Response, boxUrl: string, appUrl: string): Headers {
  const out = new Headers()
  res.headers.forEach((v, k) => {
    const key = k.toLowerCase()
    // fetch() already decoded the body, so the upstream encoding/length no longer apply.
    if (HOP_BY_HOP.has(key) || key === 'content-encoding' || key === 'set-cookie') return
    if (FORGED_PLATFORM_HEADERS.has(key)) return
    if (key === 'location') out.set('location', rewriteLocation(v, boxUrl, appUrl))
    else out.set(k, v)
  })
  for (const cookie of res.headers.getSetCookie()) {
    const kept = filterSetCookie(cookie)
    if (kept) out.append('set-cookie', kept)
  }
  return out
}
