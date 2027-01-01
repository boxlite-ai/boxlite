/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { usePageTitle } from '@/hooks/usePageTitle'
import { LoadingStatus } from '@/components/LoadingStatus'
import { PageContent, PageHeader, PageLayout, PageTitle } from '@/components/PageLayout'
import { RoutePath } from '@/enums/RoutePath'
import { useApi } from '@/hooks/useApi'
import { useLatestRequest } from '@/hooks/useLatestRequest'
import { Button } from '@/components/ui/button'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { handleApiError } from '@/lib/error-handling'
import React, { useCallback, useEffect, useRef, useState } from 'react'
import { Navigate, useNavigate, useSearchParams } from 'react-router-dom'
import { toast } from 'sonner'

const MEMBER_PAGE = `${RoutePath.SETTINGS}?tab=member`

const UserOrganizationInvitations: React.FC = () => {
  usePageTitle('Organization invitation')
  const { organizationsApi } = useApi()
  const startRequest = useLatestRequest()
  const { onSelectOrganization } = useSelectedOrganization()
  const [searchParams] = useSearchParams()
  const navigate = useNavigate()
  const invitationId = searchParams.get('id')
  const attempted = useRef<string | null>(null)
  const [joinedId, setJoinedId] = useState<string>()
  const [status, setStatus] = useState<'joining' | 'failed' | 'switch-failed'>('joining')

  const openOrganization = useCallback(
    async (id: string, active: () => boolean) => {
      setStatus('joining')
      try {
        // Selection refreshes membership and the organization list together.
        const selected = await onSelectOrganization(id, active)
        if (!active()) return
        if (selected) {
          navigate(MEMBER_PAGE, { replace: true })
          return
        }
      } catch (error) {
        if (!active()) return
        handleApiError(error, 'Failed to switch to the joined organization')
      }
      setStatus('switch-failed')
    },
    [navigate, onSelectOrganization],
  )

  useEffect(() => {
    if (!invitationId || attempted.current === invitationId) return
    attempted.current = invitationId
    const active = startRequest()
    setStatus('joining')
    void organizationsApi.acceptOrganizationInvitation(invitationId).then(
      ({ data }) => {
        if (!active()) return
        toast.success(`You joined ${data.organizationName}`)
        setJoinedId(data.organizationId)
        return openOrganization(data.organizationId, active)
      },
      (error) => {
        if (!active()) return
        handleApiError(error, 'Failed to accept invitation')
        setStatus('failed')
      },
    )
  }, [invitationId, organizationsApi, openOrganization, startRequest])

  if (!invitationId) return <Navigate to={MEMBER_PAGE} replace />

  if (status === 'joining') return <LoadingStatus title="Joining organization…" offerHelp />

  return (
    <PageLayout>
      <PageHeader>
        <PageTitle>Join organization</PageTitle>
      </PageHeader>
      <PageContent>
        {status === 'failed' && (
          <p role="alert" className="text-body text-destructive">
            Unable to join using this invitation. Sign in with the invited email address, or ask the organization owner
            for a new invitation.
          </p>
        )}
        {status === 'switch-failed' && (
          <p role="alert" className="text-body text-destructive">
            You joined the organization, but we could not open it.
          </p>
        )}
        {status === 'switch-failed' && joinedId && (
          <Button onClick={() => void openOrganization(joinedId, startRequest())}>Retry switch</Button>
        )}
      </PageContent>
    </PageLayout>
  )
}

export default UserOrganizationInvitations
