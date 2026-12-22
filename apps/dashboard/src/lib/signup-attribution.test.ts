// @vitest-environment jsdom
/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import { captureSignupEntry, takeSignupSource } from './signup-attribution'
import { signupSourceLifetimeMs } from '../../../shared/signup-attribution'

beforeEach(() => {
  document.documentElement.dataset.consoleCapture = 'true'
  sessionStorage.clear()
  vi.useFakeTimers()
  vi.setSystemTime(new Date('2026-01-02T01:00:00Z'))
})
afterEach(() => {
  delete document.documentElement.dataset.consoleCapture
  vi.restoreAllMocks()
  window.history.replaceState(null, '', '/')
  vi.useRealTimers()
})

function visit(path: string) {
  window.history.replaceState(null, '', path)
  captureSignupEntry()
}

it.each(['false', 'TRUE', undefined])('cleans signup URLs without storing a source with rollout %s', (marker) => {
  if (marker === undefined) delete document.documentElement.dataset.consoleCapture
  else document.documentElement.dataset.consoleCapture = marker
  visit('/?utm_source=docs&code=OIDC&state=opaque#bl_referrer=x.com')
  expect(window.location.search).toBe('?code=OIDC&state=opaque')
  expect(window.location.hash).toBe('')
  expect(sessionStorage.length).toBe(0)
})

it('clears pending signup attribution on a paused non-entry page and at sign-in', () => {
  visit('/?ref=docs')
  document.documentElement.dataset.consoleCapture = 'false'
  visit('/dashboard/ci?ref=main')
  expect(window.location.search).toBe('?ref=main')
  expect(sessionStorage.length).toBe(0)
  document.documentElement.dataset.consoleCapture = 'true'
  visit('/?ref=docs')
  delete document.documentElement.dataset.consoleCapture
  expect(takeSignupSource('user', true)).toBeUndefined()
  expect(sessionStorage.length).toBe(0)
})

it('ignores credential-shaped signup sources and campaign labels', () => {
  visit('/?utm_source=blk_live_secret&ref=docs&utm_campaign=blt_private')
  const entry = takeSignupSource('user', true)
  expect(entry?.source).toBe('docs')
  expect(entry?.campaign).toBeUndefined()
})

it('keeps a tagged signup across login and refresh until the preference loads', () => {
  visit('/?utm_source=X&utm_content=readme&gclid=secret&plan=starter#bl_referrer=t.co')
  expect(window.location.search).toBe('?plan=starter')
  expect(window.location.hash).toBe('')
  expect(takeSignupSource('new-user', null)).toBeUndefined()
  visit('/?code=OIDC&state=opaque')
  expect(window.location.search).toBe('?code=OIDC&state=opaque')
  vi.advanceTimersByTime(signupSourceLifetimeMs - 1)
  expect(takeSignupSource('new-user', true)).toEqual({
    source: 'x',
    kind: 'utm',
    content: 'readme',
    enteredAt: '2026-01-02T01:00:00.000Z',
  })
  expect(takeSignupSource('new-user', true)).toBeUndefined()
})

it.each(['x.com', 't.co'])('accepts the observed host %s from an untagged visit', (host) => {
  visit('/#bl_referrer=' + host)
  expect(takeSignupSource('user', true)).toMatchObject({ kind: 'referrer', source: host })
})

it('drops expired evidence, a refused grant, and a candidate bound to a different account', () => {
  visit('/?ref=docs')
  vi.advanceTimersByTime(signupSourceLifetimeMs)
  expect(takeSignupSource('a', true)).toBeUndefined()
  visit('/?ref=docs')
  expect(takeSignupSource('a', false)).toBeUndefined()
  expect(takeSignupSource('a', true)).toBeUndefined()
  visit('/?ref=docs')
  expect(takeSignupSource('a', null)).toBeUndefined()
  expect(takeSignupSource('b', true)).toBeUndefined()
})

it('keeps only the direct browser referrer hostname until the preference loads', () => {
  const referrer = vi.spyOn(document, 'referrer', 'get').mockReturnValue('https://x.com/post/123?click=private')
  visit('/dashboard/boxes')
  expect(takeSignupSource('user', null)).toBeUndefined()
  referrer.mockReturnValue('https://search.example/')
  visit('/')
  expect(takeSignupSource('user', true)).toEqual({
    source: 'x.com',
    kind: 'referrer',
    enteredAt: '2026-01-02T01:00:00.000Z',
  })
  expect(takeSignupSource('user', true)).toBeUndefined()
})

it.each([
  ['/?utm_source=campaign&ref=partner#bl_referrer=search.example', 'campaign', 'utm'],
  ['/?ref=partner#bl_referrer=search.example', 'partner', 'ref'],
  ['/#bl_referrer=search.example', 'search.example', 'referrer'],
  ['/#bl_referrer=app.boxlite.ai', 't.co', 'referrer'],
])('resolves %s before using the direct browser referrer', (path, source, kind) => {
  vi.spyOn(document, 'referrer', 'get').mockReturnValue('https://t.co/short')
  visit(path)
  expect(takeSignupSource('user', true)).toMatchObject({ source, kind })
})

it.each([
  ['/', ''],
  ['/', 'https://boxlite.ai/'],
  ['/', 'https://auth.dev.boxlite.ai/login'],
  ['/', 'chrome-extension://external.example/index'],
  ['/?code=oidc&state=opaque', 'https://login.example/'],
])('ignores an ineligible browser referrer on %s from %s', (path, referrer) => {
  vi.spyOn(document, 'referrer', 'get').mockReturnValue(referrer)
  visit(path)
  expect(takeSignupSource('user', true)).toBeUndefined()
})

it('leaves unrelated app routes intact and excludes URL-shaped or internal sources', () => {
  visit('/dashboard/ci?ref=main#section')
  expect(window.location.search + window.location.hash).toBe('?ref=main#section')
  visit('/?utm_source=https%3A%2F%2Fx.com#bl_referrer=signin.boxlite.ai')
  expect(takeSignupSource('a', true)).toBeUndefined()
})
