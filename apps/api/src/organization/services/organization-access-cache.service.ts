/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Logger } from '@nestjs/common'
import Redis from 'ioredis'
import { setTimeout } from 'timers/promises'
import { Singleflight } from '../../common/utils/singleflight.util'
import { TtlLruCache } from '../../common/utils/ttl-lru-cache.util'
import { Organization } from '../entities/organization.entity'
import { OrganizationUser } from '../entities/organization-user.entity'

const ORGANIZATION_CACHE_TTL_SECONDS = 30 * 60
const ORGANIZATION_LOCAL_TTL_MS = 60_000
const MEMBERSHIP_CACHE_TTL_SECONDS = 10
const logger = new Logger('OrganizationAccessCache')

const SET_IF_GENERATION = `
local current = redis.call('GET', KEYS[1]) or '0'
if current ~= ARGV[1] then
  return 0
end
redis.call('SET', KEYS[2], ARGV[2], 'EX', ARGV[3])
return 1
`

// The generation counter must outlive any read that captured it, but not live
// forever for organizations and memberships that are gone; a fresh counter after
// expiry only costs one lost cache fill, never a stale write.
const GENERATION_TTL_SECONDS = 3600

const INVALIDATE = `
local generation = redis.call('INCR', KEYS[1])
redis.call('DEL', KEYS[2])
if generation == 1 then redis.call('EXPIRE', KEYS[1], ${GENERATION_TTL_SECONDS}) end
return generation
`

export type OrganizationMembershipReference = {
  organizationId: string
  userId: string
}

// Redis keys are exact while a client may spell an organization uuid in any form
// PostgreSQL accepts: 32 hex digits, case-insensitive, with an optional single hyphen
// after every group of four except the last, optionally wrapped in balanced braces.
// Whitespace, a `urn:uuid:` prefix and hyphens anywhere else are rejected by
// PostgreSQL (22P02), so they keep their own key and fail in the loader instead of
// being served from the canonical entry. Every reader and writer of
// `organization:<id>` goes through here.
const PG_UUID = /^(?:\{[0-9a-f]{4}(?:-?[0-9a-f]{4}){7}\}|[0-9a-f]{4}(?:-?[0-9a-f]{4}){7})$/

// Module-level so the invalidation helpers below can retire the writing
// instance's entry alongside the shared one. Local hits avoid Redis; shared
// invalidation is not broadcast, so another instance may serve an organization
// snapshot for up to 60 seconds. Exported for test isolation only.
export const organizationAccessLocalCache = new TtlLruCache<string, string>(1_000, ORGANIZATION_LOCAL_TTL_MS)
export function canonicalOrganizationId(organizationId: string): string {
  const spelled = organizationId.toLowerCase()
  if (!PG_UUID.test(spelled)) return spelled
  const hex = spelled.replace(/[{}-]/g, '')
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`
}

// A user id is an opaque, case-sensitive string from the identity provider, and
// `organization_user.userId` is a varchar column, so it stays verbatim: two ids
// that differ only in case are two users and must never share an entry.
export function organizationMembershipCacheKey(organizationId: string, userId: string): string {
  return `organization-user:${canonicalOrganizationId(organizationId)}:${userId}`
}

function generationKey(cacheKey: string): string {
  return `organization-access:generation:${cacheKey}`
}

// Invalidation is a write-side correction: a failed one leaves the stale entry
// serving until its TTL. The eval is retried with backoff like the deleted
// organization's key invalidation; when every awaited attempt fails, a bounded
// background repair keeps retrying so the shared entry does not have to wait
// out its TTL, and every failure is logged with the cache key, which carries
// the organization or membership identifier.
const INVALIDATION_ATTEMPTS = 3
const INVALIDATION_REPAIR_ATTEMPTS = 3
const INVALIDATION_REPAIR_BACKOFF_BASE_MS = 250

async function invalidate(redis: Redis, cacheKey: string): Promise<boolean> {
  for (let attempt = 0; attempt < INVALIDATION_ATTEMPTS; attempt++) {
    try {
      await redis.eval(INVALIDATE, 2, generationKey(cacheKey), cacheKey)
      return true
    } catch (error) {
      if (attempt === INVALIDATION_ATTEMPTS - 1) {
        logger.error(`Failed to invalidate organization access cache ${cacheKey}:`, error)
        return false
      }
      await setTimeout(50 * 2 ** attempt)
    }
  }
  return false
}

// Fire-and-forget follow-up for a failed organization invalidation: retry on
// increasing intervals until the DEL lands or the attempts run out, then clear
// the local entry the reads during the failure window may have refilled from
// the stale shared value. Membership keys have no local layer and expire on
// their own short TTL, so only the organization key is repaired.
async function repairInvalidation(redis: Redis, cacheKey: string): Promise<void> {
  for (let attempt = 0; attempt < INVALIDATION_REPAIR_ATTEMPTS; attempt++) {
    await setTimeout(INVALIDATION_REPAIR_BACKOFF_BASE_MS * 2 ** attempt)
    try {
      await redis.eval(INVALIDATE, 2, generationKey(cacheKey), cacheKey)
    } catch (error) {
      logger.error(`Background repair failed to invalidate organization access cache ${cacheKey}:`, error)
      continue
    }
    organizationAccessLocalCache.delete(cacheKey)
    return
  }
  logger.error(
    `Gave up repairing the organization access cache invalidation for ${cacheKey}; the stale shared entry serves until its TTL`,
  )
}

export async function invalidateOrganizationAccessCache(redis: Redis, organizationId: string): Promise<void> {
  const cacheKey = `organization:${canonicalOrganizationId(organizationId)}`
  // The local entry is cleared only once the shared one is actually gone:
  // deleting it before the eval would let a concurrent read refill it from
  // the stale shared value while the retries are still in flight.
  if (await invalidate(redis, cacheKey)) {
    organizationAccessLocalCache.delete(cacheKey)
    return
  }
  // The awaited retries failed for good; hand the correction to a bounded
  // background repair instead of leaving the stale shared entry serving until
  // its TTL. The repair catches its own per-attempt failures; this catch only
  // keeps a defect in the repair itself from surfacing as an unhandled
  // rejection.
  void repairInvalidation(redis, cacheKey).catch((error) =>
    logger.error(`Unexpected failure repairing the organization access cache invalidation for ${cacheKey}:`, error),
  )
}

export async function invalidateMembershipAccessCache(
  redis: Redis,
  organizationId: string,
  userId: string,
): Promise<void> {
  await invalidate(redis, organizationMembershipCacheKey(organizationId, userId))
}

export async function invalidateMembershipAccessCaches(
  redis: Redis,
  memberships: OrganizationMembershipReference[],
): Promise<void> {
  const unique = new Map(
    memberships.map((membership) => [`${membership.organizationId}:${membership.userId}`, membership]),
  )
  await Promise.all(
    [...unique.values()].map((membership) =>
      invalidateMembershipAccessCache(redis, membership.organizationId, membership.userId),
    ),
  )
}

export class OrganizationAccessCache {
  private readonly singleflight = new Singleflight()

  constructor(private readonly redis: Redis) {}

  async getOrganization(
    organizationId: string,
    loader: () => Promise<Organization | null>,
  ): Promise<Organization | null> {
    return this.read(
      'organization.lookup_sf_wait',
      `organization:${canonicalOrganizationId(organizationId)}`,
      ORGANIZATION_CACHE_TTL_SECONDS,
      loader,
      (raw) => {
        const organization = Object.assign(Object.create(Organization.prototype), JSON.parse(raw)) as Organization
        for (const field of ['createdAt', 'updatedAt', 'suspendedAt', 'suspendedUntil'] as const) {
          const value = organization[field]
          if (value != null) (organization as any)[field] = new Date(value)
        }
        return organization
      },
      organizationAccessLocalCache,
    )
  }

  async getOrganizationUser(
    organizationId: string,
    userId: string,
    loader: () => Promise<OrganizationUser | null>,
  ): Promise<OrganizationUser | null> {
    return this.read(
      'organization.member_lookup_sf_wait',
      organizationMembershipCacheKey(organizationId, userId),
      MEMBERSHIP_CACHE_TTL_SECONDS,
      loader,
      (raw) => JSON.parse(raw) as OrganizationUser,
    )
  }

  async invalidateOrganization(organizationId: string): Promise<void> {
    await invalidateOrganizationAccessCache(this.redis, organizationId)
  }

  private async read<T>(
    waitName: 'organization.lookup_sf_wait' | 'organization.member_lookup_sf_wait',
    cacheKey: string,
    ttlSeconds: number,
    loader: () => Promise<T | null>,
    parse: (raw: string) => T,
    localCache?: TtlLruCache<string, string>,
  ): Promise<T | null> {
    const local = localCache?.get(cacheKey)
    if (local !== undefined) {
      try {
        return parse(local)
      } catch {
        localCache?.delete(cacheKey)
      }
    }

    // Redis is an accelerator here: a read or write that fails falls back to the
    // loader or the loaded value instead of turning a transient cache error into
    // a denied request.
    const cached = await this.readEntry(cacheKey)
    if (cached !== null) {
      try {
        const parsed = parse(cached)
        localCache?.set(cacheKey, cached)
        return parsed
      } catch (error) {
        logger.warn(`Discarding unreadable cache entry ${cacheKey}: ${error}`)
      }
    }

    const generation = (await this.readGeneration(generationKey(cacheKey))) ?? '0'
    const result = await this.singleflight.run<{ raw: string | null; cacheable: boolean }>(
      `${cacheKey}:generation:${generation}`,
      async () => {
        const value = await loader()
        if (!value) return { raw: null, cacheable: false }
        const raw = JSON.stringify(value)
        const cacheable = await this.writeEntry(cacheKey, generation, raw, ttlSeconds)
        return { raw, cacheable }
      },
      waitName,
    )
    if (result.raw !== null && result.cacheable) localCache?.set(cacheKey, result.raw)
    return result.raw === null ? null : parse(result.raw)
  }

  private async readEntry(cacheKey: string): Promise<string | null> {
    try {
      return await this.redis.get(cacheKey)
    } catch (error) {
      logger.warn(`Could not read ${cacheKey} from Redis; loading from the database: ${error}`)
      return null
    }
  }

  private async readGeneration(key: string): Promise<string | null | undefined> {
    try {
      return await this.redis.get(key)
    } catch (error) {
      logger.warn(
        `Could not read generation ${key}; loading from the database, coalescing under generation 0: ${error}`,
      )
      return undefined
    }
  }

  private async writeEntry(cacheKey: string, generation: string, raw: string, ttlSeconds: number): Promise<boolean> {
    try {
      const stored = await this.redis.eval(
        SET_IF_GENERATION,
        2,
        generationKey(cacheKey),
        cacheKey,
        generation,
        raw,
        ttlSeconds,
      )
      return stored === 1
    } catch (error) {
      logger.warn(`Could not fill ${cacheKey} in Redis; serving the loaded value: ${error}`)
      return false
    }
  }
}
