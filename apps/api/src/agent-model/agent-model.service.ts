// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { InjectRedis } from '@nestjs-modules/ioredis'
import { HttpException, Injectable, Logger, UnauthorizedException } from '@nestjs/common'
import type { Request, Response } from 'express'
import type { Redis } from 'ioredis'
import { createHash, randomBytes, randomUUID } from 'node:crypto'
import { type IncomingMessage, type OutgoingHttpHeaders, request as httpRequest } from 'node:http'
import { request as httpsRequest } from 'node:https'
import { pipeline } from 'node:stream/promises'
import { DataSource } from 'typeorm'
import {
  AccountNotConnected,
  AgentAccountsService,
  type Person,
  type Provider,
} from '../agent-accounts/agent-accounts.service'
import { BoxService } from '../box/services/box.service'

type Caller = Person & { boxId: string; provider: Provider }

const MAX_BODY = 32 * 1024 * 1024
const MAX_REQUESTS_PER_BOX = 8
/** More often than a Box may be told to stop when idle, which is 60 seconds at the least. */
const HEARTBEAT_MS = 50_000
const SLOT_MS = 2 * HEARTBEAT_MS + 20_000

// The rest is about this connection, was added on the way here, such as the address of the Box, or
// chooses whom the request counts for, such as `openai-organization`. That is the owner's to choose.
const REQUEST_HEADERS =
  /^(content-type|content-encoding|accept|user-agent|originator|session[_-]id|conversation_id|openai-beta|x-openai-subagent|x-codex-.+|x-client-request-id)$/
const RESPONSE_HEADERS =
  /^(content-type|content-encoding|cache-control|retry-after(-ms)?|x-request-id|openai-(model|processing-ms|version)|x-ratelimit-.+|x-codex-.+)$/

// Counts a Box's requests on every API instance. A slot that is not renewed runs out by itself.
const TAKE_SLOT = `
local now = redis.call('TIME')
local ms = now[1] * 1000 + math.floor(now[2] / 1000)
redis.call('ZREMRANGEBYSCORE', KEYS[1], '-inf', ms)
if not redis.call('ZSCORE', KEYS[1], ARGV[1]) and redis.call('ZCARD', KEYS[1]) >= tonumber(ARGV[2]) then return 0 end
redis.call('ZADD', KEYS[1], ms + ARGV[3], ARGV[1])
redis.call('PEXPIRE', KEYS[1], ARGV[3])
return 1`

const pick = (headers: IncomingMessage['headers'], allowed: RegExp): OutgoingHttpHeaders =>
  Object.fromEntries(Object.entries(headers).filter(([name]) => allowed.test(name)))
const hash = (key: string) => createHash('sha256').update(key).digest('hex')

/**
 * Lets the agent in a Box use its owner's account. The Box holds a key that opens only this relay,
 * which puts the owner's real credential in its place.
 */
@Injectable()
export class AgentModelService {
  private readonly logger = new Logger(AgentModelService.name)

  constructor(
    private readonly db: DataSource,
    @InjectRedis() private readonly redis: Redis,
    private readonly accounts: AgentAccountsService,
    private readonly boxes: BoxService,
  ) {}

  /** Makes the Box's key, and replaces an earlier one. Only its hash is kept. */
  async issueKey(boxId: string, provider: Provider): Promise<string> {
    const key = `blm_${randomBytes(32).toString('base64url')}`
    await this.db.query(
      `INSERT INTO agent_model_key (box_id, key_hash, provider) VALUES ($1, $2, $3)
       ON CONFLICT (box_id) DO UPDATE SET key_hash = EXCLUDED.key_hash, provider = EXCLUDED.provider`,
      [boxId, hash(key), provider],
    )
    return key
  }

  /** Answers one request of the agent in a Box with the provider's own answer, byte for byte. */
  async relay(req: Request, res: Response, path: '/responses' | '/models'): Promise<void> {
    const started = Date.now()
    const caller = await this.caller(req.headers.authorization)
    if (!caller)
      throw new UnauthorizedException('This key does not work, or its Box, owner or organization is not active.')
    const slot = randomUUID()
    if (!(await this.takeSlot(caller.boxId, slot)))
      throw new HttpException('Too many model requests at once from this Box.', 429)
    // An agent that waits for its model is busy, even when nobody is watching.
    const stayAwake = () =>
      this.boxes
        .updateLastActivityAt(caller.boxId, new Date())
        .catch(() => this.logger.warn(`Could not record activity of Box ${caller.boxId}`))
    void stayAwake()
    const heartbeat = setInterval(() => {
      void stayAwake()
      void this.takeSlot(caller.boxId, slot).catch(() => undefined)
    }, HEARTBEAT_MS)
    const gone = new AbortController()
    res.once('close', () => gone.abort())
    let size = 0
    try {
      const body = await readBody(req)
      const answer = await this.ask(caller, req, path, body, gone.signal)
      res.writeHead(answer.statusCode ?? 502, {
        ...pick(answer.headers, RESPONSE_HEADERS),
        'x-accel-buffering': 'no',
      })
      res.flushHeaders()
      answer.on('data', (chunk: Buffer) => (size += chunk.length))
      await pipeline(answer, res)
    } finally {
      clearInterval(heartbeat)
      await this.redis.zrem(slots(caller.boxId), slot).catch(() => undefined)
      this.logger.log(
        `Box ${caller.boxId} ${path} ${res.headersSent ? res.statusCode : 'failed'} ${size}B ${Date.now() - started}ms`,
      )
    }
  }

  private async caller(authorization = ''): Promise<Caller | undefined> {
    const [, key] = /^Bearer (blm_[\w-]{43})$/.exec(authorization) ?? []
    if (!key) return undefined
    const [row] = await this.db.query(
      `SELECT k.provider, b.id AS "boxId", b."organizationId", b.owner_id AS "userId"
       FROM agent_model_key k
       JOIN box b ON b.id = k.box_id AND b.state = 'started'
       JOIN organization_user u ON u."organizationId" = b."organizationId" AND u."userId" = b.owner_id
       JOIN organization o ON o.id = b."organizationId"
         AND NOT (o.suspended AND (o."suspendedUntil" IS NULL OR o."suspendedUntil" > now()))
       WHERE k.key_hash = $1`,
      [hash(key)],
    )
    return row
  }

  private async takeSlot(boxId: string, slot: string): Promise<boolean> {
    return (await this.redis.eval(TAKE_SLOT, 1, slots(boxId), slot, MAX_REQUESTS_PER_BOX, SLOT_MS)) === 1
  }

  /**
   * A 401 may be about the credential or about what the Box wrote, and a Box must not be able to cost
   * its owner the account. So the accounts service asks the provider itself, and only that answer
   * renews or expires the account. After a renewal the request is sent once more.
   */
  private async ask(caller: Caller, req: Request, path: string, body: Buffer, signal: AbortSignal) {
    const send = ({ api, token }: { api: string; token: string }) => {
      const headers = { ...pick(req.headers, REQUEST_HEADERS), authorization: `Bearer ${token}` }
      return exchange(new URL(api + path), req.method, headers, body, signal)
    }
    const { provider } = caller
    try {
      const used = await this.accounts.credential(caller, provider)
      const answer = await send(used)
      if (answer.statusCode !== 401) return answer
      await this.accounts.test(caller, provider).catch((error) => {
        if (error instanceof AccountNotConnected) throw error
        this.logger.warn(`Could not check a ${provider} account: ${error.message}`)
      })
      const current = await this.accounts.credential(caller, provider)
      if (current.token === used.token) return answer
      answer.destroy()
      return await send(current)
    } catch (error) {
      if (error instanceof AccountNotConnected) throw new UnauthorizedException(error.message)
      throw error
    }
  }
}

const slots = (boxId: string) => `agent-model:slots:${boxId}`

async function readBody(req: Request): Promise<Buffer> {
  const tooLarge = () => new HttpException('The model request is larger than 32 MiB.', 413)
  if (Number(req.headers['content-length']) > MAX_BODY) throw tooLarge()
  const chunks: Buffer[] = []
  let size = 0
  for await (const chunk of req) {
    size += chunk.length
    if (size > MAX_BODY) throw tooLarge()
    chunks.push(chunk)
  }
  return Buffer.concat(chunks)
}

/** Node's own client: it follows no redirect, and neither times out a long thought nor unpacks the answer. */
function exchange(
  url: URL,
  method: string,
  headers: OutgoingHttpHeaders,
  body: Buffer,
  signal: AbortSignal,
): Promise<IncomingMessage> {
  const unreachable = () => new HttpException('Could not reach the model provider. Try again.', 502)
  return new Promise((resolve, reject) => {
    const send = url.protocol === 'https:' ? httpsRequest : httpRequest
    const request = send(
      url,
      { method, headers: { ...headers, ...(body.length && { 'content-length': body.length }) }, signal },
      (answer) => {
        const status = answer.statusCode ?? 0
        if (status < 300 || status >= 400) return resolve(answer)
        answer.destroy()
        reject(unreachable())
      },
    )
    request.on('error', () => reject(unreachable()))
    request.end(body)
  })
}
