/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { toast, type Action } from 'sonner'
import { BoxliteError } from '@/api/errors'
import type { BoxBulkAction } from './utils/box'

function failureReason(error: unknown) {
  if (!(error instanceof BoxliteError) || !error.statusCode) return 'Request failed'
  const reason: Record<number, string> = {
    403: 'Permission denied',
    404: 'Box not found',
    409: 'State conflict',
    429: 'Too many requests',
  }
  return `${reason[error.statusCode] ?? 'Request failed'} (HTTP ${error.statusCode})`
}

export function createBulkActionToast(action: BoxBulkAction, total: number, cancel: () => void) {
  let accepted = 0
  const failures: string[] = []
  const stop: Action = {
    label: 'Cancel',
    onClick: (event) => {
      event.preventDefault()
      cancel()
      toast.loading('Finishing the current request…', { id, action: null })
    },
  }
  const id = toast.loading(`${action} requested for ${total}`, { action: stop })

  return {
    sending() {
      toast.loading(`${action} · ${accepted + failures.length + 1} of ${total}`, { id, action: stop })
    },
    accepted() {
      accepted++
    },
    failed(name: string, error: unknown) {
      failures.push(`${name} — ${failureReason(error)}`)
    },
    finish() {
      const skipped = total - accepted - failures.length
      const summary = `${action} · ${accepted} accepted, ${failures.length} failed, ${skipped} skipped`
      const report =
        failures.length === total ? toast.error : skipped || failures.length ? toast.warning : toast.success
      report(summary, {
        id,
        action: null,
        ...(failures.length && {
          duration: Infinity,
          closeButton: true,
          description: (
            <ul className="max-h-40 overflow-y-auto break-all" tabIndex={0} aria-label="Failed requests">
              {failures.map((failure) => (
                <li key={failure}>{failure}</li>
              ))}
            </ul>
          ),
        }),
      })
    },
  }
}
