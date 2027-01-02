// @vitest-environment jsdom
/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { fireEvent, screen } from '@testing-library/dom'
import { QueryClient, QueryClientProvider, keepPreviousData } from '@tanstack/react-query'
import { beforeEach, afterEach, it, expect, vi, describe } from 'vitest'
import { CreateBoxDialog } from '../CreateBoxDialog'
import { toBoxApiCreateRequest } from '@/lib/cloudBox'

const state = vi.hoisted(() => ({
  org: 'a',
  read: true,
  write: true,
  admin: false,
  list: vi.fn(),
  save: vi.fn(),
  create: vi.fn(),
  navigate: vi.fn(),
}))
vi.mock('@/hooks/useApi', () => ({
  useApi: () => ({ listOrganizationSecrets: state.list, createOrganizationSecret: state.save }),
}))
vi.mock('@/hooks/useSelectedOrganization', () => ({
  useSelectedOrganization: () => ({
    selectedOrganization: { id: state.org },
    organizationMembersStatus: 'ready',
    authenticatedUserOrganizationMember: { isSystemAdmin: state.admin },
    authenticatedUserHasPermission: (p: string) =>
      p === 'read:secrets' ? state.read : p === 'write:secrets' && state.write,
  }),
}))
vi.mock('@/hooks/queries/useOrganizationBoxLimitsQuery', () => ({
  useOrganizationBoxLimitsQuery: () => ({ refetch: vi.fn() }),
}))
vi.mock('@/hooks/queries/useVolumesQuery', () => ({ useVolumesQuery: () => ({}) }))
vi.mock('@/hooks/queries/useImagesQuery', () => ({ useImagesQuery: () => ({}) }))
vi.mock('@/hooks/useConfig', () => ({ useConfig: () => ({}) }))
vi.mock('@/hooks/queries/useUsagePricesQuery', () => ({ useUsagePricesQuery: () => ({}) }))
vi.mock('@/hooks/mutations/useCreateBoxMutation', () => ({
  useCreateBoxMutation: () => ({ mutateAsync: state.create }),
}))
vi.mock('react-router-dom', async (original) => ({
  ...(await original<typeof import('react-router-dom')>()),
  useNavigate: () => state.navigate,
}))
vi.mock('sonner', () => ({ toast: { success: vi.fn(), error: vi.fn() } }))
let root: Root, client: QueryClient
function render(open = true, prefillSecret?: { name: string; hosts: string[] }) {
  act(() =>
    root.render(
      <QueryClientProvider client={client}>
        <CreateBoxDialog open={open} onOpenChange={() => {}} prefillSecret={prefillSecret} />
      </QueryClientProvider>,
    ),
  )
}
const click = async (el: HTMLElement) => act(async () => el.click())
const button = (name: string) => screen.getByRole('button', { name })
const add = () => click(button('+ Add secret'))
async function submit() {
  await click(button('Create Box'))
  expect(state.create).toHaveBeenCalledOnce()
  return JSON.parse(JSON.stringify(toBoxApiCreateRequest(state.create.mock.calls[0][0])))
}
const first = { id: '1', name: 'alpha', hosts: ['one.test'] }
beforeEach(() => {
  globalThis.IS_REACT_ACT_ENVIRONMENT = true
  root = createRoot(document.body.appendChild(document.createElement('div')))
  client = new QueryClient({ defaultOptions: { queries: { placeholderData: keepPreviousData } } })
  Object.assign(state, { org: 'a', read: true, write: true, admin: false })
  state.list.mockReset().mockResolvedValue({ secrets: [first] })
  state.save.mockReset().mockResolvedValue(undefined)
  state.create.mockReset().mockResolvedValue({ id: 'box' })
  state.navigate.mockClear()
})
afterEach(() => {
  act(() => root.unmount())
  client.clear()
  document.body.replaceChildren()
})
describe('organization secrets in New Box', () => {
  it('preserves a nested secret draft when Box creation succeeds', async () => {
    const created = Promise.withResolvers<{ id: string }>()
    state.create.mockReturnValueOnce(created.promise)
    render()
    await submit()
    await add()
    await click(button('Create new secret'))
    await click(screen.getByRole('button', { name: /Custom secret/ }))
    const name = screen.getByRole<HTMLInputElement>('textbox', { name: 'Name' })
    const value = screen.getByLabelText<HTMLInputElement>('Secret value')
    const replacement = crypto.randomUUID()
    act(() => {
      fireEvent.input(name, { target: { value: 'custom-key' } })
      fireEvent.input(value, { target: { value: replacement } })
    })
    await act(async () => created.resolve({ id: 'new-box' }))
    expect(state.navigate).not.toHaveBeenCalled()
    expect(screen.getByRole<HTMLInputElement>('textbox', { name: 'Name' }).value).toBe('custom-key')
    expect(screen.getByLabelText<HTMLInputElement>('Secret value').value).toBe(replacement)
    expect(state.save).not.toHaveBeenCalled()
  })

  it('omits the field by default without reading metadata', async () => {
    render()
    expect(await submit()).not.toHaveProperty('secrets')
    expect(state.list).not.toHaveBeenCalled()
  })
  it.each([
    { hosts: ['api.openai.com'], provider: 'openai' },
    { hosts: ['aws.connect.psdb.cloud'], provider: 'mysql' },
    { hosts: ['other.example.test'], provider: null },
    { hosts: ['api.openai.com', 'other.example.test'], provider: null },
  ])('shows the saved secret icon and all hosts for $hosts before and after selection', async ({ hosts, provider }) => {
    state.list.mockResolvedValue({ secrets: [{ ...first, name: 'assistant', hosts }] })
    render()
    await add()
    const checkbox = await screen.findByRole('checkbox', { name: 'assistant ' + hosts.join(', ') })
    function checkIcon(row: HTMLElement | null) {
      if (!row) throw new Error('Missing secret row')
      const logo = row.querySelector('img')
      if (provider) {
        expect(logo?.getAttribute('src')).toBe('/providers/' + provider + '.svg')
        expect(logo?.alt).toBe('')
      } else {
        expect(logo).toBeNull()
        expect(row.querySelector('.resource-object-icon svg[aria-hidden="true"]')).toBeTruthy()
      }
    }
    checkIcon(checkbox.closest('label'))
    await click(checkbox)
    await click(button('Done'))
    expect(screen.getByText(hosts.join(', '))).toBeTruthy()
    const remove = button('Remove assistant')
    checkIcon(remove.parentElement)
    await click(remove)
    expect(screen.queryByText('assistant')).toBeNull()
  })
  it('shows the preselected secret before sizing and sends its name alone without listing secrets', async () => {
    state.write = false
    render(true, first)
    const size = screen.getByRole('group', { name: 'Size' })
    expect(button('Remove alpha').compareDocumentPosition(size) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy()
    expect(screen.getByText('one.test')).toBeTruthy()
    expect(screen.getByText(/Any process in this Box/).textContent).toMatch(/reused name/i)
    expect((await submit()).secrets).toEqual([{ secret: 'alpha' }])
    expect(state.list).not.toHaveBeenCalled()
  })
  it('preserves removal through rerenders and preselects again on a fresh mount', async () => {
    render(true, first)
    await click(button('Remove alpha'))
    render(true, { ...first })
    expect(await submit()).not.toHaveProperty('secrets')
    act(() => root.render(null))
    render(true, first)
    expect(button('Remove alpha')).toBeTruthy()
  })
  it.each(['organization', 'read access', 'write access', 'close'])('clears the prefill on %s', async (reset) => {
    render(true, first)
    expect(button('Remove alpha')).toBeTruthy()
    if (reset === 'organization') state.org = 'b'
    if (reset === 'read access') state.read = false
    if (reset === 'write access') state.write = false
    if (reset === 'close') render(false, first)
    render(true, first)
    expect(screen.queryByText('alpha')).toBeNull()
    expect(await submit()).not.toHaveProperty('secrets')
  })
  it('ignores a prefill when the member cannot read secrets', async () => {
    state.read = false
    render(true, first)
    expect(screen.queryByText('alpha')).toBeNull()
    expect(screen.queryByText('one.test')).toBeNull()
    expect(await submit()).not.toHaveProperty('secrets')
    expect(state.list).not.toHaveBeenCalled()
  })
  it('selects across pages, searches hosts and sends names alone', async () => {
    state.list.mockResolvedValueOnce({ secrets: [first], next_page_token: 'cursor' }).mockResolvedValueOnce({
      secrets: [
        { id: '2', name: 'beta', hosts: ['two.test'] },
        { id: '3', name: 'unused', hosts: ['three.test'] },
      ],
    })
    render()
    await add()
    await click(await screen.findByRole('checkbox', { name: /alpha/ }))
    await click(button('Load more secrets'))
    await screen.findByRole('checkbox', { name: /beta/ })
    expect(state.list).toHaveBeenLastCalledWith('a', 'cursor', expect.any(AbortSignal))
    act(() => {
      fireEvent.change(screen.getByLabelText('Search secrets'), { target: { value: 'TWO.TEST' } })
    })
    expect(screen.getAllByRole('checkbox')).toHaveLength(1)
    await click(screen.getByRole('checkbox', { name: /beta/ }))
    await click(button('Done'))
    expect((await submit()).secrets).toEqual([{ secret: 'alpha' }, { secret: 'beta' }])
  })
  it('allows readers to retry and remove without writing', async () => {
    state.write = false
    state.list.mockRejectedValueOnce(new Error('failed'))
    render()
    await add()
    await click(await screen.findByRole('button', { name: 'Retry' }))
    await click(await screen.findByRole('checkbox', { name: /alpha/ }))
    expect(screen.queryByText('Create new secret')).toBeNull()
    await click(button('Done'))
    await click(button('Remove alpha'))
    expect(await submit()).not.toHaveProperty('secrets')
  })
  it.each(['organization', 'permission', 'close'])('resets selection on %s change', async (reset) => {
    render()
    await add()
    await click(await screen.findByRole('checkbox', { name: /alpha/ }))
    if (reset === 'organization') state.org = 'b'
    if (reset === 'permission') state.read = false
    if (reset === 'close') render(false)
    render()
    expect(screen.queryByText('alpha')).toBeNull()
    expect(await submit()).not.toHaveProperty('secrets')
  })
  it('adds a confirmed secret to the current draft after retrying a failed save', async () => {
    state.admin = true
    state.read = false
    state.write = false
    state.list.mockResolvedValue({ secrets: [] })
    state.save.mockRejectedValueOnce(new Error('unconfirmed'))
    render()
    const name = screen.getByRole('textbox', { name: 'Name' })
    act(() => {
      fireEvent.change(name, { target: { value: 'my-agent' } })
    })
    await add()
    await screen.findByText('No secrets yet.')
    await click(button('Create new secret'))
    await click(button('OpenAI api.openai.com'))
    fireEvent.input(screen.getByLabelText('Secret value'), { target: { value: crypto.randomUUID() } })
    await click(button('Create secret'))
    await screen.findByText('Secret creation could not be confirmed.')
    await click(button('Create secret'))
    expect(state.save).toHaveBeenCalledTimes(2)
    expect(button('Remove openai')).toBeTruthy()
    expect(await submit()).toMatchObject({ name: 'my-agent', secrets: [{ secret: 'openai' }] })
  })
})
