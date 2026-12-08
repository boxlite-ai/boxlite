/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { RunnerAuthGuard } from './runner-auth.guard'

describe('RunnerAuthGuard runner-only authentication', () => {
  function context(authorization: unknown = 'Bearer runner-token') {
    const request = { headers: { authorization }, user: undefined }
    return {
      request,
      execution: { switchToHttp: () => ({ getRequest: () => request }) } as any,
    }
  }

  function guardWith(strategy: { validateRunner: jest.Mock }) {
    const moduleRef = { get: jest.fn().mockReturnValue(strategy) }
    return new (RunnerAuthGuard as any)(moduleRef)
  }

  it('authenticates a missing request context through the runner-only strategy path', async () => {
    const runner = { role: 'runner', runnerId: 'runner-1' }
    const strategy = { validateRunner: jest.fn().mockResolvedValue(runner) }
    const { request, execution } = context()

    await expect(guardWith(strategy).canActivate(execution)).resolves.toBe(true)

    expect(strategy.validateRunner).toHaveBeenCalledWith('runner-token')
    expect(request.user).toBe(runner)
  })

  it('rejects a token the runner strategy cannot validate', async () => {
    const strategy = { validateRunner: jest.fn().mockResolvedValue(null) }
    const { execution } = context()

    await expect(guardWith(strategy).canActivate(execution)).rejects.toMatchObject({
      status: 401,
    })
  })

  it.each([
    ['an empty token', 'Bearer '],
    ['a whitespace-only token', 'Bearer    '],
    ['a token containing whitespace', 'Bearer runner token'],
    ['a missing bearer prefix', 'runner-token'],
  ])('rejects %s without any credential lookup', async (_label, authorization) => {
    const strategy = { validateRunner: jest.fn() }
    const { execution } = context(authorization)

    await expect(guardWith(strategy).canActivate(execution)).rejects.toMatchObject({
      status: 401,
    })

    expect(strategy.validateRunner).not.toHaveBeenCalled()
  })

  it('rejects a non-string authorization header without any credential lookup', async () => {
    const strategy = { validateRunner: jest.fn() }
    const { execution } = context(['Bearer runner-token'] as unknown as string)

    await expect(guardWith(strategy).canActivate(execution)).rejects.toMatchObject({
      status: 401,
    })

    expect(strategy.validateRunner).not.toHaveBeenCalled()
  })
})
