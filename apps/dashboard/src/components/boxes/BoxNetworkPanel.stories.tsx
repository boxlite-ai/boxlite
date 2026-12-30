/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import type { Meta, StoryObj } from '@storybook/react'
import { useState, type ReactNode } from 'react'
import { NetworkMode, type NetworkInfo } from '@boxlite-ai/api-client'
import { BoxNetworkPanel } from './BoxNetworkPanel'

/**
 * Reproduces the real detail-page column: 340px wide, monospace 13px, and the
 * neighbouring spec sections. Without this the section renders in a vacuum and
 * you cannot tell whether it belongs on the page.
 */
function SidebarContext({ children }: { children: ReactNode }) {
  return (
    <div className="w-[min(340px,calc(100vw-32px))] bg-background px-4 py-4 font-mono text-[13px] text-foreground">
      <div className="mb-[10px] mt-0 flex items-center gap-[9px]">
        <span className="text-label leading-none text-brand">▸</span>
        <span className="text-[11px] uppercase tracking-[2px]">general</span>
        <span className="flex-1" />
      </div>
      {[
        ['box id', 'aB3cD4eF5gH6'],
        ['image', 'boxlite/base'],
        ['region', 'US'],
      ].map(([label, value]) => (
        <div key={label} className="mb-[6px] flex items-baseline gap-2">
          <span className="whitespace-nowrap text-muted-foreground">{label}</span>
          <span className="flex-1" />
          <span className="min-w-0 max-w-[66%] truncate text-right">{value}</span>
        </div>
      ))}
      {children}
      <div className="mb-[10px] mt-[34px] flex items-center gap-[9px]">
        <span className="text-label leading-none text-brand">▸</span>
        <span className="text-[11px] uppercase tracking-[2px]">activity</span>
        <span className="flex-1" />
      </div>
      <div className="mb-[6px] flex items-baseline gap-2">
        <span className="whitespace-nowrap text-muted-foreground">created</span>
        <span className="flex-1" />
        <span className="text-right">2 hours ago</span>
      </div>
    </div>
  )
}

const meta: Meta<typeof BoxNetworkPanel> = {
  title: 'Boxes/BoxNetworkPanel',
  component: BoxNetworkPanel,
  parameters: { layout: 'centered' },
  decorators: [
    (Story) => (
      <SidebarContext>
        <Story />
      </SidebarContext>
    ),
  ],
}

export default meta
type Story = StoryObj<typeof BoxNetworkPanel>

const noop = () => {}

function network(
  inbound: NetworkMode,
  outbound: NetworkMode = NetworkMode.ENABLED,
  allowNet: string[] = [],
): NetworkInfo {
  return { outbound: { mode: outbound, allow_net: allowNet }, inbound: { mode: inbound, allow_net: [] } }
}

/** Disabled inbound rejects new tunnel access, regardless of credentials. */
export const InboundDisabled: Story = {
  name: '1 · Inbound disabled',
  args: {
    network: network(NetworkMode.DISABLED),
    canManage: true,
    onToggleInbound: noop,
    onCreateTunnel: noop,
  },
}

/** Enabled inbound applies each port’s public/private policy. */
export const InboundEnabled: Story = {
  name: '2 · Inbound enabled',
  args: {
    network: network(NetworkMode.ENABLED),
    canManage: true,
    onToggleInbound: noop,
    onCreateTunnel: noop,
  },
}

/** A saved allowlist without denials. */
export const OutboundAllowlist: Story = {
  name: '3 · Outbound allowlist',
  args: {
    network: network(NetworkMode.DISABLED, NetworkMode.ENABLED, ['api.openai.com', '10.0.0.0/8']),
    canManage: true,
    onToggleInbound: noop,
    onCreateTunnel: noop,
  },
}

export const OutboundDenials: Story = {
  args: {
    ...OutboundAllowlist.args,
    network: {
      outbound: {
        mode: NetworkMode.ENABLED,
        allow_net: [],
        deny_net: ['*.example.com:443', '[2001:db8:aaaa:bbbb:cccc:dddd:eeee:ffff]:8443'],
      },
      inbound: { mode: NetworkMode.DISABLED, allow_net: [] },
    },
  },
}

export const Saving: Story = {
  name: '4 · Saving',
  args: {
    network: network(NetworkMode.DISABLED),
    canManage: true,
    inboundPending: true,
    onToggleInbound: noop,
    onCreateTunnel: noop,
  },
}

/** Viewers see the state but get no control that changes exposure. */
export const ReadOnlyViewer: Story = {
  name: '5 · Viewer (read-only)',
  args: {
    network: network(NetworkMode.ENABLED),
    canManage: false,
    onToggleInbound: noop,
    onCreateTunnel: noop,
  },
}

/** Click through the confirmation dialog without a backend. */
export const Interactive: Story = {
  name: '6 · Interactive (click through)',
  render: () => {
    const [inbound, setInbound] = useState<NetworkMode>(NetworkMode.DISABLED)
    return <BoxNetworkPanel network={network(inbound)} canManage onToggleInbound={setInbound} onCreateTunnel={noop} />
  },
}
