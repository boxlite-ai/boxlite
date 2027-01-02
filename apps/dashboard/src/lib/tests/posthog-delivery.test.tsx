// @vitest-environment jsdom
// @vitest-environment-options {"url":"https://console.example.test/dashboard/boxes/private-box?token=private-query#bl_ph=test-visitor-id","referrer":"https://example.test/"}
/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import posthog from 'posthog-js'
import { act } from 'react'
import { createRoot } from 'react-dom/client'
import { expect, it, vi } from 'vitest'
import { PostHogProviderWrapper } from '@/components/PostHogProviderWrapper'
import { useConsoleIdentity } from '@/hooks/useConsoleIdentity'
import { useConsoleRecording } from '@/hooks/useConsoleRecording'
import { captureWebsiteVisitor } from '@/lib/website-visitor'

// The SDK saves the available transports at import time.
const { requests, beacons } = vi.hoisted(() => {
  const requests: { url: URL; headers: Headers; body: BodyInit | null | undefined; keepalive?: boolean }[] = []
  const beacons: string[] = []
  Object.defineProperty(navigator, 'sendBeacon', {
    configurable: true,
    value: (url: string) => {
      beacons.push(new URL(url).pathname)
      return true
    },
  })
  vi.stubGlobal('XMLHttpRequest', undefined)
  vi.stubGlobal('fetch', async (url: string, { headers, body, keepalive }: RequestInit) => {
    requests.push({ url: new URL(url), headers: new Headers(headers), body, keepalive })
    return Response.json({ flags: {}, analytics: { endpoint: '/i/v0/e/' }, sessionRecording: { endpoint: '/s/' } })
  })
  return { requests, beacons }
})

vi.mock('@/hooks/useConfig', () => ({
  useConfig: () => ({
    apiUrl: 'https://api.test/api',
    posthog: { apiKey: 'phc_test', host: 'https://analytics.test' },
  }),
}))
const user = vi.hoisted(() => ({ access_token: 'test-user', profile: { sub: 'person-1', email: 'ana@example.test' } }))
vi.mock('react-oidc-context', () => ({ useAuth: () => ({ user }) }))

type Preferences = { usage?: boolean; reports?: boolean; replay?: boolean }

function Console({ usage, reports = false, replay = false }: Preferences) {
  useConsoleIdentity(usage)
  useConsoleRecording('org-1', replay, reports)
  return null
}

it('routes PostHog delivery through the Console proxies and stops capturing on opt-out', async () => {
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true)
  const root = createRoot(document.createElement('div'))
  const render = (preferences: Preferences = {}) =>
    act(async () =>
      root.render(
        <PostHogProviderWrapper>
          <Console {...preferences} />
        </PostHogProviderWrapper>,
      ),
    )
  // PostHog's remote config moves events from the SDK's default `/e/` to this path.
  const events = () => requests.filter(({ url }) => url.pathname.endsWith('/i/v0/e/'))
  try {
    captureWebsiteVisitor()
    await render()
    await vi.waitFor(() => {
      const flags = requests.find(({ url }) => url.pathname === '/ingest/flags/')
      expect(flags?.url.searchParams.get('v')).toBe('4')
    })
    expect(events()).toHaveLength(0)
    vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] })
    await render({ usage: true })
    const [identity] = events()
    expect(identity.url.href).toMatch(/^https:\/\/console\.example\.test\/ingest\/i\/v0\/e\//)
    expect(identity.headers.has('Authorization')).toBe(false)
    expect(JSON.parse(String(identity.body)).batch[0]).toMatchObject({
      event: '$identify',
      $set: { email: 'ana@example.test' },
      properties: {
        distinct_id: 'person-1',
        $current_url: 'https://console.example.test/dashboard/boxes/:boxId',
        $pathname: '/dashboard/boxes/:boxId',
      },
    })
    expect(identity.body).not.toContain('private-')
    expect.soft(events()).toHaveLength(2)

    await render({ usage: true, reports: true })
    await vi.dynamicImportSettled()
    const flushInterval = posthog.config.request_queue_config?.flush_interval_ms ?? 3000
    window.onerror?.('private-message', window.location.href, 1, 1, new TypeError('private-message'))
    await vi.advanceTimersByTimeAsync(flushInterval)
    expect(events()).toHaveLength(3)
    const [, alias, report] = events()
    expect(alias.url.pathname).toBe('/ingest/i/v0/e/')
    expect.soft(alias.headers.has('Authorization')).toBe(false)
    expect(JSON.parse(String(alias.body)).batch[0]).toMatchObject({
      event: '$create_alias',
      properties: { alias: 'test-visitor-id' },
    })
    expect(report.url.href).toMatch(/^https:\/\/api\.test\/api\/analytics\/organizations\/org-1\/posthog\/i\/v0\/e\//)
    expect(report.headers.get('Authorization')).toBe('Bearer test-user')
    expect(report.headers.get('X-BoxLite-Error-Format')).toBe('redacted-v1')
    expect(JSON.parse(String(report.body)).batch).toMatchObject([
      { event: '$exception', properties: { $exception_list: [{ type: 'TypeError', value: '[redacted]' }] } },
    ])
    expect(report.body).not.toContain('private-')

    const enabled = { usage: true, reports: true, replay: true }
    await render(enabled)
    await vi.dynamicImportSettled()
    window.onerror?.('private-final', window.location.href, 1, 1, new TypeError('private-final'))
    // The recorder queues its last snapshot before pagehide drains the SDK queue.
    window.dispatchEvent(new Event('beforeunload'))
    user.access_token = 'refreshed-token'
    await render(enabled)
    const beforeExit = requests.length
    window.dispatchEvent(new Event('pagehide'))
    expect(beacons).toEqual([])
    const final = requests.slice(beforeExit)
    expect(final.map(({ url }) => url.pathname).sort()).toEqual([
      '/api/analytics/organizations/org-1/posthog/i/v0/e/',
      '/api/analytics/organizations/org-1/posthog/s/',
    ])
    for (const { url, headers, body, keepalive } of final) {
      expect(url.origin).toBe('https://api.test')
      expect(headers.get('Authorization')).toBe('Bearer refreshed-token')
      expect(headers.get('X-BoxLite-Error-Format')).toBe('redacted-v1')
      expect(keepalive).toBe(true)
      // The SDK encodes unload bodies before it selects the available transport.
      expect(url.searchParams.get('compression')).toBe('base64')
      const payload = atob(String(body))
      expect(payload).not.toContain('private-final')
      expect(payload).not.toContain('refreshed-token')
      expect(payload).not.toContain('Bearer test-user')
      expect(payload).toContain(url.pathname.endsWith('/e/') ? '[redacted]' : '$snapshot_data')
    }

    await render({ usage: false })
    posthog.alias('other-visitor')
    await vi.advanceTimersByTimeAsync(flushInterval)
    expect(posthog.has_opted_out_capturing()).toBe(true)
    expect(events()).toHaveLength(4)
  } finally {
    await act(async () => root.unmount())
    await posthog.shutdown()
    Reflect.deleteProperty(navigator, 'sendBeacon')
    vi.useRealTimers()
    vi.unstubAllGlobals()
  }
})
