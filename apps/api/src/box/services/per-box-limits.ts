/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { BadRequestException, ServiceUnavailableException } from '@nestjs/common'

import { assertCpuAllocation } from '../utils/cpu-allocation'

// gvproxy uses a 100 ms byte bucket and a one-second packet bucket.
export const MAX_SAFE_NETWORK_RATE_LIMIT = 368_934_881_474_191
export const MAX_NETWORK_PPS = 4_611_686_018_427_387
export const DEFAULT_MAX_NET_TX_KBPS_PER_BOX = 100_000
export const DEFAULT_MAX_NET_RX_KBPS_PER_BOX = 200_000
export const DEFAULT_MAX_NET_BURST_BYTES_PER_BOX = 5_242_880 // 5 MiB
export const DEFAULT_MAX_NET_TX_PPS_PER_BOX = 15_000
export const DEFAULT_MAX_NET_RX_PPS_PER_BOX = 25_000
export const DEFAULT_MAX_NET_ACTIVE_CONNECTIONS_PER_BOX = 1_024
export const DEFAULT_MAX_NET_NEW_CPS_PER_BOX = 100
export const DEFAULT_MAX_NET_CPS_BURST_PER_BOX = 64

/** Organization ceilings for the network of one Box. Each value <= 0 means
 * "unlimited" and is not enforced. */
export interface NetworkLimits {
  maxNetTxKbpsPerBox?: number
  maxNetRxKbpsPerBox?: number
  /** One-time initial burst allowance per direction, in bytes. */
  maxNetBurstBytesPerBox?: number
  maxNetTxPpsPerBox?: number
  maxNetRxPpsPerBox?: number
  maxNetActiveConnectionsPerBox?: number
  maxNetNewCpsPerBox?: number
  /** Refillable new-connection burst allowance, in connections. */
  maxNetCpsBurstPerBox?: number
  /** Whether connection, CPS and PPS protection is enabled. Off by default. */
  networkPhase2Enabled?: boolean
}

/** Per-box resource ceilings carried on the organization (the "security
 * option" numbers). A value <= 0 means "unset" and is not enforced. */
export interface PerBoxLimits extends NetworkLimits {
  maxCpuPerBox: number
  maxMemoryPerBox: number
  maxDiskPerBox: number
}

/** The organization network policy an enabled Box is admitted against.
 * `networkUnverified` marks a Commerce-backed deployment that could neither
 * read a valid cache entry nor confirm the plan. */
export type NetworkPolicy = NetworkLimits & { networkUnverified?: boolean }

/** Bandwidth the caller may ask for, from the Box's point of view
 * (tx = guest -> internet, rx = internet -> guest). Zero or omitted inherits. */
export interface NetworkRateLimitRequest {
  txKbps?: number
  rxKbps?: number
}

/** The complete policy a Runner enforces. Only enabled fields are present. */
export interface EffectiveNetworkRateLimit {
  txKbps?: number
  rxKbps?: number
  txBurstBytes?: number
  rxBurstBytes?: number
  txPps?: number
  rxPps?: number
  maxActiveConnections?: number
  maxNewCps?: number
  cpsBurst?: number
}

/** The bandwidth a caller may read back. */
export interface PublicNetworkRateLimit {
  txKbps?: number
  rxKbps?: number
}

/** Stored on the Box. `requested` keeps the caller's explicit positive values
 * so a restore re-derives `effective` against the policy of that moment. */
export interface BoxNetworkRateLimit {
  requested: NetworkRateLimitRequest
  effective: EffectiveNetworkRateLimit
}

/** Compare allocations with the effective organization grant, in GiB for memory and disk. */
export function assertWithinPerBoxLimits(
  cpu: number,
  memoryGb: number,
  diskGb: number,
  limits: PerBoxLimits & { unverified?: boolean },
): void {
  const violations: string[] = []
  if (limits.maxCpuPerBox > 0 && cpu > limits.maxCpuPerBox) {
    violations.push(`cpu ${cpu} exceeds the per-box limit of ${limits.maxCpuPerBox}`)
  }
  if (limits.maxMemoryPerBox > 0 && memoryGb > limits.maxMemoryPerBox) {
    violations.push(`memory ${memoryGb}GB exceeds the per-box limit of ${limits.maxMemoryPerBox}GB`)
  }
  if (limits.maxDiskPerBox > 0 && diskGb > limits.maxDiskPerBox) {
    violations.push(`disk ${diskGb}GB exceeds the per-box limit of ${limits.maxDiskPerBox}GB`)
  }
  if (violations.length === 0) return assertCpuAllocation(cpu)
  if (limits.unverified) {
    throw new ServiceUnavailableException({
      message: 'Could not verify subscription Box limits',
      code: 'upstream_unavailable',
    })
  }
  throw new BadRequestException({
    message: `Requested resources exceed per-box limits: ${violations.join('; ')}`,
    code: 'invalid_argument',
  })
}

export function hasNetworkRateLimitValues(limit: EffectiveNetworkRateLimit | null | undefined): boolean {
  if (!limit) return false
  return Object.values(limit).some((value) => (value ?? 0) > 0)
}

/** The part of an effective policy a caller may see. */
export function publicNetworkRateLimit(
  limit: EffectiveNetworkRateLimit | null | undefined,
): PublicNetworkRateLimit | undefined {
  if (!limit) return undefined
  const pub: PublicNetworkRateLimit = {
    ...(limit.txKbps ? { txKbps: limit.txKbps } : {}),
    ...(limit.rxKbps ? { rxKbps: limit.rxKbps } : {}),
  }
  return Object.keys(pub).length > 0 ? pub : undefined
}

/** The stored form of a request: only explicit positive bandwidth; omitted and zero mean "inherit". */
export function requestedNetworkRateLimit(
  requested: NetworkRateLimitRequest | null | undefined,
): NetworkRateLimitRequest {
  const keep = (value: number | undefined): number | undefined =>
    value !== undefined && Number.isSafeInteger(value) && value > 0 ? value : undefined
  const txKbps = keep(requested?.txKbps)
  const rxKbps = keep(requested?.rxKbps)
  return {
    ...(txKbps !== undefined && { txKbps }),
    ...(rxKbps !== undefined && { rxKbps }),
  }
}

/** A policy value at or below zero means "unlimited" and is not sent. */
function positive(value: number | undefined): number | undefined {
  return value !== undefined && value > 0 ? value : undefined
}

/** Burst allowances are always configured, so a missing or non-positive one is a broken policy. */
function requiredPositive(value: number | undefined, name: string): number {
  if (value === undefined || !Number.isSafeInteger(value) || value <= 0) {
    throw new Error(`Invalid ${name} in the resolved network policy`)
  }
  return value
}

/**
 * Resolve the policy of one direction. An omitted or zero request inherits the
 * organization ceiling; a positive request at or below it tightens. Above the
 * ceiling the request is reported, and the caller decides whether that is a
 * rejection or a downgrade.
 */
function resolveBandwidth(
  requestedKbps: number | undefined,
  ceilingKbps: number | undefined,
): { kbps?: number; exceedsCeiling: boolean } {
  const limit = ceilingKbps ?? 0
  if (requestedKbps === undefined) return limit > 0 ? { kbps: limit, exceedsCeiling: false } : { exceedsCeiling: false }
  if (limit <= 0 || requestedKbps <= limit) return { kbps: requestedKbps, exceedsCeiling: false }
  return { kbps: limit, exceedsCeiling: true }
}

function resolveNetworkRateLimit(
  requested: NetworkRateLimitRequest | null | undefined,
  outboundEnabled: boolean,
  policy: NetworkPolicy,
  overCeiling: 'reject' | 'cap',
): BoxNetworkRateLimit | undefined {
  const request = requestedNetworkRateLimit(requested)
  if (!outboundEnabled) {
    if (request.txKbps !== undefined || request.rxKbps !== undefined) {
      throw new BadRequestException({
        message: 'advanced.network_rate_limit cannot be set when outbound network is disabled',
        code: 'invalid_argument',
      })
    }
    return undefined
  }
  if (policy.networkUnverified) {
    throw new ServiceUnavailableException({
      message: 'Could not verify the subscription network policy',
      code: 'upstream_unavailable',
    })
  }

  const tx = resolveBandwidth(request.txKbps, policy.maxNetTxKbpsPerBox)
  const rx = resolveBandwidth(request.rxKbps, policy.maxNetRxKbpsPerBox)
  if (overCeiling === 'reject' && (tx.exceedsCeiling || rx.exceedsCeiling)) {
    const violations = [
      ...(tx.exceedsCeiling ? [`tx_kbps ${request.txKbps} exceeds the per-box limit of ${tx.kbps}`] : []),
      ...(rx.exceedsCeiling ? [`rx_kbps ${request.rxKbps} exceeds the per-box limit of ${rx.kbps}`] : []),
    ]
    throw new BadRequestException({
      message: `Requested network rate limit exceeds per-box limits: ${violations.join('; ')}`,
      code: 'invalid_argument',
    })
  }

  const effective: EffectiveNetworkRateLimit = {}
  // The platform's one-time burst exists only where the direction is shaped.
  if (tx.kbps !== undefined || rx.kbps !== undefined) {
    const burstBytes = requiredPositive(
      policy.maxNetBurstBytesPerBox ?? DEFAULT_MAX_NET_BURST_BYTES_PER_BOX,
      'maxNetBurstBytesPerBox',
    )
    Object.assign(effective, {
      ...(tx.kbps !== undefined && { txKbps: tx.kbps, txBurstBytes: burstBytes }),
      ...(rx.kbps !== undefined && { rxKbps: rx.kbps, rxBurstBytes: burstBytes }),
    })
  }
  if (policy.networkPhase2Enabled === true) {
    // Taken from the organization policy only: the Runner never fills these in.
    Object.assign(effective, {
      ...(positive(policy.maxNetTxPpsPerBox) !== undefined && { txPps: policy.maxNetTxPpsPerBox }),
      ...(positive(policy.maxNetRxPpsPerBox) !== undefined && { rxPps: policy.maxNetRxPpsPerBox }),
      ...(positive(policy.maxNetActiveConnectionsPerBox) !== undefined && {
        maxActiveConnections: policy.maxNetActiveConnectionsPerBox,
      }),
      ...(positive(policy.maxNetNewCpsPerBox) !== undefined && {
        maxNewCps: policy.maxNetNewCpsPerBox,
        cpsBurst: requiredPositive(
          policy.maxNetCpsBurstPerBox ?? DEFAULT_MAX_NET_CPS_BURST_PER_BOX,
          'maxNetCpsBurstPerBox',
        ),
      }),
    })
  }
  return hasNetworkRateLimitValues(effective) ? { requested: request, effective } : undefined
}

/**
 * Policy of a new Box. A request above the organization ceiling is refused:
 * silently shaping below what was asked for is not a creation outcome.
 */
export function resolveCreatedNetworkRateLimit(
  requested: NetworkRateLimitRequest | null | undefined,
  outboundEnabled: boolean,
  policy: NetworkPolicy,
): BoxNetworkRateLimit | undefined {
  return resolveNetworkRateLimit(requested, outboundEnabled, policy, 'reject')
}

/**
 * Policy of a cold restore. The same request is re-derived against today's
 * organization policy. A lowered ceiling caps the restored Box per direction
 * while the original request is kept for a later restore under a higher one.
 */
export function resolveRestoredNetworkRateLimit(
  requested: NetworkRateLimitRequest | null | undefined,
  outboundEnabled: boolean,
  policy: NetworkPolicy,
): BoxNetworkRateLimit | undefined {
  return resolveNetworkRateLimit(requested, outboundEnabled, policy, 'cap')
}
