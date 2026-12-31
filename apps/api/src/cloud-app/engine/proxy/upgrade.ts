/** WebSocket (any HTTP Upgrade) on an app origin: the same gate, sign-in and headers as HTTP, then the sockets are spliced. */
import type { IncomingMessage } from 'node:http'
import { request as httpRequest } from 'node:http'
import { request as httpsRequest } from 'node:https'
import { Readable, type Duplex } from 'node:stream'
import type { Ctx } from '../ctx'
import { identityFor } from '../enduser/app-origin'
import { normalisePath } from '../enduser/paths'
import { isResponse } from '../http/response'
import { forwardHeaders } from '../supervisor'
import { appCookies, insufficientBalanceResponse, isPlatformHeader, startupSignal } from './forward'
import { PUBLIC_HOST_HEADER, publicHostProof } from './public-host'
import { billingAdmission } from '../../../box/services/billing-admission'
import { accessGate } from './gate'
import { notRunningPage, startingPage } from './pages'
import { INSUFFICIENT_BALANCE_CODE } from '../../../box/errors/insufficient-balance.error'

/**
 * WebSocket (and any other HTTP Upgrade) on an app origin: same gate and headers as `forward`,
 * then the two sockets are spliced together. Upgrades on the API or console origin are refused.
 */
export async function handleUpgrade(
  ctx: Ctx,
  req: IncomingMessage,
  socket: Duplex,
  head: Buffer,
  envId: string,
): Promise<void> {
  // The same answers an HTTP request gets (pages.ts bodies, Retry-After, platform markers).
  const relay = (answer: Response) => {
    void answer.text().then((body) => {
      const headers = ['content-type', 'cache-control', 'retry-after', 'x-boxlite-starting', 'x-boxlite-error-code']
        .map((name) => [name, answer.headers.get(name)] as const)
        .filter(([, value]) => value !== null)
        .map(([name, value]) => `${name}: ${value}\r\n`)
        .join('')
      socket.end(
        `HTTP/1.1 ${answer.status} ${answer.statusText}\r\n${headers}Connection: close\r\nContent-Length: ${Buffer.byteLength(body)}\r\n\r\n${body}`,
      )
    })
  }
  const reject = (code: number, text: string) => {
    socket.end(`HTTP/1.1 ${code} ${text}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n`)
  }
  const rejectBalance = () => relay(insufficientBalanceResponse())
  const env = await ctx.store.envById(envId)
  if (!env) return reject(404, 'Not Found')
  const app = await ctx.store.appById(env.app_id)
  if (!app || app.deleted_at || !env.public_url || !env.live_deployment || !env.box_url) return reject(404, 'Not Found')
  const url = new URL(req.url ?? '/', 'http://app.local')
  const incoming = new Headers(
    Object.entries(req.headers).flatMap(([k, v]): [string, string][] =>
      v === undefined ? [] : [[k, Array.isArray(v) ? v.join(', ') : v]],
    ),
  )
  const gate = await accessGate(ctx, app, env, incoming, url.pathname)
  if (!gate.ok) return reject(401, 'Unauthorized')
  if (normalisePath(url.pathname).toLowerCase().startsWith('/.boxlite')) return reject(404, 'Not Found')
  const identity = await identityFor(ctx, { method: req.method ?? 'GET', url, headers: incoming }, app, env)
  if (isResponse(identity))
    return reject(
      identity.status,
      identity.status === 401 ? 'Unauthorized' : identity.status === 404 ? 'Not Found' : 'Forbidden',
    )
  if (billingAdmission.isBlocked(app.org_id)) return rejectBalance()
  const boxId = env.active_box_id ?? ''
  let status = 'unknown'
  if (boxId) status = (await ctx.resources.boxStatus(boxId).catch(() => 'unknown')) as string
  // Like an HTTP request, a WebSocket to a sleeping app wakes it; the client reconnects once it runs.
  if (status === 'stopped') {
    if (billingAdmission.isBlocked(app.org_id)) return rejectBalance()
    const outcome = await ctx.resources.wake(boxId)
    if (outcome === 'insufficient_balance') return rejectBalance()
    // A failed wake is told now (Retry-After 60 s); a started one asks the client to retry in 3 s.
    return relay(
      outcome === 'failed' ? notRunningPage(ctx, app, env, 'wake_failed', incoming) : startingPage(app, env, incoming),
    )
  }
  const target = new URL(env.box_url + url.pathname + url.search)
  const origin = new URL(await ctx.resources.appUrl(app.name, env.name))
  const headers: Record<string, string | string[]> = {}
  for (const [k, v] of Object.entries(req.headers)) {
    if (v === undefined || k === 'host' || isPlatformHeader(k)) continue
    if (k === 'authorization' && gate.stripAuthorization) continue
    if (k === 'cookie') {
      const kept = appCookies(Array.isArray(v) ? v.join('; ') : v)
      if (kept) headers.cookie = kept
      continue
    }
    headers[k] = v
  }
  Object.assign(headers, await ctx.tunnelHeaders?.(env.box_url), forwardHeaders(env))
  headers['x-forwarded-host'] = req.headers.host ?? origin.host
  headers['x-forwarded-proto'] = origin.protocol.replace(':', '')
  const proof = publicHostProof(headers['x-forwarded-host'] as string, ctx.config?.proxyApiKey)
  if (proof) headers[PUBLIC_HOST_HEADER] = proof
  Object.assign(headers, identity.headers)
  const send = target.protocol === 'https:' ? httpsRequest : httpRequest
  if (billingAdmission.isBlocked(app.org_id)) return rejectBalance()
  const up = send(target, { method: req.method, headers })
  up.on('upgrade', (res, upSocket, upHead) => {
    if (socket.destroyed || billingAdmission.isBlocked(app.org_id)) {
      upSocket.destroy()
      if (!socket.destroyed) rejectBalance()
      return
    }
    const close = () => {
      upSocket.destroy()
      socket.destroy()
    }
    const lines = [`HTTP/1.1 ${res.statusCode} ${res.statusMessage}`]
    for (let i = 0; i < res.rawHeaders.length; i += 2) {
      if (!/^x-boxlite-/i.test(res.rawHeaders[i])) lines.push(`${res.rawHeaders[i]}: ${res.rawHeaders[i + 1]}`)
    }
    socket.write(lines.join('\r\n') + '\r\n\r\n')
    if (upHead.length) socket.write(upHead)
    if (head.length) upSocket.write(head)
    upSocket.pipe(socket).pipe(upSocket)
    // Either side going away tears down the other, so no half-open tunnel lingers.
    for (const s of [upSocket, socket]) {
      s.on('error', close)
      s.on('close', close)
    }
  })
  up.on('response', async (res) => {
    const code = res.statusCode ?? 502
    try {
      if (code === 403 && res.headers['x-boxlite-error-code'] === INSUFFICIENT_BALANCE_CODE) return rejectBalance()
      if (![409, 502, 503, 504].includes(code)) return reject(code, res.statusMessage ?? 'Bad Gateway')
      const body = code === 503 ? (Readable.toWeb(res) as ReadableStream<Uint8Array>) : null
      const headers = new Headers()
      for (const name of ['x-boxlite-error-code', 'retry-after', 'content-length']) {
        if (res.headers[name]) headers.set(name, String(res.headers[name]))
      }
      const signal = await startupSignal(new Response(body, { status: code, headers }), status)
      if (signal === 'stopped') {
        const outcome = await ctx.resources.wake(boxId)
        if (outcome === 'insufficient_balance') return rejectBalance()
        return relay(
          outcome === 'failed'
            ? notRunningPage(ctx, app, env, 'wake_failed', incoming)
            : startingPage(app, env, incoming),
        )
      }
      if (signal === 'port_closed' || ((code === 502 || code === 504) && (await ctx.resources.recentlyWoken(boxId))))
        return relay(startingPage(app, env, incoming))
      reject(code, res.statusMessage ?? 'Bad Gateway')
    } catch {
      reject(502, 'Bad Gateway')
    } finally {
      res.destroy()
    }
  })
  up.on('error', async () => {
    if (await ctx.resources.recentlyWoken(boxId)) return relay(startingPage(app, env, incoming))
    reject(502, 'Bad Gateway')
  })
  up.end()
}
