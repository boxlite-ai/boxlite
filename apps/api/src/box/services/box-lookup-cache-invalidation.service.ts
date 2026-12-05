/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Injectable, Logger } from '@nestjs/common'
import { DataSource } from 'typeorm'
import { InjectRedis } from '@nestjs-modules/ioredis'
import { Redis } from 'ioredis'
import { TtlLruCache } from '../../common/utils/ttl-lru-cache.util'
import { Singleflight } from '../../common/utils/singleflight.util'
import {
  boxLookupCacheKeyByAuthToken,
  BOX_LOOKUP_CACHE_TTL_MS,
  BOX_ORG_ID_CACHE_TTL_MS,
  boxLookupCacheKeyById,
  boxLookupCacheKeyByName,
  boxOrgIdCacheKeyById,
  boxOrgIdCacheKeyByName,
} from '../utils/box-lookup-cache.util'
import { Box } from '../entities/box.entity'
import { BoxState } from '../enums/box-state.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'

export type ExecAdmissionSnapshot = Pick<
  Box,
  'id' | 'organizationId' | 'name' | 'runnerId' | 'state' | 'desiredState' | 'pending' | 'autoResume' | 'autoStop'
> & { updatedAt: number }

type InvalidateBoxLookupCacheArgs =
  | (Omit<ExecAdmissionSnapshot, 'updatedAt'> & {
      updatedAt: Date
      previousOrganizationId?: string | null
      previousName?: string | null
    })
  | {
      authToken: string
    }

// Optimistic create→exec cache. Committed writes replace the projection;
// updatedAt prevents an older callback from overwriting newer state, and an
// equal timestamp conservatively favors the non-ready projection.
const WRITE_EXEC_SNAPSHOT = `
local incoming = cjson.decode(ARGV[1])
local current = redis.call('GET', KEYS[1])
if current then
  local ok, existing = pcall(cjson.decode, current)
  if ok and type(existing.updatedAt) == 'number' then
    if existing.updatedAt > incoming.updatedAt then return 0 end
    if existing.updatedAt == incoming.updatedAt then
      local existingReady = existing.state == 'started' and existing.desiredState == 'started' and existing.pending == false
      local incomingReady = incoming.state == 'started' and incoming.desiredState == 'started' and incoming.pending == false
      if not existingReady and incomingReady then return 0 end
    end
  end
end
redis.call('SET', KEYS[1], ARGV[1], 'PX', ARGV[2])
return 1
`

@Injectable()
export class BoxLookupCacheInvalidationService {
  private readonly logger = new Logger(BoxLookupCacheInvalidationService.name)
  private readonly organizationIdCache = new TtlLruCache<string, string>(10_000, BOX_ORG_ID_CACHE_TTL_MS)
  private readonly organizationIdSingleflight = new Singleflight()

  constructor(
    private readonly dataSource: DataSource,
    @InjectRedis() private readonly redis: Redis,
  ) {}

  async getOrganizationId(cacheKey: string, loader: () => Promise<string | null>): Promise<string | null> {
    const cached = this.getCachedOrganizationId(cacheKey)
    if (cached !== undefined) return cached

    return this.organizationIdSingleflight.run(cacheKey, async () => {
      const organizationId = await loader()
      if (organizationId) this.organizationIdCache.set(cacheKey, organizationId)
      return organizationId
    })
  }

  getCachedOrganizationId(cacheKey: string): string | undefined {
    return this.organizationIdCache.get(cacheKey)
  }

  async getStartedExecSnapshot(boxId: string, organizationId: string): Promise<ExecAdmissionSnapshot | null> {
    try {
      const cached = await this.redis.get(`box:exec-snapshot:v1:${boxId}`)
      if (!cached) return null
      const snapshot = JSON.parse(cached) as ExecAdmissionSnapshot
      if (
        snapshot.id !== boxId ||
        snapshot.organizationId !== organizationId ||
        typeof snapshot.name !== 'string' ||
        typeof snapshot.runnerId !== 'string' ||
        !snapshot.runnerId ||
        snapshot.state !== BoxState.STARTED ||
        snapshot.desiredState !== BoxDesiredState.STARTED ||
        snapshot.pending !== false ||
        typeof snapshot.autoResume !== 'boolean' ||
        typeof snapshot.autoStop !== 'number' ||
        !Number.isFinite(snapshot.updatedAt)
      ) {
        return null
      }
      return snapshot
    } catch {
      return null
    }
  }

  invalidate(args: InvalidateBoxLookupCacheArgs): Promise<void> {
    const cache = this.dataSource.queryResultCache
    if (!cache) return Promise.resolve()

    if ('authToken' in args) {
      return this.redis
        .del(`typeorm:${boxLookupCacheKeyByAuthToken({ authToken: args.authToken })}`)
        .then(() => this.logger.debug(`Invalidated box lookup cache for authToken ${args.authToken}`))
        .catch((error) =>
          this.logger.warn(
            `Failed to invalidate box lookup cache for authToken ${args.authToken}: ${error instanceof Error ? error.message : String(error)}`,
          ),
        )
    }

    const organizationIds = Array.from(
      new Set(
        [args.organizationId, args.previousOrganizationId].filter((id): id is string =>
          Boolean(id && id.trim().length > 0),
        ),
      ),
    )
    const names = Array.from(
      new Set([args.name, args.previousName].filter((n): n is string => Boolean(n && n.trim().length > 0))),
    )

    const cacheIds: string[] = []
    for (const organizationId of organizationIds) {
      for (const returnDestroyed of [false, true]) {
        cacheIds.push(
          boxLookupCacheKeyById({
            organizationId,
            returnDestroyed,
            id: args.id,
          }),
        )
        for (const boxName of names) {
          cacheIds.push(
            boxLookupCacheKeyByName({
              organizationId,
              returnDestroyed,
              boxName,
            }),
          )
        }
      }
    }

    if (cacheIds.length === 0) return Promise.resolve()

    const snapshot: ExecAdmissionSnapshot = {
      id: args.id,
      organizationId: args.organizationId,
      name: args.name,
      runnerId: args.runnerId,
      state: args.state,
      desiredState: args.desiredState,
      pending: args.pending,
      autoResume: args.autoResume,
      autoStop: args.autoStop,
      updatedAt: args.updatedAt.getTime(),
    }
    const pipeline = this.redis.pipeline()
    pipeline.del(...cacheIds.map((cacheId) => `typeorm:${cacheId}`))
    pipeline.eval(
      WRITE_EXEC_SNAPSHOT,
      1,
      `box:exec-snapshot:v1:${args.id}`,
      JSON.stringify(snapshot),
      BOX_LOOKUP_CACHE_TTL_MS,
    )
    return pipeline
      .exec()
      .then((results) => {
        for (const [error] of results ?? []) {
          if (error) throw error
        }
        this.logger.debug(`Invalidated box lookup cache for ${args.id}`)
      })
      .catch(async (error) => {
        await this.redis.del(`box:exec-snapshot:v1:${args.id}`).catch(() => undefined)
        this.logger.warn(
          `Failed to invalidate box lookup cache for ${args.id}: ${error instanceof Error ? error.message : String(error)}`,
        )
      })
  }

  invalidateOrgId(args: {
    id: string
    organizationId: string
    name: string
    previousOrganizationId?: string | null
    previousName?: string | null
  }): void {
    const organizationIds = Array.from(
      new Set(
        [args.organizationId, args.previousOrganizationId].filter((id): id is string =>
          Boolean(id && id.trim().length > 0),
        ),
      ),
    )
    const names = Array.from(
      new Set([args.name, args.previousName].filter((n): n is string => Boolean(n && n.trim().length > 0))),
    )

    const cacheIds: string[] = []
    for (const organizationId of organizationIds) {
      cacheIds.push(
        boxOrgIdCacheKeyById({
          organizationId,
          id: args.id,
        }),
      )
      for (const boxName of names) {
        cacheIds.push(
          boxOrgIdCacheKeyByName({
            organizationId,
            boxName,
          }),
        )
      }
    }

    // Also invalidate the "no org" variants (when organizationId was not provided to getOrganizationId)
    cacheIds.push(boxOrgIdCacheKeyById({ id: args.id }))
    for (const boxName of names) {
      cacheIds.push(boxOrgIdCacheKeyByName({ boxName }))
    }

    for (const cacheId of cacheIds) this.organizationIdCache.delete(cacheId)

    const cache = this.dataSource.queryResultCache
    if (!cache) return

    this.redis
      .del(...cacheIds.map((cacheId) => `typeorm:${cacheId}`))
      .then(() => this.logger.debug(`Invalidated box orgId cache for ${args.id}`))
      .catch((error) =>
        this.logger.warn(
          `Failed to invalidate box orgId cache for ${args.id}: ${error instanceof Error ? error.message : String(error)}`,
        ),
      )
  }
}
