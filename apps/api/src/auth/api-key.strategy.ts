/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Injectable, UnauthorizedException, Logger, OnModuleInit } from '@nestjs/common'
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
import { apiKeyValidationCacheKey, generateApiKeyHash } from '../common/utils/api-key'
import { RegionService } from '../region/services/region.service'
import { isCurrentResourcePermission } from '../organization/enums/organization-resource-permission.enum'
import { JWT_REGEX } from './constants/jwt-regex.constant'
import { WithInstrumentation } from '../common/decorators/otel.decorator'
import { TtlLruCache } from '../common/utils/ttl-lru-cache.util'
import { recordApiModuleCacheAccess } from '../common/utils/cache-metrics.util'
import { Singleflight } from '../common/utils/singleflight.util'

type UserCache = {
  userId: string
  role: SystemRole
  email: string
}

@Injectable()
export class ApiKeyStrategy extends PassportStrategy(Strategy, 'api-key') implements OnModuleInit {
  private readonly logger = new Logger(ApiKeyStrategy.name)
  private readonly runnerAuthCache = new TtlLruCache<string, AuthContextType>(10_000, 60_000)
  private readonly validationSingleflight = new Singleflight()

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
    return this.validationSingleflight.run(generateApiKeyHash(token), () => this.validateUncached(token))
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
      recordApiModuleCacheAccess('runner_auth', 'hit')
      return cachedRunner
    }
    recordApiModuleCacheAccess('runner_auth', runnerCacheEnabled ? 'miss' : 'bypass')

    try {
      let apiKey = await this.getApiKeyCache(token)
      if (!apiKey) {
        // Cache miss - validate from database
        apiKey = await this.apiKeyService.getApiKeyByValue(token)
        this.logger.debug(`API key found for userId: ${apiKey.userId}`)

        // Check expiry BEFORE caching to prevent storing expired keys
        if (apiKey.expiresAt && apiKey.expiresAt < new Date()) {
          throw new UnauthorizedException('This API key has expired')
        }

        const validationCacheTtl = this.configService.get('apiKey.validationCacheTtlSeconds')
        const cacheKey = this.generateValidationCacheKey(token)
        await this.redis.setex(cacheKey, validationCacheTtl, JSON.stringify(apiKey))
      }
      if (apiKey.expiresAt && apiKey.expiresAt < new Date()) {
        throw new UnauthorizedException('This API key has expired')
      }

      await this.apiKeyService.updateLastUsedAt(apiKey.organizationId, apiKey.userId, apiKey.name, new Date())

      let userCache = await this.getUserCache(apiKey.userId)
      if (!userCache) {
        const user = await this.userService.findOne(apiKey.userId)
        if (!user) {
          this.logger.error(`Api key has invalid user: ${apiKey.keySuffix} - ${apiKey.userId}`)
          throw new UnauthorizedException('User not found')
        }
        userCache = {
          userId: user.id,
          role: user.role,
          email: user.email,
        }
        const userCacheTtl = this.configService.get('apiKey.userCacheTtlSeconds')
        await this.redis.setex(this.generateUserCacheKey(apiKey.userId), userCacheTtl, JSON.stringify(userCache))
      }

      const result = {
        userId: userCache.userId,
        role: userCache.role,
        email: userCache.email,
        apiKey,
        organizationId: apiKey.organizationId,
      }

      this.logger.debug('Authentication successful', result)
      return result
    } catch (error) {
      this.logger.debug('Error checking user API key:', error)
      // Continue to check runner API keys if user check fails
    }

    try {
      const runner = await this.runnerService.findByApiKey(token)
      if (runner) {
        this.logger.debug(`Runner API key found for runner: ${runner.id}`)
        const context: AuthContextType = {
          role: 'runner',
          runnerId: runner.id,
          runner,
        }
        if (this.isRunnerAuthCacheEnabled()) this.runnerAuthCache.set(generateApiKeyHash(token), context)
        return context
      }
    } catch (error) {
      this.logger.debug('Error checking runner API key:', error)
    }

    try {
      const region = await this.regionService.findOneByProxyApiKey(token)
      if (region) {
        this.logger.debug(`Region proxy API key found for region: ${region.id}`)
        return {
          role: 'region-proxy',
          regionId: region.id,
        }
      }
    } catch (error) {
      this.logger.debug('Error checking region proxy API key:', error)
    }

    return null
  }

  private isRunnerAuthCacheEnabled(): boolean {
    return this.configService.get('runnerAuthCache.enabled') !== false
  }

  private async getUserCache(userId: string): Promise<UserCache | null> {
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

  private async getApiKeyCache(token: string): Promise<ApiKey | null> {
    try {
      const cacheKey = this.generateValidationCacheKey(token)
      const cached = await this.redis.get(cacheKey)
      if (cached) {
        this.logger.debug('Using cached API key validation')
        const apiKey = JSON.parse(cached)
        // Preserve the shared revocation key while old cache entries age out after the scope migration.
        apiKey.permissions = apiKey.permissions
          ?.map((permission: string) =>
            permission === 'read:tenant' ? 'read:members' : permission === 'write:tenant' ? 'write:members' : permission,
          )
          .filter(isCurrentResourcePermission)
        // Parse Date fields from cached data
        if (apiKey.createdAt) {
          apiKey.createdAt = new Date(apiKey.createdAt)
        }
        if (apiKey.lastUsedAt) {
          apiKey.lastUsedAt = new Date(apiKey.lastUsedAt)
        }
        if (apiKey.expiresAt) {
          apiKey.expiresAt = new Date(apiKey.expiresAt)
        }
        return apiKey
      }
      return null
    } catch (error) {
      this.logger.error('Error getting API key cache:', error)
      return null
    }
  }

  private generateValidationCacheKey(token: string): string {
    return apiKeyValidationCacheKey(generateApiKeyHash(token))
  }

  private generateUserCacheKey(userId: string): string {
    return `api-key:user:${userId}`
  }
}
