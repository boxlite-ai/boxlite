/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { createContext, useContext, useEffect, useRef } from 'react'

export const BoxSearchShortcut = createContext(true)
export const BOX_SEARCH_SHORTCUT_KEY = 'boxlite-box-search-shortcut'

export function useSearchShortcut() {
  const tools = useRef<HTMLDivElement>(null)
  const shortcutEnabled = useContext(BoxSearchShortcut)
  useEffect(() => {
    if (!shortcutEnabled) return
    const focusSearch = (event: KeyboardEvent) => {
      if (
        event.key !== '/' ||
        event.defaultPrevented ||
        event.metaKey ||
        event.ctrlKey ||
        event.altKey ||
        document.querySelector('[role="dialog"],[role="alertdialog"],[role="menu"]') ||
        (event.target instanceof Element && event.target.closest('input,textarea,select,[contenteditable],.xterm'))
      )
        return
      const input = tools.current?.querySelector('input')
      if (input?.offsetWidth) {
        event.preventDefault()
        input.select()
      }
    }
    document.addEventListener('keydown', focusSearch)
    return () => document.removeEventListener('keydown', focusSearch)
  }, [shortcutEnabled])
  return { tools, shortcutEnabled }
}
