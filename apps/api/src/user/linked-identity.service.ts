/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { analyticsConsentCacheKey } from '../analytics/services/analytics-consent.service'
import { Injectable, Logger } from '@nestjs/common'
import { InjectRedis } from '@nestjs-modules/ioredis'
import Redis from 'ioredis'
import { DataSource, EntityManager, In } from 'typeorm'
import {
  apiKeyOrganizationBlockedCacheKey,
  apiKeyRevokedCacheKey,
  apiKeyValidationCacheKey,
} from '../common/utils/api-key'
import { ApiKey } from '../api-key/api-key.entity'
import { OrganizationMemberRole } from '../organization/enums/organization-member-role.enum'
import { invalidateMembershipAccessCaches } from '../organization/services/organization-access-cache.service'
import { User } from './user.entity'

// A moved key's reseeded entry carries no owner, so reads resolve the user
// fresh and upgrade the entry to the wrapped format with the full TTL; the
// short lifetime bounds how long the bare entry serves on its own.
const MOVED_KEY_VALIDATION_TTL_MS = 60_000

// The write one EVAL runs when adopt reseeds a moved key's validation entry,
// replacing the separate delete-then-reseed pair. The delete and the reseed
// must not be two round trips: a fill landing between them re-enters, and the
// reseed that follows either clobbers a fresh wrapped entry the fill just
// upgraded to, or — for a stale fill still carrying the folded account's
// owner — lands on an entry the next request then trusts. One EVAL makes the
// drop and the reseed atomic, and the owner fence decides between the two
// fills: an entry still owned by the folded account (the pre-move cache, or a
// stale fill that resolved the key from PostgreSQL before the move committed)
// is replaced, while an entry owned by the new account is a fresh resolve and
// outranks the reseed — the bare entry would only cost it another owner
// lookup. Guarded by the same organization-blocked and revocation tombstones
// the fill guard checks, and a blocked or revoked key's entry is dropped
// rather than reseeded. KEYS: [validation, organization blocked, revoked];
// ARGV: [bare payload, ttl ms, folded account's user id]. Returns 1 when the
// bare entry landed, 0 when a tombstone dropped the entry instead, and 2 when
// the fence kept a fresh entry in place.
const RESEED_MOVED_KEY_VALIDATION = `
if redis.call('EXISTS', KEYS[2]) == 1 or redis.call('EXISTS', KEYS[3]) == 1 then
  redis.call('DEL', KEYS[1])
  return 0
end
local existing = redis.call('GET', KEYS[1])
if existing then
  local ok, parsed = pcall(cjson.decode, existing)
  if ok and type(parsed) == 'table' then
    local owner = type(parsed.user) == 'table' and parsed.user.userId or parsed.userId
    if owner ~= nil and owner ~= ARGV[3] then
      return 2
    end
  end
end
redis.call('SET', KEYS[1], ARGV[1], 'PX', ARGV[2])
return 1
`

interface Membership {
  organizationId: string
  role: OrganizationMemberRole
  isDefaultForUser: boolean
}

/**
 * Local bookkeeping for an identity Auth0 is about to fold into a primary
 * account, merging a person's logins into one. It runs before the tenant
 * link, so that a link which then fails leaves a state the next login can
 * simply repeat.
 *
 * BoxLite provisions a user, and a default organization, from the token
 * subject the first time it sees one. Once Auth0 links one account into
 * another, tokens stop carrying the folded account's subject, and every
 * organization that subject belonged to would stop appearing: the membership
 * rows still name the old id. This moves them to the primary account.
 *
 * Boxes, volumes and usage belong to organizations, not users, so none of them
 * move. The old user row stays: nothing reads it once its memberships and keys
 * are gone, and deleting it would buy nothing but a failure mode.
 */
@Injectable()
export class LinkedIdentityService {
  private readonly logger = new Logger(LinkedIdentityService.name)

  constructor(
    private readonly dataSource: DataSource,
    @InjectRedis() private readonly redis: Redis,
  ) {}

  /**
   * Hand everything `secondaryUserId` owns locally to `primaryUserId`.
   *
   * Safe to repeat: once the secondary owns nothing, a second call moves
   * nothing.
   */
  async adopt(primaryUserId: string, secondaryUserId: string): Promise<void> {
    if (primaryUserId === secondaryUserId) {
      throw new Error(`cannot link ${primaryUserId} to itself`)
    }

    const moved = await this.dataSource.transaction(async (em) => {
      // Serialise concurrent adoptions of one secondary, so two links
      // racing over the same identity cannot both copy its memberships.
      const secondary = await em
        .createQueryBuilder(User, 'user')
        .setLock('pessimistic_write')
        .where('user.id = :id', { id: secondaryUserId })
        .getOne()
      if (!secondary) {
        return { memberships: [] as Membership[], movedKeys: [] as ApiKey[], otherCacheKeys: [] as string[] }
      }

      await this.ensurePrimaryUser(em, primaryUserId, secondary)
      const memberships = await this.moveMemberships(em, primaryUserId, secondaryUserId)
      const movedKeys = await this.moveApiKeys(em, primaryUserId, secondaryUserId)
      const [organizations]: [{ id: string }[], number] = await em.query(
        'UPDATE organization SET "createdBy" = $1 WHERE "createdBy" = $2 RETURNING id',
        [primaryUserId, secondaryUserId],
      )

      this.logger.log(
        `Moved ${memberships.length} membership(s) and ${movedKeys.length} API key(s) from ${secondaryUserId} to ${primaryUserId}`,
      )
      const otherCacheKeys = organizations.map(({ id }) => analyticsConsentCacheKey('creator', id))
      return { memberships, movedKeys, otherCacheKeys }
    })
    await this.forgetCachedOwners(moved.movedKeys, moved.otherCacheKeys, secondaryUserId)
    await invalidateMembershipAccessCaches(
      this.redis,
      moved.memberships.flatMap((membership) => [
        { organizationId: membership.organizationId, userId: primaryUserId },
        { organizationId: membership.organizationId, userId: secondaryUserId },
      ]),
    )
  }

  /**
   * ApiKeyStrategy caches a validated key with its owner. Until that entry
   * goes, a moved key keeps authenticating as the secondary, which no longer
   * belongs to any organization. Dropped after the move commits: any earlier,
   * a request could read the old owner from the database and cache it again.
   *
   * Each moved key's entry is then reseeded with a short-lived copy of the key
   * alone — never a tombstone, the key is still valid. The reseed runs in the
   * same EVAL that drops the entry, fenced on the entry's owner, so a fill
   * landing in between cannot leave either account's stale owner standing: a
   * stale fill is replaced by the bare entry, and a fresh fill (the owner
   * resolved after the move) is kept over it. The bare entry answers the next
   * authentication immediately while the owner is resolved fresh from the
   * database and the entry is upgraded to the wrapped format; without the
   * reseed, a request that read the key before the commit could refill the
   * deleted entry with the old owner for the full TTL.
   */
  private async forgetCachedOwners(
    movedKeys: ApiKey[],
    otherCacheKeys: string[],
    secondaryUserId: string,
  ): Promise<void> {
    if (otherCacheKeys.length > 0) {
      try {
        await this.redis.del(...otherCacheKeys)
      } catch (error) {
        // The entries expire on their own; the move has committed and stands.
        this.logger.error('Could not drop cached owners after account link:', error)
      }
    }
    await Promise.all(movedKeys.map((key) => this.reseedMovedKey(key, secondaryUserId)))
  }

  private async reseedMovedKey(apiKey: ApiKey, secondaryUserId: string): Promise<void> {
    try {
      const stored = await this.redis.eval(
        RESEED_MOVED_KEY_VALIDATION,
        3,
        apiKeyValidationCacheKey(apiKey.keyHash),
        apiKeyOrganizationBlockedCacheKey(apiKey.organizationId),
        apiKeyRevokedCacheKey(apiKey.keyHash),
        JSON.stringify(apiKey),
        MOVED_KEY_VALIDATION_TTL_MS,
        secondaryUserId,
      )
      if (stored === 2) {
        this.logger.log(`Kept the fresh validation entry of moved key ${apiKey.keyHash}: a newer fill outranks the reseed`)
      } else if (stored !== 1) {
        this.logger.warn(`Skipped reseeding the moved key ${apiKey.keyHash}: its fill guard rejected the entry`)
      }
    } catch (error) {
      this.logger.warn(`Could not reseed the validation entry of moved key ${apiKey.keyHash}: ${error}`)
    }
  }

  /**
   * A primary account BoxLite has never seen gets the secondary's profile.
   *
   * Created here rather than on its first token because that path always
   * creates a fresh default organization: the person would arrive with two,
   * one of them empty, when the organization they have been using is the one
   * that should stay their default.
   */
  private async ensurePrimaryUser(em: EntityManager, primaryUserId: string, secondary: User): Promise<void> {
    const existing = await em.findOne(User, { where: { id: primaryUserId } })
    if (existing) {
      return
    }
    await em.insert(User, {
      id: primaryUserId,
      name: secondary.name,
      email: secondary.email,
      emailVerified: secondary.emailVerified,
      publicKeys: secondary.publicKeys,
      role: secondary.role,
    })
  }

  private async moveMemberships(
    em: EntityManager,
    primaryUserId: string,
    secondaryUserId: string,
  ): Promise<Membership[]> {
    const incoming: Membership[] = await em.query(
      `SELECT "organizationId", "role", "isDefaultForUser" FROM "organization_user" WHERE "userId" = $1`,
      [secondaryUserId],
    )
    if (incoming.length === 0) {
      return []
    }
    const existing: Membership[] = await em.query(
      `SELECT "organizationId", "role", "isDefaultForUser" FROM "organization_user" WHERE "userId" = $1`,
      [primaryUserId],
    )
    const existingByOrganization = new Map(existing.map((row) => [row.organizationId, row]))
    // One default per user is enforced by a partial unique index. The
    // primary's own default wins; the secondary's only survives when the
    // primary had none, which is a primary BoxLite had not seen before.
    let hasDefault = existing.some((row) => row.isDefaultForUser)

    for (const membership of incoming) {
      const shared = existingByOrganization.get(membership.organizationId)
      if (shared) {
        if (shared.role !== OrganizationMemberRole.OWNER && membership.role === OrganizationMemberRole.OWNER) {
          await em.query(`UPDATE "organization_user" SET "role" = $1 WHERE "organizationId" = $2 AND "userId" = $3`, [
            OrganizationMemberRole.OWNER,
            membership.organizationId,
            primaryUserId,
          ])
        }
      } else {
        const isDefault = membership.isDefaultForUser && !hasDefault
        hasDefault ||= isDefault
        await em.query(
          `INSERT INTO "organization_user" ("organizationId", "userId", "role", "isDefaultForUser", "createdAt", "updatedAt")
           SELECT "organizationId", $1, "role", $2, "createdAt", now() FROM "organization_user"
           WHERE "organizationId" = $3 AND "userId" = $4`,
          [primaryUserId, isDefault, membership.organizationId, secondaryUserId],
        )
      }
      // Copy before the delete below cascades the secondary's assignments away.
      await em.query(
        `INSERT INTO "organization_role_assignment" ("organizationId", "userId", "roleId")
         SELECT "organizationId", $1, "roleId" FROM "organization_role_assignment"
         WHERE "organizationId" = $2 AND "userId" = $3
         ON CONFLICT DO NOTHING`,
        [primaryUserId, membership.organizationId, secondaryUserId],
      )
      await em.query(`DELETE FROM "organization_user" WHERE "organizationId" = $1 AND "userId" = $2`, [
        membership.organizationId,
        secondaryUserId,
      ])
    }
    return incoming
  }

  /**
   * Keys resolve their owner through the user row, so a key left on the
   * secondary would authenticate a user who is no longer a member anywhere.
   *
   * A key's name is unique per user within an organization. When both
   * accounts named a key the same in one organization, the moved key keeps
   * working under the secondary's provider as a suffix, numbered when the
   * primary holds that name too, rather than one of them being dropped.
   *
   * Returns the moved keys as they stand after the move, so the caller can
   * reseed their cache entries.
   */
  private async moveApiKeys(em: EntityManager, primaryUserId: string, secondaryUserId: string): Promise<ApiKey[]> {
    const provider = secondaryUserId.slice(0, secondaryUserId.indexOf('|'))
    // Entity hydration, not a raw projection: the permissions column is an
    // enum[] that node-postgres cannot parse, so a raw query hands back the
    // stored `"{write:boxes,...}"` string and the reseeded entry would 401
    // every authentication of a moved key until the entry expired — the
    // strategy's permission mapping dereferences it as an array. Loaded
    // through the repository, the column transformer returns the real array
    // the strategy caches.
    const keys = await em.find(ApiKey, { where: { userId: In([primaryUserId, secondaryUserId]) } })
    const slot = (organizationId: string, name: string) => `${organizationId}/${name}`
    const held = new Set(
      keys.filter((key) => key.userId === primaryUserId).map((key) => slot(key.organizationId, key.name)),
    )
    const incoming = keys.filter((key) => key.userId === secondaryUserId)
    // Every moved key that keeps its name holds it before a renamed key picks one.
    const taken = new Set([...held, ...incoming.map((key) => slot(key.organizationId, key.name))])
    const moved: ApiKey[] = []

    for (const key of incoming) {
      let name = key.name
      if (held.has(slot(key.organizationId, name))) {
        name = `${key.name} (${provider})`
        for (let n = 2; taken.has(slot(key.organizationId, name)); n++) {
          name = `${key.name} (${provider} ${n})`
        }
        taken.add(slot(key.organizationId, name))
      }
      await em.query(
        `UPDATE "api_key" SET "userId" = $1, "name" = $2 WHERE "organizationId" = $3 AND "userId" = $4 AND "name" = $5`,
        [primaryUserId, name, key.organizationId, secondaryUserId, key.name],
      )
      moved.push({ ...key, userId: primaryUserId, name })
    }
    return moved
  }
}
