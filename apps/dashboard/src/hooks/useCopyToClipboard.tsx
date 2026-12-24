/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

'use client'

import { useCallback, useEffect, useRef, useState } from 'react'
import { toast } from 'sonner'

type CopyFn = (text: string) => Promise<boolean>

export function useCopyToClipboard({ timeout = 2000 }: { timeout?: number } = {}): [string | null, CopyFn] {
  const [copiedText, setCopiedText] = useState<string | null>(null)
  const resetTimer = useRef<ReturnType<typeof setTimeout> | undefined>(undefined)
  const mounted = useRef(true)

  useEffect(() => {
    mounted.current = true
    return () => {
      mounted.current = false
      clearTimeout(resetTimer.current)
    }
  }, [])

  const copy: CopyFn = useCallback(
    async (text) => {
      if (!navigator?.clipboard) {
        toast.error('Clipboard not supported')
        return false
      }

      try {
        await navigator.clipboard.writeText(text)
        if (!mounted.current) return true

        clearTimeout(resetTimer.current)
        setCopiedText(text)

        if (timeout !== 0) {
          resetTimer.current = setTimeout(() => {
            setCopiedText(null)
          }, timeout)
        }

        return true
      } catch (error) {
        if (!mounted.current) return false
        console.error('Failed to copy to clipboard', error)
        clearTimeout(resetTimer.current)
        setCopiedText(null)

        toast.error('Failed to copy to clipboard')

        return false
      }
    },
    [timeout],
  )

  return [copiedText, copy]
}
