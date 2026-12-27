// @vitest-environment jsdom
/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { MemoryRouter, Route, Routes } from 'react-router-dom'
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'
import { Box, BoxState } from '@boxlite-ai/api-client'
import BoxDetails from './BoxDetails'

const mocks = vi.hoisted(() => ({
  box: undefined as Box | undefined,
  loading: false,
  error: false,
  writable: true,
  canReadAuditLogs: true,
  pending: false,
  start: vi.fn(),
  terminalMounts: vi.fn(),
  terminalUnmounts: vi.fn(),
  refetch: vi.fn(),
  images: vi.fn(),
  volumes: vi.fn(),
  organizationId: 'org-1',
}))
vi.mock('@/hooks/useBoxMetrics', () => ({ useBoxMetrics: () => ({}) }))
vi.mock('@/hooks/queries/useBoxQuery', () => ({
  useBoxQuery: () => ({
    data: mocks.box,
    isLoading: mocks.loading,
    isError: mocks.error,
    error: mocks.error ? new Error('Unavailable') : null,
    refetch: mocks.refetch,
  }),
}))
vi.mock('@/hooks/useBoxWsSync', () => ({ useBoxWsSync: () => {} }))
vi.mock('@/hooks/useSelectedOrganization', () => ({
  useSelectedOrganization: () => ({
    selectedOrganization: { id: mocks.organizationId },
    authenticatedUserOrganizationMember: { role: 'OWNER' },
    authenticatedUserHasPermission: (permission: string) =>
      permission === 'read:audit_logs' ? mocks.canReadAuditLogs : mocks.writable,
  }),
}))
vi.mock('@/hooks/mutations/useStartBoxMutation', () => ({
  useStartBoxMutation: () => ({ isPending: mocks.pending, mutateAsync: mocks.start }),
}))
vi.mock('react-oidc-context', () => ({ useAuth: () => ({ user: { profile: { sub: 'user-1' } } }) }))
vi.mock('@/hooks/useConfig', () => ({ useConfig: () => ({}) }))
vi.mock('@/hooks/useRegions', () => ({ useRegions: () => ({ getRegionName: (target: string) => target }) }))
vi.mock('@/hooks/queries/useImagesQuery', () => ({
  useImagesQuery: () => {
    mocks.images()
    return { data: [] }
  },
}))
vi.mock('@/hooks/queries/useVolumesQuery', () => ({
  useVolumesQuery: () => {
    mocks.volumes()
    return { data: [] }
  },
}))
vi.mock('@/hooks/mutations/useStopBoxMutation', () => ({
  useStopBoxMutation: () => ({ isPending: false, mutateAsync: vi.fn() }),
}))
vi.mock('@/hooks/mutations/useRecoverBoxMutation', () => ({
  useRecoverBoxMutation: () => ({ isPending: false, mutateAsync: vi.fn() }),
}))
vi.mock('@/hooks/mutations/useDeleteBoxMutation', () => ({
  useDeleteBoxMutation: () => ({ isPending: false, mutateAsync: vi.fn() }),
}))
vi.mock('./BoxNetworkSection', () => ({ BoxNetworkSection: () => null }))
vi.mock('@/pages/AuditLogs', () => ({ AuditLogsView: () => null }))
vi.mock('./BoxSshTab', async () => {
  const { useState } = await import('react')
  return {
    BoxSshTab: () => {
      const [open, setOpen] = useState(false)
      return (
        <>
          <button onClick={() => setOpen(!open)}>Connect via SSH</button>
          {open && <div>SSH controls</div>}
        </>
      )
    },
  }
})
vi.mock('./BoxTerminal', async () => {
  const { useEffect } = await import('react')
  return {
    BoxTerminal: ({ boxId }: { boxId: string }) => {
      useEffect(() => {
        mocks.terminalMounts(boxId)
        return () => {
          mocks.terminalUnmounts(boxId)
        }
      }, [boxId])
      return <div data-testid="terminal">Shell</div>
    },
  }
})

function buttonNamed(name: string): HTMLButtonElement {
  const button = [...document.querySelectorAll('button')].find(
    (element) => (element.getAttribute('aria-label') ?? element.textContent?.trim()) === name,
  )
  if (!button) throw new Error(`Missing button: ${name}`)
  return button
}

const navigateTo = async (text: string) => {
  const link = [...document.querySelectorAll<HTMLAnchorElement>('nav[aria-label="Box pages"] a')].find(
    (anchor) => anchor.textContent === text,
  )
  if (!link) throw new Error(`Missing page link: ${text}`)
  await act(async () => link.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true, button: 0 })))
}

describe('BoxTerminal page', () => {
  let root: Root

  beforeAll(() => {
    globalThis.IS_REACT_ACT_ENVIRONMENT = true
  })
  beforeEach(() => {
    vi.clearAllMocks()
    mocks.box = {
      id: 'box-1',
      name: 'web-api',
      state: BoxState.STARTED,
      createdAt: '2026-06-01T00:00:00.000Z',
      updatedAt: '2026-06-01T00:00:00.000Z',
    } as Box
    mocks.organizationId = 'org-1'
    mocks.loading = false
    mocks.error = false
    mocks.writable = true
    mocks.canReadAuditLogs = true
    mocks.pending = false
    mocks.start.mockResolvedValue(undefined)
    mocks.refetch.mockResolvedValue(undefined)
    const host = document.createElement('div')
    document.body.appendChild(host)
    root = createRoot(host)
  })
  afterEach(() => {
    act(() => root.unmount())
    document.body.innerHTML = ''
  })
  async function renderPage(page: 'overview' | 'terminal' = 'terminal') {
    await act(async () =>
      root.render(
        <MemoryRouter initialEntries={[`/dashboard/boxes/box-1${page === 'terminal' ? '/terminal' : ''}`]}>
          <Routes>
            <Route path="/dashboard/boxes/:boxId/terminal" element={<BoxDetails page="terminal" />} />
            <Route path="/dashboard/boxes/:boxId/metrics" element={<BoxDetails page="metrics" />} />
            <Route path="/dashboard/boxes/:boxId/audit" element={<BoxDetails page="audit" />} />
            <Route path="/dashboard/boxes/:boxId" element={<BoxDetails />} />
          </Routes>
        </MemoryRouter>,
      ),
    )
  }

  it('mounts the shell only on Terminal and leaves it when Overview is selected', async () => {
    await renderPage()
    expect(mocks.terminalMounts).toHaveBeenCalledWith('box-1')
    const links = [...document.querySelectorAll<HTMLAnchorElement>('nav[aria-label="Box pages"] a')]
    expect(links.map((link) => [link.textContent, link.getAttribute('aria-current')])).toEqual([
      ['Overview', null],
      ['Terminal', 'page'],
      ['Metrics', null],
      ['Audit', null],
    ])
    await act(async () =>
      links[0].dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true, button: 0 })),
    )
    expect(document.querySelector('[aria-label="Box configuration"]')).not.toBeNull()
    expect(mocks.terminalUnmounts).toHaveBeenCalledWith('box-1')
  })

  it('lets Metrics grow past the viewport while Audit keeps a fixed height', async () => {
    const height = 'h-[var(--app-content-height,calc(100svh_-_60px))]'
    const currentPage = () => document.querySelector('nav[aria-label="Box pages"] [aria-current="page"]')?.textContent
    await renderPage()
    await navigateTo('Audit')
    expect(currentPage()).toBe('Audit')
    expect(document.querySelector('.page-container')?.classList.contains(height)).toBe(true)

    await navigateTo('Metrics')
    expect(currentPage()).toBe('Metrics')
    expect(document.body.textContent).toContain('No metrics available')
    const classes = document.querySelector('.page-container')?.classList
    expect(classes?.contains(`min-${height}`)).toBe(true)
    expect(classes?.contains(height)).toBe(false)
  })

  it('keeps the Box identity, status and management actions on Terminal', async () => {
    await renderPage()
    expect(document.querySelector('h1')?.textContent).toBe('web-api')
    expect(document.body.textContent).toContain('Running')
    const buttons = [...document.querySelectorAll('button')].map((button) => button.textContent?.trim())
    expect(buttons).toContain('Connect via SSH')
    expect(buttons).toContain('Stop')
  })

  it('preserves the same header and SSH state across both routes while unmounting the shell', async () => {
    await renderPage('overview')
    const heading = document.querySelector('h1')
    const navigation = document.querySelector('nav[aria-label="Box pages"]')
    await act(async () => buttonNamed('Connect via SSH').click())
    expect(mocks.terminalMounts).not.toHaveBeenCalled()
    const overviewQueries = mocks.images.mock.calls.length
    await navigateTo('Terminal')
    expect(document.querySelector('h1')).toBe(heading)
    expect(document.querySelector('nav[aria-label="Box pages"]')).toBe(navigation)
    expect(document.body.textContent).toContain('SSH controls')
    expect(mocks.terminalMounts).toHaveBeenCalledTimes(1)
    expect(mocks.images).toHaveBeenCalledTimes(overviewQueries)
    await navigateTo('Overview')
    expect(document.querySelector('h1')).toBe(heading)
    expect(document.body.textContent).toContain('SSH controls')
    expect(mocks.terminalUnmounts).toHaveBeenCalledTimes(1)
    await navigateTo('Terminal')
    await act(async () => buttonNamed('Refresh').click())
    expect(mocks.refetch).toHaveBeenCalledOnce()
    expect(mocks.terminalMounts).toHaveBeenCalledTimes(2)
  })

  it('shows provisioned capacity only in Overview across page changes', async () => {
    mocks.box = { ...mocks.box, cpu: 2, memory: 4, disk: 20 } as Box
    await renderPage('overview')
    const values = [...document.querySelectorAll('[aria-label="Box resources"] dl > div')]
    expect(
      values.map((field) => [field.querySelector('dt')?.textContent, field.querySelector('dd')?.textContent]),
    ).toEqual([
      ['CPU', '2vCPU'],
      ['Memory', '4GiB'],
      ['Disk', '20GiB'],
    ])
    await navigateTo('Terminal')
    expect(document.querySelector('[aria-label="Box resources"]')).toBeNull()
    await navigateTo('Overview')
    expect(document.querySelector('[aria-label="Box resources"]')?.textContent).toContain('2vCPU')
  })

  it('does not fetch Overview catalogs when Terminal opens directly', async () => {
    await renderPage()
    expect(mocks.images).not.toHaveBeenCalled()
    expect(mocks.volumes).not.toHaveBeenCalled()
  })

  it('resets Box-scoped controls when the organization changes', async () => {
    await renderPage()
    const ssh = buttonNamed('Connect via SSH')
    await act(async () => ssh.click())
    expect(document.body.textContent).toContain('SSH controls')
    mocks.organizationId = 'org-2'
    await renderPage()
    expect(document.body.textContent).not.toContain('SSH controls')
    expect(mocks.terminalUnmounts).toHaveBeenCalledTimes(1)
  })

  it('starts a stopped box through the existing mutation', async () => {
    mocks.box = { ...mocks.box, state: BoxState.STOPPED } as Box
    await renderPage()
    const start = buttonNamed('Start Box')
    await act(async () => start.click())
    expect(start.closest('[data-slot="empty"]')).not.toBeNull()
    expect(mocks.start).toHaveBeenCalledWith({ boxId: 'box-1', detailRef: 'box-1' })
    expect(mocks.terminalMounts).not.toHaveBeenCalled()
  })

  it('blocks overlapping start requests while the mutation is pending', async () => {
    mocks.box = { ...mocks.box, state: BoxState.STOPPED } as Box
    mocks.pending = true
    await renderPage()
    const start = buttonNamed('Start Box')
    expect(start.disabled).toBe(true)
    await act(async () => start.click())
    expect(mocks.start).not.toHaveBeenCalled()
  })

  it('keeps a failed start actionable and connects only after the Box is running', async () => {
    mocks.box = { ...mocks.box, state: BoxState.STOPPED } as Box
    mocks.start.mockRejectedValueOnce(new Error('Unavailable'))
    await renderPage()
    await act(async () => buttonNamed('Start Box').click())
    expect(document.querySelector('[role="alert"]')?.textContent).toContain('Could not start')
    expect(mocks.terminalMounts).not.toHaveBeenCalled()
    await act(async () => buttonNamed('Start Box').click())
    expect(mocks.start).toHaveBeenCalledTimes(2)
    expect(document.querySelector('[role="alert"]')).toBeNull()
    mocks.box = { ...mocks.box, state: BoxState.STARTING } as Box
    await renderPage()
    expect(document.body.textContent).toContain('Starting Box…')
    expect(mocks.terminalMounts).not.toHaveBeenCalled()
    mocks.box = { ...mocks.box, state: BoxState.STARTED } as Box
    await renderPage()
    expect(mocks.terminalMounts).toHaveBeenCalledOnce()
  })

  it.each([BoxState.STOPPING, BoxState.CREATING, BoxState.ERROR])(
    'keeps unavailable terminal states non-actionable: %s',
    async (state) => {
      mocks.box = { ...mocks.box, state } as Box
      await renderPage()
      expect(document.body.textContent).toContain('The terminal is available when this Box is running.')
      expect(
        [...document.querySelectorAll('button')].some((button) => button.textContent?.trim() === 'Start Box'),
      ).toBe(false)
      expect(mocks.start).not.toHaveBeenCalled()
      expect(mocks.terminalMounts).not.toHaveBeenCalled()
    },
  )

  it('clears a failed-start notice when an external state update starts the Box', async () => {
    mocks.box = { ...mocks.box, state: BoxState.STOPPED } as Box
    mocks.start.mockRejectedValueOnce(new Error('Unavailable'))
    await renderPage()
    await act(async () => buttonNamed('Start Box').click())
    expect(document.querySelector('[role="alert"]')).not.toBeNull()
    mocks.box = { ...mocks.box, state: BoxState.STARTING } as Box
    await renderPage()
    expect(document.querySelector('[role="alert"]')).toBeNull()
    mocks.box = { ...mocks.box, state: BoxState.STOPPED } as Box
    await renderPage()
    expect(document.querySelector('[role="alert"]')).toBeNull()
    expect(buttonNamed('Start Box').disabled).toBe(false)
  })

  it('announces terminal startup without a busy ancestor suppressing the status', async () => {
    mocks.box = { ...mocks.box, state: BoxState.STOPPED } as Box
    await renderPage()
    const status = document.querySelector('[data-slot="empty-title"][role="status"]')
    expect(status?.textContent).toBe('Box is not running')
    mocks.pending = true
    await renderPage()
    expect(status?.textContent).toBe('Starting Box…')
    expect(status?.closest('[aria-busy="true"]')).toBeNull()
    expect(buttonNamed('Start Box').disabled).toBe(true)
  })

  it('keeps an accepted start pending until detail refresh completes', async () => {
    let finishRefresh!: () => void
    mocks.refetch.mockReturnValue(
      new Promise<void>((resolve) => {
        finishRefresh = resolve
      }),
    )
    mocks.box = { ...mocks.box, state: BoxState.STOPPED } as Box
    await renderPage()
    await act(async () => buttonNamed('Start Box').click())
    expect(mocks.pending).toBe(false)
    expect(document.querySelector('[role="status"]')?.textContent).toBe('Starting Box…')
    expect(buttonNamed('Start Box').disabled).toBe(true)
    await act(async () => buttonNamed('Start Box').click())
    expect(mocks.start).toHaveBeenCalledOnce()
    expect(mocks.refetch).toHaveBeenCalledOnce()
    mocks.box = { ...mocks.box, state: BoxState.STARTING } as Box
    await act(async () => finishRefresh())
    await renderPage()
    mocks.box = { ...mocks.box, state: BoxState.STOPPED } as Box
    await renderPage()
    expect(buttonNamed('Start Box').disabled).toBe(false)
  })

  it('retains the Overview start action', async () => {
    mocks.box = { ...mocks.box, state: BoxState.STOPPED } as Box
    await renderPage('overview')
    await act(async () => buttonNamed('Start').click())
    expect(mocks.start).toHaveBeenCalledWith({ boxId: 'box-1', detailRef: 'box-1' })
  })

  it.each(['read-only', 'starting', 'loading', 'missing'] as const)(
    'does not start a shell or offer Start for %s',
    async (state) => {
      mocks.box = { ...mocks.box, state: state === 'starting' ? BoxState.STARTING : BoxState.STOPPED } as Box
      if (state === 'read-only') mocks.writable = false
      if (state === 'loading') {
        mocks.loading = true
        mocks.box = undefined
      }
      if (state === 'missing') {
        mocks.error = true
        mocks.box = undefined
      }
      await renderPage()
      expect(mocks.terminalMounts).not.toHaveBeenCalled()
      expect(
        [...document.querySelectorAll('button')].some((button) =>
          ['Start', 'Start Box'].includes(button.textContent?.trim() ?? ''),
        ),
      ).toBe(false)
      if (state === 'loading' || state === 'missing') {
        expect(document.querySelector('nav[aria-label="Box pages"]')).toBeNull()
      } else {
        expect(document.querySelector('a[aria-current="page"]')?.textContent).toBe('Terminal')
      }
    },
  )

  it.each([
    ['omits', false, true, ['Overview', 'Terminal', 'Metrics']],
    ['shows', true, false, ['Overview', 'Terminal', 'Metrics', 'Audit']],
  ] as const)(
    '%s the Audit tab when audit read is %s and Box write is %s',
    async (_, canReadAuditLogs, writable, expected) => {
      mocks.canReadAuditLogs = canReadAuditLogs
      mocks.writable = writable
      await renderPage()
      const nav = document.querySelector('nav[aria-label="Box pages"]')
      expect(nav?.className).toContain('max-w-full')
      expect(nav?.className).toContain('overflow-x-auto')
      const tabs = [...(nav?.querySelectorAll('a') ?? [])].map((link) => link.textContent)
      expect(tabs).toEqual(expected)
    },
  )
})
