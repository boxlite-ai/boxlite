/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import type { Box } from '../entities/box.entity'
import type { Job } from '../entities/job.entity'
import type { Runner } from '../entities/runner.entity'
import type { BoxNetworkRateLimit, EffectiveNetworkRateLimit } from '../services/per-box-limits'
import { hasNetworkRateLimitValues } from '../services/per-box-limits'

export const NETWORK_RATE_LIMIT_CAPABILITY = 'network-rate-limit'

export const NETWORK_RATE_LIMIT_UNSUPPORTED_MESSAGE =
  'Target runner does not support network rate limits (missing network-rate-limit capability)'

const RUNNER_RATE_LIMIT_FIELDS: (keyof EffectiveNetworkRateLimit)[] = [
  'txKbps',
  'rxKbps',
  'txBurstBytes',
  'rxBurstBytes',
  'txPps',
  'rxPps',
  'maxActiveConnections',
  'maxNewCps',
  'cpsBurst',
]

/** The complete policy trusted jobs carry to the Runner. Only enabled fields are sent. */
export function runnerNetworkRateLimit(
  limit: EffectiveNetworkRateLimit | null | undefined,
): EffectiveNetworkRateLimit | undefined {
  if (!limit) return undefined
  const wire: EffectiveNetworkRateLimit = {}
  for (const field of RUNNER_RATE_LIMIT_FIELDS) {
    const value = limit[field]
    if (value !== undefined && value > 0) wire[field] = value
  }
  return hasNetworkRateLimitValues(wire) ? wire : undefined
}

/**
 * The job fields that carry a policy to the Runner. The flag lets the Runner
 * tell a shaped job whose policy went missing from a job that never had one.
 */
export function networkRateLimitJobFields(
  limit: EffectiveNetworkRateLimit | null | undefined,
): { requiresNetworkRateLimit: true; networkRateLimit: EffectiveNetworkRateLimit } | Record<string, never> {
  const wire = runnerNetworkRateLimit(limit)
  return wire ? { requiresNetworkRateLimit: true, networkRateLimit: wire } : {}
}

/** The policy a Box currently enforces, or undefined when it is not shaped. */
export function effectiveNetworkRateLimit(
  stored: BoxNetworkRateLimit | null | undefined,
): EffectiveNetworkRateLimit | undefined {
  const effective = stored?.effective
  return hasNetworkRateLimitValues(effective) ? effective : undefined
}

export function hasEffectiveNetworkRateLimit(box: Pick<Box, 'networkRateLimit'>): boolean {
  return effectiveNetworkRateLimit(box.networkRateLimit) !== undefined
}

export function supportsNetworkRateLimit(runner: Pick<Runner, 'capabilities'>): boolean {
  return runner.capabilities?.includes(NETWORK_RATE_LIMIT_CAPABILITY) === true
}

function hasJobNetworkRateLimit(job: Pick<Job, 'payload'>): boolean {
  return jobRequiresNetworkRateLimit(job.payload)
}

/** Whether a Runner that declared `capabilities` may receive this job. */
export function claimableNetworkRateLimit(job: Pick<Job, 'payload'>, capabilities: string[]): boolean {
  if (!hasJobNetworkRateLimit(job)) return true
  return capabilities.includes(NETWORK_RATE_LIMIT_CAPABILITY)
}

// A job needs the capability when it carries a policy or the explicit marker;
// only a capable Runner can reject a missing required policy.
export function jobRequiresNetworkRateLimit(payload: string | null): boolean {
  if (payload === null) return false
  try {
    const parsed: unknown = JSON.parse(payload)
    if (typeof parsed !== 'object' || parsed === null) return false
    if ('requiresNetworkRateLimit' in parsed && parsed.requiresNetworkRateLimit === true) return true
    const limit: unknown = 'networkRateLimit' in parsed ? parsed.networkRateLimit : undefined
    return typeof limit === 'object' && limit !== null && hasNetworkRateLimitValues(limit as EffectiveNetworkRateLimit)
  } catch {
    return false
  }
}

// Only pass column expressions supplied by TypeORM or literal SQL here.
export function networkRateLimitSql(column: string): string {
  // Always return a boolean. NOT NULL would hide legacy jobs from old Runners.
  return `(CASE WHEN pg_input_is_valid(${column}, 'jsonb') THEN jsonb_path_exists(${column}::jsonb, '$ ? (@.requiresNetworkRateLimit == true || exists(@.networkRateLimit.* ? (@.type() == "number" && @ > 0)))') ELSE false END)`
}
