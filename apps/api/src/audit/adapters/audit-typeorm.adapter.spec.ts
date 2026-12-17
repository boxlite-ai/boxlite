/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { AuditTypeormStorageAdapter } from './audit-typeorm.adapter'
import { AuditLog } from '../entities/audit-log.entity'

describe('AuditTypeormStorageAdapter capped total', () => {
  const ITEM = { id: 'log-1' } as AuditLog

  function createAdapter(findItems: AuditLog[], rawTotal: number | undefined) {
    const find = jest.fn().mockResolvedValue(findItems)
    const getRawOne = jest.fn().mockResolvedValue(rawTotal === undefined ? undefined : { total: rawTotal })
    const sub = {
      from: jest.fn().mockReturnThis(),
      setFindOptions: jest.fn().mockReturnThis(),
      select: jest.fn().mockReturnThis(),
      limit: jest.fn().mockReturnThis(),
    }
    const outer: Record<string, jest.Mock> = {}
    outer.select = jest.fn().mockReturnValue(outer)
    outer.from = jest.fn((build: (builder: typeof sub) => typeof sub) => {
      build(sub)
      return outer
    })
    outer.getRawOne = getRawOne
    const manager = { createQueryBuilder: jest.fn().mockReturnValue(outer) }
    const adapter = new AuditTypeormStorageAdapter({ find, manager } as any)
    return { adapter, find, getRawOne, sub, outer, manager }
  }

  it('returns the exact total while it stays within the offset window', async () => {
    const { adapter, find, getRawOne, sub } = createAdapter([ITEM], 42)

    const result = await adapter.getAllLogs(1, 100, {})

    expect(result).toEqual({ items: [ITEM], total: 42, hasMore: false, page: 1, totalPages: 1 })
    expect(find).toHaveBeenCalledWith(expect.objectContaining({ skip: 0, take: 100 }))
    expect(sub.limit).toHaveBeenCalledWith(10_001)
    expect(getRawOne).toHaveBeenCalledTimes(1)
  })

  it('pins the total to the 10,000 offset bound when more rows match', async () => {
    const { adapter, sub, find } = createAdapter([ITEM], 10_001)

    const result = await adapter.getAllLogs(2, 25, { from: new Date('2026-12-01T00:00:00Z') })

    expect(result).toMatchObject({ total: 10_000, hasMore: true, totalPages: 400 })
    // A dropped filter would silently turn the bounded count into a full-table scan.
    expect(sub.setFindOptions).toHaveBeenCalledWith(
      expect.objectContaining({ where: expect.objectContaining({ createdAt: expect.anything() }) }),
    )
    expect(find).toHaveBeenCalledWith(expect.objectContaining({ where: expect.anything() }))
  })

  it('reports zero when the bounded count returns no row', async () => {
    const { adapter } = createAdapter([], undefined)

    const result = await adapter.getAllLogs(1, 1000, {})

    expect(result).toMatchObject({ items: [], total: 0, hasMore: false, page: 1, totalPages: 0 })
  })

  it('caps the bound for organization lists whose filters can match', async () => {
    const { adapter, sub, find, getRawOne } = createAdapter([ITEM], 7)

    const result = await adapter.getOrganizationLogs('org-1', 3, 50, { userVisible: false })

    expect(result).toMatchObject({ total: 7, hasMore: false, page: 3, totalPages: 1 })
    expect(find).toHaveBeenCalledWith(expect.objectContaining({ where: expect.anything(), skip: 100, take: 50 }))
    expect(sub.setFindOptions).toHaveBeenCalledWith(expect.objectContaining({ where: expect.anything() }))
    expect(getRawOne).toHaveBeenCalledTimes(1)
  })

  it('returns an empty page without querying when no event can match the organization filters', async () => {
    const { adapter, find, getRawOne, manager } = createAdapter([], undefined)

    const result = await adapter.getOrganizationLogs('org-1', 1, 50, {
      userVisible: true,
      targetType: 'unmatched-target',
      action: 'unmatched-action',
    })

    expect(result).toMatchObject({ items: [], total: 0, totalPages: 0 })
    expect(find).not.toHaveBeenCalled()
    expect(getRawOne).not.toHaveBeenCalled()
    expect(manager.createQueryBuilder).not.toHaveBeenCalled()
  })
})
