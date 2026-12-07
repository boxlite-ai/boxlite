// @vitest-environment jsdom
/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { AuditLogsView } from './AuditLogs'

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

  it('narrows the organization logs to the chosen resource type', async () => {
    await render()
    const trigger = document.querySelector<HTMLElement>('[role="combobox"][aria-label="Resource type"]')!
    await act(async () => trigger.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowDown', bubbles: true })))
    const option = [...document.querySelectorAll<HTMLElement>('[role="option"]')].find(
      (item) => item.textContent === 'API key',
    )!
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
    const trigger = document.querySelector<HTMLElement>(`[role="combobox"][aria-label="${label}"]`)!
    await act(async () => trigger.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowDown', bubbles: true })))
    const item = [...document.querySelectorAll<HTMLElement>('[role="option"]')].find(
      (node) => node.textContent === option,
    )!
    await act(async () => item.click())
  }

  it('offers actions and an ID only after a resource type is chosen', async () => {
    await render()
    expect(document.querySelector('[aria-label="Action"]')).toBeNull()
    expect(document.querySelector('[aria-label="Resource ID"]')).toBeNull()

    await choose('Resource type', 'Box')
    await choose('Action', 'Deleted')
    const input = document.querySelector<HTMLInputElement>('input[aria-label="Resource ID"]')!
    expect(input.placeholder).toBe('Box ID')
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(input, ' box-9 ')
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

  it('refetches the current page when the refresh signal changes', async () => {
    await render({ type: 'box', id: 'box-1' }, 0)
    await render({ type: 'box', id: 'box-1' }, 0)
    expect(state.getOrganizationAuditLogs).toHaveBeenCalledTimes(1)
    await render({ type: 'box', id: 'box-1' }, 1)
    await act(async () => vi.waitFor(() => expect(state.getOrganizationAuditLogs).toHaveBeenCalledTimes(2)))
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
})
