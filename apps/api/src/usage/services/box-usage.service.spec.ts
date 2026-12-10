/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { OrganizationUsageSortBy, OrganizationUsageSortOrder } from '../dto/organization-usage.dto'
import { BoxUsageService, buildOrganizationBoxUsageSql } from './box-usage.service'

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
  new BoxUsageService({ query: jest.fn().mockResolvedValue(periods) } as never).getUsage(boxId, 'org-1')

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
  const managerQuery = jest.fn()
  const transaction = jest.fn(async (fn: (manager: { query: jest.Mock }) => Promise<unknown>) =>
    fn({ query: managerQuery }),
  )
  const service = () => new BoxUsageService({ manager: { transaction } } as never)

  beforeEach(() => {
    jest.useFakeTimers().setSystemTime(now)
    managerQuery.mockReset()
    transaction.mockClear()
  })

  afterEach(() => jest.useRealTimers())

  it('sets statement_timeout and returns SQL-aggregated totals and paged items', async () => {
    managerQuery.mockResolvedValueOnce(undefined).mockResolvedValueOnce([
      {
        periodCount: 3,
        boxCount: 2,
        cpuHours: 8,
        memoryGibHours: 16,
        diskGibHours: 80,
        items: [{ boxId: 'box-a', cpuHours: 6, memoryGibHours: 12, diskGibHours: 60 }],
      },
    ])

    const result = await service().getOrganizationUsage('org-1', {
      from: new Date('2026-12-01T00:00:00.000Z'),
      to: new Date('2026-12-03T00:00:00.000Z'),
      sortBy: OrganizationUsageSortBy.MEMORY_GIB_HOURS,
      sortOrder: OrganizationUsageSortOrder.ASC,
      page: 2,
      pageSize: 1,
    })

    expect(managerQuery).toHaveBeenNthCalledWith(1, `SET LOCAL statement_timeout = '5s'`)
    expect(managerQuery).toHaveBeenNthCalledWith(
      2,
      buildOrganizationBoxUsageSql(OrganizationUsageSortBy.MEMORY_GIB_HOURS, OrganizationUsageSortOrder.ASC, false),
      [
        'org-1',
        new Date('2026-12-01T00:00:00.000Z'),
        new Date('2026-12-10T00:00:00.000Z'),
        new Date('2026-12-03T00:00:00.000Z'),
        200_001,
        200_000,
        1,
        1,
      ],
    )
    expect(result).toEqual({
      from: new Date('2026-12-01T00:00:00.000Z'),
      to: new Date('2026-12-03T00:00:00.000Z'),
      page: 2,
      pageSize: 1,
      total: {
        boxCount: 2,
        cpuHours: 8,
        memoryGibHours: 16,
        diskGibHours: 80,
      },
      items: [{ boxId: 'box-a', cpuHours: 6, memoryGibHours: 12, diskGibHours: 60 }],
    })
  })

  it('defaults to 30 days, clamps a future `to`, and forwards an optional boxId filter', async () => {
    managerQuery.mockResolvedValueOnce(undefined).mockResolvedValueOnce([
      {
        periodCount: 0,
        boxCount: 0,
        cpuHours: 0,
        memoryGibHours: 0,
        diskGibHours: 0,
        items: [],
      },
    ])

    const result = await service().getOrganizationUsage('org-1', {
      to: new Date('2026-12-08T00:00:05.000Z'),
      boxId: 'box-a',
    })

    expect(result.from).toEqual(new Date('2026-11-08T00:00:00.000Z'))
    expect(result.to).toEqual(now)
    expect(result.page).toBe(1)
    expect(result.pageSize).toBe(20)
    expect(managerQuery).toHaveBeenNthCalledWith(
      2,
      buildOrganizationBoxUsageSql(OrganizationUsageSortBy.CPU_HOURS, OrganizationUsageSortOrder.DESC, true),
      [
        'org-1',
        new Date('2026-11-08T00:00:00.000Z'),
        new Date('2026-12-15T00:00:00.000Z'),
        now,
        200_001,
        200_000,
        20,
        0,
        'box-a',
      ],
    )
  })

  it.each([
    [{ from: now }, 'earlier'],
    [{ from: new Date('2026-09-06T23:59:59.999Z') }, '2208 hours'],
    [{ page: 0 }, 'page'],
    [{ pageSize: 0 }, 'pageSize'],
    [{ pageSize: 101 }, 'pageSize'],
  ])('rejects invalid query %o', async (params, message) => {
    await expect(service().getOrganizationUsage('org-1', params)).rejects.toMatchObject({
      status: 400,
      message: expect.stringContaining(message),
    })
    expect(transaction).not.toHaveBeenCalled()
  })

  it('refuses a range with more periods than it scans', async () => {
    managerQuery.mockResolvedValueOnce(undefined).mockResolvedValueOnce([
      {
        periodCount: 200_001,
        boxCount: 0,
        cpuHours: 0,
        memoryGibHours: 0,
        diskGibHours: 0,
        items: [],
      },
    ])

    await expect(service().getOrganizationUsage('org-1', {})).rejects.toMatchObject({ status: 422 })
  })
})
