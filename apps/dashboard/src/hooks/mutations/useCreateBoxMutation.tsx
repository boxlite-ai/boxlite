/*
 * Copyright Daytona Platforms Inc.
 * SPDX-License-Identifier: AGPL-3.0
 */

import { BoxliteError } from '@/api/errors'
import { useApi } from '@/hooks/useApi'
import { CreateBoxParams, createBoxViaBoxApi } from '@/lib/cloudBox'
import type { Box } from '@boxlite-ai/api-client'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import { isAxiosError } from 'axios'
import { useSelectedOrganization } from '../useSelectedOrganization'
import { getBoxesQueryKey } from '../useBoxes'

export type { CreateBoxParams }

export const useCreateBoxMutation = () => {
  const api = useApi()
  const { selectedOrganization } = useSelectedOrganization()
  const queryClient = useQueryClient()

  return useMutation<Pick<Box, 'id'>, unknown, CreateBoxParams>({
    mutationFn: async (params) => {
      if (!selectedOrganization?.id) throw new Error('Missing organization')
      let boxId: string
      try {
        boxId = (await createBoxViaBoxApi(api, selectedOrganization.id, params)).box_id
      } catch (error) {
        // The server may finish waiting before a cold image finishes pulling.
        // Only its explicit identity proves a box exists; never repeat POST.
        if (error instanceof BoxliteError) {
          if (error.statusCode !== 408) throw error
        } else if (!isAxiosError(error) || error.response?.status !== 408) {
          throw error
        }
        const pendingBoxId = error instanceof BoxliteError ? error.boxId : error.response?.data?.boxId
        if (typeof pendingBoxId !== 'string' || pendingBoxId.length === 0) throw error
        boxId = pendingBoxId
      }
      // Box Details owns the scoped read and its retries. A failed read must
      // never leave the user on a form that can replay a successful creation.
      if (typeof boxId !== 'string' || !/^[A-Za-z0-9_-]+$/.test(boxId)) throw new Error('Missing Box ID')
      return { id: boxId }
    },
    onSuccess: () => {
      if (selectedOrganization?.id) {
        void queryClient.invalidateQueries({ queryKey: getBoxesQueryKey(selectedOrganization.id) })
      }
    },
  })
}
