/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import axios from 'axios'
import { UsageConcurrencyGranularity } from '../dto/usage-concurrency.dto'
import { BoxUsageService, ORGANIZATION_PERIODS_SQL } from './box-usage.service'

jest.mock('axios')

const boxId = 'aB3cD4eF5gH6'
const period = (startAt: string, endAt: string, resources: { cpu?: number; mem?: number; disk?: number } = {}) => ({
  organizationId: 'org-1',
  boxId,
  region: 'us',
  startAt: new Date(startAt),
  endAt: new Date(endAt),
  cpu: 0,
  gpu: 0,
  mem: 0,
  disk: 0,
  ...resources,
})
const read = (periods: unknown[]) =>
  new BoxUsageService({ query: jest.fn().mockResolvedValue(periods) } as never, undefined as never).getUsage(
    boxId,
    'org-1',
  )

describe('BoxUsageService', () => {
  it('answers one line per archived period with the allocation the export bills', async () => {
    expect(
      await read([
        period('2026-11-29T10:00:00.347Z', '2026-11-29T10:20:01.912Z', { cpu: 0.125, mem: 0.125, disk: 10 }),
        period('2026-11-29T10:20:01.912Z', '2026-11-29T15:45:30.004Z', { disk: 10 }),
        period('2026-11-29T15:45:30.004Z', '2026-11-30T00:00:00.000Z', { cpu: 1.375, mem: 1000 / 1024, disk: 10 }),
      ]),
    ).toEqual({
      periods: [
        {
          start_at: '2026-11-29T10:00:00.347Z',
          end_at: '2026-11-29T10:20:01.912Z',
          cpu: 0.125,
          memory_gib: 0.125,
          disk_gib: 10,
        },
        {
          start_at: '2026-11-29T10:20:01.912Z',
          end_at: '2026-11-29T15:45:30.004Z',
          cpu: 0,
          memory_gib: 0,
          disk_gib: 10,
        },
        {
          start_at: '2026-11-29T15:45:30.004Z',
          end_at: '2026-11-30T00:00:00.000Z',
          cpu: 1.375,
          memory_gib: 0.976563,
          disk_gib: 10,
        },
      ],
    })
  })

  it('leaves out a period that lasted no time or that the export would refuse', async () => {
    const kept = period('2026-11-29T10:00:30.000Z', '2026-11-29T10:00:45.000Z', { cpu: 1 })

    expect(
      await read([
        period('2026-11-29T10:00:00.000Z', '2026-11-29T10:00:00.000Z', { cpu: 1 }),
        period('2026-11-29T10:00:00.000Z', '2026-11-29T10:00:15.000Z', { cpu: Number.NaN }),
        { ...period('2026-11-29T10:00:15.000Z', '2026-11-29T10:00:30.000Z', { cpu: 1 }), gpu: -1 },
        kept,
      ]),
    ).toEqual({
      periods: [
        {
          start_at: '2026-11-29T10:00:30.000Z',
          end_at: '2026-11-29T10:00:45.000Z',
          cpu: 1,
          memory_gib: 0,
          disk_gib: 0,
        },
      ],
    })
  })
})

describe('BoxUsageService organization usage', () => {
  const now = new Date('2026-12-08T00:00:00.000Z')
  const prices = {
    schemaVersion: 1,
    currency: 'USD',
    prices: [
      { code: 'cpu', unit: 'core_hour', unitPriceCents: 5.04 },
      { code: 'gpu', unit: 'gpu_hour', unitPriceCents: 100 },
      { code: 'mem', unit: 'gib_hour', unitPriceCents: 1.44 },
      { code: 'disk', unit: 'gib_hour', unitPriceCents: 0.018 },
    ],
  }
  const get = axios.get as jest.Mock
  const query = jest.fn()
  const service = (billingApiUrl = 'https://commerce.test/api/billing/') =>
    new BoxUsageService({ query } as never, { get: () => billingApiUrl } as never)
  const usage = (periods: unknown[], params: Record<string, unknown> = {}) => {
    query.mockResolvedValue(periods)
    return service().getOrganizationUsage('org-1', { granularity: UsageConcurrencyGranularity.DAY, ...params })
  }
  const boxPeriod = (
    id: string,
    startAt: string,
    endAt: string,
    resources: { cpu?: number; mem?: number; disk?: number },
  ) => ({
    ...period(startAt, endAt, resources),
    boxId: id,
  })

  beforeEach(() => {
    jest.useFakeTimers().setSystemTime(now)
    query.mockReset()
    get.mockReset().mockResolvedValue({ data: prices })
  })

  afterEach(() => jest.useRealTimers())

  it('prices each Box and each bucket from Commerce list prices', async () => {
    const result = await usage(
      [boxPeriod('box-a', '2026-12-01T22:00:00.000Z', '2026-12-02T02:00:00.000Z', { cpu: 2, mem: 4, disk: 20 })],
      { from: new Date('2026-12-01T00:00:00.000Z'), to: new Date('2026-12-03T00:00:00.000Z') },
    )

    const half = {
      cpuHours: 4,
      memoryGibHours: 8,
      diskGibHours: 40,
      costCents: { cpu: 20.16, memory: 11.52, disk: 0.72, total: 32.4 },
    }
    const whole = {
      cpuHours: 8,
      memoryGibHours: 16,
      diskGibHours: 80,
      costCents: { cpu: 40.32, memory: 23.04, disk: 1.44, total: 64.8 },
    }
    expect(get).toHaveBeenCalledWith('https://commerce.test/api/billing/usage-prices', { timeout: 2_000 })
    expect(result).toEqual({
      from: new Date('2026-12-01T00:00:00.000Z'),
      to: new Date('2026-12-03T00:00:00.000Z'),
      granularity: UsageConcurrencyGranularity.DAY,
      total: whole,
      boxes: [{ boxId: 'box-a', ...whole }],
      buckets: [
        { from: new Date('2026-12-01T00:00:00.000Z'), to: new Date('2026-12-02T00:00:00.000Z'), ...half },
        { from: new Date('2026-12-02T00:00:00.000Z'), to: new Date('2026-12-03T00:00:00.000Z'), ...half },
      ],
    })
  })

  it('counts only the part of a period inside the range and starts buckets at `from`', async () => {
    const result = await usage(
      [
        boxPeriod('box-a', '2026-12-01T10:00:00.000Z', '2026-12-01T14:00:00.000Z', { cpu: 1 }),
        boxPeriod('box-b', '2026-12-01T13:00:00.000Z', '2026-12-01T13:30:00.000Z', { cpu: 2 }),
      ],
      {
        granularity: UsageConcurrencyGranularity.HOUR,
        from: new Date('2026-12-01T11:30:00.000Z'),
        to: new Date('2026-12-01T13:45:00.000Z'),
      },
    )

    expect(result.boxes.map((box) => [box.boxId, box.cpuHours])).toEqual([
      ['box-a', 2.25],
      ['box-b', 1],
    ])
    expect(result.total.cpuHours).toBe(3.25)
    expect(
      result.buckets.map((bucket) => [bucket.from.toISOString(), bucket.to.toISOString(), bucket.cpuHours]),
    ).toEqual([
      ['2026-12-01T11:30:00.000Z', '2026-12-01T12:30:00.000Z', 1],
      ['2026-12-01T12:30:00.000Z', '2026-12-01T13:30:00.000Z', 2],
      ['2026-12-01T13:30:00.000Z', '2026-12-01T13:45:00.000Z', 0.25],
    ])
  })

  it('leaves out the periods the Box usage read leaves out', async () => {
    const result = await usage(
      [
        boxPeriod('box-a', '2026-12-07T10:00:00.000Z', '2026-12-07T10:00:00.000Z', { cpu: 1 }),
        boxPeriod('box-b', '2026-12-07T10:00:00.000Z', '2026-12-07T11:00:00.000Z', { cpu: Number.NaN }),
        boxPeriod('box-c', '2026-12-07T10:00:00.000Z', '2026-12-07T11:00:00.000Z', { mem: 1000 / 1024 }),
      ],
      {},
    )

    expect(result.boxes).toEqual([expect.objectContaining({ boxId: 'box-c', memoryGibHours: 0.976563 })])
    expect(result.buckets).toHaveLength(30)
  })

  it('bounds the scan, defaults hourly ranges to a day, and clamps a future `to`', async () => {
    const result = await usage([], {
      granularity: UsageConcurrencyGranularity.HOUR,
      to: new Date('2026-12-08T00:00:05.000Z'),
    })

    expect(result.from).toEqual(new Date('2026-12-07T00:00:00.000Z'))
    expect(result.to).toEqual(now)
    expect(result.buckets).toHaveLength(24)
    expect(query).toHaveBeenCalledWith(ORGANIZATION_PERIODS_SQL, [
      'org-1',
      new Date('2026-12-07T00:00:00.000Z'),
      new Date('2026-12-15T00:00:00.000Z'),
      now,
      200_001,
    ])
  })

  it.each([
    [{ from: now }, 'earlier'],
    [{ from: new Date('2026-09-06T23:59:59.999Z') }, '2208 hours'],
    [{ granularity: UsageConcurrencyGranularity.HOUR, from: new Date('2026-11-30T23:59:59.999Z') }, '168 hours'],
  ])('rejects range %o', async (params, message) => {
    await expect(usage([], params)).rejects.toMatchObject({ status: 400, message: expect.stringContaining(message) })
  })

  it('refuses a range with more periods than it reads', async () => {
    const periods = Array.from({ length: 200_001 }, () =>
      boxPeriod('box-a', '2026-12-07T10:00:00.000Z', '2026-12-07T11:00:00.000Z', { cpu: 1 }),
    )

    await expect(usage(periods)).rejects.toMatchObject({ status: 422 })
  })

  it('refuses a range with more Boxes than it returns', async () => {
    const periods = Array.from({ length: 5_001 }, (_, index) =>
      boxPeriod(`box-${index}`, '2026-12-07T10:00:00.000Z', '2026-12-07T11:00:00.000Z', { cpu: 1 }),
    )

    await expect(usage(periods)).rejects.toMatchObject({ status: 422 })
  })

  it.each([
    ['not configured', () => service('')],
    ['unreachable', () => (get.mockRejectedValue(new Error('timeout of 2000ms exceeded')), service())],
    [
      'malformed',
      () => (get.mockResolvedValue({ data: { prices: [{ code: 'cpu', unitPriceCents: '5' }] } }), service()),
    ],
  ])('answers 503 without reading usage when prices are %s', async (_, make) => {
    await expect(
      make().getOrganizationUsage('org-1', { granularity: UsageConcurrencyGranularity.DAY }),
    ).rejects.toMatchObject({
      status: 503,
    })
    expect(query).not.toHaveBeenCalled()
  })
})
