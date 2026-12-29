/*
 * Copyright 2025 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { useCallback, useRef, useState, type ReactNode } from 'react'
import { FlatButton, TEXT_INPUT, DIALOG_FRAME } from './spec'
import { cn } from '@/lib/utils'

// One confirmation for every App screen. It names what the action touches and
// what it leaves alone; irreversible actions ask the user to type the name of
// what they are removing, so a misclick cannot delete an environment.

export interface ConfirmOptions {
  title: string
  body: ReactNode
  confirmLabel: string
  danger?: boolean
  /** Irreversible: the confirm button stays off until this exact text is typed. */
  typeToConfirm?: string
}

// A menu item unmounts when its dialog opens. Radix labels the menu with its persistent trigger.
export function useMenuReturnFocus() {
  const trigger = useRef<HTMLElement | null>(null)
  const remember = useCallback(() => {
    const id = document.activeElement?.closest('[role="menu"]')?.getAttribute('aria-labelledby')
    trigger.current = id ? document.getElementById(id) : null
  }, [])
  const restore = (event: Event) => {
    const button = trigger.current
    trigger.current = null
    if (button?.isConnected) {
      event.preventDefault()
      button.focus()
    }
  }
  return { remember, restore }
}

export function useConfirm(): [(options: ConfirmOptions) => Promise<boolean>, ReactNode] {
  const { remember, restore } = useMenuReturnFocus()
  const [options, setOptions] = useState<ConfirmOptions | null>(null)
  const [typed, setTyped] = useState('')
  const resolver = useRef<((ok: boolean) => void) | null>(null)

  const confirm = useCallback(
    (next: ConfirmOptions) => {
      remember()
      setTyped('')
      setOptions(next)
      return new Promise<boolean>((resolve) => {
        resolver.current = resolve
      })
    },
    [remember],
  )

  const close = (ok: boolean) => {
    resolver.current?.(ok)
    resolver.current = null
    setOptions(null)
  }

  const blocked = !!options?.typeToConfirm && typed !== options.typeToConfirm

  const element = (
    <Dialog open={!!options} onOpenChange={(open) => !open && close(false)}>
      {options && (
        <DialogContent
          onCloseAutoFocus={restore}
          className={cn(
            DIALOG_FRAME,
            'max-h-[calc(100dvh-2rem)] max-w-[480px] overflow-y-auto font-sans text-body [overflow-wrap:anywhere] [@media(max-height:400px)]:gap-2',
          )}
        >
          <DialogHeader>
            <DialogTitle className="pr-6 font-display text-section font-semibold">{options.title}</DialogTitle>
          </DialogHeader>
          <div data-slot="dialog-body" className="-my-1 flex min-h-12 flex-col gap-4 overflow-y-auto px-6 py-1">
            <DialogDescription asChild>
              <div className="leading-[1.6]">{options.body}</div>
            </DialogDescription>
            {options.typeToConfirm && (
              <label className="flex flex-col gap-2">
                <span className="text-muted-foreground">
                  Type <span className="text-foreground">{options.typeToConfirm}</span> to confirm
                </span>
                <input
                  autoFocus
                  onFocus={(event) => event.currentTarget.scrollIntoView?.({ block: 'nearest' })}
                  value={typed}
                  onChange={(e) => setTyped(e.target.value)}
                  onKeyDown={(e) => e.key === 'Enter' && !blocked && close(true)}
                  className={cn(TEXT_INPUT, 'h-10 scroll-m-1')}
                />
              </label>
            )}
          </div>
          <DialogFooter className="justify-end [@media(max-height:400px)]:flex-row">
            <FlatButton onClick={() => close(false)}>Cancel</FlatButton>
            <FlatButton
              className="h-auto min-h-9 shrink whitespace-normal py-2 leading-snug"
              variant={options.danger ? 'dangerSolid' : 'primary'}
              disabled={blocked}
              onClick={() => close(true)}
            >
              {options.confirmLabel}
            </FlatButton>
          </DialogFooter>
        </DialogContent>
      )}
    </Dialog>
  )

  return [confirm, element]
}
