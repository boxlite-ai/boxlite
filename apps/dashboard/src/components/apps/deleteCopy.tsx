/*
 * Copyright 2025 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { handleApiError } from '@/lib/error-handling'
import { toast } from 'sonner'

/** Delete is soft (PRD 3.13): what stops now, what is kept, and for how long. */
export const RETENTION_DAYS = 7

export function deleteAppBody(name: string) {
  return (
    <span className="flex flex-col gap-2">
      <span>{name} will be unavailable at its URLs and moved to Recently deleted.</span>
      <span>
        You can restore it and its retained data within {RETENTION_DAYS} days. After that, it can no longer be restored
        and is scheduled for permanent deletion.
      </span>
    </span>
  )
}

/** A deleted app can come back, so the toast offers Undo (the same restore as Recently deleted). */
export function toastDeleted(name: string, restore?: (name: string) => Promise<unknown>) {
  toast.success(`${name} deleted`, {
    description: `Restore it from Recently deleted within ${RETENTION_DAYS} days.`,
    action: restore && {
      label: 'Undo',
      onClick: () =>
        void restore(name)
          .then(() => toast.success(`${name} restored`))
          .catch((error) => handleApiError(error, `Could not restore ${name}`)),
    },
  })
}
