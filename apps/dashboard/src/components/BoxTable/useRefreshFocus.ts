/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { type FocusEvent as ReactFocusEvent, useLayoutEffect, useRef } from 'react'

/** Chromium can blur a disabled control before layout effects run, so capture focus while the page is unlocked. */
export function useRefreshFocus(locked: boolean, boxId?: string) {
  const focused = useRef<{ target: HTMLElement; boxId?: string } | null>(null)

  useLayoutEffect(() => {
    const saved = focused.current
    if (!saved) return
    const { target } = saved
    // Navigation can keep a button focused while React reuses it for another Box.
    if (saved.boxId !== boxId) {
      focused.current = !locked && document.activeElement === target ? { target, boxId } : null
      return
    }
    if (locked) {
      // Visiting search and then leaving it also leaves the body active.
      const cancelRestore = (event: FocusEvent) => {
        if (event.target !== document.body) focused.current = null
      }
      document.addEventListener('focusin', cancelRestore, true)
      return () => document.removeEventListener('focusin', cancelRestore, true)
    }
    if (document.activeElement === target) return
    focused.current = null
    if (document.activeElement === document.body && target.isConnected && !target.matches(':disabled')) {
      target.focus({ preventScroll: true })
    }
  }, [locked, boxId])

  return {
    onFocusCapture({ target }: ReactFocusEvent<HTMLElement>) {
      if (!locked) focused.current = { target, boxId }
    },
    onBlurCapture() {
      if (!locked) focused.current = null
    },
  }
}
