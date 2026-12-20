// @vitest-environment jsdom
// @vitest-environment-options {"url": "https://app.boxlite.ai/"}
/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { act, type ReactNode } from 'react'
import { createRoot } from 'react-dom/client'
import { describe, expect, it, vi } from 'vitest'
import { PostHogProviderWrapper } from '../PostHogProviderWrapper'

const providerOptions = vi.hoisted(() => ({ current: undefined as Record<string, unknown> | undefined }))

vi.mock('posthog-js/react', () => ({
  PostHogProvider: ({ options, children }: { options: Record<string, unknown>; children: ReactNode }) => {
    providerOptions.current = options
    return children
  },
}))

vi.mock('@/hooks/useConfig', () => ({
  useConfig: () => ({
    // The API host rewrites every path under `/api`, so the proxy is unreachable there.
    apiUrl: 'https://api.boxlite.ai/api',
    posthog: { apiKey: 'phc_test', host: 'https://us.posthog.com' },
  }),
}))

describe('PostHogProviderWrapper', () => {
  it('sends posthog-js traffic to the Console origin proxy, not the API host', () => {
    const root = createRoot(document.createElement('div'))
    act(() => root.render(<PostHogProviderWrapper>child</PostHogProviderWrapper>))
    act(() => root.unmount())

    expect(providerOptions.current?.api_host).toBe('https://app.boxlite.ai/ph-proxy')
    expect(providerOptions.current?.ui_host).toBe('https://us.posthog.com')
  })
})
