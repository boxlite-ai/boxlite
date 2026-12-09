import { safeNext, isProtected, isPublicPath } from './paths'
import { signState, verifyState } from './state'
import { signAccess } from '../proxy/gate'
import { verifyExpiring } from '../http/signed-token'
import { hostCookieName, setCookieValue, readCookie } from '../http/cookies'

it('resolves app-relative return paths and applies exact and wildcard route policies', () => {
  for (const [input, result] of [
    [undefined, '/'],
    ['dashboard', '/dashboard'],
    ['/inbox?filter=unread', '/inbox?filter=unread'],
    ['https://other.example.test', null],
    ['//other.example.test', null],
  ] as const) {
    expect(safeNext(input)).toBe(result)
  }
  expect(isProtected(['/account/*'], '/ACCOUNT')).toBe(true)
  expect(isProtected(['/account/*'], '/account/settings')).toBe(true)
  expect(isProtected(['/account/*'], '/accounting')).toBe(false)
  expect(isPublicPath(['/events/*'], '/events/order?new=1')).toBe(true)
  expect(isPublicPath(['/events/*'], '/manage')).toBe(false)
})
it('scopes signed state and access to their environment and expiry', () => {
  const state = {
    organization: 'org',
    app: 'portal',
    env: 'main',
    next: '/account',
    provider: 'github',
    vh: 'verifier',
  }
  const start = Date.parse('2026-05-01T12:00:00Z')
  const signed = signState('key', state, 600, start)
  expect(verifyState('key', signed, start + 599000)).toMatchObject(state)
  expect(verifyState('key', signed, start + 601000)).toBeNull()
  expect(verifyState('other', signed, start)).toBeNull()
  expect(verifyState('key', null, start)).toBeNull()
  const ticket = signAccess('key', 'env-one', 60)
  expect(verifyExpiring('key', 'app-access', ticket, '.')).toBe('env-one')
  expect(verifyExpiring('key', 'different-scope', ticket, '.')).toBeNull()
  expect(verifyExpiring('key', 'app-access', signAccess('key', 'env-one', -10), '.')).toBeNull()
  expect(verifyExpiring('key', 'app-access', 'malformed', '.')).toBeNull()
})
it('uses the correct cookie attributes for HTTP development and HTTPS sign-in callbacks', () => {
  expect(setCookieValue(false, hostCookieName('session', false), 'value', '/', 90, true)).toBe(
    'session=value; Path=/; HttpOnly; SameSite=Lax; Max-Age=90',
  )
  expect(setCookieValue(true, hostCookieName('session', true), 'value', '/', 90, true)).toBe(
    '__Host-session=value; Path=/; HttpOnly; SameSite=None; Max-Age=90; Secure',
  )
  expect(readCookie(new Headers({ cookie: 'language=en; session=value' }), 'session')).toBe('value')
  expect(readCookie(new Headers(), 'session')).toBeUndefined()
})
