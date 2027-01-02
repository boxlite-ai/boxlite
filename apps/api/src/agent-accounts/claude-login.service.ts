// Copyright 2027 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { InjectRedis } from '@nestjs-modules/ioredis'
import { BadRequestException, ConflictException, Injectable, ServiceUnavailableException } from '@nestjs/common'
import type { Response } from 'express'
import type { Redis } from 'ioredis'
import { createHash, randomUUID } from 'node:crypto'
import { setTimeout as delay } from 'node:timers/promises'
import { SealingKeys } from '../common/utils/sealed'
import { TypedConfigService } from '../config/typed-config.service'
import type { Person } from './agent-accounts.service'
import { ClaudeLoginProcess } from './claude-login-process'
import type { ClaudeSession } from './claude-oauth'

const TTL = 5 * 60_000
const CODE = /^[\w.-]{8,1024}(?:#[\w.-]{1,256})?$/
const busy = () => new ConflictException('Close the previous Claude sign-in and try again.')
const expired = () => new ConflictException('Claude sign-in ended. Start again in Agent accounts.')
const unavailable = () => new ServiceUnavailableException('Could not start Claude sign-in. Try again later.')

// One entry per person bounds the number of CLI processes across replicas. Each transition
// compares the whole value, so neither an old request nor a second submit can advance it.
const SWAP = `
if redis.call('GET', KEYS[1]) ~= ARGV[1] then return 0 end
if ARGV[2] == '' then return redis.call('DEL', KEYS[1]) end
redis.call('SET', KEYS[1], ARGV[2], 'KEEPTTL')
return 1`
const CLEAR = `
local entry = redis.call('GET', KEYS[1])
if entry and string.sub(entry, 1, #ARGV[1]) == ARGV[1] then return redis.call('DEL', KEYS[1]) end
return 0`

function mailbox(who: Person, binding: string, id: string) {
  const hash = createHash('sha256')
    .update(JSON.stringify([who.userId, who.organizationId, binding, id]))
    .digest('hex')
  const key = `claude-login:${who.userId}`
  const prefix = `${hash}:`
  return { key, prefix, waiting: prefix + 'waiting', code: prefix + 'code:', result: prefix + 'session:' }
}

/** The stream keeps the process owner active even on request-billed instances. */
@Injectable()
export class ClaudeLogin {
  private readonly active = new Set<AbortController>()

  constructor(
    @InjectRedis() private readonly redis: Redis,
    private readonly config: TypedConfigService,
  ) {}

  onModuleDestroy() {
    for (const attempt of this.active) attempt.abort()
  }

  async stream(who: Person, binding: string, res: Response): Promise<void> {
    if (this.active.size >= 4) throw unavailable()
    const id = randomUUID()
    const box = mailbox(who, binding, id)
    const keys = this.keys()
    const end = Date.now() + TTL
    const attempt = new AbortController()
    const abort = () => attempt.abort()
    this.active.add(attempt)
    res.once('close', abort).once('error', abort)
    let process: ClaudeLoginProcess | undefined
    try {
      if (!(await this.redis.set(box.key, box.waiting, 'PX', TTL, 'NX'))) throw busy()
      process = await ClaudeLoginProcess.open()
      const startup = Date.now() + 15_000
      while (!process.url) {
        if (attempt.signal.aborted || Date.now() >= startup) throw unavailable()
        await delay(50)
      }
      if (attempt.signal.aborted || (await this.redis.get(box.key)) !== box.waiting) throw expired()
      res.set({
        'Cache-Control': 'no-store, no-transform',
        'Content-Type': 'application/x-ndjson',
        'X-Accel-Buffering': 'no',
      })
      res.status(200).write(JSON.stringify({ id, url: process.url, expires_at: new Date(end).toISOString() }) + '\n')
      let heartbeat = Date.now()
      let deadline = end
      let submitted = false
      while (!attempt.signal.aborted && Date.now() < deadline) {
        const current = await this.redis.get(box.key)
        if (!current?.startsWith(box.prefix) || attempt.signal.aborted) break
        if (current.startsWith(box.code)) {
          if (!submitted) {
            const code = keys.unseal(current.slice(box.code.length), box.code)
            if (!CODE.test(code)) break
            process.submit(code)
            submitted = true
            deadline = Math.min(end, Date.now() + 25_000)
          }
          const session = await process.session()
          if (session) {
            const result = box.result + keys.seal(JSON.stringify(session), box.result)
            if (!(await this.redis.eval(SWAP, 1, box.key, current, result))) break
          }
        } else if (current === box.waiting && !process.url) break
        if (Date.now() - heartbeat > 10_000) {
          res.write(' ')
          heartbeat = Date.now()
        }
        await delay(submitted ? 100 : 300)
      }
    } catch (error) {
      if (!res.headersSent && !attempt.signal.aborted) {
        if (error instanceof ConflictException) throw error
        throw unavailable()
      }
    } finally {
      try {
        await Promise.all([process?.stop(), this.cancel(who, binding, id)])
      } finally {
        this.active.delete(attempt)
        if (res.headersSent && !res.destroyed) res.end()
      }
    }
  }

  // A proxy can keep the upstream request open after the browser loses its stream.
  async attempt(who: Person, binding: string, id: string, action: 'check' | 'cancel') {
    const box = mailbox(who, binding, id)
    if (action === 'check') return { waiting: (await this.redis.get(box.key)) === box.waiting }
    // A late cancellation must never interrupt a submitted code or another sign-in.
    await this.redis.eval(SWAP, 1, box.key, box.waiting, '')
    return { waiting: false }
  }

  async complete<T>(
    who: Person,
    binding: string,
    id: string,
    code: string,
    save: (session: ClaudeSession) => Promise<T>,
  ): Promise<T> {
    if (!CODE.test(code) || code.startsWith('sk-ant-')) throw new BadRequestException('Enter the code shown by Claude.')
    const box = mailbox(who, binding, id)
    const keys = this.keys()
    const submission = box.code + keys.seal(code, box.code)
    if (!(await this.redis.eval(SWAP, 1, box.key, box.waiting, submission))) throw expired()
    const end = Date.now() + 30_000
    let claimed = false
    try {
      while (Date.now() < end) {
        const current = await this.redis.get(box.key)
        if (current?.startsWith(box.result)) {
          if (!(await this.redis.eval(SWAP, 1, box.key, current, ''))) break
          claimed = true
          return save(JSON.parse(keys.unseal(current.slice(box.result.length), box.result)))
        }
        if (current !== submission) break
        await delay(100)
      }
    } finally {
      if (!claimed) await this.cancel(who, binding, id)
    }
    throw expired()
  }

  async cancel(who: Person, binding: string, id: string): Promise<void> {
    const { key, prefix } = mailbox(who, binding, id)
    await this.redis.eval(CLEAR, 1, key, prefix)
  }

  private keys() {
    return new SealingKeys(this.config.get('agentAccounts.encryptionKeys'), 'AGENT_ACCOUNT_ENCRYPTION_KEYS')
  }
}
