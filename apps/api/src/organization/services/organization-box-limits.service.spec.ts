/* Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0 */

import axios from 'axios'
import { Logger } from '@nestjs/common'
import { OrganizationBoxLimitsService } from './organization-box-limits.service'

jest.mock('axios')
const get = jest.mocked(axios.get)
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
const resources = { maxCpuPerBox: 4, maxMemoryPerBox: 8, maxDiskPerBox: 10 }
const subscribed = { maxCpuPerBox: 16, maxMemoryPerBox: 32, maxDiskPerBox: 100 }
const baseline = { ...resources, ...defaultNet }
const grant = { ...subscribed, ...defaultNet }
const organization = { id: 'org/1', ...resources }

describe('OrganizationBoxLimitsService', () => {
  let service: OrganizationBoxLimitsService
  let config: Record<string, unknown>

  beforeEach(() => {
    jest.resetAllMocks()
    jest.spyOn(Logger.prototype, 'warn').mockImplementation(() => undefined)
    config = {
      billingApiUrl: 'https://commerce.test/api/billing/',
      'usageExport.token': 'service-token',
      boxLimits: defaultNet,
    }
    service = new OrganizationBoxLimitsService(
      { get: (key: string) => config[key] } as never,
      { get: jest.fn().mockResolvedValue(null), set: jest.fn().mockResolvedValue('OK') } as never,
    )
  })

  afterEach(() => {
    jest.useRealTimers()
    jest.restoreAllMocks()
  })

  function response(perBoxLimits: Record<string, unknown> = subscribed) {
    get.mockResolvedValue({ data: { plan: { perBoxLimits } } })
  }

  it.each([
    ['no subscription metadata', {}],
    ['active metadata', { planId: 'starter', status: 'active' }],
    ['a new status', { planId: 'starter', status: 'trialing' }],
    ['legacy suspension metadata', { planId: 'starter', status: 'past_due', entitlements: 'suspended' }],
    ['legacy cancellation metadata', { planId: 'starter', status: 'canceled' }],
  ])('uses the effective Commerce grant with %s without changing stored quotas', async (_name, plan) => {
    get.mockResolvedValue({ data: { plan: { perBoxLimits: subscribed, ...plan } } })
    expect(await service.resolve(organization)).toEqual(grant)
    expect(organization).toEqual({ id: 'org/1', ...resources })
    expect(get).toHaveBeenCalledWith('https://commerce.test/api/billing/organization/org%2F1/plan', {
      timeout: 2_000,
      maxRedirects: 0,
      headers: { authorization: 'Bearer service-token' },
    })
  })

  it.each([
    ['no plan', {}],
    ['old Commerce', { plan: { planId: 'pro', status: 'active' } }],
  ])('keeps the configured policy for %s', async (_name, data) => {
    get.mockResolvedValue({ data })
    expect(await service.resolve(organization)).toEqual(baseline)
  })

  it.each([
    ['malformed response', null],
    ['malformed plan', { plan: null }],
    ['malformed grant', { plan: { perBoxLimits: null } }],
    ['non-object grant', { plan: { perBoxLimits: '16/32/100' } }],
    ['array grant', { plan: { perBoxLimits: [16, 32, 100] } }],
  ])('keeps baseline limits and marks the network policy unverified for %s', async (_name, data) => {
    get.mockResolvedValue({ data })
    expect(await service.resolve(organization)).toEqual({ ...baseline, networkUnverified: true })
  })

  it.each(['maxCpuPerBox', 'maxMemoryPerBox', 'maxDiskPerBox'])('rejects invalid %s grants', async (key) => {
    for (const value of [undefined, null, 0, -1, 1.5, '16', Number.MAX_SAFE_INTEGER + 1]) {
      response({ ...subscribed, [key]: value })
      expect(await service.resolve(organization)).toEqual({ ...baseline, networkUnverified: true })
    }
  })

  it('takes network fields Commerce sends as sent, and fills the ones it omits from configuration', async () => {
    const customNetwork = {
      maxNetTxKbpsPerBox: 0,
      maxNetRxKbpsPerBox: 500_000,
      maxNetBurstBytesPerBox: 10_485_760,
      maxNetTxPpsPerBox: 30_000,
      maxNetRxPpsPerBox: 50_000,
      maxNetActiveConnectionsPerBox: 2_048,
      maxNetNewCpsPerBox: 250,
      maxNetCpsBurstPerBox: 128,
      networkPhase2Enabled: true,
    }
    response({ ...subscribed, ...customNetwork })
    expect(await service.resolve({ ...organization, id: 'org/2' })).toEqual({ ...subscribed, ...customNetwork })
  })

  it.each([
    'maxNetTxKbpsPerBox',
    'maxNetRxKbpsPerBox',
    'maxNetTxPpsPerBox',
    'maxNetRxPpsPerBox',
    'maxNetActiveConnectionsPerBox',
    'maxNetNewCpsPerBox',
  ])('rejects invalid %s values from Commerce instead of treating them as missing', async (key) => {
    for (const value of [null, -1, 1.5, '100', Number.MAX_SAFE_INTEGER + 1]) {
      response({ ...subscribed, [key]: value })
      expect(await service.resolve({ ...organization, id: `org/${key}/${String(value)}` })).toEqual({
        ...baseline,
        networkUnverified: true,
      })
    }
  })

  it.each(['maxNetBurstBytesPerBox', 'maxNetCpsBurstPerBox'])(
    'rejects non-positive or invalid %s from Commerce',
    async (key) => {
      for (const value of [null, 0, -1, 1.5, '1024']) {
        response({ ...subscribed, [key]: value })
        expect(await service.resolve({ ...organization, id: `org/burst/${key}/${String(value)}` })).toEqual({
          ...baseline,
          networkUnverified: true,
        })
      }
    },
  )

  it('rejects a non-boolean Phase 2 flag from Commerce', async () => {
    for (const value of [null, 0, 'true']) {
      response({ ...subscribed, networkPhase2Enabled: value })
      expect(await service.resolve({ ...organization, id: `org/phase2/${String(value)}` })).toEqual({
        ...baseline,
        networkUnverified: true,
      })
    }
  })

  it('does not return unrecognized Commerce fields as organization properties', async () => {
    response({ ...subscribed, suspended: false, extra: 'unexpected' })
    expect(await service.resolve(organization)).toEqual(grant)
  })

  it.each([
    { maxCpuPerBox: 2, maxMemoryPerBox: 8, maxDiskPerBox: 10 },
    { maxCpuPerBox: 16, maxMemoryPerBox: 64, maxDiskPerBox: 200 },
    { maxCpuPerBox: 0, maxMemoryPerBox: -1, maxDiskPerBox: 0 },
  ])('keeps an administrator quota %j and still resolves its network policy from Commerce', async (custom) => {
    response({ ...subscribed, maxNetTxKbpsPerBox: 20_000 })
    expect(await service.resolve({ ...organization, ...custom }, { forCreation: true })).toEqual({
      ...custom,
      ...defaultNet,
      maxNetTxKbpsPerBox: 20_000,
    })
    expect(get).toHaveBeenCalledTimes(1)
  })

  it('marks the network policy unverified under an administrator quota when Commerce cannot be asked', async () => {
    get.mockRejectedValue(new Error('Commerce unavailable'))
    expect(await service.resolve({ ...organization, maxDiskPerBox: 20 }, { forCreation: true })).toEqual({
      ...baseline,
      maxDiskPerBox: 20,
      networkUnverified: true,
    })
  })

  it('distinguishes the two refusals of a default organization when Commerce cannot be asked', async () => {
    get.mockRejectedValue(new Error('Commerce unavailable'))
    expect(await service.resolve(organization, { forCreation: true })).toEqual({
      ...baseline,
      unverified: true,
      networkUnverified: true,
    })
  })

  it.each([
    ['disabled billing', 'billingApiUrl', ''],
    ['missing token', 'usageExport.token', ''],
    ['invalid URL', 'billingApiUrl', 'invalid'],
    ['credentials in URL', 'billingApiUrl', 'https://user:password@commerce.test'],
    ['query in URL', 'billingApiUrl', 'https://commerce.test/?token=secret'],
    ['fragment in URL', 'billingApiUrl', 'https://commerce.test/#fragment'],
    ['wrong protocol', 'billingApiUrl', 'file:///tmp/commerce'],
  ])('does not grant uplift with %s', async (_name, key, value) => {
    config[key] = value
    expect(await service.resolve(organization)).toEqual(
      key === 'billingApiUrl' && value === '' ? baseline : { ...baseline, networkUnverified: true },
    )
    expect(get).not.toHaveBeenCalled()
  })

  it('serves the cached grant within its window, refreshes it at expiry, and falls back when it is removed or unavailable', async () => {
    jest.useFakeTimers()
    response()
    expect(await service.resolve(organization)).toEqual(grant)
    expect(await service.resolve(organization)).toEqual(grant)
    expect(get).toHaveBeenCalledTimes(1)

    response(baseline)
    await jest.advanceTimersByTimeAsync(30_000)
    expect(await service.resolve(organization)).toEqual(baseline)
    const changedLimits = { maxCpuPerBox: 8, maxMemoryPerBox: 16, maxDiskPerBox: 60 }
    response(changedLimits)
    await jest.advanceTimersByTimeAsync(30_000)
    expect(await service.resolve(organization)).toEqual({ ...changedLimits, ...defaultNet })
    get.mockResolvedValue({ data: {} })
    await jest.advanceTimersByTimeAsync(30_000)
    expect(await service.resolve(organization)).toEqual(baseline)
    get.mockRejectedValue(new Error('secret response body'))
    await jest.advanceTimersByTimeAsync(30_000)
    expect(await service.resolve(organization)).toEqual({ ...baseline, networkUnverified: true })
    expect(Logger.prototype.warn).toHaveBeenCalledWith(expect.not.stringContaining('secret'))
    expect(get).toHaveBeenCalledTimes(5)
  })

  it('reads network defaults from the server configuration when Commerce is not connected', async () => {
    const configured = {
      maxNetTxKbpsPerBox: 50_000,
      maxNetRxKbpsPerBox: 100_000,
      maxNetBurstBytesPerBox: 2_097_152,
      maxNetTxPpsPerBox: 10_000,
      maxNetRxPpsPerBox: 20_000,
      maxNetActiveConnectionsPerBox: 512,
      maxNetNewCpsPerBox: 50,
      maxNetCpsBurstPerBox: 32,
      networkPhase2Enabled: true,
    }
    const disconnected = new OrganizationBoxLimitsService(
      { get: (key: string) => ({ boxLimits: configured })[key] } as never,
      {} as never,
    )
    expect(await disconnected.resolve(organization)).toEqual({ ...resources, ...configured })
  })
})
