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
import {
  apiKeyUserChangedCacheKey,
  generateApiKeyHash,
  SET_API_KEY_USER_IF_NOT_USER_CHANGED,
} from '../common/utils/api-key'

const jwtToken = 'eyJhbGciOiJSUzI1NiJ9.eyJhdWQiOiJib3hsaXRlIn0.signature'

function createStrategy() {
  const redis = {
    get: jest.fn().mockResolvedValue(null),
    setex: jest.fn(),
    eval: jest.fn().mockResolvedValue(1),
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

  it('serves a bare historical grant under the v2 key and ignores entries left by the pre-v2 name', async () => {
    const { strategy, mocks } = createStrategy()
    const keyHash = generateApiKeyHash('cached-key')
    // Entries written before the wrapped format keep the bare key shape, and
    // reads consult the v2 name only: the pre-v2 key name is written for the
    // previous release's replicas and never read here.
    const cache = new Map([
      [
        `api-key:validation:v2:${keyHash}`,
        JSON.stringify({
          userId: 'owner',
          organizationId: 'org-1',
          name: 'key',
          permissions: ['read:tenant', 'write:tenant', 'write:boxes', 'read:runners', 'write:regions'],
        }),
      ],
      [`api-key:validation:${keyHash}`, JSON.stringify({ userId: 'owner', organizationId: 'org-1', name: 'key' })],
    ])
    mocks.redis.get.mockImplementation(async (name: string) => cache.get(name) ?? null)
    mocks.userService.findOne.mockResolvedValue({ id: 'owner', email: 'owner@example.com', role: 'user' })
    const principal = await strategy.validate('cached-key')
    expect(principal).toMatchObject({ apiKey: { permissions: ['read:members', 'write:members', 'write:boxes'] } })
    expect(mocks.apiKeyService.getApiKeyByValue).not.toHaveBeenCalled()

    const fresh = createStrategy()
    fresh.mocks.redis.get.mockImplementation(async (name: string) => cache.get(name) ?? null)
    fresh.mocks.apiKeyService.getApiKeyByValue.mockResolvedValue({
      userId: 'owner',
      organizationId: 'org-1',
      name: 'key',
      permissions: [],
    })
    fresh.mocks.userService.findOne.mockResolvedValue({ id: 'owner', email: 'owner@example.com', role: 'user' })
    cache.delete(`api-key:validation:v2:${keyHash}`)
    await expect(fresh.strategy.validate('cached-key')).resolves.toMatchObject({ userId: 'owner' })
    expect(fresh.mocks.apiKeyService.getApiKeyByValue).toHaveBeenCalledWith('cached-key')

    // The refill targets the versioned key and doubles into the previous
    // release's flat name with the same TTL: the flat key-only payload is
    // what replicas on the pre-v2 shape can read. The user fill runs after
    // the key-only one, so its arguments carry the wrapped shape.
    const fillCalls = fresh.mocks.redis.eval.mock.calls
    const call = fillCalls[fillCalls.length - 1]
    expect(call[2]).toBe(`api-key:validation:v2:${keyHash}`)
    expect(call[6]).toBe(`api-key:validation:${keyHash}`)
    expect(JSON.parse(call[7] as string)).toMatchObject({ apiKey: { userId: 'owner' }, user: { userId: 'owner' } })
    expect(JSON.parse(call[9] as string)).toMatchObject({ userId: 'owner' })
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
    const key = `api-key:validation:v2:${generateApiKeyHash('stale-key')}`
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

  it('serves the full principal from local and shared caches without API-key or User loaders', async () => {
    const { strategy, mocks } = createStrategy()
    const keyHash = generateApiKeyHash('principal-key')
    const cached = JSON.stringify({
      apiKey: {
        userId: 'owner',
        organizationId: 'org-1',
        name: 'key',
        permissions: ['write:boxes'],
        expiresAt: null,
      },
      user: { userId: 'owner', role: 'user', email: 'owner@example.com' },
    })
    mocks.redis.get.mockImplementation(async (key: string) =>
      key === `api-key:validation:v2:${keyHash}` ? cached : null,
    )
    const now = jest.spyOn(Date, 'now').mockReturnValue(1_000)
    try {
      await expect(strategy.validate('principal-key')).resolves.toMatchObject({
        userId: 'owner',
        organizationId: 'org-1',
      })
      await strategy.validate('principal-key')
      expect(mocks.redis.get).toHaveBeenCalledTimes(1)

      now.mockReturnValue(61_000)
      await strategy.validate('principal-key')
      expect(mocks.redis.get).toHaveBeenCalledTimes(2)
      expect(mocks.apiKeyService.getApiKeyByValue).not.toHaveBeenCalled()
      expect(mocks.userService.findOne).not.toHaveBeenCalled()
    } finally {
      now.mockRestore()
    }
  })

  it('promotes a Redis validation hit to the local principal cache only for the entry’s own TTL', async () => {
    const { strategy, mocks } = createStrategy()
    const keyHash = generateApiKeyHash('rollout-key')
    const cached = JSON.stringify({
      apiKey: {
        userId: 'owner',
        organizationId: 'org-1',
        name: 'key',
        permissions: ['write:boxes'],
        expiresAt: null,
      },
      user: { userId: 'owner', role: 'user', email: 'owner@example.com' },
    })
    mocks.configService.get.mockImplementation((key: string) =>
      key === 'apiKey.validationCacheTtlSeconds' ? 10 : undefined,
    )
    mocks.redis.get.mockImplementation(async (key: string) =>
      key === `api-key:validation:v2:${keyHash}` ? cached : null,
    )
    const now = jest.spyOn(Date, 'now').mockReturnValue(1_000)
    try {
      await expect(strategy.validate('rollout-key')).resolves.toMatchObject({ userId: 'owner' })

      // Just inside the shared entry's 10-second TTL the local promotion still
      // answers, and one Redis read served both requests.
      now.mockReturnValue(10_999)
      await strategy.validate('rollout-key')
      expect(mocks.redis.get).toHaveBeenCalledTimes(1)

      // At the entry's own TTL the local promotion expires: the rollout's
      // short validation TTL must not be outlived by a 60-second local layer.
      now.mockReturnValue(11_000)
      await strategy.validate('rollout-key')
      expect(mocks.redis.get).toHaveBeenCalledTimes(2)
      expect(mocks.apiKeyService.getApiKeyByValue).not.toHaveBeenCalled()
    } finally {
      now.mockRestore()
    }
  })

  it('skips the user-cache fill while a user-change tombstone stands and fills once it lapses', async () => {
    const { strategy, mocks } = createStrategy()
    const values = new Map<string, string>()
    mocks.redis.eval.mockImplementation(
      async (script: string, numKeys: number, firstKey: string, secondKey: string, ...args: string[]) => {
        if (script !== SET_API_KEY_USER_IF_NOT_USER_CHANGED) return 1
        expect(numKeys).toBe(2)
        expect(firstKey).toBe('api-key:user:owner')
        expect(secondKey).toBe(apiKeyUserChangedCacheKey('owner'))
        if (values.has(secondKey)) return 0
        values.set(firstKey, args[1] as string)
        return 1
      },
    )
    mocks.redis.get.mockImplementation(async (name: string) => values.get(name) ?? null)
    mocks.userService.findOne.mockResolvedValue({ id: 'owner', email: 'owner@example.com', role: 'user' })
    values.set(apiKeyUserChangedCacheKey('owner'), '1')

    // The tombstone rejects the fill, so the request keeps its fresh database
    // answer uncached and the next lookup reads the user again.
    await expect(strategy.findUser('owner')).resolves.toMatchObject({ role: 'user' })
    expect(values.has('api-key:user:owner')).toBe(false)
    await strategy.findUser('owner')
    expect(mocks.userService.findOne).toHaveBeenCalledTimes(2)

    values.delete(apiKeyUserChangedCacheKey('owner'))
    await strategy.findUser('owner')
    expect(values.get('api-key:user:owner')).toContain('"role":"user"')
    await strategy.findUser('owner')
    expect(mocks.userService.findOne).toHaveBeenCalledTimes(3)
  })

  it('caps the shared validation TTL at the API key expiry', async () => {
    const { strategy, mocks } = createStrategy()
    mocks.configService.get.mockImplementation((key: string) =>
      key === 'apiKey.validationCacheTtlSeconds' ? 10_800 : undefined,
    )
    mocks.apiKeyService.getApiKeyByValue.mockResolvedValue({
      organizationId: 'org-1',
      userId: 'owner',
      name: 'user-key',
      expiresAt: new Date(Date.now() + 60_000),
    })

    await strategy.findApiKey('user-key')

    const ttlMs = mocks.redis.eval.mock.calls[0][8] as number
    expect(ttlMs).toBeGreaterThan(50_000)
    expect(ttlMs).toBeLessThanOrEqual(55_000)
  })

  it('does not fill validation cache for a deleted organization', async () => {
    const { strategy, mocks } = createStrategy()
    mocks.redis.eval.mockResolvedValue(0)
    mocks.apiKeyService.getApiKeyByValue.mockResolvedValue({
      organizationId: 'deleted-org',
      userId: 'owner',
      name: 'user-key',
      expiresAt: null,
    })

    await expect(strategy.findApiKey('user-key')).rejects.toThrow('no longer active')
  })

  it('guards the cache fill with the revocation, user-change, and legacy keys', async () => {
    const { strategy, mocks } = createStrategy()
    const keyHash = generateApiKeyHash('user-key')
    mocks.apiKeyService.getApiKeyByValue.mockResolvedValue({
      organizationId: 'org-1',
      userId: 'owner',
      name: 'user-key',
      expiresAt: null,
    })

    await strategy.findApiKey('user-key')

    const call = mocks.redis.eval.mock.calls[0]
    const [
      ,
      keyCount,
      validationKey,
      orgBlockedKey,
      revokedKey,
      userChangedKey,
      legacyKey,
      payload,
      ttlMs,
      legacyPayload,
    ] = call
    expect(keyCount).toBe(5)
    expect(validationKey).toBe(`api-key:validation:v2:${keyHash}`)
    expect(orgBlockedKey).toBe('api-key:org-blocked:org-1')
    expect(revokedKey).toBe(`api-key:revoked:${keyHash}`)
    expect(userChangedKey).toBe('api-key:user-changed:owner')
    expect(legacyKey).toBe(`api-key:validation:${keyHash}`)
    // A key-only fill writes the same flat payload under both names.
    expect(payload).toBe(
      JSON.stringify({ organizationId: 'org-1', userId: 'owner', name: 'user-key', expiresAt: null }),
    )
    expect(legacyPayload).toBe(payload)
    expect(ttlMs).toBeGreaterThan(0)
  })

  it('skips the refill while a user-change tombstone stands and keeps the request authenticated', async () => {
    const { strategy, mocks } = createStrategy()
    mocks.redis.eval.mockResolvedValue(2)
    mocks.apiKeyService.getApiKeyByValue.mockResolvedValue({
      organizationId: 'org-1',
      userId: 'owner',
      name: 'user-key',
      expiresAt: null,
    })
    mocks.userService.findOne.mockResolvedValue({ id: 'owner', email: 'owner@example.com', role: 'user' })

    // The fill guard skipped the write, but the fresh database read above
    // already answered the request.
    await expect(strategy.validate('user-key')).resolves.toMatchObject({ userId: 'owner', role: 'user' })

    // Nothing landed in the local principal layer, so the next request takes
    // the database path again instead of serving a skipped fill locally.
    await strategy.validate('user-key')
    expect(mocks.apiKeyService.getApiKeyByValue).toHaveBeenCalledTimes(2)
    expect(mocks.userService.findOne).toHaveBeenCalledTimes(2)
  })

  it('keeps a database-validated key available when the Redis cache fill fails', async () => {
    const { strategy, mocks } = createStrategy()
    const apiKey = { organizationId: 'org-1', userId: 'owner', name: 'user-key', expiresAt: null }
    mocks.redis.eval.mockRejectedValue(new Error('Redis unavailable'))
    mocks.apiKeyService.getApiKeyByValue.mockResolvedValue(apiKey)

    await expect(strategy.findApiKey('user-key')).resolves.toBe(apiKey)
  })
})
