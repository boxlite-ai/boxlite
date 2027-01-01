/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogClose,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
  DialogTrigger,
} from '@/components/ui/dialog'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { Plus } from '@/components/ui/icon'
import React, { useRef, useState } from 'react'

interface CreateOrganizationInvitationDialogProps {
  onCreateInvitation: (email: string) => Promise<boolean>
  className?: string
}

/** Collects an invite email; the caller sends it and returns whether the dialog can close. */
export const CreateOrganizationInvitationDialog: React.FC<CreateOrganizationInvitationDialogProps> = ({
  onCreateInvitation,
  className,
}) => {
  const [open, setOpen] = useState(false)
  const [email, setEmail] = useState('')
  const [loading, setLoading] = useState(false)
  const submitting = useRef(false)
  const draft = useRef(0)

  const changeEmail = (value: string) => {
    draft.current++
    setEmail(value)
  }

  const handleCreateInvitation = async () => {
    if (submitting.current || !email.trim()) return
    const submitted = draft.current
    submitting.current = true
    setLoading(true)
    try {
      if ((await onCreateInvitation(email.trim())) && submitted === draft.current) {
        setOpen(false)
        changeEmail('')
      }
    } finally {
      submitting.current = false
      setLoading(false)
    }
  }

  return (
    <Dialog
      open={open}
      onOpenChange={(isOpen) => {
        setOpen(isOpen)
        if (!isOpen) {
          changeEmail('')
        }
      }}
    >
      <DialogTrigger asChild>
        <Button variant="default" size="default" className={className} title="Invite member">
          <Plus className="w-4 h-4" />
          Invite member
        </Button>
      </DialogTrigger>
      <DialogContent>
        <DialogHeader>
          <DialogTitle>Invite member</DialogTitle>
          <DialogDescription>
            Members have full access to the organization. The invitee accepts after signing in with this email.
          </DialogDescription>
        </DialogHeader>
        <form
          id="invitation-form"
          className="space-y-6 overflow-y-auto px-1 pb-1"
          onSubmit={async (e) => {
            e.preventDefault()
            await handleCreateInvitation()
          }}
        >
          <div className="space-y-3">
            <Label htmlFor="email">Email</Label>
            <Input
              id="email"
              value={email}
              type="email"
              onChange={(e) => changeEmail(e.target.value)}
              placeholder="mail@example.com"
            />
          </div>
        </form>

        <DialogFooter>
          <DialogClose asChild>
            <Button type="button" variant="secondary" disabled={loading}>
              Cancel
            </Button>
          </DialogClose>
          <Button type="submit" form="invitation-form" variant="default" disabled={loading || !email.trim()}>
            {loading ? 'Inviting...' : 'Invite'}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
