// @vitest-environment jsdom
/*
 * Modified by BoxLite AI, 2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { act, StrictMode } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'
import { toast } from 'sonner'
import EmailVerify from './EmailVerify'
import { RoutePath } from '@/enums/RoutePath'

const mocks = vi.hoisted(() => ({
  params: { organizationId: 'org-1', email: 'a@b.c', token: 'tok-1' },
  navigate: vi.fn(),
  verifyOrganizationEmail: vi.fn(),
  onSelectOrganization: vi.fn(),
}))

vi.mock('sonner', () => ({ toast: { success: vi.fn() } }))

vi.mock('react-router-dom', () => ({
  useNavigate: () => mocks.navigate,
  useParams: () => mocks.params,
}))

vi.mock('@/hooks/useApi', () => ({
  useApi: () => ({ billingApi: { verifyOrganizationEmail: mocks.verifyOrganizationEmail } }),
}))

// The provider hands back a NEW onSelectOrganization identity each render: selecting an
// organization sets selectedOrganizationId, which re-creates refreshOrganizationMembers and
// therefore handleSelectOrganization (SelectedOrganizationProvider.tsx:115,148). Re-creating it
// here is what reproduces the dependency change the page sees in production.
vi.mock('@/hooks/useSelectedOrganization', () => ({
  useSelectedOrganization: () => ({
    onSelectOrganization: (...args: unknown[]) => mocks.onSelectOrganization(...args),
  }),
}))

let container: HTMLDivElement
let root: Root

beforeAll(() => {
  ;(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true
})

beforeEach(() => {
  mocks.params = { organizationId: 'org-1', email: 'a@b.c', token: 'tok-1' }
  vi.useFakeTimers()
  mocks.navigate.mockReset()
  mocks.onSelectOrganization.mockReset().mockResolvedValue(true)
  mocks.verifyOrganizationEmail
    .mockReset()
    .mockResolvedValueOnce(undefined)
    .mockRejectedValue(new Error('verification token already used'))
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
})

afterEach(() => {
  act(() => root.unmount())
  container.remove()
  vi.useRealTimers()
})

async function flush() {
  // Two awaits: one for the verify promise, one for the state updates it queues.
  await act(async () => {
    await Promise.resolve()
    await Promise.resolve()
  })
}

describe('EmailVerify', () => {
  it('rejects a verification link without a token before issuing any requests', async () => {
    mocks.params.token = ''
    await act(async () => root.render(<EmailVerify />))
    expect(document.title).toBe('Verify email · BoxLite')
    expect(container.textContent).toContain('Invalid verification link')
    expect(mocks.verifyOrganizationEmail).not.toHaveBeenCalled()
    expect(mocks.onSelectOrganization).not.toHaveBeenCalled()
  })

  it.each(['denied', 'rejected'])('does not redirect when organization selection is %s', async (outcome) => {
    if (outcome === 'denied') mocks.onSelectOrganization.mockResolvedValue(false)
    else mocks.onSelectOrganization.mockRejectedValue(new Error('offline'))
    await act(async () => root.render(<EmailVerify />))
    await flush()
    act(() => vi.advanceTimersByTime(1000))
    expect(mocks.navigate).not.toHaveBeenCalled()
    expect(container.textContent).toContain('Email verified, but')
    expect(mocks.verifyOrganizationEmail).toHaveBeenCalledTimes(1)
  })

  it('lets a failed verification return to billing with the action button', async () => {
    mocks.verifyOrganizationEmail.mockReset().mockRejectedValue(new Error('expired token'))
    await act(async () =>
      root.render(
        <StrictMode>
          <EmailVerify />
        </StrictMode>,
      ),
    )
    await flush()
    expect(mocks.verifyOrganizationEmail).toHaveBeenCalledOnce()
    expect(container.querySelector('[role="alert"]')?.textContent).toContain('error occurred')
    const button = container.querySelector<HTMLButtonElement>('button')!
    expect(button.textContent).toBe('Go to billing')

    act(() => button.click())

    expect(mocks.navigate).toHaveBeenCalledWith(RoutePath.BILLING, { replace: true })
    expect(mocks.onSelectOrganization).not.toHaveBeenCalled()
  })

  it('opens billing immediately once after selection even when the effect re-runs', async () => {
    await act(async () => root.render(<EmailVerify />))
    expect(mocks.navigate).toHaveBeenCalledWith(RoutePath.BILLING, { replace: true })
    await act(async () => root.render(<EmailVerify />))
    expect(mocks.verifyOrganizationEmail).toHaveBeenCalledOnce()
    expect(mocks.onSelectOrganization).toHaveBeenCalledOnce()
    expect(mocks.navigate).toHaveBeenCalledOnce()
    expect(toast.success).toHaveBeenCalledExactlyOnceWith('Email verified')
  })

  it('does not redirect when the page closes during selection', async () => {
    let select!: (value: boolean) => void
    mocks.onSelectOrganization.mockReturnValue(
      new Promise<boolean>((resolve) => {
        select = resolve
      }),
    )
    await act(async () => root.render(<EmailVerify />))
    expect(mocks.onSelectOrganization).toHaveBeenCalledOnce()
    expect(container.querySelector('[role=status]')).not.toBeNull()
    expect(mocks.navigate).not.toHaveBeenCalled()
    act(() => root.unmount())
    await act(async () => select(true))
    expect(mocks.navigate).not.toHaveBeenCalled()
    root = createRoot(container)
  })
})

it('leaves the current organization alone when verification finishes on another page', async () => {
  let finish!: () => void
  mocks.verifyOrganizationEmail.mockReset().mockReturnValue(
    new Promise<void>((resolve) => {
      finish = resolve
    }),
  )
  await act(async () => root.render(<EmailVerify />))
  await act(async () => root.render(null))
  await act(async () => finish())
  expect(mocks.onSelectOrganization).not.toHaveBeenCalled()
})

it('retries selection without replaying verification and replaces the spent link', async () => {
  mocks.onSelectOrganization.mockResolvedValueOnce(false)
  await act(async () => root.render(<EmailVerify />))
  const retry = Array.from(container.querySelectorAll('button')).find((b) => b.textContent === 'Retry switch')
  expect(retry).toBeDefined()
  if (!retry) throw new Error('Missing retry action')
  await act(async () => retry.click())
  expect(mocks.onSelectOrganization).toHaveBeenCalledTimes(2)
  expect(mocks.verifyOrganizationEmail).toHaveBeenCalledOnce()
  expect(mocks.navigate).toHaveBeenCalledWith(RoutePath.BILLING, { replace: true })
})
