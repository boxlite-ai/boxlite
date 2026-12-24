/* Copyright BoxLite AI, 2026 · SPDX-License-Identifier: AGPL-3.0 */

import { useCallback, useLayoutEffect, useRef } from 'react'

/** Start a request and check whether it still owns the result after awaiting it. */
export function useLatestRequest() {
  const mounted = useRef(false)
  const latest = useRef(0)

  useLayoutEffect(() => {
    mounted.current = true
    return () => {
      mounted.current = false
    }
  }, [])

  return useCallback(() => {
    const request = ++latest.current
    return () => mounted.current && request === latest.current
  }, [])
}
