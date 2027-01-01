/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import React from 'react'
import {
  Dialog,
  DialogClose,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { Button } from '@/components/ui/button'

interface RemoveOrganizationMemberDialogProps {
  email: string
  open: boolean
  onOpenChange: (open: boolean) => void
  onRemoveMember: () => Promise<boolean>
  loading: boolean
}

export const RemoveOrganizationMemberDialog: React.FC<RemoveOrganizationMemberDialogProps> = ({
  email,
  open,
  onOpenChange,
  onRemoveMember,
  loading,
}) => {
  const handleRemoveMember = async () => {
    const success = await onRemoveMember()
    if (success) {
      onOpenChange(false)
    }
  }

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent>
        <DialogHeader>
          <DialogTitle>Remove Member</DialogTitle>
          <DialogDescription>
            Remove <strong className="[overflow-wrap:anywhere]">{email}</strong> from this organization? Their API keys
            will stop working.
          </DialogDescription>
        </DialogHeader>
        <DialogFooter>
          <DialogClose asChild>
            <Button type="button" variant="secondary" disabled={loading}>
              Cancel
            </Button>
          </DialogClose>
          {loading ? (
            <Button type="button" variant="default" disabled>
              Removing...
            </Button>
          ) : (
            <Button variant="destructive" onClick={handleRemoveMember}>
              Remove
            </Button>
          )}
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
