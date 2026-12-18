/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */
import { ForbiddenException, Injectable, ServiceUnavailableException } from '@nestjs/common'
import { InjectRedis } from '@nestjs-modules/ioredis'
import { createCipheriv, createDecipheriv, createHmac, hkdfSync, randomBytes, randomUUID } from 'node:crypto'
import { setTimeout as delay } from 'node:timers/promises'
import Redis from 'ioredis'
import type { Runner } from '../entities/runner.entity'

export type ProxyOperation =
  | 'probe'
  | 'prepare'
  | 'start'
  | 'receipt'
  | 'release-gate'
  | 'retire'
  | 'managed-route'
  | 'capture'
  | 'migration'
export type ProxyWork = {
  id: string
  runner_id: string
  box_id: string
  operation: ProxyOperation
  nonce: string
  body: string
}
export type ProxyClaim = Omit<ProxyWork, 'body'> & { fingerprint: string; native_id?: string; recheck?: boolean }
type Pending = { work: ProxyWork; until: number; recheck?: boolean }
const denied = () => new ForbiddenException('Invalid proxy exchange')
const inbox = (id: string) => 'proxy-poll:{' + id + '}'
const validId = (id: string) => typeof id === 'string' && /^[0-9a-f-]{36}$/.test(id)

// API replicas share only short-lived, sealed requests and replies. The
// existing Runner token scopes each exchange. Rotation invalidates old work.
// SQL ownership and the Runner lease, never Redis, authorize the operation.
function key(token: string, label: string) {
  return Buffer.from(hkdfSync('sha256', token, '', label, 32))
}

function seal(token: string, label: string, data: unknown) {
  const iv = randomBytes(12)
  const cipher = createCipheriv('aes-256-gcm', key(token, label), iv)
  const body = Buffer.concat([cipher.update(JSON.stringify(data)), cipher.final()])
  return Buffer.concat([iv, cipher.getAuthTag(), body]).toString('base64')
}

function open(token: string, label: string, value: string) {
  try {
    const raw = Buffer.from(value, 'base64')
    const cipher = createDecipheriv('aes-256-gcm', key(token, label), raw.subarray(0, 12))
    cipher.setAuthTag(raw.subarray(12, 28))
    return JSON.parse(Buffer.concat([cipher.update(raw.subarray(28)), cipher.final()]).toString())
  } catch {
    throw denied()
  }
}

@Injectable()
export class ProxyExchange {
  constructor(@InjectRedis() private readonly redis: Redis) {}

  async request(
    runner: Runner,
    boxId: string,
    operation: ProxyOperation,
    body: object,
    nonce = randomBytes(32).toString('base64url'),
  ) {
    const work: ProxyWork = {
      id: randomUUID(),
      runner_id: runner.id,
      box_id: boxId,
      operation,
      nonce,
      body: JSON.stringify(body),
    }
    // A disk transfer can outlive a boot exchange. Give authorized work the
    // ordinary ten-minute job budget, but abandon an unanswered poll early.
    const migration = operation === 'migration'
    const ttl = migration ? 600_000 : ['start', 'prepare', 'capture'].includes(operation) ? 25_000 : 5_000
    const until = Date.now() + ttl
    const queue = inbox(runner.id)
    const name = queue + ':' + work.id
    const reply = name + ':reply'
    try {
      await this.redis
        .multi()
        .set(name, seal(runner.apiKey, name, { work, until }), 'PX', ttl)
        .rpush(queue, work.id)
        .expire(queue, 30)
        .exec()
      while (Date.now() < until) {
        const value = await this.redis.get(reply)
        if (value && Date.now() < until) {
          const result = open(runner.apiKey, reply, value)
          if (result) return result
          break
        }
        if (migration && Date.now() >= until - ttl + 25_000 && !(await this.redis.exists(name + ':issued'))) break
        await delay(migration ? 200 : 50)
      }
      throw new ServiceUnavailableException('No proxy acknowledgment')
    } finally {
      await this.redis
        .multi()
        .del(name, reply, name + ':grant', name + ':issued', name + ':recheck', name + ':rechecked')
        .lrem(queue, 1, work.id)
        .exec()
    }
  }

  async poll(runnerId: string, token: string, signal?: AbortSignal): Promise<ProxyWork | null> {
    const queue = inbox(runnerId)
    const until = Date.now() + 8_000
    while (!signal?.aborted && Date.now() < until) {
      const id = await this.redis.lpop(queue)
      if (!id) {
        await delay(200)
        continue
      }
      const name = queue + ':' + id
      const value = await this.redis.get(name)
      if (!value) continue
      const { work, until: expires }: Pending = open(token, name, value)
      if (expires > Date.now() && work.id === id && work.runner_id === runnerId) return work
    }
    return null
  }

  async match(runnerId: string, token: string, claim: ProxyClaim, stage: 'grant' | 'complete'): Promise<Pending> {
    if (!validId(claim?.id) || claim.runner_id !== runnerId) throw denied()
    const name = inbox(runnerId) + ':' + claim.id
    const value = await this.redis.get(name)
    if (!value) throw denied()
    const pending: Pending = open(token, name, value)
    const { work, until } = pending
    const fingerprint = createHmac('sha256', Buffer.from(work.nonce, 'base64url')).update(work.body).digest('hex')
    if (
      until <= Date.now() ||
      work.runner_id !== runnerId ||
      work.id !== claim.id ||
      work.operation !== claim.operation ||
      work.box_id !== claim.box_id ||
      work.nonce !== claim.nonce ||
      fingerprint !== claim.fingerprint
    )
      throw denied()
    if (claim.recheck !== undefined) {
      // The immutable restore request is checked under the same allocation
      // lease before download and immediately before native disk import.
      if (
        stage !== 'grant' ||
        claim.recheck !== true ||
        (work.operation !== 'prepare' && work.operation !== 'migration') ||
        JSON.parse(work.body).restore?.targetBoxId !== work.box_id ||
        !(await this.redis.exists(name + ':issued'))
      )
        throw denied()
      pending.recheck = true
    }
    if (stage === 'grant') {
      const marker = name + (pending.recheck ? ':recheck' : ':grant')
      if (
        work.operation === 'probe' ||
        !(await this.redis.set(marker, '1', 'PX', Math.max(1, until - Date.now()), 'NX'))
      )
        throw denied()
    }
    return pending
  }

  async issued({ work, until, recheck }: Pending) {
    const ttl = until - Date.now()
    const name = inbox(work.runner_id) + ':' + work.id
    const marker = name + (recheck ? ':rechecked' : ':issued')
    if (ttl <= 0 || !(await this.redis.exists(name)) || !(await this.redis.set(marker, '1', 'PX', ttl, 'NX')))
      throw denied()
  }

  async complete(pending: Pending, token: string, result: unknown) {
    const { work, until } = pending
    const name = inbox(work.runner_id) + ':' + work.id
    const reply = name + ':reply'
    const ttl = until - Date.now()
    if (result && work.operation !== 'probe' && !(await this.redis.exists(name + ':issued'))) throw denied()
    if (
      ttl <= 0 ||
      !(await this.redis.exists(name)) ||
      !(await this.redis.set(reply, seal(token, reply, result ?? null), 'PX', ttl, 'NX'))
    )
      throw denied()
    return { accepted: true }
  }
}
