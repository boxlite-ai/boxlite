// @vitest-environment jsdom
// @vitest-environment-options {"url": "https://app.boxlite.ai/"}
/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { markJustLoggedOut } from './auth-session'
import { captureSignupEntry, clearSignupSource, takeSignupSource } from './signup-attribution'
import { captureWebsiteVisitor, takeWebsiteHubspotVisitor, takeWebsiteVisitor } from './website-visitor'

const visitor = '0190f3b2-7c1e-7a51-9e0b-5d2c3f4a6b7c'
const hutk = '0123456789abcdef0123456789abcdef'
const linkedFrom = (referrer: string) =>
  Object.defineProperty(document, 'referrer', { value: referrer, configurable: true })

describe('website visitor hand-off', () => {
  beforeEach(() => linkedFrom('https://boxlite.ai/pricing'))
  afterEach(() => {
    takeWebsiteVisitor()
    takeWebsiteHubspotVisitor('person', false)
    clearSignupSource()
    vi.useRealTimers()
    window.history.replaceState(null, '', '/')
  })

  it('forgets a held HubSpot visitor when the account signs out', () => {
    window.history.replaceState(null, '', `/#bl_hs=${hutk}`)
    captureWebsiteVisitor()
    takeWebsiteHubspotVisitor('person', undefined)
    markJustLoggedOut()
    expect(takeWebsiteHubspotVisitor('person', true)).toBeUndefined()
  })

  it('keeps the website ID for the tab once and strips it before auth reads the URL', () => {
    window.history.replaceState(null, '', `/dashboard?state=abc#bl_ph=${visitor}`)
    captureWebsiteVisitor()
    expect(window.location.href).toBe(`${window.location.origin}/dashboard?state=abc`)
    expect(takeWebsiteVisitor()).toBe(visitor)
    expect(takeWebsiteVisitor()).toBeUndefined()
  })

  it('leaves the referrer hand-off for signup attribution', () => {
    window.history.replaceState(null, '', `/#bl_ph=${visitor}&bl_referrer=news.ycombinator.com`)
    captureWebsiteVisitor()
    expect(window.location.hash).toBe('#bl_referrer=news.ycombinator.com')
    captureSignupEntry()
    expect(window.location.hash).toBe('')
    expect(takeSignupSource('person', true)).toMatchObject({ source: 'news.ycombinator.com', kind: 'referrer' })
    expect(takeWebsiteVisitor()).toBe(visitor)
  })

  it.each(['short', 'a'.repeat(65), '<script>', 'a1%20b2c3d4'])('drops a malformed ID %s', (id) => {
    window.history.replaceState(null, '', `/#bl_ph=${id}`)
    captureWebsiteVisitor()
    expect(window.location.hash).toBe('')
    expect(takeWebsiteVisitor()).toBeUndefined()
  })

  it.each([
    '',
    'https://mail.example/inbox',
    'https://x.proxy.boxlite.ai/',
    'http://boxlite.ai/',
    'https://evilboxlite.ai/',
  ])('strips but ignores a hand-off linked from %s', (referrer) => {
    linkedFrom(referrer)
    window.history.replaceState(null, '', `/#bl_ph=${visitor}`)
    captureWebsiteVisitor()
    expect(window.location.hash).toBe('')
    expect(takeWebsiteVisitor()).toBeUndefined()
  })

  it('ignores fragments that are not a visitor hand-off', () => {
    window.history.replaceState(null, '', '/dashboard#section')
    captureWebsiteVisitor()
    expect(window.location.hash).toBe('#section')
    expect(takeWebsiteVisitor()).toBeUndefined()
  })

  it('keeps the HubSpot token with or without a PostHog ID and leaves the referrer', () => {
    window.history.replaceState(null, '', `/#bl_hs=${hutk}&bl_referrer=t.co`)
    captureWebsiteVisitor()
    expect(window.location.hash).toBe('#bl_referrer=t.co')
    expect(takeWebsiteVisitor()).toBeUndefined()
    expect(takeWebsiteHubspotVisitor('person', true)).toBe(hutk)
    expect(takeWebsiteHubspotVisitor('person', true)).toBeUndefined()
  })

  it.each(['0123', 'G'.repeat(32), hutk.toUpperCase(), hutk + '0'])('drops a malformed HubSpot token %s', (value) => {
    window.history.replaceState(null, '', `/#bl_ph=${visitor}&bl_hs=${value}`)
    captureWebsiteVisitor()
    expect(window.location.hash).toBe('')
    expect(takeWebsiteVisitor()).toBe(visitor)
    expect(takeWebsiteHubspotVisitor('person', true)).toBeUndefined()
  })

  it('ignores a HubSpot token linked from another site', () => {
    linkedFrom('https://x.proxy.boxlite.ai/')
    window.history.replaceState(null, '', `/#bl_hs=${hutk}`)
    captureWebsiteVisitor()
    expect(window.location.hash).toBe('')
    expect(takeWebsiteHubspotVisitor('person', true)).toBeUndefined()
  })

  it('holds the HubSpot token for the first account while the decision is pending', () => {
    window.history.replaceState(null, '', `/#bl_hs=${hutk}`)
    captureWebsiteVisitor()
    expect(takeWebsiteHubspotVisitor('person', undefined)).toBeUndefined()
    expect(takeWebsiteHubspotVisitor('person', null)).toBeUndefined()
    expect(takeWebsiteHubspotVisitor('person', true)).toBe(hutk)
  })

  it('drops the HubSpot token for another account, a refusal or after the signup window', () => {
    vi.useFakeTimers()
    for (const [subject, allowed, wait] of [
      ['someone-else', true, 0],
      ['person', false, 0],
      ['person', true, 24 * 60 * 60 * 1000],
    ] as const) {
      window.history.replaceState(null, '', `/#bl_hs=${hutk}`)
      captureWebsiteVisitor()
      takeWebsiteHubspotVisitor('person', undefined)
      vi.advanceTimersByTime(wait)
      expect(takeWebsiteHubspotVisitor(subject, allowed)).toBeUndefined()
      expect(takeWebsiteHubspotVisitor('person', true)).toBeUndefined()
    }
  })
})
