// @vitest-environment jsdom
// @vitest-environment-options {"url": "https://console.test/"}
/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { beforeSend } from '@/lib/console-recording'
import { useConsoleRecording } from './useConsoleRecording'

const posthog = { set_config: vi.fn(), opt_in_capturing: vi.fn(), opt_out_capturing: vi.fn() }
const auth = { user: { access_token: 'first' } as { access_token: string } | undefined }
vi.mock('posthog-js/react', () => ({ usePostHog: () => posthog }))
vi.mock('react-oidc-context', () => ({ useAuth: () => auth }))
vi.mock('./useConfig', () => ({
  useConfig: () => ({ apiUrl: 'https://api.console.test/api', posthog: { host: 'https://us.posthog.com' } }),
}))
vi.mock('posthog-js/dist/posthog-recorder', () => ({}))
const loadReports = vi.hoisted(() => Promise.withResolvers<void>())
vi.mock('posthog-js/dist/exception-autocapture', async () => {
  await loadReports.promise
  return {}
})

function Console({ recording, reports }: { recording: boolean; reports: boolean }) {
  useConsoleRecording('org-1', recording, reports)
  return null
}

describe('useConsoleRecording', () => {
  const relay = 'https://api.console.test/api/analytics/organizations/org-1/posthog'
  let container: HTMLDivElement
  let root: Root
  const render = async (recording: boolean, reports = false) => {
    await act(async () => root.render(<Console recording={recording} reports={reports} />))
  }

  beforeEach(() => {
    ;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true
    vi.clearAllMocks()
    auth.user = { access_token: 'first' }
    container = document.createElement('div')
    root = createRoot(container)
  })

  afterEach(() => act(() => root.unmount()))

  it('does nothing without a scoped recording decision', async () => {
    await render(false)
    expect(posthog.set_config).not.toHaveBeenCalled()
    expect(posthog.opt_in_capturing).not.toHaveBeenCalled()
  })

  it('starts through the relay with reports declined and follows token refreshes', async () => {
    await render(true)
    expect(posthog.set_config).toHaveBeenCalledWith(
      expect.objectContaining({
        api_host: relay,
        request_headers: { Authorization: 'Bearer first', 'X-BoxLite-Error-Format': 'redacted-v1' },
        disable_session_recording: false,
        capture_exceptions: false,
      }),
    )
    expect(posthog.opt_in_capturing).toHaveBeenCalledWith({ captureEventName: false })
    auth.user = { access_token: 'second' }
    await render(true)
    expect(posthog.set_config).toHaveBeenLastCalledWith({
      request_headers: { Authorization: 'Bearer second', 'X-BoxLite-Error-Format': 'redacted-v1' },
    })
  })

  it('cancels a pending start on withdrawal and stops an active recorder on token loss', async () => {
    await render(true, true)
    await render(false)
    loadReports.resolve()
    await vi.dynamicImportSettled()
    expect(posthog.set_config).not.toHaveBeenCalled()

    await render(true, true)
    expect(posthog.set_config).toHaveBeenCalledWith(
      expect.objectContaining({ capture_exceptions: expect.objectContaining({ capture_unhandled_errors: true }) }),
    )
    auth.user = undefined
    await render(true, true)
    expect(posthog.set_config).toHaveBeenLastCalledWith(
      expect.objectContaining({ api_host: 'https://console.test/ingest', request_headers: {} }),
    )
    expect(posthog.opt_out_capturing).not.toHaveBeenCalled()
  })

  it('sends exceptions and rejects snapshots when only reports are enabled', async () => {
    loadReports.resolve()
    await render(false, true)
    await vi.dynamicImportSettled()
    expect(posthog.set_config.mock.lastCall?.[0]).toMatchObject({
      api_host: relay,
      request_headers: { Authorization: 'Bearer first', 'X-BoxLite-Error-Format': 'redacted-v1' },
      disable_session_recording: true,
      capture_exceptions: { capture_unhandled_errors: true },
    })
    const event = { uuid: 'id', properties: {}, event: '$exception' }
    expect(beforeSend(event)).not.toBeNull()
    expect(beforeSend({ ...event, event: '$snapshot' })).toBeNull()
  })
})
