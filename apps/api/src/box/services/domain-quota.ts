/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

export function domainQuota(used: number, limit: number) {
  return { used, limit, remaining: Math.max(0, limit - used) }
}
