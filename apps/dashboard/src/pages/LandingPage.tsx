/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */
import LoadingFallback from '@/components/LoadingFallback'
import { AccountEntryLayout } from '@/components/SetupLayout'
import { AsciiButton } from '@/components/ascii'
import { RoutePath } from '@/enums/RoutePath'
import {
  getSignInIntent,
  isLogoutReturn,
  leaveSignIn,
  openHostedSignIn,
  prepareSignIn,
  safeReturnTo,
} from '@/lib/auth-session'
import { readReferralCode, REFERRAL_CODE_PARAM } from '@/lib/referral'
import { useCallback, useEffect, useRef, useState } from 'react'
import { useAuth } from 'react-oidc-context'
import { Navigate, useLocation } from 'react-router-dom'

const LandingPage = ({ switchFailed = false }: { switchFailed?: boolean }) => {
  const { signinRedirect, removeUser, user, isAuthenticated, isLoading, error, activeNavigator } = useAuth()
  const location = useLocation()
  const redirecting = useRef(false)
  const intent = getSignInIntent()
  const [opening, setOpening] = useState(false)
  const [failure, setFailure] = useState(switchFailed)
  const cause = error?.innerError as { error?: string; error_description?: string; form?: unknown } | undefined
  // Policy denials and failed token requests can also report access_denied.
  const cancelled =
    error?.source === 'signinCallback' &&
    cause?.error === 'access_denied' &&
    !cause.form &&
    (!cause.error_description || cause.error_description === 'User did not authorize the request')
  const params = new URLSearchParams(location.search)
  const isAccountRoute = location.pathname === RoutePath.LANDING || location.pathname === RoutePath.LOGOUT
  const savedDestination = error || failure ? intent?.returnTo : undefined
  const returnTo =
    location.pathname === RoutePath.LANDING && params.has(REFERRAL_CODE_PARAM)
      ? `${RoutePath.DASHBOARD}?${REFERRAL_CODE_PARAM}=${readReferralCode(params) ?? ''}`
      : safeReturnTo(isAccountRoute ? savedDestination : location.pathname + location.search + location.hash)

  const signIn = useCallback(
    async (prompt?: 'login') => {
      if (redirecting.current) return
      redirecting.current = true
      setOpening(true)
      setFailure(false)
      try {
        prepareSignIn(returnTo)
        if (user) await removeUser()
        if ((await openHostedSignIn(signinRedirect, returnTo, prompt)) !== null) return
      } catch {
        // A failed navigation returns to the same manual recovery surface.
      }
      setFailure(true)
      redirecting.current = false
      setOpening(false)
    },
    [signinRedirect, removeUser, user, returnTo],
  )

  const pending = isLoading || activeNavigator || isLogoutReturn()
  const automaticSignIn = !pending && !isAuthenticated && !error && !failure && !opening
  const started = useRef(false)
  useEffect(() => {
    if (cancelled) {
      if (!redirecting.current) {
        redirecting.current = true
        leaveSignIn()
      }
    } else if (automaticSignIn && !started.current) {
      started.current = true
      void signIn(intent?.signedOut ? 'login' : undefined)
    }
  }, [automaticSignIn, cancelled, signIn, intent?.signedOut])

  if (opening || cancelled || (!failure && !error && pending)) return <LoadingFallback />
  if (!failure && !error) return isAuthenticated ? <Navigate to={returnTo} replace /> : <LoadingFallback />
  if (error?.source === 'signoutCallback') {
    return (
      <AccountEntryLayout
        size="compact"
        title="Sign-out couldn’t be confirmed"
        descriptionRole="alert"
        description="Your sign-in provider may still have an active session."
      >
        <a href={RoutePath.LOGOUT} className="block text-body underline underline-offset-4">
          Retry sign-out
        </a>
      </AccountEntryLayout>
    )
  }

  return (
    <AccountEntryLayout size="recovery" title="Sign in to BoxLite">
      <p role="alert" className="mt-4 text-body text-destructive-foreground">
        {cause?.error === 'mock_auth_unavailable'
          ? 'Account switching requires the real sign-in service. This preview uses a test identity.'
          : 'We couldn’t sign you in. Please try again.'}
      </p>
      <AsciiButton variant="primary" onClick={() => void signIn()} className="mt-6 h-12 w-full">
        Sign in
      </AsciiButton>
      <AsciiButton
        variant="quiet"
        onClick={() => void signIn('login')}
        className="mt-2 h-12 w-full text-[color:var(--link)]"
      >
        Use another account
      </AsciiButton>
    </AccountEntryLayout>
  )
}
export default LandingPage
