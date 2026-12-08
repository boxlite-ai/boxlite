/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { RunnerAuthGuard } from './runner-auth.guard'

describe('RunnerAuthGuard runner-only authentication', () => {
  function context(authorization = 'Bearer runner-token') {
    const request = { headers: { authorization }, user: undefined }
    return {
      request,
      execution: { switchToHttp: () => ({ getRequest: () => request }) } as any,
    }
  }

  it('authenticates a missing request context through the runner-only strategy path', async () => {
    const runner = { role: 'runner', runnerId: 'runner-1' }
    const strategy = { validateRunner: jest.fn().mockResolvedValue(runner) }
    const moduleRef = { get: jest.fn().mockReturnValue(strategy) }
    const { request, execution } = context()

    await expect(new (RunnerAuthGuard as any)(moduleRef).canActivate(execution)).resolves.toBe(true)

    expect(strategy.validateRunner).toHaveBeenCalledWith('runner-token')
    expect(request.user).toBe(runner)
  })

  it('rejects a token the runner strategy cannot validate', async () => {
    const strategy = { validateRunner: jest.fn().mockResolvedValue(null) }
    const moduleRef = { get: jest.fn().mockReturnValue(strategy) }
    const { execution } = context()

    await expect(new (RunnerAuthGuard as any)(moduleRef).canActivate(execution)).rejects.toMatchObject({
      status: 401,
    })
  })
})
