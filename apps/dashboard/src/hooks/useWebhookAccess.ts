/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { OrganizationUserRoleEnum } from '@boxlite-ai/api-client'
import { useConfig } from './useConfig'
import { useSelectedOrganization } from './useSelectedOrganization'

export function useWebhookAccess() {
  const { webhooksEnabled } = useConfig()
  const { selectedOrganization, authenticatedUserOrganizationMember, organizationMembersStatus } =
    useSelectedOrganization()
  const allowed =
    webhooksEnabled === true &&
    organizationMembersStatus === 'ready' &&
    authenticatedUserOrganizationMember?.role === OrganizationUserRoleEnum.OWNER
  return {
    organizationId: allowed ? selectedOrganization?.id : undefined,
    loading: organizationMembersStatus === 'loading',
  }
}
