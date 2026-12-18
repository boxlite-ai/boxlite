// @vitest-environment jsdom
// @vitest-environment-options {"url": "https://app.boxlite.ai/"}
/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { beforeSend } from '@/lib/console-recording'
import { captureWebsiteVisitor, takeWebsiteVisitor } from '@/lib/website-visitor'
import { useConsoleIdentity } from './useConsoleIdentity'

const posthog = {
  distinctId: 'a1',
  get_distinct_id: vi.fn(() => posthog.distinctId),
  identify: vi.fn(),
  alias: vi.fn(),
  opt_in_capturing: vi.fn(),
  opt_out_capturing: vi.fn(),
}
vi.mock('posthog-js/react', () => ({ usePostHog: () => posthog }))
vi.mock('react-oidc-context', () => ({
  useAuth: () => ({ user: { profile: { sub: 'ana-sub', email: 'ana@example.com' } } }),
}))

function Console({ usage }: { usage: boolean | undefined }) {
  useConsoleIdentity(usage)
  return null
}
const identify = { uuid: 'u', event: '$identify', properties: {} }

describe('useConsoleIdentity', () => {
  let root: Root
  const render = async (usage: boolean | undefined) => {
    await act(async () => root.render(<Console usage={usage} />))
  }
  beforeEach(() => {
    globalThis.IS_REACT_ACT_ENVIRONMENT = true
    vi.clearAllMocks()
    posthog.distinctId = 'a1'
    root = createRoot(document.createElement('div'))
  })
  afterEach(async () => {
    await act(async () => root.unmount())
    takeWebsiteVisitor()
  })
  const handOff = (id: string) => {
    Object.defineProperty(document, 'referrer', { value: 'https://boxlite.ai/', configurable: true })
    window.history.replaceState(null, '', `/#bl_ph=${id}`)
    captureWebsiteVisitor()
  }

  it('does nothing until the saved choice is known', async () => {
    await render(undefined)
    expect(posthog.opt_in_capturing).not.toHaveBeenCalled()
    expect(posthog.opt_out_capturing).not.toHaveBeenCalled()
    expect(posthog.identify).not.toHaveBeenCalled()
  })

  it('opts in and identifies an anonymous visitor with email, so the website visits merge', async () => {
    await render(true)
    expect(posthog.opt_in_capturing).toHaveBeenCalledWith({ captureEventName: false })
    expect(posthog.identify).toHaveBeenCalledWith('ana-sub', { email: 'ana@example.com' })
    expect(beforeSend(identify)?.event).toBe('$identify')
  })

  it('aliases the website visitor after identifying, so the website visits merge', async () => {
    handOff('website-visitor-1')
    await render(true)
    expect(posthog.identify).toHaveBeenCalledWith('ana-sub', { email: 'ana@example.com' })
    expect(posthog.alias).toHaveBeenCalledWith('website-visitor-1')
    expect(posthog.identify.mock.invocationCallOrder[0]).toBeLessThan(posthog.alias.mock.invocationCallOrder[0])
    expect(beforeSend({ uuid: 'u', event: '$create_alias', properties: {} })?.event).toBe('$create_alias')
    expect(takeWebsiteVisitor()).toBeUndefined()
  })

  it('does not identify again once the person is identified', async () => {
    posthog.distinctId = 'ana-sub'
    await render(true)
    expect(posthog.identify).not.toHaveBeenCalled()
  })

  it('opts out, never identifies and drops the hand-off when usage is off', async () => {
    handOff('website-visitor-1')
    await render(false)
    expect(posthog.alias).not.toHaveBeenCalled()
    expect(takeWebsiteVisitor()).toBeUndefined()
    expect(posthog.opt_out_capturing).toHaveBeenCalled()
    expect(posthog.opt_in_capturing).not.toHaveBeenCalled()
    expect(posthog.identify).not.toHaveBeenCalled()
    expect(beforeSend(identify)).toBeNull()
  })
})
