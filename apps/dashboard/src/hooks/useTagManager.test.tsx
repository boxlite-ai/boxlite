// @vitest-environment jsdom
/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { MemoryRouter } from 'react-router-dom'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

const config: { googleTagManagerId?: string } = {}
vi.mock('./useConfig', () => ({ useConfig: () => config }))

const tagScripts = () => document.head.querySelectorAll('script[src^="https://www.googletagmanager.com/gtm.js"]')
const commands = () =>
  (window.dataLayer ?? []).map((entry) =>
    Object.prototype.toString.call(entry) === '[object Arguments]' ? Array.from(entry as IArguments) : entry,
  )

describe('useTagManager', () => {
  let container: HTMLDivElement
  let root: Root
  let render: (usage: boolean | undefined, path?: string) => Promise<void>

  beforeEach(async () => {
    globalThis.IS_REACT_ACT_ENVIRONMENT = true
    vi.resetModules()
    delete window.dataLayer
    config.googleTagManagerId = 'GTM-TEST123'
    Object.defineProperty(navigator, 'globalPrivacyControl', { value: undefined, configurable: true })
    const { useTagManager } = await import('./useTagManager')
    function Console({ usage }: { usage: boolean | undefined }) {
      useTagManager(usage)
      return null
    }
    container = document.createElement('div')
    root = createRoot(container)
    render = async (usage, path = '/dashboard/boxes') => {
      await act(async () =>
        root.render(
          <MemoryRouter key={path} initialEntries={[path]}>
            <Console usage={usage} />
          </MemoryRouter>,
        ),
      )
    }
  })
  afterEach(async () => {
    await act(async () => root.unmount())
    tagScripts().forEach((script) => script.remove())
  })

  it('pushes region defaults before loading the container once usage is known to be on', async () => {
    await render(undefined)
    expect(tagScripts()).toHaveLength(0)
    await render(true)
    await render(true)
    expect(tagScripts()).toHaveLength(1)
    expect(tagScripts()[0].getAttribute('src')).toBe('https://www.googletagmanager.com/gtm.js?id=GTM-TEST123')
    const pushed = commands()
    const loadAt = pushed.findIndex((entry) => (entry as { event?: string }).event === 'gtm.js')
    const defaults = pushed.slice(0, loadAt).filter((entry) => Array.isArray(entry) && entry[1] === 'default')
    expect(defaults.map((entry) => (entry as [string, string, Record<string, unknown>])[2])).toEqual([
      expect.objectContaining({
        analytics_storage: 'denied',
        ad_storage: 'denied',
        region: expect.arrayContaining(['DE', 'GB', 'CH', 'BR']),
      }),
      expect.objectContaining({ analytics_storage: 'granted', ad_storage: 'denied', region: ['CA'] }),
      expect.objectContaining({ analytics_storage: 'granted', ad_storage: 'granted' }),
    ])
    expect((defaults[2] as [string, string, Record<string, unknown>])[2]).not.toHaveProperty('region')
  })

  it('gives Google only route templates and campaign parameters, before the container and on navigation', async () => {
    await render(true, '/dashboard/boxes/private-box?utm_source=launch&token=secret')
    await render(true, '/dashboard/settings?tab=settings&code=oauth-code')
    const pushed = commands()
    const loadAt = pushed.findIndex((entry) => (entry as { event?: string }).event === 'gtm.js')
    const pages = pushed.flatMap((entry) =>
      Array.isArray(entry) && entry[0] === 'set' && typeof entry[1] === 'object'
        ? [(entry[1] as { page_location?: string }).page_location]
        : [],
    )
    const origin = window.location.origin
    expect(pages).toEqual([
      `${origin}/dashboard/boxes/:boxId?utm_source=launch`,
      `${origin}/dashboard/boxes/:boxId?utm_source=launch`,
      `${origin}/dashboard/settings`,
    ])
    expect(pushed.findIndex((entry) => Array.isArray(entry) && entry[0] === 'set')).toBeLessThan(loadAt)
    expect(
      pushed
        .filter((entry) => (entry as { event?: string }).event === 'console_page_view')
        .map((e) => (e as { page_location: string }).page_location),
    ).toEqual([`${origin}/dashboard/boxes/:boxId?utm_source=launch`, `${origin}/dashboard/settings`])
    expect(JSON.stringify(pushed)).not.toMatch(/private-box|secret|oauth-code/)
  })

  it('denies every Google consent type under Global Privacy Control', async () => {
    Object.defineProperty(navigator, 'globalPrivacyControl', { value: true, configurable: true })
    await render(true)
    const defaults = commands().filter((entry) => Array.isArray(entry) && entry[1] === 'default')
    expect(defaults).toHaveLength(1)
    const [, , state] = defaults[0] as [string, string, Record<string, unknown>]
    expect(state).not.toHaveProperty('region')
    expect(Object.entries(state).filter(([, value]) => value === 'granted')).toEqual([['security_storage', 'granted']])
    expect(tagScripts()).toHaveLength(1)
  })

  it('loads no Google code when usage is off or the container ID is missing or malformed', async () => {
    await render(false)
    config.googleTagManagerId = undefined
    await render(true)
    config.googleTagManagerId = 'GTM-1"><script>'
    await render(true)
    expect(tagScripts()).toHaveLength(0)
    expect(window.dataLayer).toBeUndefined()
  })

  it('denies every consent type when usage is turned off after loading', async () => {
    await render(true)
    await render(false)
    const updates = commands().filter(
      (entry) => Array.isArray(entry) && entry[0] === 'consent' && entry[1] === 'update',
    )
    expect(updates).toHaveLength(1)
    expect((updates[0] as [string, string, Record<string, string>])[2]).toMatchObject({
      analytics_storage: 'denied',
      ad_storage: 'denied',
      ad_user_data: 'denied',
      ad_personalization: 'denied',
    })
  })
})
