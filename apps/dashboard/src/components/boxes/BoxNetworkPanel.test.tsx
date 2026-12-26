// @vitest-environment jsdom
/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { NetworkMode, type NetworkInfo } from '@boxlite-ai/api-client'
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeAll, describe, expect, it, vi } from 'vitest'
import { BoxNetworkPanel } from './BoxNetworkPanel'

function network(inbound: NetworkMode, outbound: NetworkMode, allowNet: string[] = []): NetworkInfo {
  return { outbound: { mode: outbound, allow_net: allowNet }, inbound: { mode: inbound, allow_net: [] } }
}

describe('BoxNetworkPanel', () => {
  let container: HTMLDivElement
  let root: Root

  beforeAll(() => {
    ;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true
  })

  afterEach(() => {
    act(() => root.unmount())
    container.remove()
  })

  function render(info: NetworkInfo | undefined, onToggleInbound = vi.fn(), canManage = true) {
    container = document.createElement('div')
    document.body.appendChild(container)
    root = createRoot(container)
    act(() => {
      root.render(
        <BoxNetworkPanel
          network={info}
          canManage={canManage}
          onToggleInbound={onToggleInbound}
          onCreateTunnel={vi.fn()}
        />,
      )
    })
    return onToggleInbound
  }

  // Each row keeps its label before its value in reading order.
  function row(key: string): string | undefined {
    return [...container.querySelectorAll('div')]
      .map((element) => (element.textContent ?? '').toLowerCase())
      .find((text) => text.startsWith(key) && !text.includes('network'))
  }

  it('reports both directions, with the outbound allowlist size', () => {
    render(network(NetworkMode.DISABLED, NetworkMode.ENABLED, ['api.openai.com', '10.0.0.0/8']))

    expect(container.querySelector('summary')?.textContent).toBe('Allowed · 2 rules')
    expect([...container.querySelectorAll('details li')].map((item) => item.textContent)).toEqual([
      'api.openai.com',
      '10.0.0.0/8',
    ])
    expect(row('inbound')).toBe('inbounddisabled')
    expect(container.textContent).not.toContain('Disabled blocks all inbound tunnel access.')
  })

  it('reports enabled inbound and blocked egress', () => {
    render(network(NetworkMode.ENABLED, NetworkMode.DISABLED))

    expect(row('outbound')).toBe('outbounddisabled')
    expect(row('inbound')).toBe('inboundenabled')
  })

  it('shows saved denials even with no allow rules', () => {
    const info = network(NetworkMode.DISABLED, NetworkMode.ENABLED)
    info.outbound.deny_net = ['203.0.113.7:443', '[2001:db8::1]:53']
    render(info)

    expect(row('outbound')).not.toContain('unrestricted')
    const denied = container.querySelectorAll('[aria-label="Denied outbound destinations"] li')
    expect([...denied].map((item) => item.textContent)).toEqual(info.outbound.deny_net)
  })

  it('separates allowed and denied rules', () => {
    const info = network(NetworkMode.DISABLED, NetworkMode.ENABLED, ['example.org'])
    info.outbound.deny_net = ['example.org:443']
    render(info)
    expect(container.querySelector('[aria-label="Allowed outbound destinations"]')?.textContent).toBe('example.org')
    expect(container.querySelector('[aria-label="Denied outbound destinations"]')?.textContent).toBe('example.org:443')
  })

  it('shows saved denials as inactive while disabled', () => {
    const info = network(NetworkMode.DISABLED, NetworkMode.DISABLED)
    info.outbound.deny_net = ['example.org']
    render(info)
    expect(row('outbound')).toContain('disabled · saved rules')
    expect(container.querySelector('[aria-label="Denied outbound destinations"]')?.textContent).toBe('example.org')
  })

  it('distinguishes no user rules from unrestricted access', () => {
    render(network(NetworkMode.DISABLED, NetworkMode.ENABLED))
    expect(row('outbound')).toBe('outboundenabled · no user rules')
  })

  it('does not present saved rules as active when outbound is disabled', () => {
    render(network(NetworkMode.DISABLED, NetworkMode.DISABLED, ['10.0.0.0/8']))
    expect(row('outbound')).toBe('outbounddisabled')
    expect(container.textContent).not.toContain('10.0.0.0/8')
  })

  it('does not equate an unrecognized outbound mode with disabled', () => {
    render(network(NetworkMode.DISABLED, 'future-mode' as NetworkMode))
    expect(row('outbound')).toBe('outboundunknown')
  })

  it('turns inbound access off without asking', () => {
    const onToggleInbound = render(network(NetworkMode.ENABLED, NetworkMode.ENABLED))

    act(() => container.querySelector<HTMLButtonElement>('[aria-label="Inbound access"]')?.click())

    expect(onToggleInbound).toHaveBeenCalledWith(NetworkMode.DISABLED)
  })

  it('shows an unknown policy without a switch', () => {
    render(undefined)

    expect(row('inbound')).toBe('inboundunknown')
    expect(container.querySelector('[aria-label="Inbound access"]')).toBeNull()
  })

  // Opening the form does not publish a port or enable inbound.
  it.each([
    [NetworkMode.ENABLED, true, false],
    [NetworkMode.DISABLED, true, false],
    [NetworkMode.ENABLED, false, true],
  ])('with inbound %s and canManage %s, create tunnel disabled is %s', (inbound, canManage, disabled) => {
    render(network(inbound, NetworkMode.ENABLED), vi.fn(), canManage)

    const getUrl = [...container.querySelectorAll('button')].find((button) => button.textContent === 'Create tunnel')
    expect(getUrl?.disabled).toBe(disabled)
  })
})
