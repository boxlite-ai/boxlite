/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { usePageTitle } from '@/hooks/usePageTitle'
import { AsciiButton } from '@/components/ascii'
import { LoadingStatus } from '@/components/LoadingStatus'
import { RoutePath } from '@/enums/RoutePath'
import { useApi } from '@/hooks/useApi'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { toast } from 'sonner'
import { useState, useEffect, useRef } from 'react'
import { useNavigate, useParams } from 'react-router-dom'

export default function EmailVerify() {
  usePageTitle('Verify email')
  const { organizationId, email, token } = useParams<{
    organizationId: string
    email: string
    token: string
  }>()
  const navigate = useNavigate()
  const [errorMessage, setErrorMessage] = useState<string>('')
  const { onSelectOrganization } = useSelectedOrganization()
  const { billingApi } = useApi()

  const attempts = useRef(new Map<string, Promise<boolean>>())
  const completed = useRef<string | null>(null)

  useEffect(() => setErrorMessage(''), [organizationId, email, token])

  useEffect(() => {
    let cancelled = false
    if (!organizationId || !email || !token) {
      setErrorMessage('Invalid verification link')
      return
    }
    const key = JSON.stringify([organizationId, email, token])
    // Share the one-time verification across effect replay and selection updates.
    if (!attempts.current.has(key)) {
      attempts.current.set(
        key,
        billingApi.verifyOrganizationEmail(organizationId, email, token).then(async () => {
          try {
            return await onSelectOrganization(organizationId)
          } catch {
            return false
          }
        }),
      )
    }
    void attempts.current.get(key)!.then(
      (selected) => {
        if (cancelled || completed.current === key) return
        if (!selected) {
          setErrorMessage(
            'Email verified, but we could not open the organization. Continue to billing and select your organization.',
          )
          return
        }
        completed.current = key
        toast.success('Email verified')
        navigate(RoutePath.BILLING, { replace: true })
      },
      () => {
        if (!cancelled) setErrorMessage('An error occurred while verifying your email')
      },
    )
    return () => {
      cancelled = true
    }
  }, [organizationId, email, token, billingApi, navigate, onSelectOrganization])

  if (!errorMessage) return <LoadingStatus title="Verifying your email…" offerHelp />
  return (
    <div className="p-6 font-sans text-body">
      <p role="alert" className="text-destructive">
        {errorMessage}
      </p>
      <AsciiButton variant="primary" className="mt-5" type="button" onClick={() => navigate(RoutePath.BILLING)}>
        Go to billing
      </AsciiButton>
    </div>
  )
}
