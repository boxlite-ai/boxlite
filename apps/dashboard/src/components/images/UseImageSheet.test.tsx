// @vitest-environment jsdom
/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { screen } from '@testing-library/dom'
import { act } from 'react'
import { createRoot } from 'react-dom/client'
import { MemoryRouter } from 'react-router-dom'
import { expect, it, vi } from 'vitest'
import { UseImageSheet } from './UseImageSheet'

vi.mock('@/components/CodeBlock', () => ({ default: ({ code }: { code: string }) => <pre>{code}</pre> }))

it('associates the selected language with the corresponding image snippet on every switch', async () => {
  globalThis.IS_REACT_ACT_ENVIRONMENT = true
  const host = document.body.appendChild(document.createElement('div'))
  const root = createRoot(host)
  try {
    await act(async () =>
      root.render(
        <MemoryRouter>
          <UseImageSheet imageRef="example:v1" onClose={vi.fn()} />
        </MemoryRouter>,
      ),
    )
    for (const [name, marker] of Object.entries({
      Python: 'BoxOptions',
      Node: 'const box',
      Go: 'rt.Create',
      CLI: 'boxlite run',
    })) {
      const tab = screen.getByRole('tab', { name })
      act(() => tab.dispatchEvent(new MouseEvent('mousedown', { bubbles: true, button: 0 })))
      expect(tab.getAttribute('aria-selected')).toBe('true')
      const panel = document.getElementById(tab.getAttribute('aria-controls') ?? '')
      expect(panel?.getAttribute('role')).toBe('tabpanel')
      expect(panel?.getAttribute('aria-labelledby')).toBe(tab.id)
      expect(panel?.textContent).toContain(marker)
      expect(panel?.textContent).toContain('example:v1')
    }
  } finally {
    act(() => root.unmount())
    host.remove()
    localStorage.clear()
  }
})
