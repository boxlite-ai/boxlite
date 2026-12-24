// @vitest-environment jsdom
/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import LoadingFallback from './LoadingFallback'
import { ResourceLoadingState } from './ResourceLayout'

let root: Root
beforeEach(() => {
  globalThis.IS_REACT_ACT_ENVIRONMENT = true
  vi.useFakeTimers()
  root = createRoot(document.body.appendChild(document.createElement('div')))
})
afterEach(() => {
  act(() => root.unmount())
  vi.useRealTimers()
  document.body.replaceChildren()
  window.history.replaceState({}, '', '/')
})

function enter(path: string) {
  window.history.replaceState({}, '', path)
  act(() => root.render(<LoadingFallback />))
}

it('shows only the public Boxes frame before admission and defers help', () => {
  enter('/dashboard/boxes')
  expect(document.body.textContent).toContain('Boxes')
  expect(document.querySelector('nav,button,a,input')).toBeNull()
  const status = document.querySelector('[role=status]')
  expect(status?.textContent).toContain('Loading')
  act(() => vi.advanceTimersByTime(899))
  expect(status?.classList.contains('sr-only')).toBe(true)
  act(() => vi.advanceTimersByTime(1))
  expect(status?.classList.contains('sr-only')).toBe(false)
  act(() => vi.advanceTimersByTime(4099))
  expect(document.querySelector('a')).toBeNull()
  act(() => vi.advanceTimersByTime(1))
  expect(document.querySelector('a')?.textContent).toBe('Contact support')
})

it('paints the mobile search and filter labels without exposing controls or private values', () => {
  enter('/dashboard/boxes?q=private-name&box=private-id')
  const toolbar = document.querySelector('.box-toolbar[aria-hidden="true"]')
  expect(toolbar?.querySelector('.resource-filter')?.textContent).toBe('Name or ID')
  expect(toolbar?.querySelector('.box-filter-toggle')?.textContent).toBe('Filter')
  expect(document.body.textContent).not.toMatch(/private-name|private-id/)
  expect(document.querySelector('input, button, a, [tabindex]')).toBeNull()
})

it.each(['/logout', '/dashboard/boxes?onboarding=1', '/dashboard/boxes/private-identifier'])(
  'does not guess a Boxes title or expose a resource name for %s',
  (path) => {
    enter(path)
    expect(document.body.textContent).not.toMatch(/Boxes|private-identifier/)
    expect(document.querySelector('nav,button,a,input')).toBeNull()
  },
)

it('cancels the entry deadlines when work finishes and leaves no placeholder on a fast response', () => {
  enter('/dashboard/boxes')
  act(() => vi.advanceTimersByTime(800))
  act(() => root.render(<ResourceLoadingState title="Loading volumes…" />))
  expect(document.querySelector('[role=status]')?.textContent).toBe('Loading volumes…')
  expect(document.querySelector('svg')).toBeNull()
  act(() => root.render(<main>Volumes</main>))
  expect(vi.getTimerCount()).toBe(0)
  act(() => vi.advanceTimersByTime(5000))
  expect(document.body.textContent).toBe('Volumes')
})
