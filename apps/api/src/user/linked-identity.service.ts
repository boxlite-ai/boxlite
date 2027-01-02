/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { analyticsConsentCacheKey } from '../analytics/services/analytics-consent.service'
import { Injectable, Logger } from '@nestjs/common'
import { EventEmitter2 } from '@nestjs/event-emitter'
import { InjectRedis } from '@nestjs-modules/ioredis'
import Redis from 'ioredis'
import { DataSource, EntityManager, In } from 'typeorm'
import {
  apiKeyOrganizationBlockedCacheKey,
  apiKeyRevokedCacheKey,
  apiKeyUserChangedCacheKey,
  apiKeyValidationCacheKey,
  apiKeyValidationCacheKeyLegacy,
  RESEED_MOVED_KEY_VALIDATION,
} from '../common/utils/api-key'
import { ApiKey } from '../api-key/api-key.entity'
import { OrganizationEvents } from '../organization/constants/organization-events.constant'
import { OrganizationMemberRole } from '../organization/enums/organization-member-role.enum'
import { invalidateMembershipAccessCaches } from '../organization/services/organization-access-cache.service'
import { UserEvents } from './constants/user-events.constant'
import { UserLinkedEvent } from './events/user-linked.event'
import { User } from './user.entity'

// A moved key's reseeded entry carries no owner, so reads resolve the user
// fresh and upgrade the entry to the wrapped format with the full TTL; the
// short lifetime bounds how long the bare entry serves on its own.
const MOVED_KEY_VALIDATION_TTL_MS = 60_000

// The tombstone stands in front of the reseed window: a fill still carrying
// the folded account's owner read the entry or the key row before the move
// committed, so it can only arrive while that request is in flight, and the
// strategy's fill guard checks this marker and skips those fills. Keyed by
// the folded account, so fills for the new account's owner are untouched.
const SECONDARY_USER_CHANGED_TTL_MS = 60_000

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
 * move. A connected agent account is encrypted for one user id, so it is
 * deleted by a listener of `UserEvents.LINKED`, and the person connects again.
 *
 * The old user row stays: nothing reads it once its memberships and keys
 * are gone, and deleting it would buy nothing but a failure mode.
 */
@Injectable()
export class LinkedIdentityService {
  private readonly logger = new Logger(LinkedIdentityService.name)

  constructor(
    private readonly dataSource: DataSource,
    @InjectRedis() private readonly redis: Redis,
    private readonly eventEmitter: EventEmitter2,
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
      if (!secondary) return

      await this.ensurePrimaryUser(em, primaryUserId, secondary)
      const memberships = await this.moveMemberships(em, primaryUserId, secondaryUserId)
      const movedKeys = await this.moveApiKeys(em, primaryUserId, secondaryUserId)
      const [organizations]: [{ id: string }[], number] = await em.query(
        'UPDATE organization SET "createdBy" = $1 WHERE "createdBy" = $2 RETURNING id',
        [primaryUserId, secondaryUserId],
      )
      const linked = new UserLinkedEvent(em, secondaryUserId)
      await this.eventEmitter.emitAsync(UserEvents.LINKED, linked)

      this.logger.log(
        `Moved ${memberships.length} membership(s) and ${movedKeys.length} API key(s) from ${secondaryUserId} to ${primaryUserId}`,
      )
      return { memberships, movedKeys, organizations, linked }
    })
    if (!moved) return
    // Not awaited, because a person's login waits for this call. Started before the
    // cache work, because a repeated call finds nothing left to finish.
    moved.linked
      .runAfterCommitTasks()
      .catch((error) => this.logger.error(`Finishing the link of ${secondaryUserId} failed`, error))
    // The tombstone precedes the reseeds: issued first on this connection, so
    // no reseed can be undone by an in-flight stale fill (see
    // writeUserChangedTombstone). Only a move with keys has cache entries to
    // fence.
    if (moved.movedKeys.length > 0) {
      this.writeUserChangedTombstone(secondaryUserId)
    }
    const creatorsCleared = await this.clearCachedCreators(moved.organizations)
    await Promise.all(moved.movedKeys.map((key) => this.reseedMovedKey(key, secondaryUserId)))
    await invalidateMembershipAccessCaches(
      this.redis,
      moved.memberships.flatMap((membership) => [
        { organizationId: membership.organizationId, userId: primaryUserId },
        { organizationId: membership.organizationId, userId: secondaryUserId },
      ]),
    )
    if (!creatorsCleared) return
    for (const { id: organizationId } of moved.organizations) {
      try {
        this.eventEmitter.emit(OrganizationEvents.CREATOR_CHANGED, { organizationId, userId: primaryUserId })
      } catch (error) {
        this.logger.warn(`Could not announce the creator change for ${organizationId}`, error)
      }
    }
  }

  private async clearCachedCreators(organizations: { id: string }[]): Promise<boolean> {
    if (!organizations.length) return true
    try {
      await this.redis.del(...organizations.map(({ id }) => analyticsConsentCacheKey('creator', id)))
      return true
    } catch (error) {
      // The move stands, but analytics could still read the previous creator's consent.
      this.logger.error('Could not drop cached creators after account link:', error)
      return false
    }
  }

  /**
   * Tombstones the folded account before the reseeds: issued first on this
   * connection, so no reseed can be undone by an in-flight stale fill — the
   * fill guard rejects any refill carrying the secondary as owner with 2,
   * while fills resolving the key to its new owner carry the primary's id and
   * pass. A moved key's bare reseeded entry carries no owner, so without the
   * tombstone such a stale fill would upgrade it to a wrapped entry naming
   * the folded account. Fire-and-forget — a lost tombstone only re-opens the
   * race the reseed fence already narrows, and must not fail the move.
   */
  private writeUserChangedTombstone(secondaryUserId: string): void {
    try {
      this.redis
        .set(apiKeyUserChangedCacheKey(secondaryUserId), '1', 'PX', SECONDARY_USER_CHANGED_TTL_MS)
        .catch((error) => {
          this.logger.warn(`Could not tombstone the account link for ${secondaryUserId}: ${error}`)
        })
    } catch (error) {
      this.logger.warn(`Could not tombstone the account link for ${secondaryUserId}: ${error}`)
    }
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
   * resolved after the move) is kept over it. The same EVAL also drops the
   * previous release's flat entry, whose payload still names the secondary —
   * replicas on that release re-resolve the owner from PostgreSQL. The bare
   * entry answers the next
   * authentication immediately while the owner is resolved fresh from the
   * database and the entry is upgraded to the wrapped format; without the
   * reseed, a request that read the key before the commit could refill the
   * deleted entry with the old owner for the full TTL.
   */
  private async reseedMovedKey(apiKey: ApiKey, secondaryUserId: string): Promise<void> {
    try {
      const stored = await this.redis.eval(
        RESEED_MOVED_KEY_VALIDATION,
        4,
        apiKeyValidationCacheKey(apiKey.keyHash),
        apiKeyOrganizationBlockedCacheKey(apiKey.organizationId),
        apiKeyRevokedCacheKey(apiKey.keyHash),
        apiKeyValidationCacheKeyLegacy(apiKey.keyHash),
        JSON.stringify(apiKey),
        MOVED_KEY_VALIDATION_TTL_MS,
        secondaryUserId,
      )
      if (stored === 2) {
        this.logger.log(
          `Kept the fresh validation entry of moved key ${apiKey.keyHash}: a newer fill outranks the reseed`,
        )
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
