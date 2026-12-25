/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { signupSourceLifetimeMs } from '../../../shared/signup-attribution'

// boxlite.ai links into the Console with `#bl_ph=<anonymous PostHog ID>` and, with marketing
// consent, `bl_hs=<HubSpot visitor token>`, optionally followed by `&bl_referrer=<host>`. The
// fragment never reaches a server or a Referer header.
const key = 'boxlite.website-visitor'
const hubspotKey = 'boxlite.website-hubspot-visitor'
const visitorId = /^[A-Za-z0-9-]{8,64}$/
const hubspotToken = /^[0-9a-f]{32}$/
type HubSpotEntry = { token: string; at: number; subject?: string }

/**
 * True when the page that linked here is the Console's parent domain, such as boxlite.ai for
 * app.boxlite.ai. A link from email, another site or a tenant preview could carry someone
 * else's ID, so its hand-off is ignored.
 */
function fromWebsite(): boolean {
  try {
    const { protocol, hostname } = new URL(document.referrer)
    const parent = window.location.hostname.split('.').slice(1).join('.')
    return protocol === 'https:' && parent.includes('.') && hostname === parent
  } catch {
    return false
  }
}

/**
 * Keeps the website's anonymous IDs for this tab and removes them from the URL. Called before
 * auth or the router reads the URL, and before signup attribution reads `#bl_referrer`.
 */
export function captureWebsiteVisitor() {
  const params = new URLSearchParams(window.location.hash.slice(1))
  if (!params.has('bl_ph') && !params.has('bl_hs')) return
  const id = params.get('bl_ph') ?? ''
  const token = params.get('bl_hs') ?? ''
  params.delete('bl_ph')
  params.delete('bl_hs')
  const url = new URL(window.location.href)
  url.hash = params.size ? '#' + params.toString() : ''
  try {
    window.history.replaceState(window.history.state, '', url)
    if (!fromWebsite()) return
    if (visitorId.test(id)) window.sessionStorage.setItem(key, id)
    if (hubspotToken.test(token)) {
      const entry: HubSpotEntry = { token, at: Date.now() }
      window.sessionStorage.setItem(hubspotKey, JSON.stringify(entry))
    }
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

export function clearWebsiteHubspotVisitor() {
  try {
    window.sessionStorage.removeItem(hubspotKey)
  } catch {
    // Browsers can disable tab storage.
  }
}

/**
 * Returns the website's HubSpot visitor token once the organization allows signup attribution,
 * like `takeSignupSource`: a pending decision binds it to the first account that signs in, and a
 * refusal, another account or the signup window passing drops it.
 */
export function takeWebsiteHubspotVisitor(subject: string, allowed: boolean | null | undefined): string | undefined {
  try {
    const raw = window.sessionStorage.getItem(hubspotKey)
    if (!raw) return
    const entry: HubSpotEntry = JSON.parse(raw)
    const age = Date.now() - entry.at
    const expired = !Number.isFinite(age) || age < 0 || age >= signupSourceLifetimeMs
    if (
      expired ||
      !hubspotToken.test(entry.token) ||
      allowed === false ||
      (entry.subject && entry.subject !== subject)
    ) {
      clearWebsiteHubspotVisitor()
      return
    }
    if (!allowed) {
      if (!entry.subject) window.sessionStorage.setItem(hubspotKey, JSON.stringify({ ...entry, subject }))
      return
    }
    window.sessionStorage.removeItem(hubspotKey)
    return entry.token
  } catch {
    clearWebsiteHubspotVisitor()
  }
}
