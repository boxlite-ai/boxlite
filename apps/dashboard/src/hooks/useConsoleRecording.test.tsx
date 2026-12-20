// @vitest-environment jsdom
// @vitest-environment-options {"url": "https://console.test/"}
/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { useConsoleRecording } from './useConsoleRecording'

const posthog = { set_config: vi.fn(), opt_in_capturing: vi.fn(), opt_out_capturing: vi.fn() }
const auth = { user: { access_token: 'first' } as { access_token: string } | undefined }
vi.mock('posthog-js/react', () => ({ usePostHog: () => posthog }))
vi.mock('react-oidc-context', () => ({ useAuth: () => auth }))
vi.mock('./useConfig', () => ({
  useConfig: () => ({ apiUrl: 'https://api.console.test/api', posthog: { host: 'https://us.posthog.com' } }),
}))
vi.mock('posthog-js/dist/posthog-recorder', () => ({}))
vi.mock('posthog-js/dist/exception-autocapture', () => ({}))

function Console({ enabledFrom }: { enabledFrom: string | null }) {
  useConsoleRecording('org-1', enabledFrom)
  return null
}

describe('useConsoleRecording', () => {
  const relay = 'https://api.console.test/api/analytics/organizations/org-1/posthog'
  let container: HTMLDivElement
  let root: Root
  const render = async (enabledFrom: string | null) => {
    await act(async () => root.render(<Console enabledFrom={enabledFrom} />))
  }

  beforeEach(() => {
    ;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true
    vi.clearAllMocks()
    auth.user = { access_token: 'first' }
    container = document.createElement('div')
    root = createRoot(container)
  })

  afterEach(() => act(() => root.unmount()))

  it('does nothing without a verified grant', async () => {
    await render(null)
    expect(posthog.set_config).not.toHaveBeenCalled()
    expect(posthog.opt_in_capturing).not.toHaveBeenCalled()
  })

  it('starts through the relay on a grant and follows token refreshes', async () => {
    await render('2026-12-12T00:00:00.000Z')
    expect(posthog.set_config).toHaveBeenCalledWith(
      expect.objectContaining({ api_host: relay, request_headers: { Authorization: 'Bearer first' } }),
    )
    expect(posthog.opt_in_capturing).toHaveBeenCalledWith({ captureEventName: false })
    auth.user = { access_token: 'second' }
    await render('2026-12-12T00:00:00.000Z')
    expect(posthog.set_config).toHaveBeenLastCalledWith({ request_headers: { Authorization: 'Bearer second' } })
  })

  it('stops and returns to PostHog when the grant ends, leaving the usage opt-in alone', async () => {
    await render('2026-12-12T00:00:00.000Z')
    await render(null)
    expect(posthog.set_config).toHaveBeenLastCalledWith(
      expect.objectContaining({ api_host: 'https://console.test/ph-proxy', request_headers: {} }),
    )
    expect(posthog.opt_out_capturing).not.toHaveBeenCalled()
  })
})
