// @vitest-environment jsdom
/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { fireEvent, getByLabelText, getByRole } from '@testing-library/dom'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { AuditLogsView, auditPageCount } from './AuditLogs'

const state = vi.hoisted(() => ({
  status: 'ready' as 'loading' | 'ready' | 'error',
  permissions: new Set<string>(['read:audit_logs']),
  getOrganizationAuditLogs: vi.fn(),
}))
vi.mock('@/hooks/useApi', () => ({
  useApi: () => ({ auditApi: { getOrganizationAuditLogs: state.getOrganizationAuditLogs } }),
}))
vi.mock('@/hooks/useSelectedOrganization', () => ({
  useSelectedOrganization: () => ({
    selectedOrganization: { id: 'org-1' },
    organizationMembersStatus: state.status,
    authenticatedUserHasPermission: (permission: string) => state.permissions.has(permission),
  }),
}))

describe('AuditLogsView', () => {
  let root: Root
  let host: HTMLDivElement

  let client: QueryClient

  async function render(target?: { type: string; id: string }, refreshSignal?: number) {
    await act(async () =>
      root.render(
        <QueryClientProvider client={client}>
          <AuditLogsView target={target} refreshSignal={refreshSignal} />
        </QueryClientProvider>,
      ),
    )
  }

  beforeEach(() => {
    globalThis.IS_REACT_ACT_ENVIRONMENT = true
    HTMLElement.prototype.scrollIntoView = vi.fn()
    state.status = 'ready'
    state.permissions = new Set(['read:audit_logs'])
    state.getOrganizationAuditLogs
      .mockReset()
      .mockResolvedValue({ data: { items: [], total: 0, page: 1, totalPages: 0 } })
    client = new QueryClient({ defaultOptions: { queries: { retry: false, staleTime: Infinity } } })
    host = document.createElement('div')
    document.body.append(host)
    root = createRoot(host)
  })

  afterEach(() => {
    act(() => root.unmount())
    host.remove()
  })

  it('asks for permission instead of reading logs without read:audit_logs', async () => {
    state.permissions.clear()
    await render()
    expect(host.textContent).toContain('Ask your organization administrator for audit log read permission')
    expect(state.getOrganizationAuditLogs).not.toHaveBeenCalled()
  })

  it('waits for permissions to load before reading logs', async () => {
    state.status = 'loading'
    await render()
    expect(host.textContent).toBe('')
    expect(state.getOrganizationAuditLogs).not.toHaveBeenCalled()
  })

  function requireElement<T>(value: T | null | undefined, description: string): T {
    if (value == null) throw new Error(`Missing ${description}`)
    return value
  }

  async function openDates() {
    await render()
    const trigger = getByRole<HTMLButtonElement>(host, 'button', { name: 'Select date range' })
    await act(async () => vi.waitFor(() => expect(trigger.disabled).toBe(false)))
    await act(async () => trigger.click())
    return trigger
  }

  const clickOption = (name: string) => getByRole(document.body, 'button', { name }).click()

  it('shows the applied time after a time-only edit to All time', async () => {
    const trigger = await openDates()
    await act(async () => clickOption('All time'))
    await act(async () => trigger.click())
    act(() => {
      fireEvent.change(getByLabelText(document.body, 'From'), { target: { value: '13:00:00' } })
    })
    await act(async () => clickOption('Apply time range'))
    await act(async () => vi.waitFor(() => expect(state.getOrganizationAuditLogs).toHaveBeenCalledTimes(2)))
    expect(trigger.textContent).toContain('13:00:00')
    expect(trigger.textContent).not.toContain('All time')
    expect(state.getOrganizationAuditLogs.mock.calls[1][3].getHours()).toBe(13)
    await act(async () => vi.waitFor(() => expect(trigger.disabled).toBe(false)))
    await act(async () => trigger.click())
    await act(async () => clickOption('All time'))
    expect(trigger.textContent).toContain('All time')
  })

  it('discards an unapplied time when the picker is dismissed', async () => {
    const trigger = await openDates()
    const from = getByLabelText(document.body, 'From')
    act(() => {
      fireEvent.change(from, { target: { value: '13:00:00' } })
    })
    await act(async () => from.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true })))
    await act(async () => trigger.click())
    expect(document.querySelector<HTMLInputElement>('input[type="time"]')?.value).toBe('00:00:00')
    expect(state.getOrganizationAuditLogs).toHaveBeenCalledOnce()
  })

  it('narrows the organization logs to the chosen resource type', async () => {
    await render()
    const trigger = requireElement(
      document.querySelector<HTMLElement>('[role="combobox"][aria-label="Resource type"]'),
      'Resource type combobox',
    )
    await act(async () => trigger.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowDown', bubbles: true })))
    const option = requireElement(
      [...document.querySelectorAll<HTMLElement>('[role="option"]')].find((item) => item.textContent === 'API key'),
      'API key option',
    )
    await act(async () => option.click())
    await act(async () => vi.waitFor(() => expect(state.getOrganizationAuditLogs).toHaveBeenCalledTimes(2)))
    expect(state.getOrganizationAuditLogs).toHaveBeenLastCalledWith(
      'org-1',
      1,
      25,
      undefined,
      undefined,
      undefined,
      true,
      'api_key',
      undefined,
      undefined,
    )
  })

  async function choose(label: string, option: string) {
    const trigger = requireElement(
      document.querySelector<HTMLElement>(`[role="combobox"][aria-label="${label}"]`),
      `${label} combobox`,
    )
    await act(async () => trigger.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowDown', bubbles: true })))
    const item = requireElement(
      [...document.querySelectorAll<HTMLElement>('[role="option"]')].find((node) => node.textContent === option),
      `${option} option`,
    )
    await act(async () => item.click())
  }

  it('offers actions and an ID only after a resource type is chosen', async () => {
    await render()
    expect(document.querySelector('[aria-label="Action"]')).toBeNull()
    expect(document.querySelector('[aria-label="Resource ID"]')).toBeNull()

    await choose('Resource type', 'Box')
    await choose('Action', 'Deleted')
    const input = requireElement(
      document.querySelector<HTMLInputElement>('input[aria-label="Resource ID"]'),
      'Resource ID input',
    )
    expect(input.placeholder).toBe('Box ID')
    const setValue = requireElement(
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')?.set,
      'HTMLInputElement value setter',
    )
    await act(async () => {
      setValue.call(input, ' box-9 ')
      input.dispatchEvent(new Event('input', { bubbles: true }))
    })
    await act(async () => new Promise((resolve) => setTimeout(resolve, 400)))
    await act(async () =>
      vi.waitFor(() =>
        expect(state.getOrganizationAuditLogs).toHaveBeenLastCalledWith(
          'org-1',
          1,
          25,
          undefined,
          undefined,
          undefined,
          true,
          'box',
          'box-9',
          'delete',
        ),
      ),
    )
  })

  it('clears the action when the resource type changes', async () => {
    await render()
    await choose('Resource type', 'Box')
    await choose('Action', 'Started')
    await choose('Resource type', 'API key')
    expect(document.querySelector('[role="combobox"][aria-label="Action"]')?.textContent).toBe('All actions')
    await act(async () =>
      vi.waitFor(() =>
        expect(state.getOrganizationAuditLogs).toHaveBeenLastCalledWith(
          'org-1',
          1,
          25,
          undefined,
          undefined,
          undefined,
          true,
          'api_key',
          undefined,
          undefined,
        ),
      ),
    )
  })

  it('offers only actions on a single resource', async () => {
    await render({ type: 'box', id: 'box-1' })
    await choose('Action', 'Stopped')
    await act(async () =>
      vi.waitFor(() =>
        expect(state.getOrganizationAuditLogs).toHaveBeenLastCalledWith(
          'org-1',
          1,
          25,
          undefined,
          undefined,
          undefined,
          true,
          'box',
          'box-1',
          'stop',
        ),
      ),
    )
    expect(document.querySelector('[aria-label="Resource ID"]')).toBeNull()
  })

  it('describes an empty Box history in the scope of the current Box', async () => {
    await render({ type: 'box', id: 'box-1' })
    await act(async () => vi.waitFor(() => expect(host.textContent).toContain('No events for this Box')))
    expect(host.textContent).not.toContain('users in the organization')
  })

  it('describes an empty filtered result without fetching unfiltered Box history again', async () => {
    await render({ type: 'box', id: 'box-1' })
    await choose('Action', 'Deleted')
    await act(async () => vi.waitFor(() => expect(host.textContent).toContain('No matching events')))
    expect(state.getOrganizationAuditLogs).toHaveBeenCalledTimes(2)
  })

  it('offers recovery when the organization audit fails', async () => {
    state.getOrganizationAuditLogs.mockRejectedValueOnce(new Error('offline'))
    await render()
    await act(async () => vi.waitFor(() => expect(host.textContent).toContain('Could not load audit events')))
    const retry = Array.from(host.querySelectorAll('button')).find((node) => node.textContent === 'Retry')
    await act(async () => requireElement(retry, 'Retry button').click())
    await act(async () => vi.waitFor(() => expect(state.getOrganizationAuditLogs).toHaveBeenCalledTimes(2)))
  })

  it('offers recovery when Box audit fails instead of reporting an empty history', async () => {
    state.getOrganizationAuditLogs.mockRejectedValueOnce(new Error('offline'))
    await render({ type: 'box', id: 'box-1' })
    await act(async () => vi.waitFor(() => expect(host.textContent).toContain('Could not load audit events')))
    const retry = Array.from(host.querySelectorAll('button')).find((node) => node.textContent === 'Retry')
    await act(async () => requireElement(retry, 'Retry button').click())
    await act(async () => vi.waitFor(() => expect(host.textContent).toContain('No events for this Box')))
  })

  it('refetches the current page when the refresh signal changes', async () => {
    await render({ type: 'box', id: 'box-1' }, 0)
    await render({ type: 'box', id: 'box-1' }, 0)
    expect(state.getOrganizationAuditLogs).toHaveBeenCalledTimes(1)
    expect(document.querySelector('button[aria-label="Refresh"]')).toBeNull()
    await render({ type: 'box', id: 'box-1' }, 1)
    await act(async () => vi.waitFor(() => expect(state.getOrganizationAuditLogs).toHaveBeenCalledTimes(2)))
  })

  it('refetches the current page with active filters when Refresh is clicked', async () => {
    await render()
    await choose('Resource type', 'Box')
    await act(async () => vi.waitFor(() => expect(state.getOrganizationAuditLogs).toHaveBeenCalledTimes(2)))

    const refreshButton = requireElement(
      document.querySelector<HTMLButtonElement>('button[aria-label="Refresh"]'),
      'Refresh button',
    )
    await act(async () => vi.waitFor(() => expect(refreshButton.disabled).toBe(false)))
    await act(async () => refreshButton.click())
    await act(async () => vi.waitFor(() => expect(state.getOrganizationAuditLogs).toHaveBeenCalledTimes(3)))
    expect(state.getOrganizationAuditLogs).toHaveBeenLastCalledWith(
      'org-1',
      1,
      25,
      undefined,
      undefined,
      undefined,
      true,
      'box',
      undefined,
      undefined,
    )
  })

  it('labels the API key target filter as a name instead of an ID', async () => {
    await render()
    await choose('Resource type', 'API key')
    expect(document.querySelector('input[aria-label="Resource ID"]')).toBeNull()
    const input = document.querySelector<HTMLInputElement>('input[aria-label="Resource name"]')
    expect(input).not.toBeNull()
    expect(input?.placeholder).toBe('API key name')
  })

  it('hides stale rows while a new filter loads and clears the open event details', async () => {
    const apiKeyEvent = {
      id: 'evt-key-1',
      actorId: 'user-1',
      actorEmail: 'alice@example.com',
      action: 'create',
      targetType: 'api_key',
      targetId: 'deploy',
      statusCode: 201,
      createdAt: '2026-12-01T00:00:00.000Z',
    }
    const boxEvent = {
      id: 'evt-box-1',
      actorId: 'user-1',
      actorEmail: 'alice@example.com',
      action: 'create',
      targetType: 'box',
      targetId: 'box-7',
      statusCode: 201,
      createdAt: '2026-12-02T00:00:00.000Z',
    }
    let resolveBox!: (value: unknown) => void
    state.getOrganizationAuditLogs
      .mockReset()
      .mockResolvedValueOnce({ data: { items: [apiKeyEvent], total: 1, page: 1, totalPages: 1 } })
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            resolveBox = resolve
          }),
      )

    await render()
    await act(async () => vi.waitFor(() => expect(host.textContent).toContain('deploy')))

    const row = [...host.querySelectorAll('tbody tr')].find((tr) => tr.textContent?.includes('deploy'))
    expect(row).toBeDefined()
    await act(async () => row?.dispatchEvent(new MouseEvent('click', { bubbles: true })))
    expect(document.body.textContent).toContain('evt-key-1')

    await choose('Resource type', 'Box')
    expect(host.textContent).not.toContain('deploy')
    expect(document.body.textContent).not.toContain('evt-key-1')

    await act(async () => {
      resolveBox({ data: { items: [boxEvent], total: 1, page: 1, totalPages: 1 } })
      await vi.waitFor(() => expect(host.textContent).toContain('box-7'))
    })
    expect(document.body.textContent).not.toContain('evt-key-1')
  })

  it('offers no resource type filter on a single resource', async () => {
    await render({ type: 'box', id: 'box-1' })
    expect(document.querySelector('[aria-label="Resource type"]')).toBeNull()
    expect(state.getOrganizationAuditLogs).toHaveBeenCalledWith(
      'org-1',
      1,
      25,
      undefined,
      undefined,
      undefined,
      true,
      'box',
      'box-1',
      undefined,
    )
  })

  it('disables Last beyond the 10,000-hit offset window and steps with cursor on Next', async () => {
    const makeItem = (n: number) => ({
      id: `evt-${n}`,
      actorId: 'user-1',
      actorEmail: 'alice@example.com',
      action: 'create',
      targetType: 'box',
      targetId: `box-${n}`,
      statusCode: 201,
      createdAt: '2026-12-01T00:00:00.000Z',
    })
    state.getOrganizationAuditLogs
      .mockReset()
      .mockResolvedValueOnce({
        data: { items: [makeItem(1)], total: 10_000, page: 1, totalPages: 400 },
      })
      .mockResolvedValueOnce({
        data: { items: [makeItem(2)], total: 10_000, page: 2, totalPages: 400, nextToken: 'cursor-page-3' },
      })
      .mockResolvedValueOnce({
        data: { items: [makeItem(3)], total: 10_000, page: 3, totalPages: 400 },
      })

    await render()
    await act(async () => vi.waitFor(() => expect(host.textContent).toContain('box-1')))
    expect(host.textContent).toContain('Page 1 of 400')

    const lastButton = requireElement(host.querySelector<HTMLButtonElement>('button[title="Last"]'), 'Last button')
    const nextButton = requireElement(host.querySelector<HTMLButtonElement>('button[title="Next"]'), 'Next button')
    expect(lastButton.disabled).toBe(true)
    expect(nextButton.disabled).toBe(false)

    await act(async () => nextButton.click())
    await act(async () => vi.waitFor(() => expect(host.textContent).toContain('box-2')))
    expect(state.getOrganizationAuditLogs).toHaveBeenLastCalledWith(
      'org-1',
      2,
      25,
      undefined,
      undefined,
      undefined,
      true,
      undefined,
      undefined,
      undefined,
    )

    await act(async () =>
      requireElement(host.querySelector<HTMLButtonElement>('button[title="Next"]'), 'Next button').click(),
    )
    await act(async () => vi.waitFor(() => expect(host.textContent).toContain('box-3')))
    expect(state.getOrganizationAuditLogs).toHaveBeenLastCalledWith(
      'org-1',
      3,
      25,
      undefined,
      undefined,
      'cursor-page-3',
      true,
      undefined,
      undefined,
      undefined,
    )
  })

  it('allows Last up to page 399 when the last page still fits in the 10,000-hit window', async () => {
    const sampleItem = {
      id: 'evt-1',
      actorId: 'user-1',
      actorEmail: 'alice@example.com',
      action: 'create',
      targetType: 'box',
      targetId: 'box-1',
      statusCode: 201,
      createdAt: '2026-12-01T00:00:00.000Z',
    }
    state.getOrganizationAuditLogs
      .mockReset()
      .mockResolvedValueOnce({
        data: { items: [sampleItem], total: 9_975, page: 1, totalPages: 399 },
      })
      .mockResolvedValueOnce({
        data: { items: [sampleItem], total: 9_975, page: 399, totalPages: 399 },
      })

    await render()
    await act(async () => vi.waitFor(() => expect(host.textContent).toContain('Page 1 of 399')))

    const lastButton = requireElement(host.querySelector<HTMLButtonElement>('button[title="Last"]'), 'Last button')
    expect(lastButton.disabled).toBe(false)

    await act(async () => lastButton.click())
    await act(async () => vi.waitFor(() => expect(state.getOrganizationAuditLogs).toHaveBeenCalledTimes(2)))
    expect(state.getOrganizationAuditLogs).toHaveBeenLastCalledWith(
      'org-1',
      399,
      25,
      undefined,
      undefined,
      undefined,
      true,
      undefined,
      undefined,
      undefined,
    )
  })

  const boxEvent = {
    id: 'evt-kbd-1',
    actorId: 'user-1',
    actorEmail: 'alice@example.com',
    action: 'create',
    targetType: 'box',
    targetId: 'box-7',
    statusCode: 201,
    createdAt: '2026-12-02T00:00:00.000Z',
  }

  it('returns to the previous audit page after the next page and its retry fail', async () => {
    state.getOrganizationAuditLogs
      .mockResolvedValueOnce({ data: { items: [boxEvent], total: 26, page: 1, totalPages: 2, nextToken: 'more' } })
      .mockRejectedValue(new Error('offline'))
    await render()
    await act(async () => vi.waitFor(() => expect(host.textContent).toContain('Page 1 of 2')))
    await act(async () => requireElement(host.querySelector<HTMLButtonElement>('button[title="Next"]'), 'Next').click())
    await act(async () => vi.waitFor(() => expect(host.textContent).toContain('Could not load audit events')))
    await act(async () => clickOption('Retry'))
    await act(async () => vi.waitFor(() => expect(state.getOrganizationAuditLogs).toHaveBeenCalledTimes(3)))
    expect(state.getOrganizationAuditLogs.mock.calls[2]).toEqual(state.getOrganizationAuditLogs.mock.calls[1])
    await act(async () => clickOption('Previous'))
    await act(async () => vi.waitFor(() => expect(host.textContent).toContain('Page 1 of 2')))
    expect(host.textContent).toContain('box-7')
    expect(state.getOrganizationAuditLogs).toHaveBeenCalledTimes(3)
  })

  it('keeps audit events visible until a failed refresh is retried', async () => {
    state.getOrganizationAuditLogs
      .mockResolvedValueOnce({ data: { items: [boxEvent], total: 1, page: 1, totalPages: 1 } })
      .mockRejectedValueOnce(new Error('offline'))
    await render()
    await act(async () => vi.waitFor(() => expect(host.textContent).toContain('box-7')))
    await act(async () => clickOption('Refresh'))
    await act(async () => vi.waitFor(() => expect(host.textContent).toContain('Could not refresh audit events')))
    expect(host.textContent).toContain('box-7')
    await act(async () => clickOption('Retry'))
    await act(async () => vi.waitFor(() => expect(host.textContent).not.toContain('Could not refresh audit events')))
    expect(state.getOrganizationAuditLogs).toHaveBeenCalledTimes(3)
    expect(host.textContent).not.toContain('box-7')
  })

  it('opens event details from a focusable View details button on each row', async () => {
    state.getOrganizationAuditLogs
      .mockReset()
      .mockResolvedValueOnce({ data: { items: [boxEvent], total: 1, page: 1, totalPages: 1 } })

    await render()
    await act(async () => vi.waitFor(() => expect(host.textContent).toContain('box-7')))

    const viewButton = requireElement(
      [...host.querySelectorAll<HTMLButtonElement>('tbody button')].find((button) =>
        button.textContent?.includes('View details'),
      ),
      'View details button',
    )
    await act(async () => viewButton.click())
    expect(document.body.textContent).toContain('evt-kbd-1')
  })
})

describe('auditPageCount', () => {
  it('keeps one extra page beyond the pinned total while hasMore', () => {
    expect(auditPageCount(true, 400, 399)).toBe(401)
    expect(auditPageCount(true, 400, 400)).toBe(402)
    expect(auditPageCount(true, 400, 0)).toBe(400)
  })

  it('returns the exact page count without hasMore', () => {
    expect(auditPageCount(false, 400, 399)).toBe(400)
    expect(auditPageCount(false, 1, 0)).toBe(1)
  })
})
