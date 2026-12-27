// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { InjectRedis } from '@nestjs-modules/ioredis'
import {
  ForbiddenException,
  HttpException,
  Injectable,
  Logger,
  NotFoundException,
  UnauthorizedException,
} from '@nestjs/common'
import { OnEvent } from '@nestjs/event-emitter'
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
  PlanNotShared,
  type Provider,
} from '../agent-accounts/agent-accounts.service'
import { type Format, FORMATS, keyProvider } from '../agent-accounts/key-providers'
import { BoxEvents } from '../box/constants/box-events.constants'
import { BoxDesiredState } from '../box/enums/box-desired-state.enum'
import type { BoxDesiredStateUpdatedEvent } from '../box/events/box-desired-state-updated.event'
import { BoxService } from '../box/services/box.service'
import { OnAsyncEvent } from '../common/decorators/on-async-event.decorator'
import { OrganizationEvents } from '../organization/constants/organization-events.constant'
import { OrganizationResourcePermission } from '../organization/enums/organization-resource-permission.enum'
import type { OrganizationResourcePermissionsUnassignedEvent } from '../organization/events/organization-resource-permissions-unassigned.event'
import type { OrganizationUserRemovedEvent } from '../organization/events/organization-user-removed.event'

type Caller = Person & { boxId: string; provider: Provider }
type Credential = { api: string; token: string }
type Route = (used: Credential) => { url: string; headers: Record<string, string> }
export type RelayPath = '/models' | (typeof FORMATS)[Format]

const MiB = 1024 * 1024
const MAX_BODY = 32 * MiB
const BLOCK = 64 * 1024
const MAX_REQUESTS_PER_BOX = 8
/** More often than a Box may be told to stop when idle, which is 60 seconds at the least. */
const HEARTBEAT_MS = 50_000
const SLOT_MS = 2 * HEARTBEAT_MS + 20_000

// The rest is about this connection, was added on the way here, such as the address of the Box, or
// chooses whom the request counts for, such as `openai-organization`. The account decides that.
const REQUEST_HEADERS =
  /^(content-type|content-encoding|accept|user-agent|originator|session[_-]id|conversation_id|openai-beta|x-openai-subagent|x-codex-.+|x-client-request-id|anthropic-(version|beta)|x-opencode-session)$/
const RESPONSE_HEADERS =
  /^(content-type|content-encoding|cache-control|retry-after(-ms)?|x-request-id|openai-(model|processing-ms|version)|x-ratelimit-.+|x-codex-.+|request-id|anthropic-ratelimit-.+)$/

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

/** Counts the request bodies that one API instance holds. No organization can fill it and shut the others out. */
export class BodyMemory {
  private total = 0
  private readonly held = new Map<string, number>()

  constructor(
    private readonly max = 256 * MiB,
    private readonly maxPerOrganization = 64 * MiB,
  ) {}

  /** Answers whether there was room. */
  take(organizationId: string, bytes: number): boolean {
    const held = (this.held.get(organizationId) ?? 0) + bytes
    if (held > this.maxPerOrganization || this.total + bytes > this.max) return false
    this.held.set(organizationId, held)
    this.total += bytes
    return true
  }

  free(organizationId: string, bytes: number): void {
    const held = (this.held.get(organizationId) ?? 0) - bytes
    if (held > 0) this.held.set(organizationId, held)
    else this.held.delete(organizationId)
    this.total -= bytes
  }
}

/**
 * Lets the agent in a Box use the account of the person who started it. The Box holds a key that opens
 * only this relay, which puts the real credential in its place.
 */
@Injectable()
export class AgentModelService {
  private readonly logger = new Logger(AgentModelService.name)
  private readonly memory = new BodyMemory()
  /** The API's server sets no limit of its own, because file uploads may take long. */
  private readonly arrivesWithin = 60_000

  constructor(
    private readonly db: DataSource,
    @InjectRedis() private readonly redis: Redis,
    private readonly accounts: AgentAccountsService,
    private readonly boxes: BoxService,
  ) {}

  /** Makes the Box's key to a person's account, and replaces an earlier one. Removing the account deletes it. */
  async issueKey(who: Person, boxId: string, provider: Provider): Promise<string> {
    const key = `blm_${randomBytes(32).toString('base64url')}`
    const saved = await this.db.query(
      `INSERT INTO agent_model_key (box_id, key_hash, account_id)
       SELECT $1, $2, id FROM agent_account
       WHERE org_id = $3 AND user_id = $4 AND provider = $5 FOR KEY SHARE
       ON CONFLICT (box_id) DO UPDATE SET key_hash = EXCLUDED.key_hash,
         account_id = EXCLUDED.account_id, issued_at = EXCLUDED.issued_at RETURNING box_id`,
      [boxId, hash(key), who.organizationId, who.userId, provider],
    )
    if (!saved.length) throw new AccountNotConnected()
    return key
  }

  /** Members share Boxes, so whoever leaves may have copied any key of the organization. */
  @OnAsyncEvent({ event: OrganizationEvents.USER_REMOVED })
  async handleUserRemoved(event: OrganizationUserRemovedEvent): Promise<void> {
    await this.deleteKeys(event)
  }

  /** The same holds for a member who can no longer open Boxes, because of another role or a change to theirs. */
  @OnAsyncEvent({ event: OrganizationEvents.PERMISSIONS_UNASSIGNED })
  async handlePermissionsUnassigned(event: OrganizationResourcePermissionsUnassignedEvent): Promise<void> {
    if (event.unassignedPermissions.includes(OrganizationResourcePermission.WRITE_BOXES)) await this.deleteKeys(event)
  }

  /** The row of a deleted Box stays, so nothing else deletes its key. `caller` refuses it even if this fails. */
  @OnEvent(BoxEvents.DESIRED_STATE_UPDATED)
  async handleBoxDeleted({ box, newDesiredState }: BoxDesiredStateUpdatedEvent): Promise<void> {
    if (newDesiredState !== BoxDesiredState.DESTROYED) return
    await this.db
      .query('DELETE FROM agent_model_key WHERE box_id = $1', [box.id])
      .catch(() => this.logger.warn(`Could not delete the model key of Box ${box.id}`))
  }

  /** Answers one request of the agent in a Box with the provider's own answer, byte for byte. */
  async relay(req: Request, res: Response, path: RelayPath): Promise<void> {
    const started = Date.now()
    const caller = await this.caller(boxKey(req.headers))
    if (!caller)
      throw new UnauthorizedException('This key does not work, or its Box, person or organization is not active.')
    // Known before the body is read, and before the account is touched.
    const send = route(caller.provider, path)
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
      const answer = await this.withBody(caller, req, res, (body) => this.ask(caller, req, send, body, gone.signal))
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

  private async deleteKeys({
    entityManager,
    organizationId,
  }: OrganizationUserRemovedEvent | OrganizationResourcePermissionsUnassignedEvent) {
    await entityManager.query(
      'DELETE FROM agent_model_key k USING agent_account a WHERE a.id = k.account_id AND a.org_id = $1',
      [organizationId],
    )
  }

  private async caller(key: string): Promise<Caller | undefined> {
    if (!/^blm_[\w-]{43}$/.test(key)) return undefined
    const [row] = await this.db.query(
      `SELECT a.provider, k.box_id AS "boxId", a.org_id AS "organizationId", a.user_id AS "userId"
       FROM agent_model_key k
       JOIN agent_account a ON a.id = k.account_id
       JOIN box b ON b.id = k.box_id AND b."organizationId" = a.org_id AND b.state = 'started'
         AND b."desiredState" <> 'destroyed'
       JOIN organization_user u ON u."organizationId" = a.org_id AND u."userId" = a.user_id
       JOIN organization o ON o.id = a.org_id
         AND NOT (o.suspended AND (o."suspendedUntil" IS NULL OR o."suspendedUntil" > now()))
       WHERE k.key_hash = $1`,
      [hash(key)],
    )
    return row
  }

  private async takeSlot(boxId: string, slot: string): Promise<boolean> {
    return (await this.redis.eval(TAKE_SLOT, 1, slots(boxId), slot, MAX_REQUESTS_PER_BOX, SLOT_MS)) === 1
  }

  /** Holds the whole body only while `use` runs, because the request may have to be sent twice. */
  private async withBody<T>(
    { organizationId }: Caller,
    req: Request,
    res: Response,
    use: (body: Buffer[]) => Promise<T>,
  ): Promise<T> {
    let held = 0
    const hold = (bytes: number) => {
      if (!this.memory.take(organizationId, bytes)) {
        res.setHeader('retry-after', '1')
        throw new HttpException('Too many large model requests at once. Try again.', 503)
      }
      held += bytes
    }
    const late = setTimeout(
      () => req.destroy(new HttpException('The model request took too long to arrive.', 408)),
      this.arrivesWithin,
    )
    try {
      const body = await readBody(req, hold)
      clearTimeout(late)
      return await use(body)
    } finally {
      clearTimeout(late)
      this.memory.free(organizationId, held)
    }
  }

  /**
   * A 401 may be about the credential or about what the Box wrote, and a Box must not be able to cost
   * the person the account. So the accounts service asks the provider itself, and only that answer
   * renews or expires the account. After a renewal the request is sent once more.
   */
  private async ask(caller: Caller, req: Request, to: Route, body: Buffer[], signal: AbortSignal) {
    const send = (used: Credential) => {
      const { url, headers } = to(used)
      // The agent may name a newer version of its format. The allowlist has no header that carries a key.
      return exchange(new URL(url), req.method, { ...headers, ...pick(req.headers, REQUEST_HEADERS) }, body, signal)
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
      // Agents repeat a request after a 409.
      if (error instanceof PlanNotShared) throw new ForbiddenException(error.message)
      throw error
    }
  }
}

/** Agents send their key the way the provider they think they talk to expects it. */
const boxKey = ({ authorization, 'x-api-key': plain }: IncomingMessage['headers']): string =>
  /^Bearer (.+)$/.exec(authorization ?? '')?.[1] ?? String(plain ?? '')

/** Where a request goes with which credential, or `404` when this account does not serve the path. */
function route(provider: Provider, path: RelayPath): Route {
  const keyed = keyProvider(provider)
  const unknown = () => new NotFoundException('This account does not serve this request.')
  if (!keyed) {
    if (path !== '/responses' && path !== '/models') throw unknown()
    return ({ api, token }) => ({ url: api + path, headers: { authorization: `Bearer ${token}` } })
  }
  const format = (Object.keys(FORMATS) as Format[]).find((format) => FORMATS[format] === path)
  const base = format && keyed.api[format]
  if (!base) throw unknown()
  return ({ token }) => ({ url: base + path, headers: keyed.headers(token) })
}

const slots = (boxId: string) => `agent-model:slots:${boxId}`

/** Copied into blocks, because a body in tiny pieces would take many times its size. `hold` counts whole blocks. */
async function readBody(req: Request, hold: (bytes: number) => void): Promise<Buffer[]> {
  const tooLarge = () => new HttpException('The model request is larger than 32 MiB.', 413)
  const stated = Number(req.headers['content-length'] ?? 0)
  if (stated > MAX_BODY) throw tooLarge()
  hold(Math.ceil(stated / BLOCK) * BLOCK)
  const blocks: Buffer[] = []
  let size = 0
  for await (const chunk of req) {
    if (size + chunk.length > MAX_BODY) throw tooLarge()
    for (let copied = 0; copied < chunk.length; ) {
      if (size % BLOCK === 0) {
        if (!stated) hold(BLOCK)
        blocks.push(Buffer.allocUnsafeSlow(BLOCK))
      }
      const taken = chunk.copy(blocks[blocks.length - 1], size % BLOCK, copied)
      copied += taken
      size += taken
    }
  }
  // The last block is rarely full.
  return blocks.map((block, i) => block.subarray(0, size - i * BLOCK))
}

/** Node's own client: it follows no redirect, and neither times out a long thought nor unpacks the answer. */
function exchange(
  url: URL,
  method: string,
  headers: OutgoingHttpHeaders,
  body: Buffer[],
  signal: AbortSignal,
): Promise<IncomingMessage> {
  const unreachable = () => new HttpException('Could not reach the model provider. Try again.', 502)
  const size = body.reduce((sum, chunk) => sum + chunk.length, 0)
  return new Promise((resolve, reject) => {
    const send = url.protocol === 'https:' ? httpsRequest : httpRequest
    const request = send(
      url,
      { method, headers: { ...headers, ...(size && { 'content-length': size }) }, signal },
      (answer) => {
        const status = answer.statusCode ?? 0
        if (status < 300 || status >= 400) return resolve(answer)
        answer.destroy()
        reject(unreachable())
      },
    )
    request.on('error', () => reject(unreachable()))
    for (const chunk of body) request.write(chunk)
    request.end()
  })
}
