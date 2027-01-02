/*
 * Copyright 2025 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { useAppMutation } from '@/hooks/mutations/useAppMutations'
import { queryKeys } from '@/hooks/queries/queryKeys'
import { useAppEnv } from '@/hooks/queries/useAppsQuery'
import { useAppsScope } from '@/lib/apps/client'
import type { AppActionInput, AppDetail } from '@/lib/apps/types'
import { handleApiError } from '@/lib/error-handling'
import { type Mutation, useMutationState, useQueryClient } from '@tanstack/react-query'
import { toast } from 'sonner'

function actionKey({ state: { variables } }: Mutation) {
  return variables && typeof variables === 'object' && 'key' in variables && typeof variables.key === 'string'
    ? variables.key
    : ''
}

/**
 * Runs one of the App screens' small operations: the control that started it
 * shows a spinner (by key) until the control plane answers, then a toast says
 * what happened. The success text may use the returned app (e.g. to name the
 * deployment a variable change started).
 */
export function useAppAction(appId: string) {
  const { organizationId } = useAppsScope()
  const env = useAppEnv()
  const client = useQueryClient()
  const mutationKey = [...queryKeys.apps.detail(organizationId, appId, env), 'actions']
  const mutation = useAppMutation(mutationKey)
  // A reopened editor must see every outstanding action, even after leaving the tab.
  const pending = useMutationState({ filters: { mutationKey, status: 'pending' }, select: actionKey })
  const run = async (
    action: AppActionInput,
    success: string | ((app: AppDetail | null) => string),
    options: { key?: string } = {},
  ): Promise<boolean> => {
    const key = options.key ?? action.type
    if (client.isMutating({ mutationKey, predicate: (item) => actionKey(item) === key })) return false
    try {
      const app = await mutation.mutateAsync({ kind: 'action', appId, action, key })
      toast.success(typeof success === 'function' ? success(app) : success)
      return true
    } catch (error) {
      handleApiError(error, 'That did not work')
      return false
    }
  }
  return { run, pending }
}
