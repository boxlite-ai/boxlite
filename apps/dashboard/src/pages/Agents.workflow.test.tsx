// @vitest-environment jsdom
// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { fireEvent, screen, within } from '@testing-library/dom'
import { act } from 'react'
import { createRoot } from 'react-dom/client'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import Agents from './Agents'

const http = vi.hoisted(() => ({ get: vi.fn(), post: vi.fn(), patch: vi.fn() }))
const api = vi.hoisted(() => ({ axiosInstance: http }))
vi.mock('@/hooks/useApi', () => ({ useApi: () => api }))
vi.mock('@/api/agent-setup', () => ({
  agentSetup: vi.fn(async () => [{ id: 'test-model', name: 'Test model', efforts: ['medium', 'high'] }]),
}))
vi.mock('@/components/Box/CreateBoxDialog', () => ({
  CreateBoxDialog: ({
    onCreated,
    onOpenChange,
  }: {
    onCreated: (box: { id: string }) => void
    onOpenChange: (v: boolean) => void
  }) => (
    <button
      onClick={() => {
        onCreated({ id: 'new' })
        onOpenChange(false)
      }}
    >
      Confirm creation
    </button>
  ),
}))
vi.mock('@/hooks/queries/useBoxQuery', () => ({
  useBoxQuery: (id: string) => ({ data: id ? { id, name: 'New workspace', state: 'started' } : undefined }),
}))
vi.mock('@/hooks/useSelectedOrganization', () => ({
  useSelectedOrganization: () => ({ selectedOrganization: { id: 'org' } }),
}))
vi.mock('@/hooks/useBoxes', () => ({
  getBoxesQueryKey: () => ['boxes'],
  useBoxes: () => ({
    data: {
      items: [
        { id: 'off', state: 'stopped', name: 'Archived' },
        { id: 'box', state: 'started', name: 'Dev' },
      ],
    },
  }),
}))

const path = '/v1/org/boxes/box/agents/ses_1'
const session = {
  box_id: 'box',
  box_name: 'Dev',
  box_state: 'started',
  agent_id: 'ses_1',
  provider: 'opencode',
  title: 'Build',
}
const button = (name: string | RegExp) => screen.getByRole('button', { name })
async function click(name: string | RegExp) {
  await act(() => button(name).click())
}
async function fill(label: string, value: string) {
  await act(() => {
    fireEvent.change(screen.getByLabelText(label), { target: { value } })
  })
}
async function until(check: () => void) {
  await act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 0))
  })
  await vi.waitFor(async () => {
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 5))
    })
    check()
  })
}

describe('Agents workspace workflows', () => {
  let root: ReturnType<typeof createRoot>
  let client: QueryClient
  let stream: ReadableStreamDefaultController<Uint8Array>
  let entries: (typeof session)[]
  let status: { id: string; status: string; requests?: unknown[] }
  let queue: { id: string; text: string }[]
  beforeEach(() => {
    globalThis.IS_REACT_ACT_ENVIRONMENT = true
    const host = document.createElement('div')
    document.body.append(host)
    root = createRoot(host)
    client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
    entries = [{ ...session }]
    status = { id: 't/1', status: 'running' }
    queue = []
    http.post.mockReset().mockResolvedValue({ data: { id: 't/2', status: 'running' } })
    http.patch.mockReset().mockResolvedValue({})
    http.get.mockReset().mockImplementation(async (url: string) => {
      if (url === '/v1/org/agents') return { data: { items: entries } }
      if (url === path + '/status') return { data: status }
      if (url === path + '/turns') return { data: { items: [], queue } }
      if (url === path + '/events')
        return {
          data: new ReadableStream({
            start(c) {
              stream = c
            },
          }),
        }
      throw Error('Unavailable: ' + url)
    })
  })
  afterEach(async () => {
    await act(() => root.unmount())
    client.clear()
    document.body.replaceChildren()
  })
  async function renderList() {
    await act(() =>
      root.render(
        <QueryClientProvider client={client}>
          <Agents />
        </QueryClientProvider>,
      ),
    )
  }
  async function open() {
    await renderList()
    await until(() => expect(button(/^Build/)).toBeTruthy())
    await click(/^Build/)
    await until(() => expect(screen.getByText('Live')).toBeTruthy())
  }
  it('filters across Boxes without opening a stopped Box or confusing duplicate session IDs', async () => {
    entries.push(
      { ...session, box_id: 'off', box_name: 'Archive', box_state: 'stopped', title: 'Older' },
      { ...session, box_id: 'other', title: 'Unreachable' },
    )
    await renderList()
    await until(() => expect(button(/^Unreachable/).textContent).toContain('Status unavailable'))
    await click(/^Working/)
    expect(button(/^Build/)).toBeTruthy()
    expect(screen.queryByText('Older')).toBeNull()
    await click(/^Recent/)
    await fill('Search agents', 'ARCHIVE')
    await click(/^Older/)
    expect(screen.getByText(/Start it from Boxes/)).toBeTruthy()
    expect(screen.queryByRole('link', { name: /Open terminal/ })).toBeNull()
    expect(http.get.mock.calls.some(([url]) => url.includes('/boxes/off/'))).toBe(false)
    await click('Back to sessions')
    await fill('Search agents', 'absent')
    expect(screen.getByText('No matching sessions.')).toBeTruthy()
  })
  it('opens a new Codex session with trimmed settings and excludes stopped Boxes', async () => {
    entries = []
    http.post.mockResolvedValueOnce({ data: { id: 'ses_1' } })
    await renderList()
    await click('New agent')
    const dialog = within(screen.getByRole('dialog'))
    expect(
      within(dialog.getByLabelText('Box'))
        .getAllByRole('option')
        .map((o) => o.textContent),
    ).toEqual(['Dev'])
    await fill('Agent', 'codex')
    await fill('Working directory', ' /work ')
    await fill('Model', 'test-model')
    await fill('Reasoning effort', 'high')
    await click('Create agent')
    expect(http.post).toHaveBeenCalledExactlyOnceWith('/v1/org/boxes/box/agents', {
      agent: 'codex',
      options: { cwd: '/work', config: { model: 'test-model', reasoning: 'high' } },
    })
    await until(() => expect(screen.getByRole('heading', { name: 'Codex · ses_1' })).toBeTruthy())
    expect(screen.queryByRole('dialog')).toBeNull()
  })
  it('selects the new Box and clears the previous Box model without losing the directory', async () => {
    await renderList()
    await click('New agent')
    await fill('Working directory', '/work')
    await fill('Model', 'test-model')
    await click('Create new Box')
    await click('Confirm creation')
    expect((screen.getByLabelText('Box') as HTMLSelectElement).value).toBe('new')
    expect((screen.getByLabelText('Model') as HTMLSelectElement).value).toBe('')
    expect((screen.getByLabelText('Working directory') as HTMLInputElement).value).toBe('/work')
  })
  it('keeps the form open on an ambiguous create error and never retries automatically', async () => {
    http.post.mockRejectedValueOnce(Error('Timeout'))
    await renderList()
    await click('Start a session')
    await click('Create agent')
    await until(() => expect(screen.getByText(/Timeout.*Check the list/)).toBeTruthy())
    expect(http.post).toHaveBeenCalledExactlyOnceWith('/v1/org/boxes/box/agents', { agent: 'opencode', options: {} })
    expect((button('Create agent') as HTMLButtonElement).disabled).toBe(false)
  })
  it('keeps an unsent draft across a stream disconnect and reconnects without replay', async () => {
    status = { id: 't', status: 'completed' }
    await open()
    await fill('Message', ' resume ')
    await act(async () => stream.error(Error('network error')))
    await until(() => expect(screen.getByText('Stream offline')).toBeTruthy())
    await click('Send')
    expect(http.post).not.toHaveBeenCalled()
    await click('Reconnect')
    await until(() => expect(screen.getByText('Live')).toBeTruthy())
    expect(http.post).not.toHaveBeenCalled()
    await click('Send')
    expect(http.post).toHaveBeenCalledExactlyOnceWith(path + '/turns', { text: 'resume' })
    expect((screen.getByLabelText('Message') as HTMLTextAreaElement).value).toBe('')
  })
  it('renders streamed deltas and targets different IDs for promote, steer and stop', async () => {
    queue = [{ id: 'queued/2', text: 'Later' }]
    await open()
    await act(async () =>
      stream.enqueue(
        new TextEncoder().encode(
          'data: {"kind":"text","data":{"delta":"hello"}}\n\ndata: {"kind":"text","data":{"delta":" world"}}\n\n',
        ),
      ),
    )
    await until(() => expect(screen.getByText('hello world')).toBeTruthy())
    await click('Promote')
    await fill('Message', ' change course ')
    await click('Steer now')
    await click('Stop')
    expect(http.post.mock.calls).toEqual([
      [path + '/turns/queued%2F2/promote'],
      [path + '/turns/t%2F1/steer', { text: 'change course' }],
      [path + '/turns/t%2F1/interrupt'],
    ])
  })
  it('answers a question without treating it as a shell approval', async () => {
    status = {
      id: 't',
      status: 'waiting_input',
      requests: [{ id: 'q/1', kind: { type: 'question', text: 'Which file?' } }],
    }
    await open()
    await fill('Your answer', 'README.md')
    await click('Reply')
    expect(http.post).toHaveBeenCalledExactlyOnceWith(path + '/requests/q%2F1/respond', {
      response: { type: 'answer', text: 'README.md' },
    })
  })
  it('cancels edits, rejects blank titles and reports a failed rename without losing the name', async () => {
    await open()
    await click('Rename session')
    await fill('Session name', 'discard')
    await click('Cancel')
    await click('Rename session')
    expect((screen.getByLabelText('Session name') as HTMLInputElement).value).toBe('Build')
    await fill('Session name', ' ')
    await click('Save')
    expect(http.patch).not.toHaveBeenCalled()
    http.patch.mockRejectedValueOnce(Error('Not confirmed'))
    await fill('Session name', ' New name ')
    await click('Save')
    await until(() => expect(screen.getByText(/Not confirmed.*Check the current state/)).toBeTruthy())
    expect(http.patch).toHaveBeenCalledExactlyOnceWith(path, { title: 'New name' })
    await click('Save')
    expect(screen.queryByLabelText('Session name')).toBeNull()
  })
})
