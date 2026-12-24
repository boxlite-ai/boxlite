/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
const families: [family: string, pattern: RegExp][] = [
  ['boxlite', /^boxlite/i],
  ['python', /^(python|aiohttp|httpx)/i],
  ['node', /^(node|undici|axios|got|bun|deno)\b/i],
  ['go', /^go-http-client\//i],
  ['curl', /^curl\//i],
  ['browser', /^mozilla\//i],
]

/** Names the HTTP client from a fixed list, so analytics never receives the raw user agent. */
export function clientFamily(userAgent: string | undefined): string {
  if (!userAgent) return 'none'
  return families.find(([, pattern]) => pattern.test(userAgent))?.[0] ?? 'other'
}
