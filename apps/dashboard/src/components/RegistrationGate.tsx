/*
 * Copyright BoxLite AI, 2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { useEffect, useRef, useState, type ReactNode } from 'react'
import { useQuery } from '@tanstack/react-query'
import { useAuth } from 'react-oidc-context'
import { Navigate, useLocation, useNavigate } from 'react-router-dom'
import { RegistrationEmailError, RegistrationError } from '@/api/errors'
import { useApi } from '@/hooks/useApi'
import { useConfig } from '@/hooks/useConfig'
import { readReferralCode, REFERRAL_CODE_HEADER, REFERRAL_CODE_PARAM } from '@/lib/referral'
import { SetupLayout } from './SetupLayout'
import LoadingFallback from './LoadingFallback'
import { Turnstile } from './Turnstile'
import { Button } from './ui/button'

export function RegistrationGate({ children }: { children: ReactNode }) {
  const api = useApi()
  const { turnstile } = useConfig()
  const { user } = useAuth()
  const location = useLocation()
  const navigate = useNavigate()
  const params = new URLSearchParams(location.search)
  const hasReferral = params.has(REFERRAL_CODE_PARAM)
  const referralCode = readReferralCode(params)
  const malformedReferral = hasReferral && !referralCode
  params.delete(REFERRAL_CODE_PARAM)
  const withoutReferral = { pathname: location.pathname, search: params.toString(), hash: location.hash }

  const [token, setToken] = useState<string | null>(null)
  const [registrationFailure, setRegistrationFailure] = useState<{ message: string; code?: string } | null>(null)
  const [emailError, setEmailError] = useState<RegistrationEmailError | null>(null)
  const [challenge, setChallenge] = useState(0)
  const [submitting, setSubmitting] = useState(false)
  const [admitted, setAdmitted] = useState(false)
  const pending = useRef(false)
  const confirmedReferral = useRef<string | undefined>(undefined)
  const requiresAccountCheck = Boolean(turnstile?.sitekey || hasReferral)
  const account = useQuery({
    queryKey: ['users', 'registration', user?.profile.sub, ...(referralCode ? [referralCode] : [])],
    enabled: requiresAccountCheck && !malformedReferral,
    queryFn: async ({ signal }) => {
      const code = referralCode === confirmedReferral.current ? undefined : referralCode
      const { data } = await api.userApi.getAuthenticatedUser({
        signal,
        timeout: 10_000,
        ...(code && { headers: { [REFERRAL_CODE_HEADER]: code } }),
      })
      if (code) confirmedReferral.current = code
      return data
    },
    retry: false,
    placeholderData: undefined,
    refetchOnWindowFocus: false,
    staleTime: 0,
  })
  const accountError = account.error instanceof RegistrationError ? account.error : undefined
  const needsRegistration = Boolean(turnstile?.sitekey && accountError?.code === 'registration_required')
  const accountConfirmed = account.isSuccess && account.isFetchedAfterMount
  const referralRejected =
    malformedReferral ||
    (hasReferral &&
      (accountError?.code === 'invalid_referral_code' || registrationFailure?.code === 'invalid_referral_code'))

  useEffect(() => {
    if (needsRegistration) setAdmitted(false)
    else if (accountConfirmed) setAdmitted(true)
  }, [needsRegistration, accountConfirmed])

  async function register() {
    if (!token || pending.current) return
    pending.current = true
    setSubmitting(true)
    setRegistrationFailure(null)
    try {
      await api.register(token, referralCode)
      confirmedReferral.current = referralCode
      await account.refetch()
    } catch (error) {
      if (error instanceof RegistrationEmailError) {
        setEmailError(error)
      } else if (error instanceof RegistrationError) {
        setRegistrationFailure(error)
      } else {
        // A lost response can follow a committed registration. Read before asking for another challenge.
        const result = await account.refetch()
        if (!result.isSuccess)
          setRegistrationFailure({ message: 'Registration could not be confirmed. Please try again.' })
      }
    } finally {
      setToken(null)
      setChallenge((value) => value + 1)
      pending.current = false
      setSubmitting(false)
    }
  }

  if (!requiresAccountCheck) return children
  if (emailError) throw emailError
  if (account.error instanceof RegistrationEmailError) throw account.error
  if (hasReferral && accountConfirmed) return <Navigate to={withoutReferral} replace />
  // Background revalidation must not tear down live terminals for an admitted identity.
  if (admitted && !needsRegistration) return children
  if (referralRejected) {
    return (
      <SetupLayout
        title="Referral link is invalid"
        description="Open a new referral link or continue without a referral."
      >
        <Button
          onClick={() => {
            setRegistrationFailure(null)
            navigate(withoutReferral, { replace: true })
          }}
        >
          Continue without referral
        </Button>
      </SetupLayout>
    )
  }
  if (!account.isFetchedAfterMount || account.isPending || account.isFetching) return <LoadingFallback />
  if (account.isSuccess) return children

  const message =
    registrationFailure?.message ?? (accountError?.code === 'referral_unavailable' ? accountError.message : undefined)

  return (
    <SetupLayout
      title={needsRegistration ? 'Verify your account' : 'Let’s try that again'}
      description={
        needsRegistration
          ? 'Complete the security check to create your BoxLite account. Next, we’ll help you set up your organization.'
          : 'We couldn’t confirm your account. Try again to continue.'
      }
    >
      {message && (
        <p role="alert" className="max-w-md text-body text-destructive">
          {message}
        </p>
      )}
      {needsRegistration && turnstile ? (
        <>
          <Turnstile key={challenge} {...turnstile} onToken={setToken} />
          <Button className="mt-6 h-10 w-full" onClick={() => void register()} disabled={!token || submitting}>
            {submitting ? 'Creating account…' : 'Create account'}
          </Button>
          <p className="mt-2 text-center text-meta text-muted-foreground">
            <a className="underline" href="https://boxlite.ai/legal/terms" target="_blank" rel="noopener noreferrer">
              Terms of Service
            </a>
            {' · '}
            <a className="underline" href="https://boxlite.ai/legal/privacy" target="_blank" rel="noopener noreferrer">
              Privacy Policy
            </a>
          </p>
        </>
      ) : (
        <Button onClick={() => void account.refetch()} disabled={account.isFetching}>
          Try again
        </Button>
      )}
    </SetupLayout>
  )
}
