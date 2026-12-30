/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ConflictException, ForbiddenException, Injectable, Logger, NotFoundException } from '@nestjs/common'
import { ActorKind } from '../common/context/actor-kind.enum'
import { checkProxyAuthority, ProxyActor } from '../organization/proxy-authority'
import { isProxyPermission } from '../organization/dto/proxy-permissions.dto'
import { InjectRepository } from '@nestjs/typeorm'
import { EntityManager, Repository, ArrayOverlap, FindOptionsWhere } from 'typeorm'
import { ApiKey } from './api-key.entity'
import { OrganizationResourcePermission } from '../organization/enums/organization-resource-permission.enum'
import { RedisLockProvider } from '../box/common/redis-lock.provider'
import { OnAsyncEvent } from '../common/decorators/on-async-event.decorator'
import { OrganizationEvents } from '../organization/constants/organization-events.constant'
import { OrganizationResourcePermissionsUnassignedEvent } from '../organization/events/organization-resource-permissions-unassigned.event'
import { OrganizationUserRemovedEvent } from '../organization/events/organization-user-removed.event'
import { TransactionalEvent } from '../common/events/transactional.event'
import { InjectRedis } from '@nestjs-modules/ioredis'
import Redis from 'ioredis'
import {
  apiKeyRevokedCacheKey,
  apiKeyValidationCacheKey,
  apiKeyValidationCacheKeyLegacy,
  extractKeyDisplayPrefix,
  generateApiKeyHash,
  generateApiKeyValue,
} from '../common/utils/api-key'

// Matches the org-block tombstone window: long enough to cover any validation
// entry TTL, short enough that a recreated key starts clean.
const API_KEY_REVOKED_TTL_MS = 7 * 24 * 60 * 60 * 1000
import { TypedConfigService } from '../config/typed-config.service'
import { randomUUID } from 'crypto'
import { setTimeout } from 'timers/promises'
import { Context } from '../common/context/context'
import { mutationFailureType, recordOutcomes } from '../common/utils/business-event.util'
import { TtlLruCache } from '../common/utils/ttl-lru-cache.util'
import { Singleflight } from '../common/utils/singleflight.util'

@Injectable()
export class ApiKeyService {
  private readonly logger = new Logger(ApiKeyService.name)
  private readonly lastUsedThrottle = new TtlLruCache<string, true>(10_000, 10_000)
  private readonly lastUsedSingleflight = new Singleflight()

  constructor(
    @InjectRepository(ApiKey)
    private apiKeyRepository: Repository<ApiKey>,
    private readonly redisLockProvider: RedisLockProvider,
    @InjectRedis() private readonly redis: Redis,
    private readonly configService: TypedConfigService,
  ) {}

  private getApiKeyPrefix(value: string): string {
    return extractKeyDisplayPrefix(value)
  }

  private getApiKeySuffix(value: string): string {
    return value.slice(-3)
  }

  async createApiKey(
    organizationId: string,
    userId: string,
    name: string,
    permissions: OrganizationResourcePermission[],
    ctx: Context,
    expiresAt?: Date,
    apiKeyValue?: string,
    parent?: ProxyActor['apiKey'],
  ): Promise<{ apiKey: ApiKey; value: string }> {
    return recordOutcomes(
      { name: 'api_key.create', organizationId, correlationId: randomUUID(), ctx },
      () => {
        const adminSession =
          ctx.actorKind === ActorKind.ADMIN && ctx.actor?.authMethod === 'jwt' && ctx.actor.userId === userId && !parent
        const delegated =
          permissions.some(isProxyPermission) ||
          (!adminSession && permissions.includes(OrganizationResourcePermission.WRITE_BOXES))
        if (!delegated || ctx.actorKind === ActorKind.PLATFORM)
          return this.persistApiKey(organizationId, userId, name, permissions, expiresAt, apiKeyValue)
        if (ctx.actor?.userId !== userId || (ctx.actor.authMethod === 'api_key') !== Boolean(parent))
          throw new ForbiddenException('Verified issuer required')
        return this.apiKeyRepository.manager.transaction(async (tx) => {
          const issuer = { organizationId, userId, apiKey: parent }
          return this.persistApiKey(organizationId, userId, name, permissions, expiresAt, apiKeyValue, { tx, issuer })
        })
      },
      mutationFailureType,
    )
  }

  private async persistApiKey(
    organizationId: string,
    userId: string,
    name: string,
    permissions: OrganizationResourcePermission[],
    expiresAt?: Date,
    apiKeyValue?: string,
    authorization?: { tx: EntityManager; issuer: ProxyActor },
  ): Promise<{ apiKey: ApiKey; value: string }> {
    const keys = authorization?.tx.getRepository(ApiKey) ?? this.apiKeyRepository
    const existingKey = await keys.findOne({ where: { organizationId, userId, name } })
    if (existingKey) {
      throw new ConflictException('API key with this name already exists')
    }

    // User dashboard keys: env-split class from the deployment mode; the
    // brand prefix is operator-overridable via API_KEY_PREFIX (default `blk`).
    const value =
      apiKeyValue ||
      generateApiKeyValue(
        this.configService.getOrThrow('apiKey.prefix'),
        this.configService.get('production') ? 'live' : 'test',
      )

    const fields = {
      organizationId,
      userId,
      name,
      keyHash: generateApiKeyHash(value),
      keyPrefix: this.getApiKeyPrefix(value),
      keySuffix: this.getApiKeySuffix(value),
      permissions,
      createdAt: new Date(),
      expiresAt,
    }

    if (!authorization) return { apiKey: await keys.save(fields), value }
    const apiKey = keys.create(fields)
    await checkProxyAuthority(authorization.tx, authorization.issuer, permissions, 'issue', expiresAt)
    await keys.insert(apiKey)
    return { apiKey, value }
  }

  async ensureApiKeyValue(
    organizationId: string,
    userId: string,
    name: string,
    permissions: OrganizationResourcePermission[],
    value: string,
    ctx: Context,
    expiresAt?: Date,
  ): Promise<{ apiKey: ApiKey; value: string }> {
    const keyHash = generateApiKeyHash(value)
    const existingKey = await this.apiKeyRepository.findOne({ where: { organizationId, userId, name } })

    if (existingKey) {
      if (existingKey.keyHash === keyHash) {
        await this.clearRevocationTombstone(keyHash)
        return { apiKey: existingKey, value }
      }

      await this.deleteWithEntityManager(this.apiKeyRepository.manager, existingKey)
    }

    const created = await this.createApiKey(organizationId, userId, name, permissions, ctx, expiresAt, value)
    await this.clearRevocationTombstone(keyHash)
    return created
  }

  // A persisted row proves this value is live again, so the tombstone an
  // earlier delete of the same value left behind must go: the fill guard would
  // otherwise reject every validation fill for the remaining TTL and the key
  // would 401 until the tombstone expires. Startup-only, so a failure just
  // warns; the next request refills from PostgreSQL and the entry is dropped
  // there. The del is raced against a startup deadline: a connected-but-silent
  // Redis must not hold bootstrap hostage — an unresolved cleanup leaves the
  // tombstone in place (the recreated key stays rejected until it is cleared)
  // and the warn keeps that diagnosable.
  private async clearRevocationTombstone(keyHash: string): Promise<void> {
    const tombstoneKey = apiKeyRevokedCacheKey(keyHash)
    try {
      await Promise.race([
        this.redis.del(tombstoneKey),
        setTimeout(5_000).then(() => {
          throw new Error('revocation-tombstone cleanup deadline exceeded')
        }),
      ])
    } catch (error) {
      this.logger.warn(`Could not clear the revocation tombstone ${tombstoneKey}: ${error}`)
    }
  }

  async getApiKeys(organizationId: string, userId?: string): Promise<ApiKey[]> {
    const apiKeys = await this.apiKeyRepository.find({
      where: { organizationId, userId },
      order: {
        lastUsedAt: {
          direction: 'DESC',
          nulls: 'LAST',
        },
        createdAt: 'DESC',
      },
    })

    return apiKeys
  }

  async getApiKeyByName(organizationId: string, userId: string, name: string): Promise<ApiKey> {
    const apiKey = await this.apiKeyRepository.findOne({
      where: {
        organizationId,
        userId,
        name,
      },
    })

    if (!apiKey) {
      throw new NotFoundException('API key not found')
    }

    return apiKey
  }

  async getApiKeyByValue(value: string): Promise<ApiKey> {
    return this.getApiKeyByHash(generateApiKeyHash(value))
  }

  async getApiKeyByHash(keyHash: string): Promise<ApiKey> {
    const apiKey = await this.apiKeyRepository.findOne({
      where: {
        keyHash,
      },
    })

    if (!apiKey) {
      throw new NotFoundException('API key not found')
    }

    return apiKey
  }

  async deleteApiKey(organizationId: string, userId: string, name: string): Promise<void> {
    const apiKey = await this.apiKeyRepository.findOne({ where: { organizationId, userId, name } })

    if (!apiKey) {
      throw new NotFoundException('API key not found')
    }

    await this.deleteWithEntityManager(this.apiKeyRepository.manager, apiKey)
  }

  async updateLastUsedAt(organizationId: string, userId: string, name: string, lastUsedAt: Date): Promise<void> {
    const cooldownKey = `api-key-last-used-update-${organizationId}-${userId}-${name}`
    if (this.lastUsedThrottle.get(cooldownKey)) return

    // The auth strategy awaits this on every request, so the write runs
    // detached: a stalled api_key row write must not stall every overlapping
    // request for the key. The catch lives inside the shared loader —
    // overlapping callers all hold the same pending promise, and an outer
    // .catch would chain one reaction, and one warn, per caller onto a single
    // failure. A failure is only logged; the throttle stays unset and the next
    // request retries it.
    void this.lastUsedSingleflight.run(cooldownKey, async () => {
      try {
        if (this.lastUsedThrottle.get(cooldownKey)) return

        const acquired = await this.redisLockProvider.lock(cooldownKey, 10)
        if (acquired) {
          await this.apiKeyRepository.update(
            {
              organizationId,
              userId,
              name,
            },
            { lastUsedAt },
          )
        }

        // lastUsedAt is approximate telemetry. Cache only a successful update or
        // an existing remote cooldown; failures remain retryable on the next request.
        this.lastUsedThrottle.set(cooldownKey, true)
      } catch (error) {
        this.logger.warn('Error updating API key last used timestamp:', error)
      }
    })
  }

  private async deleteWithEntityManager(entityManager: EntityManager, apiKey: ApiKey): Promise<void> {
    await entityManager.remove(apiKey)
    // Invalidate cache when API key is deleted
    await this.invalidateApiKeyCache(apiKey.keyHash)
  }

  // Tombstones first, then drops the validation entries: a request that read the
  // key from PostgreSQL just before a delete committed cannot refill the entry
  // afterwards, because its fill now meets the tombstone in the Lua guard and
  // is rejected instead of caching the revoked answer for the full TTL. Both
  // validation names go — the wrapped entry this release reads and the flat
  // twin replicas on the previous release read — so the revocation clears
  // both replica generations at once. The marker write is raced against a
  // short deadline (see below): a rejection retries like the delete, but a
  // silent stall must never postpone the eviction of a revoked key.
  private async invalidateApiKeyCache(keyHash: string): Promise<void> {
    const tombstoneKey = apiKeyRevokedCacheKey(keyHash)
    const cacheKey = apiKeyValidationCacheKey(keyHash)
    const legacyCacheKey = apiKeyValidationCacheKeyLegacy(keyHash)
    // The marker write is raced against a short deadline: a rejection retries
    // like the delete, but a silent stall (no reply, no rejection) would hang
    // this loop forever and postpone the eviction of a revoked key past every
    // retry — after one bounded attempt the marker is left unresolved and the
    // deletes proceed; a marker that lands late only accelerates a refill
    // block.
    for (let attempt = 0; attempt < 3; attempt++) {
      const write = this.redis.set(tombstoneKey, '1', 'PX', API_KEY_REVOKED_TTL_MS)
      let writeError: unknown
      const outcome = await Promise.race([
        write.then(
          () => 'settled' as const,
          (error: unknown) => {
            writeError = error
            return 'rejected' as const
          },
        ),
        setTimeout(2_000).then(() => 'stalled' as const),
      ])
      if (outcome === 'settled') break
      if (outcome === 'rejected') {
        if (attempt === 2) {
          this.logger.error(`Error tombstoning revoked API key ${tombstoneKey} (keyHash ${keyHash}):`, writeError)
        } else {
          await setTimeout(50 * 2 ** attempt)
        }
        continue
      }
      void write.catch(() => undefined)
      this.logger.warn(
        `Tombstone write stalled past 2s (keyHash ${keyHash}); proceeding with the deletes and leaving the marker unresolved`,
      )
      break
    }
    for (let attempt = 0; attempt < 3; attempt++) {
      try {
        await this.redis.del(cacheKey, legacyCacheKey)
        this.logger.debug(`Invalidated cache for API key: ${cacheKey}`)
        return
      } catch (error) {
        if (attempt === 2) {
          this.logger.error(`Error invalidating API key cache ${cacheKey} (keyHash ${keyHash}):`, error)
          return
        }
        await setTimeout(50 * 2 ** attempt)
      }
    }
  }

  @OnAsyncEvent({
    event: OrganizationEvents.PERMISSIONS_UNASSIGNED,
  })
  async handleOrganizationResourcePermissionsUnassignedEvent(
    payload: OrganizationResourcePermissionsUnassignedEvent,
  ): Promise<void> {
    await this.revokeWithinTransaction(payload, {
      organizationId: payload.organizationId,
      userId: payload.userId,
      permissions: ArrayOverlap(payload.unassignedPermissions),
    })
  }

  @OnAsyncEvent({
    event: OrganizationEvents.USER_REMOVED,
  })
  async handleOrganizationUserRemovedEvent(payload: OrganizationUserRemovedEvent): Promise<void> {
    await this.revokeWithinTransaction(payload, {
      organizationId: payload.organizationId,
      userId: payload.userId,
    })
  }

  // Deletes the keys in the event's transaction, and clears their cached validation
  // only once it commits.
  private async revokeWithinTransaction(event: TransactionalEvent, where: FindOptionsWhere<ApiKey>): Promise<void> {
    const apiKeysToRevoke = await event.entityManager.find(ApiKey, { where })

    await event.entityManager.remove(apiKeysToRevoke)
    event.afterCommit(async () => {
      await Promise.all(apiKeysToRevoke.map((apiKey) => this.invalidateApiKeyCache(apiKey.keyHash)))
    })
  }
}
