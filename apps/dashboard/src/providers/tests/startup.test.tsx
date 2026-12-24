// @vitest-environment jsdom
/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { act, Suspense, type ReactNode } from 'react'
import type { Root } from 'react-dom/client'
import { ErrorBoundary } from 'react-error-boundary'
import { afterEach, expect, it, vi } from 'vitest'

const mount = vi.hoisted(() => vi.fn<(root: Root) => void>())

afterEach(() => {
  const root = mount.mock.calls[0]?.[0]
  act(() => root?.unmount())
  document.body.replaceChildren()
  mount.mockReset()
  vi.doUnmock('../../main')
  vi.doUnmock('react-oidc-context')
  vi.unstubAllGlobals()
  vi.unstubAllEnvs()
  vi.resetModules()
})

async function boot(mocking: boolean, beforeMount?: () => Promise<void>) {
  const loadAuth = vi.fn(() => ({ AuthProvider: ({ children }: { children: ReactNode }) => children }))
  vi.doMock('react-oidc-context', loadAuth)
  vi.doMock('../../main', async () => {
    await beforeMount?.()
    return { mountConsole: mount }
  })
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true)
  vi.stubEnv('VITE_ENABLE_MOCKING', String(mocking))
  vi.stubEnv('VITE_BASE_API_URL', 'https://api.example.test')
  const host = document.createElement('div')
  host.id = 'root'
  document.body.append(host)
  await act(async () => {
    await import('../../entry')
    await vi.waitFor(() => expect(mount).toHaveBeenCalledOnce())
  })
  return { host, root: mount.mock.calls[0][0], loadAuth }
}

async function expectContent(host: HTMLElement, content: string) {
  await vi.waitFor(async () => {
    await act(async () => new Promise<void>((resolve) => setTimeout(resolve, 0)))
    expect(host.textContent).toBe(content)
  })
}

it('defers the sign-in library until the configuration provider loads', async () => {
  vi.stubGlobal('fetch', vi.fn().mockResolvedValue(Response.json({})))
  const { loadAuth } = await boot(false)
  expect(loadAuth).not.toHaveBeenCalled()
  await import('../ConfigProvider')
  expect(loadAuth).toHaveBeenCalledOnce()
})

it('starts public config before mount and shares the pending read without suspending startup', async () => {
  let complete!: (response: Response) => void
  const pending = new Promise<Response>((resolve) => {
    complete = resolve
  })
  const read = vi.fn(() => pending)
  vi.stubGlobal('fetch', read)
  const { root, host } = await boot(false)
  expect(read).toHaveBeenCalledWith('https://api.example.test/config', { signal: expect.any(AbortSignal) })
  expect(read.mock.invocationCallOrder[0]).toBeLessThan(mount.mock.invocationCallOrder[0])
  const { QueryProvider } = await import('../QueryProvider')
  const { ConfigProvider } = await import('../ConfigProvider')
  act(() =>
    root.render(
      <QueryProvider>
        <Suspense fallback="waiting">
          <ConfigProvider>ready</ConfigProvider>
        </Suspense>
      </QueryProvider>,
    ),
  )
  expect(host.textContent).toBe('Loading your session…')
  await act(async () => complete(Response.json({ oidc: { issuer: 'https://auth.example.test', clientId: 'console' } })))
  await expectContent(host, 'ready')
  expect(read).toHaveBeenCalledOnce()
})

it('leaves mock config to the application after worker startup', async () => {
  const read = vi.fn()
  vi.stubGlobal('fetch', read)
  await boot(true)
  expect(read).not.toHaveBeenCalled()
})

it('reads configuration again if the endpoint recovers before the application loads', async () => {
  const { QueryProvider, queryClient } = await import('../QueryProvider')
  const { queryKeys } = await import('../../hooks/queries/queryKeys')
  const key = queryKeys.config.all
  queryClient.setQueryDefaults(key, { retry: false })
  const read = vi
    .fn()
    .mockResolvedValueOnce(new Response(null, { status: 503 }))
    .mockResolvedValueOnce(Response.json({ oidc: { issuer: 'https://auth.example.test', clientId: 'console' } }))
  vi.stubGlobal('fetch', read)
  const { host, root } = await boot(false, async () => {
    await vi.waitFor(() => expect(queryClient.getQueryState(key)?.status).toBe('error'))
  })
  const { ConfigProvider } = await import('../ConfigProvider')
  await act(async () => {
    root.render(
      <ErrorBoundary fallback="failed">
        <QueryProvider>
          <Suspense fallback="waiting">
            <ConfigProvider>recovered</ConfigProvider>
          </Suspense>
        </QueryProvider>
      </ErrorBoundary>,
    )
  })
  await expectContent(host, 'recovered')
  expect(read).toHaveBeenCalledTimes(2)
})

it('skips configuration on Back from hosted sign-in', async () => {
  const read = vi.fn()
  vi.stubGlobal('fetch', read)
  vi.stubGlobal(
    'performance',
    Object.create(performance, { getEntriesByType: { value: () => [{ type: 'back_forward' }] } }),
  )
  const previous = window.history.state
  window.history.replaceState({ boxliteSignIn: true }, '')
  try {
    await boot(false)
    expect(read).not.toHaveBeenCalled()
  } finally {
    window.history.replaceState(previous, '')
  }
})
