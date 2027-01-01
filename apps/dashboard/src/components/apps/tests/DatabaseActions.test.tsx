// @vitest-environment jsdom
/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { fireEvent, screen } from '@testing-library/dom'
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { MemoryRouter } from 'react-router-dom'
import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import type { AppDetail } from '@/lib/apps/types'
import { DatabaseTab } from '../tabs/DatabaseTab'
import { VariablesTab } from '../tabs/VariablesTab'
import { EnvironmentSwitcher } from '../EnvironmentSwitcher'

const { post, refetch } = vi.hoisted(() => ({ post: vi.fn(), refetch: vi.fn() }))
const switchEnvironment = vi.fn()
let environmentsReady = false
vi.mock('@/lib/apps/client', () => ({
  useAppsScope: () => ({ canWrite: true, organizationId: 'org', client: { post } }),
  errorText: (error: Error) => error.message,
  errorBody: () => undefined,
}))
const now = Date.now()
vi.mock('@/hooks/queries/useAppsQuery', () => ({
  useAppEnv: () => 'main',
  useAppDatabase: () => ({
    refetch,
    data: {
      status: 'ready',
      tables: [{ name: 'sales', schema: 'public', rows: 20 }],
      backups: ['one', 'two'].map((id) => ({ id, ts: new Date(now).toISOString() })),
    },
  }),
  useTableRows: () => ({ data: { total: 0, columns: [], rows: [] } }),
  useAppEnvironments: () =>
    environmentsReady
      ? { data: [{ name: 'main', status: 'draft' }] }
      : { isError: true, error: new Error('offline'), refetch },
  useAppSecrets: () => ({ isError: true, error: new Error('offline'), refetch }),
}))

const app = {
  id: 'shop',
  name: 'shop',
  environment: 'main',
  database: { injectedInto: [] },
  variables: {},
  secrets: [],
  platformVariables: [],
} as unknown as AppDetail
let root: Root
let cache: QueryClient
beforeEach(() => {
  globalThis.IS_REACT_ACT_ENVIRONMENT = true
  cache = new QueryClient()
  root = createRoot(document.body.appendChild(document.createElement('div')))
  post.mockReset().mockResolvedValue({ data: { rows: [], columns: [] } })
  refetch.mockReset()
  switchEnvironment.mockReset()
  environmentsReady = false
})
afterEach(() => {
  act(() => root.unmount())
  document.body.innerHTML = ''
  cache.clear()
  vi.restoreAllMocks()
})
async function view(section: string) {
  await act(async () =>
    root.render(
      <QueryClientProvider client={cache}>
        <MemoryRouter>
          {section === 'variables' ? (
            <VariablesTab app={app} />
          ) : section === 'env' ? (
            <EnvironmentSwitcher
              appId={app.id}
              appName={app.name}
              current="main"
              onSwitch={switchEnvironment}
              onDelete={vi.fn()}
            />
          ) : (
            <DatabaseTab app={app} section={section} onSection={vi.fn()} onOpenDeployment={vi.fn()} />
          )}
        </MemoryRouter>
      </QueryClientProvider>,
    ),
  )
}
const button = (name: string | RegExp) => screen.getByRole('button', { name })
const editor = () => screen.getByRole<HTMLTextAreaElement>('textbox', { name: 'SQL query' })
const shortcut = async () =>
  act(async () => {
    fireEvent.keyDown(editor(), { key: 'Enter', ctrlKey: true })
  })

it('guards keyboard execution while a database query is pending across tab changes', async () => {
  post.mockReturnValue(new Promise(() => {}))
  await view('sql')
  await shortcut()
  expect(post).toHaveBeenCalledOnce()
  await shortcut()
  expect.soft(post).toHaveBeenCalledOnce()
  await view('tables')
  await view('sql')
  await shortcut()
  expect(post).toHaveBeenCalledOnce()
})

it('hands the current filter to SQL once and preserves the next unsent draft', async () => {
  await view('tables')
  await act(async () => button('Browse').click())
  await act(async () => {
    fireEvent.change(screen.getByPlaceholderText(/Search sales/), { target: { value: "Sam's" } })
  })
  await act(async () => button('Query in SQL console').click())
  await view('sql')
  expect.soft(editor().value).toContain("Sam''s")
  await act(async () => {
    fireEvent.change(editor(), { target: { value: 'select 7' } })
  })
  await view('tables')
  await view('sql')
  expect.soft(editor().value).toBe('select 7')
  expect(post).toHaveBeenCalledOnce()
})

it('clears the SQL error when the failed statement changes', async () => {
  post.mockRejectedValueOnce(new Error('Unknown table'))
  await view('sql')
  await shortcut()
  expect(screen.getByText('Unknown table')).toBeTruthy()
  await act(async () => {
    fireEvent.change(editor(), { target: { value: 'select 7' } })
  })
  expect(screen.queryByText('Unknown table')).toBeNull()
})

async function openRestore() {
  await view('backups')
  await act(async () => screen.getAllByRole('button', { name: 'Restore to main' })[0].click())
  await act(async () => {
    fireEvent.change(screen.getByRole('textbox'), { target: { value: 'main' } })
  })
}

it('blocks a second snapshot restore during the first request', async () => {
  post.mockReturnValue(new Promise(() => {}))
  await openRestore()
  await act(async () => button('Restore').click())
  expect(post).toHaveBeenCalledOnce()
  await view('tables')
  await view('backups')
  expect((screen.getAllByRole('button', { name: 'Restore to main' })[1] as HTMLButtonElement).disabled).toBe(true)
})

it('rechecks the restore window after confirmation', async () => {
  await openRestore()
  vi.spyOn(Date, 'now').mockReturnValue(now + 8 * 3600_000)
  await act(async () => button('Restore').click())
  expect(post).not.toHaveBeenCalled()
  expect(refetch).toHaveBeenCalledOnce()
})

it('keeps the current environment after cancelling an in-flight creation', async () => {
  const saved = Promise.withResolvers<void>()
  post.mockReturnValueOnce(saved.promise)
  environmentsReady = true
  await view('env')
  await act(async () => {
    button(/Switch environment/).dispatchEvent(new MouseEvent('pointerdown', { bubbles: true, button: 0 }))
  })
  await act(async () => screen.getByRole('menuitem', { name: 'New environment' }).click())
  act(() => {
    fireEvent.change(screen.getByPlaceholderText('staging'), { target: { value: 'testenv' } })
  })
  await act(async () => button('Create environment').click())
  expect(post).toHaveBeenCalledOnce()
  await act(async () => button('Cancel').click())
  await act(async () => saved.resolve())
  expect(switchEnvironment).not.toHaveBeenCalled()
})

it.each(['secret', 'import'])('keeps a new variable dialog after a late %s save', async (mode) => {
  const saved = Promise.withResolvers<{ data: null }>()
  post.mockReturnValueOnce(saved.promise)
  await view('variables')
  if (mode === 'secret') {
    await act(async () => button('Add a secret').click())
    act(() => {
      fireEvent.change(screen.getByLabelText('Variable name'), { target: { value: 'EXAMPLE' } })
      fireEvent.change(screen.getByPlaceholderText('Paste the key'), { target: { value: 'fixture' } })
    })
    await act(async () => button('Save and deploy').click())
  } else {
    await act(async () => button('Import .env').click())
    act(() => {
      fireEvent.change(screen.getByRole('textbox'), { target: { value: 'EXAMPLE=fixture' } })
    })
    await act(async () => button('Add 1 and deploy').click())
  }
  expect(post).toHaveBeenCalledOnce()
  await act(async () => button('Cancel').click())
  await act(async () => button('Add a secret').click())
  act(() => {
    fireEvent.change(screen.getByLabelText('Variable name'), { target: { value: 'NEW_DRAFT' } })
  })
  await act(async () => saved.resolve({ data: null }))
  expect(screen.queryByLabelText<HTMLInputElement>('Variable name')?.value).toBe('NEW_DRAFT')
})

it('offers a retry instead of assuming a missing environment source', async () => {
  await view('env')
  await act(async () => {
    button(/Switch environment/).dispatchEvent(new MouseEvent('pointerdown', { bubbles: true, button: 0 }))
  })
  expect(screen.getByRole('menuitem', { name: 'New environment' }).getAttribute('aria-disabled')).toBe('true')
  const retry = screen.queryByRole('menuitem', { name: /retry/i })
  expect(retry).toBeTruthy()
  if (!retry) throw new Error('Missing retry action')
  await act(async () => retry.click())
  expect(refetch).toHaveBeenCalledOnce()
})

it('keeps failed secret reads distinct from empty results and exposes the selection', async () => {
  await view('variables')
  await act(async () => button('Add a secret').click())
  await act(async () => button('Stored secret').click())
  expect.soft(button('Stored secret').getAttribute('aria-pressed')).toBe('true')
  expect.soft(screen.queryByText(/Nothing stored yet/)).toBeNull()
  const retry = screen.queryByRole('button', { name: /retry/i })
  expect(retry).toBeTruthy()
  if (!retry) throw new Error('Missing retry action')
  await act(async () => retry.click())
  expect(refetch).toHaveBeenCalledOnce()
})
