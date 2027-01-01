/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import {
  ConflictException,
  HttpException,
  Injectable,
  Logger,
  NotFoundException,
  ServiceUnavailableException,
} from '@nestjs/common'
import { Interval } from '@nestjs/schedule'
import { InjectRepository } from '@nestjs/typeorm'
import { InjectRedis } from '@nestjs-modules/ioredis'
import type Redis from 'ioredis'
import { randomUUID } from 'node:crypto'
import { ApiException, type EndpointOut, MessageStatus } from 'svix'
import { LessThanOrEqual, Repository } from 'typeorm'
import type { WebhookMessage } from '../../../../shared/webhook-message'
import { RedisLockProvider, withRedisLockLease } from '../../box/common/redis-lock.provider'
import { EncryptionService } from '../../encryption/encryption.service'
import type { Organization } from '../../organization/entities/organization.entity'
import { OrganizationService } from '../../organization/services/organization.service'
import { WebhookEvent } from '../constants/webhook-events.constants'
import type { WebhookCallbackDto, WebhookCallbackTestDto } from '../dto/webhook-callback.dto'
import { OrganizationWebhook } from '../entities/organization-webhook.entity'
import { parseCallbackUrl, validateCallbackUrl } from './callback-url'
import { WebhookService } from './webhook.service'

const historyLimit = 10
const deliveryStatus: Record<MessageStatus, WebhookMessage['status']> = {
  [MessageStatus.Success]: 'success',
  [MessageStatus.Pending]: 'pending',
  [MessageStatus.Sending]: 'sending',
  [MessageStatus.Fail]: 'failed',
  [MessageStatus.Canceled]: 'canceled',
}

// Payloads can expire while Svix still retains the message metadata.
function resourceFields(eventType: string, payload: unknown) {
  if (!payload || typeof payload !== 'object') return {}
  const updated = eventType === WebhookEvent.BOX_STATE_UPDATED || eventType === WebhookEvent.VOLUME_STATE_UPDATED
  if (!updated && eventType !== WebhookEvent.BOX_CREATED && eventType !== WebhookEvent.VOLUME_CREATED) return {}
  const { id, oldState, newState } = payload as Record<string, unknown>
  return {
    ...(typeof id === 'string' && { resourceId: id }),
    ...(updated && typeof oldState === 'string' && typeof newState === 'string' && { oldState, newState }),
  }
}

const endpointUid = 'boxlite-default'
const conflict = () =>
  new ConflictException({ code: 'webhook_conflict', message: 'Existing webhook subscriptions need review.' })
const unavailable = () => new ServiceUnavailableException('Webhook service temporarily unavailable.')

// A freshly accepted message can stay invisible to attempt lookups for a few
// seconds. Its Svix 404 counts as pending only this long after the send.
const testVisibilityGraceMs = 15_000
const testRetentionSeconds = 300

@Injectable()
export class WebhookCallbackService {
  private readonly logger = new Logger(WebhookCallbackService.name)

  constructor(
    @InjectRepository(OrganizationWebhook) private readonly rows: Repository<OrganizationWebhook>,
    private readonly webhooks: WebhookService,
    private readonly organizations: OrganizationService,
    private readonly encryption: EncryptionService,
    private readonly locks: RedisLockProvider,
    @InjectRedis() private readonly redis: Redis,
  ) {}

  private async exclusive<T>(id: string, operation: (signal: AbortSignal) => Promise<T>): Promise<T> {
    this.webhooks.getCallbackClient()
    const lease = await this.locks.acquireLease('webhook:callback:' + id, 60)
    if (!lease) throw new ConflictException('A webhook operation is in progress. Please retry.')
    return withRedisLockLease(lease, operation)
  }

  // A unique UID prevents duplicate creates. Older subscriptions can have any UID,
  // so also check the application before adopting or mutating an endpoint.
  private async inspect(id: string, boundId?: string | null): Promise<EndpointOut | undefined> {
    const client = this.webhooks.getCallbackClient()
    const list = await client.endpoint.list(id, { limit: 2 }).catch((error) => {
      if (error instanceof ApiException && error.code === 404) return null
      throw error
    })
    if (!list) return
    if (!list.done || list.data.length > 1) throw conflict()
    const endpoint = list.data[0]
    if (!endpoint) return
    if (
      (boundId && endpoint.id !== boundId) ||
      endpoint.disabled ||
      endpoint.channels?.length ||
      endpoint.filterTypes?.length
    )
      throw conflict()
    // Never forward a pre-existing authorization header to a different host.
    const headers = await client.endpoint.getHeaders(id, endpoint.id)
    if (headers.sensitive.length || Object.keys(headers.headers).length) throw conflict()
    try {
      parseCallbackUrl(endpoint.url)
    } catch {
      throw conflict()
    }
    return endpoint
  }

  private async describe(row: OrganizationWebhook): Promise<WebhookCallbackDto> {
    return {
      url: await this.encryption.decrypt(row.url),
      status: row.syncStatus,
      revision: row.revision,
      updatedAt: row.updatedAt,
      lastErrorCode: row.lastErrorCode ?? undefined,
      appliedUrl:
        row.appliedUrl && row.syncStatus !== 'active' ? await this.encryption.decrypt(row.appliedUrl) : undefined,
    }
  }

  async get({ id }: Organization): Promise<WebhookCallbackDto> {
    this.webhooks.getCallbackClient()
    const local = await this.rows.findOneBy({ organizationId: id })
    // The worker may already hold the lease while the Dashboard polls a pending edit.
    if (local?.syncStatus === 'pending' || local?.syncStatus === 'failed') return this.describe(local)
    return this.exclusive(id, async (signal) => {
      const current = await this.rows.findOneBy({ organizationId: id })
      if (current?.syncStatus === 'pending' || current?.syncStatus === 'failed') return this.describe(current)
      const remote = await this.inspect(id, current?.svixEndpointId).catch((error) => {
        if (error instanceof ConflictException) return 'conflict' as const
        throw unavailable()
      })
      if (remote === 'conflict') return { status: 'conflict', url: null }
      if (current) {
        const saved = await this.describe(current)
        if (current.syncStatus === 'active' && remote?.url === saved.url) return saved
        // Earlier portal credentials can still change an endpoint. Let the owner
        // confirm a repair before restoring a destination or creating a new key.
        return { ...saved, status: 'failed', lastErrorCode: 'webhook_changed', appliedUrl: remote?.url }
      }
      if (!remote) return { status: 'unconfigured', url: null }
      const url = await this.encryption.encrypt(remote.url)
      signal.throwIfAborted()
      const row = this.rows.create({
        organizationId: id,
        url,
        appliedUrl: url,
        svixEndpointId: remote.id,
        syncStatus: 'active',
        revision: 1,
      })
      await this.rows.insert(row)
      return this.describe(row)
    })
  }

  async save(org: Organization, input: string): Promise<WebhookCallbackDto> {
    this.webhooks.getCallbackClient()
    const url = await validateCallbackUrl(input)
    return this.exclusive(org.id, async (signal) => {
      const organizationId = org.id
      const current = await this.rows.findOneBy({ organizationId })
      const row = this.rows.create({
        ...current,
        organizationId,
        url: await this.encryption.encrypt(url),
        revision: (current?.revision ?? 0) + 1,
        syncStatus: 'pending',
        retries: 0,
        nextRetryAt: new Date(),
        lastErrorCode: null,
      })
      signal.throwIfAborted()
      // Commit intent before calling the provider. A process exit leaves work for the retry scan.
      if (current) {
        await this.update(row, current.revision)
      } else {
        await this.rows.insert(row)
      }
      return this.sync(org, row, signal)
    })
  }

  private async update(row: OrganizationWebhook, expectedRevision = row.revision) {
    row.updatedAt = new Date()
    const result = await this.rows.update(
      { organizationId: row.organizationId, revision: expectedRevision },
      {
        url: row.url,
        appliedUrl: row.appliedUrl,
        svixEndpointId: row.svixEndpointId,
        syncStatus: row.syncStatus,
        revision: row.revision,
        retries: row.retries,
        lastErrorCode: row.lastErrorCode,
        nextRetryAt: row.nextRetryAt,
        updatedAt: row.updatedAt,
      },
    )
    if (!result.affected) throw new ConflictException('Webhook configuration changed.')
  }

  private async sync(org: Organization, row: OrganizationWebhook, signal: AbortSignal) {
    const client = this.webhooks.getCallbackClient()
    const url = await this.encryption.decrypt(row.url)
    row.lastErrorCode = null
    try {
      await this.webhooks.getOrCreateApplication(org, client)
      const current = await this.inspect(org.id, row.svixEndpointId)
      signal.throwIfAborted()
      let endpoint = current
      if (!current) {
        if (row.svixEndpointId) {
          // A lost response must be recoverable even if a previous endpoint was removed externally.
          row.svixEndpointId = null
          row.appliedUrl = null
          await this.update(row)
          signal.throwIfAborted()
        }
        endpoint = await client.endpoint.create(
          org.id,
          { uid: endpointUid, url, description: 'BoxLite Webhook' },
          { idempotencyKey: `boxlite-${org.id}-${row.createdAt.getTime()}-${row.revision}` },
        )
      } else if (current.url !== url) {
        endpoint = await client.endpoint.patch(org.id, current.id, { url })
      }
      if (!endpoint || endpoint.url !== url || endpoint.disabled) throw conflict()
      row.svixEndpointId = endpoint.id
      row.appliedUrl = row.url
      row.syncStatus = 'active'
      row.nextRetryAt = null
    } catch (error) {
      row.nextRetryAt = null
      if (error instanceof ConflictException) {
        row.syncStatus = 'conflict'
        row.lastErrorCode = 'webhook_conflict'
      } else if (error instanceof ApiException && [400, 422].includes(error.code)) {
        row.syncStatus = 'failed'
        row.lastErrorCode = 'webhook_rejected'
      } else {
        row.retries++
        row.lastErrorCode = 'webhook_sync_failed'
        row.syncStatus = row.retries >= 8 ? 'failed' : 'pending'
        if (row.syncStatus === 'pending')
          row.nextRetryAt = new Date(Date.now() + Math.min(15 * 2 ** row.retries, 900) * 1000)
      }
    }
    signal.throwIfAborted()
    await this.update(row)
    return this.describe(row)
  }

  @Interval(30_000)
  async retryPending() {
    if (!this.webhooks.isEnabled()) return
    const pending = await this.rows.find({
      where: { nextRetryAt: LessThanOrEqual(new Date()) },
      select: { organizationId: true },
      order: { nextRetryAt: 'ASC' },
      take: 10,
    })
    for (const { organizationId } of pending) {
      try {
        await this.exclusive(organizationId, async (signal) => {
          const row = await this.rows.findOneBy({ organizationId, nextRetryAt: LessThanOrEqual(new Date()) })
          if (!row) return
          const org = await this.organizations.findOne(organizationId, true)
          if (org) await this.sync(org, row, signal)
        })
      } catch (error) {
        if (!(error instanceof ConflictException))
          this.logger.warn(`Webhook retry failed for organization ${organizationId}`)
      }
    }
  }

  async remove({ id }: Organization) {
    await this.exclusive(id, async (signal) => {
      const row = await this.rows.findOneBy({ organizationId: id })
      if (!row) return
      if (row.syncStatus === 'pending')
        throw new ConflictException('Wait for synchronization before removing the callback.')
      try {
        const endpoint = await this.inspect(id, row.svixEndpointId)
        if (endpoint) {
          if (!row.svixEndpointId && endpoint.uid !== endpointUid) throw conflict()
          signal.throwIfAborted()
          await this.webhooks.getCallbackClient().endpoint.delete(id, endpoint.id)
        }
      } catch (error) {
        if (error instanceof ConflictException) throw error
        throw unavailable()
      }
      signal.throwIfAborted()
      await this.rows.delete({ organizationId: id, revision: row.revision })
    })
  }

  private async active(id: string) {
    const row = await this.rows.findOneBy({ organizationId: id })
    if (row?.syncStatus !== 'active' || !row.svixEndpointId)
      throw new ConflictException('Save the callback before testing it.')
    const remote = await this.inspect(id, row.svixEndpointId).catch((error) => {
      if (error instanceof ConflictException) throw error
      throw unavailable()
    })
    if (!remote || remote.url !== (await this.encryption.decrypt(row.url))) throw conflict()
    return { endpoint: remote, row }
  }

  async messages(organizationId: string): Promise<WebhookMessage[]> {
    const client = this.webhooks.getCallbackClient()
    const row = await this.rows.findOneBy({ organizationId })
    if (row?.syncStatus !== 'active' || !row.svixEndpointId) return []

    const { data } = await client.messageAttempt
      .listAttemptedMessages(organizationId, row.svixEndpointId, {
        limit: historyLimit,
        withContent: true,
        expandedStatuses: true,
      })
      .catch(() => {
        throw unavailable()
      })
    return data.slice(0, historyLimit).map(({ id, eventType, timestamp, status, payload }) => ({
      id,
      eventType,
      timestamp: timestamp.toISOString(),
      status: deliveryStatus[status] ?? 'unknown',
      ...resourceFields(eventType, payload),
    }))
  }

  async secret({ id }: Organization) {
    return this.exclusive(id, async () => {
      const { endpoint } = await this.active(id)
      const secret = await this.webhooks
        .getCallbackClient()
        .endpoint.getSecret(id, endpoint.id)
        .catch(() => {
          throw unavailable()
        })
      return { key: secret.key }
    })
  }

  async test({ id }: Organization): Promise<WebhookCallbackTestDto> {
    return this.exclusive(id, async (signal) => {
      const { endpoint, row } = await this.active(id)
      if (!(await this.redis.set('webhook:test-limit:' + id, '1', 'EX', 10, 'NX'))) {
        throw new HttpException('Wait 10 seconds before testing again.', 429)
      }
      const testId = randomUUID()
      signal.throwIfAborted()
      const sentAt = Date.now()
      const message = await this.webhooks
        .getCallbackClient()
        .endpoint.sendExample(id, endpoint.id, { eventType: 'svix.ping' }, { idempotencyKey: testId })
        .catch((error: unknown) => {
          this.logger.warn(
            `Svix test send failed for webhook test ${testId} (${error instanceof ApiException ? `HTTP ${error.code}` : error instanceof Error ? error.name : 'unknown'}) after ${Date.now() - sentAt}ms`,
          )
          throw unavailable()
        })
      // Older replicas still read the message ID directly during rolling deploys.
      const key = this.testKey(row, testId)
      const saved = await this.redis
        .multi()
        .set(key, message.id, 'EX', testRetentionSeconds)
        .set(`${key}:sentAt`, sentAt, 'EX', testRetentionSeconds)
        .exec()
      if (!saved || saved.some(([error]) => error)) throw unavailable()
      return { testId, status: 'pending' }
    })
  }

  private testKey(row: OrganizationWebhook, testId: string) {
    return `webhook:test:${row.organizationId}:${row.svixEndpointId}:${row.revision}:${testId}`
  }

  async result(id: string, testId: string): Promise<WebhookCallbackTestDto> {
    const client = this.webhooks.getCallbackClient()
    const row = await this.rows.findOneBy({ organizationId: id })
    if (!row?.svixEndpointId || row.syncStatus !== 'active') throw new NotFoundException()
    const key = this.testKey(row, testId)
    const [messageId, timestamp] = await this.redis.mget(key, `${key}:sentAt`)
    if (!messageId) throw new NotFoundException()
    const sentAt = Number(timestamp)
    const startedAt = Date.now()
    const { data } = await client.messageAttempt
      .listByMsg(id, messageId, { endpointId: row.svixEndpointId, withContent: false, expandedStatuses: true })
      .catch((error: unknown) => {
        const reason =
          error instanceof ApiException ? `HTTP ${error.code}` : error instanceof Error ? error.name : 'unknown'
        const elapsed = Date.now() - startedAt
        if (error instanceof ApiException && error.code === 404) {
          if (timestamp && sentAt + testVisibilityGraceMs > startedAt) {
            this.logger.log(
              `Svix message lookup for webhook test ${testId} returned ${reason} after ${elapsed}ms, still pending`,
            )
            return { data: [] }
          }
          this.logger.warn(
            `Svix message lookup for webhook test ${testId} returned ${reason} after ${elapsed}ms` +
              (timestamp ? `, sent ${startedAt - sentAt}ms ago` : ''),
          )
          throw new NotFoundException('Svix has no record of this webhook test.')
        }
        this.logger.warn(`Svix message lookup failed for webhook test ${testId} (${reason}) after ${elapsed}ms`)
        throw unavailable()
      })
    const attempt = data.find((a) => a.endpointId === row.svixEndpointId && a.msgId === messageId)
    if (!attempt || attempt.status === MessageStatus.Pending || attempt.status === MessageStatus.Sending)
      return { testId, status: 'pending' }
    if (attempt.url !== (await this.encryption.decrypt(row.url))) throw new NotFoundException()
    return {
      testId,
      status: attempt.status === MessageStatus.Success ? 'success' : 'failed',
      httpStatus: attempt.responseStatusCode || undefined,
      durationMs: attempt.responseDurationMs,
    }
  }
}
