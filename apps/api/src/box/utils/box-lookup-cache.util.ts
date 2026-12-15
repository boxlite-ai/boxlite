/*
 * Copyright Daytona Platforms Inc.
 * SPDX-License-Identifier: AGPL-3.0
 */

export const BOX_LOOKUP_CACHE_TTL_MS = 10_000

/**
 * TTL of the exec-snapshot ordering fence (`box:exec-snapshot-wm:v1:<id>`).
 * The watermark stores the last accepted write-through timestamp and must
 * outlive the projection (10s) so delayed stale write-throughs stay rejected
 * after the projection expires; one hour covers offline-queue flushes and
 * retries, and self-cleans boxes that stop being written.
 */
export const SNAPSHOT_WATERMARK_TTL_MS = 3_600_000
export const BOX_ORG_ID_CACHE_TTL_MS = 60_000

type BoxLookupCacheKeyArgs = {
  organizationId?: string | null
  returnDestroyed?: boolean
}

export function boxLookupCacheKeyById(args: BoxLookupCacheKeyArgs & { id: string }): string {
  const organizationId = args.organizationId ?? 'none'
  const returnDestroyed = args.returnDestroyed ? 1 : 0
  return `box:lookup:by-id:org:${organizationId}:returnDestroyed:${returnDestroyed}:value:${args.id}`
}

export function boxLookupCacheKeyByName(args: BoxLookupCacheKeyArgs & { boxName: string }): string {
  const organizationId = args.organizationId ?? 'none'
  const returnDestroyed = args.returnDestroyed ? 1 : 0
  return `box:lookup:by-name:org:${organizationId}:returnDestroyed:${returnDestroyed}:value:${args.boxName}`
}

export function boxLookupCacheKeyByAuthToken(args: { authToken: string }): string {
  return `box:lookup:by-authToken:${args.authToken}`
}

type BoxOrgIdCacheKeyArgs = {
  organizationId?: string
}

export function boxOrgIdCacheKeyById(args: BoxOrgIdCacheKeyArgs & { id: string }): string {
  const organizationId = args.organizationId ?? 'none'
  return `box:orgId:by-id:org:${organizationId}:value:${args.id}`
}

export function boxOrgIdCacheKeyByName(args: BoxOrgIdCacheKeyArgs & { boxName: string }): string {
  const organizationId = args.organizationId ?? 'none'
  return `box:orgId:by-name:org:${organizationId}:value:${args.boxName}`
}
