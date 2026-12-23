/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */
import type { AuthContextProps } from 'react-oidc-context'
import { clearSignupSource } from './signup-attribution'
import { RoutePath } from '@/enums/RoutePath'
import { CI_CALLBACK_PATH, clearCiConnectSession } from './ci-connect'
import { ORGANIZATION_SESSION_KEY } from './organization-session'
import { clearPendingPlanUpgrade } from './pending-plan-upgrade'

const SIGN_IN_INTENT_KEY = 'boxlite-just-logged-out'
const HOSTED_CONSOLE = 'https://app.boxlite.ai'
const HOMEPAGE = 'https://boxlite.ai/'
const LOGOUT_STATE = 'return-to-homepage'
type SignInIntent = { signedOut: boolean; returnTo: string }

export function logoutRequest(idToken?: string) {
  return {
    id_token_hint: idToken,
    ...(window.location.origin === HOSTED_CONSOLE ? { state: LOGOUT_STATE } : {}),
  }
}

// The provider initializes the user before it finishes validating a logout return.
export function isLogoutReturn(): boolean {
  const { origin, pathname, search } = window.location
  if (origin !== HOSTED_CONSOLE || pathname !== RoutePath.LANDING || !getSignInIntent()?.signedOut) return false
  const params = new URLSearchParams(search)
  return !window.location.hash && params.size === 1 && Boolean(params.get('state'))
}

export function finishLogout(response?: { userState: unknown }) {
  if (!isLogoutReturn() || response?.userState !== LOGOUT_STATE) throw new Error('Unexpected sign-out response')
  window.location.replace(HOMEPAGE)
}

export function leaveSignIn() {
  try {
    // Cancelling abandons the destination, not the requirement to authenticate again.
    if (readSignInIntent()?.signedOut) prepareSignIn(RoutePath.DASHBOARD)
    else sessionStorage.removeItem(SIGN_IN_INTENT_KEY)
  } catch {
    // The browser can revoke storage access while the provider is open.
  }
  window.location.replace(HOMEPAGE)
}

// Only the history entry that launched hosted sign-in should intercept Back.
export function isSignInEntry(): boolean {
  return window.history.state?.boxliteSignIn === true
}

export function isSignInHistoryReturn(): boolean {
  if (!isSignInEntry()) return false
  const navigation = performance.getEntriesByType?.('navigation')[0] as PerformanceNavigationTiming | undefined
  return navigation?.type === 'back_forward'
}

export async function openHostedSignIn(
  redirect: AuthContextProps['signinRedirect'],
  returnTo: string,
  prompt?: 'login',
) {
  const previous = window.history.state
  window.history.replaceState({ ...previous, boxliteSignIn: true }, '')
  // The wrapper returns null on failure. A rejected request also leaves the user here.
  let result: unknown = null
  try {
    result = await redirect({ ...(prompt && { prompt }), state: { returnTo } })
    return result
  } finally {
    if (result === null) window.history.replaceState(previous, '')
  }
}

export function safeReturnTo(value: unknown): string {
  if (
    typeof value !== 'string' ||
    value.includes('\\') ||
    [...value].some((character) => character.charCodeAt(0) <= 32) ||
    value.startsWith('//')
  )
    return RoutePath.DASHBOARD
  try {
    const url = new URL(value, window.location.origin)
    if (url.origin === window.location.origin && url.pathname === CI_CALLBACK_PATH) return CI_CALLBACK_PATH
    if (
      url.origin === window.location.origin &&
      (url.pathname === RoutePath.DASHBOARD || url.pathname.startsWith(`${RoutePath.DASHBOARD}/`))
    ) {
      return url.pathname + url.search + url.hash
    }
  } catch {
    /* An invalid destination returns to the Console home. */
  }
  return RoutePath.DASHBOARD
}

function readSignInIntent(): SignInIntent | null {
  const raw = sessionStorage.getItem(SIGN_IN_INTENT_KEY)
  if (!raw) return null
  try {
    const intent = JSON.parse(raw)
    if (typeof intent?.signedOut === 'boolean') {
      return { signedOut: intent.signedOut, returnTo: safeReturnTo(intent.returnTo) }
    }
  } catch {
    // Treat damaged records like the original "1" marker and require provider login.
  }
  return { signedOut: true, returnTo: RoutePath.DASHBOARD }
}

export function getSignInIntent(): SignInIntent | null {
  try {
    return readSignInIntent()
  } catch {
    // Rendering can fall back to a safe path. Starting a request requires a successful read.
    return { signedOut: false, returnTo: RoutePath.DASHBOARD }
  }
}

export function markJustLoggedOut(returnTo?: unknown) {
  clearSignupSource()
  clearPendingPlanUpgrade()
  sessionStorage.setItem(SIGN_IN_INTENT_KEY, JSON.stringify({ signedOut: true, returnTo: safeReturnTo(returnTo) }))
  sessionStorage.removeItem(ORGANIZATION_SESSION_KEY)
  clearCiConnectSession()
}

export function prepareSignIn(returnTo: unknown) {
  sessionStorage.setItem(
    SIGN_IN_INTENT_KEY,
    JSON.stringify({
      signedOut: readSignInIntent()?.signedOut ?? false,
      returnTo: safeReturnTo(returnTo),
    }),
  )
}

export function completeSignIn() {
  // Silent renewal has no interactive intent and keeps its organization selection.
  if (getSignInIntent()) sessionStorage.removeItem(ORGANIZATION_SESSION_KEY)
  sessionStorage.removeItem(SIGN_IN_INTENT_KEY)
}

export function accountSwitchPath(returnTo?: string): string {
  return `${RoutePath.LOGOUT}?switch=1&returnTo=${encodeURIComponent(safeReturnTo(returnTo))}`
}
