/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

jest.mock('../box/services/runner.service', () => ({
  RunnerService: class RunnerService {},
}))
jest.mock('../region/services/region.service', () => ({
  RegionService: class RegionService {},
}))
jest.mock('../common/utils/cache-metrics.util', () => ({
  recordApiModuleCacheAccess: jest.fn(),
}))

import { ArgumentsHost, NotFoundException } from '@nestjs/common'
import { QueryFailedError } from 'typeorm'
import { AllExceptionsFilter } from '../filters/all-exceptions.filter'
import { ApiKeyStrategy } from './api-key.strategy'
import { CombinedAuthGuard } from './combined-auth.guard'
import { recordApiModuleCacheAccess } from '../common/utils/cache-metrics.util'
import { generateApiKeyHash } from '../common/utils/api-key'

const jwtToken = 'eyJhbGciOiJSUzI1NiJ9.eyJhdWQiOiJib3hsaXRlIn0.signature'

function createStrategy() {
  const redis = {
    get: jest.fn().mockResolvedValue(null),
    setex: jest.fn(),
  }
  const apiKeyService = {
    getApiKeyByValue: jest.fn().mockRejectedValue(new NotFoundException('API key not found')),
    updateLastUsedAt: jest.fn(),
  }
  const userService = {
    findOne: jest.fn(),
  }
  const configService = {
    get: jest.fn().mockReturnValue(undefined),
    getOrThrow: jest.fn(() => {
      throw new Error('missing config')
    }),
  }
  const runnerService = {
    findByApiKey: jest.fn().mockResolvedValue(null),
  }
  const regionService = {
    findOneByProxyApiKey: jest.fn().mockResolvedValue(null),
  }

  return {
    strategy: new ApiKeyStrategy(
      redis as any,
      apiKeyService as any,
      userService as any,
      configService as any,
      runnerService as any,
      regionService as any,
    ),
    mocks: { redis, apiKeyService, userService, configService, runnerService, regionService },
  }
}

describe('ApiKeyStrategy', () => {
  beforeEach(() => {
    jest.mocked(recordApiModuleCacheAccess).mockClear()
  })

  it('translates historical cached grants without separating the revocation cache', async () => {
    const { strategy, mocks } = createStrategy()
    const key = `api-key:validation:${generateApiKeyHash('cached-key')}`
    const cache = new Map([
      [
        key,
        JSON.stringify({
          userId: 'owner',
          organizationId: 'org-1',
          name: 'key',
          permissions: ['read:tenant', 'write:tenant', 'write:boxes', 'read:runners', 'write:regions'],
        }),
      ],
    ])
    mocks.redis.get.mockImplementation(async (name: string) => cache.get(name) ?? null)
    mocks.userService.findOne.mockResolvedValue({ id: 'owner', email: 'owner@example.com', role: 'user' })
    const principal = await strategy.validate('cached-key')
    expect(principal).toMatchObject({ apiKey: { permissions: ['read:members', 'write:members', 'write:boxes'] } })
    expect(mocks.apiKeyService.getApiKeyByValue).not.toHaveBeenCalled()

    // The unchanged invalidation key is also used by old API and identity-link instances.
    cache.delete(key)
    await expect(strategy.validate('cached-key')).resolves.toBeNull()
    expect(mocks.apiKeyService.getApiKeyByValue).toHaveBeenCalledWith('cached-key')
  })

  it('caches runner authentication before the user API-key lookup', async () => {
    const { strategy, mocks } = createStrategy()
    mocks.runnerService.findByApiKey.mockResolvedValue({ id: 'runner-1', apiKey: 'runner-token' })

    const first = await strategy.validate('runner-token')
    const second = await strategy.validate('runner-token')

    expect(first).toMatchObject({ role: 'runner', runnerId: 'runner-1' })
    expect(second).toEqual(first)
    expect(mocks.apiKeyService.getApiKeyByValue).toHaveBeenCalledTimes(1)
    expect(mocks.runnerService.findByApiKey).toHaveBeenCalledTimes(1)
    expect(mocks.regionService.findOneByProxyApiKey).not.toHaveBeenCalled()
  })

  it('refreshes runner authentication after the 60-second TTL', async () => {
    const now = jest.spyOn(Date, 'now').mockReturnValue(1_000)
    const { strategy, mocks } = createStrategy()
    mocks.runnerService.findByApiKey.mockResolvedValue({ id: 'runner-1', apiKey: 'runner-token' })
    try {
      await strategy.validate('runner-token')
      now.mockReturnValue(61_000)
      await strategy.validate('runner-token')

      expect(mocks.apiKeyService.getApiKeyByValue).toHaveBeenCalledTimes(2)
      expect(mocks.runnerService.findByApiKey).toHaveBeenCalledTimes(2)
    } finally {
      now.mockRestore()
    }
  })

  it('does not cache an invalid runner token', async () => {
    const { strategy, mocks } = createStrategy()

    await expect(strategy.validate('invalid-runner')).resolves.toBeNull()
    await expect(strategy.validate('invalid-runner')).resolves.toBeNull()

    expect(mocks.apiKeyService.getApiKeyByValue).toHaveBeenCalledTimes(2)
    expect(mocks.runnerService.findByApiKey).toHaveBeenCalledTimes(2)
    expect(mocks.regionService.findOneByProxyApiKey).toHaveBeenCalledTimes(2)
  })

  it('does not share runner authentication between strategy instances', async () => {
    const first = createStrategy()
    const second = createStrategy()
    first.mocks.runnerService.findByApiKey.mockResolvedValue({ id: 'runner-1', apiKey: 'runner-token' })
    second.mocks.runnerService.findByApiKey.mockResolvedValue({ id: 'runner-1', apiKey: 'runner-token' })

    await first.strategy.validate('runner-token')
    await second.strategy.validate('runner-token')

    expect(first.mocks.runnerService.findByApiKey).toHaveBeenCalledTimes(1)
    expect(second.mocks.runnerService.findByApiKey).toHaveBeenCalledTimes(1)
  })

  it('bypasses the runner authentication cache when its independent switch is off', async () => {
    const { strategy, mocks } = createStrategy()
    mocks.configService.get.mockImplementation((key: string) => (key === 'runnerAuthCache.enabled' ? false : undefined))
    mocks.runnerService.findByApiKey.mockResolvedValue({ id: 'runner-1', apiKey: 'runner-token' })

    await strategy.validate('runner-token')
    await strategy.validate('runner-token')

    expect(mocks.apiKeyService.getApiKeyByValue).toHaveBeenCalledTimes(2)
    expect(mocks.runnerService.findByApiKey).toHaveBeenCalledTimes(2)
  })

  it('falls through to the other strategies when the key user no longer exists', async () => {
    const { strategy, mocks } = createStrategy()
    mocks.apiKeyService.getApiKeyByValue.mockResolvedValue({
      userId: 'ghost',
      organizationId: 'org-1',
      name: 'key',
      permissions: [],
    })
    mocks.userService.findOne.mockResolvedValue(null)

    await expect(strategy.validate('orphaned-key')).resolves.toBeNull()
    expect(mocks.runnerService.findByApiKey).toHaveBeenCalledTimes(1)
    expect(mocks.regionService.findOneByProxyApiKey).toHaveBeenCalledTimes(1)
  })

  it.each([
    ['the key lookup', 'database_error'],
    ['the cached-key user lookup', 'database_error'],
    ['the last-used Redis lock', 'upstream_unavailable'],
  ])('[R159] reports an outage at %s without counting failed authentication', async (step, code) => {
    const { strategy, mocks } = createStrategy()
    const dbFailure = new QueryFailedError(
      'SELECT',
      [],
      Object.assign(new Error('Postgres unavailable'), { code: '57P01' }),
    )
    const redisFailure = Object.assign(new Error('Redis unavailable'), { name: 'MaxRetriesPerRequestError' })
    mocks.apiKeyService.getApiKeyByValue.mockResolvedValue({ organizationId: 'org-1', userId: 'owner', name: 'key' })
    if (step === 'the key lookup') mocks.apiKeyService.getApiKeyByValue.mockRejectedValue(dbFailure)
    else if (step === 'the cached-key user lookup') {
      mocks.redis.get.mockResolvedValueOnce(JSON.stringify({ organizationId: 'org-1', userId: 'owner', name: 'key' }))
      mocks.userService.findOne.mockRejectedValue(dbFailure)
    } else mocks.apiKeyService.updateLastUsedAt.mockRejectedValue(redisFailure)

    const result = await strategy.validate('valid-key').then(
      (user) => ({ error: null, user }),
      (error) => ({ error, user: null }),
    )
    const incrementFailedAuth = jest.fn()
    const json = jest.fn()
    const status = jest.fn().mockReturnValue({ json })
    const setHeader = jest.fn()
    const host = {
      switchToHttp: () => ({
        getRequest: () => ({ path: '/api/v1/boxes', url: '/api/v1/boxes' }),
        getResponse: () => ({ status, setHeader }),
      }),
    } as ArgumentsHost

    try {
      new CombinedAuthGuard().handleRequest(result.error, result.user)
    } catch (error) {
      await new AllExceptionsFilter({ incrementFailedAuth } as never).catch(error, host)
    }

    expect(status).toHaveBeenCalledWith(503)
    expect(json).toHaveBeenCalledWith(expect.objectContaining({ code }))
    expect(setHeader).toHaveBeenCalledWith('Retry-After', expect.stringMatching(/^[1-9]\d*$/))
    expect(incrementFailedAuth).not.toHaveBeenCalled()
  })

  it('rejects a cached key that expired since it was cached', async () => {
    const { strategy, mocks } = createStrategy()
    const key = `api-key:validation:${generateApiKeyHash('stale-key')}`
    mocks.redis.get.mockImplementation(async (name: string) =>
      name === key
        ? JSON.stringify({
            userId: 'owner',
            organizationId: 'org-1',
            name: 'key',
            permissions: [],
            expiresAt: new Date(Date.now() - 1_000).toISOString(),
          })
        : null,
    )

    await expect(strategy.findApiKey('stale-key')).rejects.toThrow('expired')
    expect(mocks.apiKeyService.getApiKeyByValue).not.toHaveBeenCalled()
  })

  it('delegates JWT-shaped bearer tokens to the JWT strategy before reading API-key config', async () => {
    const { strategy, mocks } = createStrategy()

    await expect(strategy.validate(jwtToken)).resolves.toBeNull()

    expect(mocks.configService.getOrThrow).not.toHaveBeenCalled()
    expect(mocks.apiKeyService.getApiKeyByValue).not.toHaveBeenCalled()
  })

  it('does not treat the Passport done callback as runner-only mode', async () => {
    const { strategy, mocks } = createStrategy()
    mocks.apiKeyService.getApiKeyByValue.mockResolvedValue({
      userId: 'owner',
      organizationId: 'org-1',
      name: 'key',
      keyHash: 'hash',
      permissions: ['write:boxes'],
      expiresAt: null,
    })
    mocks.userService.findOne.mockResolvedValue({ id: 'owner', email: 'owner@example.com', role: 'user' })

    // passport-http-bearer invokes the verify callback as _verify(token, done), and
    // @nestjs/passport forwards every argument to validate(). A user key must still
    // authenticate through that real seam, not only through direct validate(token) calls.
    const principal = await new Promise((resolve, reject) => {
      ;(strategy as any)._verify('user-key', (error: unknown, user: unknown) => (error ? reject(error) : resolve(user)))
    })

    expect(principal).toMatchObject({ userId: 'owner' })
    expect(() => new CombinedAuthGuard().handleRequest(null, principal)).not.toThrow()
    expect(mocks.apiKeyService.getApiKeyByValue).toHaveBeenCalledWith('user-key')
    expect(mocks.runnerService.findByApiKey).not.toHaveBeenCalled()
  })

  it('authenticates runner-only requests without querying user API keys', async () => {
    const { strategy, mocks } = createStrategy()
    mocks.runnerService.findByApiKey.mockResolvedValue({ id: 'runner-1', apiKey: 'runner-token' })

    const context = await strategy.validateRunner('runner-token')

    expect(context).toMatchObject({ role: 'runner', runnerId: 'runner-1' })
    expect(mocks.apiKeyService.getApiKeyByValue).not.toHaveBeenCalled()
    expect(mocks.runnerService.findByApiKey).toHaveBeenCalledTimes(1)
    expect(jest.mocked(recordApiModuleCacheAccess)).toHaveBeenCalledWith('runner_auth', 'miss')
    expect(jest.mocked(recordApiModuleCacheAccess)).not.toHaveBeenCalledWith('runner_auth', 'hit')
  })

  it('does not hand internal service keys out of the runner-only path', async () => {
    const { strategy, mocks } = createStrategy()
    mocks.configService.get.mockImplementation((key: string) =>
      key === 'billing.apiKey' ? 'billing-secret' : undefined,
    )

    await expect(strategy.validateRunner('billing-secret')).resolves.toBeNull()

    // The only configuration the runner-only path may consult is its own cache switch.
    expect(mocks.configService.get.mock.calls.map(([key]) => key)).toEqual(['runnerAuthCache.enabled'])
    expect(mocks.apiKeyService.getApiKeyByValue).not.toHaveBeenCalled()
  })

  it('never records runner_auth cache metrics for ordinary user keys', async () => {
    const { strategy, mocks } = createStrategy()
    mocks.apiKeyService.getApiKeyByValue.mockResolvedValue({
      organizationId: 'org-1',
      userId: 'owner',
      name: 'user-key',
      permissions: ['write:boxes'],
      expiresAt: undefined,
    })
    mocks.userService.findOne.mockResolvedValue({ id: 'owner', email: 'owner@example.com', role: 'user' })

    await strategy.validate('user-key')

    expect(jest.mocked(recordApiModuleCacheAccess)).not.toHaveBeenCalled()
  })

  it('serves repeat runner tokens from the in-memory runner cache', async () => {
    const { strategy, mocks } = createStrategy()
    mocks.runnerService.findByApiKey.mockResolvedValue({ id: 'runner-1', apiKey: 'runner-token' })

    await strategy.validateRunner('runner-token')
    await strategy.validateRunner('runner-token')

    expect(mocks.runnerService.findByApiKey).toHaveBeenCalledTimes(1)
    expect(jest.mocked(recordApiModuleCacheAccess).mock.calls).toEqual([
      ['runner_auth', 'miss'],
      ['runner_auth', 'hit'],
    ])
  })

  it('propagates a failed runner credential lookup', async () => {
    const { strategy, mocks } = createStrategy()
    mocks.runnerService.findByApiKey.mockRejectedValue(new Error('runner store down'))

    await expect(strategy.validateRunner('runner-token')).rejects.toThrow('runner store down')

    expect(jest.mocked(recordApiModuleCacheAccess).mock.calls).toEqual([['runner_auth', 'miss']])
  })

  it('treats missing internal API-key config as optional for ordinary API-key lookup', async () => {
    const { strategy, mocks } = createStrategy()

    await expect(strategy.validate('unknown-api-key')).resolves.toBeNull()

    expect(mocks.configService.get).toHaveBeenCalledWith('proxy.apiKey')
    expect(mocks.configService.getOrThrow).not.toHaveBeenCalled()
    expect(mocks.apiKeyService.getApiKeyByValue).toHaveBeenCalledWith('unknown-api-key')
  })

  it('authenticates a token matching the configured billing API key as the billing role', async () => {
    const { strategy, mocks } = createStrategy()
    mocks.configService.get.mockImplementation((key: string) =>
      key === 'billing.apiKey' ? 'billing-secret' : undefined,
    )

    await expect(strategy.validate('billing-secret')).resolves.toEqual({ role: 'billing' })

    expect(mocks.apiKeyService.getApiKeyByValue).not.toHaveBeenCalled()
  })

  it('falls through to ordinary API-key lookup when the token does not match the billing key', async () => {
    const { strategy, mocks } = createStrategy()
    mocks.configService.get.mockImplementation((key: string) =>
      key === 'billing.apiKey' ? 'billing-secret' : undefined,
    )

    await expect(strategy.validate('not-the-billing-secret')).resolves.toBeNull()

    expect(mocks.apiKeyService.getApiKeyByValue).toHaveBeenCalledWith('not-the-billing-secret')
  })
})
