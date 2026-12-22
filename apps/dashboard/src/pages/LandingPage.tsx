/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */
import { LegalDocumentLinks } from '@/components/LegalDocumentLinks'
import { useConfig } from '@/hooks/useConfig'
import LoadingFallback from '@/components/LoadingFallback'
import { Logo } from '@/assets/Logo'
import { AsciiButton } from '@/components/ascii'
import { RoutePath } from '@/enums/RoutePath'
import { getSignInIntent, prepareSignIn, safeReturnTo } from '@/lib/auth-session'
import { readReferralCode, REFERRAL_CODE_PARAM } from '@/lib/referral'
import { useCallback, useEffect, useRef, useState } from 'react'
import { useAuth } from 'react-oidc-context'
import { Navigate, useLocation } from 'react-router-dom'

const LandingPage: React.FC = () => {
  const { signinRedirect, removeUser, user, isAuthenticated, isLoading, error, activeNavigator } = useAuth()
  const location = useLocation()
  const { legal } = useConfig()
  const redirecting = useRef(false)
  const [intent] = useState(getSignInIntent)
  const [opening, setOpening] = useState(false)
  const [failure, setFailure] = useState(false)
  const errorCode = (error?.innerError as { error?: string } | undefined)?.error
  const cancelled = errorCode === 'access_denied'
  const params = new URLSearchParams(location.search)
  const returnTo =
    location.pathname === RoutePath.LANDING && params.has(REFERRAL_CODE_PARAM)
      ? `${RoutePath.DASHBOARD}?${REFERRAL_CODE_PARAM}=${readReferralCode(params) ?? ''}`
      : safeReturnTo(
          location.state?.returnTo ?? intent?.returnTo ?? location.pathname + location.search + location.hash,
        )

  const signIn = useCallback(
    async (chooseAccount = true) => {
      if (redirecting.current) return
      redirecting.current = true
      setOpening(true)
      setFailure(false)
      try {
        prepareSignIn(returnTo)
        if (user) await removeUser()
        // The context wrapper returns null on failure rather than rejecting.
        const result: unknown = await signinRedirect({
          ...(chooseAccount ? { prompt: 'login' } : {}),
          state: { returnTo },
        })
        if (result !== null) return
      } catch {
        // A failed navigation returns to the same manual recovery surface.
      }
      setFailure(true)
      redirecting.current = false
      setOpening(false)
    },
    [signinRedirect, removeUser, user, returnTo],
  )

  const automaticSignIn =
    !legal && !isLoading && !isAuthenticated && !error && !activeNavigator && !getSignInIntent() && !failure
  useEffect(() => {
    if (automaticSignIn) void signIn(false)
  }, [automaticSignIn, signIn])

  useEffect(() => {
    const restoreEntry = (event: PageTransitionEvent) => {
      if (!event.persisted) return
      redirecting.current = false
      setOpening(false)
    }
    window.addEventListener('pageshow', restoreEntry)
    return () => window.removeEventListener('pageshow', restoreEntry)
  }, [])

  if (opening || (!failure && !error && (isLoading || activeNavigator || automaticSignIn))) return <LoadingFallback />
  if (isAuthenticated && !error && !intent) return <Navigate to={returnTo} replace />

  return (
    <main className="flex min-h-svh items-center justify-center bg-background p-4 font-sans text-foreground">
      <div className="w-full max-w-[400px] rounded-surface border border-border bg-card p-6 text-center sm:p-8">
        <Logo decorative className="size-12" />
        <h1 className="mt-4 text-section font-bold">Sign in to BoxLite</h1>
        {intent?.signedOut && <p className="mt-2 text-body text-muted-foreground">You’re signed out.</p>}
        {(failure || (error && !cancelled)) && (
          <p role="alert" className="mt-4 text-body text-destructive-foreground">
            {errorCode === 'mock_auth_unavailable'
              ? 'Account switching requires the real sign-in service. This preview uses a test identity.'
              : 'We couldn’t sign you in. Please try again.'}
          </p>
        )}
        <AsciiButton variant="primary" onClick={() => void signIn(false)} className="mt-6 h-12 w-full">
          {legal ? 'Continue to BoxLite' : 'Sign in'}
        </AsciiButton>
        <AsciiButton
          variant="quiet"
          onClick={() => void signIn(true)}
          className="mt-2 h-12 w-full text-[color:var(--link)]"
        >
          Use another account
        </AsciiButton>
        {legal && (
          <p className="mt-4 text-body text-muted-foreground [&_a]:text-[color:var(--link)]">
            Review the <LegalDocumentLinks legal={legal} /> before continuing.
          </p>
        )}
      </div>
    </main>
  )
}
export default LandingPage
