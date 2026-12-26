/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */

/** Send directly to the regional endpoint. Capture v1 rejects redirects to another origin. */
export function posthogUpstream(host: string, target: 'api' | 'assets'): string {
  const base = host.trim().replace(/\/$/, '')
  const region = base.match(/^https:\/\/(us|eu)(?:-assets)?(?:\.i)?\.posthog\.com$/i)?.[1]?.toLowerCase()
  const cloud = region ?? (/^https:\/\/app\.posthog\.com$/i.test(base) ? 'us' : undefined)
  if (!cloud) return base
  return `https://${cloud}${target === 'assets' ? '-assets' : ''}.i.posthog.com`
}
