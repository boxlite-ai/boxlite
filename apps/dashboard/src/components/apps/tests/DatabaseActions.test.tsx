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
let storedSecrets: { name: string }[] | undefined
let canWrite = true
vi.mock('@/lib/apps/client', () => ({
  useAppsScope: () => ({ canWrite, organizationId: 'org', client: { post } }),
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
      ? { data: ['main', 'staging'].map((name) => ({ name, status: 'draft' })) }
      : { isError: true, error: new Error('offline'), refetch },
  useAppSecrets: () =>
    storedSecrets ? { data: storedSecrets } : { isError: true, error: new Error('offline'), refetch },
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
  storedSecrets = undefined
  canWrite = true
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
function editQuery(value: string) {
  act(() => {
    fireEvent.change(editor(), { target: { value } })
  })
}

it('labels retained SQL rows with the successful query after main rejects a schema change', async () => {
  post.mockResolvedValueOnce({ data: { columns: ['value'], rows: [[1]] } })
  await view('sql')
  editQuery('select 1')
  await shortcut()
  expect(screen.getByRole('row', { name: '1 1' })).toBeTruthy()

  editQuery('CREATE TABLE example (id int)')
  await shortcut()
  expect(screen.getByTestId('sql-error').textContent).toContain('through a migration')
  expect(post).toHaveBeenCalledOnce()
  editQuery('select 2')
  expect(screen.queryByTestId('sql-error')).toBeNull()
  expect(screen.getByRole('row', { name: '1 1' })).toBeTruthy()
  expect(screen.getByText(/of an earlier query/).textContent).toContain('select 1')
})

it.each([false, true])('waits for pending SQL before a table handoff (edited: %s)', async (edited) => {
  const pending = Promise.withResolvers<{ data: { columns: string[]; rows: number[][] } }>()
  post.mockReturnValueOnce(pending.promise)
  await view('sql')
  await shortcut()
  await view('tables')
  await act(async () => button('Browse').click())
  await act(async () => button('Query in SQL console').click())
  await view('sql')
  const query = editor().value
  expect(query).toContain('from public."sales"')
  expect(post).toHaveBeenCalledOnce()
  if (edited) editQuery('select 2')

  await act(async () => {
    pending.resolve({ data: { columns: [], rows: [] } })
    await vi.waitFor(() => expect(cache.isMutating()).toBe(0))
  })
  if (!edited) expect(post).toHaveBeenLastCalledWith('/apps/shop/envs/main/db/sql', { query, write: false })
  await view('tables')
  await view('sql')
  expect(editor().value).toBe(edited ? 'select 2' : query)
  expect(post).toHaveBeenCalledTimes(edited ? 1 : 2)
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

it('submits just one query plan on a rapid double click', async () => {
  post.mockReturnValue(new Promise(() => {}))
  await view('sql')
  const explain = button('Explain')
  await act(async () => {
    explain.click()
    explain.click()
  })
  expect(post).toHaveBeenCalledExactlyOnceWith('/apps/shop/envs/main/db/sql', { query: editor().value, explain: true })
})

it('keeps the SQL shortcut from bypassing the blank query and read-only restrictions', async () => {
  canWrite = false
  await view('sql')
  for (const value of ['  ', 'DELETE FROM sales']) {
    editQuery(value)
    expect(screen.getByRole<HTMLButtonElement>('button', { name: /^Run / }).disabled).toBe(true)
    await shortcut()
    expect(screen.queryByRole('dialog')).toBeNull()
    expect(post).not.toHaveBeenCalled()
  }
  editQuery('SELECT * FROM sales')
  await shortcut()
  expect(post).toHaveBeenCalledExactlyOnceWith('/apps/shop/envs/main/db/sql', {
    query: 'SELECT * FROM sales',
    write: false,
  })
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
  editQuery('select 7')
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
  editQuery('select 7')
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

it('leaves backups available when a typed restore is cancelled', async () => {
  await openRestore()
  await act(async () => button('Cancel').click())
  expect(screen.queryByRole('dialog')).toBeNull()
  expect(post).not.toHaveBeenCalled()
  const restores = screen.getAllByRole<HTMLButtonElement>('button', { name: 'Restore to main' })
  expect(restores.map((restore) => restore.disabled)).toEqual([false, false])
})

it('rechecks the restore window after confirmation', async () => {
  await openRestore()
  vi.spyOn(Date, 'now').mockReturnValue(now + 8 * 3600_000)
  await act(async () => button('Restore').click())
  expect(post).not.toHaveBeenCalled()
  expect(refetch).toHaveBeenCalledOnce()
})

async function openEnvironmentCreation() {
  environmentsReady = true
  await view('env')
  await act(async () => {
    button(/Switch environment/).dispatchEvent(new MouseEvent('pointerdown', { bubbles: true, button: 0 }))
  })
  await act(async () => screen.getByRole('menuitem', { name: 'New environment' }).click())
  act(() => {
    fireEvent.change(screen.getByPlaceholderText('staging'), { target: { value: 'testenv' } })
  })
}

it('uses the chosen environment and data when creating a branch and switches on success', async () => {
  await openEnvironmentCreation()
  await act(async () => screen.getByRole('radio', { name: /Branch from staging with its data/ }).click())
  await act(async () => button('Create environment').click())
  expect(post).toHaveBeenCalledExactlyOnceWith('/apps/shop/envs', { name: 'testenv', from: 'staging', with_data: true })
  expect(switchEnvironment).toHaveBeenCalledExactlyOnceWith('testenv')
})

it('keeps the current environment after cancelling an in-flight creation', async () => {
  const saved = Promise.withResolvers<void>()
  post.mockReturnValueOnce(saved.promise)
  await openEnvironmentCreation()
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

async function openStoredSecret() {
  await view('variables')
  await act(async () => button('Add a secret').click())
  await act(async () => button('Stored secret').click())
}

it('requires an available secret and deploys only the selected reference', async () => {
  storedSecrets = []
  await openStoredSecret()
  act(() => {
    fireEvent.change(screen.getByLabelText('Variable name'), { target: { value: 'API_KEY' } })
  })
  const save = screen.getByRole<HTMLButtonElement>('button', { name: 'Save and deploy' })
  expect(screen.getByText(/Nothing stored yet/)).toBeTruthy()
  expect(save.disabled).toBe(true)

  storedSecrets = [{ name: 'app/local' }, { name: 'shared' }]
  await view('variables')
  act(() => {
    fireEvent.change(screen.getByRole('combobox', { name: 'Secret' }), { target: { value: 'shared' } })
  })
  await act(async () => save.click())
  expect(post).toHaveBeenCalledExactlyOnceWith(
    '/apps/shop/actions',
    {
      type: 'referenceSecret',
      name: 'API_KEY',
      from: 'shared',
    },
    { params: { env: 'main' } },
  )
})

it('keeps failed secret reads distinct from empty results and exposes the selection', async () => {
  await openStoredSecret()
  expect.soft(button('Stored secret').getAttribute('aria-pressed')).toBe('true')
  expect.soft(screen.queryByText(/Nothing stored yet/)).toBeNull()
  const retry = screen.queryByRole('button', { name: /retry/i })
  expect(retry).toBeTruthy()
  if (!retry) throw new Error('Missing retry action')
  await act(async () => retry.click())
  expect(refetch).toHaveBeenCalledOnce()
})
