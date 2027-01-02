// @vitest-environment jsdom
// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { act, Fragment, StrictMode } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { onlineManager, QueryClient, QueryClientProvider } from '@tanstack/react-query'
import axios from 'axios'
import { delay, http, HttpResponse } from 'msw'
import { setupServer } from 'msw/node'
import { MemoryRouter, Route, Routes, useLocation } from 'react-router-dom'
import { afterAll, afterEach, beforeAll, beforeEach, expect, it, vi } from 'vitest'
import { BoxliteError } from '@/api/errors'
import { LocalStorageKey } from '@/enums/LocalStorageKey'
import { RoutePath } from '@/enums/RoutePath'
import type { AgentItem, AgentRequest, SendOptions } from '@/api/agents'
import { mockItem, type MockTurn } from '@/mocks/agent-fixtures'
import { createAgentHandlers, itemsOf, stateOf } from '@/mocks/agent-handlers'
import Agent from './Agent'
import Accounts from './AgentAccounts'
import Agents from './Agents'

const mocks = vi.hoisted(() => ({
  api: {} as Record<string, unknown>,
  getBox: vi.fn(),
  setBoxInboundMode: vi.fn(),
  prepareBoxTunnel: vi.fn(),
  revokeBoxTunnel: vi.fn(),
  drawPatch: vi.fn(),
}))
vi.mock('@/hooks/useApi', () => ({ useApi: () => mocks.api }))
vi.mock('@/hooks/useSelectedOrganization', () => ({
  useSelectedOrganization: () => ({ selectedOrganization: { id: 'org-1' } }),
}))
vi.mock('@/hooks/usePageTitle', () => ({ usePageTitle: () => undefined }))
vi.mock('@/contexts/ThemeContext', () => ({ useTheme: () => ({ resolvedTheme: 'light' }) }))
vi.mock('@/components/boxes/BoxTerminal', () => ({
  BoxTerminal: ({ command }: { command?: string }) => <p>{command ? 'Runs ' + command : 'Terminal'}</p>,
}))
vi.mock('@pierre/diffs/react', () => ({
  PatchDiff: ({ patch }: { patch: string }) => {
    mocks.drawPatch()
    return <pre>{patch}</pre>
  },
}))

const server = setupServer()
let root: Root
let client: QueryClient

beforeAll(() => server.listen({ onUnhandledRequest: 'error' }))
afterAll(() => server.close())
beforeEach(() => {
  globalThis.IS_REACT_ACT_ENVIRONMENT = true
  vi.stubGlobal(
    'ResizeObserver',
    class {
      observe() {}
      unobserve() {}
      disconnect() {}
    },
  )
  Element.prototype.scrollTo = vi.fn() as never
  Element.prototype.scrollIntoView = vi.fn()
  localStorage.clear()
  server.resetHandlers(...createAgentHandlers())
  mocks.getBox.mockResolvedValue({ data: { network: { inbound: { mode: 'enabled' } } } })
  mocks.prepareBoxTunnel.mockResolvedValue({ uri: 'https://8000-box.proxy.test/' })
  const axiosInstance = axios.create({ baseURL: 'http://agents.test', adapter: 'fetch' })
  axiosInstance.interceptors.response.use(undefined, (error) =>
    Promise.reject(BoxliteError.fromError(error, { statusCode: error.response?.status })),
  )
  Object.assign(mocks.api, {
    axiosInstance,
    boxApi: { getBox: mocks.getBox },
    setBoxInboundMode: mocks.setBoxInboundMode,
    prepareBoxTunnel: mocks.prepareBoxTunnel,
    revokeBoxTunnel: mocks.revokeBoxTunnel,
  })
})
afterEach(() => {
  act(() => root.unmount())
  client.clear()
  document.body.innerHTML = ''
  vi.clearAllMocks()
})

let where = () => ''
function Address() {
  const { pathname, search } = useLocation()
  where = () => pathname + search
  return null
}
async function open(path: string, Mode: typeof StrictMode = Fragment) {
  client = new QueryClient({ defaultOptions: { queries: { retry: false }, mutations: { retry: false } } })
  root = createRoot(document.body.appendChild(document.createElement('div')))
  await act(async () =>
    root.render(
      <Mode>
        <QueryClientProvider client={client}>
          <MemoryRouter initialEntries={[path]}>
            <Address />
            <Routes>
              <Route path={RoutePath.AGENTS} element={<Agents />} />
              <Route path={RoutePath.AGENT_ACCOUNTS} element={<Accounts />} />
              <Route path={RoutePath.AGENT_START} element={<Agent />} />
              <Route path={RoutePath.AGENT_DETAILS} element={<Agent />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>
      </Mode>,
    ),
  )
}
const page = () => document.body.textContent ?? ''
const until = (check: () => void, timeout = 4000) => act(() => vi.waitFor(check, { timeout, interval: 25 }))
const sees = (text: string) => until(() => expect(page()).toContain(text))
const nameOf = (element: Element) => element.getAttribute('aria-label') ?? element.textContent ?? ''
const button = (name: string) =>
  [...document.querySelectorAll<HTMLElement>('button, a')].find((element) => nameOf(element) === name)
async function click(name: string) {
  await until(() => {
    expect(button(name), name).toBeTruthy()
    expect(button(name), name).not.toHaveProperty('disabled', true)
  })
  await act(async () => button(name)?.click())
}
async function type(label: string, text: string) {
  const field = document.querySelector<HTMLTextAreaElement>(`textarea[aria-label="${label}"]`)
  if (!field) throw Error('No field ' + label)
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')?.set?.call(field, text)
    field.dispatchEvent(new Event('input', { bubbles: true }))
  })
}
const field = (label: string) => document.querySelector<HTMLTextAreaElement>(`textarea[aria-label="${label}"]`)?.value
const OPENCODE = '/dashboard/agents/mock-box-agent-1/ses_mockretry'
const url = (path: string) => 'http://agents.test/v1/org-1' + path

type Saved = { turns: MockTurn[]; queue?: { id: string; text: string }[]; requests?: AgentRequest[] }
/** Serves the state and the items of what `saved` returns at each read, with the oldest turn first. */
const serveSaved = (saved: () => Saved, agent = '/boxes/:box/agents/:agent') => [
  http.get(url(agent + '/state'), () => HttpResponse.json(stateOf({ queue: [], requests: [], ...saved() }))),
  http.get(url(agent + '/items'), ({ request }) =>
    HttpResponse.json(itemsOf({ queue: [], requests: [], ...saved() }, new URL(request.url).searchParams)),
  ),
]
let made = 0
const item = (turn: string, type: AgentItem['type'], fields: Partial<AgentItem>) =>
  mockItem(turn, `i${made++}`, type, fields)
const said = (turn: string, text: string) => item(turn, 'user_message', { text })
const wrote = (turn: string, text: string) => item(turn, 'agent_message', { text })

it('groups agents by what they need', async () => {
  await open(RoutePath.AGENTS)
  await sees('Approval needed')
  const groups = [...document.querySelectorAll('section h2')].map((heading) => heading.textContent)
  expect(groups).toEqual(['Needs input1', 'Idle1'])
})

it('opens Agent accounts from the page even when there is no account picker', async () => {
  server.use(http.get(url('/agent-accounts'), () => HttpResponse.json({ items: [] }), { once: true }))
  await open(RoutePath.AGENTS)
  await sees('Approval needed')
  expect(button('Account: ChatGPT')).toBeUndefined()
  expect(button('Start')).toHaveProperty('disabled', true)
  await click('Agent accounts')
  expect(where()).toBe(RoutePath.AGENT_ACCOUNTS)
  await click('Back to agents')
  expect(where()).toBe(RoutePath.AGENTS)
})

it('starts an agent with the chosen account and opens it', async () => {
  await open(RoutePath.AGENTS)
  await until(() => expect(button('Account: ChatGPT')).toBeTruthy())
  await type('Task', 'Add docs')
  await click('Start')
  await sees('Creating a Box')
  await until(() => expect(button('Open Box web-api')).toBeTruthy(), 10_000)
  await sees('Add docs')
}, 15_000)

/** What the conversation showed after every change of the page. */
function watchConversation() {
  const seen: string[] = []
  const read = () => seen.push(document.querySelector('[aria-label="Conversation"]')?.textContent ?? '')
  new MutationObserver(read).observe(document.body, { childList: true, subtree: true, characterData: true })
  return seen
}
const slowList = () => server.use(http.get(url('/agents'), async () => void (await delay(200))))

it('keeps the task on screen while a new agent opens', async () => {
  await open(RoutePath.AGENTS)
  await until(() => expect(button('Account: ChatGPT')).toBeTruthy())
  await type('Task', 'Add docs')
  await click('Start')
  await sees('Creating a Box')
  slowList()
  const seen = watchConversation()
  await until(() => expect(button('Open Box web-api')).toBeTruthy(), 10_000)
  await sees('Working…')
  expect(seen.filter((text) => !text.includes('Add docs'))).toEqual([])
}, 15_000)

it('shows a sent message once', async () => {
  await open('/dashboard/agents/mock-box-running/codex_mockretry')
  await until(() => expect(button('Send')).toBeTruthy())
  slowList()
  const seen = watchConversation()
  await type('Message', 'Then add docs')
  await click('Send')
  await sees('Working…')
  await until(() => expect(seen.at(-1)).toContain('Then add docs'))
  await act(() => delay(400))
  expect(Math.max(...seen.map((text) => text.split('Then add docs').length - 1))).toBe(1)
})

it('draws only what changed in a conversation', async () => {
  await open(OPENCODE)
  await sees('Allow this command?')
  const before = mocks.drawPatch.mock.calls.length
  expect(before).toBeGreaterThan(0)
  await click('Allow once')
  await until(() => expect(page()).not.toContain('Allow this command?'))
  expect(mocks.drawPatch.mock.calls.length).toBe(before)
})

it('sends and stores nothing but the choices when it starts an agent', async () => {
  const sent: unknown[] = []
  server.events.on('request:start', async ({ request }) => {
    if (request.method === 'POST') sent.push(await request.clone().json())
  })
  await open(RoutePath.AGENTS)
  await until(() => expect(button('Account: ChatGPT')).toBeTruthy())
  await type('Task', 'Add docs')
  await click('Start')
  await sees('Creating a Box')
  server.events.removeAllListeners()
  expect(sent).toEqual([{ task: 'Add docs', agent: 'opencode', account: 'chatgpt', model: expect.any(String) }])
  expect(JSON.stringify({ ...localStorage, ...sessionStorage })).not.toMatch(/token|secret|password/i)
})

it('keeps the choices as they are while a start is on its way', async () => {
  server.use(http.post(url('/agent-starts'), () => delay('infinite')))
  await open(RoutePath.AGENTS)
  await until(() => expect(button('Account: ChatGPT')).toBeTruthy())
  await type('Task', 'Fix the tests')
  await click('Start')
  await until(() => expect(button('Starting…')).toBeTruthy())
  const pickers = [...document.querySelectorAll<HTMLElement>('form [aria-haspopup]')]
  expect(pickers.map(nameOf)).toEqual([
    'Agent: OpenCode',
    'Account: ChatGPT',
    expect.stringMatching(/^Model: /),
    'Repository: No repository',
  ])
  // A menu opens as soon as the pointer is down, before any click.
  const down = () => new MouseEvent('pointerdown', { bubbles: true, cancelable: true, button: 0 })
  for (const picker of pickers) {
    await act(async () => void (picker.dispatchEvent(down()), picker.click()))
    expect(document.querySelector('[role="menu"], [role="dialog"]')).toBeNull()
  }
})

it('keeps the task when a start fails', async () => {
  server.use(
    http.get(url('/agent-starts/:id'), () =>
      HttpResponse.json({
        id: 's',
        task: 'Add docs',
        agent: 'opencode',
        phase: 'repository',
        error: 'No such repository',
      }),
    ),
  )
  await open(RoutePath.AGENTS)
  await until(() => expect(button('Account: ChatGPT')).toBeTruthy())
  await type('Task', 'Add docs')
  await click('Start')
  await sees('No such repository')
  await click('Edit and try again')
  expect(field('Task')).toBe('Add docs')
})

it('answers an approval and carries on', async () => {
  await open(OPENCODE)
  await sees('Allow this command?')
  await click('Allow once')
  await until(() => expect(page()).not.toContain('Allow this command?'))
  await sees('Working')
})

async function openPicker(picker: string) {
  await until(() => expect(button(picker), picker).toBeTruthy())
  await act(async () => button(picker)?.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true })))
}
async function pick(picker: string, option: string) {
  await openPicker(picker)
  const find = () => [...document.querySelectorAll<HTMLElement>('[role="menuitem"]')].find((e) => nameOf(e) === option)
  await until(() => expect(find(), option).toBeTruthy())
  await act(async () => find()?.click())
}

it('keeps a keyboard target when the account menu opens by pointer', async () => {
  await open(RoutePath.AGENTS)
  await until(() => expect(button('Account: ChatGPT')).toBeTruthy())
  const down = new MouseEvent('pointerdown', { bubbles: true, cancelable: true, button: 0 })
  await act(async () => button('Account: ChatGPT')?.dispatchEvent(down))
  const menu = document.querySelector<HTMLElement>('[role="menu"]')
  expect(menu).toBeTruthy()
  expect(menu?.tabIndex).toBe(0)
})

it('takes a message while an approval waits', async () => {
  await open(OPENCODE)
  await until(() => expect(button('Allow once')).toBeTruthy())
  await type('Message', 'Use the staging table instead')
  await click('Queue')
  await until(() =>
    expect(document.querySelector('[aria-label="Queued messages"]')?.textContent).toContain('Use the staging table'),
  )
  expect(button('Allow once')).toBeTruthy()
})

it.each([
  ['Edit message', 'Then add docs\n\nAnd tests'],
  ['Remove message', 'And tests'],
])('retires a newly queued reply after %s', async (control, draft) => {
  await open(OPENCODE)
  await sees('Allow this command?')
  await type('Message', 'Then add docs')
  await click('Queue')
  await until(() => expect(button(control)).toHaveProperty('disabled', false))
  await type('Message', 'And tests')
  await click(control)
  await until(() => expect(client.isMutating()).toBe(0))
  await until(() => expect(field('Message')).toBe(draft))
  expect(document.querySelector('[aria-label="Queued messages"]')?.textContent).toBeUndefined()
})

it('starts Codex with its own name for the chosen model', async () => {
  let asked: unknown
  server.use(
    http.post(url('/agent-starts'), async ({ request }) => {
      asked = await request.json()
      return HttpResponse.json({}, { status: 503 })
    }),
  )
  await open(RoutePath.AGENTS)
  await pick('Model: gpt-6.2', 'gpt-6.2-mini')
  await pick('Agent: OpenCode', 'Codex')
  await until(() => expect(button('Model: gpt-6.2-mini')).toBeTruthy())
  await type('Task', 'Add docs')
  await click('Start')
  await until(() => expect(asked).toMatchObject({ agent: 'codex', account: 'chatgpt', model: 'gpt-6.2-mini' }))
  await until(() => expect(document.querySelector('[role="alert"]')).toBeTruthy())
  await pick('Agent: Codex', 'OpenCode')
  await until(() => expect(document.querySelector('[role="alert"]')).toBeNull())
})

it.each(['none', 'expired'])(
  'offers dashboard sign-in before Codex CLI with an empty task (%s)',
  async (status) => {
    const sent = interceptStarts()
    const chatgpt = { provider: 'chatgpt', status, models: { codex: ['gpt-6.2'] } }
    const items = [{ provider: 'codex-cli', status: 'in_box', models: {} }, chatgpt]
    server.use(
      http.get(url('/agent-accounts'), () => HttpResponse.json({ items })),
      http.post(url('/agent-accounts/chatgpt/connect'), () => {
        chatgpt.status = 'connected'
        chatgpt.models = { codex: ['gpt-6.2-mini'] }
        return HttpResponse.json({ url: 'https://provider.test/approve' })
      }),
    )
    await open(RoutePath.AGENTS)
    await pick('Agent: OpenCode', 'Codex')
    expect(button('Account: ChatGPT')).toBeTruthy()
    expect(document.querySelector('[aria-label^="Model:"]')).toBeNull()
    await click(status === 'none' ? 'Connect ChatGPT' : 'Sign in to ChatGPT')
    await sees('Connected.')
    await act(() => delay(1200))
    await until(() => expect(document.querySelector('[role="dialog"]')).toBeNull())
    expect(button('Model: gpt-6.2-mini')).toBeTruthy()
    expect(button('Start')).toHaveProperty('disabled', true)
    expect(inputFor('Open in terminal').checked).toBe(false)
    expect(sent).toEqual([])
  },
  10_000,
)

it('opens Codex CLI without a task or credentials when dashboard sign-in is unavailable', async () => {
  const sent = interceptStarts()
  const items = [
    { provider: 'chatgpt', status: 'unavailable', models: {} },
    { provider: 'openai', status: 'none', models: {} },
    { provider: 'codex-cli', status: 'in_box', models: {} },
  ]
  server.use(http.get(url('/agent-accounts'), () => HttpResponse.json({ items })))
  await open(RoutePath.AGENTS)
  await until(() => expect(button('Account: Connect OpenAI key')).toBeTruthy())
  await pick('Agent: OpenCode', 'Codex')
  await sees('Sign in with Device Code')
  expect(button('Account: ChatGPT in terminal')).toBeTruthy()
  expect(page()).toContain('clears your sign-in and chat history')
  expect(document.querySelector('[aria-label^="Model:"]')).toBeNull()
  await click('Open')
  await until(() => expect(sent).toEqual([['/v1/org-1/agent-starts/terminal', { agent: 'codex' }, true]]))
})

const standaloneCodex = 'ChatGPT in Codex CLI (separate sign-in)'
const toggleTerminal = () => act(async () => inputFor('Open in terminal').click())

it('opens a Codex terminal with the selected ChatGPT model and no task', async () => {
  const sent = interceptStarts()
  await open(RoutePath.AGENTS)
  await pick('Agent: OpenCode', 'Codex')
  await pick('Model: gpt-6.2-codex', 'gpt-6.2-mini')
  await toggleTerminal()
  expect(page()).toContain('Model usage · Personal · ChatGPT')
  expect(page()).not.toContain('Sign in with Device Code')
  await click('Open')
  await until(() =>
    expect(sent).toEqual([
      ['/v1/org-1/agent-starts/terminal', { agent: 'codex', account: 'chatgpt', model: 'gpt-6.2-mini' }, true],
    ]),
  )
})

it('keeps the linked Codex terminal, task, repository and model when editing a failed start', async () => {
  const sent = interceptStarts()
  server.use(
    http.get(url('/agent-starts/:id'), () =>
      HttpResponse.json({
        id: 'unused',
        agent: 'codex',
        task: 'Explain the build',
        phase: 'repository',
        error: 'No such repository',
      }),
    ),
  )
  await open(RoutePath.AGENTS)
  await pick('Agent: OpenCode', 'Codex')
  await toggleTerminal()
  await pick('Model: gpt-6.2-codex', 'gpt-6.2-mini')
  await type('Task', 'Explain the build')
  await click('Repository: No repository')
  await enterValue('Public GitHub repository', 'octocat/hello')
  await click('Use')
  await click('Open')
  await sees('No such repository')
  await click('Edit and try again')
  await until(() => expect(button('Model: gpt-6.2-mini')).toBeTruthy())
  expect(inputFor('Open in terminal').checked).toBe(true)
  expect(button('Repository: octocat/hello')).toBeTruthy()
  expect(field('Task')).toBe('Explain the build')
  expect(sent).toEqual([
    [
      '/v1/org-1/agent-starts/terminal',
      {
        agent: 'codex',
        account: 'chatgpt',
        model: 'gpt-6.2-mini',
        task: 'Explain the build',
        repository: 'octocat/hello',
      },
      true,
    ],
  ])
})

it('retries a Codex terminal with the same key but starts chat with a different one', async () => {
  const keys: (string | null)[] = []
  server.use(
    http.post(url('/agent-starts*'), ({ request }) => {
      keys.push(request.headers.get('Idempotency-Key'))
      return HttpResponse.error()
    }),
  )
  await open(RoutePath.AGENTS)
  await pick('Agent: OpenCode', 'Codex')
  await type('Task', 'Explain the build')
  await toggleTerminal()
  for (const count of [1, 2]) {
    await click('Open')
    await until(() => expect(keys).toHaveLength(count))
    await sees('No answer from the server. Press Open again.')
  }
  await toggleTerminal()
  await click('Start')
  await until(() => expect(keys).toHaveLength(3))
  expect(keys[0]).toBeTruthy()
  expect(keys[1]).toBe(keys[0])
  expect(keys[2]).not.toBe(keys[0])
})

it('blocks a linked Codex start when the model or terminal disappears', async () => {
  const items = [
    { provider: 'chatgpt', status: 'connected', models: { codex: ['gpt-6.2', 'gpt-6.2-mini'] } },
    { provider: 'codex-cli', status: 'in_box', models: {} },
  ]
  server.use(http.get(url('/agent-accounts'), () => HttpResponse.json({ items })))
  await open(RoutePath.AGENTS)
  await pick('Agent: OpenCode', 'Codex')
  await type('Task', 'Explain the build')
  await toggleTerminal()
  items[0].models.codex?.shift()
  await act(() => client.refetchQueries())
  await sees('The selected model is unavailable.')
  expect(button('Open')).toHaveProperty('disabled', true)
  await pick('Model: gpt-6.2-mini', 'gpt-6.2-mini')
  expect(button('Open')).toHaveProperty('disabled', false)
  items.pop()
  await act(() => client.refetchQueries())
  await sees('The terminal is unavailable.')
  expect(button('Open')).toHaveProperty('disabled', true)
  await toggleTerminal()
  expect(button('Start')).toHaveProperty('disabled', false)
})

it('switches between a connected ChatGPT account and Codex CLI without losing the task or model', async () => {
  const sent = interceptStarts()
  await open(RoutePath.AGENTS)
  await pick('Agent: OpenCode', 'Codex')
  await pick('Model: gpt-6.2-codex', 'gpt-6.2-mini')
  await type('Task', 'Review the build')
  await toggleTerminal()
  await pick('Account: ChatGPT', standaloneCodex)
  expect(document.querySelector('[aria-label^="Model:"]')).toBeNull()
  expect(button('Open')).toBeTruthy()
  await pick('Account: ChatGPT in terminal', 'ChatGPT subscription')
  expect(inputFor('Open in terminal').checked).toBe(false)
  expect(button('Model: gpt-6.2-mini')).toBeTruthy()
  expect(page()).not.toContain('Sign in with Device Code')
  await click('Start')
  await until(() =>
    expect(sent).toEqual([
      [
        '/v1/org-1/agent-starts',
        { agent: 'codex', account: 'chatgpt', task: 'Review the build', model: 'gpt-6.2-mini' },
        true,
      ],
    ]),
  )
})

it('keeps the default key first and sends only the task and repository when switching to Codex CLI', async () => {
  const sent = interceptStarts()
  const items = [
    { provider: 'codex-cli', status: 'in_box', models: {} },
    { ...namedKey, provider: 'openai', models: { codex: ['gpt-6.2-mini'] } },
  ]
  server.use(http.get(url('/agent-accounts'), () => HttpResponse.json({ items })))
  await open(RoutePath.AGENTS)
  await pick('Agent: OpenCode', 'Codex')
  await type('Task', 'Explain the build')
  await click('Repository: No repository')
  await enterValue('Public GitHub repository', 'octocat/hello')
  await click('Use')
  expect(page()).not.toContain('Open in terminal')
  await pick('Account: Platform', standaloneCodex)
  await click('Open')
  await until(() =>
    expect(sent).toEqual([
      [
        '/v1/org-1/agent-starts/terminal',
        { agent: 'codex', task: 'Explain the build', repository: 'octocat/hello' },
        true,
      ],
    ]),
  )
})

it('hides Codex CLI when the server does not offer it', async () => {
  const items = [{ provider: 'openai', status: 'none', models: {} }]
  server.use(http.get(url('/agent-accounts'), () => HttpResponse.json({ items })))
  await open(RoutePath.AGENTS)
  await pick('Agent: OpenCode', 'Codex')
  await openPicker('Account: Connect OpenAI key')
  await sees('OpenAI API key')
  expect(page()).not.toContain('ChatGPT in Codex CLI')
  expect(button('Open')).toBeUndefined()
})

it('adds a message to the running turn of an agent that has no queue', async () => {
  const calls: string[] = []
  server.events.on('request:start', ({ request }) => {
    if (request.method === 'POST') calls.push(new URL(request.url).pathname.split('/').at(-1) ?? '')
  })
  await open('/dashboard/agents/mock-box-running/codex_mockretry')
  await until(() => expect(button('Send')).toBeTruthy())
  await type('Message', 'Then add docs')
  await click('Send')
  await until(() => expect(button('Send now')).toBeTruthy())
  expect(button('Queue')).toBeUndefined()
  await type('Message', 'In English')
  await click('Send now')
  await until(() => expect(calls).toEqual(['turns', 'steer']))
  server.events.removeAllListeners()
})

it('keeps a sent message on screen until the agent has saved it', async () => {
  const turns: MockTurn[] = [{ id: 'old', status: 'completed', items: [said('old', 'Hello')] }]
  const turn: MockTurn = { id: 'new', status: 'running', items: [] }
  server.use(
    ...serveSaved(() => ({ turns })),
    http.post(url('/boxes/:box/agents/:agent/turns'), () => {
      turns.push(turn)
      return HttpResponse.json({ id: 'new' })
    }),
  )
  await open('/dashboard/agents/mock-box-running/codex_mockretry')
  await until(() => expect(button('Send')).toBeTruthy())
  await type('Message', 'Add docs')
  await click('Send')
  await sees('Working…')
  const shown = () => page().split('Add docs').length - 1
  for (let i = 0; i < 10; i++) {
    await act(() => delay(50))
    expect(shown()).toBe(1)
  }
  turn.items.push(said('new', 'Add docs'), wrote('new', 'Docs added'))
  turn.status = 'completed'
  await until(() => expect(page()).toContain('Docs added'), 6000)
  expect(shown()).toBe(1)
  await until(() => expect(page()).not.toContain('Working…'), 6000)
}, 15000)

it('shows a finished step that no event announced', async () => {
  const items = [said('t', 'Add docs')]
  server.use(...serveSaved(() => ({ turns: [{ id: 't', status: 'running', items }] })))
  await open('/dashboard/agents/mock-box-running/codex_mockretry')
  await sees('Add docs')
  await sees('Working…')
  await act(() => delay(500))
  const tool = {
    name: 'shell',
    title: null,
    input: { command: "/bin/bash -lc 'make docs'" },
    output: null,
    changes: [],
  }
  items.push(item('t', 'tool_call', { tool }))
  await until(() => expect(page()).toContain('make docs'), 3000)
})

it('shows a file an agent links to as its name, not as a link', async () => {
  const text = 'Added [stats.py](/workspace/stats.py), see [docs](https://example.com/docs).'
  server.use(...serveSaved(() => ({ turns: [{ id: 't', status: 'completed', items: [wrote('t', text)] }] })))
  await open('/dashboard/agents/mock-box-running/codex_mockretry')
  await sees('Added stats.py, see docs.')
  const links = [...document.querySelectorAll('[aria-label="Conversation"] a')].map((a) => a.getAttribute('href'))
  expect(links).toEqual(['https://example.com/docs'])
})

it('shows what an agent wrote without running or loading any of it', async () => {
  const text = [
    'Before <script>window.hacked = 1</script><img src="https://evil.test/a.png" onerror="window.hacked = 1"> after',
    '![chart](https://evil.test/b.png)',
    '[run](javascript:window.hacked=1) [data](data:text/html,x)',
    '<iframe src="https://evil.test"></iframe>',
  ].join('\n\n')
  server.use(...serveSaved(() => ({ turns: [{ id: 't', status: 'completed', items: [wrote('t', text)] }] })))
  await open('/dashboard/agents/mock-box-running/codex_mockretry')
  await sees('chart')
  const conversation = document.querySelector('[aria-label="Conversation"]')
  expect(conversation?.querySelectorAll('script, img, iframe, a[href]')).toHaveLength(0)
  expect(conversation?.innerHTML).not.toContain('evil.test')
  expect(window).not.toHaveProperty('hacked')
})

it.each([
  ['the answer got lost', () => HttpResponse.error(), true],
  ['a gateway gave up', () => new HttpResponse(null, { status: 504 }), true],
  ['the server refused', () => HttpResponse.json({ message: 'No room' }, { status: 409 }), false],
])('starts one agent for one request when %s and the person tries again', async (_, answer, same) => {
  const keys: (string | null)[] = []
  server.use(
    http.post(url('/agent-starts'), ({ request }) => {
      keys.push(request.headers.get('Idempotency-Key'))
      return answer()
    }),
  )
  await open(RoutePath.AGENTS)
  await until(() => expect(button('Account: ChatGPT')).toBeTruthy())
  await type('Task', 'Add docs')
  for (const count of [1, 2]) {
    await click('Start')
    await until(() => expect(keys).toHaveLength(count))
    await until(() => expect(button('Start')).toHaveProperty('disabled', false))
    await sees(same ? 'No answer from the server. Press Start again.' : 'status code 409')
  }
  // Another task is another start, whatever became of the last one.
  await type('Task', 'Add tests')
  await click('Start')
  await until(() => expect(keys).toHaveLength(3))
  expect(keys[0]).toMatch(/^[0-9a-f-]{36}$/)
  expect(keys[1] === keys[0]).toBe(same)
  expect(keys[2]).not.toBe(keys[1])
})

it('stays on Agent accounts when an earlier start completes', async () => {
  const start = Promise.withResolvers<void>()
  server.use(
    http.post(url('/agent-starts'), async () => {
      await start.promise
      return HttpResponse.json({ id: 'earlier-start' })
    }),
  )
  await open(RoutePath.AGENTS)
  await type('Task', 'Fix the tests')
  await click('Start')
  await until(() => expect(document.querySelector('textarea')?.readOnly).toBe(true))
  await click('Agent accounts')
  expect(where()).toBe(RoutePath.AGENT_ACCOUNTS)
  start.resolve()
  await until(() => expect(client.isMutating()).toBe(0))
  expect(where()).toBe(RoutePath.AGENT_ACCOUNTS)
})

it('keeps the task when the server cannot start agents yet', async () => {
  const start = Promise.withResolvers<void>()
  server.use(
    http.post(url('/agent-starts'), async () => {
      await start.promise
      return HttpResponse.json({ message: 'Not Found' }, { status: 404 })
    }),
  )
  await open(RoutePath.AGENTS)
  await type('Task', 'Fix the tests')
  await click('Start')
  await until(() => expect(document.querySelector('textarea')?.readOnly).toBe(true))
  start.resolve()
  await until(() => expect(document.querySelector('[role="alert"]')).toBeTruthy())
  expect(document.querySelector('textarea')?.readOnly).toBe(false)
  expect(document.querySelector('textarea')?.value).toBe('Fix the tests')
})

it('carries on with a start after a reload', async () => {
  let phase = 'repository'
  server.use(
    http.get(url('/agent-starts/:id'), () =>
      HttpResponse.json({ id: 's', task: 'Fix the tests', agent: 'opencode', phase }),
    ),
  )
  await open(RoutePath.AGENT_START.replace(':startId', 's'))
  await sees('Getting the repository…')
  await sees('Fix the tests')
  phase = 'agent'
  await until(() => expect(page()).not.toContain('Getting the repository…'))
})

/** Serves one agent as `state` describes it, and returns every change the page asks for. */
function serveAgent({
  box = 'started',
  status = 'running',
  requests = [] as AgentRequest[],
  queue = [] as { id: string; text: string }[],
  account = undefined as string | undefined,
  revoked = false,
  provider = 'opencode',
}) {
  const calls: [string, unknown][] = []
  const items = [said('t', 'Go')]
  server.use(
    http.get(url('/agents'), () =>
      HttpResponse.json({
        items: [
          {
            box_id: 'b',
            box_name: 'quiet-fox',
            box_state: box,
            agent_id: 'a',
            provider,
            title: 'Docs',
            account,
            key_revoked: revoked,
          },
        ],
      }),
    ),
    ...serveSaved(() => ({ turns: [{ id: 't', status, items }], queue, requests }), '/boxes/b/agents/a'),
    http.get(url('/boxes/b/agents/a/events'), () => new HttpResponse(new ReadableStream())),
    http.post(url('/boxes/b/*'), async ({ request }) => {
      const body = await request.text()
      calls.push([new URL(request.url).pathname.replace('/v1/org-1/boxes/b', ''), body ? JSON.parse(body) : undefined])
      return HttpResponse.json({})
    }),
  )
  return calls
}
const AGENT = '/dashboard/agents/b/a'

it('stops the turn that is running', async () => {
  const asked = serveAgent({})
  await open(AGENT)
  await click('Stop')
  await until(() => expect(asked).toEqual([['/agents/a/turns/t/interrupt', undefined]]))
  expect(button('Stopping…')).toHaveProperty('disabled', true)
})

const press = (key: string, held: KeyboardEventInit = {}) =>
  act(async () =>
    document
      .querySelector('textarea[aria-label="Message"]')
      ?.dispatchEvent(new KeyboardEvent('keydown', { key, bubbles: true, cancelable: true, ...held })),
  )

it.each(['opencode', 'codex'])('sends %s nothing for the turn before the one a message starts', async (provider) => {
  localStorage.setItem(LocalStorageKey.AgentFollowUps, 'steer')
  const asked = serveAgent({ status: 'completed', provider })
  await open(AGENT)
  await until(() => expect(button('Send')).toBeTruthy())
  await type('Message', 'Then add docs')
  await click('Send')
  await until(() => expect(button('Stop')).toHaveProperty('disabled', true))
  await type('Message', 'In English')
  expect(button('Send now')).toHaveProperty('disabled', true)
  await press('Escape')
  if (provider === 'codex') await press('Enter')
  await act(() => delay(100))
  expect(asked).toEqual([['/agents/a/turns', { text: 'Then add docs' }]])
  expect(field('Message')).toBe('In English')
})

it('cannot stop or steer an agent before it has read the turn', async () => {
  const asked = serveAgent({ provider: 'codex' })
  let reads = 0
  server.use(
    http.get(url('/boxes/b/agents/a/state'), async () => {
      // The list reads it first. The page of the agent then reads it again.
      if (reads++) await delay('infinite')
      return HttpResponse.json({ status: 'busy', active_turn_id: 't', queued_turn_ids: [], requests: [] })
    }),
  )
  await open(AGENT)
  await until(() => expect(button('Stop')).toHaveProperty('disabled', true))
  await type('Message', 'In English')
  expect(button('Send now')).toHaveProperty('disabled', true)
  await press('Escape')
  await press('Enter')
  await act(() => delay(100))
  expect(asked).toEqual([])
})

it('keeps the pending reply when a different turn has identical text', async () => {
  const queue: { id: string; text: string }[] = []
  serveAgent({ queue })
  server.use(
    http.post(url('/boxes/b/agents/a/turns'), () => {
      queue.push({ id: 'other', text: 'Repeat' })
      return HttpResponse.json({ id: 'mine' })
    }),
  )
  await open(AGENT)
  await until(() => expect(button('Queue')).toBeTruthy())
  await type('Message', 'Repeat')
  await click('Queue')
  await until(() => expect(button('Edit message')).toBeTruthy())
  const rows = () => document.querySelectorAll('[aria-label="Queued messages"] li')
  expect(rows()).toHaveLength(2)
  expect(rows()[1].querySelector('button')?.disabled).toBe(true)
  queue.push({ id: 'mine', text: 'Repeat' })
  await act(() => client.invalidateQueries())
  await until(() => expect(rows()[1]?.querySelector('button')?.disabled).toBe(false))
  expect(rows()).toHaveLength(2)
})

it.each(['running', 'queued'])('remembers a %s turn that disappeared before the send response', async (status) => {
  const answer = Promise.withResolvers<void>()
  const turns: MockTurn[] = [{ id: 't', status: 'running', items: [said('t', 'Go')] }]
  const queue: { id: string; text: string }[] = []
  serveAgent({})
  server.use(
    ...serveSaved(() => ({ turns, queue }), '/boxes/b/agents/a'),
    http.post(url('/boxes/b/agents/a/turns'), async () => {
      await answer.promise
      return HttpResponse.json({ id: 'm' })
    }),
    http.post(url('/boxes/b/agents/a/turns/m/remove'), () => {
      queue.pop()
      return HttpResponse.json({ id: 'm', status: 'removed' })
    }),
  )
  await open(AGENT)
  await until(() => expect(button('Queue')).toBeTruthy())
  await type('Message', 'Then add docs')
  await click('Queue')
  await until(() => expect(button('Remove message')).toHaveProperty('disabled', true))
  if (status === 'queued') queue.push({ id: 'm', text: 'Then add docs' })
  else turns[0] = { id: 'm', status: 'running', items: [said('m', 'Then add docs')] }
  await act(() => client.invalidateQueries())
  if (status === 'queued') {
    await click('Edit message')
    await until(() => expect(field('Message')).toBe('Then add docs'))
  } else {
    await until(() => expect(button('Remove message')).toBeUndefined())
    turns[0] = { id: 'other', status: 'running', items: [said('other', 'Next task')] }
    await act(() => client.invalidateQueries())
    await sees('Next task')
  }
  answer.resolve()
  await until(() => expect(client.isMutating()).toBe(0))
  await act(() => client.invalidateQueries())
  expect(document.querySelector('[aria-label="Queued messages"]')?.textContent).toBeUndefined()
})

it('keeps the newer pending reply when an earlier send fails', async () => {
  const first = Promise.withResolvers<void>()
  serveAgent({})
  let calls = 0
  server.use(
    http.post(url('/boxes/b/agents/a/turns'), async () => {
      if (++calls === 2) return HttpResponse.json({ id: 'later' })
      await first.promise
      return HttpResponse.json({}, { status: 504 })
    }),
  )
  await open(AGENT)
  await until(() => expect(button('Queue')).toBeTruthy())
  for (const text of ['First reply', 'Second reply']) {
    await type('Message', text)
    await click('Queue')
    await until(() => expect(field('Message')).toBe(''))
  }
  await until(() => expect(calls).toBe(2))
  first.resolve()
  await until(() => expect(field('Message')).toBe('First reply'))
  expect(document.querySelector('[aria-label="Queued messages"]')?.textContent ?? '').toContain('Second reply')
})

it('moves a queued message into the running turn', async () => {
  const asked = serveAgent({ queue: [{ id: 'm1', text: 'Then add docs' }] })
  await open(AGENT)
  await sees('Then add docs')
  await click('Send now')
  await until(() => expect(asked).toEqual([['/agents/a/turns/m1/promote', undefined]]))
})

it.each([
  ['Edit message', 'Then add docs\n\nAnd tests'],
  ['Remove message', 'And tests'],
])('takes a queued message back with %s', async (control, left) => {
  const queue = [{ id: 'm1', text: 'Then add docs' }]
  const asked = serveAgent({ queue })
  server.use(
    http.post(url('/boxes/b/agents/a/turns/m1/remove'), () => {
      queue.pop()
      return HttpResponse.json({ id: 'm1', status: 'removed' })
    }),
  )
  await open(AGENT)
  await sees('Then add docs')
  await type('Message', 'And tests')
  await click(control)
  await until(() => expect(document.querySelector('[aria-label="Queued messages"]')).toBeNull())
  await until(() => expect(field('Message')).toBe(left))
  expect(document.activeElement).toBe(document.querySelector('textarea[aria-label="Message"]'))
  expect(asked).toEqual([])
})

it.each([
  [409, 'status code 409'],
  [404, 'Messages cannot be taken back in this Box yet.'],
])('leaves a message with the agent when taking it back answers %s', async (status, says) => {
  serveAgent({ queue: [{ id: 'm1', text: 'Then add docs' }] })
  server.use(http.post(url('/boxes/b/agents/a/turns/m1/remove'), () => HttpResponse.json({}, { status })))
  await open(AGENT)
  await sees('Then add docs')
  await click('Edit message')
  await until(() => expect(document.querySelector('[role="alert"]')?.textContent).toContain(says))
  expect(field('Message')).toBe('')
})

it.each([
  ['neither waits nor started', [], 'Then add docs'],
  ['still waits', [{ id: 'm1', text: 'Then add docs' }], ''],
])('after a lost answer, looks for the message: it %s', async (_, after, left) => {
  let queue = [{ id: 'm1', text: 'Then add docs' }]
  serveAgent({})
  server.use(
    ...serveSaved(
      () => ({ turns: [{ id: 't', status: 'running', items: [said('t', 'Go')] }], queue }),
      '/boxes/b/agents/a',
    ),
    http.post(url('/boxes/b/agents/a/turns/m1/remove'), () => {
      queue = after
      return HttpResponse.json({}, { status: 504 })
    }),
  )
  await open(AGENT)
  await sees('Then add docs')
  await click('Edit message')
  if (left) await until(() => expect(field('Message')).toBe(left))
  else await until(() => expect(document.querySelector('[role="alert"]')).toBeTruthy())
  expect(field('Message')).toBe(left)
  expect(!!button('Edit message')).toBe(!left)
})

it('avoids idle actions when agent state is unavailable', async () => {
  serveAgent({})
  server.use(http.get(url('/boxes/b/agents/a/state'), () => new HttpResponse(null, { status: 503 })))
  await open(AGENT)
  await until(() => expect(client.getQueryState(['agent', 'org-1', 'a', 'state'])?.status).toBe('error'))
  expect(page()).not.toContain('Idle')
  expect(page()).toContain('Status unavailable')
  await type('Message', 'Do more work')
  expect(button('Send')).toHaveProperty('disabled', true)
})

it('locks queued messages until a failed agent status read recovers', async () => {
  const asked = serveAgent({ queue: [{ id: 'm1', text: 'Then add docs' }] })
  const retry = Promise.withResolvers<void>()
  let reads = 0
  server.use(
    http.get(url('/boxes/b/agents/a/state'), async () => {
      // The list succeeds, the detail read fails, then the retry waits.
      if (++reads === 2) return new HttpResponse(null, { status: 503 })
      if (reads > 2) await retry.promise
    }),
  )
  await open(AGENT)
  await sees('Then add docs')
  const check = (disabled: boolean) => {
    for (const name of ['Send now', 'Edit message', 'Remove message'])
      expect(button(name), name).toHaveProperty('disabled', disabled)
  }
  await until(() => check(true))
  await click('Retry status')
  await until(() => expect(reads).toBe(3))
  check(true)
  retry.resolve()
  await until(() => check(false))
  await click('Send now')
  await until(() => expect(asked).toEqual([['/agents/a/turns/m1/promote', undefined]]))
})

it('shows an agent that was stopped with messages waiting as idle, and starts it again', async () => {
  const queue = [{ id: 'm1', text: 'Then add docs' }]
  const asked = serveAgent({ status: 'cancelled', queue })
  await open(AGENT)
  await sees('Waiting')
  await until(() => expect(button('Send')).toBeTruthy())
  expect(page()).toContain('Idle')
  expect(button('Stop')).toBeUndefined()
  await click('Send now')
  await until(() => expect(asked).toEqual([['/agents/a/turns/m1/promote', undefined]]))
})

it('does not take a message that was just sent for one that waits after a stop', async () => {
  serveAgent({ status: 'cancelled' })
  let reads = 0
  const waits = { status: 'busy', active_turn_id: null, queued_turn_ids: ['m1'], requests: [] }
  server.use(
    http.get(url('/boxes/b/agents/a/state'), () =>
      HttpResponse.json(reads++ % 2 ? { ...waits, active_turn_id: 'm1', queued_turn_ids: [] } : waits),
    ),
  )
  await open(AGENT)
  await until(() => expect(button('Stop')).toBeTruthy())
  expect(page()).not.toContain('Idle')
})

it.each([
  ['queue', {}, 'turns'],
  ['queue', { altKey: true }, 'steer'],
  ['steer', {}, 'steer'],
  ['steer', { altKey: true }, 'turns'],
])('with Enter set to %s, %o asks for %s', async (choice, held, path) => {
  localStorage.setItem(LocalStorageKey.AgentFollowUps, choice)
  const asked = serveAgent({})
  await open(AGENT)
  await until(() => expect(button('Stop')).toHaveProperty('disabled', false))
  await type('Message', 'In English')
  await press('Enter', held)
  await until(() => expect(asked).toHaveLength(1))
  expect(asked[0]).toEqual([path === 'steer' ? '/agents/a/turns/t/steer' : '/agents/a/turns', { text: 'In English' }])
})

/** Records each upload, and answers it with `status`. */
function takeUploads(status = 204) {
  const uploads: { path: string; content: string }[] = []
  server.use(
    http.put(url('/boxes/b/files'), async ({ request }) => {
      const archive = new TextDecoder().decode(await request.arrayBuffer())
      uploads.push({
        path: new URL(request.url).searchParams.get('path') ?? '',
        content: archive.slice(512, 512 + parseInt(archive.slice(124, 135), 8)),
      })
      return new HttpResponse(null, { status })
    }),
  )
  return uploads
}
/** Drops or pastes files, with what the clipboard holds beside them. Returns whether the page left it to the browser. */
const give = (event: 'drop' | 'paste', files: File[], beside: Record<string, string> = {}) =>
  act(async () => {
    const at = document.querySelector('textarea[aria-label="Message"]')
    const from = event === 'drop' ? 'dataTransfer' : 'clipboardData'
    const data = { files, getData: (type: string) => beside[type] ?? '' }
    return at?.dispatchEvent(Object.assign(new Event(event, { bubbles: true, cancelable: true }), { [from]: data }))
  })

it.each(['drop', 'paste'] as const)('puts files in the Box after a %s, and their paths in the message', async (way) => {
  const asked = serveAgent({ status: 'completed' })
  const uploads = takeUploads()
  await open(AGENT)
  await until(() => expect(button('Send')).toBeTruthy())
  await type('Message', 'Match these')
  await give(way, [new File(['one'], 'shot.png'), new File(['two'], 'shot.png')])
  await click('Send')
  await until(() => expect(asked).toHaveLength(1))
  expect(uploads.map(({ content }) => content)).toEqual(['one', 'two'])
  const paths = uploads.map(({ path }) => path)
  expect(paths[0]).toMatch(/^\/home\/boxlite\/uploads\/[0-9a-f]{8}\/shot\.png$/)
  expect(paths[1]).toBe(paths[0].replace('shot.png', 'shot-2.png'))
  expect(asked[0]).toEqual([
    '/agents/a/turns',
    { text: `Match these\n\nAttached files:\n- ${paths[0]}\n- ${paths[1]}` },
  ])
  expect(button('Remove shot.png')).toBeUndefined()
})

it.each([
  ['spreadsheet cells as text', { 'text/plain': '1\t2', 'text/html': '<table></table>' }, false],
  ['a copied file, whose name comes as text', { 'text/plain': 'shot.png' }, true],
  ['a copied picture, which comes with its tag', { 'text/html': '<img>' }, true],
])('pastes %s', async (_, beside, attaches) => {
  serveAgent({ status: 'completed' })
  await open(AGENT)
  await until(() => expect(button('Send')).toBeTruthy())
  expect(await give('paste', [new File(['one'], 'shot.png')], beside)).toBe(!attaches)
  expect(!!button('Remove shot.png')).toBe(attaches)
})

it('sends a file without any text', async () => {
  const asked = serveAgent({ status: 'completed' })
  const [uploads] = [takeUploads()]
  await open(AGENT)
  await until(() => expect(button('Send')).toHaveProperty('disabled', true))
  await give('drop', [new File(['one'], 'shot.png')])
  await press('Enter')
  await until(() => expect(asked).toEqual([['/agents/a/turns', { text: 'Attached files:\n- ' + uploads[0]?.path }]]))
})

it('keeps the message and its files when an upload fails', async () => {
  const asked = serveAgent({ status: 'completed' })
  takeUploads(500)
  await open(AGENT)
  await until(() => expect(button('Send')).toBeTruthy())
  await type('Message', 'Match this')
  await give('drop', [new File(['one'], 'shot.png')])
  await click('Send')
  await until(() => expect(button('Remove shot.png')).toBeTruthy())
  expect(field('Message')).toBe('Match this')
  expect(asked).toEqual([])
})

const files = (count: number) => Array.from({ length: count }, (_, i) => new File(['x'], `${i}.txt`))
const attached = () => document.querySelectorAll('[aria-label="Attached files"] li').length

it('does not send more files than a message takes after a failed upload returned some', async () => {
  serveAgent({ status: 'completed' })
  let uploads = 0
  let fail = () => {}
  const failed = new Promise<void>((resolve) => (fail = resolve))
  server.use(
    http.put(url('/boxes/b/files'), async () => {
      uploads++
      await failed
      return new HttpResponse(null, { status: 500 })
    }),
  )
  await open(AGENT)
  await until(() => expect(button('Send')).toBeTruthy())
  await give('drop', files(10))
  await click('Send')
  await until(() => expect(uploads).toBe(1))
  await give('drop', files(1))
  fail()
  await until(() => expect(attached()).toBe(11))
  await click('Send')
  await sees('A message takes up to 10 files of 20 MB each.')
  expect(attached()).toBe(11)
  expect(uploads).toBe(1)
})

it('refuses more files than a message takes, and keeps the ones it has', async () => {
  serveAgent({ status: 'completed' })
  await open(AGENT)
  await until(() => expect(button('Send')).toBeTruthy())
  await give('drop', files(10))
  expect(attached()).toBe(10)
  await give('drop', files(1))
  await sees('A message takes up to 10 files of 20 MB each.')
  expect(attached()).toBe(10)
  await click('Remove 0.txt')
  const large = Object.defineProperty(new File([], 'large.bin'), 'size', { value: 20 * 1024 * 1024 + 1 })
  await give('drop', [large])
  await sees('A message takes up to 10 files of 20 MB each.')
  expect(attached()).toBe(9)
})

it.each([
  ['Allow once', true],
  ['Deny', false],
])('answers an approval with %s', async (choice, approved) => {
  const request = { id: 'per_1', kind: { type: 'permission', tool: 'shell', arguments: { resources: ['git push'] } } }
  const asked = serveAgent({ requests: [request] })
  await open(AGENT)
  await click(choice)
  const response = { type: 'permission', approved }
  await until(() => expect(asked).toEqual([['/agents/a/requests/per_1/respond', { response }]]))
})

it('answers an approval while the saved history cannot be read, then shows the history', async () => {
  const request = { id: 'per_1', kind: { type: 'permission', tool: 'shell', arguments: { resources: ['git push'] } } }
  const asked = serveAgent({ requests: [request] })
  let broken = true
  server.use(
    http.get(url('/boxes/b/agents/a/items'), () =>
      // Without an answer here the handler of serveAgent takes over.
      broken ? HttpResponse.json({ message: 'Not ready' }, { status: 502 }) : undefined,
    ),
  )
  await open(AGENT)
  await until(() => expect(document.querySelector('[role="alert"]')).toBeTruthy())
  broken = false
  await click('Allow once')
  const response = { type: 'permission', approved: true }
  await until(() => expect(asked).toEqual([['/agents/a/requests/per_1/respond', { response }]]))
  await until(() => expect(document.querySelector('[role="alert"]')).toBeNull())
  await sees('Go')
})

it('reads the saved history again when asked', async () => {
  serveAgent({ status: 'completed' })
  let reads = 0
  let broken = true
  server.use(
    http.get(url('/boxes/b/agents/a/items'), ({ request }) => {
      // The list reads one item.
      if (new URL(request.url).searchParams.get('pageSize') === '1') return
      reads++
      return broken ? HttpResponse.json({ message: 'Not ready' }, { status: 500 }) : undefined
    }),
  )
  await open(AGENT)
  await until(() => expect(button('Try again')).toBeTruthy())
  const before = reads
  broken = false
  await click('Try again')
  await sees('Go')
  expect(reads).toBe(before + 1)
  expect(button('Try again')).toBeUndefined()
})

it('does not offer to read the history of a Box that stopped', async () => {
  const failItems = () =>
    server.use(
      http.get(url('/boxes/b/agents/a/items'), () => HttpResponse.json({ message: 'Not ready' }, { status: 500 })),
    )
  serveAgent({ status: 'completed' })
  failItems()
  await open(AGENT)
  await until(() => expect(button('Try again')).toBeTruthy())
  serveAgent({ status: 'completed', box: 'stopped' })
  failItems()
  await act(async () => void client.invalidateQueries())
  await until(() => expect(button('Wake')).toBeTruthy())
  expect(button('Try again')).toBeUndefined()
})

it('answers a question with the choice under its own key', async () => {
  const schema = [{ key: 'q0', type: 'string', description: 'Which format?', options: [{ value: 'CSV' }] }]
  const asked = serveAgent({ requests: [{ id: 'frm_1', kind: { type: 'question', text: 'Which format?', schema } }] })
  await open(AGENT)
  await click('CSV')
  const response = { type: 'answer', text: 'CSV', data: { q0: 'CSV' } }
  await until(() => expect(asked).toEqual([['/agents/a/requests/frm_1/respond', { response }]]))
})

it('answers several questions together', async () => {
  const schema = [
    { key: 'q0', type: 'string', description: 'Which format?', options: [{ value: 'CSV' }, { value: 'JSON' }] },
    { key: 'q1', type: 'multiselect', description: 'Which parts?', options: [{ value: 'API' }, { value: 'UI' }] },
  ]
  const asked = serveAgent({ requests: [{ id: 'frm_1', kind: { type: 'question', text: 'Setup', schema } }] })
  await open(AGENT)
  await until(() => expect(button('Answer')).toHaveProperty('disabled', true))
  const choices = [...document.querySelectorAll<HTMLElement>('fieldset label')]
  for (const name of ['JSON', 'API', 'UI'])
    await act(async () => choices.find((label) => label.textContent === name)?.click())
  await click('Answer')
  const response = { type: 'answer', text: 'JSON, API, UI', data: { q0: 'JSON', q1: ['API', 'UI'] } }
  await until(() => expect(asked).toEqual([['/agents/a/requests/frm_1/respond', { response }]]))
})

it('wakes a sleeping Box when asked', async () => {
  const asked = serveAgent({ box: 'stopped' })
  await open(AGENT)
  await click('Wake')
  await until(() => expect(asked).toEqual([['/start', undefined]]))
})

it('wakes a sleeping Box before it sends a message', async () => {
  const asked = serveAgent({ box: 'stopped' })
  await open(AGENT)
  await until(() => expect(button('Send')).toBeTruthy())
  await type('Message', 'Then add docs')
  await click('Send')
  await until(() =>
    expect(asked).toEqual([
      ['/start', undefined],
      ['/agents/a/turns', { text: 'Then add docs' }],
    ]),
  )
})

it('does not wake a sleeping Box to look at its agent', async () => {
  const asked: string[] = []
  server.events.on('request:start', ({ request }) => void asked.push(new URL(request.url).pathname))
  server.use(
    http.get(url('/agents'), () =>
      HttpResponse.json({
        items: [
          { box_id: 'b', box_name: 'quiet-fox', box_state: 'stopped', agent_id: 'a', provider: 'codex', title: 'Docs' },
        ],
      }),
    ),
  )
  await open('/dashboard/agents/b/a')
  await sees('This Box is asleep.')
  await act(() => delay(300))
  server.events.removeAllListeners()
  expect(asked.filter((path) => path.includes('/boxes/b/'))).toEqual([])
})

it('shows a reply while the agent writes it, and once after it is saved', async () => {
  let write: (event: string, data: object) => void = () => {}
  const items = [said('t', 'Tell a story')]
  server.use(
    http.get(url('/agents'), () =>
      HttpResponse.json({
        items: [
          { box_id: 'b', box_name: 'quiet-fox', box_state: 'started', agent_id: 'a', provider: 'codex', title: 'Docs' },
        ],
      }),
    ),
    ...serveSaved(() => ({ turns: [{ id: 't', status: 'running', items }] })),
    http.get(url('/boxes/b/agents/a/events'), () => {
      const body = new ReadableStream<Uint8Array>({
        start(out) {
          write = (kind, data) =>
            out.enqueue(new TextEncoder().encode(`event: agent\ndata: ${JSON.stringify({ kind, data })}\n\n`))
          write('turn/started', {})
        },
      })
      return new HttpResponse(body, { headers: { 'Content-Type': 'text/event-stream' } })
    }),
  )
  await open('/dashboard/agents/b/a')
  await sees('Tell a story')
  const delta = (text: string) => act(async () => write('item/agentMessage/delta', { itemId: 'm', delta: text }))
  await delta('Once upon <img src=x> ')
  await sees('Once upon')
  await delta('a time.')
  await sees('a time.')
  expect(document.querySelector('[aria-label="Conversation"] img')).toBeNull()
  items.push(wrote('t', 'Once upon <img src=x> a time.'))
  await act(async () => write('turn/completed', {}))
  await act(() => delay(600))
  expect(page().split('a time.').length).toBe(2)
})

it('listens to an agent only while it works, so an open page does not keep the Box running', async () => {
  const turns: MockTurn[] = [{ id: 't1', status: 'completed', items: [wrote('t1', 'Ready')] }]
  const streams = new Set<Request>()
  server.use(
    http.get(url('/agents'), () =>
      HttpResponse.json({
        items: [
          { box_id: 'b', box_name: 'quiet-fox', box_state: 'started', agent_id: 'a', provider: 'codex', title: 'Docs' },
        ],
      }),
    ),
    ...serveSaved(() => ({ turns })),
    http.get(url('/boxes/b/agents/a/events'), ({ request }) => {
      streams.add(request)
      request.signal.addEventListener('abort', () => streams.delete(request))
      return new HttpResponse(new ReadableStream(), { headers: { 'Content-Type': 'text/event-stream' } })
    }),
    http.post(url('/boxes/b/agents/a/turns'), () => {
      turns.push({ id: 't2', status: 'running', items: [said('t2', 'Go on')] })
      return HttpResponse.json({ id: 't2' }, { status: 201 })
    }),
  )
  await open('/dashboard/agents/b/a')
  await sees('Ready')
  await act(() => delay(300))
  expect(streams.size).toBe(0)
  await type('Message', 'Go on')
  await click('Send')
  await until(() => expect(streams.size).toBe(1))
  turns[1].status = 'completed'
  await act(() => client.invalidateQueries())
  await until(() => expect(streams.size).toBe(0))
})

it('loads earlier messages above the ones already shown', async () => {
  const turnOf = (id: string, text: string): MockTurn => ({
    id,
    status: 'completed',
    items: [said(id, 'Go'), ...Array.from({ length: 99 }, () => wrote(id, text))],
  })
  const turns = [turnOf('t1', 'First answer'), turnOf('t2', 'Second answer')]
  server.use(
    http.get(url('/agents'), () =>
      HttpResponse.json({
        items: [
          { box_id: 'b', box_name: 'quiet-fox', box_state: 'started', agent_id: 'a', provider: 'codex', title: 'Docs' },
        ],
      }),
    ),
    ...serveSaved(() => ({ turns })),
  )
  await open('/dashboard/agents/b/a')
  await sees('Second answer')
  expect(page()).not.toContain('First answer')
  await click('Show earlier messages')
  await sees('First answer')
  expect(page().indexOf('First answer')).toBeLessThan(page().indexOf('Second answer'))
  expect(button('Show earlier messages')).toBeUndefined()
})

it('keeps the first message of a long turn while the agent adds to it', async () => {
  serveAgent({})
  const items = [said('t', 'Fix every test'), ...Array.from({ length: 299 }, (_, i) => wrote('t', `Step ${i}.`))]
  server.use(...serveSaved(() => ({ turns: [{ id: 't', status: 'running', items }] }), '/boxes/b/agents/a'))
  await open(AGENT)
  await sees('Step 298.')
  items.push(...Array.from({ length: 30 }, (_, i) => wrote('t', `More ${i}.`)))
  await act(() => client.invalidateQueries())
  await sees('More 29.')
  expect(page()).toContain('Fix every test')
  expect(page().split('Step 298.')).toHaveLength(2)
})

it('shows a Codex turn that failed as failed, and stops reading it every 2 seconds', async () => {
  serveAgent({ status: 'failed', provider: 'codex' })
  let reads = 0
  server.use(
    // What Codex reports from then on.
    http.get(url('/boxes/b/agents/a/state'), () =>
      HttpResponse.json({ status: 'unknown', active_turn_id: null, queued_turn_ids: [], requests: [] }),
    ),
    http.get(url('/boxes/b/agents/a/items'), () => void reads++),
  )
  await open(AGENT)
  await sees('The agent could not finish.')
  await until(() => expect(button('Send')).toBeTruthy())
  expect(button('Stop')).toBeUndefined()
  await act(() => delay(200))
  const before = reads
  await act(() => delay(2300))
  expect(reads).toBe(before)
})

it.each([
  ['the turn that runs, not a newer one that joined it', 't', 'running', 't'],
  ['the newest turn when Codex cannot name it', null, 'running', 'joined'],
  ['the newest turn when its end is unknown', null, 'unknown', 'joined'],
  ['nothing when the newest turn has ended', null, 'completed', undefined],
])('stops %s', async (_, active, status, stopped) => {
  const calls = serveAgent({})
  const turns = [
    { id: 't', status: 'running', items: [said('t', 'Go')] },
    { id: 'joined', status, items: [said('joined', 'In English')] },
  ]
  server.use(
    ...serveSaved(() => ({ turns }), '/boxes/b/agents/a').slice(1),
    http.get(url('/boxes/b/agents/a/state'), () =>
      HttpResponse.json({ status: 'busy', active_turn_id: active, queued_turn_ids: [], requests: [] }),
    ),
  )
  await open(AGENT)
  await sees('In English')
  if (!stopped) return until(() => expect(button('Stop')).toHaveProperty('disabled', true))
  await until(() => expect(button('Stop')).toHaveProperty('disabled', false))
  await click('Stop')
  await until(() => expect(calls).toEqual([[`/agents/a/turns/${stopped}/interrupt`, undefined]]))
})

it('starts the conversation afresh when the agent refuses the place to go on from', async () => {
  serveAgent({ status: 'completed' })
  let gone = false
  const items = [said('t', 'Go'), ...Array.from({ length: 150 }, (_, i) => wrote('t', `Step ${i}.`))]
  items.splice(60, 0, said('t', 'Go on'))
  server.use(
    http.get(url('/boxes/b/agents/a/items'), ({ request }) =>
      gone && new URL(request.url).searchParams.has('pageToken')
        ? HttpResponse.json({ error: { message: 'Unknown page token' } }, { status: 400 })
        : undefined,
    ),
    ...serveSaved(() => ({ turns: [{ id: 't', status: 'completed', items }] }), '/boxes/b/agents/a'),
  )
  await open(AGENT)
  await sees('Step 149.')
  gone = true
  items.splice(0, items.length, said('t', 'Another conversation'))
  await click('Show earlier messages')
  await sees('Another conversation')
  expect(page()).not.toContain('Step 149.')
})

it('keeps the reply on the page while it connects again after an approval', async () => {
  serveAgent({ provider: 'codex' })
  const request = { id: 'per_1', kind: { type: 'permission', tool: 'shell', arguments: { resources: ['git push'] } } }
  let requests: AgentRequest[] = []
  let connections = 0
  const items = [said('t', 'Go')]
  server.use(
    ...serveSaved(() => ({ turns: [{ id: 't', status: 'running', items }], requests })),
    http.get(url('/boxes/b/agents/a/events'), async () => {
      if (connections++) await delay('infinite')
      const data = JSON.stringify({ kind: 'item/agentMessage/delta', data: { itemId: 'm', delta: 'Half a reply' } })
      return new HttpResponse(
        new ReadableStream({ start: (out) => out.enqueue(new TextEncoder().encode(`data: ${data}\n\n`)) }),
      )
    }),
  )
  await open(AGENT)
  await sees('Half a reply')
  requests = [request]
  await act(async () => void client.invalidateQueries())
  await sees('git push')
  requests = []
  await act(async () => void client.invalidateQueries())
  await until(() => expect(connections).toBe(2))
  expect(page()).toContain('Half a reply')
})

it('does not show the text of a stopped turn as the reply to the next message', async () => {
  serveAgent({ provider: 'codex' })
  let status = 'running'
  let connections = 0
  const items = [said('t', 'Go')]
  server.use(
    ...serveSaved(() => ({ turns: [{ id: 't', status, items }] })),
    http.get(url('/boxes/b/agents/a/events'), async () => {
      if (connections++) await delay('infinite')
      const data = JSON.stringify({ kind: 'item/agentMessage/delta', data: { itemId: 'm', delta: 'Half a reply' } })
      return new HttpResponse(
        new ReadableStream({ start: (out) => out.enqueue(new TextEncoder().encode(`data: ${data}\n\n`)) }),
      )
    }),
  )
  await open(AGENT)
  await sees('Half a reply')
  status = 'cancelled'
  await act(async () => void client.invalidateQueries())
  await until(() => expect(button('Send')).toBeTruthy())
  expect(page()).toContain('Half a reply')
  await type('Message', 'Then add docs')
  await click('Send')
  await until(() => expect(connections).toBe(2))
  expect(page()).toContain('Then add docs')
  expect(page()).not.toContain('Half a reply')
})

it.each([
  ['shows the stopped turn again', 'Half a reply', 'New text'],
  ['shows the new reply that began all the same', 'New text', 'Half a reply'],
])('%s when the next message could not be sent', async (_, shown, hidden) => {
  serveAgent({ provider: 'codex' })
  const turns: MockTurn[] = [{ id: 't', status: 'running', items: [said('t', 'Go')] }]
  let connections = 0
  const answer = Promise.withResolvers<void>()
  server.use(
    ...serveSaved(() => ({ turns })),
    http.get(url('/boxes/b/agents/a/events'), async () => {
      const delta = connections++ ? 'New text' : 'Half a reply'
      if (connections > 1 && delta === hidden) await delay('infinite')
      const data = JSON.stringify({ kind: 'item/agentMessage/delta', data: { itemId: delta, delta } })
      return new HttpResponse(
        new ReadableStream({ start: (out) => out.enqueue(new TextEncoder().encode(`data: ${data}\n\n`)) }),
      )
    }),
    http.post(url('/boxes/b/agents/a/turns'), async () => {
      await answer.promise
      return HttpResponse.json({}, { status: 503 })
    }),
  )
  await open(AGENT)
  await sees('Half a reply')
  turns[0].status = 'cancelled'
  await act(async () => void client.invalidateQueries())
  await until(() => expect(button('Send')).toBeTruthy())
  await type('Message', 'Then add docs')
  await click('Send')
  await until(() => expect(connections).toBe(2))
  expect(page()).not.toContain('Half a reply')
  if (shown === 'New text') {
    turns.push({ id: 't2', status: 'running', items: [said('t2', 'Then add docs')] })
    await sees(shown)
  }
  answer.resolve()
  await until(() => expect(field('Message')).toBe('Then add docs'))
  await sees(shown)
  expect(page()).not.toContain(hidden)
})

it('gives a message back when it could not be sent', async () => {
  server.use(http.post(url('/boxes/:box/agents/:agent/turns'), () => HttpResponse.json({}, { status: 503 })))
  await open(OPENCODE)
  await until(() => expect(button('Queue')).toBeTruthy())
  await type('Message', 'Then add docs')
  await click('Queue')
  await until(() => expect(document.querySelector('[role="alert"]')).toBeTruthy())
  await until(() => expect(field('Message')).toBe('Then add docs'))
})

it('gives a message back above what was typed since', async () => {
  const answer = Promise.withResolvers<void>()
  server.use(
    http.post(url('/boxes/:box/agents/:agent/turns'), async () => {
      await answer.promise
      return HttpResponse.json({}, { status: 503 })
    }),
  )
  await open(OPENCODE)
  await until(() => expect(button('Queue')).toBeTruthy())
  await type('Message', 'Then add docs')
  await click('Queue')
  await until(() => expect(field('Message')).toBe(''))
  await type('Message', 'And tests')
  answer.resolve()
  await until(() => expect(field('Message')).toBe('Then add docs\n\nAnd tests'))
})

it('offers to sign in again when the account of an agent expired', async () => {
  const items = [{ provider: 'chatgpt', status: 'expired', models: {} }]
  server.use(http.get(url('/agent-accounts'), () => HttpResponse.json({ items })))
  await open(OPENCODE)
  await sees('Your ChatGPT sign-in expired.')
  await click('Sign in')
  await sees('Open ChatGPT and approve.')
  expect(page()).not.toContain('Copy this code')
})

/** The person's own ChatGPT sign-in has expired until they connect it again. */
function expireAccount() {
  let status = 'expired'
  server.use(
    http.get(url('/agent-accounts'), () => HttpResponse.json({ items: [{ provider: 'chatgpt', status, models: {} }] })),
    http.post(url('/agent-accounts/chatgpt/connect'), () => {
      status = 'connected'
      return HttpResponse.json({ url: 'https://provider.test/approve' })
    }),
  )
}

it('carries on once the account of an agent works again, without touching its Box', async () => {
  const asked = serveAgent({ account: 'chatgpt' })
  expireAccount()
  await open(AGENT)
  await click('Sign in')
  await sees('Connected.')
  await act(() => delay(1200))
  await until(() => expect(page()).not.toContain('sign-in expired'))
  expect(asked).toEqual([])
})

// The API deletes the key of an agent for good, so a new sign-in cannot help it.
it.each([
  ['whose account was removed', { account: 'openai' }, 'none'],
  ['whose account was removed and connected again', { account: 'openai', revoked: true }, 'connected'],
  ['of a teammate, which lost its key', { revoked: true }, 'connected'],
])('offers a new agent instead of an agent %s', async (_, agent, status) => {
  serveAgent({ ...agent, status: 'completed' })
  const items = [{ provider: 'openai', status, models: {} }]
  server.use(http.get(url('/agent-accounts'), () => HttpResponse.json({ items })))
  await open(AGENT)
  await sees('This agent can no longer use its account. Start a new agent to carry on.')
  expect(document.querySelector('textarea[aria-label="Message"]')).toBeNull()
  expect(button('Connect')).toBeUndefined()
  expect(
    [...document.querySelectorAll('a')].find((link) => link.textContent === 'New agent')?.getAttribute('href'),
  ).toBe(RoutePath.AGENTS)
})

it('can still stop an agent that lost its key while it works', async () => {
  const asked = serveAgent({ revoked: true })
  await open(AGENT)
  await sees('This agent can no longer use its account.')
  await click('Stop')
  await until(() => expect(asked).toEqual([['/agents/a/turns/t/interrupt', undefined]]))
})

it('does not say that a message wakes a Box whose agent lost its key', async () => {
  serveAgent({ revoked: true, box: 'stopped' })
  await open(AGENT)
  await sees('This Box is asleep. Wake it to see its files.')
  expect(page()).not.toContain('A message wakes it')
})

const PLAN = 'A ChatGPT plan works only in an organization where you are the only member.'
it('says why an account cannot be used here, and can still remove it', async () => {
  serveAgent({ account: 'chatgpt', status: 'completed' })
  const items = [
    { provider: 'chatgpt', status: 'unavailable', message: PLAN, connected_at: '2026-12-01T09:00:00Z', models: {} },
    { provider: 'claude', status: 'unavailable', models: {} },
  ]
  server.use(http.get(url('/agent-accounts'), () => HttpResponse.json({ items })))
  await open(RoutePath.AGENT_ACCOUNTS)
  await sees(PLAN)
  await sees('Not available yet')
  expect(button('Test ChatGPT subscription')).toBeUndefined()
  expect(button('Remove ChatGPT subscription')).toBeTruthy()
  expect(button('Remove Claude subscription')).toBeUndefined()
})

it('says why the account of an agent stopped working', async () => {
  serveAgent({ account: 'chatgpt', status: 'failed' })
  const items = [{ provider: 'chatgpt', status: 'unavailable', message: PLAN, models: {} }]
  server.use(http.get(url('/agent-accounts'), () => HttpResponse.json({ items })))
  await open(AGENT)
  await sees(PLAN)
})

it('does not count agents that lost their key as using the account', async () => {
  serveAgent({ account: 'chatgpt', revoked: true })
  await open(RoutePath.AGENT_ACCOUNTS)
  await sees('No agents yet')
})

it('notices that the account was removed elsewhere once a turn fails', async () => {
  let status = 'connected'
  serveAgent({ account: 'openai' })
  server.use(
    http.get(url('/agent-accounts'), () => HttpResponse.json({ items: [{ provider: 'openai', status, models: {} }] })),
  )
  await open(AGENT)
  await until(() => expect(button('Stop')).toBeTruthy())
  await until(() => expect(client.isFetching({ queryKey: ['agent-accounts'] })).toBe(0))
  status = 'none'
  serveAgent({ account: 'openai', status: 'failed' })
  await act(() => client.refetchQueries({ queryKey: ['agent'] }))
  await sees('This agent can no longer use its account.')
}, 10_000)

it('does not say how many agents use an account before it knows', async () => {
  const list = Promise.withResolvers<void>()
  server.use(
    http.get(url('/agents'), async () => {
      await list.promise
      return HttpResponse.json({ items: [] })
    }),
  )
  await open(RoutePath.AGENT_ACCOUNTS)
  await sees('Connected ')
  expect(page()).not.toContain('No agents yet')
  list.resolve()
  await sees('No agents yet')
})

it('asks for no sign-in when the server does not name the account, as for an agent of a teammate', async () => {
  serveAgent({})
  expireAccount()
  await open(AGENT)
  await until(() => expect(button('Stop')).toBeTruthy())
  await until(() => expect(client.isFetching({ queryKey: ['agent-accounts'] })).toBe(0))
  expect(button('Sign in')).toBeUndefined()
})

it('asks to try again when the models of an account could not be loaded', async () => {
  let models: Record<string, string[]> = { opencode: [] }
  server.use(
    http.get(url('/agent-accounts'), () =>
      HttpResponse.json({ items: [{ provider: 'chatgpt', status: 'connected', models }] }),
    ),
  )
  await open(RoutePath.AGENTS)
  await sees('Could not load the models of this account.')
  await type('Task', 'Add docs')
  expect(button('Start')).toHaveProperty('disabled', true)
  models = { opencode: ['openai/gpt-6.3-astra'] }
  await click('Try again')
  await until(() => expect(button('Model: gpt-6.3-astra')).toBeTruthy())
  expect(button('Start')).toHaveProperty('disabled', false)
})

it('does not start an agent without a model after a sign-in', async () => {
  let status = 'none'
  const started = vi.fn()
  server.use(
    http.get(url('/agent-accounts'), () => HttpResponse.json({ items: [{ provider: 'chatgpt', status, models: {} }] })),
    http.post(url('/agent-accounts/chatgpt/connect'), () => {
      status = 'connected'
      return HttpResponse.json({ url: 'https://provider.test/approve' })
    }),
    http.post(url('/agent-starts'), () => {
      started()
      return HttpResponse.json({}, { status: 503 })
    }),
  )
  await open(RoutePath.AGENTS)
  await until(() => expect(button('Account: Connect ChatGPT')).toBeTruthy())
  await type('Task', 'Add docs')
  await click('Start')
  await sees('Could not load the models of this account.')
  // The dialog says that it worked, then closes by itself.
  await act(() => delay(1200))
  await until(() => expect(document.querySelector('[role="dialog"]')).toBeNull())
  expect(started).not.toHaveBeenCalled()
}, 10_000)

it('does not offer to connect an account that is not available', async () => {
  const items = [
    { provider: 'grok', status: 'unavailable', models: {} },
    { provider: 'chatgpt', status: 'none', models: {} },
  ]
  server.use(http.get(url('/agent-accounts'), () => HttpResponse.json({ items })))
  await open(RoutePath.AGENTS)
  await until(() => expect(button('Account: Connect ChatGPT')).toBeTruthy())
  items.pop()
  await act(() => client.refetchQueries())
  await until(() => expect(button('Account: Grok (not available yet)')).toBeTruthy())
  await type('Task', 'Add docs')
  expect(button('Start')).toHaveProperty('disabled', true)
})

it('asks to try again when the accounts could not be loaded', async () => {
  server.use(http.get(url('/agent-accounts'), () => HttpResponse.json({}, { status: 503 }), { once: true }))
  await open(RoutePath.AGENTS)
  await click('Try again')
  await until(() => expect(button('Account: ChatGPT')).toBeTruthy())
  expect(document.querySelector('[role="alert"]')).toBeNull()
})

it.each(['Add named key', 'Connect OpenAI API key', 'Remove ChatGPT subscription'])(
  'returns focus to %s when the dialog is dismissed',
  async (name) => {
    await open(RoutePath.AGENT_ACCOUNTS)
    await until(() => expect(button(name)).toBeTruthy())
    const trigger = button(name)
    trigger?.focus()
    await click(name)
    const dialog = document.querySelector('[role="dialog"], [role="alertdialog"]')
    await until(() => expect(dialog?.contains(document.activeElement)).toBe(true))
    await act(async () =>
      document.activeElement?.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true })),
    )
    await until(() => expect(document.activeElement === trigger).toBe(true), 800)
  },
)

it('shows the current account error when removal follows a failed test', async () => {
  server.use(
    http.post(url('/agent-accounts/chatgpt/test'), () => HttpResponse.json({}, { status: 400 })),
    http.delete(url('/agent-accounts/chatgpt'), () => HttpResponse.json({}, { status: 409 })),
  )
  await open(RoutePath.AGENT_ACCOUNTS)
  await click('Test ChatGPT subscription')
  await sees('status code 400')
  await click('Remove ChatGPT subscription')
  await click('Remove')
  await sees('status code 409')
  expect(page()).not.toContain('status code 400')
})

it('tests and removes an account, and says which are not available', async () => {
  await open(RoutePath.AGENT_ACCOUNTS)
  await sees('Used by 1 agent')
  expect(button('Connect GitHub Copilot subscription')).toBeUndefined()
  await click('Test ChatGPT subscription')
  await sees('Works')
  await click('Remove ChatGPT subscription')
  await sees('Every agent using this connection loses access to ChatGPT.')
  await click('Remove')
  await until(() => expect(button('Connect ChatGPT subscription')).toBeTruthy())
  await sees('Sign in once for every Box in this organization where you choose ChatGPT.')
})

it('says so when the provider did not confirm the end of a removed sign-in', async () => {
  server.use(http.delete(url('/agent-accounts/chatgpt'), () => HttpResponse.json({ revoked: false })))
  let status = 'connected'
  server.use(
    http.get(url('/agent-accounts'), () => HttpResponse.json({ items: [{ provider: 'chatgpt', status, models: {} }] })),
  )
  await open(RoutePath.AGENT_ACCOUNTS)
  await click('Remove ChatGPT subscription')
  status = 'none'
  await click('Remove')
  await sees('ChatGPT did not confirm it')
})

it('connects an API key, and keeps it out of everything but that one request', async () => {
  const keys: unknown[] = []
  const check = Promise.withResolvers<void>()
  let status = 'none'
  server.use(
    http.get(url('/agent-accounts'), () => HttpResponse.json({ items: [{ provider: 'openai', status, models: {} }] })),
    http.post(url('/agent-accounts/openai/connect'), async ({ request }) => {
      keys.push(await request.json())
      await check.promise
      if (keys.length === 1) return HttpResponse.json({ message: 'OpenAI did not accept this key.' }, { status: 400 })
      status = 'connected'
      return HttpResponse.json({})
    }),
  )
  await open(RoutePath.AGENT_ACCOUNTS)
  await click('Connect OpenAI API key')
  await sees('messages to your agents spend on it')
  const input = document.querySelector<HTMLInputElement>('input[type="password"]')
  if (!input) throw Error('No field for the key')
  const enter = (text: string) =>
    act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')?.set?.call(input, text)
      input.dispatchEvent(new Event('input', { bubbles: true }))
    })
  expect(button('Connect')).toHaveProperty('disabled', true)
  await enter('sk-wrong')
  await click('Connect')
  await sees('Checking…')
  expect(input.matches(':disabled')).toBe(true)
  check.resolve()
  await sees('status code 400')
  expect(input.matches(':disabled')).toBe(false)
  expect(input.value).toBe('sk-wrong')
  await enter(' sk-secret ')
  expect(document.querySelector('[role="alert"]')).toBeNull()
  await click('Connect')
  await sees('Connected.')
  expect(keys).toEqual([{ key: 'sk-wrong' }, { key: 'sk-secret' }])
  const kept = JSON.stringify([
    { ...localStorage },
    { ...sessionStorage },
    client
      .getQueryCache()
      .getAll()
      .map((q) => q.state),
  ])
  expect(kept).not.toContain('sk-secret')
})

it('says why a one-time code did not work, and then shows a new one', async () => {
  let codes = 0
  let account: object = { status: 'none', sign_in_error: 'This is about an earlier code.' }
  server.use(
    http.get(url('/agent-accounts'), () =>
      HttpResponse.json({ items: [{ provider: 'chatgpt', models: {}, ...account }] }),
    ),
    http.post(url('/agent-accounts/chatgpt/connect'), () => {
      if (++codes === 2) return HttpResponse.json({}, { status: 409 })
      account = { status: 'none' }
      return HttpResponse.json({ url: 'https://provider.test/device', code: `CODE-${codes}` })
    }),
  )
  await open(RoutePath.AGENT_ACCOUNTS)
  await click('Connect ChatGPT subscription')
  await sees('CODE-1')
  await sees('Never enter a code that someone sent you.')
  expect(page()).not.toContain('an earlier code')
  account = { status: 'none', sign_in_error: 'This code ran out. Get a new one.' }
  await until(() => expect(page()).toContain('This code ran out.'), 3000)
  expect(page()).not.toContain('CODE-1')
  await click('Try again')
  await sees('Request failed with status code 409')
  expect(page()).not.toContain('This code ran out.')
  await click('Try again')
  await sees('CODE-3')
  account = { status: 'connected' }
  await until(() => expect(page()).toContain('Connected.'), 3000)
}, 15_000)

it('does not hide a new one-time code behind a late answer about the last one', async () => {
  let codes = 0
  let asked = 0
  let held: Promise<void> | undefined
  let release = () => {}
  server.use(
    http.get(url('/agent-accounts'), async () => {
      asked++
      const sign_in_error = codes === 1 ? 'This code ran out. Get a new one.' : undefined
      await held
      return HttpResponse.json({ items: [{ provider: 'chatgpt', models: {}, status: 'none', sign_in_error }] })
    }),
    http.post(url('/agent-accounts/chatgpt/connect'), () =>
      HttpResponse.json({ url: 'https://provider.test/device', code: `CODE-${++codes}` }),
    ),
  )
  await open(RoutePath.AGENT_ACCOUNTS)
  await click('Connect ChatGPT subscription')
  await until(() => expect(page()).toContain('This code ran out.'))
  held = new Promise((done) => (release = done))
  const before = asked
  await until(() => expect(asked).toBeGreaterThan(before))
  await click('Try again')
  await sees('CODE-2')
  release()
  await act(() => new Promise((next) => setTimeout(next, 300)))
  expect(page()).toContain('CODE-2')
}, 15_000)

it.each([
  ['registration', '&client_id=app', { client_id: 'app' }],
  ['reauthorization', '', {}],
] as const)('finishes ChatGPT %s once, in the organization it began in', async (_, query, issued) => {
  const finished: unknown[] = []
  server.use(
    http.post('http://agents.test/v1/:org/agent-accounts/chatgpt/complete', async ({ params, request }) => {
      finished.push([params.org, await request.json()])
      return HttpResponse.json({})
    }),
  )
  await open(RoutePath.AGENT_ACCOUNTS + '?code=c1&state=org-2.random' + query, StrictMode)
  await sees('ChatGPT is connected. You can close this tab.')
  expect(finished).toEqual([['org-2', { code: 'c1', state: 'org-2.random', ...issued }]])
  expect(where()).toBe(RoutePath.AGENT_ACCOUNTS)
})

it('says so when a ChatGPT sign-in was refused, and sends nothing', async () => {
  await open(RoutePath.AGENT_ACCOUNTS + '?error=access_denied&state=org-1.random', StrictMode)
  await sees('ChatGPT was not connected.')
})

it('does not say that a new sign-in works because the last one did', async () => {
  await open(RoutePath.AGENT_ACCOUNTS)
  await click('Test ChatGPT subscription')
  await sees('Works')
  await click('Remove ChatGPT subscription')
  await click('Remove')
  await click('Connect ChatGPT subscription')
  await sees('Connected.')
  await act(() => delay(1200))
  await until(() => expect(button('Test ChatGPT subscription')).toBeTruthy())
  expect(page()).not.toContain('Works')
})

it('asks only for approval when the provider needs no code', async () => {
  const link = Promise.withResolvers<void>()
  server.use(
    http.get(url('/agent-accounts'), () =>
      HttpResponse.json({ items: [{ provider: 'chatgpt', status: 'none', models: {} }] }),
    ),
    http.post(url('/agent-accounts/chatgpt/connect'), async () => {
      await link.promise
      return HttpResponse.json({ url: 'https://provider.test/approve' })
    }),
  )
  await open(RoutePath.AGENT_ACCOUNTS)
  await click('Connect ChatGPT subscription')
  await sees('Connect your ChatGPT')
  expect(page()).not.toContain('Copy this code')
  link.resolve()
  await sees('Open ChatGPT and approve.')
  expect(document.querySelector('a[href="https://provider.test/approve"]')).toBeTruthy()
  expect(page()).not.toContain('Copy this code')
})

it('says so when the server has no agent accounts', async () => {
  server.use(http.get(url('/agent-accounts'), () => HttpResponse.json({}, { status: 404 })))
  await open(RoutePath.AGENT_ACCOUNTS)
  await until(() => expect(button('Try again')).toBeTruthy())
})

const inbound = (mode: string) => ({ data: { network: { inbound: { mode } } } })
/** Something in the Box listens on port 8000. */
const serveApp = () =>
  server.use(
    http.post(url('/boxes/:box/exec'), () => HttpResponse.json({ stdout: '   0: 00000000:1F40 00000000:0000 0A' })),
  )

it('says that turning on inbound access opens earlier links again', async () => {
  serveApp()
  mocks.getBox.mockResolvedValue(inbound('disabled'))
  await open(OPENCODE)
  await click('Preview')
  await sees('Public links made earlier for its other ports open again.')
  expect(page()).not.toContain('A link made in another browser')
  expect(mocks.setBoxInboundMode).not.toHaveBeenCalled()
})

it('asks first when inbound access was turned off since the page read it', async () => {
  serveApp()
  mocks.getBox.mockResolvedValue(inbound('enabled'))
  await open(OPENCODE)
  await click('Preview')
  await sees('A link made in another browser may still be open.')
  mocks.getBox.mockResolvedValue(inbound('disabled'))
  await click('Make a public link')
  await sees('This also turns on inbound access for the Box.')
  expect(mocks.setBoxInboundMode).not.toHaveBeenCalled()
  expect(mocks.prepareBoxTunnel).not.toHaveBeenCalled()
  await click('Make a public link')
  await until(() => expect(mocks.setBoxInboundMode).toHaveBeenCalledOnce())
  await until(() => expect(mocks.prepareBoxTunnel).toHaveBeenCalledOnce())
})

it('does not show a remembered link while inbound access is off, but can still revoke it', async () => {
  serveApp()
  await open(OPENCODE)
  await click('Preview')
  await click('Make a public link')
  await until(() => expect(document.querySelector('iframe')).toBeTruthy())
  act(() => root.unmount())
  mocks.getBox.mockResolvedValue(inbound('disabled'))
  await open(OPENCODE)
  await click('Preview')
  await sees('This also turns on inbound access for the Box.')
  expect(document.querySelector('iframe')).toBeNull()
  expect(page()).not.toContain('Open in a new tab')
  await click('Stop sharing')
  await until(() => expect(mocks.revokeBoxTunnel).toHaveBeenCalledOnce())
})

it('makes or closes one public link at a time, so it remembers every link that is open', async () => {
  const stdout = ['1F40', '0BB8'].map((port, i) => `   ${i}: 00000000:${port} 00000000:0000 0A`).join('\n')
  server.use(http.post(url('/boxes/:box/exec'), () => HttpResponse.json({ stdout })))
  await open(OPENCODE)
  await click('Preview')
  await click('Port 8000')
  const making = Promise.withResolvers<{ uri: string }>()
  mocks.prepareBoxTunnel.mockReturnValueOnce(making.promise)
  await click('Make a public link')
  await until(() => expect(mocks.prepareBoxTunnel).toHaveBeenCalledOnce())
  await click('Port 3000')
  expect(button('Turn it off')?.matches(':disabled')).toBe(true)
  making.resolve({ uri: 'https://8000-box.proxy.test/' })
  await click('Port 8000')
  await until(() => expect(button('Stop sharing')).toBeTruthy())

  const closing = Promise.withResolvers<void>()
  mocks.revokeBoxTunnel.mockReturnValueOnce(closing.promise)
  await click('Stop sharing')
  await click('Port 3000')
  expect(button('Make a public link')?.matches(':disabled')).toBe(true)
  closing.resolve()
  await until(() => expect(button('Make a public link')?.matches(':disabled')).toBe(false))
})

it('can close a new public link while the settings of the Box are still being read', async () => {
  serveApp()
  mocks.getBox.mockResolvedValue(inbound('disabled'))
  await open(OPENCODE)
  await click('Preview')
  await sees('This also turns on inbound access for the Box.')
  const settings = Promise.withResolvers<unknown>()
  mocks.prepareBoxTunnel.mockImplementationOnce(async () => {
    mocks.getBox.mockReturnValue(settings.promise)
    return { uri: 'https://8000-box.proxy.test/' }
  })
  await click('Make a public link')
  await until(() => expect(button('Stop sharing')).toBeTruthy())
  expect(button('Opening…')).toHaveProperty('disabled', true)
  await click('Stop sharing')
  await until(() => expect(mocks.revokeBoxTunnel).toHaveBeenCalledOnce())
})

it('does not say it is opening a link when inbound access is turned off later', async () => {
  serveApp()
  await open(OPENCODE)
  await click('Preview')
  await click('Make a public link')
  await until(() => expect(button('Stop sharing')).toBeTruthy())
  mocks.getBox.mockResolvedValue(inbound('disabled'))
  await act(async () => void client.invalidateQueries())
  await sees('This also turns on inbound access for the Box.')
  mocks.getBox.mockReturnValue(new Promise(() => undefined))
  await act(async () => void client.invalidateQueries())
  expect(button('Opening…')).toBeFalsy()
  expect(button('Make a public link')).toHaveProperty('disabled', false)
})

it('does not say that no link is open after a later one failed', async () => {
  serveApp()
  await open(OPENCODE)
  await click('Preview')
  await click('Turn it off')
  await sees('No public link is open for this port.')
  mocks.prepareBoxTunnel.mockRejectedValue(new Error('The port may be exposed'))
  await click('Make a public link')
  await sees('The port may be exposed')
  expect(page()).not.toContain('No public link is open for this port.')
  await click('Turn it off')
  await sees('No public link is open for this port.')
  expect(page()).not.toContain('The port may be exposed')
})

it('makes no public link before it knows whether that turns on inbound access', async () => {
  serveApp()
  const settings = Promise.withResolvers<unknown>()
  mocks.getBox.mockReturnValue(settings.promise)
  await open(OPENCODE)
  await click('Preview')
  await until(() => expect(button('Make a public link')).toHaveProperty('disabled', true))
  await act(async () => button('Make a public link')?.click())
  expect(mocks.setBoxInboundMode).not.toHaveBeenCalled()
  settings.resolve(inbound('disabled'))
  await sees('This also turns on inbound access for the Box.')
  await click('Make a public link')
  await until(() => expect(mocks.setBoxInboundMode).toHaveBeenCalledOnce())
})

it('says that inbound access is on when only the public link could not be made', async () => {
  serveApp()
  mocks.getBox.mockResolvedValue(inbound('disabled'))
  mocks.setBoxInboundMode.mockImplementationOnce(async () => void mocks.getBox.mockResolvedValue(inbound('enabled')))
  mocks.prepareBoxTunnel.mockRejectedValue(new Error('No tunnel for you'))
  await open(OPENCODE)
  await click('Preview')
  await sees('This also turns on inbound access for the Box.')
  await click('Make a public link')
  await sees('No tunnel for you')
  await until(() => expect(button('Turn it off')).toBeTruthy())
  expect(page()).not.toContain('This also turns on inbound access')
})

it('opens a public link only when asked, and remembers it so it can be closed', async () => {
  serveApp()
  await open(OPENCODE)
  await click('Preview')
  await sees('A link made in another browser may still be open.')
  expect(mocks.prepareBoxTunnel).not.toHaveBeenCalled()
  await click('Make a public link')
  await until(() => expect(document.querySelector('iframe')?.src).toBe('https://8000-box.proxy.test/'))
  act(() => root.unmount())
  await open(OPENCODE)
  await click('Preview')
  await click('Stop sharing')
  expect(mocks.revokeBoxTunnel).toHaveBeenCalledWith('org-1', 'mock-box-agent-1', 8000)
  await sees('No public link is open for this port.')
  expect(document.querySelector('iframe')).toBeNull()
})

it('finds a model by a part of its name when an account has many', async () => {
  const models = Array.from({ length: 40 }, (_, i) => `openrouter/vendor/model-${i}`)
  const items = [
    { provider: 'chatgpt', status: 'none', models: {} },
    { provider: 'openrouter', status: 'connected', models: { opencode: [...models, 'openrouter/other/tiny:free'] } },
    { provider: 'muse', status: 'unavailable', models: {} },
  ]
  const started: unknown[] = []
  server.use(
    http.get(url('/agent-accounts'), () => HttpResponse.json({ items })),
    http.post(url('/agent-starts'), async ({ request }) => {
      started.push(await request.json())
      return HttpResponse.json({ id: 'start_1' }, { status: 201 })
    }),
  )
  await open(RoutePath.AGENTS)
  await until(() => expect(button('Account: OpenRouter')).toBeTruthy())
  await click('Model: vendor/model-0')
  const search = document.querySelector<HTMLInputElement>('input[aria-label="Search models"]')
  if (!search) throw Error('No search')
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')?.set?.call(search, 'tiny')
    search.dispatchEvent(new Event('input', { bubbles: true }))
  })
  const options = () => [...document.querySelectorAll<HTMLElement>('[role="option"]')]
  await until(() => expect(options().map((option) => option.textContent)).toEqual(['other/tiny:free']))
  await act(async () => options()[0].click())
  await until(() => expect(button('Model: other/tiny:free')).toBeTruthy())
  await type('Task', 'Add docs')
  await click('Start')
  await until(() =>
    expect(started).toEqual([
      expect.objectContaining({ agent: 'opencode', account: 'openrouter', model: 'openrouter/other/tiny:free' }),
    ]),
  )
})

/** An agent that can switch between two models, of which only the first has effort levels. It answers at once. */
function serveModels({
  status = 'completed',
  models = ['openai/big', 'openai/small'],
  queue = [] as Saved['queue'],
} = {}) {
  let current: SendOptions = { model: models[0], reasoning: 'default' }
  const turns: MockTurn[] = [{ id: 't', status, items: [said('t', 'Go')] }]
  const sent: { text: string; options?: SendOptions }[] = []
  serveAgent({})
  server.use(
    ...serveSaved(() => ({ turns, queue }), '/boxes/b/agents/a'),
    http.get(url('/boxes/b/agents/a'), () => HttpResponse.json({ config: current })),
    http.get(url('/boxes/b/agents/a/models'), () =>
      HttpResponse.json({
        models: models.map((id) => ({
          id,
          name: id,
          reasoning_levels: id.endsWith('big') ? ['default', 'xhigh'] : [],
        })),
      }),
    ),
    http.post(url('/boxes/b/agents/a/turns'), async ({ request }) => {
      const message = (await request.json()) as (typeof sent)[number]
      sent.push(message)
      if (status === 'running') return HttpResponse.json({ id: 'waits' })
      const id = `t${sent.length}`
      turns.push({ id, status, items: [said(id, message.text), wrote(id, 'Done')] })
      current = message.options ?? current
      return HttpResponse.json({ id })
    }),
  )
  return sent
}

it('sends the picked model and effort once, and then shows them as the ones of the agent', async () => {
  const sent = serveModels()
  await open(AGENT)
  await pick('Effort: Default', 'Extra high')
  await type('Message', 'Think hard')
  await click('Send')
  await until(() => expect(button('Effort: Extra high')).toHaveProperty('disabled', false))
  await pick('Model: big', 'small')
  expect(button('Effort: Extra high')).toBeUndefined()
  await type('Message', 'Now quick')
  await click('Send')
  await until(() => expect(button('Model: small')).toHaveProperty('disabled', false))
  await type('Message', 'Thanks')
  await click('Send')
  await until(() =>
    expect(sent).toEqual([
      { text: 'Think hard', options: { model: 'openai/big', reasoning: 'xhigh' } },
      { text: 'Now quick', options: { model: 'openai/small' } },
      { text: 'Thanks' },
    ]),
  )
})

it('does not go back to the old model when a read from before the message ends after it', async () => {
  serveModels()
  await open(AGENT)
  await until(() => expect(button('Model: big')).toBeTruthy())
  let answer = () => {}
  const held = new Promise<void>((resolve) => (answer = resolve))
  server.use(
    http.get(
      url('/boxes/b/agents/a'),
      async () => {
        await held
        return HttpResponse.json({ config: { model: 'openai/big', reasoning: 'default' } })
      },
      { once: true },
    ),
    http.post(url('/boxes/b/agents/a/turns'), async () => void (await delay('infinite'))),
  )
  // Opening the picker reads the list again.
  await pick('Model: big', 'small')
  await type('Message', 'Go on')
  await click('Send')
  answer()
  await act(() => delay(200))
  expect(button('Model: small')).toBeTruthy()
})

it('keeps the picked model when its message was refused, and names the old one when the person goes back', async () => {
  const sent = serveModels()
  server.use(http.post(url('/boxes/b/agents/a/turns'), () => new HttpResponse(null, { status: 400 }), { once: true }))
  await open(AGENT)
  await pick('Model: big', 'small')
  await type('Message', 'Go on')
  await click('Send')
  await until(() => expect(document.querySelector('[role="alert"]')).toBeTruthy())
  await until(() => expect(button('Model: small')).toHaveProperty('disabled', false))
  expect(field('Message')).toBe('Go on')
  await pick('Model: small', 'big')
  await openPicker('Effort: Default')
  await until(() =>
    expect(document.querySelector('[aria-label="Selected"]')?.parentElement?.textContent).toBe('Default'),
  )
  await act(async () =>
    document.activeElement?.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true })),
  )
  await click('Send')
  // The refused message may have switched the agent, so the old model is sent too.
  const options = { model: 'openai/big', reasoning: 'default' }
  await until(() => expect(sent).toEqual([{ text: 'Go on', options }]))
})

it('still sends a picked model after a refused message whose follow-up read failed too', async () => {
  const sent = serveModels()
  await open(AGENT)
  await pick('Model: big', 'small')
  server.use(
    http.post(url('/boxes/b/agents/a/turns'), () => new HttpResponse(null, { status: 400 }), { once: true }),
    http.get(url('/boxes/b/agents/a/models'), () => new HttpResponse(null, { status: 503 })),
  )
  await type('Message', 'Go on')
  await click('Send')
  await until(() => expect(document.querySelector('[role="alert"]')).toBeTruthy())
  await until(() => expect(button('Model: small')).toHaveProperty('disabled', false))
  await pick('Model: small', 'big')
  await pick('Model: big', 'small')
  await click('Send')
  await until(() => expect(sent).toEqual([{ text: 'Go on', options: { model: 'openai/small' } }]))
})

it('cannot change the model while the agent works, and says why', async () => {
  const sent = serveModels({ status: 'running' })
  await open(AGENT)
  await until(() => expect(button('Model: big')).toHaveProperty('disabled', true))
  expect(button('Effort: Default')).toHaveProperty('disabled', true)
  expect(button('Model: big')?.title).toBe('You can change this when the agent is done')
  await type('Message', 'Then add docs')
  await click('Queue')
  await until(() => expect(sent).toEqual([{ text: 'Then add docs' }]))
})

it('says that waiting messages keep the model as it is', async () => {
  serveModels({ status: 'cancelled', queue: [{ id: 'm1', text: 'Then add docs' }] })
  await open(AGENT)
  await sees('Waiting')
  await until(() => expect(button('Model: big')?.title).toBe('Send or remove the waiting messages first'))
  expect(button('Model: big')).toHaveProperty('disabled', true)
})

it('offers no choice where there is none', async () => {
  serveModels({ models: ['openai/small'] })
  await open(AGENT)
  await until(() => expect(client.getQueryData(['agent-models', 'org-1', 'a'])).toBeTruthy())
  await until(() => expect(button('Send')).toBeTruthy())
  expect(document.querySelector('[aria-label^="Model"], [aria-label^="Effort"]')).toBeNull()
})

it('sends to an agent whose models cannot be listed', async () => {
  const calls = serveAgent({ status: 'completed' })
  server.use(http.get(url('/boxes/b/agents/a/models'), () => new HttpResponse(null, { status: 404 })))
  await open(AGENT)
  await until(() => expect(button('Send')).toBeTruthy())
  await type('Message', 'Go on')
  await click('Send')
  await until(() => expect(calls).toEqual([['/agents/a/turns', { text: 'Go on' }]]))
  expect(document.querySelector('[aria-label^="Model"]')).toBeNull()
  expect(document.querySelector('[role="alert"]')).toBeNull()
})

const TERMINAL_ENTRY = {
  box_id: 'box-claude',
  box_name: 'agent-claude',
  box_state: 'started',
  agent_id: 'terminal',
  provider: 'claude',
  title: null,
  turn_id: null,
  updated_at: '2026-12-20T09:00:00Z',
}

it('opens Claude Code without a task, an account or a model', async () => {
  const sent: unknown[] = []
  server.use(
    http.post(url('/agent-starts/terminal'), async ({ request }) => {
      sent.push([await request.json(), !!request.headers.get('Idempotency-Key')])
      return HttpResponse.json({ id: 'start-1' }, { status: 202 })
    }),
    http.get(url('/agent-starts/:id'), () =>
      HttpResponse.json({
        id: 'start-1',
        task: 'Claude Code',
        agent: 'claude',
        phase: 'done',
        box_id: 'box-claude',
        agent_id: 'terminal',
      }),
    ),
    http.get(url('/agents'), () => HttpResponse.json({ items: [TERMINAL_ENTRY] })),
  )
  await open(RoutePath.AGENTS)
  await pick('Agent: OpenCode', 'Claude Code')
  await sees('opens in its own terminal')
  expect(field('Task')).toBe('')
  expect(button('Repository: No repository')).toBeTruthy()
  expect(document.querySelector('[aria-label^="Model:"]')).toBeNull()
  await click('Open')
  await sees('Runs exec sh /home/boxlite/.boxlite-agent/open')
  expect(sent).toEqual([[{ agent: 'claude' }, true]])
  expect(where()).toBe('/dashboard/agents/box-claude/terminal')
  expect(document.querySelector('textarea[aria-label="Message"]')).toBeNull()
})

it('opens GitHub Copilot with its own sign-in, not under OpenCode', async () => {
  const sent: unknown[] = []
  server.use(
    http.get(url('/agent-accounts'), () =>
      HttpResponse.json({ items: [{ provider: 'copilot', status: 'in_box', models: {} }] }),
    ),
    http.post(url('/agent-starts/terminal'), async ({ request }) => {
      sent.push(await request.json())
      return HttpResponse.json({}, { status: 503 })
    }),
  )
  await open(RoutePath.AGENTS)
  await until(() => expect(button('Agent: OpenCode')).toBeTruthy())
  expect(button('Account: GitHub Copilot')).toBeUndefined()
  await pick('Agent: OpenCode', 'GitHub Copilot')
  await sees('GitHub Copilot opens in its own terminal')
  await type('Task', 'Explain the build')
  await click('Open')
  await until(() => expect(sent).toEqual([{ agent: 'copilot', task: 'Explain the build' }]))
})

it('says why Claude Code did not open', async () => {
  server.use(
    http.post(url('/agent-starts/terminal'), () =>
      HttpResponse.json({ message: 'You are not the only member' }, { status: 409 }),
    ),
  )
  await open(RoutePath.AGENTS)
  await pick('Agent: OpenCode', 'Claude Code')
  await click('Open')
  await until(() => expect(document.querySelector('[role="alert"]')?.textContent).toContain('409'))
  expect(where()).toBe(RoutePath.AGENTS)
})

it('tells the person to sign in again when the Box of Claude Code sleeps', async () => {
  let state = 'stopped'
  server.use(
    http.get(url('/agents'), () => HttpResponse.json({ items: [{ ...TERMINAL_ENTRY, box_state: state }] })),
    http.post(url('/boxes/box-claude/start'), () => {
      state = 'started'
      return HttpResponse.json({})
    }),
  )
  await open('/dashboard/agents/box-claude/terminal')
  await sees('If you signed in here, sign in again after it wakes')
  expect(page()).not.toContain('Runs exec')
  await click('Wake')
  await sees('Runs exec')
})

it('has nothing to connect for a plan that the person signs in to inside the agent', async () => {
  await open(RoutePath.AGENT_ACCOUNTS)
  await sees('You sign in inside each Claude Code agent')
  expect(button('Connect Claude subscription')).toBeUndefined()
  expect(button('Remove Claude subscription')).toBeUndefined()
})

it('explains Codex CLI sign-in without offering to connect a second ChatGPT account', async () => {
  await open(RoutePath.AGENT_ACCOUNTS)
  await sees('You sign in inside each Codex CLI agent')
  expect(button('Connect ' + standaloneCodex)).toBeUndefined()
  expect(button('Remove ' + standaloneCodex)).toBeUndefined()
  expect(button('Test ChatGPT subscription')).toBeTruthy()
})

it('lists subscriptions and API keys apart', async () => {
  await open(RoutePath.AGENT_ACCOUNTS)
  await sees('OpenRouter API key')
  const names = (group: string) =>
    [...document.querySelectorAll(`section[aria-label="${group}"] h3`)].map((heading) => heading.textContent)
  expect(names('Subscriptions')).toEqual([
    'ChatGPT subscription',
    'Claude subscription',
    'Google subscription',
    'Muse subscription',
    standaloneCodex,
    'GitHub Copilot subscription',
  ])
  expect(names('API keys')).toContain('Grok API key')
  expect(button('Replace Ollama API key')).toBeTruthy()
  expect(button('Connect Aster API key')).toBeUndefined()
})

it('asks for what a provider needs besides the key, and sends only what was filled in', async () => {
  const sent: unknown[] = []
  server.use(
    http.post(url('/agent-accounts/bedrock/connect'), async ({ request }) => {
      sent.push(await request.json())
      return HttpResponse.json({})
    }),
  )
  await open(RoutePath.AGENT_ACCOUNTS)
  await click('Connect AWS Bedrock key')
  const required = [...document.querySelectorAll('[aria-required="true"]')] as HTMLInputElement[]
  expect(required.map(({ labels }) => labels?.[0].textContent)).toEqual([
    'Region',
    'Bedrock API key or secret access key',
  ])
  const enter = (label: string, text: string) =>
    act(async () => {
      const name = [...document.querySelectorAll('label')].find((item) => item.textContent?.startsWith(label))
      const input = name?.control as HTMLInputElement
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')?.set?.call(input, text)
      input.dispatchEvent(new Event('input', { bubbles: true }))
    })
  await enter('Bedrock API key', 'secret')
  expect(button('Connect')).toHaveProperty('disabled', true)
  await enter('Region', ' us-east-1 ')
  await enter('Access key ID', ' ')
  await click('Connect')
  await sees('Connected.')
  expect(sent).toEqual([{ key: 'secret', fields: { region: 'us-east-1' } }])
})

const namedKey = {
  id: 'team',
  label: 'Platform',
  scope: 'organization',
  provider: 'bedrock',
  status: 'connected',
  is_default: true,
  models: { opencode: ['bedrock/sonnet'], claude: ['sonnet'] },
}

function interceptStarts() {
  const sent: unknown[] = []
  server.use(
    http.post(url('/agent-starts*'), async ({ request }) => {
      sent.push([new URL(request.url).pathname, await request.json(), !!request.headers.get('Idempotency-Key')])
      return HttpResponse.json({ id: 'unused' }, { status: 202 })
    }),
  )
  return sent
}

function inputFor(label: string) {
  const input = [...document.querySelectorAll('label')].find(
    (item) => item.control instanceof HTMLInputElement && item.textContent?.includes(label),
  )?.control
  if (!(input instanceof HTMLInputElement)) throw Error('No field ' + label)
  return input
}

async function enterValue(label: string, text: string) {
  await until(() => expect(inputFor(label)).toBeTruthy())
  await act(async () => {
    const input = inputFor(label)
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')?.set?.call(input, text)
    input.dispatchEvent(new Event('input', { bubbles: true }))
  })
}

const newPlan = { provider: 'claude-plan', status: 'none', models: {} }
const plan = {
  ...newPlan,
  status: 'connected',
  id: 'plan-id',
  label: 'Research',
  scope: 'personal',
  models: { claude: ['sonnet', 'opus'] },
}
const claudePath = '/agent-accounts/claude-plan'

const codexPlan = { provider: 'chatgpt', status: 'connected', models: { codex: ['gpt-a', 'gpt-b'] } }

it.each([false, true])(
  'discloses a Claude handoff to personal ChatGPT and respects opt-out=%s on retry',
  async (off) => {
    const sent: { key: string | null; body: { fallback_agent?: unknown } }[] = []
    server.use(
      http.get(url('/agent-accounts'), () =>
        HttpResponse.json({
          items: [plan, sent.length ? { ...codexPlan, models: { codex: ['gpt-b', 'gpt-a'] } } : codexPlan],
          shared: false,
        }),
      ),
      http.post(url('/agent-starts'), async ({ request }) => {
        sent.push({
          key: request.headers.get('Idempotency-Key'),
          body: (await request.json()) as { fallback_agent?: unknown },
        })
        return new HttpResponse(null, { status: 504 })
      }),
    )
    await open(RoutePath.AGENTS)
    await pick('Agent: OpenCode', 'Claude Code')
    await sees('Codex · ChatGPT · Personal')
    expect(button('Fallback model: gpt-a')).toBeTruthy()
    if (off) await pick('Fallback agent: Codex · ChatGPT · Personal', 'Off')
    await type('Task', 'Review')
    await click('Start')
    await sees('No answer from the server.')
    await until(() => expect(client.isFetching({ queryKey: ['agent-accounts'] })).toBe(0))
    await click('Start')
    await until(() => expect(sent).toHaveLength(2))
    expect(sent[0].body.fallback_agent).toEqual(
      off ? undefined : { agent: 'codex', account: 'chatgpt', model: 'gpt-a' },
    )
    expect(sent[0].key).toBeTruthy()
    expect(sent[1]).toEqual(sent[0])
  },
)

it('requires an explicit paid Claude handoff and sends the full selected OpenCode model', async () => {
  const sent = interceptStarts()
  const key = { ...namedKey, models: { opencode: ['bedrock/small', 'bedrock/large'] } }
  server.use(http.get(url('/agent-accounts'), () => HttpResponse.json({ items: [plan, codexPlan, key], shared: true })))
  await open(RoutePath.AGENTS)
  await pick('Agent: OpenCode', 'Claude Code')
  await pick('Fallback agent: Off', 'OpenCode · Platform · Organization · Bedrock')
  await pick('Fallback model: small', 'large')
  await type('Task', 'Review')
  await click('Start')
  await until(() =>
    expect(sent).toEqual([
      [
        '/v1/org-1/agent-starts',
        expect.objectContaining({
          fallback_agent: { agent: 'opencode', account: 'bedrock', credential_id: key.id, model: 'bedrock/large' },
        }),
        true,
      ],
    ]),
  )
})

it.each(['shared', 'personal only', 'disabled'])(
  'withholds an ineligible Claude handoff under %s policy',
  async (policy) => {
    const sent = interceptStarts()
    server.use(
      http.get(url('/agent-accounts'), () =>
        HttpResponse.json({
          items: [plan, codexPlan, ...(policy === 'shared' ? [] : [namedKey])],
          shared: policy !== 'disabled',
          claude_personal_only: policy === 'personal only',
          claude_automatic_fallback: policy !== 'disabled',
        }),
      ),
    )
    await open(RoutePath.AGENTS)
    await pick('Agent: OpenCode', 'Claude Code')
    expect(page()).not.toContain('After Claude')
    await type('Task', 'Review')
    await click('Start')
    await until(() => expect(sent).toHaveLength(1))
    expect(sent[0]).toEqual([
      '/v1/org-1/agent-starts',
      expect.not.objectContaining({ fallback_agent: expect.anything() }),
      true,
    ])
  },
)

it('blocks a missing Claude handoff model instead of choosing a new paid target', async () => {
  let models = ['one']
  server.use(
    http.get(url('/agent-accounts'), () =>
      HttpResponse.json({
        items: [plan, { provider: 'openai', status: 'connected', models: { codex: models } }],
        shared: false,
      }),
    ),
  )
  await open(RoutePath.AGENTS)
  await pick('Agent: OpenCode', 'Claude Code')
  await type('Task', 'Review')
  await pick('Fallback agent: Off', 'Codex · OpenAI key · Personal')
  await sees('API charges may apply')
  models = ['two']
  await act(() => client.refetchQueries({ queryKey: ['agent-accounts'] }))
  await sees('An account is unavailable.')
  expect(button('Start')).toHaveProperty('disabled', true)
  await pick('Fallback agent: Unavailable', 'Off')
  expect(button('Start')).toHaveProperty('disabled', false)
})

it('refreshes only a managed Claude subscription, preserving age, stale readings and renewal status', async () => {
  const requests: unknown[] = []
  const shared = { ...plan, id: 'team', label: 'Team', scope: 'organization', auto_renew: true }
  server.use(
    http.get(url('/agent-accounts'), () =>
      HttpResponse.json({
        items: [
          shared,
          { ...plan, id: 'setup', label: 'Imported' },
          {
            ...plan,
            auto_renew: true,
            expires_at: '2030-01-01T00:00:00Z',
            usage_at: new Date(Date.now() - (requests.length ? 0 : 15 * 60_000)).toISOString(),
            usage: { five_hour: { utilization: requests.length ? 0.8 : 0.4 } },
          },
        ],
      }),
    ),
    http.post(url(claudePath + '/usage'), async ({ request }) => {
      requests.push(await request.json())
      return new HttpResponse(null, { status: 204 })
    }),
  )
  await open(RoutePath.AGENT_ACCOUNTS)
  await sees('40% used')
  expect(page()).toContain('15 min ago')
  expect(page()).toContain('Out of date')
  expect(page()).toContain('Usage unknown')
  expect(page()).toContain('Renews automatically')
  expect(page()).not.toContain('Sign in again by')
  expect(button('Refresh usage for Team · Organization · Claude')).toBeUndefined()
  expect(button('Refresh usage for Imported · Personal · Claude')).toBeUndefined()
  expect(page()).toContain('Renew manually')
  await click('Refresh usage for Research · Personal · Claude')
  await sees('80% used')
  expect(requests).toEqual([{ id: plan.id }])
  expect(page()).not.toContain('Out of date')
})

it('preserves the last Claude reading after a failed refresh and offers renewal on rejected sign-in', async () => {
  let expired = false
  server.use(
    http.get(url('/agent-accounts'), () =>
      HttpResponse.json({
        items: [
          {
            ...plan,
            auto_renew: true,
            status: expired ? 'expired' : 'connected',
            usage: { seven_day: { utilization: 0.2 } },
          },
        ],
      }),
    ),
    http.post(url(claudePath + '/usage'), () => new HttpResponse(null, { status: expired ? 409 : 503 })),
  )
  await open(RoutePath.AGENT_ACCOUNTS)
  const refresh = 'Refresh usage for Research · Personal · Claude'
  await click(refresh)
  await sees('Could not refresh usage. Try again later.')
  expect(page()).toContain('20% used')
  expired = true
  await click(refresh)
  await sees('Renew the subscription to check usage.')
  expect(button(refresh)).toBeUndefined()
  await click('Renew Research · Personal · Claude')
  await sees('Browser sign-in renews automatically.')
  await click('Use a setup token')
  await sees('Renew setup tokens manually.')
})

it.each([
  ['opencode', 'OpenCode', 'bedrock/large'],
  ['codex', 'Codex', 'gpt-a'],
])(
  'shows the Claude handoff payer in the same conversation and queues follow-ups for %s',
  async (target, name, model) => {
    const agent = { ...TERMINAL_ENTRY, agent_id: 'claude_1', account: 'claude-plan' }
    localStorage.setItem(LocalStorageKey.AgentFollowUps, 'steer')
    server.use(
      ...serveSaved(() => ({ turns: [{ id: 't', status: 'running', items: [said('t', 'Read this')] }] })),
      http.get(url('/agents'), () => HttpResponse.json({ items: [agent] })),
      http.get(url('/agent-keys/boxes/box-claude'), () =>
        HttpResponse.json({
          status: 'active',
          label: 'Platform',
          scope: 'organization',
          switched: true,
          fallback_agent: target,
          model,
        }),
      ),
    )
    await open('/dashboard/agents/box-claude/claude_1')
    await sees(`Switched to ${name} · ${model}`)
    expect(page()).toContain('Platform · Organization')
    expect(page()).toContain('Read this')
    expect(button('Queue')).toBeTruthy()
    expect(button('Send now')).toBeUndefined()
    expect(button('Stop')).toBeTruthy()
  },
)

it('prefers a connected personal Claude subscription to the organization default key', async () => {
  const items = [namedKey, newPlan, plan]
  server.use(http.get(url('/agent-accounts'), () => HttpResponse.json({ items })))
  await open(RoutePath.AGENTS)
  await pick('Agent: OpenCode', 'Claude Code')
  expect(button('Account: Platform')).toBeUndefined()
  expect(button('Account: Research')).toBeTruthy()
})

it('selects up to four compatible Claude subscriptions in scope and saved order, skipping exhausted plans', async () => {
  const sent = interceptStarts()
  const later = new Date(Date.now() + 3600_000).toISOString()
  const ids = ['team', 'held', 'late', 'early', 'reset', 'other', 'fifth']
  const items = [
    { ...plan, id: 'team', label: 'Shared', scope: 'organization' },
    { ...plan, id: 'held', label: 'On hold', limited_until: later },
    { ...plan, fallback_ids_by_model: { 'claude/sonnet': ids } },
    { ...plan, id: 'early', label: 'First' },
    { ...plan, id: 'late', label: 'Second' },
    { ...plan, id: 'reset', label: 'Available', limited_until: '2020-01-01T00:00:00Z' },
    { ...plan, id: 'other', label: 'Other model', models: { claude: ['opus'] } },
    { ...plan, id: 'fifth', label: 'Extra', scope: 'organization' },
  ]
  server.use(http.get(url('/agent-accounts'), () => HttpResponse.json({ items })))
  await open(RoutePath.AGENTS)
  await pick('Agent: OpenCode', 'Claude Code')
  await sees('First · Personal → Second · Personal → Available · Personal → Shared · Organization')
  expect(inputFor('On hold').checked).toBe(false)
  expect(inputFor('Extra').checked).toBe(false)
  expect(page()).not.toContain('Other model')
  await type('Task', 'Review')
  await click('Start')
  await until(() =>
    expect(sent).toEqual([
      [
        '/v1/org-1/agent-starts',
        expect.objectContaining({
          credential_id: plan.id,
          fallback_ids: ['early', 'late', 'reset', 'team'],
        }),
        true,
      ],
    ]),
  )
})

it.each(['manual', 'policy'])('keeps automatic Claude subscription fallback off after a %s opt-out', async (mode) => {
  const sent = interceptStarts()
  const secondary = { ...plan, id: 'two', label: 'Second' }
  const fallback_ids_by_model = { 'claude/sonnet': ['two'], 'claude/opus': ['two'] }
  const items = [{ ...plan, fallback_ids_by_model }, secondary]
  server.use(
    http.get(url('/agent-accounts'), () => HttpResponse.json({ items, claude_automatic_fallback: mode === 'manual' })),
  )
  await open(RoutePath.AGENTS)
  await pick('Agent: OpenCode', 'Claude Code')
  if (mode === 'manual') {
    await act(async () => document.querySelector('summary')?.click())
    await click('Turn off fallback')
  } else expect(document.querySelector('summary')).toBeNull()
  await pick('Model: sonnet', 'opus')
  items.reverse()
  await act(() => client.refetchQueries({ queryKey: ['agent-accounts'] }))
  await type('Task', 'Review')
  await click('Start')
  await until(() =>
    expect(sent).toEqual([
      [
        '/v1/org-1/agent-starts',
        {
          credential_id: plan.id,
          agent: 'claude',
          account: 'claude-plan',
          task: 'Review',
          model: 'opus',
        },
        true,
      ],
    ]),
  )
})

it.each([
  { automatic: false, otherLimited: false },
  { automatic: true, otherLimited: true },
])(
  'keeps the first personal Claude subscription at its limit with $automatic fallback and other plans limited=$otherLimited',
  async ({ automatic, otherLimited }) => {
    const sent = interceptStarts()
    const limited = new Date(Date.now() + 3600_000).toISOString()
    const other = { ...plan, limited_until: otherLimited ? limited : undefined }
    const items = [
      { ...other, id: 'shared', scope: 'organization', label: 'Shared' },
      { ...plan, limited_until: limited, fallback_ids_by_model: { 'claude/sonnet': ['shared', 'second'] } },
      { ...other, id: 'second', label: 'Second' },
    ]
    server.use(
      http.get(url('/agent-accounts'), () => HttpResponse.json({ items, claude_automatic_fallback: automatic })),
    )
    await open(RoutePath.AGENTS)
    await pick('Agent: OpenCode', 'Claude Code')
    await type('Task', 'Review')
    await click('Start')
    await until(() => expect(sent).toHaveLength(1))
    expect(sent).toEqual([
      [
        '/v1/org-1/agent-starts',
        {
          credential_id: plan.id,
          agent: 'claude',
          account: 'claude-plan',
          task: 'Review',
          model: 'sonnet',
        },
        true,
      ],
    ])
  },
)

it.each(['new limit', 'reset', 'payer change'])(
  'retries an unanswered Claude subscription start unchanged after a %s',
  async (change) => {
    const sent: { key: string | null; body: unknown }[] = []
    const limited = new Date(Date.now() + 3600_000).toISOString()
    let refreshed = false
    server.use(
      http.get(url('/agent-accounts'), () => {
        refreshed = sent.length > 0
        return HttpResponse.json({
          items: [
            {
              ...plan,
              limited_until: refreshed && change === 'payer change' ? limited : undefined,
              fallback_ids_by_model: { 'claude/sonnet': ['other'] },
            },
            {
              ...plan,
              id: 'other',
              label: 'Backup',
              limited_until: (change === 'reset' ? !refreshed : change === 'new limit' && refreshed)
                ? limited
                : undefined,
            },
          ],
        })
      }),
      http.post(url('/agent-starts'), async ({ request }) => {
        sent.push({ key: request.headers.get('Idempotency-Key'), body: await request.json() })
        return change === 'new limit' ? HttpResponse.error() : new HttpResponse(null, { status: 504 })
      }),
    )
    await open(RoutePath.AGENTS)
    await pick('Agent: OpenCode', 'Claude Code')
    await type('Task', 'Review')
    await click('Start')
    await sees('No answer from the server. Press Start again.')
    await until(() => expect(refreshed && !client.isFetching({ queryKey: ['agent-accounts'] })).toBe(true))
    const shown = button('Account: Research')
    const fallback = document.querySelector('summary')?.textContent
    await click('Start')
    await until(() => expect(sent).toHaveLength(2))
    expect(sent[0].key).toBeTruthy()
    expect(sent[1]).toEqual(sent[0])
    expect(shown).toBeTruthy()
    expect(fallback).toContain(change === 'reset' ? 'Off' : 'Backup · Personal')
    await sees('No answer from the server. Press Start again.')
    await type('Task', 'Review the tests')
    await click('Start')
    await until(() => expect(sent).toHaveLength(3))
    expect(sent[2].key).not.toBe(sent[0].key)
  },
)

it('keeps a manually selected Claude subscription when a new usage report says it is exhausted', async () => {
  const sent = interceptStarts()
  let limited_until: string | undefined
  server.use(
    http.get(url('/agent-accounts'), () =>
      HttpResponse.json({ items: [plan, { ...plan, id: 'two', label: 'Second', limited_until }] }),
    ),
  )
  await open(RoutePath.AGENTS)
  await pick('Agent: OpenCode', 'Claude Code')
  await pick('Account: Research', 'Second · Personal · Claude')
  limited_until = new Date(Date.now() + 60_000).toISOString()
  await act(() => client.refetchQueries({ queryKey: ['agent-accounts'] }))
  await sees('Limit reached · Try again')
  await type('Task', 'Review')
  await click('Start')
  await until(() =>
    expect(sent).toEqual([['/v1/org-1/agent-starts', expect.objectContaining({ credential_id: 'two' }), true]]),
  )
})

it('reorders only the selected Claude subscription scope and keeps shared rows read-only for members', async () => {
  const personal = [
    plan,
    { ...plan, id: 'second', label: 'Second' },
    { ...plan, id: 'third', label: 'Third', status: 'expired' },
  ]
  const shared = personal.map((item) => ({ ...item, scope: 'organization', id: item.id + '-shared' }))
  const changes: unknown[] = []
  server.use(
    http.get(url('/agent-accounts'), () =>
      HttpResponse.json({ items: [newPlan, ...shared, ...personal], can_manage: false }),
    ),
    http.post(url(claudePath + '/order'), async ({ request }) => {
      changes.push(await request.json())
      personal.unshift(...personal.splice(1, 1))
      return new HttpResponse(null, { status: 204 })
    }),
  )
  await open(RoutePath.AGENT_ACCOUNTS)
  await sees('Personal Claude subscriptions')
  expect(button('Move Research · Organization down')).toBeUndefined()
  expect(button('Move Research · Personal up')?.getAttribute('aria-disabled')).toBe('true')
  await click('Move Second · Personal up')
  await sees('Subscription order saved.')
  expect(changes).toEqual([{ ids: ['second', plan.id, 'third'] }])
  expect(document.querySelector('[aria-label="Personal Claude subscriptions"] li h3')?.textContent).toContain('Second')
})

it('lets an owner change automatic Claude subscription fallback independently of the personal plan requirement', async () => {
  const changes: unknown[] = []
  server.use(
    http.get(url('/agent-accounts'), () =>
      HttpResponse.json({
        items: [newPlan],
        can_manage: true,
        claude_personal_only: true,
        claude_automatic_fallback: !changes.length,
      }),
    ),
    http.post(url(claudePath + '/policy'), async ({ request }) => {
      changes.push(await request.json())
      return new HttpResponse(null, { status: 204 })
    }),
  )
  await open(RoutePath.AGENT_ACCOUNTS)
  await sees('Automatically try other Claude subscriptions')
  await act(async () => inputFor('Automatically try').click())
  await until(() => expect(inputFor('Automatically try').checked).toBe(false))
  expect(inputFor('Require personal').checked).toBe(true)
  expect(changes).toEqual([{ automatic_fallback: false }])
})

const authorize = 'https://claude.ai/oauth/authorize?state=example'
const loginId = 'cafeface-cafe-41fe-86ff-111111111111'
function loginStream(link = authorize) {
  let end: () => void
  let drop: () => void
  const data = new ReadableStream({
    start(controller) {
      const message = JSON.stringify({ id: loginId, url: link, expires_at: new Date(Date.now() + 60_000) })
      controller.enqueue(new TextEncoder().encode(message.slice(0, 12)))
      controller.enqueue(new TextEncoder().encode(message.slice(12) + '\n'))
      end = () => controller.close()
      drop = () => controller.error(new TypeError('Connection interrupted'))
    },
  })
  return {
    response: new HttpResponse(data, { headers: { 'Content-Type': 'application/x-ndjson' } }),
    end: () => end(),
    drop: () => drop(),
  }
}

it('requires renewal for a duplicate Claude subscription name and binds the keep chats choice to both requests', async () => {
  const login = loginStream()
  const bodies: unknown[] = []
  server.use(
    http.get(url('/agent-accounts'), () => HttpResponse.json({ items: [newPlan, plan], can_manage: false })),
    http.post(url(claudePath + '/connect'), async ({ request }) => {
      bodies.push(await request.json())
      return login.response
    }),
    http.post(url(claudePath + '/complete'), async ({ request }) => {
      bodies.push(await request.json())
      login.end()
      return HttpResponse.json({ id: plan.id })
    }),
  )
  await open(RoutePath.AGENT_ACCOUNTS)
  await click('Connect Claude subscription')
  await enterValue('Account name', ' Research ')
  await sees('This name is already in use.')
  expect(button('Continue in browser')).toBeUndefined()
  await click('Renew Research')
  expect(inputFor('Keep existing chats').checked).toBe(false)
  await act(async () => inputFor('Keep existing chats').click())
  await click('Continue in browser')
  await sees('Open Claude')
  expect(inputFor('Keep existing chats').disabled).toBe(true)
  await enterValue('Authorization code', 'private-code')
  await click('Connect')
  const binding = { scope: plan.scope, label: plan.label, id: plan.id, keep_chats: true }
  await until(() => expect(bodies).toEqual([binding, { ...binding, attempt_id: loginId, code: 'private-code' }]))
})

it('connects an organization Claude subscription through the browser, preserving the chosen model and task', async () => {
  const login = loginStream()
  const bodies: unknown[] = []
  const sent = interceptStarts()
  const items: object[] = [newPlan, { provider: 'claude', status: 'in_box', models: {} }]
  server.use(
    http.get(url('/agent-accounts'), () => HttpResponse.json({ items, can_manage: true, shared: true })),
    http.post(url(claudePath + '/connect'), async ({ request }) => {
      bodies.push(await request.json())
      return login.response
    }),
    http.post(url(claudePath + '/complete'), async ({ request }) => {
      bodies.push(await request.json())
      login.end()
      await delay(30)
      items.push({ ...plan, scope: 'organization' })
      return HttpResponse.json({ id: plan.id })
    }),
  )
  await open(RoutePath.AGENTS)
  await pick('Agent: OpenCode', 'Claude Code')
  await type('Task', 'Read this project')
  await click('Connect Claude')
  await enterValue('Account name', ' Research ')
  await act(async () => inputFor('Share with the organization').click())
  await click('Continue in browser')
  await sees('Open Claude')
  expect(button('Open Claude')?.getAttribute('href')).toBe(authorize)
  expect(inputFor('Account name').disabled).toBe(true)
  await enterValue('Authorization code', 'private-code')
  await click('Connect')
  await sees('Research · Organization')
  await pick('Model: sonnet', 'opus')
  await click('Start')
  const target = { scope: 'organization', label: 'Research' }
  expect(bodies).toEqual([target, { ...target, attempt_id: loginId, code: 'private-code' }])
  await until(() =>
    expect(sent).toEqual([
      [
        '/v1/org-1/agent-starts',
        {
          agent: 'claude',
          account: 'claude-plan',
          credential_id: 'plan-id',
          task: 'Read this project',
          model: 'opus',
        },
        true,
      ],
    ]),
  )
  expect(where()).not.toContain('private-code')
})

it.each([authorize, 'https://claude.ai.example/oauth/authorize?state=test'])(
  'discards a closed or unsafe Claude subscription sign-in from %s',
  async (link) => {
    const login = loginStream(link)
    server.use(
      http.get(url('/agent-accounts'), () => HttpResponse.json({ items: [newPlan] })),
      http.post(url(claudePath + '/connect'), () => login.response),
    )
    await open(RoutePath.AGENT_ACCOUNTS)
    await click('Connect Claude subscription')
    await enterValue('Account name', 'Mine')
    await click('Continue in browser')
    if (link === authorize) {
      await sees('Open Claude')
      await act(async () => login.end())
    }
    await sees(link === authorize ? 'Sign-in closed.' : 'Could not open Claude.')
    expect(button('Open Claude')).toBeUndefined()
    expect(button('Continue in browser')).toHaveProperty('disabled', false)
  },
)

it.each([
  { waiting: true, failures: 0 },
  { waiting: true, failures: 1 },
  { waiting: true, failures: 2 },
  { waiting: false, failures: 0 },
])(
  'checks a dropped Claude sign-in stream before discarding the code field, waiting=$waiting failures=$failures',
  async ({ waiting, failures }) => {
    const login = loginStream()
    const checks: unknown[] = []
    const complete = vi.fn()
    server.use(
      http.get(url('/agent-accounts'), () => HttpResponse.json({ items: [newPlan] })),
      http.post(url(claudePath + '/connect'), () => login.response),
      http.post(url(claudePath + '/attempt'), async ({ request }) => {
        checks.push(await request.json())
        if (checks.length <= failures)
          return checks.length === 1 ? new HttpResponse(null, { status: 503 }) : HttpResponse.error()
        return HttpResponse.json({ waiting })
      }),
      http.post(url(claudePath + '/complete'), async ({ request }) => {
        complete(await request.json())
        return HttpResponse.json({ id: plan.id })
      }),
    )
    await open(RoutePath.AGENT_ACCOUNTS)
    await click('Connect Claude subscription')
    await enterValue('Account name', 'Mine')
    await click('Continue in browser')
    await sees('Open Claude')
    await enterValue('Authorization code', 'private-code')
    await act(async () => login.drop())
    const target = { scope: 'personal', label: 'Mine', attempt_id: loginId }
    if (waiting) {
      expect(button('Open Claude')?.getAttribute('href')).toBe(authorize)
      const check = { ...target, action: 'check' }
      await until(() => expect(checks).toEqual(Array(failures + 1).fill(check)))
      await click('Connect')
      await until(() => expect(complete).toHaveBeenCalledWith({ ...target, code: 'private-code' }))
    } else {
      await sees('Sign-in closed.')
      expect(button('Open Claude')).toBeUndefined()
      expect(complete).not.toHaveBeenCalled()
    }
  },
)

it('cancels the Claude subscription sign-in stream when the dialog closes', async () => {
  const login = loginStream()
  const aborted = vi.fn()
  const cancelled = vi.fn()
  server.use(
    http.get(url('/agent-accounts'), () => HttpResponse.json({ items: [newPlan] })),
    http.post(url(claudePath + '/connect'), ({ request }) => {
      request.signal.addEventListener('abort', aborted)
      return login.response
    }),
    http.post(url(claudePath + '/attempt'), async ({ request }) => {
      cancelled(await request.json())
      return HttpResponse.json({ waiting: false })
    }),
  )
  await open(RoutePath.AGENT_ACCOUNTS)
  await click('Connect Claude subscription')
  await enterValue('Account name', 'Mine')
  await click('Continue in browser')
  await sees('Open Claude')
  expect(aborted).not.toHaveBeenCalled()
  await click('Close')
  await until(() => expect(aborted).toHaveBeenCalledOnce())
  await until(() =>
    expect(cancelled).toHaveBeenCalledWith({
      scope: 'personal',
      label: 'Mine',
      attempt_id: loginId,
      action: 'cancel',
    }),
  )
})

it('shows each reported Claude subscription usage window and its own local reset time', async () => {
  const first = '2027-01-03T13:00:00Z'
  const second = '2027-01-07T15:00:00Z'
  const usage = {
    five_hour: { utilization: 0.375, reset_at: first },
    seven_day: { utilization: 0, reset_at: second },
  }
  const local = (iso: string) => new Date(iso).toLocaleString(undefined, { dateStyle: 'short', timeStyle: 'short' })
  server.use(
    http.get(url('/agent-accounts'), () => HttpResponse.json({ items: [{ ...plan, usage, usage_at: first }] })),
  )
  await open(RoutePath.AGENT_ACCOUNTS)
  await sees('5 hours · 37.5% used · Resets ' + local(first))
  expect(page()).toContain('Last reported ' + local(first))
  expect(page()).toContain('7 days · 0% used · Resets ' + local(second))
})

it('shows a full Claude subscription usage window in chat without guessing missing limits or reset times', async () => {
  const agent = { ...TERMINAL_ENTRY, agent_id: 'claude_1', account: 'claude-plan' }
  const usage = { seven_day: { utilization: 1 } }
  const payer = { status: 'quota', label: 'Mine', scope: 'personal', switched: false, usage }
  server.use(
    ...serveSaved(() => ({ turns: [{ id: 't', status: 'failed', items: [said('t', 'Read this')] }] })),
    http.get(url('/agents'), () => HttpResponse.json({ items: [agent] })),
    http.get(url('/agent-keys/boxes/box-claude'), () => HttpResponse.json(payer)),
  )
  await open('/dashboard/agents/box-claude/claude_1')
  await sees('7 days · 100% used')
  expect(page()).toContain('Quota reached')
  expect(page()).not.toContain('5 hours')
  expect(page()).not.toContain('Resets')
})

it('shows the Claude subscription reset, how to stop waiting, and the new payer after switching', async () => {
  const agent = { ...TERMINAL_ENTRY, agent_id: 'claude_1', account: 'claude-plan' }
  let switched = false
  const reset_at = '2027-01-07T15:00:00Z'
  server.use(
    ...serveSaved(() => ({ turns: [{ id: 't', status: 'running', items: [said('t', 'Read this')] }] })),
    http.get(url('/agents'), () => HttpResponse.json({ items: [agent] })),
    http.get(url('/agent-keys/boxes/box-claude'), () =>
      HttpResponse.json(
        switched
          ? { status: 'active', label: 'Backup', scope: 'organization', switched }
          : { status: 'quota', label: 'Mine', scope: 'personal', switched, reset_at },
      ),
    ),
  )
  await open('/dashboard/agents/box-claude/claude_1')
  await sees('Limit reached. Resets ' + new Date(reset_at).toLocaleString())
  await sees('The Box stays running while Claude waits')
  expect(button('Stop')).toBeTruthy()
  switched = true
  await act(() => client.refetchQueries({ queryKey: ['agent-session-key'] }))
  await sees('Switched to Backup · Organization.')
  expect(page()).not.toContain('The Box stays running')
})

it('waits for the Claude subscription payer before letting a teammate send a message', async () => {
  const agent = { ...TERMINAL_ENTRY, agent_id: 'claude_1' }
  const payer = { status: 'active', label: 'Workspace owner', scope: 'personal', switched: false }
  let visible = false
  server.use(
    ...serveSaved(() => ({ turns: [{ id: 't', status: 'completed', items: [said('t', 'Read this')] }] })),
    http.get(url('/agents'), () => HttpResponse.json({ items: [agent] })),
    http.get(url('/agent-keys/boxes/box-claude'), () => HttpResponse.json(visible ? payer : null)),
  )
  await open('/dashboard/agents/box-claude/claude_1')
  await sees('Could not confirm who pays.')
  await type('Message', 'Continue')
  expect(button('Send')).toHaveProperty('disabled', true)
  visible = true
  await click('Try again')
  await sees('Using Workspace owner · Personal.')
  expect(button('Send')).toHaveProperty('disabled', false)
  expect(field('Message')).toBe('Continue')
})

it('renews and removes a personal Claude subscription without using the key endpoints or retaining the token', async () => {
  const calls: unknown[] = []
  let status = 'expired'
  const items = () => [
    newPlan,
    { ...plan, id: 'shared', scope: 'organization' },
    ...(status === 'removed' ? [] : [{ ...plan, status, expires_at: '2030-01-01T00:00:00Z' }]),
  ]
  server.use(
    http.get(url('/agent-accounts'), () => HttpResponse.json({ items: items(), can_manage: false })),
    http.post(url(claudePath + '/complete'), async ({ request }) => {
      calls.push(await request.json())
      status = 'connected'
      return HttpResponse.json({ id: plan.id })
    }),
    http.delete(url(claudePath + '/plan-id'), () => {
      status = 'removed'
      return new HttpResponse(null, { status: 204 })
    }),
  )
  await open(RoutePath.AGENT_ACCOUNTS)
  await sees('Sign-in expired')
  expect(button('Renew Research · Organization · Claude')).toBeUndefined()
  expect(document.querySelector('section[aria-label="Named keys"]')).toBeNull()
  await click('Renew Research · Personal · Claude')
  expect(inputFor('Account name').readOnly).toBe(true)
  await click('Use a setup token')
  await enterValue('Setup token', ' demo-setup-token ')
  await click('Connect')
  await sees('Sign in again by')
  expect(calls).toEqual([{ scope: 'personal', id: plan.id, label: plan.label, token: 'demo-setup-token' }])
  expect(
    JSON.stringify([
      localStorage,
      sessionStorage,
      client
        .getQueryCache()
        .getAll()
        .map((q) => q.state),
      client
        .getMutationCache()
        .getAll()
        .map((m) => m.state),
    ]),
  ).not.toContain('demo-setup-token')
  await click('Remove Research · Personal · Claude')
  await click('Remove')
  await until(() => expect(page()).not.toContain('Research · Personal'))
})

it('offers to renew an expired personal Claude subscription before adding a new plan', async () => {
  const items = [newPlan, { ...plan, status: 'expired', models: {} }]
  server.use(http.get(url('/agent-accounts'), () => HttpResponse.json({ items, can_manage: false })))
  await open(RoutePath.AGENTS)
  await pick('Agent: OpenCode', 'Claude Code')
  await click('Sign in to Claude')
  await sees('Renew Research')
  expect(inputFor('Account name').readOnly).toBe(true)
  expect(inputFor('Account name').value).toBe('Research')
})

it('keeps the independent Claude terminal beside a saved Claude subscription', async () => {
  const sent = interceptStarts()
  const items = [newPlan, plan, { provider: 'claude', status: 'in_box', models: {} }]
  server.use(http.get(url('/agent-accounts'), () => HttpResponse.json({ items, shared: true })))
  await open(RoutePath.AGENTS)
  await pick('Agent: OpenCode', 'Claude Code')
  await sees('Anyone with access to this Box can spend on this plan.')
  await pick('Account: Research', 'Claude in terminal')
  await click('Open')
  await until(() => expect(sent).toEqual([['/v1/org-1/agent-starts/terminal', { agent: 'claude' }, true]]))
})

it('lets owners require a personal Claude subscription and keeps the sharing choice out of setup', async () => {
  let policy = false
  server.use(
    http.get(url('/agent-accounts'), () =>
      HttpResponse.json({
        items: [newPlan, { ...plan, scope: 'organization', models: policy ? {} : plan.models }],
        can_manage: true,
        claude_personal_only: policy,
      }),
    ),
    http.post(url(claudePath + '/policy'), async ({ request }) => {
      policy = ((await request.json()) as { personal_only: boolean }).personal_only
      return new HttpResponse(null, { status: 204 })
    }),
  )
  await open(RoutePath.AGENT_ACCOUNTS)
  await sees('Require personal Claude subscriptions')
  await act(async () => inputFor('Require personal').click())
  await sees('even as a fallback, lose access.')
  await click('Cancel')
  expect(policy).toBe(false)
  await act(async () => inputFor('Require personal').click())
  await click('Require personal plans')
  await until(() => expect(inputFor('Require personal').checked).toBe(true))
  expect(button('Renew Research · Organization · Claude')).toBeUndefined()
  expect(button('Remove Research · Organization · Claude')).toBeTruthy()
  await click('Connect Claude subscription')
  await sees('Only you can select this plan.')
  expect(page()).not.toContain('Share with the organization')
})

it('keeps the repository and optional task when signing in inside the Box', async () => {
  const sent = interceptStarts()
  await open(RoutePath.AGENTS)
  await type('Task', 'Fix the build')
  await click('Repository: No repository')
  await enterValue('Public GitHub repository', 'octocat/hello')
  await click('Use')
  await pick('Agent: OpenCode', 'Claude Code')
  await click('Open')
  await until(() =>
    expect(sent).toEqual([
      [
        '/v1/org-1/agent-starts/terminal',
        { agent: 'claude', task: 'Fix the build', repository: 'octocat/hello' },
        true,
      ],
    ]),
  )
})

it.each([
  ['on', ['two', 'one']],
  ['off', undefined],
])('starts native Claude with fallback %s and only the compatible named keys', async (_, ids) => {
  const sent = interceptStarts()
  const items = [
    { ...namedKey, fallback_ids_by_model: { 'claude/sonnet': ['one', 'two', 'other', 'wrong'] } },
    { ...namedKey, id: 'one', label: 'First', is_default: false },
    { ...namedKey, id: 'two', label: 'Second', is_default: false },
    { ...namedKey, id: 'other', label: 'Wrong model', is_default: false, models: { claude: ['haiku'] } },
    { ...namedKey, id: 'wrong', label: 'Wrong agent', is_default: false, models: { opencode: ['bedrock/sonnet'] } },
  ]
  server.use(http.get(url('/agent-accounts'), () => HttpResponse.json({ items })))
  await open(RoutePath.AGENTS)
  await pick('Agent: OpenCode', 'Claude Code')
  await sees('Platform · Organization')
  await type('Task', 'Fix tests')
  await act(async () => document.querySelector('summary')?.click())
  expect(document.querySelector('fieldset')?.textContent).not.toMatch(/Wrong/)
  await act(async () => inputFor('Second').click())
  await act(async () => inputFor('First').click())
  await sees('Second → First')
  if (!ids) await click('Turn off fallback')
  await click('Start')
  await until(() =>
    expect(sent).toEqual([
      [
        '/v1/org-1/agent-starts',
        {
          agent: 'claude',
          account: 'bedrock',
          credential_id: 'team',
          model: 'sonnet',
          task: 'Fix tests',
          ...(ids && { fallback_ids: ids }),
        },
        true,
      ],
    ]),
  )
})

it('shows personal defaults ahead of organization defaults and stops if a selected key disappears', async () => {
  const personal = { ...namedKey, scope: 'personal', label: 'Mine', id: 'mine' }
  const items = [namedKey, personal]
  server.use(http.get(url('/agent-accounts'), () => HttpResponse.json({ items })))
  await open(RoutePath.AGENTS)
  await sees('Mine · Personal')
  await pick('Account: Mine', 'Platform · Organization · Bedrock')
  await type('Task', 'Test app')
  items.shift()
  await act(() => client.refetchQueries({ queryKey: ['agent-accounts'] }))
  await sees('An account is unavailable.')
  expect(button('Start')).toHaveProperty('disabled', true)
  expect(field('Task')).toBe('Test app')
})

it('shows organization keys and usage to members without management actions', async () => {
  const items = [{ ...namedKey, usage: { remaining: 0, limit: 100, reset_at: '2026-12-29T08:00:00Z' } }]
  server.use(http.get(url('/agent-accounts'), () => HttpResponse.json({ items, can_manage: false })))
  await open(RoutePath.AGENT_ACCOUNTS)
  await sees('0 of 100 left · Resets')
  expect(button('Remove Platform · Organization · Bedrock')).toBeUndefined()
  expect(button('Replace Platform · Organization · Bedrock')).toBeUndefined()
})

it('connects a named organization key with an explicit model list and never stores the key', async () => {
  const body: unknown[] = []
  server.use(
    http.post(url('/agent-keys'), async ({ request }) => {
      body.push(await request.json())
      return HttpResponse.json({ id: 'new' })
    }),
  )
  await open(RoutePath.AGENT_ACCOUNTS)
  await click('Add named key')
  await enterValue('Key name', ' Team ')
  await act(async () => inputFor('Share with the organization').click())
  await act(async () => inputFor('Set as organization default').click())
  await enterValue('Allowed models', 'one, two')
  await enterValue('API key', 'sample-test-key')
  await click('Connect')
  await until(() =>
    expect(body).toEqual([
      {
        label: 'Team',
        provider: 'openai',
        scope: 'organization',
        is_default: true,
        key: 'sample-test-key',
        allowed_models: ['one', 'two'],
      },
    ]),
  )
  expect(
    JSON.stringify([
      { ...localStorage },
      { ...sessionStorage },
      client
        .getQueryCache()
        .getAll()
        .map((q) => q.state),
    ]),
  ).not.toContain('sample-test-key')
})

it('reports a switched key, quota and reconnect separately without replaying a turn', async () => {
  const calls = serveAgent({ account: 'openai', status: 'failed' })
  let status = 'quota'
  server.use(
    http.get(url('/agent-keys/boxes/b'), () =>
      HttpResponse.json({
        label: 'Build',
        scope: 'organization',
        switched: true,
        status,
        reset_at: '2026-12-30T08:00:00Z',
      }),
    ),
  )
  await open(AGENT)
  await sees('Switched to Build · Organization.')
  await sees('Quota reached. Continue here after')
  expect(button('Switch and continue')).toBeUndefined()
  expect(page()).not.toContain('This agent can no longer use its account')
  status = 'expired'
  await act(() => client.refetchQueries({ queryKey: ['agent-session-key'] }))
  await sees('Key rejected.')
  expect(page()).not.toContain('Quota reached')
  expect(calls).toEqual([])
})

const quotaKey = {
  label: 'My key',
  scope: 'personal',
  switched: false,
  status: 'quota',
  reset_at: '2026-12-30T08:00:00Z',
  next: { label: 'Build', scope: 'organization', revision: 'offer-1' },
}
const switchedKey = { label: 'Build', scope: 'organization', switched: true, status: 'active' }
const switchPath = '/agent-keys/boxes/b'

it.each(['codex', 'opencode'])('switches a %s payer on quota and waits for a new message', async (provider) => {
  const calls = serveAgent({ account: 'openai', status: 'failed', provider })
  const reply = Promise.withResolvers<void>()
  const switches: unknown[] = []
  let switched = false
  server.use(
    http.get(url(switchPath), () => HttpResponse.json(switched ? switchedKey : quotaKey)),
    http.post(url(switchPath + '/switch'), async ({ request }) => {
      switches.push(await request.json())
      await reply.promise
      switched = true
      return new HttpResponse(null, { status: 204 })
    }),
  )
  await open(AGENT)
  await sees('Quota reached')
  expect(page()).toContain('Build · Organization')
  expect(page()).toContain('whole Box')
  expect(page()).toContain('after ')
  await type('Message', 'Check the files first')
  await click('Switch and continue')
  await until(() => expect(switches).toEqual([{ revision: 'offer-1' }]))
  expect(button('Send')).toHaveProperty('disabled', true)
  await press('Enter')
  await press('Enter', { altKey: true })
  expect(field('Message')).toBe('Check the files first')
  expect(calls).toEqual([])
  reply.resolve()
  await sees('Switched to Build · Organization.')
  await until(() => expect(document.activeElement?.getAttribute('aria-label')).toBe('Message'))
  expect(page()).toContain('Go')
  expect(button('Switch and continue')).toBeUndefined()
  expect(field('Message')).toBe('Check the files first')
  expect(calls).toEqual([])
  await click('Send')
  await until(() => expect(calls).toEqual([['/agents/a/turns', { text: 'Check the files first' }]]))
  expect(switches).toHaveLength(1)
})

it.each(['immediate', 'delayed'])(
  'keeps Send available after %s quota switch confirmation and a failed poll',
  async (confirmation) => {
    const calls = serveAgent({ account: 'openai', status: 'failed' })
    let switches = 0
    let offline = confirmation === 'delayed'
    server.use(
      http.get(url(switchPath), () => {
        if (!switches) return HttpResponse.json(quotaKey)
        return offline ? HttpResponse.error() : HttpResponse.json(switchedKey)
      }),
      http.post(url(switchPath + '/switch'), () => {
        switches++
        return new HttpResponse(null, { status: 204 })
      }),
    )
    const poll = () =>
      act(async () => {
        await client.refetchQueries({ queryKey: ['agent-session-key'] })
        // Let the query notify the page before checking what stayed enabled.
        await delay(0)
      })
    await open(AGENT)
    await sees('Quota reached')
    await type('Message', 'Check the files first')
    await click('Switch and continue')
    if (offline) {
      await sees('Waiting for the Box to confirm')
      expect(button('Send')).toHaveProperty('disabled', true)
      await press('Enter')
      expect(field('Message')).toBe('Check the files first')
      offline = false
      await poll()
    }
    await sees('Switched to Build · Organization.')
    expect(button('Send')).toHaveProperty('disabled', false)
    offline = true
    await poll()
    expect(button('Send')).toHaveProperty('disabled', false)
    expect(page()).not.toContain('Waiting for the Box to confirm')
    expect(field('Message')).toBe('Check the files first')
    expect(calls).toEqual([])
    await click('Send')
    await until(() => expect(calls).toEqual([['/agents/a/turns', { text: 'Check the files first' }]]))
    expect(switches).toBe(1)
  },
)

it.each([409, 504])('refreshes the payer on a %s switch response without replaying', async (status) => {
  const calls = serveAgent({ account: 'openai', status: 'failed' })
  let switches = 0
  server.use(
    http.get(url(switchPath), () => HttpResponse.json(switches ? switchedKey : quotaKey)),
    http.post(url(switchPath + '/switch'), () => {
      switches++
      return HttpResponse.json({}, { status })
    }),
  )
  await open(AGENT)
  await sees('Quota reached')
  await type('Message', 'New turn')
  await click('Switch and continue')
  await sees('Switched to Build · Organization.')
  await sees(status === 409 ? 'Payer choice changed' : 'Switch not confirmed')
  expect(switches).toBe(1)
  expect(button('Switch and continue')).toBeUndefined()
  expect(field('Message')).toBe('New turn')
  expect(calls).toEqual([])
})

it('requires confirmation to retry a quota switch after a lost reply with the same offer', async () => {
  const calls = serveAgent({ account: 'openai', status: 'failed' })
  const switches: unknown[] = []
  let reads = 0
  server.use(
    http.get(url(switchPath), () => {
      reads++
      return HttpResponse.json(switches.length === 2 ? switchedKey : quotaKey)
    }),
    http.post(url(switchPath + '/switch'), async ({ request }) => {
      switches.push(await request.json())
      return switches.length === 1 ? HttpResponse.error() : new HttpResponse(null, { status: 204 })
    }),
  )
  await open(AGENT)
  await sees('Quota reached')
  await type('Message', 'Review the changes')
  const before = reads
  await click('Switch and continue')
  await sees('Switch not confirmed')
  expect(reads).toBeGreaterThan(before)
  expect(button('Switch and continue')).toBeUndefined()
  expect(switches).toEqual([{ revision: 'offer-1' }])
  expect(button('Send')).toHaveProperty('disabled', true)
  expect(button('Confirm switch again')).toBeTruthy()
  await click('Confirm switch again')
  await sees('Switched to Build · Organization.')
  expect(switches).toEqual([{ revision: 'offer-1' }, { revision: 'offer-1' }])
  expect(button('Send')).toHaveProperty('disabled', false)
  expect(field('Message')).toBe('Review the changes')
  expect(calls).toEqual([])
})

it.each(['lost', 409, 504])('allows a follow-up after reset without repeating a %s quota switch', async (status) => {
  const calls = serveAgent({ account: 'openai', status: 'failed' })
  let switches = 0
  server.use(
    http.get(url(switchPath), () => HttpResponse.json({ ...quotaKey, reset_at: '2020-01-01T00:00:00Z' })),
    http.post(url(switchPath + '/switch'), () => {
      switches++
      return status === 'lost' ? HttpResponse.error() : HttpResponse.json({}, { status: Number(status) })
    }),
  )
  await open(AGENT)
  await sees('Quota reached')
  await type('Message', 'Continue after reset')
  await click('Switch and continue')
  await sees(status === 409 ? 'Payer choice changed' : 'Switch not confirmed')
  expect(button('Send')).toHaveProperty('disabled', true)
  expect(button('Back to message')).toBeTruthy()
  await click('Back to message')
  await until(() => expect(button('Send')).toHaveProperty('disabled', false))
  expect(field('Message')).toBe('Continue after reset')
  expect(page()).toContain('Using My key')
  expect(calls).toEqual([])
  await click('Send')
  await until(() => expect(calls).toEqual([['/agents/a/turns', { text: 'Continue after reset' }]]))
  expect(switches).toBe(1)
})

it('does not offer a quota switch on a failed turn when quota was not exhausted', async () => {
  serveAgent({ account: 'openai', status: 'failed' })
  server.use(http.get(url(switchPath), () => HttpResponse.json({ ...quotaKey, status: 'active' })))
  await open(AGENT)
  await sees('Using My key')
  await sees('Go')
  expect(button('Switch and continue')).toBeUndefined()
})

it('does not offer a quota switch with messages waiting after the failure', async () => {
  serveAgent({ account: 'openai', status: 'failed', queue: [{ id: 'q', text: 'Review my draft' }] })
  server.use(http.get(url(switchPath), () => HttpResponse.json(quotaKey)))
  await open(AGENT)
  await sees('Quota reached')
  await sees('Review my draft')
  expect(button('Switch and continue')).toBeUndefined()
})

it.each(['running', 'completed'])('does not offer a quota switch for a %s turn', async (status) => {
  serveAgent({ account: 'openai', status })
  server.use(http.get(url(switchPath), () => HttpResponse.json(quotaKey)))
  await open(AGENT)
  await sees('Quota reached')
  expect(button('Switch and continue')).toBeUndefined()
})

it('keeps a terminal sign-in separate from a named key for the same agent', async () => {
  const sent = interceptStarts()
  const items = [namedKey, { provider: 'claude', status: 'in_box', models: {} }]
  server.use(http.get(url('/agent-accounts'), () => HttpResponse.json({ items })))
  await open(RoutePath.AGENTS)
  await pick('Agent: OpenCode', 'Claude Code')
  await sees('Platform · Organization')
  await type('Task', 'Read the README')
  await pick('Account: Platform', 'Claude subscription')
  await sees('Sign in there')
  expect(page()).not.toContain('Platform')
  expect(document.querySelector('[aria-label^="Model:"]')).toBeNull()
  await click('Open')
  await until(() =>
    expect(sent).toEqual([['/v1/org-1/agent-starts/terminal', { agent: 'claude', task: 'Read the README' }, true]]),
  )
})

it('limits fallback to four keys and excludes OpenCode Go even for named keys', async () => {
  const items = [
    { ...namedKey, fallback_ids_by_model: { 'opencode/bedrock/sonnet': ['0', '1', '2', '3', '4'] } },
    ...Array.from({ length: 5 }, (_, i) => ({ ...namedKey, id: String(i), label: 'Backup ' + i, is_default: false })),
  ]
  let provider = 'bedrock'
  server.use(
    http.get(url('/agent-accounts'), () =>
      HttpResponse.json({ items: items.map((item) => ({ ...item, provider, scope: 'personal' })) }),
    ),
  )
  await open(RoutePath.AGENTS)
  await sees('Platform · Personal')
  await act(async () => document.querySelector('summary')?.click())
  for (let i = 0; i < 4; i++) await act(async () => inputFor('Backup ' + i).click())
  expect(inputFor('Backup 4').disabled).toBe(true)
  await click('Turn off fallback')
  provider = 'opencode-go'
  await act(() => client.refetchQueries({ queryKey: ['agent-accounts'] }))
  await sees('OpenCode Go')
  expect(page()).not.toContain('Fallback')
})

const goKey = { ...namedKey, provider: 'opencode-go', models: { opencode: ['opencode-go/example'] } }

it('only lets a team owner save OpenCode Go for personal use', async () => {
  const body: unknown[] = []
  server.use(
    http.get(url('/agent-accounts'), () =>
      HttpResponse.json({
        items: [{ provider: 'opencode-go', status: 'none', models: {} }, goKey],
        can_manage: true,
        shared: true,
      }),
    ),
    http.post(url('/agent-keys'), async ({ request }) => {
      body.push(await request.json())
      return HttpResponse.json({ id: 'personal' })
    }),
  )
  await open(RoutePath.AGENT_ACCOUNTS)
  await click('Add named key')
  await enterValue('Key name', 'My Go')
  expect(page()).not.toContain('Share with the organization')
  expect(button('Replace Platform · Organization · OpenCode Go')).toBeUndefined()
  await enterValue('API key', 'sample')
  await click('Connect')
  await until(() => expect(body).toEqual([expect.objectContaining({ provider: 'opencode-go', scope: 'personal' })]))
})

it('never offers a shared OpenCode Go default and can start with the personal key in a team', async () => {
  const sent = interceptStarts()
  const items = [goKey, { ...goKey, scope: 'personal', id: 'mine', label: 'Mine', is_default: false }]
  server.use(http.get(url('/agent-accounts'), () => HttpResponse.json({ items, can_manage: true, shared: true })))
  await open(RoutePath.AGENTS)
  await sees('OpenCode Go')
  expect(button('Account: Mine')).toBeTruthy()
  await act(async () =>
    button('Account: Mine')?.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true })),
  )
  await sees('Manage agent accounts')
  expect(page()).not.toContain('Platform')
  await act(async () => document.querySelector<HTMLElement>('[role="menuitem"]')?.click())
  await type('Task', 'Read my file')
  await click('Start')
  await until(() =>
    expect(sent).toEqual([
      ['/v1/org-1/agent-starts', expect.objectContaining({ account: 'opencode-go', credential_id: 'mine' }), true],
    ]),
  )
})

it('offers fallback only for server-approved peers with the same model, endpoint and format', async () => {
  const base = { ...namedKey, provider: 'openai-compatible', models: { opencode: ['custom/example'] } }
  const items = [
    { ...base, fallback_ids_by_model: { 'opencode/custom/example': ['peer'] } },
    { ...base, id: 'peer', label: 'Same server' },
    { ...base, id: 'endpoint', label: 'Other server' },
    { ...base, id: 'format', label: 'Other format' },
  ]
  server.use(http.get(url('/agent-accounts'), () => HttpResponse.json({ items })))
  await open(RoutePath.AGENTS)
  await sees('Platform · Organization')
  await act(async () => document.querySelector('summary')?.click())
  expect(document.querySelector('fieldset')?.textContent).toContain('Same server')
  expect(document.querySelector('fieldset')?.textContent).not.toMatch(/Other server|Other format/)
})

it('matches Foundry fallback to the selected deployment and clears it when the format differs', async () => {
  const base = { ...namedKey, provider: 'foundry', models: { opencode: ['foundry/same', 'foundry/mixed'] } }
  const items = [
    { ...base, fallback_ids_by_model: { 'opencode/foundry/same': ['peer'] } },
    { ...base, id: 'peer', label: 'Backup', is_default: false },
  ]
  server.use(http.get(url('/agent-accounts'), () => HttpResponse.json({ items })))
  await open(RoutePath.AGENTS)
  await sees('Platform · Organization')
  expect(page()).toContain('Fallback')
  await act(async () => document.querySelector('summary')?.click())
  expect(document.querySelector('fieldset')?.textContent).toContain('Backup')
  await act(async () => inputFor('Backup').click())
  await pick('Model: same', 'mixed')
  expect(page()).not.toContain('Fallback')
  await pick('Model: mixed', 'same')
  expect(inputFor('Backup').checked).toBe(false)
})

it('hides fallback when no server eligibility list is available', async () => {
  const items = [namedKey, { ...namedKey, id: 'other', label: 'Other' }]
  server.use(http.get(url('/agent-accounts'), () => HttpResponse.json({ items })))
  await open(RoutePath.AGENTS)
  await sees('Platform · Organization')
  expect(page()).not.toContain('Fallback')
})

it.each([
  ['ChatGPT subscription', '/agent-accounts/chatgpt'],
  ['Platform · Organization · Bedrock', '/agent-keys/team'],
])('returns to the page while removal of %s waits for a connection', async (name, path) => {
  let requests = 0
  const items = [namedKey, { provider: 'chatgpt', status: 'connected', models: {} }]
  server.use(
    http.get(url('/agent-accounts'), () => HttpResponse.json({ items, can_manage: true })),
    http.delete(url(path), () => {
      requests++
      return HttpResponse.json({})
    }),
  )
  await open(RoutePath.AGENT_ACCOUNTS)
  const action = 'Remove ' + name
  await click(action)
  const trigger = button(action)
  onlineManager.setOnline(false)
  try {
    await click('Remove')
    await until(() => expect(document.querySelector('[role="alertdialog"]')).toBeNull(), 800)
    expect(trigger?.matches(':disabled')).toBe(true)
    expect(requests).toBe(0)
  } finally {
    onlineManager.setOnline(true)
  }
  await until(() => expect(requests).toBe(1))
  await until(() => expect(trigger?.matches(':disabled')).toBe(false))
})

it('keeps focus on the accounts page when the last named key disappears', async () => {
  let items = [namedKey]
  server.use(
    http.get(url('/agent-accounts'), () => HttpResponse.json({ items, can_manage: true })),
    http.delete(url('/agent-keys/team'), () => {
      items = []
      return HttpResponse.json({})
    }),
  )
  await open(RoutePath.AGENT_ACCOUNTS)
  const name = 'Remove Platform · Organization · Bedrock'
  await until(() => expect(button(name)).toBeTruthy())
  button(name)?.focus()
  await click(name)
  await click('Remove')
  await until(() => expect(button(name)).toBeUndefined())
  await until(() => expect(document.querySelector('main')?.contains(document.activeElement)).toBe(true), 800)
})

it('reports a named key validation error without blaming the password', async () => {
  server.use(http.post(url('/agent-keys'), () => HttpResponse.json({ message: 'Unknown model' }, { status: 422 })))
  await open(RoutePath.AGENT_ACCOUNTS)
  await click('Add named key')
  await enterValue('Key name', 'Team')
  await enterValue('Allowed models', 'unknown')
  await enterValue('API key', 'sample-test-key')
  await click('Connect')
  await until(() => expect(document.getElementById('agent-key-problem')?.textContent).toBeTruthy())
  expect(inputFor('API key').getAttribute('aria-invalid')).not.toBe('true')
})

it('keeps the provider fixed while a named key is saving', async () => {
  const save = Promise.withResolvers<void>()
  server.use(
    http.post(url('/agent-keys'), async () => {
      await save.promise
      return HttpResponse.json({}, { status: 422 })
    }),
  )
  await open(RoutePath.AGENT_ACCOUNTS)
  await click('Add named key')
  await enterValue('Key name', 'Team')
  await enterValue('API key', 'sample-test-key')
  await click('Connect')
  await sees('Checking…')
  const provider = document.querySelector('[role="dialog"] select')
  expect(provider?.matches(':disabled')).toBe(true)
  save.resolve()
  await until(() => expect(provider?.matches(':disabled')).toBe(false))
})

it.each(['OpenAI deployments', 'Claude deployments'])('accepts %s alone for Foundry', async (label) => {
  await open(RoutePath.AGENT_ACCOUNTS)
  await click('Connect Microsoft Foundry key')
  await enterValue('Resource name', 'my-resource')
  await enterValue('API key', 'sample-test-key')
  await enterValue(label, '  , , ')
  expect(button('Connect')).toHaveProperty('disabled', true)
  await enterValue(label, 'my-deployment')
  expect(button('Connect')).toHaveProperty('disabled', false)
})

it('replaces a named key by ID without changing its scope or allowed models', async () => {
  const body: unknown[] = []
  const items = [{ ...namedKey, allowed_models: ['sonnet'] }]
  server.use(
    http.get(url('/agent-accounts'), () => HttpResponse.json({ items, can_manage: true })),
    http.post(url('/agent-keys'), async ({ request }) => {
      body.push(await request.json())
      return HttpResponse.json({ id: 'team' })
    }),
  )
  await open(RoutePath.AGENT_ACCOUNTS)
  await click('Replace Platform · Organization · Bedrock')
  expect(inputFor('Key name').readOnly).toBe(true)
  expect(inputFor('Share with the organization').disabled).toBe(true)
  expect(inputFor('Allowed models').readOnly).toBe(true)
  expect(page()).not.toContain('Separate provider model IDs')
  expect(document.activeElement === inputFor('Key name')).toBe(false)
  await enterValue('Region', 'us-east-1')
  await enterValue('Bedrock API key', 'replacement')
  await click('Replace')
  await until(() =>
    expect(body).toEqual([
      {
        id: 'team',
        label: 'Platform',
        scope: 'organization',
        provider: 'bedrock',
        is_default: true,
        fields: { region: 'us-east-1' },
        allowed_models: ['sonnet'],
        key: 'replacement',
      },
    ]),
  )
})

it('keeps a keyed terminal available while its quota is exhausted', async () => {
  server.use(
    http.get(url('/agents'), () => HttpResponse.json({ items: [{ ...TERMINAL_ENTRY, account: 'bedrock' }] })),
    http.get(url('/agent-keys/boxes/box-claude'), () =>
      HttpResponse.json({
        label: 'Platform',
        scope: 'organization',
        switched: false,
        status: 'quota',
      }),
    ),
  )
  await open('/dashboard/agents/box-claude/terminal')
  await sees('Using Platform · Organization.')
  await sees('Continue here when the quota resets')
  await sees('Runs exec')
  expect(page()).not.toContain('Sign in')
})
