// @vitest-environment jsdom
/*
 * Copyright (c) 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import React, { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { MemoryRouter } from 'react-router-dom'
import { keepPreviousData, QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { AxiosError, AxiosHeaders } from 'axios'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { BoxState, type Box } from '@boxlite-ai/api-client'
import { BoxliteError } from '@/api/errors'
import { BoxLogsTab } from './BoxLogsTab'
import { BoxPageNavigation } from './BoxPageNavigation'
import type { BoxLogsResponse } from '@/hooks/useBoxLogs'

const mocks = vi.hoisted(() => ({
  get: vi.fn(),
  selectedOrganization: { id: 'org-1', name: 'Acme' } as { id: string; name: string } | null,
}))

vi.mock('@/hooks/useApi', () => ({
  useApi: () => ({
    axiosInstance: {
      get: mocks.get,
    },
  }),
}))

vi.mock('@/hooks/useSelectedOrganization', () => ({
  useSelectedOrganization: () => ({
    selectedOrganization: mocks.selectedOrganization,
  }),
}))

const SAMPLE_RESPONSE: BoxLogsResponse = {
  items: [
    {
      timestamp: '2026-12-28T10:00:01.123Z',
      source: 'main',
      stream: 'stdout',
      executionId: '',
      body: 'Listening on :3000',
    },
    {
      timestamp: '2026-12-28T10:00:05.456Z',
      source: 'exec',
      stream: 'stderr',
      executionId: 'exec_01k8ma4c7',
      body: 'FAILED tests/test_pipeline.py',
    },
  ],
  hasMore: false,
}

const makeBox = (overrides: Partial<Box> = {}): Box =>
  ({
    id: 'box-1',
    name: 'web-api',
    state: BoxState.STARTED,
    ...overrides,
  }) as Box

async function flush() {
  await act(async () => {
    await Promise.resolve()
    await new Promise((resolve) => setTimeout(resolve, 0))
  })
}

describe('BoxLogsTab', () => {
  let container: HTMLDivElement
  let root: Root

  beforeEach(() => {
    ;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true
    mocks.get.mockReset()
    mocks.selectedOrganization = { id: 'org-1', name: 'Acme' }
    container = document.createElement('div')
    document.body.appendChild(container)
    root = createRoot(container)
  })

  afterEach(async () => {
    await act(async () => {
      root.unmount()
    })
    container.remove()
  })

  async function renderTab(box: Box = makeBox()) {
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <BoxLogsTab box={box} />
        </QueryClientProvider>,
      )
    })
    await flush()
  }

  it('renders log rows, opens the detail sheet on click, and filters by execution ID', async () => {
    mocks.get.mockResolvedValue({ data: SAMPLE_RESPONSE })

    await renderTab(makeBox({ id: 'box/special' }))

    expect(mocks.get).toHaveBeenCalledWith(
      '/box/box%2Fspecial/logs',
      expect.objectContaining({
        headers: { 'X-BoxLite-Organization-ID': 'org-1' },
        params: expect.objectContaining({ limit: 500 }),
      }),
    )
    expect(container.textContent).toContain('10:00:01.123')
    expect(container.textContent).toContain('Listening on :3000')
    expect(container.textContent).toContain('exec · a4c7')
    expect(container.textContent).toContain('Lines: 2')
    expect(container.textContent).toContain('1 stderr')

    const rows = container.querySelectorAll('tbody tr')
    expect(rows).toHaveLength(2)

    await act(async () => {
      rows[1].dispatchEvent(new MouseEvent('click', { bubbles: true }))
    })
    await flush()

    expect(document.body.textContent).toContain('Log entry')
    expect(document.body.textContent).toContain('exec_01k8ma4c7')

    const filterBtn = [...document.querySelectorAll('button')].find((b) =>
      b.textContent?.includes('Filter this execution'),
    )
    expect(filterBtn).toBeDefined()

    await act(async () => {
      filterBtn?.click()
    })
    await flush()

    expect(mocks.get).toHaveBeenLastCalledWith(
      '/box/box%2Fspecial/logs',
      expect.objectContaining({
        params: expect.objectContaining({ executionId: 'exec_01k8ma4c7' }),
      }),
    )
  })

  it('opens the detail sheet on Enter key, excludes rate-limited notices from stderr count, and issues one request on refresh', async () => {
    mocks.get.mockResolvedValue({
      data: {
        items: [
          ...SAMPLE_RESPONSE.items,
          {
            timestamp: '2026-12-28T10:00:09.000Z',
            source: 'main',
            stream: 'stderr',
            executionId: '',
            body: '[boxlite] logs rate-limited, some output dropped',
          },
        ],
        hasMore: true,
      },
    })

    await renderTab()

    expect(mocks.get).toHaveBeenCalledTimes(1)
    expect(container.textContent).toContain('Latest 3 lines')
    expect(container.textContent).toContain('1 stderr')

    const rows = container.querySelectorAll('tbody tr')
    await act(async () => {
      rows[2].dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }))
    })
    await flush()

    expect(document.body.textContent).toContain('Log entry')
    expect(document.body.textContent).toContain('[boxlite] logs rate-limited, some output dropped')

    const refreshBtn = container.querySelector('button[aria-label="Refresh logs"]') as HTMLButtonElement | null
    expect(refreshBtn).not.toBeNull()
    await act(async () => {
      refreshBtn?.click()
    })
    await flush()

    expect(mocks.get).toHaveBeenCalledTimes(2)
  })

  it('shows the disabled state with a support mailto link and does not retry 403 BoxliteErrors', async () => {
    const axiosErr = new AxiosError('Forbidden', 'ERR_BAD_REQUEST', undefined, undefined, {
      status: 403,
      statusText: 'Forbidden',
      headers: new AxiosHeaders(),
      config: { headers: new AxiosHeaders() },
      data: {},
    })
    mocks.get.mockRejectedValue(BoxliteError.fromString('Forbidden', { statusCode: 403, cause: axiosErr }))

    const queryClient = new QueryClient({
      defaultOptions: {
        queries: {
          retryDelay: 0,
          placeholderData: keepPreviousData,
        },
      },
    })
    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <BoxLogsTab box={makeBox()} />
        </QueryClientProvider>,
      )
    })
    await flush()

    expect(mocks.get).toHaveBeenCalledTimes(1)
    expect(container.textContent).toContain('Runtime logs are not enabled')
    expect(container.textContent).toContain('support@boxlite.ai')
    const mailto = container.querySelector('a[href^="mailto:support@boxlite.ai"]')
    expect(mailto).not.toBeNull()
    expect(mailto?.getAttribute('href')).toBe('mailto:support@boxlite.ai?subject=Enable%20runtime%20logs')
  })

  it('shows the unavailable state without retrying 503 BoxliteErrors', async () => {
    const axiosErr = new AxiosError('Service Unavailable', 'ERR_BAD_RESPONSE', undefined, undefined, {
      status: 503,
      statusText: 'Service Unavailable',
      headers: new AxiosHeaders(),
      config: { headers: new AxiosHeaders() },
      data: {},
    })
    mocks.get.mockRejectedValue(BoxliteError.fromString('Service Unavailable', { statusCode: 503, cause: axiosErr }))

    const queryClient = new QueryClient({
      defaultOptions: {
        queries: {
          retryDelay: 0,
          placeholderData: keepPreviousData,
        },
      },
    })
    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <BoxLogsTab box={makeBox()} />
        </QueryClientProvider>,
      )
    })
    await flush()

    expect(mocks.get).toHaveBeenCalledTimes(1)
    expect(container.textContent).toContain('Runtime logs are unavailable')
    expect(container.textContent).not.toContain('Retry')
  })

  it('isolates placeholderData per box so switching boxes never flashes or exports another box logs', async () => {
    let resolveBox2: ((value: { data: BoxLogsResponse }) => void) | undefined
    mocks.get.mockImplementation((url: string) => {
      if (url === '/box/box-1/logs') {
        return Promise.resolve({ data: SAMPLE_RESPONSE })
      }
      return new Promise((resolve) => {
        resolveBox2 = resolve
      })
    })

    const queryClient = new QueryClient({
      defaultOptions: {
        queries: {
          retry: false,
          placeholderData: keepPreviousData,
        },
      },
    })

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <BoxLogsTab box={makeBox({ id: 'box-1' })} />
        </QueryClientProvider>,
      )
    })
    await flush()
    expect(container.textContent).toContain('Listening on :3000')

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <BoxLogsTab box={makeBox({ id: 'box-2' })} />
        </QueryClientProvider>,
      )
    })
    await flush()

    expect(container.textContent).not.toContain('Listening on :3000')
    expect(container.querySelector('[aria-label="Loading logs"]')).not.toBeNull()
    const downloadBtn = container.querySelector('button[aria-label="Download logs"]') as HTMLButtonElement | null
    expect(downloadBtn?.disabled).toBe(true)

    await act(async () => {
      resolveBox2?.({ data: { items: [], hasMore: false } })
    })
    await flush()
    expect(container.textContent).toContain('No logs yet')
  })

  it('scrolls BoxPageNavigation horizontally without invoking ancestor scrollIntoView', async () => {
    const scrollIntoViewSpy = vi.fn()
    const origScrollIntoView = HTMLElement.prototype.scrollIntoView
    HTMLElement.prototype.scrollIntoView = scrollIntoViewSpy
    try {
      await act(async () => {
        root.render(
          <MemoryRouter>
            <BoxPageNavigation boxId="box-1" current="logs" showAuditLogs />
          </MemoryRouter>,
        )
      })
      const nav = container.querySelector('nav[aria-label="Box pages"]') as HTMLElement | null
      const active = container.querySelector('a[aria-current="page"]') as HTMLElement | null
      if (!nav || !active) throw new Error('Expected nav and active link')

      nav.scrollLeft = 10
      vi.spyOn(nav, 'getBoundingClientRect').mockReturnValue({
        left: 0,
        right: 200,
        top: 0,
        bottom: 40,
        width: 200,
        height: 40,
        x: 0,
        y: 0,
        toJSON: () => ({}),
      })
      vi.spyOn(active, 'getBoundingClientRect').mockImplementation(() => ({
        left: 190 - nav.scrollLeft,
        right: 270 - nav.scrollLeft,
        top: 0,
        bottom: 40,
        width: 80,
        height: 40,
        x: 190 - nav.scrollLeft,
        y: 0,
        toJSON: () => ({}),
      }))

      await act(async () => {
        root.render(
          <MemoryRouter>
            <BoxPageNavigation boxId="box-1" current="logs" showAuditLogs={false} />
          </MemoryRouter>,
        )
      })
      await act(async () => {
        root.render(
          <MemoryRouter>
            <BoxPageNavigation boxId="box-1" current="logs" showAuditLogs />
          </MemoryRouter>,
        )
      })

      expect(scrollIntoViewSpy).not.toHaveBeenCalled()
      expect(nav.scrollLeft).toBe(70)
    } finally {
      HTMLElement.prototype.scrollIntoView = origScrollIntoView
    }
  })

  it('requests exactly 72 elapsed hours for the 3d preset and downloads logs', async () => {
    mocks.get.mockResolvedValue({ data: SAMPLE_RESPONSE })
    const createObjectURL = vi.fn(() => 'blob:mock')
    const revokeObjectURL = vi.fn()
    const origCreate = URL.createObjectURL
    const origRevoke = URL.revokeObjectURL
    URL.createObjectURL = createObjectURL
    URL.revokeObjectURL = revokeObjectURL
    const clickSpy = vi.spyOn(HTMLAnchorElement.prototype, 'click').mockImplementation(() => {})
    try {
      await renderTab()

      const threeDayBtn = [...container.querySelectorAll('button')].find((b) => b.textContent?.trim() === '3d')
      expect(threeDayBtn).toBeDefined()
      await act(async () => {
        threeDayBtn?.click()
      })
      await flush()

      const lastCall = mocks.get.mock.calls.at(-1)?.[1] as { params: { from: string; to: string } }
      expect(new Date(lastCall.params.to).getTime() - new Date(lastCall.params.from).getTime()).toBe(
        72 * 60 * 60 * 1000,
      )

      const downloadBtn = container.querySelector('button[aria-label="Download logs"]') as HTMLButtonElement | null
      expect(downloadBtn?.disabled).toBe(false)
      await act(async () => {
        downloadBtn?.click()
      })
      expect(createObjectURL).toHaveBeenCalledTimes(1)
      expect(clickSpy).toHaveBeenCalledTimes(1)
    } finally {
      clickSpy.mockRestore()
      URL.createObjectURL = origCreate
      URL.revokeObjectURL = origRevoke
    }
  })

  it('shows the empty state when no logs are returned', async () => {
    mocks.get.mockResolvedValue({ data: { items: [], hasMore: false } })
    await renderTab()
    expect(container.textContent).toContain('No logs yet')
  })

  it('shows the error state and retries when requested', async () => {
    mocks.get.mockRejectedValueOnce(new Error('network'))
    mocks.get.mockResolvedValueOnce({ data: SAMPLE_RESPONSE })
    await renderTab()
    expect(container.textContent).toContain('Failed to load logs')

    const retryBtn = [...container.querySelectorAll('button')].find((b) => b.textContent?.includes('Retry'))
    expect(retryBtn).toBeDefined()
    await act(async () => {
      retryBtn?.click()
    })
    await flush()
    expect(container.textContent).toContain('Listening on :3000')
  })
})
