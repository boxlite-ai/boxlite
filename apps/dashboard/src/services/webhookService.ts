/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { useAuth } from 'react-oidc-context'
import { useCallback } from 'react'

export function useWebhookService() {
  const { user } = useAuth()

  const getAppPortalAccess = useCallback(
    async (organizationId: string): Promise<string | null> => {
      try {
        // Note: We don't need to include /api in the URL since the Vite dev server proxy handles it
        const response = await fetch(`/api/webhooks/organizations/${organizationId}/app-portal-access`, {
          method: 'POST',
          headers: {
            Authorization: `Bearer ${user?.access_token || ''}`,
            'Content-Type': 'application/json',
          },
        })

        if (!response.ok) {
          return null
        }

        const data = await response.json()
        return data.url
      } catch (error) {
        console.error('Failed to get app portal access:', error)
        return null
      }
    },
    [user?.access_token],
  )

  return {
    getAppPortalAccess,
  }
}
