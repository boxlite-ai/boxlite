// @vitest-environment jsdom
/*
 * Modified by BoxLite AI, 2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { act, useReducer, type ReactNode } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { NuqsTestingAdapter } from 'nuqs/adapters/testing'
import { MemoryRouter } from 'react-router-dom'
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'
import Boxes from './Boxes'
import type { BoxQueryParams } from '@/hooks/useBoxes'
import { OrganizationUserRoleEnum } from '@boxlite-ai/api-client'

const navigate = vi.hoisted(() => vi.fn())
// Each test decides what the account holds.
const state = vi.hoisted(() => ({
  items: [] as Array<Record<string, unknown>> | undefined,
  total: 0,
  pages: 1,
  pendingPage: 0,
  orgId: 'org-1',
  role: 'owner',
  canManage: true,
  checkpointsEnabled: false,
  // The first render, before the list query has answered.
  pending: false,
  // The two account-state queries do not resolve together.
  boxCountPending: false,
  // A cached count is on screen while the count refetches after mount.
  boxCountRefreshing: false,
  // The recount failed and the cache still holds an older count.
  boxCountFailed: false,
  placeholder: false,
  fetching: false,
  paused: false,
  socketEnabled: false,
  filteredTotal: undefined as number | undefined,
  fleetTotal: 0,
  requestError: undefined as Error | undefined,
}))

const mocks = vi.hoisted(() => ({
  useBoxes: vi.fn(),
  url: vi.fn(),
  refetch: vi.fn(),
  setQueryData: vi.fn(),
  invalidateQueries: vi.fn(),
  handlers: new Map<string, (event: unknown) => void>(),
  queryOptions: [] as Array<{ queryKey: unknown[]; refetchOnMount?: unknown }>,
}))

// Stand-ins for the two dialogs, so the assertions can read what the page
// decided about them rather than reaching into a real dialog's internals.
vi.mock('@/components/OnboardingGuideDialog', () => ({
  OnboardingGuideDialog: ({ open }: { open?: boolean }) => (
    <div data-testid="onboarding-dialog" data-open={String(!!open)} />
  ),
}))
vi.mock('@/components/Box/CreateBoxDialog', () => ({
  CreateBoxDialog: () => <div data-testid="create-box-dialog" />,
}))
vi.mock('@/components/CheckpointCreateDialog', () => ({
  CheckpointCreateDialog: ({ box }: { box: { id: string } }) => <div role="dialog">{box.id}</div>,
}))
vi.mock('@/components/boxes/BoxTerminal', () => ({
  BoxTerminal: ({ boxId }: { boxId: string }) => <div aria-label="Box terminal">{boxId}</div>,
}))

// Row actions live behind a Radix dropdown. Render its items inline so a test
// can reach them, the same way BoxTable's own test flattens the page-size
// Select.
vi.mock('@/components/ui/dropdown-menu', () => {
  const Passthrough = ({ children }: { children?: ReactNode }) => <>{children}</>
  return {
    DropdownMenu: Passthrough,
    DropdownMenuContent: Passthrough,
    DropdownMenuGroup: Passthrough,
    DropdownMenuLabel: Passthrough,
    DropdownMenuPortal: Passthrough,
    DropdownMenuSeparator: () => null,
    DropdownMenuShortcut: Passthrough,
    DropdownMenuSub: Passthrough,
    DropdownMenuSubContent: Passthrough,
    DropdownMenuSubTrigger: Passthrough,
    DropdownMenuTrigger: Passthrough,
    DropdownMenuCheckboxItem: Passthrough,
    DropdownMenuRadioGroup: Passthrough,
    DropdownMenuRadioItem: Passthrough,
    DropdownMenuItem: ({
      children,
      onSelect,
      disabled,
    }: {
      children?: ReactNode
      onSelect?: () => void
      disabled?: boolean
    }) => (
      <button type="button" onClick={onSelect} disabled={disabled}>
        {children}
      </button>
    ),
  }
})

vi.mock('@/hooks/useSelectedOrganization', () => ({
  useSelectedOrganization: () => ({
    selectedOrganization: { id: state.orgId },
    authenticatedUserOrganizationMember: { role: state.role },
    authenticatedUserHasPermission: () => state.canManage,
  }),
}))
vi.mock('@/hooks/useBoxes', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/hooks/useBoxes')>()),
  useBoxes: (key: unknown, params: BoxQueryParams) => {
    mocks.useBoxes(key, params)
    return {
      data: state.pending
        ? undefined
        : {
            items: state.items,
            total: params.filters?.idOrName && state.filteredTotal !== undefined ? state.filteredTotal : state.total,
            totalPages: state.pages,
          },
      isLoading: false,
      isPlaceholderData: state.placeholder || params.page === state.pendingPage,
      error: state.requestError,
      refetch: mocks.refetch,
      isFetching: state.fetching,
      isPaused: state.paused,
    }
  },
}))
vi.mock('@/hooks/useApi', () => ({
  useApi: () => ({ boxApi: { listBoxesPaginated: vi.fn().mockResolvedValue({ data: { total: 0 } }) } }),
}))
vi.mock('@/hooks/useConfig', () => ({
  useConfig: () => ({ apiUrl: 'https://api.example.test', oidc: { issuer: '' } }),
}))
vi.mock('@/hooks/useNotificationSocket', () => ({
  useNotificationSocket: () => ({
    notificationSocket: state.socketEnabled
      ? {
          on: (event: string, handler: (data: unknown) => void) => mocks.handlers.set(event, handler),
          off: (event: string) => mocks.handlers.delete(event),
        }
      : null,
  }),
}))
vi.mock('@/hooks/queries/useApiKeysQuery', () => ({
  useApiKeysQuery: () => ({
    data: state.pending ? undefined : [],
    isLoading: state.pending,
    isSuccess: !state.pending,
  }),
}))
vi.mock('@tanstack/react-query', () => ({
  useQuery: (options: { queryKey: unknown[] }) => {
    mocks.queryOptions.push(options)
    if (options.queryKey[0] === 'checkpoint-capabilities')
      return { data: { checkpoints_enabled: state.checkpointsEnabled } }
    const settled = !state.pending && !state.boxCountPending
    return {
      data: settled ? state.fleetTotal : undefined,
      isSuccess: settled && !state.boxCountFailed,
      isError: state.boxCountFailed,
      isFetching: state.boxCountRefreshing,
      isFetchedAfterMount: settled && !state.boxCountRefreshing,
    }
  },
  useQueryClient: () => ({
    setQueryData: mocks.setQueryData,
    setQueriesData: vi.fn(),
    invalidateQueries: mocks.invalidateQueries,
    cancelQueries: vi.fn(),
  }),
}))
// `sub` matters: Boxes keys its onboarding-skip flag on it and bails out of the
// auto-open effect entirely without one.
vi.mock('react-oidc-context', () => ({
  useAuth: () => ({ user: { profile: { sub: 'user-1', email: 'user@example.test' } } }),
}))
vi.mock('react-router-dom', async (original) => ({
  ...(await original<typeof import('react-router-dom')>()),
  generatePath: (path: string) => path,
  useNavigate: () => navigate,
  useSearchParams: () => [new URLSearchParams(), vi.fn()],
}))
vi.mock('sonner', () => ({ toast: { error: vi.fn(), success: vi.fn(), dismiss: vi.fn() } }))

function buttonWith(text: string) {
  return Array.from(document.querySelectorAll<HTMLButtonElement>('button')).find((button) =>
    button.textContent?.includes(text),
  )
}

/** The element a test is about; failing here beats a null-dereference later. */
function required<T extends Element>(element: T | null | undefined, what: string): T {
  if (!element) {
    throw new Error(`Missing expected element: ${what}`)
  }
  return element
}

function onboardingIsOpen() {
  return document.querySelector('[data-testid="onboarding-dialog"]')?.getAttribute('data-open')
}

describe('Boxes page, empty account', () => {
  let root: Root | null = null

  beforeAll(() => {
    globalThis.IS_REACT_ACT_ENVIRONMENT = true
    window.matchMedia = () =>
      ({
        matches: false,
        addEventListener: () => undefined,
        removeEventListener: () => undefined,
      }) as unknown as MediaQueryList
  })

  beforeEach(() => {
    state.items = []
    state.total = 0
    state.pages = 1
    state.pendingPage = 0
    state.orgId = 'org-1'
    state.role = OrganizationUserRoleEnum.OWNER
    state.canManage = true
    state.checkpointsEnabled = false
    state.requestError = undefined
    state.pending = false
    state.boxCountPending = false
    state.boxCountRefreshing = false
    state.boxCountFailed = false
    mocks.queryOptions.length = 0
    state.placeholder = false
    state.fetching = false
    state.paused = false
    mocks.url.mockClear()
    mocks.refetch.mockReset().mockResolvedValue(undefined)
    state.socketEnabled = false
    state.filteredTotal = undefined
    // Most cases need a non-empty organization; the Quickstart redirect has its own case.
    state.fleetTotal = 1
    mocks.handlers.clear()
    mocks.setQueryData.mockReset()
  })

  afterEach(() => {
    act(() => root?.unmount())
    vi.unstubAllGlobals()
    root = null
    document.body.innerHTML = ''
    localStorage.clear()
    vi.clearAllMocks()
  })

  it('keeps the server-side filter editable after a failed request', () => {
    state.pending = true
    state.requestError = new Error('unavailable')
    render()
    const input = required(document.querySelector<HTMLInputElement>('[aria-label="Search by name or ID"]'), 'search')
    expect(input.disabled).toBe(false)
    search('web')
    expect(mocks.useBoxes.mock.lastCall?.[1].filters.idOrName).toBe('web')
  })

  it('offers recovery instead of a successful empty inventory after initial failure', async () => {
    state.pending = true
    state.requestError = new Error('unavailable')
    render()
    const retry = [...document.querySelectorAll('button')].find((button) => button.textContent === 'Retry')
    expect(retry).toBeDefined()
    expect(document.body.textContent).not.toContain('No Boxes yet')
    await act(async () => retry?.click())
    expect(mocks.refetch).toHaveBeenCalledTimes(1)
  })

  let refreshQuery: () => void

  function QueryResult() {
    const [, refresh] = useReducer((revision: number) => revision + 1, 0)
    refreshQuery = refresh
    return <Boxes />
  }

  function rerender() {
    act(() => refreshQuery())
  }

  function render(params = '') {
    const host = document.createElement('div')
    document.body.appendChild(host)
    root = createRoot(host)
    act(() => {
      root?.render(
        <NuqsTestingAdapter searchParams={params} onUrlUpdate={mocks.url} hasMemory>
          <MemoryRouter>
            <QueryResult />
          </MemoryRouter>
        </NuqsTestingAdapter>,
      )
    })
  }

  function search(value: string) {
    const input = required(document.querySelector<HTMLInputElement>('[aria-label="Search by name or ID"]'), 'search')
    act(() => {
      const setValue = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')?.set
      if (!setValue) throw new Error('Missing input setter')
      setValue.call(input, value)
      input.dispatchEvent(new Event('input', { bubbles: true }))
    })
  }

  function expectCreation(refetchType: 'active' | 'none') {
    mocks.invalidateQueries.mockClear()
    act(() => mocks.handlers.get('box.created')?.({}))
    expect(mocks.invalidateQueries).toHaveBeenCalledWith({ queryKey: ['boxes', 'org-1'], refetchType })
  }

  it.each([
    ['chip', 'empty', 'active'],
    ['menu', 'empty', 'active'],
    ['chip', 'active', 'none'],
    ['menu', 'erased', 'active'],
  ] as const)('handles new Boxes after clearing status via %s with %s search', async (control, query, refetch) => {
    state.socketEnabled = true
    render()
    if (query !== 'empty') search('web')
    const toggle = required(buttonWith('Filter'), 'status filter')
    await act(async () => toggle.click())
    const running = required(buttonWith('Running'), 'Running status')
    act(() => running.click())
    expect(mocks.useBoxes.mock.lastCall?.[1].filters.states).toEqual(['started'])
    expectCreation('active')
    if (query === 'erased') search('')
    if (control === 'chip') {
      await act(async () => toggle.click())
      act(() => required(buttonWith('Running'), 'Running chip').click())
    } else {
      act(() => running.click())
    }
    expect(mocks.useBoxes.mock.lastCall?.[1].filters.states).toBeUndefined()
    expectCreation(refetch)
  })

  it.each(['typing', 'button'])('resumes automatic refresh after clearing search by %s', (method) => {
    state.socketEnabled = true
    render()
    expectCreation('active')
    search('web')
    expectCreation('none')
    if (method === 'typing') search('')
    else act(() => required(document.querySelector<HTMLButtonElement>('[aria-label="Clear search"]'), 'clear').click())
    expectCreation('active')
  })

  const running = { id: 'first', name: 'web-api', state: 'started', cpu: 2, memory: 4 }
  const other = { ...running, id: 'second', name: 'web-worker', cpu: 1 }

  it('opens a mobile terminal only when its row shortcut is chosen', async () => {
    vi.stubGlobal('innerWidth', 375)
    state.items = [running, other]
    state.total = 2
    render()
    expect(document.querySelector('aside')).toBeNull()
    const shortcut = required(
      document.querySelector<HTMLAnchorElement>('table [aria-label="Open terminal for web-worker"]'),
      'terminal shortcut',
    )
    await act(async () => shortcut.click())
    expect(document.querySelector('[aria-label="Box terminal"]')?.textContent).toBe('second')
    expect(document.activeElement).toBe(document.querySelector('aside h2'))
  })

  it('offers a checkpoint only when enabled and keeps the shared selection', () => {
    state.items = [running, { ...other, state: 'stopped', desiredState: 'stopped' }]
    state.total = 2
    render('?box=first')
    expect(buttonWith('Checkpoint')).toBeUndefined()
    state.checkpointsEnabled = true
    rerender()
    act(() => required(buttonWith('Checkpoint'), 'checkpoint').click())
    expect(document.querySelector('[role="dialog"]')?.textContent).toBe('second')
    expect(document.querySelector('aside h2')?.textContent).toBe('web-api')
    state.orgId = 'org-2'
    rerender()
    expect(document.querySelector('[role="dialog"]')).toBeNull()
  })

  it('resets pagination and keeps the selection when toggling server sorting', () => {
    state.items = [running, other]
    state.total = 27
    state.pages = 2
    render('?page=2&box=second')
    const header = required(document.querySelector<HTMLButtonElement>('th:first-child button'), 'name')
    for (const direction of ['asc', 'desc']) {
      act(() => header.click())
      expect(mocks.useBoxes.mock.lastCall?.[1]).toMatchObject({ page: 1, sorting: { field: 'name', direction } })
      expect(document.querySelector('aside h2')?.textContent).toBe('web-worker')
    }
  })

  it('rechecks a missing selection once even when a fresh cache hit skips fetching', async () => {
    state.items = [other]
    state.total = 1
    let finish!: () => void
    mocks.refetch.mockReturnValue(
      new Promise<void>((resolve) => {
        finish = resolve
      }),
    )
    render('?q=web&box=first')
    expect(mocks.refetch).toHaveBeenCalledTimes(1)
    expect(mocks.url).not.toHaveBeenCalled()
    state.items = [running]
    await act(async () => {
      finish()
      refreshQuery()
    })
    expect(document.querySelector('aside h2')?.textContent).toBe('web-api')
    expect(mocks.url).not.toHaveBeenCalled()
    expect(mocks.refetch).toHaveBeenCalledTimes(1)
  })

  it('preserves a restored Box while its verification pauses offline', async () => {
    state.items = [other]
    state.total = 1
    let resume!: () => void
    mocks.refetch.mockReturnValue(
      new Promise<void>((resolve) => {
        resume = resolve
      }),
    )
    render('?q=web&box=first')
    state.fetching = true
    rerender()
    state.fetching = false
    state.paused = true
    rerender()
    expect(mocks.url).not.toHaveBeenCalled()
    expect(document.querySelector('.box-scroll')?.hasAttribute('inert')).toBe(true)
    state.paused = false
    state.items = [running]
    await act(async () => {
      resume()
      refreshQuery()
    })
    expect(mocks.refetch).toHaveBeenCalledTimes(1)
    expect(document.querySelector('aside h2')?.textContent).toBe('web-api')
    expect(mocks.url).not.toHaveBeenCalled()
  })

  it('waits for fresh rows before retiring a restored selection missing from the cache', () => {
    state.items = [other]
    state.total = 1
    state.fetching = true
    render('?q=web&box=first')
    state.items = [running]
    state.fetching = false
    rerender()
    expect(document.querySelector('aside h2')?.textContent).toBe('web-api')
    expect(document.querySelector('[aria-label="Box terminal"]')).toBeNull()
    expect(mocks.url).not.toHaveBeenCalled()
  })

  it('keeps the terminal and locks stale actions through a failed refresh and retry', async () => {
    state.items = [running, other]
    state.total = 2
    render('?box=first')
    await act(async () => required(buttonWith('Terminal'), 'terminal').click())
    const session = required(document.querySelector('[aria-label="Box terminal"]'), 'session')
    const stop = required(
      document.querySelector<HTMLButtonElement>('aside .box-panel-actions button:last-child'),
      'Stop',
    )
    const list = required(document.querySelector('.box-scroll'), 'list')
    const next = required(document.querySelector<HTMLButtonElement>('[aria-label="Next Box"]'), 'next')
    for (const fetching of [true, false]) {
      state.fetching = fetching
      state.requestError = fetching ? undefined : new Error('offline')
      rerender()
      expect([list.hasAttribute('inert'), stop.disabled, next.disabled]).toEqual([true, true, true])
      act(() => {
        document.body.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowDown', bubbles: true }))
      })
      expect(document.querySelector('[aria-label="Box terminal"]')).toBe(session)
    }
    act(() => required(buttonWith('Retry'), 'retry').click())
    state.requestError = undefined
    rerender()
    expect(list.hasAttribute('inert')).toBe(false)
    expect(stop.disabled).toBe(false)
    expect(next.disabled).toBe(false)
    expect(document.querySelector('[aria-label="Box terminal"]')).toBe(session)
    act(() => next.click())
    expect(document.querySelector('aside h2')?.textContent).toBe('web-worker')
    act(() => required(document.querySelector<HTMLButtonElement>('[aria-label="Previous Box"]'), 'previous').click())
    expect(document.querySelector('aside h2')?.textContent).toBe('web-api')
    expect(document.querySelector('[aria-label="Box terminal"]')).toBeNull()
  })

  it('keeps one terminal across a failed search and retry, then drops it on a confirmed removal', async () => {
    state.items = [running]
    state.total = 1
    render()
    await act(async () => required(buttonWith('Terminal'), 'terminal').click())
    const terminal = () => document.querySelector('[aria-label="Box terminal"]')
    const session = required(terminal(), 'session')
    state.placeholder = true
    search('web')
    expect(terminal()).toBe(session)
    state.placeholder = false
    state.pending = true
    state.requestError = new Error('unavailable')
    rerender()
    expect(terminal()).toBe(session)
    expect(document.querySelector('tr.cursor-pointer')).toBeNull()
    act(() => required(buttonWith('Retry'), 'retry').click())
    expect(mocks.refetch).toHaveBeenCalledOnce()
    state.requestError = undefined
    rerender()
    expect(terminal()).toBe(session)
    state.pending = false
    rerender()
    expect(terminal()).toBe(session)
    state.items = [other]
    rerender()
    expect(terminal()).toBeNull()
  })

  it('does not carry the inspector into another organization on error', () => {
    state.items = [running]
    state.total = 1
    render()
    expect(document.querySelector('aside h2')?.textContent).toBe('web-api')
    state.orgId = 'org-2'
    state.pending = true
    state.requestError = new Error('unavailable')
    rerender()
    expect(document.querySelector('aside')).toBeNull()
    expect(document.body.textContent).not.toContain('web-api')
  })

  it.each(['panel', 'filter'])('restores lost focus without stealing it when focus was in the %s', (target) => {
    state.items = [running]
    state.total = 1
    render('?status=started')
    const stop = required(
      document.querySelector<HTMLButtonElement>('aside .box-panel-actions button:last-child'),
      'Stop',
    )
    const filter = required(document.querySelector<HTMLButtonElement>('[aria-label="Filter by status"]'), 'filter')
    const input = required(document.querySelector('header input'), 'search')
    expect(stop.textContent).toContain('Stop')
    const focused = target === 'panel' ? stop : filter
    focused.focus()
    expect(document.activeElement).toBe(focused)
    state.items = []
    state.total = 0
    rerender()
    expect(document.querySelector('aside')).toBeNull()
    expect(document.activeElement).toBe(target === 'panel' ? input : filter)
  })

  it('waits for the previous page to load when the last page empties', () => {
    state.items = [running]
    state.total = 51
    state.pages = 3
    render()
    act(() => required(document.querySelector<HTMLButtonElement>('[aria-label="Last"]'), 'last page').click())
    expect(mocks.useBoxes.mock.lastCall?.[1].page).toBe(3)
    state.items = []
    state.total = 50
    state.pages = 2
    state.pendingPage = 2
    rerender()
    expect(mocks.useBoxes.mock.lastCall?.[1].page).toBe(2)
    state.items = [other]
    state.pendingPage = 0
    rerender()
    expect(mocks.useBoxes.mock.lastCall?.[1].page).toBe(2)
  })

  it('restores a shared URL and resets the page on search without dropping other parameters', async () => {
    state.items = [running, other]
    state.total = 32
    state.pages = 4
    render('?preview=fleet&q=web&status=started,creating&sort=name&order=asc&page=3&pageSize=10&box=second')
    expect(mocks.useBoxes.mock.lastCall?.[1]).toEqual({
      page: 3,
      pageSize: 10,
      filters: { idOrName: 'web', states: ['started', 'creating', 'starting', 'restoring'] },
      sorting: { field: 'name', direction: 'asc' },
    })
    expect(document.querySelector('aside h2')?.textContent).toBe('web-worker')
    search('web-')
    expect(mocks.useBoxes.mock.lastCall?.[1].page).toBe(1)
    await act(async () => vi.waitFor(() => expect(mocks.url).toHaveBeenCalled()))
    const { searchParams, options } = mocks.url.mock.calls[mocks.url.mock.calls.length - 1][0]
    expect(options.history).toBe('replace')
    expect(Object.fromEntries(searchParams)).toMatchObject({ preview: 'fleet', q: 'web-', box: 'second' })
    expect(searchParams.has('page')).toBe(false)
  })

  it('uses safe defaults for invalid URL fields and never substitutes another Box for a missing ID', () => {
    state.items = [running]
    state.total = 1
    render('?page=-2&pageSize=5&status=bogus&sort=unknown&order=up&box=absent')
    expect(mocks.useBoxes.mock.lastCall?.[1]).toEqual({
      page: 1,
      pageSize: 25,
      filters: {},
      sorting: { field: 'updatedAt', direction: 'desc' },
    })
    expect(document.querySelector('aside')).toBeNull()
  })

  it.each([1, 9, 10, 100])('loads only the onboarding count for %i Boxes and keeps idle search clear', (count) => {
    state.fleetTotal = count
    state.total = count
    render()
    expect(document.querySelector('input[type="radio"]')).toBeNull()
    expect(
      new Set(
        mocks.queryOptions.filter(({ queryKey }) => queryKey[0] === 'boxesCount').map((option) => option.queryKey[2]),
      ),
    ).toEqual(new Set(['all']))
    expect(document.querySelector('.resource-filter')?.textContent).toBe('')
    expect(navigate).not.toHaveBeenCalled()
  })

  it('switches between cards and list without losing the active filter', () => {
    render()
    const layout = (name: string) =>
      required(document.querySelector<HTMLButtonElement>('[aria-label="' + name + ' view"]'), name)
    expect(layout('List').getAttribute('aria-pressed')).toBe('true')
    search('web')
    act(() => layout('Card').click())
    expect(layout('Card').getAttribute('aria-pressed')).toBe('true')
    expect(mocks.useBoxes.mock.lastCall?.[1].filters).toEqual({ idOrName: 'web' })
    act(() => layout('List').click())
    expect(layout('Card').getAttribute('aria-pressed')).toBe('false')
  })

  it('shows the filtered total rather than the current page size', () => {
    state.items = [{ id: 'box-1', name: 'web-api', state: 'started', createdAt: '2026-06-01T00:00:00.000Z' }]
    state.total = 100
    state.filteredTotal = 42
    render()
    search('web')
    expect(mocks.useBoxes).toHaveBeenLastCalledWith(
      expect.anything(),
      expect.objectContaining({ page: 1, filters: { idOrName: 'web' } }),
    )
    expect(document.querySelector('.resource-filter')?.textContent).toBe('42')
    search('')
    expect(document.querySelector('.resource-filter')?.textContent).toBe('')
  })

  it.each(['box.state.updated', 'box.desired-state.updated'])(
    'reconciles %s without decrementing unrelated or duplicate removals',
    (eventName) => {
      state.socketEnabled = true
      state.items = [{ id: 'visible', name: 'web-api', state: 'started', createdAt: '2026-06-01T00:00:00.000Z' }]
      state.total = 42
      let cached = { items: state.items, total: state.total }
      mocks.setQueryData.mockImplementation((_key, update) => {
        cached = update(cached)
      })
      render()
      const emit = (id: string) =>
        act(() => {
          const handler = mocks.handlers.get(eventName)
          if (!handler) throw new Error('Missing Box event handler')
          handler({
            box: { id, state: 'error', desiredState: 'destroyed' },
            oldState: 'destroying',
            newState: 'destroyed',
            newDesiredState: 'destroyed',
          })
        })
      emit('outside-filter')
      expect(cached.total).toBe(42)
      emit('visible')
      expect(cached.items).toHaveLength(0)
      expect(cached.total).toBe(41)
      emit('visible')
      expect(cached.total).toBe(41)
      expect(mocks.invalidateQueries).toHaveBeenCalledWith({ queryKey: ['boxes', 'org-1'], refetchType: 'active' })
    },
  )

  it('hides the previous filter total while replacement results are pending', () => {
    state.total = 42
    state.placeholder = true
    render()
    search('web')
    expect(document.querySelector('.resource-filter')?.textContent).toBe('—')
    state.placeholder = false
    state.total = 3
    rerender()
    expect(document.querySelector('.resource-filter')?.textContent).toBe('3')
  })

  it('links the Boxes toolbar to Quickstart without leaving the inventory automatically', () => {
    state.items = [{ id: 'box-1', name: 'web-api', state: 'started', createdAt: '2026-06-01T00:00:00.000Z' }]
    state.total = 1
    render()
    const guide = document.querySelector('header a[href="/dashboard/quickstart"]')
    expect(guide?.textContent).toBe('Quickstart')
    expect(navigate).not.toHaveBeenCalled()
  })

  it('sends an organization with no Boxes, running or stopped, to Quickstart', () => {
    state.fleetTotal = 0
    render()

    expect(navigate).toHaveBeenCalledWith('/dashboard/quickstart', { replace: true })
    expect(document.querySelector('h1')).toBeNull()
    expect(document.body.textContent).not.toContain('No Boxes yet')
  })

  it('keeps the Boxes page while a cached zero count refreshes, so a first Box is not bounced', () => {
    state.fleetTotal = 0
    state.boxCountRefreshing = true
    render()

    expect(navigate).not.toHaveBeenCalledWith('/dashboard/quickstart', { replace: true })
    const total = mocks.queryOptions.find((options) => options.queryKey[2] === 'all')
    expect(total?.refetchOnMount).toBe('always')
  })

  it('keeps the Boxes page when the recount fails and only a cached zero remains', () => {
    state.fleetTotal = 0
    state.boxCountFailed = true
    render()

    expect(navigate).not.toHaveBeenCalledWith('/dashboard/quickstart', { replace: true })
  })

  it('keeps the Boxes page while the organization count is still loading', () => {
    state.boxCountPending = true
    render()

    expect(navigate).not.toHaveBeenCalledWith('/dashboard/quickstart', { replace: true })
    expect(document.querySelector('h1')?.textContent).toBe('Boxes')
  })

  it('inspects a Box in place and arms delete from the row menu', () => {
    state.items = [
      {
        id: 'box-1',
        name: 'web-api',
        state: 'started',
        cpu: 1,
        memory: 1,
        disk: 10,
        createdAt: '2026-06-01T00:00:00.000Z',
      },
    ]
    state.total = 1
    render()

    const row = required(document.querySelector<HTMLElement>('tr.cursor-pointer'), 'box row')
    expect(document.querySelector('aside h2')?.textContent).toBe('web-api')
    act(() => row.click())
    expect(document.querySelector('aside')).toBeNull()
    act(() => row.click())
    expect(document.querySelector('aside h2')?.textContent).toBe('web-api')
    expect(navigate).not.toHaveBeenCalled()

    const deleteItem = required(buttonWith('Delete'), 'row menu Delete')
    act(() => deleteItem.click())

    // The page owns the confirmation, so arming it from a row must open the
    // page's dialog rather than deleting outright.
    expect(document.body.textContent).toContain('Delete “')
  })

  it('locks an open Delete confirmation until the list is confirmed', () => {
    state.items = [running]
    state.total = 1
    render()
    act(() => required(buttonWith('Delete'), 'row menu Delete').click())
    const dialog = required(document.querySelector('[role="alertdialog"]'), 'delete dialog')
    const confirm = required(
      [...dialog.querySelectorAll('button')].find((b) => b.textContent === 'Delete'),
      'confirm',
    )
    expect(confirm.disabled).toBe(false)
    state.fetching = true
    rerender()
    expect(confirm.disabled).toBe(true)
    state.fetching = false
    state.requestError = new Error('offline')
    rerender()
    expect(confirm.disabled).toBe(true)
    state.requestError = undefined
    rerender()
    expect(confirm.disabled).toBe(false)
  })

  it('follows the selected ID through reordering and drops it when filtered out', () => {
    const a = { id: 'first', name: 'one', state: 'stopped' }
    const b = { id: 'second', name: 'two', state: 'started' }
    state.items = [a, b]
    state.total = 2
    render()
    const next = required(document.querySelector<HTMLButtonElement>('[aria-label="Next Box"]'), 'next')
    act(() => next.click())
    expect(next.disabled).toBe(true)
    expect(document.querySelector('aside h2')?.textContent).toBe('two')
    state.items = [{ ...b, state: 'error', errorReason: 'Disk full' }, a]
    rerender()
    expect(document.querySelector('aside')?.textContent).toContain('Disk full')
    state.items = [a]
    rerender()
    expect(document.querySelector('aside')).toBeNull()
    state.items = [a, b]
    rerender()
    expect(document.querySelector('aside')).toBeNull()
  })

  it('keeps detail queries out of the inspector while cycling Boxes', () => {
    state.items = [running, other]
    state.total = 2
    render()
    act(() => required(document.querySelector<HTMLButtonElement>('[aria-label="Next Box"]'), 'next').click())
    expect(document.querySelector('aside h2')?.textContent).toBe('web-worker')
    const queries = mocks.queryOptions.map(({ queryKey }) => queryKey[0])
    expect(queries).not.toContain('telemetry')
    expect(queries).not.toContain('audit')
    expect(queries).not.toContain('boxSecretBindings')
  })

  it('can close the inline terminal without losing the selection', async () => {
    state.items = [running]
    state.total = 1
    render('?box=first')
    const toggle = required(buttonWith('Terminal'), 'terminal')
    await act(async () => toggle.click())
    expect(toggle.getAttribute('aria-expanded')).toBe('true')
    expect(document.querySelector('[aria-label="Box terminal"]')).not.toBeNull()
    act(() => required(buttonWith('Close terminal'), 'close terminal').click())
    expect(toggle.getAttribute('aria-expanded')).toBe('false')
    expect(document.querySelector('[aria-label="Box terminal"]')).toBeNull()
    expect(document.querySelector('aside h2')?.textContent).toBe('web-api')
  })

  it('shows a fallback ID once and limits the inspector to quick actions available to the viewer', () => {
    state.items = [{ ...running, name: running.id, autoDelete: 3600 }]
    state.total = 1
    state.canManage = false
    render()
    const panel = required(document.querySelector('aside'), 'details')
    expect(panel.textContent?.match(/first/g)).toHaveLength(1)
    expect(panel.querySelector('[aria-label="Copy Box ID"]')).not.toBeNull()
    expect(panel.textContent).not.toMatch(
      /Allocated resources|Usage|Configuration|Overview|Metrics|Audit|Lifecycle|Auto-delete|Created/,
    )
    expect(panel.querySelector('dl')).toBeNull()
    expect(panel.textContent).toContain('Open full page')
    expect([...panel.querySelectorAll('button')].map((button) => button.textContent).filter(Boolean)).toEqual([
      'Terminal',
    ])
  })

  it('sorts complete results by resources and keeps the selected Box in the inspector', () => {
    state.items = [
      { id: 'one', name: 'large', cpu: 8, memory: 16 },
      { id: 'two', name: 'small', cpu: 2, memory: 4 },
    ]
    state.total = 2
    render()
    act(() => required(buttonWith('CPU'), 'sort CPU').click())
    expect(document.querySelector('tbody a')?.textContent).toBe('small')
    expect(document.querySelector('aside h2')?.textContent).toBe('large')
    act(() => required(buttonWith('CPU'), 'reverse CPU').click())
    expect(document.querySelector('tbody a')?.textContent).toBe('large')
    state.total = 80
    rerender()
    expect(buttonWith('CPU')).toBeUndefined()
  })

  it('keeps the header usable while waiting for the first page', () => {
    state.pending = true
    render()

    const search = required(
      document.querySelector<HTMLInputElement>('header input[aria-label="Search by name or ID"]'),
      'search',
    )
    expect(search.disabled).toBe(false)
    expect(document.querySelector('[role="status"]')?.textContent).toBe('Loading Boxes…')
    expect(document.querySelector('table, .box-card, .resource-empty')).toBeNull()
    expect(document.querySelector('h1')?.textContent).toBe('Boxes')
    expect(onboardingIsOpen()).toBeUndefined()
    expect(navigate).not.toHaveBeenCalled()
  })

  it('waits for both account-state queries before deciding to auto-open the guide', () => {
    // API keys have answered; the box count has not. Account state is not known
    // yet, so the guide must not auto-open on half the picture.
    state.boxCountPending = true
    render()

    expect(onboardingIsOpen()).toBeUndefined()
    expect(navigate).not.toHaveBeenCalled()
  })

  it('keeps non-owner members on Boxes even in a new empty organization', () => {
    localStorage.clear()
    state.role = 'member'
    render()
    expect(navigate).not.toHaveBeenCalled()
    expect(document.querySelector('h1')?.textContent).toBe('Boxes')
  })
})
