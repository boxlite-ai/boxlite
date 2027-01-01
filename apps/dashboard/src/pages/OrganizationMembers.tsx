/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { CreateOrganizationInvitationDialog } from '@/components/OrganizationMembers/CreateOrganizationInvitationDialog'
import { OrganizationMemberTable } from '@/components/OrganizationMembers/OrganizationMemberTable'
import { ResourceErrorNotice, ResourceErrorState } from '@/components/ResourceLayout'
import { useLatestRequest } from '@/hooks/useLatestRequest'
import { useApi } from '@/hooks/useApi'
import { useOrganizations } from '@/hooks/useOrganizations'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { handleApiError } from '@/lib/error-handling'
import {
  CreateOrganizationInvitationRoleEnum,
  OrganizationInvitation,
  OrganizationUserRoleEnum,
} from '@boxlite-ai/api-client'
import React, { useCallback, useEffect, useState } from 'react'
import { useAuth } from 'react-oidc-context'
import { toast } from 'sonner'

const OrganizationMembers: React.FC = () => {
  const { user } = useAuth()
  const { organizationsApi } = useApi()

  const { refreshOrganizations } = useOrganizations()
  const {
    selectedOrganization,
    organizationMembers,
    organizationMembersStatus,
    refreshOrganizationMembers,
    authenticatedUserOrganizationMember,
  } = useSelectedOrganization()
  const authenticatedUserIsOwner =
    organizationMembersStatus === 'ready' &&
    authenticatedUserOrganizationMember?.role === OrganizationUserRoleEnum.OWNER
  const startInvitations = useLatestRequest()
  const [organizationsFailed, setOrganizationsFailed] = useState(false)
  const [refreshingOrganizations, setRefreshingOrganizations] = useState(false)
  const [invitationsFailed, setInvitationsFailed] = useState(false)

  const [invitations, setInvitations] = useState<OrganizationInvitation[]>([])
  const [loadingInvitations, setLoadingInvitations] = useState(true)

  const [loadingMemberAction, setLoadingMemberAction] = useState<Record<string, boolean>>({})
  const [loadingInvitationAction, setLoadingInvitationAction] = useState<Record<string, boolean>>({})

  const fetchInvitations = useCallback(
    async (showTableLoadingState = true) => {
      const isCurrent = startInvitations()
      if (!selectedOrganization || !authenticatedUserIsOwner) {
        setInvitationsFailed(false)
        setInvitations([])
        setLoadingInvitations(false)
        return
      }
      if (showTableLoadingState) {
        setLoadingInvitations(true)
      }
      try {
        const response = await organizationsApi.listOrganizationInvitations(selectedOrganization.id)
        if (!isCurrent()) return
        setInvitations(response.data)
        setInvitationsFailed(false)
      } catch {
        if (!isCurrent()) return
        setInvitations([])
        setInvitationsFailed(true)
      } finally {
        if (isCurrent()) setLoadingInvitations(false)
      }
    },
    [organizationsApi, selectedOrganization, authenticatedUserIsOwner, startInvitations],
  )

  // The provider reports the current read. A superseded request can still reject its own promise.
  const refreshMembers = useCallback(
    () => refreshOrganizationMembers().catch(() => undefined),
    [refreshOrganizationMembers],
  )

  const refreshAfterLeaving = async () => {
    setRefreshingOrganizations(true)
    try {
      await refreshOrganizations()
      setOrganizationsFailed(false)
    } catch {
      setOrganizationsFailed(true)
    } finally {
      setRefreshingOrganizations(false)
    }
  }

  useEffect(() => {
    void refreshMembers()
  }, [refreshMembers])

  useEffect(() => {
    void fetchInvitations()
  }, [fetchInvitations])

  const handleRemoveMember = async (userId: string): Promise<boolean> => {
    if (!selectedOrganization) {
      return false
    }
    setLoadingMemberAction((prev) => ({ ...prev, [userId]: true }))
    try {
      await organizationsApi.deleteOrganizationMember(selectedOrganization.id, userId)
      toast.success('Member removed successfully')
      if (userId === user?.profile.sub) await refreshAfterLeaving()
      else await refreshMembers()
      return true
    } catch (error) {
      handleApiError(error, 'Failed to remove member')
      return false
    } finally {
      setLoadingMemberAction((prev) => ({ ...prev, [userId]: false }))
    }
  }

  // Members carry no roles yet, so every invitee joins as an owner.
  const handleCreateInvitation = async (email: string): Promise<boolean> => {
    if (!selectedOrganization) {
      return false
    }
    try {
      await organizationsApi.createOrganizationInvitation(selectedOrganization.id, {
        email,
        role: CreateOrganizationInvitationRoleEnum.OWNER,
        assignedRoleIds: [],
      })
      toast.success('Invitation created successfully')
      await fetchInvitations(false)
      return true
    } catch (error) {
      handleApiError(error, 'Failed to create invitation')
      return false
    }
  }

  const handleResendInvitation = async (invitation: OrganizationInvitation): Promise<boolean> => {
    if (!selectedOrganization) return false
    setLoadingInvitationAction((prev) => ({ ...prev, [invitation.id]: true }))
    try {
      // Keep the expired record until its replacement exists; omit expiresAt to use the current default lifetime.
      await organizationsApi.createOrganizationInvitation(selectedOrganization.id, {
        email: invitation.email,
        role: invitation.role,
        assignedRoleIds: invitation.assignedRoles.map((role) => role.id),
      })
      try {
        await organizationsApi.cancelOrganizationInvitation(selectedOrganization.id, invitation.id)
      } catch (error) {
        handleApiError(error, 'New invitation created, but failed to remove the expired invitation')
      }
      toast.success('New invitation created')
      await fetchInvitations(false)
      return true
    } catch (error) {
      handleApiError(error, 'Failed to resend invitation')
      return false
    } finally {
      setLoadingInvitationAction((prev) => ({ ...prev, [invitation.id]: false }))
    }
  }

  const handleCancelInvitation = async (invitationId: string): Promise<boolean> => {
    if (!selectedOrganization) {
      return false
    }
    setLoadingInvitationAction((prev) => ({ ...prev, [invitationId]: true }))
    try {
      await organizationsApi.cancelOrganizationInvitation(selectedOrganization.id, invitationId)
      toast.success('Invitation cancelled successfully')
      await fetchInvitations(false)
      return true
    } catch (error) {
      handleApiError(error, 'Failed to cancel invitation')
      return false
    } finally {
      setLoadingInvitationAction((prev) => ({ ...prev, [invitationId]: false }))
    }
  }

  if (organizationsFailed || organizationMembersStatus === 'error') {
    return (
      <ResourceErrorState
        title={organizationsFailed ? 'Could not refresh organizations' : 'Could not load members'}
        onRetry={() => void (organizationsFailed ? refreshAfterLeaving() : refreshMembers())}
        retrying={refreshingOrganizations}
      />
    )
  }

  return (
    <div className="space-y-4">
      {authenticatedUserIsOwner && (
        <div className="flex items-center justify-between gap-3">
          <p className="text-body text-muted-foreground">New members join as owners.</p>
          <CreateOrganizationInvitationDialog
            className="min-h-11 shrink-0 md:min-h-9"
            onCreateInvitation={handleCreateInvitation}
          />
        </div>
      )}

      {authenticatedUserIsOwner && invitationsFailed && (
        <ResourceErrorNotice
          title="Could not load invitations"
          onRetry={() => void fetchInvitations()}
          retrying={loadingInvitations}
        />
      )}
      <OrganizationMemberTable
        data={organizationMembers}
        invitations={invitations}
        loadingData={
          organizationMembersStatus === 'loading' ||
          refreshingOrganizations ||
          (authenticatedUserIsOwner && loadingInvitations)
        }
        onRemoveMember={handleRemoveMember}
        loadingMemberAction={loadingMemberAction}
        ownerMode={authenticatedUserIsOwner}
        onCancelInvitation={handleCancelInvitation}
        onResendInvitation={handleResendInvitation}
        loadingInvitationAction={loadingInvitationAction}
      />
    </div>
  )
}

export default OrganizationMembers
