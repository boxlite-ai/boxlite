/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ExecutionContext } from '@nestjs/common'
import { Reflector } from '@nestjs/core'
import { FailedAuthTrackerService } from '../../auth/failed-auth-tracker.service'
import { AllExceptionsFilter } from '../../filters/all-exceptions.filter'
import { FailedAuthRateLimitMiddleware } from '../middleware/failed-auth-rate-limit.middleware'
import { AnonymousRateLimitGuard } from './anonymous-rate-limit.guard'

it('[R165] uses the same error code when an IP reaches the failed-auth limit or is already blocked', async () => {
  const redis = {
    options: {},
    get: jest.fn().mockResolvedValueOnce(null).mockResolvedValue('1'),
    incr: jest.fn().mockResolvedValue(2),
    pttl: jest.fn().mockResolvedValue(30_000),
    set: jest.fn().mockResolvedValue('OK'),
  }
  const config = { get: () => ({ limit: 2, ttl: 30 }) }
  const request = { ip: '192.0.2.1', ips: [] }
  const header = jest.fn()
  const response = { setHeader: header }
  const next = jest.fn()
  const tracker = new FailedAuthTrackerService(redis as never, config as never)
  const middleware = new FailedAuthRateLimitMiddleware(redis as never, config as never)
  const expected = { status: 429, response: { code: 'resource_exhausted' } }

  await expect(tracker.incrementFailedAuth(request as never, response as never)).rejects.toMatchObject(expected)
  expect(header).toHaveBeenCalledWith('Retry-After', '30')
  header.mockClear()
  await expect(middleware.use(request as never, response as never, next)).rejects.toMatchObject(expected)
  expect(header).toHaveBeenCalledWith('Retry-After', '30')
  expect(header).toHaveBeenCalledWith('X-RateLimit-Remaining-failed-auth', '0')
  expect(next).not.toHaveBeenCalled()
})

it('[R182] refuses anonymous traffic when the Redis counter cannot be reached', async () => {
  const storage = {
    increment: jest.fn().mockRejectedValue(Object.assign(new Error('Redis unavailable'), { code: 'ECONNREFUSED' })),
  }
  const guard = new AnonymousRateLimitGuard([{ name: 'anonymous', ttl: 1000, limit: 2 }], storage, new Reflector())
  await guard.onModuleInit()
  const header = jest.fn()
  const json = jest.fn()
  const status = jest.fn().mockReturnValue({ json })
  const context = {
    getClass: () => AnonymousRateLimitGuard,
    getHandler: () => AnonymousRateLimitGuard.prototype.canActivate,
    switchToHttp: () => ({
      getRequest: () => ({ ip: '192.0.2.1', ips: [], headers: {}, path: '/api/health', url: '/api/health' }),
      getResponse: () => ({ header, status, setHeader: jest.fn() }),
    }),
  } as unknown as ExecutionContext

  const failure = await guard.canActivate(context).catch((error) => error)
  await new AllExceptionsFilter({ incrementFailedAuth: jest.fn() } as never).catch(failure, context)

  expect(status).toHaveBeenCalledWith(503)
  expect(json).toHaveBeenCalledWith(expect.objectContaining({ code: 'upstream_unavailable' }))
  expect(header).not.toHaveBeenCalled()
})
