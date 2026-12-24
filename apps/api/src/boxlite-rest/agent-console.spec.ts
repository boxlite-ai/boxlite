// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { BadRequestException, NotFoundException } from '@nestjs/common'
import type { OrganizationAuthContext } from '../common/interfaces/auth-context.interface'
import { AgentConsoleController, AgentIndex, requireConsole } from './agent-console'
import { EventEmitter } from 'node:events'
import { DataSource } from 'typeorm'
import type { Request, Response } from 'express'

describe('Agents console preview', () => {
  const old = process.env.AGENTS_CONSOLE_ENABLED
  afterEach(() => {
    if (old === undefined) delete process.env.AGENTS_CONSOLE_ENABLED
    else process.env.AGENTS_CONSOLE_ENABLED = old
  })
  it('requires an explicit true independently of stage', () => {
    delete process.env.AGENTS_CONSOLE_ENABLED
    expect(requireConsole).toThrow(NotFoundException)
    process.env.AGENTS_CONSOLE_ENABLED = 'false'
    expect(requireConsole).toThrow(NotFoundException)
    process.env.AGENTS_CONSOLE_ENABLED = 'true'
    expect(requireConsole).not.toThrow()
  })
  it('records a confirmed session under the authenticated organization and resolved Box', () => {
    process.env.AGENTS_CONSOLE_ENABLED = 'true'
    const query = jest.fn().mockResolvedValue([])
    const index = new AgentIndex({ query } as unknown as DataSource)
    const request = {
      method: 'POST',
      user: { organizationId: 'org', userId: 'u' },
      params: {},
      route: { path: ':boxId/agents' },
    } as unknown as Request
    const response = Object.assign(new EventEmitter(), { statusCode: 201, getHeader: () => 'agents/ses_example' })
    index.observe(request, response as unknown as Response, 'b')
    expect(query).not.toHaveBeenCalled()
    response.emit('finish')
    expect(query).toHaveBeenCalledWith(expect.stringContaining('INSERT'), ['org', 'b', 'ses_example', 'opencode', 'u'])
  })
  it('does not rename an unknown session', async () => {
    process.env.AGENTS_CONSOLE_ENABLED = 'true'
    const query = jest.fn().mockResolvedValue([])
    const controller = new AgentIndex({ query } as unknown as DataSource)
    await expect(controller.rename('org', 'box', 'ses_1', 'Title', jest.fn())).rejects.toThrow(NotFoundException)
    expect(query).toHaveBeenCalledWith(expect.stringContaining('org_id=$1'), ['org', 'box', 'ses_1'])
  })

  it('does not persist a title when OpenCode refuses the change', async () => {
    const query = jest.fn().mockResolvedValue([{ provider: 'opencode' }])
    const index = new AgentIndex({ query } as unknown as DataSource)
    const sync = jest.fn().mockRejectedValue(Error())
    await expect(index.rename('org', 'box', 'ses_1', ' new ', sync)).rejects.toThrow('OpenCode')
    expect(sync).toHaveBeenCalledWith('new')
    expect(query).toHaveBeenCalledTimes(1)
  })
  it.each(['opencode', 'codex'])('renames %s after confirming native changes when supported', async (provider) => {
    const query = jest
      .fn()
      .mockResolvedValueOnce([{ provider }])
      .mockResolvedValueOnce([{ title: 'new' }])
    const index = new AgentIndex({ query } as unknown as DataSource)
    const sync = jest.fn()
    await expect(index.rename('org', 'box', 'a', ' new ', sync)).resolves.toEqual({ title: 'new' })
    expect(sync).toHaveBeenCalledTimes(provider === 'opencode' ? 1 : 0)
    expect(query).toHaveBeenLastCalledWith(expect.stringContaining('UPDATE'), ['org', 'box', 'a', 'new'])
  })
})

describe('Agent index lifecycle', () => {
  const previous = process.env.AGENTS_CONSOLE_ENABLED
  beforeEach(() => {
    process.env.AGENTS_CONSOLE_ENABLED = 'true'
  })
  afterEach(() => {
    if (previous === undefined) delete process.env.AGENTS_CONSOLE_ENABLED
    else process.env.AGENTS_CONSOLE_ENABLED = previous
  })

  function finish(route: string, statusCode: number, location?: string) {
    const query = jest.fn().mockResolvedValue([])
    const index = new AgentIndex({ query } as unknown as DataSource)
    const response = Object.assign(new EventEmitter(), { statusCode, getHeader: () => location })
    index.observe(
      {
        method: 'POST',
        route: { path: route },
        params: { agentId: 'ses_a' },
        user: { organizationId: 'org', userId: 'author' },
      } as unknown as Request,
      response as unknown as Response,
      'box',
    )
    response.emit('finish')
    return query
  }

  it.each([
    ['/agents', 201, '/agents/codex_abc', 'INSERT', ['org', 'box', 'codex_abc', 'codex', 'author']],
    ['/agents/:agentId/turns', 201, '/turns/msg_2', 'UPDATE', ['org', 'box', 'ses_a', 'msg_2']],
    ['/agents/:agentId/close', 204, undefined, 'DELETE', ['org', 'box', 'ses_a']],
  ] as const)('indexes a successful %s once', (route, code, location, operation, params) => {
    const query = finish(route, code, location)
    expect(query).toHaveBeenCalledTimes(1)
    expect(query).toHaveBeenCalledWith(expect.stringContaining(operation), params)
  })

  it('ignores failed closes, unconfirmed turns and disabled writes', () => {
    expect(finish('/close', 409)).not.toHaveBeenCalled()
    expect(finish('/turns', 201)).not.toHaveBeenCalled()
    expect(finish('/turns', 200, '/turns/msg_a')).not.toHaveBeenCalled()
    expect(finish('/agents', 201, '/agents/invalid?token=1')).not.toHaveBeenCalled()
    process.env.AGENTS_CONSOLE_ENABLED = 'false'
    expect(finish('/close', 204)).not.toHaveBeenCalled()
  })

  it('keeps both list scopes bound to the authenticated organization', async () => {
    const query = jest.fn().mockResolvedValue([{ agent_id: 'ses_a' }])
    const controller = new AgentConsoleController(new AgentIndex({ query } as unknown as DataSource))
    const auth = { organizationId: 'org' } as OrganizationAuthContext
    await expect(controller.list(auth)).resolves.toEqual({ items: [{ agent_id: 'ses_a' }] })
    await controller.list(auth, 'box')
    expect(query.mock.calls.map(([, params]) => params)).toEqual([
      ['org', null],
      ['org', 'box'],
    ])
    process.env.AGENTS_CONSOLE_ENABLED = 'false'
    expect(() => controller.list(auth)).toThrow(NotFoundException)
    expect(query).toHaveBeenCalledTimes(2)
  })

  it('rejects invalid titles before sync and handles a concurrent close after sync', async () => {
    const query = jest
      .fn()
      .mockResolvedValueOnce([{ provider: 'opencode' }])
      .mockResolvedValueOnce([])
    const index = new AgentIndex({ query } as unknown as DataSource)
    const sync = jest.fn()
    for (const title of [null, '  ', 'x'.repeat(121)]) {
      await expect(index.rename('org', 'b', 'a', title, sync)).rejects.toThrow(BadRequestException)
    }
    expect(query).not.toHaveBeenCalled()
    expect(sync).not.toHaveBeenCalled()
    await expect(index.rename('org', 'b', 'a', 'x'.repeat(120), sync)).rejects.toThrow(NotFoundException)
    expect(sync).toHaveBeenCalledTimes(1)
  })
})
