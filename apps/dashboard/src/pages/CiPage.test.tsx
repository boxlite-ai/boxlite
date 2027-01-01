// @vitest-environment jsdom
/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { fireEvent, screen } from '@testing-library/dom'
import { act } from 'react'
import { createRoot, Root } from 'react-dom/client'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter, Route, Routes, useLocation } from 'react-router-dom'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import CiPage from './CiPage'

const mocks = vi.hoisted(() => ({
  events: new Map<string, () => void>(),
  socket: { connected: true, on: vi.fn(), off: vi.fn() },
  api: {
    getCiRunners: vi.fn(),
    getCiSettings: vi.fn(),
    getCiConnectConfiguration: vi.fn(),
    deleteCiConnection: vi.fn(),
    updateCiConnection: vi.fn(),
    setCiCapacity: vi.fn(),
  },
  selection: {
    selectedOrganization: { id: 'account-a' },
    authenticatedUserOrganizationMember: { role: 'owner' },
    authenticatedUserHasPermission: vi.fn(() => true),
  },
}))
vi.mock('@/hooks/useApi', () => ({ useApi: () => mocks.api }))
vi.mock('@/hooks/useSelectedOrganization', () => ({ useSelectedOrganization: () => mocks.selection }))
vi.mock('@/hooks/useNotificationSocket', () => ({
  useNotificationSocket: () => ({ notificationSocket: mocks.socket }),
}))
function Location() {
  const location = useLocation()
  return <output>{location.pathname}</output>
}
describe('CI page', () => {
  let root: Root | undefined, cache: QueryClient
  const emit = (event: string) => mocks.events.get(event)!()
  const capacity = { available: true, used: 2, effective_limit: 5, max_concurrent_jobs: null, commerce_limit: 5 }
  const runner = {
    id: 'runner-original',
    name: 'ci-jit-original',
    state: 'started',
    image: 'runner:test',
    cpu: 2,
    memory: 2,
    disk: 10,
  }
  beforeEach(() => {
    vi.stubGlobal(
      'ResizeObserver',
      class {
        observe = vi.fn()
        unobserve = vi.fn()
        disconnect = vi.fn()
      },
    )
    globalThis.IS_REACT_ACT_ENVIRONMENT = true
    vi.resetAllMocks()
    mocks.events.clear()
    mocks.api.setCiCapacity.mockResolvedValue({ ...capacity, connections: [] })
    mocks.socket.connected = true
    mocks.socket.on.mockImplementation((event, handler) => mocks.events.set(event, handler))
    mocks.socket.off.mockImplementation((event) => mocks.events.delete(event))
    mocks.selection.selectedOrganization.id = 'account-a'
    mocks.selection.authenticatedUserOrganizationMember.role = 'owner'
    mocks.selection.authenticatedUserHasPermission.mockReturnValue(true)
    mocks.api.getCiRunners.mockResolvedValue({ items: [runner], total: 1, page: 1, totalPages: 1, capacity })
    mocks.api.getCiSettings.mockImplementation(async (organization) => ({
      available: true,
      effective_limit: 5,
      commerce_limit: 5,
      max_concurrent_jobs: null,
      connections: [
        {
          binding_id: 'binding',
          github_account: organization === 'account-a' ? 'alice' : 'bob',
          account_type: 'User',
          listener_status: 'ready',
          allow_private_repositories: false,
        },
      ],
    }))
    mocks.api.getCiConnectConfiguration.mockResolvedValue({
      apps: [{ account_type: 'User', web_connect_available: true }],
    })
    cache = new QueryClient({ defaultOptions: { queries: { retry: false, gcTime: 0 } } })
  })
  afterEach(async () => {
    await act(async () => root?.unmount())
    vi.useRealTimers()
    vi.unstubAllGlobals()
    root = undefined
    cache.clear()
    document.body.innerHTML = ''
  })
  async function mount(path = '/dashboard/ci') {
    if (!root) {
      const node = document.createElement('div')
      document.body.append(node)
      root = createRoot(node)
    }
    await act(async () =>
      root!.render(
        <QueryClientProvider client={cache}>
          <MemoryRouter initialEntries={[path]}>
            <Routes>
              <Route path="/dashboard/ci" element={<CiPage tab="runners" />} />
              <Route path="/dashboard/ci/connects" element={<CiPage tab="connects" />} />
            </Routes>
            <Location />
          </MemoryRouter>
        </QueryClientProvider>,
      ),
    )
  }
  async function render(path = '/dashboard/ci') {
    await mount(path)
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 20))
    })
  }
  async function openInventory(path: string, action: string) {
    await mount(path)
    await act(async () => {
      await screen.findByRole('button', { name: action })
    })
  }
  async function expectRefreshFailure(message: string) {
    await act(async () => {
      await vi.waitFor(() => expect(screen.getByRole('alert').textContent).toContain(message))
    })
  }
  it.each(['/dashboard/ci', '/dashboard/ci/connects'])('opens setup directly from the header on %s', async (path) => {
    await render(path)
    const guide = document.querySelector<HTMLButtonElement>('.resource-page-header button')!
    expect(guide.textContent).toBe('How to run a job')
    expect(document.querySelector('[aria-expanded="true"]')).toBeNull()
    await act(async () => guide.click())
    expect(document.querySelector('[role="dialog"]')?.textContent).toContain('Run GitHub Actions on BoxLite')
    expect(document.querySelector('pre code')?.textContent).toContain('runs-on: boxlite')
  })
  it.each(['disconnected', 'loading', 'failed', 'member', 'unavailable'])(
    'does not assume connections are ready: %s',
    async (state) => {
      mocks.api.getCiRunners.mockResolvedValue({ items: [], total: 0, page: 1, totalPages: 0, capacity })
      if (state === 'disconnected') mocks.api.getCiSettings.mockResolvedValue({ available: true, connections: [] })
      if (state === 'loading') mocks.api.getCiSettings.mockImplementation(() => new Promise(() => {}))
      if (state === 'failed') mocks.api.getCiSettings.mockRejectedValue(new Error('offline'))
      if (state === 'member') mocks.selection.authenticatedUserOrganizationMember.role = 'member'
      if (state === 'unavailable') mocks.api.getCiSettings.mockResolvedValue({ available: false, connections: [] })
      await render()
      const body = document.querySelector('[role="tabpanel"][data-state="active"]')!
      expect(body.querySelectorAll('h2, h3')).toHaveLength(state === 'disconnected' ? 2 : 1)
      expect(body.textContent).not.toContain('removed after completion')
      expect(body.textContent).not.toContain('Set up a job')
      expect(body.textContent).not.toContain('Trigger the workflow in GitHub Actions')
      const messages = {
        disconnected: 'Connect GitHub to get started',
        loading: 'Checking GitHub connections',
        failed: 'Connection status could not be confirmed',
        member: 'Ask an account owner to confirm access',
        unavailable: 'Hosted CI is unavailable',
      }
      expect(body.textContent).toContain(messages[state as keyof typeof messages])
      if (state === 'member') expect(mocks.api.getCiSettings).not.toHaveBeenCalled()
      if (state === 'disconnected') expect(body.querySelector('a')?.getAttribute('href')).toBe('/dashboard/ci/connects')
    },
  )
  it('retries unknown connection state and shows setup only after confirmation', async () => {
    mocks.api.getCiRunners.mockResolvedValue({ items: [], total: 0, page: 1, totalPages: 0, capacity })
    mocks.api.getCiSettings.mockRejectedValueOnce(new Error('offline'))
    await render()
    const retry = [...document.querySelectorAll('button')].find((b) => b.textContent === 'Retry connections')!
    expect(retry).toBeDefined()
    await act(async () => retry.click())
    await act(async () => {
      await new Promise((r) => setTimeout(r, 30))
    })
    expect(document.querySelector('details')?.open).toBe(true)
    expect(document.querySelector('ins')?.textContent).toContain('runs-on: boxlite')
  })
  it('does not treat a failed refresh of an empty connection cache as disconnected', async () => {
    mocks.api.getCiRunners.mockResolvedValue({ items: [], total: 0, page: 1, totalPages: 0, capacity })
    cache.setQueryData(['ci-settings', 'account-a'], { available: true, connections: [] })
    mocks.api.getCiSettings.mockRejectedValue(new Error('offline'))
    await render()
    expect(document.body.textContent).toContain('Connection status could not be confirmed')
    expect(document.body.textContent).not.toContain('Connect GitHub to get started')
  })
  it('shows absent runner resources as unknown and exposes its failure to keyboard users', async () => {
    mocks.api.getCiRunners.mockResolvedValue({
      items: [
        {
          ...runner,
          image: undefined,
          cpu: undefined,
          memory: undefined,
          disk: undefined,
          state: 'error',
          errorReason: 'Runner image unavailable',
          createdAt: '2026-11-01T00:00:00Z',
        },
      ],
      total: 1,
      page: 1,
      totalPages: 1,
      capacity,
    })
    await render()
    const cells = [...document.querySelectorAll('tbody td')].map((cell) => cell.textContent)
    expect(cells.slice(2, 6)).toEqual(['—', '— vCPU', '— GiB', '— GiB'])
    const status = document.querySelector<HTMLElement>('tbody [tabindex="0"]')!
    await act(async () => status.focus())
    expect(document.querySelector('[role="tooltip"]')?.textContent).toBe('Runner image unavailable')
  })
  it('explicitly retries a failed runner refresh without removing cached rows', async () => {
    await render()
    mocks.api.getCiRunners.mockRejectedValueOnce(Error('offline'))
    await act(async () => cache.invalidateQueries({ queryKey: ['ci-runners'] }))
    await act(async () => new Promise((resolve) => setTimeout(resolve, 20)))
    expect(document.body.textContent).toContain('Unable to refresh runners')
    const retry = [...document.querySelectorAll<HTMLButtonElement>('button')].find((b) => b.textContent === 'Retry')!
    expect(document.querySelector('tbody')?.textContent).toContain(runner.name)
    const attempts = mocks.api.getCiRunners.mock.calls.length
    await act(async () => retry.click())
    await act(async () => new Promise((resolve) => setTimeout(resolve, 20)))
    expect(document.body.textContent).not.toContain('Unable to refresh runners')
    expect(mocks.api.getCiRunners).toHaveBeenCalledTimes(attempts + 1)
    expect(document.querySelector('tbody')?.textContent).toContain(runner.name)
  })
  it('keeps both CI tabs visible and associates the selected tab with its panel', async () => {
    await render()
    const tabs = [...document.querySelectorAll('[role="tab"]')]
    expect(tabs.map((tab) => tab.textContent)).toEqual(['Runners', 'GitHub connections'])
    const selected = document.querySelector('[role="tab"][aria-selected="true"]')!
    expect(document.getElementById(selected.getAttribute('aria-controls')!)?.textContent).toContain(runner.name)
    expect(document.querySelector('h1')?.textContent).toBe('CI')
  })
  it('omits table headings for a confirmed empty runner inventory', async () => {
    mocks.api.getCiRunners.mockResolvedValue({ items: [], total: 0, page: 1, totalPages: 0, capacity })
    await render()
    expect(document.body.textContent).toContain('No active runners')
    expect(document.querySelector('[role="tabpanel"][data-state="active"]')?.querySelectorAll('h2, h3')).toHaveLength(1)
    expect(document.body.textContent).toContain('Configure a workflow')
    expect(
      [...document.querySelectorAll('button')].filter((button) => button.textContent === 'Copy runs-on'),
    ).toHaveLength(1)
    expect(document.querySelector('thead')).toBeNull()
  })
  it.each([
    ['/dashboard/ci', 'getCiRunners', 'Filter runners', 'Runners could not be loaded'],
    ['/dashboard/ci/connects', 'getCiSettings', 'Filter connections', 'Could not load connections'],
  ] as const)('presents an initial failure with recovery on %s', async (path, method, label, title) => {
    mocks.api[method].mockRejectedValue(new Error('Unavailable'))
    await render(path)
    expect(document.querySelector(`[aria-label="${label}"]`)).not.toBeNull()
    expect(document.querySelector<HTMLInputElement>(`[aria-label="${label}"]`)?.disabled).toBe(path !== '/dashboard/ci')
    expect(document.querySelector('[role="alert"] h2')?.textContent).toBe(title)
    expect(document.querySelector('thead')).toBeNull()
    const retry = [...document.querySelectorAll('button')].find((button) => button.textContent === 'Retry')
    expect(retry).toBeDefined()
    const calls = mocks.api[method].mock.calls.length
    await act(async () => retry!.click())
    expect(mocks.api[method].mock.calls.length).toBeGreaterThan(calls)
  })
  it.each(['update', 'delete'])('retains a confirmed connection %s when refresh fails', async (operation) => {
    await openInventory('/dashboard/ci/connects', 'Update connection to alice')
    mocks.api.getCiSettings.mockRejectedValueOnce(new Error('offline'))
    const click = async (label: string) => act(async () => screen.getByRole('button', { name: label }).click())
    if (operation === 'delete') {
      await click('Delete connection to alice')
      await click('Delete connection')
    } else {
      await click('Update connection to alice')
      await act(async () => screen.getByRole('checkbox').click())
      await click('Update connection')
    }
    await expectRefreshFailure('Could not refresh connections')
    if (operation === 'delete') expect(document.querySelector('[aria-label="Delete connection to alice"]')).toBeNull()
    else expect(document.querySelector('tbody')?.textContent).toContain('Allowed')
  })

  it.each(['Update', 'Delete'])('blocks stale %s actions until a successful read', async (action) => {
    await openInventory('/dashboard/ci/connects', 'Update connection to alice')
    const update = screen.getByRole<HTMLButtonElement>('button', { name: 'Update connection to alice' })
    const remove = screen.getByRole<HTMLButtonElement>('button', { name: 'Delete connection to alice' })
    await act(async () => (action === 'Update' ? update : remove).click())
    const confirm = screen.getByRole('button', { name: action + ' connection' })
    mocks.api.getCiSettings.mockRejectedValueOnce(new Error('offline'))
    await act(async () => {
      await cache.invalidateQueries({ queryKey: ['ci-settings'] })
      await vi.waitFor(() => expect(document.body.textContent).toContain('Could not refresh connections'))
    })
    expect(confirm.isConnected).toBe(false)
    await expectRefreshFailure('Could not refresh connections')
    expect(update.disabled).toBe(true)
    expect(remove.disabled).toBe(true)
    await act(async () => {
      await cache.invalidateQueries({ queryKey: ['ci-settings'] })
      await vi.waitFor(() => expect(screen.queryByRole('alert')).toBeNull())
    })
    expect(update.disabled).toBe(false)
    expect(remove.disabled).toBe(false)
    expect(mocks.api.updateCiConnection).not.toHaveBeenCalled()
    expect(mocks.api.deleteCiConnection).not.toHaveBeenCalled()
  })

  it('retains a confirmed pause when the runner refresh fails', async () => {
    await openInventory('/dashboard/ci', 'Edit limit')
    mocks.api.setCiCapacity.mockResolvedValue({
      ...capacity,
      connections: [],
      max_concurrent_jobs: 0,
      effective_limit: 0,
    })
    mocks.api.getCiRunners.mockRejectedValueOnce(new Error('offline'))
    await act(async () => screen.getByRole('button', { name: 'Edit limit' }).click())
    const input = document.querySelector<HTMLInputElement>('#ci-maximum')
    if (!input?.form) throw new Error('Missing capacity form')
    const form = input.form
    await act(async () => {
      fireEvent.change(input, { target: { value: '0' } })
    })
    await act(async () => form.requestSubmit())
    await expectRefreshFailure('Unable to refresh runners')
    expect(screen.queryByRole('dialog')).toBeNull()
    expect(mocks.api.setCiCapacity).toHaveBeenCalledExactlyOnceWith('account-a', 0)
    expect(document.body.textContent).toContain('CI slots 2 / 0 · Paused')
  })

  it('retains connections when only the refresh fails', async () => {
    await render('/dashboard/ci/connects')
    mocks.api.getCiSettings.mockRejectedValue(new Error('Unavailable'))
    await act(async () => {
      await cache.invalidateQueries({ queryKey: ['ci-settings'] })
    })
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 20))
    })
    expect(document.querySelector('[role="alert"]')).not.toBeNull()
    expect(document.querySelector('tbody')?.textContent).toContain('alice')
  })
  it('retains a successful empty runner inventory after a refresh fails', async () => {
    mocks.api.getCiRunners.mockResolvedValue({ items: [], total: 0, page: 1, totalPages: 0, capacity })
    await render()
    mocks.api.getCiRunners.mockRejectedValue(new Error('Unavailable'))
    await act(async () => {
      await cache.invalidateQueries({ queryKey: ['ci-runners'] })
    })
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 20))
    })
    expect(document.querySelector('[role="alert"]')?.textContent).toContain('Unable to refresh runners')
    expect(document.body.textContent).toContain('No active runners')
  })
  it('omits table headings when no GitHub accounts are connected', async () => {
    mocks.api.getCiSettings.mockResolvedValue({ available: true, connections: [] })
    await render('/dashboard/ci/connects')
    expect(document.body.textContent).toContain('No GitHub accounts connected')
    expect(document.querySelector('thead')).toBeNull()
  })
  it('offers clear-filter recovery after a runner search has no matches', async () => {
    mocks.api.getCiRunners.mockImplementation(async (_org, page, _limit, name) => ({
      items: name ? [] : [runner],
      total: name ? 0 : 1,
      page,
      totalPages: name ? 0 : 1,
      capacity,
    }))
    await render()
    const input = document.querySelector<HTMLInputElement>('[aria-label="Filter runners"]')!
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(input, 'missing')
      input.dispatchEvent(new Event('input', { bubbles: true }))
    })
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 20))
    })
    const clear = [...document.querySelectorAll('button')].find((button) => button.textContent === 'Clear filter')
    expect(clear).toBeDefined()
    await act(async () => clear!.click())
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 20))
    })
    expect(input.value).toBe('')
    expect(document.querySelector('tbody')?.textContent).toContain(runner.name)
    expect(mocks.api.getCiRunners).toHaveBeenLastCalledWith('account-a', 1, 25, undefined, expect.any(AbortSignal))
  })
  it('shows Pulling image for a runner preparing its image', async () => {
    mocks.api.getCiRunners.mockResolvedValue({
      items: [{ ...runner, state: 'creating', progress: { phase: 'preparing_image' } }],
      total: 1,
      page: 1,
      totalPages: 1,
      capacity,
    })
    await render()
    expect(document.querySelector('tbody')?.textContent).toContain('Pulling image')
  })
  it('keeps Next available after a cached first page fails to refresh', async () => {
    mocks.api.getCiRunners.mockResolvedValue({ items: [runner], total: 26, page: 1, totalPages: 2, capacity })
    await render()
    mocks.api.getCiRunners.mockRejectedValue(new Error('Unavailable'))
    await act(async () => {
      await cache.invalidateQueries({ queryKey: ['ci-runners'] })
    })
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 20))
    })
    const next = [...document.querySelectorAll('button')].find(
      (item) => (item.getAttribute('aria-label') || item.textContent) === 'Next',
    )
    expect(next).toBeDefined()
    expect(next!.disabled).toBe(false)
    mocks.api.getCiRunners.mockResolvedValue({ items: [runner], total: 26, page: 2, totalPages: 2, capacity })
    await act(async () => next!.click())
    expect(mocks.api.getCiRunners).toHaveBeenLastCalledWith('account-a', 2, 25, undefined, expect.any(AbortSignal))
  })

  it('keeps Previous available when a later runner page fails', async () => {
    mocks.api.getCiRunners.mockImplementation(async (_organization, page) => {
      if (page === 2) throw Error('unavailable')
      return { items: [runner], total: 26, page: 1, totalPages: 2, capacity }
    })
    await render()
    await act(async () =>
      [...document.querySelectorAll('button')]
        .find((item) => (item.getAttribute('aria-label') || item.textContent) === 'Next')!
        .click(),
    )
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 20))
    })
    const previous = [...document.querySelectorAll('button')].find(
      (item) => (item.getAttribute('aria-label') || item.textContent) === 'Previous',
    )
    expect(previous).toBeDefined()
    expect(previous!.disabled).toBe(false)
    await act(async () => previous!.click())
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 20))
    })
    expect(document.querySelector('tbody')?.textContent).toContain(runner.name)
  })
  it('shows JIT Boxes and navigates between independently addressable table views', async () => {
    await render()
    expect(document.querySelector('h1')?.textContent).toBe('CI')
    expect(document.querySelector('tbody a')?.getAttribute('href')).toBe('/dashboard/boxes/runner-original')
    expect([...document.querySelectorAll('thead th')].map((cell) => cell.textContent)).toEqual([
      'Name',
      'Box ID',
      'Image',
      'CPU',
      'Memory',
      'Disk',
      'Status',
      'Created',
    ])
    const values = [...document.querySelectorAll('tbody tr:first-child td')].map((cell) => cell.textContent)
    expect(values.slice(0, 6)).toEqual([runner.name, runner.id, runner.image, '2 vCPU', '2 GiB', '10 GiB'])
    expect(document.querySelector('[role="meter"]')).toBeNull()
    expect(document.body.textContent).toContain('CI slots 2 / 5')
    expect(mocks.api.getCiRunners).toHaveBeenCalledWith('account-a', 1, 25, undefined, expect.any(AbortSignal))
    expect([...document.querySelectorAll('button')].some((button) => button.textContent === 'Refresh')).toBe(false)
    const tab = [...document.querySelectorAll('[role="tab"]')].find(
      (item) => item.textContent === 'GitHub connections',
    )!
    await act(async () => tab.dispatchEvent(new MouseEvent('mousedown', { bubbles: true, button: 0 })))
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 20))
    })
    expect(document.querySelector('output')?.textContent).toBe('/dashboard/ci/connects')
    expect(document.querySelector('tbody')?.textContent).toContain('alice')
    expect([...document.querySelectorAll('button')].some((button) => button.textContent === 'Refresh')).toBe(false)
    expect(document.querySelector('[role="tab"][aria-selected="true"]')?.textContent).toBe('GitHub connections')
    const runnersTab = document.querySelector('[role="tab"][data-state="inactive"]')!
    await act(async () => runnersTab.dispatchEvent(new MouseEvent('mousedown', { bubbles: true, button: 0 })))
    expect(document.querySelector('h1')?.textContent).toBe('CI')
  })
  it('lets organization members inspect runners without connection-management actions', async () => {
    mocks.selection.authenticatedUserOrganizationMember.role = 'member'
    await render()
    expect(mocks.api.getCiRunners).toHaveBeenCalledWith('account-a', 1, 25, undefined, expect.any(AbortSignal))
    expect(document.querySelector('tbody')?.textContent).toContain('ci-jit-original')
    expect(document.body.textContent).not.toContain('Connect GitHub')
    expect(document.body.textContent).not.toContain('Edit')
    expect(document.body.textContent).toContain('CI slots 2 / 5')
    expect(mocks.api.getCiSettings).not.toHaveBeenCalled()
  })
  it('automatically retries a failed inventory request without a refresh control', async () => {
    mocks.api.getCiRunners
      .mockRejectedValueOnce(Error('unavailable'))
      .mockResolvedValue({ items: [], total: 0, page: 1, totalPages: 0, capacity })
    await render()
    expect(document.querySelector('[role="alert"]')?.textContent).toContain('Runners could not be loaded')
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 5100))
    })
    expect(document.body.textContent).toContain('No active runners')
    expect(mocks.api.getCiRunners).toHaveBeenCalledTimes(2)
  }, 10000)
  it('coalesces runner events in a fixed window and drops queued work when leaving Runners', async () => {
    await render()
    vi.useFakeTimers()
    mocks.api.getCiRunners.mockResolvedValue({ items: [], total: 0, page: 1, totalPages: 0, capacity })
    await act(async () => {
      emit('box.created')
      await vi.advanceTimersByTimeAsync(499)
      for (let i = 0; i < 37; i++) emit('box.state.updated')
    })
    expect(mocks.api.getCiRunners).toHaveBeenCalledTimes(1)
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1)
    })
    expect(mocks.api.getCiRunners).toHaveBeenCalledTimes(2)
    await act(async () => {
      await vi.advanceTimersByTimeAsync(20)
    })
    expect(document.body.textContent).toContain('No active runners')
    emit('box.desired-state.updated')
    const tab = [...document.querySelectorAll('[role="tab"]')].find(
      (item) => item.textContent === 'GitHub connections',
    )!
    await act(async () => tab.dispatchEvent(new MouseEvent('mousedown', { bubbles: true, button: 0 })))
    expect(mocks.events.size).toBe(0)
    await act(async () => {
      await vi.advanceTimersByTimeAsync(500)
    })
    expect(mocks.api.getCiRunners).toHaveBeenCalledTimes(2)
  })
  it.each(['first window', 'pending poll', 'follow-up window'])(
    'shows the latest runners after leaving during the %s and returning before the next poll',
    async (phase) => {
      cache.setQueryDefaults(['ci-runners'], { gcTime: Infinity })
      await render()
      vi.useFakeTimers()
      const switchTab = async () => {
        const tab = document.querySelector('[role="tab"][data-state="inactive"]')
        if (!tab) throw Error('Missing inactive CI tab')
        await act(async () => tab.dispatchEvent(new MouseEvent('mousedown', { bubbles: true, button: 0 })))
      }
      await switchTab()
      await switchTab()
      expect(mocks.api.getCiRunners).toHaveBeenCalledTimes(1)

      const page = { items: [runner], total: 1, page: 1, totalPages: 1, capacity }
      mocks.api.getCiRunners.mockResolvedValue({ ...page, items: [{ ...runner, name: 'ci-jit-latest' }] })
      let finish!: () => void
      if (phase !== 'first window') {
        mocks.api.getCiRunners.mockReturnValueOnce(
          new Promise((resolve) => {
            finish = () => resolve(page)
          }),
        )
      }
      await act(async () => {
        if (phase === 'pending poll') void cache.refetchQueries({ queryKey: ['ci-runners', 'account-a'] })
        if (phase === 'follow-up window') {
          emit('box.created')
          await vi.advanceTimersByTimeAsync(500)
        }
        emit('box.state.updated')
        if (phase === 'pending poll') await vi.advanceTimersByTimeAsync(500)
        if (phase === 'follow-up window') finish()
      })
      const reads = mocks.api.getCiRunners.mock.calls.length
      await switchTab()
      await act(async () => {
        if (phase === 'pending poll') finish()
        await vi.advanceTimersByTimeAsync(600)
      })
      expect(mocks.api.getCiRunners).toHaveBeenCalledTimes(reads)
      await switchTab()
      await act(async () => {
        await vi.advanceTimersByTimeAsync(20)
      })
      expect(document.querySelector('tbody')?.textContent).toContain('ci-jit-latest')
    },
  )
  it.each(['socket refresh', 'poll'])(
    'keeps one trailing runner refresh when events arrive during a %s',
    async (source) => {
      await render()
      vi.useFakeTimers()
      let finish!: (result: unknown) => void
      mocks.api.getCiRunners.mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            finish = resolve
          }),
      )
      await act(async () => {
        if (source === 'poll') void cache.refetchQueries({ queryKey: ['ci-runners', 'account-a'] })
        else {
          emit('box.created')
          await vi.advanceTimersByTimeAsync(500)
        }
        for (let i = 0; i < 38; i++) emit('box.state.updated')
        await vi.advanceTimersByTimeAsync(1000)
      })
      expect(mocks.api.getCiRunners).toHaveBeenCalledTimes(2)
      mocks.api.getCiRunners.mockResolvedValue({ items: [], total: 0, page: 1, totalPages: 0, capacity })
      await act(async () => {
        finish({ items: [runner], total: 1, page: 1, totalPages: 1, capacity })
        await vi.advanceTimersByTimeAsync(1000)
      })
      expect(mocks.api.getCiRunners).toHaveBeenCalledTimes(3)
      expect(document.body.textContent).toContain('No active runners')
    },
  )
  it('cancels the pending runner request when switching organizations', async () => {
    mocks.api.getCiRunners.mockImplementationOnce(() => new Promise(() => {}))
    await render()
    const signal = mocks.api.getCiRunners.mock.calls[0][4]
    mocks.selection.selectedOrganization.id = 'account-b'
    await render()
    expect(signal?.aborted).toBe(true)
    expect(document.querySelector('tbody')?.textContent).toContain(runner.name)
  })
  it.each([
    [0, 2, 'CI slots 2 / 0 · Paused'],
    [null, 2, 'CI slots 2 / Unlimited'],
    [1, 2, 'CI slots 2 / 1'],
  ])('renders capacity limit %s as an inline summary without a meter', async (limit, used, label) => {
    mocks.api.getCiRunners.mockResolvedValue({
      items: [],
      total: 0,
      page: 1,
      totalPages: 0,
      capacity: { ...capacity, used, effective_limit: limit },
    })
    await render()
    expect(document.body.textContent).toContain(label)
    expect(document.querySelector('[role="meter"]')).toBeNull()
  })
  it('opens a modal editor and preserves invalid numeric text for correction', async () => {
    await render()
    await act(async () =>
      [...document.querySelectorAll('button')].find((item) => item.textContent === 'Edit limit')!.click(),
    )
    expect(document.querySelector('[role="dialog"]')?.getAttribute('aria-modal')).toBe('true')
    const input = document.querySelector<HTMLInputElement>('#ci-maximum')!
    expect(input.inputMode).toBe('numeric')
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(input, 'abc')
      input.dispatchEvent(new Event('input', { bubbles: true }))
    })
    expect(input.value).toBe('abc')
    await act(async () =>
      input.closest('form')!.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true })),
    )
    expect(mocks.api.setCiCapacity).not.toHaveBeenCalled()
    expect(input.getAttribute('aria-invalid')).toBe('true')
  })
  it('returns focus to the capacity edit action after Escape', async () => {
    await render()
    const edit = [...document.querySelectorAll('button')].find((item) => item.textContent?.startsWith('Edit'))!
    await act(async () => {
      edit.focus()
      edit.click()
    })
    const input = document.querySelector<HTMLInputElement>('#ci-maximum')!
    expect(document.activeElement).toBe(input)
    await act(async () => input.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true })))
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 20))
    })
    expect(document.querySelector('[role="dialog"]')).toBeNull()
    expect(document.activeElement).toBe(edit)
  })
  it('edits zero and inherited capacity from Runners and refreshes its original organization', async () => {
    await render()
    for (const value of ['0', '']) {
      await act(async () =>
        [...document.querySelectorAll('button')].find((item) => item.textContent === 'Edit limit')!.click(),
      )
      const input = document.querySelector<HTMLInputElement>('#ci-maximum')!
      expect(input.inputMode).toBe('numeric')
      await act(async () => {
        Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(input, value)
        input.dispatchEvent(new Event('input', { bubbles: true }))
      })
      await act(async () =>
        input.closest('form')!.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true })),
      )
      expect(mocks.api.setCiCapacity).toHaveBeenLastCalledWith('account-a', value === '' ? null : 0)
      expect(document.querySelector('[role="dialog"]')).toBeNull()
    }
    expect(mocks.api.getCiRunners.mock.calls.length).toBe(3)
  })
  it('makes account inheritance an explicit draft action and returns focus after saving', async () => {
    mocks.api.getCiRunners.mockResolvedValue({
      items: [runner],
      total: 1,
      page: 1,
      totalPages: 1,
      capacity: { ...capacity, effective_limit: 3, max_concurrent_jobs: 3 },
    })
    await render()
    const edit = [...document.querySelectorAll('button')].find((item) => item.textContent === 'Edit limit')!
    await act(async () => edit.click())
    const dialog = document.querySelector('[role="dialog"]')!
    expect(document.getElementById(dialog.getAttribute('aria-labelledby')!)?.textContent).toBe('Concurrency limit')
    const input = document.querySelector<HTMLInputElement>('#ci-maximum')!
    expect(input.value).toBe('3')
    await act(async () =>
      [...dialog.querySelectorAll('button')].find((item) => item.textContent === 'Use account limit')!.click(),
    )
    expect(input.value).toBe('')
    expect(input.placeholder).toBe('Account limit (5)')
    expect(dialog.textContent).toContain('Using account limit')
    expect(mocks.api.setCiCapacity).not.toHaveBeenCalled()
    await act(async () => [...dialog.querySelectorAll('button')].find((item) => item.textContent === 'Save')!.click())
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 20))
    })
    expect(mocks.api.setCiCapacity).toHaveBeenCalledExactlyOnceWith('account-a', null)
    expect(document.querySelector('[role="dialog"]')).toBeNull()
    expect(document.activeElement).toBe(edit)
  })
  it('discards a cancelled capacity draft and restores the edit action focus', async () => {
    await render()
    const edit = [...document.querySelectorAll('button')].find((item) => item.textContent === 'Edit limit')!
    await act(async () => edit.click())
    const input = document.querySelector<HTMLInputElement>('#ci-maximum')!
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(input, '2')
      input.dispatchEvent(new Event('input', { bubbles: true }))
    })
    await act(async () =>
      [...document.querySelectorAll('button')].find((item) => item.textContent === 'Cancel')!.click(),
    )
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 20))
    })
    expect(document.activeElement).toBe(edit)
    expect(mocks.api.setCiCapacity).not.toHaveBeenCalled()
    await act(async () => edit.click())
    expect(document.querySelector<HTMLInputElement>('#ci-maximum')!.value).toBe('')
  })
  it('keeps failed capacity edits actionable and prevents excess values', async () => {
    mocks.api.setCiCapacity.mockRejectedValueOnce(Error('unavailable'))
    await render()
    await act(async () =>
      [...document.querySelectorAll('button')].find((item) => item.textContent === 'Edit limit')!.click(),
    )
    const input = document.querySelector<HTMLInputElement>('#ci-maximum')!
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(input, '6')
      input.dispatchEvent(new Event('input', { bubbles: true }))
    })
    await act(async () =>
      input.closest('form')!.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true })),
    )
    expect(mocks.api.setCiCapacity).not.toHaveBeenCalled()
    expect(document.querySelector('[role="dialog"] [role="alert"]')?.textContent).toContain(
      'within your account allowance',
    )
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(input, '3')
      input.dispatchEvent(new Event('input', { bubbles: true }))
    })
    await act(async () =>
      input.closest('form')!.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true })),
    )
    expect(document.querySelector('[role="dialog"] [role="alert"]')?.textContent).toContain(
      'Unable to save CI capacity',
    )
    expect(input.value).toBe('3')
    expect(input.getAttribute('aria-invalid')).toBe('true')
    expect(input.disabled).toBe(false)
  })
  it('refreshes journal-only releases even when no Boxes or socket events exist', async () => {
    mocks.api.getCiRunners
      .mockResolvedValueOnce({ items: [], total: 0, page: 1, totalPages: 0, capacity: { ...capacity, used: 1 } })
      .mockResolvedValue({ items: [], total: 0, page: 1, totalPages: 0, capacity: { ...capacity, used: 0 } })
    await render()
    expect(document.body.textContent).toContain('CI slots 1 / 5')
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 10100))
    })
    expect(document.body.textContent).toContain('CI slots 0 / 5')
    expect(mocks.api.getCiRunners).toHaveBeenCalledTimes(2)
  }, 15000)
  it('submits capacity once and keeps a pending save scoped to its original organization', async () => {
    cache.setQueryDefaults(['ci-settings'], { gcTime: Infinity })
    let finish!: (result: unknown) => void
    mocks.api.setCiCapacity.mockImplementation(
      () =>
        new Promise((resolve) => {
          finish = resolve
        }),
    )
    mocks.api.getCiRunners.mockImplementation(async (organization) => ({
      items: [],
      total: 0,
      page: 1,
      totalPages: 0,
      capacity: { ...capacity, used: organization === 'account-a' ? 2 : 4 },
    }))
    await render()
    await act(async () =>
      [...document.querySelectorAll('button')].find((item) => item.textContent === 'Edit limit')!.click(),
    )
    const form = document.querySelector('#ci-maximum')!.closest('form')!
    await act(async () => {
      form.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }))
      form.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }))
    })
    expect(mocks.api.setCiCapacity).toHaveBeenCalledExactlyOnceWith('account-a', null)
    expect(form.getAttribute('aria-busy')).toBe('true')
    const saving = [...form.querySelectorAll('button')].find((button) => button.textContent === 'Saving…')!
    expect(saving.disabled).toBe(true)
    await act(async () => form.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true })))
    expect(document.querySelector('[role="dialog"]')).not.toBeNull()
    mocks.selection.selectedOrganization.id = 'account-b'
    await render()
    expect(document.querySelector('[role="dialog"]')).toBeNull()
    await act(async () => finish({ ...capacity, effective_limit: 3, max_concurrent_jobs: 3, connections: [] }))
    expect(document.body.textContent).toContain('CI slots 4 / 5')
    expect(cache.getQueryData(['ci-settings', 'account-a'])).toMatchObject({ max_concurrent_jobs: 3 })
    expect(cache.getQueryData(['ci-settings', 'account-b'])).toMatchObject({
      max_concurrent_jobs: null,
      connections: [{ github_account: 'bob' }],
    })
  })
  it('filters names from a later page, preserves capacity while loading and restores results when cleared', async () => {
    let finish!: (result: unknown) => void
    mocks.api.getCiRunners.mockImplementation(async (_org, page, _limit, name) =>
      name
        ? new Promise((resolve) => {
            finish = resolve
          })
        : { items: [{ ...runner, name: 'page-' + page }], total: 26, page, totalPages: 2, capacity },
    )
    await render()
    await act(async () =>
      [...document.querySelectorAll('button')]
        .find((item) => (item.getAttribute('aria-label') || item.textContent) === 'Next')!
        .click(),
    )
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 20))
    })
    expect(document.body.textContent).toContain('Page 2 of 2')
    const input = document.querySelector<HTMLInputElement>('[aria-label="Filter runners"]')!
    const type = async (value: string) => {
      await act(async () => {
        Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(input, value)
        input.dispatchEvent(new Event('input', { bubbles: true }))
      })
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 20))
      })
    }
    await type(' Runner ')
    expect(input.value).toBe(' Runner ')
    expect(mocks.api.getCiRunners).toHaveBeenLastCalledWith('account-a', 1, 25, 'Runner', expect.any(AbortSignal))
    expect(document.querySelector('[role="meter"]')).toBeNull()
    expect(document.body.textContent).not.toContain('No runners match')
    await act(async () => finish({ items: [], total: 0, page: 1, totalPages: 0, capacity }))
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 20))
    })
    expect(document.body.textContent).toContain('No runners match “Runner”')
    expect(document.body.textContent).toContain('CI slots 2 / 5')
    await type('')
    expect(document.querySelector('tbody')?.textContent).toContain('page-1')
    expect(document.body.textContent).not.toContain('No runners match')
    expect(input.value).toBe('')
  })
  it('requests the next bounded page', async () => {
    mocks.api.getCiRunners.mockImplementation(async (_org, page) => ({
      items: [{ ...runner, name: 'runner-page-' + page }],
      total: 26,
      page,
      totalPages: 2,
    }))
    await render()
    await act(async () =>
      [...document.querySelectorAll('button')]
        .find((item) => (item.getAttribute('aria-label') || item.textContent) === 'Next')!
        .click(),
    )
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 20))
    })
    expect(mocks.api.getCiRunners).toHaveBeenLastCalledWith('account-a', 2, 25, undefined, expect.any(AbortSignal))
    expect(document.querySelector('tbody')?.textContent).toContain('runner-page-2')
  })
  it('keeps a pending connection policy update scoped to its original organization', async () => {
    let finish!: () => void
    mocks.api.updateCiConnection.mockImplementation(
      () =>
        new Promise<void>((resolve) => {
          finish = resolve
        }),
    )
    await render('/dashboard/ci/connects')
    await act(async () =>
      [...document.querySelectorAll('button')].find((item) => item.textContent === 'Update')!.click(),
    )
    await act(async () => document.querySelector<HTMLButtonElement>('[role="dialog"] [role="checkbox"]')!.click())
    await act(async () =>
      [...document.querySelectorAll('button')].find((item) => item.textContent === 'Update connection')!.click(),
    )
    expect(mocks.api.updateCiConnection).toHaveBeenCalledExactlyOnceWith('account-a', 'binding', true)
    mocks.selection.selectedOrganization.id = 'account-b'
    await render('/dashboard/ci/connects')
    await act(async () => finish())
    expect(document.querySelector('[role="dialog"]')).toBeNull()
    expect(document.querySelector('tbody')?.textContent).toContain('bob')
    expect(document.querySelector('tbody')?.textContent).toContain('Excluded')
    expect(document.body.textContent).not.toContain('Connection updated.')
    expect(mocks.api.deleteCiConnection).not.toHaveBeenCalled()
  })
  it('keeps a pending delete and its result scoped to the original organization', async () => {
    let finish!: () => void
    mocks.api.deleteCiConnection.mockImplementation(
      () =>
        new Promise<void>((resolve) => {
          finish = resolve
        }),
    )
    await render('/dashboard/ci/connects')
    await act(async () =>
      document.querySelector<HTMLButtonElement>('[aria-label="Delete connection to alice"]')!.click(),
    )
    await act(async () =>
      [...document.querySelectorAll('button')].find((item) => item.textContent === 'Delete connection')!.click(),
    )
    mocks.selection.selectedOrganization.id = 'account-b'
    await render('/dashboard/ci/connects')
    await act(async () => finish())
    expect(mocks.api.deleteCiConnection).toHaveBeenCalledExactlyOnceWith('account-a', 'binding')
    expect(document.querySelector('tbody')?.textContent).toContain('bob')
    expect(document.querySelector('tbody')?.textContent).not.toContain('alice')
    expect(document.body.textContent).not.toContain('Connection deleted.')
  })
})
