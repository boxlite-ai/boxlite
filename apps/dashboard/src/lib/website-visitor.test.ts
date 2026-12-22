// @vitest-environment jsdom
// @vitest-environment-options {"url": "https://app.boxlite.ai/"}
/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { afterEach, beforeEach, describe, expect, it } from 'vitest'
import { captureSignupEntry, clearSignupSource, takeSignupSource } from './signup-attribution'
import { captureWebsiteVisitor, takeWebsiteVisitor } from './website-visitor'

const visitor = '0190f3b2-7c1e-7a51-9e0b-5d2c3f4a6b7c'
const linkedFrom = (referrer: string) =>
  Object.defineProperty(document, 'referrer', { value: referrer, configurable: true })

describe('website visitor hand-off', () => {
  beforeEach(() => linkedFrom('https://boxlite.ai/pricing'))
  afterEach(() => {
    delete document.documentElement.dataset.consoleCapture
    takeWebsiteVisitor()
    clearSignupSource()
    window.history.replaceState(null, '', '/')
  })

  it('keeps the website ID for the tab once and strips it before auth reads the URL', () => {
    window.history.replaceState(null, '', `/dashboard?state=abc#bl_ph=${visitor}`)
    captureWebsiteVisitor()
    expect(window.location.href).toBe(`${window.location.origin}/dashboard?state=abc`)
    expect(takeWebsiteVisitor()).toBe(visitor)
    expect(takeWebsiteVisitor()).toBeUndefined()
  })

  it('leaves the referrer hand-off for signup attribution', () => {
    document.documentElement.dataset.consoleCapture = 'true'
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
})
