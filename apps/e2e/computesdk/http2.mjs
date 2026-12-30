// HTTP transport for the startup benchmark. `fetch` opens one TCP connection per concurrent
// request, so a burst of creates pays DNS, TCP and TLS for each box before any request reaches the
// API. An HTTPS origin therefore gets a pool of `node:http2` sessions: one session carries many
// streams, and another session is dialed only when the server's `maxConcurrentStreams` is full.
// Other origins keep `fetch`. Pattern and limits follow ComputeSDK's provider transport
// (https://github.com/computesdk/computesdk/pull/1592).
import http2 from 'node:http2'
import { createSecureContext } from 'node:tls'

/** An idle session is destroyed after this long without a stream. */
const IDLE_MS = 30_000
/** Happy Eyeballs: how long one address family may take before the other is tried. */
const FAMILY_TIMEOUT_MS = 25
/** Until the server's SETTINGS arrive, assume it accepts this many streams per session. */
const DEFAULT_MAX_STREAMS = 100

/**
 * One transport for `baseUrl`. `request` resolves to `{ status, ok, text }` or rejects with the
 * error of the failed connection or stream; it never follows a redirect or replays a request.
 * `signal` bounds the whole request. `close` drops every session.
 */
export function createTransport(baseUrl) {
  const root = baseUrl.replace(/\/+$/, '')
  const viaFetch = async (method, path, { headers = {}, body, signal }) => {
    const response = await fetch(root + path, {
      method,
      redirect: 'error',
      signal,
      headers: { ...headers, ...(body !== undefined && { 'Content-Type': 'application/json' }) },
      body: body !== undefined ? JSON.stringify(body) : undefined,
    })
    const text = await response.text()
    return { status: response.status, ok: response.ok, text }
  }
  if (!root.startsWith('https://')) return { request: viaFetch, close: async () => {} }

  const origin = new URL(root).origin
  const sessions = []
  let unsupported = false
  let secureContext

  const evict = (entry) => {
    clearTimeout(entry.idle)
    const index = sessions.indexOf(entry)
    if (index !== -1) sessions.splice(index, 1)
  }
  const arm = (entry) => {
    clearTimeout(entry.idle)
    entry.idle = setTimeout(() => {
      evict(entry)
      if (!entry.session.destroyed) entry.session.destroy()
    }, IDLE_MS)
    entry.idle.unref?.()
  }
  const open = () => {
    secureContext ??= createSecureContext()
    const session = http2.connect(origin, {
      secureContext,
      autoSelectFamilyAttemptTimeout: FAMILY_TIMEOUT_MS,
      settings: { enablePush: false },
    })
    // A session alone must not keep the script alive.
    session.unref()
    const entry = { session, ready: false, inFlight: 0, maxStreams: DEFAULT_MAX_STREAMS, idle: undefined }
    sessions.push(entry)
    session.on('connect', () => {
      entry.ready = true
      // Over TLS Node offers only `h2` in ALPN, so a server that negotiates anything else, or
      // nothing, is one this transport cannot use.
      if (session.alpnProtocol !== 'h2') {
        unsupported = true
        evict(entry)
        session.destroy()
      }
    })
    session.on('remoteSettings', ({ maxConcurrentStreams }) => {
      if (Number.isFinite(maxConcurrentStreams) && maxConcurrentStreams >= 1) {
        entry.maxStreams = Math.min(maxConcurrentStreams, 1024)
      }
    })
    session.on('goaway', () => evict(entry))
    session.on('close', () => evict(entry))
    session.on('error', (error) => {
      // The server offered only HTTP/1.1 in ALPN, so every request goes through fetch.
      if (error.code === 'ERR_SSL_TLSV1_ALERT_NO_APPLICATION_PROTOCOL') unsupported = true
      evict(entry)
    })
    arm(entry)
    return entry
  }
  const acquire = () => {
    let best
    for (const entry of sessions) {
      const { session } = entry
      if (session.closed || session.destroyed || entry.inFlight >= entry.maxStreams) continue
      if (!best || (entry.ready && !best.ready) || (entry.ready === best.ready && entry.inFlight < best.inFlight)) {
        best = entry
      }
    }
    return best ?? open()
  }

  async function request(method, path, options) {
    if (unsupported) return viaFetch(method, path, options)
    const entry = acquire()
    if (entry.inFlight === 0 && !entry.session.destroyed) {
      clearTimeout(entry.idle)
      entry.session.ref()
    }
    entry.inFlight++
    try {
      return await send(entry, method, path, options)
    } catch (error) {
      // The session failed before its handshake completed, so this stream never left the runner
      // and fetch may send it instead.
      if (unsupported || !entry.ready) return viaFetch(method, path, options)
      throw error
    } finally {
      entry.inFlight--
      if (entry.inFlight === 0 && !entry.session.destroyed) {
        entry.session.unref()
        arm(entry)
      }
    }
  }
  const close = async () => {
    for (const entry of sessions.splice(0)) {
      clearTimeout(entry.idle)
      entry.session.destroy()
    }
  }
  return { request, close }
}

async function send(entry, method, path, { headers = {}, body, signal }) {
  const payload = body === undefined ? undefined : Buffer.from(JSON.stringify(body))
  const requestHeaders = { ...headers, ':method': method, ':path': path }
  if (payload !== undefined) {
    requestHeaders['content-type'] ??= 'application/json'
    requestHeaders['content-length'] = payload.length
  }
  const stream = entry.session.request(requestHeaders, payload === undefined ? { endStream: true } : undefined)
  return new Promise((resolve, reject) => {
    let status = 0
    let text = ''
    let settled = false
    const finish = (settle, value) => {
      if (settled) return
      settled = true
      signal?.removeEventListener('abort', abort)
      settle(value)
    }
    const abort = () => {
      if (settled) return
      stream.close(http2.constants.NGHTTP2_CANCEL)
      finish(reject, signal.reason)
    }
    stream.setEncoding('utf8')
    stream.on('response', (responseHeaders) => (status = Number(responseHeaders[':status'])))
    stream.on('data', (chunk) => (text += chunk))
    stream.on('end', () => finish(resolve, { status, ok: status >= 200 && status < 300, text }))
    stream.on('aborted', () =>
      finish(reject, new Error(`HTTP/2 stream reset by the server (RST ${stream.rstCode ?? 'unknown'})`)),
    )
    stream.on('error', (error) => finish(reject, error))
    stream.on('close', () => {
      if (!settled) finish(reject, new Error('HTTP/2 stream closed before the response ended'))
    })
    if (signal) {
      if (signal.aborted) return abort()
      signal.addEventListener('abort', abort, { once: true })
    }
    if (payload !== undefined) stream.end(payload)
  })
}
