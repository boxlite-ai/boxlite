// @vitest-environment jsdom
/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { fireEvent, screen, waitFor } from '@testing-library/dom'
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { MemoryRouter } from 'react-router-dom'
import { toast } from 'sonner'
import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import { queryKeys } from '@/hooks/queries/queryKeys'
import type { AppDetail } from '@/lib/apps/types'
import { DatabaseTab } from '../tabs/DatabaseTab'
import { VariablesTab } from '../tabs/VariablesTab'
import { EnvironmentSwitcher } from '../EnvironmentSwitcher'

const { post, refetch } = vi.hoisted(() => ({ post: vi.fn(), refetch: vi.fn() }))
const switchEnvironment = vi.fn()
vi.mock('sonner', () => ({ toast: { success: vi.fn(), error: vi.fn() } }))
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
  vi.mocked(toast.success).mockClear()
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
async function view(section: string, variables = app.variables) {
  await act(async () =>
    root.render(
      <QueryClientProvider client={cache}>
        <MemoryRouter>
          {section === 'variables' ? (
            <VariablesTab app={{ ...app, variables }} />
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

function change(field: HTMLElement, value: string) {
  act(() => {
    fireEvent.change(field, { target: { value } })
  })
}

it.each(['name', 'source', 'data'])('keeps a new environment %s edit when creation succeeds', async (edit) => {
  const saved = Promise.withResolvers<void>()
  post.mockReturnValueOnce(saved.promise)
  await openEnvironmentCreation()
  await act(async () => button('Create environment').click())
  const name = () => screen.getByPlaceholderText<HTMLInputElement>('staging')
  const source = edit === 'data' ? /Branch from main with its data/ : /Branch from staging.*schema only/
  const branch = () => screen.getByRole('radio', { name: source })
  if (edit === 'name') change(name(), 'Preview')
  else await act(async () => branch().click())
  await act(async () => {
    fireEvent.keyDown(name(), { key: 'Enter' })
    saved.resolve()
    await vi.waitFor(() => expect(cache.isMutating()).toBe(0))
  })
  expect(post).toHaveBeenCalledExactlyOnceWith('/apps/shop/envs', { name: 'testenv', from: 'main', with_data: false })
  expect(toast.success).toHaveBeenCalledExactlyOnceWith('testenv created')
  expect(switchEnvironment).not.toHaveBeenCalled()
  expect(name().value).toBe(edit === 'name' ? 'preview' : 'testenv')
  if (edit !== 'name') expect(branch().getAttribute('aria-checked')).toBe('true')
  expect(button('Create environment').matches(':disabled')).toBe(false)
})

function deferVariableSave() {
  const saved = Promise.withResolvers<{ data: AppDetail | null }>()
  post.mockReturnValueOnce(saved.promise)
  return (data: AppDetail | null = null) => act(async () => saved.resolve({ data }))
}

it.each([
  ['Add variable', 'value'],
  ['Add variable', 'name'],
  ['Add variable', 'reopen'],
  ['Edit', 'value'],
  ['Edit', 'reopen'],
])('preserves an inline draft after %s and a subsequent %s', async (open, edit) => {
  const finish = deferVariableSave()
  await view('variables', { LOG_LEVEL: 'info' })
  const adding = open === 'Add variable'
  const name = () => screen.getByLabelText<HTMLInputElement>('Variable name')
  const value = () => screen.getByLabelText<HTMLInputElement>('Variable value')
  await act(async () => button(open).click())
  if (adding) change(name(), 'page-size')
  change(value(), 'first')
  await act(async () => button('Save and deploy').click())
  if (edit === 'reopen') {
    await act(async () => button('Cancel').click())
    await act(async () => button(open).click())
    if (adding) change(name(), 'next')
  }
  if (edit === 'name') change(name(), 'next')
  else change(value(), 'second')
  await act(async () => {
    fireEvent.keyDown(value(), { key: 'Enter' })
  })
  await finish()
  const submitted = adding ? 'PAGE_SIZE' : 'LOG_LEVEL'
  expect(post).toHaveBeenCalledExactlyOnceWith(
    '/apps/shop/actions',
    { type: 'setVariable', name: submitted, value: 'first' },
    { params: { env: 'main' } },
  )
  expect(toast.success).toHaveBeenCalledExactlyOnceWith(`${submitted} ${adding ? 'added' : 'changed'}`)
  expect(name().value).toBe(adding && edit !== 'value' ? 'NEXT' : submitted)
  expect(value().value).toBe(edit === 'name' ? 'first' : 'second')
  await waitFor(() => expect(button('Save and deploy').matches(':disabled')).toBe(false))
})

it('resubmits a retained variable only over its own confirmed value', async () => {
  const finish = deferVariableSave()
  await view('variables')
  await act(async () => button('Add variable').click())
  change(screen.getByLabelText('Variable name'), 'PAGE_SIZE')
  change(screen.getByLabelText('Variable value'), '10')
  const save = () => button('Save and deploy')
  await act(async () => save().click())
  change(screen.getByLabelText('Variable value'), '20')
  await finish({ ...app, releases: [], variables: { PAGE_SIZE: '10' } })
  const key = queryKeys.apps.detail('org', app.id, app.environment)
  const confirmed = cache.getQueryData<AppDetail>(key)
  if (!confirmed) throw new Error('Missing saved App detail')
  await view('variables', confirmed.variables)
  expect(screen.getByLabelText<HTMLInputElement>('Variable value').value).toBe('20')
  await waitFor(() => expect(save().matches(':disabled')).toBe(false))
  await view('variables', { PAGE_SIZE: '30' })
  expect(save().matches(':disabled')).toBe(true)
  await act(async () => save().click())
  expect(post).toHaveBeenCalledOnce()
  await view('variables', confirmed.variables)
  post.mockResolvedValueOnce({ data: null })
  await act(async () => save().click())
  expect(post).toHaveBeenCalledTimes(2)
  expect(post).toHaveBeenLastCalledWith(
    '/apps/shop/actions',
    { type: 'setVariable', name: 'PAGE_SIZE', value: '20' },
    { params: { env: 'main' } },
  )
})

it('closes only the saved variable row when another inline draft is open', async () => {
  const finish = deferVariableSave()
  await view('variables', { LOG_LEVEL: 'info' })
  await act(async () => button('Edit').click())
  change(screen.getByLabelText('Variable value'), 'debug')
  await act(async () => button('Save and deploy').click())
  await act(async () => button('Add variable').click())
  const added = screen.getAllByLabelText<HTMLInputElement>('Variable name').find((input) => !input.disabled)
  if (!added) throw new Error('Missing Add variable editor')
  change(added, 'next')
  await finish()
  expect(post).toHaveBeenCalledOnce()
  expect(screen.getByLabelText<HTMLInputElement>('Variable name').value).toBe('NEXT')
  expect(button('Edit')).toBeTruthy()
})

it.each(['import', 'secret'])('keeps a reopened %s locked when an earlier inline save finishes', async (mode) => {
  const finishInline = deferVariableSave()
  const finishDialog = deferVariableSave()
  post.mockResolvedValueOnce({ data: null })
  await view('variables', { LOG_LEVEL: 'info' })
  await act(async () => button('Edit').click())
  change(screen.getByLabelText('Variable value'), 'debug')
  await act(async () => button('Save and deploy').click())

  const open = async () => {
    await act(async () => button(mode === 'import' ? 'Import .env' : 'Add a secret').click())
    if (mode === 'import') {
      change(screen.getByRole('textbox'), 'REGION=west')
      return button(/Add 1 and deploy/)
    }
    change(screen.getByRole('textbox', { name: 'Variable name' }), 'API_KEY')
    change(screen.getByPlaceholderText('Paste the key'), 'fixture')
    return button(/Save and deploy/)
  }
  const first = await open()
  await act(async () => first.click())
  expect(post).toHaveBeenCalledTimes(2)
  await act(async () => button('Cancel').click())
  const retry = await open()
  await finishInline()
  await act(async () => retry.click())
  expect(post).toHaveBeenCalledTimes(2)
  expect(retry.matches(':disabled')).toBe(true)
  await finishDialog()
  await waitFor(() => expect(retry.matches(':disabled')).toBe(false))
})

it('keeps an inline deployment locked across Variables tab changes', async () => {
  const finish = deferVariableSave()
  post.mockResolvedValueOnce({ data: null })
  const edit = async () => {
    await view('variables', { LOG_LEVEL: 'info' })
    await act(async () => button('Edit').click())
    change(screen.getByLabelText('Variable value'), 'debug')
    return button(/Save and deploy/)
  }
  const first = await edit()
  await act(async () => first.click())
  await view('sql')
  const retry = await edit()
  await act(async () => retry.click())
  expect(post).toHaveBeenCalledOnce()
  expect(retry.matches(':disabled')).toBe(true)
  await finish()
  await waitFor(() => expect(retry.matches(':disabled')).toBe(false))
})

it('retains edits to an import after deploying the submitted values', async () => {
  const finish = deferVariableSave()
  await view('variables')
  await act(async () => button('Import .env').click())
  const text = () => screen.getByRole<HTMLTextAreaElement>('textbox')
  change(text(), 'export REGION="west"')
  await act(async () => button('Add 1 and deploy').click())
  change(text(), 'ONE=1\nTWO=2')
  await finish()
  expect(post).toHaveBeenCalledExactlyOnceWith(
    '/apps/shop/actions',
    { type: 'importVariables', values: { REGION: 'west' } },
    { params: { env: 'main' } },
  )
  expect(text().value).toBe('ONE=1\nTWO=2')
  await waitFor(() => expect(button('Add 2 and deploy').matches(':disabled')).toBe(false))
})

it.each(['name', 'value', 'mode', 'reference'])('retains a secret %s edit after a late save', async (edit) => {
  const finish = deferVariableSave()
  storedSecrets = [{ name: 'app/local' }, { name: 'shared' }]
  await view('variables')
  await act(async () => button('Add a secret').click())
  const name = () => screen.getByLabelText<HTMLInputElement>('Variable name')
  const value = () => screen.getByPlaceholderText<HTMLInputElement>('Paste the key')
  const reference = () => screen.getByRole<HTMLSelectElement>('combobox', { name: 'Secret' })
  change(name(), 'api-key')
  if (edit === 'reference') await act(async () => button('Stored secret').click())
  else change(value(), 'fixture')
  await act(async () => button('Save and deploy').click())
  if (edit === 'name') change(name(), 'next')
  if (edit === 'value') change(value(), 'replacement')
  if (edit === 'mode') await act(async () => button('Stored secret').click())
  if (edit === 'reference') change(reference(), 'shared')
  await finish()
  expect(post).toHaveBeenCalledExactlyOnceWith(
    '/apps/shop/actions',
    edit === 'reference'
      ? { type: 'referenceSecret', name: 'API_KEY', from: 'app/local' }
      : { type: 'addSecret', name: 'API_KEY', value: 'fixture' },
    { params: { env: 'main' } },
  )
  expect(name().value).toBe(edit === 'name' ? 'NEXT' : 'API_KEY')
  if (edit === 'reference') expect(reference().value).toBe('shared')
  else {
    if (edit === 'mode') {
      expect(reference().value).toBe('app/local')
      await act(async () => button('New value').click())
    }
    expect(value().value).toBe(edit === 'value' ? 'replacement' : '')
  }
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
