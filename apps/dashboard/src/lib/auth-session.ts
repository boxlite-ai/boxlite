/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */
import { clearSignupSource } from './signup-attribution'
import { RoutePath } from '@/enums/RoutePath'
import { CI_CALLBACK_PATH, clearCiConnectSession } from './ci-connect'
import { ORGANIZATION_SESSION_KEY } from './organization-session'
import { clearPendingPlanUpgrade } from './pending-plan-upgrade'

const SIGN_IN_INTENT_KEY = 'boxlite-just-logged-out'
const HOSTED_CONSOLE = 'https://app.boxlite.ai'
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
  // Only the fixed homepage navigation needs the Console origin to display confirmation.
  const policy = document.querySelector<HTMLMetaElement>('meta[name="referrer"]')
  const previous = policy?.content
  if (policy) policy.content = 'origin'
  try {
    window.location.replace('https://boxlite.ai/#signed-out')
  } finally {
    if (policy && previous !== undefined) policy.content = previous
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

// Reading never consumes intent: refresh, Back and StrictMode must remain manual.
export function getSignInIntent(): SignInIntent | null {
  try {
    const raw = sessionStorage.getItem(SIGN_IN_INTENT_KEY)
    if (!raw) return null
    if (raw === '1') return { signedOut: true, returnTo: RoutePath.DASHBOARD }
    const intent = JSON.parse(raw)
    return { signedOut: intent.signedOut === true, returnTo: safeReturnTo(intent.returnTo) }
  } catch {
    // A failed read must not authorize an automatic SSO redirect.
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
      signedOut: getSignInIntent()?.signedOut ?? false,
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
