// @vitest-environment jsdom
// Copyright 2027 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { act, type ReactNode } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { MemoryRouter } from 'react-router-dom'
import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import { type Box, BoxState, OrganizationRolePermissionsEnum } from '@boxlite-ai/api-client'
import { BoxInspector } from '@/components/BoxTable/BoxInspector'
import Agents from '@/pages/Agents'

const org = '3c72a078-02dd-4bb3-977c-0b05e4ae0a68'
const dev = 'https://dev.boxlite.ai'
const issuer = 'https://auth.dev.boxlite.ai/'
const access = vi.hoisted(() => ({ id: '', issuer: '', enabled: true, write: true }))
vi.mock('@/hooks/useConfig', () => ({
  useConfig: () => ({ agentsConsoleEnabled: access.enabled, oidc: { issuer: access.issuer } }),
}))
vi.mock('@/hooks/useSelectedOrganization', () => ({
  useSelectedOrganization: () => ({
    selectedOrganization: { id: access.id, name: 'Untrusted organization text' },
    authenticatedUserHasPermission: (permission: string) =>
      access.write && permission === OrganizationRolePermissionsEnum.WRITE_BOXES,
  }),
}))
vi.mock('@/hooks/useAgents', () => ({ useAgentList: () => ({ agents: [] }) }))
vi.mock('@/components/agents/AgentPrompt', () => ({ AgentPrompt: () => null }))

let root: Root
beforeEach(() => {
  globalThis.IS_REACT_ACT_ENVIRONMENT = true
  vi.stubGlobal('location', new URL(dev))
  Object.assign(access, { id: org, issuer, write: true, enabled: true })
  root = createRoot(document.body.appendChild(document.createElement('div')))
})
afterEach(() => {
  act(() => root.unmount())
  document.body.innerHTML = ''
  vi.unstubAllGlobals()
})

function render(node: ReactNode) {
  act(() => root.render(<MemoryRouter>{node}</MemoryRouter>))
}
function inspector(id: string, state = BoxState.STARTED, busy = false, locked = false) {
  render(
    <BoxInspector
      box={{ id, name: 'Untrusted Box text', state } as Box}
      index={0}
      total={1}
      busy={busy}
      isPageLocked={locked}
      terminalOpen={false}
      onToggleTerminal={vi.fn()}
      onMove={vi.fn()}
      onClose={vi.fn()}
      handleStart={vi.fn()}
      handleStop={vi.fn()}
      handleRecover={vi.fn()}
    />,
  )
}
const action = (label: string) => [...document.querySelectorAll('button')].find((b) => b.textContent === label)
function draftLink() {
  const link = document.querySelector<HTMLAnchorElement>('[role="dialog"] a')
  if (!link) throw Error('No Codex link')
  const url = new URL(link.href)
  expect(url.protocol + '//' + url.host + url.pathname).toBe('codex://threads/new')
  expect([...url.searchParams.keys()]).toEqual(['prompt'])
  return url.searchParams.get('prompt')
}
function openDraft() {
  act(() => action('Codex on Mac')?.click())
  const draft = draftLink()
  expect(draft).toContain(`boxlite --context dev --path-prefix ${access.id} exec ID -- COMMAND`)
  expect(draft).toContain(`boxlite --context dev --path-prefix ${access.id} api GET /boxes/ID`)
  expect(draft).toContain('https://api.dev.boxlite.ai')
  expect(draft).toContain(access.id)
  expect(draft).toContain('box_id matches exactly and status is running')
  expect(draft).not.toContain('Untrusted')
  return draft
}

it('opens a Mac Codex draft across running Boxes from Agents and copies the same instructions', async () => {
  const writeText = vi.fn().mockResolvedValue(undefined)
  vi.stubGlobal('navigator', { ...navigator, clipboard: { writeText } })
  render(<Agents />)
  expect(document.querySelector('a[href^="codex:"]')).toBeNull()
  const draft = openDraft()
  expect(draft).toContain(`boxlite --context dev --path-prefix ${org} list --quiet`)
  expect(draft).toContain('uname -sm')
  expect(writeText).not.toHaveBeenCalled()
  await act(async () => action('Copy draft')?.click())
  expect(writeText).toHaveBeenCalledWith(draft)
  expect(action('Copied')).toBeDefined()
  access.id = '0c9b2c2d-949d-44ac-892a-69741812f6cf'
  render(<Agents />)
  expect(document.querySelector('[role="dialog"]')).toBeNull()
  expect(openDraft()).not.toContain(org)
})

it('keeps Mac Codex scoped to the current Box and drops stale or inaccessible selections', () => {
  inspector('Ab1234567890')
  const draft = openDraft()
  expect(draft).toContain('Ab1234567890')
  expect(draft).not.toContain('list --quiet')
  inspector('Bc1234567890')
  expect(document.querySelector('[role="dialog"]')).toBeNull()
  expect(openDraft()).toContain('Bc1234567890')
  inspector('Bc1234567890', BoxState.STARTED, true)
  expect(document.querySelector('[role="dialog"]')).toBeNull()
  expect(action('Codex on Mac')).toBeUndefined()
  inspector('Bc1234567890', BoxState.STOPPED)
  expect(action('Codex on Mac')).toBeUndefined()
  for (const id of ['', 'x', 'Ab123456789!', 'Ab1234567890?prompt=other']) {
    inspector(id)
    expect(action('Codex on Mac')).toBeUndefined()
  }
})

it('pauses Mac Codex actions while the current Box refreshes without closing setup', () => {
  inspector('Ab1234567890')
  const draft = openDraft()
  const dialog = document.querySelector('[role="dialog"]')
  inspector('Ab1234567890', BoxState.STARTED, false, true)
  expect(document.querySelector('[role="dialog"]')).toBe(dialog)
  expect(action('Codex on Mac')?.disabled).toBe(true)
  expect(action('Copy draft')?.disabled).toBe(true)
  expect(dialog?.querySelector('a')).toBeNull()
  inspector('Ab1234567890')
  expect(draftLink()).toBe(draft)
  expect(action('Copy draft')?.disabled).toBe(false)
})

it('hides Mac Codex outside dev and without valid organization write access', () => {
  for (const origin of ['https://app.boxlite.ai', 'https://other.dev.boxlite.ai', 'http://dev.boxlite.ai']) {
    vi.stubGlobal('location', new URL(origin))
    render(<Agents />)
    expect(action('Codex on Mac')).toBeUndefined()
  }
  vi.stubGlobal('location', new URL(dev))
  for (const denied of [
    { issuer: 'https://auth.boxlite.ai/' },
    { enabled: false },
    { write: false },
    { id: org + '&' },
  ]) {
    Object.assign(access, { issuer, write: true, enabled: true, id: org }, denied)
    render(<Agents />)
    expect(action('Codex on Mac')).toBeUndefined()
  }
})
