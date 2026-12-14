/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Injectable } from '@nestjs/common'
import { Runner } from '../entities/runner.entity'
import { TtlLruCache } from '../../common/utils/ttl-lru-cache.util'

// The capability report only feeds admission gates (nested virtualization,
// filestore mount support), whose freshness is already bounded by the 60s
// healthcheck staleness the callers enforce on `lastChecked`. A 3s local layer
// therefore adds at most 3s to the worst-case revocation window while turning
// a burst's per-create `cache: false` reads into one read per runner per
// replica. `invalidateRunnerCache` retires entries immediately on the replica
// that learns about a change; the other replicas catch up within the TTL.
// `RUNNER_CAPABILITY_CACHE_TTL_MS` overrides the window; 0 disables the cache
// as a kill-switch.
const CAPABILITY_CACHE_CAPACITY = 10_000
const DEFAULT_CAPABILITY_CACHE_TTL_MS = 3_000

function readCapabilityCacheTtlMs(): number {
  const raw = Number(process.env.RUNNER_CAPABILITY_CACHE_TTL_MS)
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

  async get(runnerId: string, loader: () => Promise<Runner | null>): Promise<Runner | null> {
    if (!this.cache) return loader()
    const cached = this.cache.get(runnerId)
    if (cached !== undefined) return cached === null ? null : this.copyReport(cached)

    // The promise identifies this runner's current read. A retired read may
    // finish, but it cannot fill the cache or remove a newer read.
    let pending = this.inFlight.get(runnerId)
    if (!pending) {
      pending = Promise.resolve().then(loader)
      this.inFlight.set(runnerId, pending)
    }
    try {
      const report = await pending
      if (this.inFlight.get(runnerId) === pending) this.cache.set(runnerId, report)
      return report === null ? null : this.copyReport(report)
    } finally {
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
