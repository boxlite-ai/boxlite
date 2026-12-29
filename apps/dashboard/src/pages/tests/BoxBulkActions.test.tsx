// @vitest-environment jsdom
/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { renderToStaticMarkup } from 'react-dom/server'
import { fireEvent, screen, within } from '@testing-library/dom'
import userEvent from '@testing-library/user-event'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { NuqsTestingAdapter } from 'nuqs/adapters/testing'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { OrganizationRolePermissionsEnum as Permission } from '@boxlite-ai/api-client'
import { BoxliteError } from '@/api/errors'
import { DEFAULT_BOX_SORTING, getBoxesQueryKey } from '@/hooks/useBoxes'
import Boxes from '../Boxes'
import { MemoryRouter } from 'react-router-dom'

const session = vi.hoisted(() => ({ org: 'alpha', write: true, remove: true }))
const api = vi.hoisted(() => ({
  axiosInstance: { post: vi.fn(), delete: vi.fn() },
  boxApi: { listBoxesPaginated: vi.fn() },
  getCheckpointCapabilities: vi.fn().mockResolvedValue({ checkpoints_enabled: false }),
}))
const toast = vi.hoisted(() => ({
  loading: vi.fn().mockReturnValue(42),
  success: vi.fn(),
  error: vi.fn(),
  warning: vi.fn(),
  dismiss: vi.fn(),
  message: vi.fn(),
}))
vi.mock('sonner', () => ({ toast }))
vi.mock('@/hooks/useApi', () => ({ useApi: () => api }))
vi.mock('@/hooks/useSelectedOrganization', () => ({
  useSelectedOrganization: () => ({
    selectedOrganization: { id: session.org },
    authenticatedUserHasPermission: (permission: string) =>
      permission === Permission.WRITE_BOXES ? session.write : permission === Permission.DELETE_BOXES && session.remove,
  }),
}))
vi.mock('@/hooks/useRegions', () => ({ useRegions: () => ({ getRegionName: () => 'US West' }) }))
vi.mock('@/hooks/useNotificationSocket', () => ({ useNotificationSocket: () => ({}) }))
vi.mock('@/hooks/useConfig', () => ({ useConfig: () => ({}) }))
vi.mock('react-oidc-context', () => ({ useAuth: () => ({ user: { profile: { sub: 'member' } } }) }))
vi.mock('react-router-dom', async (original) => ({
  ...(await original<typeof import('react-router-dom')>()),
  useNavigate: () => vi.fn(),
}))
vi.mock('@/components/Box/CreateBoxDialog', () => ({ CreateBoxDialog: () => null }))
vi.mock('@/components/CheckpointCreateDialog', () => ({ CheckpointCreateDialog: () => null }))

const batch = { id: 'b', name: 'batch', state: 'stopped' }
const web = { id: 'w', name: 'web', state: 'started' }
const worker = { id: 'c', name: 'worker', state: 'stopped' }
const pending = { id: 'p', name: 'pending', state: 'starting' }
const key = getBoxesQueryKey('alpha', { page: 1, pageSize: 25, sorting: DEFAULT_BOX_SORTING, filters: {} })
let root: Root
let client: QueryClient
function page(items = [batch, web, worker, pending]) {
  return { items, total: items.length, totalPages: 1 }
}
function render() {
  act(() =>
    root.render(
      <QueryClientProvider client={client}>
        <NuqsTestingAdapter hasMemory>
          <MemoryRouter>
            <Boxes />
          </MemoryRouter>
        </NuqsTestingAdapter>
      </QueryClientProvider>,
    ),
  )
}
const checkbox = (name: string) => screen.getByRole('checkbox', { name }) as HTMLButtonElement
const button = (name: string) => screen.getByRole('button', { name })
const click = (target: HTMLElement) => act(() => target.click())
function deferred() {
  let finish!: () => void
  const promise = new Promise<void>((resolve) => {
    finish = resolve
  })
  return { promise, finish }
}

beforeEach(() => {
  Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true })
  Object.assign(session, { org: 'alpha', write: true, remove: true })
  api.boxApi.listBoxesPaginated.mockResolvedValue({ data: page() })
  client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  client.setQueryData(key, page())
  root = createRoot(document.body.appendChild(document.createElement('div')))
})
afterEach(() => {
  act(() => root.unmount())
  client.clear()
  document.body.replaceChildren()
  localStorage.clear()
  vi.clearAllMocks()
})

describe('Box bulk actions', () => {
  it('resets checks when the page changes, even with overlapping results', async () => {
    client.setQueryData(key, { ...page(), total: 40, totalPages: 2 })
    render()
    click(checkbox('Select batch'))
    await act(async () => button('Next').click())
    render()
    expect(checkbox('Select batch').getAttribute('aria-checked')).toBe('false')
    expect(screen.queryByRole('button', { name: 'Delete 1' })).toBeNull()
  })

  it('keeps the confirmation locked after a failed refresh and drops it on revoked permission', async () => {
    render()
    click(checkbox('Select web'))
    click(button('Delete 1'))
    api.boxApi.listBoxesPaginated.mockRejectedValueOnce(new Error('offline'))
    await act(async () => {
      await client.refetchQueries({ queryKey: key })
    })
    render()
    const confirm = within(screen.getByRole('alertdialog')).getByRole('button', { name: 'Delete' })
    expect((confirm as HTMLButtonElement).disabled).toBe(true)
    click(confirm)
    session.remove = false
    render()
    expect(screen.queryByRole('alertdialog')).toBeNull()
    expect(api.axiosInstance.delete).not.toHaveBeenCalled()
  })

  it('lists every confirmed target on a full page and never submits on Escape', async () => {
    const user = userEvent.setup()
    const items = Array.from({ length: 25 }, (_, id) => ({
      ...batch,
      id: String(id),
      name: 'long-box-name-'.repeat(4) + id,
    }))
    client.setQueryData(key, page(items))
    render()
    click(button('Select page'))
    click(button('Delete 25'))
    const dialog = within(screen.getByRole('alertdialog'))
    expect(dialog.getByRole('heading', { name: 'Delete 25 Boxes?' })).toBeTruthy()
    expect(dialog.getAllByRole('listitem').map((el) => el.textContent)).toEqual(items.map((item) => item.name))
    await act(async () => user.keyboard('{Escape}'))
    expect(screen.queryByRole('alertdialog')).toBeNull()
    expect(api.axiosInstance.delete).not.toHaveBeenCalled()
  })
  it('keeps Space, arrow keys and card selection independent of inspection', async () => {
    const user = userEvent.setup()
    render()
    const row = checkbox('Select web')
    row.focus()
    await act(async () => user.keyboard(' [ArrowDown]'))
    expect(row.getAttribute('aria-checked')).toBe('true')
    expect(screen.getByRole('heading', { name: 'batch' })).toBeTruthy()
    expect(screen.getByText('1 selected')).toBeTruthy()
    click(button('Card view'))
    expect(checkbox('Select web').getAttribute('aria-checked')).toBe('true')
    click(button('worker'))
    expect(screen.getByRole('heading', { name: 'worker' })).toBeTruthy()
    click(button('Clear'))
    expect(checkbox('Select web').getAttribute('aria-checked')).toBe('false')
  })

  it('selects the union of eligible rows and dispatches only the matching state', async () => {
    client.setQueryData(
      key,
      page([
        batch,
        web,
        pending,
        { id: 'e', name: 'error', state: 'error' },
        { id: 'd', name: 'deleting', state: 'destroying' },
      ]),
    )
    session.remove = false
    render()
    expect(checkbox('Select pending').disabled).toBe(true)
    expect(checkbox('Select deleting').disabled).toBe(true)
    expect(checkbox('Select error').disabled).toBe(true)
    click(button('Select page'))
    expect(screen.getByText('2 selected')).toBeTruthy()
    expect(button('Start 1')).toBeTruthy()
    expect(screen.queryByRole('button', { name: /^Delete/ })).toBeNull()
    await act(async () => button('Stop 1').click())
    expect(api.axiosInstance.post.mock.calls).toEqual([['v1/alpha/boxes/w/stop']])
    expect(checkbox('Select web').getAttribute('aria-checked')).toBe('false')
    session.write = false
    session.remove = true
    render()
    click(button('Select page'))
    expect(checkbox('Select web').disabled).toBe(true)
    expect(button('Delete 2')).toBeTruthy()
    client.setQueryData(
      key,
      page([batch, { ...web, state: 'stopped' }, pending, { id: 'e', name: 'error', state: 'error' }]),
    )
    render()
    click(checkbox('Select web'))
    expect(button('Delete 3')).toBeTruthy()
    expect(screen.queryByRole('button', { name: /^Start/ })).toBeNull()
    session.remove = false
    render()
    expect(screen.queryByRole('checkbox')).toBeNull()
  })

  it('shows exact names, focuses Cancel and invalidates changed delete targets', async () => {
    render()
    click(button('Select page'))
    click(button('Delete 3'))
    const dialog = within(screen.getByRole('alertdialog'))
    expect(dialog.getByText(/everything on .*disk/i)).toBeTruthy()
    expect(dialog.getAllByRole('listitem').map((el) => el.textContent)).toEqual(['batch', 'web', 'worker'])
    expect(document.activeElement).toBe(dialog.getByRole('button', { name: 'Cancel' }))
    click(dialog.getByRole('button', { name: 'Cancel' }))
    click(button('Delete 3'))
    const refresh = deferred()
    api.boxApi.listBoxesPaginated.mockImplementationOnce(async () => {
      await refresh.promise
      return { data: page([batch, worker, { ...web, id: 'other' }]) }
    })
    let done!: Promise<void>
    await act(async () => {
      done = client.refetchQueries({ queryKey: key })
    })
    render()
    const confirm = within(screen.getByRole('alertdialog')).getByRole('button', { name: 'Delete' })
    expect((confirm as HTMLButtonElement).disabled).toBe(true)
    click(confirm)
    await act(async () => {
      refresh.finish()
      await done
    })
    render()
    expect(screen.queryByRole('alertdialog')).toBeNull()
    expect(checkbox('Select web').getAttribute('aria-checked')).toBe('false')
    expect(button('Delete 2')).toBeTruthy()
    expect(api.axiosInstance.delete).not.toHaveBeenCalled()
  })

  it('drops checked IDs on filter and organization changes even when IDs recur', async () => {
    render()
    click(checkbox('Select batch'))
    await act(async () => {
      fireEvent.input(screen.getByLabelText('Search by name or ID'), { target: { value: 'ba' } })
    })
    render()
    expect(checkbox('Select batch').getAttribute('aria-checked')).toBe('false')
    click(checkbox('Select batch'))
    session.org = 'beta'
    await act(async () => render())
    render()
    expect(checkbox('Select batch').getAttribute('aria-checked')).toBe('false')
  })

  it('rolls back a failed delete, removes only accepted IDs and reports safe reasons', async () => {
    api.axiosInstance.delete
      .mockResolvedValueOnce(undefined)
      .mockRejectedValueOnce(new BoxliteError('private backend detail', { statusCode: 409 }))
    render()
    click(checkbox('Select batch'))
    click(checkbox('Select web'))
    click(button('Delete 2'))
    await act(async () => within(screen.getByRole('alertdialog')).getByRole('button', { name: 'Delete' }).click())
    expect(api.axiosInstance.delete.mock.calls).toEqual([['v1/alpha/boxes/b'], ['v1/alpha/boxes/w']])
    expect(client.getQueryData(key)).toEqual(page([web, worker, pending]))
    const result = toast.warning.mock.lastCall
    if (!result) throw new Error('Missing partial result toast')
    const [summary, options] = result
    expect(summary).toContain('1 accepted, 1 failed, 0 skipped')
    const reasons = renderToStaticMarkup(options.description)
    expect(reasons).toContain('web')
    expect(reasons).toContain('409')
    expect(reasons).not.toContain('private backend detail')
  })

  it.each(['cancel', 'switch organization', 'lose permission', 'unmount'])(
    'stops unsent requests on %s',
    async (change) => {
      const first = deferred()
      api.axiosInstance.post.mockReturnValueOnce(first.promise)
      render()
      click(button('Select page'))
      const start = button('Start 2')
      await act(async () => {
        start.click()
        start.click()
      })
      expect(api.axiosInstance.post.mock.calls).toEqual([['v1/alpha/boxes/b/start']])
      if (change === 'cancel') {
        const options = toast.loading.mock.lastCall?.[1]
        expect(options?.action?.label).toBe('Cancel')
        options.action.onClick({ preventDefault: vi.fn() })
      } else if (change === 'unmount') act(() => root.render(null))
      else {
        if (change === 'lose permission') session.write = false
        else session.org = 'beta'
        render()
      }
      await act(async () => first.finish())
      expect(api.axiosInstance.post).toHaveBeenCalledTimes(1)
      expect(toast.success).not.toHaveBeenCalled()
      expect(toast.warning.mock.lastCall?.[0]).toContain('1 accepted, 0 failed, 1 skipped')
    },
  )
})
