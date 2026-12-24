// @vitest-environment jsdom
// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { act } from 'react'
import { createRoot } from 'react-dom/client'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import Agents from './Agents'

const http = vi.hoisted(() => ({ get: vi.fn(), post: vi.fn() }))
vi.mock('@/hooks/useApi', () => ({ useApi: () => ({ axiosInstance: http }) }))
vi.mock('@/hooks/useSelectedOrganization', () => ({
  useSelectedOrganization: () => ({ selectedOrganization: { id: 'org' } }),
}))

describe('Agents workspace', () => {
  const path = '/v1/org/boxes/box/agents/a'
  const host = document.createElement('div')
  let root: ReturnType<typeof createRoot>
  let client: QueryClient

  beforeEach(() => {
    globalThis.IS_REACT_ACT_ENVIRONMENT = true
    HTMLElement.prototype.scrollIntoView = vi.fn()
    document.body.append(host)
    root = createRoot(host)
    client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
    http.post.mockReset().mockResolvedValue({ data: { id: 't', status: 'running' } })
  })
  afterEach(async () => {
    await act(() => root.unmount())
    client.clear()
    host.remove()
    vi.restoreAllMocks()
    Reflect.deleteProperty(HTMLElement.prototype, 'scrollIntoView')
  })
  const button = (label: string) =>
    Array.from(host.querySelectorAll('button')).find((b) => b.textContent?.includes(label))
  async function click(label: string) {
    const target = button(label)
    if (!target) throw Error('Missing button: ' + label)
    await act(() => target.click())
  }
  async function ready(test: () => boolean) {
    for (let i = 0; i < 80 && !test(); i++)
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 15))
      })
    expect(test()).toBe(true)
  }
  async function open(provider: string, requests: unknown[] = [], earlier = false) {
    const session = {
      box_id: 'box',
      box_name: 'dev',
      box_state: 'started',
      agent_id: 'a',
      provider,
      title: 'Inspect retries',
      turn_id: 't',
    }
    http.get.mockImplementation(async (url: string) => {
      if (url === '/v1/org/agents') return { data: { items: [session] } }
      if (url === path + '/status') return { data: { id: 't', status: 'running', requests } }
      if (url === path + '/events') return { data: new ReadableStream() }
      if (url === path + '/turns')
        return {
          data: {
            items: [
              {
                id: 't',
                items: [
                  { type: 'commandExecution', command: 'pwd' },
                  {
                    type: 'assistant',
                    content: [
                      { type: 'tool', name: 'read', state: { status: 'failed' } },
                      { type: 'unknown', value: 42 },
                    ],
                  },
                ],
              },
            ],
            next_page_token: earlier ? 'older' : undefined,
            queue: [],
          },
        }
      throw Error(url)
    })
    await act(() =>
      root.render(
        <QueryClientProvider client={client}>
          <Agents />
        </QueryClientProvider>,
      ),
    )
    await ready(() => !!button('Inspect retries'))
    await click('Inspect retries')
    await ready(() => !!button('Stop') && !!host.textContent?.includes('Live'))
  }
  async function shortcut(modifier: 'ctrlKey' | 'metaKey') {
    const input = host.querySelector('textarea')
    const change = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')?.set
    if (!input || !change) throw Error('Missing composer')
    await act(() => {
      change.call(input, 'Check retries')
      input.dispatchEvent(new Event('input', { bubbles: true }))
    })
    await act(() => {
      input.dispatchEvent(
        new KeyboardEvent('keydown', { key: 'Enter', [modifier]: true, bubbles: true, cancelable: true }),
      )
    })
    return input.value
  }
  it('keeps the draft when the dashboard disables Send during an active turn', async () => {
    await open('codex')
    expect(button('Send')?.disabled).toBe(true)
    const draft = await shortcut('ctrlKey')
    expect(http.post).not.toHaveBeenCalled()
    expect(draft).toBe('Check retries')
  })
  it('leaves the reader in place when the status changes', async () => {
    await open('opencode')
    await ready(() => host.querySelectorAll('summary').length >= 3)
    const scroll = vi.mocked(HTMLElement.prototype.scrollIntoView)
    scroll.mockClear()
    await act(async () => {
      client.setQueryData(['agent-turn', path], { id: 't', status: 'completed' })
    })
    await ready(() => !button('Stop'))
    expect(scroll).not.toHaveBeenCalled()
  })
  it('keeps Latest at the bottom when an earlier page arrives after the click', async () => {
    await open('opencode', [], true)
    await ready(() => !!button('Load earlier turns'))
    const log = host.querySelector<HTMLElement>('[aria-label="Conversation"]')
    const first = log?.querySelector('section')
    if (!log || !first) throw Error('Missing transcript')
    let finish!: () => void
    const page = new Promise<{ data: unknown }>((resolve) => {
      finish = () => resolve({ data: { items: [{ id: 'older', items: [] }], queue: [] } })
    })
    http.get.mockImplementationOnce(() => page)
    // jsdom has no layout. Each rendered turn adds 500 pixels to the scroll range.
    Object.defineProperty(log, 'scrollHeight', { get: () => log.querySelectorAll('section').length * 500 })
    vi.spyOn(first, 'getBoundingClientRect').mockImplementation(
      () => new DOMRect(0, log.scrollHeight - 500 - log.scrollTop),
    )
    log.scrollTop = 0
    await click('Load earlier turns')
    await ready(() => !!button('Loading…'))
    await click('Latest')
    expect(log.scrollTop).toBe(500)
    await act(async () => finish())
    await ready(() => !!host.textContent?.includes('Turn older'))
    expect(log.scrollTop).toBe(1000)
  })
  it('shows a single review destination and responds only to the selected request', async () => {
    await open('opencode', [
      { id: 'read/1', kind: { type: 'permission', tool: 'read', arguments: { resources: ['src/config.ts'] } } },
    ])
    await ready(() => !!button('Deny'))
    expect(http.post).not.toHaveBeenCalled()
    const sessions = Array.from(host.querySelectorAll('aside button'))
    expect(sessions.filter((row) => row.textContent?.includes('Inspect retries'))).toHaveLength(1)
    expect(host.querySelectorAll('aside button[aria-current="true"]')).toHaveLength(1)
    await click('Needs you')
    expect(button('Review read')?.textContent).toContain('Inspect retries')
    expect(host.textContent).toContain('src/config.ts')
    await click('Deny')
    expect(http.post).toHaveBeenCalledExactlyOnceWith(path + '/requests/read%2F1/respond', {
      response: { type: 'permission', approved: false },
    })
  })
  it('keeps other permission fields visible alongside resources and submits one approval', async () => {
    await open('opencode', [
      {
        id: 'permission',
        kind: { type: 'permission', tool: 'bash', arguments: { resources: ['script.sh'], command: '<b>echo</b>' } },
      },
    ])
    await ready(() => !!button('Allow once'))
    const args = host.querySelector('[aria-label="Requested arguments"]')
    expect(args?.textContent).toContain('script.sh')
    expect(args?.textContent).toContain('<b>echo</b>')
    expect(args?.querySelector('b')).toBeNull()
    await click('Allow once')
    expect(http.post).toHaveBeenCalledExactlyOnceWith(path + '/requests/permission/respond', {
      response: { type: 'permission', approved: true },
    })
  })
  it('distinguishes recorded commands, tool status and unknown records', async () => {
    await open('opencode')
    await ready(() => host.querySelectorAll('summary').length >= 3)
    const labels = Array.from(host.querySelectorAll('summary')).map((s) => s.textContent)
    expect(host.querySelector('a')?.getAttribute('href')).toBe('/dashboard/boxes/box/terminal')
    expect(labels).toContain('pwd')
    expect(labels).toContainEqual(expect.stringMatching(/read.*failed/i))
    expect(
      Array.from(host.querySelectorAll('details'))
        .find((d) => d.textContent?.includes('unknown'))
        ?.querySelector('pre')?.textContent,
    ).toContain('42')
  })
  it('queues once for an active OpenCode session', async () => {
    await open('opencode')
    expect(await shortcut('metaKey')).toBe('')
    expect(http.post).toHaveBeenCalledExactlyOnceWith(path + '/turns', { text: 'Check retries' })
  })
})
