/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { BoxliteError } from '@/api/errors'
import { skipToken, useQuery, useQueryClient } from '@tanstack/react-query'
import { useEffect, useState } from 'react'

type Operation = 'apps-list' | 'audit-logs' | 'ci-runners' | 'webhook-test'
type Deadlines = Record<string, number>
const key = ['retry-after'] as const
const maxTimeout = 2_147_483_647

/** Filters and remounts share a deadline. Other operations and organizations remain independent. */
export function useRetryAfter(operation: Operation, organizationId: string) {
  const client = useQueryClient()
  const scope = `${operation}:${organizationId}`
  const [now, setNow] = useState(Date.now)
  // One entry per client survives late responses and navigation. Only throttled scopes need storage.
  const { data: deadline = 0 } = useQuery<Deadlines, Error, number>({
    queryKey: key,
    queryFn: skipToken,
    select: (deadlines) => deadlines[scope] ?? 0,
    gcTime: Infinity,
  })
  useEffect(() => {
    if (deadline <= now) return
    const timer = setTimeout(() => setNow(Date.now()), Math.min(deadline - Date.now(), maxTimeout))
    return () => clearTimeout(timer)
  }, [deadline, now])

  async function run<T>(request: () => Promise<T>): Promise<T> {
    // An explicit refetch bypasses enabled, and another request can fail before React renders.
    if ((client.getQueryData<Deadlines>(key)?.[scope] ?? 0) > Date.now()) {
      throw new BoxliteError('Too many requests', { statusCode: 429 })
    }
    try {
      return await request()
    } catch (error) {
      if (error instanceof BoxliteError && error.statusCode === 429) {
        // The callback service also enforces a ten-second test limit without a header.
        const delay = error.retryAfterSeconds ?? 0
        const seconds = Number.isSafeInteger(delay) && delay > 0 ? delay : operation === 'webhook-test' ? 10 : 0
        if (seconds) {
          const receivedAt = Date.now()
          client.setQueryData<Deadlines>(key, (previous = {}) => ({
            ...Object.fromEntries(Object.entries(previous).filter(([, until]) => until > receivedAt)),
            [scope]: Math.max(previous[scope] ?? 0, receivedAt + seconds * 1000),
          }))
        }
      }
      throw error
    }
  }
  return { waiting: deadline > now, run }
}
