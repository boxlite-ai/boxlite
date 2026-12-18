// @vitest-environment jsdom
/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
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
  let render: (usage: boolean | undefined) => Promise<void>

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
    render = async (usage) => {
      await act(async () => root.render(<Console usage={usage} />))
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
