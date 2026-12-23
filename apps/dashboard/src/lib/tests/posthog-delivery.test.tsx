// @vitest-environment jsdom
// @vitest-environment-options {"url":"https://console.test/dashboard/boxes/private-box?token=private-query"}
/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import posthog from 'posthog-js'
import { act } from 'react'
import { createRoot } from 'react-dom/client'
import { expect, it, vi } from 'vitest'
import { PostHogProviderWrapper } from '@/components/PostHogProviderWrapper'
import { useConsoleIdentity } from '@/hooks/useConsoleIdentity'
import { useConsoleRecording } from '@/hooks/useConsoleRecording'

// The SDK saves the available transports at import time.
const requests = vi.hoisted(() => {
  const sent: { url: URL; headers: Headers; body: BodyInit | null | undefined }[] = []
  vi.stubGlobal('XMLHttpRequest', undefined)
  vi.stubGlobal('fetch', async (url: string, { headers, body }: RequestInit) => {
    sent.push({ url: new URL(url), headers: new Headers(headers), body })
    return Response.json({ flags: {} })
  })
  return sent
})

vi.mock('@/hooks/useConfig', () => ({
  useConfig: () => ({
    apiUrl: 'https://api.test/api',
    posthog: { apiKey: 'phc_test', host: 'https://analytics.test' },
  }),
}))
vi.mock('react-oidc-context', () => ({
  useAuth: () => ({ user: { access_token: 'test-user', profile: { sub: 'person-1', email: 'ana@example.test' } } }),
}))

function Console({ usage, reports }: { usage?: boolean; reports: boolean }) {
  useConsoleIdentity(usage)
  useConsoleRecording('org-1', false, reports)
  return null
}

it('routes PostHog delivery through the Console proxies and stops capturing on opt-out', async () => {
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true)
  const root = createRoot(document.createElement('div'))
  const render = (usage?: boolean, reports = false) =>
    act(async () =>
      root.render(
        <PostHogProviderWrapper>
          <Console usage={usage} reports={reports} />
        </PostHogProviderWrapper>,
      ),
    )
  const events = () => requests.filter(({ url }) => url.pathname.endsWith('/e/'))
  try {
    await render()
    await vi.waitFor(() => {
      const flags = requests.find(({ url }) => url.pathname === '/ingest/flags/')
      expect(flags?.url.searchParams.get('v')).toBe('4')
    })
    expect(events()).toHaveLength(0)
    vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] })
    await render(true)
    const [identity] = events()
    expect(identity.url.href).toMatch(/^https:\/\/console\.test\/ingest\/e\//)
    expect(identity.headers.has('Authorization')).toBe(false)
    expect(JSON.parse(String(identity.body)).batch[0]).toMatchObject({
      event: '$identify',
      $set: { email: 'ana@example.test' },
      properties: {
        distinct_id: 'person-1',
        $current_url: 'https://console.test/dashboard/boxes/:boxId',
        $pathname: '/dashboard/boxes/:boxId',
      },
    })
    expect(identity.body).not.toContain('private-')

    await render(true, true)
    await vi.dynamicImportSettled()
    const flushInterval = posthog.config.request_queue_config?.flush_interval_ms ?? 3000
    window.onerror?.('private-message', window.location.href, 1, 1, new TypeError('private-message'))
    await vi.advanceTimersByTimeAsync(flushInterval)
    expect(events()).toHaveLength(2)
    const [, report] = events()
    expect(report.url.href).toMatch(/^https:\/\/api\.test\/api\/analytics\/organizations\/org-1\/posthog\/e\//)
    expect(report.headers.get('Authorization')).toBe('Bearer test-user')
    expect(report.headers.get('X-BoxLite-Error-Format')).toBe('redacted-v1')
    expect(JSON.parse(String(report.body)).batch).toMatchObject([
      { event: '$exception', properties: { $exception_list: [{ type: 'TypeError', value: '[redacted]' }] } },
    ])
    expect(report.body).not.toContain('private-')

    await render(false)
    posthog.alias('other-visitor')
    await vi.advanceTimersByTimeAsync(flushInterval)
    expect(posthog.has_opted_out_capturing()).toBe(true)
    expect(events()).toHaveLength(2)
  } finally {
    await act(async () => root.unmount())
    await posthog.shutdown()
    vi.useRealTimers()
    vi.unstubAllGlobals()
  }
})
