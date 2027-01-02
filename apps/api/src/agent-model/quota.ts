// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { Transform } from 'node:stream'

const DEPLETED = 'credit_balance_exhausted'
const utf8 = new TextDecoder('utf-8', { fatal: true })

function quotaCode(code: unknown) {
  return code === 'insufficient_quota' || code === 'quota_exhausted' || code === 'credits_exhausted'
}

/** Spending caps and throttles can share the same HTTP status or error type. */
export function quotaRefusal(provider: string, status: number | undefined, code: unknown) {
  return quotaCode(code) || (provider === 'openai' && status === 429 && code === DEPLETED)
}

type Outcome = 'quota' | 'active'

function outcome(frame: Buffer): Outcome | undefined {
  try {
    const data: string[] = []
    let event = ''
    for (const line of utf8.decode(frame).split('\n')) {
      if (line.startsWith('event:')) event = line.slice(6).trim()
      if (line.startsWith('data:')) data.push(line.slice(5))
    }
    if (!data.length) return
    const message = JSON.parse(data.join('\n'))
    if (event && message.type && event !== message.type) return
    const type = message.type ?? event
    if (type === 'response.completed' && message.response?.status === 'completed' && !message.response.error)
      return 'active'
    if (type !== 'error' && type !== 'response.failed') return
    const code = type === 'error' ? (message.error?.code ?? message.code) : message.response?.error?.code
    if (quotaCode(code) || code === DEPLETED) return 'quota'
  } catch {
    // Malformed events are still delivered to the client.
  }
}

/** OpenAI can emit both error and response.failed for one turn. Report once, never retry a stream. */
export function observeOpenAiStream(report: (status: Outcome) => Promise<void>) {
  const frame = Buffer.allocUnsafe(64 * 1024)
  let size = 0
  let emptyLine = true
  let afterCR = false
  let reported = false

  return new Transform({
    transform(chunk: Buffer, _, done) {
      if (reported) return done(null, chunk)
      for (const byte of chunk) {
        // Normalize CR, LF and split CRLF only in the inspection buffer.
        const skip = afterCR && byte === 10
        afterCR = byte === 13
        if (skip) continue
        const newline = afterCR || byte === 10
        if (newline && emptyLine) {
          const status = size > 0 && size <= frame.length && outcome(frame.subarray(0, size))
          size = 0
          if (status) {
            reported = true
            this.push(chunk)
            void report(status).then(() => done(), done)
            return
          }
        } else {
          // Discard an oversized event until its blank line, then inspect the next event.
          if (size < frame.length) frame[size] = newline ? 10 : byte
          size++
          emptyLine = newline
        }
      }
      done(null, chunk)
    },
  })
}
