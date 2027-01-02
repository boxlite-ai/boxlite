// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { BadRequestException, ForbiddenException, HttpException, Logger, UnauthorizedException } from '@nestjs/common'
import type { IncomingHttpHeaders, IncomingMessage } from 'node:http'
import { join } from 'node:path'
import { Readable } from 'node:stream'
import { Worker } from 'node:worker_threads'
import type { AgentKeysService, NamedGrant } from '../agent-accounts/agent-keys.service'
import type { Provider } from '../agent-accounts/agent-accounts.service'
import { CLAUDE_PLAN } from '../agent-accounts/claude-plan'
import { FORMATS, keyProvider, wireFormat } from '../agent-accounts/key-providers'
import type { RelayPath } from './agent-model.service'
import { checkModel, type Checked } from './model-request.worker'
import { observeOpenAiStream, quotaRefusal } from './quota'

/** Reading a larger body can take over a second, so it happens off the API's thread. */
const INLINE_BYTES = 1024 * 1024

const number = (value: string | string[] | undefined) =>
  typeof value === 'string' && /^\d{1,15}$/.test(value) ? Number(value) : undefined

function resetTime(value: string) {
  if (/^\d{4}-\d\d-\d\dT/.test(value)) return Date.parse(value)
  // Providers also report durations such as 1m30s or 250ms.
  const parts = /^(?:(\d{1,3})d)?(?:(\d{1,5})h)?(?:(\d{1,7})m)?(?:(\d{1,8}(?:\.\d{1,3})?)s)?(?:(\d{1,9})ms)?$/.exec(
    value,
  )
  if (!value || !parts) return NaN
  const [, days = '0', hours = '0', minutes = '0', seconds = '0', ms = '0'] = parts
  return Date.now() + (+days * 86400 + +hours * 3600 + +minutes * 60 + +seconds) * 1000 + +ms
}

// Subscription windows use fractions and Unix seconds. A missing window is unknown.
function planUsage(headers: IncomingHttpHeaders) {
  const read = (window: '5h' | '7d') => {
    const prefix = 'anthropic-ratelimit-unified-' + window
    const value = headers[prefix + '-utilization']
    if (typeof value !== 'string' || !/^(?:0(?:\.\d{1,12})?|1(?:\.0{1,12})?)$/.test(value)) return
    const reset = number(headers[prefix + '-reset'])
    return {
      utilization: Number(value),
      ...(reset && reset < 1e10 && { reset_at: new Date(reset * 1000).toISOString() }),
    }
  }
  const five_hour = read('5h')
  const seven_day = read('7d')
  if (five_hour || seven_day) return { five_hour, seven_day }
}

/** Show request counts only when the provider reports them. A throttle is not a plan balance. */
function usage(headers: IncomingHttpHeaders) {
  const read = (name: string) =>
    headers[`anthropic-ratelimit-requests-${name}`] ?? headers[`x-ratelimit-${name}-requests`]
  const limit = number(read('limit'))
  const remaining = number(read('remaining'))
  const reset = read('reset')
  let reset_at: string | undefined
  if (typeof reset === 'string') {
    const time = resetTime(reset)
    if (Number.isFinite(time)) reset_at = new Date(time).toISOString()
  }
  if (limit !== undefined || remaining !== undefined || reset_at) return { limit, remaining, reset_at }
}

// A 429 also represents short-lived throttling and gateway spend caps. Only a rejected
// subscription window can change payers or put the same Claude Code request to sleep.
function planLimit(headers: IncomingHttpHeaders) {
  const window = headers['anthropic-ratelimit-unified-representative-claim']
  if (
    headers['x-should-retry'] === 'false' ||
    headers['anthropic-ratelimit-unified-status'] !== 'rejected' ||
    (window !== 'five_hour' && window !== 'seven_day')
  )
    return
  const value = headers['anthropic-ratelimit-unified-reset']
  if (value === undefined) return { window: undefined, reset_at: undefined }
  const reset = number(value)
  if (reset === undefined) return
  const remaining = reset * 1000 - Date.now()
  if (remaining <= 0 || remaining > (window === 'five_hour' ? 5 : 168) * 3600000 + 60000) return
  return { window, reset_at: new Date(reset * 1000).toISOString() }
}

/** A long wait can span several short CLI retries. Recheck the grant every time,
 * but do not keep sending requests to the provider before the selected plan resets. */
function waiting(grant: NamedGrant) {
  const reset = grant.limitedUntil && Math.floor(grant.limitedUntil.getTime() / 1000)
  const headers: IncomingHttpHeaders = { 'content-type': 'application/json' }
  if (reset && grant.limitedWindow && grant.automaticFallback) {
    headers['anthropic-ratelimit-unified-status'] = 'rejected'
    headers['anthropic-ratelimit-unified-representative-claim'] = grant.limitedWindow
    headers['anthropic-ratelimit-unified-reset'] = String(reset)
    headers['retry-after'] = String(Math.max(1, reset - Math.floor(Date.now() / 1000)))
  } else headers['x-should-retry'] = 'false'
  const body = JSON.stringify({
    type: 'error',
    error: { type: 'rate_limit_error', message: 'Claude subscription limit reached.' },
  })
  return {
    answer: Object.assign(Readable.from([Buffer.from(body)]), { statusCode: 429, headers }),
    observer: undefined,
  }
}

/** Only a complete JSON refusal, before any model output, can authorize a new charge. */
async function refusal(answer: IncomingMessage, provider: string) {
  const chunks: Buffer[] = []
  let size = 0
  for await (const chunk of answer) {
    size += chunk.length
    if (size > 64 * 1024) throw new HttpException('The provider declined this request.', answer.statusCode ?? 502)
    chunks.push(chunk)
  }
  const { statusCode, headers } = answer
  const reply = Object.assign(Readable.from(chunks), { statusCode, headers })
  try {
    const refusal = JSON.parse(Buffer.concat(chunks).toString())
    const onlyError = Object.keys(refusal).every((name) => ['error', 'type', 'request_id'].includes(name))
    if (provider === CLAUDE_PLAN) {
      const limit =
        onlyError && statusCode === 429 && refusal.type === 'error' && refusal.error?.type === 'rate_limit_error'
          ? planLimit(headers)
          : undefined
      return { reply, quota: !!limit, limit }
    }
    return {
      reply,
      quota: onlyError && quotaRefusal(provider, statusCode, refusal.error?.code),
    }
  } catch {
    return { reply, quota: false }
  }
}

function inWorker(chunks: Buffer[], model: string): Promise<Checked> {
  const typescript = __filename.endsWith('.ts')
  const worker = new Worker(join(__dirname, `model-request.worker.${typescript ? 'ts' : 'js'}`), {
    workerData: { modelRequest: { chunks, model } },
    ...(typescript && {
      execArgv: ['--require', require.resolve('ts-node/register')],
      env: {
        ...process.env,
        TS_NODE_PROJECT: join(__dirname, '../../tsconfig.spec.json'),
        TS_NODE_TRANSPILE_ONLY: 'true',
      },
    }),
  })
  return new Promise((resolve, reject) => {
    worker.once('message', resolve)
    worker.once('error', reject)
    worker.once('exit', () => reject(new Error('The model request check stopped early.')))
  })
}

// One large body at a time, so that a burst cannot take every core or a heap for each of them.
let last: Promise<void> = Promise.resolve()
function inTurn(chunks: Buffer[], model: string, gone: AbortSignal): Promise<Checked> {
  const checked = last.then(() => {
    gone.throwIfAborted()
    return inWorker(chunks, model)
  })
  // The queue needs only completion. Keeping the result would pin the last body after its reservation ends.
  last = checked.then(
    () => undefined,
    () => undefined,
  )
  return checked
}

export async function checkedRequest(
  grant: Pick<NamedGrant, 'agent' | 'model' | 'credential'> & { provider: NamedGrant['provider'] | Provider },
  path: RelayPath,
  headers: IncomingHttpHeaders,
  chunks: Buffer[],
  gone: AbortSignal,
) {
  const { agent, model, provider, credential } = grant
  // Built-in OpenCode adapters choose among the provider's supported formats.
  if (agent !== 'opencode' || keyProvider(provider)?.speaks) {
    if (path !== FORMATS[wireFormat(agent, provider, model, credential.fields)])
      throw new ForbiddenException('Use the selected model format.')
  }
  if (headers['content-encoding'] || !/^application\/json(?:\s*;|$)/i.test(headers['content-type'] ?? ''))
    throw new BadRequestException('Send an uncompressed JSON model request.')
  const size = chunks.reduce((bytes, chunk) => bytes + chunk.length, 0)
  const checked = size > INLINE_BYTES ? await inTurn(chunks, model, gone) : checkModel(chunks, model)
  if (checked === 'json') throw new BadRequestException('Send a valid JSON model request.')
  if (checked === 'model') throw new ForbiddenException('Only the selected model is available to this Box.')
  // Large exponents can expand when serialized. Keep the copy inside its reservation.
  if (checked.byteLength > chunks.reduce((bytes, chunk) => bytes + chunk.buffer.byteLength, 0))
    throw new HttpException('The normalized request exceeds the reserved body size.', 413)
  return [Buffer.from(checked.buffer, checked.byteOffset, checked.byteLength)]
}

export async function namedRequest(
  keys: AgentKeysService,
  caller: NamedGrant,
  path: RelayPath,
  headers: IncomingHttpHeaders,
  chunks: Buffer[],
  gone: AbortSignal,
  send: (grant: NamedGrant, body: Buffer[]) => Promise<IncomingMessage>,
) {
  const body = await checkedRequest(caller, path, headers, chunks, gone)
  // A membership change or revocation during a slow upload must take effect before dispatch.
  let grant = await keys.resolve(caller.hash)
  if (grant?.limitedUntil) grant = await keys.recoverClaude(grant)
  if (!grant) throw new UnauthorizedException('Access to this account has ended.')
  const tried = new Set<string>()
  for (;;) {
    if (grant.limitedUntil) return waiting(grant)
    if (tried.has(grant.id)) throw new HttpException('The paying account changed. Retry this message.', 409)
    tried.add(grant.id)
    let answer = await send(grant, body)
    if (answer.statusCode === 401 && grant.autoRenew) {
      // Only a rejected request, before forwarding a byte. A concurrent exchange may already
      // have produced the replacement. Never carry a retry to a different connection.
      answer.destroy()
      gone.throwIfAborted()
      const refreshed = await keys.renewGrant(grant, grant.credential.token)
      if (!refreshed) throw new UnauthorizedException('Reconnect this Claude subscription in Agent accounts.')
      if (refreshed.limitedUntil) return waiting(refreshed)
      gone.throwIfAborted()
      grant = refreshed
      answer = await send(grant, body)
    }
    const status = answer.statusCode ?? 502
    const reported = grant.provider === CLAUDE_PLAN ? planUsage(answer.headers) : usage(answer.headers)
    if (
      (status === 429 || status === 402) &&
      /^application\/json(?:\s*;|$)/i.test(answer.headers['content-type'] ?? '') &&
      !answer.headers['content-encoding']
    ) {
      const { reply, quota, limit } = await refusal(answer, grant.provider)
      if (!quota) {
        if (grant.provider === CLAUDE_PLAN) reply.headers['x-should-retry'] = 'false'
        return { answer: reply }
      }
      await keys.report(grant, 'quota', limit ? { ...reported, reset_at: limit.reset_at } : reported, limit?.window)
      const next = await keys.advance(grant)
      if (!next || (next.provider === CLAUDE_PLAN && !next.limitedUntil && tried.has(next.id))) {
        if (grant.provider === CLAUDE_PLAN) reply.headers['x-should-retry'] = 'false'
        return { answer: reply }
      }
      grant = next
      continue
    }
    if (grant.provider === CLAUDE_PLAN && (status === 429 || status === 529)) answer.headers['x-should-retry'] = 'false'
    const payer = grant
    const report = async (state: 'active' | 'expired' | 'quota') => {
      try {
        await keys.report(payer, state, reported)
      } catch {
        // Losing telemetry must not turn an accepted request into a retryable failure.
        Logger.warn('Could not save the provider status.', 'AgentModelService')
      }
    }
    if (
      payer.provider === 'openai' &&
      path === '/responses' &&
      status === 200 &&
      /^text\/event-stream(?:\s*;|$)/i.test(answer.headers['content-type'] ?? '')
    ) {
      if (answer.headers['content-encoding']) return { answer }
      return { answer, observer: observeOpenAiStream(report) }
    }
    if ((status === 401 && !payer.autoRenew) || (status >= 200 && status < 300))
      await report(status === 401 ? 'expired' : 'active')
    return { answer }
  }
}
