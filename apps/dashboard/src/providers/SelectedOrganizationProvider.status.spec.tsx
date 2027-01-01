// @vitest-environment jsdom
import { screen } from '@testing-library/dom'
import { act, useContext } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { toast, Toaster } from 'sonner'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { SelectedOrganizationProvider } from './SelectedOrganizationProvider'
import { BoxliteError } from '@/api/errors'
import { ORGANIZATION_SESSION_EVENT, readOrganizationSession } from '@/lib/organization-session'
import { handleApiError } from '@/lib/error-handling'
import { SelectedOrganizationContext, ISelectedOrganizationContext } from '@/contexts/SelectedOrganizationContext'
import { OrganizationRolePermissionsEnum as Permission } from '@boxlite-ai/api-client'
const mocks = vi.hoisted(() => ({
  api: { listOrganizationMembers: vi.fn() },
  organizations: [{ id: 'one', name: 'One' }] as { id: string; name: string; appHostingPermissions?: string[] }[],
  user: { profile: { sub: 'user' } },
}))
vi.mock('@/hooks/useApi', () => ({ useApi: () => ({ organizationsApi: mocks.api }) }))
vi.mock('@/hooks/useOrganizations', () => ({
  useOrganizations: () => ({ organizations: mocks.organizations, refreshOrganizations: async () => {} }),
}))
vi.mock('@/hooks/queries/useOrganizationBoxLimitsQuery', () => ({ useOrganizationBoxLimitsQuery: () => {} }))
vi.mock('react-oidc-context', () => ({ useAuth: () => ({ user: mocks.user }) }))
vi.mock('posthog-js/react', () => ({ usePostHog: () => null }))
vi.mock('@/lib/error-handling', () => ({ handleApiError: vi.fn() }))
let root: Root
let context: ISelectedOrganizationContext
function Probe() {
  context = useContext(SelectedOrganizationContext)!
  return (
    <div>
      {context.selectedOrganization?.id}:{context.organizationMembersStatus}
    </div>
  )
}
const render = (withToaster = false) =>
  act(async () =>
    root.render(
      <SelectedOrganizationProvider>
        <Probe />
        {withToaster && <Toaster />}
      </SelectedOrganizationProvider>,
    ),
  )
beforeEach(() => {
  globalThis.IS_REACT_ACT_ENVIRONMENT = true
  mocks.api.listOrganizationMembers.mockReset()
  mocks.organizations = [{ id: 'one', name: 'One' }]
  sessionStorage.clear()
  localStorage.clear()
  vi.mocked(handleApiError).mockReset()
  const host = document.createElement('div')
  document.body.append(host)
  root = createRoot(host)
})
afterEach(() => {
  act(() => root.unmount())
  for (const { id } of toast.getToasts()) toast.dismiss(id)
  vi.useRealTimers()
  document.body.innerHTML = ''
})
it.each(['success', 'failure'])('prevents a late switch %s from changing the active session', async (outcome) => {
  const old = Promise.withResolvers<unknown>()
  const members = { data: [{ userId: 'user', assignedRoles: [] }] }
  mocks.organizations.push({ id: 'two', name: 'Two' }, { id: 'three', name: 'Three' })
  mocks.api.listOrganizationMembers.mockResolvedValue(members)
  await render()
  mocks.api.listOrganizationMembers.mockReturnValueOnce(old.promise)
  const selected = vi.fn()
  window.addEventListener(ORGANIZATION_SESSION_EVENT, selected)
  try {
    const first = context.onSelectOrganization('two').catch(() => 'rejected')
    await act(async () => {
      expect(await context.onSelectOrganization('three')).toBe(true)
    })
    await act(async () => {
      if (outcome === 'success') old.resolve(members)
      else old.reject(new Error('obsolete switch'))
      await first
    })
    expect([
      context.selectedOrganization?.id,
      readOrganizationSession('user'),
      localStorage.getItem('SelectedOrganizationId'),
      selected.mock.calls.length,
    ]).toEqual(['three', 'three', 'three', 1])
    expect(handleApiError).not.toHaveBeenCalled()
    expect(await first).toBe(false)
  } finally {
    window.removeEventListener(ORGANIZATION_SESSION_EVENT, selected)
  }
})

describe('key permission readiness', () => {
  it.each([false, true])(
    'intersects a non-owner administrator with the current organization grant (admin=%s)',
    async (admin) => {
      mocks.organizations[0].appHostingPermissions = ['read:apps']
      mocks.api.listOrganizationMembers.mockResolvedValueOnce({
        data: [{ userId: 'user', role: 'member', assignedRoles: [], isSystemAdmin: admin }],
      })
      await render()
      expect(context.authenticatedUserHasPermission(Permission.READ_APPS)).toBe(admin)
      expect(context.authenticatedUserHasPermission(Permission.WRITE_APPS)).toBe(false)
    },
  )
  it('distinguishes failed membership loading from a ready empty result and retries', async () => {
    mocks.api.listOrganizationMembers.mockRejectedValueOnce(new Error('offline')).mockResolvedValueOnce({ data: [] })
    await render()
    expect(document.body.textContent).toBe('one:error')
    await act(async () => {
      await context.refreshOrganizationMembers()
    })
    expect(document.body.textContent).toBe('one:ready')
  })
  it('shows a new member failure when a switch retry overlaps the previous notice dismissal', async () => {
    vi.useFakeTimers()
    const real = await vi.importActual<typeof import('@/lib/error-handling')>('@/lib/error-handling')
    vi.mocked(handleApiError).mockImplementation(real.handleApiError)
    const first = new BoxliteError('First switch failed', { statusCode: 503 })
    const next = new BoxliteError('Next switch failed', { statusCode: 503 })
    mocks.organizations.push({ id: 'two', name: 'Two' })
    mocks.api.listOrganizationMembers
      .mockResolvedValueOnce({ data: [] })
      .mockRejectedValueOnce(first)
      .mockResolvedValueOnce({ data: [] })
      .mockRejectedValueOnce(next)
    await render(true)
    await act(async () => {
      await expect(context.onSelectOrganization('two')).rejects.toBe(first)
      await vi.advanceTimersByTimeAsync(25)
    })
    expect(screen.getByText(/First switch failed/)).toBeTruthy()
    // Members loaded, but the user is missing, so the same switch can be retried.
    await act(async () => {
      expect(await context.onSelectOrganization('two')).toBe(false)
    })
    await act(async () => {
      await vi.advanceTimersByTimeAsync(40)
      await expect(context.onSelectOrganization('two')).rejects.toBe(next)
      await vi.advanceTimersByTimeAsync(250)
    })
    expect(screen.queryAllByText('Failed to fetch organization members')).toHaveLength(1)
    expect(screen.getByText(/Next switch failed/)).toBeTruthy()
  })
  it.each(['immediate recovery', 'new failure during dismissal'])(
    'shows one notice for consecutive member failures and clears it on recovery (%s)',
    async (timing) => {
      vi.useFakeTimers()
      const real = await vi.importActual<typeof import('@/lib/error-handling')>('@/lib/error-handling')
      vi.mocked(handleApiError).mockImplementation(real.handleApiError)
      const advance = (ms: number) =>
        act(async () => {
          await vi.advanceTimersByTimeAsync(ms)
        })
      const notices = () => screen.queryAllByText('Failed to fetch organization members')
      const failure = new BoxliteError('Members unavailable', { statusCode: 503 })
      mocks.api.listOrganizationMembers.mockRejectedValue(failure)
      await render(true)
      expect(toast.getToasts()).toHaveLength(1)
      await act(async () => {
        await expect(context.refreshOrganizationMembers()).rejects.toBe(failure)
      })
      expect(toast.getToasts()).toHaveLength(1)
      const failsAgain = timing === 'new failure during dismissal'
      if (failsAgain) {
        await advance(25)
        expect(notices()).toHaveLength(1)
      }
      mocks.api.listOrganizationMembers.mockResolvedValueOnce({ data: [] })
      await act(async () => {
        await context.refreshOrganizationMembers()
      })
      expect(toast.getToasts()).toHaveLength(0)
      // Sonner queues insertion and keeps a dismissed notice mounted for its 200 ms exit animation.
      await advance(40)
      if (failsAgain) {
        const next = new BoxliteError('New refresh failed', { statusCode: 503 })
        mocks.api.listOrganizationMembers.mockRejectedValueOnce(next)
        await act(async () => {
          await expect(context.refreshOrganizationMembers()).rejects.toBe(next)
        })
      }
      await advance(250)
      expect(notices()).toHaveLength(failsAgain ? 1 : 0)
      if (failsAgain) expect(screen.getByText(/New refresh failed/)).toBeTruthy()
    },
  )
  it('does not use the previous organization readiness while the new members load', async () => {
    mocks.api.listOrganizationMembers
      .mockResolvedValueOnce({ data: [] })
      .mockImplementationOnce(() => new Promise(() => {}))
    await render()
    expect(document.body.textContent).toBe('one:ready')
    mocks.organizations = [{ id: 'two', name: 'Two' }]
    await render()
    expect(document.body.textContent).toBe('two:loading')
  })
})

it.each(['success', 'failure'])('ignores an older refresh %s after a newer refresh completes', async (outcome) => {
  mocks.api.listOrganizationMembers.mockResolvedValueOnce({ data: [] })
  await render()
  let resolveOld!: (value: unknown) => void
  let rejectOld!: (error: Error) => void
  mocks.api.listOrganizationMembers.mockImplementationOnce(
    () =>
      new Promise((resolve, reject) => {
        resolveOld = resolve
        rejectOld = reject
      }),
  )
  const newerMembers = [{ userId: 'newer', assignedRoles: [] }]
  mocks.api.listOrganizationMembers.mockResolvedValueOnce({ data: newerMembers })
  let older!: Promise<unknown>
  await act(async () => {
    older = context.refreshOrganizationMembers().catch(() => undefined)
  })
  await act(async () => {
    await context.refreshOrganizationMembers()
  })
  await act(async () => {
    if (outcome === 'success') resolveOld({ data: [] })
    else rejectOld(new Error('older request failed'))
    await older
  })
  expect(context.organizationMembers).toEqual(newerMembers)
  expect(context.organizationMembersStatus).toBe('ready')
})
