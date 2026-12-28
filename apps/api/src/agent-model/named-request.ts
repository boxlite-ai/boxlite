// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { BadRequestException, ForbiddenException, HttpException, Logger, UnauthorizedException } from '@nestjs/common'
import type { IncomingHttpHeaders, IncomingMessage } from 'node:http'
import { Readable } from 'node:stream'
import type { AgentKeysService, NamedGrant } from '../agent-accounts/agent-keys.service'
import { FORMATS, keyProvider, wireFormat } from '../agent-accounts/key-providers'
import type { RelayPath } from './agent-model.service'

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

/** Only a complete JSON refusal, before any model output, can authorize a new charge. */
async function refusal(answer: IncomingMessage) {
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
    return {
      reply,
      quota: onlyError && ['insufficient_quota', 'quota_exhausted', 'credits_exhausted'].includes(refusal.error?.code),
    }
  } catch {
    return { reply, quota: false }
  }
}

function checkedRequest(grant: NamedGrant, path: RelayPath, headers: IncomingHttpHeaders, chunks: Buffer[]) {
  const { agent, model, provider, credential } = grant
  // Built-in OpenCode adapters choose among the provider's supported formats.
  if (agent !== 'opencode' || keyProvider(provider)?.speaks) {
    if (path !== FORMATS[wireFormat(agent, provider, model, credential.fields)])
      throw new ForbiddenException('Use the selected model format.')
  }
  if (headers['content-encoding'] || !/^application\/json(?:\s*;|$)/i.test(headers['content-type'] ?? ''))
    throw new BadRequestException('Send an uncompressed JSON model request.')
  let request
  try {
    const decoder = new TextDecoder('utf-8', { fatal: true })
    const text = chunks.map((chunk) => decoder.decode(chunk, { stream: true })).join('') + decoder.decode()
    request = JSON.parse(text)
  } catch {
    throw new BadRequestException('Send a valid JSON model request.')
  }
  if (request?.model !== model || Object.hasOwn(request, 'models'))
    throw new ForbiddenException('Only the selected model is available to this Box.')
  // The provider must interpret the same model even if the input contained duplicate JSON names.
  const checked = JSON.stringify(request)
  // Large exponents can expand when serialized. Keep the copy inside its reservation.
  if (Buffer.byteLength(checked) > chunks.reduce((bytes, chunk) => bytes + chunk.buffer.byteLength, 0))
    throw new HttpException('The normalized request exceeds the reserved body size.', 413)
  return [Buffer.from(checked)]
}

export async function namedRequest(
  keys: AgentKeysService,
  caller: NamedGrant,
  path: RelayPath,
  headers: IncomingHttpHeaders,
  chunks: Buffer[],
  send: (grant: NamedGrant, body: Buffer[]) => Promise<IncomingMessage>,
) {
  const body = checkedRequest(caller, path, headers, chunks)
  // A membership change or revocation during a slow upload must take effect before dispatch.
  let grant = await keys.resolve(caller.hash)
  if (!grant) throw new UnauthorizedException('Access to this account has ended.')
  for (;;) {
    const answer = await send(grant, body)
    const status = answer.statusCode ?? 502
    const reported = usage(answer.headers)
    if (
      (status === 429 || status === 402) &&
      /^application\/json(?:\s*;|$)/i.test(answer.headers['content-type'] ?? '') &&
      !answer.headers['content-encoding']
    ) {
      const { reply, quota } = await refusal(answer)
      if (!quota) return reply
      await keys.report(grant, 'quota', reported)
      const next = await keys.advance(grant)
      if (!next) return reply
      grant = next
      continue
    }
    if (status === 401 || (status >= 200 && status < 300)) {
      try {
        await keys.report(grant, status === 401 ? 'expired' : 'active', reported)
      } catch {
        // Losing telemetry must not turn an accepted request into a retryable failure.
        Logger.warn('Could not save the provider status.', 'AgentModelService')
      }
    }
    return answer
  }
}
