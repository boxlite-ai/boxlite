/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { useLatestRequest } from '@/hooks/useLatestRequest'
import { usePageTitle } from '@/hooks/usePageTitle'
import { AsciiButton } from '@/components/ascii'
import { LoadingStatus } from '@/components/LoadingStatus'
import { RoutePath } from '@/enums/RoutePath'
import { useApi } from '@/hooks/useApi'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { toast } from 'sonner'
import { useCallback, useState, useEffect, useRef } from 'react'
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

  const startRequest = useLatestRequest()
  const attempted = useRef<string | null>(null)
  const [verified, setVerified] = useState(false)
  const openBilling = useCallback(
    async (id: string, active: () => boolean) => {
      setErrorMessage('')
      const selected = await onSelectOrganization(id, active).catch(() => false)
      if (!active()) return
      if (!selected) {
        setErrorMessage('Email verified, but we could not open the organization.')
        return
      }
      toast.success('Email verified')
      navigate(RoutePath.BILLING, { replace: true })
    },
    [navigate, onSelectOrganization],
  )

  useEffect(() => {
    const key = JSON.stringify([organizationId, email, token])
    // Strict Mode and a selection change can rerun this effect with the same one-time link.
    if (attempted.current === key) return
    attempted.current = key
    const active = startRequest()
    setVerified(false)
    if (!organizationId || !email || !token) {
      setErrorMessage('Invalid verification link')
      return
    }
    setErrorMessage('')
    void billingApi.verifyOrganizationEmail(organizationId, email, token).then(
      () => {
        if (!active()) return
        setVerified(true)
        return openBilling(organizationId, active)
      },
      () => {
        if (active()) setErrorMessage('An error occurred while verifying your email')
      },
    )
  }, [organizationId, email, token, billingApi, openBilling, startRequest])

  if (!errorMessage) return <LoadingStatus title="Verifying your email…" offerHelp />
  return (
    <div className="p-6 font-sans text-body">
      <p role="alert" className="text-destructive">
        {errorMessage}
      </p>
      {verified && organizationId && (
        <AsciiButton
          variant="primary"
          className="mt-5"
          type="button"
          onClick={() => void openBilling(organizationId, startRequest())}
        >
          Retry switch
        </AsciiButton>
      )}
      <AsciiButton
        variant={verified ? 'quiet' : 'primary'}
        className="mt-5"
        type="button"
        onClick={() => navigate(RoutePath.BILLING, { replace: true })}
      >
        Go to billing
      </AsciiButton>
    </div>
  )
}
