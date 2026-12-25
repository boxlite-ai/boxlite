/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { InjectRedis } from '@nestjs-modules/ioredis'
import { Injectable, Logger } from '@nestjs/common'
import { Redis } from 'ioredis'
import { DataSource } from 'typeorm'
import {
  BOX_LOOKUP_CACHE_TTL_MS,
  SNAPSHOT_WATERMARK_TTL_MS,
  boxLookupCacheKeyByAuthToken,
  boxLookupCacheKeyById,
  boxLookupCacheKeyByName,
  boxOrgIdCacheKeyById,
  boxOrgIdCacheKeyByName,
} from '../utils/box-lookup-cache.util'
import { Box } from '../entities/box.entity'
import { BoxState } from '../enums/box-state.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxCreationAdmission } from '../enums/box-creation-admission.enum'

// The TypeORM query-result cache client prefixes every cache id with this key
// prefix (the datasource cache options in app.module.ts); an invalidation must
// DEL exactly the keys the cache wrote.
const TYPEORM_CACHE_KEY_PREFIX = 'typeorm:'

// The write paths here run after a committed write on the request path (admission
// commits, checkpoint transitions, migration routing), and a connected-but-silent
// Redis never rejects a pipeline. A local deadline turns that silent wait into a
// logged miss so every caller stays bounded; a DEL that missed the deadline
// expires with the cache TTL.
const REDIS_DEADLINE_MS = 1000

class RedisDeadlineExceeded extends Error {}

export type ExecAdmissionSnapshot = Pick<
  Box,
  | 'id'
  | 'organizationId'
  | 'name'
  | 'runnerId'
  | 'state'
  | 'desiredState'
  | 'pending'
  | 'autoResume'
  | 'autoStop'
  | 'creationAdmission'
  | 'ownerId'
> & { updatedAt: number }

type InvalidateBoxLookupCacheArgs =
  | {
      id: string
      organizationId: string
      name: string
      authToken?: string
      previousOrganizationId?: string | null
      previousName?: string | null
      // When the caller holds the committed exec projection, these fields ride
      // along and the invalidation also writes the optimistic exec-admission
      // snapshot; callers that only hold an identity pass without them and the
      // write-through is skipped.
      runnerId?: string
      state?: BoxState
      desiredState?: BoxDesiredState
      pending?: boolean
      autoResume?: boolean
      autoStop?: number
      // Commercial admission as of the caller's committed write. Snapshots
      // without it (legacy writers mid-rollout) keep reading as admitted via
      // the box-admission.util.ts convention; an explicit pending/rejected
      // value is rejected on read.
      creationAdmission?: BoxCreationAdmission
      // A snapshot without it never serves exec, because the Box could be private.
      ownerId?: string | null
      updatedAt?: Date
    }
  | {
      authToken: string
    }

// Optimistic create→exec cache. Committed writes replace the projection and
// carry the strictly-increasing DB-side `updatedAt` (see
// box-monotonic-updated-at.ts), so a strictly older projection is an
// out-of-order write-through in every direction — including a not-ready one,
// which must not lower the stored watermark and reopen the door for a stale
// ready write. Equal timestamps (clock artifacts from rows written before the
// monotonic stamp) conservatively keep the non-ready projection.
//
// The ordering fence outlives the projection: KEYS[2] holds the last accepted
// timestamp for an hour, while the projection (KEYS[1]) expires after the
// admission TTL. When the projection is gone (TTL expiry or fail-closed DEL),
// the watermark still rejects delayed stale write-throughs; while it exists,
// its stamp always equals the stored projection's (both keys are written in
// the same atomic script), so the cheap path compares against the projection
// directly and never reads KEYS[2].
const WRITE_EXEC_SNAPSHOT = `
local incoming = cjson.decode(ARGV[1])
local current = redis.call('GET', KEYS[1])
local fence = nil
if current then
  local ok, existing = pcall(cjson.decode, current)
  if ok and type(existing.updatedAt) == 'number' then
    if existing.updatedAt > incoming.updatedAt then return 0 end
    if existing.updatedAt == incoming.updatedAt then
      local existingReady = existing.state == 'started' and existing.desiredState == 'started' and existing.pending == false
      local incomingReady = incoming.state == 'started' and incoming.desiredState == 'started' and incoming.pending == false
      if not existingReady and incomingReady then return 0 end
    end
  else
    -- Unparseable snapshot: fall back to the watermark as the fence.
    fence = tonumber(redis.call('GET', KEYS[2]))
  end
else
  -- Projection expired or fail-closed-deleted: the watermark outlives it.
  fence = tonumber(redis.call('GET', KEYS[2]))
end
if fence and fence > incoming.updatedAt then return 0 end
redis.call('SET', KEYS[1], ARGV[1], 'PX', ARGV[2])
redis.call('SET', KEYS[2], tostring(incoming.updatedAt), 'PX', ARGV[3])
return 1
`

@Injectable()
export class BoxLookupCacheInvalidationService {
  private readonly logger = new Logger(BoxLookupCacheInvalidationService.name)
  // Flipped off permanently on the first CROSSSLOT rejection: from then on this
  // instance issues one DEL per key without trying the multi-key form again.
  private multiKeyDelSupported = true

  constructor(
    private readonly dataSource: DataSource,
    @InjectRedis() private readonly redis: Redis,
  ) {}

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
        // Snapshots written before the admission field existed read as admitted
        // (the box-admission.util.ts legacy-undefined convention); a snapshot
        // stamped pending/rejected by its own committed write never serves exec.
        (snapshot.creationAdmission !== undefined && snapshot.creationAdmission !== BoxCreationAdmission.ADMITTED) ||
        (snapshot.ownerId !== null && typeof snapshot.ownerId !== 'string') ||
        !Number.isFinite(snapshot.updatedAt)
      ) {
        return null
      }
      return snapshot
    } catch {
      return null
    }
  }

  invalidateAuthToken(authToken: string): void {
    const tokenKey = boxLookupCacheKeyByAuthToken({ authToken })
    void this.remove(
      [tokenKey],
      'Invalidated box lookup cache for an auth token',
      'Failed to invalidate box lookup cache for an auth token',
      [`${TYPEORM_CACHE_KEY_PREFIX}${tokenKey}`],
    )
  }

  /** Awaitable invalidation for paths where a stale entry defeats a caller's
   * next lookup (admission commits, ownership changes). */
  async invalidateAndWait(args: InvalidateBoxLookupCacheArgs): Promise<void> {
    if (!this.dataSource.queryResultCache) return

    // Token-only invalidation has no box id to log, and the token itself never
    // belongs in a log line.
    if (!('id' in args)) {
      const tokenKey = boxLookupCacheKeyByAuthToken({ authToken: args.authToken })
      await this.remove(
        [tokenKey],
        'Invalidated box lookup cache for an auth token',
        'Failed to invalidate box lookup cache for an auth token',
        [`${TYPEORM_CACHE_KEY_PREFIX}${tokenKey}`],
      )
      return
    }

    const cacheIds = this.boxCacheIds(args)
    // A full box (checkpoint transitions hand the entity over) always carries
    // its authToken, so the token key rides the same DEL as the lookup keys —
    // and it is declared secret so a failure line counts it without naming
    // the token.
    const tokenKey = args.authToken ? boxLookupCacheKeyByAuthToken({ authToken: args.authToken }) : undefined
    if (tokenKey) cacheIds.push(tokenKey)
    if (cacheIds.length === 0) return

    // Only a caller holding the committed projection can write the snapshot
    // through; identity-only invalidations carry no stamp to fence with.
    if (args.updatedAt !== undefined) {
      try {
        const snapshot: ExecAdmissionSnapshot = {
          id: args.id,
          organizationId: args.organizationId,
          name: args.name,
          runnerId: args.runnerId!,
          state: args.state!,
          desiredState: args.desiredState!,
          pending: args.pending!,
          autoResume: args.autoResume!,
          autoStop: args.autoStop!,
          creationAdmission: args.creationAdmission!,
          ownerId: args.ownerId,
          updatedAt: args.updatedAt.getTime(),
        }
        const pipeline = this.redis.pipeline()
        pipeline.eval(
          WRITE_EXEC_SNAPSHOT,
          2,
          `box:exec-snapshot:v1:${args.id}`,
          `box:exec-snapshot-wm:v1:${args.id}`,
          JSON.stringify(snapshot),
          BOX_LOOKUP_CACHE_TTL_MS,
          SNAPSHOT_WATERMARK_TTL_MS,
        )
        const results = await this.bounded(pipeline.exec(), 'Exec admission snapshot write')
        for (const [error] of results ?? []) {
          if (error) throw error
        }
      } catch (error) {
        // The watermark key is intentionally preserved here: it is the ordering
        // fence that outlives the projection, and deleting it would let a
        // delayed stale write-through pass unchecked.
        await this.bounded(
          this.redis.del(`box:exec-snapshot:v1:${args.id}`),
          'Fallback DEL of exec admission snapshot',
        ).catch((delError) =>
          this.logger.warn(
            `Fallback DEL of exec admission snapshot for ${args.id} failed: ${delError instanceof Error ? delError.message : String(delError)}`,
          ),
        )
        this.logger.warn(
          `Failed to write through exec admission snapshot for ${args.id}: ${error instanceof Error ? error.message : String(error)}`,
        )
      }
    }

    await this.remove(
      cacheIds,
      `Invalidated box lookup cache for ${args.id}`,
      `Failed to invalidate box lookup cache for ${args.id}`,
      tokenKey ? [`${TYPEORM_CACHE_KEY_PREFIX}${tokenKey}`] : [],
    )
  }

  invalidateOrgId(args: {
    id: string
    organizationId: string
    name: string
    previousOrganizationId?: string | null
    previousName?: string | null
  }): void {
    if (!this.dataSource.queryResultCache) return

    const cacheIds: string[] = []
    for (const organizationId of this.organizationIds(args)) {
      cacheIds.push(boxOrgIdCacheKeyById({ organizationId, id: args.id }))
      for (const boxName of this.names(args)) {
        cacheIds.push(boxOrgIdCacheKeyByName({ organizationId, boxName }))
      }
    }

    cacheIds.push(boxOrgIdCacheKeyById({ id: args.id }))
    for (const boxName of this.names(args)) cacheIds.push(boxOrgIdCacheKeyByName({ boxName }))
    void this.remove(
      cacheIds,
      `Invalidated box orgId cache for ${args.id}`,
      `Failed to invalidate box orgId cache for ${args.id}`,
    )
  }

  private boxCacheIds(args: {
    id: string
    organizationId: string
    name: string
    previousOrganizationId?: string | null
    previousName?: string | null
  }): string[] {
    const cacheIds: string[] = []
    for (const organizationId of [...this.organizationIds(args), undefined]) {
      for (const returnDestroyed of [false, true]) {
        cacheIds.push(boxLookupCacheKeyById({ organizationId, returnDestroyed, id: args.id }))
        for (const boxName of this.names(args)) {
          cacheIds.push(boxLookupCacheKeyByName({ organizationId, returnDestroyed, boxName }))
        }
      }
    }
    return cacheIds
  }

  private organizationIds(args: { organizationId: string; previousOrganizationId?: string | null }): string[] {
    return Array.from(
      new Set(
        [args.organizationId, args.previousOrganizationId].filter((id): id is string =>
          Boolean(id && id.trim().length > 0),
        ),
      ),
    )
  }

  private names(args: { name: string; previousName?: string | null }): string[] {
    return Array.from(new Set([args.name, args.previousName].filter((name): name is string => Boolean(name?.trim()))))
  }

  private async remove(
    cacheIds: string[],
    successMessage: string,
    failureMessage: string,
    secretKeys: string[] = [],
  ): Promise<void> {
    // A multi-key DEL names N keys in one command, so the server executes one
    // command instead of N — what a saturated Redis queue actually feels. Redis
    // Cluster rejects it with CROSSSLOT when the keys hash to different slots:
    // the first such failure latches this instance back onto one DEL per key for
    // the process lifetime. Other Redis errors permit an idempotent per-key
    // retry while time remains.
    const keys = cacheIds.map((cacheId) => `${TYPEORM_CACHE_KEY_PREFIX}${cacheId}`)
    // Both attempts share one deadline: against a connected-but-silent Redis
    // the multi-key DEL can burn the whole budget, and a fresh budget for the
    // per-key fallback would double the wait this caller pays.
    const deadline = Date.now() + REDIS_DEADLINE_MS
    let timedOut = false
    if (keys.length > 1 && this.multiKeyDelSupported) {
      try {
        const deleted = await this.bounded(this.redis.del(...keys), 'Box lookup cache invalidation DEL', deadline)
        if (typeof deleted === 'number') {
          this.logger.debug(successMessage)
          return
        }
      } catch (error) {
        timedOut = error instanceof RedisDeadlineExceeded
        if (error instanceof Error && /crossslot|split keyspace/i.test(error.message)) {
          this.multiKeyDelSupported = false
          this.logger.warn('multi-key DEL rejected by the server; latching per-key DEL for the process lifetime')
        }
      }
    }
    // The timer can win before the wall clock reaches the deadline. Calling exec() would send a second batch.
    if (timedOut || Date.now() >= deadline) {
      this.logger.warn(`${failureMessage}: Box lookup cache invalidation deadline expired before per-key DEL`)
      return
    }
    // One DEL per key through a pipeline: the fallback for the multi-key DEL
    // above (cluster slot rejection or command-level failures) and the
    // only path when the latch is off. A pipeline keeps the whole batch at one
    // round trip.
    const pipeline = this.redis.pipeline()
    for (const key of keys) {
      pipeline.del(key)
    }
    // exec() resolves with one [error, result] tuple per command, so a
    // command-level failure — a replica's READONLY, a NOPERM — rides the
    // tuples while the promise itself succeeds, and would otherwise log as a
    // success.
    return this.bounded(pipeline.exec(), 'Box lookup cache invalidation pipeline', deadline)
      .then((results) => {
        const failedKeys: string[] = []
        keys.forEach((key, index) => {
          const [error] = results?.[index] ?? [null]
          if (error) failedKeys.push(key)
        })
        if (failedKeys.length === 0) {
          this.logger.debug(successMessage)
          return
        }
        // The token itself never belongs in a log line: a key derived from an
        // auth token is counted among the failures, not named.
        const namedKeys = failedKeys.filter((key) => !secretKeys.includes(key))
        const failedList = namedKeys.length > 0 ? ` (${namedKeys.join(', ')})` : ''
        this.logger.warn(`${failureMessage}: ${failedKeys.length} of ${keys.length} del commands failed${failedList}`)
      })
      .catch((error) =>
        this.logger.warn(`${failureMessage}: ${error instanceof Error ? error.message : String(error)}`),
      )
  }

  /** Race a Redis command against a local deadline. The deadline rejects the
   * wait, not the command — a timed-out DEL may still have committed
   * server-side, and a rejection that lands after the deadline won must not
   * surface as an unhandled rejection. Callers that retry through a fallback
   * pass one `deadlineAt` for every attempt, so a slow first attempt cannot
   * extend the caller's total wait. */
  private bounded<T>(
    operation: Promise<T>,
    description: string,
    deadlineAt = Date.now() + REDIS_DEADLINE_MS,
  ): Promise<T> {
    let timer: ReturnType<typeof setTimeout> | undefined
    const deadline = new Promise<never>((_, reject) => {
      timer = setTimeout(
        () => reject(new RedisDeadlineExceeded(`${description} timed out`)),
        Math.max(deadlineAt - Date.now(), 0),
      )
    })
    operation.catch(() => undefined)
    return Promise.race([operation, deadline]).finally(() => clearTimeout(timer))
  }
}
