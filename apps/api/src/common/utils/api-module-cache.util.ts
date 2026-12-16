/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

const ORGANIZATION_OVERRIDES: Record<string, boolean> = {}

export function isEnableApiModuleCache(enabled: boolean, orgId: string | null = null): boolean {
  // hasOwn keeps values like "constructor" from resolving through
  // Object.prototype and silently enabling the cache.
  const override =
    orgId !== null && Object.hasOwn(ORGANIZATION_OVERRIDES, orgId) ? ORGANIZATION_OVERRIDES[orgId] : undefined
  return override ?? enabled === true
}
