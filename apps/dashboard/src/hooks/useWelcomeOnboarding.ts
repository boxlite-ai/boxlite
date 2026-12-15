/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { useMutation, useQueryClient } from '@tanstack/react-query'
import { useAuth } from 'react-oidc-context'
import { useApi } from './useApi'
import { useSelectedOrganization } from './useSelectedOrganization'
import { recordWelcomeCompletion, type FirstRunUseCase } from '@/lib/first-run'

/** Saves the optional Welcome use case and records that this browser finished Welcome. */
export function useWelcomeOnboarding() {
  const api = useApi()
  const { selectedOrganization } = useSelectedOrganization()
  const { user } = useAuth()
  const client = useQueryClient()
  const organizationId = selectedOrganization?.id
  const userId = user?.profile.sub
  const complete = () => {
    if (organizationId && userId) recordWelcomeCompletion(userId, organizationId)
  }
  const saveUseCase = useMutation({
    mutationFn: async (useCase: FirstRunUseCase) => {
      if (!organizationId) throw new Error('Select an organization and try again.')
      // The API replaces the whole record, so keep a note the retired Welcome page saved.
      const note = (await api.getOrganizationOnboarding(organizationId))?.note ?? ''
      await api.saveOrganizationOnboarding(organizationId, { useCase, note })
      client.setQueryData(['organization-onboarding', organizationId], { useCase, note })
    },
  })
  return { saveUseCase, complete }
}
