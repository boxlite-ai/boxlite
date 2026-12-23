// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { NotFoundException } from '@nestjs/common'
import { AgentIndex, requireConsole } from './agent-console'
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
