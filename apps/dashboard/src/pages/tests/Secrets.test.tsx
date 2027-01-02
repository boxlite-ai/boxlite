// @vitest-environment jsdom
/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { fireEvent, screen, within, waitFor } from '@testing-library/dom'
import { keepPreviousData, QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { AxiosError, type InternalAxiosRequestConfig } from 'axios'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { ApiClient } from '@/api/apiClient'
import { ApiContext } from '@/contexts/ApiContext'
import Secrets from '../Secrets'

const session = vi.hoisted(() => ({
  org: 'a',
  read: true,
  write: true,
  createBox: false,
  status: 'ready',
  systemAdmin: false,
  refreshMembers: vi.fn<() => Promise<void>>(),
}))
vi.mock('@/hooks/useSelectedOrganization', () => ({
  useSelectedOrganization: () => ({
    selectedOrganization: session.org ? { id: session.org } : null,
    refreshOrganizationMembers: session.refreshMembers,
    authenticatedUserOrganizationMember: { role: 'member', isSystemAdmin: session.systemAdmin },
    organizationMembersStatus: session.status,
    authenticatedUserHasPermission: (permission: string) =>
      permission === 'read:secrets'
        ? session.read
        : permission === 'write:boxes'
          ? session.createBox
          : permission === 'write:secrets' && session.write,
  }),
}))
vi.mock('@/components/Box/CreateBoxDialog', () => ({
  CreateBoxDialog: ({
    prefillSecret,
    onOpenChange,
  }: {
    prefillSecret: unknown
    onOpenChange: (open: boolean) => void
  }) => (
    <div role="dialog" aria-label="New Box">
      <output>{JSON.stringify(prefillSecret)}</output>
      <button onClick={() => onOpenChange(false)}>Cancel</button>
    </div>
  ),
}))

const original = {
  id: 'bb0f8f71-95cf-48c3-b106-c7b8aa2bbf8a',
  name: 'registry',
  hosts: ['registry.example.test'],
  headers: { Authorization: 'Bearer {value}' },
  placeholder: 'guest-token',
}
const replacement = { ...original, id: 'a66740e5-53d5-4c42-88aa-bc3a83c29c53' }
const sentinel = 'lead-SYNTHETIC-credential-tail'
const reply = (status: number, data: unknown = {}) => ({ status, data })
type Reply = ReturnType<typeof reply>
let respond: (request: InternalAxiosRequestConfig) => Reply | Promise<Reply>
let api: ApiClient
let client: QueryClient
let root: Root
let requests: InternalAxiosRequestConfig[]

function render(showSecrets = true) {
  act(() =>
    root.render(
      <QueryClientProvider client={client}>
        <ApiContext.Provider value={api}>{showSecrets && <Secrets />}</ApiContext.Provider>
      </QueryClientProvider>,
    ),
  )
}
function click(button: HTMLElement) {
  act(() => button.click())
}
async function openDelete() {
  const trigger = await screen.findByRole('button', { name: 'Actions for registry' })
  act(() => {
    fireEvent.keyDown(trigger, { key: 'Enter' })
  })
  click(await screen.findByRole('menuitem', { name: 'Delete' }))
}
function button(name: string) {
  return screen.getByRole('button', { name })
}
function input(label: string, value: string) {
  fireEvent.input(screen.getByLabelText(label), { target: { value } })
}
function fillSecret() {
  click(button('Create secret'))
  click(button('Custom secret Set your own hosts and headers'))
  input('Name', 'registry')
  input('Secret value', sentinel)
  input('Hosts (one per line)', 'registry.example.test\napi.example.test')
  input('Header name', 'Authorization')
  input('Template', 'Bearer {value}')
}
function submit() {
  click(within(screen.getByRole('dialog')).getByRole('button', { name: 'Create secret' }))
}
function deferred() {
  let finish!: (value: Reply) => void
  const pending = new Promise<Reply>((resolve) => {
    finish = resolve
  })
  return { pending, finish }
}
beforeEach(() => {
  Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true })
  Object.assign(session, { org: 'a', read: true, write: true, createBox: false, status: 'ready', systemAdmin: false })
  session.refreshMembers.mockReset()
  requests = []
  respond = () => reply(200, { secrets: [original] })
  client = new QueryClient({ defaultOptions: { queries: { placeholderData: keepPreviousData } } })
  api = new ApiClient({ apiUrl: 'http://test.local/api' } as never, 'test-bearer')
  api.axiosInstance.defaults.adapter = async (config) => {
    requests.push(config)
    const { status, data } = await respond(config)
    const response = { status, data, statusText: '', headers: {}, config }
    if (status >= 400) throw new AxiosError('Failed', undefined, config, undefined, response)
    return response
  }
  root = createRoot(document.body.appendChild(document.createElement('div')))
})
afterEach(() => {
  act(() => root.unmount())
  client.clear()
  document.body.replaceChildren()
  vi.unstubAllGlobals()
})

describe('organization secrets', () => {
  it('prefills the first custom header and lets writers change it', async () => {
    session.read = false
    respond = () => reply(201)
    render()
    for (const change of [false, true]) {
      click(button('Create secret'))
      click(button('Custom secret Set your own hosts and headers'))
      input('Name', change ? 'second' : 'first')
      input('Secret value', sentinel)
      input('Hosts (one per line)', 'api.example.test')
      if (change) {
        input('Header name', 'x-api-key')
        input('Template', '{value}')
        click(button('Add header'))
        expect(screen.getAllByLabelText<HTMLInputElement>('Header name')[1].value).toBe('')
        expect(screen.getAllByLabelText<HTMLInputElement>('Template')[1].value).toBe('')
        click(screen.getAllByRole('button', { name: 'Remove' })[1])
      }
      submit()
      await screen.findByText('Secret created.')
    }
    expect(requests.map((r) => JSON.parse(r.data).headers)).toEqual([
      { Authorization: 'Bearer {value}' },
      { 'x-api-key': '{value}' },
    ])
  })

  it('opens New Box for a reader with Box write access and closes on observed name reuse', async () => {
    render()
    await screen.findByText(original.name)
    expect(screen.queryByRole('button', { name: /New Box/ })).toBeNull()
    Object.assign(session, { write: false, createBox: true })
    render()
    const action = await screen.findByRole('button', { name: 'New Box with registry' })
    click(action)
    const draft = await screen.findByRole('dialog', { name: 'New Box' })
    expect(JSON.parse(within(draft).getByRole('status').textContent ?? '')).toEqual({
      name: original.name,
      hosts: original.hosts,
    })
    click(button('Cancel'))
    expect(screen.queryByRole('dialog')).toBeNull()
    click(action)
    expect(await screen.findByRole('dialog')).toBeTruthy()
    respond = () => reply(200, { secrets: [replacement] })
    await act(async () => client.invalidateQueries({ queryKey: ['organization-secrets'] }))
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull())
  })

  it('defers page shifts caused by adding another secret until New Box closes', async () => {
    session.createBox = true
    respond = () => reply(200, { secrets: [original], next_page_token: 'next' })
    render()
    click(await screen.findByRole('button', { name: 'New Box with registry' }))
    respond = () => reply(200, { secrets: [{ ...replacement, name: 'another' }], next_page_token: 'next' })
    await act(async () => client.invalidateQueries({ queryKey: ['organization-secrets'] }))
    expect(screen.getByRole('dialog', { name: 'New Box' })).toBeTruthy()
    click(button('Cancel'))
    await screen.findByText('another')
    expect(screen.queryByText(original.name)).toBeNull()
  })

  it('keeps New Box through a temporary refresh failure and closes it on denial', async () => {
    session.createBox = true
    render()
    click(await screen.findByRole('button', { name: 'New Box with registry' }))
    respond = () => reply(503)
    await act(async () => client.invalidateQueries({ queryKey: ['organization-secrets'] }))
    await screen.findByText('Secret list temporarily unavailable')
    expect(screen.getByRole('dialog', { name: 'New Box' })).toBeTruthy()
    respond = () => reply(403)
    await act(async () => client.invalidateQueries({ queryKey: ['organization-secrets'] }))
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull())
  })

  it('discards New Box across access changes and ignores an old organization refresh', async () => {
    session.createBox = true
    render()
    click(await screen.findByRole('button', { name: 'New Box with registry' }))
    await screen.findByRole('dialog')
    session.createBox = false
    render()
    expect(screen.queryByRole('dialog')).toBeNull()
    session.createBox = true
    render()
    click(await screen.findByRole('button', { name: 'New Box with registry' }))
    await screen.findByRole('dialog')
    const late = deferred()
    respond = (request) =>
      request.headers.get('X-BoxLite-Organization-ID') === 'a' ? late.pending : reply(200, { secrets: [] })
    const count = requests.length
    void client.invalidateQueries({ queryKey: ['organization-secrets'] })
    await waitFor(() => expect(requests.length).toBeGreaterThan(count))
    session.org = 'b'
    render()
    await screen.findByText('No secrets yet.')
    await act(async () => late.finish(reply(200, { secrets: [original] })))
    expect(screen.queryByRole('dialog')).toBeNull()
    expect(screen.queryByText(original.name)).toBeNull()
  })

  it('creates an OpenAI secret from an empty inventory and returns focus to the persistent action', async () => {
    const saved = { ...original, name: 'openai', hosts: ['api.openai.com'] }
    let created = false
    respond = ({ method }) => {
      if (method === 'post') {
        created = true
        return reply(201, { id: saved.id, name: saved.name })
      }
      return reply(200, { secrets: created ? [saved] : [] })
    }
    render()
    const shortcut = await screen.findByRole('button', { name: 'OpenAI api.openai.com' })
    const create = button('Create secret')
    shortcut.focus()
    click(shortcut)
    expect(screen.getByLabelText('Secret value').getAttribute('type')).toBe('password')
    input('Secret value', sentinel)
    submit()
    await screen.findByRole('button', { name: saved.name })
    expect(requests.map((request) => request.method)).toEqual(['get', 'post', 'get'])
    expect(JSON.parse(requests[1].data)).toEqual({
      name: 'openai',
      value: sentinel,
      hosts: ['api.openai.com'],
      headers: { Authorization: 'Bearer {value}' },
    })
    expect(shortcut.isConnected).toBe(false)
    await waitFor(() => expect(document.activeElement).toBe(create))
  })

  it('hides template shortcuts from readers without write access', async () => {
    session.write = false
    respond = () => reply(200, { secrets: [] })
    render()
    await screen.findByText('No secrets yet.')
    expect(screen.queryByRole('button', { name: /Create secret|OpenAI|Custom secret/ })).toBeNull()
  })

  it('keeps template shortcuts off empty pages in a paginated inventory', async () => {
    respond = ({ params }) => reply(200, params.pageToken ? { secrets: [] } : { secrets: [], next_page_token: 'next' })
    render()
    await screen.findByText('No secrets on this page')
    expect(screen.queryByRole('button', { name: /OpenAI|Custom secret/ })).toBeNull()
    click(button('Next page'))
    await waitFor(() => expect(requests[1]?.params.pageToken).toBe('next'))
    await screen.findByText('No secrets on this page')
    expect(screen.queryByRole('button', { name: /OpenAI|Custom secret/ })).toBeNull()
  })

  it('lets a write-only member search by host and return to template search without retaining a draft', async () => {
    session.read = false
    render()
    click(button('Create secret'))
    act(() => input('Search templates', '  GENERATIVELANGUAGE.GOOGLEAPIS.COM  '))
    expect(screen.queryByRole('button', { name: 'OpenAI api.openai.com' })).toBeNull()
    click(button('Gemini generativelanguage.googleapis.com'))
    input('Secret value', sentinel)
    click(button('Back'))
    await waitFor(() => expect(document.activeElement).toBe(screen.getByLabelText('Search templates')))
    act(() => input('Search templates', 'not-a-provider.test'))
    expect(screen.queryByRole('button', { name: 'Gemini generativelanguage.googleapis.com' })).toBeNull()
    click(button('Custom secret Set your own hosts and headers'))
    expect(screen.getByLabelText<HTMLInputElement>('Secret value').value).toBe('')
    expect(requests).toHaveLength(0)
  })

  it('explains HTTPS header injection and copies only the guest variable name', async () => {
    const writeText = vi.fn().mockResolvedValue(undefined)
    vi.stubGlobal('navigator', { clipboard: { writeText } })
    respond = () => reply(200, { secrets: [{ ...original, name: 'Chat-Prod_2', value: sentinel }] })
    render()
    click(await screen.findByRole('button', { name: 'Chat-Prod_2' }))
    const details = screen.getByRole('dialog')
    expect(within(details).getByText('BOXLITE_SECRET_CHAT_PROD_2')).toBeTruthy()
    expect(details.textContent).toContain('HTTPS')
    expect(details.textContent).toMatch(/(?:existing|already)[^.]*header|header[^.]*already/i)
    expect(document.body.textContent).not.toContain(sentinel)
    await act(async () => button('Copy variable name').click())
    expect(writeText.mock.calls).toEqual([['BOXLITE_SECRET_CHAT_PROD_2']])
  })

  it.each([
    ['OpenAI', 'openai', 'api.openai.com', 'Authorization', 'Bearer {value}'],
    ['Anthropic', 'anthropic', 'api.anthropic.com', 'x-api-key', '{value}'],
    ['Gemini', 'gemini', 'generativelanguage.googleapis.com', 'x-goog-api-key', '{value}'],
    ['DeepSeek', 'deepseek', 'api.deepseek.com', 'Authorization', 'Bearer {value}'],
    ['OpenRouter', 'openrouter', 'openrouter.ai', 'Authorization', 'Bearer {value}'],
    ['GitHub', 'github', 'api.github.com', 'Authorization', 'Bearer {value}'],
  ])('creates a %s secret with just the masked value', async (provider, name, host, header, template) => {
    session.read = false
    respond = () => reply(201)
    render()
    click(button('Create secret'))
    click(button(`${provider} ${host}`))
    expect(screen.getByText(host)).toBeTruthy()
    expect(screen.getByText(`${header}: ${template}`)).toBeTruthy()
    expect(screen.getByLabelText('Secret value').getAttribute('type')).toBe('password')
    submit()
    expect(requests).toHaveLength(0)
    input('Secret value', sentinel)
    submit()
    await screen.findByText('Secret created.')
    expect(JSON.parse(requests[0].data)).toEqual({
      name,
      value: sentinel,
      hosts: [host],
      headers: { [header]: template },
    })
  })

  it('opens the full catalog from an empty inventory and searches by provider or service', async () => {
    respond = () => reply(200, { secrets: [] })
    render()
    click(await screen.findByRole('button', { name: /Browse all 19 providers/ }))
    const picker = within(screen.getByRole('dialog'))
    expect(picker.getByRole('button', { name: /^AWS / })).toBeTruthy()
    act(() => input('Search templates', '  WEIGHTS & BIASES  '))
    expect(picker.getByRole('button', { name: /^Weights & Biases / })).toBeTruthy()
    expect(picker.queryByRole('button', { name: /^MySQL / })).toBeNull()
    act(() => input('Search templates', 'planetscale'))
    click(picker.getByRole('button', { name: /^MySQL / }))
    input('Username', 'dummy-user')
    input('Secret value', 'synthetic-value')
    click(button('Back'))
    expect(picker.getByLabelText<HTMLInputElement>('Search templates').value).toBe('')
    click(picker.getByRole('button', { name: /^MySQL / }))
    expect(picker.getByLabelText<HTMLInputElement>('Username').value).toBe('')
    expect(picker.getByLabelText<HTMLInputElement>('Secret value').value).toBe('')
    expect(requests.map((request) => request.method)).toEqual(['get'])
  })

  describe('HTTPS service presets', () => {
    const value = 'synthetic-value'
    const postgresURI = 'postgresql://user:synthetic-value@ep-demo.us-east-2.aws.neon.tech/database'
    const bearer = { Authorization: 'Bearer {value}' }
    const basic = { Authorization: 'Basic {value}' }

    function choose(provider: string) {
      session.read = false
      respond = () => reply(201)
      render()
      click(button('Create secret'))
      click(screen.getByRole('button', { name: new RegExp(`^${provider} `) }))
      expect(screen.getByLabelText<HTMLInputElement>('Secret value').type).toBe('password')
    }

    it.each([
      { provider: 'AWS', name: 'aws', host: 'bedrock-runtime.us-east-1.amazonaws.com', headers: bearer },
      { provider: 'Google Cloud', name: 'google-cloud', host: 'storage.googleapis.com', headers: bearer },
      { provider: 'Google Sheets', name: 'google-sheets', host: 'sheets.googleapis.com', headers: bearer },
      { provider: 'MongoDB', name: 'mongodb', host: 'cloud.mongodb.com', headers: bearer },
      { provider: 'Hugging Face', name: 'hugging-face', host: 'huggingface.co', headers: bearer },
      { provider: 'Slack', name: 'slack', host: 'slack.com', headers: bearer },
      { provider: 'Discord', name: 'discord', host: 'discord.com', headers: { Authorization: 'Bot {value}' } },
      {
        provider: 'MySQL',
        name: 'mysql',
        host: 'aws.connect.psdb.cloud',
        headers: basic,
        credentials: ['Username', 'dummy-user'],
        stored: btoa('dummy-user:synthetic-value'),
      },
      {
        provider: 'Postgres',
        name: 'postgres',
        host: 'api.us-east-2.aws.neon.tech',
        headers: { 'Neon-Connection-String': '{value}' },
        stored: postgresURI,
      },
      {
        provider: 'Qdrant Cloud',
        name: 'qdrant',
        host: 'test.us-east-2.aws.cloud.qdrant.io',
        headers: { 'api-key': '{value}' },
      },
      {
        provider: 'Twilio',
        name: 'twilio',
        host: 'api.twilio.com',
        headers: basic,
        credentials: ['API key SID', 'SKdummy'],
        stored: btoa('SKdummy:synthetic-value'),
      },
      {
        provider: 'Weights & Biases',
        name: 'wandb',
        host: 'api.forge.coreweave.com',
        headers: basic,
        stored: btoa('api:synthetic-value'),
      },
      { provider: 'OpenTelemetry', name: 'opentelemetry', host: 'otel.example.test', headers: bearer },
    ])('posts the $provider secret', async ({ provider, name, host, headers, credentials, stored }) => {
      choose(provider)
      if (['MySQL', 'Postgres', 'Qdrant Cloud', 'OpenTelemetry'].includes(provider)) {
        expect(screen.getByLabelText<HTMLInputElement>('Allowed host').value).toBe('')
        input('Allowed host', host)
      } else {
        expect(screen.getByText(host)).toBeTruthy()
      }
      if (credentials) {
        const [label, username] = credentials
        expect(screen.getByLabelText<HTMLInputElement>(label).type).toBe('password')
        input(label, username)
      }
      input('Secret value', provider === 'Postgres' ? postgresURI : value)
      submit()
      await screen.findByText('Secret created.')
      expect(requests.map((request) => request.method)).toEqual(['post'])
      expect(requests[0].url).toBe('/v1/secrets')
      expect(JSON.parse(requests[0].data)).toEqual({ name, hosts: [host], headers, value: stored ?? value })
    })

    it.each(['Google Cloud', 'Google Sheets', 'MongoDB'])('rejects JSON in place of a %s token', async (provider) => {
      choose(provider)
      input('Secret value', '{"type":"service_account","private_key":"synthetic-value"}')
      await act(async () => submit())
      expect(requests).toHaveLength(0)
      expect(screen.getByRole('alert').textContent).toMatch(/token|JSON/i)
      expect(document.body.textContent).not.toContain(value)
    })

    it('rejects a colon in the Basic username before encoding credentials', async () => {
      choose('Twilio')
      input('API key SID', 'SK:dummy')
      input('Secret value', value)
      await act(async () => submit())
      expect(requests).toHaveLength(0)
      expect(screen.getByRole('alert').textContent).toMatch(/username|colon/i)
    })

    it('requires a Postgres connection URI in the masked value field', async () => {
      choose('Postgres')
      input('Allowed host', 'api.us-east-2.aws.neon.tech')
      input('Secret value', value)
      await act(async () => submit())
      expect(requests).toHaveLength(0)
      expect(screen.getByRole('alert').textContent).toMatch(/Postgres|URI/i)
    })

    it.each([
      ['OpenTelemetry', 'https://otel.example.test/v1/traces'],
      ['OpenTelemetry', 'otel.example.test:4318'],
      ['OpenTelemetry', '*.example.test'],
      ['MySQL', 'mysql://dummy-user@aws.connect.psdb.cloud'],
      ['MySQL', 'aws.connect.psdb.cloud.example.test'],
      ['Postgres', 'postgresql://ep-demo.us-east-2.aws.neon.tech/database'],
      ['Postgres', 'ep-demo.us-east-2.aws.neon.tech'],
      ['Postgres', 'api.us-west-2.aws.neon.tech'],
      ['Postgres', 'api.us-east-2.aws.neon.tech.example.test'],
      ['Qdrant Cloud', 'test.us-east-2.aws.cloud.qdrant.io.example.test'],
    ])('blocks %s from using %s as an allowed host', async (provider, host) => {
      choose(provider)
      if (provider === 'MySQL') input('Username', 'dummy-user')
      input('Secret value', provider === 'Postgres' ? postgresURI : value)
      input('Allowed host', host)
      await act(async () => submit())
      expect(requests).toHaveLength(0)
      expect(screen.getByRole('alert').textContent).toMatch(/host/i)
      expect(document.body.textContent).not.toContain(value)
    })
  })

  it('clears drafts across providers and lets a writer rename a conflicting preset', async () => {
    session.read = false
    respond = () => reply(requests.length === 1 ? 409 : 201)
    render()
    fillSecret()
    const choose = (value: string) => {
      click(button('Back'))
      click(button(value))
    }
    choose('GitHub api.github.com')
    expect(screen.getByLabelText<HTMLInputElement>('Secret value').value).toBe('')
    input('Secret value', sentinel)
    choose('OpenAI api.openai.com')
    expect(screen.getByLabelText<HTMLInputElement>('Secret value').value).toBe('')
    input('Secret value', sentinel)
    submit()
    await screen.findByText(/already exists/)
    input('Name', 'openai-2')
    submit()
    await screen.findByText('Secret created.')
    expect(JSON.parse(requests[1].data).name).toBe('openai-2')
  })

  it('filters by name or any host and shows a provider only for one matching destination', async () => {
    respond = () =>
      reply(200, {
        secrets: [
          { ...original, hosts: ['api.openai.com', 'other.example.test'] },
          { ...replacement, name: 'assistant', hosts: ['api.openai.com'] },
        ],
      })
    render()
    await screen.findByRole('table', { name: 'Secrets' })
    expect(button('assistant').querySelector('img')?.getAttribute('src')).toBe('/providers/openai.svg')
    expect(button('registry').querySelector('img')).toBeNull()
    expect(screen.getByText('+1')).toBeTruthy()
    act(() => input('Search secrets', ' OTHER.Example '))
    expect(screen.queryByText('assistant')).toBeNull()
    click(button('registry'))
    expect(screen.getByText('other.example.test')).toBeTruthy()
    expect(screen.getByText('guest-token')).toBeTruthy()
    click(button('Close'))
    act(() => input('Search secrets', 'ASSIST'))
    expect(screen.queryByText('registry')).toBeNull()
    expect(button('assistant')).toBeTruthy()
    act(() => input('Search secrets', 'missing'))
    expect(screen.getByText('No matching secrets on this page')).toBeTruthy()
    click(button('Clear filter'))
    expect(button('registry')).toBeTruthy()
    expect(requests).toHaveLength(1)
  })
  it('retains search across pages and clears both search and details on organization change', async () => {
    respond = ({ params }) =>
      reply(
        200,
        params.pageToken
          ? { secrets: [{ ...replacement, name: 'second', hosts: ['second.example.test'] }] }
          : { secrets: [original], next_page_token: 'next' },
      )
    render()
    await screen.findByText('registry')
    expect(button('registry').querySelector('img')).toBeNull()
    act(() => input('Search secrets', 'REG'))
    click(button('Next page'))
    await screen.findByText('No matching secrets on this page')
    click(button('Previous page'))
    click(await screen.findByRole('button', { name: 'registry' }))
    expect(screen.getByText(original.id)).toBeTruthy()
    session.org = 'b'
    render()
    await screen.findByText('registry')
    expect(screen.queryByRole('dialog')).toBeNull()
    expect((screen.getByLabelText('Search secrets') as HTMLInputElement).value).toBe('')
  })
  it('pages read-only routing metadata using the opaque cursor and selected organization', async () => {
    session.write = false
    const cursor = '+/= opaque'
    respond = ({ params }) =>
      params.pageToken
        ? reply(200, { secrets: [] })
        : reply(200, { secrets: [{ ...original, value: sentinel }], next_page_token: cursor })
    render()
    await screen.findByText('registry')
    expect(screen.queryByRole('button', { name: /Actions for/ })).toBeNull()
    expect(screen.getByText('Authorization')).toBeTruthy()
    expect(screen.queryByText(/Bearer/)).toBeNull()
    click(button('registry'))
    expect(screen.getByText(original.id)).toBeTruthy()
    expect(screen.getByText('Authorization: Bearer {value}')).toBeTruthy()
    expect(document.body.textContent).not.toMatch(/lead|tail|SYNTHETIC/)
    expect(screen.queryByRole('button', { name: /delete|create/i })).toBeNull()
    click(button('Close'))
    click(button('Next page'))
    await screen.findByText('No secrets on this page')
    expect(requests[1]).toMatchObject({
      method: 'get',
      url: '/v1/secrets',
      params: { pageSize: 100, pageToken: cursor },
    })
    expect(requests[1].headers.get('X-BoxLite-Organization-ID')).toBe('a')
    expect(requests[1].headers.get('Authorization')).toBe('Bearer test-bearer')
    click(button('Previous page'))
    await screen.findByText('registry')
  })
  it('posts the policy, preserves literal input and refreshes after 201', async () => {
    let saved = false
    respond = ({ method }) => {
      if (method === 'post') {
        saved = true
        return reply(201, { id: original.id, name: original.name })
      }
      return reply(200, { secrets: saved ? [original] : [] })
    }
    render()
    await screen.findByText('No secrets yet.')
    fillSecret()
    expect(screen.getByLabelText('Secret value').getAttribute('type')).toBe('password')
    input('Template', 'missing')
    submit()
    await screen.findByText(/exactly one/)
    expect(requests).toHaveLength(1)
    input('Template', 'Bearer {value}')
    click(button('Add header'))
    fireEvent.input(screen.getAllByLabelText('Header name')[1], { target: { value: 'X-Registry' } })
    fireEvent.input(screen.getAllByLabelText('Template')[1], { target: { value: '{value}' } })
    input('Guest placeholder (optional)', 'guest-token')
    submit()
    await screen.findByText('Secret created.')
    await screen.findByText('registry')
    expect(requests.map((r) => r.method)).toEqual(['get', 'post', 'get'])
    expect(JSON.parse(requests[1].data)).toEqual({
      name: 'registry',
      value: sentinel,
      hosts: ['registry.example.test', 'api.example.test'],
      headers: { Authorization: 'Bearer {value}', 'X-Registry': '{value}' },
      placeholder: 'guest-token',
    })
    expect(requests[1].headers.get('X-BoxLite-Organization-ID')).toBe('a')
    expect(document.body.textContent).not.toMatch(/lead|SYNTHETIC|tail/)
    click(button('Create secret'))
    click(button('Custom secret Set your own hosts and headers'))
    expect((screen.getByLabelText('Secret value') as HTMLInputElement).value).toBe('')
  })
  it.each(['template', 'name'])('clears stale secret errors on edits to %s', async (field) => {
    session.read = false
    respond = () => reply(409)
    render()
    fillSecret()
    if (field === 'template') {
      input('Template', 'missing-placeholder')
      submit()
      expect(screen.getByRole('alert').textContent).toContain('exactly one')
      act(() => input('Template', 'Bearer {value}'))
    } else {
      submit()
      await screen.findByText(/already exists/)
      act(() => input('Name', 'another'))
    }
    expect(screen.queryByRole('alert')).toBeNull()
  })

  it('rejects blank hosts and duplicate headers until the draft is corrected', async () => {
    session.read = false
    respond = () => reply(201, { id: original.id, name: original.name })
    render()
    fillSecret()
    input('Hosts (one per line)', '  \n  ')
    submit()
    expect(screen.getByRole('alert').textContent).toContain('Enter at least one host')
    expect(requests).toHaveLength(0)

    input('Hosts (one per line)', '  registry.example.test  \n\n')
    click(button('Add header'))
    fireEvent.input(screen.getAllByLabelText('Header name')[1], { target: { value: '  authorization  ' } })
    fireEvent.input(screen.getAllByLabelText('Template')[1], { target: { value: '{value}' } })
    submit()
    expect(screen.getByRole('alert').textContent).toContain('Use a different name for each header')
    expect(requests).toHaveLength(0)

    click(screen.getAllByRole('button', { name: 'Remove' })[1])
    submit()
    await screen.findByText('Secret created.')
    expect(requests).toHaveLength(1)
    expect(JSON.parse(requests[0].data)).toMatchObject({
      hosts: ['registry.example.test'],
      headers: { Authorization: 'Bearer {value}' },
    })
  })

  it('disables another submission while creating and keeps the draft after an unknown outcome', async () => {
    session.read = false
    const pending = deferred()
    respond = () => pending.pending
    render()
    fillSecret()
    submit()
    const dialog = screen.getByRole('dialog')
    const create = within(dialog).getByRole<HTMLButtonElement>('button', { name: 'Create secret' })
    expect(create.disabled).toBe(true)
    await waitFor(() => expect(requests).toHaveLength(1))
    await act(async () => click(create))
    expect(requests).toHaveLength(1)

    await act(async () => pending.finish(reply(500, { message: sentinel })))
    expect(screen.getByRole('alert').textContent).toBe('Secret creation could not be confirmed.')
    expect(screen.getByLabelText<HTMLInputElement>('Name').value).toBe(original.name)
    expect(create.disabled).toBe(false)
    expect(document.body.textContent).not.toContain(sentinel)
    act(() => fireEvent.keyDown(dialog, { key: 'Escape' }))
    expect(screen.queryByRole('dialog')).toBeNull()
  })

  it.each(['test2 ', ' test2', 'two words', 'tab\tname', 'name\u200b', 'api.key', '密钥', 'x'.repeat(65)])(
    'blocks the invalid secret name %j before posting',
    async (name) => {
      session.read = false
      respond = () => reply(201, { id: original.id })
      render()
      fillSecret()
      input('Name', name)
      await act(async () => submit())
      expect(requests).toHaveLength(0)
      expect(screen.getByLabelText('Name').matches(':invalid')).toBe(true)
    },
  )
  it.each(['0', 'GitHub_key-2'.padEnd(64, 'x')])('posts the allowed secret name %j verbatim', async (name) => {
    session.read = false
    respond = () => reply(201, { id: original.id, name })
    render()
    fillSecret()
    input('Name', name)
    submit()
    await screen.findByText('Secret created.')
    expect(requests).toHaveLength(1)
    expect(JSON.parse(requests[0].data).name).toBe(name)
  })
  it.each([
    [400, /check the secret fields/i],
    [403, /permission to perform/i],
    [409, /already exists/i],
    [503, /temporarily unavailable/i],
  ] as const)('allows write-only creation and safely reports status %s', async (status, message) => {
    session.read = false
    respond = () => reply(status, { message: sentinel })
    render()
    fillSecret()
    submit()
    await screen.findByText(message)
    expect(document.body.textContent).not.toContain(sentinel)
    expect(requests.map((r) => r.method)).toEqual(['post'])
    expect(JSON.parse(requests[0].data)).not.toHaveProperty('placeholder')
    click(button('Cancel'))
    click(button('Create secret'))
    click(button('Custom secret Set your own hosts and headers'))
    expect((screen.getByLabelText('Secret value') as HTMLInputElement).value).toBe('')
  })
  it('withholds requests and actions until current organization permissions are ready', () => {
    session.status = 'loading'
    render()
    expect(screen.getByText('Loading permissions…')).toBeTruthy()
    Object.assign(session, { status: 'ready', read: false, write: false })
    render()
    expect(screen.getByText(/permission required/i)).toBeTruthy()
    expect(screen.queryByRole('button', { name: /create|delete/i })).toBeNull()
    expect(requests).toHaveLength(0)
  })
  it('waits for organization selection and recovers when retrying membership permissions', async () => {
    session.org = ''
    render()
    expect(screen.getByText('Select an organization to manage secrets.')).toBeTruthy()
    expect(requests).toHaveLength(0)

    Object.assign(session, { org: 'a', status: 'error' })
    session.refreshMembers.mockRejectedValueOnce(new Error('could not refresh permissions')).mockResolvedValueOnce()
    render()
    expect(screen.getByRole('alert').textContent).toContain('Could not load permissions')
    expect(screen.queryByRole('button', { name: 'Create secret' })).toBeNull()
    await act(async () => click(button('Retry')))
    expect(requests).toHaveLength(0)
    await act(async () => click(button('Retry')))
    expect(session.refreshMembers).toHaveBeenCalledTimes(2)

    session.status = 'ready'
    render()
    await screen.findByText(original.name)
    expect(requests.map((r) => r.method)).toEqual(['get'])
  })

  it('retries a failed list request in the same organization', async () => {
    respond = () => reply(503, { message: sentinel })
    render()
    await screen.findByText('Secret list temporarily unavailable')
    respond = () => reply(200, { secrets: [original] })
    click(button('Retry'))
    await screen.findByText(original.name)
    expect(requests.map((r) => r.headers.get('X-BoxLite-Organization-ID'))).toEqual(['a', 'a'])
  })

  it('dismisses the delete confirmation with Escape without deleting the secret', async () => {
    render()
    await openDelete()
    act(() => fireEvent.keyDown(screen.getByRole('dialog'), { key: 'Escape' }))
    expect(screen.queryByRole('dialog')).toBeNull()
    expect(screen.getByText(original.name)).toBeTruthy()
    expect(requests.map((r) => r.method)).toEqual(['get'])
  })

  it('keeps the record and offers a retry when a delete response does not confirm removal', async () => {
    respond = ({ method }) => (method === 'delete' ? reply(200) : reply(200, { secrets: [original] }))
    render()
    await openDelete()
    click(button('Delete secret'))
    await screen.findByText(/deletion could not be confirmed/i)
    expect(screen.getByRole('dialog').textContent).toContain('Delete registry?')
    await screen.findByText(original.name)
    expect(requests.map((r) => r.method)).toEqual(['get', 'delete', 'get'])
  })

  it.each([403, 503])('distinguishes denied and unavailable lists (%i)', async (status) => {
    respond = () => reply(status, { message: sentinel })
    render()
    await screen.findByText(status === 403 ? /permission required/i : /temporarily unavailable/i)
    expect(document.body.textContent).not.toContain(sentinel)
  })
  it('discards drafts, cursors and late list responses at an organization switch', async () => {
    const late = deferred()
    respond = (r) =>
      r.headers.get('X-BoxLite-Organization-ID') === 'b'
        ? reply(200, { secrets: [] })
        : r.params.pageToken
          ? late.pending
          : reply(200, { secrets: [original], next_page_token: 'a-only' })
    render()
    click(await screen.findByRole('button', { name: 'Next page' }))
    await waitFor(() => expect(requests).toHaveLength(2))
    fillSecret()
    session.org = 'b'
    render()
    expect(screen.queryByRole('dialog')).toBeNull()
    await screen.findByText('No secrets yet.')
    await act(async () => late.finish(reply(200, { secrets: [original] })))
    expect(screen.queryByText('registry')).toBeNull()
    expect(requests.at(-1)?.params.pageToken).toBeUndefined()
    click(button('Create secret'))
    click(button('Custom secret Set your own hosts and headers'))
    expect((screen.getByLabelText('Name') as HTMLInputElement).value).toBe('')
    expect((screen.getByLabelText('Secret value') as HTMLInputElement).value).toBe('')
  })
  it.each([204, 403, 404, 409])('handles deletion by immutable ID (%i)', async (status) => {
    let deleted = false
    respond = ({ method }) => {
      if (method === 'delete') {
        deleted = [204, 404].includes(status)
        return reply(status, { message: sentinel })
      }
      return reply(200, { secrets: deleted ? [] : [original] })
    }
    render()
    await openDelete()
    expect(screen.getByRole('dialog').textContent).toContain('Delete registry?')
    click(button('Delete secret'))
    if (status === 409 || status === 403) {
      await screen.findByText(status === 409 ? /Box still references/ : /permission to perform/)
      click(button('Cancel'))
      expect(screen.getByText('registry')).toBeTruthy()
      expect(requests).toHaveLength(2)
    } else {
      await screen.findByText('No secrets yet.')
      expect(requests).toHaveLength(3)
      expect(screen.queryByText('registry')).toBeNull()
      expect(screen.getByText(status === 204 ? 'Secret deleted.' : /no longer available/)).toBeTruthy()
    }
    expect(requests[1].url).toBe('/v1/secrets/' + original.id)
    expect(requests[1].headers.get('X-BoxLite-Organization-ID')).toBe('a')
    expect(document.body.textContent).not.toContain(sentinel)
  })
  it.each(['network', '503'])('rereads after %s and retries the original ID after name reuse', async (failure) => {
    let deletions = 0
    respond = ({ method }) => {
      if (method !== 'delete') return reply(200, { secrets: [deletions ? replacement : original] })
      if (++deletions === 1) {
        if (failure === 'network') throw new Error(sentinel)
        return reply(503)
      }
      return reply(204)
    }
    render()
    await openDelete()
    click(button('Delete secret'))
    await screen.findByText(/could not be confirmed/)
    await waitFor(() =>
      expect(client.getQueryData(['organization-secrets', 'a', undefined])).toMatchObject({
        secrets: [{ id: replacement.id }],
      }),
    )
    expect(screen.queryByText('Secret deleted.')).toBeNull()
    click(button('Delete secret'))
    await screen.findByText('Secret deleted.')
    expect(requests.filter((r) => r.method === 'delete').map((r) => r.url)).toEqual(
      Array(2).fill('/v1/secrets/' + original.id),
    )
  })
  it.each(['loaded', 'in flight'])('refreshes a list that was %s when a create response was lost', async (state) => {
    const staleList = deferred()
    let saved = false
    let reads = 0
    respond = ({ method }) => {
      if (method === 'post') {
        saved = true
        throw new Error('response lost')
      }
      if (++reads === 1 && state === 'in flight') return staleList.pending
      return reply(200, { secrets: saved ? [original] : [] })
    }
    render()
    if (state === 'loaded') await screen.findByText('No secrets yet.')
    await waitFor(() => expect(requests.map((r) => r.method)).toEqual(['get']))
    fillSecret()
    submit()
    await screen.findByText('Secret creation could not be confirmed.')
    click(button('Cancel'))
    if (state === 'in flight') await act(async () => staleList.finish(reply(200, { secrets: [] })))
    await screen.findByText(original.name)
    expect(requests.map((r) => r.method)).toEqual(['get', 'post', 'get'])
  })

  it.each(['loaded', 'in flight'])('refreshes a remounted list that was %s when deletion completed', async (state) => {
    const removal = deferred()
    const staleList = deferred()
    let reads = 0
    let deleted = false
    respond = ({ method }) => {
      if (method === 'delete') return removal.pending
      if (++reads === 2 && state === 'in flight') return staleList.pending
      return reply(200, { secrets: deleted ? [] : [original] })
    }
    render()
    await openDelete()
    click(button('Delete secret'))
    await waitFor(() => expect(requests).toHaveLength(2))
    render(false)
    await waitFor(() => expect(client.getQueryCache().findAll({ queryKey: ['organization-secrets', 'a'] })).toEqual([]))
    render()
    await waitFor(() => expect(requests.map((r) => r.method)).toEqual(['get', 'delete', 'get']))
    if (state === 'loaded') await screen.findByRole('button', { name: 'Actions for registry' })
    await act(async () => {
      deleted = true
      removal.finish(reply(204))
    })
    if (state === 'in flight') await act(async () => staleList.finish(reply(200, { secrets: [original] })))
    await screen.findByText('No secrets yet.')
    expect(screen.queryByRole('button', { name: 'Actions for registry' })).toBeNull()
    expect(requests.map((r) => r.method)).toEqual(['get', 'delete', 'get', 'get'])
  })

  it('allows a non-owner system administrator without explicit Secrets grants', async () => {
    Object.assign(session, { read: false, write: false, systemAdmin: true })
    render()
    await screen.findByRole('button', { name: 'Actions for registry' })
    expect(button('Create secret')).toBeTruthy()
    expect(requests[0].headers.get('X-BoxLite-Organization-ID')).toBe('a')
  })

  it('clears the confirmation and ignores an old organization’s completed deletion', async () => {
    const late = deferred()
    respond = ({ method }) => (method === 'delete' ? late.pending : reply(200, { secrets: [original] }))
    render()
    await openDelete()
    click(button('Delete secret'))
    await waitFor(() => expect(requests).toHaveLength(2))
    session.org = 'b'
    render()
    await screen.findByText('registry')
    await act(async () => late.finish(reply(204)))
    expect(screen.queryByRole('dialog')).toBeNull()
    expect(screen.queryByText('Secret deleted.')).toBeNull()
    expect(requests.map((r) => r.headers.get('X-BoxLite-Organization-ID'))).toEqual(['a', 'a', 'b'])
  })
})
