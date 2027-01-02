/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */
import { GUARDS_METADATA } from '@nestjs/common/constants'
import { Test } from '@nestjs/testing'
import { randomUUID } from 'node:crypto'
import { ApiKeyStrategy } from '../../auth/api-key.strategy'
import { BoxStartAction } from '../managers/box-actions/box-start.action'
import { ProxyWorkStore } from '../outbound-proxy/proxy-work.store'
import { PROXY_CAPABILITY } from '../utils/proxy-runner'
import { RunnerAuthGuard } from '../../auth/runner-auth.guard'
import { JobService } from '../services/job.service'
import { JobController } from './job.controller'
import { ProxyWorkController } from './proxy-work.controller'

it('uses the runner-only credential path for proxy polls and receipts', () => {
  expect(Reflect.getMetadata(GUARDS_METADATA, ProxyWorkController)).toEqual([RunnerAuthGuard])
})

it('restricts HTTP work exchanges to the authenticated Runner and its tickets', async () => {
  const token = randomUUID()
  const runnerId = randomUUID()
  const validateRunner = async (key: string) => (key === token ? { role: 'runner', runnerId } : null)
  const work = { poll: jest.fn().mockResolvedValue(null), authorize: jest.fn() }
  const moduleRef = await Test.createTestingModule({
    controllers: [ProxyWorkController, JobController],
    providers: [
      { provide: ApiKeyStrategy, useValue: { validateRunner } },
      { provide: ProxyWorkStore, useValue: work },
      { provide: JobService, useValue: { pollJobs: async () => [{ id: 'ordinary' }] } },
      { provide: BoxStartAction, useValue: {} },
    ],
  }).compile()
  const app = moduleRef.createNestApplication()
  try {
    await app.listen(0, '127.0.0.1')
    const base = await app.getUrl()
    const url = base + '/runners/proxy-work'
    const post = (key: string, body: object) =>
      fetch(url, {
        method: 'POST',
        headers: { Authorization: 'Bearer ' + key, 'Content-Type': 'application/json' },
        body: JSON.stringify(body),
      })
    const poll = { action: 'poll', capability: PROXY_CAPABILITY }
    expect((await post(randomUUID(), poll)).status).toBe(401)
    expect((await post(token, { action: 'poll' })).status).toBe(403)
    expect(work.poll).not.toHaveBeenCalled()
    const ticket = { runnerId: randomUUID(), organizationId: randomUUID(), boxId: randomUUID(), attempt: randomUUID() }
    expect((await post(token, { ...poll, action: 'authorize', ticket })).status).toBe(403)
    expect(work.authorize).not.toHaveBeenCalled()
    const reply = await post(token, poll)
    expect(reply.status).toBe(200)
    expect(reply.headers.get('cache-control')).toBe('no-store')
    expect(await reply.json()).toEqual({ ticket: null })
    expect(work.poll).toHaveBeenCalledWith(runnerId, token)

    const get = (key: string, capability = '') =>
      fetch(base + '/jobs/poll?capabilities=' + capability, {
        headers: { Authorization: 'Bearer ' + key },
      })
    work.poll.mockClear()
    expect((await get(randomUUID(), PROXY_CAPABILITY)).status).toBe(401)
    expect(await (await get(token)).json()).toEqual({ jobs: [{ id: 'ordinary' }] })
    expect(work.poll).not.toHaveBeenCalled()
    const assigned = { ...ticket, runnerId }
    work.poll.mockResolvedValueOnce(assigned)
    const batch = await get(token, PROXY_CAPABILITY)
    expect(batch.headers.get('cache-control')).toBe('no-store')
    expect(await batch.json()).toEqual({ jobs: [{ id: 'ordinary' }], proxyTicket: assigned })
    expect(work.poll).toHaveBeenCalledWith(runnerId, token)
    expect(work.authorize).not.toHaveBeenCalled()
  } finally {
    await app.close()
  }
})
