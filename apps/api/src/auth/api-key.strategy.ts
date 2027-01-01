/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Injectable, Logger, NotFoundException, OnModuleInit, UnauthorizedException } from '@nestjs/common'
import { PassportStrategy } from '@nestjs/passport'
import { Strategy } from 'passport-http-bearer'
import { ApiKeyService } from '../api-key/api-key.service'
import { ApiKey } from '../api-key/api-key.entity'
import { UserService } from '../user/user.service'
import { AuthContextType } from '../common/interfaces/auth-context.interface'
import { TypedConfigService } from '../config/typed-config.service'
import { InjectRedis } from '@nestjs-modules/ioredis'
import Redis from 'ioredis'
import { SystemRole } from '../user/enums/system-role.enum'
import { RunnerService } from '../box/services/runner.service'
import {
  apiKeyOrganizationBlockedCacheKey,
  apiKeyRevokedCacheKey,
  apiKeyUserChangedCacheKey,
  apiKeyValidationCacheKey,
  apiKeyValidationCacheKeyLegacy,
  generateApiKeyHash,
  SET_API_KEY_USER_IF_NOT_USER_CHANGED,
  SET_API_KEY_VALIDATION_IF_ORGANIZATION_ACTIVE,
} from '../common/utils/api-key'
import { RegionService } from '../region/services/region.service'
import { isCurrentResourcePermission } from '../organization/enums/organization-resource-permission.enum'
import { JWT_REGEX } from './constants/jwt-regex.constant'
import { WithInstrumentation } from '../common/decorators/otel.decorator'
import { TtlLruCache } from '../common/utils/ttl-lru-cache.util'
import { Singleflight } from '../common/utils/singleflight.util'
import { recordApiModuleCacheAccess } from '../common/utils/cache-metrics.util'

export type ApiKeyUserCache = {
  userId: string
  role: SystemRole
  email: string
}

type ApiKeyPrincipal = {
  userId: string
  role: SystemRole
  email: string
  apiKey: ApiKey
  organizationId: string
}

type ApiKeyValidation = {
  apiKey: ApiKey
  user?: ApiKeyUserCache
}

@Injectable()
export class ApiKeyStrategy extends PassportStrategy(Strategy, 'api-key') implements OnModuleInit {
  private readonly logger = new Logger(ApiKeyStrategy.name)
  private readonly runnerAuthCache = new TtlLruCache<string, AuthContextType>(10_000, 60_000)
  // Shared invalidation removes the Redis entry; a local principal hit may
  // retain a role or revoked key for at most 60 seconds on this API instance.
  private readonly principalCache = new TtlLruCache<string, { principal: ApiKeyPrincipal; expiresAt: number }>(
    10_000,
    60_000,
  )
  private readonly validationSingleflight = new Singleflight('auth.api_key_validate_sf_wait')

  constructor(
    @InjectRedis() private readonly redis: Redis,
    private readonly apiKeyService: ApiKeyService,
    private readonly userService: UserService,
    private readonly configService: TypedConfigService,
    private readonly runnerService: RunnerService,
    private readonly regionService: RegionService,
  ) {
    super()
    this.logger.log('ApiKeyStrategy constructor called')
  }

  onModuleInit() {
    this.logger.log('ApiKeyStrategy initialized')
  }

  @WithInstrumentation('auth.api_key_validate')
  async validate(token: string): Promise<AuthContextType | null> {
    // Passport forwards its verified callback as the second argument to this
    // method, so the runner-only mode must never be selectable through this
    // entry point.
    return this.validationSingleflight.run(generateApiKeyHash(token), () => this.validateUncached(token))
  }

  /**
   * Runner-only credential check used by runner-facing callbacks. It skips the
   * internal service keys and the user API-key path entirely, so a runner token
   * cannot fall through the user-key path and ordinary user traffic never
   * records `runner_auth` cache metrics. `validate` cannot take a runnerOnly
   * flag: passport calls it as validate(token, verifiedCallback), which a
   * second parameter would mistake for the flag.
   */
  @WithInstrumentation('auth.api_key_validate')
  async validateRunner(token: string): Promise<AuthContextType | null> {
    return this.validationSingleflight.run(
      `runner:${generateApiKeyHash(token)}`,
      () => this.validateRunnerUncached(token),
      'auth.runner_api_key_validate_sf_wait',
    )
  }

  private async validateRunnerUncached(token: string): Promise<AuthContextType | null> {
    if (!this.isRunnerAuthCacheEnabled()) return this.findRunner(token)
    const cachedRunner = this.runnerAuthCache.get(generateApiKeyHash(token))
    if (cachedRunner) {
      recordApiModuleCacheAccess('runner_auth', 'hit')
      return cachedRunner
    }
    recordApiModuleCacheAccess('runner_auth', 'miss')
    return this.findRunner(token)
  }

  private async validateUncached(token: string): Promise<AuthContextType | null> {
    this.logger.debug('Validate method called')

    // Tokens matching JWT structure are not API keys. Return null so Passport can continue with the JWT strategy.
    if (JWT_REGEX.test(token)) {
      return null
    }

    const proxyApiKey = this.configService.get('proxy.apiKey')
    if (proxyApiKey && proxyApiKey === token) {
      return {
        role: 'proxy',
      }
    }

    const otelCollectorApiKey = this.configService.get('otelCollector.apiKey')
    if (otelCollectorApiKey && otelCollectorApiKey === token) {
      return {
        role: 'otel-collector',
      }
    }

    const healthCheckApiKey = this.configService.get('healthCheck.apiKey')
    if (healthCheckApiKey && healthCheckApiKey === token) {
      return {
        role: 'health-check',
      }
    }

    const billingApiKey = this.configService.get('billing.apiKey')
    if (billingApiKey && billingApiKey === token) {
      return {
        role: 'billing',
      }
    }

    const runnerCacheEnabled = this.isRunnerAuthCacheEnabled()
    const cachedRunner = runnerCacheEnabled ? this.runnerAuthCache.get(generateApiKeyHash(token)) : undefined
    if (cachedRunner) {
      return cachedRunner
    }

    let lookupFailure: unknown
    try {
      const keyHash = generateApiKeyHash(token)
      const cachedPrincipal = await this.getPrincipalCache(keyHash)
      if (cachedPrincipal) {
        await this.apiKeyService.updateLastUsedAt(
          cachedPrincipal.apiKey.organizationId,
          cachedPrincipal.apiKey.userId,
          cachedPrincipal.apiKey.name,
          new Date(),
        )
        return cachedPrincipal
      }

      const apiKey = await this.findApiKey(token)
      await this.apiKeyService.updateLastUsedAt(apiKey.organizationId, apiKey.userId, apiKey.name, new Date())

      const userCache = await this.findUser(apiKey.userId)
      if (!userCache) {
        this.logger.error(`Api key has invalid user: ${apiKey.keySuffix} - ${apiKey.userId}`)
        throw new UnauthorizedException('User not found')
      }

      const result: ApiKeyPrincipal = {
        userId: userCache.userId,
        role: userCache.role,
        email: userCache.email,
        apiKey,
        organizationId: apiKey.organizationId,
      }
      await this.cacheValidation(keyHash, apiKey, userCache)

      this.logger.debug('Authentication successful', result)
      return result
    } catch (error) {
      if (!(error instanceof NotFoundException || error instanceof UnauthorizedException)) lookupFailure = error
    }

    // A failed lookup only explains a refusal once every credential type has been tried.
    const runner = await this.findRunner(token).catch((error) => {
      lookupFailure ??= error
      return null
    })
    if (runner) return runner

    const region = await this.regionService.findOneByProxyApiKey(token)
    if (!region && lookupFailure) throw lookupFailure
    if (!region) return null
    this.logger.debug(`Region proxy API key found for region: ${region.id}`)
    return { role: 'region-proxy', regionId: region.id }
  }

  private isRunnerAuthCacheEnabled(): boolean {
    return this.configService.get('runnerAuthCache.enabled') !== false
  }

  private async findRunner(token: string): Promise<AuthContextType | null> {
    const runner = await this.runnerService.findByApiKey(token)
    if (!runner) return null
    this.logger.debug(`Runner API key found for runner: ${runner.id}`)
    const context: AuthContextType = {
      role: 'runner',
      runnerId: runner.id,
      runner,
    }
    if (this.isRunnerAuthCacheEnabled()) this.runnerAuthCache.set(generateApiKeyHash(token), context)
    return context
  }

  async findApiKey(token: string): Promise<ApiKey> {
    return this.readApiKey(generateApiKeyHash(token), () => this.apiKeyService.getApiKeyByValue(token))
  }

  async findApiKeyByHash(keyHash: string): Promise<ApiKey> {
    return this.readApiKey(keyHash, () => this.apiKeyService.getApiKeyByHash(keyHash))
  }

  private async readApiKey(keyHash: string, loader: () => Promise<ApiKey>): Promise<ApiKey> {
    let apiKey = await this.getApiKeyCache(keyHash)
    if (!apiKey) {
      apiKey = await loader()
      this.logger.debug(`API key found for userId: ${apiKey.userId}`)
      if (apiKey.expiresAt && apiKey.expiresAt < new Date()) {
        throw new UnauthorizedException('This API key has expired')
      }
      await this.cacheValidation(keyHash, apiKey)
    }
    if (apiKey.expiresAt && apiKey.expiresAt < new Date()) {
      throw new UnauthorizedException('This API key has expired')
    }
    return apiKey
  }

  private async cacheValidation(keyHash: string, apiKey: ApiKey, user?: ApiKeyUserCache): Promise<void> {
    const configuredSeconds = this.validationCacheTtlSeconds()
    const keyExpiry = apiKey.expiresAt ? apiKey.expiresAt.getTime() - Date.now() - 5_000 : Number.POSITIVE_INFINITY
    const ttlMs = Math.floor(Math.min(configuredSeconds * 1_000, keyExpiry))
    if (ttlMs <= 0) return

    try {
      const stored = await this.redis.eval(
        SET_API_KEY_VALIDATION_IF_ORGANIZATION_ACTIVE,
        5,
        apiKeyValidationCacheKey(keyHash),
        apiKeyOrganizationBlockedCacheKey(apiKey.organizationId),
        apiKeyRevokedCacheKey(keyHash),
        apiKeyUserChangedCacheKey(apiKey.userId),
        apiKeyValidationCacheKeyLegacy(keyHash),
        JSON.stringify(user ? { apiKey, user } : apiKey),
        ttlMs,
        JSON.stringify(apiKey),
      )
      // The user-changed tombstone skips only the refill: the database read
      // above already answered the request with current values, and caching
      // must wait for the tombstone so an in-flight pre-change read cannot
      // write the previous role or email back.
      if (stored === 2) return
      if (stored !== 1) throw new UnauthorizedException('This API key is no longer active')
      if (user) {
        this.principalCache.set(keyHash, {
          principal: {
            userId: user.userId,
            role: user.role,
            email: user.email,
            apiKey,
            organizationId: apiKey.organizationId,
          },
          expiresAt: Math.min(Date.now() + 60_000, Date.now() + ttlMs),
        })
      }
    } catch (error) {
      if (error instanceof UnauthorizedException) throw error
      this.logger.warn(`Could not fill API key validation cache in Redis: ${error}`)
    }
  }

  private async getPrincipalCache(keyHash: string): Promise<ApiKeyPrincipal | null> {
    const local = this.principalCache.get(keyHash)
    if (local && local.expiresAt > Date.now() && !this.isExpired(local.principal.apiKey)) return local.principal
    if (local) this.principalCache.delete(keyHash)

    const validation = await this.getValidationCache(keyHash)
    if (!validation?.user || this.isExpired(validation.apiKey)) return null
    const principal: ApiKeyPrincipal = {
      userId: validation.user.userId,
      role: validation.user.role,
      email: validation.user.email,
      apiKey: validation.apiKey,
      organizationId: validation.apiKey.organizationId,
    }
    this.principalCache.set(keyHash, {
      principal,
      // The promotion must not outlive the shared entry it was read from: a
      // first rollout runs a short validation TTL, and a Redis hit promoted
      // for the full 60 seconds would serve a principal long after the entry
      // — and any invalidation aimed at it — has gone.
      expiresAt: Date.now() + Math.min(60_000, this.validationCacheTtlSeconds() * 1_000),
    })
    return principal
  }

  private validationCacheTtlSeconds(): number {
    return this.configService.get('apiKey.validationCacheTtlSeconds') ?? 3 * 60 * 60
  }

  private isExpired(apiKey: ApiKey): boolean {
    return !!apiKey.expiresAt && apiKey.expiresAt <= new Date()
  }

  async findUser(userId: string): Promise<ApiKeyUserCache | null> {
    let userCache = await this.getUserCache(userId)
    if (userCache) return userCache

    const user = await this.userService.findOne(userId)
    if (!user) return null
    userCache = { userId: user.id, role: user.role, email: user.email }
    const userCacheTtl = this.configService.get('apiKey.userCacheTtlSeconds')
    await this.cacheUserBestEffort(userId, userCacheTtl, userCache)
    return userCache
  }

  /** The role as stored now, for a caller about to let a cached role bypass every other check. */
  async findUserUncached(userId: string): Promise<ApiKeyUserCache | null> {
    const user = await this.userService.findOne(userId)
    return user ? { userId: user.id, role: user.role, email: user.email } : null
  }

  /**
   * A cache fill is an optimization; its failure must not fail an authenticated
   * request. The fill runs the user-changed fence in one EVAL, so a fill that
   * raced a role or email change cannot republish the pre-change entry after
   * the change's DEL — the guard and the write are atomic.
   */
  private async cacheUserBestEffort(userId: string, ttlSeconds: number, userCache: ApiKeyUserCache): Promise<void> {
    try {
      const stored = await this.redis.eval(
        SET_API_KEY_USER_IF_NOT_USER_CHANGED,
        2,
        `api-key:user:${userId}`,
        apiKeyUserChangedCacheKey(userId),
        ttlSeconds,
        JSON.stringify(userCache),
      )
      if (stored === 0) {
        this.logger.debug(`Skipped filling api-key:user:${userId}: a user-change tombstone stands`)
      }
    } catch (error) {
      this.logger.warn(`Could not fill api-key:user:${userId} in Redis: ${error}`)
    }
  }

  private async getUserCache(userId: string): Promise<ApiKeyUserCache | null> {
    try {
      const userCacheRaw = await this.redis.get(`api-key:user:${userId}`)
      if (userCacheRaw) {
        return JSON.parse(userCacheRaw)
      }
      return null
    } catch (error) {
      this.logger.error('Error getting user cache:', error)
      return null
    }
  }

  private async getApiKeyCache(keyHash: string): Promise<ApiKey | null> {
    return (await this.getValidationCache(keyHash))?.apiKey ?? null
  }

  private async getValidationCache(keyHash: string): Promise<ApiKeyValidation | null> {
    try {
      const cached = await this.redis.get(apiKeyValidationCacheKey(keyHash))
      if (!cached) return null
      this.logger.debug('Using cached API key validation')
      const parsed = JSON.parse(cached)
      const validation: ApiKeyValidation = parsed?.apiKey
        ? { apiKey: parsed.apiKey, user: parsed.user }
        : { apiKey: parsed }
      const apiKey = validation.apiKey
      // Preserve the shared revocation key while old cache entries age out after the scope migration.
      apiKey.permissions = apiKey.permissions
        ?.map((permission: string) =>
          permission === 'read:tenant' ? 'read:members' : permission === 'write:tenant' ? 'write:members' : permission,
        )
        .filter(isCurrentResourcePermission)
      if (apiKey.createdAt) apiKey.createdAt = new Date(apiKey.createdAt)
      if (apiKey.lastUsedAt) apiKey.lastUsedAt = new Date(apiKey.lastUsedAt)
      if (apiKey.expiresAt) apiKey.expiresAt = new Date(apiKey.expiresAt)
      return validation
    } catch (error) {
      this.logger.error('Error getting API key cache:', error)
      return null
    }
  }
}
