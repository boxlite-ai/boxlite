/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */

// boxlite.ai links into the Console with `#bl_ph=<anonymous PostHog ID>`, optionally followed by
// `&bl_referrer=<host>`. The fragment never reaches a server or a Referer header.
const key = 'boxlite.website-visitor'
const visitorId = /^[A-Za-z0-9-]{8,64}$/

/**
 * Keeps the website's anonymous ID for this tab and removes it from the URL. Called before auth
 * or the router reads the URL, and before signup attribution reads `#bl_referrer`.
 */
export function captureWebsiteVisitor() {
  if (!window.location.hash.startsWith('#bl_ph=')) return
  const params = new URLSearchParams(window.location.hash.slice(1))
  const id = params.get('bl_ph') ?? ''
  params.delete('bl_ph')
  const url = new URL(window.location.href)
  url.hash = params.size ? '#' + params.toString() : ''
  try {
    window.history.replaceState(window.history.state, '', url)
    if (visitorId.test(id)) window.sessionStorage.setItem(key, id)
  } catch {
    // Browsers can disable tab storage; the visit then stays unlinked.
  }
}

/** Returns the website's anonymous ID once, then forgets it. */
export function takeWebsiteVisitor(): string | undefined {
  try {
    const id = window.sessionStorage.getItem(key) ?? undefined
    window.sessionStorage.removeItem(key)
    return id && visitorId.test(id) ? id : undefined
  } catch {
    return undefined
  }
}
