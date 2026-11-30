// @vitest-environment jsdom
/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import { captureSignupEntry, takeSignupSource } from './signup-attribution'
import { signupSourceLifetimeMs } from '../../../shared/signup-attribution'

beforeEach(() => {
  sessionStorage.clear()
  vi.useFakeTimers()
  vi.setSystemTime(new Date('2026-01-02T01:00:00Z'))
})
afterEach(() => {
  history.replaceState(null, '', '/')
  vi.useRealTimers()
})

function visit(path: string) {
  history.replaceState(null, '', path)
  captureSignupEntry()
}

it('keeps a tagged signup across login and refresh until delayed consent', () => {
  visit('/?utm_source=X&utm_content=readme&gclid=secret&plan=starter#bl_referrer=t.co')
  expect(location.search).toBe('?plan=starter')
  expect(location.hash).toBe('')
  expect(takeSignupSource('new-user', null)).toBeUndefined()
  visit('/?code=OIDC&state=opaque')
  expect(location.search).toBe('?code=OIDC&state=opaque')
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

it('leaves unrelated app routes intact and excludes URL-shaped or internal sources', () => {
  visit('/dashboard/ci?ref=main#section')
  expect(location.search + location.hash).toBe('?ref=main#section')
  visit('/?utm_source=https%3A%2F%2Fx.com#bl_referrer=signin.boxlite.ai')
  expect(takeSignupSource('a', true)).toBeUndefined()
})
