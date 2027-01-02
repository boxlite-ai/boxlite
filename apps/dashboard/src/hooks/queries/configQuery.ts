/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import type { BoxliteConfiguration } from '@boxlite-ai/api-client'
import type { QueryFunctionContext } from '@tanstack/react-query'
import { queryKeys } from './queryKeys'

// The hosted API origin receives its /api prefix at the load balancer.
// Vite and boxlite serve use the same origin and need the prefix here.
export const apiUrl = import.meta.env.VITE_BASE_API_URL || `${window.location.origin}/api`

export const configQuery = {
  queryKey: queryKeys.config.all,
  queryFn: async ({ signal }: QueryFunctionContext): Promise<BoxliteConfiguration> => {
    const res = await fetch(`${apiUrl}/config`, { signal })
    if (!res.ok) throw res
    const config: BoxliteConfiguration = await res.json()
    const oidc = config?.oidc
    if (
      typeof oidc?.issuer !== 'string' ||
      !oidc.issuer.trim() ||
      typeof oidc.clientId !== 'string' ||
      !oidc.clientId.trim()
    ) {
      throw new Error('Invalid dashboard sign-in configuration')
    }
    return config
  },
  // The deployment config stays fresh until registration explicitly refreshes it.
  retry: false,
  staleTime: Infinity,
  gcTime: Infinity,
}
