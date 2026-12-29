// @vitest-environment jsdom
/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { screen, within, waitFor } from '@testing-library/dom'
import { keepPreviousData, QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { AxiosError, type InternalAxiosRequestConfig } from 'axios'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { ApiClient } from '@/api/apiClient'
import { ApiContext } from '@/contexts/ApiContext'
import { BoxSecretBindings } from '../BoxSecretBindings'

const session = vi.hoisted(() => ({
  status: 'ready',
  org: 'a',
  read: true,
  member: { organizationId: 'a', userId: 'reader', isSystemAdmin: false },
}))
vi.mock('@/hooks/useSelectedOrganization', () => ({
  useSelectedOrganization: () => ({
    selectedOrganization: { id: session.org },
    organizationMembersStatus: session.status,
    authenticatedUserOrganizationMember: session.member,
    authenticatedUserHasPermission: (permission: string) => permission === 'read:secrets' && session.read,
  }),
}))

const box = { id: 'stopped/box', organizationId: 'a', state: 'stopped' }
const binding = { name: 'chat-prod', hosts: ['chat.example', 'api.example'], headerNames: ['Authorization', 'X-Key'] }
const reply = (data: unknown, status = 200) => ({ data, status })
type Reply = ReturnType<typeof reply>
function pendingReply() {
  let resolve!: (body: Reply) => void
  const promise = new Promise<Reply>((done) => {
    resolve = done
  })
  return { promise, resolve }
}

let root: Root
let client: QueryClient
let api: ApiClient
let requests: InternalAxiosRequestConfig[]
let respond: () => Reply | Promise<Reply>
function render(selected: typeof box | null = box) {
  act(() =>
    root.render(
      <QueryClientProvider client={client}>
        <ApiContext.Provider value={api}>{selected && <BoxSecretBindings box={selected} />}</ApiContext.Provider>
      </QueryClientProvider>,
    ),
  )
}

beforeEach(() => {
  Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true })
  Object.assign(session, { status: 'ready', org: 'a', read: true })
  session.member = { organizationId: 'a', userId: 'reader', isSystemAdmin: false }
  requests = []
  respond = () => reply([binding])
  client = new QueryClient({ defaultOptions: { queries: { staleTime: 300_000, placeholderData: keepPreviousData } } })
  api = new ApiClient({ apiUrl: 'http://test.local/api' } as never, 'test-bearer')
  api.axiosInstance.defaults.adapter = async (config) => {
    requests.push(config)
    const { status, data } = await respond()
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

describe('BoxSecretBindings', () => {
  it('reads a stopped Box by ID, preserves duplicates and copies only the guest variable name', async () => {
    const writeText = vi.fn().mockResolvedValue(undefined)
    vi.stubGlobal('navigator', { clipboard: { writeText } })
    respond = () =>
      reply([
        { ...binding, value: 'hidden-token', placeholder: 'hidden-placeholder', secretId: 'hidden-id' },
        { ...binding, hosts: [], headerNames: [] },
      ])
    render()
    const rows = await screen.findAllByRole('listitem')
    expect(rows).toHaveLength(2)
    expect(screen.getByRole('region', { name: 'Attached secrets' }).classList.contains('ph-no-capture')).toBe(true)
    expect(screen.getAllByText('chat-prod')).toHaveLength(2)
    expect(within(rows[0]).getByText('chat.example, api.example')).toBeTruthy()
    expect(within(rows[0]).getByText('Authorization, X-Key')).toBeTruthy()
    expect(within(rows[1]).getAllByText('Not specified')).toHaveLength(2)
    expect(document.body.innerHTML).not.toMatch(/hidden-token|hidden-placeholder|hidden-id/)
    expect(requests).toHaveLength(1)
    expect(requests[0]).toMatchObject({
      method: 'get',
      url: '/box/stopped%2Fbox/secret-bindings',
      headers: { Authorization: 'Bearer test-bearer', 'X-BoxLite-Organization-ID': 'a' },
    })
    expect(client.getQueryData(['boxSecretBindings', 'a', 'reader', box.id])).toEqual([
      binding,
      { ...binding, hosts: [], headerNames: [] },
    ])
    await act(async () => within(rows[0]).getByRole('button', { name: 'Copy variable name' }).click())
    expect(writeText.mock.calls).toEqual([['BOXLITE_SECRET_CHAT_PROD']])
  })

  it('waits for an authorized matching membership and immediately hides metadata on access loss', async () => {
    for (const status of ['loading', 'error']) {
      session.status = status
      render()
    }
    session.status = 'ready'
    render({ ...box, organizationId: 'different' })
    session.member.organizationId = 'different'
    render()
    session.member.organizationId = 'a'
    session.read = false
    render()
    expect(document.querySelector('section')).toBeNull()
    expect(requests).toHaveLength(0)
    session.member.isSystemAdmin = true
    render()
    await screen.findByText(binding.name)
    session.member.isSystemAdmin = false
    render()
    expect(document.querySelector('section')).toBeNull()
    expect(requests).toHaveLength(1)
  })

  it.each(['user', 'organization', 'box'])(
    'isolates old data and cancels late results on a %s switch',
    async (kind) => {
      render()
      await screen.findByText(binding.name)
      const late = pendingReply()
      respond = () => late.promise
      if (kind === 'user') session.member.userId = 'other'
      if (kind === 'organization') session.member.organizationId = session.org = 'b'
      const next = { ...box, organizationId: session.org, id: kind === 'box' ? 'second' : box.id }
      render(next)
      expect(screen.queryByText(binding.name)).toBeNull()
      expect(screen.getByRole('status').textContent).toContain('Loading')
      await waitFor(() => expect(requests).toHaveLength(2))
      expect(requests[1].headers['X-BoxLite-Organization-ID']).toBe(next.organizationId)
      session.read = false
      render(next)
      expect(requests[1].signal?.aborted).toBe(true)
      await act(async () => late.resolve(reply([binding])))
      expect(document.querySelector('section')).toBeNull()
    },
  )

  it('withholds cached rows on a same-context revisit until the server confirms access', async () => {
    render()
    await screen.findByText(binding.name)
    const blocked = pendingReply()
    respond = () => blocked.promise
    render(null)
    expect(client.getQueryData(['boxSecretBindings', 'a', 'reader', box.id])).toEqual([binding])
    render()
    expect(screen.queryByText(binding.name)).toBeNull()
    expect(screen.getByRole('status').textContent).toContain('Loading')
    blocked.resolve(reply({ message: 'private error' }, 403))
    await screen.findByRole('alert')
    expect(document.body.textContent).not.toMatch(/chat-prod|private error/)
    expect(requests).toHaveLength(2)
  })

  it.each([reply({}, 404), reply([{ ...binding, hosts: [1] }]), reply(null)])(
    'shows Retry on an unavailable or malformed read and only confirms empty after success (%j)',
    async (response) => {
      respond = () => response
      render()
      await screen.findByRole('alert')
      expect(screen.queryByText('No secrets attached.')).toBeNull()
      respond = () => reply([])
      act(() => screen.getByRole('button', { name: 'Retry' }).click())
      await screen.findByText('No secrets attached.')
      expect(requests).toHaveLength(2)
    },
  )
})
