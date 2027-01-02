/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Injectable } from '@nestjs/common'
import { Runner } from '../entities/runner.entity'
import { TtlLruCache } from '../../common/utils/ttl-lru-cache.util'
import { startFlightWait, trackFlight } from '../../common/utils/singleflight.util'

// `invalidateRunnerCache` retires entries on the replica that learns about a
// change; other replicas serve their cached report until the TTL expires,
// independently of runnerInfo's heartbeat age check. The TTL knob is an
// env-only deployment lever parsed ahead of TypedConfigService — adapters are
// built through ModuleRef.create and directly in unit tests, so the value is
// read at construction. `0` disables the cache as a kill-switch, and any
// other unusable value — including empty and whitespace-only strings, which
// Number() would fold to 0 — falls back to the default instead of silently
// disabling the cache.
const CAPABILITY_CACHE_CAPACITY = 10_000
const DEFAULT_CAPABILITY_CACHE_TTL_MS = 3_000

function readCapabilityCacheTtlMs(): number {
  const rawValue = process.env.RUNNER_CAPABILITY_CACHE_TTL_MS?.trim()
  if (!rawValue) return DEFAULT_CAPABILITY_CACHE_TTL_MS
  const raw = Number(rawValue)
  return Number.isSafeInteger(raw) && raw >= 0 ? raw : DEFAULT_CAPABILITY_CACHE_TTL_MS
}

/**
 * Process-local short-TTL cache for the v2 runner healthcheck report, with
 * singleflighted misses. RunnerAdapterV2 instances are created per dispatch,
 * so the cache must live on this leaf singleton — injecting RunnerService
 * here would be circular, and instance fields would never hit.
 */
@Injectable()
export class RunnerCapabilityCacheService {
  private readonly ttlMs = readCapabilityCacheTtlMs()
  private readonly cache: TtlLruCache<string, Runner | null> | undefined =
    this.ttlMs > 0 ? new TtlLruCache<string, Runner | null>(CAPABILITY_CACHE_CAPACITY, this.ttlMs) : undefined
  private readonly inFlight = new Map<string, Promise<Runner | null>>()

  async get(runnerId: string, loader: () => Promise<Runner | null>, signal?: AbortSignal): Promise<Runner | null> {
    if (!this.cache) return loader()
    const cached = this.cache.get(runnerId)
    if (cached !== undefined) return cached === null ? null : this.copyReport(cached)

    // The promise identifies this runner's current read. A retired read may
    // finish, but it cannot fill the cache or remove a newer read.
    let pending = this.inFlight.get(runnerId)
    const wait = pending && startFlightWait('box.runner_capability_sf_wait', pending)
    const onTimeout = wait && signal ? () => wait.finish('timeout') : undefined
    if (!pending) {
      pending = Promise.resolve().then(loader)
      this.inFlight.set(runnerId, trackFlight(pending))
    } else if (onTimeout) {
      // The discovery deadline belongs to this caller. The shared read can
      // still serve other callers and populate the cache after it expires.
      if (signal.aborted) onTimeout()
      else signal.addEventListener('abort', onTimeout, { once: true })
    }
    try {
      const report = await pending
      wait?.finish()
      if (this.inFlight.get(runnerId) === pending) this.cache.set(runnerId, report)
      return report === null ? null : this.copyReport(report)
    } catch (error) {
      wait?.finish('error')
      throw error
    } finally {
      if (onTimeout) signal.removeEventListener('abort', onTimeout)
      if (this.inFlight.get(runnerId) === pending) this.inFlight.delete(runnerId)
    }
  }

  invalidate(runnerId: string): void {
    this.inFlight.delete(runnerId)
    this.cache?.delete(runnerId)
  }

  // Callers must not be able to corrupt the cached entry through the value
  // they receive, so every nested reference is copied too.
  private copyReport(report: Runner): Runner {
    return {
      ...report,
      capabilities: report.capabilities ? [...report.capabilities] : report.capabilities,
      serviceHealth: report.serviceHealth ? report.serviceHealth.map((info) => ({ ...info })) : report.serviceHealth,
      dataDiskRef: report.dataDiskRef ? { ...report.dataDiskRef } : report.dataDiskRef,
    }
  }
}
