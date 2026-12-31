/* Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0 */

import axios from 'axios'
import { Logger } from '@nestjs/common'
import { OrganizationBoxLimitsService } from './organization-box-limits.service'
import { recordApiModuleCacheAccess } from '../../common/utils/cache-metrics.util'

jest.mock('axios')
jest.mock('../../common/utils/cache-metrics.util', () => ({ recordApiModuleCacheAccess: jest.fn() }))
const get = jest.mocked(axios.get)
const recordCache = jest.mocked(recordApiModuleCacheAccess)
const defaultNet = {
  maxNetTxKbpsPerBox: 100_000,
  maxNetRxKbpsPerBox: 200_000,
  maxNetBurstBytesPerBox: 5_242_880,
  maxNetTxPpsPerBox: 15_000,
  maxNetRxPpsPerBox: 25_000,
  maxNetActiveConnectionsPerBox: 1_024,
  maxNetNewCpsPerBox: 100,
  maxNetCpsBurstPerBox: 64,
  networkPhase2Enabled: false,
}
const baselineWithNet = { maxCpuPerBox: 4, maxMemoryPerBox: 8, maxDiskPerBox: 10, ...defaultNet }
const subscribedWithNet = { maxCpuPerBox: 16, maxMemoryPerBox: 32, maxDiskPerBox: 100, ...defaultNet }
const unverified = { ...baselineWithNet, networkUnverified: true }
const organization = { id: 'org/1', maxCpuPerBox: 4, maxMemoryPerBox: 8, maxDiskPerBox: 10 }
const resources = { maxCpuPerBox: 4, maxMemoryPerBox: 8, maxDiskPerBox: 10 }
const subscribedPlan = { maxCpuPerBox: 16, maxMemoryPerBox: 32, maxDiskPerBox: 100 }

describe('OrganizationBoxLimitsService cache', () => {
  let service: OrganizationBoxLimitsService
  let config: Record<string, unknown>
  let redis: { get: jest.Mock; set: jest.Mock }

  const createService = () =>
    new OrganizationBoxLimitsService({ get: (key: string) => config[key] } as never, redis as never)

  beforeEach(() => {
    jest.resetAllMocks()
    jest.spyOn(Logger.prototype, 'warn').mockImplementation(() => undefined)
    config = {
      billingApiUrl: 'https://commerce.test/api/billing/',
      'usageExport.token': 'service-token',
      boxLimits: defaultNet,
    }
    redis = { get: jest.fn().mockResolvedValue(null), set: jest.fn().mockResolvedValue('OK') }
    service = createService()
    get.mockResolvedValue({ data: { plan: { perBoxLimits: subscribedPlan } } })
  })

  afterEach(() => {
    jest.useRealTimers()
    jest.restoreAllMocks()
  })

  // Store only what the resolver actually writes; expiry validation is exercised separately.
  function shareCache() {
    const contents = new Map<string, string>()
    redis.get.mockImplementation(async (key: string) => contents.get(key) ?? null)
    redis.set.mockImplementation(async (key: string, value: string) => {
      contents.set(key, value)
      return 'OK'
    })
    return contents
  }

  it('shares successful grants across resolver instances without renewing their 30-second lifetime', async () => {
    jest.useFakeTimers()
    shareCache()
    const startedAt = Date.now()
    expect(await service.resolve(organization)).toEqual(subscribedWithNet)
    jest.setSystemTime(startedAt + 25_000)
    expect(await createService().resolve(organization)).toEqual(subscribedWithNet)
    expect(get).toHaveBeenCalledTimes(1)
    expect(redis.set).toHaveBeenCalledTimes(1)
    expect(redis.set).toHaveBeenCalledWith(
      'commerce:box-resource-limits:v2:org%2F1',
      JSON.stringify({ limits: subscribedWithNet, expiresAt: startedAt + 30_000 }),
      'EX',
      30,
    )
    expect(jest.getTimerCount()).toBe(0)
  })

  it.each([
    ['no plan', {}],
    ['old producer', { plan: { planId: 'starter', status: 'active' } }],
    ['explicit baseline', { plan: { perBoxLimits: resources } }],
  ])('caches a successful %s response as baseline limits', async (_name, data) => {
    shareCache()
    get.mockResolvedValue({ data })
    expect(await service.resolve(organization)).toEqual(baselineWithNet)
    expect(await createService().resolve(organization)).toEqual(baselineWithNet)
    expect(get).toHaveBeenCalledTimes(1)
    expect(redis.set).toHaveBeenCalledTimes(1)
  })

  it('coalesces 100 simultaneous requests for one organization', async () => {
    let release!: (value: { data: unknown }) => void
    let markStarted!: () => void
    const started = new Promise<void>((resolve) => (markStarted = resolve))
    const response = new Promise<{ data: unknown }>((resolve) => (release = resolve))
    get.mockImplementation(() => {
      markStarted()
      return response as never
    })
    const pending = Promise.all(Array.from({ length: 100 }, () => service.resolve(organization)))
    await started
    release({ data: { plan: { perBoxLimits: subscribedPlan } } })
    expect(await pending).toEqual(Array.from({ length: 100 }, () => subscribedWithNet))
    expect(get).toHaveBeenCalledTimes(1)
    expect(redis.get).toHaveBeenCalledTimes(1)
    expect(redis.set).toHaveBeenCalledTimes(1)
  })

  it('keeps different organizations isolated', async () => {
    shareCache()
    const other = { ...organization, id: 'org-2' }
    get.mockResolvedValueOnce({ data: { plan: { perBoxLimits: subscribedPlan } } }).mockResolvedValueOnce({ data: {} })
    expect(await service.resolve(organization)).toEqual(subscribedWithNet)
    expect(await service.resolve(other)).toEqual(baselineWithNet)
    expect(await service.resolve(organization)).toEqual(subscribedWithNet)
    expect(await service.resolve(other)).toEqual(baselineWithNet)
    expect(get).toHaveBeenCalledTimes(2)
  })

  it('returns independent copies to concurrent callers', async () => {
    shareCache()
    const [first, second] = await Promise.all([service.resolve(organization), service.resolve(organization)])
    first.maxCpuPerBox = 1
    expect(second).toEqual(subscribedWithNet)
    expect(await service.resolve(organization)).toEqual(subscribedWithNet)
    expect(get).toHaveBeenCalledTimes(1)
  })

  it('refreshes grants in either direction at expiry without reusing a completed promise', async () => {
    jest.useFakeTimers()
    shareCache()
    expect(await service.resolve(organization)).toEqual(subscribedWithNet)
    get.mockResolvedValue({ data: { plan: { perBoxLimits: resources } } })
    await jest.advanceTimersByTimeAsync(30_000)
    expect(await service.resolve(organization)).toEqual(baselineWithNet)
    get.mockResolvedValue({ data: { plan: { perBoxLimits: subscribedPlan } } })
    await jest.advanceTimersByTimeAsync(30_000)
    expect(await service.resolve(organization)).toEqual(subscribedWithNet)
    expect(get).toHaveBeenCalledTimes(3)
    expect(redis.set).toHaveBeenCalledTimes(3)
  })

  it.each([null, { plan: null }, { plan: { perBoxLimits: { ...subscribedWithNet, maxCpuPerBox: -1 } } }])(
    'does not cache malformed Commerce response %j',
    async (data) => {
      shareCache()
      get.mockResolvedValueOnce({ data })
      expect(await service.resolve(organization)).toEqual(unverified)
      expect(redis.set).not.toHaveBeenCalled()
      expect(await service.resolve(organization)).toEqual(subscribedWithNet)
      expect(get).toHaveBeenCalledTimes(2)
    },
  )

  it('retries after a failed shared lookup without caching the fallback', async () => {
    shareCache()
    get.mockRejectedValueOnce(new Error('secret response body'))
    expect(await Promise.all([service.resolve(organization), service.resolve(organization)])).toEqual([
      unverified,
      unverified,
    ])
    expect(get).toHaveBeenCalledTimes(1)
    expect(redis.set).not.toHaveBeenCalled()
    expect(await service.resolve(organization)).toEqual(subscribedWithNet)
    expect(get).toHaveBeenCalledTimes(2)
    expect(Logger.prototype.warn).toHaveBeenCalledWith(expect.not.stringContaining('secret'))
  })

  it.each(['get', 'set'] as const)('keeps a verified grant when Redis %s fails', async (operation) => {
    redis[operation].mockRejectedValue(new Error('secret cache error'))
    expect(await service.resolve(organization)).toEqual(subscribedWithNet)
    expect(redis[operation]).toHaveBeenCalled()
    expect(Logger.prototype.warn).toHaveBeenCalledWith(expect.not.stringContaining('secret'))
  })

  it.each(['get', 'set'] as const)('bounds a stalled Redis %s to one second and clears timers', async (operation) => {
    jest.useFakeTimers()
    redis[operation].mockReturnValue(new Promise(() => undefined))
    const pending = service.resolve(organization)
    await jest.advanceTimersByTimeAsync(1_000)
    expect(await pending).toEqual(subscribedWithNet)
    expect(redis[operation]).toHaveBeenCalled()
    expect(jest.getTimerCount()).toBe(0)
  })

  it('rejects an expired grant even if a timed-out Redis write completes late', async () => {
    jest.useFakeTimers()
    const contents = shareCache()
    let finishWrite!: () => void
    redis.set.mockImplementationOnce(
      (key: string, value: string) =>
        new Promise((resolve) => {
          finishWrite = () => {
            contents.set(key, value)
            resolve('OK')
          }
        }),
    )
    const pending = service.resolve(organization)
    await jest.advanceTimersByTimeAsync(1_000)
    expect(await pending).toEqual(subscribedWithNet)
    expect(redis.set).toHaveBeenCalledTimes(1)
    await jest.advanceTimersByTimeAsync(30_000)
    finishWrite()
    get.mockRejectedValue(new Error('Commerce down'))
    expect(await service.resolve(organization)).toEqual(unverified)
    expect(get).toHaveBeenCalledTimes(2)
    expect(jest.getTimerCount()).toBe(0)
  })

  it.each([
    'not-json',
    JSON.stringify({ limits: subscribedWithNet }),
    JSON.stringify({ limits: { ...subscribedWithNet, maxDiskPerBox: 0 }, expiresAt: Number.MAX_SAFE_INTEGER }),
  ])('repairs a malformed cached entry %s', async (cached) => {
    redis.get.mockResolvedValue(cached)
    expect(await service.resolve(organization)).toEqual(subscribedWithNet)
    expect(get).toHaveBeenCalledTimes(1)
    expect(redis.set).toHaveBeenCalledTimes(1)
  })

  it('records a hit only after returning a validated unexpired entry', async () => {
    jest.useFakeTimers()
    redis.get.mockResolvedValue(JSON.stringify({ limits: subscribedWithNet, expiresAt: Date.now() + 1_000 }))

    expect(await service.resolve(organization)).toEqual(subscribedWithNet)

    expect(recordCache).toHaveBeenCalledTimes(1)
    expect(recordCache).toHaveBeenCalledWith('commerce_box_resource_limits', 'hit')
    expect(get).not.toHaveBeenCalled()
  })

  it('promotes a shared hit into a local window that dies with the record', async () => {
    jest.useFakeTimers()
    const startedAt = Date.now()
    redis.get.mockResolvedValue(JSON.stringify({ limits: subscribedWithNet, expiresAt: startedAt + 29_000 }))

    expect(await service.resolve(organization)).toEqual(subscribedWithNet)
    expect(get).not.toHaveBeenCalled()

    // Inside the record's remaining window the local promotion answers, and
    // the shared record is not read again.
    jest.setSystemTime(startedAt + 28_999)
    expect(await service.resolve(organization)).toEqual(subscribedWithNet)
    expect(redis.get).toHaveBeenCalledTimes(1)

    // The promotion inherited the record's remaining window instead of
    // opening a fresh 30-second one: when the record expires at +29s the
    // local entry dies with it, and the next resolve reads the expired
    // record (a miss) and asks Commerce again.
    get.mockResolvedValue({ data: { plan: { perBoxLimits: subscribedPlan } } })
    jest.setSystemTime(startedAt + 29_000)
    expect(await service.resolve(organization)).toEqual(subscribedWithNet)
    expect(redis.get).toHaveBeenCalledTimes(2)
    expect(get).toHaveBeenCalledTimes(1)

    // The Commerce answer opened a window of its own and serves the reads
    // inside it without another Commerce call.
    jest.setSystemTime(startedAt + 30_000)
    expect(await service.resolve(organization)).toEqual(subscribedWithNet)
    expect(get).toHaveBeenCalledTimes(1)
  })

  it.each([
    ['missing', null],
    ['expired', JSON.stringify({ limits: subscribedWithNet, expiresAt: 0 })],
    ['malformed', 'not-json'],
    [
      'invalid limits',
      JSON.stringify({ limits: { ...subscribedWithNet, maxDiskPerBox: 0 }, expiresAt: Number.MAX_SAFE_INTEGER }),
    ],
  ])('records a miss for a %s cached entry', async (_name, cached) => {
    redis.get.mockResolvedValue(cached)

    await service.resolve(organization)

    expect(recordCache).toHaveBeenCalledWith('commerce_box_resource_limits', 'miss')
    expect(recordCache).not.toHaveBeenCalledWith('commerce_box_resource_limits', 'hit')
  })

  it('records a miss when the Redis read fails', async () => {
    redis.get.mockRejectedValue(new Error('cache unavailable'))

    await service.resolve(organization)

    expect(recordCache).toHaveBeenCalledTimes(1)
    expect(recordCache).toHaveBeenCalledWith('commerce_box_resource_limits', 'miss')
  })

  it('pairs an administrator quota with the shared network policy, and marks it unverified under invalid configuration', async () => {
    shareCache()
    await service.resolve(organization)
    redis.get.mockClear()
    get.mockClear()
    const custom = { ...organization, maxDiskPerBox: 20 }
    expect(await service.resolve(custom)).toEqual({ ...baselineWithNet, maxDiskPerBox: 20 })
    expect(get).not.toHaveBeenCalled()
    config['usageExport.token'] = ''
    expect(await service.resolve(organization)).toEqual(unverified)
    expect(redis.get).not.toHaveBeenCalled()
    expect(get).not.toHaveBeenCalled()
  })
})
