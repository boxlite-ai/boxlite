/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Injectable, Logger, NotFoundException, Optional } from '@nestjs/common'
import { InjectRedis } from '@nestjs-modules/ioredis'
import Redis from 'ioredis'
import { InjectRepository } from '@nestjs/typeorm'
import { User } from './user.entity'
import { DataSource, ILike, In, QueryFailedError, Repository } from 'typeorm'
import { CreateUserDto } from './dto/create-user.dto'
import { EventEmitter2 } from '@nestjs/event-emitter'
import { UserEvents } from './constants/user-events.constant'
import { UpdateUserDto } from './dto/update-user.dto'
import { UserCreatedEvent } from './events/user-created.event'
import { UserDeletedEvent } from './events/user-deleted.event'
import { UserEmailVerifiedEvent } from './events/user-email-verified.event'
import { recordOutcomes } from '../common/utils/business-event.util'
import { Organization } from '../organization/entities/organization.entity'
import { Context } from '../common/context/context'
import { normalizeRegistrationEmail } from './registration-email'
import { UserAlreadyExistsException } from './user-already-exists.exception'

import { CommerceInternalClient } from '../commerce/commerce-internal.client'
import { CommerceConflictError, CommerceUnavailableError } from '../commerce/commerce.errors'
import { ReferralRegistrationException } from '../exceptions/referral-registration.exception'
import { ApiKey } from '../api-key/api-key.entity'
import { TypedConfigService } from '../config/typed-config.service'
import {
  apiKeyUserChangedCacheKey,
  apiKeyValidationCacheKey,
  apiKeyValidationCacheKeyLegacy,
} from '../common/utils/api-key'

// The tombstone fence skips user-cache and validation-entry refills only
// while it stands, so it must outlive the entries a pre-change request could
// have written: userCacheTtlSeconds, and never less than the 60-second
// principal layer every replica holds in front of the shared entry.
const API_KEY_USER_CHANGED_MIN_TTL_MS = 60_000

function registrationExceptionType(error: unknown): string {
  if (error instanceof ReferralRegistrationException) {
    return error.code
  }
  return error instanceof UserAlreadyExistsException ? 'user_conflict' : 'internal'
}

// Commerce's answers refuse the sign-up with a code the client acts on; any
// other failure is a bug and surfaces unchanged.
function referralRefusal(error: unknown): unknown {
  if (error instanceof CommerceConflictError) {
    return new ReferralRegistrationException('referral_conflict')
  }
  if (error instanceof CommerceUnavailableError) {
    return new ReferralRegistrationException('referral_unavailable')
  }
  return error
}

@Injectable()
export class UserService {
  private readonly logger = new Logger(UserService.name)

  constructor(
    @InjectRepository(User)
    private readonly userRepository: Repository<User>,
    private readonly eventEmitter: EventEmitter2,
    private readonly dataSource: DataSource,
    private readonly commerce: CommerceInternalClient,
    @Optional() @InjectRedis() private readonly redis?: Redis,
    @Optional() private readonly configService?: TypedConfigService,
  ) {}

  /**
   * @param ctx the actor and reason recorded on registration business events.
   * @param referralCode the raw referral code sent with the request creating the account.
   * A nonblank code with Commerce configured attributes the default organization
   * to its inviter. Commerce must accept the event before registration commits.
   * @throws ReferralRegistrationException when a referral code cannot be resolved,
   * the account has no email Commerce accepts, or Commerce refuses the referral event.
   */
  async create(createUserDto: CreateUserDto, ctx: Context, referralCode?: string): Promise<User> {
    const email = createUserDto.email ? normalizeRegistrationEmail(createUserDto.email) : undefined

    const defaultOrganizationDefaultRegionId =
      createUserDto.defaultOrganizationDefaultRegionId ?? createUserDto.personalOrganizationDefaultRegionId
    let user = new User()
    user.id = createUserDto.id
    user.name = createUserDto.name
    user.publicKeys = []
    user.emailVerified = createUserDto.emailVerified

    if (email) {
      user.email = email
    }

    if (createUserDto.role) {
      user.role = createUserDto.role
    }

    await recordOutcomes(
      { name: 'user.registration', correlationId: createUserDto.id, ctx },
      async () => {
        const referredByOrganizationId = await this.resolveReferral(referralCode, user.email)
        return this.dataSource.transaction(async (em) => {
          try {
            await em.insert(User, user)
          } catch (error) {
            if (
              error instanceof QueryFailedError &&
              error.driverError.code === '23505' &&
              (error.driverError.constraint === 'user_id_pk' ||
                error.driverError.constraint === 'PK_cace4a159ff9f2512dd42373760')
            ) {
              throw new UserAlreadyExistsException(error)
            }
            throw error
          }
          // Event handlers need the persisted defaults, including role and emailVerified.
          user = await em.findOneByOrFail(User, { id: user.id })
          // The default organization's listener returns it; the registration belongs to it.
          const created = await this.eventEmitter.emitAsync(
            UserEvents.CREATED,
            new UserCreatedEvent(em, user, defaultOrganizationDefaultRegionId, referredByOrganizationId),
          )
          const defaultOrganization = created.find((value): value is Organization => value instanceof Organization)
          if (defaultOrganization?.referredByOrganizationId) {
            try {
              await this.commerce.publishReferralNewer(defaultOrganization.referredByOrganizationId, user)
            } catch (error) {
              throw referralRefusal(error)
            }
          }
          return defaultOrganization
        })
      },
      registrationExceptionType,
      (organization) => organization?.id,
    )

    return user
  }

  private async resolveReferral(referralCode: string | undefined, email: string | undefined): Promise<string | null> {
    if (!referralCode?.trim() || !this.commerce.isConfigured()) {
      return null
    }
    if (!this.commerce.acceptsInviteeEmail(email)) {
      throw new ReferralRegistrationException('referral_email_required')
    }

    let organizationId: string | null
    try {
      organizationId = await this.commerce.resolveReferralCode(referralCode)
    } catch (error) {
      throw referralRefusal(error)
    }
    if (!organizationId) {
      throw new ReferralRegistrationException('invalid_referral_code')
    }
    return organizationId
  }

  async findAll(): Promise<User[]> {
    return this.userRepository.find()
  }

  async findByIds(ids: string[]): Promise<User[]> {
    if (ids.length === 0) {
      return []
    }

    return this.userRepository.find({
      where: {
        id: In(ids),
      },
    })
  }

  async findOne(id: string): Promise<User | null> {
    return this.userRepository.findOne({ where: { id } })
  }

  async findOneOrFail(id: string): Promise<User> {
    return this.userRepository.findOneOrFail({ where: { id } })
  }

  async findOneByEmail(email: string, ignoreCase = false): Promise<User | null> {
    return this.userRepository.findOne({
      where: {
        email: ignoreCase ? ILike(email) : email,
      },
    })
  }

  async remove(id: string): Promise<void> {
    const deletion = await this.dataSource.transaction(async (em) => {
      await em.delete(User, id)
      const event = new UserDeletedEvent(em, id)
      await this.eventEmitter.emitAsync(UserEvents.DELETED, event)
      return event
    })
    await deletion.runAfterCommitTasks()
    await this.invalidateAuthenticationCache(id)
  }

  // TODO: discuss if we need separate methods for updating specific fields
  async update(userId: string, updateUserDto: UpdateUserDto): Promise<User> {
    const user = await this.userRepository.findOne({
      where: {
        id: userId,
      },
    })

    if (!user) {
      throw new NotFoundException(`User with ID ${userId} not found.`)
    }

    // The validation entry stores the role and email next to the key for three
    // hours; a change to either must not wait for that TTL.
    const roleChanged = !!updateUserDto.role && updateUserDto.role !== user.role
    const emailChanged = !!updateUserDto.email && updateUserDto.email !== user.email

    if (updateUserDto.name) {
      user.name = updateUserDto.name
    }

    if (updateUserDto.email) {
      user.email = updateUserDto.email
    }

    if (updateUserDto.role) {
      user.role = updateUserDto.role
    }

    if (updateUserDto.emailVerified) {
      user.emailVerified = updateUserDto.emailVerified
      const verification = await this.dataSource.transaction(async (em) => {
        await em.save(user)
        const event = new UserEmailVerifiedEvent(em, user.id)
        await this.eventEmitter.emitAsync(UserEvents.EMAIL_VERIFIED, event)
        return event
      })
      await verification.runAfterCommitTasks()
    }

    const saved = await this.userRepository.save(user)
    // The tombstone precedes every delete below: on one Redis connection it
    // reaches the server first, so no delete can be undone by an in-flight
    // fill — including the DEL of the user cache the fill fence guards.
    if (roleChanged || emailChanged) {
      this.writeUserChangedTombstone(userId)
    }
    await this.invalidateAuthenticationCache(userId)
    if (roleChanged || emailChanged) {
      await this.invalidateApiKeyValidationEntries(userId)
    }
    return saved
  }

  /**
   * The API-key user entry is consulted by HTTP authentication and WS attach for up
   * to a minute, and a cached system role bypasses membership checks there, so a
   * profile change or deletion must not leave the previous entry behind.
   */
  private async invalidateAuthenticationCache(userId: string): Promise<void> {
    if (!this.redis) return
    await this.redis.del(`api-key:user:${userId}`).catch((error) => {
      this.logger.warn(`Could not evict cached user ${userId}: ${error}`)
    })
  }

  /**
   * The shared validation entry answers authentication with the cached role and
   * email for its full TTL, and a role or email change has already tombstoned
   * refills before this runs (see update), so deleting the entries of every
   * key the user owns right after the write commits leaves no entry the
   * pre-change values can return through. The entries go by plain DEL, like
   * the deletion path — the keys themselves stay valid, and
   * no instance invalidates its 60-second local principal layer, so every
   * replica, including the one that made the change, serves its previous
   * entry until that layer expires.
   */
  private async invalidateApiKeyValidationEntries(userId: string): Promise<void> {
    if (!this.redis) return
    try {
      const keys = await this.dataSource.getRepository(ApiKey).find({ where: { userId }, select: ['keyHash'] })
      if (keys.length === 0) return
      await this.redis.del(
        keys.flatMap((key) => [apiKeyValidationCacheKey(key.keyHash), apiKeyValidationCacheKeyLegacy(key.keyHash)]),
      )
    } catch (error) {
      this.logger.warn(`Could not evict cached validation entries of user ${userId}: ${error}`)
    }
  }

  /**
   * Issued before the deletes above: on one Redis connection the tombstone
   * reaches the server first, so no delete can be undone by an in-flight
   * fill. Fire-and-forget — a failed tombstone only widens the stale window
   * to the entries' TTL, and must not fail the update. The TTL outlives the
   * user-cache entries the fill fence protects: a fence that expires first
   * would let a later refill republish what the change deleted.
   */
  private writeUserChangedTombstone(userId: string): void {
    if (!this.redis) return
    const userCacheTtlSeconds = this.configService?.get('apiKey.userCacheTtlSeconds') ?? 60
    const ttlMs = Math.max(API_KEY_USER_CHANGED_MIN_TTL_MS, userCacheTtlSeconds * 1_000)
    try {
      this.redis.set(apiKeyUserChangedCacheKey(userId), '1', 'PX', ttlMs).catch((error) => {
        this.logger.warn(`Could not tombstone the user change for ${userId}: ${error}`)
      })
    } catch (error) {
      this.logger.warn(`Could not tombstone the user change for ${userId}: ${error}`)
    }
  }
}
