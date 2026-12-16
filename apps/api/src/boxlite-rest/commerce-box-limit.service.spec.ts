/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

jest.mock('axios', () => ({
  __esModule: true,
  default: { get: jest.fn() },
}))
jest.mock('../common/utils/cache-metrics.util', () => ({ recordApiModuleCacheAccess: jest.fn() }))

import axios from 'axios'
import { HttpStatus } from '@nestjs/common'
import { CommerceBoxLimitService } from './commerce-box-limit.service'
import { recordApiModuleCacheAccess } from '../common/utils/cache-metrics.util'
import { OrganizationBoxLimitsService } from '../organization/services/organization-box-limits.service'
import {
  BOX_CREATION_ADMISSION_UNAVAILABLE_CODE,
  BoxCreationAdmissionUnavailableError,
} from '../box/errors/box-creation-limit.error'

const get = axios.get as jest.Mock
const cacheAccess = jest.mocked(recordApiModuleCacheAccess)

type RedisMock = {
  get: jest.Mock
  set: jest.Mock
}

const makeService = (settings: Record<string, unknown> = {}, redisOverrides: Partial<RedisMock> = {}) => {
  const values = {
    billingApiUrl: 'https://commerce.test/api/billing/',
    'usageExport.token': 'shared-token',
    ...settings,
  }
  const configService = {
    get: jest.fn((key: string) => values[key as keyof typeof values]),
  }
  const redis = {
    get: jest.fn().mockResolvedValue(null),
    set: jest.fn().mockResolvedValue('OK'),
    ...redisOverrides,
  }
  return {
    service: new CommerceBoxLimitService(configService as never, redis as never),
    configService,
    redis,
  }
}

const catalog = [
  { id: 'starter', concurrencyLimit: 2 },
  { id: 'pro', concurrencyLimit: 8 },
]

function expectUnavailable(error: unknown): void {
  expect(error).toBeInstanceOf(BoxCreationAdmissionUnavailableError)
  const exception = error as BoxCreationAdmissionUnavailableError
  expect(exception.getStatus()).toBe(HttpStatus.SERVICE_UNAVAILABLE)
  expect(exception.getResponse()).toEqual(expect.objectContaining({ code: BOX_CREATION_ADMISSION_UNAVAILABLE_CODE }))
}

beforeEach(() => {
  get.mockReset()
  cacheAccess.mockClear()
})

function mockCommerce(catalogResult: unknown, organizationResult: unknown): void {
  get.mockImplementation(async (url: string) => {
    const result = String(url).includes('/organization/') ? organizationResult : catalogResult
    if (result instanceof Error) throw result
    return { data: result }
  })
}

describe('CommerceBoxLimitService', () => {
  describe('B2000 Stage quota', () => {
    afterEach(() => jest.restoreAllMocks())

    it('ignores cached plan limits for every Stage organization without changing shared limits', async () => {
      jest.replaceProperty(process, 'env', { ...process.env, K_SERVICE: 'boxlite-app-stage-api' })
      const { service, redis } = makeService({}, { get: jest.fn().mockResolvedValue('limit:1000') })

      await expect(service.resolveMaxCreatedBoxes('org-1')).resolves.toBeUndefined()
      await expect(service.resolveMaxCreatedBoxes('org-2')).resolves.toBeUndefined()
      expect(redis.get).not.toHaveBeenCalled()
      expect(redis.set).not.toHaveBeenCalled()
      expect(get).not.toHaveBeenCalled()
    })

    it.each(['boxlite-app-prod-api', 'boxlite-app-dev-api', 'boxlite-app-stage-app-worker'])(
      'still enforces the plan limit on %s',
      async (serviceName) => {
        jest.replaceProperty(process, 'env', { ...process.env, K_SERVICE: serviceName })
        const { service } = makeService({}, { get: jest.fn().mockResolvedValue('limit:1000') })
        await expect(service.resolveMaxCreatedBoxes('org-1')).resolves.toBe(1000)
      },
    )
  })

  it('does not contact Commerce when BILLING_API_URL is absent', async () => {
    const { service, redis } = makeService({ billingApiUrl: undefined })

    await expect(service.resolveMaxCreatedBoxes('org-1')).resolves.toBeUndefined()
    expect(get).not.toHaveBeenCalled()
    expect(redis.get).not.toHaveBeenCalled()
  })

  it.each([
    ['limit:8', 8],
    ['unlimited', undefined],
  ])('uses the cached resolved limit %s without contacting Commerce', async (cached, expected) => {
    mockCommerce(catalog, { plan: { planId: 'pro' } })
    const { service, redis } = makeService({}, { get: jest.fn().mockResolvedValue(cached) })

    await expect(service.resolveMaxCreatedBoxes('org-1')).resolves.toBe(expected)
    expect(redis.get).toHaveBeenCalledWith('commerce:box-limit:v1:org-1')
    expect(redis.set).not.toHaveBeenCalled()
    expect(get).not.toHaveBeenCalled()
    expect(cacheAccess).toHaveBeenCalledWith('commerce_box_limit', 'hit')
  })

  it('promotes a shared hit into a fresh 30-second local window', async () => {
    const { service, redis } = makeService({}, { get: jest.fn().mockResolvedValue('limit:8') })
    const now = jest.spyOn(Date, 'now').mockReturnValue(1_000)
    try {
      await expect(service.resolveMaxCreatedBoxes('org-1')).resolves.toBe(8)

      // Inside the promoted window the hit is served without another Redis read.
      now.mockReturnValue(1_000 + 29_999)
      await expect(service.resolveMaxCreatedBoxes('org-1')).resolves.toBe(8)
      expect(redis.get).toHaveBeenCalledTimes(1)

      // The promotion opened a full 30-second window of its own, so it only
      // lapses at +30s and the next resolve reads the shared key again.
      now.mockReturnValue(1_000 + 30_000)
      await expect(service.resolveMaxCreatedBoxes('org-1')).resolves.toBe(8)
      expect(redis.get).toHaveBeenCalledTimes(2)
    } finally {
      now.mockRestore()
    }
  })

  it('counts invalid cached limits as misses before consulting Commerce', async () => {
    get.mockImplementation(async (url: string) =>
      String(url).includes('/organization/')
        ? { data: { plan: { planId: 'pro' } } }
        : { data: [{ id: 'pro', concurrencyLimit: 8 }] },
    )
    const { service } = makeService({}, { get: jest.fn().mockResolvedValue('limit:not-a-number') })

    await expect(service.resolveMaxCreatedBoxes('org-1')).resolves.toBe(8)
    expect(cacheAccess).toHaveBeenCalledTimes(1)
    expect(cacheAccess).toHaveBeenCalledWith('commerce_box_limit', 'miss')
  })

  it('fetches the catalog and organization plan in parallel and resolves the subscribed limit', async () => {
    let resolveCatalog!: (value: { data: unknown }) => void
    let resolveOrganization!: (value: { data: unknown }) => void
    get.mockImplementation(async (url: string) => {
      if (String(url).includes('/organization/')) {
        return new Promise((resolve) => (resolveOrganization = resolve))
      }
      return new Promise((resolve) => (resolveCatalog = resolve))
    })

    const { service, redis } = makeService()
    const resolving = service.resolveMaxCreatedBoxes('org/with space')

    await new Promise(setImmediate)
    expect(get).toHaveBeenCalledTimes(2)
    const calls = get.mock.calls.map(([url, config]) => ({ url: String(url), config }))
    expect(calls.map(({ url }) => url)).toEqual(
      expect.arrayContaining([
        'https://commerce.test/api/billing/plan',
        'https://commerce.test/api/billing/organization/org%2Fwith%20space/plan',
      ]),
    )
    expect(calls[0].config).toEqual(
      expect.objectContaining({ timeout: 2_000, headers: { authorization: 'Bearer shared-token' } }),
    )
    expect(calls[1].config).toEqual(
      expect.objectContaining({ timeout: 2_000, headers: { authorization: 'Bearer shared-token' } }),
    )

    resolveCatalog({ data: catalog })
    resolveOrganization({ data: { plan: { planId: 'pro', entitlements: 'active' } } })
    await expect(resolving).resolves.toBe(8)
    expect(redis.set).toHaveBeenCalledWith('commerce:box-limit:v1:org%2Fwith%20space', 'limit:8', 'EX', 30)
  })

  it.each([
    ['Starter', [{ id: 'starter', concurrencyLimit: 80 }], 'starter', 80, 'limit:80'],
    ['retired Starter', [{ id: 'legacy', concurrencyLimit: 40, selfServe: false }], 'legacy', 40, 'limit:40'],
    ['zero', [{ id: 'free', concurrencyLimit: 0 }], 'free', 0, 'limit:0'],
    ['unlimited', [{ id: 'enterprise', concurrencyLimit: null }], 'enterprise', undefined, 'unlimited'],
  ])('caches a successful %s limit without losing its meaning', async (_label, plans, planId, expected, cached) => {
    mockCommerce(plans, { plan: { planId } })
    const { service, redis } = makeService()

    await expect(service.resolveMaxCreatedBoxes('org-1')).resolves.toBe(expected)
    expect(redis.set).toHaveBeenCalledWith('commerce:box-limit:v1:org-1', cached, 'EX', 30)
  })

  it('coalesces concurrent cache misses for the same organization', async () => {
    mockCommerce(catalog, { plan: { planId: 'pro' } })
    const { service, redis } = makeService()

    const resolved = await Promise.all([
      service.resolveMaxCreatedBoxes('org-1'),
      service.resolveMaxCreatedBoxes('org-1'),
    ])

    expect(resolved).toEqual([8, 8])
    expect(redis.get).toHaveBeenCalledTimes(2)
    expect(get).toHaveBeenCalledTimes(2)
    expect(redis.set).toHaveBeenCalledTimes(2)
    expect(cacheAccess).toHaveBeenCalledTimes(1)
    expect(cacheAccess).toHaveBeenCalledWith('commerce_box_limit', 'miss')
  })

  it('uses the local resolved limit without another Redis read', async () => {
    mockCommerce(catalog, { plan: { planId: 'pro' } })
    const { service, redis } = makeService()

    await service.resolveMaxCreatedBoxes('org-1')
    await service.resolveMaxCreatedBoxes('org-1')

    expect(redis.get).toHaveBeenCalledTimes(2)
    expect(get).toHaveBeenCalledTimes(2)
  })

  it('does not let an older finite local limit override a newer unlimited result', async () => {
    const plans = [
      { id: 'pro', concurrencyLimit: 8 },
      { id: 'enterprise', concurrencyLimit: null },
    ]
    const { service } = makeService()
    const now = jest.spyOn(Date, 'now').mockReturnValue(1_000)
    try {
      mockCommerce(plans, { plan: { planId: 'pro' } })
      await expect(service.resolveMaxCreatedBoxes('org-1')).resolves.toBe(8)

      now.mockReturnValue(62_000)
      mockCommerce(plans, { plan: { planId: 'enterprise' } })
      await expect(service.resolveMaxCreatedBoxes('org-1')).resolves.toBeUndefined()
      await expect(service.resolveMaxCreatedBoxes('org-1')).resolves.toBeUndefined()
    } finally {
      now.mockRestore()
    }
  })

  it('shares one global plan catalog request across organizations', async () => {
    get.mockImplementation(async (url: string) =>
      url.includes('/organization/')
        ? { data: { plan: { planId: 'pro', entitlements: 'active' } } }
        : { data: catalog },
    )
    const { service, redis } = makeService()

    await Promise.all([service.resolveMaxCreatedBoxes('org-1'), service.resolveMaxCreatedBoxes('org-2')])

    expect(
      get.mock.calls.filter(([url]) => String(url).endsWith('/plan') && !String(url).includes('/organization/')),
    ).toHaveLength(1)
    expect(get.mock.calls.filter(([url]) => String(url).includes('/organization/'))).toHaveLength(2)
    expect(redis.set).toHaveBeenCalledWith(
      'commerce:plan-catalog:v1:https%3A%2F%2Fcommerce.test%2Fapi%2Fbilling',
      expect.any(String),
      'EX',
      30,
    )
  })

  it('uses local per-box limits without another Redis or Commerce request', async () => {
    get.mockResolvedValueOnce({
      data: { plan: { planId: 'pro', perBoxLimits: { maxCpuPerBox: 16, maxMemoryPerBox: 32, maxDiskPerBox: 100 } } },
    })
    const { configService, redis } = makeService()
    const service = new OrganizationBoxLimitsService(configService as never, redis as never)
    const organization = { id: 'org-1', maxCpuPerBox: 4, maxMemoryPerBox: 8, maxDiskPerBox: 10 }

    await service.resolve(organization)
    await service.resolve(organization)

    expect(redis.get).toHaveBeenCalledTimes(1)
    expect(get).toHaveBeenCalledTimes(1)
  })

  it('falls back to Commerce when Redis reads or writes fail', async () => {
    mockCommerce(catalog, { plan: { planId: 'pro' } })
    const { service, redis } = makeService(
      {},
      {
        get: jest.fn().mockRejectedValue(new Error('Redis read failed')),
        set: jest.fn().mockRejectedValue(new Error('Redis write failed')),
      },
    )

    await expect(service.resolveMaxCreatedBoxes('org-1')).resolves.toBe(8)
    expect(redis.set).toHaveBeenCalledWith('commerce:box-limit:v1:org-1', 'limit:8', 'EX', 30)
    expect(cacheAccess).toHaveBeenCalledWith('commerce_box_limit', 'miss')
  })

  it.each([
    ['no subscription', {}],
    ['suspended entitlements', { plan: { planId: 'pro', entitlements: 'suspended' } }],
  ])('uses the first public plan for %s', async (_label, organizationPlan) => {
    mockCommerce(catalog, organizationPlan)

    await expect(makeService().service.resolveMaxCreatedBoxes('org-1')).resolves.toBe(2)
  })

  it('treats a null concurrency limit as unlimited', async () => {
    mockCommerce([{ id: 'enterprise', concurrencyLimit: null }], { plan: { planId: 'enterprise' } })

    await expect(makeService().service.resolveMaxCreatedBoxes('org-1')).resolves.toBeUndefined()
  })

  it('does not cache an unmatched subscribed plan and rechecks Commerce on the next request', async () => {
    mockCommerce(catalog, { plan: { planId: 'custom' } })
    let cachedLimit: string | null = null
    const { service, redis } = makeService(
      {},
      {
        get: jest.fn().mockImplementation(async () => cachedLimit),
        set: jest.fn().mockImplementation(async (_key: string, value: string) => {
          cachedLimit = value
          return 'OK'
        }),
      },
    )
    const warn = jest.spyOn((service as unknown as { logger: { warn: (message: string) => void } }).logger, 'warn')

    await expect(service.resolveMaxCreatedBoxes('org-1')).resolves.toBeUndefined()
    mockCommerce(catalog, { plan: { planId: 'pro' } })
    await expect(service.resolveMaxCreatedBoxes('org-1')).resolves.toBe(8)
    expect(warn).toHaveBeenCalledWith(expect.stringMatching(/org-1.*custom.*public catalog/))
    // The first resolution refreshes the catalog once past every cache layer
    // before granting unlimited; the second resolution finds 'pro' in the copy
    // the refresh wrote and only asks the organization endpoint.
    expect(get).toHaveBeenCalledTimes(4)
    expect(redis.set.mock.calls.filter(([key]) => String(key).startsWith('commerce:box-limit:'))).toHaveLength(1)
    expect(redis.set).toHaveBeenCalledWith('commerce:box-limit:v1:org-1', 'limit:8', 'EX', 30)
  })

  it('refreshes a stale cached catalog once when the subscribed plan is missing from it', async () => {
    let currentCatalog: unknown = [{ id: 'starter', concurrencyLimit: 2 }]
    let currentPlan = 'starter'
    get.mockImplementation(async (url: string) =>
      String(url).includes('/organization/')
        ? { data: { plan: { planId: currentPlan, entitlements: 'active' } } }
        : { data: currentCatalog },
    )
    const { service, redis } = makeService()

    // The first org caches the catalog that predates the newer plan.
    await expect(service.resolveMaxCreatedBoxes('org-1')).resolves.toBe(2)
    currentCatalog = [
      { id: 'starter', concurrencyLimit: 2 },
      { id: 'pro', concurrencyLimit: 8 },
    ]
    currentPlan = 'pro'

    // The cached copy cannot know about 'pro'; one coalesced refresh finds it
    // and the subscription is capped instead of left unlimited.
    await expect(service.resolveMaxCreatedBoxes('org-2')).resolves.toBe(8)
    expect(get.mock.calls.filter(([url]) => String(url).endsWith('/billing/plan'))).toHaveLength(2)
    expect(redis.set).toHaveBeenCalledWith('commerce:box-limit:v1:org-2', 'limit:8', 'EX', 30)
  })

  it('leaves Box creation unlimited when the refreshed catalog still lacks the subscribed plan', async () => {
    let currentPlan = 'starter'
    get.mockImplementation(async (url: string) =>
      String(url).includes('/organization/')
        ? { data: { plan: { planId: currentPlan, entitlements: 'active' } } }
        : { data: catalog },
    )
    const { service, redis } = makeService()
    const warn = jest.spyOn((service as unknown as { logger: { warn: (message: string) => void } }).logger, 'warn')

    await expect(service.resolveMaxCreatedBoxes('org-1')).resolves.toBe(2)
    currentPlan = 'custom'
    await expect(service.resolveMaxCreatedBoxes('org-2')).resolves.toBeUndefined()
    expect(get.mock.calls.filter(([url]) => String(url).endsWith('/billing/plan'))).toHaveLength(2)
    expect(warn).toHaveBeenCalledWith(expect.stringMatching(/org-2.*custom.*public catalog/))
    // The still-absent plan's unlimited answer is not cached for org-2; only
    // org-1's resolved starter limit was written.
    expect(redis.set.mock.calls.filter(([key]) => String(key).startsWith('commerce:box-limit:v1:org-2'))).toHaveLength(
      0,
    )
  })

  // A refresh that answers with an HTTP response (401/403/429) is not a
  // transient unavailability: answering it as an absent plan would leave the
  // subscription silently unlimited while Commerce is rejecting the token.
  it('fails closed when the plan catalog refresh rejects with 4xx', async () => {
    let catalogRequests = 0
    get.mockImplementation(async (url: string) => {
      if (String(url).includes('/organization/')) {
        return { data: { plan: { planId: 'pro', entitlements: 'active' } } }
      }
      // The first catalog answer predates the newer plan, forcing the
      // coalesced refresh; the refresh itself answers 401.
      if (catalogRequests === 0) {
        catalogRequests += 1
        return { data: [{ id: 'starter', concurrencyLimit: 2 }] }
      }
      throw Object.assign(new Error('unauthorized'), { response: { status: 401 } })
    })
    const { service, redis } = makeService()

    const error = await service.resolveMaxCreatedBoxes('org-1').catch((caught) => caught)

    expectUnavailable(error)
    expect(get.mock.calls.filter(([url]) => String(url).endsWith('/billing/plan'))).toHaveLength(2)
    expect(redis.set.mock.calls.filter(([key]) => String(key).startsWith('commerce:box-limit:'))).toHaveLength(0)
  })

  it('falls back to fetching the plan catalog over HTTP when the catalog cache read fails', async () => {
    mockCommerce(catalog, { plan: { planId: 'pro' } })
    const catalogKey = 'commerce:plan-catalog:v1:https%3A%2F%2Fcommerce.test%2Fapi%2Fbilling'
    const { service, redis } = makeService(
      {},
      {
        get: jest.fn(async (key: string) => {
          if (key === catalogKey) throw new Error('Redis read failed')
          return null
        }),
      },
    )
    const warn = jest.spyOn((service as unknown as { logger: { warn: (message: string) => void } }).logger, 'warn')

    await expect(service.resolveMaxCreatedBoxes('org-1')).resolves.toBe(8)

    expect(warn).toHaveBeenCalledWith(expect.stringMatching(/Failed to read Commerce plan catalog cache/))
    expect(get).toHaveBeenCalledTimes(2)
    expect(redis.set).toHaveBeenCalledWith(catalogKey, expect.any(String), 'EX', 30)
  })

  it('keeps resolving the limit when the catalog cache write fails', async () => {
    mockCommerce(catalog, { plan: { planId: 'pro' } })
    const { service, redis } = makeService(
      {},
      {
        set: jest.fn(async (key: string) => {
          if (String(key).startsWith('commerce:plan-catalog:')) throw new Error('Redis write failed')
          return 'OK'
        }),
      },
    )
    const warn = jest.spyOn((service as unknown as { logger: { warn: (message: string) => void } }).logger, 'warn')

    await expect(service.resolveMaxCreatedBoxes('org-1')).resolves.toBe(8)
    expect(warn).toHaveBeenCalledWith(expect.stringMatching(/Failed to write Commerce plan catalog cache/))
    expect(redis.set).toHaveBeenCalledWith('commerce:box-limit:v1:org-1', 'limit:8', 'EX', 30)
  })

  // A hung Redis operation never settles, and without a deadline it would hold
  // the shared in-flight lanes — and admission for every concurrent cold
  // organization — forever, even though Commerce answers fine.
  const hangs = new Promise<never>(() => {})

  it('falls back to Commerce when a box-limit cache read hangs past the deadline', async () => {
    mockCommerce(catalog, { plan: { planId: 'pro' } })
    const { service, redis } = makeService(
      {},
      {
        get: jest.fn((key: string) => (String(key).startsWith('commerce:box-limit:') ? hangs : Promise.resolve(null))),
        set: jest.fn().mockResolvedValue('OK'),
      },
    )

    await expect(service.resolveMaxCreatedBoxes('org-1')).resolves.toBe(8)
    expect(get).toHaveBeenCalledTimes(2)
    expect(cacheAccess).toHaveBeenCalledWith('commerce_box_limit', 'miss')
    // The resolved limit is still shared for the next cold organization.
    expect(redis.set).toHaveBeenCalledWith('commerce:box-limit:v1:org-1', 'limit:8', 'EX', 30)
  })

  it('fetches the plan catalog from Commerce when a catalog cache read hangs', async () => {
    mockCommerce(catalog, { plan: { planId: 'pro' } })
    const { service, redis } = makeService(
      {},
      {
        get: jest.fn((key: string) =>
          String(key).startsWith('commerce:plan-catalog:') ? hangs : Promise.resolve(null),
        ),
        set: jest.fn().mockResolvedValue('OK'),
      },
    )

    await expect(service.resolveMaxCreatedBoxes('org-1')).resolves.toBe(8)
    expect(get).toHaveBeenCalledTimes(2)
    expect(redis.set).toHaveBeenCalledWith('commerce:box-limit:v1:org-1', 'limit:8', 'EX', 30)
  })

  it('keeps the resolved catalog when the shared catalog write hangs', async () => {
    mockCommerce(catalog, { plan: { planId: 'pro' } })
    const { service, redis } = makeService(
      {},
      {
        set: jest.fn((key: string) =>
          String(key).startsWith('commerce:plan-catalog:') ? hangs : Promise.resolve('OK'),
        ),
      },
    )
    const warn = jest.spyOn((service as unknown as { logger: { warn: (message: string) => void } }).logger, 'warn')

    await expect(service.resolveMaxCreatedBoxes('org-1')).resolves.toBe(8)
    expect(warn).toHaveBeenCalledWith(expect.stringMatching(/Failed to write Commerce plan catalog cache/))
    expect(get).toHaveBeenCalledTimes(2)
    // The hung catalog write does not stop the resolved limit from being shared.
    expect(redis.set).toHaveBeenCalledWith('commerce:box-limit:v1:org-1', 'limit:8', 'EX', 30)
  })

  it('ignores an expired catalog cache record and fetches a fresh catalog', async () => {
    const catalogKey = 'commerce:plan-catalog:v1:https%3A%2F%2Fcommerce.test%2Fapi%2Fbilling'
    const expired = JSON.stringify({ plans: catalog, expiresAt: Date.now() - 1_000 })
    mockCommerce(catalog, { plan: { planId: 'pro' } })
    const { service } = makeService({}, { get: jest.fn(async (key: string) => (key === catalogKey ? expired : null)) })

    await expect(service.resolveMaxCreatedBoxes('org-1')).resolves.toBe(8)
    expect(get).toHaveBeenCalledTimes(2)
  })

  it('serves the plan catalog from a valid shared cache record without contacting Commerce', async () => {
    const catalogKey = 'commerce:plan-catalog:v1:https%3A%2F%2Fcommerce.test%2Fapi%2Fbilling'
    const cached = JSON.stringify({ plans: catalog, expiresAt: Date.now() + 30_000 })
    get.mockResolvedValueOnce({ data: { plan: { planId: 'pro', entitlements: 'active' } } })
    const { service, redis } = makeService(
      {},
      { get: jest.fn(async (key: string) => (key === catalogKey ? cached : null)) },
    )

    await expect(service.resolveMaxCreatedBoxes('org-1')).resolves.toBe(8)

    expect(get).toHaveBeenCalledTimes(1)
    expect(get.mock.calls[0][0]).toContain('/organization/')
    expect(redis.set).toHaveBeenCalledTimes(1)
    expect(redis.set).toHaveBeenCalledWith('commerce:box-limit:v1:org-1', 'limit:8', 'EX', 30)
  })

  it('serves later organizations from the local plan catalog copy without a new request', async () => {
    get.mockImplementation(async (url: string) =>
      url.includes('/organization/')
        ? { data: { plan: { planId: 'pro', entitlements: 'active' } } }
        : { data: catalog },
    )
    const { service } = makeService()

    await service.resolveMaxCreatedBoxes('org-1')
    await service.resolveMaxCreatedBoxes('org-2')

    const catalogRequests = get.mock.calls.filter(([url]) => String(url).endsWith('/billing/plan'))
    expect(catalogRequests).toHaveLength(1)
    expect(get.mock.calls.filter(([url]) => String(url).includes('/organization/'))).toHaveLength(2)
  })

  it('promotes a cached plan catalog into a fresh 30-second local window', async () => {
    const catalogKey = 'commerce:plan-catalog:v1:https%3A%2F%2Fcommerce.test%2Fapi%2Fbilling'
    const now = jest.spyOn(Date, 'now').mockReturnValue(1_000)
    const cached = JSON.stringify({ plans: catalog, expiresAt: 1_000 + 20_000 })
    get.mockImplementation(async (url: string) =>
      url.includes('/organization/')
        ? { data: { plan: { planId: 'pro', entitlements: 'active' } } }
        : { data: catalog },
    )
    const { service, redis } = makeService(
      {},
      { get: jest.fn(async (key: string) => (key === catalogKey ? cached : null)) },
    )
    try {
      await expect(service.resolveMaxCreatedBoxes('org-1')).resolves.toBe(8)
      expect(get.mock.calls.filter(([url]) => !String(url).includes('/organization/'))).toHaveLength(0)

      // Inside the promoted window a later org is served from the local copy
      // without a Commerce catalog request, even past the record's own expiry.
      now.mockReturnValue(1_000 + 25_000)
      await expect(service.resolveMaxCreatedBoxes('org-2')).resolves.toBe(8)
      expect(get.mock.calls.filter(([url]) => !String(url).includes('/organization/'))).toHaveLength(0)

      // The promotion opened a full 30-second window, so the copy only lapses
      // at +30s and the next org fetches the catalog again.
      now.mockReturnValue(1_000 + 30_000)
      await expect(service.resolveMaxCreatedBoxes('org-3')).resolves.toBe(8)
      expect(get.mock.calls.filter(([url]) => !String(url).includes('/organization/'))).toHaveLength(1)
      expect(redis.set).toHaveBeenCalledWith(catalogKey, expect.any(String), 'EX', 30)
    } finally {
      now.mockRestore()
    }
  })

  it('rejects a configured Commerce API without the shared token before making a request', async () => {
    const { service } = makeService({ 'usageExport.token': undefined })

    const error = await service.resolveMaxCreatedBoxes('org-1').catch((caught) => caught)
    expectUnavailable(error)
    expect(get).not.toHaveBeenCalled()
  })

  it.each([
    ['timeout', Object.assign(new Error('timeout'), { code: 'ECONNABORTED' })],
    ['Commerce 5xx', Object.assign(new Error('unavailable'), { response: { status: 502 } })],
  ])('temporarily allows creation without caching when Commerce is unavailable due to %s', async (_label, failure) => {
    mockCommerce(failure, {})
    const { service, redis } = makeService()
    const warn = jest.spyOn((service as unknown as { logger: { warn: (message: string) => void } }).logger, 'warn')

    await expect(service.resolveMaxCreatedBoxes('org-1')).resolves.toBeUndefined()
    expect(warn).toHaveBeenCalledWith(expect.stringMatching(/org-1.*temporarily allowing/))
    expect(redis.set).not.toHaveBeenCalled()
  })

  it.each([
    ['Commerce 4xx', Object.assign(new Error('unauthorized'), { response: { status: 401 } }), {}],
    ['empty catalog', [], {}],
    ['invalid catalog', [{ id: 'starter', concurrencyLimit: -1 }], {}],
    ['invalid organization response', catalog, { plan: null }],
    ['unexpected no-plan fields', catalog, { subscription: null }],
  ])('fails closed for %s', async (_label, catalogResult, organizationResult) => {
    mockCommerce(catalogResult, organizationResult)

    const { service, redis } = makeService()
    const error = await service.resolveMaxCreatedBoxes('org-1').catch((caught) => caught)
    expectUnavailable(error)
    expect(redis.set.mock.calls.filter(([key]) => String(key).startsWith('commerce:box-limit:'))).toHaveLength(0)
  })
})
