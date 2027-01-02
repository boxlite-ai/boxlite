/* Copyright BoxLite AI, 2026 · SPDX-License-Identifier: AGPL-3.0 */

import { useRef, type FocusEventHandler } from 'react'

/** A controlled dialog can open from several buttons without a Radix trigger. */
export function useDialogFocus(props: {
  onFocusCapture?: FocusEventHandler<HTMLDivElement>
  onCloseAutoFocus?: (event: Event) => void
}) {
  const opener = useRef<HTMLElement | null>(null)
  return {
    onFocusCapture: ((event) => {
      // A child with autoFocus can receive focus before Radix fires onOpenAutoFocus.
      const from = event.relatedTarget
      if (!opener.current && from instanceof HTMLElement && !event.currentTarget.contains(from)) opener.current = from
      props.onFocusCapture?.(event)
    }) satisfies FocusEventHandler<HTMLDivElement>,
    onCloseAutoFocus(event: Event) {
      const target = opener.current
      opener.current = null
      if (props.onCloseAutoFocus) return props.onCloseAutoFocus(event)
      // Let Radix restore an explicit trigger and preserve any new focus after navigation.
      queueMicrotask(() => {
        if (document.activeElement === document.body && target?.isConnected && !target.matches(':disabled')) {
          target.focus()
        }
      })
    },
  }
}
