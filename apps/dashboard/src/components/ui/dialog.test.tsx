// @vitest-environment jsdom
import { act } from 'react'
import { createRoot } from 'react-dom/client'
import { expect, it, vi } from 'vitest'
import { Dialog, DialogContent, DialogTitle } from './dialog'
import { Sheet, SheetContent, SheetTitle } from './sheet'
import { AlertDialog, AlertDialogCancel, AlertDialogContent, AlertDialogTitle } from './alert-dialog'

it.each(['dialog', 'alert', 'autofocus', 'sheet'])(
  'restores the opener after closing a controlled %s',
  async (kind) => {
    globalThis.IS_REACT_ACT_ENVIRONMENT = true
    const host = document.body.appendChild(document.createElement('div'))
    const root = createRoot(host)
    const render = (open: boolean) =>
      act(async () =>
        root.render(
          <>
            <button>Open</button>
            {kind === 'sheet' ? (
              <Sheet open={open}>
                <SheetContent aria-describedby={undefined}>
                  <SheetTitle>SDK example</SheetTitle>
                  <input aria-label="Name" />
                </SheetContent>
              </Sheet>
            ) : kind === 'alert' ? (
              <AlertDialog open={open}>
                <AlertDialogContent aria-describedby={undefined}>
                  <AlertDialogTitle>Delete volume</AlertDialogTitle>
                  <AlertDialogCancel>Cancel</AlertDialogCancel>
                </AlertDialogContent>
              </AlertDialog>
            ) : (
              <Dialog open={open}>
                <DialogContent aria-describedby={undefined}>
                  <DialogTitle>New volume</DialogTitle>
                  <input aria-label="Name" autoFocus={kind === 'autofocus'} />
                </DialogContent>
              </Dialog>
            )}
          </>,
        ),
      )
    try {
      await render(false)
      const opener = host.querySelector('button')
      if (!opener) throw new Error('Missing dialog opener')
      opener.focus()
      await render(true)
      expect(document.activeElement?.closest('[role="dialog"],[role="alertdialog"]')).toBeTruthy()
      await render(false)
      await vi.waitFor(() => expect(document.activeElement).toBe(opener))
    } finally {
      act(() => root.unmount())
      host.remove()
    }
  },
)

it('honors showCloseButton without removing dialog content', () => {
  globalThis.IS_REACT_ACT_ENVIRONMENT = true
  const host = document.createElement('div')
  document.body.appendChild(host)
  const root = createRoot(host)
  try {
    act(() =>
      root.render(
        <Dialog open>
          <DialogContent showCloseButton={false} aria-describedby={undefined}>
            <DialogTitle>Create resource</DialogTitle>
          </DialogContent>
        </Dialog>,
      ),
    )
    expect(document.querySelector('[role="dialog"]')).not.toBeNull()
    expect(document.querySelector('[data-slot="dialog-close"]')).toBeNull()
  } finally {
    act(() => root.unmount())
    host.remove()
  }
})
