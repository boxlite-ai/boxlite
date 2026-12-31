// @vitest-environment jsdom
/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { act } from 'react'
import { createRoot } from 'react-dom/client'
import { ErrorBoundary } from 'react-error-boundary'
import { expect, it, vi } from 'vitest'
import CodeBlock from './CodeBlock'

vi.mock('./HighlightedCode', () => {
  throw new TypeError('Failed to fetch dynamically imported module: /assets/HighlightedCode-old.js')
})

it('shows plain code when highlighting cannot load', async () => {
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true)
  const logged = vi.spyOn(console, 'error').mockImplementation(() => undefined)
  const page = document.createElement('div')
  const root = createRoot(page)
  await act(async () =>
    root.render(
      <ErrorBoundary fallback="The page crashed">
        <CodeBlock code="boxlite run alpine" language="bash" />
      </ErrorBoundary>,
    ),
  )

  // React reports the failed file, so highlighting was tried.
  await vi.waitFor(() => act(async () => expect(logged).toHaveBeenCalled()))
  expect(page.textContent).toContain('boxlite run alpine')
  act(() => root.unmount())
  vi.restoreAllMocks()
  vi.unstubAllGlobals()
})
