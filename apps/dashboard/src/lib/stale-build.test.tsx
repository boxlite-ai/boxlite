// @vitest-environment jsdom
/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { act, lazy, StrictMode, Suspense } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { ErrorBoundary } from 'react-error-boundary'
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'
import { ErrorBoundaryFallback } from '@/components/ErrorBoundaryFallback'
import { rememberFailedLoads } from './stale-build'

let root: Root | undefined
const reload = vi.fn()
const fetchPage = vi.fn<typeof fetch>()
const script = (build: string) => `<script type="module" src="/assets/bootstrap-${build}.js"></script>`

/** The build that this tab runs. */
const run = (build: string) => (document.head.innerHTML = script(build))
/** The build that the server has now. */
const serve = (build: string) => fetchPage.mockImplementation(async () => new Response(script(build)))

/** Vite reports a file it cannot load, then throws the same error to whoever imported the file. */
function failToLoad(): Promise<never> {
  const error = new TypeError('Failed to fetch dynamically imported module: /assets/Agent-old.js')
  window.dispatchEvent(Object.assign(new Event('vite:preloadError'), { payload: error }))
  return Promise.reject(error)
}

function close() {
  act(() => root?.unmount())
  root = undefined
  document.body.innerHTML = ''
}

async function open(load: () => Promise<never>) {
  close()
  reload.mockClear()
  const Page = lazy(load)
  root = createRoot(document.body.appendChild(document.createElement('div')))
  await act(async () =>
    root?.render(
      <StrictMode>
        <ErrorBoundary FallbackComponent={ErrorBoundaryFallback}>
          <Suspense fallback="Opening page">
            <Page />
          </Suspense>
        </ErrorBoundary>
      </StrictMode>,
    ),
  )
  await vi.waitFor(() => act(async () => expect(reload.mock.calls.length || dialog()).toBeTruthy()))
}

const dialog = () => document.querySelector('[role="dialog"]')

function expectReload() {
  expect(dialog()).toBeNull()
  expect(document.body.textContent).toContain('Loading workspace')
  expect(reload).toHaveBeenCalledOnce()
}

function expectDialog() {
  expect(dialog()?.textContent).toContain('Something went wrong')
  expect(reload).not.toHaveBeenCalled()
}

beforeAll(() => rememberFailedLoads())

beforeEach(() => {
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true)
  vi.spyOn(console, 'error').mockImplementation(() => undefined)
  vi.stubGlobal('fetch', fetchPage)
  vi.stubGlobal('location', Object.assign(new URL('https://boxlite.test/dashboard/agents'), { reload }))
  fetchPage.mockReset()
  sessionStorage.clear()
  run('A')
})

afterEach(() => {
  close()
  document.head.innerHTML = ''
  vi.restoreAllMocks()
  vi.unstubAllGlobals()
})

describe('a page file that a deployment removed', () => {
  it('reloads once into the build the server has', async () => {
    serve('B')
    await open(failToLoad)
    expectReload()
    expect(fetchPage).toHaveBeenCalledWith('/', expect.objectContaining({ cache: 'no-store' }))
  })

  it.each<[string, () => void]>([
    ['the server cannot be reached', () => fetchPage.mockRejectedValue(new TypeError('Failed to fetch'))],
    [
      'the server is failing',
      () => fetchPage.mockImplementation(async () => new Response(script('B'), { status: 502 })),
    ],
    ['the server still has this build', () => serve('A')],
    ['the answer names no build', () => fetchPage.mockImplementation(async () => new Response('<h1>Sign in</h1>'))],
  ])('shows the error when %s, and still reloads for a later build', async (_, answer) => {
    answer()
    await open(failToLoad)
    expectDialog()

    serve('B')
    await open(failToLoad)
    expectReload()
  })

  it('reloads again after a rollback and the next deployment', async () => {
    for (const [running, served] of ['AB', 'BA', 'AC']) {
      run(running)
      serve(served)
      await open(failToLoad)
      expectReload()
    }
  })

  it('stops when two servers keep answering with different builds', async () => {
    for (const [running, served] of ['AB', 'BA']) {
      run(running)
      serve(served)
      await open(failToLoad)
      expectReload()
    }
    run('A')
    serve('B')
    await open(failToLoad)
    expectDialog()
  })

  it('shows the error when the browser blocks storage, because a loop could not be stopped', async () => {
    serve('B')
    vi.spyOn(Storage.prototype, 'setItem').mockImplementation(() => {
      throw new DOMException('Blocked', 'SecurityError')
    })
    await open(failToLoad)
    expectDialog()
  })
})

it('leaves an error inside a page alone, even after an optional file failed', async () => {
  serve('B')
  await failToLoad().catch(() => undefined)
  await open(() => Promise.reject(new TypeError('Cannot read properties of undefined')))
  expectDialog()
  expect(fetchPage).not.toHaveBeenCalled()
})
