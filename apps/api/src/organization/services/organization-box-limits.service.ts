/* Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0 */

import { InjectRedis } from '@nestjs-modules/ioredis'
import { Injectable, Logger } from '@nestjs/common'
import axios from 'axios'
import { Redis } from 'ioredis'
import { TypedConfigService } from '../../config/typed-config.service'
import {
  MAX_NETWORK_PPS,
  MAX_SAFE_NETWORK_RATE_LIMIT,
  NetworkLimits,
  PerBoxLimits,
} from '../../box/services/per-box-limits'
import { WithInstrumentation } from '../../common/decorators/otel.decorator'
import { recordApiModuleCacheAccess } from '../../common/utils/cache-metrics.util'
import { TtlLruCache } from '../../common/utils/ttl-lru-cache.util'
import { Singleflight } from '../../common/utils/singleflight.util'

const DEFAULT_RESOURCE_LIMITS = { maxCpuPerBox: 4, maxMemoryPerBox: 8, maxDiskPerBox: 10 } as const
// v2 adds the network policy fields; a v1 record holds resources only.
const CACHE_KEY_PREFIX = 'commerce:box-resource-limits:v2:'
const CACHE_TTL_SECONDS = 30
const CACHE_TIMEOUT_MS = 1_000

type ResourceLimits = Pick<PerBoxLimits, 'maxCpuPerBox' | 'maxMemoryPerBox' | 'maxDiskPerBox'>
type NumericNetworkLimits = Required<Omit<NetworkLimits, 'networkPhase2Enabled'>>
type NumericNetworkLimit = keyof NumericNetworkLimits
export type ResolvedBoxLimits = PerBoxLimits & { unverified?: boolean; networkUnverified?: boolean }
const NETWORK_KEYS = [
  'maxNetTxKbpsPerBox',
  'maxNetRxKbpsPerBox',
  'maxNetBurstBytesPerBox',
  'maxNetTxPpsPerBox',
  'maxNetRxPpsPerBox',
  'maxNetActiveConnectionsPerBox',
  'maxNetNewCpsPerBox',
  'maxNetCpsBurstPerBox',
  'networkPhase2Enabled',
] as const satisfies (keyof NetworkLimits)[]

function networkLimitsOf(limits: NetworkLimits): NetworkLimits {
  return Object.fromEntries(NETWORK_KEYS.map((key) => [key, limits[key]]))
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function isPositiveSafeInt(value: unknown): value is number {
  return typeof value === 'number' && Number.isSafeInteger(value) && value > 0
}

function isNonNegativeSafeInt(value: unknown): value is number {
  return typeof value === 'number' && Number.isSafeInteger(value) && value >= 0
}

/** Resolves creation entitlements without persisting them over administrator quotas. */
@Injectable()
export class OrganizationBoxLimitsService {
  private readonly logger = new Logger(OrganizationBoxLimitsService.name)
  // Redis shares completed grants; concurrent misses are coalesced within this process.
  private readonly inFlightResolutions = new Singleflight()
  // Resource grants are more sensitive than soft box-count quota, so each
  // local and shared cache window stays at 30s. Concurrent cold reads
  // for one org share the Commerce loader; failures do not become cached grants.
  private readonly localLimits = new TtlLruCache<string, PerBoxLimits>(10_000, 30_000)

  constructor(
    private readonly configService: TypedConfigService,
    @InjectRedis() private readonly redis: Redis,
  ) {}

  /** The network policy of a Box that belongs to no organization yet (a warm pool Box). */
  configuredNetworkLimits(): Required<NetworkLimits> {
    return this.configService.get('boxLimits')
  }

  /**
   * Resources come from the administrator quota when one is set, otherwise
   * from Commerce. The network policy always comes from Commerce when it is
   * connected, whatever the resource quota says, because no administrator
   * column stores it. `unverified` keeps the resource rule (a request above
   * the default is refused as unavailable); `networkUnverified` refuses every
   * network-enabled request, since even an inherited limit cannot be trusted.
   */
  async resolve(
    organization: PerBoxLimits & { id: string },
    options?: { forCreation: true },
  ): Promise<ResolvedBoxLimits> {
    const { maxCpuPerBox, maxMemoryPerBox, maxDiskPerBox } = organization
    const resources: ResourceLimits = { maxCpuPerBox, maxMemoryPerBox, maxDiskPerBox }
    const resourcesOverridden = !this.hasDefaultLimits(resources)
    const configured = this.configuredNetworkLimits()
    const baseUrl = this.configService.get('billingApiUrl')?.trim()
    if (!baseUrl) return { ...resources, ...configured }

    try {
      const token = this.configService.get('usageExport.token')?.trim()
      if (!token) throw new Error('Commerce authentication is not configured')
      const url = new URL(baseUrl)
      if (!['http:', 'https:'].includes(url.protocol) || url.username || url.password || url.search || url.hash) {
        throw new Error('Invalid Commerce URL')
      }
      const cacheKey = `${CACHE_KEY_PREFIX}${encodeURIComponent(organization.id)}`
      const local = this.localLimits.get(organization.id)
      const grant =
        local ??
        (await this.inFlightResolutions.run(cacheKey, () =>
          this.resolveFromCacheOrCommerce(organization.id, cacheKey, baseUrl, token),
        ))
      // An administrator quota keeps its resources; the network policy is Commerce's either way.
      return resourcesOverridden ? { ...resources, ...networkLimitsOf(grant) } : { ...grant }
    } catch {
      // Never inherit the concurrency gate's fail-open policy for a paid resource grant.
      this.logger.warn(`Unable to verify subscription Box limits for organization ${organization.id}; using defaults`)
      const fallback: ResolvedBoxLimits = resourcesOverridden
        ? resources
        : options?.forCreation
          ? { ...resources, unverified: true }
          : resources
      return { ...fallback, ...configured, networkUnverified: true }
    }
  }

  // Only the three persisted quota columns decide whether resources are overridden.
  private hasDefaultLimits(limits: ResourceLimits): boolean {
    return (
      limits.maxCpuPerBox === DEFAULT_RESOURCE_LIMITS.maxCpuPerBox &&
      limits.maxMemoryPerBox === DEFAULT_RESOURCE_LIMITS.maxMemoryPerBox &&
      limits.maxDiskPerBox === DEFAULT_RESOURCE_LIMITS.maxDiskPerBox
    )
  }

  @WithInstrumentation('commerce.box_resource_limits_resolve')
  private async resolveFromCacheOrCommerce(
    organizationId: string,
    cacheKey: string,
    baseUrl: string,
    token: string,
  ): Promise<PerBoxLimits> {
    const cached = await this.getCachedLimits(cacheKey)
    if (cached) {
      // The L1 entry must not outlive the shared grant it came from: it dies
      // at the cache record's absolute expiry instead of opening a fresh
      // local TTL (which would serve a grant Commerce may already have
      // revoked).
      this.localLimits.setAbsolute(organizationId, cached.limits, cached.expiresAt)
      return cached.limits
    }

    const { data } = await axios.get<unknown>(
      `${baseUrl.replace(/\/+$/, '')}/organization/${encodeURIComponent(organizationId)}/plan`,
      { timeout: 2_000, maxRedirects: 0, headers: { authorization: `Bearer ${token}` } },
    )
    const limits = this.parseLimits(data) ?? this.defaultLimits()
    this.localLimits.set(organizationId, limits)
    await this.cacheLimits(cacheKey, limits)
    return limits
  }

  private defaultLimits(): PerBoxLimits {
    return { ...DEFAULT_RESOURCE_LIMITS, ...this.configuredNetworkLimits() }
  }

  @WithInstrumentation('commerce.box_resource_limits_cache_read')
  private async getCachedLimits(cacheKey: string): Promise<{ limits: PerBoxLimits; expiresAt: number } | undefined> {
    try {
      const cached = await this.withCacheTimeout(this.redis.get(cacheKey))
      if (cached === null) {
        recordApiModuleCacheAccess('commerce_box_resource_limits', 'miss')
        return undefined
      }
      const record: unknown = JSON.parse(cached)
      if (!isRecord(record) || typeof record.expiresAt !== 'number' || !Number.isSafeInteger(record.expiresAt)) {
        throw new Error('Invalid cached Box limits')
      }
      const limits = this.parseLimitValues(record.limits)
      if (record.expiresAt <= Date.now() || !limits) {
        recordApiModuleCacheAccess('commerce_box_resource_limits', 'miss')
        return undefined
      }
      recordApiModuleCacheAccess('commerce_box_resource_limits', 'hit')
      return { limits, expiresAt: record.expiresAt }
    } catch {
      recordApiModuleCacheAccess('commerce_box_resource_limits', 'miss')
      this.logger.warn(`Unable to read Box resource limit cache for ${cacheKey}; checking Commerce`)
      return undefined
    }
  }

  private async cacheLimits(cacheKey: string, limits: PerBoxLimits): Promise<void> {
    // A timed-out Redis write can finish later; absolute expiry prevents reviving an old grant.
    const record = { limits, expiresAt: Date.now() + CACHE_TTL_SECONDS * 1_000 }
    try {
      await this.withCacheTimeout(this.redis.set(cacheKey, JSON.stringify(record), 'EX', CACHE_TTL_SECONDS))
    } catch {
      this.logger.warn(`Unable to write Box resource limit cache for ${cacheKey}; keeping verified limits`)
    }
  }

  private async withCacheTimeout<T>(operation: Promise<T>): Promise<T> {
    let timer: ReturnType<typeof setTimeout> | undefined
    const timeout = new Promise<never>((_, reject) => {
      timer = setTimeout(() => reject(new Error('Box resource limit cache timed out')), CACHE_TIMEOUT_MS)
    })
    try {
      return await Promise.race([operation, timeout])
    } finally {
      clearTimeout(timer)
    }
  }

  private parseLimits(data: unknown): PerBoxLimits | undefined {
    if (!isRecord(data)) throw new Error('Invalid organization plan response')
    if (Object.keys(data).length === 0) return undefined
    const plan = data.plan
    if (!isRecord(plan)) throw new Error('Invalid organization plan')
    // Commerce owns eligibility; consume its effective grant without reinterpreting subscription metadata.
    // An older Commerce deployment has no resource grant yet.
    if (plan.perBoxLimits === undefined) return undefined
    return this.parseLimitValues(plan.perBoxLimits)
  }

  /**
   * A field Commerce leaves out falls back to the configured value. A field it
   * sends is taken as sent: 0 is a deliberate "unlimited", and anything
   * malformed is an error rather than a missing field.
   */
  private parseLimitValues(limits: unknown): PerBoxLimits {
    if (!isRecord(limits)) throw new Error('Invalid Box limits')
    const { maxCpuPerBox, maxMemoryPerBox, maxDiskPerBox } = limits
    if (!isPositiveSafeInt(maxCpuPerBox) || !isPositiveSafeInt(maxMemoryPerBox) || !isPositiveSafeInt(maxDiskPerBox)) {
      throw new Error('Invalid Box limit')
    }
    const defaults = this.configuredNetworkLimits()
    const numberOr = (key: NumericNetworkLimit): number => {
      const value = limits[key] === undefined ? defaults[key] : limits[key]
      if (typeof value !== 'number') throw new Error(`Invalid Box limit ${key}`)
      return value
    }
    const networkPhase2Enabled =
      limits.networkPhase2Enabled === undefined ? defaults.networkPhase2Enabled : limits.networkPhase2Enabled
    if (typeof networkPhase2Enabled !== 'boolean') throw new Error('Invalid Box limit networkPhase2Enabled')
    const network: NetworkLimits = {
      maxNetTxKbpsPerBox: numberOr('maxNetTxKbpsPerBox'),
      maxNetRxKbpsPerBox: numberOr('maxNetRxKbpsPerBox'),
      maxNetBurstBytesPerBox: numberOr('maxNetBurstBytesPerBox'),
      maxNetTxPpsPerBox: numberOr('maxNetTxPpsPerBox'),
      maxNetRxPpsPerBox: numberOr('maxNetRxPpsPerBox'),
      maxNetActiveConnectionsPerBox: numberOr('maxNetActiveConnectionsPerBox'),
      maxNetNewCpsPerBox: numberOr('maxNetNewCpsPerBox'),
      maxNetCpsBurstPerBox: numberOr('maxNetCpsBurstPerBox'),
      networkPhase2Enabled,
    }
    const ceilings: (keyof NumericNetworkLimits)[] = [
      'maxNetTxKbpsPerBox',
      'maxNetRxKbpsPerBox',
      'maxNetTxPpsPerBox',
      'maxNetRxPpsPerBox',
      'maxNetActiveConnectionsPerBox',
      'maxNetNewCpsPerBox',
    ]
    for (const key of ceilings) {
      if (!isNonNegativeSafeInt(network[key])) throw new Error(`Invalid Box limit ${key}`)
    }
    if (
      Math.max(network.maxNetTxKbpsPerBox, network.maxNetRxKbpsPerBox) > MAX_SAFE_NETWORK_RATE_LIMIT ||
      Math.max(network.maxNetTxPpsPerBox, network.maxNetRxPpsPerBox) > MAX_NETWORK_PPS
    ) {
      throw new Error('Box rate exceeds network backend capacity')
    }
    if (!isPositiveSafeInt(network.maxNetBurstBytesPerBox) || !isPositiveSafeInt(network.maxNetCpsBurstPerBox)) {
      throw new Error('Invalid Box network burst limit')
    }
    return { maxCpuPerBox, maxMemoryPerBox, maxDiskPerBox, ...network }
  }
}
