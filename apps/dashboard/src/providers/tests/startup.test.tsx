// @vitest-environment jsdom
/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { act, Suspense, type ReactNode } from 'react'
import type { Root } from 'react-dom/client'
import { afterEach, expect, it, vi } from 'vitest'

const mount = vi.hoisted(() => vi.fn<(root: Root) => void>())
vi.mock('../../main', () => ({ mountConsole: mount }))
vi.mock('react-oidc-context', () => ({ AuthProvider: ({ children }: { children: ReactNode }) => children }))

afterEach(() => {
  const root = mount.mock.calls[0]?.[0]
  act(() => root?.unmount())
  document.body.replaceChildren()
  mount.mockReset()
  vi.unstubAllGlobals()
  vi.unstubAllEnvs()
  vi.resetModules()
})

async function boot(mocking: boolean) {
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
  return { host, root: mount.mock.calls[0][0] }
}

it('starts public config before the application mounts and shares the pending read', async () => {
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
  expect(host.textContent).toBe('waiting')
  await act(async () => complete(Response.json({ oidc: { issuer: 'https://auth.example.test', clientId: 'console' } })))
  expect(host.textContent).toBe('ready')
  expect(read).toHaveBeenCalledOnce()
})

it('leaves mock config to the application after worker startup', async () => {
  const read = vi.fn()
  vi.stubGlobal('fetch', read)
  await boot(true)
  expect(read).not.toHaveBeenCalled()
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
