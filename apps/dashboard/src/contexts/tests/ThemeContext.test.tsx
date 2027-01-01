// @vitest-environment jsdom
/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { within } from '@testing-library/dom'
import { act } from 'react'
import { createRoot } from 'react-dom/client'
import { expect, it, vi } from 'vitest'
import { ThemeProvider, useTheme } from '../ThemeContext'

it.each(['getItem', 'setItem'] as const)('keeps theme controls usable when storage rejects %s', async (method) => {
  globalThis.IS_REACT_ACT_ENVIRONMENT = true
  vi.stubGlobal('matchMedia', () => ({ matches: false }))
  vi.spyOn(Storage.prototype, method).mockImplementation(() => {
    throw new DOMException('Blocked', 'SecurityError')
  })
  function Picker() {
    const { resolvedTheme, setTheme } = useTheme()
    return <button onClick={() => setTheme('light')}>{resolvedTheme}</button>
  }
  const host = document.createElement('div')
  const root = createRoot(host)
  try {
    await act(async () =>
      root.render(
        <ThemeProvider>
          <Picker />
        </ThemeProvider>,
      ),
    )
    expect(host.textContent).toBe('dark')
    await act(async () => within(host).getByRole('button').click())
    expect(host.textContent).toBe('light')
  } finally {
    act(() => root.unmount())
    document.documentElement.classList.remove('light', 'dark')
    vi.restoreAllMocks()
    localStorage.removeItem('boxlite-theme')
    vi.unstubAllGlobals()
  }
})
