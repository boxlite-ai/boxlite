// @vitest-environment jsdom
/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import type { AuditLog } from '@boxlite-ai/api-client'
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { TooltipProvider } from '@/components/ui/tooltip'
import { AuditLogDetailsSheet } from './AuditLogDetailsSheet'

describe('AuditLogDetailsSheet rendering', () => {
  let host: HTMLDivElement
  let root: Root

  function renderSheet(log: AuditLog) {
    act(() => {
      root.render(
        <TooltipProvider>
          <AuditLogDetailsSheet log={log} onOpenChange={vi.fn()} />
        </TooltipProvider>,
      )
    })
  }

  beforeEach(() => {
    globalThis.IS_REACT_ACT_ENVIRONMENT = true
    host = document.createElement('div')
    document.body.append(host)
    root = createRoot(host)
  })

  afterEach(() => {
    act(() => root.unmount())
    host.remove()
    document.body.innerHTML = ''
  })

  const baseLog: AuditLog = {
    id: 'evt-1',
    actorId: 'user-1',
    actorEmail: 'alice@example.com',
    action: 'create',
    targetType: 'api_key',
    targetId: 'deploy',
    statusCode: 201,
    createdAt: '2026-12-01T00:00:00.000Z',
  }

  it('shows None when API key creation explicitly passes an empty permissions list', () => {
    renderSheet({
      ...baseLog,
      metadata: { body: { name: 'deploy', permissions: [] } },
    })

    expect(document.body.textContent).toContain('Permissions')
    expect(document.body.textContent).toContain('None')
    expect(document.body.textContent).not.toContain('Default')
  })

  it('shows Default when API key creation omits permissions in request metadata', () => {
    renderSheet({
      ...baseLog,
      metadata: { body: { name: 'deploy' } },
    })

    expect(document.body.textContent).toContain('Permissions')
    expect(document.body.textContent).toContain('Default')
  })

  it('omits Details when API key creation has no request metadata', () => {
    renderSheet({
      ...baseLog,
      metadata: undefined,
    })

    expect(document.body.textContent).not.toContain('Details')
    expect(document.body.textContent).not.toContain('Default')
  })

  it('shows None when member access update clears assignedRoleIds', () => {
    renderSheet({
      ...baseLog,
      action: 'update_access',
      targetType: 'organization_user',
      targetId: 'user-2',
      metadata: { body: { role: 'member', assignedRoleIds: [] } },
    })

    expect(document.body.textContent).toContain('Assigned roles')
    expect(document.body.textContent).toContain('None')
  })

  it('labels API key targets as API key name instead of Target ID', () => {
    renderSheet(baseLog)

    expect(document.body.textContent).toContain('API key name')
    expect(document.body.textContent).not.toContain('Target ID')
    expect(document.querySelector('button[aria-label="Copy API key name"]')).not.toBeNull()
    expect(document.querySelector('button[aria-label="Copy target ID"]')).toBeNull()
  })

  it('keeps Target ID label for non-API-key targets such as Box', () => {
    renderSheet({
      ...baseLog,
      targetType: 'box',
      targetId: 'box-123',
    })

    expect(document.body.textContent).toContain('Target ID')
    expect(document.querySelector('button[aria-label="Copy target ID"]')).not.toBeNull()
  })
})
