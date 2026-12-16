/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { InjectRedis } from '@nestjs-modules/ioredis'
import { Injectable, Logger } from '@nestjs/common'
import axios from 'axios'
import { Redis } from 'ioredis'
import { TypedConfigService } from '../config/typed-config.service'
import { BoxCreationAdmissionUnavailableError } from '../box/errors/box-creation-limit.error'
import { WithInstrumentation } from '../common/decorators/otel.decorator'
import { recordApiModuleCacheAccess } from '../common/utils/cache-metrics.util'
import { TtlLruCache } from '../common/utils/ttl-lru-cache.util'
import { Singleflight } from '../common/utils/singleflight.util'

const COMMERCE_REQUEST_TIMEOUT_MS = 2_000
const CACHE_TIMEOUT_MS = 1_000
const COMMERCE_BOX_LIMIT_CACHE_KEY_PREFIX = 'commerce:box-limit:v1:'
const COMMERCE_BOX_LIMIT_CACHE_TTL_SECONDS = 30
const COMMERCE_PLAN_CATALOG_CACHE_TTL_SECONDS = 30
const COMMERCE_PLAN_CATALOG_CACHE_KEY_PREFIX = 'commerce:plan-catalog:v1:'
const UNLIMITED_CACHE_VALUE = 'unlimited'
const LIMIT_CACHE_VALUE_PREFIX = 'limit:'

type PublicPlan = {
  id: string
  concurrencyLimit: number | null
}

type OrganizationPlan = {
  planId: string
  entitlements?: 'active' | 'suspended'
}

type CachedBoxLimit = { hit: true; maxCreatedBoxes: number | undefined } | { hit: false }

type CommerceBoxLimitResolution = {
  maxCreatedBoxes: number | undefined
  isCacheable: boolean
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

@Injectable()
export class CommerceBoxLimitService {
  private readonly logger = new Logger(CommerceBoxLimitService.name)
  // B2000 only: Cloud Run supplies K_SERVICE. Other deployments keep their plan limits.
  private readonly countOnly = process.env.K_SERVICE === 'boxlite-app-stage-api'
  // Coalesces concurrent misses only within this Node process. Redis shares
  // completed resolutions, but does not provide cross-instance singleflight.
  private readonly inFlightResolutions = new Singleflight()
  private readonly inFlightCatalogs = new Singleflight()
  // Box-count admission is soft quota. Local and shared entries each have a
  // 30s bound; concurrent cold creates share the same Commerce loader.
  private readonly localLimits = new TtlLruCache<string, { maxCreatedBoxes: number }>(10_000, 30_000)
  private readonly localUnlimited = new TtlLruCache<string, true>(10_000, 30_000)
  // The public catalog is global rather than org-scoped. Plan edits can take
  // one 30s local or shared cache window to affect admission. Redis failures
  // fall back to HTTP.
  private readonly localCatalogs = new TtlLruCache<string, PublicPlan[]>(100, 30_000)

  constructor(
    private readonly configService: TypedConfigService,
    @InjectRedis() private readonly redis: Redis,
  ) {}

  async resolveMaxCreatedBoxes(organizationId: string): Promise<number | undefined> {
    // Unlimited admission still tracks committed Boxes and releases them on destruction.
    if (this.countOnly) return undefined

    const rawBaseUrl = this.configService.get('billingApiUrl')?.trim()
    if (!rawBaseUrl) {
      return undefined
    }

    const token = this.configService.get('usageExport.token')?.trim()
    if (!token) {
      throw new BoxCreationAdmissionUnavailableError('Commerce authentication is not configured')
    }

    const baseUrl = this.normalizeBaseUrl(rawBaseUrl)
    const cacheKey = `${COMMERCE_BOX_LIMIT_CACHE_KEY_PREFIX}${encodeURIComponent(organizationId)}`
    const local = this.getLocalLimit(organizationId)
    if (local.hit) return local.maxCreatedBoxes

    return this.inFlightResolutions.run(cacheKey, () =>
      this.resolveFromCacheOrCommerce(organizationId, cacheKey, baseUrl, token),
    )
  }

  @WithInstrumentation('commerce.box_limit_resolve')
  private async resolveFromCacheOrCommerce(
    organizationId: string,
    cacheKey: string,
    baseUrl: string,
    token: string,
  ): Promise<number | undefined> {
    const cachedLimit = await this.getCachedLimit(cacheKey)
    if (cachedLimit.hit) {
      this.cacheLocalLimit(organizationId, cachedLimit.maxCreatedBoxes)
      return cachedLimit.maxCreatedBoxes
    }

    const resolution = await this.fetchMaxCreatedBoxes(organizationId, baseUrl, token)
    if (resolution.isCacheable) {
      this.cacheLocalLimit(organizationId, resolution.maxCreatedBoxes)
      await this.cacheResolvedLimit(cacheKey, resolution.maxCreatedBoxes)
    }
    return resolution.maxCreatedBoxes
  }

  private getLocalLimit(organizationId: string): CachedBoxLimit {
    const limited = this.localLimits.get(organizationId)
    if (limited) return { hit: true, maxCreatedBoxes: limited.maxCreatedBoxes }
    return this.localUnlimited.get(organizationId) ? { hit: true, maxCreatedBoxes: undefined } : { hit: false }
  }

  private cacheLocalLimit(organizationId: string, maxCreatedBoxes: number | undefined): void {
    if (maxCreatedBoxes === undefined) {
      this.localLimits.delete(organizationId)
      this.localUnlimited.set(organizationId, true)
    } else {
      this.localUnlimited.delete(organizationId)
      this.localLimits.set(organizationId, { maxCreatedBoxes })
    }
  }

  @WithInstrumentation('commerce.box_limit_cache_read')
  private async getCachedLimit(cacheKey: string): Promise<CachedBoxLimit> {
    let cached: string | null
    try {
      cached = await this.withCacheTimeout(this.redis.get(cacheKey))
    } catch {
      recordApiModuleCacheAccess('commerce_box_limit', 'miss')
      this.logger.warn(`Failed to read Commerce box limit cache for ${cacheKey}; falling back to Commerce`)
      return { hit: false }
    }

    if (cached === null) {
      recordApiModuleCacheAccess('commerce_box_limit', 'miss')
      return { hit: false }
    }
    if (cached === UNLIMITED_CACHE_VALUE) {
      recordApiModuleCacheAccess('commerce_box_limit', 'hit')
      return { hit: true, maxCreatedBoxes: undefined }
    }

    if (cached.startsWith(LIMIT_CACHE_VALUE_PREFIX)) {
      const rawLimit = cached.slice(LIMIT_CACHE_VALUE_PREFIX.length)
      const limit = Number(rawLimit)
      if (/^(0|[1-9]\d*)$/.test(rawLimit) && Number.isSafeInteger(limit)) {
        recordApiModuleCacheAccess('commerce_box_limit', 'hit')
        return { hit: true, maxCreatedBoxes: limit }
      }
    }

    recordApiModuleCacheAccess('commerce_box_limit', 'miss')
    this.logger.warn(`Ignoring invalid Commerce box limit cache value for ${cacheKey}`)
    return { hit: false }
  }

  private async cacheResolvedLimit(cacheKey: string, maxCreatedBoxes: number | undefined): Promise<void> {
    const cachedValue =
      maxCreatedBoxes === undefined ? UNLIMITED_CACHE_VALUE : `${LIMIT_CACHE_VALUE_PREFIX}${maxCreatedBoxes}`

    try {
      await this.withCacheTimeout(this.redis.set(cacheKey, cachedValue, 'EX', COMMERCE_BOX_LIMIT_CACHE_TTL_SECONDS))
    } catch {
      this.logger.warn(`Failed to write Commerce box limit cache for ${cacheKey}`)
    }
  }

  @WithInstrumentation('commerce.box_limit_fetch')
  private async fetchMaxCreatedBoxes(
    organizationId: string,
    baseUrl: string,
    token: string,
  ): Promise<CommerceBoxLimitResolution> {
    const requestConfig = {
      timeout: COMMERCE_REQUEST_TIMEOUT_MS,
      headers: { authorization: `Bearer ${token}` },
    }

    let responses: [PublicPlan[], { data: unknown }]
    try {
      responses = await Promise.all([
        this.fetchPlanCatalog(baseUrl, requestConfig),
        axios.get<unknown>(`${baseUrl}/organization/${encodeURIComponent(organizationId)}/plan`, requestConfig),
      ])
    } catch (error) {
      if (this.isTemporarilyUnavailable(error)) {
        this.logger.warn(
          `Commerce box limit lookup for organization ${organizationId} is unavailable (${this.unavailabilityReason(error)}); temporarily allowing Box creation`,
        )
        return { maxCreatedBoxes: undefined, isCacheable: false }
      }
      throw new BoxCreationAdmissionUnavailableError('Commerce plan service is unavailable')
    }

    const [catalog, organizationPlanResponse] = responses
    const organizationPlan = this.parseOrganizationPlan(organizationPlanResponse.data)
    const findPlan = (plans: PublicPlan[]) =>
      !organizationPlan || organizationPlan.entitlements === 'suspended'
        ? plans[0]
        : plans.find((plan) => plan.id === organizationPlan.planId)

    let selectedPlan = findPlan(catalog)

    // A plan missing from a cached catalog only means the cache predates the
    // plan. One coalesced refresh past every cache layer checks the catalog's
    // current answer before capping anything: a transient refresh failure
    // (transport error, 5xx) is answered like an unavailable Commerce and
    // allows creation temporarily, while an authenticated rejection or any
    // other refresh failure fails closed like the initial lookup does.
    if (organizationPlan && organizationPlan.entitlements !== 'suspended' && !selectedPlan) {
      try {
        selectedPlan = findPlan(await this.fetchPlanCatalog(baseUrl, requestConfig, true))
      } catch (error) {
        if (this.isTemporarilyUnavailable(error)) {
          this.logger.warn(
            `Commerce plan catalog refresh for organization ${organizationId} is unavailable (${this.unavailabilityReason(error)}); temporarily allowing Box creation`,
          )
          return { maxCreatedBoxes: undefined, isCacheable: false }
        }
        throw new BoxCreationAdmissionUnavailableError('Commerce plan service is unavailable')
      }
    }

    // A plan absent from the public catalog may be a negotiated subscription;
    // leave it unlimited until Commerce exposes its effective limit.
    if (organizationPlan && organizationPlan.entitlements !== 'suspended' && !selectedPlan) {
      this.logger.warn(
        `Organization ${organizationId} uses Commerce plan ${organizationPlan.planId}, which is absent from the public catalog; leaving Box creation unlimited`,
      )
      return { maxCreatedBoxes: undefined, isCacheable: false }
    }
    return { maxCreatedBoxes: selectedPlan?.concurrencyLimit ?? undefined, isCacheable: true }
  }

  // Different organizations can be limited by the same public catalog, so a
  // cold catalog also has its own singleflight rather than one per org. A
  // refresh skips the local and shared reads but still writes them; its lane is
  // separate so it never joins a load that would answer from a cache.
  private async fetchPlanCatalog(
    baseUrl: string,
    requestConfig: { timeout: number; headers: { authorization: string } },
    refresh = false,
  ): Promise<PublicPlan[]> {
    if (!refresh) {
      const local = this.localCatalogs.get(baseUrl)
      if (local) return local.map((plan) => ({ ...plan }))
    }

    const resolution = this.inFlightCatalogs.run(`${refresh ? 'refresh' : 'load'}:${baseUrl}`, () =>
      this.loadPlanCatalog(baseUrl, requestConfig, refresh),
    )
    return (await resolution).map((plan) => ({ ...plan }))
  }

  private async loadPlanCatalog(
    baseUrl: string,
    requestConfig: { timeout: number; headers: { authorization: string } },
    refresh = false,
  ): Promise<PublicPlan[]> {
    const cacheKey = `${COMMERCE_PLAN_CATALOG_CACHE_KEY_PREFIX}${encodeURIComponent(baseUrl)}`
    if (!refresh) {
      try {
        const cached = await this.withCacheTimeout(this.redis.get(cacheKey))
        if (cached) {
          const record: unknown = JSON.parse(cached)
          if (isRecord(record) && typeof record.expiresAt === 'number' && record.expiresAt > Date.now()) {
            const plans = this.parseCatalog(record.plans)
            this.localCatalogs.set(baseUrl, plans)
            return plans
          }
        }
      } catch {
        this.logger.warn(`Failed to read Commerce plan catalog cache for ${baseUrl}; falling back to Commerce`)
      }
    }

    const response = await axios.get<unknown>(`${baseUrl}/plan`, requestConfig)
    const plans = this.parseCatalog(response.data)
    this.localCatalogs.set(baseUrl, plans)
    const record = { plans, expiresAt: Date.now() + COMMERCE_PLAN_CATALOG_CACHE_TTL_SECONDS * 1_000 }
    try {
      await this.withCacheTimeout(
        this.redis.set(cacheKey, JSON.stringify(record), 'EX', COMMERCE_PLAN_CATALOG_CACHE_TTL_SECONDS),
      )
    } catch {
      this.logger.warn(`Failed to write Commerce plan catalog cache for ${baseUrl}`)
    }
    return plans
  }

  /**
   * A hung Redis operation never settles, so the surrounding catch — and the
   * singleflight lane sitting on top of it — would wait forever and hold
   * admission for every concurrent cold organization behind one dead
   * connection. The deadline turns a hang into an ordinary cache failure: a
   * read misses into Commerce, a write keeps the already-validated result.
   */
  private async withCacheTimeout<T>(operation: Promise<T>): Promise<T> {
    let timer: ReturnType<typeof setTimeout> | undefined
    const timeout = new Promise<never>((_, reject) => {
      timer = setTimeout(() => reject(new Error('Commerce cache operation timed out')), CACHE_TIMEOUT_MS)
    })
    try {
      return await Promise.race([operation, timeout])
    } finally {
      clearTimeout(timer)
    }
  }

  private isTemporarilyUnavailable(error: unknown): boolean {
    if (!isRecord(error)) {
      return false
    }

    const response = error.response
    if (response === undefined) {
      return true
    }
    return isRecord(response) && typeof response.status === 'number' && response.status >= 500 && response.status <= 599
  }

  private unavailabilityReason(error: unknown): string {
    if (!isRecord(error)) {
      return 'request failed'
    }

    const response = error.response
    if (isRecord(response) && typeof response.status === 'number') {
      return `HTTP ${response.status}`
    }
    return typeof error.code === 'string' ? error.code : 'transport failure'
  }

  private normalizeBaseUrl(rawBaseUrl: string): string {
    let parsed: URL
    try {
      parsed = new URL(rawBaseUrl)
    } catch {
      throw new BoxCreationAdmissionUnavailableError('Commerce API URL is invalid')
    }

    if (
      !['http:', 'https:'].includes(parsed.protocol) ||
      parsed.username ||
      parsed.password ||
      parsed.search ||
      parsed.hash
    ) {
      throw new BoxCreationAdmissionUnavailableError('Commerce API URL is invalid')
    }

    return rawBaseUrl.replace(/\/+$/, '')
  }

  private parseCatalog(value: unknown): PublicPlan[] {
    if (!Array.isArray(value) || value.length === 0) {
      throw new BoxCreationAdmissionUnavailableError('Commerce returned an empty or invalid plan catalog')
    }

    return value.map((candidate) => {
      if (!isRecord(candidate) || typeof candidate.id !== 'string' || candidate.id.length === 0) {
        throw new BoxCreationAdmissionUnavailableError('Commerce returned an invalid plan catalog')
      }

      const concurrencyLimit = candidate.concurrencyLimit
      if (
        concurrencyLimit !== null &&
        (typeof concurrencyLimit !== 'number' || !Number.isSafeInteger(concurrencyLimit) || concurrencyLimit < 0)
      ) {
        throw new BoxCreationAdmissionUnavailableError('Commerce returned an invalid box concurrency limit')
      }

      return { id: candidate.id, concurrencyLimit: concurrencyLimit as number | null }
    })
  }

  private parseOrganizationPlan(value: unknown): OrganizationPlan | undefined {
    if (!isRecord(value)) {
      throw new BoxCreationAdmissionUnavailableError('Commerce returned an invalid organization plan')
    }

    if (!Object.prototype.hasOwnProperty.call(value, 'plan')) {
      if (Object.keys(value).length === 0) {
        return undefined
      }
      throw new BoxCreationAdmissionUnavailableError('Commerce returned an invalid organization plan')
    }

    const plan = value.plan
    if (!isRecord(plan) || typeof plan.planId !== 'string' || plan.planId.length === 0) {
      throw new BoxCreationAdmissionUnavailableError('Commerce returned an invalid organization plan')
    }
    if (plan.entitlements !== undefined && !['active', 'suspended'].includes(plan.entitlements as string)) {
      throw new BoxCreationAdmissionUnavailableError('Commerce returned invalid organization entitlements')
    }

    return {
      planId: plan.planId,
      entitlements: plan.entitlements as OrganizationPlan['entitlements'],
    }
  }
}
