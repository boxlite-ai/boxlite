/*
 * Copyright BoxLite AI, 2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { useEffect, useId, useRef, useState, type ReactNode } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { useAuth } from 'react-oidc-context'
import { Navigate, useLocation, useNavigate } from 'react-router-dom'
import { RegistrationEmailError, RegistrationError } from '@/api/errors'
import { RoutePath } from '@/enums/RoutePath'
import { queryKeys } from '@/hooks/queries/queryKeys'
import { useApi } from '@/hooks/useApi'
import { useConfig } from '@/hooks/useConfig'
import { readReferralCode, REFERRAL_CODE_HEADER, REFERRAL_CODE_PARAM } from '@/lib/referral'
import { LegalDocumentLinks } from './LegalDocumentLinks'
import { SetupLayout } from './SetupLayout'
import LoadingFallback from './LoadingFallback'
import { Turnstile } from './Turnstile'
import { Button } from './ui/button'
import { Checkbox } from './ui/checkbox'

export function RegistrationGate({ children }: { children: ReactNode }) {
  const api = useApi()
  const { turnstile, legal } = useConfig()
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
  const queryClient = useQueryClient()
  const [acceptedLegal, setAcceptedLegal] = useState<string | null>(null)
  const [emailError, setEmailError] = useState<RegistrationEmailError | null>(null)
  const [challenge, setChallenge] = useState(0)
  const [submitting, setSubmitting] = useState(false)
  const [admitted, setAdmitted] = useState(false)
  const pending = useRef(false)
  const consentCheckboxId = useId()
  const identity = user?.profile.sub
  const legalKey = legal
    ? JSON.stringify([legal.tosVersion, legal.privacyVersion, legal.tosUrl, legal.privacyUrl])
    : null
  const accepted = legalKey !== null && acceptedLegal === legalKey
  const confirmedReferral = useRef<string | undefined>(undefined)
  // A cached config can predate enforcement. Check the account before trusting it.
  const requiresAccountCheck = Boolean(legal || turnstile?.sitekey || hasReferral || (identity && !admitted))
  const refreshConfig = async () => {
    const filter = { queryKey: queryKeys.config.all, exact: true }
    let timedOut = false
    const timeout = setTimeout(() => {
      timedOut = true
      void queryClient.cancelQueries(filter)
    }, 10_000)
    try {
      await queryClient.refetchQueries(filter, { throwOnError: true })
      // Cancellation restores the previous cache value, which cannot authorize this form.
      if (timedOut) throw new Error('Registration settings timed out')
      return true
    } finally {
      clearTimeout(timeout)
    }
  }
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
  const needsRegistration = accountError?.code === 'registration_required'
  const accountConfirmed = account.isSuccess && account.isFetchedAfterMount
  const referralRejected =
    malformedReferral ||
    (hasReferral &&
      (accountError?.code === 'invalid_referral_code' || registrationFailure?.code === 'invalid_referral_code'))
  const registrationConfig = useQuery({
    queryKey: ['users', 'registration', identity, 'config'],
    enabled: needsRegistration,
    staleTime: Infinity,
    refetchOnMount: 'always',
    queryFn: refreshConfig,
    retry: false,
    refetchOnWindowFocus: false,
  })
  const canRegister = needsRegistration && registrationConfig.isSuccess && Boolean(legal || turnstile?.sitekey)
  const canSubmit = canRegister && (!legal || accepted) && (!turnstile?.sitekey || Boolean(token))

  useEffect(() => {
    if (needsRegistration) setAdmitted(false)
    else if (accountConfirmed) setAdmitted(true)
  }, [needsRegistration, accountConfirmed])

  async function register() {
    if (!canSubmit || pending.current) return
    pending.current = true
    setSubmitting(true)
    setRegistrationFailure(null)
    try {
      if (legal) {
        await api.register(token ?? undefined, referralCode, {
          accepted: true,
          tosVersion: legal.tosVersion,
          privacyVersion: legal.privacyVersion,
        })
      } else {
        await api.register(token ?? undefined, referralCode)
      }
      confirmedReferral.current = referralCode
      await account.refetch()
    } catch (error) {
      if (error instanceof RegistrationEmailError) {
        setEmailError(error)
      } else if (error instanceof RegistrationError) {
        setRegistrationFailure(error)
        if (
          error.code === 'consent_required' ||
          error.code === 'legal_version_mismatch' ||
          error.code === 'turnstile_token_required'
        ) {
          setAcceptedLegal(null)
          await registrationConfig.refetch()
        }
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

  async function retryAccount() {
    const result = await account.refetch()
    if (
      needsRegistration &&
      result.error instanceof RegistrationError &&
      result.error.code === 'registration_required'
    ) {
      await registrationConfig.refetch()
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
  if (needsRegistration && (registrationConfig.isPending || registrationConfig.isFetching)) return <LoadingFallback />

  const title = legal ? 'Complete your account' : 'Verify your account'
  const description = legal
    ? 'Review the terms to create your BoxLite account.'
    : 'Complete the security check to create your BoxLite account. Next, we’ll help you set up your organization.'

  const message =
    registrationFailure?.message ?? (accountError?.code === 'referral_unavailable' ? accountError.message : undefined)

  return (
    <SetupLayout
      title={canRegister ? title : 'Let’s try that again'}
      description={canRegister ? description : 'We couldn’t confirm your account. Try again to continue.'}
      compactFooter={canRegister && Boolean(legal)}
    >
      {message && (
        <p role="alert" className="max-w-md text-body text-destructive">
          {message}
        </p>
      )}
      {canRegister ? (
        <div className="grid gap-4">
          {legal && (
            <div className="flex items-start gap-2.5 text-left text-body text-muted-foreground">
              <Checkbox
                id={consentCheckboxId}
                checked={accepted}
                onCheckedChange={(checked) => setAcceptedLegal(checked === true ? legalKey : null)}
                disabled={submitting}
                className="mt-1"
              />
              <label htmlFor={consentCheckboxId}>
                I agree to the <LegalDocumentLinks legal={legal} acknowledge />.
              </label>
            </div>
          )}
          {turnstile?.sitekey && <Turnstile key={challenge} {...turnstile} onToken={setToken} />}
          <div className="grid gap-2">
            <Button className="h-10 w-full" onClick={() => void register()} disabled={!canSubmit || submitting}>
              {submitting ? 'Creating account…' : legal ? 'Continue' : 'Create account'}
            </Button>
            {!legal && (
              <p className="text-center text-meta text-muted-foreground">
                <LegalDocumentLinks
                  legal={{ tosUrl: 'https://boxlite.ai/legal/terms', privacyUrl: 'https://boxlite.ai/legal/privacy' }}
                />
              </p>
            )}
            {legal && (
              <Button
                variant="quiet"
                className="h-10 w-full"
                disabled={submitting}
                onClick={() => navigate(RoutePath.LOGOUT, { replace: true })}
              >
                Cancel
              </Button>
            )}
          </div>
        </div>
      ) : (
        <Button onClick={() => void retryAccount()}>Try again</Button>
      )}
    </SetupLayout>
  )
}
